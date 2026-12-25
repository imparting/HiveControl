use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::channel::mpsc as futures_mpsc;
use futures::future::join_all;
use futures::StreamExt;
use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable as _;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent as InputStateEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Theme, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::*;
use hive_console::backend::{ConnectRequest, ConsoleLaunch, LaunchSlot};
use hive_protocol::control::ControlReject;
use hive_protocol::discovery::{
    AdvertisedDisplay, DiscoveryReply, DEFAULT_DISCOVERY_PORT, DISCOVERY_VERSION,
};
use hive_protocol::sink::{SinkKind, SinkSelection, SinkStatus};
use hive_service::config::{
    apply_config_update, config_path, default_machine_name, read_config_for_ui, read_config_from,
    write_config, write_config_update_to, AgentConfigFile, AgentConfigUpdate, DEFAULT_LISTEN,
};
use hive_transport::client::{normalize_agent_address, AgentClient, ClientError};
use hive_transport::discovery::discover_once;
use hive_transport::presence::{
    run_controller_presence, ControllerCommand, PresenceEvent, PresenceSnapshot,
};
use uuid::Uuid;

use crate::connections::SavedConnections;
use crate::model::{Page, UiModel};
use crate::theme;
use crate::workspaces::{LayoutTemplate, WorkspaceSlot, Workspaces};

const WINDOW_SIZE: (f32, f32) = (1320., 840.);
const SIDEBAR_W: f32 = 172.;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CANVAS_W: f32 = 640.;
const CANVAS_H: f32 = 400.;
const SLOT_GAP: f32 = 4.;

fn app_icon() -> Arc<Image> {
    static ICON: OnceLock<Arc<Image>> = OnceLock::new();
    ICON.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../resources/app-icon.png").to_vec(),
        ))
    })
    .clone()
}

fn startup_event(level: &str, event: &str, message: &str) {
    let _ = hive_service::logging::append_startup_event(level, event, message);
}

#[cfg(windows)]
type TrayHandle = crate::tray::TrayIcon;
#[cfg(not(windows))]
type TrayHandle = ();

fn local_lan_ipv4() -> std::net::Ipv4Addr {
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
        return Ipv4Addr::LOCALHOST;
    };
    if socket.connect("8.8.8.8:80").is_err() {
        return Ipv4Addr::LOCALHOST;
    }
    match socket.local_addr() {
        Ok(SocketAddr::V4(address)) => *address.ip(),
        _ => Ipv4Addr::LOCALHOST,
    }
}

fn listen_port(listen: &str) -> u16 {
    listen
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .unwrap_or(47810)
}

fn local_agent_address(listen: &str, port: u16) -> String {
    let ip = listen
        .rsplit_once(':')
        .map(|(host, _)| host.trim_matches(['[', ']']))
        .filter(|host| !host.is_empty() && *host != "0.0.0.0" && *host != "::")
        .map(str::to_owned)
        .unwrap_or_else(|| local_lan_ipv4().to_string());
    format!("{ip}:{port}")
}

struct LocalAgent {
    child: Option<std::process::Child>,
    stop_file: std::path::PathBuf,
}

impl LocalAgent {
    fn start() -> anyhow::Result<Self> {
        use anyhow::Context as _;

        let exe = std::env::current_exe().context("resolve current executable")?;
        let config = hive_service::config::config_path();
        let stop_file = std::env::temp_dir()
            .join("HiveControl")
            .join(format!("worker-stop-ui-{}.flag", std::process::id()));
        if let Some(parent) = stop_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&stop_file);
        let mut command = std::process::Command::new(exe);
        command
            .arg("session-worker")
            .arg("--config")
            .arg(config)
            .arg("--stop-file")
            .arg(&stop_file);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn().context("spawn local Agent worker")?;
        Ok(Self {
            child: Some(child),
            stop_file,
        })
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // Ask the worker to shut down gracefully (it releases held
            // input first); escalate to kill only after the grace period.
            let _ = std::fs::write(&self.stop_file, "");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
            let _ = std::fs::remove_file(&self.stop_file);
        }
    }

    fn running(&mut self) -> bool {
        let status = match self.child.as_mut() {
            Some(child) => child.try_wait(),
            None => return false,
        };
        match status {
            Ok(None) => true,
            Ok(Some(_)) => {
                self.child = None;
                false
            }
            Err(_) => true,
        }
    }
}

impl Drop for LocalAgent {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
fn agent_service_installed() -> bool {
    use std::os::windows::process::CommandExt;

    let mut command = std::process::Command::new("sc.exe");
    command.args(["query", "HiveControlAgent"]);
    command.creation_flags(CREATE_NO_WINDOW);
    command.output().is_ok_and(|output| output.status.success())
}

#[cfg(not(windows))]
fn agent_service_installed() -> bool {
    false
}

#[allow(dead_code)]
fn sc_query_indicates_running(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.contains("STATE") && line.contains("RUNNING"))
}

#[cfg(windows)]
fn agent_service_running() -> bool {
    use std::os::windows::process::CommandExt;

    let mut command = std::process::Command::new("sc.exe");
    command.args(["query", "HiveControlAgent"]);
    command.creation_flags(CREATE_NO_WINDOW);
    command.output().is_ok_and(|output| {
        output.status.success()
            && sc_query_indicates_running(&String::from_utf8_lossy(&output.stdout))
    })
}

#[cfg(not(windows))]
fn agent_service_running() -> bool {
    false
}

/// Requests an elevated `sc start` for the installed-but-stopped service.
/// Returns true when the elevation prompt was accepted.
#[cfg(windows)]
fn request_service_start() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let operation: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
    let file: Vec<u16> = "sc.exe".encode_utf16().chain(std::iter::once(0)).collect();
    let params: Vec<u16> = "start HiveControlAgent"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_HIDE,
        )
    };
    result.0 as isize > 32
}

#[cfg(not(windows))]
fn request_service_start() -> bool {
    false
}

/// Local-device test for discovery results. The name-only fallback applies
/// merely to loopback replies (our own broadcast heard locally); a remote
/// machine that merely shares our computer name must stay visible.
#[cfg_attr(not(test), allow(dead_code))]
fn device_is_local(address: &str, name: &str, local_address: &str, local_name: &str) -> bool {
    normalize_agent_address(address) == local_address
        || (address.starts_with("127.")
            && !local_name.is_empty()
            && name.eq_ignore_ascii_case(local_name))
}

enum SaveOutcome {
    Applied,
    ElevationRequested,
}

fn password_update_value(changed: bool, known: bool, set: bool, value: String) -> Option<String> {
    if changed || known {
        Some(value)
    } else if set {
        None
    } else {
        Some(String::new())
    }
}

fn write_agent_update(update: &AgentConfigUpdate) -> anyhow::Result<()> {
    let path = config_path();
    let current = if path.exists() {
        read_config_from(&path)?
    } else {
        AgentConfigFile::default()
    };
    let config = apply_config_update(&current, update);
    write_config(&config)
}

fn save_agent_config(update: &AgentConfigUpdate) -> anyhow::Result<SaveOutcome> {
    match write_agent_update(update) {
        Ok(()) => Ok(SaveOutcome::Applied),
        Err(error) if is_permission_error(&error) => {
            request_elevated_agent_config(update)?;
            Ok(SaveOutcome::ElevationRequested)
        }
        Err(error) => Err(error),
    }
}

fn is_permission_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            io.kind() == std::io::ErrorKind::PermissionDenied || io.raw_os_error() == Some(5)
        })
    })
}

#[cfg(windows)]
fn request_elevated_agent_config(update: &AgentConfigUpdate) -> anyhow::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let local = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("HiveControl")
        .join("elevated");
    let request = local.join(format!("apply-agent-{}.json", std::process::id()));
    write_config_update_to(&request, update).map_err(|error| {
        anyhow::anyhow!(
            "write elevated Agent config request {}: {error:#}",
            request.display()
        )
    })?;

    let exe = std::env::current_exe()?;
    let exe_wide: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let operation: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
    let parameters = format!("apply-agent-config --request \"{}\"", request.display());
    let parameters_wide: Vec<u16> = parameters
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(exe_wide.as_ptr()),
            PCWSTR(parameters_wide.as_ptr()),
            PCWSTR::null(),
            SW_HIDE,
        )
    };
    if result.0 as isize <= 32 {
        let _ = std::fs::remove_file(&request);
        anyhow::bail!(
            "administrator elevation was cancelled or failed ({})",
            result.0 as isize
        );
    }
    Ok(())
}

#[cfg(not(windows))]
fn request_elevated_agent_config(_: &AgentConfigUpdate) -> anyhow::Result<()> {
    anyhow::bail!("administrator elevation is only implemented on Windows")
}

pub fn run(model: UiModel) -> anyhow::Result<()> {
    startup_event("info", "ui_run", "creating GPUI application");
    let dark = model.dark;
    let app = gpui_kit::application()
        .with_assets(crate::AppAssets)
        .with_quit_mode(QuitMode::Explicit);
    let startup_error = Arc::new(Mutex::new(None::<String>));
    let run_error = Arc::clone(&startup_error);
    startup_event("info", "ui_run", "entering GPUI event loop");
    app.run(move |cx| {
        startup_event("info", "ui_run", "event loop callback entered");
        gpui_kit::init(cx);
        startup_event("info", "ui_run", "GPUI initialized");
        theme::init(cx);
        theme::apply(dark, None, cx);
        if let Err(error) = open_main_window(model, cx) {
            startup_event("error", "ui_run", &format!("{error:#}"));
            *run_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(format!("{error:#}"));
            cx.quit();
        }
    });
    startup_event("info", "ui_run", "GPUI event loop returned");
    if let Some(error) = startup_error
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        anyhow::bail!("open main window: {error}");
    }
    Ok(())
}

fn open_main_window(model: UiModel, cx: &mut App) -> anyhow::Result<()> {
    startup_event("info", "ui_window", "creating main window");
    let bounds = Bounds::centered(None, size(px(WINDOW_SIZE.0), px(WINDOW_SIZE.1)), cx);
    let mut titlebar = TitleBar::title_bar_options();
    titlebar.title = Some("HiveControl".into());
    let base = TitleBar::window_options();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(titlebar),
        window_min_size: Some(size(px(1080.), px(680.))),
        ..base
    };
    gpui_kit::open_window(options, cx, move |window, app| {
        #[cfg(windows)]
        let tray = crate::tray::TrayIcon::install(window, app);
        #[cfg(not(windows))]
        let tray = None;
        app.new(|cx| MainView::new(model, window, cx, tray))
    })?;
    startup_event("info", "ui_window", "main window opened");
    Ok(())
}

#[derive(Debug, Clone)]
struct DiscoveredDevice {
    agent_id: Uuid,
    address: String,
    name: String,
    displays: Vec<AdvertisedDisplay>,
    sink_status: Option<SinkStatus>,
}

#[derive(Debug, Clone)]
struct LocalSinkSnapshot {
    device: Option<DiscoveredDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeviceAuthState {
    Unverified,
    Verifying,
    Available,
    NeedsReauth(String),
    Error(String),
}

impl DeviceAuthState {
    fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }

    fn is_verifying(&self) -> bool {
        matches!(self, Self::Verifying)
    }

    fn label(&self) -> String {
        match self {
            Self::Unverified => "未验证".into(),
            Self::Verifying => "验证中…".into(),
            Self::Available => "可用".into(),
            Self::NeedsReauth(reason) => format!("需重新验证：{reason}"),
            Self::Error(reason) => format!("连接失败：{reason}"),
        }
    }

    fn color(&self, theme: &Theme) -> Hsla {
        match self {
            Self::Available => theme.success,
            Self::Verifying => theme.info,
            Self::NeedsReauth(_) => theme.warning,
            Self::Error(_) => theme.danger,
            Self::Unverified => theme.muted_foreground,
        }
    }
}

#[derive(Debug, Clone)]
enum VerifyOutcome {
    Ok,
    BadPassword(String),
    Unreachable(String),
    Rejected(String),
}

#[derive(Debug, Clone)]
struct VerifiedDeviceResult {
    agent_id: Uuid,
    name: String,
    address: String,
    password: String,
    outcome: VerifyOutcome,
    open_console: bool,
}

