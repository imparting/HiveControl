use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hive_protocol::control::ControlReject;
use hive_protocol::input::{InputEvent, MouseButton};
use hive_protocol::udp::wall_time_us;
use hive_protocol::video::{DisplayMode, VideoProfile};
use hive_protocol::HostId;
use hive_session::lease::{MachineRoleError, MachineRoleLock, RoleGuard};
use hive_sinks::{InputSink, ManagedSink, RecordingSink, SinkControl, SinkKind, SinkSelection};
use hive_transport::client::{AgentClient, ClientError};
use hive_transport::server::{
    serve_agent, AgentConfig, AgentVideoSource, ClipboardAccess, DisplayControl,
};
use hive_transport::TransportError;
use hive_video::EncodedVideoFrame;
use tokio::net::TcpListener;
use uuid::Uuid;

async fn start_agent(
    sink: Arc<RecordingSink>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0xabc),
        password: "secret".into(),
        sink,
        display: display(1920, 1080),
        video_source: None,
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let task = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    (address, task)
}

fn display(width: u16, height: u16) -> DisplayMode {
    DisplayMode {
        display_id: 1,
        width,
        height,
        refresh_hz: 60,
        primary: true,
    }
}
fn key(scancode: u16, down: bool) -> InputEvent {
    InputEvent::Key {
        scancode,
        down,
        repeat: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_session_delivers_ordered_input_and_releases_on_disconnect() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink.clone()).await;
    let mut client = AgentClient::connect(address, "secret").await.unwrap();

    let key_down = key(0x1e, true);
    let button = InputEvent::MouseButton {
        button: MouseButton::Left,
        down: true,
        at_current: false,
        x: 100,
        y: 200,
    };
    client.send_input(&key_down).await.unwrap();
    client.send_input(&button).await.unwrap();
    client.release_all().await.unwrap();

    let snapshot = sink.snapshot();
    assert_eq!(snapshot.applied, vec![key_down, button]);
    assert_eq!(snapshot.release_calls, 1);

    drop(client);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if sink.snapshot().release_calls >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("disconnect must release all input");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credential_probe_does_not_reserve_a_lease_for_the_real_console() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink).await;

    let wrong = AgentClient::verify(address, "wrong").await.unwrap_err();
    assert!(matches!(
        wrong,
        ClientError::Rejected(ControlReject::BadPassword)
    ));

    AgentClient::verify(address, "secret").await.unwrap();
    // No sleep: the real console connects immediately after verification.
    let client = tokio::time::timeout(
        Duration::from_secs(2),
        AgentClient::connect(address, "secret"),
    )
    .await
    .expect("real connection timed out after verification")
    .expect("verification must not leave a lease that rejects the console");

    drop(client);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_password_is_rejected_before_a_lease_is_granted() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink).await;
    let error = AgentClient::connect(address, "wrong").await.unwrap_err();
    assert!(
        matches!(error, ClientError::Rejected(_)),
        "unexpected error: {error:?}"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_host_is_rejected_while_the_first_keeps_control() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink.clone()).await;
    let mut first = AgentClient::connect(address, "secret").await.unwrap();

    let second = AgentClient::connect(address, "secret").await.unwrap_err();
    assert!(matches!(second, ClientError::Rejected(_)));

    first.send_input(&key(0x1e, true)).await.unwrap();
    first.release_all().await.unwrap();
    assert_eq!(sink.snapshot().applied, vec![key(0x1e, true)]);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_releases_everything_and_drops_input_until_resumed() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink.clone()).await;
    let mut client = AgentClient::connect(address, "secret").await.unwrap();

    client.set_paused(true).await.unwrap();
    assert_eq!(sink.snapshot().release_calls, 1);
    client.send_input(&key(0x1e, true)).await.unwrap();
    client.set_paused(false).await.unwrap();
    client.send_input(&key(0x1f, true)).await.unwrap();
    client.release_all().await.unwrap();

    assert_eq!(sink.snapshot().applied, vec![key(0x1f, true)]);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn udp_mouse_motion_uses_a_token_wrapper_and_a_barrier() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink.clone()).await;
    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    let absolute = InputEvent::MouseAbsolute {
        x: 0x8000,
        y: 0x4000,
    };
    let relative = InputEvent::MouseRelative { dx: -25, dy: 40 };
    client.send_input(&absolute).await.unwrap();
    client.send_input(&relative).await.unwrap();
    client.sync_udp().await.unwrap();
    assert_eq!(sink.snapshot().applied, vec![absolute, relative]);
    server.abort();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_takeover_releases_the_old_controller_before_switching_and_kicks_it() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink.clone()).await;
    let mut first = AgentClient::connect(address, "secret").await.unwrap();
    first.send_input(&key(0x1e, true)).await.unwrap();
    first.sync().await.unwrap();

    let mut second = AgentClient::connect_force(address, "secret").await.unwrap();
    assert!(sink.snapshot().release_calls >= 1);
    let kicked = first.sync().await.unwrap_err();
    assert!(
        matches!(kicked, ClientError::Kicked),
        "unexpected error: {kicked:?}"
    );

    let scroll = InputEvent::Scroll { dx: 0, dy: 120 };
    second.send_input(&scroll).await.unwrap();
    second.sync().await.unwrap();
    assert_eq!(sink.snapshot().applied.last(), Some(&scroll));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_force_takeover_release_keeps_the_old_controller() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink.clone()).await;
    let mut first = AgentClient::connect(address, "secret").await.unwrap();
    sink.fail_next_release(hive_sinks::SinkError::Backend(
        "simulated release failure".into(),
    ));

    let error = AgentClient::connect_force(address, "secret")
        .await
        .unwrap_err();
    assert!(
        matches!(error, ClientError::Server { ref code, .. } if code == "force_release_failed")
    );
    first.sync().await.unwrap();
    first.send_input(&key(0x1f, true)).await.unwrap();
    first.sync().await.unwrap();
    assert_eq!(sink.snapshot().applied, vec![key(0x1f, true)]);
    server.abort();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_profile_command_returns_the_negotiated_stream_shape() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink).await;
    let mut client = AgentClient::connect(address, "secret").await.unwrap();

    let negotiated = client
        .set_video_profile(VideoProfile::grid9())
        .await
        .unwrap();
    let negotiated = negotiated.negotiated;
    assert_eq!(
        (
            negotiated.width,
            negotiated.height,
            negotiated.fps,
            negotiated.max_kbps
        ),
        (960, 540, 30, 3_000)
    );
    server.abort();
}
#[test]
fn host_identity_is_stable_for_one_client_instance() {
    let id = HostId::new();
    assert_eq!(id, id);
    assert_ne!(id, HostId::new());
}

