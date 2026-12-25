use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hive_protocol::video::{DisplayMode, VideoProfile};
use hive_protocol::AgentId;

use hive_session::gate::InputMode;
use hive_session::lease::{MachineRoleError, MachineRoleLock, RoleGuard};
use hive_session::policy::{Layout, TargetSelector};
use hive_sinks::{RecordingSink, SinkError, SinkKind};
use hive_transport::host::{HostPool, MouseRoute, StreamSwitch};
use hive_transport::server::{serve_agent, AgentConfig};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use uuid::Uuid;

struct TestAgent {
    address: std::net::SocketAddr,
    sink: Arc<RecordingSink>,
    task: JoinHandle<()>,
}

async fn agent(n: u128, display: DisplayMode) -> TestAgent {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let config = AgentConfig {
        agent_id: Uuid::from_u128(100 + n),
        password: "secret".into(),
        sink: sink.clone(),
        display,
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
    TestAgent {
        address,
        sink,
        task,
    }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_connects_nine_agents_and_applies_the_unified_quality_profile() {
    let mut agents = Vec::new();
    for n in 1..=9 {
        agents.push(agent(n, display(1920, 1080)).await);
    }
    let mut pool = HostPool::new();
    for (index, item) in agents.iter().enumerate() {
        pool.connect(format!("PC-{}", index + 1), item.address, "secret")
            .await
            .unwrap();
    }

    assert_eq!(pool.policy().layout(), Layout::Nine);
    assert_eq!(pool.policy().ordered_sessions().len(), 9);
    for session in pool.policy().ordered_sessions() {
        let video = pool.negotiated_video(session).unwrap();
        assert_eq!(
            (video.width, video.height, video.fps, video.max_kbps),
            (1920, 1080, 30, 4_976)
        );
        assert_eq!(
            pool.video_profile_for(session).unwrap(),
            VideoProfile::standard()
        );
    }
    for item in agents {
        item.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_routes_input_by_policy_and_releases_before_retargeting() {
    let a1 = agent(1, display(1920, 1080)).await;
    let a2 = agent(2, display(1920, 1080)).await;
    let a3 = agent(3, display(1920, 1080)).await;
    let mut pool = HostPool::new();
    let s1 = pool
        .connect("1".into(), a1.address, "secret")
        .await
        .unwrap();
    let s2 = pool
        .connect("2".into(), a2.address, "secret")
        .await
        .unwrap();
    let _s3 = pool
        .connect("3".into(), a3.address, "secret")
        .await
        .unwrap();

    pool.set_mode(InputMode::FocusSingle, TargetSelector::AllConnected)
        .await
        .unwrap();
    pool.dispatch_input(&hive_protocol::input::InputEvent::Key {
        scancode: 0x1e,
        down: true,
        repeat: false,
    })
    .await
    .unwrap();
    pool.dispatch_input(&hive_protocol::input::InputEvent::Key {
        scancode: 0x1e,
        down: false,
        repeat: false,
    })
    .await
    .unwrap();
    pool.sync().await.unwrap();
    assert_eq!(a1.sink.snapshot().applied.len(), 2);
    assert!(a2.sink.snapshot().applied.is_empty());

    pool.set_mode(InputMode::GlobalBroadcast, TargetSelector::AllConnected)
        .await
        .unwrap();
    assert!(a1.sink.snapshot().release_calls >= 1);
    assert!(a2.sink.snapshot().release_calls >= 1);
    assert!(a3.sink.snapshot().release_calls >= 1);

    let scroll = hive_protocol::input::InputEvent::Scroll { dx: 0, dy: 120 };
    pool.dispatch_input(&scroll).await.unwrap();
    pool.sync().await.unwrap();
    assert_eq!(a1.sink.snapshot().applied.last(), Some(&scroll));
    assert_eq!(a2.sink.snapshot().applied.last(), Some(&scroll));
    assert_eq!(a3.sink.snapshot().applied.last(), Some(&scroll));

    let group = pool.create_group("group").unwrap();
    pool.set_group_members(
        group,
        BTreeSet::from([AgentId(Uuid::from_u128(101)), AgentId(Uuid::from_u128(103))]),
    )
    .await
    .unwrap();
    pool.set_mode(
        InputMode::Targeted,
        TargetSelector::Groups(BTreeSet::from([group])),
    )
    .await
    .unwrap();
    let key = hive_protocol::input::InputEvent::Key {
        scancode: 0x1f,
        down: true,
        repeat: false,
    };
    pool.dispatch_input(&key).await.unwrap();
    pool.sync().await.unwrap();
    assert_eq!(a1.sink.snapshot().applied.last(), Some(&key));
    assert_ne!(a2.sink.snapshot().applied.last(), Some(&key));
    assert_eq!(a3.sink.snapshot().applied.last(), Some(&key));

    pool.focus(s2).await.unwrap();
    assert_eq!(pool.policy().focused(), Some(s2));
    assert_ne!(s1, s2);
    a1.task.abort();
    a2.task.abort();
    a3.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mouse_route_streams_motion_only_while_input_is_armed() {
    use hive_protocol::input::InputEvent;

    let a1 = agent(1, display(1920, 1080)).await;
    let a2 = agent(2, display(1920, 1080)).await;
    let route = MouseRoute::new();
    let mut pool = HostPool::new().with_mouse_route(route.clone());
    pool.connect("1".into(), a1.address, "secret")
        .await
        .unwrap();
    let s2 = pool
        .connect("2".into(), a2.address, "secret")
        .await
        .unwrap();

    let motion = InputEvent::MouseAbsolute {
        x: 0x4000,
        y: 0x3000,
    };
    assert!(
        !route.send(&motion),
        "paused input must keep the direct mouse fast path closed"
    );

    pool.set_mode(InputMode::FocusSingle, TargetSelector::AllConnected)
        .await
        .unwrap();
    assert!(
        route.send(&motion),
        "armed input must open the direct mouse fast path"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if a1.sink.snapshot().applied.contains(&motion) {
            break;
        }
        assert!(Instant::now() < deadline, "direct motion never arrived");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!a2.sink.snapshot().applied.contains(&motion));

    // A fast burst must coalesce to the newest position instead of replaying
    // hundreds of intermediate samples late on the Agent.
    let mut latest = motion.clone();
    for step in 0..200u16 {
        latest = InputEvent::MouseAbsolute {
            x: step.wrapping_mul(257),
            y: step.wrapping_mul(131),
        };
        assert!(route.send(&latest));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if a1.sink.snapshot().applied.contains(&latest) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "latest coalesced motion never arrived"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let burst_count = a1
        .sink
        .snapshot()
        .applied
        .iter()
        .filter(|event| matches!(event, InputEvent::MouseAbsolute { .. }))
        .count();
    assert!(
        burst_count < 50,
        "rapid motion was replayed instead of coalesced: {burst_count} absolute events arrived"
    );

    let retargeted = InputEvent::MouseAbsolute {
        x: 0x2000,
        y: 0x1000,
    };
    pool.focus(s2).await.unwrap();
    assert!(
        route.send(&retargeted),
        "focus switch must retarget the direct mouse fast path"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if a2.sink.snapshot().applied.contains(&retargeted) {
            break;
        }
        assert!(Instant::now() < deadline, "retargeted motion never arrived");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!a1.sink.snapshot().applied.contains(&retargeted));

    pool.set_mode(InputMode::Paused, TargetSelector::AllConnected)
        .await
        .unwrap();
    assert!(
        !route.send(&retargeted),
        "pausing must close the direct mouse fast path"
    );

    a1.task.abort();
    a2.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sustained_mouse_stream_stays_coalesced_and_does_not_delay_the_newest_sample() {
    use hive_protocol::input::InputEvent;
    use std::time::{Duration, Instant};

    let a1 = agent(1, display(1920, 1080)).await;
    let route = MouseRoute::new();
    let mut pool = HostPool::new().with_mouse_route(route.clone());
    pool.connect("1".into(), a1.address, "secret")
        .await
        .unwrap();
    pool.set_mode(InputMode::FocusSingle, TargetSelector::AllConnected)
        .await
        .unwrap();

    let mut latest = InputEvent::MouseAbsolute { x: 0, y: 0 };
    for step in 0..400u16 {
        latest = InputEvent::MouseAbsolute {
            x: step.wrapping_mul(257),
            y: step.wrapping_mul(131),
        };
        assert!(route.send(&latest));
        // Roughly the polling cadence of a high-rate gaming mouse.
        std::thread::sleep(Duration::from_millis(1));
    }
    let sent_at = Instant::now();
    let deadline = sent_at + Duration::from_secs(2);
    while !a1.sink.snapshot().applied.contains(&latest) {
        assert!(
            Instant::now() < deadline,
            "the newest sample was delayed behind queued mouse events"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let tail_latency = sent_at.elapsed();
    assert!(
        tail_latency < Duration::from_millis(150),
        "mouse route backlog delayed the newest sample by {tail_latency:?}"
    );

    let applied_absolute = a1
        .sink
        .snapshot()
        .applied
        .iter()
        .filter(|event| matches!(event, InputEvent::MouseAbsolute { .. }))
        .count();
    assert!(
        applied_absolute < 180,
        "sustained motion was replayed as {applied_absolute} absolute events instead of coalescing"
    );
    a1.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_grows_layout_and_keeps_the_unified_quality_profile() {
    let a1 = agent(1, display(1920, 1080)).await;
    let a2 = agent(2, display(1920, 1080)).await;
    let mut pool = HostPool::new();
    pool.set_layout(Layout::One).await.unwrap();

    let s1 = pool
        .connect("1".into(), a1.address, "secret")
        .await
        .unwrap();
    assert_eq!(pool.policy().layout(), Layout::One);
    assert_eq!(
        pool.video_profile_for(s1).unwrap(),
        VideoProfile::standard()
    );

    let s2 = pool
        .connect("2".into(), a2.address, "secret")
        .await
        .unwrap();
    assert_eq!(pool.policy().layout(), Layout::Four);
    for session in [s1, s2] {
        assert_eq!(
            pool.video_profile_for(session).unwrap(),
            VideoProfile::standard()
        );
        assert_eq!(pool.negotiated_video(session).unwrap().width, 1920);
    }

    pool.disconnect(s2).await.unwrap();
    assert_eq!(
        pool.video_profile_for(s1).unwrap(),
        VideoProfile::standard()
    );
    assert_eq!(pool.negotiated_video(s1).unwrap().width, 1920);

    a1.task.abort();
    a2.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manual_quality_overrides_change_negotiated_bitrate_on_a_small_display() {
    let a1 = agent(1, display(1774, 996)).await;
    let events = Arc::new(Mutex::new(
        Vec::<(hive_protocol::SessionId, StreamSwitch)>::new(),
    ));
    let events_for_hook = Arc::clone(&events);
    let mut pool = HostPool::new().with_stream_switch_hook(Arc::new(move |session, switch| {
        events_for_hook.lock().unwrap().push((session, switch));
    }));
    let session = pool
        .connect("small".into(), a1.address, "secret")
        .await
        .unwrap();
    let auto = pool.negotiated_video(session).unwrap();
    assert_eq!(
        (auto.width, auto.height, auto.fps, auto.max_kbps),
        (1774, 996, 30, 4_240)
    );

    for (profile, expected) in [
        (VideoProfile::hd(), (1280, 720, 60, 4_423)),
        (VideoProfile::full_hd(), (1774, 996, 60, 8_481)),
        (VideoProfile::qhd(), (1774, 996, 60, 15_902)),
        (VideoProfile::native(), (1774, 996, 60, 31_804)),
    ] {
        events.lock().unwrap().clear();
        pool.set_video_profile_override(Some(profile))
            .await
            .unwrap();
        let video = pool.negotiated_video(session).unwrap();
        assert_eq!(
            (video.width, video.height, video.fps, video.max_kbps),
            expected,
            "profile {profile:?} did not change the negotiated stream"
        );
        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert!(matches!(recorded[0], (id, StreamSwitch::Begin { .. }) if id == session));
        assert!(matches!(
            recorded[1],
            (id, StreamSwitch::Applied { negotiated, first_frame_id })
                if id == session
                    && negotiated == video
                    && first_frame_id.is_none()
        ));
    }

    pool.set_video_profile_override(None).await.unwrap();
    let auto = pool.negotiated_video(session).unwrap();
    assert_eq!(
        (auto.width, auto.height, auto.fps, auto.max_kbps),
        (1774, 996, 30, 4_240)
    );
    assert_eq!(pool.stream_generation(session), Some(5));
    a1.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zoom_keeps_the_unified_quality_profile_for_all_sessions() {
    let a1 = agent(1, display(1920, 1080)).await;
    let a2 = agent(2, display(1920, 1080)).await;
    let mut pool = HostPool::new();
    let s1 = pool
        .connect("1".into(), a1.address, "secret")
        .await
        .unwrap();
    let s2 = pool
        .connect("2".into(), a2.address, "secret")
        .await
        .unwrap();

    pool.zoom(s1).await.unwrap();
    assert_eq!(
        pool.video_profile_for(s1).unwrap(),
        VideoProfile::standard()
    );
    assert_eq!(
        pool.video_profile_for(s2).unwrap(),
        VideoProfile::standard()
    );
    assert_eq!(pool.negotiated_video(s1).unwrap().width, 1920);
    assert_eq!(pool.negotiated_video(s2).unwrap().width, 1920);

    a1.task.abort();
    a2.task.abort();
}

struct TrackingHostRole {
    host_active: Arc<AtomicBool>,
}

struct TrackingHostGuard(Arc<AtomicBool>);

impl Drop for TrackingHostGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl MachineRoleLock for TrackingHostRole {
    fn host_active(&self) -> Result<bool, MachineRoleError> {
        Ok(self.host_active.load(Ordering::SeqCst))
    }

    fn agent_active(&self) -> Result<bool, MachineRoleError> {
        Ok(false)
    }

    fn acquire_host(&self) -> Result<RoleGuard, MachineRoleError> {
        self.host_active.store(true, Ordering::SeqCst);
        Ok(Box::new(TrackingHostGuard(self.host_active.clone())))
    }

    fn acquire_agent(&self) -> Result<RoleGuard, MachineRoleError> {
        Err(MachineRoleError::Hosting)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_keeps_the_machine_host_role_until_the_last_session_disconnects() {
    let a1 = agent(1, display(1920, 1080)).await;
    let a2 = agent(2, display(1920, 1080)).await;
    let host_active = Arc::new(AtomicBool::new(false));
    let role = Arc::new(TrackingHostRole {
        host_active: host_active.clone(),
    });
    let mut pool = HostPool::new().with_machine_role(role);
    assert!(!host_active.load(Ordering::SeqCst));

    let first = pool
        .connect("PC-1".into(), a1.address, "secret")
        .await
        .unwrap();
    assert!(host_active.load(Ordering::SeqCst));
    let second = pool
        .connect("PC-2".into(), a2.address, "secret")
        .await
        .unwrap();
    assert!(host_active.load(Ordering::SeqCst));

    pool.disconnect(first).await.unwrap();
    assert!(host_active.load(Ordering::SeqCst));
    pool.disconnect(second).await.unwrap();
    assert!(!host_active.load(Ordering::SeqCst));

    a1.task.abort();
    a2.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn release_all_reaches_remaining_agents_after_the_first_one_fails() {
    let a1 = agent(1, display(1920, 1080)).await;
    let a2 = agent(2, display(1920, 1080)).await;
    let a3 = agent(3, display(1920, 1080)).await;
    let mut pool = HostPool::new();
    for (index, item) in [&a1, &a2, &a3].iter().enumerate() {
        pool.connect(format!("PC-{}", index + 1), item.address, "secret")
            .await
            .unwrap();
    }
    let before2 = a2.sink.snapshot().release_calls;
    let before3 = a3.sink.snapshot().release_calls;

    // The first Agent's release fails outright.
    a1.sink.fail_next_release(SinkError::ReleaseFailed);

    // The pool must still release the remaining Agents instead of bailing
    // out on the first error and leaving their inputs stuck down.
    let result = pool.release_all().await;
    assert!(result.is_err(), "the dead first agent must be reported");
    assert!(
        a2.sink.snapshot().release_calls > before2,
        "second agent never received ReleaseAll"
    );
    assert!(
        a3.sink.snapshot().release_calls > before3,
        "third agent never received ReleaseAll"
    );
    a2.task.abort();
    a3.task.abort();
}
