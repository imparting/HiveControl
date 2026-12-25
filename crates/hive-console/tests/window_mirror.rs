use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hive_console::backend::{ConnectRequest, ConsoleLaunch, LaunchSlot};
use hive_console::window;
use hive_protocol::video::DisplayMode;
use hive_protocol::AgentId;
use hive_service::ui_settings::{save_ui_settings, UiSettings};
use hive_session::policy::Layout;
use hive_sinks::{RecordingSink, SinkKind};
use hive_transport::server::{serve_agent, AgentConfig, AgentVideoSource};
use hive_video::EncodedVideoFrame;
use tokio::net::TcpListener;
use uuid::Uuid;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetForegroundWindow, GetWindow, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    SendMessageW, SetForegroundWindow, GWL_EXSTYLE, GW_OWNER, HTTRANSPARENT, MA_NOACTIVATE,
    WM_CLOSE, WM_MOUSEACTIVATE, WM_NCHITTEST, WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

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

fn child_windows(parent: HWND, class: PCWSTR) -> Vec<HWND> {
    let mut out = Vec::new();
    let mut after = HWND::default();
    loop {
        let Ok(hwnd) = (unsafe { FindWindowExW(parent, after, class, PCWSTR::null()) }) else {
            break;
        };
        if hwnd.0.is_null() {
            break;
        }
        out.push(hwnd);
        after = hwnd;
    }
    out
}

