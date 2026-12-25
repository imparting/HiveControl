use hive_protocol::control::ControlReject;
use hive_protocol::input::InputEvent;
use hive_protocol::sink::{SinkSelection, SinkStatus};
use hive_protocol::video::{DisplayMode, VideoProfile};
use hive_protocol::{AgentId, SessionId};
use hive_session::gate::InputMode;
use hive_session::policy::{GroupId, Layout, TargetSelector};
use hive_transport::client::ClientError;
use hive_transport::host::{HostPool, MouseRoute, PoolError, StreamSwitch};

use crate::render::VideoHub;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

pub type CommandSender = mpsc::UnboundedSender<ConsoleCommand>;
pub type EventReceiver = mpsc::UnboundedReceiver<ConsoleEvent>;

#[derive(Debug, Clone)]
pub struct ConnectRequest {
    pub address: String,
    pub password: String,
    /// Name shown on the controlled machine itself.
    pub label: String,
    /// Stable Agent id from discovery, used to bind workbench slots even when
    /// the remote machine is renamed or changes address.
    pub agent_id: Option<AgentId>,
}

/// One visual slot of a console launch. Multiple slots may reference the same
/// entry in `ConsoleLaunch::sessions`; that creates mirrored views from one
/// real Agent connection.
#[derive(Debug, Clone)]
pub struct LaunchSlot {
    pub label: String,
    pub note: Option<String>,
    pub session_index: Option<usize>,
}

/// Full description of one console/workbench window. `sessions` contains the
/// unique Agent connections; `slots` contains the visual grid in layout order.
#[derive(Debug, Clone)]
pub struct ConsoleLaunch {
    pub title: String,
    pub layout: Layout,
    pub sessions: Vec<ConnectRequest>,
    pub slots: Vec<LaunchSlot>,
    pub keep_disconnected_slots: bool,
}

impl ConsoleLaunch {
    pub fn single(request: ConnectRequest) -> Self {
        let label = request.label.clone();
        Self {
            title: "HiveControl 控制台".into(),
            layout: Layout::One,
            sessions: vec![request],
            slots: vec![LaunchSlot {
                label,
                note: None,
                session_index: Some(0),
            }],
            keep_disconnected_slots: false,
        }
    }
}

#[derive(Debug)]
pub enum ConsoleCommand {
    Connect(ConnectRequest),
    ForceConnect(ConnectRequest),
    Disconnect(SessionId),
    Shutdown,
    SetLayout(Layout),
    Focus(SessionId),
    Zoom(Option<SessionId>),
    SetMode {
        mode: InputMode,
        selector: TargetSelector,
    },
    DispatchInput(InputEvent),
    ReleaseAll,
    AlignDisplays,
    ConfirmAlignment,
    RollbackAlignment,
    CreateGroup,
    AddToGroup {
        group: GroupId,
        session: SessionId,
    },
    RemoveFromGroup {
        group: GroupId,
        session: SessionId,
    },
    SetSink {
        session: SessionId,
        selection: SinkSelection,
    },
    SetVideoProfile(Option<VideoProfile>),
    RequestKeyframe(SessionId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupInfo {
    pub id: GroupId,
    pub name: String,
    pub members: Vec<AgentId>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub session: SessionId,
    pub agent: AgentId,
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub max_kbps: u32,
    pub stream_generation: u64,
}

#[derive(Debug, Clone)]
pub enum ConsoleEvent {
    SessionConnected(SessionInfo),
    SessionUpdated(SessionInfo),
    SessionDisconnected(SessionId),
    /// Unexpected loss of an active Agent (process exit, network failure, etc.).
    SessionLost {
        session: SessionId,
        reason: String,
    },
    Policy {
        layout: Layout,
        mode: InputMode,
        focused: Option<SessionId>,
        zoomed: Option<SessionId>,
        sessions: Vec<SessionInfo>,
    },
    SinkStatus {
        session: SessionId,
        status: SinkStatus,
    },
    VideoProfileChanged(Option<VideoProfile>),
    Alignment {
        width: u16,
        height: u16,
        refresh_hz: u16,
        changed: usize,
        rollback_ms: u32,
    },
    AlignmentResolved {
        kept: bool,
    },
    Groups(Vec<GroupInfo>),
    Occupied(ConnectRequest),
    ConnectFailed {
        request: ConnectRequest,
        reason: String,
    },
    Error(String),
}

pub struct BackendHandle {
    pub commands: CommandSender,
    pub events: EventReceiver,
    pub video: std::sync::Arc<VideoHub>,
    pub mouse_route: MouseRoute,
    pub thread: std::thread::JoinHandle<()>,
}

pub fn spawn_backend(notify: impl Fn() + Send + Sync + 'static) -> BackendHandle {
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (event_tx, events) = mpsc::unbounded_channel();
    let notify = std::sync::Arc::new(notify);
    let video = std::sync::Arc::new(VideoHub::default());
    let backend_video = std::sync::Arc::clone(&video);
    let mouse_route = MouseRoute::new();
    let backend_mouse = mouse_route.clone();
    let thread = std::thread::Builder::new()
        .name("hive-host-backend".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = event_tx.send(ConsoleEvent::Error(format!(
                        "build backend runtime: {error}"
                    )));
                    notify();
                    return;
                }
            };
            runtime.block_on(run_backend(
                command_rx,
                event_tx,
                notify,
                backend_video,
                backend_mouse,
            ));
        })
        .expect("spawn HiveControl backend thread");
    BackendHandle {
        commands,
        events,
        video,
        mouse_route,
        thread,
    }
}