#[allow(dead_code)]
fn assert_transport_error_is_send_sync() {
    fn check<T: Send + Sync + std::error::Error>() {}
    check::<TransportError>();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broadcast_encoded_frames_cross_the_real_udp_video_path() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (video_tx, _) = tokio::sync::broadcast::channel(4);
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x777),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: Some(hive_transport::server::AgentVideoSource::new(
            video_tx.clone(),
        )),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    let data: Vec<u8> = (0..5000).map(|value| (value % 251) as u8).collect();
    let captured_at = wall_time_us();
    let mut received = None;
    for index in 0..20u32 {
        video_tx
            .send(EncodedVideoFrame {
                id: index,
                key: true,
                capture_us: captured_at,
                data: data.clone(),
            })
            .unwrap();
        if let Ok(Ok(frame)) =
            tokio::time::timeout(Duration::from_millis(50), client.recv_video()).await
        {
            received = Some(frame);
            break;
        }
    }
    let frame = received.expect("video frame over UDP");
    assert!(frame.key);
    assert_eq!(&*frame.data, data.as_slice());
    assert!(
        frame.capture_us > 1_000_000_000_000_000,
        "UDP clock sync should translate capture time into the viewer wall clock"
    );
    assert!(wall_time_us().saturating_sub(frame.capture_us) < 2_000_000);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_survives_viewer_close_and_accepts_a_forced_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (video_tx, _) = tokio::sync::broadcast::channel(4);
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x888),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: Some(hive_transport::server::AgentVideoSource::new(
            video_tx.clone(),
        )),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut first = AgentClient::connect(address, "secret").await.unwrap();
    for index in 0..20u32 {
        video_tx
            .send(EncodedVideoFrame {
                id: index,
                key: true,
                capture_us: 1,
                data: vec![1; 4096],
            })
            .unwrap();
        if tokio::time::timeout(Duration::from_millis(50), first.recv_video())
            .await
            .is_ok()
        {
            break;
        }
    }
    drop(first);
    for index in 0..5u32 {
        let _ = video_tx.send(EncodedVideoFrame {
            id: 100 + index,
            key: true,
            capture_us: 2,
            data: vec![2; 4096],
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let second = AgentClient::connect_force(address, "secret").await;
    assert!(
        second.is_ok(),
        "Agent must remain alive after a viewer closes: {second:?}"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graceful_release_allows_immediate_non_force_reconnect() {
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let (address, server) = start_agent(sink.clone()).await;
    let mut first = AgentClient::connect(address, "secret").await.unwrap();
    first.send_input(&key(0x1e, true)).await.unwrap();
    first.release_lease().await.unwrap();
    let before = sink.snapshot().release_calls;
    assert!(before >= 1, "releasing the lease must release held input");
    drop(first);

    // No sleep and no force flag: a different HostId must connect at once.
    let second = tokio::time::timeout(
        Duration::from_secs(2),
        AgentClient::connect(address, "secret"),
    )
    .await
    .expect("reconnect timed out")
    .expect("graceful release must not leave the Agent Occupied");
    drop(second);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controlled_flag_tracks_active_lease_and_graceful_release() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let controlled = Arc::new(AtomicBool::new(false));
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x777),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: None,
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: Some(controlled.clone()),
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    assert!(!controlled.load(Ordering::SeqCst));
    let mut first = AgentClient::connect(address, "secret").await.unwrap();
    assert!(
        controlled.load(Ordering::SeqCst),
        "active controller must mark the Agent as controlled"
    );
    first.release_lease().await.unwrap();
    assert!(
        !controlled.load(Ordering::SeqCst),
        "graceful release must clear the controlled flag"
    );
    drop(first);

    let second = AgentClient::connect(address, "secret").await.unwrap();
    assert!(controlled.load(Ordering::SeqCst));
    drop(second);
    for _ in 0..80 {
        if !controlled.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !controlled.load(Ordering::SeqCst),
        "disconnect must clear the controlled flag"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sink_selection_switches_the_live_agent_backend() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let software = Arc::new(RecordingSink::new(SinkKind::Software));
    let hardware = Arc::new(RecordingSink::new(SinkKind::Km04));
    let managed = Arc::new(ManagedSink::new(software.clone(), Some(hardware.clone())));
    let sink: Arc<dyn InputSink> = managed.clone();
    let sink_control: Arc<dyn SinkControl> = managed.clone();
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x999),
        password: "secret".into(),
        sink,
        sink_control: Some(sink_control),
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        display: display(1920, 1080),
        video_source: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    let status = client.set_sink(SinkSelection::Km04).await.unwrap();
    assert_eq!(status.active, Some(SinkKind::Km04));
    client.send_input(&key(0x1e, true)).await.unwrap();
    client.sync().await.unwrap();
    assert_eq!(hardware.snapshot().applied, vec![key(0x1e, true)]);
    assert!(software.snapshot().applied.is_empty());

    hardware.fail_next_apply(hive_sinks::SinkError::Backend("hardware failed".into()));
    client.send_input(&key(0x1f, true)).await.unwrap();
    client.sync().await.unwrap();
    let status = client.sink_status().await.unwrap();
    assert!(status.faulted);
    assert_eq!(status.error_count, 1);
    assert!(!status.fallback_active);
    // The failed fire-and-forget key must not leave an unsolicited error that
    // poisons the next request/response command on the control stream.
    client
        .set_video_profile(VideoProfile::solo())
        .await
        .unwrap();
    server.abort();
}

struct FakeDisplayControl {
    current: Mutex<DisplayMode>,
    modes: Vec<DisplayMode>,
    restores: std::sync::atomic::AtomicUsize,
}

impl DisplayControl for FakeDisplayControl {
    fn modes(&self) -> Result<(DisplayMode, Vec<DisplayMode>), String> {
        Ok((*self.current.lock().unwrap(), self.modes.clone()))
    }

    fn apply(&self, target: &DisplayMode) -> Result<(DisplayMode, DisplayMode), String> {
        let mut current = self.current.lock().unwrap();
        let previous = *current;
        *current = *target;
        Ok((previous, *target))
    }

    fn restore(&self, previous: &DisplayMode) -> Result<(), String> {
        self.restores
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.current.lock().unwrap() = *previous;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn display_modes_confirm_and_auto_rollback_are_enforced_by_the_agent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hd = display(1920, 1080);
    let hd720 = display(1280, 720);
    let control = Arc::new(FakeDisplayControl {
        current: Mutex::new(hd),
        modes: vec![hd, hd720],
        restores: std::sync::atomic::AtomicUsize::new(0),
    });
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0xaaa),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        sink_control: None,
        display_control: Some(control.clone()),
        display_rollback_ms: 60,
        clipboard: None,
        display: hd,
        video_source: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    let (current, modes) = client.display_modes().await.unwrap();
    assert_eq!(current, hd);
    assert_eq!(modes.len(), 2);

    let (previous, current, rollback) = client.set_display_mode(hd720).await.unwrap();
    assert_eq!(previous, hd);
    assert_eq!(current, hd720);
    assert_eq!(rollback, 60);
    client.confirm_display_mode().await.unwrap();

    client.set_display_mode(hd).await.unwrap();
    let mut current = hd;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        current = client.display_modes().await.unwrap().0;
        if current == hd720 {
            break;
        }
    }
    assert_eq!(
        control.restores.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "restore call count"
    );
    assert_eq!(
        current, hd720,
        "unconfirmed mode must roll back automatically"
    );
    server.abort();
}

struct FakeClipboard {
    sequence: Mutex<u32>,
    text: Mutex<Option<String>>,
    reads: AtomicUsize,
}

impl ClipboardAccess for FakeClipboard {
    fn read_text(&self) -> Result<Option<String>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.text.lock().unwrap().clone())
    }

    fn write_text(&self, text: &str) -> Result<(), String> {
        *self.text.lock().unwrap() = Some(text.to_owned());
        *self.sequence.lock().unwrap() += 1;
        Ok(())
    }

    fn sequence(&self) -> u32 {
        *self.sequence.lock().unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipboard_text_round_trips_through_the_agent_bridge() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let clipboard = Arc::new(FakeClipboard {
        sequence: Mutex::new(1),
        text: Mutex::new(Some("remote".into())),
        reads: AtomicUsize::new(0),
    });
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0xbbb),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: Some(clipboard.clone()),
        display: display(1920, 1080),
        video_source: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    assert_eq!(
        client.get_clipboard().await.unwrap(),
        (1, Some("remote".into()))
    );
    let sequence = client.set_clipboard("host text".into()).await.unwrap();
    assert_eq!(sequence, 2);
    assert_eq!(clipboard.read_text().unwrap(), Some("host text".into()));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversize_clipboard_is_a_business_error_and_sequence_poll_skips_the_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let clipboard = Arc::new(FakeClipboard {
        sequence: Mutex::new(9),
        text: Mutex::new(Some("x".repeat(2 * 1024 * 1024))),
        reads: AtomicUsize::new(0),
    });
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0xccc),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: Some(clipboard.clone()),
        display: display(1920, 1080),
        video_source: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut client = AgentClient::connect(address, "secret").await.unwrap();

    // Sequence-only poll: no clipboard body is read.
    assert_eq!(client.get_clipboard_sequence().await.unwrap(), 9);
    assert_eq!(clipboard.reads.load(Ordering::SeqCst), 0);

    // The oversize body is reported as an error, not a disconnect.
    let error = client.get_clipboard().await.unwrap_err();
    assert!(
        matches!(error, ClientError::Server { ref code, .. } if code == "clipboard_too_large"),
        "unexpected error: {error:?}"
    );

    // The same connection keeps working afterwards.
    assert_eq!(client.get_clipboard_sequence().await.unwrap(), 9);
    assert_eq!(client.set_clipboard("small".into()).await.unwrap(), 10);
    client.release_all().await.unwrap();
    server.abort();
}

