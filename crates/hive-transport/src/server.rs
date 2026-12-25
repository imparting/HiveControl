use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hive_protocol::control::{
    decode_control, encode_control, ControlEnvelope, ControlMessage, ControlReject,
};
use hive_protocol::frame::Frame;
use hive_protocol::input::{decode_tcp_event, decode_udp_event, InputEvent};
use hive_protocol::sink::{SinkSelection, SinkStatus};
use hive_protocol::udp::{
    decode_datagram, encode_datagram, wall_time_us, Datagram, U_CLOCK, U_CLOCK_ACK, U_HELLO,
    U_NACK, U_SYNC, U_SYNC_ACK,
};
use hive_protocol::video::{negotiate, DisplayMode, VideoProfile};
use hive_protocol::{HostId, LeaseEpoch, BYE_REPLACED, PROTOCOL_VERSION, T_BYE, T_HIVE};
use hive_session::lease::{
    ClaimDecision, ConfirmOutcome, Coordinator, LeaseSnapshot, MachineRoleLock, RoleGuard,
};
use hive_sinks::{InputSink, SinkControl};
use hive_video::{
    decode_nack_datagram, encode_heartbeat_datagram, EncodedVideoFrame, Nack, VideoSender,
};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex as AsyncMutex};
use uuid::Uuid;

use crate::{read_frame, read_frame_limited, write_frame, TransportError};

const FORCE_RELEASE_TIMEOUT: Duration = Duration::from_millis(500);
/// Pre-authentication peers get only this long to deliver the Hello (and
/// the claim confirmation) frame.
const AUTH_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Frame payload ceiling before authentication completes. A Hello needs
/// only a few hundred bytes; this still leaves ample room for long host
/// names and passwords while capping the pre-auth allocation per
/// connection at ~16 KiB instead of ~1 MiB.
const PRE_AUTH_MAX_FRAME: usize = 16 * 1024;
/// An established control connection that stays silent this long is
/// treated as gone (the console polls sink status every 2 s, so a live
/// session never approaches this). Without it, a Host that vanishes
/// without FIN/RST would hold the lease forever.
const ACTIVE_READ_TIMEOUT: Duration = Duration::from_secs(120);
/// Hard cap on simultaneous TCP connections handled by the Agent.
const MAX_TCP_CONNECTIONS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoRateTargets {
    pub fps: u32,
    pub kbps: u32,
}

#[derive(Clone)]
pub struct AgentVideoSource {
    pub frames: broadcast::Sender<EncodedVideoFrame>,
    pub request_keyframe: Arc<dyn Fn() + Send + Sync>,
    pub set_profile: Arc<dyn Fn(VideoProfile) -> Result<Option<u32>, String> + Send + Sync>,
    pub set_rate: Arc<dyn Fn(u32, u32) + Send + Sync>,
    rate_targets: Arc<Mutex<VideoRateTargets>>,
}

impl AgentVideoSource {
    pub fn new(frames: broadcast::Sender<EncodedVideoFrame>) -> Self {
        Self {
            frames,
            request_keyframe: Arc::new(|| {}),
            set_profile: Arc::new(|_| Ok(None)),
            set_rate: Arc::new(|_, _| {}),
            rate_targets: Arc::new(Mutex::new(VideoRateTargets {
                fps: 30,
                kbps: 3_000,
            })),
        }
    }

    pub fn with_callbacks(
        frames: broadcast::Sender<EncodedVideoFrame>,
        request_keyframe: Arc<dyn Fn() + Send + Sync>,
        set_profile: Arc<dyn Fn(VideoProfile) -> Result<Option<u32>, String> + Send + Sync>,
    ) -> Self {
        Self {
            frames,
            request_keyframe,
            set_profile,
            set_rate: Arc::new(|_, _| {}),
            rate_targets: Arc::new(Mutex::new(VideoRateTargets {
                fps: 30,
                kbps: 3_000,
            })),
        }
    }

    pub fn with_rate_callback(mut self, set_rate: Arc<dyn Fn(u32, u32) + Send + Sync>) -> Self {
        self.set_rate = set_rate;
        self
    }

    pub fn set_rate_targets(&self, fps: u32, kbps: u32) {
        *self.rate_targets.lock().unwrap() = VideoRateTargets {
            fps: fps.max(1),
            kbps: kbps.max(1),
        };
    }

    fn rate_targets(&self) -> Arc<Mutex<VideoRateTargets>> {
        Arc::clone(&self.rate_targets)
    }
}

pub trait AgentLogger: Send + Sync {
    fn log(&self, level: &str, event: &str, detail: &str);
}

fn agent_log(config: &AgentConfig, level: &str, event: &str, detail: &str) {
    if let Some(logger) = &config.logger {
        logger.log(level, event, detail);
    }
}
pub trait DisplayControl: Send + Sync {
    fn modes(&self) -> Result<(DisplayMode, Vec<DisplayMode>), String>;
    fn apply(&self, target: &DisplayMode) -> Result<(DisplayMode, DisplayMode), String>;
    fn restore(&self, previous: &DisplayMode) -> Result<(), String>;
}

pub trait ClipboardAccess: Send + Sync {
    fn read_text(&self) -> Result<Option<String>, String>;
    fn write_text(&self, text: &str) -> Result<(), String>;
    fn sequence(&self) -> u32;
}
#[derive(Default)]
struct DisplayRollback {
    generation: u64,
    previous: Option<DisplayMode>,
}
#[derive(Clone)]
pub struct AgentConfig {
    pub agent_id: Uuid,
    pub password: String,
    pub sink: Arc<dyn InputSink>,
    pub sink_control: Option<Arc<dyn SinkControl>>,
    pub display_control: Option<Arc<dyn DisplayControl>>,
    pub display_rollback_ms: u32,
    pub clipboard: Option<Arc<dyn ClipboardAccess>>,
    pub display: DisplayMode,
    pub video_source: Option<AgentVideoSource>,
    pub machine_role: Option<Arc<dyn MachineRoleLock>>,
    /// Shared flag set while a controller holds the active lease. The Agent
    /// worker mirrors it into the local presence handoff file so the UI can
    /// lock machine name and password editing while controlled.
    pub controlled: Option<Arc<AtomicBool>>,
    pub logger: Option<Arc<dyn AgentLogger>>,
}

enum PeerCommand {
    PrepareTakeover(oneshot::Sender<bool>),
    UdpHello {
        address: SocketAddr,
        last_frame_id: u32,
    },
    VideoNack(Nack),
    Kicked,
}

enum VideoCommand {
    Endpoint(SocketAddr),
    Retransmit(Nack),
    Stop,
}

struct ActivePeer {
    host_id: HostId,
    epoch: LeaseEpoch,
    commands: mpsc::Sender<PeerCommand>,
    udp_token: u32,
    source_ip: IpAddr,
}

/// Keeps only the newest absolute pointer sample for the active UDP session.
/// Reordered or duplicated mouse datagrams must not move the remote pointer
/// backwards or accumulate latency after a network jitter spike.
#[derive(Default)]
struct AbsoluteSequenceGate {
    token: u32,
    last_sequence: u32,
    active: bool,
}

impl AbsoluteSequenceGate {
    fn accept(&mut self, token: u32, sequence: u32) -> bool {
        if !self.active || self.token != token {
            self.active = true;
            self.token = token;
            self.last_sequence = sequence;
            return true;
        }
        if (sequence.wrapping_sub(self.last_sequence) as i32) <= 0 {
            return false;
        }
        self.last_sequence = sequence;
        true
    }
}

struct AgentRuntime {
    coordinator: Mutex<Coordinator>,
    active: Mutex<Option<ActivePeer>>,
    controlled: Option<Arc<AtomicBool>>,
    role_guard: Mutex<Option<(LeaseEpoch, RoleGuard)>>,
    input_fenced: AtomicBool,
    absolute_sequence: Mutex<AbsoluteSequenceGate>,
    auth_failures: Mutex<std::collections::HashMap<IpAddr, VecDeque<Instant>>>,
    /// UDP input is applied on a dedicated blocking worker so a slow sink
    /// (KM04 cursor convergence can take seconds) cannot stall the UDP
    /// receive loop that also carries NACKs, hellos and clock sync.
    input_tx: Mutex<Option<mpsc::UnboundedSender<InputEvent>>>,
    input_enqueued: AtomicU64,
    // Arc'd so the blocking worker can hold the counter alone; holding the
    // whole runtime (and hence the sender) from inside the worker would
    // self-deadlock runtime shutdown.
    input_applied: Arc<AtomicU64>,
}

impl AgentRuntime {
    fn new(controlled: Option<Arc<AtomicBool>>) -> Self {
        Self {
            coordinator: Mutex::new(Coordinator::new()),
            active: Mutex::new(None),
            controlled,
            role_guard: Mutex::new(None),
            input_fenced: AtomicBool::new(false),
            absolute_sequence: Mutex::new(AbsoluteSequenceGate::default()),
            auth_failures: Mutex::new(std::collections::HashMap::new()),
            input_tx: Mutex::new(None),
            input_enqueued: AtomicU64::new(0),
            input_applied: Arc::new(AtomicU64::new(0)),
        }
    }

    fn set_controlled(&self, active: bool) {
        if let Some(flag) = &self.controlled {
            flag.store(active, Ordering::SeqCst);
        }
    }