#[derive(Debug)]
struct AlignmentChange {
    session: SessionId,
    previous: DisplayMode,
    target: DisplayMode,
}

#[derive(Debug)]
struct PendingAlignment {
    changes: Vec<AlignmentChange>,
    rollback_ms: u32,
    deadline: std::time::Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedGroup {
    id: uuid::Uuid,
    name: String,
    members: Vec<uuid::Uuid>,
}
#[derive(Default)]
struct ClipboardTracker {
    session: Option<SessionId>,
    baseline_ready: bool,
    host_sequence: u32,
    remote_sequence: u32,
    /// Last remote clipboard content we fetched or pushed (normalized);
    /// outer `None` means not fetched yet. Lets the local-change path skip
    /// pushing when the content already matches the Agent's.
    known_remote_text: Option<Option<String>>,
}
async fn run_backend(
    mut commands: mpsc::UnboundedReceiver<ConsoleCommand>,
    events: mpsc::UnboundedSender<ConsoleEvent>,
    notify: std::sync::Arc<dyn Fn() + Send + Sync>,
    video: std::sync::Arc<VideoHub>,
    mouse_route: MouseRoute,
) {
    let sink_video = std::sync::Arc::clone(&video);
    let switch_video = std::sync::Arc::clone(&video);
    let mut pool = HostPool::new()
        .with_machine_role(std::sync::Arc::new(
            hive_service::role::WindowsMachineRoleLock::new(),
        ))
        .with_mouse_route(mouse_route)
        .with_video_sink(std::sync::Arc::new(move |session, frame| {
            sink_video.push(session, frame);
        }))
        .with_stream_switch_hook(std::sync::Arc::new(move |session, switch| match switch {
            StreamSwitch::Begin { negotiated } => switch_video.begin_stream_switch(
                session,
                u32::from(negotiated.width),
                u32::from(negotiated.height),
                u32::from(negotiated.fps),
            ),
            StreamSwitch::Applied {
                negotiated,
                first_frame_id,
            } => switch_video.apply_stream_switch(
                session,
                u32::from(negotiated.width),
                u32::from(negotiated.height),
                u32::from(negotiated.fps),
                first_frame_id,
            ),
            StreamSwitch::Cancelled => switch_video.cancel_stream_switch(session),
        }));
    load_saved_groups(&mut pool).await;
    let mut pending_alignment: Option<PendingAlignment> = None;
    let mut clipboard = ClipboardTracker::default();
    let mut last_clipboard_poll = std::time::Instant::now();
    let mut last_sink_poll = std::time::Instant::now();
    emit_groups(&pool, &events, &notify);
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            command = commands.recv() => {
                let Some(command) = command else { break };
                if matches!(command, ConsoleCommand::Shutdown) {
                    if pending_alignment.is_some() {
                        rollback_alignment(&mut pool, &mut pending_alignment, &events, &notify).await;
                    }
                    // One release pass for the whole pool, bounded so a
                    // slow/dead Agent cannot stall console teardown.
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(4),
                        pool.release_all(),
                    )
                    .await;
                    // Tell Agents this close is deliberate so the lease is
                    // cleared immediately instead of blocking an instant
                    // reconnect behind the 5s reconnect grace.
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        pool.release_leases(),
                    )
                    .await;
                    break;
                }
                if matches!(command, ConsoleCommand::Disconnect(_)) && pending_alignment.is_some() {
                    rollback_alignment(&mut pool, &mut pending_alignment, &events, &notify).await;
                }
                handle_command(
                    &mut pool,
                    &video,
                    command,
                    &mut pending_alignment,
                    &events,
                    &notify,
                )
                .await;
            }
            _ = tick.tick() => {
                // Bypass the UI event queue: frames go straight to each tile's
                // bounded queue and high-priority render thread, matching uulan
                // and preventing stale-frame buildup behind window messages.
                for (session, frame) in pool.drain_video() {
                    video.push(session, frame);
                }
                if commands.is_empty() {
                    for session in pool.drain_keyframe_requests() {
                        let _ = pool.request_keyframe(session).await;
                    }
                    if last_clipboard_poll.elapsed() >= std::time::Duration::from_millis(200) {
                        last_clipboard_poll = std::time::Instant::now();
                        sync_clipboard(&mut pool, &mut clipboard).await;
                    }
                    if last_sink_poll.elapsed() >= std::time::Duration::from_secs(2) {
                        last_sink_poll = std::time::Instant::now();
                        for session in pool.session_ids() {
                            match pool.sink_status(session).await {
                                Ok(status) => send_event(
                                    &events,
                                    &notify,
                                    ConsoleEvent::SinkStatus { session, status },
                                ),
                                Err(error) if session_failure_disconnects(&error) => {
                                    video.close(session);
                                    let _ = pool.disconnect(session).await;
                                    send_event(
                                        &events,
                                        &notify,
                                        ConsoleEvent::SessionDisconnected(session),
                                    );
                                    emit_policy(&pool, &events, &notify);
                                    emit_groups(&pool, &events, &notify);
                                    send_event(
                                        &events,
                                        &notify,
                                        ConsoleEvent::SessionLost {
                                            session,
                                            reason: error.to_string(),
                                        },
                                    );
                                }
                                Err(_) => {}
                            }
                        }
                    }
                }
                if pending_alignment
                    .as_ref()
                    .is_some_and(|pending| std::time::Instant::now() >= pending.deadline)
                {
                    expire_alignment(&mut pool, &mut pending_alignment, &events, &notify).await;
                }
            }
        }
    }
}

