use std::time::{Duration, Instant};

use hive_console::backend::{ConsoleLaunch, LaunchSlot};
use hive_console::window;
use hive_service::ui_settings::{save_ui_settings, UiSettings};
use hive_session::policy::Layout;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    mouse_event, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetCursorPos, GetForegroundWindow, GetLayeredWindowAttributes,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsChild, IsWindowVisible, PostMessageW, SendMessageW, SetCursorPos,
    SetForegroundWindow, SetWindowPos, GWL_STYLE, HTCLIENT, HTLEFT, HTTOP, HWND_TOPMOST,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, WM_CLOSE,
    WM_COMMAND, WM_NCCALCSIZE, WM_NCHITTEST, WS_CAPTION, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
    WS_SYSMENU, WS_THICKFRAME, WS_VISIBLE,
};

/// Brings our test console to the foreground, so fullscreen title-bar
/// auto-reveal (which only reacts while active) is deterministic even when
/// `cargo test` runs from a background terminal. Thread-input attachment is
/// tried first; if Windows' foreground lock still refuses it, a real click on
/// the visible window supplies the input event that activates it.
fn force_foreground(hwnd: HWND) {
    let deadline = Instant::now() + Duration::from_secs(4);
    let started = Instant::now();
    let mut last_click: Option<Instant> = None;
    loop {
        if Instant::now() >= deadline {
            panic!("could not bring the console window to the foreground");
        }
        unsafe {
            let foreground = GetForegroundWindow();
            if foreground == hwnd || IsChild(hwnd, foreground).as_bool() {
                return;
            }
            let current = GetCurrentThreadId();
            let foreground_thread = GetWindowThreadProcessId(foreground, None);
            if foreground_thread != 0 {
                let _ = AttachThreadInput(current, foreground_thread, true);
            }
            let _ = SetForegroundWindow(hwnd);
            if foreground_thread != 0 {
                let _ = AttachThreadInput(current, foreground_thread, false);
            }
            let retry_click =
                last_click.is_none_or(|at| at.elapsed() >= Duration::from_millis(400));
            if started.elapsed() >= Duration::from_millis(250) && retry_click {
                last_click = Some(Instant::now());
                // Make sure the point belongs to our window even if another
                // application was covering it, then click its title area.
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
                let mut rect = RECT::default();
                if GetWindowRect(hwnd, &mut rect).is_ok() {
                    let x = rect.left + ((rect.right - rect.left) / 2).clamp(24, 120);
                    let _ = SetCursorPos(x, rect.top + 10);
                    mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
                    std::thread::sleep(Duration::from_millis(15));
                    mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
                    std::thread::sleep(Duration::from_millis(15));
                    // The synthetic click grants this process foreground
                    // rights; retry immediately while those rights are fresh.
                    let _ = SetForegroundWindow(hwnd);
                }
            }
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

fn find_process_window(class: windows::core::PCWSTR) -> Option<HWND> {
    let process_id = std::process::id();
    let mut after = HWND::default();
    loop {
        let hwnd =
            unsafe { FindWindowExW(HWND::default(), after, class, windows::core::PCWSTR::null()) }
                .ok()?;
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

fn wait_for_window(class: windows::core::PCWSTR, timeout: Duration) -> Option<HWND> {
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

fn wait_visible(hwnd: HWND, wanted: bool, timeout: Duration, what: &str) {
    let deadline = Instant::now() + timeout;
    while unsafe { IsWindowVisible(hwnd).as_bool() } != wanted {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn close_console(main: HWND, thread: std::thread::JoinHandle<anyhow::Result<()>>) {
    unsafe {
        let _ = PostMessageW(main, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    let deadline = Instant::now() + Duration::from_secs(7);
    while !thread.is_finished() {
        assert!(Instant::now() < deadline, "console did not close");
        std::thread::sleep(Duration::from_millis(25));
    }
    thread.join().unwrap().unwrap();
}

#[test]
fn console_window_is_frameless_resizable_and_has_custom_chrome() {
    let settings_path = std::env::temp_dir().join(format!(
        "hivecontrol-chrome-test-{}.json",
        std::process::id()
    ));
    std::env::set_var("HIVECONTROL_UI_SETTINGS", &settings_path);
    std::env::set_var("HIVECONTROL_SKIP_QUALITY_PROBE", "1");
    let mut settings = UiSettings {
        dark: Some(true),
        overlay_opacity_percent: 65,
        ..Default::default()
    };
    assert!(save_ui_settings(&settings));

    let console_thread = std::thread::Builder::new()
        .name("hive-console-chrome-test".into())
        .spawn(|| {
            window::run_launch(Some(ConsoleLaunch {
                title: "HiveControl 控制台".into(),
                layout: Layout::One,
                sessions: Vec::new(),
                slots: vec![LaunchSlot {
                    label: "PC-OFFLINE".into(),
                    note: Some("等待连接".into()),
                    session_index: Some(0),
                }],
                keep_disconnected_slots: false,
            }))
        })
        .unwrap();
    let main = wait_for_window(w!("HiveControlConsole"), Duration::from_secs(5))
        .expect("console window was not created");

    let style = unsafe { GetWindowLongPtrW(main, GWL_STYLE) } as u32;
    assert_eq!(
        style & WS_CAPTION.0,
        0,
        "native caption must be removed for a frameless console"
    );
    assert_ne!(style & WS_THICKFRAME.0, 0, "window must remain resizable");
    assert_ne!(style & WS_MINIMIZEBOX.0, 0);
    assert_ne!(style & WS_MAXIMIZEBOX.0, 0);
    assert_ne!(style & WS_SYSMENU.0, 0);

    let chrome_deadline = Instant::now() + Duration::from_secs(2);
    let chrome = loop {
        if let Ok(hwnd) = unsafe {
            FindWindowExW(
                main,
                HWND::default(),
                w!("HiveControlConsoleChrome"),
                windows::core::PCWSTR::null(),
            )
        } {
            if !hwnd.0.is_null() {
                break hwnd;
            }
        }
        assert!(
            Instant::now() < chrome_deadline,
            "custom chrome child window must exist"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    wait_visible(
        chrome,
        true,
        Duration::from_secs(2),
        "custom title bar must be visible by default",
    );

    // WM_NCCALCSIZE(wParam=TRUE) must leave the whole window as client area.
    let mut params = [0isize; 8];
    let result = unsafe {
        SendMessageW(
            main,
            WM_NCCALCSIZE,
            WPARAM(1),
            LPARAM(params.as_mut_ptr() as isize),
        )
    };
    assert_eq!(result.0, 0);

    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(main, &mut rect).unwrap();
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    // Hit-testing at the physical edges still initiates resize, while the
    // interior stays client area for tile input.
    let screen_hit = |x: i32, y: i32| -> isize {
        let lparam = LPARAM((((y as i64 & 0xffff) << 16) | (x as i64 & 0xffff)) as isize);
        unsafe { SendMessageW(main, WM_NCHITTEST, WPARAM(0), lparam).0 }
    };
    assert_eq!(
        screen_hit(rect.left + 2, rect.top + height / 2),
        HTLEFT as isize
    );
    assert_eq!(
        screen_hit(rect.left + width / 2, rect.top + 2),
        HTTOP as isize
    );
    assert_eq!(
        screen_hit(rect.left + width / 2, rect.top + height / 2),
        HTCLIENT as isize
    );

    // Floating HUD: hidden by default; corner ButtonGroup commands show it at
    // the chosen tile corner. Background and text are separate layered windows
    // so opacity comes from the shared main-window settings.
    let find_child = |class: PCWSTR| -> HWND {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(hwnd) = unsafe { FindWindowExW(main, HWND::default(), class, PCWSTR::null()) }
            {
                if !hwnd.0.is_null() {
                    return hwnd;
                }
            }
            assert!(Instant::now() < deadline, "child window not created");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let status = find_child(w!("HiveControlTileStatus"));
    let status_bg = find_child(w!("HiveControlTileStatusBg"));
    assert!(!unsafe { IsWindowVisible(status).as_bool() });
    assert!(!unsafe { IsWindowVisible(status_bg).as_bool() });
    unsafe {
        let _ = PostMessageW(main, WM_COMMAND, WPARAM(7201), LPARAM(0));
    }
    wait_visible(
        status,
        true,
        Duration::from_secs(2),
        "floating HUD did not appear after selecting top-left",
    );
    wait_visible(
        status_bg,
        true,
        Duration::from_secs(2),
        "floating HUD background did not appear",
    );
    let text = window_text(status);
    assert!(text.contains("名称: PC-OFFLINE"), "text={text:?}");
    assert!(
        text.lines().count() >= 2,
        "expected one field per line: {text:?}"
    );
    let layered_alpha = |hwnd: HWND| -> u8 {
        let mut key = windows::Win32::Foundation::COLORREF(0);
        let mut alpha = 0u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        unsafe {
            GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags))
                .unwrap();
        }
        assert_ne!(
            flags.0 & LWA_ALPHA.0,
            0,
            "expected LWA_ALPHA layered window"
        );
        alpha
    };
    let alpha65 = layered_alpha(status_bg);
    assert!((i32::from(alpha65) - 166).abs() <= 1, "alpha={alpha65}");
    let mut status_rect = RECT::default();
    unsafe {
        GetWindowRect(status, &mut status_rect).unwrap();
    }
    assert!(status_rect.top >= rect.top + 30, "HUD overlaps title bar");
    assert!(status_rect.left >= rect.left && status_rect.right <= rect.right);
    unsafe {
        let _ = PostMessageW(main, WM_COMMAND, WPARAM(7204), LPARAM(0));
    }
    let corner_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        unsafe {
            GetWindowRect(status, &mut status_rect).unwrap();
        }
        if status_rect.top > rect.top + height / 2 && status_rect.left > rect.left + width / 2 {
            break;
        }
        assert!(
            Instant::now() < corner_deadline,
            "HUD did not move to the bottom-right corner: {status_rect:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Main-window settings changes (fields, opacity, theme, quality button
    // visibility) sync live into the open console without reopening it.
    settings.overlay_fields.set(0, false);
    settings.overlay_opacity_percent = 30;
    settings.dark = Some(false);
    settings.quality.visible[0] = false;
    assert!(save_ui_settings(&settings));
    let field_deadline = Instant::now() + Duration::from_secs(3);
    while window_text(status).contains("名称:") {
        assert!(
            Instant::now() < field_deadline,
            "name field did not disappear after settings change"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let opacity_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let alpha = layered_alpha(status_bg);
        if (i32::from(alpha) - 77).abs() <= 1 {
            break;
        }
        assert!(
            Instant::now() < opacity_deadline,
            "opacity setting did not sync: alpha={alpha}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // Quality tiers are fixed: synchronization may hide a button but the
    // selected fixed tier stays "标准" and its label never changes.
    let quality_sync_until = Instant::now() + Duration::from_millis(450);
    while Instant::now() < quality_sync_until {
        let title = window_text(main);
        assert!(
            title.contains("画质:标准"),
            "fixed quality label changed unexpectedly: {title:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let theme_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut immersive = BOOL(1);
        let result = unsafe {
            DwmGetWindowAttribute(
                main,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &mut immersive as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<BOOL>() as u32,
            )
        };
        if result.is_ok() && !immersive.as_bool() {
            break;
        }
        if result.is_err() {
            // Attribute unsupported on this Windows build; palette logic is
            // still covered by the unit test.
            break;
        }
        assert!(
            Instant::now() < theme_deadline,
            "light theme did not sync to the console DWM attributes"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        let _ = PostMessageW(main, WM_COMMAND, WPARAM(7200), LPARAM(0));
    }
    wait_visible(status, false, Duration::from_secs(2), "HUD did not hide");
    wait_visible(
        status_bg,
        false,
        Duration::from_secs(2),
        "HUD background did not hide",
    );

    // Fullscreen must stay visible (the previous implementation dropped
    // WS_VISIBLE, producing a black click-through window).
    force_foreground(main);
    unsafe {
        let _ = PostMessageW(main, WM_COMMAND, WPARAM(7100), LPARAM(0));
    }
    let fullscreen_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let style = unsafe { GetWindowLongPtrW(main, GWL_STYLE) } as u32;
        if style & WS_THICKFRAME.0 == 0 {
            assert_ne!(
                style & WS_VISIBLE.0,
                0,
                "fullscreen style must keep WS_VISIBLE"
            );
            assert!(
                unsafe { IsWindowVisible(main).as_bool() },
                "fullscreen window must stay visible"
            );
            break;
        }
        assert!(
            Instant::now() < fullscreen_deadline,
            "fullscreen did not drop the resize frame: {style:#x}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let tile = find_child(w!("HiveControlVideoTile"));
    assert!(
        unsafe { IsWindowVisible(tile).as_bool() },
        "video tile must remain visible in fullscreen"
    );
    // In fullscreen the custom title bar auto-hides and slides in when the
    // pointer reaches the top edge, then slides out once the pointer leaves.
    let chrome = find_child(w!("HiveControlConsoleChrome"));
    let mut cursor_before = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cursor_before);
    }
    let mut main_rect = RECT::default();
    unsafe {
        let _ = GetWindowRect(main, &mut main_rect);
    }
    force_foreground(main);
    unsafe {
        let _ = SetCursorPos(
            main_rect.left + (main_rect.right - main_rect.left) / 2,
            main_rect.top + 1,
        );
    }
    wait_visible(
        chrome,
        true,
        Duration::from_secs(2),
        "fullscreen title bar did not slide in at the top edge",
    );
    let slide_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut chrome_rect = RECT::default();
        unsafe {
            let _ = GetWindowRect(chrome, &mut chrome_rect);
        }
        if chrome_rect.top >= main_rect.top - 1 {
            break;
        }
        assert!(
            Instant::now() < slide_deadline,
            "fullscreen title bar did not finish sliding in: {chrome_rect:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    unsafe {
        let _ = SetCursorPos(
            main_rect.left + (main_rect.right - main_rect.left) / 2,
            main_rect.top + (main_rect.bottom - main_rect.top) / 2,
        );
    }
    wait_visible(
        chrome,
        false,
        Duration::from_secs(3),
        "fullscreen title bar did not slide out after the pointer left",
    );
    unsafe {
        let _ = SetCursorPos(cursor_before.x, cursor_before.y);
    }
    unsafe {
        let _ = PostMessageW(main, WM_COMMAND, WPARAM(7100), LPARAM(0));
    }
    let restore_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let style = unsafe { GetWindowLongPtrW(main, GWL_STYLE) } as u32;
        if style & WS_THICKFRAME.0 != 0 {
            assert_ne!(
                style & WS_VISIBLE.0,
                0,
                "restored window must keep WS_VISIBLE"
            );
            break;
        }
        assert!(
            Instant::now() < restore_deadline,
            "exiting fullscreen did not restore the resize frame: {style:#x}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    close_console(main, console_thread);
    let _ = std::fs::remove_file(settings_path);
}
