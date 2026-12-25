#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use hive_console::backend::ConnectRequest;
use hive_media::encoder::Output;
use hive_media::session::CaptureThread;
use hive_protocol::discovery::{
    AdvertisedDisplay, DiscoveryReply, DEFAULT_DISCOVERY_PORT, DISCOVERY_VERSION,
};
use hive_protocol::video::{DisplayMode, VideoProfile};
use hive_service::config::{
    apply_config_update, clear_presence_status, config_path, read_config_from,
    read_config_update_from, validate_config, write_config, write_presence_status, AgentConfigFile,
};
use hive_sinks::km04::{windows::WindowsKm04Backend, DisplayGeometry, Km04Sink};
use hive_sinks::software::WindowsSoftwareSink;
use hive_sinks::{InputSink, ManagedSink, SinkControl};
use hive_transport::client::{normalize_agent_address, AgentClient};
use hive_transport::discovery::serve_discovery_with_status;
use hive_transport::presence::{publish_agent_presence, serve_agent_discovery, ControllerTracker};
use hive_transport::server::{
    serve_agent_with_udp, AgentConfig, AgentLogger, AgentVideoSource, ClipboardAccess,
    DisplayControl,
};
use hive_ui::model::UiModel;
use hive_video::EncodedVideoFrame;
use hivecontrol::cli::{parse_args, CliCommand};
use tokio::net::{TcpListener, UdpSocket};
use uuid::Uuid;

static UI_MODE: AtomicBool = AtomicBool::new(false);

fn main() {
    hive_protocol::timing::ensure_high_resolution_timer();
    let args: Vec<String> = std::env::args().skip(1).collect();
    initialize_startup_logging(&args);
    match run(args) {
        Ok(()) => {
            let _ = hive_service::logging::append_startup_event(
                "info",
                "exit",
                "HiveControl exited normally",
            );
        }
        Err(error) => {
            let _ = hive_service::logging::append_startup_event(
                "error",
                "fatal",
                &format!("{error:#}"),
            );
            if UI_MODE.load(Ordering::SeqCst) {
                show_error_dialog("HiveControl 启动失败", &format!("{error:#}"));
            }
            eprintln!("HiveControl: {error:#}");
            std::process::exit(1);
        }
    }
}

fn initialize_startup_logging(args: &[String]) {
    let ui_mode = args.is_empty() || args.first().is_some_and(|arg| arg == "ui");
    UI_MODE.store(ui_mode, Ordering::SeqCst);

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = format!("{info}");
        let _ = hive_service::logging::append_startup_event(
            "error",
            "panic",
            &format!("thread panic: {message}"),
        );
        if UI_MODE.load(Ordering::SeqCst) {
            show_error_dialog("HiveControl 运行异常", &message);
        }
        default_hook(info);
    }));

    let exe = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "<unavailable>".into());
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "<unavailable>".into());
    let mode = if args.is_empty() {
        "ui-auto"
    } else if ui_mode {
        "ui"
    } else {
        "cli"
    };
    let os_env = std::env::var("OS").unwrap_or_else(|_| "<unset>".into());
    let session = std::env::var("SESSIONNAME").unwrap_or_else(|_| "<unset>".into());
    let processor = std::env::var("PROCESSOR_ARCHITECTURE").unwrap_or_else(|_| "<unset>".into());
    let detail = format!(
        "version={} pid={} mode={} target_arch={} target_os={} exe={} cwd={} OS={} SESSIONNAME={} PROCESSOR_ARCHITECTURE={}",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        mode,
        std::env::consts::ARCH,
        std::env::consts::OS,
        exe,
        cwd,
        os_env,
        session,
        processor,
    );
    let _ = hive_service::logging::append_startup_event("info", "launch", &detail);
    let _ = hive_service::logging::append_startup_event(
        "info",
        "launch",
        &format!(
            "args={:?} preferred_log={}",
            sanitized_args(args),
            hive_service::logging::startup_log_path().display()
        ),
    );
}

fn sanitized_args(args: &[String]) -> Vec<String> {
    let mut sanitized = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args {
        if redact_next {
            sanitized.push("<redacted>".into());
            redact_next = false;
            continue;
        }
        if arg == "--password" {
            sanitized.push(arg.clone());
            redact_next = true;
            continue;
        }
        sanitized.push(arg.clone());
    }
    sanitized
}

