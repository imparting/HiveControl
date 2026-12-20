//! Low-traffic LAN presence.
//!
//! Agents and Controllers send jittered Announce heartbeats and explicit Bye
//! packets. Controllers also run the legacy Query/Reply reconciliation at a
//! much slower cadence and on demand, so old Agents remain discoverable and
//! a lost Announcement cannot keep a device missing until its next heartbeat.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hive_protocol::discovery::{
    decode_announce, decode_bye, decode_reply, decode_request, encode_announce, encode_bye,
    encode_reply, encode_request, DiscoveryReply, PresenceMessage, PresenceRole,
};
use hive_protocol::sink::SinkStatus;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, Instant};
use uuid::Uuid;

use crate::discovery::{default_ipv4_targets, discover_once, local_nets, DiscoveredAgent};

pub const PRESENCE_HEARTBEAT_MIN: Duration = Duration::from_secs(24);
pub const PRESENCE_HEARTBEAT_MAX: Duration = Duration::from_secs(36);
pub const PRESENCE_TTL: Duration = Duration::from_secs(90);
pub const PRESENCE_CONFIRM_GRACE: Duration = Duration::from_secs(3);
pub const PRESENCE_STATE_POLL: Duration = Duration::from_secs(1);
pub const PRESENCE_SWEEP_INTERVAL: Duration = Duration::from_secs(1);
pub const PRESENCE_INTERFACE_POLL: Duration = Duration::from_secs(5);
pub const PRESENCE_RECONCILE_MIN: Duration = Duration::from_secs(240);
pub const PRESENCE_RECONCILE_MAX: Duration = Duration::from_secs(360);
pub const PRESENCE_LEGACY_RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
pub const PRESENCE_QUERY_TIMEOUT: Duration = Duration::from_millis(900);
pub const PRESENCE_BYE_REPEAT: usize = 3;
pub const PRESENCE_BYE_GAP: Duration = Duration::from_millis(100);
const CONTROLLER_BIND_ATTEMPTS: usize = 25;
const CONTROLLER_BIND_RETRY: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredController {
    pub address: SocketAddr,
    pub agent_id: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PresenceSnapshot {
    pub agents: Vec<DiscoveredAgent>,
    pub controllers: Vec<DiscoveredController>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresenceEvent {
    Snapshot(PresenceSnapshot),
    ReconcileStarted,
    ReconcileFinished(Result<(), String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerCommand {
    ReconcileNow,
    Shutdown,
}

fn io_protocol_error(error: hive_protocol::discovery::DiscoveryError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error)
}

struct PresencePublisher {
    role: PresenceRole,
    boot_id: Uuid,
    seq: u64,
    reply: DiscoveryReply,
}

impl PresencePublisher {
    fn new(role: PresenceRole, reply: DiscoveryReply) -> Self {
        Self {
            role,
            boot_id: Uuid::new_v4(),
            seq: 0,
            reply,
        }
    }

    fn set_reply(&mut self, reply: DiscoveryReply) {
        self.reply = reply;
    }

    fn next_packet(&mut self) -> PresenceMessage {
        self.seq = self.seq.saturating_add(1);
        PresenceMessage {
            role: self.role,
            boot_id: self.boot_id,
            seq: self.seq,
            reply: self.reply.clone(),
        }
    }
}

/// Small non-cryptographic PRNG used only to spread heartbeats and slow
/// reconciliations across the LAN so freshly booted machines do not pulse in
/// lockstep.
struct Jitter(u64);

impl Jitter {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9e3779b97f4a7c15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value >> 12;
        value ^= value << 25;
        value ^= value >> 27;
        self.0 = value;
        value.wrapping_mul(0x2545f4914f6cdd1d)
    }

    fn duration_between(&mut self, min: Duration, max: Duration) -> Duration {
        let min_ms = min.as_millis() as u64;
        let max_ms = max.as_millis().max(min.as_millis()) as u64;
        let span = max_ms.saturating_sub(min_ms).saturating_add(1);
        Duration::from_millis(min_ms + self.next_u64() % span)
    }
}

fn seed_for(boot_id: Uuid) -> u64 {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or_default();
    time ^ (boot_id.as_u128() as u64) ^ u64::from(std::process::id()).rotate_left(17)
}

/// Sends one datagram to the loopback/global broadcast targets plus each
/// non-tunnel IPv4 interface's directed broadcast. A socket bound to a
/// specific interface is required on multi-homed Windows hosts; the default
/// route socket alone only reaches one subnet.
async fn broadcast_packet(packet: &[u8], port: u16) -> io::Result<()> {
    let main = UdpSocket::bind("0.0.0.0:0").await?;
    main.set_broadcast(true)?;
    for target in default_ipv4_targets(port) {
        let _ = main.send_to(packet, target).await;
    }

    for net in local_nets().into_iter().filter(|net| !net.tunnel) {
        let ip = Ipv4Addr::from(net.ip);
        if ip.is_loopback() || ip.is_unspecified() {
            continue;
        }
        let Ok(socket) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(ip), 0)).await else {
            continue;
        };
        if socket.set_broadcast(true).is_err() {
            continue;
        }
        let subnet = Ipv4Addr::from(net.ip | !net.mask);
        let mut targets = vec![
            SocketAddr::from(([255, 255, 255, 255], port)),
            SocketAddr::new(IpAddr::V4(subnet), port),
        ];
        targets.sort_by_key(|address| match address.ip() {
            IpAddr::V4(ip) => (u32::from(ip), address.port()),
            IpAddr::V6(_) => (u32::MAX, address.port()),
        });
        targets.dedup();
        for target in targets {
            let _ = socket.send_to(packet, target).await;
        }
    }
    Ok(())
}