enum UiMessage {
    Presence(PresenceEvent),
    PresenceFailed(String),
    RetryControllerPresence,
    LocalSinkStatus(Result<LocalSinkSnapshot, String>),
    LocalPresenceStatus {
        online_controllers: usize,
        controlled: bool,
    },
    VerifyDone(VerifiedDeviceResult),
    WorkspaceVerifyDone {
        workspace_id: Uuid,
        results: Vec<VerifiedDeviceResult>,
    },
    ConsoleClosed(Result<(), String>),
}

#[derive(Debug, Clone)]
enum ConsoleKind {
    Single(Uuid),
    Workspace(Uuid),
}

#[derive(Clone)]
struct DeviceDrag {
    agent_id: Uuid,
    label: String,
}

#[derive(Clone)]
struct SlotDrag {
    workspace_id: Uuid,
    slot: usize,
    label: String,
}

struct ControllerPresenceSession {
    commands: tokio::sync::mpsc::UnboundedSender<ControllerCommand>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct DragChip {
    label: String,
}

impl Render for DragChip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        h_flex()
            .px_3()
            .py_1()
            .rounded(px(6.))
            .bg(theme.primary)
            .text_color(theme.primary_foreground)
            .text_sm()
            .child(self.label.clone())
    }
}

fn format_quality_mbps(kbps: u32) -> String {
    if kbps % 1000 == 0 {
        (kbps / 1000).to_string()
    } else {
        format!("{:.1}", kbps as f32 / 1000.0)
    }
}

pub struct MainView {
    model: UiModel,
    agent_name: Entity<InputState>,
    agent_password: Entity<InputState>,
    agent_password_known: bool,
    agent_password_set: bool,
    agent_password_changed: bool,
    agent_listen: String,
    workspace_name: Entity<InputState>,
    messages: futures_mpsc::UnboundedSender<UiMessage>,
    discovered: Vec<DiscoveredDevice>,
    discovering: bool,
    online_controllers: usize,
    /// True while the local Agent holds an active control lease, mirrored
    /// from the Agent's presence handoff file. Locks name and password edits.
    controlled: bool,
    controller_presence: Option<ControllerPresenceSession>,
    local_agent_mode: Arc<AtomicBool>,
    device_auth: HashMap<Uuid, DeviceAuthState>,
    device_passwords: HashMap<Uuid, Entity<InputState>>,
    connections: SavedConnections,
    workspaces: Workspaces,
    selected_template: LayoutTemplate,
    console_running: bool,
    console_kind: Option<ConsoleKind>,
    launch_notice: Option<String>,
    alert_notice: Option<String>,
    selected_device: Option<Uuid>,
    service_managed: bool,
    local_agent: Option<LocalAgent>,
    ui_settings: hive_service::ui_settings::UiSettings,
    overlay_opacity_slider: Entity<SliderState>,
    quality_supported: [bool; hive_service::video_quality::QUALITY_PRESET_COUNT],
    _tray: Option<TrayHandle>,
    _subscriptions: Vec<Subscription>,
}

