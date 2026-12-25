use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hive_protocol::control::{
    decode_control, encode_control, ControlEnvelope, ControlMessage, ControlReject,
};
use hive_protocol::frame::Frame;
use hive_protocol::input::{encode_tcp_event, encode_udp_event, InputEvent};
use hive_protocol::sink::{SinkSelection, SinkStatus};
use hive_protocol::udp::{
    decode_datagram, encode_datagram, wall_time_us, Datagram, U_CLOCK, U_CLOCK_ACK, U_HELLO,
    U_SYNC, U_SYNC_ACK,
};
use hive_protocol::video::{AppliedVideoProfile, DisplayMode, VideoProfile};
use hive_protocol::{HostId, LeaseEpoch, ProtocolError, PROTOCOL_VERSION, T_BYE, T_HIVE};
use hive_video::{encode_nack_datagrams, AssembledFrame, ReassemblyEvent, VideoReceiver};
use thiserror::Error;
use tokio::net::{TcpStream, ToSocketAddrs, UdpSocket};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use crate::{read_frame, write_frame, TransportError};

pub const DEFAULT_AGENT_PORT: u16 = 47810;

pub type FrameSink = Arc<dyn Fn(AssembledFrame) + Send + Sync>;

/// uulan-style NTP-lite clock calibration for end-to-end video latency.
/// Samples come from UDP clock pings; the lowest-RTT sample in the recent
/// window wins so transient Wi-Fi queuing does not bias the offset.
#[derive(Default)]
struct ClockSync {
    offset_us: AtomicI64,
    valid: AtomicBool,
    samples: Mutex<VecDeque<(u64, i64)>>,
}

impl ClockSync {
    fn add_sample(&self, rtt_us: u64, offset_us: i64) {
        if rtt_us > 2_000_000 {
            return;
        }
        let mut samples = self.samples.lock().unwrap();
        samples.push_back((rtt_us, offset_us));
        while samples.len() > 32 {
            samples.pop_front();
        }
        if let Some((_, best_offset)) = samples.iter().min_by_key(|(rtt, _)| *rtt) {
            self.offset_us.store(*best_offset, Ordering::Relaxed);
            self.valid.store(true, Ordering::Relaxed);
        }
    }

    fn is_valid(&self) -> bool {
        self.valid.load(Ordering::Relaxed)
    }

    fn host_to_local(&self, host_us: u64) -> Option<u64> {
        if !self.is_valid() {
            return None;
        }
        let local = host_us as i128 - self.offset_us.load(Ordering::Relaxed) as i128;
        (local > 0 && local <= u64::MAX as i128).then_some(local as u64)
    }
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("agent rejected the connection: {0:?}")]
    Rejected(ControlReject),
    #[error("agent error {code}: {message}")]
    Server { code: String, message: String },
    #[error("invalid response from agent: {0}")]
    InvalidResponse(String),
    #[error("control response timed out")]
    TimedOut,
    #[error("another host took over control")]
    Kicked,
    #[error("the UDP video stream ended")]
    VideoClosed,
}

/// Direct, non-blocking UDP sender for mouse motion. uulan sends mouse
/// positions over UDP from the viewer's UI thread instead of waiting for the
/// control/backend loop; newest motion wins and buttons/keys stay reliable.
#[derive(Clone, Debug)]
pub struct MouseSender {
    inner: Arc<MouseSenderInner>,
}

#[derive(Debug)]
struct MouseSenderInner {
    socket: std::net::UdpSocket,
    token: u32,
    sequence: AtomicU32,
}