#[cfg(windows)]
fn show_error_dialog(title: &str, message: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

    let body = format!(
        r#"{message}

日志文件：{}
若 LocalAppData 不可写，则回退到 %USERPROFILE%\HiveControl\logs\{}"#,
        hive_service::logging::startup_log_path().display(),
        hive_service::logging::STARTUP_LOG_FILE,
    );
    let title_wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let body_wide: Vec<u16> = body.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(body_wide.as_ptr()),
            PCWSTR(title_wide.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(not(windows))]
fn show_error_dialog(title: &str, message: &str) {
    eprintln!("{title}: {message}");
}

fn run(args: Vec<String>) -> anyhow::Result<()> {
    match parse_args(&args)? {
        CliCommand::Ui => hive_ui::run(UiModel::demo())?,
        CliCommand::MediaProbe => run_media_probe()?,
        CliCommand::Control { address, password } => {
            let address = normalize_agent_address(&address);
            hive_console::window::run(Some(ConnectRequest {
                label: address.clone(),
                address,
                password,
                agent_id: None,
            }))?;
        }
        CliCommand::ConnectProbe {
            address,
            password,
            frames,
        } => {
            runtime()?.block_on(run_connect_probe(
                normalize_agent_address(&address),
                password,
                frames,
            ))?;
        }
        CliCommand::SelfTest => {
            runtime()?.block_on(hivecontrol::run_self_test())?;
            println!("HiveControl loopback self-test passed");
        }
        CliCommand::Agent { listen, password } => {
            runtime()?.block_on(run_agent(
                listen,
                password,
                hive_service::config::default_machine_name(),
                None,
            ))?;
        }
        CliCommand::Service => hive_service::windows_service::run_service()?,
        CliCommand::ApplyAgentConfig { request } => {
            let path = std::path::PathBuf::from(request);
            let update = read_config_update_from(&path).with_context(|| {
                format!("read elevated Agent config request {}", path.display())
            })?;
            let current_path = config_path();
            let current = if current_path.exists() {
                read_config_from(&current_path).with_context(|| {
                    format!(
                        "read existing Agent configuration {}",
                        current_path.display()
                    )
                })?
            } else {
                AgentConfigFile::default()
            };
            // Never let an elevated request rename the machine or change the
            // connection password while a controller holds the Agent lease.
            let controlled = hive_service::config::read_presence_status()
                .filter(|status| status.enabled && status.is_fresh(10_000))
                .is_some_and(|status| status.controlled);
            if controlled
                && (update.name != current.name
                    || update
                        .password
                        .as_ref()
                        .is_some_and(|password| password != &current.password))
            {
                let _ = std::fs::remove_file(&path);
                anyhow::bail!("本机正在被远程控制，无法修改本机名称和连接密码");
            }
            let config = apply_config_update(&current, &update);
            let result = write_config(&config)
                .with_context(|| format!("apply elevated Agent config request {}", path.display()));
            let _ = std::fs::remove_file(&path);
            result?;
        }
        CliCommand::SessionWorker { config, stop_file } => {
            let path = std::path::PathBuf::from(config);
            let config = read_config_from(&path)
                .with_context(|| format!("read Agent worker config {}", path.display()))?;
            if !config.enabled {
                anyhow::bail!("Agent worker configuration is disabled");
            }
            validate_config(&config).context("validate Agent worker configuration")?;
            runtime()?.block_on(run_agent(
                config.listen,
                config.password,
                config.name,
                stop_file.map(std::path::PathBuf::from),
            ))?;
        }
        CliCommand::Help => print_help(),
    }
    Ok(())
}

async fn run_connect_probe(address: String, password: String, frames: u32) -> anyhow::Result<()> {
    let mut client = AgentClient::connect(address.as_str(), &password)
        .await
        .with_context(|| format!("connect to {address}"))?;
    client
        .set_video_profile(VideoProfile::smooth())
        .await
        .context("request smooth LAN video profile")?;
    let total_bytes = std::cell::Cell::new(0u64);
    let keyframes = std::cell::Cell::new(0u32);
    let mut first: Option<hive_video::AssembledFrame> = None;
    let mut first_at: Option<std::time::Instant> = None;
    let mut last_at = std::time::Instant::now();
    let mut capture_ms = Vec::with_capacity(frames as usize);
    let mut seen = 0u32;
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(5 + u64::from(frames) / 30);
    while seen < frames {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let frame = tokio::time::timeout(remaining, client.recv_video())
            .await
            .context("timed out waiting for real video frames")?
            .context("video stream ended before the probe finished")?;
        seen += 1;
        let now = std::time::Instant::now();
        first_at.get_or_insert(now);
        last_at = now;
        total_bytes.set(total_bytes.get().saturating_add(frame.data.len() as u64));
        if frame.key {
            keyframes.set(keyframes.get() + 1);
        }
        if frame.capture_us > 1_000_000_000_000_000 {
            let wall_us = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros()
                .min(u128::from(u64::MAX)) as u64;
            let age_us = wall_us.saturating_sub(frame.capture_us);
            if age_us <= 5_000_000 {
                capture_ms.push(age_us / 1_000);
            }
        }
        if first.is_none() && frames == 1 {
            first = Some(frame);
        }
    }
    if frames == 1 {
        let frame = first.expect("single probe frame");
        println!(
            "connect probe: frame_id={} key={} bytes={} capture_us={}",
            frame.id,
            frame.key,
            frame.data.len(),
            frame.capture_us
        );
        return Ok(());
    }
    capture_ms.sort_unstable();
    let percentile = |p: usize| -> u64 {
        if capture_ms.is_empty() {
            0
        } else {
            capture_ms[(capture_ms.len() - 1) * p / 100]
        }
    };
    let elapsed = first_at
        .map(|start| last_at.saturating_duration_since(start).as_secs_f64())
        .unwrap_or_default()
        .max(0.001);
    let fps = f64::from(frames.saturating_sub(1)) / elapsed;
    let kbps = total_bytes.get() as f64 * 8.0 / 1_000.0 / elapsed;
    println!(
        "connect probe: frames={} fps={:.1} keyframes={} kbps={:.0} bytes_avg={} capture_ms_p50={} capture_ms_p95={} samples={}",
        frames,
        fps,
        keyframes.get(),
        kbps,
        total_bytes.get() / u64::from(frames),
        percentile(50),
        percentile(95),
        capture_ms.len(),
    );
    Ok(())
}
fn run_media_probe() -> anyhow::Result<()> {
    let result = hive_media::session::probe(0, &VideoProfile::solo())?;
    println!(
        "media probe: {} native={}x{} encoded={}x{}@{} encoder={} software={} bytes={} key={} decoded={}",
        result.display_name,
        result.native_size.0,
        result.native_size.1,
        result.encoded_size.0,
        result.encoded_size.1,
        result.fps,
        result.encoder,
        result.software_encoding,
        result.encoded_bytes,
        result.keyframe,
        result.decoded,
    );
    Ok(())
}
fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build Tokio runtime")
}

