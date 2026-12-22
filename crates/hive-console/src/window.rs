use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hive_input::{CaptureMode, CaptureRect, HostHotkey, HostInputCapture, HostInputEvent};
use hive_protocol::input::InputEvent;
use hive_protocol::sink::{SinkSelection, SinkStatus};
use hive_protocol::video::VideoProfile;
use hive_protocol::{AgentId, SessionId};
use hive_session::gate::InputMode;
use hive_session::policy::{GroupId, Layout, TargetSelector};
use hive_transport::client::normalize_agent_address;
use hive_transport::host::MouseRoute;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetDC, GetStockObject, GetSysColorBrush, InvalidateRect, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, BLACK_BRUSH, COLOR_WINDOW, DEFAULT_GUI_FONT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, HBRUSH, HGDIOBJ, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetCapture, ReleaseCapture, SetCapture, SetFocus,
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
const CONNECT_DIALOG_CLASS: windows::core::PCWSTR = w!("HiveControlConnectDialog");
const STATUS_CLASS: windows::core::PCWSTR = w!("HiveControlTileStatus");
const NOTICE_CLASS: windows::core::PCWSTR = w!("HiveControlDisconnectNotice");
const STATUS_BACKGROUND_KEY: COLORREF = COLORREF(0);
const STATUS_SHADOW_COLOR: COLORREF = COLORREF(0x0020_2020);
const WM_APP_BACKEND: u32 = WM_APP + 1;
const WM_APP_FOCUS_TILE: u32 = WM_APP + 2;
const WM_APP_CONNECT_SUBMIT: u32 = WM_APP + 3;
const WM_APP_CONNECT_DIALOG_CLOSED: u32 = WM_APP + 4;
const TIMER_INPUT: usize = 1;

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
const ID_VIDEO_AUTO: usize = 6101;
const ID_VIDEO_NATIVE: usize = 6102;
const ID_VIDEO_QHD: usize = 6103;
const ID_VIDEO_FHD: usize = 6104;
const ID_VIDEO_HD: usize = 6105;
const ID_VIDEO_PREVIEW: usize = 6106;
const ID_VIDEO_SMOOTH: usize = 6107;
const ID_FORCE_TAKEOVER: usize = 7001;
const ID_CONNECT_AGENT: usize = 7002;

const ID_CONNECT_ADDRESS_EDIT: i32 = 8001;
const ID_CONNECT_PASSWORD_EDIT: i32 = 8002;

struct Tile {
    label: String,
    session: Option<SessionId>,
    info: Option<SessionInfo>,
    placeholder: Option<String>,
    stream_generation: u64,
    hwnd: HWND,
    status_hwnd: HWND,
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
    last_error: Option<String>,
    sink_status: HashMap<SessionId, SinkStatus>,
    last_stats_refresh: Instant,
    groups: Vec<GroupInfo>,
    current_group: Option<GroupId>,
    alignment_pending: bool,
    alignment_notice: Option<String>,
    occupied_request: Option<ConnectRequest>,
    connect_dialog: Option<HWND>,
    video_profile_override: Option<VideoProfile>,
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

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            WINDOW_CLASS,
            &HSTRING::from(initial_title.as_str()),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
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

