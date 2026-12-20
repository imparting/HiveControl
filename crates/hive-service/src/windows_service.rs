use std::os::windows::ffi::OsStrExt;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
    TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
    SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken,
    TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT,
    PROCESS_INFORMATION, STARTUPINFOW,
};

use crate::config::{config_path, read_config, AgentConfigFile};

const SERVICE_NAME: &str = "HiveControlAgent";
static STOP: AtomicBool = AtomicBool::new(false);
static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);

struct Worker {
    process: HANDLE,
    stop_file: std::path::PathBuf,
}

/// RAII wrapper so every early-return path in `spawn_worker` releases the
/// token handle (previously several `?` paths leaked it).
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Whether the supervisor should (re)launch the session worker now. A
/// failed launch must not mark the configuration as handled: the retry
/// deadline keeps this true until a launch succeeds.
fn should_attempt_spawn(
    enabled: bool,
    config_changed: bool,
    worker_exited: bool,
    retry_due: bool,
) -> bool {
    enabled && (config_changed || worker_exited || retry_due)
}

fn retry_delay(attempt: u32) -> Duration {
    let secs = 1u64.checked_shl(attempt.min(5)).unwrap_or(30);
    Duration::from_secs(secs.min(30))
}

fn stop_file_path() -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    crate::logging::log_dir().join(format!("worker-stop-{}-{nanos}.flag", std::process::id()))
}

impl Worker {
    fn is_running(&self) -> bool {
        let mut code = 0u32;
        unsafe {
            GetExitCodeProcess(self.process, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        unsafe {
            // Ask the session worker to shut down gracefully first: it
            // releases all held input and tears down the lease before
            // exiting. Only a worker that ignores the request is killed.
            let _ = std::fs::write(&self.stop_file, "");
            if WaitForSingleObject(self.process, 5_000).0 == 0 {
                // WAIT_OBJECT_0: exited within the grace period.
            } else {
                let _ = TerminateProcess(self.process, 0);
                let _ = WaitForSingleObject(self.process, 5_000);
            }
            let _ = CloseHandle(self.process);
        }
        let _ = std::fs::remove_file(&self.stop_file);
    }
}

pub fn run_service() -> Result<()> {
    let mut name: Vec<u16> = SERVICE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr())
            .map_err(|error| anyhow!("StartServiceCtrlDispatcherW: {error}"))
    }
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    let name: Vec<u16> = SERVICE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let Ok(handle) =
        RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(service_control), None)
    else {
        return;
    };
    STATUS_HANDLE.store(handle.0 as isize, Ordering::SeqCst);
    let _ = report_status(SERVICE_START_PENDING, 3000, 1);
    STOP.store(false, Ordering::SeqCst);
    let _ = report_status(SERVICE_RUNNING, 0, 0);
    if let Err(error) = supervise() {
        eprintln!("HiveControlAgent: {error:#}");
    }
    let _ = report_status(SERVICE_STOPPED, 0, 0);
}

unsafe extern "system" fn service_control(
    control: u32,
    _: u32,
    _: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u32 {
    if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
        STOP.store(true, Ordering::SeqCst);
        let _ = report_status(SERVICE_STOP_PENDING, 10_000, 1);
    }
    0
}

fn report_status(
    state: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE,
    wait_hint: u32,
    checkpoint: u32,
) -> Result<()> {
    let raw = STATUS_HANDLE.load(Ordering::SeqCst);
    if raw == 0 {
        return Ok(());
    }
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: checkpoint,
        dwWaitHint: wait_hint,
    };
    unsafe { SetServiceStatus(SERVICE_STATUS_HANDLE(raw as *mut _), &status) }
        .map_err(|error| anyhow!("SetServiceStatus: {error}"))
}

