use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use hive_protocol::video::{negotiate, DisplayMode, NegotiatedVideo, VideoProfile};
use windows::Win32::Foundation::HWND;

use crate::capture::Capture;
use crate::decoder::{Decoded, Decoder};
use crate::displays::Display;
use crate::encoder::{EncStats, Encoded, Encoder, Output};
use crate::renderer::Renderer;
use crate::{ComGuard, MfGuard};

struct SendEncoder(Encoder);

// SAFETY: The encoder is built in an MTA against the capture device's
// multithread-protected D3D11 device, then exclusively moved to the capture
// thread before any picture is submitted to it.
unsafe impl Send for SendEncoder {}

/// A replacement encoder being built on a helper thread while the previous
/// encoder keeps streaming. The capture thread polls it between frames.
pub struct ProfileBuild {
    negotiated: NegotiatedVideo,
    receiver: Receiver<Result<SendEncoder, String>>,
}

impl ProfileBuild {
    pub fn negotiated(&self) -> NegotiatedVideo {
        self.negotiated
    }

    fn try_finish(&mut self) -> Option<Result<Encoder, String>> {
        match self.receiver.try_recv() {
            Ok(Ok(SendEncoder(encoder))) => Some(Ok(encoder)),
            Ok(Err(error)) => Some(Err(error)),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(
                "replacement encoder builder stopped unexpectedly".into(),
            )),
        }
    }
}

/// Result of preparing a profile change. In-place rate changes finish
/// immediately; size changes build the replacement encoder off the capture
/// thread so the old stream can keep running until the handoff.
pub enum ProfileSwitch {
    InPlace,
    Rebuild(ProfileBuild),
}

pub struct CaptureSession {
    // Drop the encoder first: it may own a worker and hardware session.
    encoder: Encoder,
    capture: Capture,
    display: Display,
    display_mode: DisplayMode,
    profile: VideoProfile,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    pending_capture_us: Option<u64>,
    next_frame_at: Instant,
    next_id: Arc<AtomicU32>,
    stats: Arc<EncStats>,
    output: Output,
    _mf: MfGuard,
    _com: ComGuard,
}

impl CaptureSession {
    pub fn new(display: &Display, profile: &VideoProfile, sink: Output) -> Result<Self> {
        Self::new_with_next_id(display, profile, sink, Arc::new(AtomicU32::new(0)))
    }

