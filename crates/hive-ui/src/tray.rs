use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use gpui_kit::{App, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    DefSubclassProc, SetWindowSubclass, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD,
    NIM_DELETE, NIN_SELECT, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::SetWindowPos;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, IsIconic, LoadImageW, PostMessageW,
    PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SendMessageW, SetForegroundWindow,
    ShowWindow, TrackPopupMenu, TranslateMessage, HWND_NOTOPMOST, HWND_TOPMOST, ICON_BIG,
    ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MF_SEPARATOR, MF_STRING, MSG, SC_MINIMIZE,
    SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_RESTORE, SW_SHOW, TPM_BOTTOMALIGN, TPM_RIGHTBUTTON,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_SETICON, WM_SYSCOMMAND, WNDCLASSEXW,
};

const APP_ICON_RESOURCE_ID: usize = 1;
const TRAY_ICON_ID: u32 = 1;
const TRAY_WINDOW_CLASS: PCWSTR = w!("HiveControlTrayWindow");
const ACTIVATE_MESSAGE_NAME: PCWSTR = w!("HiveControl.UI.ShowMainWindow");
const MAIN_WINDOW_SUBCLASS_ID: usize = 0x4843;
const WM_TRAYICON: u32 = WM_APP + 1;
const MENU_SHOW: u32 = 1;
const MENU_EXIT: u32 = 2;

static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED_MESSAGE: AtomicU32 = AtomicU32::new(0);
static ACTIVATE_REQUEST_MESSAGE: AtomicU32 = AtomicU32::new(0);

/// Owns the native Windows notification-area icon and hidden message window.
pub struct TrayIcon {
    main_window: isize,
    tray_window: isize,
    thread: Option<JoinHandle<()>>,
}

impl TrayIcon {
    /// Installs the tray icon and close-to-tray behavior for the GPUI window.
    pub fn install(window: &mut Window, app: &mut App) -> Option<Self> {
        let main_window = raw_window_hwnd(window)?;
        let main_raw = main_window.0 as isize;
        let tray = match Self::start(main_window) {
            Ok(tray) => tray,
            Err(error) => {
                let _ = hive_service::logging::append_startup_event(
                    "error",
                    "tray",
                    &format!("tray unavailable: {error:#}"),
                );
                eprintln!("HiveControl tray unavailable: {error:#}");
                window.on_window_should_close(app, |_, app| {
                    app.quit();
                    false
                });
                return None;
            }
        };

        window.on_window_should_close(app, move |_, app| {
            if take_exit_request() {
                app.quit();
            } else {
                hide_main_window(main_raw);
            }
            false
        });
        let _ = hive_service::logging::append_startup_event(
            "info",
            "tray",
            "tray icon installed with close-to-tray behavior",
        );
        Some(tray)
    }

    fn start(main_window: HWND) -> anyhow::Result<Self> {
        let main_raw = main_window.0 as isize;
        if main_raw == 0 {
            anyhow::bail!("main window handle is null");
        }
        MAIN_WINDOW.store(main_raw, Ordering::SeqCst);
        EXIT_REQUESTED.store(false, Ordering::SeqCst);

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let thread = thread::Builder::new()
            .name("hivecontrol-tray".into())
            .spawn(move || match create_tray_window() {
                Ok(tray_window) => {
                    let _ = ready_tx.send(Ok(tray_window.0 as isize));
                    run_tray_loop();
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(format!("{error:#}")));
                }
            })?;

        let tray_raw = match ready_rx.recv() {
            Ok(Ok(raw)) => raw,
            Ok(Err(error)) => {
                let _ = thread.join();
                anyhow::bail!("create tray icon: {error}");
            }
            Err(error) => {
                let _ = thread.join();
                anyhow::bail!("tray thread stopped before initialization: {error}");
            }
        };

        if !unsafe {
            SetWindowSubclass(
                main_window,
                Some(main_window_subclass),
                MAIN_WINDOW_SUBCLASS_ID,
                0,
            )
        }
        .as_bool()
        {
            unsafe {
                let _ = PostMessageW(hwnd(tray_raw), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            let _ = thread.join();
            anyhow::bail!("install main window tray subclass");
        }

        unsafe {
            apply_window_icon(main_window);
        }
        Ok(Self {
            main_window: main_raw,
            tray_window: tray_raw,
            thread: Some(thread),
        })
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::UI::Shell::RemoveWindowSubclass(
                hwnd(self.main_window),
                Some(main_window_subclass),
                MAIN_WINDOW_SUBCLASS_ID,
            );
            let _ = PostMessageW(hwnd(self.tray_window), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        MAIN_WINDOW.store(0, Ordering::SeqCst);
    }
}

fn raw_window_hwnd(window: &Window) -> Option<HWND> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(handle) => Some(hwnd(handle.hwnd.get())),
        _ => None,
    }
}

fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

fn hide_main_window(main_raw: isize) {
    if main_raw != 0 {
        unsafe {
            let _ = ShowWindow(hwnd(main_raw), SW_HIDE);
        }
    }
}

fn show_main_window() {
    let raw = MAIN_WINDOW.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    unsafe {
        let window = hwnd(raw);
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        } else {
            let _ = ShowWindow(window, SW_SHOW);
        }
        let _ = SetForegroundWindow(window);
        let _ = SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        let _ = SetWindowPos(window, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
    }
}

fn take_exit_request() -> bool {
    EXIT_REQUESTED.swap(false, Ordering::SeqCst)
}

