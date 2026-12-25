//! Viewer-side video delivery. Network frames go straight into a bounded,
//! per-session queue and a dedicated render thread applies uulan's catch-up
//! policy: never accumulate stale frames, flush on a reference break, and ask
//! the Agent for a fresh keyframe when the queue cannot be decoded in order.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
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
/// Byte budget per subscriber queue, so the frame-count cap cannot be
/// multiplied by maximal frames into gigabytes (9 mirror slots times
/// 8 times 64 MiB). One oversize frame is dropped and marked reset.
const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;
const MAX_BATCH_FRAMES: usize = 6;
const MIN_BACKLOG_US: u64 = 35_000;
const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(200);

/// Descriptor for a replacement encoder stream. `first_frame_id` is the id of
/// the first frame emitted after a replacement encoder is installed (`None`
/// when only FPS/bitrate changed in place and the decoder stays alive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub first_frame_id: Option<u32>,
}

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
    /// False while the console window is minimized or hidden. Incoming
    /// frames are dropped instead of queued and nothing is presented, so a
    /// minimized window can never wedge the render thread inside Present or
    /// build up stale video; resuming flushes the decoder and asks for one
    /// fresh keyframe.
    active: bool,
    resumed: bool,
    preparing_stream: Option<StreamConfig>,
    pending_stream: Option<StreamConfig>,
    cancel_switch: bool,
}

pub struct VideoSession {
    state: Mutex<QueueState>,
    cv: Condvar,
}

struct FrameBatch {
    frames: Vec<QueuedFrame>,
    reset: bool,
    closed: bool,
    active: bool,
    resumed: bool,
    preparing: Option<StreamConfig>,
    applied: Option<StreamConfig>,
    cancelled: bool,
}

impl VideoSession {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                frames: VecDeque::new(),
                closed: false,
                reset: false,
                active: true,
                resumed: false,
                preparing_stream: None,
                pending_stream: None,
                cancel_switch: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn push(&self, frame: AssembledFrame) {
        let mut state = self.state.lock().unwrap();
        if state.closed || !state.active {
            return;
        }
        if frame.data.len() > MAX_QUEUED_BYTES {
            state.reset = true;
            return;
        }
        let mut queued_bytes: usize = state.frames.iter().map(|q| q.frame.data.len()).sum();
        while queued_bytes + frame.data.len() > MAX_QUEUED_BYTES {
            let Some(oldest) = state.frames.pop_front() else {
                break;
            };
            queued_bytes -= oldest.frame.data.len();
            state.reset = true;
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

    /// Pauses decoding/presenting while the console window is minimized or
    /// hidden and drops incoming frames; restoring clears stale frames and
    /// makes the render loop request a fresh keyframe.
    fn set_active(&self, active: bool) {
        let mut state = self.state.lock().unwrap();
        if state.active == active {
            return;
        }
        state.active = active;
        state.frames.clear();
        state.resumed = active;
        drop(state);
        self.cv.notify_all();
    }

    /// Announces the target of a profile renegotiation. Unlike the previous
    /// queue-hold design, old frames keep flowing and rendering while the Agent
    /// builds the replacement encoder, so the picture never freezes during the
    /// switch. The render loop uses the target only to pre-open a decoder.
    fn begin_stream_switch(&self, width: u32, height: u32, fps: u32) {
        let mut state = self.state.lock().unwrap();
        state.preparing_stream = Some(StreamConfig {
            width,
            height,
            fps,
            first_frame_id: None,
        });
        state.cancel_switch = false;
        self.cv.notify_all();
    }

    fn apply_stream_switch(&self, config: StreamConfig) {
        let mut state = self.state.lock().unwrap();
        state.preparing_stream = None;
        state.pending_stream = Some(config);
        state.cancel_switch = false;
        self.cv.notify_all();
    }

    fn cancel_stream_switch(&self) {
        let mut state = self.state.lock().unwrap();
        state.preparing_stream = None;
        state.cancel_switch = true;
        self.cv.notify_all();
    }

    fn wait_batch(&self, timeout: Duration) -> FrameBatch {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        while !state.closed
            && state.frames.is_empty()
            && state.preparing_stream.is_none()
            && state.pending_stream.is_none()
            && !state.cancel_switch
            && !state.resumed
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next, _) = self.cv.wait_timeout(state, remaining).unwrap();
            state = next;
        }
        let active = state.active;
        FrameBatch {
            frames: if active {
                state.frames.drain(..).collect()
            } else {
                state.frames.clear();
                Vec::new()
            },
            reset: std::mem::take(&mut state.reset),
            closed: state.closed,
            active,
            resumed: std::mem::take(&mut state.resumed),
            preparing: state.preparing_stream.take(),
            applied: state.pending_stream.take(),
            cancelled: std::mem::take(&mut state.cancel_switch),
        }
    }
}

