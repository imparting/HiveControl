use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hive_input::{CaptureMode, CaptureRect, HostHotkey, HostInputCapture, HostInputEvent};
use hive_protocol::input::InputEvent;
use hive_protocol::sink::{SinkSelection, SinkStatus};
use hive_protocol::{AgentId, SessionId};
use hive_service::ui_settings::{
    load_ui_settings, OverlayFields, OVERLAY_FIELD_COUNT, OVERLAY_FIELD_LABELS,
};
use hive_service::video_quality::{
    default_quality_index, name as quality_name, profile as quality_profile, quality_supported,
    QualitySettings, QUALITY_PRESET_COUNT,
};
use hive_session::gate::InputMode;
use hive_session::policy::{GroupId, Layout, TargetSelector};
use hive_transport::host::MouseRoute;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, FrameRect, GetDC, GetMonitorInfoW, GetStockObject, InvalidateRect, LineTo,
    MonitorFromWindow, MoveToEx, ReleaseDC, ScreenToClient, SelectObject, SetBkMode, SetTextColor,
    BLACK_BRUSH, DEFAULT_GUI_FONT, DRAW_TEXT_FORMAT, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, HBRUSH, HDC, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::backend::{
    spawn_backend, CommandSender, ConnectRequest, ConsoleCommand, ConsoleEvent, ConsoleLaunch,
    EventReceiver, GroupInfo, SessionInfo,
};
use crate::render::{RenderTarget, RenderWorker, VideoHub, VideoMetrics};

const WINDOW_CLASS: windows::core::PCWSTR = w!("HiveControlConsole");
const TILE_CLASS: windows::core::PCWSTR = w!("HiveControlVideoTile");
const STATUS_CLASS: windows::core::PCWSTR = w!("HiveControlTileStatus");
const STATUS_BG_CLASS: windows::core::PCWSTR = w!("HiveControlTileStatusBg");
const NOTICE_CLASS: windows::core::PCWSTR = w!("HiveControlDisconnectNotice");
const CHROME_CLASS: windows::core::PCWSTR = w!("HiveControlConsoleChrome");
const STATUS_BACKGROUND_KEY: COLORREF = COLORREF(0);
const OVERLAY_PANEL_WIDTH: i32 = 232;
const OVERLAY_LINE_HEIGHT: i32 = 18;
const OVERLAY_PADDING_X: i32 = 10;
const OVERLAY_PADDING_Y: i32 = 7;
const OVERLAY_MARGIN: i32 = 10;
const TILE_BORDER: i32 = 1;
const WM_APP_BACKEND: u32 = WM_APP + 1;
const WM_APP_FOCUS_TILE: u32 = WM_APP + 2;
const TIMER_INPUT: usize = 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const SETTINGS_POLL_INTERVAL: Duration = Duration::from_millis(300);

// Frameless console chrome matching the GPUI main window title bar: 34px
// height, theme title_bar.background, icon + HiveControl/page, ButtonGroups
// and 34px window controls. The bar is visible by default; fullscreen hides it
// until the pointer reaches the top edge, then slides in/out.
const TITLE_BAR_HEIGHT: i32 = 34;
const CHROME_REVEAL_ZONE: i32 = 8;
const CHROME_BRAND_WIDTH: i32 = 166;
const CHROME_CAPTION_BUTTON_WIDTH: i32 = 34;
const CHROME_CONTROL_HEIGHT: i32 = 22;
const CHROME_CONTROL_GAP: i32 = 6;
const CHROME_QUALITY_SEGMENT_WIDTH: i32 = 44;
const CHROME_MODE_SEGMENT_WIDTH: i32 = 54;
const CHROME_OVERLAY_SEGMENT_WIDTH: i32 = 40;
const WINDOW_RESIZE_BORDER: i32 = 6;
const CHROME_HIDE_DELAY: Duration = Duration::from_millis(400);
const CHROME_SLIDE_DURATION: f32 = 0.14;
const WINDOW_MIN_WIDTH: i32 = 960;
const WINDOW_MIN_HEIGHT: i32 = 500;

/// Palette parsed from the shared GPUI `themes.json`, so the console title
/// bar, borders, HUD and placeholder screens stay in sync with the main UI
/// theme (dark/light) instead of duplicating hard-coded colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConsolePalette {
    background: COLORREF,
    foreground: COLORREF,
    border: COLORREF,
    muted_background: COLORREF,
    muted_foreground: COLORREF,
    secondary_hover: COLORREF,
    secondary_active: COLORREF,
    primary: COLORREF,
    primary_hover: COLORREF,
    primary_foreground: COLORREF,
    danger: COLORREF,
    input_border: COLORREF,
    window_border: COLORREF,
    title_bar: COLORREF,
    title_bar_border: COLORREF,
    popover: COLORREF,
    popover_foreground: COLORREF,
}

impl ConsolePalette {
    fn fallback_dark() -> Self {
        Self {
            background: COLORREF(0x0033_2c28),       // #282c33
            foreground: COLORREF(0x00e5_e0dc),       // #dce0e5
            border: COLORREF(0x0046_3c36),           // #363c46
            muted_background: COLORREF(0x003e_342f), // #2f343e
            muted_foreground: COLORREF(0x00bc_afa9), // #a9afbc
            secondary_hover: COLORREF(0x0046_3c36),  // #363c46
            secondary_active: COLORREF(0x0056_4a45), // #454a56
            primary: COLORREF(0x00d8_7d3b),          // #3b7dd8
            primary_hover: COLORREF(0x00e2_8947),    // #4789e2
            primary_foreground: COLORREF(0x00ff_ffff),
            danger: COLORREF(0x0077_72d0),             // #d07277
            input_border: COLORREF(0x0057_4b46),       // #464b57
            window_border: COLORREF(0x0057_4b46),      // #464b57
            title_bar: COLORREF(0x004d_413b),          // #3b414d
            title_bar_border: COLORREF(0x0046_3c36),   // #363c46
            popover: COLORREF(0x003e_342f),            // #2f343e
            popover_foreground: COLORREF(0x00e5_e0dc), // #dce0e5
        }
    }
}

#[derive(serde::Deserialize)]
struct ThemeFile {
    themes: Vec<ThemeEntry>,
}

#[derive(serde::Deserialize)]
struct ThemeEntry {
    mode: String,
    colors: HashMap<String, String>,
}

fn parse_hex_color(value: &str) -> Option<COLORREF> {
    let hex = value.strip_prefix('#')?;
    if hex.len() < 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(COLORREF(
        u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16),
    ))
}

fn parse_console_palette(themes_json: &str, dark: bool) -> Option<ConsolePalette> {
    let file: ThemeFile = serde_json::from_str(themes_json).ok()?;
    let wanted = if dark { "dark" } else { "light" };
    let colors = &file
        .themes
        .iter()
        .find(|theme| theme.mode == wanted)?
        .colors;
    let color = |key: &str| colors.get(key).and_then(|value| parse_hex_color(value));
    let fallback = ConsolePalette::fallback_dark();
    Some(ConsolePalette {
        background: color("background").unwrap_or(fallback.background),
        foreground: color("foreground").unwrap_or(fallback.foreground),
        border: color("border").unwrap_or(fallback.border),
        muted_background: color("muted.background").unwrap_or(fallback.muted_background),
        muted_foreground: color("muted.foreground").unwrap_or(fallback.muted_foreground),
        secondary_hover: color("secondary.hover.background").unwrap_or(fallback.secondary_hover),
        secondary_active: color("secondary.active.background").unwrap_or(fallback.secondary_active),
        primary: color("primary.background").unwrap_or(fallback.primary),
        primary_hover: color("primary.hover.background").unwrap_or(fallback.primary_hover),
        primary_foreground: color("primary.foreground").unwrap_or(fallback.primary_foreground),
        danger: color("danger.background").unwrap_or(fallback.danger),
        input_border: color("input.border").unwrap_or(fallback.input_border),
        window_border: color("window.border").unwrap_or(fallback.window_border),
        title_bar: color("title_bar.background").unwrap_or(fallback.title_bar),
        title_bar_border: color("title_bar.border").unwrap_or(fallback.title_bar_border),
        popover: color("popover.background").unwrap_or(fallback.popover),
        popover_foreground: color("popover.foreground").unwrap_or(fallback.popover_foreground),
    })
}

fn console_palette(dark: bool) -> ConsolePalette {
    static DARK: OnceLock<Option<ConsolePalette>> = OnceLock::new();
    static LIGHT: OnceLock<Option<ConsolePalette>> = OnceLock::new();
    let parsed = if dark {
        *DARK.get_or_init(|| {
            parse_console_palette(include_str!("../../hive-ui/src/themes.json"), true)
        })
    } else {
        *LIGHT.get_or_init(|| {
            parse_console_palette(include_str!("../../hive-ui/src/themes.json"), false)
        })
    };
    parsed.unwrap_or_else(ConsolePalette::fallback_dark)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum ChromeHit {
    #[default]
    None,
    Quality(usize),
    ModeFocusBroadcast,
    ModeGlobalBroadcast,
    ReplaySoftware,
    ReplayHardware,
    OverlayHide,
    OverlayTopLeft,
    OverlayTopRight,
    OverlayBottomLeft,
    OverlayBottomRight,
    Fullscreen,
    Minimize,
    Maximize,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum OverlayCorner {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

const ID_LAYOUT_ONE: usize = 1001;
const ID_LAYOUT_TWO: usize = 1002;
const ID_LAYOUT_THREE_LEFT: usize = 1003;
const ID_LAYOUT_THREE_RIGHT: usize = 1004;
const ID_LAYOUT_FOUR: usize = 1005;
const ID_LAYOUT_FOUR_LEFT: usize = 1006;
const ID_LAYOUT_FOUR_RIGHT: usize = 1007;
const ID_LAYOUT_SIX_WIDE: usize = 1008;
const ID_LAYOUT_SIX_TALL: usize = 1009;
const ID_LAYOUT_EIGHT: usize = 1010;
const ID_LAYOUT_NINE: usize = 1011;
const ID_FOCUS_SINGLE: usize = 2001;
const ID_FOCUS_BROADCAST: usize = 2002;
const ID_GLOBAL_MIRROR: usize = 2003;
const ID_GLOBAL_EXCLUSIVE: usize = 2004;
const ID_PAUSE: usize = 2005;
const ID_RELEASE_ALL: usize = 2006;
const ID_MOUSE_RELATIVE: usize = 2100;
const ID_ZOOM: usize = 3001;
const ID_CLEAR_ZOOM: usize = 3002;
const ID_SINK_SOFTWARE: usize = 4001;
const ID_SINK_KM04: usize = 4002;
const ID_SINK_FALLBACK: usize = 4003;
const ID_NEW_GROUP: usize = 5001;
const ID_GROUP_ADD: usize = 5002;
const ID_GROUP_REMOVE: usize = 5003;
const ID_GROUP_TARGET: usize = 5004;
const ID_GROUP_FOCUS_BROADCAST: usize = 5005;
const ID_CYCLE_GROUP: usize = 5006;
const ID_DEVICE_TARGET: usize = 5007;
const ID_ALIGN_DISPLAYS: usize = 6001;
const ID_CONFIRM_ALIGNMENT: usize = 6002;
const ID_ROLLBACK_ALIGNMENT: usize = 6003;
const ID_WINDOW_FULLSCREEN: usize = 7100;
const ID_OVERLAY_HIDE: usize = 7200;
const ID_OVERLAY_POS_TL: usize = 7201;
const ID_OVERLAY_POS_TR: usize = 7202;
const ID_OVERLAY_POS_BL: usize = 7203;
const ID_OVERLAY_POS_BR: usize = 7204;
const ID_QUALITY_BASE: usize = 7300;

struct Tile {
    label: String,
    session: Option<SessionId>,
    info: Option<SessionInfo>,
    placeholder: Option<String>,
    stream_generation: u64,
    hwnd: HWND,
    /// Transparent-background text/border layer (color-keyed black).
    status_hwnd: HWND,
    /// Theme popover background layer whose global alpha follows the HUD
    /// opacity setting, keeping the text crisp while the card stays translucent.
    status_bg_hwnd: HWND,
    metrics: Arc<Mutex<VideoMetrics>>,
}

pub struct ConsoleState {
    hwnd: HWND,
    backend: CommandSender,
    backend_events: EventReceiver,
    backend_thread: Option<std::thread::JoinHandle<()>>,
    video: Arc<VideoHub>,
    /// One render worker and decoder per real Agent session. Mirrored slots
    /// sharing a session present that session's one decoded picture.
    renderers: HashMap<SessionId, RenderWorker>,
    mouse_route: MouseRoute,
    input: HostInputCapture,
    primary_rect: CaptureRect,
    tiles: BTreeMap<usize, Tile>,
    by_control_id: HashMap<usize, usize>,
    next_control_id: usize,
    next_slot: usize,
    /// Maps a visual slot to the index in the launch's unique session list.
    slot_bindings: Vec<Option<usize>>,
    /// Stable Agent id expected for each unique launch session (if known).
    expected_agents: Vec<Option<AgentId>>,
    keep_disconnected_slots: bool,
    title_base: String,
    layout: Layout,
    mode: InputMode,
    focused: Option<SessionId>,
    focused_tile: Option<usize>,
    zoomed: Option<SessionId>,
    zoomed_tile: Option<usize>,
    notice_hwnd: HWND,
    chrome_hwnd: HWND,
    /// Logical target state of the custom title bar. Normally always true;
    /// in fullscreen it is hidden and revealed as a top-edge slide-in overlay.
    chrome_visible: bool,
    /// Slide progress 0.0 (hidden above the top edge) .. 1.0 (fully shown).
    chrome_slide: f32,
    chrome_anim_at: Instant,
    chrome_hot: ChromeHit,
    chrome_left_at: Option<Instant>,
    chrome_modal: bool,
    fullscreen: bool,
    fullscreen_placement: Option<WINDOWPLACEMENT>,
    auto_fit_enabled: bool,
    auto_fit_guard: bool,
    last_session_count: usize,
    mode_preference: Option<InputMode>,
    sink_default_checked: HashSet<SessionId>,
    overlay_visible: bool,
    overlay_corner: OverlayCorner,
    overlay_fields: OverlayFields,
    overlay_opacity_percent: u8,
    palette: ConsolePalette,
    settings_checked_at: Instant,
    last_error: Option<String>,
    sink_status: HashMap<SessionId, SinkStatus>,
    last_stats_refresh: Instant,
    groups: Vec<GroupInfo>,
    current_group: Option<GroupId>,
    alignment_pending: bool,
    alignment_notice: Option<String>,
    quality_settings: QualitySettings,
    quality_index: usize,
    quality_supported: [bool; QUALITY_PRESET_COUNT],
    relative_mouse: bool,
    mouse_buttons: u8,
    captured_tile: Option<HWND>,
    last_pointer: Option<(SessionId, u16, u16)>,
    /// True between WM_SIZE(SIZE_MINIMIZED) and the next restore; decoder
    /// renderers are paused and tile layout is left untouched meanwhile.
    minimized: bool,
}

pub fn run(initial: Option<ConnectRequest>) -> Result<()> {
    run_launch(initial.map(ConsoleLaunch::single))
}

/// Opens the native control window for a single device or for a saved
/// workbench. Workbench slots may reference the same unique Agent session;
/// those slots receive mirrored frame copies from one connection.
pub fn run_launch(initial: Option<ConsoleLaunch>) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
    register_classes(hinst)?;

    let initial_title = initial
        .as_ref()
        .map(|launch| launch.title.clone())
        .unwrap_or_else(|| "HiveControl 控制台".into());
    let initial_layout = initial
        .as_ref()
        .map(|launch| launch.layout)
        .unwrap_or(Layout::One);
    let keep_disconnected_slots = initial
        .as_ref()
        .is_some_and(|launch| launch.keep_disconnected_slots);

    // WS_POPUP + custom WM_NCCALCSIZE removes the native caption/menu bar
    // completely; WS_THICKFRAME keeps resizing/snap/maximize behavior and the
    // custom chrome supplies title, menus, drag and caption buttons.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            WINDOW_CLASS,
            &HSTRING::from(initial_title.as_str()),
            base_window_style(),
            80,
            60,
            1280,
            800,
            None,
            None,
            hinst,
            None,
        )
    }
    .context("create HiveControl console window")?;

    let ui_settings = load_ui_settings();
    let dark = ui_settings.dark.unwrap_or(true);
    let palette = console_palette(dark);
    let quality_settings = ui_settings.quality;
    let quality_supported = quality_supported();
    let quality_index = default_quality_index(&quality_settings, &quality_supported);

    let hwnd_bits = hwnd.0 as usize;
    let backend = spawn_backend(move || unsafe {
        let _ = PostMessageW(
            HWND(hwnd_bits as *mut _),
            WM_APP_BACKEND,
            WPARAM(0),
            LPARAM(0),
        );
    });

    let mouse_route = backend.mouse_route.clone();
    let display = hive_media::displays::all()
        .into_iter()
        .find(|display| display.main)
        .or_else(|| hive_media::displays::all().into_iter().next())
        .context("no local display is available for Host input mapping")?;
    let primary_rect = CaptureRect::new(
        display.rect.left,
        display.rect.top,
        display.rect.right,
        display.rect.bottom,
    );
    let hook_mouse_route = mouse_route.clone();
    let input = HostInputCapture::start_with_mouse_sink(
        primary_rect,
        CaptureMode::Mirror,
        Arc::new(move |event| {
            let _ = hook_mouse_route.send(&event);
        }),
    )
    .context("install Host keyboard and mouse capture")?;

    let state = Box::new(ConsoleState {
        hwnd,
        backend: backend.commands,
        backend_events: backend.events,
        backend_thread: Some(backend.thread),
        video: backend.video,
        renderers: HashMap::new(),
        mouse_route,
        input,
        primary_rect,
        tiles: BTreeMap::new(),
        by_control_id: HashMap::new(),
        next_control_id: 1,
        next_slot: 0,
        slot_bindings: Vec::new(),
        expected_agents: Vec::new(),
        keep_disconnected_slots,
        title_base: initial_title.clone(),
        layout: initial_layout,
        mode: InputMode::Paused,
        focused: None,
        focused_tile: None,
        zoomed: None,
        zoomed_tile: None,
        notice_hwnd: HWND::default(),
        last_error: None,
        sink_status: HashMap::new(),
        last_stats_refresh: Instant::now(),
        groups: Vec::new(),
        current_group: None,
        alignment_pending: false,
        alignment_notice: None,
        quality_settings,
        quality_index,
        quality_supported,
        relative_mouse: false,
        mouse_buttons: 0,
        captured_tile: None,
        last_pointer: None,
        minimized: false,
        chrome_hwnd: HWND::default(),
        chrome_visible: true,
        chrome_slide: 1.0,
        chrome_anim_at: Instant::now(),
        chrome_hot: ChromeHit::None,
        chrome_left_at: None,
        chrome_modal: false,
        fullscreen: false,
        fullscreen_placement: None,
        auto_fit_enabled: true,
        auto_fit_guard: false,
        last_session_count: 0,
        mode_preference: None,
        sink_default_checked: HashSet::new(),
        overlay_visible: false,
        overlay_corner: OverlayCorner::TopLeft,
        overlay_fields: ui_settings.overlay_fields,
        overlay_opacity_percent: ui_settings.overlay_opacity_percent,
        palette,
        settings_checked_at: Instant::now(),
    });
    unsafe {
        let state_ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        (*state_ptr).apply_dwm_theme();
        if let Err(error) = (*state_ptr).create_chrome_window() {
            let _ = hive_service::logging::append_startup_event(
                "warn",
                "console",
                &format!("create custom console title bar: {error:#}"),
            );
        }
        (*state_ptr).create_notice_window();
        if let Some(launch) = initial {
            (*state_ptr).initialize_launch(launch);
        }
        let _ = PostMessageW(hwnd, WM_APP_BACKEND, WPARAM(0), LPARAM(0));
        SetTimer(hwnd, TIMER_INPUT, 5, None);
        // The initial ShowWindow emits WM_SIZE; keep it from being treated as
        // a manual user resize that disables the pending auto-fit.
        (*state_ptr).auto_fit_guard = true;
        let _ = ShowWindow(hwnd, SW_SHOW);
        (*state_ptr).auto_fit_guard = false;
        // Showing a window from the console thread does not reliably make it
        // the active foreground window when the launcher window is still up;
        // keyboard forwarding in focused modes requires the console to own
        // the foreground, so request activation explicitly.
        let _ = SetForegroundWindow(hwnd);
    }

    let mut message = MSG::default();
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

fn register_classes(hinst: HINSTANCE) -> Result<()> {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    let registered = *REGISTERED.get_or_init(|| unsafe {
        let arrow = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
        let console = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(console_wndproc),
            hInstance: hinst,
            hCursor: arrow,
            hbrBackground: brush,
            lpszClassName: WINDOW_CLASS,
            ..Default::default()
        };
        let tile = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tile_wndproc),
            hInstance: hinst,
            hCursor: arrow,
            hbrBackground: brush,
            lpszClassName: TILE_CLASS,
            ..Default::default()
        };
        let status = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tile_status_wndproc),
            hInstance: hinst,
            hCursor: arrow,
            hbrBackground: brush,
            lpszClassName: STATUS_CLASS,
            ..Default::default()
        };
        let status_bg = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tile_status_bg_wndproc),
            hInstance: hinst,
            hCursor: arrow,
            hbrBackground: HBRUSH::default(),
            lpszClassName: STATUS_BG_CLASS,
            ..Default::default()
        };
        let notice = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(disconnect_notice_wndproc),
            hInstance: hinst,
            hCursor: arrow,
            hbrBackground: brush,
            lpszClassName: NOTICE_CLASS,
            ..Default::default()
        };
        let chrome = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(console_chrome_wndproc),
            hInstance: hinst,
            hCursor: arrow,
            hbrBackground: HBRUSH::default(),
            lpszClassName: CHROME_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&console) != 0
            && RegisterClassExW(&tile) != 0
            && RegisterClassExW(&status) != 0
            && RegisterClassExW(&status_bg) != 0
            && RegisterClassExW(&notice) != 0
            && RegisterClassExW(&chrome) != 0
    });
    if registered {
        Ok(())
    } else {
        anyhow::bail!("RegisterClassExW failed")
    }
}