    fn new_with_next_id(
        display: &Display,
        profile: &VideoProfile,
        sink: Output,
        next_id: Arc<AtomicU32>,
    ) -> Result<Self> {
        let output: Output = Arc::new(move |mut encoded: Encoded| {
            encoded.capture_us = crate::wall_time_us(encoded.capture_us);
            sink(encoded);
        });
        let com = ComGuard::init();
        let mf = MfGuard::startup().context("start Media Foundation")?;
        let mut capture = Capture::new(display).context("start desktop capture")?;
        // Like uulan's default viewer, keep the pointer out of the encoded
        // picture. The local console cursor is drawn immediately over the tile,
        // so pointer movement has zero network/encode latency; drawing it into
        // the stream would make the pointer visibly lag behind the hand.
        capture.cursor_in_video = false;
        let native = capture.native;
        let display_mode = crate::resolution::current_mode(display).unwrap_or(DisplayMode {
            display_id: display.id,
            width: native.0.min(u16::MAX as u32) as u16,
            height: native.1.min(u16::MAX as u32) as u16,
            refresh_hz: 60,
            primary: display.main,
        });
        let negotiated = negotiate(profile, &display_mode)
            .context("negotiate capture dimensions from the display mode")?;
        let stats = Arc::new(EncStats::default());
        let encoder = build_encoder(
            &capture,
            negotiated,
            Arc::clone(&next_id),
            Arc::clone(&output),
            Arc::clone(&stats),
        )?;
        Ok(Self {
            encoder,
            capture,
            display: display.clone(),
            display_mode,
            profile: *profile,
            width: u32::from(negotiated.width),
            height: u32::from(negotiated.height),
            fps: u32::from(negotiated.fps),
            kbps: negotiated.max_kbps,
            pending_capture_us: None,
            next_frame_at: Instant::now(),
            next_id,
            stats,
            output,
            _mf: mf,
            _com: com,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn profile(&self) -> VideoProfile {
        self.profile
    }

    pub fn encoder_name(&self) -> &str {
        &self.encoder.name
    }

    pub fn software_encoding(&self) -> bool {
        self.encoder.software
    }

    pub fn native_size(&self) -> (u32, u32) {
        self.capture.native
    }

    pub fn request_keyframe(&mut self) {
        self.encoder.request_keyframe();
        if self.capture.has_image() {
            self.pending_capture_us = Some(crate::now_us());
        }
    }

    pub fn set_rate(&mut self, fps: u32, kbps: u32) {
        let fps = fps.max(1);
        self.encoder.set_rate(fps, kbps);
        self.kbps = kbps;
        if self.fps != fps {
            self.fps = fps;
            self.next_frame_at = Instant::now();
        }
    }

    /// Rebuilds the encoder for a new Host layout profile while keeping the capture
    /// device and output callback. The previous encoder stays active until the new
    /// one has been created successfully.
    pub fn set_profile(&mut self, profile: VideoProfile) -> Result<Option<u32>> {
        self.refresh_display_mode();
        let negotiated = negotiate(&profile, &self.display_mode)
            .context("negotiate replacement capture profile")?;
        let width = u32::from(negotiated.width);
        let height = u32::from(negotiated.height);
        let fps = u32::from(negotiated.fps);
        if self.profile == profile
            && self.width == width
            && self.height == height
            && self.fps == fps
            && self.kbps == negotiated.max_kbps
        {
            // HostPool re-applies the desired profile after connecting. Do not
            // tear down a healthy encoder when nothing actually changed; just
            // ask for a fresh reference frame for the new viewer.
            self.request_keyframe();
            return Ok(None);
        }
        if self.width == width && self.height == height {
            // Resolution is unchanged: an active MFT/software encoder can
            // change FPS and bitrate in place. The decoder stays alive too:
            // changing frame rate or bitrate never changes the bitstream
            // geometry, so forcing a keyframe and rebuilding the decoder here
            // only made quality switches visibly hitch.
            let fps_changed = self.fps != fps;
            let kbps_changed = self.kbps != negotiated.max_kbps;
            if fps_changed || kbps_changed {
                self.encoder.set_rate(fps, negotiated.max_kbps);
                self.fps = fps;
                self.kbps = negotiated.max_kbps;
                if fps_changed {
                    self.next_frame_at = Instant::now();
                }
            }
            self.profile = profile;
            // A static desktop produces no dirty rectangles. Without a fresh
            // keyframe the viewer would keep the previous quality tier's
            // picture until something moved, making quality switches look
            // tied to motion. Force the current desktop picture through the
            // new rate control settings immediately.
            self.request_keyframe();
            return Ok(None);
        }
        let encoder = build_encoder(
            &self.capture,
            negotiated,
            Arc::clone(&self.next_id),
            Arc::clone(&self.output),
            Arc::clone(&self.stats),
        )?;
        // Dropping the previous encoder drains any in-flight picture before
        // the first id is sampled, so first_frame_id is the first frame the
        // replacement encoder can possibly emit.
        self.encoder = encoder;
        let first_frame_id = self.next_id.load(Ordering::Relaxed);
        self.profile = profile;
        self.width = width;
        self.height = height;
        self.fps = fps;
        self.kbps = negotiated.max_kbps;
        self.pending_capture_us = None;
        self.next_frame_at = Instant::now();
        self.request_keyframe();
        Ok(Some(first_frame_id))
    }

    /// Prepares a profile change without blocking the capture thread. When
    /// only FPS/bitrate changed, this updates the encoder in place and returns
    /// `InPlace` immediately. A resolution change builds the replacement
    /// encoder on a helper thread while the current encoder keeps streaming.
    pub fn prepare_profile_switch(&mut self, profile: VideoProfile) -> Result<ProfileSwitch> {
        self.refresh_display_mode();
        let negotiated = negotiate(&profile, &self.display_mode)
            .context("negotiate replacement capture profile")?;
        let width = u32::from(negotiated.width);
        let height = u32::from(negotiated.height);
        let fps = u32::from(negotiated.fps);
        let kbps = negotiated.max_kbps;
        if self.width == width && self.height == height {
            if self.profile == profile && self.fps == fps && self.kbps == kbps {
                // HostPool re-applies the desired profile after connecting.
                // Ask for a reference frame for the viewer, but do not touch
                // the encoder or decoder.
                self.request_keyframe();
                return Ok(ProfileSwitch::InPlace);
            }
            let fps_changed = self.fps != fps;
            let kbps_changed = self.kbps != kbps;
            if fps_changed || kbps_changed {
                self.encoder.set_rate(fps, kbps);
                self.fps = fps;
                self.kbps = kbps;
                if fps_changed {
                    self.next_frame_at = Instant::now();
                }
            }
            self.profile = profile;
            // Re-encode the current static desktop with the new bitrate/fps
            // immediately instead of waiting for the next screen change.
            self.request_keyframe();
            return Ok(ProfileSwitch::InPlace);
        }
        let device = self.capture.device.clone();
        let vendor = self.capture.vendor;
        let software = self.capture.software;
        let next_id = Arc::clone(&self.next_id);
        let stats = Arc::clone(&self.stats);
        let output = Arc::clone(&self.output);
        let (sender, receiver) = mpsc::sync_channel(1);
        let _ = std::thread::Builder::new()
            .name("hive-encoder-build".into())
            .spawn(move || {
                let _com = ComGuard::init();
                let (result, _mf_guard) = match MfGuard::startup() {
                    Ok(guard) => (
                        Encoder::new(
                            &device, vendor, width, height, fps, kbps, false, false, software,
                            next_id, output, stats,
                        )
                        .context("create replacement H.264 encoder")
                        .map(SendEncoder)
                        .map_err(|error| format!("{error:#}")),
                        Some(guard),
                    ),
                    Err(error) => (
                        Err(format!(
                            "start Media Foundation for encoder build: {error:#}"
                        )),
                        None,
                    ),
                };
                let _ = sender.send(result);
            })
            .context("spawn replacement encoder builder")?;
        Ok(ProfileSwitch::Rebuild(ProfileBuild {
            negotiated,
            receiver,
        }))
    }

    /// Installs an encoder built by `prepare_profile_switch`. Dropping the old
    /// encoder drains its in-flight picture first, so the returned id is the
    /// first frame the replacement encoder can emit.
    pub fn install_profile_encoder(
        &mut self,
        profile: VideoProfile,
        negotiated: NegotiatedVideo,
        encoder: Encoder,
    ) -> Option<u32> {
        self.encoder = encoder;
        let first_frame_id = self.next_id.load(Ordering::Relaxed);
        self.profile = profile;
        self.width = u32::from(negotiated.width);
        self.height = u32::from(negotiated.height);
        self.fps = u32::from(negotiated.fps);
        self.kbps = negotiated.max_kbps;
        self.pending_capture_us = None;
        self.next_frame_at = Instant::now();
        self.request_keyframe();
        Some(first_frame_id)
    }

    fn refresh_display_mode(&mut self) {
        if let Ok(mode) = crate::resolution::current_mode(&self.display) {
            self.display_mode = mode;
        } else {
            self.display_mode.width = self.capture.native.0.min(u16::MAX as u32) as u16;
            self.display_mode.height = self.capture.native.1.min(u16::MAX as u32) as u16;
        }
    }

    /// Polls capture/pointer state, then submits at most one picture at the
    /// negotiated frame rate. The encoder never sees a stale queue: a newer
    /// desktop picture simply replaces the pending one before its due time.
    pub fn tick(&mut self, timeout_ms: u32) -> Result<Option<u64>> {
        let interval = Duration::from_secs_f64(1.0 / f64::from(self.fps.max(1)));
        // Match uulan's video loop: when no picture is pending, poll with a
        // short timeout instead of spinning on an already-due next-frame time;
        // when a picture is pending, wait only until it is due (or the encoder
        // gets a short chance to become ready).
        let wait_ms = match self.pending_capture_us {
            Some(_) => self
                .next_frame_at
                .saturating_duration_since(Instant::now())
                .as_micros()
                .div_ceil(1000)
                .min(16)
                .min(u128::from(timeout_ms)) as u32,
            None => timeout_ms.min(16),
        };
        if let Some(capture_us) = self.capture.acquire(wait_ms)? {
            self.pending_capture_us = Some(capture_us);
        } else if self.pending_capture_us.is_none()
            && self.capture.has_image()
            && self.capture.pointer_moved()
        {
            // A moving cursor over a still desktop must still produce frames.
            self.pending_capture_us = Some(crate::now_us());
        }

        let Some(capture_us) = self.pending_capture_us else {
            return Ok(None);
        };
        if Instant::now() < self.next_frame_at {
            return Ok(None);
        }
        if !self.encoder.wait_ready(Duration::from_millis(2)) {
            return Ok(None);
        }
        let started = Instant::now();
        let software = self.capture.software;
        if software {
            let nv12 = self.capture.convert_cpu(self.width, self.height)?;
            self.encoder.submit_nv12(nv12, capture_us)?;
        } else {
            let texture = self.capture.convert(self.width, self.height, false)?;
            self.encoder.submit(&texture, capture_us)?;
        }
        self.pending_capture_us = None;
        let slack = (interval / 8).min(Duration::from_millis(2));
        self.next_frame_at = started + interval - slack;
        Ok(Some(capture_us))
    }

    fn capture_device(&self) -> windows::Win32::Graphics::Direct3D11::ID3D11Device {
        self.capture.device.clone()
    }
}

fn build_encoder(
    capture: &Capture,
    negotiated: NegotiatedVideo,
    next_id: Arc<AtomicU32>,
    output: Output,
    stats: Arc<EncStats>,
) -> Result<Encoder> {
    Encoder::new(
        &capture.device,
        capture.vendor,
        u32::from(negotiated.width),
        u32::from(negotiated.height),
        u32::from(negotiated.fps),
        negotiated.max_kbps,
        false,
        false,
        capture.software,
        next_id,
        output,
        stats,
    )
    .context("create H.264 encoder for the capture session")
}

pub struct CaptureMetadata {
    pub display_name: String,
    pub native_size: (u32, u32),
    pub encoded_size: (u32, u32),
    pub fps: u32,
    pub encoder: String,
    pub software_encoding: bool,
}

enum CaptureCommand {
    SetProfile {
        profile: VideoProfile,
        generation: u64,
        reply: mpsc::SyncSender<Result<Option<u32>, String>>,
    },
    /// The requester timed out waiting for this generation; discard its
    /// pending build instead of installing it after the fact.
    CancelProfile {
        generation: u64,
    },
    SetRate {
        fps: u32,
        kbps: u32,
    },
}

struct PendingProfile {
    profile: VideoProfile,
    generation: u64,
    negotiated: NegotiatedVideo,
    build: ProfileBuild,
    reply: mpsc::SyncSender<Result<Option<u32>, String>>,
}

/// Generation gate for profile rebuilds. A build may only be installed
/// while its generation is still current; a requester timeout cancels the
/// generation, after which the finished build is discarded instead of
/// silently changing the stream size behind the Host's back.
#[derive(Default)]
struct PendingGate {
    current: u64,
}

impl PendingGate {
    fn begin(&mut self, generation: u64) {
        self.current = generation;
    }

    fn cancel(&mut self, generation: u64) -> bool {
        if generation != 0 && self.current == generation {
            self.current = 0;
            true
        } else {
            false
        }
    }

    fn complete(&mut self, generation: u64) -> bool {
        if generation != 0 && self.current == generation {
            self.current = 0;
            true
        } else {
            false
        }
    }
}

pub struct CaptureThread {
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    commands: Sender<CaptureCommand>,
    metadata: CaptureMetadata,
    last_error: Arc<Mutex<Option<String>>>,
    join: Option<JoinHandle<()>>,
}

impl CaptureThread {
    pub fn spawn(display: Display, profile: VideoProfile, output: Output) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let keyframe = Arc::new(AtomicBool::new(true));
        let last_error = Arc::new(Mutex::new(None));
        let (commands, receiver) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<CaptureMetadata, String>>(1);
        let thread_stop = Arc::clone(&stop);
        let thread_keyframe = Arc::clone(&keyframe);
        let thread_error = Arc::clone(&last_error);
        let join = std::thread::Builder::new()
            .name("hive-capture".into())
            .spawn(move || {
                let mut active_profile = profile;
                // Keep encoder ids monotonic across capture-pipeline restarts
                // as well as profile switches so the viewer's reassembler and
                // decoder handoff never see an id reset mid-session.
                let next_id = Arc::new(AtomicU32::new(0));
                let mut session = match CaptureSession::new_with_next_id(
                    &display,
                    &active_profile,
                    Arc::clone(&output),
                    Arc::clone(&next_id),
                ) {
                    Ok(session) => session,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("{error:#}")));
                        return;
                    }
                };
                let metadata = CaptureMetadata {
                    display_name: display.name.clone(),
                    native_size: session.native_size(),
                    encoded_size: (session.width(), session.height()),
                    fps: session.fps(),
                    encoder: session.encoder_name().to_owned(),
                    software_encoding: session.software_encoding(),
                };
                if ready_tx.send(Ok(metadata)).is_err() {
                    return;
                }
                'capture: loop {
                    let mut restart = false;
                    let mut pending_profile: Option<PendingProfile> = None;
                    let mut profile_gate = PendingGate::default();
                    while !thread_stop.load(Ordering::Relaxed) {
                        // A size change is built on a helper thread while the old
                        // encoder keeps producing frames. Poll the builder between
                        // capture ticks and install it only once it is ready.
                        if let Some(pending) = pending_profile.as_mut() {
                            if let Some(result) = pending.build.try_finish() {
                                let pending = pending_profile.take().unwrap();
                                match result {
                                    Ok(encoder) => {
                                        // Install only if this generation was
                                        // not cancelled by a requester timeout;
                                        // a cancelled build is dropped with
                                        // `pending` at the end of this arm.
                                        if profile_gate.complete(pending.generation) {
                                            let first_frame_id = session.install_profile_encoder(
                                                pending.profile,
                                                pending.negotiated,
                                                encoder,
                                            );
                                            active_profile = pending.profile;
                                            *thread_error.lock().unwrap() = None;
                                            let _ = pending.reply.send(Ok(first_frame_id));
                                        }
                                    }
                                    Err(message) => {
                                        *thread_error.lock().unwrap() = Some(message.clone());
                                        crate::log(format!(
                                            "profile switch failed; keeping previous encoder: {message}"
                                        ));
                                        let _ = pending.reply.send(Err(message));
                                    }
                                }
                            }
                        }
                        loop {
                            match receiver.try_recv() {
                                Ok(CaptureCommand::CancelProfile { generation }) => {
                                    if profile_gate.cancel(generation) {
                                        pending_profile.take();
                                    }
                                }
                                Ok(CaptureCommand::SetProfile {
                                    profile,
                                    generation,
                                    reply,
                                }) => {
                                    if pending_profile.is_some() {
                                        let _ = reply.send(Err(
                                            "another video profile change is still in progress"
                                                .into(),
                                        ));
                                        continue;
                                    }
                                    match session.prepare_profile_switch(profile) {
                                        Ok(ProfileSwitch::InPlace) => {
                                            active_profile = profile;
                                            *thread_error.lock().unwrap() = None;
                                            let _ = reply.send(Ok(None));
                                        }
                                        Ok(ProfileSwitch::Rebuild(build)) => {
                                            let negotiated = build.negotiated();
                                            profile_gate.begin(generation);
                                            pending_profile = Some(PendingProfile {
                                                profile,
                                                generation,
                                                negotiated,
                                                build,
                                                reply,
                                            });
                                        }
                                        Err(error) => {
                                            let message = format!("{error:#}");
                                            *thread_error.lock().unwrap() = Some(message.clone());
                                            crate::log(format!(
                                                "profile switch failed; keeping previous encoder: {message}"
                                            ));
                                            let _ = reply.send(Err(message));
                                        }
                                    }
                                }
                                Ok(CaptureCommand::SetRate { fps, kbps }) => {
                                    session.set_rate(fps, kbps);
                                }
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => {
                                    thread_stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                            }
                        }
                        if restart || thread_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if thread_keyframe.swap(false, Ordering::AcqRel) {
                            session.request_keyframe();
                        }
                        if let Err(error) = session.tick(100) {
                            if let Some(pending) = pending_profile.take() {
                                let _ = pending.reply.send(Err(format!(
                                    "capture pipeline failed during profile switch: {error:#}"
                                )));
                            }
                            *thread_error.lock().unwrap() = Some(format!("{error:#}"));
                            crate::log(format!("capture session error; restarting: {error:#}"));
                            restart = true;
                            break;
                        }
                    }
                    if thread_stop.load(Ordering::Relaxed) {
                        break 'capture;
                    }
                    if !restart {
                        continue;
                    }

                    // A Desktop Duplication / encoder failure must not leave the
                    // Agent alive with a frozen picture while input keeps
                    // working. Drop the broken pipeline and recreate it with
                    // the last successfully applied profile.
                    drop(session);
                    loop {
                        std::thread::sleep(Duration::from_millis(250));
                        if thread_stop.load(Ordering::Relaxed) {
                            break 'capture;
                        }
                        match CaptureSession::new_with_next_id(
                            &display,
                            &active_profile,
                            Arc::clone(&output),
                            Arc::clone(&next_id),
                        ) {
                            Ok(next) => {
                                session = next;
                                *thread_error.lock().unwrap() = None;
                                break;
                            }
                            Err(error) => {
                                *thread_error.lock().unwrap() = Some(format!("{error:#}"));
                                crate::log(format!("capture restart failed: {error:#}"));
                            }
                        }
                    }
                }
            })
            .context("spawn desktop capture thread")?;

