use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use hive_protocol::input::InputEvent;
use hive_protocol::sink::{SinkSelection, SinkStatus};
use hive_protocol::video::{negotiate, DisplayMode, NegotiatedVideo, VideoProfile};
use hive_protocol::{AgentId, SessionId};
use hive_session::gate::{GateAction, InputGate, InputMode};
use hive_session::lease::{MachineRoleError, MachineRoleLock, RoleGuard};
use hive_session::policy::{DeviceGroup, GroupId, HostPolicy, Layout, PolicyError, TargetSelector};
use hive_video::AssembledFrame;
use thiserror::Error;
use tokio::net::ToSocketAddrs;

use crate::client::{AgentClient, ClientError, FrameSink, MouseSender};

/// Fixed sampling cadence for mouse motion: 125 Hz. A gaming mouse can emit
/// WM_MOUSEMOVE hundreds of times per second; forwarding every event floods
/// the Agent's UDP receive buffer and replays stale positions late. Sampling
/// the newest position at a fixed cadence keeps the queue empty, matching
/// uulan's UDP "newest wins" behaviour while bounding packet rate.
const MOUSE_SEND_INTERVAL: Duration = Duration::from_millis(8);

/// Shared fast path for mouse motion. HostPool updates it whenever the input
/// gate's armed targets/readiness change; the Console UI and low-level hook
/// feed motion into a latest-wins slot and a fixed-rate pump sends only the
/// newest position over each armed Agent's UDP input socket.
#[derive(Clone)]
pub struct MouseRoute {
    shared: Arc<MouseRouteShared>,
}

struct MouseRouteShared {
    state: Mutex<MouseRouteState>,
    wake: Condvar,
}

#[derive(Default)]
struct MouseRouteState {
    ready: bool,
    targets: Vec<MouseSender>,
    pending: PendingMotion,
}

/// Coalesces motion until the next pump tick. Absolute positions supersede
/// every earlier pending sample; relative deltas that arrive after an
/// absolute position are kept and accumulated.
#[derive(Default, Debug, PartialEq, Eq)]
struct PendingMotion {
    absolute: Option<(u16, u16)>,
    relative: (i32, i32),
}

impl PendingMotion {
    fn push(&mut self, event: &InputEvent) -> bool {
        match event {
            InputEvent::MouseAbsolute { x, y } => {
                self.absolute = Some((*x, *y));
                self.relative = (0, 0);
                true
            }
            InputEvent::MouseRelative { dx, dy } => {
                self.relative.0 = self.relative.0.saturating_add(i32::from(*dx));
                self.relative.1 = self.relative.1.saturating_add(i32::from(*dy));
                true
            }
            _ => false,
        }
    }

    fn has_motion(&self) -> bool {
        self.absolute.is_some() || self.relative != (0, 0)
    }

    fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

impl MouseRoute {
    pub fn new() -> Self {
        hive_protocol::timing::ensure_high_resolution_timer();
        let shared = Arc::new(MouseRouteShared {
            state: Mutex::new(MouseRouteState::default()),
            wake: Condvar::new(),
        });
        let weak = Arc::downgrade(&shared);
        let _ = std::thread::Builder::new()
            .name("hive-mouse-route".into())
            .spawn(move || run_mouse_route(weak));
        Self { shared }
    }

    /// Queue mouse motion. Returns false when input is not armed or the event
    /// is not motion. The newest absolute position is sent by the pump.
    pub fn send(&self, event: &InputEvent) -> bool {
        let mut state = self.shared.state.lock().unwrap();
        if !state.ready || state.targets.is_empty() {
            return false;
        }
        // A high-polling-rate mouse calls this from the UI/hook thread
        // hundreds or thousands of times per second. Only wake the pump when
        // it was idle; while a sample is already pending the pump is either
        // running or waiting for its next fixed-cadence deadline, so waking it
        // on every overwrite adds scheduler jitter without reducing latency.
        let was_idle = !state.pending.has_motion();
        if !state.pending.push(event) {
            return false;
        }
        drop(state);
        if was_idle {
            self.shared.wake.notify_one();
        }
        true
    }