impl ConsoleState {
    fn initialize_launch(&mut self, launch: ConsoleLaunch) {
        let _ = hive_service::logging::append_startup_event(
            "info",
            "console",
            &format!(
                "launch title={:?} layout={:?} sessions={} slots={}",
                launch.title,
                launch.layout,
                launch.sessions.len(),
                launch.slots.len()
            ),
        );
        self.layout = launch.layout;
        self.keep_disconnected_slots = launch.keep_disconnected_slots;
        self.title_base = launch.title.clone();
        self.slot_bindings = launch.slots.iter().map(|slot| slot.session_index).collect();
        self.expected_agents = launch
            .sessions
            .iter()
            .map(|request| request.agent_id)
            .collect();
        self.next_slot = launch.slots.len();
        for (slot, desc) in launch.slots.iter().enumerate() {
            self.create_slot_tile(slot, desc.label.clone(), desc.note.clone());
        }
        let _ = self.backend.send(ConsoleCommand::SetLayout(launch.layout));
        // Apply the selected shared quality preset before connecting so every
        // layout starts with the same user-editable tier instead of a
        // layout-specific automatic profile.
        let profile = quality_profile(self.quality_index);
        let _ = self
            .backend
            .send(ConsoleCommand::SetVideoProfile(Some(profile)));
        for request in launch.sessions {
            let _ = self.backend.send(ConsoleCommand::Connect(request));
        }
        self.layout_tiles();
        self.update_title();
    }