#[cfg(windows)]
fn ensure_agent_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(windows))]
fn ensure_agent_dpi_awareness() {}

/// Discovery ports the Agent answers on: the conventional
/// `tcp_port + 2` slot plus the well-known default port (when different),
/// so Hosts that broadcast to DEFAULT_DISCOVERY_PORT find Agents whose
/// operator chose a custom TCP listen port.
fn discovery_ports(tcp_port: u16) -> Vec<u16> {
    let mut ports = Vec::new();
    if let Some(primary) = tcp_port.checked_add(2) {
        ports.push(primary);
    }
    if !ports.contains(&DEFAULT_DISCOVERY_PORT) {
        ports.push(DEFAULT_DISCOVERY_PORT);
    }
    ports
}

async fn run_agent(
    listen: String,
    password: String,
    name: String,
    stop_file: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    // Cursor feedback and display geometry must share physical pixel coordinates
    // regardless of the Windows display scaling (DPI) configured on the Agent.
    ensure_agent_dpi_awareness();
    clear_presence_status();
    let displays = hive_media::displays::all();
    let display = hive_media::displays::choose(&displays, 0)
        .context("no Desktop Duplication display is available")?;
    let _ = hive_service::logging::append_event(
        hive_service::logging::AGENT_LOG_FILE,
        "info",
        "agent_start",
        &format!(
            "listen={listen} name={name:?} display={} primary={}",
            display.name, display.main
        ),
    );

    let listener = TcpListener::bind(&listen)
        .await
        .with_context(|| format!("bind Agent on {listen}"))?;
    let tcp = listener.local_addr()?;
    let media_port = tcp
        .port()
        .checked_add(1)
        .context("TCP port is too high for the media port")?;
    let discovery_port = tcp
        .port()
        .checked_add(2)
        .context("TCP port is too high for the discovery port")?;
    let media = UdpSocket::bind((tcp.ip(), media_port))
        .await
        .with_context(|| format!("bind media UDP port {media_port}"))?;
    let discovery = UdpSocket::bind((tcp.ip(), discovery_port))
        .await
        .with_context(|| format!("bind discovery UDP port {discovery_port}"))?;

    let (video_tx, _) = tokio::sync::broadcast::channel(4);
    let frame_sink = video_tx.clone();
    let output: Output = Arc::new(move |encoded| {
        let _ = frame_sink.send(EncodedVideoFrame {
            id: encoded.id,
            key: encoded.key,
            capture_us: encoded.capture_us,
            data: encoded.data,
        });
    });
    let capture = CaptureThread::spawn(display.clone(), VideoProfile::smooth(), output)
        .context("start Windows desktop capture and encoding")?;
    let metadata = capture.metadata();
    let _ = hive_service::logging::append_event(
        hive_service::logging::AGENT_LOG_FILE,
        "info",
        "capture_ready",
        &format!(
            "display={} native={}x{} encoded={}x{}@{} encoder={}",
            metadata.display_name,
            metadata.native_size.0,
            metadata.native_size.1,
            metadata.encoded_size.0,
            metadata.encoded_size.1,
            metadata.fps,
            metadata.encoder
        ),
    );
    println!(
        "capture: {} {}x{} -> {}x{}@{} · {}",
        metadata.display_name,
        metadata.native_size.0,
        metadata.native_size.1,
        metadata.encoded_size.0,
        metadata.encoded_size.1,
        metadata.fps,
        metadata.encoder,
    );
    let video_source = AgentVideoSource::with_callbacks(
        video_tx,
        capture.keyframe_callback(),
        capture.profile_callback(),
    )
    .with_rate_callback(capture.rate_callback());

    let display_mode = hive_media::resolution::current_mode(&display).unwrap_or(DisplayMode {
        display_id: display.id,
        width: display.width().min(u16::MAX as u32) as u16,
        height: display.height().min(u16::MAX as u32) as u16,
        refresh_hz: 60,
        primary: display.main,
    });
    let mut announcement = DiscoveryReply {
        version: DISCOVERY_VERSION,
        agent_id: stable_agent_id(),
        tcp_port: tcp.port(),
        media_port,
        name,
        displays: vec![AdvertisedDisplay {
            id: display_mode.display_id,
            width: display_mode.width,
            height: display_mode.height,
            refresh_hz: display_mode.refresh_hz,
            primary: display_mode.primary,
            name: display.name.clone(),
        }],
        agent_enabled: true,
        sink_status: None,
    };
    let software: Arc<dyn InputSink> = Arc::new(WindowsSoftwareSink::new(display.rect));
    let hardware = open_km04(display_mode);
    let hardware_present = hardware.is_some();
    let managed = Arc::new(ManagedSink::new(software, hardware));
    let sink: Arc<dyn InputSink> = managed.clone();
    let sink_control: Arc<dyn SinkControl> = managed.clone();
    announcement.sink_status = Some(sink_control.status());
    let discovery_sink_control = sink_control.clone();
    let _ = hive_service::logging::append_event(
        hive_service::logging::AGENT_LOG_FILE,
        "info",
        "sink_ready",
        &format!(
            "hardware_present={} default_active={:?}",
            hardware_present,
            sink_control.status().active
        ),
    );
    println!(
        "input: software sink ready · KM04 {}",
        if hardware_present {
            "已检测并打开"
        } else {
            "未检测到设备"
        }
    );
    let announcement_extra = announcement.clone();
    let discovery_sink_control_extra = Arc::clone(&discovery_sink_control);
    let controller_tracker = Arc::new(ControllerTracker::new(announcement.agent_id));
    let discovery_task = if discovery_port == DEFAULT_DISCOVERY_PORT {
        let status_control = Arc::clone(&discovery_sink_control);
        let tracker = Arc::clone(&controller_tracker);
        tokio::spawn(serve_agent_discovery(
            discovery,
            announcement.clone(),
            move || status_control.status(),
            tracker,
        ))
    } else {
        tokio::spawn(serve_discovery_with_status(
            discovery,
            announcement.clone(),
            move || discovery_sink_control.status(),
        ))
    };
    let mut extra_discovery_tasks = Vec::new();
    for port in discovery_ports(tcp.port()) {
        if port == discovery_port {
            continue;
        }
        if let Ok(extra_socket) = UdpSocket::bind((tcp.ip(), port)).await {
            let status_control = Arc::clone(&discovery_sink_control_extra);
            if port == DEFAULT_DISCOVERY_PORT {
                let tracker = Arc::clone(&controller_tracker);
                extra_discovery_tasks.push(tokio::spawn(serve_agent_discovery(
                    extra_socket,
                    announcement_extra.clone(),
                    move || status_control.status(),
                    tracker,
                )));
            } else {
                extra_discovery_tasks.push(tokio::spawn(serve_discovery_with_status(
                    extra_socket,
                    announcement_extra.clone(),
                    move || status_control.status(),
                )));
            }
        }
    }
    let presence_base = announcement;
    let presence_display = display.clone();
    let presence_control = Arc::clone(&sink_control);
    let (presence_stop_tx, mut presence_stop_rx) = tokio::sync::watch::channel(false);
    let presence_task = tokio::spawn(publish_agent_presence(
        move || {
            let mut reply = presence_base.clone();
            reply.sink_status = Some(presence_control.status());
            if let Ok(mode) = hive_media::resolution::current_mode(&presence_display) {
                if let Some(display) = reply.displays.first_mut() {
                    display.id = mode.display_id;
                    display.width = mode.width;
                    display.height = mode.height;
                    display.refresh_hz = mode.refresh_hz;
                    display.primary = mode.primary;
                }
            }
            reply
        },
        DEFAULT_DISCOVERY_PORT,
        async move {
            let _ = presence_stop_rx.changed().await;
        },
    ));
    let controlled = Arc::new(AtomicBool::new(false));
    let (report_stop_tx, report_stop_rx) = tokio::sync::watch::channel(false);
    let report_task = tokio::spawn(report_controller_presence(
        Arc::clone(&controller_tracker),
        Arc::clone(&controlled),
        report_stop_rx,
    ));
    println!("Agent listening on {tcp} (UDP {media_port}, discovery {discovery_port})");
    let release_sink = Arc::clone(&sink);
    let serve_future = serve_agent_with_udp(
        listener,
        Arc::new(media),
        AgentConfig {
            agent_id: stable_agent_id(),
            password,
            sink,
            sink_control: Some(sink_control),
            display_control: Some(Arc::new(WindowsDisplayControl {
                display: display.clone(),
                sinks: Arc::clone(&managed),
            })),
            display_rollback_ms: 10_000,
            clipboard: Some(Arc::new(WindowsClipboardBridge)),
            display: display_mode,
            video_source: Some(video_source),
            machine_role: Some(Arc::new(hive_service::role::WindowsMachineRoleLock::new())),
            controlled: Some(controlled),
            logger: Some(Arc::new(FileAgentLogger)),
        },
    );
    tokio::pin!(serve_future);
    let result = if let Some(stop_path) = stop_file {
        // Graceful stop requested by the supervisor / portable launcher:
        // the stop file appearing means "release input and exit"; the
        // launcher escalates to a hard kill only after a grace period.
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let watcher = tokio::spawn(async move {
            loop {
                if stop_path.exists() {
                    let _ = stop_tx.send(());
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        });
        let outcome = tokio::select! {
            biased;
            _ = &mut stop_rx => {
                let _ = release_sink.release_all();
                Ok(())
            }
            result = &mut serve_future => result,
        };
        watcher.abort();
        outcome
    } else {
        serve_future.await
    };
    let _ = presence_stop_tx.send(true);
    match presence_task.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let _ = hive_service::logging::append_event(
                hive_service::logging::AGENT_LOG_FILE,
                "warn",
                "presence_stop",
                &format!("LAN presence publisher failed: {error}"),
            );
        }
        Err(error) => {
            let _ = hive_service::logging::append_event(
                hive_service::logging::AGENT_LOG_FILE,
                "warn",
                "presence_stop",
                &format!("LAN presence publisher task failed: {error}"),
            );
        }
    }
    let _ = report_stop_tx.send(true);
    let _ = report_task.await;
    discovery_task.abort();
    for task in extra_discovery_tasks {
        task.abort();
    }
    drop(capture);
    let _ = hive_service::logging::append_event(
        hive_service::logging::AGENT_LOG_FILE,
        if result.is_ok() { "info" } else { "error" },
        "agent_stop",
        &match &result {
            Ok(()) => "server stopped".into(),
            Err(error) => error.to_string(),
        },
    );
    result?;
    Ok(())
}
async fn report_controller_presence(
    tracker: Arc<ControllerTracker>,
    controlled: Arc<AtomicBool>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut last_count = None;
    let mut last_controlled = None;
    let mut last_write: Option<std::time::Instant> = None;
    loop {
        let count = tracker.active_count(tokio::time::Instant::now());
        let controlled_now = controlled.load(Ordering::SeqCst);
        let changed = last_count != Some(count) || last_controlled != Some(controlled_now);
        // Write immediately on a lease/controller change so the local UI
        // locks name/password as soon as control starts; refresh periodically
        // otherwise so the presence file never goes stale.
        if (changed || last_write.is_none_or(|last| last.elapsed() >= Duration::from_secs(2)))
            && write_presence_status(count, controlled_now).is_ok()
        {
            last_count = Some(count);
            last_controlled = Some(controlled_now);
            last_write = Some(std::time::Instant::now());
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            _ = stop.changed() => break,
        }
    }
    clear_presence_status();
}