impl MouseSender {
    fn new(socket: std::net::UdpSocket, token: u32) -> Self {
        Self {
            inner: Arc::new(MouseSenderInner {
                socket,
                token,
                sequence: AtomicU32::new(1),
            }),
        }
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn send(&self, event: &InputEvent) {
        let sequence = self.inner.sequence.fetch_add(1, Ordering::Relaxed).max(1);
        let Ok((kind, payload)) = encode_udp_event(event, sequence) else {
            return;
        };
        let Ok(datagram) = encode_datagram(&Datagram {
            flags: 0,
            token: self.inner.token,
            kind,
            payload,
        }) else {
            return;
        };
        let _ = self.inner.socket.send(&datagram);
    }
}

#[derive(Debug)]
pub struct AgentClient {
    stream: TcpStream,
    host_id: HostId,
    agent_id: Uuid,
    display: DisplayMode,
    lease_epoch: LeaseEpoch,
    next_request_id: u32,
    udp: Arc<UdpSocket>,
    udp_token: u32,
    udp_sequence: u32,
    sync_waiters: Arc<Mutex<HashMap<u32, oneshot::Sender<()>>>>,
    /// Set when a receive timed out mid-frame: the TCP byte stream may now
    /// be positioned mid-envelope, so every later exchange would parse
    /// garbage. The client refuses further control traffic and the caller
    /// is expected to drop (and reconnect) it.
    broken: bool,
    /// Generation of the last confirmed InputSafe (agents that still send
    /// generation 0 are accepted for compatibility).
    last_input_safe_generation: u64,
    keyframe_requested: Arc<AtomicBool>,
    mouse_sender: MouseSender,
    video_rx: mpsc::UnboundedReceiver<AssembledFrame>,
    udp_task: JoinHandle<()>,
}

pub fn normalize_agent_address(input: &str) -> String {
    let value = input.trim();
    if value.is_empty() || value.parse::<SocketAddr>().is_ok() {
        return value.to_owned();
    }
    if value.starts_with('[') {
        return if value.ends_with(']') {
            format!("{value}:{DEFAULT_AGENT_PORT}")
        } else {
            value.to_owned()
        };
    }
    match value.matches(':').count() {
        0 => format!("{value}:{DEFAULT_AGENT_PORT}"),
        1 => value.to_owned(),
        _ => format!("[{value}]:{DEFAULT_AGENT_PORT}"),
    }
}
impl AgentClient {
    /// Checks reachability and credentials without claiming or reserving a
    /// control lease. A full `connect` immediately followed by `drop` leaves
    /// the Agent's reconnect grace reservation bound to that random HostId,
    /// which makes the real console connection fail as `Occupied`.
    pub async fn verify(address: impl ToSocketAddrs, password: &str) -> Result<(), ClientError> {
        let mut stream = TcpStream::connect(address).await?;
        let hello_id = 1;
        send_control(
            &mut stream,
            hello_id,
            ControlMessage::Hello {
                protocol: PROTOCOL_VERSION,
                host_id: HostId::new().0,
                host_name: "HiveControl Host".into(),
                password: password.into(),
                force: false,
            },
        )
        .await?;
        let ack = receive_control(&mut stream).await?;
        if ack.request_id != hello_id {
            return Err(ClientError::InvalidResponse(
                "hello acknowledgement has the wrong request id".into(),
            ));
        }
        match ack.message {
            ControlMessage::HelloAck {
                protocol,
                accepted: true,
                ..
            } if protocol == PROTOCOL_VERSION => Ok(()),
            ControlMessage::HelloAck { reject, .. } => Err(ClientError::Rejected(
                reject.unwrap_or(ControlReject::ProtocolMismatch),
            )),
            _ => Err(ClientError::InvalidResponse(
                "expected hello acknowledgement".into(),
            )),
        }
    }

    pub async fn connect(address: impl ToSocketAddrs, password: &str) -> Result<Self, ClientError> {
        Self::connect_inner(address, password, false, None).await
    }

    pub async fn connect_force(
        address: impl ToSocketAddrs,
        password: &str,
    ) -> Result<Self, ClientError> {
        Self::connect_inner(address, password, true, None).await
    }

    /// Connects using a caller-owned sink for complete frames. HostPool uses
    /// this to deliver frames straight to the render queues without waiting
    /// for the control/backend loop and its clipboard/sink polling.
    pub async fn connect_with_sink(
        address: impl ToSocketAddrs,
        password: &str,
        sink: FrameSink,
    ) -> Result<Self, ClientError> {
        Self::connect_inner(address, password, false, Some(sink)).await
    }

    pub async fn connect_force_with_sink(
        address: impl ToSocketAddrs,
        password: &str,
        sink: FrameSink,
    ) -> Result<Self, ClientError> {
        Self::connect_inner(address, password, true, Some(sink)).await
    }