    /// Send buffered motion immediately. Called before discrete button events
    /// so the Agent pointer is already at the click position.
    pub fn flush(&self) {
        let (targets, motion) = {
            let mut state = self.shared.state.lock().unwrap();
            if !state.ready || state.targets.is_empty() || !state.pending.has_motion() {
                state.pending.clear();
                return;
            }
            (state.targets.clone(), state.pending.take())
        };
        send_motion(&targets, motion);
    }

    fn update(&self, ready: bool, targets: Vec<MouseSender>) {
        let mut state = self.shared.state.lock().unwrap();
        let targets_changed = state.targets.len() != targets.len()
            || state
                .targets
                .iter()
                .zip(targets.iter())
                .any(|(old, new)| !old.ptr_eq(new));
        state.ready = ready;
        state.targets = targets;
        if !state.ready || targets_changed {
            state.pending.clear();
        }
        drop(state);
        self.shared.wake.notify_one();
    }
}

impl Default for MouseRoute {
    fn default() -> Self {
        Self::new()
    }
}

fn run_mouse_route(weak: Weak<MouseRouteShared>) {
    let mut next_send = Instant::now();
    loop {
        let Some(shared) = weak.upgrade() else {
            break;
        };
        let (targets, motion) = {
            let mut state = shared.state.lock().unwrap();
            loop {
                if weak.strong_count() <= 1 {
                    return;
                }
                if state.ready && !state.targets.is_empty() && state.pending.has_motion() {
                    let now = Instant::now();
                    if now >= next_send {
                        break (state.targets.clone(), state.pending.take());
                    }
                    let wait = next_send.saturating_duration_since(now);
                    state = shared.wake.wait_timeout(state, wait).unwrap().0;
                } else {
                    state = shared
                        .wake
                        .wait_timeout(state, Duration::from_millis(50))
                        .unwrap()
                        .0;
                }
            }
        };
        send_motion(&targets, motion);
        next_send = Instant::now() + MOUSE_SEND_INTERVAL;
    }
}

fn send_motion(targets: &[MouseSender], motion: PendingMotion) {
    if let Some((x, y)) = motion.absolute {
        let event = InputEvent::MouseAbsolute { x, y };
        for target in targets {
            target.send(&event);
        }
    }
    let (mut dx, mut dy) = motion.relative;
    while dx != 0 || dy != 0 {
        let sx = dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let sy = dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        dx -= i32::from(sx);
        dy -= i32::from(sy);
        let event = InputEvent::MouseRelative { dx: sx, dy: sy };
        for target in targets {
            target.send(&event);
        }
    }
}

#[derive(Debug, Error)]
pub enum PoolError {
    #[error(transparent)]
    Policy(#[from] PolicyError),
    #[error(transparent)]
    Gate(#[from] hive_session::gate::GateError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    MachineRole(#[from] MachineRoleError),
    #[error("unknown connected session")]
    UnknownSession,
}

/// Stream-boundary lifecycle emitted around an Agent profile renegotiation.
/// `Begin` lets the viewer prepare for the target size while old frames keep
/// playing; `Applied` supplies the replacement encoder's exact first frame id,
/// and the viewer swaps decoders only when that stream's keyframe arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamSwitch {
    Begin {
        negotiated: NegotiatedVideo,
    },
    Applied {
        negotiated: NegotiatedVideo,
        first_frame_id: Option<u32>,
    },
    Cancelled,
}

pub type StreamSwitchHook = Arc<dyn Fn(SessionId, StreamSwitch) + Send + Sync>;

struct SessionHandle {
    agent_id: AgentId,
    label: String,
    display: DisplayMode,
    client: AgentClient,
    desired_profile: VideoProfile,
    negotiated_video: NegotiatedVideo,
    stream_generation: u64,
}

pub struct HostPool {
    policy: HostPolicy,
    gate: InputGate,
    sessions: BTreeMap<SessionId, SessionHandle>,
    video_profile_override: Option<VideoProfile>,
    video_sink: Option<Arc<dyn Fn(SessionId, AssembledFrame) + Send + Sync>>,
    stream_switch: Option<StreamSwitchHook>,
    mouse_route: MouseRoute,
    machine_role: Option<Arc<dyn MachineRoleLock>>,
    host_role_guard: Option<RoleGuard>,
}

impl HostPool {
    pub fn new() -> Self {
        Self {
            policy: HostPolicy::new(),
            gate: InputGate::new(),
            sessions: BTreeMap::new(),
            video_profile_override: None,
            video_sink: None,
            stream_switch: None,
            mouse_route: MouseRoute::new(),
            machine_role: None,
            host_role_guard: None,
        }
    }

