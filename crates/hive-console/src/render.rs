//! Viewer-side video delivery. Network frames go straight into a bounded,
//! per-session queue and a dedicated render thread applies uulan's catch-up
//! policy: never accumulate stale frames, flush on a reference break, and ask
//! the Agent for a fresh keyframe when the queue cannot be decoded in order.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use hive_media::renderer::Renderer;
use hive_media::session::DisplaySession;
use hive_protocol::SessionId;
use hive_video::AssembledFrame;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};

use crate::backend::{CommandSender, ConsoleCommand};

const MAX_QUEUED_FRAMES: usize = 8;
const MAX_BATCH_FRAMES: usize = 6;
const MIN_BACKLOG_US: u64 = 35_000;
const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Default)]
pub struct VideoMetrics {
    /// True once at least one one-second measurement window was published.
    pub measured: bool,
    pub fps: u32,
    pub kbps: u32,
    pub latency_ms: Option<u64>,
    pub dropped: u64,
}

struct QueuedFrame {
    frame: AssembledFrame,
    received_at: Instant,
}

struct QueueState {
    frames: VecDeque<QueuedFrame>,
    closed: bool,
    reset: bool,
}

pub struct VideoSession {
    state: Mutex<QueueState>,
    cv: Condvar,
}

struct FrameBatch {
    frames: Vec<QueuedFrame>,
    reset: bool,
    closed: bool,
}

impl VideoSession {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                frames: VecDeque::new(),
                closed: false,
                reset: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn push(&self, frame: AssembledFrame) {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return;
        }
        if state.frames.len() >= MAX_QUEUED_FRAMES {
            // Keep only a newer keyframe when one is present; otherwise the
            // prediction chain is broken. `reset` makes the worker flush its
            // decoder and request a keyframe before using anything else.
            if let Some(key) = state.frames.iter().position(|queued| queued.frame.key) {
                if key > 0 {
                    state.frames.drain(..key);
                }
            }
            if state.frames.len() >= MAX_QUEUED_FRAMES {
                state.frames.clear();
            }
            state.reset = true;
        }
        state.frames.push_back(QueuedFrame {
            frame,
            received_at: Instant::now(),
        });
        self.cv.notify_one();
    }

    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.cv.notify_all();
    }

    fn wake(&self) {
        self.cv.notify_all();
    }

    fn wait_batch(&self, timeout: Duration) -> FrameBatch {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        while state.frames.is_empty() && !state.closed {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next, _) = self.cv.wait_timeout(state, remaining).unwrap();
            state = next;
        }
        FrameBatch {
            frames: state.frames.drain(..).collect(),
            reset: std::mem::take(&mut state.reset),
            closed: state.closed,
        }
    }
}

/// Shared by the backend video draining loop and each tile's render thread.
#[derive(Default)]
pub struct VideoHub {
    sessions: Mutex<HashMap<SessionId, Arc<VideoSession>>>,
}

impl VideoHub {
    pub fn session(&self, session: SessionId) -> Arc<VideoSession> {
        self.sessions
            .lock()
            .unwrap()
            .entry(session)
            .or_insert_with(|| Arc::new(VideoSession::new()))
            .clone()
    }

    pub fn push(&self, session: SessionId, frame: AssembledFrame) {
        self.session(session).push(frame);
    }

    pub fn close(&self, session: SessionId) {
        if let Some(video) = self.sessions.lock().unwrap().remove(&session) {
            video.close();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatchUp {
    DecodeAll,
    DropBefore(usize),
    ResetAndRequestKeyframe,
}

fn plan_catch_up(batch: &[QueuedFrame], fps: u32, now: Instant) -> CatchUp {
    if batch.is_empty() {
        return CatchUp::DecodeAll;
    }
    let frame_interval_us = 1_000_000 / u64::from(fps.max(1));
    let backlog_limit_us = (2 * frame_interval_us).max(MIN_BACKLOG_US);
    let oldest_age_us = now
        .saturating_duration_since(batch[0].received_at)
        .as_micros()
        .min(u128::from(u64::MAX)) as u64;
    if oldest_age_us <= backlog_limit_us && batch.len() <= MAX_BATCH_FRAMES {
        return CatchUp::DecodeAll;
    }

    let Some(key) = batch.iter().rposition(|queued| queued.frame.key) else {
        return CatchUp::ResetAndRequestKeyframe;
    };
    let behind = batch.len() - 1 - key;
    if key == 0 && behind > 3 {
        CatchUp::ResetAndRequestKeyframe
    } else if key > 0 {
        CatchUp::DropBefore(key)
    } else {
        CatchUp::DecodeAll
    }
}

enum RenderCommand {
    Resize((u32, u32)),
    Stop,
}

pub struct RenderWorker {
    video: Arc<VideoSession>,
    commands: Sender<RenderCommand>,
    thread: Option<JoinHandle<()>>,
}

impl RenderWorker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        hwnd: HWND,
        client_size: (u32, u32),
        width: u32,
        height: u32,
        fps: u32,
        video: Arc<VideoSession>,
        backend: CommandSender,
        session_id: SessionId,
        metrics: Arc<Mutex<VideoMetrics>>,
    ) -> Result<Self> {
        // CreateSwapChainForHwnd must run on the HWND owner thread. Decoder and
        // Media Foundation setup happen on the dedicated render thread.
        let renderer = Renderer::new(hwnd, client_size, false).context("create D3D11 renderer")?;
        let (commands, command_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<std::result::Result<(), String>>(1);
        let thread_video = video.clone();
        let thread = std::thread::Builder::new()
            .name("hive-console-render".into())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                let session = match DisplaySession::from_renderer(renderer, width, height, fps) {
                    Ok(session) => {
                        let _ = ready_tx.send(Ok(()));
                        session
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("{error:#}")));
                        return;
                    }
                };
                render_loop(
                    session,
                    thread_video,
                    command_rx,
                    backend,
                    session_id,
                    metrics,
                    fps,
                );
            })
            .context("spawn render thread")?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                video,
                commands,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                bail!("create hardware H.264 decoder: {error}");
            }
            Err(_) => {
                let _ = thread.join();
                bail!("render thread stopped during startup");
            }
        }
    }

    pub fn resize(&self, size: (u32, u32)) {
        if self.commands.send(RenderCommand::Resize(size)).is_ok() {
            self.video.wake();
        }
    }
}