async fn send_bye_with_retries(publisher: &mut PresencePublisher, port: u16) -> io::Result<()> {
    let packet = encode_bye(&publisher.next_packet()).map_err(io_protocol_error)?;
    for index in 0..PRESENCE_BYE_REPEAT {
        let _ = broadcast_packet(&packet, port).await;
        if index + 1 < PRESENCE_BYE_REPEAT {
            tokio::time::sleep(PRESENCE_BYE_GAP).await;
        }
    }
    Ok(())
}

fn local_interface_fingerprint() -> Vec<(u32, u32)> {
    let mut nets: Vec<(u32, u32)> = local_nets()
        .into_iter()
        .filter(|net| !net.tunnel)
        .map(|net| (net.ip, net.mask))
        .collect();
    nets.sort_unstable();
    nets.dedup();
    nets
}

/// Publishes an Agent's state for the lifetime of the Agent worker.
/// Startup, state changes, and 30s-class jittered heartbeats are announced;
/// the stop future triggers three best-effort Bye datagrams.
pub async fn publish_agent_presence(
    mut current: impl FnMut() -> DiscoveryReply + Send,
    port: u16,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    let mut publisher = PresencePublisher::new(PresenceRole::Agent, current());
    let mut jitter = Jitter::new(seed_for(publisher.boot_id));
    let startup = encode_announce(&publisher.next_packet()).map_err(io_protocol_error)?;
    let _ = broadcast_packet(&startup, port).await;

    let mut next_heartbeat =
        Instant::now() + jitter.duration_between(PRESENCE_HEARTBEAT_MIN, PRESENCE_HEARTBEAT_MAX);
    let mut next_poll = Instant::now() + PRESENCE_STATE_POLL;
    tokio::pin!(stop);

    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = sleep_until(next_poll) => {
                let reply = current();
                if reply != publisher.reply {
                    publisher.set_reply(reply);
                    let packet = encode_announce(&publisher.next_packet())
                        .map_err(io_protocol_error)?;
                    let _ = broadcast_packet(&packet, port).await;
                    next_heartbeat = Instant::now()
                        + jitter.duration_between(PRESENCE_HEARTBEAT_MIN, PRESENCE_HEARTBEAT_MAX);
                }
                next_poll = Instant::now() + PRESENCE_STATE_POLL;
            }
            _ = sleep_until(next_heartbeat) => {
                publisher.set_reply(current());
                let packet = encode_announce(&publisher.next_packet())
                    .map_err(io_protocol_error)?;
                let _ = broadcast_packet(&packet, port).await;
                next_heartbeat = Instant::now()
                    + jitter.duration_between(PRESENCE_HEARTBEAT_MIN, PRESENCE_HEARTBEAT_MAX);
            }
        }
    }

    send_bye_with_retries(&mut publisher, port).await
}
#[derive(Debug, Clone)]
struct PeerRecord {
    role: PresenceRole,
    address: SocketAddr,
    reply: DiscoveryReply,
    last_seen: Instant,
    announced: bool,
    boot_id: Option<Uuid>,
    seq: Option<u64>,
    tombstone: bool,
    tombstone_at: Option<Instant>,
    confirm_sent: Option<Instant>,
    legacy_misses: u8,
}

struct PeerBook {
    local_id: Uuid,
    discovery_port: u16,
    peers: BTreeMap<Uuid, PeerRecord>,
}

impl PeerBook {
    fn new(local_id: Uuid, discovery_port: u16) -> Self {
        Self {
            local_id,
            discovery_port,
            peers: BTreeMap::new(),
        }
    }

    fn snapshot(&self) -> PresenceSnapshot {
        let mut snapshot = PresenceSnapshot::default();
        for record in self.peers.values() {
            if record.tombstone || record.reply.agent_id == self.local_id {
                continue;
            }
            match record.role {
                PresenceRole::Agent if record.reply.agent_enabled => {
                    snapshot.agents.push(DiscoveredAgent {
                        address: record.address,
                        reply: record.reply.clone(),
                    });
                }
                PresenceRole::Controller => snapshot.controllers.push(DiscoveredController {
                    address: record.address,
                    agent_id: record.reply.agent_id,
                    name: record.reply.name.clone(),
                }),
                PresenceRole::Agent => {}
            }
        }
        snapshot
            .agents
            .sort_by_key(|agent| (agent.reply.name.to_lowercase(), agent.reply.agent_id));
        snapshot
            .controllers
            .sort_by_key(|controller| (controller.name.to_lowercase(), controller.agent_id));
        snapshot
    }

    fn has_legacy_agents(&self) -> bool {
        self.peers.values().any(|record| {
            !record.tombstone && !record.announced && record.role == PresenceRole::Agent
        })
    }

    fn preferred_address(current: SocketAddr, incoming: SocketAddr) -> SocketAddr {
        if current.ip().is_loopback() && !incoming.ip().is_loopback() {
            incoming
        } else {
            current
        }
    }