impl MainView {
    fn new(
        mut model: UiModel,
        window: &mut Window,
        cx: &mut Context<Self>,
        tray: Option<TrayHandle>,
    ) -> Self {
        // Installed is not enough: a stopped service must be started
        // (with elevation) or treated as unmanaged, otherwise the Agent
        // silently stays offline forever.
        let service_managed =
            agent_service_installed() && (agent_service_running() || request_service_start());
        let connections = SavedConnections::load();
        let workspaces = Workspaces::load();
        let ui_agent_config = read_config_for_ui();
        let agent_config = ui_agent_config.config;
        let agent_password_known = ui_agent_config.password_known;
        let agent_password_set = ui_agent_config.password_set;
        let agent_listen = if agent_config.listen.trim().is_empty() {
            DEFAULT_LISTEN.to_owned()
        } else {
            agent_config.listen.clone()
        };
        let agent_port = listen_port(&agent_listen);
        let agent_name_text = if agent_config.name.trim().is_empty() {
            default_machine_name()
        } else {
            agent_config.name.clone()
        };
        model.agent_enabled = agent_config.enabled;
        model.agent_port = agent_port;
        model.agent_sink = if model.agent_enabled {
            "等待本机 Agent 上线并上报 Sink 状态".into()
        } else {
            "控制端模式（本机被控配置已禁用）".into()
        };
        let local_agent_mode = Arc::new(AtomicBool::new(model.agent_enabled));
        startup_event(
            "info",
            "agent",
            &format!(
                "initial enabled={} service_managed={} name={:?} port={}",
                model.agent_enabled, service_managed, agent_name_text, agent_port
            ),
        );

        let agent_name = cx.new(|cx| {
            let state = InputState::new(window, cx).placeholder("本机名称（默认电脑名）");
            state.default_value(agent_name_text)
        });
        let password_placeholder = if agent_password_set {
            "\u{8fde}\u{63a5}\u{5bc6}\u{7801}\u{ff08}\u{7559}\u{7a7a}\u{4fdd}\u{6301}\u{73b0}\u{6709}\u{5bc6}\u{7801}\u{ff09}"
        } else {
            "\u{8fde}\u{63a5}\u{5bc6}\u{7801}\u{ff08}\u{53ef}\u{7559}\u{7a7a}\u{ff0c}\u{8868}\u{793a}\u{65e0}\u{5bc6}\u{7801}\u{ff09}"
        };
        let agent_password = cx.new(|cx| {
            let state = InputState::new(window, cx)
                .placeholder(password_placeholder)
                .masked(true);
            if agent_password_known && !agent_config.password.is_empty() {
                state.default_value(agent_config.password)
            } else {
                state
            }
        });
        let password_subscription = cx.subscribe(
            &agent_password,
            |this: &mut Self, _, event: &InputStateEvent, cx| {
                if matches!(event, InputStateEvent::Change) {
                    this.agent_password_changed = true;
                    cx.notify();
                }
            },
        );
        let initial_workspace_name = workspaces
            .active_workspace()
            .map(|workspace| workspace.name.clone())
            .unwrap_or_default();
        let workspace_name = cx.new(|cx| {
            let state = InputState::new(window, cx).placeholder("工作台名称");
            if initial_workspace_name.is_empty() {
                state
            } else {
                state.default_value(initial_workspace_name)
            }
        });
        let selected_template = workspaces
            .active_workspace()
            .map(|workspace| workspace.template)
            .unwrap_or(LayoutTemplate::Two);
        let mut ui_settings = hive_service::ui_settings::load_ui_settings();
        ui_settings.dark = Some(model.dark);
        let quality_supported = hive_service::video_quality::quality_supported();
        let overlay_opacity_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(100.)
                .step(5.)
                .default_value(f32::from(ui_settings.overlay_opacity_percent))
        });
        let opacity_subscription = cx.subscribe(
            &overlay_opacity_slider,
            |this: &mut Self, _, event: &SliderEvent, cx| {
                let value = match event {
                    SliderEvent::Change(value) | SliderEvent::Release(value) => value.end(),
                };
                let percent = value.round().clamp(0., 100.) as u8;
                let changed = this.ui_settings.overlay_opacity_percent != percent;
                this.ui_settings.overlay_opacity_percent = percent;
                if matches!(event, SliderEvent::Release(_)) {
                    let _ = hive_service::ui_settings::save_ui_settings(&this.ui_settings);
                }
                if changed {
                    cx.notify();
                }
            },
        );

        let (messages, mut receiver) = futures_mpsc::unbounded();
        cx.spawn_in(window, async move |this, cx| {
            while let Some(message) = receiver.next().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.on_message(message, window, cx);
                });
            }
        })
        .detach();

        let mut view = Self {
            model,
            agent_name,
            agent_password,
            agent_password_known,
            agent_password_set,
            agent_password_changed: false,
            agent_listen,
            workspace_name,
            messages,
            discovered: Vec::new(),
            discovering: false,
            online_controllers: 0,
            controlled: false,
            controller_presence: None,
            local_agent_mode,
            device_auth: HashMap::new(),
            device_passwords: HashMap::new(),
            connections,
            workspaces,
            selected_template,
            console_running: false,
            console_kind: None,
            launch_notice: None,
            alert_notice: None,
            selected_device: None,
            service_managed,
            local_agent: None,
            ui_settings,
            overlay_opacity_slider,
            quality_supported,
            _tray: tray,
            _subscriptions: vec![password_subscription, opacity_subscription],
        };

        if view.model.agent_enabled && !view.service_managed {
            match LocalAgent::start() {
                Ok(agent) => {
                    view.local_agent = Some(agent);
                    startup_event("info", "agent", "portable local Agent worker started");
                    view.model.agent_sink = "便携模式已启动，等待本机 Agent 上线".into();
                }
                Err(error) => {
                    startup_event(
                        "error",
                        "agent",
                        &format!("portable local Agent start failed: {error:#}"),
                    );
                    view.set_agent_enabled(false);
                    view.model.agent_sink = "控制端模式（本机被控配置已禁用）".into();
                    view.alert_notice = Some(format!("启动本机被控失败：{error:#}"));
                }
            }
        }

        if !view.model.agent_enabled {
            view.start_controller_presence();
        }
        start_local_sink_probe(view.messages.clone(), view.local_agent_mode.clone());
        view
    }

    fn set_agent_enabled(&mut self, enabled: bool) {
        self.model.agent_enabled = enabled;
        self.local_agent_mode.store(enabled, Ordering::SeqCst);
        self.controlled = false;
        if enabled {
            self.online_controllers = 0;
        }
    }

    fn start_controller_presence(&mut self) {
        if self.model.agent_enabled || self.controller_presence.is_some() {
            return;
        }
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let messages = self.messages.clone();
        let event_messages = messages.clone();
        let local_reply = controller_presence_reply();
        let thread = match std::thread::Builder::new()
            .name("hive-controller-presence".into())
            .spawn(move || {
                let result = (|| -> Result<(), String> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| format!("build presence runtime: {error}"))?;
                    let bind = "0.0.0.0:47812"
                        .parse()
                        .map_err(|error| format!("parse presence bind address: {error}"))?;
                    runtime
                        .block_on(run_controller_presence(
                            bind,
                            local_reply,
                            DEFAULT_DISCOVERY_PORT,
                            move |event| {
                                let _ = event_messages.unbounded_send(UiMessage::Presence(event));
                            },
                            command_rx,
                        ))
                        .map_err(|error| error.to_string())
                })();
                if let Err(error) = result {
                    let _ = messages.unbounded_send(UiMessage::PresenceFailed(error));
                }
            }) {
            Ok(thread) => thread,
            Err(error) => {
                startup_event(
                    "error",
                    "presence",
                    &format!("spawn controller presence thread failed: {error}"),
                );
                return;
            }
        };
        self.controller_presence = Some(ControllerPresenceSession {
            commands: command_tx,
            thread: Some(thread),
        });
    }

    fn stop_controller_presence(&mut self) {
        let Some(mut session) = self.controller_presence.take() else {
            return;
        };
        let _ = session.commands.send(ControllerCommand::Shutdown);
        if let Some(thread) = session.thread.take() {
            if thread.join().is_err() {
                startup_event("warn", "presence", "controller presence thread panicked");
            }
        }
        self.discovering = false;
    }

    fn request_controller_reconcile(&mut self, cx: &mut Context<Self>) {
        if self.model.agent_enabled || self.discovering {
            return;
        }
        if self.controller_presence.is_none() {
            self.start_controller_presence();
        }
        if let Some(session) = &self.controller_presence {
            if session
                .commands
                .send(ControllerCommand::ReconcileNow)
                .is_ok()
            {
                self.discovering = true;
                self.launch_notice = Some("正在搜索局域网设备…".into());
            }
        }
        cx.notify();
    }

    fn discovery_summary(&self) -> String {
        if self.discovered.is_empty() {
            "未发现远程被控端；请确认对方已开启被控并放行防火墙".into()
        } else if self.online_controllers > 0 {
            format!(
                "发现 {} 台在线被控端 · {} 台控制端在线",
                self.discovered.len(),
                self.online_controllers
            )
        } else {
            format!("发现 {} 台在线被控端", self.discovered.len())
        }
    }

    fn on_message(&mut self, message: UiMessage, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.agent_enabled
            && !self.service_managed
            && self
                .local_agent
                .as_mut()
                .is_some_and(|agent| !agent.running())
        {
            self.local_agent = None;
            self.set_agent_enabled(false);
            self.model.agent_sink = "控制端模式（本机被控已退出）".into();
            self.alert_notice = Some("本机被控进程已退出；已切回控制端模式。".into());
            self.model.status_message = "本机被控进程已退出".into();
            self.start_controller_presence();
        }
        if self.model.agent_enabled
            && !matches!(
                &message,
                UiMessage::LocalSinkStatus(_) | UiMessage::LocalPresenceStatus { .. }
            )
        {
            return;
        }
        match message {
            UiMessage::Presence(PresenceEvent::Snapshot(snapshot)) => {
                let PresenceSnapshot {
                    agents,
                    controllers,
                } = snapshot;
                let previous_ids: HashSet<Uuid> = self
                    .discovered
                    .iter()
                    .map(|device| device.agent_id)
                    .collect();
                let previous_controllers = self.online_controllers;
                self.online_controllers = controllers.len();
                let devices: Vec<DiscoveredDevice> = agents
                    .into_iter()
                    .map(|agent| DiscoveredDevice {
                        agent_id: agent.reply.agent_id,
                        address: format!("{}:{}", agent.address.ip(), agent.reply.tcp_port),
                        name: agent.reply.name,
                        displays: agent.reply.displays,
                        sink_status: agent.reply.sink_status,
                    })
                    .collect();
                let current_ids: HashSet<Uuid> =
                    devices.iter().map(|device| device.agent_id).collect();
                self.sync_discovered_devices(devices, window, cx);
                if previous_ids != current_ids || previous_controllers != self.online_controllers {
                    startup_event(
                        "info",
                        "discovery",
                        &format!(
                            "LAN presence snapshot: {} agent(s), {} controller(s)",
                            self.discovered.len(),
                            self.online_controllers
                        ),
                    );
                    if !self.discovering {
                        self.launch_notice = Some(self.discovery_summary());
                    }
                }
            }
            UiMessage::Presence(PresenceEvent::ReconcileStarted) => {
                self.discovering = true;
                self.launch_notice = Some("正在搜索局域网设备…".into());
            }
            UiMessage::Presence(PresenceEvent::ReconcileFinished(result)) => {
                self.discovering = false;
                match result {
                    Ok(()) => {
                        if self
                            .alert_notice
                            .as_deref()
                            .is_some_and(|notice| notice.starts_with("局域网发现"))
                        {
                            self.alert_notice = None;
                        }
                        self.launch_notice = Some(self.discovery_summary());
                    }
                    Err(error) => {
                        startup_event(
                            "warn",
                            "discovery",
                            &format!("LAN discovery reconciliation failed: {error}"),
                        );
                        self.launch_notice = Some(format!("局域网对账失败：{error}"));
                    }
                }
            }
            UiMessage::PresenceFailed(error) => {
                startup_event(
                    "warn",
                    "discovery",
                    &format!("LAN presence listener failed: {error}"),
                );
                if let Some(mut session) = self.controller_presence.take() {
                    if let Some(thread) = session.thread.take() {
                        let _ = thread.join();
                    }
                }
                self.discovering = false;
                self.launch_notice = Some(format!("局域网发现暂不可用：{error}，稍后重试"));
                if !self.model.agent_enabled {
                    let messages = self.messages.clone();
                    std::thread::Builder::new()
                        .name("hive-presence-retry".into())
                        .spawn(move || {
                            std::thread::sleep(Duration::from_secs(1));
                            let _ = messages.unbounded_send(UiMessage::RetryControllerPresence);
                        })
                        .ok();
                }
            }
            UiMessage::RetryControllerPresence => {
                if !self.model.agent_enabled && self.controller_presence.is_none() {
                    self.start_controller_presence();
                }
            }
            UiMessage::LocalPresenceStatus {
                online_controllers,
                controlled,
            } => {
                if self.model.agent_enabled {
                    self.online_controllers = online_controllers;
                    self.controlled = controlled;
                }
            }
            UiMessage::LocalSinkStatus(result) => {
                if self.model.agent_enabled {
                    match result {
                        Ok(snapshot) => {
                            self.model.agent_sink = match snapshot.device {
                                Some(device) => device
                                    .sink_status
                                    .as_ref()
                                    .map(format_sink_status)
                                    .unwrap_or_else(|| "已上线，等待上报 Sink 状态".into()),
                                None => "等待本机 Agent 上线并上报 Sink 状态".into(),
                            };
                        }
                        Err(error) => {
                            startup_event(
                                "warn",
                                "local_agent",
                                &format!("local Agent probe failed: {error}"),
                            );
                        }
                    }
                }
            }
            UiMessage::VerifyDone(result) => {
                let open_console = result.open_console;
                let state = self.apply_verification(&result);
                match state {
                    DeviceAuthState::Available => {
                        self.alert_notice = None;
                        if open_console {
                            self.open_single_console(
                                result.agent_id,
                                result.name.clone(),
                                result.address.clone(),
                                result.password.clone(),
                                cx,
                            );
                        } else {
                            self.launch_notice =
                                Some(format!("{} 认证成功，已加入工作台可用设备", result.name));
                        }
                    }
                    DeviceAuthState::NeedsReauth(reason) => {
                        self.alert_notice = Some(format!(
                            "{} 认证失败：{}。请重新输入密码。",
                            result.name, reason
                        ));
                        self.launch_notice = None;
                    }
                    DeviceAuthState::Error(reason) => {
                        self.alert_notice = Some(format!("{} 连接失败：{}", result.name, reason));
                        self.launch_notice = None;
                    }
                    _ => {}
                }
                self.model.status_message = self
                    .alert_notice
                    .clone()
                    .or_else(|| self.launch_notice.clone())
                    .unwrap_or_default();
            }
            UiMessage::WorkspaceVerifyDone {
                workspace_id,
                results,
            } => {
                self.on_workspace_verify_done(workspace_id, results, cx);
            }
            UiMessage::ConsoleClosed(result) => {
                self.console_running = false;
                self.console_kind = None;
                match result {
                    Ok(()) => {
                        self.launch_notice = Some("控制窗口已关闭".into());
                    }
                    Err(error) => {
                        self.alert_notice = Some(format!("控制窗口异常退出：{error}"));
                        self.launch_notice = None;
                    }
                }
            }
        }
        cx.notify();
    }

    fn sync_discovered_devices(
        &mut self,
        devices: Vec<DiscoveredDevice>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut deduped: HashMap<Uuid, DiscoveredDevice> = HashMap::new();
        for device in devices {
            deduped
                .entry(device.agent_id)
                .and_modify(|existing| {
                    if existing.address.starts_with("127.") && !device.address.starts_with("127.") {
                        *existing = device.clone();
                    }
                })
                .or_insert(device);
        }
        let mut devices: Vec<DiscoveredDevice> = deduped.into_values().collect();
        devices.sort_by_key(|device| device.name.to_lowercase());
        let mut workspaces_changed = false;
        for device in &devices {
            if !self.device_passwords.contains_key(&device.agent_id) {
                let saved = self
                    .connections
                    .for_device(device.agent_id, &device.address)
                    .map(|host| host.password.clone());
                let password = cx.new(|cx| {
                    let state = InputState::new(window, cx)
                        .placeholder("连接密码（可留空）")
                        .masked(true);
                    if let Some(saved) = saved {
                        state.default_value(saved)
                    } else {
                        state
                    }
                });
                self.device_passwords.insert(device.agent_id, password);
            }
            self.device_auth.entry(device.agent_id).or_insert_with(|| {
                if self
                    .connections
                    .is_verified(device.agent_id, &device.address)
                {
                    DeviceAuthState::Available
                } else {
                    DeviceAuthState::Unverified
                }
            });
            workspaces_changed |= self.workspaces.sync_device(
                device.agent_id,
                &normalize_agent_address(&device.address),
                &device.name,
            );
        }
        if workspaces_changed {
            self.workspaces.save();
        }
        self.discovered = devices;
    }

    fn refresh_devices(&mut self, cx: &mut Context<Self>) {
        self.request_controller_reconcile(cx);
    }

    fn device_password(&self, agent_id: Uuid, cx: &Context<Self>) -> String {
        self.device_passwords
            .get(&agent_id)
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn start_verify_device(
        &mut self,
        device: DiscoveredDevice,
        open_console: bool,
        cx: &mut Context<Self>,
    ) {
        if self.model.agent_enabled {
            return;
        }
        let password = self.device_password(device.agent_id, cx);
        self.device_auth
            .insert(device.agent_id, DeviceAuthState::Verifying);
        self.launch_notice = Some(format!("正在验证 {}…", device.name));
        self.alert_notice = None;
        let messages = self.messages.clone();
        let agent_id = device.agent_id;
        let name = device.name.clone();
        let address = normalize_agent_address(&device.address);
        std::thread::Builder::new()
            .name("hive-device-verify".into())
            .spawn(move || {
                let outcome = verify_blocking(&address, &password);
                let _ = messages.unbounded_send(UiMessage::VerifyDone(VerifiedDeviceResult {
                    agent_id,
                    name,
                    address,
                    password,
                    outcome,
                    open_console,
                }));
            })
            .ok();
        cx.notify();
    }

    fn apply_verification(&mut self, result: &VerifiedDeviceResult) -> DeviceAuthState {
        let state = match &result.outcome {
            VerifyOutcome::Ok => {
                self.connections.remember_verified(
                    Some(result.agent_id),
                    &result.address,
                    &result.name,
                    &result.password,
                );
                self.connections.save();
                if self
                    .workspaces
                    .sync_device(result.agent_id, &result.address, &result.name)
                {
                    self.workspaces.save();
                }
                DeviceAuthState::Available
            }
            VerifyOutcome::BadPassword(reason) => DeviceAuthState::NeedsReauth(reason.clone()),
            VerifyOutcome::Unreachable(reason) => {
                DeviceAuthState::Error(format!("离线或不可达：{reason}"))
            }
            VerifyOutcome::Rejected(reason) => DeviceAuthState::Error(reason.clone()),
        };
        self.device_auth.insert(result.agent_id, state.clone());
        state
    }

    fn open_single_console(
        &mut self,
        agent_id: Uuid,
        name: String,
        address: String,
        password: String,
        cx: &mut Context<Self>,
    ) {
        if self.model.agent_enabled {
            return;
        }
        if self.console_running {
            self.alert_notice = Some("同一时间只允许一个控制/工作台窗口，请先关闭当前窗口".into());
            self.launch_notice = None;
            cx.notify();
            return;
        }
        let launch = ConsoleLaunch::single(ConnectRequest {
            address: normalize_agent_address(&address),
            password,
            label: name,
            agent_id: Some(hive_protocol::AgentId(agent_id)),
        });
        self.spawn_console(launch, ConsoleKind::Single(agent_id), cx);
    }

    fn spawn_console(&mut self, launch: ConsoleLaunch, kind: ConsoleKind, cx: &mut Context<Self>) {
        if self.model.agent_enabled {
            return;
        }
        self.console_running = true;
        self.console_kind = Some(kind);
        self.launch_notice = Some(format!("正在打开 {}…", launch.title));
        let messages = self.messages.clone();
        std::thread::Builder::new()
            .name("hive-console-ui".into())
            .spawn(move || {
                let result = hive_console::window::run_launch(Some(launch))
                    .map_err(|error| format!("{error:#}"));
                let _ = messages.unbounded_send(UiMessage::ConsoleClosed(result));
            })
            .ok();
        cx.notify();
    }

    fn apply_agent_settings(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if enabled && self.console_running {
            self.alert_notice = Some("请先关闭当前控制/工作台窗口，再开启本机被控".into());
            self.launch_notice = None;
            cx.notify();
            return;
        }
        // While a controller holds this Agent's lease the machine name and
        // connection password are locked. Re-check the handoff file instead of
        // trusting only the last probe so a click racing the lock cannot slip
        // a change through.
        let controlled_now =
            self.model.agent_enabled && (self.controlled || local_agent_controlled_now());
        if controlled_now && enabled {
            self.alert_notice = Some("本机正在被远程控制，无法修改本机名称和连接密码".into());
            self.launch_notice = None;
            cx.notify();
            return;
        }
        let (name, password, listen) = if controlled_now {
            // Turning the Agent off is still allowed, but preserve the saved
            // identity and secret instead of reading the locked form fields.
            // `read_config_for_ui` also works when the service-owned config is
            // root-only and only its non-secret summary is readable.
            let current = read_config_for_ui().config;
            (current.name, None, current.listen)
        } else {
            let name = self.agent_name.read(cx).value().trim().to_owned();
            let name = if name.is_empty() {
                default_machine_name()
            } else {
                name
            };
            let password_value = self.agent_password.read(cx).value().to_string();
            let password = password_update_value(
                self.agent_password_changed,
                self.agent_password_known,
                self.agent_password_set,
                password_value,
            );
            (name, password, self.agent_listen.clone())
        };
        let update = AgentConfigUpdate {
            enabled,
            listen,
            name: name.clone(),
            password,
        };
        let previous_enabled = self.model.agent_enabled;
        let saved_password = update.password.clone();
        let save_result = save_agent_config(&update);
        if save_result.is_ok() {
            if let Some(password) = saved_password {
                self.agent_password_known = true;
                self.agent_password_set = !password.is_empty();
                self.agent_password_changed = false;
            }
        }
        match save_result {
            Ok(SaveOutcome::Applied) if enabled => {
                // Release UDP 47812 and announce the Controller's departure
                // before the Agent worker starts and takes over the socket.
                self.stop_controller_presence();
                self.set_agent_enabled(true);
                self.model.page = Page::Control;
                self.model.agent_port = listen_port(&update.listen);
                if self.service_managed {
                    self.stop_local_agent();
                    self.model.agent_sink = "等待本机 Agent 服务上线".into();
                    self.launch_notice =
                        Some("已保存本机被控配置，后台服务将启动采集工作进程".into());
                } else {
                    self.stop_local_agent();
                    match LocalAgent::start() {
                        Ok(agent) => {
                            self.local_agent = Some(agent);
                            startup_event("info", "agent", "portable local Agent worker started");
                            self.model.agent_sink = "便携模式已启动，等待本机 Agent 上线".into();
                            self.launch_notice =
                                Some(format!("已开启本机被控：{}（{}）", name, update.listen));
                        }
                        Err(error) => {
                            startup_event(
                                "error",
                                "agent",
                                &format!("portable local Agent start failed: {error:#}"),
                            );
                            self.set_agent_enabled(false);
                            self.model.agent_sink = "控制端模式（本机被控配置已禁用）".into();
                            self.alert_notice = Some(format!("启动本机被控失败：{error:#}"));
                            self.start_controller_presence();
                        }
                    }
                }
                if !self
                    .alert_notice
                    .as_deref()
                    .is_some_and(|alert| alert.starts_with("启动本机被控失败"))
                {
                    self.alert_notice = None;
                }
            }
            Ok(SaveOutcome::Applied) => {
                self.stop_local_agent();
                self.set_agent_enabled(false);
                self.model.agent_sink = "控制端模式（本机被控配置已禁用）".into();
                self.launch_notice = Some("已关闭被控并切换到控制端模式".into());
                self.alert_notice = None;
                self.start_controller_presence();
            }
            Ok(SaveOutcome::ElevationRequested) => {
                if enabled {
                    self.stop_controller_presence();
                    self.model.page = Page::Control;
                }
                self.set_agent_enabled(enabled);
                self.model.agent_sink = if enabled {
                    "等待管理员写入被控配置".into()
                } else {
                    "控制端模式（本机被控配置已禁用）".into()
                };
                self.launch_notice = Some("已请求管理员权限，请在 UAC 提示中确认".into());
                if !enabled {
                    self.start_controller_presence();
                }
            }
            Err(error) => {
                self.set_agent_enabled(previous_enabled);
                self.alert_notice = Some(format!("保存本机被控配置失败：{error:#}"));
            }
        }
        cx.notify();
    }

    fn stop_local_agent(&mut self) {
        if let Some(mut agent) = self.local_agent.take() {
            agent.stop();
            startup_event("info", "agent", "portable local Agent worker stopped");
        }
    }

    fn select_workspace(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.agent_enabled {
            return;
        }
        self.workspaces.active = Some(id);
        self.workspaces.save();
        if let Some(workspace) = self.workspaces.get(id) {
            let name = workspace.name.clone();
            self.selected_template = workspace.template;
            self.workspace_name
                .update(cx, |input, cx| input.set_value(name, window, cx));
        }
        self.alert_notice = None;
        cx.notify();
    }

    fn create_workspace(
        &mut self,
        template: LayoutTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.model.agent_enabled {
            return;
        }
        let id = self.workspaces.create(template);
        self.workspaces.save();
        if let Some(workspace) = self.workspaces.get(id) {
            let name = workspace.name.clone();
            self.workspace_name
                .update(cx, |input, cx| input.set_value(name, window, cx));
        }
        self.launch_notice = Some(format!("已新建 {} 工作台", template.short_label()));
        cx.notify();
    }

    fn rename_workspace(&mut self, cx: &mut Context<Self>) {
        if self.model.agent_enabled {
            return;
        }
        let Some(id) = self.workspaces.active else {
            return;
        };
        let name = self.workspace_name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.alert_notice = Some("工作台名称不能为空".into());
            cx.notify();
            return;
        }
        if let Some(workspace) = self.workspaces.get_mut(id) {
            workspace.name = name;
            self.workspaces.save();
            self.alert_notice = None;
            self.launch_notice = Some("已保存工作台名称".into());
        }
        cx.notify();
    }

    fn delete_active_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.agent_enabled {
            return;
        }
        let Some(id) = self.workspaces.active else {
            return;
        };
        self.workspaces.delete(id);
        self.workspaces.save();
        let name = self
            .workspaces
            .active_workspace()
            .map(|workspace| workspace.name.clone())
            .unwrap_or_default();
        if let Some(workspace) = self.workspaces.active_workspace() {
            self.selected_template = workspace.template;
        }
        self.workspace_name
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.launch_notice = Some("已删除工作台".into());
        cx.notify();
    }

    fn apply_selected_template(&mut self, cx: &mut Context<Self>) {
        if self.model.agent_enabled {
            return;
        }
        let Some(id) = self.workspaces.active else {
            return;
        };
        self.workspaces.set_template(id, self.selected_template);
        self.workspaces.save();
        self.launch_notice = Some(format!(
            "已将当前工作台切换为 {}",
            self.selected_template.label()
        ));
        cx.notify();
    }

    fn assign_device_to_slot(&mut self, slot: usize, agent_id: Uuid, cx: &mut Context<Self>) {
        if self.model.agent_enabled {
            return;
        }
        startup_event(
            "info",
            "workbench",
            &format!("assign device={agent_id} slot={slot}"),
        );
        let Some(workspace_id) = self.workspaces.active else {
            return;
        };
        let Some(device) = self
            .discovered
            .iter()
            .find(|device| device.agent_id == agent_id)
            .cloned()
        else {
            return;
        };
        self.workspaces.assign(
            workspace_id,
            slot,
            agent_id,
            normalize_agent_address(&device.address),
            device.name,
        );
        self.workspaces.save();
        cx.notify();
    }

    fn clear_workspace_slot(&mut self, slot: usize, cx: &mut Context<Self>) {
        if self.model.agent_enabled {
            return;
        }
        let Some(id) = self.workspaces.active else {
            return;
        };
        self.workspaces.clear_slot(id, slot);
        self.workspaces.save();
        cx.notify();
    }

    fn swap_workspace_slots(
        &mut self,
        workspace_id: Uuid,
        from: usize,
        to: usize,
        cx: &mut Context<Self>,
    ) {
        if self.model.agent_enabled || self.workspaces.active != Some(workspace_id) {
            return;
        }
        self.workspaces.swap_slots(workspace_id, from, to);
        self.workspaces.save();
        cx.notify();
    }

    fn launch_workspace(&mut self, workspace_id: Uuid, cx: &mut Context<Self>) {
        if self.model.agent_enabled {
            return;
        }
        if self.console_running {
            self.alert_notice = Some("同一时间只允许一个控制/工作台窗口，请先关闭当前窗口".into());
            cx.notify();
            return;
        }
        let Some(workspace) = self.workspaces.get(workspace_id).cloned() else {
            return;
        };
        let mut unique: Vec<VerifiedDeviceResult> = Vec::new();
        let mut seen = HashSet::new();
        for slot in &workspace.slots {
            let Some(agent_id) = slot.agent_id else {
                continue;
            };
            if !seen.insert(agent_id) {
                continue;
            }
            let (address, name, password) = if let Some(device) = self
                .discovered
                .iter()
                .find(|device| device.agent_id == agent_id)
            {
                let password = self
                    .device_passwords
                    .get(&agent_id)
                    .map(|input| input.read(cx).value().to_string())
                    .or_else(|| {
                        self.connections
                            .for_device(agent_id, &device.address)
                            .map(|host| host.password.clone())
                    })
                    .unwrap_or_default();
                (
                    normalize_agent_address(&device.address),
                    device.name.clone(),
                    password,
                )
            } else {
                let address = slot.address.clone().unwrap_or_default();
                let name = slot.name.clone().unwrap_or_else(|| "未知设备".into());
                let password = self
                    .connections
                    .for_device(agent_id, &address)
                    .map(|host| host.password.clone())
                    .unwrap_or_default();
                (address, name, password)
            };
            unique.push(VerifiedDeviceResult {
                agent_id,
                name,
                address,
                password,
                outcome: VerifyOutcome::Ok,
                open_console: false,
            });
        }
        if unique.is_empty() {
            self.alert_notice = Some("工作台还没有可验证的设备，请先把可用设备拖入槽位".into());
            cx.notify();
            return;
        }
        for item in &unique {
            self.device_auth
                .insert(item.agent_id, DeviceAuthState::Verifying);
        }
        self.launch_notice = Some("正在验证工作台设备…".into());
        self.alert_notice = None;
        let messages = self.messages.clone();
        std::thread::Builder::new()
            .name("hive-workbench-verify".into())
            .spawn(move || {
                let results = verify_many_blocking(unique);
                let _ = messages.unbounded_send(UiMessage::WorkspaceVerifyDone {
                    workspace_id,
                    results,
                });
            })
            .ok();
        cx.notify();
    }

    fn on_workspace_verify_done(
        &mut self,
        workspace_id: Uuid,
        results: Vec<VerifiedDeviceResult>,
        cx: &mut Context<Self>,
    ) {
        if self.model.agent_enabled {
            return;
        }
        let mut failures = Vec::new();
        for result in &results {
            let state = self.apply_verification(result);
            if !matches!(state, DeviceAuthState::Available) {
                failures.push(format!("{}（{}）", result.name, state.label()));
            }
        }
        let Some(workspace) = self.workspaces.get(workspace_id).cloned() else {
            return;
        };
        let mut sessions = Vec::new();
        let mut session_index_by_agent: HashMap<Uuid, usize> = HashMap::new();
        let mut success_by_agent: HashMap<Uuid, String> = HashMap::new();
        let mut failure_by_agent: HashMap<Uuid, String> = HashMap::new();
        for result in &results {
            if matches!(result.outcome, VerifyOutcome::Ok) {
                let index = sessions.len();
                sessions.push(ConnectRequest {
                    address: normalize_agent_address(&result.address),
                    password: result.password.clone(),
                    label: result.name.clone(),
                    agent_id: Some(hive_protocol::AgentId(result.agent_id)),
                });
                session_index_by_agent.insert(result.agent_id, index);
                success_by_agent.insert(result.agent_id, result.name.clone());
            } else {
                let label = self
                    .device_auth
                    .get(&result.agent_id)
                    .map(DeviceAuthState::label)
                    .unwrap_or_else(|| "需重新验证".into());
                failure_by_agent.insert(result.agent_id, label);
            }
        }
        if sessions.is_empty() {
            self.alert_notice = Some(format!(
                "工作台未能启动：{}。请到控制页重新验证密码，槽位已保留。",
                if failures.is_empty() {
                    "没有可用设备".into()
                } else {
                    failures.join("；")
                }
            ));
            self.launch_notice = None;
            cx.notify();
            return;
        }
        let mut slots = Vec::with_capacity(workspace.template.capacity());
        for slot in workspace.slots.iter().take(workspace.template.capacity()) {
            if let Some(agent_id) = slot.agent_id {
                if let Some(index) = session_index_by_agent.get(&agent_id).copied() {
                    let name = success_by_agent
                        .get(&agent_id)
                        .cloned()
                        .or_else(|| slot.name.clone())
                        .unwrap_or_else(|| "设备".into());
                    slots.push(LaunchSlot {
                        label: name,
                        note: None,
                        session_index: Some(index),
                    });
                } else {
                    let label = slot.name.clone().unwrap_or_else(|| "设备".into());
                    let note = failure_by_agent
                        .get(&agent_id)
                        .cloned()
                        .unwrap_or_else(|| "离线或未验证".into());
                    slots.push(LaunchSlot {
                        label,
                        note: Some(note),
                        session_index: None,
                    });
                }
            } else {
                slots.push(LaunchSlot {
                    label: "空槽位".into(),
                    note: Some("等待拖入设备".into()),
                    session_index: None,
                });
            }
        }
        while slots.len() < workspace.template.capacity() {
            slots.push(LaunchSlot {
                label: "空槽位".into(),
                note: Some("等待拖入设备".into()),
                session_index: None,
            });
        }
        let launch = ConsoleLaunch {
            title: format!("HiveControl 控制台 — 工作台: {}", workspace.name),
            layout: workspace.template.console_layout(),
            sessions,
            slots,
            keep_disconnected_slots: true,
        };
        self.alert_notice = if failures.is_empty() {
            None
        } else {
            Some(format!(
                "部分设备未通过验证，对应槽位会保持占位：{}",
                failures.join("；")
            ))
        };
        self.spawn_console(launch, ConsoleKind::Workspace(workspace_id), cx);
    }

    fn focus_console_window(&self) {
        #[cfg(windows)]
        unsafe {
            use windows::core::PCWSTR;
            use windows::Win32::UI::WindowsAndMessaging::{
                FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
            };
            if let Ok(hwnd) = FindWindowW(windows::core::w!("HiveControlConsole"), PCWSTR::null()) {
                if !hwnd.0.is_null() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
        }
    }

    fn slot_state(&self, slot: &WorkspaceSlot) -> DeviceAuthState {
        let Some(agent_id) = slot.agent_id else {
            return DeviceAuthState::Unverified;
        };
        if !self
            .discovered
            .iter()
            .any(|device| device.agent_id == agent_id)
        {
            return DeviceAuthState::Error("离线".into());
        }
        self.device_auth
            .get(&agent_id)
            .cloned()
            .unwrap_or(DeviceAuthState::Unverified)
    }

    fn slot_name(&self, slot: &WorkspaceSlot) -> String {
        slot.agent_id
            .and_then(|agent_id| {
                self.discovered
                    .iter()
                    .find(|device| device.agent_id == agent_id)
                    .map(|device| device.name.clone())
            })
            .or_else(|| slot.name.clone())
            .unwrap_or_else(|| "空槽位".into())
    }

    fn title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let page = self.model.page;
        let dark = self.model.dark;
        TitleBar::new().child(
            h_flex()
                .w_full()
                .h_full()
                .justify_between()
                .pr_2()
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(
                            img(ImageSource::Image(app_icon()))
                                .w(px(18.))
                                .h(px(18.))
                                .flex_shrink_0()
                                .object_fit(ObjectFit::Contain),
                        )
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("HiveControl"))
                        .child(div().text_color(theme.muted_foreground).child("/"))
                        .child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(page_name(page)),
                        ),
                )
                .child(
                    Button::new("theme-toggle")
                        .ghost()
                        .xsmall()
                        .icon(if dark { IconName::Sun } else { IconName::Moon })
                        .tooltip(if dark {
                            "切换到浅色主题"
                        } else {
                            "切换到深色主题"
                        })
                        // TitleBar marks its content area as a drag region.
                        // A blocking hitbox here keeps Windows' WM_NCHITTEST
                        // from returning HTCAPTION for this button, so real
                        // mouse clicks reach GPUI instead of dragging the window.
                        .occlude()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.model.dark = !this.model.dark;
                            theme::apply(this.model.dark, Some(window), cx);
                            this.ui_settings.dark = Some(this.model.dark);
                            let _ = hive_service::ui_settings::save_ui_settings(&this.ui_settings);
                            cx.notify();
                        })),
                ),
        )
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.model.page;
        let theme = cx.theme().clone();
        let nav = |id: &'static str,
                   icon: IconName,
                   target: Page,
                   enabled: bool,
                   cx: &mut Context<Self>| {
            let selected = enabled && page == target;
            h_flex()
                .id(id)
                .h(px(32.))
                .px_2()
                .gap_2()
                .rounded(px(6.))
                .text_color(if selected {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .when(enabled, |element| element.cursor_pointer())
                .when(selected, |element| element.bg(theme.sidebar_accent))
                .when(enabled && !selected, |element| {
                    element.hover(|style| style.bg(theme.accent).text_color(theme.foreground))
                })
                .child(Icon::new(icon).small())
                .child(page_name(target))
                .when(!enabled, |element| {
                    element.child(div().ml_auto().text_xs().child("被控时禁用"))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if enabled {
                        this.model.page = target;
                        cx.notify();
                    }
                }))
        };
        let controller_mode = !self.model.agent_enabled;

        v_flex()
            .w(px(SIDEBAR_W))
            .h_full()
            .flex_none()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .p_2()
            .gap_1()
            .child(nav(
                "nav-control",
                IconName::Monitor,
                Page::Control,
                true,
                cx,
            ))
            .child(nav(
                "nav-groups",
                IconName::Users,
                Page::Groups,
                controller_mode,
                cx,
            ))
            .child(nav(
                "nav-settings",
                IconName::Settings,
                Page::Settings,
                true,
                cx,
            ))
            .child(nav("nav-about", IconName::Info, Page::About, true, cx))
            .child(div().flex_1())
            .child(
                div()
                    .px_2()
                    .pb_1()
                    .text_size(px(11.))
                    .text_color(theme.muted_foreground)
                    .child("Windows x64 · 受信局域网"),
            )
    }

    fn alert_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let alert = self.alert_notice.clone()?;
        let theme = cx.theme().clone();
        Some(
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap_3()
                .p_3()
                .rounded(px(8.))
                .bg(theme.warning)
                .text_color(theme.warning_foreground)
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(alert))
                .child(
                    Button::new("dismiss-alert")
                        .xsmall()
                        .ghost()
                        .label("关闭")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.alert_notice = None;
                            cx.notify();
                        })),
                ),
        )
    }

    fn control_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let agent_enabled = self.model.agent_enabled;
        let agent_address = local_agent_address(&self.agent_listen, self.model.agent_port);
        let agent_sink = self.model.agent_sink.clone();
        let discovering = self.discovering;
        let devices = self.discovered.clone();
        let console_running = self.console_running;
        let controlled = self.controlled;
        let agent_fields_disabled = !agent_enabled || controlled;
        let online_controllers = self.online_controllers;

        let toggle = if agent_enabled {
            Button::new("agent-toggle").danger().label("关闭被控")
        } else {
            Button::new("agent-toggle").primary().label("开启被控")
        }
        .on_click(
            cx.listener(|this, _, _, cx| this.apply_agent_settings(!this.model.agent_enabled, cx)),
        );

        let mut device_rows: Vec<AnyElement> = Vec::new();
        for (index, device) in devices.iter().enumerate() {
            let state = self
                .device_auth
                .get(&device.agent_id)
                .cloned()
                .unwrap_or(DeviceAuthState::Unverified);
            let state_label = state.label();
            let state_color = state.color(&theme);
            let verifying = state.is_verifying();
            let displays = device
                .displays
                .iter()
                .map(|display| format!("{} {}×{}", display.name, display.width, display.height))
                .collect::<Vec<_>>()
                .join(" · ");
            let sink = device
                .sink_status
                .as_ref()
                .map(format_sink_status)
                .unwrap_or_else(|| "等待上报 Sink".into());
            let password_input = self.device_passwords.get(&device.agent_id).cloned();
            let verify_device = device.clone();
            let connect_device = device.clone();
            let verify_label = if state.is_available() {
                "重新验证"
            } else {
                "验证"
            };

            let mut row = h_flex()
                .id(("device-row", index))
                .w_full()
                .px_4()
                .py_3()
                .gap_4()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(0.))
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(device.name.clone()),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(div().size(px(7.)).rounded_full().bg(state_color))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(state_color)
                                                .child(state_label),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(format!("{} · {}", device.address, displays)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("Sink: {sink}")),
                        ),
                );
            if let Some(password_input) = password_input {
                row = row.child(
                    Input::new(&password_input)
                        .w(px(190.))
                        .mask_toggle()
                        .disabled(agent_enabled || verifying),
                );
            }
            row = row.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new(("verify-device", index))
                            .small()
                            .ghost()
                            .label(verify_label)
                            .disabled(agent_enabled || verifying)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_verify_device(verify_device.clone(), false, cx);
                            })),
                    )
                    .child(
                        Button::new(("connect-device", index))
                            .small()
                            .primary()
                            .label(if console_running {
                                "切换连接"
                            } else {
                                "连接"
                            })
                            .disabled(agent_enabled || verifying)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_verify_device(connect_device.clone(), true, cx);
                            })),
                    ),
            );
            device_rows.push(row.into_any_element());
        }

        let device_panel: AnyElement = if agent_enabled {
            group(&theme)
                .p_6()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("被控模式下已禁用局域网搜索与连接。已保存的设备密码、认证记录和工作台配置保持不变。"),
                )
                .into_any_element()
        } else {
            group(&theme)
                .overflow_hidden()
                .when(device_rows.is_empty(), |element| {
                    element.child(
                        div()
                            .p_6()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("尚未发现可被控设备。请确认对方已开启被控并放行防火墙端口。"),
                    )
                })
                .children(device_rows)
                .into_any_element()
        };

        let mut root = v_flex().size_full().overflow_y_scrollbar().child(
            v_flex()
                .w_full()
                .max_w(px(980.))
                .mx_auto()
                .p_6()
                .gap_4()
                .child(page_heading(
                    "控制中心",
                    if agent_enabled {
                        "被控端模式：本机被控可用，控制端专属功能已禁用且配置保留"
                    } else {
                        "控制端模式：发现并连接局域网被控端；本机被控配置保留但已禁用"
                    },
                    &theme,
                )),
        );
        if let Some(alert) = self.alert_banner(cx) {
            root = root.child(
                v_flex()
                    .w_full()
                    .max_w(px(980.))
                    .mx_auto()
                    .px_6()
                    .child(alert),
            );
        }
        root.child(
            v_flex()
                .w_full()
                .max_w(px(980.))
                .mx_auto()
                .px_6()
                .pb_6()
                .gap_4()
                .child(
                    group(&theme)
                        .p_4()
                        .gap_4()
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child("本机被控"),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(theme.muted_foreground)
                                                .child(if agent_enabled && controlled {
                                                    "本机正在被远程控制：本机名称和连接密码已锁定，断开控制连接后可修改。"
                                                } else if agent_enabled {
                                                    "已开启。启动、状态变化、定时心跳和关闭时都会向局域网广播本机状态。"
                                                } else {
                                                    "当前为控制端模式。下方被控配置保留但已禁用；点击「开启被控」可切换。"
                                                }),
                                        ),
                                )
                                .child(toggle),
                        )
                        .child(divider(&theme))
                        .child(
                            h_flex()
                                .w_full()
                                .gap_4()
                                .items_end()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .gap_1()
                                        .child(field_label("本机名称", &theme))
                                        .child(
                                            Input::new(&self.agent_name)
                                                .w_full()
                                                .disabled(agent_fields_disabled),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .w(px(260.))
                                        .gap_1()
                                        .child(field_label("连接密码", &theme))
                                        .child(
                                            Input::new(&self.agent_password)
                                                .w_full()
                                                .mask_toggle()
                                                .disabled(agent_fields_disabled),
                                        ),
                                )
                                .child(
                                    Button::new("save-agent")
                                        .primary()
                                        .label(if controlled {
                                            "被控中已锁定"
                                        } else if agent_enabled {
                                            "保存设置"
                                        } else {
                                            "被控已禁用"
                                        })
                                        .disabled(agent_fields_disabled)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.apply_agent_settings(this.model.agent_enabled, cx);
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("本机地址：")
                                .child(
                                    div()
                                        .text_color(theme.foreground)
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(agent_address),
                                )
                                .child("· 密码留空表示无密码"),
                        )
                        .child(info_row("当前状态", &agent_sink, &theme))
                        .when(agent_enabled, |element| {
                            element
                                .child(info_row(
                                    "在线控制端（只读）",
                                    &format!("{online_controllers} 台"),
                                    &theme,
                                ))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("被控端只统计在线控制端数量，不接收设备清单，也不执行局域网搜索。"),
                                )
                        }),
                )
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child("局域网可被控设备"),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child(if agent_enabled {
                                            "被控端模式不搜索其他电脑；此功能区已禁用，已有数据不会清空"
                                        } else {
                                            "设备名称由被控端自己设置；输入密码验证成功后标记为可用"
                                        }),
                                ),
                        )
                        .child(
                            Button::new("discover-agents")
                                .small()
                                .ghost()
                                .label(if agent_enabled {
                                    "已禁用"
                                } else if discovering {
                                    "搜索中…"
                                } else {
                                    "刷新发现"
                                })
                                .disabled(agent_enabled || discovering)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_devices(cx);
                                })),
                        ),
                )
                .child(device_panel)
                .when_some(self.launch_notice.clone(), |element, notice| {
                    element.child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(notice),
                    )
                }),
        )
        .into_any_element()
    }

    fn groups_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let weak = cx.entity().downgrade();
        let active_id = self.workspaces.active;
        let active_workspace = self.workspaces.active_workspace().cloned();
        let selected_template = self.selected_template;
        let console_running = self.console_running;

        let template_cards: Vec<AnyElement> = LayoutTemplate::ALL
            .iter()
            .copied()
            .enumerate()
            .map(|(index, template)| {
                let selected = template == selected_template;
                v_flex()
                    .id(("layout-template", index))
                    .w(px(132.))
                    .p_2()
                    .gap_1()
                    .rounded(px(7.))
                    .border_1()
                    .border_color(if selected {
                        theme.primary
                    } else {
                        theme.border
                    })
                    .bg(if selected {
                        theme.accent
                    } else {
                        theme.colors.list
                    })
                    .cursor_pointer()
                    .child(template_preview(template, 112., 56., &theme, selected))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(template.short_label()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{} 屏", template.capacity())),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_template = template;
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect();

        let workspace_rows: Vec<AnyElement> = self
            .workspaces
            .items
            .iter()
            .enumerate()
            .map(|(index, workspace)| {
                let selected = Some(workspace.id) == active_id;
                let id = workspace.id;
                let assigned = workspace
                    .slots
                    .iter()
                    .filter(|slot| slot.agent_id.is_some())
                    .count();
                h_flex()
                    .id(("workspace-row", index))
                    .w_full()
                    .px_2()
                    .py_2()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .justify_between()
                    .items_center()
                    .when(selected, |element| element.bg(theme.sidebar_accent))
                    .hover(|style| style.bg(theme.accent))
                    .child(
                        v_flex()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .overflow_hidden()
                                    .child(workspace.name.clone()),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                format!(
                                    "{} · {}/{} 槽位",
                                    workspace.template.short_label(),
                                    assigned,
                                    workspace.template.capacity()
                                ),
                            )),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_workspace(id, window, cx);
                    }))
                    .into_any_element()
            })
            .collect();

        let available_devices: Vec<DiscoveredDevice> = self
            .discovered
            .iter()
            .filter(|device| {
                self.device_auth
                    .get(&device.agent_id)
                    .is_some_and(DeviceAuthState::is_available)
            })
            .cloned()
            .collect();
        let pending_devices: Vec<DiscoveredDevice> = self
            .discovered
            .iter()
            .filter(|device| {
                !self
                    .device_auth
                    .get(&device.agent_id)
                    .is_some_and(DeviceAuthState::is_available)
            })
            .cloned()
            .collect();

        let available_cards: Vec<AnyElement> = if available_devices.is_empty() {
            vec![div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("暂无可用设备：请先在控制页完成密码验证")
                .into_any_element()]
        } else {
            available_devices
                .iter()
                .enumerate()
                .map(|(index, device)| {
                    let label = device.name.clone();
                    let address = device.address.clone();
                    let agent_id = device.agent_id;
                    let selected = self.selected_device == Some(agent_id);
                    h_flex()
                        .id(("device-drag", index))
                        .w_full()
                        .px_2()
                        .py_2()
                        .gap_2()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(if selected {
                            theme.primary
                        } else {
                            theme.border
                        })
                        .bg(if selected {
                            theme.accent
                        } else {
                            theme.colors.list
                        })
                        .cursor_pointer()
                        .child(
                            v_flex()
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(label.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(address),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            startup_event(
                                "info",
                                "workbench",
                                &format!("select device {agent_id}"),
                            );
                            this.selected_device = if this.selected_device == Some(agent_id) {
                                None
                            } else {
                                Some(agent_id)
                            };
                            cx.notify();
                        }))
                        .on_drag(
                            DeviceDrag {
                                agent_id,
                                label: label.clone(),
                            },
                            |drag, _, _, cx| {
                                startup_event(
                                    "info",
                                    "workbench",
                                    &format!("drag start {}", drag.label),
                                );
                                let label = drag.label.clone();
                                cx.new(|_| DragChip { label })
                            },
                        )
                        .into_any_element()
                })
                .collect()
        };

        let pending_rows: Vec<AnyElement> = pending_devices
            .iter()
            .enumerate()
            .map(|(index, device)| {
                let state = self
                    .device_auth
                    .get(&device.agent_id)
                    .cloned()
                    .unwrap_or(DeviceAuthState::Unverified);
                let color = state.color(&theme);
                let label = state.label();
                let verifying = state.is_verifying();
                let password_input = self.device_passwords.get(&device.agent_id).cloned();
                let verify_device = device.clone();
                let mut row = v_flex()
                    .id(("pending-device", index))
                    .w_full()
                    .p_2()
                    .gap_1()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(device.name.clone()),
                            )
                            .child(div().text_xs().text_color(color).child(label)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(device.address.clone()),
                    );
                if let Some(password_input) = password_input {
                    row = row.child(
                        Input::new(&password_input)
                            .w_full()
                            .mask_toggle()
                            .disabled(verifying),
                    );
                }
                row.child(
                    Button::new(("pending-verify", index))
                        .small()
                        .primary()
                        .label(if verifying {
                            "验证中…"
                        } else {
                            "重新验证"
                        })
                        .disabled(verifying)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_verify_device(verify_device.clone(), false, cx);
                        })),
                )
                .into_any_element()
            })
            .collect();

        let mut pool_panel = v_flex()
            .w(px(272.))
            .flex_none()
            .gap_3()
            .child(
                group(&theme)
                    .p_2()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("工作台列表"),
                            )
                            .child(
                                Button::new("new-workspace")
                                    .xsmall()
                                    .primary()
                                    .label("新建")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.create_workspace(selected_template, window, cx);
                                    })),
                            ),
                    )
                    .when(workspace_rows.is_empty(), |element| {
                        element.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("选择上方布局模板后点击「新建」"),
                        )
                    })
                    .children(workspace_rows)
                    .child(divider(&theme))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Input::new(&self.workspace_name).flex_1())
                            .child(
                                Button::new("rename-workspace")
                                    .small()
                                    .ghost()
                                    .label("改名")
                                    .disabled(active_id.is_none())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.rename_workspace(cx);
                                    })),
                            ),
                    ),
            )
            .child(
                group(&theme)
                    .p_2()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("可用设备（可拖拽）"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("拖拽设备到槽位；或点击选中设备后在槽位点「放入」"),
                    )
                    .child(v_flex().w_full().gap_2().children(available_cards)),
            );
        if !pending_rows.is_empty() {
            pool_panel = pool_panel.child(
                group(&theme)
                    .p_2()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("待验证 / 需处理设备"),
                    )
                    .children(pending_rows),
            );
        }
        pool_panel = pool_panel.child(
            div()
                .id("slot-trash")
                .w_full()
                .p_2()
                .rounded(px(6.))
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("把已放置的槽位拖到这里可移除")
                .on_drop({
                    let this = weak.clone();
                    move |drag: &SlotDrag, _, cx| {
                        let this = this.clone();
                        let slot = drag.slot;
                        let _ = this.update(cx, |this, cx| {
                            this.clear_workspace_slot(slot, cx);
                        });
                    }
                }),
        );

        let workspace_panel: AnyElement = if let Some(workspace) = active_workspace {
            let workspace_id = workspace.id;
            let rects = workspace.template.slot_rects();
            let slots: Vec<AnyElement> = rects
                .iter()
                .enumerate()
                .map(|(slot_index, rect)| {
                    let slot = workspace.slots.get(slot_index).cloned().unwrap_or_default();
                    let state = self.slot_state(&slot);
                    let color = if slot.is_empty() {
                        theme.muted_foreground
                    } else {
                        state.color(&theme)
                    };
                    let label = self.slot_name(&slot);
                    let address = slot.address.clone().unwrap_or_default();
                    let note = if slot.is_empty() {
                        "拖入可用设备".to_owned()
                    } else {
                        state.label()
                    };
                    let left = rect.x * CANVAS_W + SLOT_GAP / 2.0;
                    let top = rect.y * CANVAS_H + SLOT_GAP / 2.0;
                    let width = (rect.w * CANVAS_W - SLOT_GAP).max(36.0);
                    let height = (rect.h * CANVAS_H - SLOT_GAP).max(32.0);
                    let mut slot_element = v_flex()
                        .id(("workspace-slot", slot_index))
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(width))
                        .h(px(height))
                        .p_2()
                        .gap_1()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(color)
                        .bg(theme.colors.list)
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .overflow_hidden()
                                        .child(label.clone()),
                                )
                                .when(!slot.is_empty(), |element| {
                                    element.child(
                                        Button::new(("slot-clear", slot_index))
                                            .xsmall()
                                            .ghost()
                                            .label("×")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.clear_workspace_slot(slot_index, cx);
                                            })),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .overflow_hidden()
                                .child(if address.is_empty() {
                                    format!("槽位 {}", slot_index + 1)
                                } else {
                                    address
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(color)
                                .overflow_hidden()
                                .child(note),
                        );
                    if let Some(selected_device) = self.selected_device {
                        slot_element = slot_element.child(
                            Button::new(("slot-assign", slot_index))
                                .xsmall()
                                .primary()
                                .label("放入")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.assign_device_to_slot(slot_index, selected_device, cx);
                                })),
                        );
                    }
                    if !slot.is_empty() {
                        let drag_label = label.clone();
                        slot_element = slot_element.on_drag(
                            SlotDrag {
                                workspace_id,
                                slot: slot_index,
                                label: drag_label,
                            },
                            |drag, _, _, cx| {
                                let label = drag.label.clone();
                                cx.new(|_| DragChip { label })
                            },
                        );
                    }
                    slot_element = slot_element
                        .on_drop({
                            let this = weak.clone();
                            move |drag: &DeviceDrag, _, cx| {
                                let this = this.clone();
                                let agent_id = drag.agent_id;
                                let _ = this.update(cx, |this, cx| {
                                    this.assign_device_to_slot(slot_index, agent_id, cx);
                                });
                            }
                        })
                        .on_drop({
                            let this = weak.clone();
                            move |drag: &SlotDrag, _, cx| {
                                let this = this.clone();
                                let drag = drag.clone();
                                let _ = this.update(cx, |this, cx| {
                                    this.swap_workspace_slots(
                                        drag.workspace_id,
                                        drag.slot,
                                        slot_index,
                                        cx,
                                    );
                                });
                            }
                        });
                    slot_element.into_any_element()
                })
                .collect();

            let template_diff = workspace.template != selected_template;
            v_flex()
                .flex_1()
                .min_w(px(0.))
                .gap_3()
                .child(
                    group(&theme)
                        .p_3()
                        .gap_3()
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .gap_3()
                                .child(
                                    v_flex()
                                        .min_w(px(0.))
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_lg()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(workspace.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(format!(
                                                    "{} · {}",
                                                    workspace.template.label(),
                                                    workspace.template.description()
                                                )),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .when(template_diff, |element| {
                                            element.child(
                                                Button::new("apply-template")
                                                    .small()
                                                    .ghost()
                                                    .label(format!(
                                                        "套用 {}",
                                                        selected_template.short_label()
                                                    ))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.apply_selected_template(cx);
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("delete-workspace")
                                                .small()
                                                .danger()
                                                .label("删除")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.delete_active_workspace(window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("start-workspace")
                                                .small()
                                                .primary()
                                                .label(if console_running {
                                                    "控制窗口运行中"
                                                } else {
                                                    "启动工作台"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.launch_workspace(workspace_id, cx);
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("拖设备到槽位 → 槽位间拖动可互换 → 同一设备可重复放置"),
                        ),
                )
                .child(
                    group(&theme).p_3().child(
                        div().w_full().overflow_x_scrollbar().child(
                            div()
                                .relative()
                                .w(px(CANVAS_W))
                                .h(px(CANVAS_H))
                                .rounded(px(6.))
                                .bg(theme.colors.muted)
                                .children(slots),
                        ),
                    ),
                )
                .into_any_element()
        } else {
            group(&theme)
                .flex_1()
                .p_8()
                .items_center()
                .justify_center()
                .child(
                    v_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_lg()
                                .font_weight(FontWeight::MEDIUM)
                                .child("还没有工作台"),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("在上方选择布局模板，然后在左侧点击「新建」"),
                        ),
                )
                .into_any_element()
        };

        let mut sections: Vec<AnyElement> = vec![v_flex()
            .w_full()
            .p_6()
            .gap_4()
            .child(page_heading(
                "工作台与布局",
                "布局只是模板；同一模板可以创建多个工作台实例，编排后启动独立控制窗口",
                &theme,
            ))
            .into_any_element()];
        if let Some(alert) = self.alert_banner(cx) {
            sections.push(v_flex().w_full().px_6().child(alert).into_any_element());
        }
        sections.push(
            v_flex()
                .w_full()
                .px_6()
                .pb_6()
                .gap_4()
                .child(
                    v_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child("布局模板"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("选择模板后点击左侧「新建」创建实例"),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .flex_wrap()
                                .gap_2()
                                .children(template_cards),
                        ),
                )
                .child(
                    h_flex()
                        .w_full()
                        .gap_4()
                        .items_start()
                        .child(pool_panel)
                        .child(workspace_panel),
                )
                .into_any_element(),
        );
        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .children(sections)
            .into_any_element()
    }

    fn settings_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let controller_enabled = !self.model.agent_enabled;
        let unsupported_names: Vec<&str> = hive_service::video_quality::QUALITY_PRESETS
            .iter()
            .enumerate()
            .filter(|(index, _)| !self.quality_supported[*index])
            .map(|(_, preset)| preset.name)
            .collect();
        let probe_summary = if unsupported_names.is_empty() {
            "启动检测：当前设备支持全部 5 档画质。".to_owned()
        } else {
            format!(
                "启动检测：当前设备可能不支持 {}，已在控制窗口自动禁用。",
                unsupported_names.join("、")
            )
        };
        let quality_rows: Vec<AnyElement> = hive_service::video_quality::QUALITY_PRESETS
            .iter()
            .enumerate()
            .map(|(index, preset)| {
                let visible = self.ui_settings.quality.visible[index];
                let supported = self.quality_supported[index];
                let profile = preset.profile;
                let spec_text = if supported {
                    theme.foreground
                } else {
                    theme.muted_foreground
                };
                let spec = |text: String| {
                    div()
                        .px_2()
                        .py_1()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(theme.border)
                        .text_xs()
                        .text_color(spec_text)
                        .child(text)
                };
                v_flex()
                    .w_full()
                    .p_3()
                    .gap_2()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_3()
                            .child(
                                Checkbox::new(("quality-visible", index))
                                    .label("控制窗口显示")
                                    .checked(visible)
                                    .disabled(!controller_enabled || !supported)
                                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                        this.ui_settings.quality.visible[index] = *checked;
                                        let _ = hive_service::ui_settings::save_ui_settings(
                                            &this.ui_settings,
                                        );
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(preset.name),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if supported {
                                        theme.success
                                    } else {
                                        theme.danger
                                    })
                                    .child(if supported {
                                        "启动检测可用"
                                    } else {
                                        "启动检测：当前设备可能不支持，已禁用"
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(spec(format!(
                                "分辨率 {} × {}",
                                profile.max_width, profile.max_height
                            )))
                            .child(spec(format!("帧率 {} fps", profile.max_fps)))
                            .child(spec(format!(
                                "码率上限 {} Mbps",
                                format_quality_mbps(profile.max_kbps)
                            ))),
                    )
                    .into_any_element()
            })
            .collect();
        let field_controls: Vec<AnyElement> = (0..hive_service::ui_settings::OVERLAY_FIELD_COUNT)
            .map(|index| {
                let checked = self.ui_settings.overlay_fields.enabled(index);
                Checkbox::new(("overlay-field", index))
                    .label(hive_service::ui_settings::OVERLAY_FIELD_LABELS[index])
                    .checked(checked)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        this.ui_settings.overlay_fields.set(index, *checked);
                        let _ = hive_service::ui_settings::save_ui_settings(&this.ui_settings);
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect();
        let sample_lines = [
            "名称: PC-Work-01",
            "分辨率: 1920×1080",
            "编码: H.264",
            "FPS: 30 fps",
            "延迟: 12 ms",
            "码率: 2.3 Mbit/s",
            "重放: KM04 硬件",
        ];
        let preview_lines: Vec<&str> = (0..hive_service::ui_settings::OVERLAY_FIELD_COUNT)
            .filter(|index| self.ui_settings.overlay_fields.enabled(*index))
            .map(|index| sample_lines[index])
            .collect();
        let preview_opacity = f32::from(self.ui_settings.overlay_opacity_percent) / 100.0;
        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .max_w(px(760.))
                    .w_full()
                    .mx_auto()
                    .p_6()
                    .gap_4()
                    .child(page_heading(
                        "设置",
                        if controller_enabled {
                            "画质档位、浮框、热键和保存位置"
                        } else {
                            "被控端模式：控制端专属设置已禁用，原配置保留"
                        },
                        &theme,
                    ))
                    .when(!controller_enabled, |element| {
                        element.child(
                            group(&theme).p_3().child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("当前为被控端。视频档位与热键仅用于控制端，现已置灰禁用；切回控制端模式后恢复生效。"),
                            ),
                        )
                    })
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("画质档位（控制端）"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("5 档画质统一用于所有布局与单机/多机/放大视图。每档的分辨率、帧率与码率固定，控制窗口以 ButtonGroup 供用户选择；勾选“控制窗口显示”决定哪些档位出现。软件启动时会短暂检测本机编解码能力，可能不支持的档位会自动禁用。"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(probe_summary),
                            )
                            .children(quality_rows),
                    )
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("控制窗口浮框"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("显示项目与背景透明度修改后实时同步到控制窗口；浮框位置在控制窗口标题栏选择（隐藏 / 左上 / 右上 / 左下 / 右下）。"),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .flex_wrap()
                                    .gap_4()
                                    .children(field_controls),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap_4()
                                    .child(div().text_sm().child("背景透明度"))
                                    .child(
                                        div()
                                            .w(px(260.))
                                            .child(Slider::new(&self.overlay_opacity_slider)),
                                    )
                                    .child(
                                        div()
                                            .w(px(48.))
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .child(format!(
                                                "{}%",
                                                self.ui_settings.overlay_opacity_percent
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("预览（左暗右亮背景，实际效果以控制窗口为准）"),
                            )
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .h(px(132.))
                                    .rounded(px(6.))
                                    .overflow_hidden()
                                    .border_1()
                                    .border_color(theme.border)
                                    .child(
                                        h_flex()
                                            .size_full()
                                            .child(div().flex_1().h_full().bg(rgb(0x1b2028)))
                                            .child(div().flex_1().h_full().bg(rgb(0xd9dde3))),
                                    )
                                    .child(
                                        v_flex()
                                            .absolute()
                                            .right(px(10.))
                                            .top(px(10.))
                                            .gap(px(2.))
                                            .p_2()
                                            .rounded(px(6.))
                                            .bg(theme.popover.opacity(preview_opacity))
                                            .border_1()
                                            .border_color(theme.input)
                                            .text_xs()
                                            .text_color(theme.popover_foreground)
                                            .when(preview_lines.is_empty(), |element| {
                                                element.child("未选择显示项目")
                                            })
                                            .children(preview_lines.into_iter().map(|line| {
                                                div().child(line)
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("默认热键（控制端）"))
                            .child(info_row("模式", "Ctrl+Alt+Shift+1 / 2 / 3 / 4", &theme))
                            .child(info_row(
                                "暂停与释放",
                                "Ctrl+Alt+Shift+P / Ctrl+Alt+Shift+Backspace",
                                &theme,
                            ))
                            .child(info_row(
                                "布局与焦点",
                                "Ctrl+Alt+Shift+F1 / F4 / F9，左右方向键切换焦点",
                                &theme,
                            ))
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .child("全局修饰键固定为 Ctrl+Alt+Shift；修改后重新打开控制台生效"),
                                    )
                                    .child(
                                        Button::new("edit-hotkeys")
                                            .small()
                                            .ghost()
                                            .label(if controller_enabled {
                                                "编辑热键配置"
                                            } else {
                                                "被控模式下已禁用"
                                            })
                                            .disabled(!controller_enabled)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                match hive_input::ensure_hotkey_config() {
                                                    Ok(path) => {
                                                        let launch = std::process::Command::new("notepad.exe")
                                                            .arg(&path)
                                                            .spawn();
                                                        this.model.status_message = match launch {
                                                            Ok(_) => format!("已打开热键配置：{}", path.display()),
                                                            Err(error) => format!("打开热键配置失败：{error}"),
                                                        };
                                                    }
                                                    Err(error) => {
                                                        this.model.status_message =
                                                            format!("创建热键配置失败：{error}");
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("日志"))
                            .child(info_row(
                                "Agent / 服务日志",
                                &hive_service::logging::log_dir().display().to_string(),
                                &theme,
                            ))
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .child("自动滚动，最多保留 5 个 4 MiB 历史文件"),
                                    )
                                    .child(
                                        Button::new("open-logs")
                                            .small()
                                            .ghost()
                                            .label("打开日志目录")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let directory = hive_service::logging::log_dir();
                                                let launch = std::fs::create_dir_all(&directory)
                                                    .and_then(|_| {
                                                        std::process::Command::new("explorer.exe")
                                                            .arg(&directory)
                                                            .spawn()
                                                            .map(|_| ())
                                                    });
                                                this.model.status_message = match launch {
                                                    Ok(_) => format!("已打开日志目录：{}", directory.display()),
                                                    Err(error) => format!("打开日志目录失败：{error}"),
                                                };
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn about_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .max_w(px(760.))
                    .w_full()
                    .mx_auto()
                    .p_6()
                    .gap_4()
                    .child(page_heading(
                        "关于 HiveControl",
                        "Windows x64 多机局域网远程控制",
                        &theme,
                    ))
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(info_row("版本", env!("CARGO_PKG_VERSION"), &theme))
                            .child(info_row(
                                "UI 框架",
                                "gpui-kit 0.12（与 uulan 相同的 GPUI 桌面层）",
                                &theme,
                            ))
                            .child(info_row(
                                "开发状态",
                                "真实发现、GPU 视频、工作台布局、多槽位镜像、托盘、剪贴板、分辨率对齐与服务监督器均已接入",
                                &theme,
                            ))
                            .child(info_row(
                                "KM04",
                                "运行库已随包；尚未完成实物能力验收",
                                &theme,
                            )),
                    ),
            )
            .into_any_element()
    }

    fn status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let console_color = if self.console_running {
            theme.success
        } else {
            theme.muted_foreground
        };
        let console_text = if self.model.agent_enabled {
            "被控端模式：控制端功能已禁用".into()
        } else {
            match &self.console_kind {
                Some(ConsoleKind::Single(id)) => self
                    .discovered
                    .iter()
                    .find(|device| device.agent_id == *id)
                    .map(|device| format!("单屏控制：{}", device.name))
                    .unwrap_or_else(|| "单屏控制中".into()),
                Some(ConsoleKind::Workspace(id)) => self
                    .workspaces
                    .get(*id)
                    .map(|workspace| format!("工作台：{}", workspace.name))
                    .unwrap_or_else(|| "工作台运行中".into()),
                None => "控制窗口未打开".into(),
            }
        };
        h_flex()
            .h(px(28.))
            .w_full()
            .px_3()
            .gap_4()
            .items_center()
            .bg(theme.status_bar)
            .border_t_1()
            .border_color(theme.status_bar_border)
            .text_size(px(12.))
            .text_color(theme.muted_foreground)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(div().size(px(7.)).rounded_full().bg(console_color))
                    .child(console_text),
            )
            .when(self.console_running, |element| {
                element.child(
                    Button::new("focus-console")
                        .xsmall()
                        .ghost()
                        .label("显示控制窗口")
                        .on_click(cx.listener(|this, _, _, _| {
                            this.focus_console_window();
                        })),
                )
            })
            .child(if self.model.agent_enabled {
                "被控端在线状态广播已启用".to_owned()
            } else {
                format!(
                    "发现 {} 台{} · 在线控制端 {} 台",
                    self.discovered.len(),
                    if self.discovering {
                        " · 搜索中"
                    } else {
                        ""
                    },
                    self.online_controllers + 1
                )
            })
            .child(if self.model.agent_enabled {
                "允许被控"
            } else {
                "控制端模式"
            })
            .child(div().flex_1())
            .child(
                self.launch_notice
                    .clone()
                    .unwrap_or_else(|| "受信局域网 · 密码认证".into()),
            )
    }
}

impl Drop for MainView {
    fn drop(&mut self) {
        // Controller mode sends three best-effort Bye datagrams and joins the
        // short-lived runtime before the window disappears.
        self.stop_controller_presence();
    }
}

impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let page = self.model.page;
        let content = match page {
            Page::Control => self.control_page(cx),
            Page::Groups if self.model.agent_enabled => self.control_page(cx),
            Page::Groups => self.groups_page(cx),
            Page::Settings => self.settings_page(cx),
            Page::About => self.about_page(cx),
        };
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.title_bar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .child(self.sidebar(cx))
                    .child(div().flex_1().min_w(px(0.)).h_full().child(content)),
            )
            .child(self.status_bar(cx))
    }
}

fn page_name(page: Page) -> &'static str {
    match page {
        Page::Control => "控制",
        Page::Groups => "工作台",
        Page::Settings => "设置",
        Page::About => "关于",
    }
}

fn page_heading(title: &'static str, subtitle: &'static str, theme: &Theme) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(
            div()
                .text_xl()
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(subtitle),
        )
}

fn group(theme: &Theme) -> Div {
    v_flex()
        .rounded(px(8.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.colors.list)
}

fn divider(theme: &Theme) -> impl IntoElement {
    div().w_full().h_px().bg(theme.border)
}

fn field_label(label: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .text_sm()
        .text_color(theme.muted_foreground)
        .child(label)
}

fn info_row(label: &'static str, value: &str, theme: &Theme) -> impl IntoElement {
    h_flex()
        .w_full()
        .justify_between()
        .items_center()
        .gap_4()
        .child(
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(
            div()
                .text_sm()
                .text_align(TextAlign::Right)
                .child(value.to_owned()),
        )
}

fn template_preview(
    template: LayoutTemplate,
    width: f32,
    height: f32,
    theme: &Theme,
    selected: bool,
) -> Div {
    let rects = template.slot_rects();
    let cells = rects.into_iter().map(|rect| {
        div()
            .absolute()
            .left(px(rect.x * width + 1.0))
            .top(px(rect.y * height + 1.0))
            .w(px((rect.w * width - 2.0).max(2.0)))
            .h(px((rect.h * height - 2.0).max(2.0)))
            .rounded(px(2.))
            .bg(theme.accent)
            .border_1()
            .border_color(if selected {
                theme.primary
            } else {
                theme.border
            })
    });
    div()
        .relative()
        .w(px(width))
        .h(px(height))
        .rounded(px(4.))
        .bg(theme.colors.muted)
        .overflow_hidden()
        .children(cells)
}

fn format_sink_status(status: &SinkStatus) -> String {
    let desired = match status.desired {
        SinkSelection::Software => "软件重放",
        SinkSelection::Km04 => "KM04 硬件重放",
        SinkSelection::Km04WithSoftwareFallback => "KM04 硬件重放（允许回退）",
    };
    let active = match status.active {
        Some(SinkKind::Software) => "软件重放",
        Some(SinkKind::Km04) => "KM04 硬件重放",
        None => "未检测到 KM04",
    };
    let mut summary = format!("{active}（期望：{desired}）");
    if status.fallback_active {
        summary.push_str(" · 软件回退中");
    }
    if status.faulted {
        summary.push_str(" · 故障锁定");
    }
    if status.error_count > 0 {
        summary.push_str(&format!(" · 可能被拦截 错误计数 {}", status.error_count));
    }
    if !status.hardware_present && status.desired != SinkSelection::Software {
        summary.push_str(" · 未检测到硬件");
    }
    summary
}

fn controller_presence_reply() -> DiscoveryReply {
    DiscoveryReply {
        version: DISCOVERY_VERSION,
        agent_id: hive_service::config::stable_machine_id(),
        tcp_port: 0,
        media_port: 0,
        name: default_machine_name(),
        displays: Vec::new(),
        agent_enabled: false,
        sink_status: None,
    }
}

/// Agent mode cannot bind UDP 47812 (the worker owns it), so local Sink status
/// is read with a loopback-only Query. Passing an explicit loopback bind keeps
/// `discover_once` from opening any LAN broadcast sockets.
fn start_local_sink_probe(
    sender: futures_mpsc::UnboundedSender<UiMessage>,
    enabled: Arc<AtomicBool>,
) {
    // The presence handoff file is cheap to read, so poll it on its own fast
    // thread: the controlled lock (name/password disabled) must react within
    // a fraction of a second rather than wait for the slower loopback device
    // discovery probe.
    let presence_sender = sender.clone();
    let presence_enabled = Arc::clone(&enabled);
    std::thread::Builder::new()
        .name("hive-local-presence-probe".into())
        .spawn(move || loop {
            if presence_enabled.load(Ordering::SeqCst) {
                let presence = hive_service::config::read_presence_status()
                    .filter(|status| status.enabled && status.is_fresh(10_000));
                let message = UiMessage::LocalPresenceStatus {
                    online_controllers: presence
                        .as_ref()
                        .map(|status| status.controllers)
                        .unwrap_or(0),
                    controlled: presence.as_ref().is_some_and(|status| status.controlled),
                };
                if presence_sender.unbounded_send(message).is_err() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        })
        .ok();
    std::thread::Builder::new()
        .name("hive-local-sink-probe".into())
        .spawn(move || loop {
            if enabled.load(Ordering::SeqCst) {
                let result = probe_local_sink();
                if sender
                    .unbounded_send(UiMessage::LocalSinkStatus(result))
                    .is_err()
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        })
        .ok();
}

fn probe_local_sink() -> Result<LocalSinkSnapshot, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("build local probe runtime: {error}"))?;
    let target = std::net::SocketAddr::from(([127, 0, 0, 1], DEFAULT_DISCOVERY_PORT));
    let found = runtime
        .block_on(discover_once(
            "127.0.0.1:0"
                .parse()
                .map_err(|error| format!("bind loopback discovery socket: {error}"))?,
            &[target],
            Duration::from_millis(250),
        ))
        .map_err(|error| error.to_string())?;
    let device = found
        .into_iter()
        .find(|agent| agent.reply.agent_enabled)
        .map(|agent| DiscoveredDevice {
            agent_id: agent.reply.agent_id,
            address: format!("{}:{}", agent.address.ip(), agent.reply.tcp_port),
            name: agent.reply.name,
            displays: agent.reply.displays,
            sink_status: agent.reply.sink_status,
        });
    Ok(LocalSinkSnapshot { device })
}

fn local_agent_controlled_now() -> bool {
    hive_service::config::read_presence_status()
        .filter(|status| status.enabled && status.is_fresh(10_000))
        .is_some_and(|status| status.controlled)
}

async fn verify_credentials_async(address: &str, password: &str) -> VerifyOutcome {
    match tokio::time::timeout(
        Duration::from_secs(3),
        AgentClient::verify(address, password),
    )
    .await
    {
        Ok(Ok(_client)) => VerifyOutcome::Ok,
        Ok(Err(ClientError::Rejected(ControlReject::BadPassword))) => {
            VerifyOutcome::BadPassword("密码错误".into())
        }
        Ok(Err(ClientError::Rejected(ControlReject::Occupied))) => {
            VerifyOutcome::Rejected("目标正被其他主机控制".into())
        }
        Ok(Err(ClientError::Rejected(ControlReject::RoleLockedAsHost))) => {
            VerifyOutcome::Rejected("对方正在作为主控端使用，暂不能作为被控端".into())
        }
        Ok(Err(ClientError::Rejected(ControlReject::ProtocolMismatch))) => {
            VerifyOutcome::Rejected("协议版本不兼容".into())
        }
        Ok(Err(error)) => VerifyOutcome::Unreachable(error.to_string()),
        Err(_) => VerifyOutcome::Unreachable("连接超时".into()),
    }
}

fn verify_blocking(address: &str, password: &str) -> VerifyOutcome {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return VerifyOutcome::Unreachable("创建验证运行时失败".into());
    };
    runtime.block_on(verify_credentials_async(address, password))
}

fn verify_many_blocking(devices: Vec<VerifiedDeviceResult>) -> Vec<VerifiedDeviceResult> {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return devices
            .into_iter()
            .map(|mut result| {
                result.outcome = VerifyOutcome::Unreachable("创建验证运行时失败".into());
                result
            })
            .collect();
    };
    runtime.block_on(async move {
        let futures = devices.into_iter().map(|result| async move {
            let outcome = verify_credentials_async(&result.address, &result.password).await;
            VerifiedDeviceResult { outcome, ..result }
        });
        join_all(futures).await
    })
}

#[cfg(test)]
mod service_state_tests {
    use super::{device_is_local, password_update_value, sc_query_indicates_running};

    #[test]
    fn password_update_preserves_unreadable_existing_secret() {
        assert_eq!(
            password_update_value(false, false, true, String::new()),
            None
        );
        assert_eq!(
            password_update_value(true, false, true, "new".into()),
            Some("new".into())
        );
        assert_eq!(
            password_update_value(false, true, true, "known".into()),
            Some("known".into())
        );
        assert_eq!(
            password_update_value(false, false, false, String::new()),
            Some(String::new())
        );
    }

    #[test]
    fn sc_query_state_parsing_distinguishes_running_from_stopped() {
        let running = "        STATE              : 4  RUNNING";
        let stopped = "        STATE              : 1  STOPPED";
        assert!(sc_query_indicates_running(running));
        assert!(!sc_query_indicates_running(stopped));
        assert!(!sc_query_indicates_running(""));
    }

    #[test]
    fn same_name_remote_device_is_not_local() {
        // Address identity wins regardless of name.
        assert!(device_is_local(
            "192.168.1.20:47810",
            "OTHER",
            "192.168.1.20:47810",
            "MINE"
        ));
        // A same-named remote machine stays visible.
        assert!(!device_is_local(
            "192.168.1.21:47810",
            "MINE",
            "192.168.1.20:47810",
            "MINE"
        ));
        // The loopback self-reply keeps the name fallback.
        assert!(device_is_local(
            "127.0.0.1:47810",
            "mine",
            "192.168.1.20:47810",
            "MINE"
        ));
    }
}
