#![allow(clippy::missing_const_for_thread_local)]
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use hive_protocol::input::{InputEvent, MouseButton};
use windows::Win32::Foundation::{HMODULE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, MAPVK_VK_TO_VSC_EX, VK_NUMLOCK, VK_PAUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, MSLLHOOKSTRUCT,
    PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

const WM_HIVE_SYNC_MOUSE: u32 = WM_APP + 0x31;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl CaptureRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }
}

pub fn normalize_point(rect: CaptureRect, x: i32, y: i32) -> (u16, u16) {
    let width = i64::from((rect.right - rect.left).max(1));
    let height = i64::from((rect.bottom - rect.top).max(1));
    let px = i64::from(x.clamp(rect.left, rect.right.saturating_sub(1)) - rect.left);
    let py = i64::from(y.clamp(rect.top, rect.bottom.saturating_sub(1)) - rect.top);
    let nx = if width > 1 {
        px * 65535 / (width - 1)
    } else {
        0
    };
    let ny = if height > 1 {
        py * 65535 / (height - 1)
    } else {
        0
    };
    (nx.clamp(0, 65535) as u16, ny.clamp(0, 65535) as u16)
}

pub fn map_scancode(scan_code: u8, extended: bool) -> u16 {
    let mut scancode = u16::from(scan_code);
    // The hook marks right Shift as extended, but E0 36 is not a PC Set-1 key.
    if extended && scancode != 0x36 {
        scancode |= 0xe000;
    }
    scancode
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    Mirror,
    Exclusive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostHotkey {
    PauseToggle,
    ReleaseAll,
    FocusSingle,
    FocusBroadcast,
    GlobalBroadcast,
    Pause,
    LayoutOne,
    LayoutFour,
    LayoutNine,
    FocusNext,
    FocusPrevious,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct HotkeyBindings {
    pub pause_toggle: String,
    pub release_all: String,
    pub focus_single: String,
    pub focus_broadcast: String,
    pub global_broadcast: String,
    pub pause: String,
    pub layout_one: String,
    pub layout_four: String,
    pub layout_nine: String,
    pub focus_next: String,
    pub focus_previous: String,
}

impl Default for HotkeyBindings {
    fn default() -> Self {
        Self {
            pause_toggle: "p".into(),
            release_all: "backspace".into(),
            focus_single: "1".into(),
            focus_broadcast: "2".into(),
            global_broadcast: "3".into(),
            pause: "4".into(),
            layout_one: "f1".into(),
            layout_four: "f4".into(),
            layout_nine: "f9".into(),
            focus_next: "right".into(),
            focus_previous: "left".into(),
        }
    }
}

impl HotkeyBindings {
    pub fn action_for(&self, scancode: u16) -> Option<HostHotkey> {
        let matches = |name: &str| configured_key_scancode(name) == Some(scancode);
        if matches(&self.release_all) {
            Some(HostHotkey::ReleaseAll)
        } else if matches(&self.pause_toggle) {
            Some(HostHotkey::PauseToggle)
        } else if matches(&self.focus_single) {
            Some(HostHotkey::FocusSingle)
        } else if matches(&self.focus_broadcast) {
            Some(HostHotkey::FocusBroadcast)
        } else if matches(&self.global_broadcast) {
            Some(HostHotkey::GlobalBroadcast)
        } else if matches(&self.pause) {
            Some(HostHotkey::Pause)
        } else if matches(&self.layout_one) {
            Some(HostHotkey::LayoutOne)
        } else if matches(&self.layout_four) {
            Some(HostHotkey::LayoutFour)
        } else if matches(&self.layout_nine) {
            Some(HostHotkey::LayoutNine)
        } else if matches(&self.focus_next) {
            Some(HostHotkey::FocusNext)
        } else if matches(&self.focus_previous) {
            Some(HostHotkey::FocusPrevious)
        } else {
            None
        }
    }
}

pub fn hotkey_config_path() -> std::path::PathBuf {
    std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("HiveControl")
        .join("hotkeys.json")
}

pub fn ensure_hotkey_config() -> std::io::Result<std::path::PathBuf> {
    let path = hotkey_config_path();
    if !path.exists() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes =
            serde_json::to_vec_pretty(&HotkeyBindings::default()).map_err(std::io::Error::other)?;
        std::fs::write(&path, bytes)?;
    }
    Ok(path)
}

pub fn load_hotkeys() -> HotkeyBindings {
    load_hotkeys_from(&hotkey_config_path()).unwrap_or_default()
}

pub fn load_hotkeys_from(path: &std::path::Path) -> Option<HotkeyBindings> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn configured_key_scancode(name: &str) -> Option<u16> {
    let name = name.trim().to_ascii_lowercase();
    Some(match name.as_str() {
        "backspace" => 0x0e,
        "tab" => 0x0f,
        "enter" => 0x1c,
        "esc" | "escape" => 0x01,
        "space" => 0x39,
        "left" => 0xe04b,
        "right" => 0xe04d,
        "up" => 0xe048,
        "down" => 0xe050,
        "home" => 0xe047,
        "end" => 0xe04f,
        "f1" => 0x3b,
        "f2" => 0x3c,
        "f3" => 0x3d,
        "f4" => 0x3e,
        "f5" => 0x3f,
        "f6" => 0x40,
        "f7" => 0x41,
        "f8" => 0x42,
        "f9" => 0x43,
        "f10" => 0x44,
        "f11" => 0x57,
        "f12" => 0x58,
        "0" => 0x0b,
        "1" => 0x02,
        "2" => 0x03,
        "3" => 0x04,
        "4" => 0x05,
        "5" => 0x06,
        "6" => 0x07,
        "7" => 0x08,
        "8" => 0x09,
        "9" => 0x0a,
        "a" => 0x1e,
        "b" => 0x30,
        "c" => 0x2e,
        "d" => 0x20,
        "e" => 0x12,
        "f" => 0x21,
        "g" => 0x22,
        "h" => 0x23,
        "i" => 0x17,
        "j" => 0x24,
        "k" => 0x25,
        "l" => 0x26,
        "m" => 0x32,
        "n" => 0x31,
        "o" => 0x18,
        "p" => 0x19,
        "q" => 0x10,
        "r" => 0x13,
        "s" => 0x1f,
        "t" => 0x14,
        "u" => 0x16,
        "v" => 0x2f,
        "w" => 0x11,
        "x" => 0x2d,
        "y" => 0x15,
        "z" => 0x2c,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostInputEvent {
    Input(InputEvent),
    Hotkey(HostHotkey),
}

struct CaptureConfig {
    rect: CaptureRect,
    mode: CaptureMode,
    global_mouse: bool,
    mouse_move: Option<Arc<dyn Fn(InputEvent) + Send + Sync>>,
}

struct HookState {
    events: mpsc::Sender<HostInputEvent>,
    config: Arc<Mutex<CaptureConfig>>,
    pressed: HashSet<u16>,
    modifiers: u8,
    swallowed_hotkeys: Vec<u16>,
    bindings: HotkeyBindings,
}

impl HookState {
    fn mode(&self) -> CaptureMode {
        self.config.lock().unwrap().mode
    }

    fn on_keyboard(&mut self, wparam: WPARAM, event: &KBDLLHOOKSTRUCT) -> bool {
        // Do not drop LLKHF_INJECTED events: keyboards reached through RDP,
        // virtual machines, KVM/IPMI, on-screen keyboards, accessibility tools
        // and automation are all delivered as injected input. The reference
        // uulan hook forwards them unchanged too. Host/Agent role locking
        // prevents a local Agent's own SendInput from feeding back into this
        // hook on the same machine.
        if event.scanCode & 0x200 != 0 {
            return false; // synthetic LControl generated by AltGr on some layouts
        }
        let up = wparam.0 as u32 == WM_KEYUP || wparam.0 as u32 == WM_SYSKEYUP;
        let down = wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN;
        if !up && !down {
            return false;
        }
        let extended = event.flags.0 & LLKHF_EXTENDED.0 != 0;
        let scancode = key_scancode(event, extended);
        if scancode == 0 {
            return false;
        }

        let modifier = modifier_bit(scancode);
        if modifier != 0 {
            if up {
                self.modifiers &= !modifier;
            } else {
                self.modifiers |= modifier;
            }
        }

        if up {
            if let Some(position) = self
                .swallowed_hotkeys
                .iter()
                .position(|candidate| *candidate == scancode)
            {
                self.swallowed_hotkeys.swap_remove(position);
                return true;
            }
        } else if self.modifiers & 0b111 == 0b111 {
            if let Some(hotkey) = self.bindings.action_for(scancode) {
                if !self.swallowed_hotkeys.contains(&scancode) {
                    self.swallowed_hotkeys.push(scancode);
                    let _ = self.events.send(HostInputEvent::Hotkey(hotkey));
                }
                return true;
            }
        }

        let repeat = down && !self.pressed.insert(scancode);
        if up {
            self.pressed.remove(&scancode);
        }
        let _ = self.events.send(HostInputEvent::Input(InputEvent::Key {
            scancode,
            down,
            repeat,
        }));
        self.mode() == CaptureMode::Exclusive
    }

    /// Whole-desktop mouse mirroring for GlobalBroadcast modes. Normal
    /// focused/targeted modes use the video child's WM_MOUSE* messages
    /// directly, so this hook is only installed while needed.
    fn on_mouse(&mut self, wparam: WPARAM, event: &MSLLHOOKSTRUCT) -> bool {
        let (enabled, rect, mode, mouse_move) = {
            let config = self.config.lock().unwrap();
            (
                config.global_mouse,
                config.rect,
                config.mode,
                config.mouse_move.clone(),
            )
        };
        if !enabled {
            return false;
        }
        let (x, y) = normalize_point(rect, event.pt.x, event.pt.y);
        let message = wparam.0 as u32;
        if message == WM_MOUSEMOVE {
            let event = InputEvent::MouseAbsolute { x, y };
            if let Some(sink) = mouse_move {
                sink(event);
            } else {
                let _ = self.events.send(HostInputEvent::Input(event));
            }
            return mode == CaptureMode::Exclusive;
        }
        let input = match message {
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let down = matches!(
                    message,
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                );
                let button = match message {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => MouseButton::Left,
                    WM_RBUTTONDOWN | WM_RBUTTONUP => MouseButton::Right,
                    WM_MBUTTONDOWN | WM_MBUTTONUP => MouseButton::Middle,
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        if (event.mouseData >> 16) & 0xffff == 2 {
                            MouseButton::X2
                        } else {
                            MouseButton::X1
                        }
                    }
                    _ => unreachable!(),
                };
                InputEvent::MouseButton {
                    button,
                    down,
                    at_current: false,
                    x,
                    y,
                }
            }
            WM_MOUSEWHEEL => InputEvent::Scroll {
                dx: 0,
                dy: ((event.mouseData >> 16) & 0xffff) as i16,
            },
            WM_MOUSEHWHEEL => InputEvent::Scroll {
                dx: ((event.mouseData >> 16) & 0xffff) as i16,
                dy: 0,
            },
            _ => return false,
        };
        let _ = self.events.send(HostInputEvent::Input(input));
        mode == CaptureMode::Exclusive
    }
}

fn key_scancode(event: &KBDLLHOOKSTRUCT, extended: bool) -> u16 {
    if event.vkCode == u32::from(VK_NUMLOCK.0) {
        return 0x45;
    }
    if event.vkCode == u32::from(VK_PAUSE.0) {
        return 0xe11d;
    }
    let mut scancode = (event.scanCode & 0xff) as u16;
    if scancode == 0 {
        scancode = unsafe { MapVirtualKeyW(event.vkCode, MAPVK_VK_TO_VSC_EX) } as u16;
        if scancode == 0 {
            return 0;
        }
    }
    map_scancode(scancode as u8, extended)
}

fn modifier_bit(scancode: u16) -> u8 {
    match scancode {
        0x1d | 0xe01d => 1,
        0x38 | 0xe038 => 2,
        0x2a | 0x36 => 4,
        _ => 0,
    }
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None::<HookState>) };
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let event = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let consumed = HOOK_STATE.with(|cell| {
            cell.try_borrow_mut()
                .ok()
                .and_then(|mut state| state.as_mut().map(|state| state.on_keyboard(wparam, event)))
                .unwrap_or(false)
        });
        if consumed {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let event = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let consumed = HOOK_STATE.with(|cell| {
            cell.try_borrow_mut()
                .ok()
                .and_then(|mut state| state.as_mut().map(|state| state.on_mouse(wparam, event)))
                .unwrap_or(false)
        });
        if consumed {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

pub struct HostInputCapture {
    pub events: mpsc::Receiver<HostInputEvent>,
    config: Arc<Mutex<CaptureConfig>>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl HostInputCapture {
    pub fn start(rect: CaptureRect, mode: CaptureMode) -> Result<Self> {
        Self::start_inner(rect, mode, None)
    }

    pub fn start_with_mouse_sink(
        rect: CaptureRect,
        mode: CaptureMode,
        mouse_move: Arc<dyn Fn(InputEvent) + Send + Sync>,
    ) -> Result<Self> {
        Self::start_inner(rect, mode, Some(mouse_move))
    }

    fn start_inner(
        rect: CaptureRect,
        mode: CaptureMode,
        mouse_move: Option<Arc<dyn Fn(InputEvent) + Send + Sync>>,
    ) -> Result<Self> {
        let config = Arc::new(Mutex::new(CaptureConfig {
            rect,
            mode,
            global_mouse: false,
            mouse_move,
        }));
        let (events, receiver) = mpsc::channel();
        let (ready, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let thread_config = Arc::clone(&config);
        let thread = std::thread::Builder::new()
            .name("hive-host-input".into())
            .spawn(move || run_hooks(events, thread_config, ready))
            .context("spawn Host input hook thread")?;
        let thread_id = ready_rx
            .recv()
            .context("Host input hook thread stopped during startup")?
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            events: receiver,
            config,
            thread_id,
            thread: Some(thread),
        })
    }

    pub fn set_rect(&self, rect: CaptureRect) {
        self.config.lock().unwrap().rect = rect;
    }

    pub fn set_mode(&self, mode: CaptureMode) {
        self.config.lock().unwrap().mode = mode;
    }

    pub fn mode(&self) -> CaptureMode {
        self.config.lock().unwrap().mode
    }

    /// Enables/disables the global low-level mouse hook. The hook thread
    /// installs or removes WH_MOUSE_LL on demand, so ordinary focused remote
    /// control pays no global mouse-hook latency.
    pub fn set_global_mouse(&self, enabled: bool) {
        let changed = {
            let mut config = self.config.lock().unwrap();
            let changed = config.global_mouse != enabled;
            config.global_mouse = enabled;
            changed
        };
        if changed {
            unsafe {
                let _ =
                    PostThreadMessageW(self.thread_id, WM_HIVE_SYNC_MOUSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for HostInputCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(
                self.thread_id,
                windows::Win32::UI::WindowsAndMessaging::WM_QUIT,
                WPARAM(0),
                LPARAM(0),
            );
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_hooks(
    events: mpsc::Sender<HostInputEvent>,
    config: Arc<Mutex<CaptureConfig>>,
    ready: mpsc::SyncSender<Result<u32, String>>,
) {
    HOOK_STATE.with(|cell| {
        *cell.borrow_mut() = Some(HookState {
            events,
            config: Arc::clone(&config),
            pressed: HashSet::new(),
            modifiers: 0,
            swallowed_hotkeys: Vec::new(),
            bindings: load_hotkeys(),
        });
    });

    let module = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let keyboard = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0) };
    let keyboard = match keyboard {
        Ok(hook) => hook,
        Err(error) => {
            let _ = ready.send(Err(format!("install keyboard hook: {error}")));
            clear_hooks();
            return;
        }
    };
    let mut mouse = None;
    let mouse_enabled = config.lock().unwrap().global_mouse;
    sync_mouse_hook(mouse_enabled, &mut mouse, module);

    let mut message = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
    }
    let thread_id = unsafe { GetCurrentThreadId() };
    let _ = ready.send(Ok(thread_id));
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if message.message == WM_HIVE_SYNC_MOUSE {
                let enabled = config.lock().unwrap().global_mouse;
                sync_mouse_hook(enabled, &mut mouse, module);
            }
        }
        if let Some(hook) = mouse.take() {
            let _ = UnhookWindowsHookEx(hook);
        }
        let _ = UnhookWindowsHookEx(keyboard);
    }
    clear_hooks();
}

fn sync_mouse_hook(enabled: bool, hook: &mut Option<HHOOK>, module: HMODULE) {
    if enabled {
        if hook.is_none() {
            *hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0).ok() };
        }
    } else if let Some(existing) = hook.take() {
        unsafe {
            let _ = UnhookWindowsHookEx(existing);
        }
    }
}

fn clear_hooks() {
    HOOK_STATE.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        KBDLLHOOKSTRUCT_FLAGS, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED,
    };

    fn state() -> (HookState, mpsc::Receiver<HostInputEvent>) {
        let (events, receiver) = mpsc::channel();
        let config = Arc::new(Mutex::new(CaptureConfig {
            rect: CaptureRect::new(0, 0, 1920, 1080),
            mode: CaptureMode::Mirror,
            global_mouse: false,
            mouse_move: None,
        }));
        (
            HookState {
                events,
                config,
                pressed: HashSet::new(),
                modifiers: 0,
                swallowed_hotkeys: Vec::new(),
                bindings: HotkeyBindings::default(),
            },
            receiver,
        )
    }

    fn keyboard_event(vk: u32, scan: u32, flags: u32) -> KBDLLHOOKSTRUCT {
        KBDLLHOOKSTRUCT {
            vkCode: vk,
            scanCode: scan,
            flags: KBDLLHOOKSTRUCT_FLAGS(flags),
            time: 0,
            dwExtraInfo: 0,
        }
    }

    #[test]
    fn injected_keyboard_events_are_forwarded_unchanged() {
        let (mut state, receiver) = state();
        let flags = LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0;
        assert!(!state.on_keyboard(
            WPARAM(WM_KEYDOWN as usize),
            &keyboard_event(0x41, 0x1e, flags)
        ));
        assert!(!state.on_keyboard(
            WPARAM(WM_KEYUP as usize),
            &keyboard_event(0x41, 0x1e, flags)
        ));
        assert_eq!(
            receiver.try_recv().unwrap(),
            HostInputEvent::Input(InputEvent::Key {
                scancode: 0x1e,
                down: true,
                repeat: false,
            })
        );
        assert_eq!(
            receiver.try_recv().unwrap(),
            HostInputEvent::Input(InputEvent::Key {
                scancode: 0x1e,
                down: false,
                repeat: false,
            })
        );
    }

    #[test]
    fn synthetic_altgr_control_scancode_is_ignored() {
        let (mut state, receiver) = state();
        assert!(!state.on_keyboard(WPARAM(WM_KEYDOWN as usize), &keyboard_event(0x11, 0x21d, 0)));
        assert!(receiver.try_recv().is_err());
    }
}