        let metadata = ready_rx
            .recv()
            .context("capture thread stopped during startup")?
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            stop,
            keyframe,
            commands,
            metadata,
            last_error,
            join: Some(join),
        })
    }

    pub fn metadata(&self) -> &CaptureMetadata {
        &self.metadata
    }

    pub fn set_profile(&self, profile: VideoProfile) -> Result<Option<u32>, String> {
        request_profile(&self.commands, profile)
    }

    pub fn request_keyframe(&self) {
        self.keyframe.store(true, Ordering::Release);
    }

    pub fn keyframe_callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        let keyframe = Arc::clone(&self.keyframe);
        Arc::new(move || keyframe.store(true, Ordering::Release))
    }

    pub fn profile_callback(
        &self,
    ) -> Arc<dyn Fn(VideoProfile) -> Result<Option<u32>, String> + Send + Sync> {
        let commands = self.commands.clone();
        Arc::new(move |profile| request_profile(&commands, profile))
    }

    pub fn rate_callback(&self) -> Arc<dyn Fn(u32, u32) + Send + Sync> {
        let commands = self.commands.clone();
        Arc::new(move |fps, kbps| {
            let _ = commands.send(CaptureCommand::SetRate { fps, kbps });
        })
    }

    pub fn error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }
}

fn request_profile(
    commands: &Sender<CaptureCommand>,
    profile: VideoProfile,
) -> Result<Option<u32>, String> {
    static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
    let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    let (reply, receiver) = mpsc::sync_channel(1);
    commands
        .send(CaptureCommand::SetProfile {
            profile,
            generation,
            reply,
        })
        .map_err(|_| "capture thread stopped".to_owned())?;
    match receiver.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => result,
        Err(_) => {
            // The builder may finish later; cancelling the generation
            // guarantees its result is discarded instead of installed
            // after the Host has already been told the switch failed.
            let _ = commands.send(CaptureCommand::CancelProfile { generation });
            Err("capture thread did not confirm the profile change".to_owned())
        }
    }
}