    pub fn with_machine_role(mut self, role: Arc<dyn MachineRoleLock>) -> Self {
        self.machine_role = Some(role);
        self
    }

    /// Delivers complete decoded-size frames directly to the viewer queues
    /// from the AgentClient UDP task. This bypasses the backend control loop
    /// (connect/clipboard/sink RPCs), which otherwise batches video when a
    /// control request is awaiting a TCP response.
    pub fn with_video_sink(
        mut self,
        sink: Arc<dyn Fn(SessionId, AssembledFrame) + Send + Sync>,
    ) -> Self {
        self.video_sink = Some(sink);
        self
    }

    pub fn with_stream_switch_hook(mut self, hook: StreamSwitchHook) -> Self {
        self.stream_switch = Some(hook);
        self
    }

    pub fn with_mouse_route(mut self, route: MouseRoute) -> Self {
        self.mouse_route = route;
        self
    }

    pub fn policy(&self) -> &HostPolicy {
        &self.policy
    }

    pub fn session_ids(&self) -> Vec<SessionId> {
        self.sessions.keys().copied().collect()
    }

    pub async fn connect(
        &mut self,
        label: String,
        address: impl ToSocketAddrs,
        password: &str,
    ) -> Result<SessionId, PoolError> {
        self.connect_inner(label, address, password, false).await
    }

    pub async fn connect_force(
        &mut self,
        label: String,
        address: impl ToSocketAddrs,
        password: &str,
    ) -> Result<SessionId, PoolError> {
        self.connect_inner(label, address, password, true).await
    }

    async fn connect_inner(
        &mut self,
        label: String,
        address: impl ToSocketAddrs,
        password: &str,
        force: bool,
    ) -> Result<SessionId, PoolError> {
        let connected = self.policy.ordered_sessions().len();
        let needed = connected + 1;
        if needed > self.policy.layout().capacity() {
            // A single stream should fill the console. Grow the layout before
            // admitting another session so a default 1-tile console can still
            // connect the next Agent without requiring a manual layout change.
            let expanded = if needed <= Layout::One.capacity() {
                Layout::One
            } else if needed <= Layout::Four.capacity() {
                Layout::Four
            } else if needed <= Layout::Nine.capacity() {
                Layout::Nine
            } else {
                return Err(PolicyError::LayoutFull {
                    capacity: Layout::Nine.capacity(),
                }
                .into());
            };
            self.policy.set_layout(expanded)?;
        }
        if self.sessions.is_empty() && self.host_role_guard.is_none() {
            if let Some(role) = &self.machine_role {
                self.host_role_guard = Some(role.acquire_host()?);
            }
        }
        let result = self
            .connect_after_host_role(label, address, password, force)
            .await;
        if result.is_err() && self.sessions.is_empty() {
            self.host_role_guard = None;
        }
        result
    }

    async fn connect_after_host_role(
        &mut self,
        label: String,
        address: impl ToSocketAddrs,
        password: &str,
        force: bool,
    ) -> Result<SessionId, PoolError> {
        let session_id = SessionId::new();
        let video_sink = self.video_sink.clone().map(|sink| {
            Arc::new(move |frame: AssembledFrame| sink(session_id, frame)) as FrameSink
        });
        let mut client = if force {
            match video_sink {
                Some(sink) => AgentClient::connect_force_with_sink(address, password, sink).await?,
                None => AgentClient::connect_force(address, password).await?,
            }
        } else {
            match video_sink {
                Some(sink) => AgentClient::connect_with_sink(address, password, sink).await?,
                None => AgentClient::connect(address, password).await?,
            }
        };
        let agent_id = AgentId(client.agent_id());
        let display = client.display();
        self.policy
            .add_session(session_id, agent_id, label.clone(), display)?;
        let desired_profile = self.desired_video_profile(session_id)?;
        let negotiated_video = match client.set_video_profile(desired_profile).await {
            Ok(applied) => applied.negotiated,
            Err(error) => {
                let _ = self.policy.remove_session(session_id);
                return Err(error.into());
            }
        };
        self.sessions.insert(
            session_id,
            SessionHandle {
                agent_id,
                label,
                display,
                client,
                desired_profile,
                negotiated_video,
                stream_generation: 0,
            },
        );
        // A new grid member no longer changes the quality target: all
        // layouts share the console-selected quality preset.
        if let Err(error) = self.sync_video_profiles().await {
            self.sessions.remove(&session_id);
            let _ = self.policy.remove_session(session_id);
            return Err(error);
        }
        if let Err(error) = self.apply_current_plan().await {
            self.sessions.remove(&session_id);
            let _ = self.policy.remove_session(session_id);
            return Err(error);
        }
        Ok(session_id)
    }