fn request_exit() {
    let _ = hive_service::logging::append_startup_event("info", "tray", "exit requested");
    EXIT_REQUESTED.store(true, Ordering::SeqCst);
    let raw = MAIN_WINDOW.load(Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(hwnd(raw), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe fn apply_window_icon(main_window: HWND) {
    let icon = load_app_icon();
    if icon.0.is_null() {
        return;
    }
    SendMessageW(
        main_window,
        WM_SETICON,
        WPARAM(ICON_SMALL as usize),
        LPARAM(icon.0 as isize),
    );
    SendMessageW(
        main_window,
        WM_SETICON,
        WPARAM(ICON_BIG as usize),
        LPARAM(icon.0 as isize),
    );
}

unsafe fn load_app_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    let Ok(module) = GetModuleHandleW(None) else {
        return windows::Win32::UI::WindowsAndMessaging::HICON::default();
    };
    LoadImageW(
        HINSTANCE(module.0),
        PCWSTR(APP_ICON_RESOURCE_ID as _),
        IMAGE_ICON,
        0,
        0,
        LR_DEFAULTSIZE | LR_SHARED,
    )
    .map(|handle| windows::Win32::UI::WindowsAndMessaging::HICON(handle.0))
    .unwrap_or_default()
}

pub(crate) fn activate_existing_instance() -> bool {
    let message = unsafe { RegisterWindowMessageW(ACTIVATE_MESSAGE_NAME) };
    if message == 0 {
        return false;
    }
    let Ok(tray_window) = (unsafe { FindWindowW(TRAY_WINDOW_CLASS, PCWSTR::null()) }) else {
        return false;
    };
    if tray_window.0.is_null() {
        return false;
    }
    unsafe { PostMessageW(tray_window, message, WPARAM(0), LPARAM(0)).is_ok() }
}

fn create_tray_window() -> anyhow::Result<HWND> {
    unsafe {
        let module = GetModuleHandleW(None)?;
        let instance = HINSTANCE(module.0);
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_window_proc),
            hInstance: instance,
            lpszClassName: TRAY_WINDOW_CLASS,
            ..Default::default()
        };
        let atom = RegisterClassExW(&class);
        if atom == 0 {
            anyhow::bail!("RegisterClassExW failed: {}", GetLastError().0);
        }

        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED_MESSAGE.store(taskbar_created, Ordering::SeqCst);
        let activate = RegisterWindowMessageW(ACTIVATE_MESSAGE_NAME);
        ACTIVATE_REQUEST_MESSAGE.store(activate, Ordering::SeqCst);

        let tray_window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            TRAY_WINDOW_CLASS,
            w!("HiveControl Tray"),
            WINDOW_STYLE(0),
            0,
            0,
            1,
            1,
            None,
            None,
            instance,
            None,
        )?;
        if !add_tray_icon(tray_window) {
            let _ = DestroyWindow(tray_window);
            anyhow::bail!("Shell_NotifyIconW(NIM_ADD) failed");
        }
        Ok(tray_window)
    }
}

fn run_tray_loop() {
    let mut message = MSG::default();
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn notify_icon_data(tray_window: HWND) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: tray_window,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAYICON,
        hIcon: unsafe { load_app_icon() },
        ..Default::default()
    };
    copy_wide(&mut data.szTip, "HiveControl");
    data
}

fn add_tray_icon(tray_window: HWND) -> bool {
    let data = notify_icon_data(tray_window);
    unsafe { Shell_NotifyIconW(NIM_ADD, &data).as_bool() }
}

fn remove_tray_icon(tray_window: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: tray_window,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

fn copy_wide(buffer: &mut [u16], value: &str) {
    let encoded: Vec<u16> = value.encode_utf16().take(buffer.len() - 1).collect();
    buffer[..encoded.len()].copy_from_slice(&encoded);
    buffer[encoded.len()] = 0;
}

unsafe extern "system" fn tray_window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TRAYICON => {
            let event = (lparam.0 as u32) & 0xffff;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT => show_main_window(),
                WM_RBUTTONUP => show_context_menu(window),
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match (wparam.0 & 0xffff) as u32 {
                MENU_SHOW => show_main_window(),
                MENU_EXIT => request_exit(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            remove_tray_icon(window);
            let _ = DestroyWindow(window);
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_tray_icon(window);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ if message != 0 && message == ACTIVATE_REQUEST_MESSAGE.load(Ordering::SeqCst) => {
            show_main_window();
            LRESULT(0)
        }
        _ if message != 0 && message == TASKBAR_CREATED_MESSAGE.load(Ordering::SeqCst) => {
            add_tray_icon(window);
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

unsafe fn show_context_menu(tray_window: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let _ = AppendMenuW(menu, MF_STRING, MENU_SHOW as usize, w!("显示主界面"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT as usize, w!("退出 HiveControl"));

    let mut point = POINT::default();
    if GetCursorPos(&mut point).is_ok() {
        let _ = SetForegroundWindow(tray_window);
        let _ = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            point.x,
            point.y,
            0,
            tray_window,
            None,
        );
        let _ = PostMessageW(tray_window, WM_NULL, WPARAM(0), LPARAM(0));
    }
    let _ = DestroyMenu(menu);
}

unsafe extern "system" fn main_window_subclass(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    if message == WM_SYSCOMMAND && (wparam.0 & 0xfff0) as u32 == SC_MINIMIZE {
        let _ = ShowWindow(window, SW_HIDE);
        return LRESULT(0);
    }
    DefSubclassProc(window, message, wparam, lparam)
}