impl Drop for RenderWorker {
    fn drop(&mut self) {
        let _ = self.commands.send(RenderCommand::Stop);
        self.video.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_commands(session: &mut DisplaySession, commands: &Receiver<RenderCommand>) -> bool {
    loop {
        match commands.try_recv() {
            Ok(RenderCommand::Resize(size)) => {
                let _ = session.resize(size);
            }
            Ok(RenderCommand::Stop) => return true,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => return true,
        }
    }
}

fn request_keyframe(
    backend: &CommandSender,
    session: SessionId,
    last_request: &mut Option<Instant>,
) {
    let now = Instant::now();
    if last_request.is_some_and(|last| now.saturating_duration_since(last) < KEYFRAME_COOLDOWN) {
        return;
    }
    *last_request = Some(now);
    let _ = backend.send(ConsoleCommand::RequestKeyframe(session));
}

#[derive(Default)]
struct StatsAccum {
    window_start: Option<Instant>,
    frames: u32,
    bytes: u64,
    dropped: u64,
    latency_ms: Option<u64>,
}

impl StatsAccum {
    fn publish(&mut self, metrics: &Mutex<VideoMetrics>, now: Instant) {
        let start = *self.window_start.get_or_insert(now);
        let elapsed = now.saturating_duration_since(start);
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let seconds = elapsed.as_secs_f64();
        let mut current = metrics.lock().unwrap();
        current.measured = true;
        current.fps = (f64::from(self.frames) / seconds)
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32;
        current.kbps = ((self.bytes as f64 * 8.0 / 1_000.0) / seconds)
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32;
        current.latency_ms = self.latency_ms;
        current.dropped = self.dropped;
        self.frames = 0;
        self.bytes = 0;
        self.window_start = Some(now);
    }
}

fn capture_age_ms(capture_us: u64) -> Option<u64> {
    if capture_us <= 1_000_000_000_000_000 {
        return None;
    }
    let wall_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        .min(u128::from(u64::MAX)) as u64;
    let age_us = wall_us.saturating_sub(capture_us);
    // Larger values mean the two machines' wall clocks are not synchronized
    // closely enough to Attribute a meaningful LAN latency.
    (age_us <= 5_000_000).then_some(age_us / 1_000)
}

#[allow(clippy::too_many_arguments)]
fn render_loop(
    mut session: DisplaySession,
    video: Arc<VideoSession>,
    commands: Receiver<RenderCommand>,
    backend: CommandSender,
    session_id: SessionId,
    metrics: Arc<Mutex<VideoMetrics>>,
    fps: u32,
) {
    let mut skip_until_key = false;
    let mut last_keyframe_request: Option<Instant> = None;
    let mut last_rendered_at = Instant::now();
    let mut stats = StatsAccum::default();

    loop {
        if handle_commands(&mut session, &commands) {
            return;
        }
        let batch = video.wait_batch(Duration::from_millis(500));
        if handle_commands(&mut session, &commands) {
            return;
        }
        if batch.frames.is_empty() {
            if batch.closed {
                return;
            }
            // If the prediction chain was broken and the keyframe request was
            // lost, do not wait forever with a frozen picture. A static
            // desktop can legitimately have no new frames, so re-request only
            // after a couple of seconds; the Agent can resend the last image
            // as a keyframe.
            if last_rendered_at.elapsed() >= Duration::from_secs(2) {
                request_keyframe(&backend, session_id, &mut last_keyframe_request);
                last_rendered_at = Instant::now();
            }
            continue;
        }

        for queued in &batch.frames {
            stats.bytes = stats.bytes.saturating_add(queued.frame.data.len() as u64);
            if let Some(latency_ms) = capture_age_ms(queued.frame.capture_us) {
                stats.latency_ms = Some(latency_ms);
            }
        }
        let now = Instant::now();
        let mut frames = batch.frames;
        if batch.reset {
            session.flush();
            if let Some(key) = frames.iter().position(|queued| queued.frame.key) {
                stats.dropped = stats.dropped.saturating_add(key as u64);
                frames.drain(..key);
                skip_until_key = false;
            } else {
                stats.dropped = stats.dropped.saturating_add(frames.len() as u64);
                frames.clear();
                session.flush();
                skip_until_key = true;
                request_keyframe(&backend, session_id, &mut last_keyframe_request);
            }
        }

        if !frames.is_empty() {
            match plan_catch_up(&frames, fps, now) {
                CatchUp::DecodeAll => {}
                CatchUp::DropBefore(index) => {
                    stats.dropped = stats.dropped.saturating_add(index as u64);
                    frames.drain(..index);
                    session.flush();
                }
                CatchUp::ResetAndRequestKeyframe => {
                    stats.dropped = stats.dropped.saturating_add(frames.len() as u64);
                    frames.clear();
                    session.flush();
                    skip_until_key = true;
                    request_keyframe(&backend, session_id, &mut last_keyframe_request);
                }
            }
        }

        let mut newest: Option<hive_media::decoder::Decoded> = None;
        for queued in frames {
            if skip_until_key {
                if !queued.frame.key {
                    stats.dropped = stats.dropped.saturating_add(1);
                    continue;
                }
                skip_until_key = false;
                session.flush();
            }
            match session.decode(&queued.frame.data, queued.frame.id) {
                Ok(Some(decoded)) => {
                    if let Some(latency_ms) = capture_age_ms(queued.frame.capture_us) {
                        stats.latency_ms = Some(latency_ms);
                    }
                    // Decode the whole batch to keep the reference chain, but
                    // present only the newest picture once. This is uulan's
                    // render-thread batching policy and avoids a Present per
                    // stale frame when the viewer briefly falls behind.
                    newest = Some(decoded);
                }
                Ok(None) => {}
                Err(_) => {
                    stats.dropped = stats.dropped.saturating_add(1);
                    session.flush();
                    skip_until_key = true;
                    newest = None;
                    request_keyframe(&backend, session_id, &mut last_keyframe_request);
                }
            }
        }
        if let Some(decoded) = newest.as_ref() {
            if session.draw_decoded(decoded).is_ok() {
                stats.frames = stats.frames.saturating_add(1);
                last_rendered_at = Instant::now();
            } else {
                stats.dropped = stats.dropped.saturating_add(1);
                session.flush();
                skip_until_key = true;
                request_keyframe(&backend, session_id, &mut last_keyframe_request);
            }
        }
        stats.publish(&metrics, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: u32, key: bool, age_ms: u64, now: Instant) -> QueuedFrame {
        QueuedFrame {
            frame: AssembledFrame {
                id,
                key,
                capture_us: 0,
                data: vec![id as u8; 8],
            },
            received_at: now - Duration::from_millis(age_ms),
        }
    }

    #[test]
    fn catch_up_policy_drops_to_a_newer_keyframe() {
        let now = Instant::now();
        let batch = vec![
            frame(1, false, 20, now),
            frame(2, false, 18, now),
            frame(3, true, 15, now),
            frame(4, false, 12, now),
            frame(5, false, 10, now),
            frame(6, false, 8, now),
            frame(7, false, 6, now),
        ];
        assert_eq!(plan_catch_up(&batch, 60, now), CatchUp::DropBefore(2));
    }

    #[test]
    fn catch_up_policy_resets_when_backlog_has_no_keyframe() {
        let now = Instant::now();
        let batch = (0..7)
            .map(|id| frame(id, false, 50 - id as u64, now))
            .collect::<Vec<_>>();
        assert_eq!(
            plan_catch_up(&batch, 60, now),
            CatchUp::ResetAndRequestKeyframe
        );
    }

    #[test]
    fn a_short_in_order_batch_is_decoded_without_dropping() {
        let now = Instant::now();
        let batch = (0..4)
            .map(|id| frame(id, id == 0, id as u64, now))
            .collect::<Vec<_>>();
        assert_eq!(plan_catch_up(&batch, 144, now), CatchUp::DecodeAll);
    }

    #[test]
    fn bounded_queue_keeps_a_newer_keyframe_and_marks_reset() {
        let video = VideoSession::new();
        for id in 0..10 {
            video.push(AssembledFrame {
                id,
                key: id == 6,
                capture_us: 0,
                data: vec![id as u8],
            });
        }
        let state = video.state.lock().unwrap();
        assert!(state.reset);
        assert!(state.frames.len() <= MAX_QUEUED_FRAMES);
        assert_eq!(state.frames.front().unwrap().frame.id, 6);
        assert!(state.frames.front().unwrap().frame.key);
    }
}