    fn apply_announcement(
        &mut self,
        message: PresenceMessage,
        source: SocketAddr,
        now: Instant,
    ) -> bool {
        let agent_id = message.reply.agent_id;
        if agent_id == self.local_id {
            return false;
        }
        match self.peers.entry(agent_id) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let record = entry.get_mut();
                if record.boot_id == Some(message.boot_id)
                    && record.seq.is_some_and(|known| message.seq <= known)
                {
                    return false;
                }
                let visible_changed = record.tombstone
                    || record.role != message.role
                    || record.reply != message.reply
                    || record.address != source;
                record.role = message.role;
                record.address = source;
                record.reply = message.reply;
                record.last_seen = now;
                record.announced = true;
                record.boot_id = Some(message.boot_id);
                record.seq = Some(message.seq);
                record.tombstone = false;
                record.tombstone_at = None;
                record.confirm_sent = None;
                record.legacy_misses = 0;
                visible_changed
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(PeerRecord {
                    role: message.role,
                    address: source,
                    reply: message.reply,
                    last_seen: now,
                    announced: true,
                    boot_id: Some(message.boot_id),
                    seq: Some(message.seq),
                    tombstone: false,
                    tombstone_at: None,
                    confirm_sent: None,
                    legacy_misses: 0,
                });
                true
            }
        }
    }

    fn apply_bye(&mut self, message: PresenceMessage, source: SocketAddr, now: Instant) -> bool {
        let agent_id = message.reply.agent_id;
        if agent_id == self.local_id {
            return false;
        }
        match self.peers.entry(agent_id) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let record = entry.get_mut();
                if record.boot_id == Some(message.boot_id)
                    && record.seq.is_some_and(|known| message.seq <= known)
                {
                    return false;
                }
                if record.tombstone || record.boot_id != Some(message.boot_id) {
                    // A Bye from an older process incarnation must not hide a
                    // newer Announce that overtook it on the wire.
                    return false;
                }
                record.tombstone = true;
                record.tombstone_at = Some(now);
                record.confirm_sent = None;
                record.boot_id = Some(message.boot_id);
                record.seq = Some(message.seq);
                record.role = message.role;
                true
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(PeerRecord {
                    role: message.role,
                    address: source,
                    reply: message.reply,
                    last_seen: now,
                    announced: true,
                    boot_id: Some(message.boot_id),
                    seq: Some(message.seq),
                    tombstone: true,
                    tombstone_at: Some(now),
                    confirm_sent: None,
                    legacy_misses: 0,
                });
                // A tombstone for a never-seen peer does not change the active snapshot.
                false
            }
        }
    }

    fn apply_confirm_reply(
        &mut self,
        reply: DiscoveryReply,
        source: SocketAddr,
        now: Instant,
    ) -> bool {
        let Some(record) = self.peers.get_mut(&reply.agent_id) else {
            return false;
        };
        if record.tombstone || !record.announced || record.role != PresenceRole::Agent {
            return false;
        }
        if !reply.agent_enabled {
            record.tombstone = true;
            record.tombstone_at = Some(now);
            record.confirm_sent = None;
            return true;
        }
        record.address = Self::preferred_address(record.address, source);
        record.reply = reply;
        record.last_seen = now;
        record.confirm_sent = None;
        record.legacy_misses = 0;
        true
    }

    /// Merges a complete legacy Query result. Peers that already announce are
    /// refreshed but still governed by the presence TTL. Peers known only from
    /// Query/Reply are kept as `legacy` until two consecutive scans miss them.
    fn apply_reconcile(&mut self, found: &[DiscoveredAgent], now: Instant) -> bool {
        let mut present = HashSet::new();
        let mut changed = false;
        for agent in found {
            let reply = &agent.reply;
            if reply.agent_id == self.local_id || !reply.agent_enabled {
                continue;
            }
            present.insert(reply.agent_id);
            match self.peers.entry(reply.agent_id) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    let record = entry.get_mut();
                    if record.tombstone {
                        continue;
                    }
                    record.address = Self::preferred_address(record.address, agent.address);
                    record.reply = reply.clone();
                    record.last_seen = now;
                    record.confirm_sent = None;
                    record.role = PresenceRole::Agent;
                    if !record.announced {
                        record.legacy_misses = 0;
                    }
                    changed = true;
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(PeerRecord {
                        role: PresenceRole::Agent,
                        address: agent.address,
                        reply: reply.clone(),
                        last_seen: now,
                        announced: false,
                        boot_id: None,
                        seq: None,
                        tombstone: false,
                        tombstone_at: None,
                        confirm_sent: None,
                        legacy_misses: 0,
                    });
                    changed = true;
                }
            }
        }
        for (agent_id, record) in self.peers.iter_mut() {
            if present.contains(agent_id)
                || record.tombstone
                || record.announced
                || record.role != PresenceRole::Agent
            {
                continue;
            }
            record.legacy_misses = record.legacy_misses.saturating_add(1);
            if record.legacy_misses >= 2 {
                record.tombstone = true;
                record.tombstone_at = Some(now);
                changed = true;
            }
        }
        changed
    }

    /// Advances TTL and confirmation state. Returns (unicast confirm targets,
    /// whether the visible snapshot changed).
    fn tick(&mut self, now: Instant) -> (Vec<SocketAddr>, bool) {
        let mut confirm = Vec::new();
        let mut changed = false;
        for record in self.peers.values_mut() {
            if record.tombstone || !record.announced {
                continue;
            }
            let age = now.saturating_duration_since(record.last_seen);
            match record.role {
                PresenceRole::Agent => {
                    if record.confirm_sent.is_none() {
                        if age >= PRESENCE_TTL {
                            record.confirm_sent = Some(now);
                            confirm.push(SocketAddr::new(record.address.ip(), self.discovery_port));
                        }
                    } else if record.confirm_sent.is_some_and(|sent| {
                        now.saturating_duration_since(sent) >= PRESENCE_CONFIRM_GRACE
                    }) {
                        record.tombstone = true;
                        record.tombstone_at = Some(now);
                        record.confirm_sent = None;
                        changed = true;
                    }
                }
                PresenceRole::Controller if age >= PRESENCE_TTL => {
                    record.tombstone = true;
                    record.tombstone_at = Some(now);
                    changed = true;
                }
                PresenceRole::Controller => {}
            }
        }
        let before = self.peers.len();
        self.peers.retain(|_, record| {
            !(record.tombstone
                && record
                    .tombstone_at
                    .is_some_and(|at| now.saturating_duration_since(at) >= PRESENCE_TTL))
        });
        if self.peers.len() != before {
            changed = true;
        }
        (confirm, changed)
    }

    fn handle_datagram(&mut self, bytes: &[u8], source: SocketAddr, now: Instant) -> bool {
        if let Ok(message) = decode_announce(bytes) {
            return self.apply_announcement(message, source, now);
        }
        if let Ok(message) = decode_bye(bytes) {
            return self.apply_bye(message, source, now);
        }
        if let Ok(reply) = decode_reply(bytes) {
            return self.apply_confirm_reply(reply, source, now);
        }
        false
    }
}
#[derive(Debug, Clone)]
struct TrackedController {
    boot_id: Uuid,
    seq: u64,
    last_seen: Instant,
    offline: bool,
}