    install_menu(hwnd)?;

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
        occupied_request: None,
        connect_dialog: None,
        video_profile_override: None,
        relative_mouse: false,
        mouse_buttons: 0,
        captured_tile: None,
        last_pointer: None,
        minimized: false,
    });
    unsafe {
        let state_ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        (*state_ptr).create_notice_window();
        (*state_ptr).refresh_quality_menu();
        if let Some(launch) = initial {
            (*state_ptr).initialize_launch(launch);
        }
        let _ = PostMessageW(hwnd, WM_APP_BACKEND, WPARAM(0), LPARAM(0));
        SetTimer(hwnd, TIMER_INPUT, 5, None);
        let _ = ShowWindow(hwnd, SW_SHOW);
    }

    let mut message = MSG::default();
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ConsoleState;
            let dialog_handled = !state.is_null()
                && (*state)
                    .connect_dialog
                    .is_some_and(|dialog| IsDialogMessageW(dialog, &message).as_bool());
            if !dialog_handled {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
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
        let dialog = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(connect_dialog_wndproc),
            hInstance: hinst,
            hCursor: arrow,
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: CONNECT_DIALOG_CLASS,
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
        let notice = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(disconnect_notice_wndproc),
            hInstance: hinst,
            hCursor: arrow,
            hbrBackground: brush,
            lpszClassName: NOTICE_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&console) != 0
            && RegisterClassExW(&tile) != 0
            && RegisterClassExW(&dialog) != 0
            && RegisterClassExW(&status) != 0
            && RegisterClassExW(&notice) != 0
    });
    if registered {
        Ok(())
    } else {
        anyhow::bail!("RegisterClassExW failed")
    }
}