    fn register_active(
        &self,
        host_id: HostId,
        epoch: LeaseEpoch,
        commands: mpsc::Sender<PeerCommand>,
        udp_token: u32,
        source_ip: IpAddr,
    ) {
        *self.active.lock().unwrap() = Some(ActivePeer {
            host_id,
            epoch,
            commands,
            udp_token,
            source_ip,
        });
        self.input_fenced.store(false, Ordering::SeqCst);
        self.set_controlled(true);
    }

    fn has_role_guard(&self) -> bool {
        self.role_guard.lock().unwrap().is_some()
    }

    fn install_role_guard(&self, epoch: LeaseEpoch, guard: RoleGuard) {
        *self.role_guard.lock().unwrap() = Some((epoch, guard));
    }

    fn update_role_epoch(&self, old: LeaseEpoch, new: LeaseEpoch) {
        let mut guard = self.role_guard.lock().unwrap();
        if guard.as_ref().is_some_and(|(epoch, _)| *epoch == old) {
            guard.as_mut().unwrap().0 = new;
        }
    }

    fn remove_role_guard_if(&self, epoch: LeaseEpoch) {
        let mut guard = self.role_guard.lock().unwrap();
        if guard.as_ref().is_some_and(|(current, _)| *current == epoch) {
            *guard = None;
        }
    }

    /// Tears down an activated lease completely: drops the active peer,
    /// disconnects the coordinator lease, releases held input when the
    /// lease actually disconnected, and drops the machine role guard.
    /// Every path that activated a lease must run through here, including
    /// failures after activation (for example a failed LeaseGranted send);
    /// otherwise the coordinator's active lease would leak forever because
    /// `Coordinator::expire` never expires an active lease.
    fn cleanup_active(
        &self,
        host_id: HostId,
        epoch: LeaseEpoch,
        sink: &Arc<dyn InputSink>,
    ) -> bool {
        // Keep the coordinator lock while clearing the peer, releasing held
        // input and updating the controlled flag: a fast same-Host reconnect
        // may try to activate during reconnect grace, and must not have its
        // brand-new active peer released or its controlled flag cleared by
        // this old connection's teardown.
        let mut coordinator = self.coordinator.lock().unwrap();
        let disconnected = coordinator.disconnect(host_id, epoch, now_ms()).is_ok();
        self.remove_active_if(epoch);
        if disconnected {
            self.input_fenced.store(true, Ordering::SeqCst);
            let _ = sink.release_all();
            self.set_controlled(false);
        }
        self.remove_role_guard_if(epoch);
        disconnected
    }

    /// Records a failed authentication attempt from `source_ip` and
    /// returns the delay the caller should observe before answering, so
    /// password guessing is progressively throttled per source.
    fn record_auth_failure(&self, source_ip: IpAddr) -> Duration {
        let now = Instant::now();
        let mut failures = self.auth_failures.lock().unwrap();
        let window = failures.entry(source_ip).or_default();
        while window
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60))
        {
            window.pop_front();
        }
        window.push_back(now);
        auth_failure_delay(window.len() as u32)
    }

    fn set_input_sender(&self, sender: mpsc::UnboundedSender<InputEvent>) {
        *self.input_tx.lock().unwrap() = Some(sender);
    }

    /// Queues an event for the blocking input worker. Returns false when
    /// no worker is attached or the queue is closed, in which case the
    /// caller applies the event inline (the pre-worker behaviour).
    fn enqueue_input(&self, event: InputEvent) -> bool {
        self.input_enqueued.fetch_add(1, Ordering::SeqCst);
        let sender = self.input_tx.lock().unwrap().clone();
        match sender {
            Some(sender) => sender.send(event).is_ok(),
            None => false,
        }
    }

    /// Waits until every input queued so far has been applied by the
    /// blocking worker (bounded; a wedged sink must not stall barriers
    /// forever). Used by both sync barriers so their ordering guarantee
    /// ("everything sent before the barrier has been applied") survives
    /// the worker queue.
    async fn wait_input_drained(&self) {
        let target = self.input_enqueued.load(Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.input_applied.load(Ordering::SeqCst) < target && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    async fn prepare_force_takeover(&self, old_epoch: LeaseEpoch) -> Result<(), ForceError> {
        self.input_fenced.store(true, Ordering::SeqCst);
        let commands = self
            .active
            .lock()
            .unwrap()
            .as_ref()
            .filter(|peer| peer.epoch == old_epoch)
            .map(|peer| peer.commands.clone())
            .ok_or(ForceError::NoActivePeer)?;
        let (reply, result) = oneshot::channel();
        if commands
            .send(PeerCommand::PrepareTakeover(reply))
            .await
            .is_err()
        {
            self.input_fenced.store(false, Ordering::SeqCst);
            return Err(ForceError::UnreachablePeer);
        }
        match tokio::time::timeout(FORCE_RELEASE_TIMEOUT, result).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => {
                self.input_fenced.store(false, Ordering::SeqCst);
                Err(ForceError::ReleaseFailed)
            }
            Ok(Err(_)) | Err(_) => {
                self.input_fenced.store(false, Ordering::SeqCst);
                Err(ForceError::UnreachablePeer)
            }
        }
    }

    fn finish_force_takeover(
        &self,
        old_epoch: LeaseEpoch,
        new_host: HostId,
        new_epoch: LeaseEpoch,
        commands: mpsc::Sender<PeerCommand>,
        udp_token: u32,
        source_ip: IpAddr,
    ) -> Option<mpsc::Sender<PeerCommand>> {
        let mut active = self.active.lock().unwrap();
        let old = active.take().filter(|peer| peer.epoch == old_epoch);
        *active = Some(ActivePeer {
            host_id: new_host,
            epoch: new_epoch,
            commands,
            udp_token,
            source_ip,
        });
        self.input_fenced.store(false, Ordering::SeqCst);
        drop(active);
        self.update_role_epoch(old_epoch, new_epoch);
        self.set_controlled(true);
        old.map(|peer| peer.commands)
    }

    fn accept_absolute_sequence(&self, token: u32, sequence: u32) -> bool {
        self.absolute_sequence
            .lock()
            .unwrap()
            .accept(token, sequence)
    }

    fn udp_controller(&self, token: u32, source_ip: IpAddr) -> Option<(HostId, LeaseEpoch)> {
        let active = self.active.lock().unwrap();
        active
            .as_ref()
            .filter(|peer| peer.udp_token == token && peer.source_ip == source_ip)
            .map(|peer| (peer.host_id, peer.epoch))
    }

    fn peer_sender(&self, token: u32, source_ip: IpAddr) -> Option<mpsc::Sender<PeerCommand>> {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .filter(|peer| peer.udp_token == token && peer.source_ip == source_ip)
            .map(|peer| peer.commands.clone())
    }
    fn remove_active_if(&self, epoch: LeaseEpoch) {
        let mut active = self.active.lock().unwrap();
        if active.as_ref().is_some_and(|peer| peer.epoch == epoch) {
            *active = None;
        }
    }

    /// Explicit `ReleaseLease` teardown for a controller that closed on
    /// purpose. Unlike `cleanup_active`, it clears the lease without arming
    /// the reconnect-grace reservation, releases held input and the machine
    /// role guard, and stops any further queued input from being applied.
    async fn release_active(
        &self,
        host_id: HostId,
        epoch: LeaseEpoch,
        sink: &Arc<dyn InputSink>,
    ) -> Result<LeaseSnapshot, hive_session::lease::LeaseError> {
        // Fence new input and drain already queued UDP events before the
        // final release_all, so a key/button queued just before the controller
        // closed cannot be re-applied after the release.
        self.input_fenced.store(true, Ordering::SeqCst);
        self.wait_input_drained().await;
        let mut coordinator = self.coordinator.lock().unwrap();
        let lease = match coordinator.release(host_id, epoch, now_ms()) {
            Ok(lease) => lease,
            Err(error) => {
                // A force takeover may have installed a new controller while
                // we were draining; do not leave its input fenced.
                self.input_fenced.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        // Hold the coordinator lock until the old peer is removed and its
        // held input released, so a new claim cannot activate in between.
        self.remove_active_if(epoch);
        let _ = sink.release_all();
        self.set_controlled(false);
        self.remove_role_guard_if(epoch);
        Ok(lease)
    }
}
#[derive(Debug)]
enum ForceError {
    NoActivePeer,
    UnreachablePeer,
    ReleaseFailed,
}

impl ForceError {
    fn code(&self) -> &'static str {
        match self {
            Self::NoActivePeer | Self::UnreachablePeer => "force_old_peer_unreachable",
            Self::ReleaseFailed => "force_release_failed",
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::NoActivePeer | Self::UnreachablePeer => {
                "the previous controller did not acknowledge the takeover request"
            }
            Self::ReleaseFailed => "the previous controller could not confirm release of all input",
        }
    }
}

#[derive(Clone)]
struct ConnectionSender {
    writer: Arc<AsyncMutex<OwnedWriteHalf>>,
}

impl ConnectionSender {
    fn new(writer: OwnedWriteHalf) -> Self {
        Self {
            writer: Arc::new(AsyncMutex::new(writer)),
        }
    }

    async fn send_frame(&self, frame: &Frame) -> Result<(), TransportError> {
        let mut writer = self.writer.lock().await;
        write_frame(&mut *writer, frame).await
    }

    async fn send_control(
        &self,
        request_id: u32,
        message: ControlMessage,
    ) -> Result<(), TransportError> {
        let payload = encode_control(&ControlEnvelope {
            version: PROTOCOL_VERSION,
            request_id,
            message,
        })?;
        self.send_frame(&Frame {
            kind: T_HIVE,
            payload,
        })
        .await
    }

    async fn send_error(
        &self,
        request_id: u32,
        code: &str,
        message: &str,
    ) -> Result<(), TransportError> {
        self.send_control(
            request_id,
            ControlMessage::Error {
                code: code.into(),
                message: message.into(),
            },
        )
        .await
    }

    async fn send_bye(&self) -> Result<(), TransportError> {
        self.send_frame(&Frame {
            kind: T_BYE,
            payload: vec![BYE_REPLACED],
        })
        .await
    }
}

pub async fn serve_agent(listener: TcpListener, config: AgentConfig) -> Result<(), TransportError> {
    let bind_ip = listener.local_addr()?.ip();
    let udp = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
    serve_agent_with_udp(listener, Arc::new(udp), config).await
}

pub async fn serve_agent_with_udp(
    listener: TcpListener,
    udp: Arc<UdpSocket>,
    config: AgentConfig,
) -> Result<(), TransportError> {
    let runtime = Arc::new(AgentRuntime::new(config.controlled.clone()));
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<InputEvent>();
    runtime.set_input_sender(input_tx);
    let worker_config = config.clone();
    let applied_counter = Arc::clone(&runtime.input_applied);
    tokio::task::spawn_blocking(move || {
        while let Some(event) = input_rx.blocking_recv() {
            if let Err(error) = worker_config.sink.apply(&event) {
                agent_log(
                    &worker_config,
                    "error",
                    "sink_failed",
                    &format!("UDP input sink failed: {error}"),
                );
            }
            applied_counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    let udp_port = udp.local_addr()?.port();
    // Sized for the largest datagram the protocol can legitimately carry:
    // chunked NACKs stay far below this, and an oversize datagram must not
    // be truncated into a silently undecodable prefix.
    let mut datagram = vec![0u8; 16 * 1024];
    let connection_permits = Arc::new(tokio::sync::Semaphore::new(MAX_TCP_CONNECTIONS));
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                // A transient accept failure (for example file-descriptor
                // exhaustion under a connection flood) must not kill the
                // listener: log it, back off briefly, and keep serving.
                let (stream, source) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        agent_log(&config, "warn", "accept_failed", &error.to_string());
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let Ok(permit) = connection_permits.clone().try_acquire_owned() else {
                    agent_log(&config, "warn", "connection_rejected", "too many concurrent TCP connections");
                    continue;
                };
                let config = config.clone();
                let runtime = runtime.clone();
                let media = udp.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = handle_connection(stream, source.ip(), udp_port, media, config, runtime).await;
                });
            }
            received = udp.recv_from(&mut datagram) => {
                // Windows reports ICMP port-unreachable from a closed viewer as
                // WSAECONNRESET on the next receive. It belongs to one session and
                // must never terminate the Agent listener.
                if let Ok((length, source)) = received {
                    handle_udp_datagram(
                        &datagram[..length],
                        source,
                        &udp,
                        &runtime,
                        &config,
                    )
                    .await;
                }
            }
        }
    }
}