struct WindowsDisplayControl {
    display: hive_media::Display,
    sinks: Arc<ManagedSink>,
}

impl DisplayControl for WindowsDisplayControl {
    fn modes(&self) -> Result<(DisplayMode, Vec<DisplayMode>), String> {
        let current = hive_media::resolution::current_mode(&self.display)
            .map_err(|error| format!("{error:#}"))?;
        let modes = hive_media::resolution::enumerate_modes(&self.display)
            .map_err(|error| format!("{error:#}"))?;
        Ok((current, modes))
    }

    fn apply(&self, target: &DisplayMode) -> Result<(DisplayMode, DisplayMode), String> {
        if target.display_id != self.display.id {
            return Err("display id does not match the Agent capture display".into());
        }
        let previous = hive_media::resolution::current_mode(&self.display)
            .map_err(|error| format!("{error:#}"))?;
        let current = hive_media::resolution::apply_mode(&self.display, *target)
            .map_err(|error| format!("{error:#}"))?;
        self.sinks.set_display_geometry(
            self.display.rect.left,
            self.display.rect.top,
            u32::from(current.width),
            u32::from(current.height),
        );
        Ok((previous, current))
    }

    fn restore(&self, previous: &DisplayMode) -> Result<(), String> {
        hive_media::resolution::apply_mode(&self.display, *previous)
            .map(|_| ())
            .map_err(|error| format!("{error:#}"))?;
        self.sinks.set_display_geometry(
            self.display.rect.left,
            self.display.rect.top,
            u32::from(previous.width),
            u32::from(previous.height),
        );
        Ok(())
    }
}