    pub async fn disconnect(&mut self, session_id: SessionId) -> Result<(), PoolError> {
        let Some(mut handle) = self.sessions.remove(&session_id) else {
            return Err(PoolError::UnknownSession);
        };
        // A dead or half-open viewer must not block the UI while it is being
        // removed; closing the socket releases the Agent-side lease regardless.
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            handle.client.release_all(),
        )
        .await;
        // Notify the Agent that this was a deliberate disconnect so it drops
        // the lease immediately instead of reserving it for 5 seconds and
        // rejecting an immediate reconnect as Occupied.
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            handle.client.release_lease(),
        )
        .await;
        drop(handle);
        self.policy.remove_session(session_id)?;
        let result = self.apply_current_plan().await;
        // Fewer remote streams can move back up to a sharper profile. A
        // renegotiation failure must not keep an already removed session in
        // the UI, so apply the disconnect result and keep the best effort.
        let _ = self.sync_video_profiles().await;
        if self.sessions.is_empty() {
            self.host_role_guard = None;
        }
        result
    }

    pub async fn set_layout(&mut self, layout: Layout) -> Result<(), PoolError> {
        self.policy.set_layout(layout)?;
        self.sync_video_profiles().await?;
        self.apply_current_plan().await
    }

    pub async fn focus(&mut self, session_id: SessionId) -> Result<(), PoolError> {
        self.policy.focus(session_id)?;
        self.apply_current_plan().await
    }

    pub async fn zoom(&mut self, session_id: SessionId) -> Result<(), PoolError> {
        self.policy.zoom(session_id)?;
        self.sync_video_profiles().await
    }

    pub async fn refresh_video_profiles(&mut self) -> Result<(), PoolError> {
        self.sync_video_profiles().await
    }
    pub async fn clear_zoom(&mut self) -> Result<(), PoolError> {
        self.policy.clear_zoom();
        self.sync_video_profiles().await
    }

    pub async fn set_mode(
        &mut self,
        mode: InputMode,
        selector: TargetSelector,
    ) -> Result<(), PoolError> {
        self.policy.set_mode(mode, selector)?;
        self.apply_current_plan().await
    }

    pub fn create_group(&mut self, name: &str) -> Result<GroupId, PolicyError> {
        self.policy.create_group(name)
    }
    pub fn groups(&self) -> Vec<DeviceGroup> {
        self.policy.groups()
    }

    pub async fn set_group_members(
        &mut self,
        group_id: GroupId,
        members: BTreeSet<AgentId>,
    ) -> Result<(), PoolError> {
        self.policy.set_group_members(group_id, members)?;
        self.apply_current_plan().await
    }

    pub async fn delete_group(&mut self, group_id: GroupId) -> Result<(), PoolError> {
        self.policy.delete_group(group_id)?;
        self.apply_current_plan().await
    }

    pub async fn update_display(
        &mut self,
        session_id: SessionId,
        display: DisplayMode,
    ) -> Result<(), PoolError> {
        self.policy.update_display(session_id, display)?;
        if let Some(handle) = self.sessions.get_mut(&session_id) {
            handle.display = display;
        }
        self.apply_current_plan().await
    }