fn session_failure_disconnects(error: &PoolError) -> bool {
    matches!(
        error,
        PoolError::Client(client) if !matches!(client, ClientError::Server { .. })
    )
}
async fn handle_command(
    pool: &mut HostPool,
    video: &VideoHub,
    command: ConsoleCommand,
    pending_alignment: &mut Option<PendingAlignment>,
    events: &mpsc::UnboundedSender<ConsoleEvent>,
    notify: &std::sync::Arc<dyn Fn() + Send + Sync>,
) {
    match command {
        ConsoleCommand::Connect(request) => {
            connect_command(pool, request, false, events, notify).await;
        }
        ConsoleCommand::ForceConnect(request) => {
            connect_command(pool, request, true, events, notify).await;
        }
        ConsoleCommand::Disconnect(session) => match pool.disconnect(session).await {
            Ok(()) => {
                video.close(session);
                send_event(events, notify, ConsoleEvent::SessionDisconnected(session));
                emit_policy(pool, events, notify);
                emit_groups(pool, events, notify);
            }
            Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
        },
        ConsoleCommand::SetLayout(layout) => match pool.set_layout(layout).await {
            Ok(()) => emit_policy(pool, events, notify),
            Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
        },
        ConsoleCommand::Focus(session) => match pool.focus(session).await {
            Ok(()) => emit_policy(pool, events, notify),
            Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
        },
        ConsoleCommand::Zoom(selection) => {
            let result = if let Some(session) = selection {
                pool.zoom(session).await
            } else {
                pool.clear_zoom().await
            };
            match result {
                Ok(()) => emit_policy(pool, events, notify),
                Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
            }
        }
        ConsoleCommand::SetMode { mode, selector } => match pool.set_mode(mode, selector).await {
            Ok(()) => emit_policy(pool, events, notify),
            Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
        },
        ConsoleCommand::DispatchInput(event) => {
            if let Err(error) = pool.dispatch_input(&event).await {
                send_event(events, notify, ConsoleEvent::Error(error.to_string()));
            }
        }
        ConsoleCommand::ReleaseAll => {
            if let Err(error) = pool.release_all().await {
                send_event(events, notify, ConsoleEvent::Error(error.to_string()));
            }
        }
        ConsoleCommand::CreateGroup => {
            let name = format!("分组 {}", pool.groups().len() + 1);
            match pool.create_group(&name) {
                Ok(_) => emit_groups(pool, events, notify),
                Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
            }
        }
        ConsoleCommand::AddToGroup { group, session } => {
            let Some(agent) = pool.agent_id(session) else {
                send_event(
                    events,
                    notify,
                    ConsoleEvent::Error("unknown session".into()),
                );
                return;
            };
            let Some(existing) = pool.policy().group(group).cloned() else {
                send_event(events, notify, ConsoleEvent::Error("unknown group".into()));
                return;
            };
            let mut members = existing.members;
            members.insert(agent);
            match pool.set_group_members(group, members).await {
                Ok(()) => emit_groups(pool, events, notify),
                Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
            }
        }
        ConsoleCommand::RemoveFromGroup { group, session } => {
            let Some(agent) = pool.agent_id(session) else {
                send_event(
                    events,
                    notify,
                    ConsoleEvent::Error("unknown session".into()),
                );
                return;
            };
            let Some(existing) = pool.policy().group(group).cloned() else {
                send_event(events, notify, ConsoleEvent::Error("unknown group".into()));
                return;
            };
            let mut members = existing.members;
            members.remove(&agent);
            match pool.set_group_members(group, members).await {
                Ok(()) => emit_groups(pool, events, notify),
                Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
            }
        }
        ConsoleCommand::SetSink { session, selection } => {
            match pool.set_sink(session, selection).await {
                Ok(status) => {
                    send_event(events, notify, ConsoleEvent::SinkStatus { session, status })
                }
                Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
            }
        }
        ConsoleCommand::SetVideoProfile(profile) => {
            match pool.set_video_profile_override(profile).await {
                Ok(()) => {
                    send_event(events, notify, ConsoleEvent::VideoProfileChanged(profile));
                    emit_policy(pool, events, notify);
                }
                Err(error) => send_event(events, notify, ConsoleEvent::Error(error.to_string())),
            }
        }
        ConsoleCommand::RequestKeyframe(session) => {
            // Backlog recovery is best effort: the next control command will
            // report a disconnected session, so do not spam the UI if this one
            // races with teardown.
            let _ = pool.request_keyframe(session).await;
        }
        ConsoleCommand::AlignDisplays => {
            if pending_alignment.is_some() {
                send_event(
                    events,
                    notify,
                    ConsoleEvent::Error("已有分辨率确认等待处理".into()),
                );
                return;
            }
            match begin_alignment(pool).await {
                Ok(pending) => {
                    emit_policy(pool, events, notify);
                    if let Some(first) = pending.changes.first() {
                        send_event(
                            events,
                            notify,
                            ConsoleEvent::Alignment {
                                width: first.target.width,
                                height: first.target.height,
                                refresh_hz: first.target.refresh_hz,
                                changed: pending.changes.len(),
                                rollback_ms: pending.rollback_ms,
                            },
                        );
                    }
                    *pending_alignment = Some(pending);
                }
                Err(error) => send_event(events, notify, ConsoleEvent::Error(error)),
            }
        }
        ConsoleCommand::ConfirmAlignment => {
            let Some(pending) = pending_alignment.as_ref() else {
                send_event(
                    events,
                    notify,
                    ConsoleEvent::Error("没有待确认的分辨率调整".into()),
                );
                return;
            };
            let mut failed = None;
            for change in &pending.changes {
                if let Err(error) = pool.confirm_display_mode(change.session).await {
                    failed = Some(error.to_string());
                    break;
                }
            }
            if let Some(error) = failed {
                send_event(events, notify, ConsoleEvent::Error(error));
            } else {
                *pending_alignment = None;
                send_event(
                    events,
                    notify,
                    ConsoleEvent::AlignmentResolved { kept: true },
                );
            }
        }
        ConsoleCommand::RollbackAlignment => {
            rollback_alignment(pool, pending_alignment, events, notify).await;
        }
        ConsoleCommand::Shutdown => {
            for session in pool.session_ids() {
                video.close(session);
            }
        }
    }
}