async fn handle_udp_datagram(
    bytes: &[u8],
    source: SocketAddr,
    socket: &UdpSocket,
    runtime: &AgentRuntime,
    config: &AgentConfig,
) {
    let Ok(packet) = decode_datagram(bytes) else {
        return;
    };
    let Some((host_id, epoch)) = runtime.udp_controller(packet.token, source.ip()) else {
        return;
    };
    if runtime.input_fenced.load(Ordering::SeqCst) {
        return;
    }
    if packet.kind == U_HELLO {
        if packet.payload.len() == 4 {
            let last_frame_id =
                u32::from_le_bytes(packet.payload[..4].try_into().expect("four-byte payload"));
            if let Some(commands) = runtime.peer_sender(packet.token, source.ip()) {
                // Realtime mouse input shares this UDP receive loop. A full
                // bounded feedback channel must never stall pointer delivery.
                let _ = commands.try_send(PeerCommand::UdpHello {
                    address: source,
                    last_frame_id,
                });
            }
        }
        return;
    }
    if packet.kind == U_NACK {
        if let Ok(nack) = decode_nack_datagram(&packet) {
            if let Some(commands) = runtime.peer_sender(packet.token, source.ip()) {
                // NACKs are advisory; dropping one under backpressure is better
                // than blocking the loop that also receives mouse packets.
                let _ = commands.try_send(PeerCommand::VideoNack(nack));
            }
        }
        return;
    }
    if packet.kind == U_SYNC {
        runtime.wait_input_drained().await;
        if let Ok(reply) = encode_datagram(&Datagram {
            flags: 0,
            token: packet.token,
            kind: U_SYNC_ACK,
            payload: packet.payload.clone(),
        }) {
            let _ = socket.send_to(&reply, source).await;
        }
        return;
    }
    if packet.kind == U_CLOCK {
        if let Ok(client_send) = <[u8; 8]>::try_from(packet.payload.as_slice()) {
            let host_recv = wall_time_us();
            let mut payload = Vec::with_capacity(24);
            payload.extend_from_slice(&client_send);
            payload.extend_from_slice(&host_recv.to_le_bytes());
            payload.extend_from_slice(&wall_time_us().to_le_bytes());
            if let Ok(reply) = encode_datagram(&Datagram {
                flags: 0,
                token: packet.token,
                kind: U_CLOCK_ACK,
                payload,
            }) {
                let _ = socket.send_to(&reply, source).await;
            }
        }
        return;
    }
    let Ok((sequence, event)) = decode_udp_event(packet.kind, &packet.payload) else {
        return;
    };
    if matches!(event, InputEvent::MouseAbsolute { .. })
        && !runtime.accept_absolute_sequence(packet.token, sequence)
    {
        return;
    }
    let active = {
        let coordinator = runtime.coordinator.lock().unwrap();
        coordinator.is_controller(host_id, epoch)
            && coordinator.active().is_some_and(|lease| !lease.paused)
    };
    if active && !runtime.enqueue_input(event.clone()) {
        if let Err(error) = config.sink.apply(&event) {
            agent_log(
                config,
                "error",
                "sink_failed",
                &format!("UDP input sink failed: {error}"),
            );
        }
        runtime.input_applied.fetch_add(1, Ordering::SeqCst);
    }
}
async fn handle_connection(
    stream: TcpStream,
    source_ip: IpAddr,
    udp_port: u16,
    media: Arc<UdpSocket>,
    config: AgentConfig,
    runtime: Arc<AgentRuntime>,
) -> Result<(), TransportError> {
    let (mut reader, writer) = stream.into_split();
    let sender = ConnectionSender::new(writer);

    let first = tokio::time::timeout(
        AUTH_READ_TIMEOUT,
        read_frame_limited(&mut reader, PRE_AUTH_MAX_FRAME),
    )
    .await
    .map_err(|_| TransportError::UnexpectedControl("authentication timed out".into()))??;
    let envelope = decode_control_frame(&first)?;
    let request_id = envelope.request_id;
    let (host_id, host_name, password, force) = match envelope.message {
        ControlMessage::Hello {
            protocol,
            host_id,
            host_name,
            password,
            force,
        } => {
            if protocol != PROTOCOL_VERSION {
                sender
                    .send_control(
                        request_id,
                        ControlMessage::HelloAck {
                            protocol: PROTOCOL_VERSION,
                            accepted: false,
                            reject: Some(ControlReject::ProtocolMismatch),
                            agent_id: None,
                            lease_epoch: None,
                            udp_port: None,
                            udp_token: None,
                            display: None,
                        },
                    )
                    .await?;
                return Ok(());
            }
            (HostId(host_id), host_name, password, force)
        }
        _ => {
            return Err(TransportError::UnexpectedControl(
                "first frame must be hello".into(),
            ));
        }
    };

    if !constant_time_eq(password.as_bytes(), config.password.as_bytes()) {
        let delay = runtime.record_auth_failure(source_ip);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        agent_log(
            &config,
            "warn",
            "auth_failed",
            "control connection rejected: bad password",
        );
        sender
            .send_control(
                request_id,
                ControlMessage::HelloAck {
                    protocol: PROTOCOL_VERSION,
                    accepted: false,
                    reject: Some(ControlReject::BadPassword),
                    agent_id: None,
                    lease_epoch: None,
                    udp_port: None,
                    udp_token: None,
                    display: None,
                },
            )
            .await?;
        return Ok(());
    }

    let udp_token = new_udp_token();
    let machine_host_active = config
        .machine_role
        .as_ref()
        .is_some_and(|role| role.host_active().unwrap_or(true));
    let decision = if machine_host_active {
        ClaimDecision::RoleLockedAsHost
    } else {
        let mut coordinator = runtime.coordinator.lock().unwrap();
        coordinator.request_claim(host_id, &host_name, force, now_ms())?
    };
    let epoch = match decision {
        ClaimDecision::RoleLockedAsHost => {
            agent_log(&config, "warn", "claim_rejected", "role locked as Host");
            sender
                .send_control(
                    request_id,
                    ControlMessage::HelloAck {
                        protocol: PROTOCOL_VERSION,
                        accepted: false,
                        reject: Some(ControlReject::RoleLockedAsHost),
                        agent_id: None,
                        lease_epoch: None,
                        udp_port: None,
                        udp_token: None,
                        display: None,
                    },
                )
                .await?;
            return Ok(());
        }
        ClaimDecision::Occupied { .. } => {
            agent_log(
                &config,
                "info",
                "claim_rejected",
                "Agent is already occupied by another controller",
            );
            sender
                .send_control(
                    request_id,
                    ControlMessage::HelloAck {
                        protocol: PROTOCOL_VERSION,
                        accepted: false,
                        reject: Some(ControlReject::Occupied),
                        agent_id: None,
                        lease_epoch: None,
                        udp_port: None,
                        udp_token: None,
                        display: None,
                    },
                )
                .await?;
            return Ok(());
        }
        ClaimDecision::Ready { epoch, .. } => epoch,
    };

    sender
        .send_control(
            request_id,
            ControlMessage::HelloAck {
                protocol: PROTOCOL_VERSION,
                accepted: true,
                reject: None,
                agent_id: Some(config.agent_id),
                lease_epoch: Some(epoch.0),
                udp_port: Some(udp_port),
                udp_token: Some(udp_token),
                display: Some(config.display),
            },
        )
        .await?;

    let confirm = tokio::time::timeout(
        AUTH_READ_TIMEOUT,
        read_frame_limited(&mut reader, PRE_AUTH_MAX_FRAME),
    )
    .await
    .map_err(|_| TransportError::UnexpectedControl("claim confirmation timed out".into()))??;
    let confirm = decode_control_frame(&confirm)?;
    match confirm.message {
        ControlMessage::ClaimConfirm { lease_epoch } if lease_epoch == epoch.0 => {}
        _ => {
            sender
                .send_error(
                    confirm.request_id,
                    "invalid_claim_confirmation",
                    "claim confirmation did not match the pending lease",
                )
                .await?;
            return Ok(());
        }
    }

    let acquired_role = if runtime.has_role_guard() {
        None
    } else if let Some(role) = &config.machine_role {
        match role.acquire_agent() {
            Ok(guard) => Some(guard),
            Err(error) => {
                {
                    let mut coordinator = runtime.coordinator.lock().unwrap();
                    coordinator.cancel_claim(epoch);
                }
                sender
                    .send_error(
                        confirm.request_id,
                        "role_locked_as_host",
                        &error.to_string(),
                    )
                    .await?;
                return Ok(());
            }
        }
    } else {
        None
    };
    let outcome = {
        let mut coordinator = runtime.coordinator.lock().unwrap();
        coordinator.confirm_claim(epoch, now_ms())?
    };
    match outcome {
        ConfirmOutcome::Activated { .. } => {
            if let Some(guard) = acquired_role {
                runtime.install_role_guard(epoch, guard);
            }
            let (peer_tx, peer_rx) = mpsc::channel(8);
            runtime.register_active(host_id, epoch, peer_tx, udp_token, source_ip);
            agent_log(
                &config,
                "info",
                "lease_activated",
                &format!("host={} epoch={} force={force}", host_id.0, epoch.0),
            );
            // The lease is active from this point on. If confirming it to
            // the peer fails (peer just went away), run the full teardown
            // instead of leaking the active lease, coordinator entry and
            // role guard until the Agent process restarts.
            if sender
                .send_control(
                    confirm.request_id,
                    ControlMessage::LeaseGranted {
                        lease_epoch: epoch.0,
                    },
                )
                .await
                .is_err()
            {
                let _ = runtime.cleanup_active(host_id, epoch, &config.sink);
                return Ok(());
            }
            run_active_connection(
                reader,
                sender,
                ActiveContext {
                    config,
                    runtime,
                    host_id,
                    epoch,
                    udp_token,
                    media,
                },
                peer_rx,
            )
            .await
        }
        ConfirmOutcome::ReleaseRequired { old, .. } => {
            drop(acquired_role);
            if let Err(error) = runtime.prepare_force_takeover(old.epoch).await {
                sender
                    .send_error(confirm.request_id, error.code(), error.message())
                    .await?;
                return Ok(());
            }

            let completed = {
                let mut coordinator = runtime.coordinator.lock().unwrap();
                coordinator.complete_takeover(epoch, old.epoch, now_ms())
            };
            let activated = match completed {
                Ok(ConfirmOutcome::Activated {
                    lease, displaced, ..
                }) => (lease, displaced),
                Ok(ConfirmOutcome::ReleaseRequired { .. }) => {
                    runtime.input_fenced.store(false, Ordering::SeqCst);
                    sender
                        .send_error(
                            confirm.request_id,
                            "takeover_state_error",
                            "the takeover did not reach the activation phase",
                        )
                        .await?;
                    return Ok(());
                }
                Err(error) => {
                    runtime.input_fenced.store(false, Ordering::SeqCst);
                    sender
                        .send_error(
                            confirm.request_id,
                            "takeover_state_error",
                            &error.to_string(),
                        )
                        .await?;
                    return Ok(());
                }
            };

            let (peer_tx, peer_rx) = mpsc::channel(8);
            let old_commands = runtime
                .finish_force_takeover(old.epoch, host_id, epoch, peer_tx, udp_token, source_ip);
            if let Some(old_commands) = old_commands {
                let _ = old_commands.send(PeerCommand::Kicked).await;
            }
            let _ = activated.1;
            agent_log(
                &config,
                "info",
                "lease_takeover",
                &format!("host={} epoch={} force={force}", host_id.0, epoch.0),
            );
            // The lease is active from this point on. If confirming it to
            // the peer fails (peer just went away), run the full teardown
            // instead of leaking the active lease, coordinator entry and
            // role guard until the Agent process restarts.
            if sender
                .send_control(
                    confirm.request_id,
                    ControlMessage::LeaseGranted {
                        lease_epoch: epoch.0,
                    },
                )
                .await
                .is_err()
            {
                let _ = runtime.cleanup_active(host_id, epoch, &config.sink);
                return Ok(());
            }
            run_active_connection(
                reader,
                sender,
                ActiveContext {
                    config,
                    runtime,
                    host_id,
                    epoch,
                    udp_token,
                    media,
                },
                peer_rx,
            )
            .await
        }
    }
}

