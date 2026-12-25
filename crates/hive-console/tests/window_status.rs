use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hive_console::backend::ConnectRequest;
use hive_console::window;
use hive_protocol::video::DisplayMode;
use hive_protocol::AgentId;
use hive_service::ui_settings::{save_ui_settings, UiSettings};
use hive_sinks::{RecordingSink, SinkKind};
use hive_transport::client::AgentClient;
use hive_transport::server::{serve_agent, AgentConfig, AgentVideoSource};
use hive_video::EncodedVideoFrame;
use tokio::net::TcpListener;
use uuid::Uuid;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetLayeredWindowAttributes, GetWindow, GetWindowLongPtrW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, GWL_EXSTYLE, GW_CHILD,
    GW_HWNDNEXT, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_COLORKEY, WM_CLOSE, WM_COMMAND,
    WS_EX_LAYERED, WS_EX_TRANSPARENT,
};

// Console window tests locate their window by class within this process, so
// they must not run concurrently with one another.
static WINDOW_TEST_LOCK: Mutex<()> = Mutex::new(());

fn use_default_test_settings() {
    let path = std::env::temp_dir().join(format!(
        "hivecontrol-window-status-test-{}.json",
        std::process::id()
    ));
    std::env::set_var("HIVECONTROL_UI_SETTINGS", &path);
    std::env::set_var("HIVECONTROL_SKIP_QUALITY_PROBE", "1");
    let settings = UiSettings {
        dark: Some(true),
        ..Default::default()
    };
    assert!(save_ui_settings(&settings));
}

struct CloseGuard(HWND);

impl Drop for CloseGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(self.0, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn find_process_window(class: PCWSTR) -> Option<HWND> {
    let process_id = std::process::id();
    let mut after = HWND::default();
    loop {
        let hwnd = unsafe { FindWindowExW(HWND::default(), after, class, PCWSTR::null()) }.ok()?;
        if hwnd.0.is_null() {
            return None;
        }
        let mut owner = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut owner));
        }
        if owner == process_id {
            return Some(hwnd);
        }
        after = hwnd;
    }
}