/// Controller-presence counter hosted by the Agent worker, which already owns
/// UDP 47812. The controlled-mode UI reads a short-lived local handoff file
/// written from this counter instead of trying to bind the same socket.
pub struct ControllerTracker {
    local_id: Uuid,
    controllers: Mutex<BTreeMap<Uuid, TrackedController>>,
}

impl ControllerTracker {
    pub fn new(local_id: Uuid) -> Self {
        Self {
            local_id,
            controllers: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn handle_datagram(&self, bytes: &[u8], _source: SocketAddr, now: Instant) -> bool {
        if let Ok(message) = decode_announce(bytes) {
            if message.role != PresenceRole::Controller || message.reply.agent_id == self.local_id {
                return false;
            }
            let mut controllers = self
                .controllers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let id = message.reply.agent_id;
            if let Some(known) = controllers.get_mut(&id) {
                if known.boot_id == message.boot_id && message.seq <= known.seq {
                    return false;
                }
                known.boot_id = message.boot_id;
                known.seq = message.seq;
                known.last_seen = now;
                known.offline = false;
                return true;
            }
            controllers.insert(
                id,
                TrackedController {
                    boot_id: message.boot_id,
                    seq: message.seq,
                    last_seen: now,
                    offline: false,
                },
            );
            return true;
        }
        if let Ok(message) = decode_bye(bytes) {
            if message.role != PresenceRole::Controller || message.reply.agent_id == self.local_id {
                return false;
            }
            let mut controllers = self
                .controllers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(known) = controllers.get_mut(&message.reply.agent_id) else {
                return false;
            };
            if known.boot_id != message.boot_id || message.seq <= known.seq {
                return false;
            }
            known.seq = message.seq;
            known.offline = true;
            known.last_seen = now;
            return true;
        }
        false
    }

    pub fn active_count(&self, now: Instant) -> usize {
        let mut controllers = self
            .controllers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut expired_tombstones = Vec::new();
        for (id, controller) in controllers.iter_mut() {
            let age = now.saturating_duration_since(controller.last_seen);
            if age >= PRESENCE_TTL {
                if controller.offline {
                    expired_tombstones.push(*id);
                    continue;
                }
                // Keep a tombstone for one TTL so a delayed packet from the
                // expired incarnation cannot immediately resurrect the count.
                controller.offline = true;
                controller.last_seen = now;
            }
        }
        for id in expired_tombstones {
            controllers.remove(&id);
        }
        controllers
            .values()
            .filter(|controller| !controller.offline)
            .count()
    }
}

/// Agent-side discovery responder that also feeds Controller presence packets
/// into a shared tracker. Existing Query/Reply behavior remains unchanged.
pub async fn serve_agent_discovery(
    socket: UdpSocket,
    reply: DiscoveryReply,
    status: impl Fn() -> SinkStatus + Send + Sync,
    controllers: std::sync::Arc<ControllerTracker>,
) -> io::Result<()> {
    let mut buffer = [0u8; 2048];
    loop {
        let (length, source) = socket.recv_from(&mut buffer).await?;
        let bytes = &buffer[..length];
        if decode_request(bytes).is_ok() {
            let mut current = reply.clone();
            current.sink_status = Some(status());
            let encoded = encode_reply(&current).map_err(io_protocol_error)?;
            let _ = socket.send_to(&encoded, source).await;
        } else {
            controllers.handle_datagram(bytes, source, Instant::now());
        }
    }
}

async fn bind_controller_socket(bind: SocketAddr) -> io::Result<UdpSocket> {
    let mut last_error = None;
    for attempt in 0..CONTROLLER_BIND_ATTEMPTS {
        match UdpSocket::bind(bind).await {
            Ok(socket) => return Ok(socket),
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < CONTROLLER_BIND_ATTEMPTS {
            tokio::time::sleep(CONTROLLER_BIND_RETRY).await;
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("controller discovery bind failed")))
}

/// Runs the Controller-side presence receiver/announcer on `bind`.
///
/// The listener retries briefly because switching from Agent mode hands UDP
/// 47812 from the stopped Agent worker to this Controller task.
pub async fn run_controller_presence(
    bind: SocketAddr,
    local_reply: DiscoveryReply,
    port: u16,
    events: impl FnMut(PresenceEvent) + Send,
    commands: mpsc::UnboundedReceiver<ControllerCommand>,
) -> io::Result<()> {
    let socket = bind_controller_socket(bind).await?;
    run_controller_presence_on(socket, local_reply, port, events, commands).await
}

async fn run_controller_presence_on(
    socket: UdpSocket,
    local_reply: DiscoveryReply,
    port: u16,
    mut events: impl FnMut(PresenceEvent) + Send,
    mut commands: mpsc::UnboundedReceiver<ControllerCommand>,
) -> io::Result<()> {
    let local_id = local_reply.agent_id;
    let mut publisher = PresencePublisher::new(PresenceRole::Controller, local_reply);
    let mut jitter = Jitter::new(seed_for(publisher.boot_id));
    let mut book = PeerBook::new(local_id, port);
    let (reconcile_tx, mut reconcile_rx) =
        mpsc::unbounded_channel::<Result<Vec<DiscoveredAgent>, String>>();
    let mut reconcile_in_flight = false;
    let mut reconcile_again = false;
    let mut next_reconcile_at = Instant::now();
    let mut next_sweep = Instant::now();
    let mut next_interface_check = Instant::now() + PRESENCE_INTERFACE_POLL;
    let mut interface_state = local_interface_fingerprint();
    let mut next_heartbeat =
        Instant::now() + jitter.duration_between(PRESENCE_HEARTBEAT_MIN, PRESENCE_HEARTBEAT_MAX);
    let mut buffer = [0u8; 2048];

    let startup = encode_announce(&publisher.next_packet()).map_err(io_protocol_error)?;
    let _ = broadcast_packet(&startup, port).await;
    events(PresenceEvent::Snapshot(book.snapshot()));

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Some(ControllerCommand::ReconcileNow) => {
                        if reconcile_in_flight {
                            reconcile_again = true;
                        } else {
                            next_reconcile_at = Instant::now();
                            next_sweep = Instant::now();
                        }
                    }
                    Some(ControllerCommand::Shutdown) | None => break,
                }
            }
            result = reconcile_rx.recv(), if reconcile_in_flight => {
                reconcile_in_flight = false;
                match result {
                    Some(Ok(found)) => {
                        if book.apply_reconcile(&found, Instant::now()) {
                            events(PresenceEvent::Snapshot(book.snapshot()));
                        }
                        events(PresenceEvent::ReconcileFinished(Ok(())));
                    }
                    Some(Err(error)) => {
                        events(PresenceEvent::ReconcileFinished(Err(error)));
                    }
                    None => {
                        events(PresenceEvent::ReconcileFinished(Err(
                            "discovery reconciliation worker stopped".into(),
                        )));
                    }
                }
                let delay = if book.has_legacy_agents() {
                    PRESENCE_LEGACY_RECONCILE_INTERVAL
                } else {
                    jitter.duration_between(PRESENCE_RECONCILE_MIN, PRESENCE_RECONCILE_MAX)
                };
                next_reconcile_at = Instant::now() + delay;
                if reconcile_again {
                    reconcile_again = false;
                    next_reconcile_at = Instant::now();
                }
            }
            received = socket.recv_from(&mut buffer) => {
                match received {
                    Ok((length, source)) => {
                        if book.handle_datagram(&buffer[..length], source, Instant::now()) {
                            events(PresenceEvent::Snapshot(book.snapshot()));
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
                    Err(error) => return Err(error),
                }
            }
            _ = sleep_until(next_heartbeat) => {
                let packet = encode_announce(&publisher.next_packet())
                    .map_err(io_protocol_error)?;
                let _ = broadcast_packet(&packet, port).await;
                next_heartbeat = Instant::now()
                    + jitter.duration_between(PRESENCE_HEARTBEAT_MIN, PRESENCE_HEARTBEAT_MAX);
            }
            _ = sleep_until(next_sweep) => {
                let now = Instant::now();
                let (targets, expired) = book.tick(now);
                if expired {
                    events(PresenceEvent::Snapshot(book.snapshot()));
                }
                if !targets.is_empty() {
                    let request = encode_request();
                    for target in targets {
                        let _ = socket.send_to(&request, target).await;
                    }
                }
                if now >= next_interface_check {
                    let current = local_interface_fingerprint();
                    if current != interface_state {
                        interface_state = current;
                        let packet = encode_announce(&publisher.next_packet())
                            .map_err(io_protocol_error)?;
                        let _ = broadcast_packet(&packet, port).await;
                        next_heartbeat = now
                            + jitter.duration_between(PRESENCE_HEARTBEAT_MIN, PRESENCE_HEARTBEAT_MAX);
                        next_reconcile_at = now;
                    }
                    next_interface_check = now + PRESENCE_INTERFACE_POLL;
                }
                if !reconcile_in_flight && now >= next_reconcile_at {
                    reconcile_in_flight = true;
                    events(PresenceEvent::ReconcileStarted);
                    let sender = reconcile_tx.clone();
                    let targets = default_ipv4_targets(port);
                    tokio::spawn(async move {
                        let result = discover_once(
                            "0.0.0.0:0".parse().expect("valid unspecified IPv4 socket"),
                            &targets,
                            PRESENCE_QUERY_TIMEOUT,
                        )
                        .await
                        .map_err(|error| error.to_string());
                        let _ = sender.send(result);
                    });
                }
                next_sweep = now + PRESENCE_SWEEP_INTERVAL;
            }
        }
    }

    send_bye_with_retries(&mut publisher, port).await
}
#[cfg(test)]
mod tests {
    use super::*;
    use hive_protocol::discovery::DISCOVERY_VERSION;
    use std::sync::Arc;