impl Drop for CaptureThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub struct DisplaySession {
    decoder: Decoder,
    /// One entry per visual slot; mirrored slots share the device and decoder
    /// but own distinct swap chains for independent window sizes.
    renderers: Vec<(usize, Renderer)>,
    /// Last decoded picture and the coded size it belongs to. `ResizeBuffers`
    /// clears the swap-chain back buffer, and a static desktop produces no new
    /// frames, so the renderer redraws this retained surface after a resize.
    last_frame: Option<(Decoded, (u32, u32))>,
    width: u32,
    height: u32,
    fps: u32,
    _mf: MfGuard,
    _com: ComGuard,
}

// SAFETY: DisplaySession is moved to one dedicated render thread immediately
// after construction and never accessed from two threads at once. The D3D11
// device is multithread-protected and the COM objects were created in an MTA.
unsafe impl Send for DisplaySession {}

impl DisplaySession {
    pub fn new(
        hwnd: HWND,
        client_size: (u32, u32),
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let renderer = Renderer::new(hwnd, client_size, false).context("create D3D11 renderer")?;
        Self::from_renderer(renderer, width, height, fps)
    }

    /// Finishes construction on the thread that will own the decoder. The
    /// swap chain (`Renderer`) must first be created on the HWND owner thread.
    pub fn from_renderer(renderer: Renderer, width: u32, height: u32, fps: u32) -> Result<Self> {
        Self::from_renderers(vec![(0, renderer)], width, height, fps)
    }