struct FileAgentLogger;

impl AgentLogger for FileAgentLogger {
    fn log(&self, level: &str, event: &str, detail: &str) {
        let _ = hive_service::logging::append_event(
            hive_service::logging::AGENT_LOG_FILE,
            level,
            event,
            detail,
        );
    }
}

struct WindowsClipboardBridge;

impl ClipboardAccess for WindowsClipboardBridge {
    fn read_text(&self) -> Result<Option<String>, String> {
        hive_clipboard::read_text()
            .map(|text| text.map(|text| hive_clipboard::normalize_text(&text)))
            .map_err(|error| format!("{error:#}"))
    }

    fn write_text(&self, text: &str) -> Result<(), String> {
        let windows_text = hive_clipboard::normalize_text(text).replace('\n', "\r\n");
        hive_clipboard::write_text(&windows_text).map_err(|error| format!("{error:#}"))
    }

    fn sequence(&self) -> u32 {
        hive_clipboard::sequence()
    }
}
fn stable_agent_id() -> Uuid {
    hive_service::config::stable_machine_id()
}
/// Pinned KM04 SDK runtime embedded so the release EXE is independently
/// portable. SHA-256: BF4AD1EBE8DDF168369F536663331A3658D9F75834444FAD435729FE1DE889EA
const EMBEDDED_KM04_DLL: &[u8] = include_bytes!("../../../third_party/km04/gbild64.dll");
const KM04_DLL_FILE: &str = "gbild64.dll";