    async fn connect_inner(
        address: impl ToSocketAddrs,
        password: &str,
        force: bool,
        sink: Option<FrameSink>,
    ) -> Result<Self, ClientError> {
        let mut stream = TcpStream::connect(address).await?;
        let peer = stream.peer_addr()?;
        let host_id = HostId::new();
        let hello_id = 1;
        send_control(
            &mut stream,
            hello_id,
            ControlMessage::Hello {
                protocol: PROTOCOL_VERSION,
                host_id: host_id.0,
                host_name: "HiveControl Host".into(),
                password: password.into(),
                force,
            },
        )
        .await?;

        let ack = receive_control(&mut stream).await?;
        if ack.request_id != hello_id {
            return Err(ClientError::InvalidResponse(
                "hello acknowledgement has the wrong request id".into(),
            ));
        }
        let (agent_id, display, epoch, udp_port, udp_token) = match ack.message {
            ControlMessage::HelloAck {
                protocol,
                accepted,
                reject: _,
                agent_id,
                lease_epoch,
                udp_port,
                udp_token,
                display,
                ..
            } if protocol == PROTOCOL_VERSION && accepted => {
                let epoch = LeaseEpoch(lease_epoch.ok_or_else(|| {
                    ClientError::InvalidResponse("accepted hello omitted lease epoch".into())
                })?);
                let port = udp_port.ok_or_else(|| {
                    ClientError::InvalidResponse("accepted hello omitted UDP port".into())
                })?;
                let agent_id = agent_id.ok_or_else(|| {
                    ClientError::InvalidResponse("accepted hello omitted agent id".into())
                })?;
                let display = display.ok_or_else(|| {
                    ClientError::InvalidResponse("accepted hello omitted display mode".into())
                })?;
                let token = udp_token.ok_or_else(|| {
                    ClientError::InvalidResponse("accepted hello omitted UDP token".into())
                })?;
                (agent_id, display, epoch, port, token)
            }
            ControlMessage::HelloAck { reject, .. } => {
                return Err(ClientError::Rejected(
                    reject.unwrap_or(ControlReject::ProtocolMismatch),
                ));
            }
            _ => {
                return Err(ClientError::InvalidResponse(
                    "expected hello acknowledgement".into(),
                ));
            }
        };

        let confirm_id = 2;
        send_control(
            &mut stream,
            confirm_id,
            ControlMessage::ClaimConfirm {
                lease_epoch: epoch.0,
            },
        )
        .await?;
        let granted = receive_control(&mut stream).await?;
        match granted.message {
            ControlMessage::LeaseGranted { lease_epoch } if lease_epoch == epoch.0 => {}
            ControlMessage::Error { code, message } => {
                return Err(ClientError::Server { code, message });
            }
            _ => {
                return Err(ClientError::InvalidResponse(
                    "expected lease_granted".into(),
                ));
            }
        }

        let bind_addr = match peer {
            SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
            SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
        };
        let udp = Arc::new(UdpSocket::bind(bind_addr).await?);
        udp.connect(SocketAddr::new(peer.ip(), udp_port)).await?;
        let mouse_socket = std::net::UdpSocket::bind(bind_addr)?;
        mouse_socket.connect(SocketAddr::new(peer.ip(), udp_port))?;
        mouse_socket.set_nonblocking(true)?;
        let mouse_sender = MouseSender::new(mouse_socket, udp_token);
        let (video_tx, video_rx) = mpsc::unbounded_channel();
        let frame_sink: FrameSink = match sink {
            Some(sink) => sink,
            None => Arc::new(move |frame| {
                let _ = video_tx.send(frame);
            }),
        };
        let sync_waiters = Arc::new(Mutex::new(HashMap::new()));
        let last_frame_id = Arc::new(AtomicU32::new(0));
        let keyframe_requested = Arc::new(AtomicBool::new(false));
        let udp_task = tokio::spawn(run_udp_receiver(
            udp.clone(),
            udp_token,
            frame_sink,
            sync_waiters.clone(),
            last_frame_id,
            keyframe_requested.clone(),
        ));

        Ok(Self {
            stream,
            host_id,
            agent_id,
            display,
            lease_epoch: epoch,
            next_request_id: 3,
            udp,
            udp_token,
            udp_sequence: 1,
            sync_waiters,
            broken: false,
            last_input_safe_generation: 0,
            keyframe_requested,
            mouse_sender,
            video_rx,
            udp_task,
        })
    }