async fn sync_clipboard(pool: &mut HostPool, tracker: &mut ClipboardTracker) {
    let Some(session) = pool.policy().focused() else {
        tracker.session = None;
        tracker.baseline_ready = false;
        tracker.known_remote_text = None;
        return;
    };
    if tracker.session != Some(session) {
        tracker.session = Some(session);
        tracker.baseline_ready = false;
        tracker.known_remote_text = None;
    }
    let Ok(local_text) = hive_clipboard::read_text() else {
        return;
    };
    let local_text = local_text.map(|text| hive_clipboard::normalize_text(&text));
    let local_sequence = hive_clipboard::sequence();
    // Cheap poll first: only the remote sequence number crosses the wire.
    // The full remote text is fetched solely when that sequence changes,
    // so a large clipboard no longer saturates the backend every 200 ms.
    let Ok(remote_sequence) = pool.get_clipboard_sequence(session).await else {
        return;
    };

    if !tracker.baseline_ready {
        tracker.host_sequence = local_sequence;
        tracker.remote_sequence = remote_sequence;
        tracker.baseline_ready = true;
        return;
    }

    if local_sequence != tracker.host_sequence {
        tracker.host_sequence = local_sequence;
        let already_remote = matches!(
            &tracker.known_remote_text,
            Some(known) if known == &local_text
        );
        if !already_remote {
            if let Some(text) = local_text.clone() {
                if let Ok(sequence) = pool.set_clipboard(session, text).await {
                    tracker.remote_sequence = sequence;
                    tracker.known_remote_text = Some(local_text.clone());
                }
            }
        }
        return;
    }

    if remote_sequence != tracker.remote_sequence {
        tracker.remote_sequence = remote_sequence;
        match pool.get_clipboard(session).await {
            Ok((sequence, remote_text)) => {
                tracker.remote_sequence = sequence;
                let remote_text = remote_text.map(|text| hive_clipboard::normalize_text(&text));
                tracker.known_remote_text = Some(remote_text.clone());
                if remote_text != local_text {
                    if let Some(text) = remote_text {
                        let windows_text = text.replace('\n', "\r\n");
                        if hive_clipboard::write_text(&windows_text).is_ok() {
                            tracker.host_sequence = hive_clipboard::sequence();
                        }
                    }
                }
            }
            Err(_) => {
                // Oversize or transiently unreadable remote clipboard:
                // forget the cached content but keep the new sequence, so
                // the next polls do not refetch the same oversize text
                // every 200 ms. Sync resumes when either side changes.
                tracker.known_remote_text = None;
            }
        }
    }
}
async fn connect_command(
    pool: &mut HostPool,
    request: ConnectRequest,
    force: bool,
    events: &mpsc::UnboundedSender<ConsoleEvent>,
    notify: &std::sync::Arc<dyn Fn() + Send + Sync>,
) {
    let result = if force {
        pool.connect_force(
            request.label.clone(),
            request.address.as_str(),
            &request.password,
        )
        .await
    } else {
        pool.connect(
            request.label.clone(),
            request.address.as_str(),
            &request.password,
        )
        .await
    };
    match result {
        Ok(session) => {
            if let Some(info) = session_info(pool, session) {
                send_event(events, notify, ConsoleEvent::SessionConnected(info));
            }
            if let Ok(status) = pool.sink_status(session).await {
                send_event(events, notify, ConsoleEvent::SinkStatus { session, status });
            }
            emit_policy(pool, events, notify);
            emit_groups(pool, events, notify);
        }
        Err(PoolError::Client(ClientError::Rejected(ControlReject::Occupied))) if !force => {
            send_event(events, notify, ConsoleEvent::Occupied(request));
        }
        Err(error) => send_event(
            events,
            notify,
            ConsoleEvent::ConnectFailed {
                request,
                reason: connect_failure_reason(&error),
            },
        ),
    }
}
fn connect_failure_reason(error: &PoolError) -> String {
    match error {
        PoolError::Client(ClientError::Rejected(ControlReject::Occupied)) => {
            "目标正被其他主机控制".into()
        }
        PoolError::Client(ClientError::Rejected(ControlReject::RoleLockedAsHost)) => {
            "目标正在作为主控端使用，暂不能作为被控端".into()
        }
        PoolError::Client(ClientError::Rejected(ControlReject::BadPassword)) => "密码错误".into(),
        PoolError::Client(ClientError::Rejected(ControlReject::ProtocolMismatch)) => {
            "协议版本不兼容".into()
        }
        PoolError::Client(ClientError::Server { code, .. }) if code == "role_locked_as_host" => {
            "目标正在作为主控端使用，暂不能作为被控端".into()
        }
        _ => error.to_string(),
    }
}