struct ActiveContext {
    config: AgentConfig,
    runtime: Arc<AgentRuntime>,
    host_id: HostId,
    epoch: LeaseEpoch,
    udp_token: u32,
    media: Arc<UdpSocket>,
}

async fn run_active_connection(
    mut reader: OwnedReadHalf,
    sender: ConnectionSender,
    context: ActiveContext,
    mut peer_rx: mpsc::Receiver<PeerCommand>,
) -> Result<(), TransportError> {
    let ActiveContext {
        config,
        runtime,
        host_id,
        epoch,
        udp_token,
        media,
    } = context;
    let keyframe_callback = config
        .video_source
        .as_ref()
        .map(|source| source.request_keyframe.clone());
    let (video_task, video_commands) = if let Some(source) = &config.video_source {
        let frames = source.frames.subscribe();
        let (commands, receiver) = mpsc::channel(32);
        let task = tokio::spawn(run_video_sender(
            frames,
            receiver,
            media,
            udp_token,
            keyframe_callback.clone(),
            source.rate_targets(),
            Arc::clone(&source.set_rate),
        ));
        (Some(task), Some(commands))
    } else {
        (None, None)
    };

    let command_sender = sender.clone();
    let request_keyframe = config
        .video_source
        .as_ref()
        .map(|source| source.request_keyframe.clone());
    let command_sink = config.sink.clone();
    let command_task = tokio::spawn(async move {
        // U_HELLO is both the endpoint announcement and a keepalive. Only the first
        // announcement (or an actual endpoint move) starts a new stream; repeated
        // hello packets from the same viewer must not request keyframes.
        let mut video_endpoint: Option<SocketAddr> = None;
        let mut last_zero_frame_hello: Option<Instant> = None;
        while let Some(command) = peer_rx.recv().await {
            match command {
                PeerCommand::PrepareTakeover(reply) => {
                    let safe = command_sink.release_all().is_ok();
                    let _ = reply.send(safe);
                }
                PeerCommand::UdpHello {
                    address,
                    last_frame_id,
                } => {
                    if video_endpoint != Some(address) {
                        video_endpoint = Some(address);
                        last_zero_frame_hello = Some(Instant::now());
                        if let Some(request_keyframe) = &request_keyframe {
                            request_keyframe();
                        }
                        if let Some(commands) = &video_commands {
                            let _ = commands.send(VideoCommand::Endpoint(address)).await;
                        }
                    } else if last_frame_id == 0 {
                        // The viewer repeats U_HELLO every 50 ms until its first
                        // complete frame. If the first keyframe itself was lost,
                        // ask for another one after two seconds rather than
                        // leaving the viewer black forever.
                        if last_zero_frame_hello
                            .is_none_or(|last| last.elapsed() >= Duration::from_secs(2))
                        {
                            last_zero_frame_hello = Some(Instant::now());
                            if let Some(request_keyframe) = &request_keyframe {
                                request_keyframe();
                            }
                        }
                    } else {
                        last_zero_frame_hello = None;
                    }
                }
                PeerCommand::VideoNack(nack) => {
                    if let Some(commands) = &video_commands {
                        let _ = commands.send(VideoCommand::Retransmit(nack)).await;
                    }
                }
                PeerCommand::Kicked => {
                    let _ = command_sender.send_bye().await;
                    if let Some(commands) = &video_commands {
                        let _ = commands.send(VideoCommand::Stop).await;
                    }
                    return;
                }
            }
        }
    });

    let display_state = Arc::new(Mutex::new(DisplayRollback::default()));
    let result = active_loop(
        &mut reader,
        &sender,
        &config,
        &runtime,
        host_id,
        epoch,
        &display_state,
    )
    .await;
    command_task.abort();
    if let Some(video_task) = video_task {
        video_task.abort();
    }
    let disconnected = runtime.cleanup_active(host_id, epoch, &config.sink);
    agent_log(
        &config,
        if result.is_ok() { "info" } else { "warn" },
        "lease_ended",
        &format!(
            "host={} epoch={} released={} result={}",
            host_id.0,
            epoch.0,
            disconnected,
            match &result {
                Ok(()) => "ok".into(),
                Err(error) => error.to_string(),
            }
        ),
    );
    if let Some(previous) = take_pending_display(&display_state) {
        if let Some(control) = &config.display_control {
            let control = Arc::clone(control);
            let _ = tokio::task::spawn_blocking(move || control.restore(&previous)).await;
        }
    }
    result
}