fn materialize_embedded_km04(directory: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    std::fs::create_dir_all(directory)?;
    let destination = directory.join(KM04_DLL_FILE);
    if std::fs::read(&destination).is_ok_and(|bytes| bytes == EMBEDDED_KM04_DLL) {
        return Ok(destination);
    }

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary = directory.join(format!(
        "{KM04_DLL_FILE}.{}.{}.tmp",
        std::process::id(),
        nonce
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    if let Err(error) = file
        .write_all(EMBEDDED_KM04_DLL)
        .and_then(|_| file.sync_all())
    {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    drop(file);

    if std::fs::rename(&temporary, &destination).is_ok() {
        return Ok(destination);
    }
    if std::fs::read(&destination).is_ok_and(|bytes| bytes == EMBEDDED_KM04_DLL) {
        let _ = std::fs::remove_file(&temporary);
        return Ok(destination);
    }

    // Windows rename does not replace an existing file. The embedded bytes are
    // pinned, so replace a stale or corrupt cache entry and retry once.
    let _ = std::fs::remove_file(&destination);
    if std::fs::rename(&temporary, &destination).is_ok() {
        Ok(destination)
    } else {
        Ok(temporary)
    }
}

fn embedded_km04_dll() -> Option<std::path::PathBuf> {
    let mut directories = Vec::with_capacity(3);
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        directories.push(
            std::path::PathBuf::from(local_app_data)
                .join("HiveControl")
                .join("runtime"),
        );
    }
    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        directories.push(
            std::path::PathBuf::from(user_profile)
                .join("HiveControl")
                .join("runtime"),
        );
    }
    directories.push(std::env::temp_dir().join("HiveControl").join("runtime"));
    directories
        .into_iter()
        .find_map(|directory| materialize_embedded_km04(&directory).ok())
}

fn open_km04(mode: DisplayMode) -> Option<Arc<dyn InputSink>> {
    // The release executable is self-contained: only an explicit debugging
    // environment variable may override the pinned runtime embedded in the EXE.
    let dll = std::env::var_os("HIVECONTROL_KM04_DLL")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(embedded_km04_dll)?;
    match WindowsKm04Backend::open(dll, None) {
        Ok(backend) => {
            let geometry = DisplayGeometry {
                width: u32::from(mode.width),
                height: u32::from(mode.height),
            };
            let model = backend.model().unwrap_or_default();
            let serial = backend.serial_number().unwrap_or_default();
            let firmware = backend.firmware_version().unwrap_or_default();
            let _ = hive_service::logging::append_event(
                hive_service::logging::AGENT_LOG_FILE,
                "info",
                "km04_ready",
                &format!(
                    "model={model} serial={serial} firmware={firmware} geometry={}x{}",
                    geometry.width, geometry.height
                ),
            );
            if km04_firmware_supports_side_buttons(&firmware) == Some(false) {
                let _ = hive_service::logging::append_event(
                    hive_service::logging::AGENT_LOG_FILE,
                    "warn",
                    "km04_side_buttons_unsupported",
                    &format!(
                        "firmware={firmware} requires 1.0.1.0+ for X1/X2; select SoftwareSink for side buttons on this device"
                    ),
                );
            }
            let sink = Km04Sink::new(backend, geometry);
            Some(Arc::new(sink))
        }
        Err(error) => {
            let _ = hive_service::logging::append_event(
                hive_service::logging::AGENT_LOG_FILE,
                "warn",
                "km04_unavailable",
                &error.to_string(),
            );
            eprintln!("KM04 HardwareSink unavailable: {error}");
            None
        }
    }
}
fn km04_firmware_supports_side_buttons(firmware: &str) -> Option<bool> {
    let version = firmware.trim().trim_start_matches(['v', 'V']);
    let parts = version
        .split('.')
        .take(4)
        .map(|part| part.parse::<u32>().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() {
        return None;
    }
    const REQUIRED: [u32; 4] = [1, 0, 1, 0];
    for (index, required) in REQUIRED.into_iter().enumerate() {
        let current = parts.get(index).copied().unwrap_or(0);
        if current != required {
            return Some(current > required);
        }
    }
    Some(true)
}

fn print_help() {
    println!("Usage:");
    println!("  hivecontrol ui");
    println!("  hivecontrol media-probe");
    println!("  hivecontrol control --address ADDRESS --password PASSWORD");
    println!("  hivecontrol connect-probe --address ADDRESS --password PASSWORD [--frames N]");
    println!("  hivecontrol service");
    println!("  hivecontrol session-worker --config FILE");
    println!("  hivecontrol apply-agent-config --request FILE");
    println!("  hivecontrol self-test");
    println!("  hivecontrol agent --listen ADDRESS --password PASSWORD");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn km04_side_button_capability_uses_documented_firmware_threshold() {
        assert_eq!(km04_firmware_supports_side_buttons("1.0.0.8"), Some(false));
        assert_eq!(km04_firmware_supports_side_buttons("V1.0.1.0"), Some(true));
        assert_eq!(km04_firmware_supports_side_buttons("1.0.1.2"), Some(true));
        assert_eq!(km04_firmware_supports_side_buttons("1.1.0.0"), Some(true));
        assert_eq!(km04_firmware_supports_side_buttons("unknown"), None);
    }

    #[test]
    fn startup_log_redacts_password_arguments() {
        let args = vec![
            "agent".to_string(),
            "--password".to_string(),
            "secret".to_string(),
            "--listen".to_string(),
            "127.0.0.1:47810".to_string(),
        ];
        assert_eq!(
            sanitized_args(&args),
            vec![
                "agent",
                "--password",
                "<redacted>",
                "--listen",
                "127.0.0.1:47810"
            ]
        );
    }

    #[test]
    fn embedded_km04_runtime_is_materialized_and_repaired() {
        let directory =
            std::env::temp_dir().join(format!("hivecontrol-km04-test-{}", Uuid::new_v4()));
        let path = materialize_embedded_km04(&directory).expect("materialize embedded KM04 DLL");
        assert_eq!(&EMBEDDED_KM04_DLL[..2], b"MZ");
        assert_eq!(
            std::fs::read(&path).expect("read materialized KM04 DLL"),
            EMBEDDED_KM04_DLL
        );

        std::fs::write(&path, b"corrupt").expect("corrupt cached KM04 DLL");
        let repaired = materialize_embedded_km04(&directory).expect("repair embedded KM04 DLL");
        assert_eq!(
            std::fs::read(&repaired).expect("read repaired KM04 DLL"),
            EMBEDDED_KM04_DLL
        );

        std::fs::remove_dir_all(directory).expect("remove temporary test directory");
    }
}

#[cfg(test)]
mod discovery_port_tests {
    use super::discovery_ports;
    use hive_protocol::discovery::DEFAULT_DISCOVERY_PORT;

    #[test]
    fn custom_tcp_ports_still_answer_on_the_default_discovery_port() {
        assert_eq!(discovery_ports(47810), vec![47812]);
        assert_eq!(discovery_ports(5000), vec![5002, DEFAULT_DISCOVERY_PORT]);
        assert!(!discovery_ports(u16::MAX).contains(&u16::MAX));
    }
}