async fn begin_alignment(pool: &mut HostPool) -> Result<PendingAlignment, String> {
    let sessions = pool.session_ids();
    if sessions.is_empty() {
        return Err("没有已连接从机".into());
    }
    pool.set_mode(InputMode::Paused, TargetSelector::AllConnected)
        .await
        .map_err(|error| error.to_string())?;
    let mut reports = Vec::with_capacity(sessions.len());
    for session in &sessions {
        reports.push(
            pool.display_modes(*session)
                .await
                .map_err(|error| error.to_string())?,
        );
    }
    let (width, height, refresh_hz) = common_display_resolution(&reports)
        .ok_or_else(|| "从机没有共同支持的显示分辨率".to_string())?;
    let mut changes = Vec::new();
    let mut rollback_ms = 0;
    for (session, (current, _)) in sessions.iter().copied().zip(reports.iter()) {
        if current.width == width && current.height == height && current.refresh_hz == refresh_hz {
            continue;
        }
        let target = DisplayMode {
            display_id: current.display_id,
            width,
            height,
            refresh_hz,
            primary: current.primary,
        };
        match pool.set_display_mode(session, target).await {
            Ok((previous, applied, rollback)) => {
                rollback_ms = if rollback_ms == 0 {
                    rollback
                } else {
                    rollback_ms.min(rollback)
                };
                changes.push(AlignmentChange {
                    session,
                    previous,
                    target: applied,
                });
            }
            Err(error) => {
                for change in changes.iter().rev() {
                    let _ = pool.rollback_display_mode(change.session).await;
                }
                return Err(error.to_string());
            }
        }
    }
    if changes.is_empty() {
        return Err(format!(
            "所有从机已经是 {}×{}@{}",
            width, height, refresh_hz
        ));
    }
    let _ = pool.refresh_video_profiles().await;
    Ok(PendingAlignment {
        changes,
        rollback_ms,
        deadline: std::time::Instant::now()
            + std::time::Duration::from_millis(u64::from(rollback_ms) + 100),
    })
}