    pub fn display(&self) -> DisplayMode {
        self.display
    }
    pub fn agent_id(&self) -> Uuid {
        self.agent_id
    }
    pub fn host_id(&self) -> HostId {
        self.host_id
    }

    pub fn lease_epoch(&self) -> LeaseEpoch {
        self.lease_epoch
    }

    pub fn mouse_sender(&self) -> MouseSender {
        self.mouse_sender.clone()
    }

    pub async fn send_input(&mut self, event: &InputEvent) -> Result<(), ClientError> {
        self.ensure_usable()?;
        match event {
            InputEvent::MouseAbsolute { .. } | InputEvent::MouseRelative { .. } => {
                self.mouse_sender.send(event);
            }
            _ => {
                let frame = encode_tcp_event(event)?;
                write_frame(&mut self.stream, &frame).await?;
            }
        }
        Ok(())
    }

    pub async fn sync_udp(&mut self) -> Result<(), ClientError> {
        let sequence = self.next_udp_sequence();
        let (reply, received) = oneshot::channel();
        self.sync_waiters.lock().unwrap().insert(sequence, reply);
        let datagram = encode_datagram(&Datagram {
            flags: 0,
            token: self.udp_token,
            kind: U_SYNC,
            payload: sequence.to_le_bytes().to_vec(),
        })?;
        self.udp.send(&datagram).await?;
        tokio::time::timeout(Duration::from_secs(2), received)
            .await
            .map_err(|_| ClientError::InvalidResponse("UDP sync timed out".into()))?
            .map_err(|_| ClientError::InvalidResponse("UDP receiver stopped".into()))?;
        Ok(())
    }

    pub fn try_recv_video(&mut self) -> Option<AssembledFrame> {
        self.video_rx.try_recv().ok()
    }

    /// The UDP reassembler abandoned an unrecoverable frame and needs a fresh
    /// reference picture. The Host backend turns this into a reliable TCP
    /// keyframe request on its next tick.
    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe_requested.swap(false, Ordering::AcqRel)
    }
    fn ensure_usable(&self) -> Result<(), ClientError> {
        if self.broken {
            return Err(ClientError::InvalidResponse(
                "control connection was desynchronized by an earlier timeout".into(),
            ));
        }
        Ok(())
    }

    async fn receive(&mut self) -> Result<ControlEnvelope, ClientError> {
        self.ensure_usable()?;
        let result = receive_control(&mut self.stream).await;
        if matches!(result, Err(ClientError::TimedOut)) {
            // The timeout may have fired halfway through a frame; the
            // stream position is unrecoverable, so poison the client.
            self.broken = true;
        }
        result
    }

    pub async fn recv_video(&mut self) -> Result<AssembledFrame, ClientError> {
        self.video_rx.recv().await.ok_or(ClientError::VideoClosed)
    }