fn take_pending_display(state: &Mutex<DisplayRollback>) -> Option<DisplayMode> {
    let mut state = state.lock().unwrap();
    state.generation = state.generation.wrapping_add(1);
    state.previous.take()
}

// UULAN's default pacing ceiling. A 1080p/4K single-window stream fits well
// below this, while large keyframes are still paced to avoid overflowing LAN
// switch and Wi-Fi queues. The sender loop remains live between packets, so
// NACK retransmits and keyframe requests are no longer blocked behind a frame.
const VIDEO_PACE_KBPS: u64 = 750_000;
/// Permit at most this much wire time ahead of the clock before yielding back
/// to the async loop. At 750 Mbit/s this is about 16 KB of burst credit, the
/// same limit as uulan's sender; large keyframes are split across bursts so
/// Wi-Fi/switch queues do not receive the whole picture at line rate.
const VIDEO_BURST_US: u64 = 171;
const VIDEO_QUEUE_PACKETS: usize = 8_192;

struct PacedVideo {
    high: VecDeque<Vec<u8>>,
    video: VecDeque<(Vec<u8>, Option<u32>)>,
    next_send: tokio::time::Instant,
    send_errors: u32,
}

impl PacedVideo {
    fn new() -> Self {
        Self {
            high: VecDeque::new(),
            video: VecDeque::new(),
            next_send: tokio::time::Instant::now(),
            send_errors: 0,
        }
    }

    fn clear_video(&mut self) {
        self.video.clear();
    }

    /// Returns false if the backlog forced the incoming prediction frame to
    /// be dropped; the caller must then wait for a fresh keyframe.
    fn push_frame(&mut self, packets: Vec<Vec<u8>>, frame_id: u32, key: bool) -> bool {
        if packets.len() > VIDEO_QUEUE_PACKETS {
            self.video.clear();
            return false;
        }
        if self.video.len().saturating_add(packets.len()) > VIDEO_QUEUE_PACKETS {
            // This only happens if the writer is far behind the capture. A
            // partial tail is undecodable, so clear it. A keyframe can restart
            // immediately; a prediction frame must be dropped.
            self.video.clear();
            if !key {
                return false;
            }
        }
        let last = packets.len().saturating_sub(1);
        for (index, packet) in packets.into_iter().enumerate() {
            self.video
                .push_back((packet, (index == last).then_some(frame_id)));
        }
        true
    }

    fn push_retransmit(&mut self, packets: Vec<Vec<u8>>) {
        if self.high.len().saturating_add(packets.len()) <= VIDEO_QUEUE_PACKETS {
            self.high.extend(packets);
        }
    }

    fn has_work(&self) -> bool {
        !self.high.is_empty() || !self.video.is_empty()
    }

    fn backlog(&self) -> usize {
        self.video.len()
    }

    fn take_send_errors(&mut self) -> u32 {
        std::mem::take(&mut self.send_errors)
    }

    fn next_due(&self) -> Option<tokio::time::Instant> {
        self.has_work().then_some(self.next_send)
    }

    /// Sends everything within the small burst window, prioritising repairs
    /// ahead of new video. Returns the last frame that was fully transmitted.
    fn drain(&mut self, socket: &UdpSocket, destination: SocketAddr) -> Option<u32> {
        let burst = Duration::from_micros(VIDEO_BURST_US);
        let mut completed = None;
        while self.has_work() {
            let now = tokio::time::Instant::now();
            if self.next_send > now + burst {
                break;
            }
            let (packet, frame_end) = if let Some(packet) = self.high.pop_front() {
                (packet, None)
            } else {
                self.video.pop_front().unwrap()
            };
            match socket.try_send_to(&packet, destination) {
                Ok(_) => {
                    let wire_bits = (packet.len() as u64 + 42).saturating_mul(8);
                    let duration_ns = wire_bits.saturating_mul(1_000_000) / VIDEO_PACE_KBPS;
                    self.next_send = self.next_send.max(now) + Duration::from_nanos(duration_ns);
                    if let Some(frame_id) = frame_end {
                        completed = Some(frame_id);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if frame_end.is_some() {
                        self.video.push_front((packet, frame_end));
                    } else {
                        self.high.push_front(packet);
                    }
                    self.next_send = now + Duration::from_millis(1);
                    break;
                }
                Err(_) => {
                    // UDP is lossy. The viewer's NACK or keyframe request will
                    // recover this fragment without blocking the sender, but
                    // repeated local send errors also mean the link is busy.
                    self.send_errors = self.send_errors.saturating_add(1);
                }
            }
        }
        completed
    }
}

const RATE_FLOOR_KBPS: u32 = 2_000;
const RATE_BACKLOG_PACKETS: usize = 192;
const RATE_NACK_THRESHOLD: u32 = 2;
const RATE_CLEAN_WINDOWS: u32 = 8;
const RATE_HOLD_WINDOWS: u32 = 4;

/// Small uulan-style rate controller for the Agent's sender. The profile is
/// the ceiling; packet loss reported by NACKs, pacer backlog, or local UDP
/// send errors cuts the encoder bitrate in 20% steps. After a clean period it
/// probes back up slowly. This prevents a high-bitrate profile from entering a
/// loss -> NACK -> keyframe -> more-loss feedback loop.
#[derive(Debug)]
struct RateAdaptor {
    ceiling: VideoRateTargets,
    current: VideoRateTargets,
    nack_fragments: u32,
    keyframes: u32,
    backlog_peak: usize,
    send_errors: u32,
    clean_windows: u32,
    hold_windows: u32,
    initialized: bool,
}

impl RateAdaptor {
    fn new() -> Self {
        let initial = VideoRateTargets {
            fps: 30,
            kbps: 3_000,
        };
        Self {
            ceiling: initial,
            current: initial,
            nack_fragments: 0,
            keyframes: 0,
            backlog_peak: 0,
            send_errors: 0,
            clean_windows: 0,
            hold_windows: 0,
            initialized: false,
        }
    }

    fn reset_window(&mut self) {
        self.nack_fragments = 0;
        self.keyframes = 0;
        self.backlog_peak = 0;
        self.send_errors = 0;
    }

    fn sync_targets(&mut self, targets: VideoRateTargets) -> Option<VideoRateTargets> {
        if !self.initialized || targets != self.ceiling {
            self.initialized = true;
            self.ceiling = targets;
            self.current = targets;
            self.reset_window();
            self.clean_windows = 0;
            self.hold_windows = 2;
            return Some(targets);
        }
        None
    }

    fn note_nack(&mut self, fragments: usize) {
        self.nack_fragments = self.nack_fragments.saturating_add(fragments.max(1) as u32);
    }

    fn note_keyframe(&mut self) {
        self.keyframes = self.keyframes.saturating_add(1);
    }

    fn note_congestion(&mut self) {
        self.backlog_peak = self.backlog_peak.max(RATE_BACKLOG_PACKETS);
    }

    fn note_backlog(&mut self, packets: usize) {
        self.backlog_peak = self.backlog_peak.max(packets);
    }

    fn note_send_errors(&mut self, errors: u32) {
        self.send_errors = self.send_errors.saturating_add(errors);
    }