    fn reply(id: u128, name: &str, enabled: bool) -> DiscoveryReply {
        DiscoveryReply {
            version: DISCOVERY_VERSION,
            agent_id: Uuid::from_u128(id),
            tcp_port: 47810,
            media_port: 47811,
            name: name.into(),
            displays: vec![],
            agent_enabled: enabled,
            sink_status: None,
        }
    }

    fn announce(
        role: PresenceRole,
        boot: u128,
        seq: u64,
        reply: DiscoveryReply,
    ) -> PresenceMessage {
        PresenceMessage {
            role,
            boot_id: Uuid::from_u128(boot),
            seq,
            reply,
        }
    }

    fn source(port: u16) -> SocketAddr {
        SocketAddr::from(([192, 168, 1, 50], port))
    }

    #[test]
    fn announcements_are_ordered_and_byes_hide_peers_immediately() {
        let local = Uuid::from_u128(1);
        let agent_id = Uuid::from_u128(2);
        let boot = 10;
        let mut book = PeerBook::new(local, 47812);
        let now = Instant::now();

        assert!(book.apply_announcement(
            announce(
                PresenceRole::Agent,
                boot,
                1,
                reply(agent_id.as_u128(), "PC", true)
            ),
            source(50000),
            now,
        ));
        assert_eq!(book.snapshot().agents.len(), 1);

        // Duplicate / reordered older sequence is ignored.
        assert!(!book.apply_announcement(
            announce(
                PresenceRole::Agent,
                boot,
                1,
                reply(agent_id.as_u128(), "OLD", true)
            ),
            source(50000),
            now + Duration::from_secs(1),
        ));
        assert_eq!(book.snapshot().agents[0].reply.name, "PC");

        // Newer state updates fields.
        assert!(book.apply_announcement(
            announce(
                PresenceRole::Agent,
                boot,
                2,
                reply(agent_id.as_u128(), "RENAMED", true)
            ),
            source(50000),
            now + Duration::from_secs(2),
        ));
        assert_eq!(book.snapshot().agents[0].reply.name, "RENAMED");

        // Graceful shutdown hides it immediately.
        assert!(book.apply_bye(
            announce(
                PresenceRole::Agent,
                boot,
                3,
                reply(agent_id.as_u128(), "RENAMED", true)
            ),
            source(50000),
            now + Duration::from_secs(3),
        ));
        assert!(book.snapshot().agents.is_empty());

        // A late older announcement cannot resurrect the stopped incarnation.
        assert!(!book.apply_announcement(
            announce(
                PresenceRole::Agent,
                boot,
                2,
                reply(agent_id.as_u128(), "RENAMED", true)
            ),
            source(50000),
            now + Duration::from_secs(4),
        ));
        assert!(book.snapshot().agents.is_empty());

        // A restarted process has a new boot id and is accepted immediately.
        assert!(book.apply_announcement(
            announce(
                PresenceRole::Agent,
                11,
                1,
                reply(agent_id.as_u128(), "RESTARTED", true)
            ),
            source(50000),
            now + Duration::from_secs(5),
        ));
        assert_eq!(book.snapshot().agents.len(), 1);
        assert_eq!(book.snapshot().agents[0].reply.name, "RESTARTED");

        // A delayed Bye from the previous boot must not hide the restarted process.
        assert!(!book.apply_bye(
            announce(
                PresenceRole::Agent,
                boot,
                4,
                reply(agent_id.as_u128(), "RENAMED", true)
            ),
            source(50000),
            now + Duration::from_secs(6),
        ));
        assert_eq!(book.snapshot().agents.len(), 1);
    }