    pub fn video_profile_for(&self, session_id: SessionId) -> Result<VideoProfile, PolicyError> {
        self.desired_video_profile(session_id)
    }

    pub async fn set_video_profile_override(
        &mut self,
        profile: Option<VideoProfile>,
    ) -> Result<(), PoolError> {
        let previous = self.video_profile_override;
        self.video_profile_override = profile;
        match self.sync_video_profiles().await {
            Ok(()) => Ok(()),
            Err(error) => {
                // Keep the Host's explicit selection consistent with what was
                // actually acknowledged by the Agent(s). Best-effort restore
                // streams already switched before a later session failed.
                self.video_profile_override = previous;
                let _ = self.sync_video_profiles().await;
                Err(error)
            }
        }
    }

    fn desired_video_profile(&self, session_id: SessionId) -> Result<VideoProfile, PolicyError> {
        // Validates that the session exists before applying the unified
        // default. The console always selects one of the five shared quality
        // presets through the override; without one, every layout falls back
        // to the same standard profile instead of a layout-specific grid tier.
        let _automatic = self.policy.video_profile_for(session_id)?;
        Ok(self
            .video_profile_override
            .unwrap_or_else(VideoProfile::standard))
    }

    pub fn negotiated_video(&self, session_id: SessionId) -> Option<NegotiatedVideo> {
        self.sessions
            .get(&session_id)
            .map(|handle| handle.negotiated_video)
    }

    pub fn stream_generation(&self, session_id: SessionId) -> Option<u64> {
        self.sessions
            .get(&session_id)
            .map(|handle| handle.stream_generation)
    }

    pub fn agent_id(&self, session_id: SessionId) -> Option<AgentId> {
        self.sessions.get(&session_id).map(|handle| handle.agent_id)
    }

    pub fn label(&self, session_id: SessionId) -> Option<&str> {
        self.sessions
            .get(&session_id)
            .map(|handle| handle.label.as_str())
    }

    pub async fn dispatch_input(&mut self, event: &InputEvent) -> Result<(), PoolError> {
        let actions = self.gate.input(event.clone());
        for action in actions {
            match action {
                GateAction::Send { session, event } => {
                    let Some(handle) = self.sessions.get_mut(&session) else {
                        self.fail_safe_pause().await;
                        return Err(PoolError::UnknownSession);
                    };
                    if let Err(error) = handle.client.send_input(&event).await {
                        self.fail_safe_pause().await;
                        return Err(error.into());
                    }
                }
                GateAction::Release { .. } | GateAction::Drop { .. } => {}
            }
        }
        self.refresh_mouse_route();
        Ok(())
    }

    pub fn drain_keyframe_requests(&self) -> Vec<SessionId> {
        self.sessions
            .iter()
            .filter_map(|(session, handle)| {
                handle.client.take_keyframe_request().then_some(*session)
            })
            .collect()
    }