fn install_menu(hwnd: HWND) -> Result<()> {
    unsafe {
        let menu = CreateMenu().context("create console menu")?;
        let layout = CreatePopupMenu()?;
        let policy = CreatePopupMenu()?;
        let view = CreatePopupMenu()?;
        let replay = CreatePopupMenu()?;
        let groups = CreatePopupMenu()?;
        let resolution = CreatePopupMenu()?;
        let quality = CreatePopupMenu()?;
        let connection = CreatePopupMenu()?;
        for (id, label) in [
            (ID_LAYOUT_ONE, "单屏"),
            (ID_LAYOUT_TWO, "1:1 左右双屏"),
            (ID_LAYOUT_THREE_LEFT, "1:[1/1] 左大右双"),
            (ID_LAYOUT_THREE_RIGHT, "[1/1]:1 左双右大"),
            (ID_LAYOUT_FOUR, "田字格 2×2"),
            (ID_LAYOUT_FOUR_LEFT, "1:[1/1/1] 左大右三"),
            (ID_LAYOUT_FOUR_RIGHT, "[1/1/1]:1 左三右大"),
            (ID_LAYOUT_SIX_WIDE, "2 行 × 3 列 六宫格"),
            (ID_LAYOUT_SIX_TALL, "3 行 × 2 列 六宫格"),
            (ID_LAYOUT_EIGHT, "2 行 × 4 列 八宫格"),
            (ID_LAYOUT_NINE, "3 行 × 3 列 九宫格"),
        ] {
            AppendMenuW(layout, MF_STRING, id, &HSTRING::from(label))?;
        }
        for (id, label) in [
            (ID_FOCUS_SINGLE, "聚焦单机"),
            (ID_FOCUS_BROADCAST, "聚焦广播"),
            (ID_GLOBAL_MIRROR, "全局广播 · 镜像"),
            (ID_GLOBAL_EXCLUSIVE, "全局广播 · 独占捕获"),
            (ID_PAUSE, "暂停 / 恢复"),
            (ID_RELEASE_ALL, "释放全部按键"),
            (ID_MOUSE_RELATIVE, "鼠标锁定 / 相对模式"),
        ] {
            AppendMenuW(policy, MF_STRING, id, &HSTRING::from(label))?;
        }
        for (id, label) in [(ID_ZOOM, "单路放大"), (ID_CLEAR_ZOOM, "还原布局")] {
            AppendMenuW(view, MF_STRING, id, &HSTRING::from(label))?;
        }
        for (id, label) in [
            (ID_SINK_SOFTWARE, "软件重放"),
            (ID_SINK_KM04, "KM04 硬件重放"),
            (ID_SINK_FALLBACK, "KM04 失败时允许回退软件"),
        ] {
            AppendMenuW(replay, MF_STRING, id, &HSTRING::from(label))?;
        }
        for (id, label) in [
            (ID_VIDEO_AUTO, "自动（单路 1080p · 30 fps）"),
            (ID_VIDEO_SMOOTH, "流畅优先 · 1080p · 30 fps · 3 Mbit/s"),
            (ID_VIDEO_NATIVE, "原画 · 原生分辨率 · 最高 144 fps"),
            (ID_VIDEO_QHD, "2K 超清 · 最高 120 fps"),
            (ID_VIDEO_FHD, "1080p 高清 · 最高 60 fps"),
            (ID_VIDEO_HD, "720p 高清 · 最高 60 fps"),
            (ID_VIDEO_PREVIEW, "流畅预览 · 960×540 · 30 fps"),
        ] {
            AppendMenuW(quality, MF_STRING, id, &HSTRING::from(label))?;
        }
        AppendMenuW(menu, MF_POPUP, layout.0 as usize, &HSTRING::from("布局"))?;
        AppendMenuW(menu, MF_POPUP, quality.0 as usize, &HSTRING::from("画质"))?;
        AppendMenuW(menu, MF_POPUP, policy.0 as usize, &HSTRING::from("策略"))?;
        AppendMenuW(menu, MF_POPUP, view.0 as usize, &HSTRING::from("视图"))?;
        for (id, label) in [
            (ID_NEW_GROUP, "新建分组"),
            (ID_GROUP_ADD, "将焦点从机加入当前分组"),
            (ID_GROUP_REMOVE, "将焦点从机移出当前分组"),
            (ID_GROUP_TARGET, "指定当前分组重放"),
            (ID_GROUP_FOCUS_BROADCAST, "聚焦广播到当前分组"),
            (ID_CYCLE_GROUP, "切换当前分组"),
            (ID_DEVICE_TARGET, "仅向焦点从机重放"),
        ] {
            AppendMenuW(groups, MF_STRING, id, &HSTRING::from(label))?;
        }
        AppendMenuW(menu, MF_POPUP, groups.0 as usize, &HSTRING::from("分组"))?;
        for (id, label) in [
            (ID_ALIGN_DISPLAYS, "对齐全部从机分辨率"),
            (ID_CONFIRM_ALIGNMENT, "确认分辨率调整"),
            (ID_ROLLBACK_ALIGNMENT, "回滚分辨率调整"),
        ] {
            AppendMenuW(resolution, MF_STRING, id, &HSTRING::from(label))?;
        }
        AppendMenuW(
            menu,
            MF_POPUP,
            resolution.0 as usize,
            &HSTRING::from("分辨率"),
        )?;
        AppendMenuW(
            connection,
            MF_STRING,
            ID_CONNECT_AGENT,
            &HSTRING::from("连接新从机..."),
        )?;
        AppendMenuW(
            connection,
            MF_STRING,
            ID_FORCE_TAKEOVER,
            &HSTRING::from("强制接管目标"),
        )?;
        AppendMenuW(
            menu,
            MF_POPUP,
            connection.0 as usize,
            &HSTRING::from("连接"),
        )?;
        AppendMenuW(
            menu,
            MF_POPUP,
            replay.0 as usize,
            &HSTRING::from("从机重放"),
        )?;
        SetMenu(hwnd, menu)?;
    }
    Ok(())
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
        for request in launch.sessions {
            let _ = self.backend.send(ConsoleCommand::Connect(request));
        }
        self.layout_tiles();
        self.update_title();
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
        let status_text = match note.as_deref() {
            Some(note) if !note.is_empty() => format!("{label} · {note}"),
            _ => format!("{label} · 等待连接"),
        };
        let status_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED,
                STATUS_CLASS,
                &HSTRING::from(status_text.as_str()),
                WS_CHILD | WS_VISIBLE,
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
                    self.occupied_request = None;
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
                    self.mode = mode;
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
                    self.layout_tiles();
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
                    self.occupied_request = Some(request);
                    self.last_error = Some(format!("{reason}；可通过“连接 → 强制接管目标”处理"));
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
                    self.sink_status.insert(session, status);
                    for slot in self.session_slots(session) {
                        self.refresh_tile_status(slot);
                    }
                    self.update_title();
                }
                ConsoleEvent::VideoProfileChanged(profile) => {
                    self.video_profile_override = profile;
                    self.refresh_quality_menu();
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
        self.layout_tiles();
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
                tile_status_text(info, self.sink_status.get(&session), Some(&metrics))
            }
            _ => {
                let note = tile.placeholder.as_deref().unwrap_or("等待连接");
                format!("{} · {note}", tile.label)
            }
        };
        unsafe {
            let _ = SetWindowTextW(tile.status_hwnd, &HSTRING::from(text));
        }
        raise_child(tile.status_hwnd);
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
        self.layout_tiles();
        self.update_title();
    }

    fn set_renderers_active(&self, active: bool) {
        for worker in self.renderers.values() {
            worker.set_active(active);
        }
    }

    fn layout_tiles(&mut self) {
        if self.minimized {
            return;
        }
        let (width, height) = client_size(self.hwnd);
        let width = width.max(1) as i32;
        let height = height.max(1) as i32;
        if self.zoomed.is_some() {
            let active = self
                .zoomed_tile
                .filter(|slot| self.tiles.contains_key(slot))
                .or_else(|| {
                    self.zoomed
                        .and_then(|session| self.first_slot_for_session(session))
                });
            if let Some(active) = active {
                for (slot, tile) in &self.tiles {
                    let show = *slot == active;
                    unsafe {
                        let _ = ShowWindow(tile.hwnd, if show { SW_SHOW } else { SW_HIDE });
                        let _ = ShowWindow(tile.status_hwnd, if show { SW_SHOW } else { SW_HIDE });
                    }
                    if show {
                        move_child(tile.hwnd, 0, 0, width, height);
                        move_child(tile.status_hwnd, 0, 0, width, 24);
                        raise_child(tile.status_hwnd);
                    }
                }
                self.resize_visible_decoders();
                self.update_input_rect();
                return;
            }
        }

        let rects = layout_slot_rects(self.layout, width, height);
        for (slot, tile) in &self.tiles {
            let Some(rect) = rects.get(*slot) else {
                unsafe {
                    let _ = ShowWindow(tile.hwnd, SW_HIDE);
                    let _ = ShowWindow(tile.status_hwnd, SW_HIDE);
                }
                continue;
            };
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            unsafe {
                let _ = ShowWindow(tile.hwnd, SW_SHOW);
                let _ = ShowWindow(tile.status_hwnd, SW_SHOW);
            }
            move_child(tile.hwnd, rect.left, rect.top, w, h);
            move_child(tile.status_hwnd, rect.left, rect.top, w, 24);
            raise_child(tile.status_hwnd);
        }
        self.resize_visible_decoders();
        self.update_input_rect();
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

    fn refresh_quality_menu(&self) {
        let selected = match self.video_profile_override {
            None => ID_VIDEO_AUTO,
            Some(profile) if profile == VideoProfile::smooth() => ID_VIDEO_SMOOTH,
            Some(profile) if profile == VideoProfile::native() => ID_VIDEO_NATIVE,
            Some(profile) if profile == VideoProfile::qhd() => ID_VIDEO_QHD,
            Some(profile) if profile == VideoProfile::full_hd() => ID_VIDEO_FHD,
            Some(profile) if profile == VideoProfile::hd() => ID_VIDEO_HD,
            Some(profile) if profile == VideoProfile::grid9() => ID_VIDEO_PREVIEW,
            Some(_) => ID_VIDEO_AUTO,
        };
        unsafe {
            let menu = GetMenu(self.hwnd);
            let quality = GetSubMenu(menu, 1);
            if !quality.0.is_null() {
                let _ = CheckMenuRadioItem(
                    quality,
                    ID_VIDEO_AUTO as u32,
                    ID_VIDEO_PREVIEW as u32,
                    selected as u32,
                    MF_BYCOMMAND.0,
                );
            }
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
        let quality = video_quality_name(self.video_profile_override);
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
                self.mode = InputMode::FocusSingle;
                let _ = self.backend.send(ConsoleCommand::SetMode {
                    mode: InputMode::FocusSingle,
                    selector: TargetSelector::AllConnected,
                });
                self.update_input_rect();
                self.sync_input_capture();
                self.update_title();
            }
            ID_FOCUS_BROADCAST => {
                self.mode = InputMode::FocusBroadcast;
                let _ = self.backend.send(ConsoleCommand::SetMode {
                    mode: InputMode::FocusBroadcast,
                    selector: TargetSelector::AllConnected,
                });
                self.update_input_rect();
                self.sync_input_capture();
                self.update_title();
            }
            ID_GLOBAL_MIRROR => {
                self.mode = InputMode::GlobalBroadcast;
                let _ = self.backend.send(ConsoleCommand::SetMode {
                    mode: InputMode::GlobalBroadcast,
                    selector: TargetSelector::AllConnected,
                });
                self.update_input_rect();
                self.set_relative_mouse(false);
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
            ID_CONNECT_AGENT => self.open_connect_dialog(),
            ID_FORCE_TAKEOVER => {
                let Some(request) = self.occupied_request.clone() else {
                    self.last_error = Some("当前没有等待强制接管的目标".into());
                    self.update_title();
                    return;
                };
                let choice = unsafe {
                    MessageBoxW(
                        self.hwnd,
                        &HSTRING::from(
                            "该从机当前正被另一台主机控制。强制接管会先要求旧主机释放全部按键并断开它。是否继续？",
                        ),
                        &HSTRING::from("确认强制接管"),
                        MB_YESNO | MB_ICONWARNING,
                    )
                };
                if choice == IDYES {
                    self.last_error = Some("正在请求旧主机释放并强制接管…".into());
                    let _ = self.backend.send(ConsoleCommand::ForceConnect(request));
                    self.update_title();
                }
            }
            ID_VIDEO_AUTO => {
                let _ = self.backend.send(ConsoleCommand::SetVideoProfile(None));
            }
            ID_VIDEO_SMOOTH => {
                let _ = self.backend.send(ConsoleCommand::SetVideoProfile(Some(
                    VideoProfile::smooth(),
                )));
            }
            ID_VIDEO_NATIVE => {
                let _ = self.backend.send(ConsoleCommand::SetVideoProfile(Some(
                    VideoProfile::native(),
                )));
            }
            ID_VIDEO_QHD => {
                let _ = self
                    .backend
                    .send(ConsoleCommand::SetVideoProfile(Some(VideoProfile::qhd())));
            }
            ID_VIDEO_FHD => {
                let _ = self.backend.send(ConsoleCommand::SetVideoProfile(Some(
                    VideoProfile::full_hd(),
                )));
            }
            ID_VIDEO_HD => {
                let _ = self
                    .backend
                    .send(ConsoleCommand::SetVideoProfile(Some(VideoProfile::hd())));
            }
            ID_VIDEO_PREVIEW => {
                let _ = self
                    .backend
                    .send(ConsoleCommand::SetVideoProfile(Some(VideoProfile::grid9())));
            }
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
        }
    }
    fn open_connect_dialog(&mut self) {
        if let Some(existing) = self.connect_dialog {
            unsafe {
                let _ = SetForegroundWindow(existing);
                let _ = SetFocus(existing);
            }
            return;
        }
        let hinst: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default() }.into();
        let mut parent_rect = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut parent_rect);
        }
        let width = 700;
        let height = 235;
        let x = (parent_rect.left + parent_rect.right - width) / 2;
        let y = (parent_rect.top + parent_rect.bottom - height) / 2;
        let dialog = unsafe {
            CreateWindowExW(
                WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT,
                CONNECT_DIALOG_CLASS,
                &HSTRING::from("连接新从机"),
                WS_POPUP | WS_CAPTION | WS_SYSMENU,
                x,
                y,
                width,
                height,
                self.hwnd,
                None,
                hinst,
                None,
            )
        };
        let Ok(dialog) = dialog else {
            self.last_error = Some(format!("创建连接对话框失败：{dialog:?}"));
            self.update_title();
            return;
        };
        let result = (|| -> Result<HWND> {
            let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
            let label_style = WS_CHILD | WS_VISIBLE;
            let edit_style = WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_TABSTOP
                | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
            let password_style = edit_style | WINDOW_STYLE(ES_PASSWORD as u32);
            create_dialog_control(
                dialog,
                w!("STATIC"),
                "从机地址（IP[:端口]）",
                label_style,
                18,
                20,
                150,
                22,
                0,
                font,
                hinst,
            )?;
            let address = create_dialog_control(
                dialog,
                w!("EDIT"),
                "",
                edit_style,
                175,
                16,
                500,
                26,
                ID_CONNECT_ADDRESS_EDIT as usize,
                font,
                hinst,
            )?;
            create_dialog_control(
                dialog,
                w!("STATIC"),
                "连接密码",
                label_style,
                18,
                60,
                150,
                22,
                0,
                font,
                hinst,
            )?;
            create_dialog_control(
                dialog,
                w!("EDIT"),
                "",
                password_style,
                175,
                56,
                500,
                26,
                ID_CONNECT_PASSWORD_EDIT as usize,
                font,
                hinst,
            )?;
            create_dialog_control(
                dialog,
                w!("BUTTON"),
                "连接",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                470,
                112,
                95,
                30,
                IDOK.0 as usize,
                font,
                hinst,
            )?;
            create_dialog_control(
                dialog,
                w!("BUTTON"),
                "取消",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                575,
                112,
                95,
                30,
                IDCANCEL.0 as usize,
                font,
                hinst,
            )?;
            Ok(address)
        })();
        let address = match result {
            Ok(address) => address,
            Err(error) => {
                unsafe {
                    let _ = DestroyWindow(dialog);
                }
                self.last_error = Some(format!("初始化连接对话框失败：{error:#}"));
                self.update_title();
                return;
            }
        };
        self.connect_dialog = Some(dialog);
        unsafe {
            let _ = EnableWindow(self.hwnd, false);
            let _ = ShowWindow(dialog, SW_SHOW);
            let _ = SetForegroundWindow(dialog);
            let _ = SetFocus(address);
        }
    }

    fn submit_connect_dialog(&mut self, dialog: HWND) {
        let address_edit = unsafe { GetDlgItem(dialog, ID_CONNECT_ADDRESS_EDIT) };
        let password_edit = unsafe { GetDlgItem(dialog, ID_CONNECT_PASSWORD_EDIT) };
        let (Ok(address_edit), Ok(password_edit)) = (address_edit, password_edit) else {
            return;
        };
        let address = normalize_agent_address(&window_text(address_edit));
        let password = window_text(password_edit);
        if address.is_empty() {
            unsafe {
                let _ = MessageBoxW(
                    dialog,
                    &HSTRING::from("请输入从机地址。"),
                    &HSTRING::from("连接新从机"),
                    MB_OK | MB_ICONWARNING,
                );
                let _ = SetFocus(address_edit);
            }
            return;
        }
        let label = address.clone();
        self.last_error = Some(format!("正在连接 {address}…"));
        self.update_title();
        let _ = self.backend.send(ConsoleCommand::Connect(ConnectRequest {
            address,
            password,
            label,
            agent_id: None,
        }));
        if self.connect_dialog == Some(dialog) {
            unsafe {
                let _ = DestroyWindow(dialog);
                let _ = EnableWindow(self.hwnd, true);
                let _ = SetForegroundWindow(self.hwnd);
            }
            self.connect_dialog = None;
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
        _ if pointer.is_null() => DefWindowProcW(hwnd, message, wparam, lparam),
        WM_CLOSE => {
            (*pointer).close();
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_INPUT).ok();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_SIZE => {
            let minimized = wparam.0 == SIZE_MINIMIZED as usize;
            (*pointer).minimized = minimized;
            if minimized {
                (*pointer).set_renderers_active(false);
            } else {
                (*pointer).set_renderers_active(true);
                (*pointer).layout_tiles();
            }
            LRESULT(0)
        }
        WM_SHOWWINDOW => {
            if wparam.0 == 0 {
                (*pointer).set_renderers_active(false);
            } else if !(*pointer).minimized {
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
        WM_APP_CONNECT_SUBMIT => {
            (*pointer).submit_connect_dialog(HWND(wparam.0 as *mut _));
            LRESULT(0)
        }
        WM_APP_CONNECT_DIALOG_CLOSED => {
            (*pointer).connect_dialog = None;
            unsafe {
                let _ = EnableWindow(hwnd, true);
                let _ = SetForegroundWindow(hwnd);
            }
            let _ = PostMessageW(hwnd, WM_APP_BACKEND, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

#[allow(clippy::too_many_arguments)]
fn create_dialog_control(
    parent: HWND,
    class: windows::core::PCWSTR,
    text: &str,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    id: usize,
    font: HGDIOBJ,
    hinst: HINSTANCE,
) -> Result<HWND> {
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            &HSTRING::from(text),
            style,
            x,
            y,
            width,
            height,
            parent,
            HMENU(id as *mut core::ffi::c_void),
            hinst,
            None,
        )
    }
    .with_context(|| format!("create dialog control {text}"))?;
    unsafe {
        SendMessageW(hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    Ok(hwnd)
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

unsafe fn destroy_connect_dialog(hwnd: HWND) {
    let owner = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
    let _ = DestroyWindow(hwnd);
    if !owner.0.is_null() {
        let _ = PostMessageW(
            owner,
            WM_APP_CONNECT_DIALOG_CLOSED,
            WPARAM(hwnd.0 as usize),
            LPARAM(0),
        );
    }
}

unsafe extern "system" fn connect_dialog_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            if id == IDOK.0 {
                if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
                    let _ = PostMessageW(
                        owner,
                        WM_APP_CONNECT_SUBMIT,
                        WPARAM(hwnd.0 as usize),
                        LPARAM(0),
                    );
                }
            } else if id == IDCANCEL.0 {
                destroy_connect_dialog(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            destroy_connect_dialog(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}
fn tile_status_text(
    info: &SessionInfo,
    status: Option<&SinkStatus>,
    stats: Option<&VideoMetrics>,
) -> String {
    // Stream metrics first so they stay readable even when a narrow tile
    // ellipsizes the trailing Sink summary. `--` means no one-second
    // measurement window has been published yet.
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
    let latency = match stats.and_then(|stats| stats.latency_ms) {
        Some(ms) if measured => format!("{ms} ms"),
        _ => "-- ms".to_owned(),
    };
    let bitrate = match stats {
        Some(stats) if measured => format!("{:.1} Mbit/s", f64::from(stats.kbps) / 1000.0),
        _ => "-- Mbit/s".to_owned(),
    };
    let mut text = format!(
        "{} · {}×{} · H.264 · {fps_text} · {latency} · {bitrate}",
        info.label, info.width, info.height
    );
    if let Some(status) = status {
        let sink = match status.active {
            Some(hive_protocol::sink::SinkKind::Software) => "软件重放",
            Some(hive_protocol::sink::SinkKind::Km04) => "KM04 硬件",
            None => "未检测到 KM04",
        };
        text.push_str(" · ");
        text.push_str(sink);
        if status.fallback_active {
            text.push_str(" · 软件回退");
        }
        if status.faulted {
            text.push_str(" · 故障锁定");
        }
        if status.error_count > 0 {
            text.push_str(&format!(" · 错误 {}", status.error_count));
        }
    }
    text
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
            // The black fill is the layered color key: it disappears over the
            // video sibling, leaving only the metrics text and its thin shadow.
            let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
            let previous_font = SelectObject(hdc, GetStockObject(DEFAULT_GUI_FONT));
            let _ = FillRect(hdc, &rect, brush);
            let _ = SetBkMode(hdc, TRANSPARENT);
            let mut text: Vec<u16> = window_text(hwnd).encode_utf16().collect();
            let mut text_rect = rect;
            text_rect.left += 8;
            text_rect.right -= 8;
            let mut shadow_rect = text_rect;
            shadow_rect.left += 1;
            shadow_rect.right += 1;
            shadow_rect.top += 1;
            shadow_rect.bottom += 1;
            let mut shadow: Vec<u16> = text.clone();
            let format = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
            let _ = SetTextColor(hdc, STATUS_SHADOW_COLOR);
            let _ = DrawTextW(hdc, &mut shadow, &mut shadow_rect, format);
            let _ = SetTextColor(hdc, COLORREF(0x00ff_ffff));
            let _ = DrawTextW(hdc, &mut text, &mut text_rect, format);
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
                        let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                        let _ = FillRect(hdc, &rect, brush);
                        let note = tile.placeholder.as_deref().unwrap_or("等待连接");
                        let mut text: Vec<u16> = format!("{} · {}", tile.label, note)
                            .encode_utf16()
                            .collect();
                        let previous_font = SelectObject(hdc, GetStockObject(DEFAULT_GUI_FONT));
                        let _ = SetBkMode(hdc, TRANSPARENT);
                        let _ = SetTextColor(hdc, COLORREF(0x00d0_d0d0));
                        let format =
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
                        let _ = DrawTextW(hdc, &mut text, &mut rect, format);
                        let _ = SelectObject(hdc, previous_font);
                    }
                }
                let _ = EndPaint(hwnd, &paint);
                return LRESULT(0);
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

fn video_quality_name(profile: Option<VideoProfile>) -> &'static str {
    match profile {
        None => "自动",
        Some(profile) if profile == VideoProfile::smooth() => "流畅",
        Some(profile) if profile == VideoProfile::native() => "原画",
        Some(profile) if profile == VideoProfile::qhd() => "2K 超清",
        Some(profile) if profile == VideoProfile::full_hd() => "1080p 高清",
        Some(profile) if profile == VideoProfile::hd() => "720p 高清",
        Some(profile) if profile == VideoProfile::grid9() => "流畅预览",
        Some(_) => "自定义",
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
    fn tile_status_badge_shows_stream_metrics_before_sink_details() {
        let info = session_info("PC-01", 1774, 996, 30);
        let pending = tile_status_text(&info, None, None);
        assert!(pending.starts_with("PC-01"));
        assert!(pending.contains("1774×996"));
        assert!(pending.contains("H.264"));
        assert!(pending.contains("30 fps"));
        assert!(pending.contains("-- ms"));
        assert!(pending.contains("-- Mbit/s"));

        let stats = VideoMetrics {
            measured: true,
            fps: 30,
            kbps: 2_300,
            latency_ms: Some(50),
            ..Default::default()
        };
        let text = tile_status_text(&info, None, Some(&stats));
        assert!(text.contains("1774×996"));
        assert!(text.contains("H.264"));
        assert!(text.contains("30 fps"));
        assert!(text.contains("50 ms"));
        assert!(text.contains("2.3 Mbit/s"));

        let no_latency = VideoMetrics {
            measured: true,
            fps: 24,
            kbps: 900,
            latency_ms: None,
            ..Default::default()
        };
        let text = tile_status_text(&info, None, Some(&no_latency));
        assert!(text.contains("24/30 fps"));
        assert!(text.contains("-- ms"));
        assert!(text.contains("0.9 Mbit/s"));
    }

    #[test]
    fn tile_status_badge_reports_errors_fallback_and_missing_hardware() {
        let info = session_info("PC-02", 1920, 1080, 30);
        let failed = SinkStatus {
            desired: SinkSelection::Km04,
            active: Some(SinkKind::Km04),
            hardware_present: true,
            fallback_active: false,
            faulted: true,
            error_count: 3,
        };
        let text = tile_status_text(&info, Some(&failed), None);
        assert!(text.starts_with("PC-02"));
        assert!(text.contains("KM04"));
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
        let text = tile_status_text(&info, Some(&fallback), None);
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
        assert!(tile_status_text(&info, Some(&missing), None).contains("未检测到 KM04"));
    }
}