fn wait_for_children(parent: HWND, class: PCWSTR, expected: usize, timeout: Duration) -> Vec<HWND> {
    let deadline = Instant::now() + timeout;
    loop {
        let children = child_windows(parent, class);
        if children.len() >= expected {
            return children;
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected} {class:?} children, found {}",
            children.len()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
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

fn unix_time_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        .min(u64::MAX as u128) as u64
}

#[test]
fn workbench_mirrors_one_agent_into_multiple_slots_and_keeps_slots_on_disconnect() {
    let settings_path = std::env::temp_dir().join(format!(
        "hivecontrol-mirror-test-{}.json",
        std::process::id()
    ));
    std::env::set_var("HIVECONTROL_UI_SETTINGS", &settings_path);
    std::env::set_var("HIVECONTROL_SKIP_QUALITY_PROBE", "1");
    let settings = UiSettings {
        dark: Some(true),
        ..Default::default()
    };
    assert!(save_ui_settings(&settings));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let address = listener.local_addr().unwrap();
    let agent_uuid = Uuid::from_u128(0x2468);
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
        video_source: Some(AgentVideoSource::new(video_tx.clone())),
        machine_role: None,
        controlled: None,
        logger: None,
    };
    let server = runtime.spawn(async move {
        let _ = serve_agent(listener, config).await;
    });

    let launch = ConsoleLaunch {
        title: "HiveControl 控制台 — 镜像测试".into(),
        layout: Layout::ThreeLeft,
        sessions: vec![ConnectRequest {
            address: address.to_string(),
            password: "secret".into(),
            label: "PC-TEST".into(),
            agent_id: Some(AgentId(agent_uuid)),
        }],
        slots: vec![
            LaunchSlot {
                label: "PC-TEST".into(),
                note: None,
                session_index: Some(0),
            },
            LaunchSlot {
                label: "PC-TEST".into(),
                note: None,
                session_index: Some(0),
            },
            LaunchSlot {
                label: "PC-TEST".into(),
                note: None,
                session_index: Some(0),
            },
        ],
        keep_disconnected_slots: true,
    };
    let console_thread = std::thread::Builder::new()
        .name("hive-console-mirror-test".into())
        .spawn(move || window::run_launch(Some(launch)))
        .unwrap();

    let main = wait_for_window(w!("HiveControlConsole"), Duration::from_secs(5))
        .expect("console window was not created");
    let tiles = wait_for_children(main, w!("HiveControlVideoTile"), 3, Duration::from_secs(3));
    assert_eq!(tiles.len(), 3, "workbench must create one tile per slot");
    let badges = wait_for_children(main, w!("HiveControlTileStatus"), 3, Duration::from_secs(3));
    assert_eq!(badges.len(), 3);

    for index in 0..40u32 {
        let _ = video_tx.send(EncodedVideoFrame {
            id: index,
            key: true,
            capture_us: unix_time_us(),
            data: vec![index as u8; 4096],
        });
        std::thread::sleep(Duration::from_millis(35));
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let texts: Vec<String> = badges.iter().map(|hwnd| window_text(*hwnd)).collect();
        let all_live = texts
            .iter()
            .all(|text| text.contains("PC-TEST") && text.contains("Mbit/s"));
        if all_live {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "mirrored slots did not all receive the same stream: {texts:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Ending the single Agent connection must notify without blocking and
    // must leave the three visual slots in place for the saved workbench.
    unsafe {
        let _ = SetForegroundWindow(main);
    }
    std::thread::sleep(Duration::from_millis(100));
    let foreground_before = unsafe { GetForegroundWindow() };
    server.abort();
    runtime.shutdown_timeout(Duration::from_millis(100));
    let notice_deadline = Instant::now() + Duration::from_secs(8);
    let _notice = loop {
        if let Ok(notice) =
            unsafe { FindWindowW(w!("HiveControlDisconnectNotice"), PCWSTR::null()) }
        {
            if !notice.0.is_null() && unsafe { IsWindowVisible(notice).as_bool() } {
                break notice;
            }
        }
        assert!(
            Instant::now() < notice_deadline,
            "disconnect notice was not shown"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    // The reminder must be an owned, non-topmost, non-activating,
    // click-through overlay. It must not disable the console or steal focus
    // from whatever the user is currently operating.
    let ex_style = unsafe { GetWindowLongPtrW(_notice, GWL_EXSTYLE) } as u32;
    assert_ne!(
        ex_style & WS_EX_NOACTIVATE.0,
        0,
        "notice must be non-activating"
    );
    assert_ne!(
        ex_style & WS_EX_TRANSPARENT.0,
        0,
        "notice must be click-through"
    );
    assert_eq!(
        ex_style & WS_EX_TOPMOST.0,
        0,
        "notice must not be globally topmost"
    );
    assert_eq!(
        unsafe { GetWindow(_notice, GW_OWNER) }.ok(),
        Some(main),
        "notice must stay owned by its console window"
    );
    assert_eq!(
        unsafe { SendMessageW(_notice, WM_NCHITTEST, WPARAM(0), LPARAM(0)) }.0,
        HTTRANSPARENT as isize,
        "mouse hit-testing must pass through the notice"
    );
    assert_eq!(
        unsafe { SendMessageW(_notice, WM_MOUSEACTIVATE, WPARAM(0), LPARAM(0)) }.0,
        MA_NOACTIVATE as isize,
        "clicking the notice must not activate it"
    );
    assert!(
        unsafe { IsWindowEnabled(main).as_bool() },
        "disconnect notice must not disable the console"
    );
    if foreground_before == main {
        assert_eq!(
            unsafe { GetForegroundWindow() },
            main,
            "disconnect notice must not steal focus"
        );
    }
    assert_eq!(
        child_windows(main, w!("HiveControlVideoTile")).len(),
        3,
        "workbench slots must remain after an Agent disconnects"
    );
    let disconnect_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let texts: Vec<String> = badges.iter().map(|hwnd| window_text(*hwnd)).collect();
        if texts.iter().all(|text| text.contains("已断开")) {
            break;
        }
        assert!(
            Instant::now() < disconnect_deadline,
            "slots were not marked disconnected: {texts:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    unsafe {
        let _ = PostMessageW(main, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    let close_deadline = Instant::now() + Duration::from_secs(6);
    while !console_thread.is_finished() {
        assert!(
            Instant::now() < close_deadline,
            "console window did not close after disconnect test"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    console_thread.join().unwrap().unwrap();
}