    #[test]
    fn ttl_expiry_requires_a_unicast_confirm_before_going_offline() {
        let agent_id = Uuid::from_u128(7);
        let mut book = PeerBook::new(Uuid::from_u128(1), 47812);
        let start = Instant::now();
        book.apply_announcement(
            announce(
                PresenceRole::Agent,
                70,
                1,
                reply(agent_id.as_u128(), "LAB", true),
            ),
            source(50001),
            start,
        );

        let (targets, changed) = book.tick(start + PRESENCE_TTL - Duration::from_secs(1));
        assert!(targets.is_empty());
        assert!(!changed);

        let (targets, changed) = book.tick(start + PRESENCE_TTL);
        assert_eq!(targets, vec![SocketAddr::from(([192, 168, 1, 50], 47812))]);
        assert!(!changed);
        assert_eq!(
            book.snapshot().agents.len(),
            1,
            "confirm grace keeps the peer visible"
        );

        // A unicast reply to the confirm keeps it online without a new Announce.
        assert!(book.apply_confirm_reply(
            reply(agent_id.as_u128(), "LAB", true),
            source(47812),
            start + PRESENCE_TTL + Duration::from_secs(1),
        ));
        let (targets, changed) = book.tick(start + PRESENCE_TTL + Duration::from_secs(2));
        assert!(targets.is_empty());
        assert!(!changed);

        // No reply after the next full TTL plus grace -> tombstoned.
        let confirm_at = start + PRESENCE_TTL * 2 + Duration::from_secs(1);
        let (targets, _) = book.tick(confirm_at);
        assert_eq!(targets.len(), 1);
        let (_, changed) = book.tick(confirm_at + PRESENCE_CONFIRM_GRACE);
        assert!(changed);
        assert!(book.snapshot().agents.is_empty());
    }