fn wait_for_window(class: PCWSTR, timeout: Duration) -> Option<HWND> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(hwnd) = find_process_window(class) {
            return Some(hwnd);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_child(parent: HWND, class: PCWSTR, timeout: Duration) -> Option<HWND> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(hwnd) = unsafe { FindWindowExW(parent, HWND::default(), class, PCWSTR::null()) } {
            if !hwnd.0.is_null() {
                return Some(hwnd);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn assert_status_overlay_is_transparent(badge: HWND) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let ex_style = unsafe { GetWindowLongPtrW(badge, GWL_EXSTYLE) } as u32;
        if ex_style & WS_EX_LAYERED.0 != 0 && ex_style & WS_EX_TRANSPARENT.0 != 0 {
            let mut key = COLORREF(0);
            let mut alpha = 0u8;
            let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
            let attributes = unsafe {
                GetLayeredWindowAttributes(
                    badge,
                    Some(&mut key as *mut _),
                    Some(&mut alpha as *mut _),
                    Some(&mut flags as *mut _),
                )
            };
            if attributes.is_ok() {
                assert_eq!(key, COLORREF(0));
                assert_ne!(flags.0 & LWA_COLORKEY.0, 0);
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "status overlay styles were not applied: ex_style={ex_style:#x}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn sibling_z_index(parent: HWND, target: HWND) -> Option<usize> {
    let mut child = unsafe { GetWindow(parent, GW_CHILD) }.ok()?;
    let mut index = 0usize;
    while !child.0.is_null() {
        if child == target {
            return Some(index);
        }
        index += 1;
        child = unsafe { GetWindow(child, GW_HWNDNEXT) }.ok()?;
    }
    None
}

fn unix_time_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        .min(u64::MAX as u128) as u64
}
fn window_text(hwnd: HWND) -> String {
    unsafe {
        let length = GetWindowTextLengthW(hwnd);
        if length <= 0 {
            return String::new();
        }
        let mut buffer = vec![0u16; length as usize + 1];
        let count = GetWindowTextW(hwnd, &mut buffer);
        String::from_utf16_lossy(&buffer[..count.max(0) as usize])
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop and Media Foundation video decoder"]
fn console_creates_a_live_tile_and_status_badge_for_an_agent() {
    let _window_test_guard = WINDOW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use_default_test_settings();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let address = listener.local_addr().unwrap();
    let (video_tx, _) = tokio::sync::broadcast::channel(8);
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x1234),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        display: DisplayMode {
            display_id: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            primary: true,
        },
        video_source: Some(AgentVideoSource::new(video_tx.clone())),
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = runtime.spawn(async move {
        let _ = serve_agent(listener, config).await;
    });

    let console_thread = std::thread::Builder::new()
        .name("hive-console-window-test".into())
        .spawn(move || {
            window::run(Some(ConnectRequest {
                address: address.to_string(),
                password: "secret".into(),
                label: "PC-TEST".into(),
                agent_id: None,
            }))
        })
        .unwrap();

    let main = wait_for_window(w!("HiveControlConsole"), Duration::from_secs(5))
        .expect("console main window was not created");
    let _close = CloseGuard(main);
    let tile = wait_for_child(main, w!("HiveControlVideoTile"), Duration::from_secs(5))
        .expect("video tile was not created after Agent connected");
    assert!(!tile.0.is_null());

    let badge = wait_for_child(main, w!("HiveControlTileStatus"), Duration::from_secs(5))
        .unwrap_or_else(|| {
            panic!(
                "tile status badge was not created; main title={:?}",
                window_text(main)
            )
        });
    assert_status_overlay_is_transparent(badge);
    assert!(
        !unsafe { IsWindowVisible(badge).as_bool() },
        "floating HUD must be hidden by default"
    );
    unsafe {
        let _ = PostMessageW(main, WM_COMMAND, WPARAM(7201), LPARAM(0));
    }
    let show_deadline = Instant::now() + Duration::from_secs(2);
    while !unsafe { IsWindowVisible(badge).as_bool() } {
        assert!(
            Instant::now() < show_deadline,
            "floating HUD did not appear after selecting top-left"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let text = window_text(badge);
        if text.contains("PC-TEST") && text.contains("软件重放") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "tile status badge did not receive live Sink status: {text:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let badge_index = sibling_z_index(main, badge).expect("status badge is not a child");
    let tile_index = sibling_z_index(main, tile).expect("video tile is not a child");
    assert!(
        badge_index < tile_index,
        "tile status badge must stay above the video tile (badge={badge_index}, tile={tile_index})"
    );

    for index in 0..24u32 {
        let _ = video_tx.send(EncodedVideoFrame {
            id: index,
            key: true,
            capture_us: unix_time_us(),
            data: vec![index as u8; 2048],
        });
        std::thread::sleep(Duration::from_millis(50));
    }
    let metric_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let text = window_text(badge);
        if text.contains("1920×1080")
            && text.contains("H.264")
            && text.contains(" fps")
            && text.contains(" ms")
            && text.contains("Mbit/s")
        {
            break;
        }
        assert!(
            Instant::now() < metric_deadline,
            "tile status badge did not receive stream metrics: {text:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let badge_index = sibling_z_index(main, badge).expect("status badge is not a child");
    let tile_index = sibling_z_index(main, tile).expect("video tile is not a child");
    assert!(
        badge_index < tile_index,
        "tile status badge must remain above the video tile after refreshes (badge={badge_index}, tile={tile_index})"
    );

    // Exercise the real command path: Quality > High (ID 7303).
    // The Host must acknowledge the Agent's negotiated 1920x1080@60 stream,
    // update the HUD, check the selected menu item, and show it in the title.
    unsafe {
        let _ = PostMessageW(main, WM_COMMAND, WPARAM(7303), LPARAM(0));
    }
    let quality_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let title = window_text(main);
        let badge_text = window_text(badge);
        if title.contains("画质:高清")
            && badge_text.contains("1920×1080")
            && badge_text.contains("60 fps")
        {
            break;
        }
        assert!(
            Instant::now() < quality_deadline,
            "quality selection did not update the HUD and title: title={title:?}, badge={badge_text:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // The renderer stays alive across a quality switch, so its metrics Arc
    // must stay shared with the tile. Feed one more measurement window and
    // make sure bitrate reappears instead of remaining at "-- Mbit/s".
    for index in 24..48u32 {
        let _ = video_tx.send(EncodedVideoFrame {
            id: index,
            key: true,
            capture_us: unix_time_us(),
            data: vec![index as u8; 2048],
        });
        std::thread::sleep(Duration::from_millis(50));
    }
    let metrics_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let text = window_text(badge);
        if text.contains("Mbit/s") && !text.contains("-- Mbit/s") {
            break;
        }
        assert!(
            Instant::now() < metrics_deadline,
            "stream metrics disappeared after quality switch: {text:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    server.abort();
    runtime.shutdown_timeout(Duration::from_millis(100));
    let disconnect_deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let tile_present = unsafe {
            FindWindowExW(
                main,
                HWND::default(),
                w!("HiveControlVideoTile"),
                PCWSTR::null(),
            )
        }
        .ok()
        .is_some_and(|hwnd| !hwnd.0.is_null());
        if !tile_present {
            break;
        }
        assert!(
            Instant::now() < disconnect_deadline,
            "disconnected Agent tile was not removed from the console"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    unsafe {
        let _ = PostMessageW(main, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    let close_deadline = Instant::now() + Duration::from_secs(5);
    while !console_thread.is_finished() {
        assert!(
            Instant::now() < close_deadline,
            "console window did not close after WM_CLOSE"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    console_thread.join().unwrap().unwrap();
}

#[test]
#[ignore = "requires an interactive Windows desktop and Media Foundation video decoder"]
fn console_connects_immediately_after_credential_verification() {
    let _window_test_guard = WINDOW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use_default_test_settings();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let address = listener.local_addr().unwrap();
    let agent_uuid = Uuid::from_u128(0x1234);
    let (video_tx, _) = tokio::sync::broadcast::channel(8);
    let config = AgentConfig {
        agent_id: agent_uuid,
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        display: DisplayMode {
            display_id: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            primary: true,
        },
        video_source: Some(AgentVideoSource::new(video_tx)),
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = runtime.spawn(async move {
        let _ = serve_agent(listener, config).await;
    });

    // This is the exact UI flow: verify credentials, then open the console
    // immediately with a fresh HostId.
    runtime
        .block_on(AgentClient::verify(address, "secret"))
        .expect("credential probe failed");

    let console_thread = std::thread::Builder::new()
        .name("hive-console-after-verify-test".into())
        .spawn(move || {
            window::run(Some(ConnectRequest {
                address: address.to_string(),
                password: "secret".into(),
                label: "PC-TEST".into(),
                agent_id: Some(AgentId(agent_uuid)),
            }))
        })
        .unwrap();

    let main = wait_for_window(w!("HiveControlConsole"), Duration::from_secs(5))
        .expect("console main window was not created");
    {
        let _close = CloseGuard(main);
        let badge = wait_for_child(main, w!("HiveControlTileStatus"), Duration::from_secs(4))
            .expect("tile status badge was not created");
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let text = window_text(badge);
            if text.contains("1920×1080")
                && text.contains("H.264")
                && !text.contains("等待连接")
                && !text.contains("连接失败")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "console stayed black/waiting after credential verification: {text:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let close_deadline = Instant::now() + Duration::from_secs(5);
    while !console_thread.is_finished() {
        assert!(
            Instant::now() < close_deadline,
            "console window did not close after verification test"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    console_thread.join().unwrap().unwrap();
    server.abort();
    runtime.shutdown_timeout(Duration::from_millis(100));
}

#[test]
#[ignore = "requires an interactive Windows desktop and Media Foundation video decoder"]
fn console_shows_connection_failure_instead_of_waiting_forever() {
    let _window_test_guard = WINDOW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use_default_test_settings();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let address = listener.local_addr().unwrap();
    let config = AgentConfig {
        agent_id: Uuid::from_u128(0x5678),
        password: "secret".into(),
        sink: Arc::new(RecordingSink::new(SinkKind::Software)),
        sink_control: None,
        display_control: None,
        display_rollback_ms: 0,
        clipboard: None,
        display: DisplayMode {
            display_id: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            primary: true,
        },
        video_source: None,
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = runtime.spawn(async move {
        let _ = serve_agent(listener, config).await;
    });
    let _holder = runtime
        .block_on(AgentClient::connect(address, "secret"))
        .expect("holder connection failed");

    let console_thread = std::thread::Builder::new()
        .name("hive-console-occupied-test".into())
        .spawn(move || {
            window::run(Some(ConnectRequest {
                address: address.to_string(),
                password: "secret".into(),
                label: "PC-TEST".into(),
                agent_id: None,
            }))
        })
        .unwrap();

    let main = wait_for_window(w!("HiveControlConsole"), Duration::from_secs(5))
        .expect("console main window was not created");
    {
        let _close = CloseGuard(main);
        let badge = wait_for_child(main, w!("HiveControlTileStatus"), Duration::from_secs(4))
            .expect("tile status badge was not created");
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let text = window_text(badge);
            if text.contains("连接失败") || text.contains("占用") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "console kept waiting instead of showing the connection failure: {text:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let close_deadline = Instant::now() + Duration::from_secs(5);
    while !console_thread.is_finished() {
        assert!(
            Instant::now() < close_deadline,
            "console window did not close after occupied test"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    console_thread.join().unwrap().unwrap();
    drop(_holder);
    server.abort();
    runtime.shutdown_timeout(Duration::from_millis(100));
}