    pub async fn set_paused(&mut self, paused: bool) -> Result<(), ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::SetPaused {
                lease_epoch: self.lease_epoch.0,
                paused,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::Paused {
                    lease_epoch,
                    paused: actual,
                } if lease_epoch == self.lease_epoch.0 && actual == paused => {
                    return Ok(());
                }
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                ControlMessage::InputSafe { .. } => continue,
                _ => {
                    return Err(ClientError::InvalidResponse(
                        "expected pause acknowledgement".into(),
                    ));
                }
            }
        }
    }

    pub async fn set_video_profile(
        &mut self,
        profile: VideoProfile,
    ) -> Result<AppliedVideoProfile, ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::SetVideoProfile {
                lease_epoch: self.lease_epoch.0,
                profile,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::VideoProfileApplied {
                    lease_epoch,
                    negotiated,
                    first_frame_id,
                    ..
                } if lease_epoch == self.lease_epoch.0 => {
                    return Ok(AppliedVideoProfile {
                        negotiated,
                        first_frame_id,
                    });
                }
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    pub async fn request_keyframe(&mut self) -> Result<(), ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::RequestKeyframe {
                lease_epoch: self.lease_epoch.0,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::KeyframeRequested { lease_epoch }
                    if lease_epoch == self.lease_epoch.0 =>
                {
                    self.keyframe_requested.store(false, Ordering::Release);
                    return Ok(());
                }
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    pub async fn set_sink(&mut self, selection: SinkSelection) -> Result<SinkStatus, ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::SetSink {
                lease_epoch: self.lease_epoch.0,
                selection,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::SinkStatus {
                    lease_epoch,
                    status,
                } if lease_epoch == self.lease_epoch.0 => return Ok(status),
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }
    pub async fn sink_status(&mut self) -> Result<SinkStatus, ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::GetSinkStatus {
                lease_epoch: self.lease_epoch.0,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::SinkStatus {
                    lease_epoch,
                    status,
                } if lease_epoch == self.lease_epoch.0 => return Ok(status),
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }
    pub async fn display_modes(&mut self) -> Result<(DisplayMode, Vec<DisplayMode>), ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::RequestDisplayModes {
                lease_epoch: self.lease_epoch.0,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::DisplayModes {
                    lease_epoch,
                    current,
                    modes,
                } if lease_epoch == self.lease_epoch.0 => return Ok((current, modes)),
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    pub async fn set_display_mode(
        &mut self,
        mode: DisplayMode,
    ) -> Result<(DisplayMode, DisplayMode, u32), ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::SetDisplayMode {
                lease_epoch: self.lease_epoch.0,
                mode,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::DisplayModeApplied {
                    lease_epoch,
                    previous,
                    current,
                    rollback_ms,
                } if lease_epoch == self.lease_epoch.0 => {
                    return Ok((previous, current, rollback_ms));
                }
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    pub async fn confirm_display_mode(&mut self) -> Result<(), ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::ConfirmDisplayMode {
                lease_epoch: self.lease_epoch.0,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::DisplayModeConfirmed { lease_epoch }
                    if lease_epoch == self.lease_epoch.0 =>
                {
                    return Ok(());
                }
                ControlMessage::DisplayModeRolledBack { .. } => {
                    return Err(ClientError::Server {
                        code: "display_rolled_back".into(),
                        message: "the display change rolled back before it was confirmed".into(),
                    });
                }
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    pub async fn rollback_display_mode(&mut self) -> Result<DisplayMode, ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::RollbackDisplayMode {
                lease_epoch: self.lease_epoch.0,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::DisplayModeRolledBack {
                    lease_epoch,
                    current,
                } if lease_epoch == self.lease_epoch.0 => return Ok(current),
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }
    pub async fn get_clipboard(&mut self) -> Result<(u32, Option<String>), ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::GetClipboard {
                lease_epoch: self.lease_epoch.0,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::ClipboardText {
                    lease_epoch,
                    sequence,
                    text,
                } if lease_epoch == self.lease_epoch.0 => return Ok((sequence, text)),
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    /// Polls only the remote clipboard sequence number; the full text is
    /// fetched with `get_clipboard` only when the sequence changes.
    pub async fn get_clipboard_sequence(&mut self) -> Result<u32, ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::GetClipboardSequence {
                lease_epoch: self.lease_epoch.0,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::ClipboardSequence {
                    lease_epoch,
                    sequence,
                } if lease_epoch == self.lease_epoch.0 => return Ok(sequence),
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    pub async fn set_clipboard(&mut self, text: String) -> Result<u32, ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::SetClipboard {
                lease_epoch: self.lease_epoch.0,
                text,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::ClipboardApplied {
                    lease_epoch,
                    sequence,
                } if lease_epoch == self.lease_epoch.0 => return Ok(sequence),
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }
    pub async fn sync(&mut self) -> Result<(), ClientError> {
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::SyncBarrier {
                lease_epoch: self.lease_epoch.0,
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::SyncAck { lease_epoch } if lease_epoch == self.lease_epoch.0 => {
                    return Ok(());
                }
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    /// Sends `ReleaseLease` without waiting for the confirmation. Used while
    /// tearing down a viewer: TCP preserves ordering, so even if the socket is
    /// closed immediately afterwards the Agent processes the release before
    /// EOF and clears the lease without arming reconnect grace.
    pub(crate) async fn send_release_lease(&mut self) -> Result<u32, ClientError> {
        self.ensure_usable()?;
        let request_id = self.next_id();
        send_control(
            &mut self.stream,
            request_id,
            ControlMessage::ReleaseLease {
                lease_epoch: self.lease_epoch.0,
            },
        )
        .await?;
        Ok(request_id)
    }

    /// Waits for the `LeaseReleased` acknowledgement matching a previously sent
    /// `ReleaseLease` request.
    pub(crate) async fn wait_release_ack(&mut self, request_id: u32) -> Result<(), ClientError> {
        loop {
            let response = self.receive().await?;
            if !response_matches(&response, request_id) {
                continue;
            }
            match response.message {
                ControlMessage::LeaseReleased { lease_epoch }
                    if lease_epoch == self.lease_epoch.0 =>
                {
                    return Ok(());
                }
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    /// Gracefully gives the lease back and waits for the Agent to confirm it
    /// was removed (so the next console can connect immediately even with a
    /// different HostId, without the 5-second reconnect grace claiming the
    /// Agent is still occupied).
    pub async fn release_lease(&mut self) -> Result<(), ClientError> {
        let request_id = self.send_release_lease().await?;
        self.wait_release_ack(request_id).await
    }

    pub async fn release_all(&mut self) -> Result<(), ClientError> {
        write_frame(
            &mut self.stream,
            &Frame {
                kind: hive_protocol::input::T_RELEASE_ALL,
                payload: Vec::new(),
            },
        )
        .await?;
        loop {
            let response = self.receive().await?;
            match response.message {
                ControlMessage::InputSafe {
                    lease_epoch,
                    generation,
                } if lease_epoch == self.lease_epoch.0
                    && input_safe_matches(generation, self.last_input_safe_generation) =>
                {
                    if generation != 0 {
                        self.last_input_safe_generation = generation;
                    }
                    return Ok(());
                }
                ControlMessage::Error { code, message } => {
                    return Err(ClientError::Server { code, message });
                }
                _ => continue,
            }
        }
    }

    fn next_id(&mut self) -> u32 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        id
    }

    fn next_udp_sequence(&mut self) -> u32 {
        let sequence = self.udp_sequence;
        self.udp_sequence = self.udp_sequence.wrapping_add(1).max(1);
        sequence
    }
}

impl Drop for AgentClient {
    fn drop(&mut self) {
        self.udp_task.abort();
    }
}

async fn run_udp_receiver(
    socket: Arc<UdpSocket>,
    token: u32,
    frames: FrameSink,
    waiters: Arc<Mutex<HashMap<u32, oneshot::Sender<()>>>>,
    last_frame_id: Arc<AtomicU32>,
    keyframe_requested: Arc<AtomicBool>,
) {
    let mut video = VideoReceiver::new(token);
    let clock = ClockSync::default();
    let mut buffer = [0u8; 2048];
    let mut tick = tokio::time::interval(Duration::from_millis(2));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let started = Instant::now();
    let mut last_clock = Instant::now();
    let mut last_hello = Instant::now();
    let mut hello_sent = false;
    let _ = send_udp_clock(&socket, token).await;

    loop {
        tokio::select! {
            received = socket.recv(&mut buffer) => {
                let Ok(length) = received else { continue };
                let Ok(packet) = decode_datagram(&buffer[..length]) else { continue };
                if packet.token != token {
                    continue;
                }
                if packet.kind == U_SYNC_ACK {
                    if let Ok(bytes) = <[u8; 4]>::try_from(packet.payload.as_slice()) {
                        let sequence = u32::from_le_bytes(bytes);
                        if let Some(waiter) = waiters.lock().unwrap().remove(&sequence) {
                            let _ = waiter.send(());
                        }
                    }
                    continue;
                }
                if packet.kind == U_CLOCK_ACK {
                    if let Ok(bytes) = <[u8; 24]>::try_from(packet.payload.as_slice()) {
                        let c1 = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
                        let h2 = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                        let h3 = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
                        let c4 = wall_time_us();
                        let host_proc = h3.saturating_sub(h2);
                        let rtt = c4.saturating_sub(c1).saturating_sub(host_proc);
                        let offset = ((h2 as i128 - c1 as i128) + (h3 as i128 - c4 as i128)) / 2;
                        clock.add_sample(rtt, offset as i64);
                    }
                    continue;
                }
                if let Ok(events) = video.receive(&packet, udp_now_ms()) {
                    dispatch_video_events(
                        events,
                        token,
                        &socket,
                        &frames,
                        &clock,
                        &last_frame_id,
                        &keyframe_requested,
                    )
                    .await;
                }
            }
            _ = tick.tick() => {
                if let Ok(events) = video.poll(udp_now_ms()) {
                    dispatch_video_events(
                        events,
                        token,
                        &socket,
                        &frames,
                        &clock,
                        &last_frame_id,
                        &keyframe_requested,
                    )
                    .await;
                }
                if last_clock.elapsed() >= Duration::from_millis(250) {
                    last_clock = Instant::now();
                    let _ = send_udp_clock(&socket, token).await;
                }
                // Give the first clock round-trip a chance to finish before
                // requesting video, so the first frames already carry a
                // calibrated local capture timestamp.
                let hello_every = if last_frame_id.load(Ordering::Relaxed) == 0 {
                    Duration::from_millis(50)
                } else {
                    Duration::from_secs(1)
                };
                let clock_ready = clock.is_valid() || started.elapsed() >= Duration::from_millis(250);
                if (!hello_sent && clock_ready)
                    || (hello_sent && last_hello.elapsed() >= hello_every)
                {
                    last_hello = Instant::now();
                    hello_sent = true;
                    let last = last_frame_id.load(Ordering::Relaxed);
                    let _ = send_udp_hello(&socket, token, last).await;
                }
            }
        }
    }
}

async fn dispatch_video_events(
    events: Vec<ReassemblyEvent>,
    token: u32,
    socket: &UdpSocket,
    frames: &FrameSink,
    clock: &ClockSync,
    last_frame_id: &AtomicU32,
    keyframe_requested: &AtomicBool,
) {
    for event in events {
        match event {
            ReassemblyEvent::Frame(mut frame) => {
                last_frame_id.store(frame.id, Ordering::Relaxed);
                // uulan converts capture time with the calibrated host→local
                // offset before the frame reaches the renderer.
                frame.capture_us = clock.host_to_local(frame.capture_us).unwrap_or(0);
                frames(frame);
            }
            ReassemblyEvent::Nack(nack) => {
                // A large loss can need far more indices than fit in one
                // datagram; send them as several bounded datagrams.
                if let Ok(packets) = encode_nack_datagrams(token, &nack) {
                    for packet in packets {
                        let _ = socket.send(&packet).await;
                    }
                }
            }
            ReassemblyEvent::NeedKeyframe => {
                keyframe_requested.store(true, Ordering::Release);
            }
        }
    }
}

async fn send_udp_clock(socket: &UdpSocket, token: u32) -> Result<(), ClientError> {
    let datagram = encode_datagram(&Datagram {
        flags: 0,
        token,
        kind: U_CLOCK,
        payload: wall_time_us().to_le_bytes().to_vec(),
    })?;
    socket.send(&datagram).await?;
    Ok(())
}

async fn send_udp_hello(
    socket: &UdpSocket,
    token: u32,
    last_frame_id: u32,
) -> Result<(), ClientError> {
    let datagram = encode_datagram(&Datagram {
        flags: 0,
        token,
        kind: U_HELLO,
        payload: last_frame_id.to_le_bytes().to_vec(),
    })?;
    socket.send(&datagram).await?;
    Ok(())
}

fn udp_now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

async fn send_control(
    stream: &mut TcpStream,
    request_id: u32,
    message: ControlMessage,
) -> Result<(), ClientError> {
    let payload = encode_control(&ControlEnvelope {
        version: PROTOCOL_VERSION,
        request_id,
        message,
    })?;
    write_frame(
        stream,
        &Frame {
            kind: T_HIVE,
            payload,
        },
    )
    .await?;
    Ok(())
}

async fn receive_control(stream: &mut TcpStream) -> Result<ControlEnvelope, ClientError> {
    let frame = tokio::time::timeout(Duration::from_secs(5), read_frame(stream))
        .await
        .map_err(|_| ClientError::TimedOut)??;
    if frame.kind == T_BYE {
        return Err(ClientError::Kicked);
    }
    if frame.kind != T_HIVE {
        return Err(ClientError::InvalidResponse(
            "expected a Hive control frame".into(),
        ));
    }
    Ok(decode_control(&frame.payload)?)
}

/// A response belongs to the pending request when it carries the request's
/// id. Unsolicited agent events use id 0 and are handled by the callers'
/// match arms (or discarded there); a nonzero mismatched id is a late
/// response to an earlier, already-timed-out request and must never be
/// accepted as this request's result.
fn response_matches(response: &ControlEnvelope, expected_request_id: u32) -> bool {
    response.request_id == 0 || response.request_id == expected_request_id
}

/// InputSafe confirmations carry a per-release generation so a stale
/// confirmation from a previous release cannot satisfy the current one.
/// Generation 0 is the legacy value sent by older Agents and is accepted.
fn input_safe_matches(generation: u64, last_confirmed: u64) -> bool {
    generation == 0 || generation == last_confirmed.wrapping_add(1)
}

impl From<std::io::Error> for ClientError {
    fn from(error: std::io::Error) -> Self {
        Self::Transport(TransportError::Io(error))
    }
}

impl From<ProtocolError> for ClientError {
    fn from(error: ProtocolError) -> Self {
        Self::Transport(TransportError::Protocol(error))
    }
}

#[cfg(test)]
mod address_tests {
    use super::normalize_agent_address;

    #[test]
    fn manual_addresses_accept_default_port_and_ipv6_forms() {
        assert_eq!(
            normalize_agent_address("192.168.1.20"),
            "192.168.1.20:47810"
        );
        assert_eq!(
            normalize_agent_address("pc-lab.example:50000"),
            "pc-lab.example:50000"
        );
        assert_eq!(
            normalize_agent_address("[fe80::1]:50000"),
            "[fe80::1]:50000"
        );
        assert_eq!(normalize_agent_address("[fe80::1]"), "[fe80::1]:47810");
        assert_eq!(normalize_agent_address("fe80::1"), "[fe80::1]:47810");
        assert_eq!(normalize_agent_address(""), "");
    }
}

#[cfg(test)]
mod clock_sync_tests {
    use super::*;

    #[test]
    fn clock_sync_translates_host_capture_time_to_local_time() {
        let clock = ClockSync::default();
        assert_eq!(clock.host_to_local(5_000), None);
        // c1=1000, h2=2100, h3=2110, c4=3010 => offset=100, rtt=1990.
        clock.add_sample(1_990, 100);
        assert_eq!(clock.host_to_local(5_000), Some(4_900));
    }

    #[test]
    fn clock_sync_prefers_the_lowest_rtt_sample() {
        let clock = ClockSync::default();
        clock.add_sample(5_000, 400);
        clock.add_sample(300, -25);
        assert_eq!(clock.host_to_local(1_000), Some(1_025));
    }
}

#[cfg(test)]
mod response_filter_tests {
    use super::*;
    use hive_protocol::control::ControlMessage;

    fn envelope(request_id: u32) -> ControlEnvelope {
        ControlEnvelope {
            version: PROTOCOL_VERSION,
            request_id,
            message: ControlMessage::SyncAck { lease_epoch: 1 },
        }
    }

    #[test]
    fn mismatched_nonzero_request_ids_are_rejected() {
        assert!(response_matches(&envelope(7), 7));
        assert!(!response_matches(&envelope(6), 7));
        // Unsolicited events carry id 0 and stay routable.
        assert!(response_matches(&envelope(0), 7));
    }

    #[test]
    fn stale_input_safe_generations_are_rejected() {
        assert!(input_safe_matches(1, 0));
        assert!(!input_safe_matches(1, 1), "replay of the last confirmation");
        assert!(input_safe_matches(2, 1));
        assert!(
            input_safe_matches(0, 5),
            "legacy generation 0 stays accepted"
        );
    }
}
