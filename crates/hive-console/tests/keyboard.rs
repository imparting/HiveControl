use std::sync::Arc;
use std::time::{Duration, Instant};

use hive_console::backend::{ConnectRequest, ConsoleLaunch, LaunchSlot};
use hive_console::window;
use hive_protocol::input::InputEvent;
use hive_protocol::video::DisplayMode;
use hive_protocol::AgentId;
use hive_session::policy::Layout;
use hive_sinks::{RecordingSink, SinkKind};
use hive_transport::server::{serve_agent, AgentConfig};
use tokio::net::TcpListener;
use uuid::Uuid;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowTextLengthW, GetWindowTextW, PostMessageW, WM_CLOSE, WM_COMMAND,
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
            windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                hwnd,
                Some(&mut owner),
            );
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

fn send_key_a() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0x41),
                    wScan: 0,
                    dwFlags: Default::default(),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0x41),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    assert_eq!(sent, 2, "SendInput failed");
}

#[test]
fn injected_keyboard_events_reach_the_agent_sink_through_the_console_hook() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let address = listener.local_addr().unwrap();
    let agent_uuid = Uuid::from_u128(0x2468);
    let sink = Arc::new(RecordingSink::new(SinkKind::Software));
    let config = AgentConfig {
        agent_id: agent_uuid,
        password: "secret".into(),
        sink: sink.clone(),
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

    let launch = ConsoleLaunch {
        title: "HiveControl 控制台 — 键盘测试".into(),
        layout: Layout::One,
        sessions: vec![ConnectRequest {
            address: address.to_string(),
            password: "secret".into(),
            label: "PC-TEST".into(),
            agent_id: Some(AgentId(agent_uuid)),
        }],
        slots: vec![LaunchSlot {
            label: "PC-TEST".into(),
            note: None,
            session_index: Some(0),
        }],
        keep_disconnected_slots: false,
    };
    let console_thread = std::thread::Builder::new()
        .name("hive-console-keyboard-test".into())
        .spawn(move || window::run_launch(Some(launch)))
        .unwrap();

    let main = wait_for_window(w!("HiveControlConsole"), Duration::from_secs(5))
        .expect("console window was not created");
    let connect_deadline = Instant::now() + Duration::from_secs(5);
    while !window_text(main).contains("PC-TEST") {
        assert!(
            Instant::now() < connect_deadline,
            "console did not connect to loopback Agent: {:?}",
            window_text(main)
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Global broadcast skips the foreground-window gate, so the test does not
    // depend on which window the desktop happens to focus.
    unsafe {
        let _ = PostMessageW(main, WM_COMMAND, WPARAM(2003), LPARAM(0));
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        send_key_a();
        std::thread::sleep(Duration::from_millis(100));
        let applied = sink.snapshot().applied;
        let has_down = applied.iter().any(|event| {
            matches!(
                event,
                InputEvent::Key {
                    scancode: 0x1e,
                    down: true,
                    ..
                }
            )
        });
        let has_up = applied.iter().any(|event| {
            matches!(
                event,
                InputEvent::Key {
                    scancode: 0x1e,
                    down: false,
                    ..
                }
            )
        });
        if has_down && has_up {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "keyboard events did not reach Agent sink: {applied:?}"
        );
    }

    unsafe {
        let _ = PostMessageW(main, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    let close_deadline = Instant::now() + Duration::from_secs(6);
    while !console_thread.is_finished() {
        assert!(Instant::now() < close_deadline, "console did not close");
        std::thread::sleep(Duration::from_millis(25));
    }
    console_thread.join().unwrap().unwrap();
    server.abort();
    runtime.shutdown_timeout(Duration::from_millis(100));
}
