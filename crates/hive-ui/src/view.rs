use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::channel::mpsc as futures_mpsc;
use futures::StreamExt;
use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable as _;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Theme, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::*;
use hive_console::backend::ConnectRequest;
use hive_protocol::discovery::{AdvertisedDisplay, DEFAULT_DISCOVERY_PORT};
use hive_protocol::sink::{SinkKind, SinkSelection, SinkStatus};
use hive_service::config::{
    read_config, write_config, write_config_to, AgentConfigFile, DEFAULT_LISTEN,
};
use hive_transport::client::normalize_agent_address;
use hive_transport::discovery::{default_ipv4_targets, discover_once};

use crate::connections::SavedConnections;
use crate::model::{Page, UiModel};
use crate::theme;

const WINDOW_SIZE: (f32, f32) = (1220., 780.);
const SIDEBAR_W: f32 = 172.;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

struct LocalAgent {
    child: Option<std::process::Child>,
}

impl LocalAgent {
    fn start() -> anyhow::Result<Self> {
        use anyhow::Context as _;

        let exe = std::env::current_exe().context("resolve current executable")?;
        let config = hive_service::config::config_path();
        let mut command = std::process::Command::new(exe);
        command.arg("session-worker").arg("--config").arg(config);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn().context("spawn local Agent worker")?;
        Ok(Self { child: Some(child) })
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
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
enum SaveOutcome {
    Applied,
    ElevationRequested,
}

fn save_agent_config(config: &AgentConfigFile) -> anyhow::Result<SaveOutcome> {
    match write_config(config) {
        Ok(()) => Ok(SaveOutcome::Applied),
        Err(error) if is_permission_error(&error) => {
            request_elevated_agent_config(config)?;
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
fn request_elevated_agent_config(config: &AgentConfigFile) -> anyhow::Result<()> {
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
    write_config_to(&request, config).map_err(|error| {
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
fn request_elevated_agent_config(_: &AgentConfigFile) -> anyhow::Result<()> {
    anyhow::bail!("administrator elevation is only implemented on Windows")
}

pub fn run(model: UiModel) -> anyhow::Result<()> {
    startup_event("info", "ui_run", "creating GPUI application");
    let dark = model.dark;
    let app = gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .with_quit_mode(QuitMode::Explicit);
    let startup_error = Arc::new(Mutex::new(None::<String>));
    let run_error = Arc::clone(&startup_error);
    startup_event("info", "ui_run", "entering GPUI event loop");
    app.run(move |cx| {
        startup_event("info", "ui_run", "event loop callback entered");
        gpui_kit::init(cx);
        startup_event("info", "ui_run", "GPUI initialized");
        theme::init(cx);
        theme::apply(dark, cx);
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
        window_min_size: Some(size(px(920.), px(620.))),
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
    address: String,
    name: String,
    displays: Vec<AdvertisedDisplay>,
    sink_status: Option<SinkStatus>,
}

enum UiMessage {
    Discovery(Result<Vec<DiscoveredDevice>, String>),
    RefreshDiscovery,
    ConsoleClosed(Result<(), String>),
}

pub struct MainView {
    model: UiModel,
    address: Entity<InputState>,
    password: Entity<InputState>,
    agent_password: Entity<InputState>,
    messages: futures_mpsc::UnboundedSender<UiMessage>,
    discovered: Vec<DiscoveredDevice>,
    discovering: bool,
    connections: SavedConnections,
    remember_password: bool,
    console_running: bool,
    launch_notice: Option<String>,
    service_managed: bool,
    local_agent: Option<LocalAgent>,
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
        let service_managed = agent_service_installed();
        let connections = SavedConnections::load();
        let initial_address = connections
            .hosts
            .first()
            .map(|host| host.address.clone())
            .unwrap_or_default();
        let initial_password = connections
            .hosts
            .first()
            .map(|host| host.password.clone())
            .unwrap_or_default();
        let address = cx.new(|cx| {
            let state = InputState::new(window, cx)
                .placeholder("被控端 IP[:端口]，例如 192.168.1.20:47810");
            if initial_address.is_empty() {
                state
            } else {
                state.default_value(initial_address)
            }
        });
        let password = cx.new(|cx| {
            let state = InputState::new(window, cx)
                .placeholder("连接密码")
                .masked(true);
            if initial_password.is_empty() {
                state
            } else {
                state.default_value(initial_password)
            }
        });
        let agent_config = read_config();
        model.agent_enabled = agent_config.enabled;
        startup_event(
            "info",
            "agent",
            &format!(
                "initial enabled={} service_managed={}",
                model.agent_enabled, service_managed
            ),
        );
        model.agent_sink = if model.agent_enabled {
            "等待本机 Agent 服务上报 Sink 状态".into()
        } else {
            "允许被控已关闭".into()
        };
        let initial_agent_password = agent_config.password;
        let agent_password = cx.new(|cx| {
            let state = InputState::new(window, cx)
                .placeholder("至少 4 个字符")
                .masked(true);
            if initial_agent_password.is_empty() {
                state
            } else {
                state.default_value(initial_agent_password)
            }
        });
        let (messages, mut receiver) = futures_mpsc::unbounded();
        cx.spawn(async move |this, cx| {
            while let Some(message) = receiver.next().await {
                let _ = this.update(cx, |this, cx| this.on_message(message, cx));
            }
        })
        .detach();

        let mut view = Self {
            model,
            address,
            password,
            agent_password,
            messages,
            discovered: Vec::new(),
            discovering: false,
            connections,
            remember_password: true,
            console_running: false,
            launch_notice: None,
            service_managed,
            local_agent: None,
            _tray: tray,
            _subscriptions: Vec::new(),
        };
        if view.model.agent_enabled && !view.service_managed {
            match LocalAgent::start() {
                Ok(agent) => {
                    view.local_agent = Some(agent);
                    startup_event("info", "agent", "portable local Agent worker started");
                    view.model.agent_sink = "便携模式已启动，等待本机 Agent 上报 Sink 状态".into();
                }
                Err(error) => {
                    startup_event(
                        "error",
                        "agent",
                        &format!("portable local Agent start failed: {error:#}"),
                    );
                    view.model.agent_enabled = false;
                    view.model.agent_sink = "允许被控已关闭".into();
                    view.model.status_message = format!("启动本机被控失败：{error:#}");
                }
            }
        }
        start_discovery(view.messages.clone());
        view.discovering = true;
        let auto_discovery = view.messages.clone();
        std::thread::Builder::new()
            .name("hive-discovery-auto".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_secs(5));
                if auto_discovery
                    .unbounded_send(UiMessage::RefreshDiscovery)
                    .is_err()
                {
                    break;
                }
            })
            .ok();
        view._subscriptions.push(cx.subscribe_in(
            &view.address,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.launch_console(cx);
                }
            },
        ));
        view._subscriptions.push(cx.subscribe_in(
            &view.password,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.launch_console(cx);
                }
            },
        ));
        view
    }

    fn on_message(&mut self, message: UiMessage, cx: &mut Context<Self>) {
        if self.model.agent_enabled
            && !self.service_managed
            && self
                .local_agent
                .as_mut()
                .is_some_and(|agent| !agent.running())
        {
            self.local_agent = None;
            self.model.agent_enabled = false;
            self.model.agent_sink = "本机 Agent 已退出".into();
            self.model.status_message = "本机被控进程已退出，请查看 Agent 日志后重新开启".into();
        }
        match message {
            UiMessage::Discovery(Ok(devices)) => {
                self.discovering = false;
                startup_event(
                    "info",
                    "discovery",
                    &format!("LAN discovery found {} device(s)", devices.len()),
                );
                self.launch_notice = Some(if devices.is_empty() {
                    "未发现局域网设备，可输入地址后直接连接".into()
                } else {
                    format!("发现 {} 台在线设备", devices.len())
                });
                let local_name = std::env::var("COMPUTERNAME").ok();
                let local_sink = local_name.as_ref().and_then(|name| {
                    devices
                        .iter()
                        .find(|device| device.name.eq_ignore_ascii_case(name))
                        .and_then(|device| device.sink_status.clone())
                });
                self.discovered = devices;
                if let Some(status) = local_sink {
                    self.model.agent_sink = format_sink_status(&status);
                } else if self.model.agent_enabled {
                    self.model.agent_sink = "等待本机 Agent 服务上报 Sink 状态".into();
                } else {
                    self.model.agent_sink = "允许被控已关闭".into();
                }
            }
            UiMessage::Discovery(Err(error)) => {
                self.discovering = false;
                startup_event(
                    "warn",
                    "discovery",
                    &format!("LAN discovery failed: {error}"),
                );
                self.launch_notice = Some(format!("发现失败：{error}"));
            }
            UiMessage::RefreshDiscovery => {
                if !self.discovering {
                    self.discovering = true;
                    start_discovery(self.messages.clone());
                }
            }
            UiMessage::ConsoleClosed(result) => {
                self.console_running = false;
                self.launch_notice = Some(match result {
                    Ok(()) => "控制台已关闭".into(),
                    Err(error) => format!("控制台异常退出：{error}"),
                });
            }
        }
        cx.notify();
    }

    fn refresh_devices(&mut self, cx: &mut Context<Self>) {
        if self.discovering {
            return;
        }
        self.discovering = true;
        self.launch_notice = Some("正在搜索局域网设备…".into());
        start_discovery(self.messages.clone());
        cx.notify();
    }

    fn select_device(
        &mut self,
        device: DiscoveredDevice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let address = normalize_agent_address(&device.address);
        self.address
            .update(cx, |input, cx| input.set_value(address.clone(), window, cx));
        let saved = self
            .connections
            .password_for(&address)
            .or_else(|| self.connections.last_password())
            .map(str::to_owned);
        if let Some(password) = saved {
            self.password
                .update(cx, |input, cx| input.set_value(password, window, cx));
            self.launch_notice = Some(format!(
                "已选择 {} 并载入保存的密码，点击“打开控制台”即可",
                device.name
            ));
        } else {
            self.launch_notice = Some(format!(
                "已选择 {}，请输入一次连接密码，之后可直接点击连接",
                device.name
            ));
        }
        cx.notify();
    }

    fn launch_console(&mut self, cx: &mut Context<Self>) {
        if self.console_running {
            self.launch_notice = Some("控制台已经打开，请切换到控制台窗口".into());
            cx.notify();
            return;
        }
        let address = normalize_agent_address(&self.address.read(cx).value());
        let password = self.password.read(cx).value().to_string();
        if address.is_empty() {
            self.launch_notice = Some("请输入被控端地址".into());
            cx.notify();
            return;
        }
        if password.is_empty() {
            self.launch_notice = Some("请输入连接密码".into());
            cx.notify();
            return;
        }
        let label = self
            .discovered
            .iter()
            .find(|device| normalize_agent_address(&device.address) == address)
            .map(|device| device.name.clone())
            .unwrap_or_else(|| address.clone());
        self.begin_console(address, password, label, cx);
    }

    fn launch_console_for(
        &mut self,
        address: String,
        password: String,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.console_running {
            self.launch_notice = Some("控制台已经打开，请切换到控制台窗口".into());
            cx.notify();
            return;
        }
        let address = normalize_agent_address(&address);
        self.address
            .update(cx, |input, cx| input.set_value(address.clone(), window, cx));
        self.password.update(cx, |input, cx| {
            input.set_value(password.clone(), window, cx)
        });
        self.begin_console(address, password, label, cx);
    }

    fn begin_console(
        &mut self,
        address: String,
        password: String,
        label: String,
        cx: &mut Context<Self>,
    ) {
        if self.remember_password {
            self.connections.remember(&address, &label, &password);
            self.connections.save();
        }
        self.console_running = true;
        self.launch_notice = Some(format!("正在连接 {label}（{address}）…"));
        let messages = self.messages.clone();
        let label = if label.trim().is_empty() {
            address.clone()
        } else {
            label
        };
        std::thread::Builder::new()
            .name("hive-console-ui".into())
            .spawn(move || {
                let result = hive_console::window::run(Some(ConnectRequest {
                    label: label.clone(),
                    address,
                    password,
                }))
                .map_err(|error| format!("{error:#}"));
                let _ = messages.unbounded_send(UiMessage::ConsoleClosed(result));
            })
            .ok();
        cx.notify();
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
                        .label(if dark { "浅色" } else { "深色" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.model.dark = !this.model.dark;
                            theme::apply(this.model.dark, cx);
                            cx.notify();
                        })),
                ),
        )
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.model.page;
        let theme = cx.theme().clone();
        let nav = |id: &'static str, icon: IconName, target: Page, cx: &mut Context<Self>| {
            let selected = page == target;
            h_flex()
                .id(id)
                .h(px(32.))
                .px_2()
                .gap_2()
                .rounded(px(6.))
                .cursor_pointer()
                .text_color(if selected {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .when(selected, |element| element.bg(theme.sidebar_accent))
                .when(!selected, |element| {
                    element.hover(|style| style.bg(theme.accent).text_color(theme.foreground))
                })
                .child(Icon::new(icon).small())
                .child(page_name(target))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.model.page = target;
                    cx.notify();
                }))
        };

        v_flex()
            .w(px(SIDEBAR_W))
            .h_full()
            .flex_none()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .p_2()
            .gap_1()
            .child(nav("nav-control", IconName::Monitor, Page::Control, cx))
            .child(nav("nav-agent", IconName::ScreenShare, Page::Agent, cx))
            .child(nav("nav-groups", IconName::Monitor, Page::Groups, cx))
            .child(nav("nav-settings", IconName::Settings, Page::Settings, cx))
            .child(nav("nav-about", IconName::Info, Page::About, cx))
            .child(div().flex_1())
            .child(
                div()
                    .px_2()
                    .pb_1()
                    .text_size(px(11.))
                    .text_color(theme.muted_foreground)
                    .child("受信局域网 · Windows x64"),
            )
    }

    fn control_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let address_value = self.address.read(cx).value().to_string();
        let password_value = self.password.read(cx).value().to_string();
        let normalized_address = normalize_agent_address(&address_value);
        let address_empty = address_value.trim().is_empty();
        let password_empty = password_value.is_empty();
        let can_connect = !address_empty && !password_empty && !self.console_running;
        let discovering = self.discovering;
        let running = self.console_running;
        let remember = self.remember_password;
        let saved_current = !normalized_address.is_empty()
            && self.connections.password_for(&normalized_address).is_some();
        let last_saved_password = self.connections.last_password().map(str::to_owned);

        let local_name = std::env::var("COMPUTERNAME").ok();
        let devices = self
            .discovered
            .clone()
            .into_iter()
            .filter(|device| {
                local_name
                    .as_deref()
                    .is_none_or(|name| !device.name.eq_ignore_ascii_case(name))
            })
            .collect::<Vec<_>>();
        let has_devices = !devices.is_empty();
        let rows: Vec<AnyElement> = devices
            .into_iter()
            .enumerate()
            .map(|(index, device)| {
                let displays = device
                    .displays
                    .iter()
                    .map(|display| format!("{} {}×{}", display.name, display.width, display.height))
                    .collect::<Vec<_>>()
                    .join(" · ");
                let sink_status = device
                    .sink_status
                    .as_ref()
                    .map(format_sink_status)
                    .unwrap_or_else(|| "等待 Agent 上报".into());
                let address = normalize_agent_address(&device.address);
                let saved = self.connections.password_for(&address).map(str::to_owned);
                let password = saved
                    .clone()
                    .or_else(|| (!password_value.is_empty()).then(|| password_value.clone()))
                    .or_else(|| last_saved_password.clone());
                let password_hint = if saved.is_some() {
                    " · 密码已保存"
                } else if password.is_some() {
                    " · 将使用当前密码"
                } else {
                    " · 首次需输入密码"
                };
                let button_label = if password.is_some() {
                    "连接"
                } else {
                    "选择"
                };
                let device_name = device.name.clone();
                let select_device = device.clone();

                h_flex()
                    .id(("discovered", index))
                    .w_full()
                    .px_4()
                    .py_3()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(device.name.clone()),
                            )
                            .child(div().text_sm().text_color(theme.muted_foreground).child(
                                format!(
                                    "{} · {} · Sink: {}{}",
                                    device.address, displays, sink_status, password_hint
                                ),
                            )),
                    )
                    .child(
                        Button::new(("use-discovered", index))
                            .small()
                            .primary()
                            .label(button_label)
                            .disabled(running)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(password) = password.clone() {
                                    this.launch_console_for(
                                        address.clone(),
                                        password,
                                        device_name.clone(),
                                        window,
                                        cx,
                                    );
                                } else {
                                    this.select_device(select_device.clone(), window, cx);
                                }
                            })),
                    )
                    .into_any_element()
            })
            .collect();
        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(820.))
                    .mx_auto()
                    .p_6()
                    .gap_4()
                    .child(page_heading(
                        "远程控制台",
                        "连接局域网 Agent，在低延迟原生窗口中查看和操作 1/4/9 宫格",
                        &theme,
                    ))
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_4()
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .items_end()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(theme.muted_foreground)
                                                    .child("当前设备"),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(theme.muted_foreground)
                                                    .child(if address_empty {
                                                        "请从下方局域网设备列表选择".to_owned()
                                                    } else {
                                                        normalized_address.clone()
                                                    }),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .w(px(290.))
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(theme.muted_foreground)
                                                    .child("连接密码"),
                                            )
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(
                                                        Input::new(&self.password)
                                                            .flex_1()
                                                            .mask_toggle()
                                                            .disabled(running),
                                                    )
                                                    .child(
                                                        Checkbox::new("remember-password")
                                                            .label("记住密码")
                                                            .checked(remember)
                                                            .disabled(running)
                                                            .on_click(cx.listener(
                                                                |this, checked: &bool, _, cx| {
                                                                    this.remember_password = *checked;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .when(saved_current, |element| {
                                                element.child(
                                                    Button::new("forget-saved-password")
                                                        .small()
                                                        .ghost()
                                                        .label("清除已保存密码")
                                                        .disabled(running)
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.connections.forget(&normalized_address);
                                                                this.connections.save();
                                                                this.password.update(
                                                                    cx,
                                                                    |input, cx| {
                                                                        input.set_value("", window, cx)
                                                                    },
                                                                );
                                                                this.launch_notice = Some(
                                                                    "已清除该地址的保存密码".into(),
                                                                );
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                            }),
                                    )
                                    .child(
                                        Button::new("connect-console")
                                            .primary()
                                            .label(if running { "控制台运行中" } else { "打开控制台" })
                                            .disabled(!can_connect)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.launch_console(cx);
                                            })),
                                    ),
                            )
                            .when_some(self.launch_notice.clone(), |element, notice| {
                                element.child(
                                    div()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child(notice),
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
                                            .font_weight(FontWeight::MEDIUM)
                                            .child("局域网设备"),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .child("打开“允许被控”的设备会自动显示，每 5 秒自动刷新"),
                                    ),
                            )
                            .child(
                                Button::new("discover-agents")
                                    .small()
                                    .ghost()
                                    .label(if discovering { "搜索中…" } else { "刷新发现" })
                                    .disabled(discovering)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_devices(cx);
                                    })),
                            ),
                    )
                    .child(
                        group(&theme)
                            .overflow_hidden()
                            .when(!has_devices, |element| {
                                element.child(
                                    div()
                                        .p_6()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child("尚未发现设备。请确认 Agent 已开启“允许被控”并放行防火墙端口。"),
                                )
                            })
                            .children(rows),
                    )                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("控制台能力"))
                            .child(info_row("布局", "1 路、4 宫格、9 宫格；单路放大与还原", &theme))
                            .child(info_row("策略", "聚焦单机、聚焦广播、全局镜像、全局独占捕获、暂停与释放全部按键", &theme))
                            .child(info_row("安全热键", "Ctrl+Alt+Shift+P 暂停/恢复；Ctrl+Alt+Shift+Backspace 释放全部并恢复本机输入", &theme))
                            .child(info_row("显示", "原生 D3D11 子窗口，直接呈现 GPU 解码表面", &theme)),
                    ),
            )
            .into_any_element()
    }
    fn set_agent_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let password = self.agent_password.read(cx).value().to_string();
        if enabled && password.len() < 4 {
            self.model.status_message = "连接密码至少需要 4 个字符".into();
            cx.notify();
            return;
        }
        let config = AgentConfigFile {
            enabled,
            listen: DEFAULT_LISTEN.into(),
            password,
        };
        let previous_enabled = self.model.agent_enabled;
        let result = save_agent_config(&config);
        match result {
            Ok(SaveOutcome::Applied) if enabled => {
                if self.service_managed {
                    self.stop_local_agent();
                    self.model.agent_enabled = true;
                    self.model.agent_sink = "等待本机 Agent 服务上报 Sink 状态".into();
                    self.model.status_message =
                        "已保存允许被控配置，后台服务将启动采集工作进程".into();
                } else {
                    self.stop_local_agent();
                    match LocalAgent::start() {
                        Ok(agent) => {
                            self.local_agent = Some(agent);
                            startup_event("info", "agent", "portable local Agent worker started");
                            self.model.agent_enabled = true;
                            self.model.agent_sink =
                                "便携模式已启动，等待本机 Agent 上报 Sink 状态".into();
                            self.model.status_message =
                                "已启动本机被控（便携模式）；关闭窗口后仍会在托盘运行".into();
                        }
                        Err(error) => {
                            startup_event(
                                "error",
                                "agent",
                                &format!("portable local Agent start failed: {error:#}"),
                            );
                            self.model.agent_enabled = false;
                            self.model.agent_sink = "允许被控已关闭".into();
                            self.model.status_message = format!("启动本机被控失败：{error:#}");
                        }
                    }
                }
            }
            Ok(SaveOutcome::Applied) => {
                self.stop_local_agent();
                self.model.agent_enabled = false;
                self.model.agent_sink = "允许被控已关闭".into();
                self.model.status_message = "已关闭允许被控".into();
            }
            Ok(SaveOutcome::ElevationRequested) => {
                self.model.agent_enabled = enabled;
                self.model.agent_sink = if enabled {
                    "等待管理员写入被控配置".into()
                } else {
                    "允许被控已关闭".into()
                };
                self.model.status_message = "已请求管理员权限，请在 UAC 提示中确认".into();
            }
            Err(error) => {
                self.model.agent_enabled = previous_enabled;
                self.model.status_message = format!("保存被控配置失败：{error:#}");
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
    fn agent_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let enabled = self.model.agent_enabled;
        let toggle = if enabled {
            Button::new("agent-toggle")
                .danger()
                .label("关闭被控")
                .on_click(cx.listener(|this, _, _, cx| this.set_agent_enabled(false, cx)))
        } else {
            Button::new("agent-toggle")
                .primary()
                .label("开启被控")
                .on_click(cx.listener(|this, _, _, cx| this.set_agent_enabled(true, cx)))
        };

        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(760.))
                    .mx_auto()
                    .p_6()
                    .gap_4()
                    .child(page_heading("本机被控", "允许其他 HiveControl Host 控制这台电脑", &theme))
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_4()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(div().font_weight(FontWeight::MEDIUM).child("允许被控"))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(theme.muted_foreground)
                                                    .child(if enabled {
                                                        "正在监听局域网连接；被控期间本机不能作为 Host。"
                                                    } else {
                                                        "关闭时不会监听控制端口。"
                                                    }),
                                            ),
                                    )
                                    .child(toggle),
                            )
                            .child(divider(&theme))
                            .child(info_row("监听端口", &format!("TCP {} · UDP {}", self.model.agent_port, self.model.agent_port + 1), &theme))
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .child("连接密码"),
                                    )
                                    .child(
                                        Input::new(&self.agent_password)
                                            .w(px(260.))
                                            .mask_toggle(),
                                    ),
                            )
                            .child(info_row("当前 Sink", &self.model.agent_sink, &theme))
                            .child(info_row("权限", "后台服务监视配置，并在活动桌面会话中启动采集与输入工作进程", &theme)),
                    )
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("安全边界"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("受信局域网与密码认证；被控期间本地 Sink 配置只读。切换 Sink、暂停或断线均先释放全部按键。"),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn groups_page(&self, cx: &mut Context<Self>) -> AnyElement {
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
                        "设备分组",
                        "分组在控制台中按当前连接动态编辑，不依赖 Agent 端配置",
                        &theme,
                    ))
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("使用方式"))
                            .child(info_row("1. 连接设备", "在“控制”页输入地址和密码并打开控制台", &theme))
                            .child(info_row("2. 新建分组", "在控制台菜单“分组 → 新建分组”创建命名集合", &theme))
                            .child(info_row("3. 编辑成员", "点击视频 tile 设焦点，再从“分组”菜单加入或移出当前分组", &theme))
                            .child(info_row("4. 指定重放", "使用“指定当前分组重放”或“聚焦广播到当前分组”", &theme))
                            .child(info_row("5. 切换当前分组", "菜单“切换当前分组”循环选择要编辑或重放的分组", &theme)),
                    )
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("安全约束"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child("多机广播仍要求目标显示分辨率一致；调整模式或目标集合时 Host 会先释放全部按键并等待 InputSafe。"),
                            ),
                    ),
            )
            .into_any_element()
    }
    fn settings_page(&self, cx: &mut Context<Self>) -> AnyElement {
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
                    .child(page_heading("设置", "视频档位、热键和保存位置", &theme))
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("默认视频档位"))
                            .child(info_row(
                                "1 路 / 放大",
                                "自动：1080p · 30 fps · 3 Mbit/s 上限",
                                &theme,
                            ))
                            .child(info_row(
                                "4 宫格预览",
                                "自动：720p · 30 fps · 3 Mbit/s/路",
                                &theme,
                            ))
                            .child(info_row(
                                "9 宫格预览",
                                "自动：540p · 30 fps · 2 Mbit/s/路",
                                &theme,
                            )),
                    )
                    .child(
                        group(&theme)
                            .p_4()
                            .gap_3()
                            .child(div().font_weight(FontWeight::MEDIUM).child("默认热键"))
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
                                            .label("编辑热键配置")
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
                    ),            )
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
                                "真实发现、GPU 视频、控制台、分组、剪贴板、分辨率对齐与服务监督器均已接入；KM04 实物待验收",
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
                    .child(div().size(px(7.)).rounded_full().bg(console_color))
                    .child(if self.console_running {
                        "控制台运行中"
                    } else {
                        "控制台未打开"
                    }),
            )
            .child(format!(
                "发现 {} 台{}",
                self.discovered.len(),
                if self.discovering {
                    " · 搜索中"
                } else {
                    ""
                }
            ))
            .child(if self.model.agent_enabled {
                "允许被控"
            } else {
                "被控未开启"
            })
            .child(div().flex_1())
            .child(
                self.launch_notice
                    .clone()
                    .unwrap_or_else(|| "受信局域网 · 密码认证".into()),
            )
    }
}

impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let page = self.model.page;
        let content = match page {
            Page::Control => self.control_page(cx),
            Page::Agent => self.agent_page(cx),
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

fn start_discovery(sender: futures_mpsc::UnboundedSender<UiMessage>) {
    std::thread::Builder::new()
        .name("hive-discovery-ui".into())
        .spawn(move || {
            let result = (|| -> Result<Vec<DiscoveredDevice>, String> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| format!("build discovery runtime: {error}"))?;
                let targets = default_ipv4_targets(DEFAULT_DISCOVERY_PORT);
                let found = runtime
                    .block_on(discover_once(
                        "0.0.0.0:0"
                            .parse()
                            .map_err(|error| format!("bind discovery socket: {error}"))?,
                        &targets,
                        std::time::Duration::from_millis(900),
                    ))
                    .map_err(|error| format!("{error}"))?;
                Ok(found
                    .into_iter()
                    .filter(|agent| agent.reply.agent_enabled)
                    .map(|agent| DiscoveredDevice {
                        address: format!("{}:{}", agent.address.ip(), agent.reply.tcp_port),
                        name: agent.reply.name,
                        displays: agent.reply.displays,
                        sink_status: agent.reply.sink_status,
                    })
                    .collect())
            })();
            let _ = sender.unbounded_send(UiMessage::Discovery(result));
        })
        .ok();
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
        summary.push_str(&format!(" · 可能被拦截/错误计数 {}", status.error_count));
    }
    if !status.hardware_present && status.desired != SinkSelection::Software {
        summary.push_str(" · 未检测到硬件");
    }
    summary
}
fn page_name(page: Page) -> &'static str {
    match page {
        Page::Control => "控制",
        Page::Agent => "本机",
        Page::Groups => "分组",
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