    fn tick(&mut self, targets: VideoRateTargets) -> Option<VideoRateTargets> {
        if let Some(changed) = self.sync_targets(targets) {
            return Some(changed);
        }
        // Repeated keyframes in one second mean the viewer is repeatedly
        // losing the reference chain, not just one isolated NACK.
        let congested = self.nack_fragments >= RATE_NACK_THRESHOLD
            || self.keyframes >= 3
            || self.backlog_peak >= RATE_BACKLOG_PACKETS
            || self.send_errors >= 2;
        self.reset_window();
        if congested {
            self.clean_windows = 0;
            self.hold_windows = 2;
            if self.current.kbps > RATE_FLOOR_KBPS {
                let reduced = (self.current.kbps * 4 / 5).max(RATE_FLOOR_KBPS);
                let reduced = reduced.min(self.current.kbps.saturating_sub(1));
                self.current.kbps = reduced;
                return Some(self.current);
            }
            return None;
        }
        if self.hold_windows > 0 {
            self.hold_windows -= 1;
            return None;
        }
        self.clean_windows = self.clean_windows.saturating_add(1);
        if self.clean_windows >= RATE_CLEAN_WINDOWS && self.current.kbps < self.ceiling.kbps {
            self.clean_windows = 0;
            self.hold_windows = RATE_HOLD_WINDOWS;
            let step = (self.current.kbps / 10).max(500);
            self.current.kbps = (self.current.kbps + step).min(self.ceiling.kbps);
            return Some(self.current);
        }
        None
    }
}

async fn run_video_sender(
    mut frames: broadcast::Receiver<EncodedVideoFrame>,
    mut commands: mpsc::Receiver<VideoCommand>,
    socket: Arc<UdpSocket>,
    token: u32,
    request_keyframe: Option<Arc<dyn Fn() + Send + Sync>>,
    rate_targets: Arc<Mutex<VideoRateTargets>>,
    set_rate: Arc<dyn Fn(u32, u32) + Send + Sync>,
) {
    let mut sender = VideoSender::new(token);
    let mut pacer = PacedVideo::new();
    let mut adapt = RateAdaptor::new();
    let mut endpoint: Option<SocketAddr> = None;
    let mut awaiting_key = false;
    let mut last_sent_frame: Option<u32> = None;
    let mut heartbeat = tokio::time::interval(Duration::from_millis(20));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut adapt_tick = tokio::time::interval(Duration::from_secs(1));
    adapt_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let due = pacer
            .next_due()
            .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(60));
        tokio::select! {
            frame = frames.recv() => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // A skipped prediction frame invalidates the reference
                        // chain. Drop queued video and resume at the next
                        // keyframe instead of sending an undecodable tail.
                        pacer.clear_video();
                        awaiting_key = true;
                        if let Some(request) = &request_keyframe {
                            request();
                        }
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                if endpoint.is_none() {
                    continue;
                }
                if frame.key {
                    adapt.note_keyframe();
                }
                if awaiting_key {
                    if !frame.key {
                        continue;
                    }
                    awaiting_key = false;
                }
                if let Ok(packets) =
                    sender.send_frame_at(frame.id, frame.key, false, frame.capture_us, &frame.data)
                {
                    if let Some(frame_id) = sender.last_frame_id() {
                        if !pacer.push_frame(packets, frame_id, frame.key) {
                            adapt.note_congestion();
                            awaiting_key = true;
                            if let Some(request) = &request_keyframe {
                                request();
                            }
                        }
                    }
                }
            }
            command = commands.recv() => {
                match command {
                    Some(VideoCommand::Endpoint(address)) => {
                        if endpoint != Some(address) {
                            endpoint = Some(address);
                            pacer.clear_video();
                            awaiting_key = true;
                            last_sent_frame = None;
                        }
                    }
                    Some(VideoCommand::Retransmit(nack)) => {
                        adapt.note_nack(nack.indices.len());
                        if endpoint.is_some() {
                            if let Ok(packets) = sender.retransmit(&nack) {
                                pacer.push_retransmit(packets);
                            }
                        }
                    }
                    Some(VideoCommand::Stop) | None => return,
                }
            }
            _ = tokio::time::sleep_until(due), if pacer.has_work() => {
                let Some(destination) = endpoint else { continue };
                if let Some(frame_id) = pacer.drain(&socket, destination) {
                    last_sent_frame = Some(frame_id);
                    if let Ok(packet) = encode_heartbeat_datagram(token, frame_id) {
                        let _ = socket.try_send_to(&packet, destination);
                    }
                }
            }
            _ = heartbeat.tick() => {
                // Idle heartbeats also tell the viewer that a frame's tail was
                // lost even when no later frame is being produced.
                if let (Some(destination), Some(frame_id)) = (endpoint, last_sent_frame) {
                    if let Ok(packet) = encode_heartbeat_datagram(token, frame_id) {
                        let _ = socket.try_send_to(&packet, destination);
                    }
                }
            }
            _ = adapt_tick.tick() => {
                let targets = *rate_targets.lock().unwrap();
                adapt.note_backlog(pacer.backlog());
                adapt.note_send_errors(pacer.take_send_errors());
                if let Some(next) = adapt.tick(targets) {
                    (set_rate)(next.fps, next.kbps);
                }
            }
        }
    }
}