    fn create_chrome_window(&mut self) -> Result<()> {
        let hinst: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CHROME_CLASS,
                w!(""),
                WS_CHILD | WS_CLIPSIBLINGS,
                0,
                0,
                200,
                TITLE_BAR_HEIGHT,
                self.hwnd,
                HMENU(std::ptr::null_mut()),
                hinst,
                None,
            )
        }
        .context("create console chrome overlay")?;
        self.chrome_hwnd = hwnd;
        self.position_chrome();
        Ok(())
    }

    /// Places the custom title bar across the current client width. When
    /// fully shown it covers the top 34px; while sliding it is offset above
    /// the top edge and clipped by the parent client area.
    fn position_chrome(&mut self) {
        if self.chrome_hwnd.0.is_null() {
            return;
        }
        let (width, height) = client_size(self.hwnd);
        let bar_height = TITLE_BAR_HEIGHT.min(height as i32).max(1);
        let slide = self.chrome_slide.clamp(0.0, 1.0);
        let window_visible = !self.minimized && !unsafe { IsIconic(self.hwnd).as_bool() };
        unsafe {
            if self.chrome_visible && window_visible && slide > 0.0 {
                let y = -(((1.0 - slide) * bar_height as f32).round() as i32);
                let _ = SetWindowPos(
                    self.chrome_hwnd,
                    HWND_TOP,
                    0,
                    y,
                    width as i32,
                    bar_height,
                    SWP_NOACTIVATE,
                );
                let _ = ShowWindow(self.chrome_hwnd, SW_SHOWNOACTIVATE);
                let _ = InvalidateRect(self.chrome_hwnd, None, false);
            } else {
                let _ = ShowWindow(self.chrome_hwnd, SW_HIDE);
            }
        }
    }

    fn show_chrome_now(&mut self) {
        self.chrome_visible = true;
        self.chrome_slide = 1.0;
        self.chrome_hot = ChromeHit::None;
        self.chrome_left_at = None;
        self.chrome_anim_at = Instant::now();
        self.position_chrome();
    }

    fn hide_chrome_now(&mut self) {
        self.chrome_modal = false;
        self.chrome_hot = ChromeHit::None;
        self.chrome_left_at = None;
        self.chrome_visible = false;
        self.chrome_slide = 0.0;
        if !self.chrome_hwnd.0.is_null() {
            unsafe {
                let _ = ShowWindow(self.chrome_hwnd, SW_HIDE);
            }
        }
    }

    fn step_chrome_slide(&mut self, dt: f32) {
        let target = if self.chrome_visible { 1.0 } else { 0.0 };
        if (self.chrome_slide - target).abs() <= 0.0001 {
            if self.chrome_slide != target {
                self.chrome_slide = target;
                self.position_chrome();
            }
            return;
        }
        let step = (dt.max(0.0) / CHROME_SLIDE_DURATION).clamp(0.0, 1.0);
        if self.chrome_slide < target {
            self.chrome_slide = (self.chrome_slide + step).min(target);
        } else {
            self.chrome_slide = (self.chrome_slide - step).max(target);
        }
        if (self.chrome_slide - target).abs() <= 0.0001 {
            self.chrome_slide = target;
        }
        self.position_chrome();
    }

    fn apply_window_style(&self, fullscreen: bool) {
        let desired = if fullscreen {
            fullscreen_window_style().0
        } else {
            base_window_style().0
        };
        // Always keep WS_VISIBLE when switching frame styles. Dropping it here
        // previously made the fullscreen window invisible, black, and
        // click-through.
        let style = desired | WS_VISIBLE.0;
        unsafe {
            let _ = SetWindowLongPtrW(self.hwnd, GWL_STYLE, style as isize);
        }
    }

    fn apply_dwm_theme(&self) {
        let dark_mode = self.palette.title_bar == console_palette(true).title_bar;
        let corner = if self.fullscreen {
            DWMWCP_DONOTROUND
        } else {
            DWMWCP_ROUND
        };
        let border = self.palette.window_border;
        let immersive = BOOL::from(dark_mode);
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const _ as *const core::ffi::c_void,
                std::mem::size_of_val(&corner) as u32,
            );
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_BORDER_COLOR,
                &border as *const _ as *const core::ffi::c_void,
                std::mem::size_of_val(&border) as u32,
            );
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &immersive as *const _ as *const core::ffi::c_void,
                std::mem::size_of_val(&immersive) as u32,
            );
        }
    }

    fn connected_session_count(&self) -> usize {
        self.tiles
            .values()
            .filter_map(|tile| tile.session)
            .collect::<BTreeSet<_>>()
            .len()
    }

    fn mode_group_visible(&self) -> bool {
        // Multi-window workbenches need the broadcast selector even when one
        // Agent is mirrored into several slots or some slots are offline.
        self.connected_session_count() >= 2 || self.tiles.len() > 1 || self.layout.capacity() > 1
    }

    fn focused_session_sink(&self) -> Option<(SessionId, &SinkStatus)> {
        let session = self
            .focused
            .or_else(|| {
                self.focused_tile_key()
                    .and_then(|slot| self.tiles.get(&slot))
                    .and_then(|tile| tile.session)
            })
            .or_else(|| self.tiles.values().find_map(|tile| tile.session))?;
        self.sink_status
            .get(&session)
            .map(|status| (session, status))
    }

    fn replay_group_visible(&self) -> bool {
        self.focused_session_sink()
            .is_some_and(|(_, status)| status.hardware_present)
    }

    fn replay_hardware_selected(&self) -> bool {
        self.focused_session_sink().is_some_and(|(_, status)| {
            status.active == Some(hive_protocol::sink::SinkKind::Km04)
                || (status.active.is_none() && status.desired != SinkSelection::Software)
        })
    }

    fn invalidate_chrome(&self) {
        if !self.chrome_hwnd.0.is_null() {
            unsafe {
                let _ = InvalidateRect(self.chrome_hwnd, None, false);
            }
        }
    }

    fn chrome_control_flags(&self) -> ChromeControlFlags {
        ChromeControlFlags {
            quality_visible: self.quality_settings.visible,
            quality_enabled: self.quality_supported,
            mode_group: self.mode_group_visible(),
            replay_group: self.replay_group_visible(),
        }
    }

    fn chrome_hit_at(&self, width: i32, x: i32, y: i32) -> ChromeHit {
        chrome_hit_test(width, self.chrome_control_flags(), x, y)
    }

    /// Normal mode keeps the title bar visible (like the main window).
    /// Fullscreen hides it; moving the pointer to the top edge slides it in,
    /// moving away slides it out again.
    fn update_chrome_reveal(&mut self) {
        if self.chrome_hwnd.0.is_null() {
            return;
        }
        let now = Instant::now();
        let dt = now
            .duration_since(self.chrome_anim_at)
            .as_secs_f32()
            .clamp(0.0, 0.05);
        self.chrome_anim_at = now;
        let window_visible =
            unsafe { IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() };
        if !window_visible || self.minimized {
            if self.chrome_visible || self.chrome_slide > 0.0 {
                self.hide_chrome_now();
            }
            return;
        }
        if self.chrome_modal {
            return;
        }
        if !self.fullscreen {
            if !self.chrome_visible || self.chrome_slide < 1.0 {
                self.show_chrome_now();
            }
            self.chrome_left_at = None;
            return;
        }
        let foreground = unsafe { GetForegroundWindow() };
        let active = foreground == self.hwnd || unsafe { IsChild(self.hwnd, foreground).as_bool() };
        if !active {
            if self.chrome_visible {
                self.chrome_visible = false;
                self.chrome_hot = ChromeHit::None;
                self.chrome_left_at = None;
            }
            self.step_chrome_slide(dt);
            return;
        }
        let mut cursor = POINT::default();
        if unsafe { GetCursorPos(&mut cursor) }.is_err() {
            return;
        }
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut cursor);
        }
        let (width, height) = client_size(self.hwnd);
        let width = width as i32;
        let height = height as i32;
        let inside = cursor.x >= 0 && cursor.x < width && cursor.y >= 0 && cursor.y < height;
        let bar_height = TITLE_BAR_HEIGHT.min(height);
        let in_reveal = inside && cursor.y < CHROME_REVEAL_ZONE;
        let in_bar = inside && cursor.y < bar_height;
        if in_reveal && !self.chrome_visible {
            self.chrome_visible = true;
            self.chrome_hot = ChromeHit::None;
            self.chrome_left_at = None;
        } else if self.chrome_visible && (in_reveal || in_bar) {
            self.chrome_left_at = None;
            if self.chrome_slide >= 0.999 {
                let hit = self.chrome_hit_at(width, cursor.x, cursor.y);
                if hit != self.chrome_hot {
                    self.chrome_hot = hit;
                    self.invalidate_chrome();
                }
            }
        } else if self.chrome_visible {
            match self.chrome_left_at {
                Some(left) if now.duration_since(left) >= CHROME_HIDE_DELAY => {
                    self.chrome_visible = false;
                    self.chrome_hot = ChromeHit::None;
                    self.chrome_left_at = None;
                }
                Some(_) => {}
                None => self.chrome_left_at = Some(now),
            }
        }
        self.step_chrome_slide(dt);
    }

    fn tile_content_top(&self) -> i32 {
        tile_content_top_for(self.fullscreen)
    }

    fn set_overlay_corner(&mut self, corner: OverlayCorner) {
        self.overlay_corner = corner;
        self.overlay_visible = true;
        self.layout_tiles();
        self.invalidate_chrome();
    }

    fn hide_overlay(&mut self) {
        self.overlay_visible = false;
        self.layout_tiles();
        self.invalidate_chrome();
    }

    fn overlay_active(&self) -> bool {
        self.overlay_visible && self.overlay_fields.count() > 0
    }

    /// Positions a tile's floating metrics card inside the chosen corner of
    /// that tile's video area. Tiles share the console window, so in
    /// single-control/fullscreen the tile corner is also the screen corner.
    fn place_tile_status(&self, tile: &Tile, left: i32, top: i32, width: i32, height: i32) {
        if !self.overlay_active() {
            unsafe {
                let _ = ShowWindow(tile.status_hwnd, SW_HIDE);
                let _ = ShowWindow(tile.status_bg_hwnd, SW_HIDE);
            }
            return;
        }
        let text = window_text(tile.status_hwnd);
        let rows = overlay_line_count(&text);
        let (panel_w, panel_h) = overlay_panel_size(rows);
        let panel_w = panel_w.min(width.max(1));
        let panel_h = panel_h.min(height.max(1));
        let margin_x = OVERLAY_MARGIN.min(((width - panel_w) / 2).max(0));
        let margin_y = OVERLAY_MARGIN.min(((height - panel_h) / 2).max(0));
        let x = match self.overlay_corner {
            OverlayCorner::TopLeft | OverlayCorner::BottomLeft => left + margin_x,
            OverlayCorner::TopRight | OverlayCorner::BottomRight => {
                left + width - panel_w - margin_x
            }
        };
        let y = match self.overlay_corner {
            OverlayCorner::TopLeft | OverlayCorner::TopRight => top + margin_y,
            OverlayCorner::BottomLeft | OverlayCorner::BottomRight => {
                top + height - panel_h - margin_y
            }
        };
        let max_x = left + (width - panel_w).max(0);
        let max_y = top + (height - panel_h).max(0);
        let x = x.clamp(left, max_x);
        let y = y.clamp(top, max_y);
        move_child(tile.status_bg_hwnd, x, y, panel_w, panel_h);
        move_child(tile.status_hwnd, x, y, panel_w, panel_h);
        unsafe {
            let _ = ShowWindow(tile.status_bg_hwnd, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(tile.status_hwnd, SW_SHOWNOACTIVATE);
        }
        raise_child(tile.status_bg_hwnd);
        raise_child(tile.status_hwnd);
    }

    fn set_fullscreen(&mut self, fullscreen: bool) {
        if self.fullscreen == fullscreen {
            return;
        }
        unsafe {
            self.auto_fit_guard = true;
            if fullscreen {
                let mut placement = WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                if GetWindowPlacement(self.hwnd, &mut placement).is_ok() {
                    self.fullscreen_placement = Some(placement);
                }
                let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                    self.auto_fit_guard = false;
                    return;
                }
                self.fullscreen = true;
                self.apply_window_style(true);
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    info.rcMonitor.left,
                    info.rcMonitor.top,
                    info.rcMonitor.right - info.rcMonitor.left,
                    info.rcMonitor.bottom - info.rcMonitor.top,
                    SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                );
                self.hide_chrome_now();
                self.apply_dwm_theme();
                self.layout_tiles();
                let _ = SetForegroundWindow(self.hwnd);
            } else {
                self.fullscreen = false;
                self.apply_window_style(false);
                if let Some(placement) = self.fullscreen_placement.take() {
                    let _ = SetWindowPlacement(self.hwnd, &placement);
                }
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                self.apply_dwm_theme();
                self.show_chrome_now();
                self.layout_tiles();
                let _ = SetForegroundWindow(self.hwnd);
            }
            self.auto_fit_guard = false;
            self.invalidate_chrome();
            self.update_title();
        }
    }

    /// Default window geometry follows the remote display aspect ratio (and
    /// the current multi-tile layout), reserving the title bar height when
    /// the title is visible. A manual resize disables further automatic
    /// fitting for this window.
    fn maybe_auto_fit_window(&mut self) {
        if !self.auto_fit_enabled || self.fullscreen || self.minimized {
            return;
        }
        let (widths, aspect) = match self.target_window_layout() {
            Some(target) => target,
            None => return,
        };
        let monitor = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info).as_bool() } {
            return;
        }
        let work_w = (info.rcWork.right - info.rcWork.left).max(1) as f64;
        let work_h = (info.rcWork.bottom - info.rcWork.top).max(1) as f64;
        let title = f64::from(TITLE_BAR_HEIGHT);
        let (mut content_w, mut content_h) =
            fit_content_size(work_w, work_h, widths.0, widths.1, aspect, title);
        let min_content_w = f64::from(WINDOW_MIN_WIDTH).max(1.0);
        let min_content_h = (f64::from(WINDOW_MIN_HEIGHT) - title).max(1.0);
        if content_w < min_content_w || content_h < min_content_h {
            content_w = content_w.max(min_content_w);
            content_h = (content_w / aspect).max(min_content_h);
            content_w = content_h * aspect;
        }
        let outer_w = content_w.round().max(f64::from(WINDOW_MIN_WIDTH)) as i32;
        let outer_h = (content_h.round() as i32 + TITLE_BAR_HEIGHT).max(WINDOW_MIN_HEIGHT);
        // Only resize when the fitted size actually changed. Policy/focus
        // updates re-run the fit, and must not snap a window the user moved
        // back to the monitor center.
        let mut current = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut current).is_ok() }
            && current.right - current.left == outer_w
            && current.bottom - current.top == outer_h
        {
            return;
        }
        let x = info.rcWork.left + ((info.rcWork.right - info.rcWork.left) - outer_w) / 2;
        let y = info.rcWork.top + ((info.rcWork.bottom - info.rcWork.top) - outer_h) / 2;
        unsafe {
            self.auto_fit_guard = true;
            let _ = SetWindowPos(
                self.hwnd,
                HWND::default(),
                x,
                y,
                outer_w,
                outer_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            self.auto_fit_guard = false;
        }
    }

    /// Returns `(native_cap_width, native_cap_height)` and the target window
    /// content aspect ratio for the currently visible slots.
    fn target_window_layout(&self) -> Option<((f64, f64), f64)> {
        let rects = layout_slot_rects(self.layout, 10_000, 10_000);
        let zoomed = self.zoomed.and_then(|session| {
            self.tiles
                .values()
                .find(|tile| tile.session == Some(session))
                .and_then(|tile| tile.info.as_ref())
        });
        if let Some(info) = zoomed {
            return target_layout_from_slots(&[((info.width, info.height), 1.0, 1.0)]);
        }
        let mut slots = Vec::new();
        for (slot, tile) in &self.tiles {
            let Some(info) = &tile.info else {
                continue;
            };
            let Some(rect) = rects.get(*slot) else {
                continue;
            };
            let frac_w = f64::from(rect.right - rect.left) / 10_000.0;
            let frac_h = f64::from(rect.bottom - rect.top) / 10_000.0;
            slots.push(((info.width, info.height), frac_w, frac_h));
        }
        target_layout_from_slots(&slots)
    }

    fn sync_default_input_mode(&mut self) {
        let count = self.connected_session_count();
        if count == self.last_session_count {
            return;
        }
        self.last_session_count = count;
        if count == 0 {
            return;
        }
        let target = if count <= 1 {
            // Single-control always defaults to FocusSingle; the option is
            // intentionally omitted from the title bar.
            self.mode_preference = None;
            InputMode::FocusSingle
        } else if self.mode_preference == Some(InputMode::GlobalBroadcast)
            || self.mode == InputMode::GlobalBroadcast
        {
            self.mode_preference = Some(InputMode::GlobalBroadcast);
            InputMode::GlobalBroadcast
        } else {
            // Safer multi-control default: focused window input is broadcast
            // to all connected sessions, without hijacking the whole desktop.
            self.mode_preference = Some(InputMode::FocusBroadcast);
            InputMode::FocusBroadcast
        };
        if self.mode != target {
            self.mode = target;
            let _ = self.backend.send(ConsoleCommand::SetMode {
                mode: target,
                selector: TargetSelector::AllConnected,
            });
            self.update_input_rect();
            self.sync_input_capture();
            self.invalidate_chrome();
        }
    }

    fn apply_default_sink(&mut self, session: SessionId, status: &SinkStatus) {
        if !self.sink_default_checked.insert(session) {
            return;
        }
        // Hardware is the required default when the Agent reports KM04.
        // Only override the Agent's current route once per session so a later
        // explicit user choice back to software is never undone.
        if status.hardware_present && status.desired != SinkSelection::Km04 {
            let _ = self.backend.send(ConsoleCommand::SetSink {
                session,
                selection: SinkSelection::Km04,
            });
        }
    }

    fn sync_ui_settings(&mut self) {
        if self.settings_checked_at.elapsed() < SETTINGS_POLL_INTERVAL {
            return;
        }
        self.settings_checked_at = Instant::now();
        let settings = load_ui_settings();
        let palette = console_palette(settings.dark.unwrap_or(true));
        let fields = settings.overlay_fields;
        let opacity = settings.overlay_opacity_percent;
        let quality = settings.quality;
        let palette_changed = palette != self.palette;
        let fields_changed = fields != self.overlay_fields;
        let opacity_changed = opacity != self.overlay_opacity_percent;
        let quality_changed = quality != self.quality_settings;
        if !(palette_changed || fields_changed || opacity_changed || quality_changed) {
            return;
        }
        let old_profile = quality_profile(self.quality_index);
        self.palette = palette;
        self.overlay_fields = fields;
        self.overlay_opacity_percent = opacity;
        if palette_changed {
            self.apply_theme_change();
        }
        if opacity_changed {
            self.apply_overlay_opacity();
        }
        if fields_changed {
            self.refresh_all_tile_stats();
            self.layout_tiles();
        }
        if quality_changed {
            self.quality_settings = quality;
            if self.quality_index >= QUALITY_PRESET_COUNT
                || !self.quality_settings.visible[self.quality_index]
                || !self.quality_supported[self.quality_index]
            {
                self.quality_index =
                    default_quality_index(&self.quality_settings, &self.quality_supported);
            }
            let new_profile = quality_profile(self.quality_index);
            if new_profile != old_profile {
                let _ = self
                    .backend
                    .send(ConsoleCommand::SetVideoProfile(Some(new_profile)));
            }
            self.invalidate_chrome();
            self.update_title();
        }
    }

    fn apply_theme_change(&mut self) {
        self.apply_dwm_theme();
        for tile in self.tiles.values() {
            unsafe {
                let _ = InvalidateRect(tile.hwnd, None, true);
                let _ = InvalidateRect(tile.status_bg_hwnd, None, true);
                let _ = InvalidateRect(tile.status_hwnd, None, true);
            }
        }
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, true);
        }
        self.invalidate_chrome();
    }

    fn apply_overlay_opacity(&self) {
        let alpha = overlay_alpha(self.overlay_opacity_percent);
        for tile in self.tiles.values() {
            unsafe {
                let _ =
                    SetLayeredWindowAttributes(tile.status_bg_hwnd, COLORREF(0), alpha, LWA_ALPHA);
            }
        }
    }

    fn create_notice_window(&mut self) {
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                // Keep the toast owned by the console, click-through and
                // non-activating. It must never take focus from, or block
                // clicks meant for, the console or another application.
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                NOTICE_CLASS,
                &HSTRING::from(""),
                WS_POPUP | WS_BORDER,
                0,
                0,
                560,
                48,
                self.hwnd,
                None,
                hinst,
                None,
            )
        };
        if let Ok(hwnd) = hwnd {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            self.notice_hwnd = hwnd;
        }
    }

    fn show_disconnect_notice(&self, text: &str) {
        if self.notice_hwnd.0.is_null() {
            return;
        }
        unsafe {
            // Do not interrupt work in another application. If the console is
            // minimized/hidden, the persistent “已断开” tile status is enough.
            if !IsWindowVisible(self.hwnd).as_bool() || IsIconic(self.hwnd).as_bool() {
                return;
            }
            let _ = SetWindowTextW(self.notice_hwnd, &HSTRING::from(text));
            let mut rect = RECT::default();
            let _ = GetWindowRect(self.hwnd, &mut rect);
            let width = ((rect.right - rect.left) - 40).clamp(360, 720);
            let x = rect.left + ((rect.right - rect.left) - width) / 2;
            let y = rect.top + 36;
            // MoveWindow leaves the z-order untouched. Because the toast is
            // owned by the console it stays above its owner, but never jumps
            // above whichever application currently has focus.
            let _ = MoveWindow(self.notice_hwnd, x, y, width, 48, false);
            let _ = ShowWindow(self.notice_hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(self.notice_hwnd, 1, 8000, None);
            let _ = InvalidateRect(self.notice_hwnd, None, true);
        }
    }

    fn create_slot_tile(&mut self, slot: usize, label: String, note: Option<String>) -> bool {
        if self.tiles.contains_key(&slot) {
            return true;
        }
        let control_id = self.next_control_id;
        self.next_control_id += 1;
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                TILE_CLASS,
                &HSTRING::from(label.as_str()),
                WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
                0,
                0,
                10,
                10,
                self.hwnd,
                HMENU(control_id as *mut _),
                hinst,
                None,
            )
        };
        let Ok(hwnd) = hwnd else {
            self.last_error = Some(format!("create video tile for {label}: {hwnd:?}"));
            self.update_title();
            return false;
        };
        let status_text = tile_placeholder_text(
            &label,
            note.as_deref()
                .filter(|note| !note.is_empty())
                .unwrap_or("等待连接"),
            self.overlay_fields,
        );
        let status_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED,
                STATUS_CLASS,
                &HSTRING::from(status_text.as_str()),
                // Hidden by default; shown only when a title-bar corner is
                // selected in the 隐藏 / 左上 / 右上 / 左下 / 右下 ButtonGroup.
                WS_CHILD,
                0,
                0,
                10,
                22,
                self.hwnd,
                HMENU(control_id as *mut _),
                hinst,
                None,
            )
        };
        let Ok(status_hwnd) = status_hwnd else {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            self.last_error = Some(format!(
                "create tile status overlay for {label}: {status_hwnd:?}"
            ));
            self.update_title();
            return false;
        };
        if let Err(error) = unsafe {
            SetLayeredWindowAttributes(status_hwnd, STATUS_BACKGROUND_KEY, 0, LWA_COLORKEY)
        } {
            unsafe {
                let _ = DestroyWindow(status_hwnd);
                let _ = DestroyWindow(hwnd);
            }
            self.last_error = Some(format!(
                "make tile status overlay transparent for {label}: {error}"
            ));
            self.update_title();
            return false;
        }
        let status_bg_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED,
                STATUS_BG_CLASS,
                w!(""),
                WS_CHILD,
                0,
                0,
                10,
                22,
                self.hwnd,
                HMENU::default(),
                hinst,
                None,
            )
        };
        let Ok(status_bg_hwnd) = status_bg_hwnd else {
            unsafe {
                let _ = DestroyWindow(status_hwnd);
                let _ = DestroyWindow(hwnd);
            }
            self.last_error = Some(format!(
                "create tile status background for {label}: {status_bg_hwnd:?}"
            ));
            self.update_title();
            return false;
        };
        if let Err(error) = unsafe {
            SetLayeredWindowAttributes(
                status_bg_hwnd,
                COLORREF(0),
                overlay_alpha(self.overlay_opacity_percent),
                LWA_ALPHA,
            )
        } {
            unsafe {
                let _ = DestroyWindow(status_bg_hwnd);
                let _ = DestroyWindow(status_hwnd);
                let _ = DestroyWindow(hwnd);
            }
            self.last_error = Some(format!(
                "make tile status background translucent for {label}: {error}"
            ));
            self.update_title();
            return false;
        }
        unsafe {
            let font = GetStockObject(DEFAULT_GUI_FONT);
            SendMessageW(status_hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
        }
        self.by_control_id.insert(control_id, slot);
        self.tiles.insert(
            slot,
            Tile {
                label,
                session: None,
                info: None,
                placeholder: note,
                stream_generation: 0,
                hwnd,
                status_hwnd,
                status_bg_hwnd,
                metrics: Arc::new(Mutex::new(VideoMetrics::default())),
            },
        );
        true
    }

    fn remove_tile(&mut self, slot: usize) {
        self.by_control_id.retain(|_, value| *value != slot);
        let session = self.tiles.get(&slot).and_then(|tile| tile.session);
        if let Some(tile) = self.tiles.remove(&slot) {
            unsafe {
                let _ = DestroyWindow(tile.status_bg_hwnd);
                let _ = DestroyWindow(tile.status_hwnd);
                let _ = DestroyWindow(tile.hwnd);
            }
        }
        if let Some(session) = session {
            if self.session_slots(session).is_empty() {
                self.renderers.remove(&session);
                self.video.close(session);
            }
        }
    }

    fn session_slots(&self, session: SessionId) -> Vec<usize> {
        self.tiles
            .iter()
            .filter_map(|(slot, tile)| (tile.session == Some(session)).then_some(*slot))
            .collect()
    }

    fn first_slot_for_session(&self, session: SessionId) -> Option<usize> {
        self.tiles
            .iter()
            .find_map(|(slot, tile)| (tile.session == Some(session)).then_some(*slot))
    }

    fn len_for_layout(count: usize) -> Layout {
        match count {
            0 | 1 => Layout::One,
            2 => Layout::Two,
            3 => Layout::ThreeLeft,
            4 => Layout::Four,
            5 | 6 => Layout::SixWide,
            7 | 8 => Layout::Eight,
            _ => Layout::Nine,
        }
    }

    fn drain_backend(&mut self) {
        while let Ok(event) = self.backend_events.try_recv() {
            match event {
                ConsoleEvent::SessionConnected(info) => {
                    let _ = hive_service::logging::append_startup_event(
                        "info",
                        "console",
                        &format!(
                            "connected label={:?} session={:?} agent={:?} {}x{}@{}",
                            info.label, info.session, info.agent, info.width, info.height, info.fps
                        ),
                    );
                    self.last_error = None;
                    self.bind_session(info);
                }
                ConsoleEvent::SessionUpdated(info) => self.update_session(info),
                ConsoleEvent::SessionDisconnected(session) => {
                    self.handle_session_disconnected(session, None);
                }
                ConsoleEvent::SessionLost { session, reason } => {
                    self.handle_session_disconnected(session, Some(reason));
                }
                ConsoleEvent::Policy {
                    layout,
                    mode,
                    focused,
                    zoomed,
                    sessions,
                } => {
                    self.layout = layout;
                    if self.mode != mode {
                        self.mode = mode;
                    }
                    self.focused = focused;
                    if let Some(focused) = focused {
                        let keep = self
                            .focused_tile
                            .and_then(|slot| self.tiles.get(&slot))
                            .and_then(|tile| tile.session)
                            == Some(focused);
                        if !keep {
                            self.focused_tile = self.first_slot_for_session(focused);
                        }
                    } else {
                        self.focused_tile = None;
                    }
                    self.zoomed = zoomed;
                    if let Some(zoomed) = zoomed {
                        let keep = self
                            .zoomed_tile
                            .and_then(|slot| self.tiles.get(&slot))
                            .and_then(|tile| tile.session)
                            == Some(zoomed);
                        if !keep {
                            self.zoomed_tile = self.first_slot_for_session(zoomed);
                        }
                    } else {
                        self.zoomed_tile = None;
                    }
                    for info in sessions {
                        self.update_session(info);
                    }
                    self.sync_default_input_mode();
                    self.layout_tiles();
                    self.maybe_auto_fit_window();
                    self.invalidate_chrome();
                    self.update_title();
                }
                ConsoleEvent::Alignment {
                    width,
                    height,
                    refresh_hz,
                    changed,
                    rollback_ms,
                } => {
                    self.alignment_pending = true;
                    self.last_error = None;
                    self.alignment_notice = Some(format!(
                        "已调整 {} 台到 {}×{}@{}，{} ms 内确认",
                        changed, width, height, refresh_hz, rollback_ms
                    ));
                    self.update_title();
                }
                ConsoleEvent::Occupied(request) => {
                    let reason = "目标已被其他主机占用";
                    let _ = hive_service::logging::append_startup_event(
                        "warn",
                        "console",
                        &format!("connect failed label={:?}: {reason}", request.label),
                    );
                    self.mark_connect_failure(&request, reason);
                    self.last_error = Some(reason.to_owned());
                    self.update_title();
                }
                ConsoleEvent::ConnectFailed { request, reason } => {
                    let _ = hive_service::logging::append_startup_event(
                        "warn",
                        "console",
                        &format!(
                            "connect failed label={:?} address={:?}: {reason}",
                            request.label, request.address
                        ),
                    );
                    self.mark_connect_failure(&request, &reason);
                    self.last_error = Some(format!("连接 {} 失败：{reason}", request.label));
                    self.update_title();
                }
                ConsoleEvent::AlignmentResolved { kept } => {
                    self.alignment_pending = false;
                    self.alignment_notice = Some(if kept {
                        "分辨率调整已保留".into()
                    } else {
                        "分辨率调整已回滚".into()
                    });
                    self.update_title();
                }
                ConsoleEvent::Groups(groups) => {
                    self.groups = groups;
                    if self
                        .current_group
                        .is_none_or(|current| !self.groups.iter().any(|group| group.id == current))
                    {
                        self.current_group = self.groups.first().map(|group| group.id);
                    }
                    self.update_title();
                }
                ConsoleEvent::SinkStatus { session, status } => {
                    self.last_error = None;
                    self.apply_default_sink(session, &status);
                    self.sink_status.insert(session, status);
                    for slot in self.session_slots(session) {
                        self.refresh_tile_status(slot);
                    }
                    self.invalidate_chrome();
                    self.update_title();
                }
                ConsoleEvent::VideoProfileChanged(_profile) => {
                    // Selection state is owned here; the backend event is an
                    // acknowledgement. Keep the title bar and HUD in sync in
                    // case the negotiated metrics changed asynchronously.
                    self.invalidate_chrome();
                    self.update_title();
                }
                ConsoleEvent::Error(error) => {
                    let _ = hive_service::logging::append_startup_event(
                        "warn",
                        "console",
                        &format!("command error: {error}"),
                    );
                    self.last_error = Some(error);
                    self.update_title();
                }
            }
        }
    }

    fn mark_connect_failure(&mut self, request: &ConnectRequest, reason: &str) {
        let mut targets = Vec::new();
        if let Some(agent) = request.agent_id {
            if let Some(index) = self
                .expected_agents
                .iter()
                .position(|expected| *expected == Some(agent))
            {
                for (slot, binding) in self.slot_bindings.iter().enumerate() {
                    if *binding == Some(index)
                        && self
                            .tiles
                            .get(&slot)
                            .is_some_and(|tile| tile.session.is_none())
                    {
                        targets.push(slot);
                    }
                }
            }
        }
        if targets.is_empty() {
            if let Some(slot) = self
                .slot_bindings
                .iter()
                .enumerate()
                .find_map(|(slot, binding)| {
                    (binding.is_some()
                        && self
                            .tiles
                            .get(&slot)
                            .is_some_and(|tile| tile.session.is_none()))
                    .then_some(slot)
                })
            {
                targets.push(slot);
            }
        }
        for slot in targets {
            if let Some(tile) = self.tiles.get_mut(&slot) {
                tile.placeholder = Some(format!("连接失败：{reason}"));
                unsafe {
                    let _ = InvalidateRect(tile.hwnd, None, true);
                }
            }
            self.refresh_tile_status(slot);
        }
    }

    fn bind_session(&mut self, info: SessionInfo) {
        if !self.session_slots(info.session).is_empty() {
            self.update_session(info);
            return;
        }
        let mut targets = Vec::new();
        for (index, expected) in self.expected_agents.iter().enumerate() {
            if *expected == Some(info.agent) {
                for (slot, binding) in self.slot_bindings.iter().enumerate() {
                    if *binding == Some(index)
                        && self
                            .tiles
                            .get(&slot)
                            .is_some_and(|tile| tile.session.is_none())
                    {
                        targets.push(slot);
                    }
                }
            }
        }
        if targets.is_empty() {
            if let Some(slot) = self
                .slot_bindings
                .iter()
                .enumerate()
                .find_map(|(slot, binding)| {
                    (binding.is_some()
                        && self
                            .tiles
                            .get(&slot)
                            .is_some_and(|tile| tile.session.is_none()))
                    .then_some(slot)
                })
            {
                targets.push(slot);
            }
        }
        if targets.is_empty() {
            let slot = self.next_slot;
            self.next_slot += 1;
            self.slot_bindings.push(None);
            if !self.create_slot_tile(slot, info.label.clone(), None) {
                return;
            }
            targets.push(slot);
            if self.tiles.len() > self.layout.capacity() {
                let layout = Self::len_for_layout(self.tiles.len());
                self.layout = layout;
                let _ = self.backend.send(ConsoleCommand::SetLayout(layout));
            }
        }
        let shared_metrics = Arc::new(Mutex::new(VideoMetrics::default()));
        for slot in &targets {
            if let Some(tile) = self.tiles.get_mut(slot) {
                tile.label = info.label.clone();
                tile.session = Some(info.session);
                tile.info = Some(info.clone());
                tile.placeholder = None;
                clear_tile_placeholder(tile.hwnd);
                tile.stream_generation = info.stream_generation;
                tile.metrics = Arc::clone(&shared_metrics);
            }
        }
        self.start_session_renderer(info.session);
        for slot in &targets {
            self.refresh_tile_status(*slot);
        }
        if self.focused.is_none() {
            if let Some(slot) = targets.first().copied() {
                self.focus_tile(slot);
            }
        }
        self.sync_default_input_mode();
        self.layout_tiles();
        self.maybe_auto_fit_window();
        self.invalidate_chrome();
        self.update_title();
    }

    fn update_session(&mut self, info: SessionInfo) {
        let slots = self.session_slots(info.session);
        if slots.is_empty() {
            self.bind_session(info);
            return;
        }
        for slot in &slots {
            if let Some(tile) = self.tiles.get_mut(slot) {
                let stream_changed = tile.stream_generation != info.stream_generation;
                tile.label = info.label.clone();
                tile.info = Some(info.clone());
                tile.stream_generation = info.stream_generation;
                if stream_changed {
                    if let Ok(mut metrics) = tile.metrics.lock() {
                        *metrics = VideoMetrics::default();
                    }
                }
            }
        }
        if !self.renderers.contains_key(&info.session) {
            self.start_session_renderer(info.session);
        }
        for slot in slots {
            self.refresh_tile_status(slot);
        }
        self.layout_tiles();
        self.maybe_auto_fit_window();
        self.invalidate_chrome();
        self.update_title();
    }

    fn start_session_renderer(&mut self, session: SessionId) {
        if self.renderers.contains_key(&session) {
            return;
        }
        let mut targets = Vec::new();
        let mut session_info = None;
        let mut metrics = None;
        for (slot, tile) in &self.tiles {
            if tile.session != Some(session) {
                continue;
            }
            let Some(info) = tile.info.as_ref() else {
                continue;
            };
            if session_info.is_none() {
                session_info = Some(info.clone());
                metrics = Some(Arc::clone(&tile.metrics));
            }
            targets.push(RenderTarget {
                slot: *slot,
                hwnd: tile.hwnd,
                client_size: client_size(tile.hwnd),
            });
        }
        let Some(info) = session_info else {
            return;
        };
        let Some(metrics) = metrics else {
            return;
        };
        if targets.is_empty() {
            return;
        }
        let video = self.video.subscribe(session);
        match RenderWorker::new(
            targets,
            info.width,
            info.height,
            info.fps,
            Arc::clone(&video),
            self.backend.clone(),
            session,
            metrics,
        ) {
            Ok(worker) => {
                if self.minimized {
                    worker.set_active(false);
                }
                self.renderers.insert(session, worker);
                for tile in self.tiles.values() {
                    if tile.session == Some(session) {
                        raise_child(tile.status_bg_hwnd);
                        raise_child(tile.status_hwnd);
                    }
                }
            }
            Err(error) => {
                self.video.unsubscribe(session, &video);
                let label = info.label.clone();
                let _ = hive_service::logging::append_startup_event(
                    "error",
                    "console",
                    &format!("create renderer for {label}: {error:#}"),
                );
                self.last_error = Some(format!("create renderer for {label}: {error:#}"));
                self.update_title();
            }
        }
    }

    fn refresh_tile_status(&self, slot: usize) {
        let Some(tile) = self.tiles.get(&slot) else {
            return;
        };
        let text = match (&tile.info, tile.session) {
            (Some(info), Some(session)) => {
                let metrics = tile.metrics.lock().unwrap().clone();
                tile_status_text(
                    info,
                    self.sink_status.get(&session),
                    Some(&metrics),
                    self.overlay_fields,
                )
            }
            _ => {
                let note = tile.placeholder.as_deref().unwrap_or("等待连接");
                tile_placeholder_text(&tile.label, note, self.overlay_fields)
            }
        };
        unsafe {
            let _ = SetWindowTextW(tile.status_hwnd, &HSTRING::from(text));
        }
    }

    fn refresh_all_tile_stats(&mut self) {
        let slots: Vec<usize> = self.tiles.keys().copied().collect();
        for slot in slots {
            self.refresh_tile_status(slot);
        }
        self.update_title();
    }

    fn handle_session_disconnected(&mut self, session: SessionId, reason: Option<String>) {
        self.video.close(session);
        self.renderers.remove(&session);
        let slots = self.session_slots(session);
        let label = slots
            .first()
            .and_then(|slot| self.tiles.get(slot))
            .map(|tile| tile.label.clone())
            .unwrap_or_else(|| "被控端".into());
        if let Some(reason) = &reason {
            let _ = hive_service::logging::append_startup_event(
                "warn",
                "console",
                &format!("session lost label={label} session={session:?}: {reason}"),
            );
            self.last_error = Some(format!("被控端 {label} 已退出或连接断开：{reason}"));
            self.show_disconnect_notice(&format!("被控端 {label} 已退出或连接断开"));
        }
        if self.keep_disconnected_slots {
            for slot in slots {
                if let Some(tile) = self.tiles.get_mut(&slot) {
                    tile.session = None;
                    tile.info = None;
                    tile.label = label.clone();
                    tile.placeholder = Some("已断开".into());
                    unsafe {
                        let _ = InvalidateRect(tile.hwnd, None, true);
                    }
                    tile.stream_generation = 0;
                    if let Ok(mut metrics) = tile.metrics.lock() {
                        *metrics = VideoMetrics::default();
                    }
                }
                self.refresh_tile_status(slot);
            }
        } else {
            for slot in slots {
                self.remove_tile(slot);
            }
        }
        if self.focused == Some(session) {
            self.focused = None;
            self.focused_tile = None;
            if let Some(slot) = self
                .tiles
                .iter()
                .find_map(|(slot, tile)| tile.session.map(|_| *slot))
            {
                self.focus_tile(slot);
            }
        }
        if self.zoomed == Some(session) {
            self.zoomed = None;
            self.zoomed_tile = None;
        }
        if !self.keep_disconnected_slots && self.tiles.len() == 1 && self.layout != Layout::One {
            self.layout = Layout::One;
            let _ = self.backend.send(ConsoleCommand::SetLayout(Layout::One));
        }
        self.sink_status.remove(&session);
        self.sink_default_checked.remove(&session);
        self.sync_default_input_mode();
        self.layout_tiles();
        self.maybe_auto_fit_window();
        self.invalidate_chrome();
        self.update_title();
    }

    fn set_renderers_active(&self, active: bool) {
        for worker in self.renderers.values() {
            worker.set_active(active);
        }
    }

    fn layout_tiles(&mut self) {
        if self.minimized {
            self.position_chrome();
            return;
        }
        let (width, height) = client_size(self.hwnd);
        let width = width.max(1) as i32;
        let height = height.max(1) as i32;
        let top = self.tile_content_top();
        let content_height = (height - top).max(1);
        if self.zoomed.is_some() {
            let active = self
                .zoomed_tile
                .filter(|slot| self.tiles.contains_key(slot))
                .or_else(|| {
                    self.zoomed
                        .and_then(|session| self.first_slot_for_session(session))
                });
            if let Some(active) = active {
                let content = RECT {
                    left: 0,
                    top,
                    right: width,
                    bottom: height,
                };
                let tile_rect = inset_rect(content, TILE_BORDER);
                for (slot, tile) in &self.tiles {
                    let show = *slot == active;
                    if !show {
                        unsafe {
                            let _ = ShowWindow(tile.hwnd, SW_HIDE);
                            let _ = ShowWindow(tile.status_bg_hwnd, SW_HIDE);
                            let _ = ShowWindow(tile.status_hwnd, SW_HIDE);
                        }
                        continue;
                    }
                    unsafe {
                        let _ = ShowWindow(tile.hwnd, SW_SHOW);
                    }
                    move_child(
                        tile.hwnd,
                        tile_rect.left,
                        tile_rect.top,
                        tile_rect.right - tile_rect.left,
                        tile_rect.bottom - tile_rect.top,
                    );
                    self.place_tile_status(
                        tile,
                        tile_rect.left,
                        tile_rect.top,
                        tile_rect.right - tile_rect.left,
                        tile_rect.bottom - tile_rect.top,
                    );
                }
                self.resize_visible_decoders();
                self.update_input_rect();
                self.position_chrome();
                return;
            }
        }

        let rects = layout_slot_rects(self.layout, width, content_height);
        for (slot, tile) in &self.tiles {
            let Some(rect) = rects.get(*slot) else {
                unsafe {
                    let _ = ShowWindow(tile.hwnd, SW_HIDE);
                    let _ = ShowWindow(tile.status_bg_hwnd, SW_HIDE);
                    let _ = ShowWindow(tile.status_hwnd, SW_HIDE);
                }
                continue;
            };
            let absolute = RECT {
                left: rect.left,
                top: top + rect.top,
                right: rect.right,
                bottom: top + rect.bottom,
            };
            // 1px inset exposes the theme-colored parent background as a
            // crisp border around every remote picture and between tiles.
            let tile_rect = inset_rect(absolute, TILE_BORDER);
            let w = tile_rect.right - tile_rect.left;
            let h = tile_rect.bottom - tile_rect.top;
            unsafe {
                let _ = ShowWindow(tile.hwnd, SW_SHOW);
            }
            move_child(tile.hwnd, tile_rect.left, tile_rect.top, w, h);
            self.place_tile_status(tile, tile_rect.left, tile_rect.top, w, h);
        }
        self.resize_visible_decoders();
        self.update_input_rect();
        self.position_chrome();
    }

    fn resize_visible_decoders(&mut self) {
        for (slot, tile) in &self.tiles {
            let visible = unsafe { IsWindowVisible(tile.hwnd).as_bool() };
            if !visible {
                continue;
            }
            let Some(session) = tile.session else {
                continue;
            };
            if let Some(worker) = self.renderers.get(&session) {
                worker.resize(*slot, client_size(tile.hwnd));
            }
        }
    }

    fn focus_tile(&mut self, slot: usize) {
        let Some(session) = self.tiles.get(&slot).and_then(|tile| tile.session) else {
            return;
        };
        let changed = self.focused != Some(session) || self.focused_tile != Some(slot);
        self.focused = Some(session);
        self.focused_tile = Some(slot);
        if changed {
            let _ = self.backend.send(ConsoleCommand::Focus(session));
            self.update_input_rect();
            self.sync_input_capture();
            self.invalidate_chrome();
            self.update_title();
        }
    }

    fn focus_session(&mut self, session: SessionId) {
        if let Some(slot) = self.first_slot_for_session(session) {
            self.focus_tile(slot);
        }
    }

    fn focused_tile_key(&self) -> Option<usize> {
        self.focused_tile
            .filter(|slot| {
                self.tiles
                    .get(slot)
                    .and_then(|tile| tile.info.as_ref())
                    .is_some()
            })
            .or_else(|| {
                self.focused
                    .and_then(|session| self.first_slot_for_session(session))
            })
    }

    fn update_input_rect(&mut self) {
        let rect = if self.mode == InputMode::GlobalBroadcast {
            self.primary_rect
        } else {
            self.focused_tile_key()
                .and_then(|slot| self.tiles.get(&slot))
                .map(tile_input_rect)
                .unwrap_or(self.primary_rect)
        };
        self.input.set_rect(rect);
    }

    fn dispatch_input(&mut self, event: InputEvent) {
        if self.should_forward_input() {
            self.mouse_route.flush();
            let _ = self.backend.send(ConsoleCommand::DispatchInput(event));
        }
    }

    fn flush_pending_motion(&mut self, pending: &mut Option<InputEvent>) {
        if let Some(event) = pending.take() {
            self.dispatch_input(event);
        }
    }

    fn queue_motion(&mut self, motion: InputEvent) {
        // uulan sends motion directly over UDP from the input thread; use the
        // same newest-wins fast path instead of waiting for the UI timer and
        // the backend control loop.
        let _ = self.mouse_route.send(&motion);
    }

    fn mouse_area_rect(&self) -> RECT {
        if let Some(tile) = self
            .focused_tile_key()
            .and_then(|slot| self.tiles.get(&slot))
        {
            let rect = tile_input_rect(tile);
            return RECT {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            };
        }
        unsafe {
            let mut rect = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rect);
            let mut top_left = POINT {
                x: rect.left,
                y: rect.top,
            };
            let mut bottom_right = POINT {
                x: rect.right,
                y: rect.bottom,
            };
            let _ = ClientToScreen(self.hwnd, &mut top_left);
            let _ = ClientToScreen(self.hwnd, &mut bottom_right);
            RECT {
                left: top_left.x,
                top: top_left.y,
                right: bottom_right.x,
                bottom: bottom_right.y,
            }
        }
    }

    fn sync_input_capture(&mut self) {
        let foreground =
            unsafe { GetForegroundWindow() == self.hwnd && !IsIconic(self.hwnd).as_bool() };
        let capture = foreground && self.mode != InputMode::Paused && self.relative_mouse;
        self.input.set_mode(if capture {
            CaptureMode::Exclusive
        } else {
            CaptureMode::Mirror
        });
        // Global broadcast mirrors the whole local desktop. Focused/targeted
        // modes use tile WM_MOUSE* messages directly, so no global mouse hook
        // is installed there (it would add latency to the local pointer).
        self.input.set_global_mouse(
            self.mode == InputMode::GlobalBroadcast
                && self.mode != InputMode::Paused
                && !self.relative_mouse,
        );
        unsafe {
            if foreground && self.mode != InputMode::Paused && self.relative_mouse {
                let area = self.mouse_area_rect();
                let _ = ClipCursor(Some(&area));
            } else {
                let _ = ClipCursor(None);
            }
        }
    }

    fn release_mouse_buttons(&mut self) {
        let had_buttons = self.mouse_buttons != 0;
        self.mouse_buttons = 0;
        if let Some(tile) = self.captured_tile.take() {
            unsafe {
                if GetCapture() == tile {
                    let _ = ReleaseCapture();
                }
            }
        }
        if had_buttons {
            let _ = self.backend.send(ConsoleCommand::ReleaseAll);
        }
    }

    fn toggle_relative_mouse(&mut self) {
        self.set_relative_mouse(!self.relative_mouse);
    }

    fn set_relative_mouse(&mut self, on: bool) {
        if self.relative_mouse == on {
            self.sync_input_capture();
            return;
        }
        self.release_mouse_buttons();
        let device = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: if on {
                RAWINPUTDEVICE_FLAGS(0)
            } else {
                RIDEV_REMOVE
            },
            hwndTarget: if on { self.hwnd } else { HWND::default() },
        };
        match unsafe {
            RegisterRawInputDevices(&[device], std::mem::size_of::<RAWINPUTDEVICE>() as u32)
        } {
            Ok(()) => {
                self.relative_mouse = on;
                self.last_pointer = None;
                self.last_error = Some(if on {
                    "鼠标锁定已开启：按 Ctrl+Alt+Shift+P 暂停并释放鼠标".into()
                } else {
                    "鼠标锁定已关闭".into()
                });
            }
            Err(error) => {
                self.relative_mouse = false;
                self.last_error = Some(format!("注册原始鼠标输入失败：{error}"));
            }
        }
        self.sync_input_capture();
        self.update_title();
    }

    fn handle_raw_input(&mut self, lparam: LPARAM) {
        if !self.relative_mouse
            || self.mode == InputMode::Paused
            || unsafe { GetForegroundWindow() != self.hwnd }
        {
            return;
        }
        unsafe {
            let mut raw = RAWINPUT::default();
            let mut size = std::mem::size_of::<RAWINPUT>() as u32;
            let n = GetRawInputData(
                HRAWINPUT(lparam.0 as *mut core::ffi::c_void),
                RID_INPUT,
                Some(&mut raw as *mut _ as *mut core::ffi::c_void),
                &mut size,
                std::mem::size_of::<RAWINPUTHEADER>() as u32,
            );
            if n == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE.0 {
                return;
            }
            let mouse = raw.data.mouse;
            if mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0
                && (mouse.lLastX != 0 || mouse.lLastY != 0)
            {
                self.queue_motion(InputEvent::MouseRelative {
                    dx: mouse.lLastX.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    dy: mouse.lLastY.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                });
            }
        }
    }

    fn on_tile_mouse(&mut self, hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) {
        let Some((slot, session, video)) = self.tiles.iter().find_map(|(slot, tile)| {
            if tile.hwnd != hwnd {
                return None;
            }
            let session = tile.session?;
            let info = tile.info.as_ref()?;
            Some((*slot, session, (info.width, info.height)))
        }) else {
            return;
        };

        if message == WM_LBUTTONDOWN && self.focused_tile != Some(slot) {
            self.focus_tile(slot);
        }
        // In global-mirror modes the low-level hook is the single source of
        // mouse events for the whole desktop; forwarding tile messages too
        // would duplicate every move/button.
        if self.mode == InputMode::GlobalBroadcast && !self.relative_mouse {
            return;
        }
        if !self.should_forward_input() {
            return;
        }
        let is_target = self.mode == InputMode::GlobalBroadcast || self.focused == Some(session);
        match message {
            WM_MOUSEMOVE => {
                if self.relative_mouse || !is_target {
                    return;
                }
                let (x, y) = tile_point(hwnd, video, lparam);
                if self.last_pointer != Some((session, x, y)) {
                    self.last_pointer = Some((session, x, y));
                    self.queue_motion(InputEvent::MouseAbsolute { x, y });
                }
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let down = matches!(
                    message,
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                );
                let button = match message {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => hive_protocol::input::MouseButton::Left,
                    WM_RBUTTONDOWN | WM_RBUTTONUP => hive_protocol::input::MouseButton::Right,
                    WM_MBUTTONDOWN | WM_MBUTTONUP => hive_protocol::input::MouseButton::Middle,
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        if (wparam.0 >> 16) & 0xffff == 2 {
                            hive_protocol::input::MouseButton::X2
                        } else {
                            hive_protocol::input::MouseButton::X1
                        }
                    }
                    _ => unreachable!(),
                };
                let bit = mouse_button_bit(button);
                if down {
                    if self.mouse_buttons == 0 {
                        unsafe {
                            SetCapture(hwnd);
                        }
                        self.captured_tile = Some(hwnd);
                    }
                    self.mouse_buttons |= bit;
                } else {
                    self.mouse_buttons &= !bit;
                    if self.mouse_buttons == 0 {
                        if let Some(captured) = self.captured_tile.take() {
                            unsafe {
                                if GetCapture() == captured {
                                    let _ = ReleaseCapture();
                                }
                            }
                        }
                    }
                }
                let event = if self.relative_mouse {
                    InputEvent::MouseButton {
                        button,
                        down,
                        at_current: true,
                        x: 0,
                        y: 0,
                    }
                } else {
                    let (x, y) = tile_point(hwnd, video, lparam);
                    self.last_pointer = Some((session, x, y));
                    InputEvent::MouseButton {
                        button,
                        down,
                        at_current: false,
                        x,
                        y,
                    }
                };
                self.dispatch_input(event);
            }
            WM_MOUSEWHEEL => {
                if !is_target {
                    return;
                }
                self.dispatch_input(InputEvent::Scroll {
                    dx: 0,
                    dy: ((wparam.0 >> 16) & 0xffff) as u16 as i16,
                });
            }
            WM_MOUSEHWHEEL => {
                if !is_target {
                    return;
                }
                self.dispatch_input(InputEvent::Scroll {
                    dx: ((wparam.0 >> 16) & 0xffff) as u16 as i16,
                    dy: 0,
                });
            }
            WM_CAPTURECHANGED => {
                let new_capture = HWND(lparam.0 as *mut core::ffi::c_void);
                if self.captured_tile == Some(hwnd) && new_capture != hwnd {
                    self.release_mouse_buttons();
                }
            }
            _ => {}
        }
    }

    fn drain_input(&mut self) {
        let mut pending_motion: Option<InputEvent> = None;
        while let Ok(event) = self.input.events.try_recv() {
            let event = match event {
                HostInputEvent::Input(input @ InputEvent::MouseAbsolute { .. }) => {
                    if matches!(pending_motion, Some(InputEvent::MouseAbsolute { .. })) {
                        pending_motion = Some(input);
                    } else {
                        self.flush_pending_motion(&mut pending_motion);
                        pending_motion = Some(input);
                    }
                    continue;
                }
                HostInputEvent::Input(input @ InputEvent::MouseRelative { .. }) => {
                    let merged = match pending_motion.take() {
                        Some(InputEvent::MouseRelative { dx, dy }) => {
                            let InputEvent::MouseRelative { dx: nx, dy: ny } = input else {
                                unreachable!()
                            };
                            InputEvent::MouseRelative {
                                dx: dx.saturating_add(nx),
                                dy: dy.saturating_add(ny),
                            }
                        }
                        Some(previous) => {
                            self.dispatch_input(previous);
                            input
                        }
                        None => input,
                    };
                    pending_motion = Some(merged);
                    continue;
                }
                event => event,
            };
            match event {
                HostInputEvent::Hotkey(HostHotkey::PauseToggle) => {
                    let mode = if self.mode == InputMode::Paused {
                        InputMode::FocusSingle
                    } else {
                        InputMode::Paused
                    };
                    self.mode = mode;
                    let _ = self.backend.send(ConsoleCommand::SetMode {
                        mode,
                        selector: TargetSelector::AllConnected,
                    });
                    self.sync_input_capture();
                    self.update_title();
                }
                HostInputEvent::Hotkey(HostHotkey::ReleaseAll) => {
                    self.release_mouse_buttons();
                    self.mode = InputMode::Paused;
                    let _ = self.backend.send(ConsoleCommand::ReleaseAll);
                    let _ = self.backend.send(ConsoleCommand::SetMode {
                        mode: InputMode::Paused,
                        selector: TargetSelector::AllConnected,
                    });
                    self.sync_input_capture();
                    self.update_title();
                }
                HostInputEvent::Hotkey(HostHotkey::FocusSingle) => self.command(ID_FOCUS_SINGLE),
                HostInputEvent::Hotkey(HostHotkey::FocusBroadcast) => {
                    self.command(ID_FOCUS_BROADCAST)
                }
                HostInputEvent::Hotkey(HostHotkey::GlobalBroadcast) => {
                    self.command(ID_GLOBAL_MIRROR)
                }
                HostInputEvent::Hotkey(HostHotkey::Pause) => self.command(ID_PAUSE),
                HostInputEvent::Hotkey(HostHotkey::LayoutOne) => self.command(ID_LAYOUT_ONE),
                HostInputEvent::Hotkey(HostHotkey::LayoutFour) => self.command(ID_LAYOUT_FOUR),
                HostInputEvent::Hotkey(HostHotkey::LayoutNine) => self.command(ID_LAYOUT_NINE),
                HostInputEvent::Hotkey(HostHotkey::FocusNext) => self.cycle_focus(true),
                HostInputEvent::Hotkey(HostHotkey::FocusPrevious) => self.cycle_focus(false),
                HostInputEvent::Input(event) => self.dispatch_input(event),
            }
        }
        self.flush_pending_motion(&mut pending_motion);
        self.sync_input_capture();
    }

    fn cycle_focus(&mut self, forward: bool) {
        let mut sessions: Vec<SessionId> = Vec::new();
        for tile in self.tiles.values() {
            if let Some(session) = tile.session {
                if !sessions.contains(&session) {
                    sessions.push(session);
                }
            }
        }
        if sessions.is_empty() {
            return;
        }
        let current = self
            .focused
            .and_then(|focused| sessions.iter().position(|session| *session == focused));
        let next = match (current, forward) {
            (Some(index), true) => (index + 1) % sessions.len(),
            (Some(index), false) => (index + sessions.len() - 1) % sessions.len(),
            (None, true) => 0,
            (None, false) => sessions.len() - 1,
        };
        self.focus_session(sessions[next]);
    }
    fn should_forward_input(&self) -> bool {
        if self.mode == InputMode::Paused {
            return false;
        }
        if self.input.mode() == CaptureMode::Exclusive || self.mode == InputMode::GlobalBroadcast {
            return true;
        }
        unsafe {
            let foreground = GetForegroundWindow();
            foreground == self.hwnd || IsChild(self.hwnd, foreground).as_bool()
        }
    }

    fn update_title(&self) {
        let focus = self
            .focused_tile_key()
            .and_then(|slot| self.tiles.get(&slot))
            .map(|tile| {
                tile.info
                    .as_ref()
                    .map(|info| info.label.as_str())
                    .unwrap_or(tile.label.as_str())
            })
            .unwrap_or("无焦点");
        let status = self.last_error.as_deref().unwrap_or("就绪");
        let quality = quality_name(self.quality_index);
        let group = self
            .current_group
            .and_then(|current| self.groups.iter().find(|group| group.id == current))
            .map(|group| group.name.as_str())
            .unwrap_or("无");
        let sink = self
            .focused
            .and_then(|session| self.sink_status.get(&session))
            .or_else(|| self.sink_status.values().next())
            .map(|status| {
                let mut summary = status
                    .active
                    .map(|kind| kind.label().to_owned())
                    .unwrap_or_else(|| "KM04 not detected".into());
                if status.fallback_active {
                    summary.push_str(" [fallback]");
                }
                if status.faulted {
                    summary.push_str(" [faulted]");
                }
                if status.error_count > 0 {
                    summary.push_str(&format!(
                        " [possible-interception errors={}]",
                        status.error_count
                    ));
                }
                summary
            })
            .unwrap_or_else(|| "未知".to_owned());
        let title = format!(
            "{} — {} — 画质:{} — {} — 分组:{} — Sink:{} — {}",
            self.title_base,
            mode_name(self.mode),
            quality,
            focus,
            group,
            sink,
            self.alignment_notice.as_deref().unwrap_or(status)
        );
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(title));
        }
    }

    fn command(&mut self, id: usize) {
        match id {
            ID_LAYOUT_ONE
            | ID_LAYOUT_TWO
            | ID_LAYOUT_THREE_LEFT
            | ID_LAYOUT_THREE_RIGHT
            | ID_LAYOUT_FOUR
            | ID_LAYOUT_FOUR_LEFT
            | ID_LAYOUT_FOUR_RIGHT
            | ID_LAYOUT_SIX_WIDE
            | ID_LAYOUT_SIX_TALL
            | ID_LAYOUT_EIGHT
            | ID_LAYOUT_NINE => {
                let layout = match id {
                    ID_LAYOUT_ONE => Layout::One,
                    ID_LAYOUT_TWO => Layout::Two,
                    ID_LAYOUT_THREE_LEFT => Layout::ThreeLeft,
                    ID_LAYOUT_THREE_RIGHT => Layout::ThreeRight,
                    ID_LAYOUT_FOUR => Layout::Four,
                    ID_LAYOUT_FOUR_LEFT => Layout::FourLeft,
                    ID_LAYOUT_FOUR_RIGHT => Layout::FourRight,
                    ID_LAYOUT_SIX_WIDE => Layout::SixWide,
                    ID_LAYOUT_SIX_TALL => Layout::SixTall,
                    ID_LAYOUT_EIGHT => Layout::Eight,
                    _ => Layout::Nine,
                };
                let _ = self.backend.send(ConsoleCommand::SetLayout(layout));
            }
            ID_FOCUS_SINGLE => {
                self.mode_preference = None;
                self.mode = InputMode::FocusSingle;
                let _ = self.backend.send(ConsoleCommand::SetMode {
                    mode: InputMode::FocusSingle,
                    selector: TargetSelector::AllConnected,
                });
                self.update_input_rect();
                self.sync_input_capture();
                self.invalidate_chrome();
                self.update_title();
            }
            ID_FOCUS_BROADCAST => {
                self.mode_preference = Some(InputMode::FocusBroadcast);
                self.mode = InputMode::FocusBroadcast;
                let _ = self.backend.send(ConsoleCommand::SetMode {
                    mode: InputMode::FocusBroadcast,
                    selector: TargetSelector::AllConnected,
                });
                self.update_input_rect();
                self.sync_input_capture();
                self.invalidate_chrome();
                self.update_title();
            }
            ID_GLOBAL_MIRROR => {
                self.mode_preference = Some(InputMode::GlobalBroadcast);
                self.mode = InputMode::GlobalBroadcast;
                let _ = self.backend.send(ConsoleCommand::SetMode {
                    mode: InputMode::GlobalBroadcast,
                    selector: TargetSelector::AllConnected,
                });
                self.update_input_rect();
                self.set_relative_mouse(false);
                self.invalidate_chrome();
                self.update_title();
            }
            ID_GLOBAL_EXCLUSIVE => {
                // uulan's game mode is Raw Input + captured relative motion,
                // not an absolute low-level mouse hook that freezes the local
                // pointer. Selecting exclusive global broadcast enters that
                // mode explicitly.
                self.mode = InputMode::GlobalBroadcast;
                let _ = self.backend.send(ConsoleCommand::SetMode {
                    mode: InputMode::GlobalBroadcast,
                    selector: TargetSelector::AllConnected,
                });
                self.update_input_rect();
                self.set_relative_mouse(true);
                self.update_title();
            }
            ID_PAUSE => {
                self.release_mouse_buttons();
                self.mode = InputMode::Paused;
                let _ = self.backend.send(ConsoleCommand::SetMode {
                    mode: InputMode::Paused,
                    selector: TargetSelector::AllConnected,
                });
                self.sync_input_capture();
                self.update_title();
            }
            ID_RELEASE_ALL => {
                self.release_mouse_buttons();
                let _ = self.backend.send(ConsoleCommand::ReleaseAll);
                self.update_title();
            }
            ID_ZOOM => {
                if let Some(slot) = self.focused_tile_key() {
                    if let Some(session) = self.tiles.get(&slot).and_then(|tile| tile.session) {
                        self.zoomed = Some(session);
                        self.zoomed_tile = Some(slot);
                        let _ = self.backend.send(ConsoleCommand::Zoom(Some(session)));
                        self.layout_tiles();
                        self.update_title();
                    }
                }
            }
            ID_CLEAR_ZOOM => {
                self.zoomed = None;
                self.zoomed_tile = None;
                let _ = self.backend.send(ConsoleCommand::Zoom(None));
                self.layout_tiles();
                self.update_title();
            }
            ID_SINK_SOFTWARE => self.set_sink(SinkSelection::Software),
            ID_SINK_KM04 => self.set_sink(SinkSelection::Km04),
            ID_SINK_FALLBACK => self.set_sink(SinkSelection::Km04WithSoftwareFallback),
            ID_NEW_GROUP => {
                let _ = self.backend.send(ConsoleCommand::CreateGroup);
            }
            ID_GROUP_ADD => self.change_group_membership(true),
            ID_GROUP_REMOVE => self.change_group_membership(false),
            ID_DEVICE_TARGET => {
                if let Some(slot) = self.focused_tile_key() {
                    if let Some(agent) = self
                        .tiles
                        .get(&slot)
                        .and_then(|tile| tile.info.as_ref())
                        .map(|info| info.agent)
                    {
                        let _ = self.backend.send(ConsoleCommand::SetMode {
                            mode: InputMode::Targeted,
                            selector: TargetSelector::Devices(BTreeSet::from([agent])),
                        });
                    }
                }
            }
            ID_GROUP_TARGET => self.apply_group_mode(InputMode::Targeted),
            ID_GROUP_FOCUS_BROADCAST => self.apply_group_mode(InputMode::FocusBroadcast),
            id if (ID_QUALITY_BASE..ID_QUALITY_BASE + QUALITY_PRESET_COUNT).contains(&id) => {
                self.select_quality(id - ID_QUALITY_BASE);
            }
            ID_WINDOW_FULLSCREEN => {
                let fullscreen = !self.fullscreen;
                self.set_fullscreen(fullscreen);
            }
            ID_OVERLAY_HIDE => self.hide_overlay(),
            ID_OVERLAY_POS_TL => self.set_overlay_corner(OverlayCorner::TopLeft),
            ID_OVERLAY_POS_TR => self.set_overlay_corner(OverlayCorner::TopRight),
            ID_OVERLAY_POS_BL => self.set_overlay_corner(OverlayCorner::BottomLeft),
            ID_OVERLAY_POS_BR => self.set_overlay_corner(OverlayCorner::BottomRight),
            ID_MOUSE_RELATIVE => self.toggle_relative_mouse(),
            ID_ALIGN_DISPLAYS => {
                let _ = self.backend.send(ConsoleCommand::AlignDisplays);
            }
            ID_CONFIRM_ALIGNMENT => {
                let _ = self.backend.send(ConsoleCommand::ConfirmAlignment);
            }
            ID_ROLLBACK_ALIGNMENT => {
                let _ = self.backend.send(ConsoleCommand::RollbackAlignment);
            }
            ID_CYCLE_GROUP if !self.groups.is_empty() => {
                let next = self
                    .current_group
                    .and_then(|current| self.groups.iter().position(|group| group.id == current))
                    .map_or(0, |position| (position + 1) % self.groups.len());
                self.current_group = Some(self.groups[next].id);
                self.update_title();
            }
            _ => {}
        }
    }

    fn select_quality(&mut self, index: usize) {
        if index >= QUALITY_PRESET_COUNT
            || !self.quality_settings.visible[index]
            || !self.quality_supported[index]
        {
            return;
        }
        self.quality_index = index;
        let profile = quality_profile(index);
        let _ = self
            .backend
            .send(ConsoleCommand::SetVideoProfile(Some(profile)));
        self.invalidate_chrome();
        self.update_title();
    }

    fn change_group_membership(&mut self, add: bool) {
        let (Some(group), Some(session)) = (self.current_group, self.focused) else {
            self.last_error = Some("请先选择分组和焦点从机".into());
            self.update_title();
            return;
        };
        let command = if add {
            ConsoleCommand::AddToGroup { group, session }
        } else {
            ConsoleCommand::RemoveFromGroup { group, session }
        };
        let _ = self.backend.send(command);
    }

    fn apply_group_mode(&mut self, mode: InputMode) {
        let Some(group) = self.current_group else {
            self.last_error = Some("还没有分组".into());
            self.update_title();
            return;
        };
        self.mode = mode;
        let _ = self.backend.send(ConsoleCommand::SetMode {
            mode,
            selector: TargetSelector::Groups(BTreeSet::from([group])),
        });
        self.update_input_rect();
        self.sync_input_capture();
        self.update_title();
    }
    fn set_sink(&mut self, selection: SinkSelection) {
        if let Some(session) = self.focused {
            let _ = self
                .backend
                .send(ConsoleCommand::SetSink { session, selection });
            self.invalidate_chrome();
        }
    }
    fn close(&mut self) {
        self.release_mouse_buttons();
        unsafe {
            let _ = ClipCursor(None);
        }
        self.input.set_mode(CaptureMode::Mirror);
        if self.alignment_pending {
            let _ = self.backend.send(ConsoleCommand::RollbackAlignment);
        }
        // Shutdown alone releases every session on the backend; sending
        // ReleaseAll first released twice and could block the UI thread
        // for two sequential rounds of per-Agent response timeouts.
        let _ = self.backend.send(ConsoleCommand::Shutdown);
        if let Some(thread) = self.backend_thread.take() {
            join_backend_thread(thread);
        }
    }
}