struct TestMachineRole {
    host_active: Arc<AtomicBool>,
    agent_active: Arc<AtomicBool>,
}

struct AgentRoleGuard(Arc<AtomicBool>);

impl Drop for AgentRoleGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl MachineRoleLock for TestMachineRole {
    fn host_active(&self) -> Result<bool, MachineRoleError> {
        Ok(self.host_active.load(Ordering::SeqCst))
    }

    fn agent_active(&self) -> Result<bool, MachineRoleError> {
        Ok(self.agent_active.load(Ordering::SeqCst))
    }

    fn acquire_host(&self) -> Result<RoleGuard, MachineRoleError> {
        if self.agent_active.load(Ordering::SeqCst) {
            return Err(MachineRoleError::ControlledByAgent);
        }
        self.host_active.store(true, Ordering::SeqCst);
        Ok(Box::new(AgentRoleGuard(self.host_active.clone())))
    }

    fn acquire_agent(&self) -> Result<RoleGuard, MachineRoleError> {
        if self.host_active.load(Ordering::SeqCst) {
            return Err(MachineRoleError::Hosting);
        }
        if self
            .agent_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(MachineRoleError::Hosting);
        }
        Ok(Box::new(AgentRoleGuard(self.agent_active.clone())))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_host_role_blocks_remote_control_of_this_agent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let host_active = Arc::new(AtomicBool::new(true));
    let agent_active = Arc::new(AtomicBool::new(false));
    let role = Arc::new(TestMachineRole {
        host_active: host_active.clone(),
        agent_active: agent_active.clone(),
    });
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0xccc),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: None,
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: Some(role),
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let error = AgentClient::connect(address, "secret").await.unwrap_err();
    assert!(
        matches!(
            error,
            ClientError::Rejected(ControlReject::RoleLockedAsHost)
        ),
        "unexpected connection result: {error:?}"
    );
    assert!(!agent_active.load(Ordering::SeqCst));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_holds_the_machine_role_only_while_controlled() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let host_active = Arc::new(AtomicBool::new(false));
    let agent_active = Arc::new(AtomicBool::new(false));
    let role = Arc::new(TestMachineRole {
        host_active,
        agent_active: agent_active.clone(),
    });
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0xddd),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: None,
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: Some(role),
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let client = AgentClient::connect(address, "secret").await.unwrap();
    assert!(agent_active.load(Ordering::SeqCst));
    drop(client);
    for _ in 0..40 {
        if !agent_active.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !agent_active.load(Ordering::SeqCst),
        "Agent machine role was not released after disconnect"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_udp_hello_does_not_force_periodic_keyframes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (video_tx, _) = tokio::sync::broadcast::channel(8);
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_for_callback = requests.clone();
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x9911),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: Some(AgentVideoSource::with_callbacks(
            video_tx,
            Arc::new(move || {
                requests_for_callback.fetch_add(1, Ordering::SeqCst);
            }),
            Arc::new(|_| Ok(None)),
        )),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let client = AgentClient::connect(address, "secret").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while requests.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first UDP endpoint registration must request a keyframe");
    // The client keeps its UDP endpoint alive with repeated U_HELLO packets.
    // They must not be mistaken for new viewers and must not force keyframes.
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "repeated U_HELLO from the same endpoint caused {} keyframe requests",
        requests.load(Ordering::SeqCst)
    );
    drop(client);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_can_request_one_immediate_keyframe() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (video_tx, _) = tokio::sync::broadcast::channel(8);
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_for_callback = requests.clone();
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x9912),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: Some(AgentVideoSource::with_callbacks(
            video_tx,
            Arc::new(move || {
                requests_for_callback.fetch_add(1, Ordering::SeqCst);
            }),
            Arc::new(|_| Ok(None)),
        )),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while requests.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("initial endpoint registration must request a keyframe");
    let before = requests.load(Ordering::SeqCst);
    client.request_keyframe().await.unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), before + 1);
    drop(client);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_profile_response_waits_until_capture_applies_the_profile() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (video_tx, _) = tokio::sync::broadcast::channel(4);
    let applied = Arc::new(AtomicBool::new(false));
    let applied_for_callback = Arc::clone(&applied);
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x9921),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: Some(AgentVideoSource::with_callbacks(
            video_tx,
            Arc::new(|| {}),
            Arc::new(move |_| {
                std::thread::sleep(Duration::from_millis(80));
                applied_for_callback.store(true, Ordering::SeqCst);
                Ok(None)
            }),
        )),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    let started = Instant::now();
    client.set_video_profile(VideoProfile::hd()).await.unwrap();
    assert!(applied.load(Ordering::SeqCst));
    assert!(started.elapsed() >= Duration::from_millis(60));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_profile_failure_is_reported_instead_of_claiming_success() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (video_tx, _) = tokio::sync::broadcast::channel(4);
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x9922),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: Some(AgentVideoSource::with_callbacks(
            video_tx,
            Arc::new(|| {}),
            Arc::new(|_| Err("encoder rejected replacement profile".into())),
        )),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    let error = client
        .set_video_profile(VideoProfile::full_hd())
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ClientError::Server { ref code, ref message }
                if code == "video_profile_failed"
                    && message.contains("encoder rejected replacement profile")
        ),
        "unexpected profile error: {error:?}"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_profile_applied_carries_the_replacement_encoder_first_frame_id() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (video_tx, _) = tokio::sync::broadcast::channel(4);
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x9923),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        display: display(1920, 1080),
        video_source: Some(AgentVideoSource::with_callbacks(
            video_tx,
            Arc::new(|| {}),
            Arc::new(|_| Ok(Some(77))),
        )),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = tokio::spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    let applied = client.set_video_profile(VideoProfile::hd()).await.unwrap();
    assert_eq!(applied.first_frame_id, Some(77));
    assert_eq!(
        (
            applied.negotiated.width,
            applied.negotiated.height,
            applied.negotiated.fps
        ),
        (1280, 720, 60)
    );
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn control_timeout_poisons_the_client_instead_of_desynchronizing() {
    use hive_protocol::control::{decode_control, encode_control, ControlEnvelope};
    use hive_protocol::{PROTOCOL_VERSION, T_HIVE};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn read_wire(stream: &mut tokio::net::TcpStream) -> Option<ControlEnvelope> {
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.ok()?;
        let len = u32::from_le_bytes(header) as usize;
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await.ok()?;
        decode_control(&body[1..]).ok()
    }

    async fn write_wire(
        stream: &mut tokio::net::TcpStream,
        request_id: u32,
        message: hive_protocol::control::ControlMessage,
    ) {
        let payload = encode_control(&ControlEnvelope {
            version: PROTOCOL_VERSION,
            request_id,
            message,
        })
        .unwrap();
        let mut wire = Vec::new();
        wire.extend_from_slice(&u32::try_from(payload.len() + 1).unwrap().to_le_bytes());
        wire.push(T_HIVE);
        wire.extend_from_slice(&payload);
        stream.write_all(&wire).await.unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let hello = read_wire(&mut stream).await.unwrap();
        write_wire(
            &mut stream,
            hello.request_id,
            hive_protocol::control::ControlMessage::HelloAck {
                protocol: PROTOCOL_VERSION,
                accepted: true,
                reject: None,
                agent_id: Some(Uuid::from_u128(0xdd)),
                lease_epoch: Some(7),
                udp_port: Some(47811),
                udp_token: Some(1234),
                display: Some(display(1920, 1080)),
            },
        )
        .await;
        let _confirm = read_wire(&mut stream).await.unwrap();
        write_wire(
            &mut stream,
            2,
            hive_protocol::control::ControlMessage::LeaseGranted { lease_epoch: 7 },
        )
        .await;
        // Swallow the profile request and never answer it.
        let _profile = read_wire(&mut stream).await.unwrap();
        let mut sink = [0u8; 64];
        let _ = stream.read(&mut sink).await;
    });

    let mut client = AgentClient::connect(address, "secret").await.unwrap();
    let timed_out = client
        .set_video_profile(VideoProfile::smooth())
        .await
        .unwrap_err();
    assert!(
        matches!(timed_out, ClientError::TimedOut),
        "expected a timeout, got {timed_out:?}"
    );
    // The stream may now be mid-frame; further control traffic must fail
    // fast instead of parsing whatever bytes arrive next.
    let after = client.sink_status().await.unwrap_err();
    assert!(
        matches!(after, ClientError::InvalidResponse(_)),
        "poisoned client must refuse further exchanges, got {after:?}"
    );
    drop(client);
    server.abort();
}