async fn active_loop(
    reader: &mut OwnedReadHalf,
    sender: &ConnectionSender,
    config: &AgentConfig,
    runtime: &Arc<AgentRuntime>,
    host_id: HostId,
    epoch: LeaseEpoch,
    display_state: &Arc<Mutex<DisplayRollback>>,
) -> Result<(), TransportError> {
    let mut release_generation: u64 = 0;
    loop {
        let read = tokio::time::timeout(ACTIVE_READ_TIMEOUT, read_frame(reader)).await;
        let frame = match read {
            Ok(Ok(frame)) => frame,
            Ok(Err(TransportError::ConnectionClosed)) => return Ok(()),
            Ok(Err(error)) => return Err(error),
            // Silent for ACTIVE_READ_TIMEOUT: the peer is presumed gone
            // (closed without FIN/RST, or partitioned). Returning here
            // lets the caller tear the lease down and release held input.
            Err(_) => return Ok(()),
        };

        if !controller_matches(runtime, host_id, epoch) {
            let _ = sender.send_bye().await;
            return Ok(());
        }

        match frame.kind {
            T_HIVE => {
                let control = decode_control_frame(&frame)?;
                match control.message {
                    ControlMessage::SetPaused {
                        lease_epoch,
                        paused,
                    } if lease_epoch == epoch.0 => {
                        if paused && config.sink.release_all().is_err() {
                            sender
                                .send_error(
                                    control.request_id,
                                    "release_failed",
                                    "could not confirm release-all before pause",
                                )
                                .await?;
                            continue;
                        }
                        {
                            let mut coordinator = runtime.coordinator.lock().unwrap();
                            let _ = coordinator.set_paused(host_id, epoch, paused, now_ms());
                        }
                        sender
                            .send_control(
                                control.request_id,
                                ControlMessage::Paused {
                                    lease_epoch: epoch.0,
                                    paused,
                                },
                            )
                            .await?;
                    }
                    ControlMessage::SetVideoProfile {
                        lease_epoch,
                        profile,
                    } if lease_epoch == epoch.0 => {
                        // Run the (potentially seconds-long) encoder rebuild
                        // in a background task instead of awaiting it here:
                        // the control loop must stay responsive meanwhile,
                        // above all to ReleaseAll. The reply carries this
                        // request's id, and a builder timeout cancels the
                        // pending build (media-layer generation gate), so a
                        // late install cannot desync Host and Agent state.
                        let task_config = config.clone();
                        let task_sender = sender.clone();
                        let request_id = control.request_id;
                        let epoch_value = epoch.0;
                        tokio::spawn(async move {
                            let display = task_config
                                .display_control
                                .as_ref()
                                .and_then(|control| {
                                    control.modes().ok().map(|(current, _)| current)
                                })
                                .unwrap_or(task_config.display);
                            match negotiate(&profile, &display) {
                                Ok(negotiated) => {
                                    let applied = if let Some(source) = &task_config.video_source {
                                        let set_profile = Arc::clone(&source.set_profile);
                                        tokio::task::spawn_blocking(move || set_profile(profile))
                                            .await
                                            .unwrap_or_else(|error| {
                                                Err(format!("video profile worker failed: {error}"))
                                            })
                                    } else {
                                        Ok(None)
                                    };
                                    match applied {
                                        Ok(first_frame_id) => {
                                            if let Some(source) = &task_config.video_source {
                                                source.set_rate_targets(
                                                    negotiated.fps as u32,
                                                    negotiated.max_kbps,
                                                );
                                            }
                                            agent_log(
                                                &task_config,
                                                "info",
                                                "video_profile",
                                                &format!(
                                                    "applied {profile:?} -> {negotiated:?} first_frame_id={first_frame_id:?}"
                                                ),
                                            );
                                            let _ = task_sender
                                                .send_control(
                                                    request_id,
                                                    ControlMessage::VideoProfileApplied {
                                                        lease_epoch: epoch_value,
                                                        profile,
                                                        negotiated,
                                                        first_frame_id,
                                                    },
                                                )
                                                .await;
                                        }
                                        Err(error) => {
                                            agent_log(
                                                &task_config,
                                                "error",
                                                "video_profile_failed",
                                                &format!("{profile:?}: {error}"),
                                            );
                                            let _ = task_sender
                                                .send_error(
                                                    request_id,
                                                    "video_profile_failed",
                                                    &error,
                                                )
                                                .await;
                                        }
                                    }
                                }
                                Err(error) => {
                                    let _ = task_sender
                                        .send_error(
                                            request_id,
                                            "invalid_video_profile",
                                            &error.to_string(),
                                        )
                                        .await;
                                }
                            }
                        });
                    }
                    ControlMessage::RequestKeyframe { lease_epoch } if lease_epoch == epoch.0 => {
                        if let Some(source) = &config.video_source {
                            (source.request_keyframe)();
                        }
                        sender
                            .send_control(
                                control.request_id,
                                ControlMessage::KeyframeRequested {
                                    lease_epoch: epoch.0,
                                },
                            )
                            .await?;
                    }
                    ControlMessage::SetSink {
                        lease_epoch,
                        selection,
                    } if lease_epoch == epoch.0 => {
                        let result = if let Some(control) = &config.sink_control {
                            let control = Arc::clone(control);
                            tokio::task::spawn_blocking(move || control.switch(selection))
                                .await
                                .unwrap_or(Err(hive_sinks::SinkError::Unavailable))
                        } else if selection == SinkSelection::Software {
                            Ok(SinkStatus {
                                desired: selection,
                                active: Some(config.sink.kind()),
                                hardware_present: false,
                                fallback_active: false,
                                faulted: false,
                                error_count: 0,
                            })
                        } else {
                            Err(hive_sinks::SinkError::Unavailable)
                        };
                        match result {
                            Ok(status) => {
                                agent_log(
                                    config,
                                    "info",
                                    "sink_switched",
                                    &format!(
                                        "desired={:?} active={:?} fallback={} errors={}",
                                        status.desired,
                                        status.active,
                                        status.fallback_active,
                                        status.error_count
                                    ),
                                );
                                sender
                                    .send_control(
                                        control.request_id,
                                        ControlMessage::SinkStatus {
                                            lease_epoch: epoch.0,
                                            status,
                                        },
                                    )
                                    .await?;
                            }
                            Err(error) => {
                                agent_log(
                                    config,
                                    "error",
                                    "sink_switch_failed",
                                    &error.to_string(),
                                );
                                sender
                                    .send_error(
                                        control.request_id,
                                        "sink_switch_failed",
                                        &error.to_string(),
                                    )
                                    .await?;
                            }
                        }
                    }
                    ControlMessage::GetSinkStatus { lease_epoch } if lease_epoch == epoch.0 => {
                        let status = if let Some(control) = &config.sink_control {
                            control.status()
                        } else {
                            SinkStatus {
                                desired: SinkSelection::Software,
                                active: Some(config.sink.kind()),
                                hardware_present: false,
                                fallback_active: false,
                                faulted: false,
                                error_count: 0,
                            }
                        };
                        sender
                            .send_control(
                                control.request_id,
                                ControlMessage::SinkStatus {
                                    lease_epoch: epoch.0,
                                    status,
                                },
                            )
                            .await?;
                    }
                    ControlMessage::RequestDisplayModes { lease_epoch }
                        if lease_epoch == epoch.0 =>
                    {
                        let result = if let Some(control) = &config.display_control {
                            control.modes()
                        } else {
                            Ok((config.display, vec![config.display]))
                        };
                        match result {
                            Ok((current, modes)) => {
                                sender
                                    .send_control(
                                        control.request_id,
                                        ControlMessage::DisplayModes {
                                            lease_epoch: epoch.0,
                                            current,
                                            modes,
                                        },
                                    )
                                    .await?;
                            }
                            Err(message) => {
                                sender
                                    .send_error(
                                        control.request_id,
                                        "display_modes_failed",
                                        &message,
                                    )
                                    .await?;
                            }
                        }
                    }
                    ControlMessage::SetDisplayMode { lease_epoch, mode }
                        if lease_epoch == epoch.0 =>
                    {
                        let Some(display_control) = config.display_control.clone() else {
                            sender
                                .send_error(
                                    control.request_id,
                                    "display_control_unavailable",
                                    "this Agent has no display mode controller",
                                )
                                .await?;
                            continue;
                        };
                        let apply_control = Arc::clone(&display_control);
                        let applied =
                            tokio::task::spawn_blocking(move || apply_control.apply(&mode)).await;
                        let applied = match applied {
                            Ok(result) => result,
                            Err(error) => Err(format!("display worker failed: {error}")),
                        };
                        match applied {
                            Ok((previous, current)) => {
                                let generation = {
                                    let mut state = display_state.lock().unwrap();
                                    state.generation = state.generation.wrapping_add(1);
                                    state.previous = Some(previous);
                                    state.generation
                                };
                                if config.display_rollback_ms > 0 {
                                    let state = display_state.clone();
                                    let control = display_control.clone();
                                    let sender = sender.clone();
                                    let rollback_ms = config.display_rollback_ms;
                                    tokio::spawn(async move {
                                        tokio::time::sleep(Duration::from_millis(u64::from(
                                            rollback_ms,
                                        )))
                                        .await;
                                        let previous = {
                                            let mut state = state.lock().unwrap();
                                            if state.generation == generation {
                                                state.previous.take()
                                            } else {
                                                None
                                            }
                                        };
                                        if let Some(previous) = previous {
                                            let restore_control = Arc::clone(&control);
                                            let restored = tokio::task::spawn_blocking(move || {
                                                restore_control.restore(&previous)
                                            })
                                            .await;
                                            if matches!(restored, Ok(Ok(()))) {
                                                let _ = sender
                                                    .send_control(
                                                        0,
                                                        ControlMessage::DisplayModeRolledBack {
                                                            lease_epoch: epoch.0,
                                                            current: previous,
                                                        },
                                                    )
                                                    .await;
                                            }
                                        }
                                    });
                                }
                                sender
                                    .send_control(
                                        control.request_id,
                                        ControlMessage::DisplayModeApplied {
                                            lease_epoch: epoch.0,
                                            previous,
                                            current,
                                            rollback_ms: config.display_rollback_ms,
                                        },
                                    )
                                    .await?;
                            }
                            Err(message) => {
                                sender
                                    .send_error(control.request_id, "display_mode_failed", &message)
                                    .await?;
                            }
                        }
                    }
                    ControlMessage::ConfirmDisplayMode { lease_epoch }
                        if lease_epoch == epoch.0 =>
                    {
                        let _ = take_pending_display(display_state);
                        sender
                            .send_control(
                                control.request_id,
                                ControlMessage::DisplayModeConfirmed {
                                    lease_epoch: epoch.0,
                                },
                            )
                            .await?;
                    }
                    ControlMessage::RollbackDisplayMode { lease_epoch }
                        if lease_epoch == epoch.0 =>
                    {
                        let Some(previous) = take_pending_display(display_state) else {
                            sender
                                .send_error(
                                    control.request_id,
                                    "no_pending_display_change",
                                    "there is no unconfirmed display change to roll back",
                                )
                                .await?;
                            continue;
                        };
                        let Some(display_control) = &config.display_control else {
                            sender
                                .send_error(
                                    control.request_id,
                                    "display_control_unavailable",
                                    "this Agent has no display mode controller",
                                )
                                .await?;
                            continue;
                        };
                        let restore_control = Arc::clone(display_control);
                        let restored =
                            tokio::task::spawn_blocking(move || restore_control.restore(&previous))
                                .await;
                        let restored = match restored {
                            Ok(result) => result,
                            Err(error) => Err(format!("display worker failed: {error}")),
                        };
                        match restored {
                            Ok(()) => {
                                sender
                                    .send_control(
                                        control.request_id,
                                        ControlMessage::DisplayModeRolledBack {
                                            lease_epoch: epoch.0,
                                            current: previous,
                                        },
                                    )
                                    .await?;
                            }
                            Err(message) => {
                                sender
                                    .send_error(
                                        control.request_id,
                                        "display_rollback_failed",
                                        &message,
                                    )
                                    .await?;
                            }
                        }
                    }
                    ControlMessage::GetClipboardSequence { lease_epoch }
                        if lease_epoch == epoch.0 =>
                    {
                        let sequence = config
                            .clipboard
                            .as_ref()
                            .map(|clipboard| clipboard.sequence())
                            .unwrap_or(0);
                        sender
                            .send_control(
                                control.request_id,
                                ControlMessage::ClipboardSequence {
                                    lease_epoch: epoch.0,
                                    sequence,
                                },
                            )
                            .await?;
                    }
                    ControlMessage::GetClipboard { lease_epoch } if lease_epoch == epoch.0 => {
                        let (sequence, text) = if let Some(clipboard) = &config.clipboard {
                            let clipboard = Arc::clone(clipboard);
                            match tokio::task::spawn_blocking(move || {
                                let text = clipboard.read_text();
                                (clipboard.sequence(), text)
                            })
                            .await
                            {
                                Ok((sequence, Ok(text))) => (sequence, text),
                                Ok((_, Err(message))) => {
                                    sender
                                        .send_error(
                                            control.request_id,
                                            "clipboard_read_failed",
                                            &message,
                                        )
                                        .await?;
                                    continue;
                                }
                                Err(error) => {
                                    sender
                                        .send_error(
                                            control.request_id,
                                            "clipboard_read_failed",
                                            &error.to_string(),
                                        )
                                        .await?;
                                    continue;
                                }
                            }
                        } else {
                            (0, None)
                        };
                        // An oversize clipboard must never terminate the
                        // control connection: encode/frame-length failures
                        // happen before any byte is written, so report a
                        // business error and keep serving this session.
                        match sender
                            .send_control(
                                control.request_id,
                                ControlMessage::ClipboardText {
                                    lease_epoch: epoch.0,
                                    sequence,
                                    text,
                                },
                            )
                            .await
                        {
                            Ok(()) => {}
                            Err(error)
                                if matches!(
                                    error,
                                    TransportError::Io(_) | TransportError::ConnectionClosed
                                ) =>
                            {
                                return Err(error);
                            }
                            Err(_) => {
                                sender
                                    .send_error(
                                        control.request_id,
                                        "clipboard_too_large",
                                        "clipboard text exceeds the control frame limit",
                                    )
                                    .await?;
                            }
                        }
                    }
                    ControlMessage::SetClipboard { lease_epoch, text }
                        if lease_epoch == epoch.0 =>
                    {
                        let Some(clipboard) = &config.clipboard else {
                            sender
                                .send_error(
                                    control.request_id,
                                    "clipboard_unavailable",
                                    "this Agent has no clipboard bridge",
                                )
                                .await?;
                            continue;
                        };
                        let clipboard = Arc::clone(clipboard);
                        let write_result = tokio::task::spawn_blocking(move || {
                            let result = clipboard.write_text(&text);
                            (result, clipboard.sequence())
                        })
                        .await;
                        match write_result {
                            Ok((Ok(()), sequence)) => {
                                sender
                                    .send_control(
                                        control.request_id,
                                        ControlMessage::ClipboardApplied {
                                            lease_epoch: epoch.0,
                                            sequence,
                                        },
                                    )
                                    .await?;
                            }
                            Ok((Err(message), _)) => {
                                sender
                                    .send_error(
                                        control.request_id,
                                        "clipboard_write_failed",
                                        &message,
                                    )
                                    .await?;
                            }
                            Err(error) => {
                                sender
                                    .send_error(
                                        control.request_id,
                                        "clipboard_write_failed",
                                        &error.to_string(),
                                    )
                                    .await?;
                            }
                        }
                    }
                    ControlMessage::SyncBarrier { lease_epoch } if lease_epoch == epoch.0 => {
                        // Preserve barrier semantics: everything the Host
                        // sent over UDP before this barrier on the (already
                        // received) control stream has been applied.
                        runtime.wait_input_drained().await;
                        sender
                            .send_control(
                                control.request_id,
                                ControlMessage::SyncAck {
                                    lease_epoch: epoch.0,
                                },
                            )
                            .await?;
                    }
                    ControlMessage::ReleaseLease { lease_epoch } if lease_epoch == epoch.0 => {
                        match runtime.release_active(host_id, epoch, &config.sink).await {
                            Ok(_) => {
                                let _ = sender
                                    .send_control(
                                        control.request_id,
                                        ControlMessage::LeaseReleased {
                                            lease_epoch: epoch.0,
                                        },
                                    )
                                    .await;
                                return Ok(());
                            }
                            Err(_) => {
                                sender
                                    .send_error(
                                        control.request_id,
                                        "not_controller",
                                        "the lease is no longer active",
                                    )
                                    .await?;
                            }
                        }
                    }
                    ControlMessage::Bye { .. } => return Ok(()),
                    other => {
                        sender
                            .send_error(
                                control.request_id,
                                "unexpected_control",
                                &format!("unexpected control message: {other:?}"),
                            )
                            .await?;
                    }
                }
            }
            _ => {
                let event = decode_tcp_event(&frame)?;
                if runtime.input_fenced.load(Ordering::SeqCst) {
                    continue;
                }
                if matches!(event, InputEvent::ReleaseAll) {
                    release_generation = release_generation.wrapping_add(1);
                    if config.sink.release_all().is_ok() {
                        sender
                            .send_control(
                                0,
                                ControlMessage::InputSafe {
                                    lease_epoch: epoch.0,
                                    generation: release_generation,
                                },
                            )
                            .await?;
                    } else {
                        agent_log(
                            config,
                            "error",
                            "release_failed",
                            "could not release all pressed inputs",
                        );
                        sender
                            .send_error(0, "release_failed", "could not release all pressed inputs")
                            .await?;
                    }
                    continue;
                }
                let paused = {
                    let coordinator = runtime.coordinator.lock().unwrap();
                    coordinator.active().is_some_and(|active| active.paused)
                };
                if paused {
                    continue;
                }
                if let Err(error) = config.sink.apply(&event) {
                    // Input frames are fire-and-forget. Never enqueue an
                    // unsolicited control error for each failed key; the Host
                    // polls the aggregated SinkStatus instead.
                    agent_log(
                        config,
                        "error",
                        "sink_failed",
                        &format!("input sink failed: {error}"),
                    );
                }
            }
        }
    }
}