impl Drop for ConsoleState {
    fn drop(&mut self) {
        self.release_mouse_buttons();
        unsafe {
            let _ = ClipCursor(None);
        }
        let _ = self.backend.send(ConsoleCommand::Shutdown);
        if let Some(thread) = self.backend_thread.take() {
            join_backend_thread(thread);
        }
    }
}

/// Joins the backend thread with a bounded wait on the UI thread: the
/// backend self-limits its shutdown release, and a wedged backend must
/// not freeze window teardown forever (the handle is simply dropped,
/// detaching the thread, after the grace period).
fn join_backend_thread(thread: std::thread::JoinHandle<()>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(7);
    while !thread.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if thread.is_finished() {
        let _ = thread.join();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChromeControlFlags {
    quality_visible: [bool; QUALITY_PRESET_COUNT],
    quality_enabled: [bool; QUALITY_PRESET_COUNT],
    mode_group: bool,
    replay_group: bool,
}

impl Default for ChromeControlFlags {
    fn default() -> Self {
        Self {
            quality_visible: [true; QUALITY_PRESET_COUNT],
            quality_enabled: [true; QUALITY_PRESET_COUNT],
            mode_group: false,
            replay_group: false,
        }
    }
}

fn chrome_controls(width: i32, flags: ChromeControlFlags) -> Vec<(ChromeHit, RECT)> {
    let top = (TITLE_BAR_HEIGHT - CHROME_CONTROL_HEIGHT) / 2;
    let bottom = top + CHROME_CONTROL_HEIGHT;
    let mut controls = Vec::new();
    let mut x = CHROME_BRAND_WIDTH;
    let mut add = |hit: ChromeHit, left: i32, w: i32| {
        controls.push((
            hit,
            RECT {
                left,
                top,
                right: left + w,
                bottom,
            },
        ));
    };
    let mut any_quality = false;
    for (index, visible) in flags.quality_visible.iter().copied().enumerate() {
        if !visible {
            continue;
        }
        add(ChromeHit::Quality(index), x, CHROME_QUALITY_SEGMENT_WIDTH);
        x += CHROME_QUALITY_SEGMENT_WIDTH;
        any_quality = true;
    }
    if any_quality {
        x += CHROME_CONTROL_GAP;
    }
    if flags.mode_group {
        for hit in [
            ChromeHit::ModeFocusBroadcast,
            ChromeHit::ModeGlobalBroadcast,
        ] {
            add(hit, x, CHROME_MODE_SEGMENT_WIDTH);
            x += CHROME_MODE_SEGMENT_WIDTH;
        }
        x += CHROME_CONTROL_GAP;
    }
    if flags.replay_group {
        for hit in [ChromeHit::ReplaySoftware, ChromeHit::ReplayHardware] {
            add(hit, x, CHROME_MODE_SEGMENT_WIDTH);
            x += CHROME_MODE_SEGMENT_WIDTH;
        }
        x += CHROME_CONTROL_GAP;
    }
    for hit in [
        ChromeHit::OverlayHide,
        ChromeHit::OverlayTopLeft,
        ChromeHit::OverlayTopRight,
        ChromeHit::OverlayBottomLeft,
        ChromeHit::OverlayBottomRight,
    ] {
        add(hit, x, CHROME_OVERLAY_SEGMENT_WIDTH);
        x += CHROME_OVERLAY_SEGMENT_WIDTH;
    }

    let mut right = width;
    for hit in [
        ChromeHit::Close,
        ChromeHit::Maximize,
        ChromeHit::Minimize,
        ChromeHit::Fullscreen,
    ] {
        right -= CHROME_CAPTION_BUTTON_WIDTH;
        controls.push((
            hit,
            RECT {
                left: right,
                top: 0,
                right: right + CHROME_CAPTION_BUTTON_WIDTH,
                bottom: TITLE_BAR_HEIGHT,
            },
        ));
    }
    controls
}

fn chrome_hit_test(width: i32, flags: ChromeControlFlags, x: i32, y: i32) -> ChromeHit {
    if !(0..TITLE_BAR_HEIGHT).contains(&y) || !(0..width).contains(&x) {
        return ChromeHit::None;
    }
    for (hit, rect) in chrome_controls(width, flags) {
        if x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom {
            return hit;
        }
    }
    ChromeHit::None
}

fn base_window_style() -> WINDOW_STYLE {
    WS_POPUP
        | WS_THICKFRAME
        | WS_SYSMENU
        | WS_MINIMIZEBOX
        | WS_MAXIMIZEBOX
        | WS_CLIPCHILDREN
        | WS_CLIPSIBLINGS
}

fn fullscreen_window_style() -> WINDOW_STYLE {
    WS_POPUP | WS_SYSMENU | WS_CLIPCHILDREN | WS_CLIPSIBLINGS
}

fn lparam_point(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xffff) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i32;
    (x, y)
}

unsafe fn fill_chrome_rect(hdc: HDC, rect: &RECT, color: COLORREF) {
    let brush = CreateSolidBrush(color);
    let _ = FillRect(hdc, rect, brush);
    let _ = DeleteObject(brush);
}

unsafe fn begin_chrome_drag(parent: HWND) {
    let mut cursor = POINT::default();
    let zoomed = IsZoomed(parent).as_bool();
    if zoomed {
        let _ = GetCursorPos(&mut cursor);
        let mut maximized_rect = RECT::default();
        let _ = GetWindowRect(parent, &mut maximized_rect);
        let fraction = if maximized_rect.right > maximized_rect.left {
            (cursor.x - maximized_rect.left) as f64
                / (maximized_rect.right - maximized_rect.left) as f64
        } else {
            0.5
        };
        let _ = ShowWindow(parent, SW_RESTORE);
        let mut restored = RECT::default();
        let _ = GetWindowRect(parent, &mut restored);
        let width = (restored.right - restored.left).max(1);
        let new_x = cursor.x - (width as f64 * fraction.clamp(0.0, 1.0)) as i32;
        let new_y = cursor.y - 16;
        let _ = SetWindowPos(
            parent,
            HWND::default(),
            new_x,
            new_y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    let _ = ReleaseCapture();
    let _ = SendMessageW(
        parent,
        WM_NCLBUTTONDOWN,
        WPARAM(HTCAPTION as usize),
        LPARAM(0),
    );
}

unsafe fn stroke_chrome_rect(hdc: HDC, rect: &RECT, color: COLORREF) {
    let brush = CreateSolidBrush(color);
    let _ = FrameRect(hdc, rect, brush);
    let _ = DeleteObject(brush);
}

unsafe fn draw_chrome_label(
    hdc: HDC,
    text: &str,
    rect: &RECT,
    color: COLORREF,
    flags: DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut text_rect = *rect;
    let _ = SetTextColor(hdc, color);
    let _ = DrawTextW(hdc, &mut wide, &mut text_rect, flags);
}

unsafe fn paint_chrome_segment(
    hdc: HDC,
    rect: &RECT,
    label: &str,
    selected: bool,
    hot: bool,
    enabled: bool,
    palette: &ConsolePalette,
) {
    let background = if !enabled {
        palette.muted_background
    } else if selected {
        if hot {
            palette.primary_hover
        } else {
            palette.primary
        }
    } else if hot {
        palette.secondary_hover
    } else {
        palette.muted_background
    };
    fill_chrome_rect(hdc, rect, background);
    let color = if !enabled {
        palette.muted_foreground
    } else if selected {
        palette.primary_foreground
    } else {
        palette.foreground
    };
    draw_chrome_label(
        hdc,
        label,
        rect,
        color,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );
}

unsafe fn paint_console_chrome(state: &ConsoleState, hwnd: HWND) {
    let mut paint = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut paint);
    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    let width = rect.right.max(1);
    let height = rect.bottom.max(1);
    let palette = state.palette;
    fill_chrome_rect(hdc, &rect, palette.title_bar);
    let border = RECT {
        left: 0,
        top: height - 1,
        right: width,
        bottom: height,
    };
    fill_chrome_rect(hdc, &border, palette.title_bar_border);

    let previous_font = SelectObject(hdc, GetStockObject(DEFAULT_GUI_FONT));
    let _ = SetBkMode(hdc, TRANSPARENT);

    // App icon + "HiveControl / page", matching the GPUI main title bar.
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    #[allow(clippy::manual_dangling_ptr)]
    let icon_resource = PCWSTR(1 as *const u16);
    if let Ok(icon) = LoadIconW(hinst, icon_resource) {
        let _ = DrawIconEx(hdc, 12, (height - 18) / 2, icon, 18, 18, 0, None, DI_NORMAL);
    }
    let mut brand_measure: Vec<u16> = "HiveControl".encode_utf16().collect();
    let mut brand_measure_rect = RECT {
        left: 38,
        top: 0,
        right: CHROME_BRAND_WIDTH - 8,
        bottom: height,
    };
    let _ = DrawTextW(
        hdc,
        &mut brand_measure,
        &mut brand_measure_rect,
        DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
    );
    let brand_right = brand_measure_rect.right.min(CHROME_BRAND_WIDTH - 8);
    let brand_rect = RECT {
        left: 38,
        top: 0,
        right: brand_right,
        bottom: height,
    };
    draw_chrome_label(
        hdc,
        "HiveControl",
        &brand_rect,
        palette.foreground,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    let page = state
        .title_base
        .strip_prefix("HiveControl ")
        .unwrap_or(state.title_base.as_str())
        .trim();
    let page = if page.is_empty() { "控制台" } else { page };
    let page_text = format!(" / {page}");
    let page_rect = RECT {
        left: brand_right,
        top: 0,
        right: (CHROME_BRAND_WIDTH - 6).min(width),
        bottom: height,
    };
    draw_chrome_label(
        hdc,
        &page_text,
        &page_rect,
        palette.muted_foreground,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    let flags = state.chrome_control_flags();
    let controls = chrome_controls(width, flags);
    let mode_global = state.mode == InputMode::GlobalBroadcast;
    let mode_focus_broadcast = state.mode == InputMode::FocusBroadcast;
    let replay_hardware = state.replay_hardware_selected();
    let zoomed = IsZoomed(state.hwnd).as_bool();
    let glyph_brush = CreateSolidBrush(palette.foreground);
    for (hit, button) in controls.iter().copied() {
        let hot = state.chrome_hot == hit;
        match hit {
            ChromeHit::Quality(index) => {
                let label = quality_name(index);
                let enabled = state.quality_supported.get(index).copied().unwrap_or(false);
                paint_chrome_segment(
                    hdc,
                    &button,
                    label,
                    enabled && state.quality_index == index,
                    hot && enabled,
                    enabled,
                    &palette,
                );
            }
            ChromeHit::ModeFocusBroadcast | ChromeHit::ModeGlobalBroadcast => {
                let (label, selected) = if hit == ChromeHit::ModeGlobalBroadcast {
                    ("全局广播", mode_global)
                } else {
                    ("聚焦广播", mode_focus_broadcast)
                };
                paint_chrome_segment(hdc, &button, label, selected, hot, true, &palette);
            }
            ChromeHit::ReplaySoftware | ChromeHit::ReplayHardware => {
                let (label, selected) = if hit == ChromeHit::ReplayHardware {
                    ("硬件重放", replay_hardware)
                } else {
                    ("软件重放", !replay_hardware)
                };
                paint_chrome_segment(hdc, &button, label, selected, hot, true, &palette);
            }
            ChromeHit::OverlayHide
            | ChromeHit::OverlayTopLeft
            | ChromeHit::OverlayTopRight
            | ChromeHit::OverlayBottomLeft
            | ChromeHit::OverlayBottomRight => {
                let (label, selected) = match hit {
                    ChromeHit::OverlayHide => ("隐藏", !state.overlay_visible),
                    ChromeHit::OverlayTopLeft => (
                        "左上",
                        state.overlay_visible && state.overlay_corner == OverlayCorner::TopLeft,
                    ),
                    ChromeHit::OverlayTopRight => (
                        "右上",
                        state.overlay_visible && state.overlay_corner == OverlayCorner::TopRight,
                    ),
                    ChromeHit::OverlayBottomLeft => (
                        "左下",
                        state.overlay_visible && state.overlay_corner == OverlayCorner::BottomLeft,
                    ),
                    _ => (
                        "右下",
                        state.overlay_visible && state.overlay_corner == OverlayCorner::BottomRight,
                    ),
                };
                paint_chrome_segment(hdc, &button, label, selected, hot, true, &palette);
            }
            ChromeHit::Fullscreen
            | ChromeHit::Minimize
            | ChromeHit::Maximize
            | ChromeHit::Close => {
                if hot {
                    let color = if hit == ChromeHit::Close {
                        palette.danger
                    } else {
                        palette.secondary_active
                    };
                    fill_chrome_rect(hdc, &button, color);
                }
                let glyph_color = if hot && hit == ChromeHit::Close {
                    palette.primary_foreground
                } else {
                    palette.foreground
                };
                let center_x = (button.left + button.right) / 2;
                let center_y = (button.top + button.bottom) / 2;
                match hit {
                    ChromeHit::Minimize => {
                        let glyph = RECT {
                            left: center_x - 5,
                            top: center_y,
                            right: center_x + 5,
                            bottom: center_y + 1,
                        };
                        fill_chrome_rect(hdc, &glyph, glyph_color);
                    }
                    ChromeHit::Maximize if zoomed => {
                        let back = RECT {
                            left: center_x - 2,
                            top: center_y - 5,
                            right: center_x + 5,
                            bottom: center_y + 2,
                        };
                        let front = RECT {
                            left: center_x - 5,
                            top: center_y - 1,
                            right: center_x + 2,
                            bottom: center_y + 6,
                        };
                        let _ = FrameRect(hdc, &back, glyph_brush);
                        fill_chrome_rect(
                            hdc,
                            &front,
                            if hot {
                                palette.secondary_active
                            } else {
                                palette.title_bar
                            },
                        );
                        let _ = FrameRect(hdc, &front, glyph_brush);
                    }
                    ChromeHit::Maximize => {
                        let glyph = RECT {
                            left: center_x - 5,
                            top: center_y - 5,
                            right: center_x + 5,
                            bottom: center_y + 5,
                        };
                        let _ = FrameRect(hdc, &glyph, glyph_brush);
                    }
                    ChromeHit::Fullscreen => {
                        let pen = CreatePen(PS_SOLID, 1, glyph_color);
                        let previous_pen = SelectObject(hdc, HGDIOBJ(pen.0));
                        if state.fullscreen {
                            // Exit fullscreen: four diagonal arrows pointing
                            // inward to the centre.
                            for (sx, sy) in [(-1, -1), (1, -1), (-1, 1), (1, 1)] {
                                let outer_x = center_x + sx * 6;
                                let outer_y = center_y + sy * 6;
                                let tip_x = center_x + sx * 2;
                                let tip_y = center_y + sy * 2;
                                let _ = MoveToEx(hdc, outer_x, outer_y, None);
                                let _ = LineTo(hdc, tip_x, tip_y);
                                let _ = MoveToEx(hdc, tip_x, tip_y, None);
                                let _ = LineTo(hdc, tip_x + sx * 3, tip_y);
                                let _ = MoveToEx(hdc, tip_x, tip_y, None);
                                let _ = LineTo(hdc, tip_x, tip_y + sy * 3);
                            }
                        } else {
                            // Enter fullscreen: corner brackets expanding
                            // outward.
                            for (sx, sy) in [(-1, -1), (1, -1), (-1, 1), (1, 1)] {
                                let corner_x = center_x + sx * 5;
                                let corner_y = center_y + sy * 5;
                                let _ = MoveToEx(hdc, corner_x, corner_y, None);
                                let _ = LineTo(hdc, corner_x - sx * 2, corner_y);
                                let _ = MoveToEx(hdc, corner_x, corner_y, None);
                                let _ = LineTo(hdc, corner_x, corner_y - sy * 2);
                            }
                        }
                        let _ = SelectObject(hdc, previous_pen);
                        let _ = DeleteObject(HGDIOBJ(pen.0));
                    }
                    ChromeHit::Close => {
                        let pen = CreatePen(PS_SOLID, 1, glyph_color);
                        let previous_pen = SelectObject(hdc, HGDIOBJ(pen.0));
                        let _ = MoveToEx(hdc, center_x - 4, center_y - 4, None);
                        let _ = LineTo(hdc, center_x + 4, center_y + 4);
                        let _ = MoveToEx(hdc, center_x + 4, center_y - 4, None);
                        let _ = LineTo(hdc, center_x - 4, center_y + 4);
                        let _ = SelectObject(hdc, previous_pen);
                        let _ = DeleteObject(HGDIOBJ(pen.0));
                    }
                    _ => {}
                }
            }
            ChromeHit::None => {}
        }
    }
    // Separate group members with a single pixel separator and outline each
    // ButtonGroup so adjacent segments read as one segmented control.
    let first_quality = (0..QUALITY_PRESET_COUNT).find(|index| flags.quality_visible[*index]);
    for (hit, button) in &controls {
        let hit = *hit;
        let group_member = matches!(
            hit,
            ChromeHit::Quality(_)
                | ChromeHit::ModeFocusBroadcast
                | ChromeHit::ModeGlobalBroadcast
                | ChromeHit::ReplaySoftware
                | ChromeHit::ReplayHardware
                | ChromeHit::OverlayHide
                | ChromeHit::OverlayTopLeft
                | ChromeHit::OverlayTopRight
                | ChromeHit::OverlayBottomLeft
                | ChromeHit::OverlayBottomRight
        );
        if !group_member {
            continue;
        }
        let group_first = matches!(hit, ChromeHit::Quality(index) if Some(index) == first_quality)
            || matches!(
                hit,
                ChromeHit::ModeFocusBroadcast | ChromeHit::ReplaySoftware | ChromeHit::OverlayHide
            );
        if group_first {
            stroke_chrome_rect(hdc, button, palette.input_border);
        } else {
            let separator = RECT {
                left: button.left,
                top: button.top + 1,
                right: button.left + 1,
                bottom: button.bottom - 1,
            };
            fill_chrome_rect(hdc, &separator, palette.input_border);
            let outline = RECT {
                left: button.left,
                top: button.top,
                right: button.right,
                bottom: button.bottom,
            };
            stroke_chrome_rect(hdc, &outline, palette.input_border);
        }
    }
    let _ = DeleteObject(glyph_brush);
    let _ = SelectObject(hdc, previous_font);
    let _ = EndPaint(hwnd, &paint);
}

unsafe extern "system" fn console_chrome_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let parent = GetParent(hwnd).unwrap_or_default();
    let pointer = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut ConsoleState;
    match message {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            if pointer.is_null() {
                let mut paint = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
            } else {
                paint_console_chrome(&*pointer, hwnd);
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            if pointer.is_null() {
                return LRESULT(HTTRANSPARENT as isize);
            }
            let (screen_x, screen_y) = lparam_point(lparam);
            let mut point = POINT {
                x: screen_x,
                y: screen_y,
            };
            let _ = ScreenToClient(hwnd, &mut point);
            let (x, y) = (point.x, point.y);
            let (width, _) = client_size(hwnd);
            let width = width as i32;
            if !IsZoomed(parent).as_bool()
                && !(*pointer).fullscreen
                && (x < WINDOW_RESIZE_BORDER
                    || x >= width - WINDOW_RESIZE_BORDER
                    || y < WINDOW_RESIZE_BORDER)
            {
                // The outer resize border wins over caption controls,
                // matching native Windows title bars.
                LRESULT(HTTRANSPARENT as isize)
            } else {
                LRESULT(HTCLIENT as isize)
            }
        }
        WM_MOUSEMOVE => {
            if !pointer.is_null() {
                let (x, y) = lparam_point(lparam);
                let (width, _) = client_size(hwnd);
                let hit = (*pointer).chrome_hit_at(width as i32, x, y);
                if (*pointer).chrome_hot != hit {
                    (*pointer).chrome_hot = hit;
                    let _ = InvalidateRect(hwnd, None, false);
                }
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if !pointer.is_null() && (*pointer).chrome_hot != ChromeHit::None {
                (*pointer).chrome_hot = ChromeHit::None;
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if !pointer.is_null() {
                let (x, y) = lparam_point(lparam);
                let (width, _) = client_size(hwnd);
                let hit = (*pointer).chrome_hit_at(width as i32, x, y);
                let command = match hit {
                    ChromeHit::Quality(index) => Some(ID_QUALITY_BASE + index),
                    ChromeHit::ModeFocusBroadcast => Some(ID_FOCUS_BROADCAST),
                    ChromeHit::ModeGlobalBroadcast => Some(ID_GLOBAL_MIRROR),
                    ChromeHit::ReplaySoftware => Some(ID_SINK_SOFTWARE),
                    ChromeHit::ReplayHardware => Some(ID_SINK_KM04),
                    ChromeHit::OverlayHide => Some(ID_OVERLAY_HIDE),
                    ChromeHit::OverlayTopLeft => Some(ID_OVERLAY_POS_TL),
                    ChromeHit::OverlayTopRight => Some(ID_OVERLAY_POS_TR),
                    ChromeHit::OverlayBottomLeft => Some(ID_OVERLAY_POS_BL),
                    ChromeHit::OverlayBottomRight => Some(ID_OVERLAY_POS_BR),
                    ChromeHit::Fullscreen => Some(ID_WINDOW_FULLSCREEN),
                    _ => None,
                };
                if let Some(command) = command {
                    let _ = PostMessageW(parent, WM_COMMAND, WPARAM(command), LPARAM(0));
                } else {
                    match hit {
                        ChromeHit::Minimize => {
                            let _ = ShowWindow(parent, SW_MINIMIZE);
                        }
                        ChromeHit::Maximize => {
                            if IsZoomed(parent).as_bool() {
                                let _ = ShowWindow(parent, SW_RESTORE);
                            } else {
                                let _ = ShowWindow(parent, SW_MAXIMIZE);
                            }
                        }
                        ChromeHit::Close => {
                            let _ = PostMessageW(parent, WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                        ChromeHit::None if !(*pointer).fullscreen => {
                            // Keep the bar pinned while DefWindowProc runs
                            // its blocking move/snap loop for the drag.
                            (*pointer).chrome_modal = true;
                            begin_chrome_drag(parent);
                            (*pointer).chrome_modal = false;
                            (*pointer).chrome_left_at = Some(Instant::now());
                        }
                        _ => {}
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            if !pointer.is_null() {
                let (x, y) = lparam_point(lparam);
                let (width, _) = client_size(hwnd);
                if (*pointer).chrome_hit_at(width as i32, x, y) == ChromeHit::None {
                    if (*pointer).fullscreen {
                        let _ = PostMessageW(
                            parent,
                            WM_COMMAND,
                            WPARAM(ID_WINDOW_FULLSCREEN),
                            LPARAM(0),
                        );
                    } else if IsZoomed(parent).as_bool() {
                        let _ = ShowWindow(parent, SW_RESTORE);
                    } else {
                        let _ = ShowWindow(parent, SW_MAXIMIZE);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => LRESULT(0),
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

unsafe extern "system" fn console_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ConsoleState;
    match message {
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            if !pointer.is_null() {
                drop(Box::from_raw(pointer));
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        // Frameless frame: keep the whole physical window as client area so
        // the native caption/menu bar disappear and video fills the window.
        WM_NCCALCSIZE => {
            if wparam.0 != 0 {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
        }
        WM_NCACTIVATE => LRESULT(1),
        WM_ERASEBKGND => LRESULT(1),
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam.0 as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT {
                x: WINDOW_MIN_WIDTH,
                y: WINDOW_MIN_HEIGHT,
            };
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut monitor_info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut monitor_info).as_bool() {
                info.ptMaxPosition = POINT {
                    x: monitor_info.rcWork.left - monitor_info.rcMonitor.left,
                    y: monitor_info.rcWork.top - monitor_info.rcMonitor.top,
                };
                info.ptMaxSize = POINT {
                    x: monitor_info.rcWork.right - monitor_info.rcWork.left,
                    y: monitor_info.rcWork.bottom - monitor_info.rcWork.top,
                };
            }
            LRESULT(0)
        }
        _ if pointer.is_null() => DefWindowProcW(hwnd, message, wparam, lparam),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut paint);
            let mut client = RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            fill_chrome_rect(hdc, &client, (*pointer).palette.window_border);
            let _ = EndPaint(hwnd, &paint);
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let (x, y) = lparam_point(lparam);
            let mut point = POINT { x, y };
            let _ = ScreenToClient(hwnd, &mut point);
            let (width, height) = client_size(hwnd);
            let width = width as i32;
            let height = height as i32;
            let maximized = IsZoomed(hwnd).as_bool() || (*pointer).fullscreen;
            if !maximized {
                let border = WINDOW_RESIZE_BORDER;
                let left = point.x < border;
                let right = point.x >= width - border;
                let top = point.y < border;
                let bottom = point.y >= height - border;
                if top && left {
                    return LRESULT(HTTOPLEFT as isize);
                }
                if top && right {
                    return LRESULT(HTTOPRIGHT as isize);
                }
                if bottom && left {
                    return LRESULT(HTBOTTOMLEFT as isize);
                }
                if bottom && right {
                    return LRESULT(HTBOTTOMRIGHT as isize);
                }
                if left {
                    return LRESULT(HTLEFT as isize);
                }
                if right {
                    return LRESULT(HTRIGHT as isize);
                }
                if top {
                    return LRESULT(HTTOP as isize);
                }
                if bottom {
                    return LRESULT(HTBOTTOM as isize);
                }
            }
            LRESULT(HTCLIENT as isize)
        }
        WM_CLOSE => {
            (*pointer).close();
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            (*pointer).hide_chrome_now();
            KillTimer(hwnd, TIMER_INPUT).ok();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_SIZE => {
            let minimized = wparam.0 == SIZE_MINIMIZED as usize;
            if !minimized && !(*pointer).fullscreen && !(*pointer).auto_fit_guard {
                // Any user-driven resize/maximize stops automatic proportional
                // fitting so the window never fights manual sizing.
                (*pointer).auto_fit_enabled = false;
            }
            (*pointer).minimized = minimized;
            if minimized {
                (*pointer).hide_chrome_now();
                (*pointer).set_renderers_active(false);
            } else {
                if !(*pointer).fullscreen {
                    (*pointer).show_chrome_now();
                }
                (*pointer).set_renderers_active(true);
                (*pointer).layout_tiles();
            }
            LRESULT(0)
        }
        WM_SHOWWINDOW => {
            if wparam.0 == 0 {
                (*pointer).hide_chrome_now();
                (*pointer).set_renderers_active(false);
            } else if !(*pointer).minimized {
                if !(*pointer).fullscreen {
                    (*pointer).show_chrome_now();
                }
                (*pointer).set_renderers_active(true);
                (*pointer).layout_tiles();
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xffff;
            (*pointer).command(id);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_INPUT => {
            (*pointer).drain_input();
            (*pointer).update_chrome_reveal();
            (*pointer).sync_ui_settings();
            if (*pointer).last_stats_refresh.elapsed() >= Duration::from_secs(1) {
                (*pointer).last_stats_refresh = Instant::now();
                (*pointer).refresh_all_tile_stats();
            }
            LRESULT(0)
        }
        WM_INPUT => {
            (*pointer).handle_raw_input(lparam);
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        WM_KILLFOCUS => {
            (*pointer).release_mouse_buttons();
            (*pointer).sync_input_capture();
            LRESULT(0)
        }
        WM_SETFOCUS => {
            (*pointer).sync_input_capture();
            LRESULT(0)
        }
        WM_ACTIVATEAPP if wparam.0 == 0 => {
            if (*pointer).fullscreen {
                (*pointer).chrome_visible = false;
                (*pointer).chrome_hot = ChromeHit::None;
                (*pointer).chrome_left_at = None;
            }
            (*pointer).release_mouse_buttons();
            (*pointer).sync_input_capture();
            LRESULT(0)
        }
        WM_APP_BACKEND => {
            (*pointer).drain_backend();
            LRESULT(0)
        }
        WM_APP_FOCUS_TILE => {
            let id = wparam.0;
            if let Some(slot) = (*pointer).by_control_id.get(&id).copied() {
                (*pointer).focus_tile(slot);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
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
fn overlay_line_count(text: &str) -> usize {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .count()
        .max(1)
}

fn overlay_alpha(percent: u8) -> u8 {
    let percent = u32::from(percent.min(100));
    ((percent * 255 + 50) / 100) as u8
}

fn overlay_panel_size(rows: usize) -> (i32, i32) {
    let rows = rows.max(1) as i32;
    (
        OVERLAY_PANEL_WIDTH,
        OVERLAY_PADDING_Y * 2 + rows * OVERLAY_LINE_HEIGHT,
    )
}

fn tile_placeholder_text(label: &str, note: &str, fields: OverlayFields) -> String {
    let mut lines = Vec::with_capacity(2);
    if fields.name {
        lines.push(format!("名称: {label}"));
    }
    lines.push(format!("状态: {note}"));
    lines.join("\r\n")
}

fn replay_status_text(status: Option<&SinkStatus>) -> String {
    let Some(status) = status else {
        return "检测中".into();
    };
    let mut text = match status.active {
        Some(hive_protocol::sink::SinkKind::Software) => "软件重放".to_owned(),
        Some(hive_protocol::sink::SinkKind::Km04) => "KM04 硬件".to_owned(),
        None if status.hardware_present => "KM04 硬件（待机）".to_owned(),
        None => "未检测到 KM04".to_owned(),
    };
    if status.fallback_active {
        text.push_str(" · 软件回退");
    }
    if status.faulted {
        text.push_str(" · 故障锁定");
    }
    if status.error_count > 0 {
        text.push_str(&format!(" · 错误 {}", status.error_count));
    }
    text
}

fn tile_status_text(
    info: &SessionInfo,
    status: Option<&SinkStatus>,
    stats: Option<&VideoMetrics>,
    fields: OverlayFields,
) -> String {
    let measured = stats.is_some_and(|stats| stats.measured);
    let fps = match stats {
        Some(stats) if measured => stats.fps,
        _ => info.fps,
    };
    let fps_text = if measured && fps != info.fps {
        format!("{fps}/{} fps", info.fps)
    } else {
        format!("{fps} fps")
    };
    let latency_text = match stats.and_then(|stats| stats.latency_ms) {
        Some(ms) if measured => format!("{ms} ms"),
        _ => "-- ms".to_owned(),
    };
    let bitrate_text = match stats {
        Some(stats) if measured => format!("{:.1} Mbit/s", f64::from(stats.kbps) / 1000.0),
        _ => "-- Mbit/s".to_owned(),
    };
    let values = [
        info.label.clone(),
        format!("{}×{}", info.width, info.height),
        "H.264".to_owned(),
        fps_text,
        latency_text,
        bitrate_text,
        replay_status_text(status),
    ];
    let mut lines = Vec::with_capacity(OVERLAY_FIELD_COUNT);
    for index in 0..OVERLAY_FIELD_COUNT {
        if fields.enabled(index) {
            lines.push(format!(
                "{}: {}",
                OVERLAY_FIELD_LABELS[index], values[index]
            ));
        }
    }
    lines.join("\r\n")
}

unsafe extern "system" fn tile_status_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut paint);
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            let parent = GetParent(hwnd).unwrap_or_default();
            let pointer = GetWindowLongPtrW(parent, GWLP_USERDATA) as *const ConsoleState;
            let palette = if pointer.is_null() {
                ConsolePalette::fallback_dark()
            } else {
                (*pointer).palette
            };
            // Black is the layered color key. The actual card background is
            // drawn by the sibling status_bg window with adjustable alpha, so
            // only the crisp border and full-opacity text live in this layer.
            let key_brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
            let _ = FillRect(hdc, &rect, key_brush);
            stroke_chrome_rect(hdc, &rect, palette.input_border);
            let previous_font = SelectObject(hdc, GetStockObject(DEFAULT_GUI_FONT));
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, palette.popover_foreground);
            let format = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
            let text = window_text(hwnd);
            let mut line_top = rect.top + OVERLAY_PADDING_Y;
            for line in text.lines().filter(|line| !line.trim().is_empty()) {
                let mut line_rect = RECT {
                    left: rect.left + OVERLAY_PADDING_X,
                    top: line_top,
                    right: (rect.right - OVERLAY_PADDING_X).max(rect.left + OVERLAY_PADDING_X),
                    bottom: line_top + OVERLAY_LINE_HEIGHT,
                };
                let mut wide: Vec<u16> = line.encode_utf16().collect();
                if !wide.is_empty() {
                    let _ = DrawTextW(hdc, &mut wide, &mut line_rect, format);
                }
                line_top += OVERLAY_LINE_HEIGHT;
            }
            let _ = SelectObject(hdc, previous_font);
            let _ = EndPaint(hwnd, &paint);
            LRESULT(0)
        }
        WM_SETTEXT => {
            let result = DefWindowProcW(hwnd, message, wparam, lparam);
            let _ = InvalidateRect(hwnd, None, true);
            result
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

unsafe extern "system" fn tile_status_bg_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut paint);
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            let parent = GetParent(hwnd).unwrap_or_default();
            let pointer = GetWindowLongPtrW(parent, GWLP_USERDATA) as *const ConsoleState;
            let palette = if pointer.is_null() {
                ConsolePalette::fallback_dark()
            } else {
                (*pointer).palette
            };
            fill_chrome_rect(hdc, &rect, palette.popover);
            let _ = EndPaint(hwnd, &paint);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}
unsafe extern "system" fn tile_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let parent = GetParent(hwnd).unwrap_or_default();
    let pointer = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut ConsoleState;
    if !pointer.is_null() {
        match message {
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut paint);
                let state = &*pointer;
                if let Some(tile) = state.tiles.values().find(|tile| tile.hwnd == hwnd) {
                    if tile.session.is_none() {
                        let mut rect = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rect);
                        fill_chrome_rect(hdc, &rect, state.palette.background);
                        let note = tile.placeholder.as_deref().unwrap_or("等待连接");
                        let mut text: Vec<u16> = format!("{} · {}", tile.label, note)
                            .encode_utf16()
                            .collect();
                        let previous_font = SelectObject(hdc, GetStockObject(DEFAULT_GUI_FONT));
                        let _ = SetBkMode(hdc, TRANSPARENT);
                        let _ = SetTextColor(hdc, state.palette.muted_foreground);
                        let format =
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
                        let _ = DrawTextW(hdc, &mut text, &mut rect, format);
                        let _ = SelectObject(hdc, previous_font);
                    }
                }
                let _ = EndPaint(hwnd, &paint);
                return LRESULT(0);
            }
            WM_NCHITTEST => {
                let parent = GetParent(hwnd).unwrap_or_default();
                let (screen_x, screen_y) = lparam_point(lparam);
                let mut point = POINT {
                    x: screen_x,
                    y: screen_y,
                };
                let _ = ScreenToClient(parent, &mut point);
                let (width, height) = client_size(parent);
                let width = width as i32;
                let height = height as i32;
                let border = !IsZoomed(parent).as_bool()
                    && !(*pointer).fullscreen
                    && (point.x < WINDOW_RESIZE_BORDER
                        || point.x >= width - WINDOW_RESIZE_BORDER
                        || point.y < WINDOW_RESIZE_BORDER
                        || point.y >= height - WINDOW_RESIZE_BORDER);
                return if border {
                    // Let the console parent perform resize hit-testing or
                    // return HTCAPTION for dragging the revealed title bar.
                    LRESULT(HTTRANSPARENT as isize)
                } else {
                    DefWindowProcW(hwnd, message, wparam, lparam)
                };
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
            | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL | WM_CAPTURECHANGED => {
                (*pointer).on_tile_mouse(hwnd, message, wparam, lparam);
                if matches!(message, WM_XBUTTONDOWN | WM_XBUTTONUP) {
                    return LRESULT(1);
                }
                return LRESULT(0);
            }
            _ => {}
        }
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}

fn tile_content_top_for(fullscreen: bool) -> i32 {
    if fullscreen {
        0
    } else {
        TITLE_BAR_HEIGHT
    }
}

/// Chooses the largest content area fitting the monitor work area (86%),
/// respecting the normal-mode title bar height and the native pixel grid of
/// the remote displays / current multi-tile layout.
fn fit_content_size(
    work_w: f64,
    work_h: f64,
    native_w: f64,
    native_h: f64,
    aspect: f64,
    title_height: f64,
) -> (f64, f64) {
    let max_content_w = (work_w * 0.86).max(1.0);
    let max_content_h = ((work_h * 0.86) - title_height).max(1.0);
    let cap_w = max_content_w.min(native_w).max(1.0);
    let cap_h = max_content_h.min(native_h).max(1.0);
    if cap_w / aspect <= cap_h {
        (cap_w, cap_w / aspect)
    } else {
        (cap_h * aspect, cap_h)
    }
}

/// Computes the target content aspect ratio and native pixel cap for the
/// visible slots. `slots` entries are `((remote_width, remote_height),
/// fraction_of_window_width, fraction_of_window_height)`.
fn target_layout_from_slots(slots: &[((u32, u32), f64, f64)]) -> Option<((f64, f64), f64)> {
    let mut weighted_aspect = 0.0;
    let mut weight_sum = 0.0;
    let mut cap_w = f64::INFINITY;
    let mut cap_h = f64::INFINITY;
    for ((width, height), frac_w, frac_h) in slots {
        if *frac_w <= 0.0 || *frac_h <= 0.0 {
            continue;
        }
        let width = f64::from((*width).max(1));
        let height = f64::from((*height).max(1));
        let remote_aspect = width / height;
        let weight = frac_w * frac_h;
        weighted_aspect += (remote_aspect * frac_h / frac_w) * weight;
        weight_sum += weight;
        cap_w = cap_w.min(width / frac_w);
        cap_h = cap_h.min(height / frac_h);
    }
    if weight_sum <= 0.0 || !cap_w.is_finite() || !cap_h.is_finite() {
        return None;
    }
    let aspect = (weighted_aspect / weight_sum).clamp(0.4, 4.0);
    Some(((cap_w, cap_h), aspect))
}

fn inset_rect(rect: RECT, inset: i32) -> RECT {
    let left = rect.left + inset;
    let top = rect.top + inset;
    let right = (rect.right - inset).max(left + 1);
    let bottom = (rect.bottom - inset).max(top + 1);
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

fn layout_slot_rects(layout: Layout, width: i32, height: i32) -> Vec<RECT> {
    let width = width.max(1);
    let height = height.max(1);
    let rect = |left: i32, top: i32, right: i32, bottom: i32| RECT {
        left,
        top,
        right,
        bottom,
    };
    let grid = |cols: i32, rows: i32| -> Vec<RECT> {
        let mut rects = Vec::with_capacity((cols * rows) as usize);
        for row in 0..rows {
            for col in 0..cols {
                rects.push(rect(
                    width * col / cols,
                    height * row / rows,
                    width * (col + 1) / cols,
                    height * (row + 1) / rows,
                ));
            }
        }
        rects
    };
    match layout {
        Layout::One => vec![rect(0, 0, width, height)],
        Layout::Two => vec![
            rect(0, 0, width / 2, height),
            rect(width / 2, 0, width, height),
        ],
        Layout::ThreeLeft => vec![
            rect(0, 0, width / 2, height),
            rect(width / 2, 0, width, height / 2),
            rect(width / 2, height / 2, width, height),
        ],
        Layout::ThreeRight => vec![
            rect(0, 0, width / 2, height / 2),
            rect(0, height / 2, width / 2, height),
            rect(width / 2, 0, width, height),
        ],
        Layout::Four => grid(2, 2),
        Layout::FourLeft => {
            let split = width * 2 / 3;
            vec![
                rect(0, 0, split, height),
                rect(split, 0, width, height / 3),
                rect(split, height / 3, width, height * 2 / 3),
                rect(split, height * 2 / 3, width, height),
            ]
        }
        Layout::FourRight => {
            let split = width / 3;
            vec![
                rect(0, 0, split, height / 3),
                rect(0, height / 3, split, height * 2 / 3),
                rect(0, height * 2 / 3, split, height),
                rect(split, 0, width, height),
            ]
        }
        Layout::SixWide => grid(3, 2),
        Layout::SixTall => grid(2, 3),
        Layout::Eight => grid(4, 2),
        Layout::Nine => grid(3, 3),
    }
}

unsafe extern "system" fn disconnect_notice_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // Explicitly report click-through and non-activation even if a future
        // style regression would otherwise let this popup consume input.
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut paint);
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            let brush = CreateSolidBrush(COLORREF(0x002a_2321));
            let _ = FillRect(hdc, &rect, brush);
            let _ = DeleteObject(brush);
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, COLORREF(0x00ff_ffff));
            let mut text: Vec<u16> = window_text(hwnd).encode_utf16().collect();
            let mut text_rect = rect;
            text_rect.left += 12;
            text_rect.right -= 12;
            let format = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
            let _ = DrawTextW(hdc, &mut text, &mut text_rect, format);
            let _ = EndPaint(hwnd, &paint);
            LRESULT(0)
        }
        WM_TIMER => {
            let _ = KillTimer(hwnd, 1);
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut rect = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rect);
    }
    (
        (rect.right - rect.left).max(1) as u32,
        (rect.bottom - rect.top).max(1) as u32,
    )
}

/// Remove the centered waiting/error text before the D3D swapchain takes over.
fn clear_tile_placeholder(hwnd: HWND) {
    unsafe {
        let hdc = GetDC(hwnd);
        if !hdc.0.is_null() {
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
            let _ = FillRect(hdc, &rect, brush);
            let _ = ReleaseDC(hwnd, hdc);
        }
    }
}

fn move_child(hwnd: HWND, x: i32, y: i32, width: i32, height: i32) {
    unsafe {
        let _ = MoveWindow(hwnd, x, y, width.max(1), height.max(1), true);
    }
}

/// Keeps the metrics overlay above its video tile. Creating or presenting a
/// D3D11 swapchain can leave the video child above an ordinary GDI sibling,
/// which made the bar visible only until the first video frame arrived.
fn raise_child(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// Screen-space rectangle actually occupied by the letterboxed video picture.
/// Mouse coordinates must map to this rectangle, not to the full child window.
fn tile_input_rect(tile: &Tile) -> CaptureRect {
    let Some(info) = tile.info.as_ref() else {
        return CaptureRect::new(0, 0, 1, 1);
    };
    let client = client_size(tile.hwnd);
    let video = (info.width.max(1), info.height.max(1));
    let fitted = hive_media::renderer::fit(client, video);
    let mut origin = POINT::default();
    unsafe {
        let _ = ClientToScreen(tile.hwnd, &mut origin);
    }
    CaptureRect::new(
        origin.x + fitted.left,
        origin.y + fitted.top,
        origin.x + fitted.right,
        origin.y + fitted.bottom,
    )
}

/// Maps a tile client point into the uulan-style 0..65535 letterboxed video space.
fn tile_point(hwnd: HWND, video: (u32, u32), lparam: LPARAM) -> (u16, u16) {
    let client = client_size(hwnd);
    let fitted = hive_media::renderer::fit(client, (video.0.max(1), video.1.max(1)));
    let width = (fitted.right - fitted.left - 1).max(1) as i64;
    let height = (fitted.bottom - fitted.top - 1).max(1) as i64;
    let x = (lparam.0 & 0xffff) as u16 as i16 as i64;
    let y = ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i64;
    let nx = ((x - i64::from(fitted.left)) * 65535 / width).clamp(0, 65535);
    let ny = ((y - i64::from(fitted.top)) * 65535 / height).clamp(0, 65535);
    (nx as u16, ny as u16)
}

fn mouse_button_bit(button: hive_protocol::input::MouseButton) -> u8 {
    match button {
        hive_protocol::input::MouseButton::Left => 1,
        hive_protocol::input::MouseButton::Right => 2,
        hive_protocol::input::MouseButton::Middle => 4,
        hive_protocol::input::MouseButton::X1 => 8,
        hive_protocol::input::MouseButton::X2 => 16,
    }
}

fn mode_name(mode: InputMode) -> &'static str {
    match mode {
        InputMode::FocusSingle => "聚焦单机",
        InputMode::FocusBroadcast => "聚焦广播",
        InputMode::GlobalBroadcast => "全局广播",
        InputMode::Targeted => "指定目标",
        InputMode::Paused => "暂停",
    }
}

#[cfg(test)]
mod chrome_tests {
    use super::*;
    use hive_protocol::video::VideoProfile;

    #[test]
    fn chrome_hit_test_covers_controls_caption_buttons_and_drag_area() {
        let flags = ChromeControlFlags {
            mode_group: true,
            replay_group: true,
            ..Default::default()
        };
        for width in [WINDOW_MIN_WIDTH, 1280, 2560] {
            let controls = chrome_controls(width, flags);
            for (hit, rect) in &controls {
                let center_x = (rect.left + rect.right) / 2;
                let center_y = (rect.top + rect.bottom) / 2;
                assert_eq!(
                    chrome_hit_test(width, flags, center_x, center_y),
                    *hit,
                    "{hit:?} at {center_x},{center_y}"
                );
            }
            // Left controls must not collide with the right caption buttons
            // at the minimum window width.
            let min_left = chrome_controls(width, ChromeControlFlags::default());
            let overlay_right = min_left
                .iter()
                .filter(|(hit, _)| {
                    matches!(
                        hit,
                        ChromeHit::Quality(_)
                            | ChromeHit::ModeFocusBroadcast
                            | ChromeHit::ModeGlobalBroadcast
                            | ChromeHit::ReplaySoftware
                            | ChromeHit::ReplayHardware
                            | ChromeHit::OverlayHide
                            | ChromeHit::OverlayTopLeft
                            | ChromeHit::OverlayTopRight
                            | ChromeHit::OverlayBottomLeft
                            | ChromeHit::OverlayBottomRight
                    )
                })
                .map(|(_, rect)| rect.right)
                .max()
                .unwrap();
            let caption_left = controls
                .iter()
                .filter(|(hit, _)| {
                    matches!(
                        hit,
                        ChromeHit::Close
                            | ChromeHit::Maximize
                            | ChromeHit::Minimize
                            | ChromeHit::Fullscreen
                    )
                })
                .map(|(_, rect)| rect.left)
                .min()
                .unwrap();
            assert!(
                overlay_right <= caption_left,
                "title controls overlap caption buttons at width {width}: {overlay_right} > {caption_left}"
            );
            // Caption buttons from left to right: fullscreen, minimize,
            // maximize, close.
            let mut caption: Vec<(ChromeHit, RECT)> = controls
                .iter()
                .filter(|(hit, _)| {
                    matches!(
                        hit,
                        ChromeHit::Close
                            | ChromeHit::Maximize
                            | ChromeHit::Minimize
                            | ChromeHit::Fullscreen
                    )
                })
                .cloned()
                .collect();
            caption.sort_by_key(|(_, rect)| rect.left);
            assert_eq!(
                caption.iter().map(|(hit, _)| *hit).collect::<Vec<_>>(),
                vec![
                    ChromeHit::Fullscreen,
                    ChromeHit::Minimize,
                    ChromeHit::Maximize,
                    ChromeHit::Close
                ]
            );
            assert_eq!(
                chrome_hit_test(width, flags, 48, TITLE_BAR_HEIGHT / 2),
                ChromeHit::None
            );
            assert_eq!(
                chrome_hit_test(width, flags, 48, TITLE_BAR_HEIGHT),
                ChromeHit::None
            );
        }
        let minimal = chrome_controls(WINDOW_MIN_WIDTH, ChromeControlFlags::default());
        assert!(!minimal.iter().any(|(hit, _)| matches!(
            hit,
            ChromeHit::ModeFocusBroadcast
                | ChromeHit::ModeGlobalBroadcast
                | ChromeHit::ReplaySoftware
                | ChromeHit::ReplayHardware
        )));
    }

    #[test]
    fn overlay_fields_default_enabled_and_toggle_individually() {
        let mut fields = OverlayFields::default();
        assert_eq!(fields.count(), OVERLAY_FIELD_COUNT);
        for index in 0..OVERLAY_FIELD_COUNT {
            fields.set(index, false);
            assert!(!fields.enabled(index));
            assert_eq!(fields.count(), OVERLAY_FIELD_COUNT - 1);
            fields.set(index, true);
            assert!(fields.enabled(index));
        }
        assert_eq!(fields.count(), OVERLAY_FIELD_COUNT);
        assert_eq!(overlay_panel_size(0), overlay_panel_size(1));
        assert!(overlay_panel_size(7).1 > overlay_panel_size(3).1);
        assert_eq!(overlay_alpha(0), 0);
        assert_eq!(overlay_alpha(100), 255);
        assert!((overlay_alpha(65) as i32 - 166).abs() <= 1);
    }

    #[test]
    fn console_palette_tracks_shared_themes_json() {
        let dark = console_palette(true);
        assert_eq!(dark.title_bar, COLORREF(0x004d_413b)); // #3b414d
        assert_eq!(dark.popover, COLORREF(0x003e_342f)); // #2f343e
        let light = console_palette(false);
        assert_eq!(light.title_bar, COLORREF(0x00dd_dcdc)); // #dcdcdd
        assert_eq!(light.foreground, COLORREF(0x0029_2524)); // #242529
        assert_ne!(dark.title_bar, light.title_bar);
    }

    #[test]
    fn quality_presets_map_to_five_fixed_profiles_and_can_be_hidden_or_disabled() {
        let settings = QualitySettings::default();
        let supported = [true; QUALITY_PRESET_COUNT];
        assert_eq!(QUALITY_PRESET_COUNT, 5);
        assert_eq!(default_quality_index(&settings, &supported), 2);
        assert_eq!(quality_name(0), "性能");
        assert_eq!(quality_name(1), "流畅");
        assert_eq!(quality_name(2), "标准");
        assert_eq!(quality_name(3), "高清");
        assert_eq!(quality_name(4), "超高清");
        assert_eq!(quality_profile(0), VideoProfile::performance());
        assert_eq!(quality_profile(1), VideoProfile::grid4_smooth());
        assert_eq!(quality_profile(2), VideoProfile::standard());
        assert_eq!(quality_profile(3), VideoProfile::high());
        assert_eq!(quality_profile(4), VideoProfile::ultra());

        let mut hidden = settings;
        hidden.visible[2] = false;
        assert_eq!(default_quality_index(&hidden, &supported), 3);
        hidden.visible[3] = false;
        assert_eq!(default_quality_index(&hidden, &supported), 1);
        hidden.visible = [false; QUALITY_PRESET_COUNT];
        assert_eq!(default_quality_index(&hidden, &supported), 2);

        // Unsupported tiers remain visible but disabled in the ButtonGroup.
        assert_eq!(
            default_quality_index(&settings, &[true, true, false, false, false]),
            1
        );

        let flags = ChromeControlFlags {
            quality_visible: [true, false, true, false, true],
            quality_enabled: [true, true, true, true, false],
            ..Default::default()
        };
        let controls = chrome_controls(WINDOW_MIN_WIDTH, flags);
        let quality: Vec<usize> = controls
            .iter()
            .filter_map(|(hit, _)| match hit {
                ChromeHit::Quality(index) => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(quality, vec![0, 2, 4]);
        for (hit, rect) in controls
            .iter()
            .filter(|(hit, _)| matches!(hit, ChromeHit::Quality(_)))
        {
            let center_x = (rect.left + rect.right) / 2;
            let center_y = (rect.top + rect.bottom) / 2;
            assert_eq!(
                chrome_hit_test(WINDOW_MIN_WIDTH, flags, center_x, center_y),
                *hit
            );
        }
    }

    #[test]
    fn auto_fit_layout_respects_title_bar_and_multi_slot_aspect() {
        assert_eq!(tile_content_top_for(false), TITLE_BAR_HEIGHT);
        assert_eq!(tile_content_top_for(true), 0);

        let single = target_layout_from_slots(&[((1920, 1080), 1.0, 1.0)]).unwrap();
        assert!((single.1 - 16.0 / 9.0).abs() < 1e-9);
        assert_eq!(single.0, (1920.0, 1080.0));

        // Two 16:9 displays side by side need a 32:9 window.
        let side_by_side =
            target_layout_from_slots(&[((1920, 1080), 0.5, 1.0), ((1920, 1080), 0.5, 1.0)])
                .unwrap();
        assert!((side_by_side.1 - 32.0 / 9.0).abs() < 1e-9);
        assert_eq!(side_by_side.0, (3840.0, 1080.0));

        // Four 16:9 tiles in a 2x2 grid keep a 16:9 window.
        let grid = target_layout_from_slots(&[
            ((1920, 1080), 0.5, 0.5),
            ((1920, 1080), 0.5, 0.5),
            ((1920, 1080), 0.5, 0.5),
            ((1920, 1080), 0.5, 0.5),
        ])
        .unwrap();
        assert!((grid.1 - 16.0 / 9.0).abs() < 1e-9);
        assert_eq!(grid.0, (3840.0, 2160.0));

        // Title bar height is excluded from the content area when fitting a
        // normal (non-fullscreen) window into 86% of a 1920x1080 work area.
        let (content_w, content_h) = fit_content_size(
            1920.0,
            1080.0,
            1920.0,
            1080.0,
            16.0 / 9.0,
            f64::from(TITLE_BAR_HEIGHT),
        );
        assert!((content_w / content_h - 16.0 / 9.0).abs() < 1e-9);
        assert!(content_h + f64::from(TITLE_BAR_HEIGHT) <= 1080.0 * 0.86 + 0.5);
        assert!(content_h < 1080.0 * 0.86);
    }
}

#[cfg(test)]
mod status_badge_tests {
    use super::*;
    use hive_protocol::sink::SinkKind;
    use hive_protocol::AgentId;

    fn session_info(label: &str, width: u32, height: u32, fps: u32) -> SessionInfo {
        SessionInfo {
            session: SessionId::new(),
            agent: AgentId::new(),
            label: label.to_owned(),
            width,
            height,
            fps,
            max_kbps: 3_000,
            stream_generation: 0,
        }
    }

    #[test]
    fn tile_status_badge_shows_stream_metrics_one_field_per_line() {
        let info = session_info("PC-01", 1774, 996, 30);
        let fields = OverlayFields::default();
        let pending = tile_status_text(&info, None, None, fields);
        let lines: Vec<&str> = pending.lines().collect();
        assert_eq!(lines.len(), OVERLAY_FIELD_COUNT);
        assert_eq!(lines[0], "名称: PC-01");
        assert_eq!(lines[1], "分辨率: 1774×996");
        assert_eq!(lines[2], "编码: H.264");
        assert_eq!(lines[3], "FPS: 30 fps");
        assert_eq!(lines[4], "延迟: -- ms");
        assert_eq!(lines[5], "码率: -- Mbit/s");
        assert!(lines[6].starts_with("重放: "));

        let stats = VideoMetrics {
            measured: true,
            fps: 30,
            kbps: 2_300,
            latency_ms: Some(50),
            ..Default::default()
        };
        let text = tile_status_text(&info, None, Some(&stats), fields);
        assert!(text.contains("FPS: 30 fps"));
        assert!(text.contains("延迟: 50 ms"));
        assert!(text.contains("码率: 2.3 Mbit/s"));

        let no_latency = VideoMetrics {
            measured: true,
            fps: 24,
            kbps: 900,
            latency_ms: None,
            ..Default::default()
        };
        let text = tile_status_text(&info, None, Some(&no_latency), fields);
        assert!(text.contains("FPS: 24/30 fps"));
        assert!(text.contains("延迟: -- ms"));
        assert!(text.contains("码率: 0.9 Mbit/s"));

        // Individual field visibility: only name and fps remain.
        let mut selected = OverlayFields::default();
        selected.set(1, false);
        selected.set(2, false);
        selected.set(4, false);
        selected.set(5, false);
        selected.set(6, false);
        let text = tile_status_text(&info, None, Some(&stats), selected);
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("名称: PC-01"));
        assert!(text.contains("FPS: 30 fps"));
        assert!(!text.contains("分辨率"));
        assert!(!text.contains("延迟"));
    }

    #[test]
    fn tile_status_badge_reports_errors_fallback_and_missing_hardware() {
        let info = session_info("PC-02", 1920, 1080, 30);
        let fields = OverlayFields::default();
        let failed = SinkStatus {
            desired: SinkSelection::Km04,
            active: Some(SinkKind::Km04),
            hardware_present: true,
            fallback_active: false,
            faulted: true,
            error_count: 3,
        };
        let text = tile_status_text(&info, Some(&failed), None, fields);
        assert!(text.contains("重放: KM04 硬件"));
        assert!(text.contains("故障锁定"));
        assert!(text.contains("错误 3"));

        let fallback = SinkStatus {
            desired: SinkSelection::Km04WithSoftwareFallback,
            active: Some(SinkKind::Software),
            hardware_present: true,
            fallback_active: true,
            faulted: false,
            error_count: 1,
        };
        let text = tile_status_text(&info, Some(&fallback), None, fields);
        assert!(text.contains("软件回退"));
        assert!(text.contains("软件重放"));

        let missing = SinkStatus {
            desired: SinkSelection::Km04,
            active: None,
            hardware_present: false,
            fallback_active: false,
            faulted: false,
            error_count: 0,
        };
        assert!(tile_status_text(&info, Some(&missing), None, fields).contains("未检测到 KM04"));
    }
}