/// Shared by the backend video draining loop and each tile's render thread.
/// A single Agent session feeds one or more visual slots (duplicate-device
/// mirroring), so each slot subscribes its own bounded decode queue.
#[derive(Default)]
pub struct VideoHub {
    sessions: Mutex<HashMap<SessionId, Vec<Arc<VideoSession>>>>,
}

impl VideoHub {
    pub fn subscribe(&self, session: SessionId) -> Arc<VideoSession> {
        let video = Arc::new(VideoSession::new());
        self.sessions
            .lock()
            .unwrap()
            .entry(session)
            .or_default()
            .push(Arc::clone(&video));
        video
    }

    /// Removes one subscription (used when its render worker failed to
    /// start or was torn down). Without this, orphaned queues keep
    /// receiving clones of every frame for the rest of the session.
    pub fn unsubscribe(&self, session: SessionId, video: &Arc<VideoSession>) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(videos) = sessions.get_mut(&session) {
            videos.retain(|candidate| !Arc::ptr_eq(candidate, video));
            if videos.is_empty() {
                sessions.remove(&session);
            }
        }
    }

    fn subscribers(&self, session: SessionId) -> Vec<Arc<VideoSession>> {
        self.sessions
            .lock()
            .unwrap()
            .get(&session)
            .cloned()
            .unwrap_or_default()
    }

    pub fn push(&self, session: SessionId, frame: AssembledFrame) {
        for video in self.subscribers(session) {
            video.push(frame.clone());
        }
    }

    pub fn begin_stream_switch(&self, session: SessionId, width: u32, height: u32, fps: u32) {
        for video in self.subscribers(session) {
            video.begin_stream_switch(width, height, fps);
        }
    }

    pub fn apply_stream_switch(
        &self,
        session: SessionId,
        width: u32,
        height: u32,
        fps: u32,
        first_frame_id: Option<u32>,
    ) {
        for video in self.subscribers(session) {
            video.apply_stream_switch(StreamConfig {
                width,
                height,
                fps,
                first_frame_id,
            });
        }
    }

    pub fn cancel_stream_switch(&self, session: SessionId) {
        for video in self.subscribers(session) {
            video.cancel_stream_switch();
        }
    }

    pub fn close(&self, session: SessionId) {
        if let Some(videos) = self.sessions.lock().unwrap().remove(&session) {
            for video in videos {
                video.close();
            }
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

pub struct RenderTarget {
    pub slot: usize,
    pub hwnd: HWND,
    pub client_size: (u32, u32),
}

enum RenderCommand {
    Resize { target: usize, size: (u32, u32) },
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
        targets: Vec<RenderTarget>,
        width: u32,
        height: u32,
        fps: u32,
        video: Arc<VideoSession>,
        backend: CommandSender,
        session_id: SessionId,
        metrics: Arc<Mutex<VideoMetrics>>,
    ) -> Result<Self> {
        if targets.is_empty() {
            bail!("render worker requires at least one target");
        }
        // CreateSwapChainForHwnd must run on each HWND owner thread. Every
        // mirrored slot gets its own swap chain, but all slots share one D3D11
        // device and one H.264 decoder so mirroring does not multiply GPU load.
        let mut targets = targets.into_iter();
        let first = targets.next().expect("targets is not empty");
        let primary =
            Renderer::new(first.hwnd, first.client_size, false).context("create D3D11 renderer")?;
        let mut renderers = vec![(first.slot, primary)];
        for target in targets {
            let renderer =
                Renderer::new_shared(&renderers[0].1, target.hwnd, target.client_size, false)
                    .with_context(|| {
                        format!("create mirrored D3D11 renderer for slot {}", target.slot)
                    })?;
            renderers.push((target.slot, renderer));
        }

        let (commands, command_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<std::result::Result<(), String>>(1);
        let thread_video = video.clone();
        let thread = std::thread::Builder::new()
            .name("hive-console-render".into())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                let session = match DisplaySession::from_renderers(renderers, width, height, fps) {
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

    pub fn resize(&self, target: usize, size: (u32, u32)) {
        if self
            .commands
            .send(RenderCommand::Resize { target, size })
            .is_ok()
        {
            self.video.wake();
        }
    }

    /// Pauses/resumes decoding and presentation for a minimized/hidden
    /// console window. Inactive sessions drop incoming frames instead of
    /// queueing them; resuming requests a fresh keyframe.
    pub fn set_active(&self, active: bool) {
        self.video.set_active(active);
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
            Ok(RenderCommand::Resize { target, size }) => {
                let _ = session.resize_target(target, size);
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
    latency_sum_us: u64,
    latency_samples: u64,
}

impl StatsAccum {
    fn record_latency(&mut self, age_us: Option<u64>) {
        if let Some(age_us) = age_us {
            self.latency_sum_us = self.latency_sum_us.saturating_add(age_us);
            self.latency_samples = self.latency_samples.saturating_add(1);
        }
    }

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
        current.latency_ms = (self.latency_samples > 0).then(|| {
            (self.latency_sum_us as f64 / self.latency_samples as f64 / 1_000.0).round() as u64
        });
        current.dropped = self.dropped;
        self.frames = 0;
        self.bytes = 0;
        self.latency_sum_us = 0;
        self.latency_samples = 0;
        self.window_start = Some(now);
    }
}

fn unix_time_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        .min(u128::from(u64::MAX)) as u64
}

/// `capture_us` was translated to this machine's wall clock by the client's
/// UDP clock sync before entering the video queue.
fn capture_age_us(capture_us: u64) -> Option<u64> {
    if capture_us <= 1_000_000_000_000_000 {
        return None;
    }
    let age_us = unix_time_us().saturating_sub(capture_us);
    (age_us <= 5_000_000).then_some(age_us)
}

fn frame_at_or_after(frame_id: u32, first_id: u32) -> bool {
    (frame_id.wrapping_sub(first_id) as i32) >= 0
}

struct SendDecoder(hive_media::decoder::Decoder);

// SAFETY: The decoder is created in the process MTA against the renderer's
// multithread-protected D3D11 device, then moved to the render thread without
// ever being used from two threads at once.
unsafe impl Send for SendDecoder {}

/// Replacement decoder being created while the old stream continues to decode
/// and present frames. Finishing the preparation normally happens long before
/// the replacement encoder's first keyframe arrives.
struct PreparedDecoder {
    width: u32,
    height: u32,
    receiver: Receiver<std::result::Result<SendDecoder, String>>,
}

impl PreparedDecoder {
    fn matches(&self, width: u32, height: u32) -> bool {
        self.width == width && self.height == height
    }

    fn finish(self) -> std::result::Result<hive_media::decoder::Decoder, String> {
        match self.receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(SendDecoder(decoder))) => Ok(decoder),
            Ok(Err(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => {
                Err("timed out preparing the replacement decoder".into())
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err("decoder preparation thread stopped unexpectedly".into())
            }
        }
    }
}

fn spawn_decoder_preparation(session: &DisplaySession, config: StreamConfig) -> PreparedDecoder {
    let device = session.device();
    let (sender, receiver) = mpsc::sync_channel(1);
    let _ = std::thread::Builder::new()
        .name("hive-console-decoder-prep".into())
        .spawn(move || {
            let _com = hive_media::ComGuard::init();
            let (result, _mf_guard) = match hive_media::MfGuard::startup() {
                Ok(guard) => (
                    hive_media::decoder::Decoder::new(
                        &device,
                        false,
                        config.width,
                        config.height,
                        config.fps,
                    )
                    .map(SendDecoder)
                    .map_err(|error| {
                        format!(
                            "create replacement hardware H.264 decoder for {}x{}@{}: {error:#}",
                            config.width, config.height, config.fps
                        )
                    }),
                    Some(guard),
                ),
                Err(error) => (Err(format!("start Media Foundation: {error:#}")), None),
            };
            let _ = sender.send(result);
        });
    PreparedDecoder {
        width: config.width,
        height: config.height,
        receiver,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_catch_up(
    frames: &mut Vec<QueuedFrame>,
    reset: bool,
    fps: u32,
    now: Instant,
    session: &mut DisplaySession,
    skip_until_key: &mut bool,
    stats: &mut StatsAccum,
    backend: &CommandSender,
    session_id: SessionId,
    last_keyframe_request: &mut Option<Instant>,
) {
    if reset {
        session.flush();
        if let Some(key) = frames.iter().position(|queued| queued.frame.key) {
            stats.dropped = stats.dropped.saturating_add(key as u64);
            frames.drain(..key);
            *skip_until_key = false;
        } else {
            stats.dropped = stats.dropped.saturating_add(frames.len() as u64);
            frames.clear();
            session.flush();
            *skip_until_key = true;
            request_keyframe(backend, session_id, last_keyframe_request);
        }
    }
    if frames.is_empty() {
        return;
    }
    match plan_catch_up(frames, fps, now) {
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
            *skip_until_key = true;
            request_keyframe(backend, session_id, last_keyframe_request);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_frames(
    session: &mut DisplaySession,
    frames: Vec<QueuedFrame>,
    skip_until_key: &mut bool,
    stats: &mut StatsAccum,
    backend: &CommandSender,
    session_id: SessionId,
    last_keyframe_request: &mut Option<Instant>,
) -> Option<(hive_media::decoder::Decoded, u64)> {
    let mut newest = None;
    for queued in frames {
        stats.bytes = stats.bytes.saturating_add(queued.frame.data.len() as u64);
        if *skip_until_key {
            if !queued.frame.key {
                stats.dropped = stats.dropped.saturating_add(1);
                continue;
            }
            *skip_until_key = false;
            session.flush();
        }
        match session.decode(&queued.frame.data, queued.frame.id) {
            Ok(Some(decoded)) => {
                // Decode the whole batch to keep the reference chain, but
                // present only the newest picture once. This is uulan's
                // render-thread batching policy and avoids a Present per
                // stale frame when the viewer briefly falls behind.
                newest = Some((decoded, queued.frame.capture_us));
            }
            Ok(None) => {}
            Err(_) => {
                stats.dropped = stats.dropped.saturating_add(1);
                session.flush();
                *skip_until_key = true;
                newest = None;
                request_keyframe(backend, session_id, last_keyframe_request);
            }
        }
    }
    newest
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
    let mut current_fps = fps.max(1);
    // A fresh subscription has no picture yet and may have missed the stream's
    // keyframe while the renderer was being created. Skip queued delta frames
    // and ask for one clean IDR instead of feeding a decoder an empty DPB.
    let mut skip_until_key = true;
    let mut pending_switch: Option<StreamConfig> = None;
    let mut prepared_decoder: Option<PreparedDecoder> = None;
    let mut last_keyframe_request: Option<Instant> = None;
    request_keyframe(&backend, session_id, &mut last_keyframe_request);
    let mut last_rendered_at = Instant::now();
    let mut stats = StatsAccum::default();

    loop {
        if handle_commands(&mut session, &commands) {
            return;
        }
        let batch = video.wait_batch(Duration::from_millis(500));

        if batch.resumed {
            // Frames received while minimized were dropped and the decoder was
            // not fed, so its reference chain is stale: flush it and resume at
            // a fresh keyframe instead of presenting a broken or frozen stream.
            session.flush();
            skip_until_key = true;
            last_keyframe_request = None;
            last_rendered_at = Instant::now();
            request_keyframe(&backend, session_id, &mut last_keyframe_request);
        }

        // `Begin` only asks us to pre-open the decoder for the target size.
        // Frames from the old stream are deliberately not held: the render
        // thread keeps decoding and presenting them while the Agent builds
        // the replacement encoder.
        if let Some(preparing) = batch.preparing {
            let current = session.size();
            if (preparing.width, preparing.height) != current {
                let already = prepared_decoder
                    .as_ref()
                    .is_some_and(|prepared| prepared.matches(preparing.width, preparing.height));
                if !already {
                    prepared_decoder = Some(spawn_decoder_preparation(&session, preparing));
                }
            } else {
                prepared_decoder = None;
            }
        }

        if batch.cancelled {
            prepared_decoder = None;
        }

        if let Some(applied) = batch.applied {
            let current = session.size();
            if (applied.width, applied.height) != current {
                // The replacement encoder is active and produced its first
                // frame at `first_frame_id`. Wait for that boundary's keyframe
                // before replacing the decoder; old frames keep playing until
                // then. If Begin did not pre-open a matching decoder (for
                // example an older Agent), start preparing one now.
                pending_switch = Some(applied);
                let matches = prepared_decoder
                    .as_ref()
                    .is_some_and(|prepared| prepared.matches(applied.width, applied.height));
                if !matches {
                    prepared_decoder = Some(spawn_decoder_preparation(&session, applied));
                }
            } else {
                // Only FPS/bitrate changed. The H.264 decoder is independent of
                // both, so update the pacing hint and keep the stream alive.
                current_fps = applied.fps.max(1);
                pending_switch = None;
                prepared_decoder = None;
            }
        }

        if handle_commands(&mut session, &commands) {
            return;
        }
        if !batch.active {
            // Minimized/hidden: frames are already dropped at push time and
            // nothing is presented, so the swap chain cannot block a DWM
            // Present while the window is not visible.
            continue;
        }
        if batch.frames.is_empty() {
            if batch.closed {
                return;
            }
            // If the prediction chain was broken and the keyframe request was
            // lost, do not wait forever with a frozen picture. When the chain
            // is healthy, a static desktop legitimately produces no frames at
            // all, so never request keyframes just because the stream is idle.
            if skip_until_key && last_rendered_at.elapsed() >= Duration::from_secs(2) {
                request_keyframe(&backend, session_id, &mut last_keyframe_request);
                last_rendered_at = Instant::now();
            }
            continue;
        }

        let now = Instant::now();
        let frames = batch.frames;
        let reset = batch.reset;
        let mut newest: Option<(hive_media::decoder::Decoded, u64)> = None;

        if let Some(switch) = pending_switch {
            // Split at the replacement encoder's first id. Frames before it
            // still belong to the old decoder and are rendered normally; frames
            // after it cannot be decoded until the new keyframe arrives.
            let (mut old_frames, mut new_frames) = match switch.first_frame_id {
                Some(first_id) => {
                    let split = frames
                        .partition_point(|queued| !frame_at_or_after(queued.frame.id, first_id));
                    let mut old_frames = frames;
                    let new_frames = old_frames.split_off(split);
                    (old_frames, new_frames)
                }
                None => (Vec::new(), frames),
            };

            if !old_frames.is_empty() || reset {
                apply_catch_up(
                    &mut old_frames,
                    reset,
                    current_fps,
                    now,
                    &mut session,
                    &mut skip_until_key,
                    &mut stats,
                    &backend,
                    session_id,
                    &mut last_keyframe_request,
                );
                if !old_frames.is_empty() {
                    newest = decode_frames(
                        &mut session,
                        old_frames,
                        &mut skip_until_key,
                        &mut stats,
                        &backend,
                        session_id,
                        &mut last_keyframe_request,
                    );
                }
            }

            if !new_frames.is_empty() {
                let key_index = new_frames.iter().position(|queued| queued.frame.key);
                if let Some(key_index) = key_index {
                    if key_index > 0 {
                        stats.dropped = stats.dropped.saturating_add(key_index as u64);
                        new_frames.drain(..key_index);
                    }
                    let prepared = prepared_decoder
                        .take()
                        .filter(|prepared| prepared.matches(switch.width, switch.height));
                    let installed = match prepared {
                        Some(prepared) => match prepared.finish() {
                            Ok(decoder) => {
                                session.install_decoder(
                                    decoder,
                                    switch.width,
                                    switch.height,
                                    switch.fps,
                                );
                                Ok(())
                            }
                            Err(error) => {
                                let _ = hive_service::logging::append_startup_event(
                                    "warn",
                                    "render",
                                    &format!("prepared decoder failed; retrying inline: {error}"),
                                );
                                session
                                    .reconfigure(switch.width, switch.height, switch.fps)
                                    .map_err(|error| format!("{error:#}"))
                            }
                        },
                        None => session
                            .reconfigure(switch.width, switch.height, switch.fps)
                            .map_err(|error| format!("{error:#}")),
                    };
                    match installed {
                        Ok(()) => {
                            current_fps = switch.fps.max(1);
                            skip_until_key = false;
                            last_keyframe_request = None;
                            stats = StatsAccum::default();
                            pending_switch = None;
                            newest = decode_frames(
                                &mut session,
                                new_frames,
                                &mut skip_until_key,
                                &mut stats,
                                &backend,
                                session_id,
                                &mut last_keyframe_request,
                            );
                        }
                        Err(error) => {
                            let _ = hive_service::logging::append_startup_event(
                                "error",
                                "render",
                                &format!(
                                    "reconfigure decoder for {}x{}@{}: {error}",
                                    switch.width, switch.height, switch.fps
                                ),
                            );
                            stats.dropped = stats.dropped.saturating_add(new_frames.len() as u64);
                            request_keyframe(&backend, session_id, &mut last_keyframe_request);
                        }
                    }
                } else {
                    stats.dropped = stats.dropped.saturating_add(new_frames.len() as u64);
                    request_keyframe(&backend, session_id, &mut last_keyframe_request);
                }
            }
        } else {
            let mut frames = frames;
            apply_catch_up(
                &mut frames,
                reset,
                current_fps,
                now,
                &mut session,
                &mut skip_until_key,
                &mut stats,
                &backend,
                session_id,
                &mut last_keyframe_request,
            );
            newest = decode_frames(
                &mut session,
                frames,
                &mut skip_until_key,
                &mut stats,
                &backend,
                session_id,
                &mut last_keyframe_request,
            );
        }

        if let Some((decoded, capture_us)) = newest {
            if session.draw_decoded(decoded).is_ok() {
                stats.frames = stats.frames.saturating_add(1);
                stats.record_latency(capture_age_us(capture_us));
                last_rendered_at = Instant::now();
            } else {
                stats.dropped = stats.dropped.saturating_add(1);
                session.flush();
                skip_until_key = true;
                request_keyframe(&backend, session_id, &mut last_keyframe_request);
            }
        }
        // Even if delta frames keep arriving while waiting for a start/resume
        // reference picture, retry a lost keyframe request instead of staying
        // black forever.
        if skip_until_key && last_rendered_at.elapsed() >= Duration::from_secs(2) {
            request_keyframe(&backend, session_id, &mut last_keyframe_request);
            last_rendered_at = Instant::now();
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
                data: vec![id as u8; 8].into(),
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
    fn inactive_session_drops_frames_and_reports_one_resume() {
        let video = VideoSession::new();
        let make = |id: u32| AssembledFrame {
            id,
            key: true,
            capture_us: 0,
            data: vec![id as u8].into(),
        };
        video.set_active(false);
        video.push(make(1));
        assert!(
            video.state.lock().unwrap().frames.is_empty(),
            "frames must be dropped while the console is minimized"
        );
        let batch = video.wait_batch(Duration::ZERO);
        assert!(!batch.active);
        assert!(batch.frames.is_empty());

        video.set_active(true);
        let batch = video.wait_batch(Duration::ZERO);
        assert!(batch.active);
        assert!(batch.resumed, "restoring must trigger a fresh keyframe");
        assert!(batch.frames.is_empty());
        let batch = video.wait_batch(Duration::ZERO);
        assert!(batch.active);
        assert!(!batch.resumed);
    }

    #[test]
    fn bounded_queue_keeps_a_newer_keyframe_and_marks_reset() {
        let video = VideoSession::new();
        for id in 0..10 {
            video.push(AssembledFrame {
                id,
                key: id == 6,
                capture_us: 0,
                data: vec![id as u8].into(),
            });
        }
        let state = video.state.lock().unwrap();
        assert!(state.reset);
        assert!(state.frames.len() <= MAX_QUEUED_FRAMES);
        assert_eq!(state.frames.front().unwrap().frame.id, 6);
        assert!(state.frames.front().unwrap().frame.key);
    }
    #[test]
    fn unsubscribe_stops_frame_delivery_to_that_slot() {
        let hub = VideoHub::default();
        let session = SessionId::from(uuid::Uuid::from_u128(7));
        let kept = hub.subscribe(session);
        let dropped = hub.subscribe(session);
        let make = |id: u32| AssembledFrame {
            id,
            key: true,
            capture_us: 0,
            data: vec![id as u8].into(),
        };
        hub.push(session, make(1));
        hub.unsubscribe(session, &dropped);
        hub.push(session, make(2));
        assert_eq!(kept.state.lock().unwrap().frames.len(), 2);
        assert_eq!(
            dropped.state.lock().unwrap().frames.len(),
            1,
            "unsubscribed slot must not receive later frames"
        );
    }

    #[test]
    fn bounded_queue_enforces_a_byte_budget_not_just_a_frame_count() {
        let video = VideoSession::new();
        let big = |id: u32| AssembledFrame {
            id,
            key: false,
            capture_us: 0,
            data: vec![7u8; 20 * 1024 * 1024].into(),
        };
        video.push(big(1));
        video.push(big(2));
        video.push(big(3));
        {
            let state = video.state.lock().unwrap();
            let queued_bytes: usize = state.frames.iter().map(|q| q.frame.data.len()).sum();
            assert!(
                queued_bytes <= MAX_QUEUED_BYTES,
                "queued {queued_bytes} bytes"
            );
            assert_eq!(state.frames.back().unwrap().frame.id, 3);
            assert!(state.reset, "evicting by bytes must request a resync");
        }

        // A single frame larger than the whole budget is dropped outright.
        video.push(AssembledFrame {
            id: 99,
            key: true,
            capture_us: 0,
            data: vec![0u8; MAX_QUEUED_BYTES + 1].into(),
        });
        let state = video.state.lock().unwrap();
        assert!(state.frames.iter().all(|q| q.frame.id != 99));
    }

    #[test]
    fn stream_switch_keeps_old_frames_flowing_and_preserves_the_encoder_boundary() {
        let video = VideoSession::new();
        video.begin_stream_switch(1280, 720, 60);
        for (id, key) in [
            (7, false),
            (8, false),
            (99, true),
            (100, false),
            (101, false),
        ] {
            video.push(AssembledFrame {
                id,
                key,
                capture_us: 0,
                data: vec![id as u8].into(),
            });
        }
        let batch = video.wait_batch(Duration::ZERO);
        let ids: Vec<u32> = batch.frames.iter().map(|queued| queued.frame.id).collect();
        assert_eq!(
            ids,
            vec![7, 8, 99, 100, 101],
            "begin_stream_switch must not freeze the old stream"
        );
        assert_eq!(
            batch.preparing,
            Some(StreamConfig {
                width: 1280,
                height: 720,
                fps: 60,
                first_frame_id: None,
            })
        );
        assert!(batch.applied.is_none());

        let config = StreamConfig {
            width: 1280,
            height: 720,
            fps: 60,
            first_frame_id: Some(99),
        };
        video.apply_stream_switch(config);
        let applied = video.wait_batch(Duration::ZERO);
        assert_eq!(applied.applied, Some(config));
        assert!(applied.frames.is_empty());

        let split = ids
            .iter()
            .position(|id| frame_at_or_after(*id, 99))
            .expect("new encoder boundary");
        assert_eq!(&ids[..split], &[7, 8]);
        assert_eq!(&ids[split..], &[99, 100, 101]);
        assert!(frame_at_or_after(0, u32::MAX));
    }

    #[test]
    fn canceling_a_stream_switch_discards_only_the_preparation() {
        let video = VideoSession::new();
        video.begin_stream_switch(1280, 720, 60);
        let preparing = video.wait_batch(Duration::ZERO);
        assert!(preparing.preparing.is_some());

        video.begin_stream_switch(1280, 720, 60);
        video.cancel_stream_switch();
        let cancelled = video.wait_batch(Duration::ZERO);
        assert!(cancelled.cancelled);
        assert!(cancelled.preparing.is_none());
        assert!(cancelled.applied.is_none());
    }

    #[test]
    fn published_latency_is_the_average_of_presented_frames() {
        let metrics = Mutex::new(VideoMetrics::default());
        let start = Instant::now();
        let mut stats = StatsAccum {
            window_start: Some(start),
            frames: 30,
            bytes: 1_000_000,
            ..Default::default()
        };
        stats.record_latency(Some(20_000));
        stats.record_latency(Some(40_000));
        stats.publish(&metrics, start + Duration::from_secs(1));
        let metrics = metrics.lock().unwrap();
        assert!(metrics.measured);
        assert_eq!(metrics.fps, 30);
        assert_eq!(metrics.kbps, 8_000);
        assert_eq!(metrics.latency_ms, Some(30));
    }
}