async fn rollback_alignment(
    pool: &mut HostPool,
    pending: &mut Option<PendingAlignment>,
    events: &mpsc::UnboundedSender<ConsoleEvent>,
    notify: &std::sync::Arc<dyn Fn() + Send + Sync>,
) {
    let Some(alignment) = pending.take() else {
        send_event(
            events,
            notify,
            ConsoleEvent::Error("没有待回滚的分辨率调整".into()),
        );
        return;
    };
    for change in alignment.changes.iter().rev() {
        let _ = pool.rollback_display_mode(change.session).await;
    }
    let _ = pool.refresh_video_profiles().await;
    emit_policy(pool, events, notify);
    send_event(
        events,
        notify,
        ConsoleEvent::AlignmentResolved { kept: false },
    );
}

async fn expire_alignment(
    pool: &mut HostPool,
    pending: &mut Option<PendingAlignment>,
    events: &mpsc::UnboundedSender<ConsoleEvent>,
    notify: &std::sync::Arc<dyn Fn() + Send + Sync>,
) {
    let Some(alignment) = pending.take() else {
        return;
    };
    for change in &alignment.changes {
        let _ = pool.update_display(change.session, change.previous).await;
    }
    let _ = pool.refresh_video_profiles().await;
    emit_policy(pool, events, notify);
    send_event(
        events,
        notify,
        ConsoleEvent::AlignmentResolved { kept: false },
    );
}