    #[test]
    fn controllers_are_counted_separately_and_expire_by_ttl() {
        let controller_id = Uuid::from_u128(50);
        let mut book = PeerBook::new(Uuid::from_u128(1), 47812);
        let now = Instant::now();
        book.apply_announcement(
            announce(
                PresenceRole::Controller,
                controller_id.as_u128(),
                1,
                reply(controller_id.as_u128(), "CONSOLE", false),
            ),
            source(51000),
            now,
        );
        let snapshot = book.snapshot();
        assert!(snapshot.agents.is_empty());
        assert_eq!(snapshot.controllers.len(), 1);
        assert_eq!(snapshot.controllers[0].name, "CONSOLE");

        let (targets, changed) = book.tick(now + PRESENCE_TTL);
        assert!(targets.is_empty(), "controllers are not probed as Agents");
        assert!(changed);
        assert!(book.snapshot().controllers.is_empty());
    }

    #[test]
    fn reconcile_supports_legacy_agents_and_removes_them_after_two_misses() {
        let agent_id = Uuid::from_u128(9);
        let mut book = PeerBook::new(Uuid::from_u128(1), 47812);
        let now = Instant::now();
        let legacy = DiscoveredAgent {
            address: source(47812),
            reply: reply(agent_id.as_u128(), "LEGACY", true),
        };
        assert!(book.apply_reconcile(std::slice::from_ref(&legacy), now));
        assert!(book.has_legacy_agents());
        assert_eq!(book.snapshot().agents.len(), 1);

        // A single lost scan must not flicker a legacy device offline.
        assert!(!book.apply_reconcile(&[], now + Duration::from_secs(60)));
        assert_eq!(book.snapshot().agents.len(), 1);
        assert!(book.apply_reconcile(&[], now + Duration::from_secs(120)));
        assert!(book.snapshot().agents.is_empty());
        assert!(!book.has_legacy_agents());
    }

    #[tokio::test]
    async fn controller_task_receives_announce_and_bye_from_loopback() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let controller_reply = reply(100, "CONTROLLER", false);
        let task = tokio::spawn(run_controller_presence_on(
            socket,
            controller_reply,
            port,
            move |event| {
                let _ = event_tx.send(event);
            },
            command_rx,
        ));

        let agent_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = SocketAddr::from(([127, 0, 0, 1], port));
        let agent_id = Uuid::from_u128(200);
        let online = announce(
            PresenceRole::Agent,
            201,
            1,
            reply(agent_id.as_u128(), "AGENT", true),
        );
        agent_socket
            .send_to(&encode_announce(&online).unwrap(), target)
            .await
            .unwrap();