    pub fn drain_video(&mut self) -> Vec<(SessionId, AssembledFrame)> {
        let mut frames = Vec::new();
        for (session_id, handle) in &mut self.sessions {
            while let Some(frame) = handle.client.try_recv_video() {
                frames.push((*session_id, frame));
            }
        }
        frames
    }
    pub async fn get_clipboard(
        &mut self,
        session_id: SessionId,
    ) -> Result<(u32, Option<String>), PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        Ok(handle.client.get_clipboard().await?)
    }

    pub async fn get_clipboard_sequence(
        &mut self,
        session_id: SessionId,
    ) -> Result<u32, PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        Ok(handle.client.get_clipboard_sequence().await?)
    }
    pub async fn set_clipboard(
        &mut self,
        session_id: SessionId,
        text: String,
    ) -> Result<u32, PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        Ok(handle.client.set_clipboard(text).await?)
    }
    pub async fn display_modes(
        &mut self,
        session_id: SessionId,
    ) -> Result<(DisplayMode, Vec<DisplayMode>), PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        Ok(handle.client.display_modes().await?)
    }

    pub async fn set_display_mode(
        &mut self,
        session_id: SessionId,
        mode: DisplayMode,
    ) -> Result<(DisplayMode, DisplayMode, u32), PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        let result = handle.client.set_display_mode(mode).await?;
        self.update_display(session_id, result.1).await?;
        self.reapply_video_profile(session_id).await?;
        Ok(result)
    }

    pub async fn confirm_display_mode(&mut self, session_id: SessionId) -> Result<(), PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        Ok(handle.client.confirm_display_mode().await?)
    }

    pub async fn rollback_display_mode(
        &mut self,
        session_id: SessionId,
    ) -> Result<DisplayMode, PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        let current = handle.client.rollback_display_mode().await?;
        self.update_display(session_id, current).await?;
        self.reapply_video_profile(session_id).await?;
        Ok(current)
    }
    pub async fn request_keyframe(&mut self, session_id: SessionId) -> Result<(), PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        Ok(handle.client.request_keyframe().await?)
    }

    pub async fn set_sink(
        &mut self,
        session_id: SessionId,
        selection: SinkSelection,
    ) -> Result<SinkStatus, PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        Ok(handle.client.set_sink(selection).await?)
    }
    pub async fn sink_status(&mut self, session_id: SessionId) -> Result<SinkStatus, PoolError> {
        let handle = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?;
        Ok(handle.client.sink_status().await?)
    }
    pub async fn sync(&mut self) -> Result<(), PoolError> {
        for handle in self.sessions.values_mut() {
            handle.client.sync().await?;
        }
        Ok(())
    }
    pub async fn release_all(&mut self) -> Result<(), PoolError> {
        let _ = self.gate.input(InputEvent::ReleaseAll);
        // Best effort across every session: a dead or slow Agent must not
        // prevent the remaining Agents from releasing held input, or a
        // remote machine can be left with a stuck key/button.
        let mut first_error: Option<PoolError> = None;
        for handle in self.sessions.values_mut() {
            if let Err(error) = handle.client.release_all().await {
                if first_error.is_none() {
                    first_error = Some(error.into());
                }
            }
        }
        self.refresh_mouse_route();
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Best-effort graceful lease release for every session, used when the
    /// console window closes. Writes are sequential but each is bounded; the
    /// connection is then dropped, preserving TCP ordering so the Agent sees
    /// `ReleaseLease` before EOF and does not impose its 5s reconnect grace.
    pub async fn release_leases(&mut self) -> Result<(), PoolError> {
        let mut first_error: Option<PoolError> = None;
        // Phase 1: write every ReleaseLease frame first, so one slow/dead
        // Agent cannot delay notifying the rest.
        let mut pending: Vec<(SessionId, u32)> = Vec::new();
        for (session, handle) in self.sessions.iter_mut() {
            let result = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                handle.client.send_release_lease(),
            )
            .await;
            match result {
                Ok(Ok(request_id)) => pending.push((*session, request_id)),
                Ok(Err(error)) => {
                    if first_error.is_none() {
                        first_error = Some(error.into());
                    }
                }
                Err(_) => {
                    if first_error.is_none() {
                        first_error = Some(PoolError::Client(ClientError::TimedOut));
                    }
                }
            }
        }
        // Phase 2: wait for confirmations (bounded). A new console opening
        // right after the old one closes must not race an unreleased lease.
        for (session, request_id) in pending {
            let Some(handle) = self.sessions.get_mut(&session) else {
                continue;
            };
            let result = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                handle.client.wait_release_ack(request_id),
            )
            .await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    if first_error.is_none() {
                        first_error = Some(error.into());
                    }
                }
                Err(_) => {
                    if first_error.is_none() {
                        first_error = Some(PoolError::Client(ClientError::TimedOut));
                    }
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub fn input_gate(&self) -> &InputGate {
        &self.gate
    }

    async fn reapply_video_profile(&mut self, session_id: SessionId) -> Result<(), PoolError> {
        let desired = self.desired_video_profile(session_id)?;
        let display = self
            .sessions
            .get(&session_id)
            .ok_or(PoolError::UnknownSession)?
            .display;
        let hook = self.stream_switch.clone();
        if let Some(hook) = &hook {
            if let Ok(negotiated) = negotiate(&desired, &display) {
                hook(session_id, StreamSwitch::Begin { negotiated });
            }
        }
        let result = self
            .sessions
            .get_mut(&session_id)
            .ok_or(PoolError::UnknownSession)?
            .client
            .set_video_profile(desired)
            .await;
        match result {
            Ok(applied) => {
                let handle = self.sessions.get_mut(&session_id).unwrap();
                handle.desired_profile = desired;
                handle.negotiated_video = applied.negotiated;
                handle.stream_generation = handle.stream_generation.wrapping_add(1);
                if let Some(hook) = &hook {
                    hook(
                        session_id,
                        StreamSwitch::Applied {
                            negotiated: applied.negotiated,
                            first_frame_id: applied.first_frame_id,
                        },
                    );
                }
                Ok(())
            }
            Err(error) => {
                if let Some(hook) = &hook {
                    hook(session_id, StreamSwitch::Cancelled);
                }
                Err(error.into())
            }
        }
    }

    async fn sync_video_profiles(&mut self) -> Result<(), PoolError> {
        let mut first_error: Option<PoolError> = None;
        let ids: Vec<SessionId> = self.sessions.keys().copied().collect();
        let hook = self.stream_switch.clone();
        for session_id in ids {
            let desired = self.desired_video_profile(session_id)?;
            if self.sessions.get(&session_id).unwrap().desired_profile == desired {
                continue;
            }
            let display = self.sessions.get(&session_id).unwrap().display;
            if let Some(hook) = &hook {
                if let Ok(negotiated) = negotiate(&desired, &display) {
                    hook(session_id, StreamSwitch::Begin { negotiated });
                }
            }
            let result = self
                .sessions
                .get_mut(&session_id)
                .unwrap()
                .client
                .set_video_profile(desired)
                .await;
            match result {
                Ok(applied) => {
                    let handle = self.sessions.get_mut(&session_id).unwrap();
                    handle.desired_profile = desired;
                    handle.negotiated_video = applied.negotiated;
                    handle.stream_generation = handle.stream_generation.wrapping_add(1);
                    if let Some(hook) = &hook {
                        hook(
                            session_id,
                            StreamSwitch::Applied {
                                negotiated: applied.negotiated,
                                first_frame_id: applied.first_frame_id,
                            },
                        );
                    }
                }
                Err(error) => {
                    if let Some(hook) = &hook {
                        hook(session_id, StreamSwitch::Cancelled);
                    }
                    // Continue with the remaining sessions so one dead Agent
                    // does not leave the rest on stale profiles.
                    if first_error.is_none() {
                        first_error = Some(error.into());
                    }
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn apply_current_plan(&mut self) -> Result<(), PoolError> {
        let plan = self.policy.current_input_plan()?;
        let available: BTreeSet<SessionId> = self.sessions.keys().copied().collect();
        let actions = self.gate.set_plan(plan, &available)?;
        // Disable direct mouse motion before awaiting release confirmations.
        self.refresh_mouse_route();
        // Keep releasing the remaining sessions after a failure; only
        // sessions that confirmed are marked input-safe, and the gate stays
        // in the waiting-safe state (dropping new input) while any failed
        // session remains unconfirmed.
        let mut first_error: Option<PoolError> = None;
        for action in actions {
            if let GateAction::Release { session, .. } = action {
                let Some(handle) = self.sessions.get_mut(&session) else {
                    if first_error.is_none() {
                        first_error = Some(PoolError::UnknownSession);
                    }
                    continue;
                };
                match handle.client.release_all().await {
                    Ok(()) => {
                        self.gate.input_safe(session);
                    }
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error.into());
                        }
                    }
                }
            }
        }
        self.refresh_mouse_route();
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn refresh_mouse_route(&self) {
        let ready = self.gate.is_ready();
        let targets = if ready {
            self.gate
                .plan()
                .targets
                .iter()
                .filter_map(|session| {
                    self.sessions
                        .get(session)
                        .map(|handle| handle.client.mouse_sender())
                })
                .collect()
        } else {
            Vec::new()
        };
        self.mouse_route.update(ready, targets);
    }

    async fn fail_safe_pause(&mut self) {
        let _ = self
            .policy
            .set_mode(InputMode::Paused, TargetSelector::AllConnected);
        let _ = self.apply_current_plan().await;
    }
}

impl Default for HostPool {
    fn default() -> Self {
        Self::new()
    }
}