fn supervise() -> Result<()> {
    let config_path = config_path();
    let _ = crate::logging::append_event(
        "service.log",
        "info",
        "supervisor_start",
        &format!("config={}", config_path.display()),
    );
    let mut worker: Option<Worker> = None;
    let mut last_config = AgentConfigFile::default();
    let mut retry_at: Option<std::time::Instant> = None;
    let mut retry_attempt: u32 = 0;
    let mut checkpoint = 1u32;

    while !STOP.load(Ordering::SeqCst) {
        let config = read_config();
        let worker_exited = worker.as_ref().is_some_and(|worker| !worker.is_running());
        let retry_due = retry_at.is_some_and(|t| std::time::Instant::now() >= t);
        let config_changed = config != last_config;
        if should_attempt_spawn(config.enabled, config_changed, worker_exited, retry_due) {
            worker = None;
            match spawn_worker(&config_path, &config) {
                Ok((process, stop_file)) => {
                    worker = Some(Worker { process, stop_file });
                    last_config = config.clone();
                    retry_at = None;
                    retry_attempt = 0;
                    let _ = crate::logging::append_event(
                        "service.log",
                        "info",
                        "worker_started",
                        "session worker launched in the active console session",
                    );
                }
                Err(error) => {
                    // Do NOT record the config as handled: schedule a
                    // backed-off retry so a transient failure (no active
                    // console session yet, token errors) recovers on its
                    // own instead of disabling the Agent until the next
                    // config change or service restart.
                    let delay = retry_delay(retry_attempt);
                    retry_attempt = retry_attempt.saturating_add(1);
                    retry_at = Some(std::time::Instant::now() + delay);
                    let _ = crate::logging::append_event(
                        "service.log",
                        "error",
                        "worker_launch_failed",
                        &format!("{error:#}; retry in {delay:?}"),
                    );
                    eprintln!("HiveControlAgent: launch worker: {error:#}");
                }
            }
        } else if !config.enabled && config_changed {
            worker = None;
            last_config = config.clone();
            retry_at = None;
            retry_attempt = 0;
        }
        checkpoint = checkpoint.wrapping_add(1).max(1);
        let _ = report_status(SERVICE_RUNNING, 5000, checkpoint);
        std::thread::sleep(Duration::from_millis(500));
    }
    drop(worker);
    let _ = crate::logging::append_event(
        "service.log",
        "info",
        "supervisor_stop",
        "service stopped and session worker terminated",
    );
    Ok(())
}

fn spawn_worker(
    config_path: &std::path::Path,
    config: &AgentConfigFile,
) -> Result<(HANDLE, std::path::PathBuf)> {
    unsafe {
        let session_id = WTSGetActiveConsoleSessionId();
        if session_id == u32::MAX {
            bail!("no active console session");
        }
        let mut service_token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
            &mut service_token,
        )
        .context("OpenProcessToken(service)")?;
        let service_token = OwnedHandle(service_token);
        let mut session_token = HANDLE::default();
        let duplicate = DuplicateTokenEx(
            service_token.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut session_token,
        );
        drop(service_token);
        duplicate.context("DuplicateTokenEx(service)")?;
        let session_token = OwnedHandle(session_token);
        SetTokenInformation(
            session_token.0,
            TokenSessionId,
            &session_id as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .context("SetTokenInformation(TokenSessionId)")?;

        // Resolve every fallible input before creating the environment
        // block, so no error path can leak it (or the token) afterwards.
        let stop_file = stop_file_path();
        let _ = std::fs::remove_file(&stop_file);
        let exe = std::env::current_exe().context("resolve current executable")?;
        let exe_wide: Vec<u16> = exe
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let command = format!(
            "\"{}\" session-worker --config \"{}\" --stop-file \"{}\"",
            exe.display(),
            config_path.display(),
            stop_file.display()
        );
        let mut command_wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
        let desktop: Vec<u16> = "winsta0\\default"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_ptr() as *mut u16),
            ..Default::default()
        };

        let mut environment = null_mut();
        CreateEnvironmentBlock(&mut environment, session_token.0, false)
            .context("CreateEnvironmentBlock")?;

        let mut process = PROCESS_INFORMATION::default();
        let result = CreateProcessAsUserW(
            session_token.0,
            PCWSTR(exe_wide.as_ptr()),
            PWSTR(command_wide.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            Some(environment),
            PCWSTR(exe_wide.as_ptr()),
            &startup,
            &mut process,
        );
        let _ = DestroyEnvironmentBlock(environment);
        drop(session_token);
        result.context("CreateProcessAsUserW(session worker)")?;
        let _ = CloseHandle(process.hThread);
        let _ = stop_file.clone();
        let _ = config;
        Ok((process.hProcess, stop_file))
    }
}

#[cfg(test)]
mod supervisor_tests {
    use super::{retry_delay, should_attempt_spawn};
    use std::time::Duration;

    #[test]
    fn failed_launch_is_retried_until_it_succeeds() {
        // Enabled, unchanged config, no worker, retry not yet due: wait.
        assert!(!should_attempt_spawn(true, false, false, false));
        // The backed-off retry instant makes the supervisor try again even
        // though the config is unchanged and no worker ever started. This
        // is the regression: previously the config was marked handled
        // before the first launch attempt.
        assert!(should_attempt_spawn(true, false, false, true));
        assert!(should_attempt_spawn(true, true, false, false));
        assert!(should_attempt_spawn(true, false, true, false));
        assert!(!should_attempt_spawn(false, true, true, true));
    }

    #[test]
    fn retry_delay_backs_off_and_caps() {
        assert_eq!(retry_delay(0), Duration::from_secs(1));
        assert_eq!(retry_delay(1), Duration::from_secs(2));
        assert_eq!(retry_delay(3), Duration::from_secs(8));
        assert_eq!(retry_delay(100), Duration::from_secs(30));
    }
}