        let reached_online = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                match event_rx.recv().await {
                    Some(PresenceEvent::Snapshot(snapshot))
                        if snapshot
                            .agents
                            .iter()
                            .any(|agent| agent.reply.agent_id == agent_id) =>
                    {
                        break true;
                    }
                    Some(_) => {}
                    None => break false,
                }
            }
        })
        .await
        .unwrap();
        assert!(reached_online);

        let offline = announce(
            PresenceRole::Agent,
            201,
            2,
            reply(agent_id.as_u128(), "AGENT", true),
        );
        agent_socket
            .send_to(&encode_bye(&offline).unwrap(), target)
            .await
            .unwrap();
        let reached_offline = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                match event_rx.recv().await {
                    Some(PresenceEvent::Snapshot(snapshot))
                        if snapshot
                            .agents
                            .iter()
                            .all(|agent| agent.reply.agent_id != agent_id) =>
                    {
                        break true;
                    }
                    Some(_) => {}
                    None => break false,
                }
            }
        })
        .await
        .unwrap();
        assert!(reached_offline);

        command_tx.send(ControllerCommand::Shutdown).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(4), task)
            .await
            .expect("controller presence task should stop promptly")
            .unwrap();
        assert!(result.is_ok());
    }
    #[test]
    fn agent_tracker_counts_controller_announcements_and_honors_bye_and_ttl() {
        let tracker = ControllerTracker::new(Uuid::from_u128(1));
        let controller_id = Uuid::from_u128(77);
        let now = Instant::now();
        let online = announce(
            PresenceRole::Controller,
            770,
            1,
            reply(controller_id.as_u128(), "CONSOLE", false),
        );
        assert!(tracker.handle_datagram(&encode_announce(&online).unwrap(), source(51000), now));
        assert_eq!(tracker.active_count(now), 1);

        // Lower sequence and Agent-role packets must not change the count.
        let stale = announce(
            PresenceRole::Controller,
            770,
            1,
            reply(controller_id.as_u128(), "STALE", false),
        );
        assert!(!tracker.handle_datagram(
            &encode_announce(&stale).unwrap(),
            source(51000),
            now + Duration::from_secs(1)
        ));
        let agent = announce(
            PresenceRole::Agent,
            771,
            1,
            reply(Uuid::from_u128(78).as_u128(), "AGENT", true),
        );
        assert!(!tracker.handle_datagram(
            &encode_announce(&agent).unwrap(),
            source(51001),
            now + Duration::from_secs(1)
        ));
        assert_eq!(tracker.active_count(now + Duration::from_secs(1)), 1);

        let bye = announce(
            PresenceRole::Controller,
            770,
            2,
            reply(controller_id.as_u128(), "CONSOLE", false),
        );
        assert!(tracker.handle_datagram(
            &encode_bye(&bye).unwrap(),
            source(51000),
            now + Duration::from_secs(2)
        ));
        assert_eq!(tracker.active_count(now + Duration::from_secs(2)), 0);

        // A restarted controller has a new boot id and counts again.
        let restarted = announce(
            PresenceRole::Controller,
            772,
            1,
            reply(controller_id.as_u128(), "CONSOLE", false),
        );
        assert!(tracker.handle_datagram(
            &encode_announce(&restarted).unwrap(),
            source(51000),
            now + Duration::from_secs(3)
        ));
        assert_eq!(tracker.active_count(now + Duration::from_secs(3)), 1);

        // A Bye from the prior boot is stale and cannot remove the new process.
        let stale_bye = announce(
            PresenceRole::Controller,
            770,
            2,
            reply(controller_id.as_u128(), "CONSOLE", false),
        );
        assert!(!tracker.handle_datagram(
            &encode_bye(&stale_bye).unwrap(),
            source(51000),
            now + Duration::from_secs(4)
        ));
        assert_eq!(tracker.active_count(now + Duration::from_secs(4)), 1);
        assert_eq!(
            tracker.active_count(now + Duration::from_secs(4) + PRESENCE_TTL),
            0
        );
    }

    #[tokio::test]
    async fn agent_responder_keeps_legacy_query_and_tracks_controller_announces() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = socket.local_addr().unwrap();
        let agent_id = Uuid::from_u128(400);
        let tracker = Arc::new(ControllerTracker::new(agent_id));
        let task = tokio::spawn(serve_agent_discovery(
            socket,
            reply(agent_id.as_u128(), "AGENT", true),
            || SinkStatus {
                desired: hive_protocol::sink::SinkSelection::Software,
                active: Some(hive_protocol::sink::SinkKind::Software),
                hardware_present: false,
                fallback_active: false,
                faulted: false,
                error_count: 0,
            },
            Arc::clone(&tracker),
        ));

        // Old Controllers still use Query/Reply.
        let found = discover_once(
            "0.0.0.0:0".parse().unwrap(),
            &[target],
            Duration::from_millis(200),
        )
        .await
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reply.agent_id, agent_id);
        assert_eq!(
            found[0].reply.sink_status.as_ref().unwrap().active,
            Some(hive_protocol::sink::SinkKind::Software)
        );

        // New Controllers' Announces are counted by the same socket.
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let controller = announce(
            PresenceRole::Controller,
            401,
            1,
            reply(Uuid::from_u128(402).as_u128(), "CONTROLLER", false),
        );
        sender
            .send_to(&encode_announce(&controller).unwrap(), target)
            .await
            .unwrap();
        let counted = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if tracker.active_count(Instant::now()) == 1 {
                    break true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(counted);
        task.abort();
    }

    #[tokio::test]
    async fn agent_publisher_announces_startup_state_change_and_bye() {
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let agent_id = Uuid::from_u128(300);
        let state = Arc::new(Mutex::new(reply(agent_id.as_u128(), "AGENT-A", true)));
        let source_state = Arc::clone(&state);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let mut stop_tx = Some(stop_tx);
        let task = tokio::spawn(publish_agent_presence(
            move || {
                source_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            },
            port,
            async move {
                let _ = stop_rx.await;
            },
        ));

        let mut buffer = [0u8; 2048];
        let mut saw_startup = false;
        let mut saw_update = false;
        let mut saw_bye = false;
        tokio::time::timeout(Duration::from_secs(6), async {
            while !(saw_startup && saw_update && saw_bye) {
                let (length, _) = listener.recv_from(&mut buffer).await.unwrap();
                if let Ok(message) = decode_announce(&buffer[..length]) {
                    if message.reply.agent_id != agent_id {
                        continue;
                    }
                    if message.reply.name == "AGENT-A" {
                        saw_startup = true;
                        if !saw_update {
                            state
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .name = "AGENT-B".into();
                        }
                    } else if message.reply.name == "AGENT-B" {
                        saw_update = true;
                        if let Some(sender) = stop_tx.take() {
                            let _ = sender.send(());
                        }
                    }
                } else if let Ok(message) = decode_bye(&buffer[..length]) {
                    if message.reply.agent_id == agent_id {
                        saw_bye = true;
                    }
                }
            }
        })
        .await
        .expect("agent publisher should emit startup, update and bye promptly");
        task.await.unwrap().unwrap();
    }
}