fn controller_matches(runtime: &AgentRuntime, host_id: HostId, epoch: LeaseEpoch) -> bool {
    runtime
        .coordinator
        .lock()
        .unwrap()
        .is_controller(host_id, epoch)
}

fn decode_control_frame(frame: &Frame) -> Result<ControlEnvelope, TransportError> {
    if frame.kind != T_HIVE {
        return Err(TransportError::UnexpectedControl(
            "expected a Hive control frame".into(),
        ));
    }
    Ok(decode_control(&frame.payload)?)
}

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

impl From<hive_session::lease::LeaseError> for TransportError {
    fn from(error: hive_session::lease::LeaseError) -> Self {
        TransportError::UnexpectedControl(error.to_string())
    }
}

fn new_udp_token() -> u32 {
    let token = Uuid::new_v4().as_u128() as u32;
    if token == 0 {
        1
    } else {
        token
    }
}

/// Constant-time byte equality for the Agent password, so the comparison
/// does not leak the matching prefix length through timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let len = a.len().max(b.len());
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// Progressive delay applied after repeated authentication failures from
/// one source: no delay for the first two, then 250 ms doubling to a 4 s
/// ceiling.
fn auth_failure_delay(failures: u32) -> Duration {
    if failures < 3 {
        return Duration::ZERO;
    }
    let shift = (failures - 3).min(4);
    Duration::from_millis(250 << shift)
}

#[cfg(test)]
mod absolute_sequence_tests {
    use super::AbsoluteSequenceGate;

    #[test]
    fn absolute_mouse_sequence_drops_duplicates_and_reordered_packets() {
        let mut gate = AbsoluteSequenceGate::default();
        assert!(gate.accept(7, 10));
        assert!(!gate.accept(7, 10));
        assert!(!gate.accept(7, 9));
        assert!(gate.accept(7, 11));

        // A new session token starts a fresh sequence even if the old host
        // left a much larger sequence number behind.
        assert!(gate.accept(8, 1));
        assert!(!gate.accept(8, 0));
        assert!(gate.accept(9, u32::MAX - 1));
        assert!(gate.accept(9, u32::MAX));
        assert!(gate.accept(9, 0));
        assert!(gate.accept(9, 1));
        assert!(!gate.accept(9, u32::MAX));
    }
}

#[cfg(test)]
mod rate_adaptor_tests {
    use super::*;

    fn targets(kbps: u32) -> VideoRateTargets {
        VideoRateTargets { fps: 30, kbps }
    }

    #[test]
    fn nacks_cut_bitrate_and_clean_windows_recover_it() {
        let mut adapt = RateAdaptor::new();
        assert_eq!(adapt.tick(targets(3_000)), Some(targets(3_000)));
        adapt.note_nack(3);
        assert_eq!(adapt.tick(targets(3_000)), Some(targets(2_400)));
        // Hold-down prevents an immediate probe after a cut.
        assert_eq!(adapt.tick(targets(3_000)), None);
        assert_eq!(adapt.tick(targets(3_000)), None);
        let mut recovered = None;
        for _ in 0..RATE_CLEAN_WINDOWS {
            recovered = adapt.tick(targets(3_000));
        }
        assert_eq!(recovered, Some(targets(2_900)));
    }

    #[test]
    fn backlog_cuts_but_never_below_floor() {
        let mut adapt = RateAdaptor::new();
        adapt.tick(targets(2_000));
        adapt.note_congestion();
        assert_eq!(adapt.tick(targets(2_000)), None);
        assert_eq!(adapt.current.kbps, RATE_FLOOR_KBPS);
    }

    #[test]
    fn profile_change_resets_controller_to_the_new_ceiling() {
        let mut adapt = RateAdaptor::new();
        adapt.tick(targets(3_000));
        adapt.note_nack(4);
        assert_eq!(adapt.tick(targets(3_000)), Some(targets(2_400)));
        assert_eq!(adapt.tick(targets(6_000)), Some(targets(6_000)));
        assert_eq!(adapt.current.kbps, 6_000);
    }
}

#[cfg(test)]
mod lease_cleanup_tests {
    use super::*;
    use hive_sinks::{RecordingSink, SinkKind};

    #[test]
    fn constant_time_eq_matches_only_identical_secrets() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"secrets"));
        assert!(!constant_time_eq(b"", b"x"));
    }

    #[test]
    fn auth_failure_delay_grows_and_caps() {
        assert_eq!(auth_failure_delay(0), Duration::ZERO);
        assert_eq!(auth_failure_delay(2), Duration::ZERO);
        assert_eq!(auth_failure_delay(3), Duration::from_millis(250));
        assert_eq!(auth_failure_delay(4), Duration::from_millis(500));
        assert_eq!(auth_failure_delay(7), Duration::from_millis(4_000));
        assert_eq!(auth_failure_delay(1_000), Duration::from_millis(4_000));
    }

    #[test]
    fn cleanup_active_frees_lease_peer_and_role_guard() {
        let runtime = AgentRuntime::new(None);
        let host_id = HostId(Uuid::from_u128(77));
        let now = now_ms();
        let epoch = match runtime
            .coordinator
            .lock()
            .unwrap()
            .request_claim(host_id, "host", false, now)
            .unwrap()
        {
            ClaimDecision::Ready { epoch, .. } => epoch,
            other => panic!("expected a ready claim, got {other:?}"),
        };
        runtime
            .coordinator
            .lock()
            .unwrap()
            .confirm_claim(epoch, now)
            .unwrap();
        let (peer_tx, _peer_rx) = mpsc::channel(1);
        runtime.register_active(host_id, epoch, peer_tx, 42, "127.0.0.1".parse().unwrap());
        runtime.install_role_guard(epoch, Box::new(()));

        let sink: Arc<dyn InputSink> = Arc::new(RecordingSink::new(SinkKind::Software));
        assert!(runtime.cleanup_active(host_id, epoch, &sink));
        assert!(runtime.active.lock().unwrap().is_none());
        assert!(runtime.coordinator.lock().unwrap().active().is_none());
        assert!(!runtime.has_role_guard());

        // A fresh claim must succeed immediately instead of seeing the
        // leaked lease as Occupied (the LeaseGranted-send-failure bug).
        let next = runtime
            .coordinator
            .lock()
            .unwrap()
            .request_claim(host_id, "host", false, now_ms())
            .unwrap();
        assert!(matches!(next, ClaimDecision::Ready { .. }));
    }
}