pub fn common_display_resolution(
    reports: &[(DisplayMode, Vec<DisplayMode>)],
) -> Option<(u16, u16, u16)> {
    let first = reports.first()?;
    let mut candidates: Vec<(u16, u16, u16)> = first
        .1
        .iter()
        .map(|mode| (mode.width, mode.height, mode.refresh_hz))
        .collect();
    for (_, modes) in reports.iter().skip(1) {
        candidates.retain(|candidate| {
            modes
                .iter()
                .any(|mode| (mode.width, mode.height, mode.refresh_hz) == *candidate)
        });
    }
    candidates.sort_by_key(|(width, height, refresh)| {
        std::cmp::Reverse((u32::from(*width) * u32::from(*height), *refresh))
    });
    candidates.into_iter().next()
}
fn emit_groups(
    pool: &HostPool,
    events: &mpsc::UnboundedSender<ConsoleEvent>,
    notify: &std::sync::Arc<dyn Fn() + Send + Sync>,
) {
    let groups = pool
        .groups()
        .into_iter()
        .map(|group| GroupInfo {
            id: group.id,
            name: group.name,
            members: group.members.into_iter().collect(),
        })
        .collect();
    send_event(events, notify, ConsoleEvent::Groups(groups));
    let _ = save_groups(pool);
}

fn groups_config_path() -> std::path::PathBuf {
    std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("HiveControl")
        .join("groups.json")
}

async fn load_saved_groups(pool: &mut HostPool) {
    let Ok(bytes) = std::fs::read(groups_config_path()) else {
        return;
    };
    let Ok(saved) = serde_json::from_slice::<Vec<PersistedGroup>>(&bytes) else {
        return;
    };
    for group in saved {
        if let Ok(id) = pool.create_group(&group.name) {
            let members = group
                .members
                .into_iter()
                .map(hive_protocol::AgentId)
                .collect();
            let _ = pool.set_group_members(id, members).await;
        }
    }
}

fn save_groups(pool: &HostPool) -> std::io::Result<()> {
    let path = groups_config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let groups: Vec<PersistedGroup> = pool
        .groups()
        .into_iter()
        .map(|group| PersistedGroup {
            id: group.id.0,
            name: group.name,
            members: group.members.into_iter().map(|agent| agent.0).collect(),
        })
        .collect();
    let bytes = serde_json::to_vec_pretty(&groups).map_err(std::io::Error::other)?;
    std::fs::write(path, bytes)
}
fn emit_policy(
    pool: &HostPool,
    events: &mpsc::UnboundedSender<ConsoleEvent>,
    notify: &std::sync::Arc<dyn Fn() + Send + Sync>,
) {
    let mut sessions = Vec::new();
    for session in pool.session_ids() {
        if let Some(info) = session_info(pool, session) {
            sessions.push(info.clone());
            send_event(events, notify, ConsoleEvent::SessionUpdated(info));
        }
    }
    send_event(
        events,
        notify,
        ConsoleEvent::Policy {
            layout: pool.policy().layout(),
            mode: pool.policy().active_mode(),
            focused: pool.policy().focused(),
            zoomed: pool.policy().zoomed(),
            sessions,
        },
    );
}

fn session_info(pool: &HostPool, session: SessionId) -> Option<SessionInfo> {
    let video = pool.negotiated_video(session)?;
    Some(SessionInfo {
        session,
        agent: pool.agent_id(session)?,
        label: pool.label(session)?.to_owned(),
        width: u32::from(video.width),
        height: u32::from(video.height),
        fps: u32::from(video.fps),
        max_kbps: video.max_kbps,
        stream_generation: pool.stream_generation(session)?,
    })
}

fn send_event(
    events: &mpsc::UnboundedSender<ConsoleEvent>,
    notify: &std::sync::Arc<dyn Fn() + Send + Sync>,
    event: ConsoleEvent,
) {
    if events.send(event).is_ok() {
        notify();
    }
}

#[cfg(test)]
mod disconnect_classification_tests {
    use super::*;
    use hive_transport::TransportError;

    #[test]
    fn transport_failures_disconnect_but_server_command_errors_do_not() {
        assert!(session_failure_disconnects(&PoolError::Client(
            ClientError::Transport(TransportError::ConnectionClosed)
        )));
        assert!(session_failure_disconnects(&PoolError::Client(
            ClientError::Kicked
        )));
        assert!(!session_failure_disconnects(&PoolError::Client(
            ClientError::Server {
                code: "sink_switch_failed".into(),
                message: "busy".into(),
            }
        )));
        assert!(!session_failure_disconnects(&PoolError::UnknownSession));
    }
}