    /// Creates one decoder and one D3D11 device for several mirrored slots.
    /// Each entry is `(slot_id, renderer)`, where every renderer owns a swap
    /// chain created on the HWND owner thread.
    pub fn from_renderers(
        renderers: Vec<(usize, Renderer)>,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let first = renderers
            .first()
            .context("DisplaySession requires at least one render target")?;
        let device = first.1.device.clone();
        let com = ComGuard::init();
        let mf = MfGuard::startup().context("start Media Foundation")?;
        let decoder = Decoder::new(&device, false, width, height, fps)
            .context("create hardware H.264 decoder")?;
        Ok(Self {
            decoder,
            renderers,
            last_frame: None,
            width,
            height,
            fps,
            _mf: mf,
            _com: com,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Clones the multithread-protected D3D11 device so a replacement decoder
    /// can be prepared on a helper thread while the old stream keeps drawing.
    pub fn device(&self) -> windows::Win32::Graphics::Direct3D11::ID3D11Device {
        self.renderers[0].1.device.clone()
    }

    /// Installs a decoder created in advance by the render loop's preparation
    /// thread. The swap chain and last presented picture stay untouched.
    pub fn install_decoder(&mut self, decoder: Decoder, width: u32, height: u32, fps: u32) {
        self.decoder = decoder;
        self.width = width;
        self.height = height;
        self.fps = fps;
    }

    pub fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        let mut resized = false;
        for (_, renderer) in &mut self.renderers {
            if (size.0 != 0 && size.1 != 0) && renderer.size() != size {
                renderer.resize(size)?;
                resized = true;
            }
        }
        if resized {
            if let Some((decoded, video)) = self.last_frame.take() {
                let mut result = Ok(());
                for (_, renderer) in &mut self.renderers {
                    if let Err(error) = renderer.draw(&decoded, video) {
                        result = Err(error);
                        break;
                    }
                }
                self.last_frame = Some((decoded, video));
                result?;
            }
        }
        Ok(())
    }

    pub fn resize_target(&mut self, target: usize, size: (u32, u32)) -> Result<()> {
        let Some((_, renderer)) = self.renderers.iter_mut().find(|(slot, _)| *slot == target)
        else {
            return Ok(());
        };
        if size.0 == 0 || size.1 == 0 || renderer.size() == size {
            return Ok(());
        }
        renderer.resize(size)?;
        if let Some((decoded, video)) = self.last_frame.as_ref() {
            if let Some((_, renderer)) = self.renderers.iter_mut().find(|(slot, _)| *slot == target)
            {
                renderer.draw(decoded, *video)?;
            }
        }
        Ok(())
    }

    /// Decodes one access unit without presenting it yet. The render loop
    /// decodes a whole batch and then presents only the newest picture, like
    /// uulan, instead of doing one swap-chain Present per queued frame.
    pub fn decode(&mut self, data: &[u8], frame_id: u32) -> Result<Option<Decoded>> {
        self.decoder.decode(data, frame_id)
    }

    /// Presents a decoded picture on every mirrored slot and retains it for
    /// redraws after a swap-chain resize while the remote screen is static.
    pub fn draw_decoded(&mut self, decoded: Decoded) -> Result<()> {
        let video = (self.width, self.height);
        for (_, renderer) in &mut self.renderers {
            renderer.draw(&decoded, video)?;
        }
        self.last_frame = Some((decoded, video));
        Ok(())
    }

    pub fn decode_and_draw(&mut self, data: &[u8], frame_id: u32) -> Result<bool> {
        let Some(decoded) = self.decode(data, frame_id)? else {
            return Ok(false);
        };
        self.draw_decoded(decoded)?;
        Ok(true)
    }

    /// Rebuilds only the H.264 decoder for a negotiated stream-size change.
    /// The existing D3D11 device and swap chain are kept, so switching quality
    /// does not tear down the video window or present a black frame.
    pub fn reconfigure(&mut self, width: u32, height: u32, fps: u32) -> Result<()> {
        let decoder = Decoder::new(&self.renderers[0].1.device, false, width, height, fps)
            .context("create replacement hardware H.264 decoder")?;
        self.decoder = decoder;
        self.width = width;
        self.height = height;
        self.fps = fps;
        Ok(())
    }

    /// Drops reference pictures queued in the decoder after a gap.
    pub fn flush(&mut self) {
        self.decoder.flush();
    }
}

/// Probes the real Windows capture/encode/decode path without creating a display window.
pub struct MediaProbe {
    pub display_name: String,
    pub native_size: (u32, u32),
    pub encoded_size: (u32, u32),
    pub fps: u32,
    pub encoder: String,
    pub software_encoding: bool,
    pub encoded_bytes: usize,
    pub keyframe: bool,
    pub decoded: bool,
}

pub fn probe(display_id: u32, profile: &VideoProfile) -> Result<MediaProbe> {
    let displays = crate::displays::all();
    let display = crate::displays::choose(&displays, display_id)
        .context("no Desktop Duplication output is available")?;
    let captured = Arc::new(Mutex::new(None::<Encoded>));
    let sink = captured.clone();
    let output: Output = Arc::new(move |encoded| {
        *sink.lock().unwrap() = Some(encoded);
    });
    let mut session = CaptureSession::new(&display, profile, output)?;
    let mut sent_at = None;
    for _ in 0..200 {
        if let Some(timestamp) = session.tick(100)? {
            sent_at = Some(timestamp);
        }
        if captured.lock().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let encoded = captured
        .lock()
        .unwrap()
        .take()
        .context("capture produced no encoded frame within the probe timeout")?;
    if sent_at.is_none() {
        bail!("capture reported no submitted picture");
    }
    let mut decoder = Decoder::new(
        &session.capture_device(),
        false,
        session.width(),
        session.height(),
        session.fps(),
    )
    .context("create decoder for encoded probe frame")?;
    let decoded = decoder.decode(&encoded.data, encoded.id)?.is_some();
    Ok(MediaProbe {
        display_name: display.name,
        native_size: session.native_size(),
        encoded_size: (session.width(), session.height()),
        fps: session.fps(),
        encoder: session.encoder_name().to_owned(),
        software_encoding: session.software_encoding(),
        encoded_bytes: encoded.data.len(),
        keyframe: encoded.key,
        decoded,
    })
}

#[cfg(test)]
mod pending_gate_tests {
    use super::PendingGate;

    #[test]
    fn cancelled_generations_cannot_install() {
        let mut gate = PendingGate::default();
        gate.begin(7);
        assert!(gate.cancel(7));
        assert!(!gate.complete(7), "a timed-out build must be discarded");
        assert!(!gate.cancel(7), "double cancel is a no-op");
    }

    #[test]
    fn current_generation_installs_exactly_once() {
        let mut gate = PendingGate::default();
        gate.begin(3);
        assert!(!gate.cancel(4), "foreign generation cannot cancel");
        assert!(gate.complete(3));
        assert!(!gate.complete(3), "completion is one-shot");
        assert!(!gate.complete(0));
    }
}
