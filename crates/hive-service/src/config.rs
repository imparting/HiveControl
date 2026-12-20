use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_LISTEN: &str = "0.0.0.0:47810";
const AGENT_SERVICE_NAME: &str = "HiveControlAgent";

pub fn default_machine_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "HiveControl Agent".into())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfigFile {
    pub enabled: bool,
    pub listen: String,
    pub password: String,
    /// Name advertised to Hosts; set on the controlled machine. Empty values
    /// fall back to the Windows computer name when the config is read.
    pub name: String,
}

impl Default for AgentConfigFile {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: DEFAULT_LISTEN.into(),
            password: String::new(),
            name: default_machine_name(),
        }
    }
}

/// Update request prepared by the interactive UI. A missing password means
/// "keep the existing secret"; Some("") explicitly clears it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfigUpdate {
    pub enabled: bool,
    pub listen: String,
    pub name: String,
    pub password: Option<String>,
}

impl Default for AgentConfigUpdate {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: DEFAULT_LISTEN.into(),
            name: String::new(),
            password: None,
        }
    }
}

/// Non-secret snapshot readable by the interactive UI when agent.json itself
/// is restricted to SYSTEM and Administrators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfigSummary {
    pub enabled: bool,
    pub listen: String,
    pub name: String,
    pub password_set: bool,
}

impl Default for AgentConfigSummary {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: DEFAULT_LISTEN.into(),
            name: default_machine_name(),
            password_set: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiAgentConfig {
    pub config: AgentConfigFile,
    pub password_known: bool,
    pub password_set: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigAcl {
    /// Installed service configuration: only SYSTEM and Administrators may
    /// read or write the data. The owner keeps only metadata/rename rights.
    ServiceOnly,
    /// Portable configuration: the owning user, SYSTEM and Administrators
    /// have access; other local users do not.
    OwnerAndSystem,
}

pub fn config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("HIVECONTROL_AGENT_CONFIG") {
        return PathBuf::from(path);
    }
    let program_data = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    program_data.join("HiveControl").join("agent.json")
}

fn summary_path_for(config_path: &Path) -> PathBuf {
    config_path.with_file_name("agent-status.json")
}

pub fn read_config() -> AgentConfigFile {
    let path = config_path();
    let config = read_config_from(&path).unwrap_or_default();
    let _ = sync_config_summary(&path, &config);
    config
}

pub fn read_config_for_ui() -> UiAgentConfig {
    read_config_for_ui_from(&config_path())
}

fn read_config_for_ui_from(path: &Path) -> UiAgentConfig {
    if let Ok(config) = read_config_from(path) {
        let password_set = !config.password.is_empty();
        return UiAgentConfig {
            config,
            password_known: true,
            password_set,
        };
    }
    if let Ok(summary) = read_config_summary_from(&summary_path_for(path)) {
        return UiAgentConfig {
            config: AgentConfigFile {
                enabled: summary.enabled,
                listen: summary.listen,
                password: String::new(),
                name: summary.name,
            },
            password_known: false,
            password_set: summary.password_set,
        };
    }
    UiAgentConfig {
        config: AgentConfigFile::default(),
        password_known: false,
        password_set: false,
    }
}

pub fn validate_config(config: &AgentConfigFile) -> Result<()> {
    if config.listen.trim().is_empty() {
        anyhow::bail!("Agent listen address must not be empty");
    }
    if config.name.len() > 200 {
        anyhow::bail!("Agent display name must not exceed 200 bytes");
    }
    // An empty password is valid only for loopback-only listeners. The
    // Agent listens on all interfaces by default and the protocol has no
    // encryption, so an enabled all-interfaces Agent must require a
    // password; loopback Agents serve the local user only.
    if config.enabled && config.password.is_empty() && !listen_is_loopback(&config.listen) {
        anyhow::bail!("Agent password must not be empty unless listening on loopback only");
    }
    Ok(())
}

fn listen_is_loopback(listen: &str) -> bool {
    let value = listen.trim();
    if let Ok(addr) = value.parse::<std::net::SocketAddr>() {
        return addr.ip().is_loopback();
    }
    let host = value
        .rsplit_once(':')
        .map(|(host, _)| host)
        .unwrap_or(value)
        .trim_matches(['[', ']']);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub fn read_config_from(path: &Path) -> Result<AgentConfigFile> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut config: AgentConfigFile =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    config.password = crate::dpapi::decode_secret(&config.password);
    if config.name.trim().is_empty() {
        config.name = default_machine_name();
    }
    Ok(config)
}

fn read_config_summary_from(path: &Path) -> Result<AgentConfigSummary> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut summary: AgentConfigSummary =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    if summary.name.trim().is_empty() {
        summary.name = default_machine_name();
    }
    Ok(summary)
}

pub fn read_config_update_from(path: &Path) -> Result<AgentConfigUpdate> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut update: AgentConfigUpdate =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    if let Some(password) = update.password.take() {
        update.password = Some(crate::dpapi::decode_secret(&password));
    }
    Ok(update)
}

pub fn apply_config_update(
    current: &AgentConfigFile,
    update: &AgentConfigUpdate,
) -> AgentConfigFile {
    let mut next = current.clone();
    next.enabled = update.enabled;
    next.listen = update.listen.clone();
    next.name = update.name.clone();
    if let Some(password) = &update.password {
        next.password = password.clone();
    }
    next
}

pub fn write_config(config: &AgentConfigFile) -> Result<()> {
    let path = config_path();
    let acl = if agent_service_installed() {
        ConfigAcl::ServiceOnly
    } else {
        ConfigAcl::OwnerAndSystem
    };
    write_config_to_impl(&path, config, Some(acl))?;
    write_config_summary_to(&path, config)
}

pub fn write_config_to(path: &Path, config: &AgentConfigFile) -> Result<()> {
    write_config_to_impl(path, config, None)
}

pub fn write_config_update_to(path: &Path, update: &AgentConfigUpdate) -> Result<()> {
    let stored = AgentConfigUpdate {
        password: update
            .password
            .as_deref()
            .map(|password| crate::dpapi::encode_secret(password, true)),
        ..update.clone()
    };
    let bytes = serde_json::to_vec_pretty(&stored).context("serialize Agent config update")?;
    atomic_write(path, &bytes, None)
}

fn write_config_to_impl(
    path: &Path,
    config: &AgentConfigFile,
    acl: Option<ConfigAcl>,
) -> Result<()> {
    validate_config(config)?;
    let stored = AgentConfigFile {
        password: crate::dpapi::encode_secret(&config.password, true),
        ..config.clone()
    };
    let bytes = serde_json::to_vec_pretty(&stored).context("serialize Agent configuration")?;
    atomic_write(path, &bytes, acl)
}

fn write_config_summary_to(config_path: &Path, config: &AgentConfigFile) -> Result<()> {
    let summary = AgentConfigSummary {
        enabled: config.enabled,
        listen: config.listen.clone(),
        name: config.name.clone(),
        password_set: !config.password.is_empty(),
    };
    let bytes = serde_json::to_vec_pretty(&summary).context("serialize Agent status summary")?;
    atomic_write(&summary_path_for(config_path), &bytes, None)
}

fn sync_config_summary(config_path: &Path, config: &AgentConfigFile) -> Result<()> {
    let summary_path = summary_path_for(config_path);
    let expected = AgentConfigSummary {
        enabled: config.enabled,
        listen: config.listen.clone(),
        name: config.name.clone(),
        password_set: !config.password.is_empty(),
    };
    if read_config_summary_from(&summary_path).is_ok_and(|current| current == expected) {
        return Ok(());
    }
    write_config_summary_to(config_path, config)
}

fn atomic_write(path: &Path, bytes: &[u8], acl: Option<ConfigAcl>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("agent.json");
    let temporary = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    let write_result = (|| -> Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(&temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        if let Some(acl) = acl {
            restrict_file_permissions(&temporary, acl)
                .with_context(|| format!("restrict ACL on {}", temporary.display()))?;
        }
        file.write_all(bytes)
            .with_context(|| format!("write {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("flush {}", temporary.display()))?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = replace_file(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

#[cfg(windows)]
fn agent_service_installed() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS,
    };

    let name: Vec<u16> = AGENT_SERVICE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let Ok(manager) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
            return false;
        };
        let service = OpenServiceW(manager, PCWSTR(name.as_ptr()), SERVICE_QUERY_STATUS);
        let installed = service.is_ok();
        if let Ok(service) = service {
            let _ = CloseServiceHandle(service);
        }
        let _ = CloseServiceHandle(manager);
        installed
    }
}

#[cfg(not(windows))]
fn agent_service_installed() -> bool {
    false
}

#[cfg(windows)]
fn restrict_file_permissions(path: &Path, acl: ConfigAcl) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, BOOL, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    };

    // SYSTEM and Administrators always get full file access. Installed service
    // config leaves the owner only metadata/rename rights so a standard user
    // cannot read the secret. Portable config grants the owner full access so
    // the same-user worker can read it, while other local users remain denied.
    let sddl = match acl {
        ConfigAcl::ServiceOnly => "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x00130000;;;OW)",
        ConfigAcl::OwnerAndSystem => "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)",
    };
    let sddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .context("build Agent config security descriptor")?;

    let result = (|| -> Result<()> {
        let mut present = BOOL::default();
        let mut defaulted = BOOL::default();
        let mut dacl: *mut ACL = null_mut();
        unsafe {
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)
                .context("read Agent config DACL")?;
        }
        if !present.as_bool() || dacl.is_null() {
            anyhow::bail!("Agent config security descriptor has no DACL");
        }

        let path_wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let error = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(path_wide.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                PSID(null_mut()),
                PSID(null_mut()),
                Some(dacl),
                None,
            )
        };
        if error.0 != 0 {
            anyhow::bail!("SetNamedSecurityInfoW failed with Win32 error {}", error.0);
        }
        Ok(())
    })();

    unsafe {
        let _ = LocalFree(HLOCAL(descriptor.0));
    }
    result
}

#[cfg(not(windows))]
fn restrict_file_permissions(_path: &Path, _acl: ConfigAcl) -> Result<()> {
    Ok(())
}

/// Atomically replaces `destination` with the already-written `source`;
/// an existing destination is overwritten in place, never deleted first.
#[cfg(windows)]
pub fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let source: Vec<u16> = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(destination.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(Into::into)
}

#[cfg(not(windows))]
pub fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn update_preserves_password_when_omitted_and_replaces_it_when_present() {
        let current = AgentConfigFile {
            enabled: false,
            listen: DEFAULT_LISTEN.into(),
            password: "existing".into(),
            name: "old".into(),
        };
        let preserve = AgentConfigUpdate {
            enabled: true,
            listen: "0.0.0.0:50000".into(),
            name: "new".into(),
            password: None,
        };
        let next = apply_config_update(&current, &preserve);
        assert_eq!(next.password, "existing");
        assert_eq!(next.listen, "0.0.0.0:50000");
        assert!(next.enabled);

        let replace = AgentConfigUpdate {
            password: Some("replacement".into()),
            ..preserve
        };
        assert_eq!(apply_config_update(&next, &replace).password, "replacement");
    }

    #[test]
    fn update_request_protects_password_at_rest() {
        let directory = std::env::temp_dir().join(format!(
            "hive-control-update-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("update.json");
        let update = AgentConfigUpdate {
            enabled: true,
            listen: "0.0.0.0:47810".into(),
            name: "lab".into(),
            password: Some("request-secret".into()),
        };
        write_config_update_to(&path, &update).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("request-secret"));
        assert_eq!(read_config_update_from(&path).unwrap(), update);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn status_summary_round_trips_without_the_password() {
        let directory = std::env::temp_dir().join(format!(
            "hive-control-summary-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let config_path = directory.join("agent.json");
        let summary_path = summary_path_for(&config_path);
        let config = AgentConfigFile {
            enabled: true,
            listen: "127.0.0.1:47810".into(),
            password: "secret".into(),
            name: "lab".into(),
        };
        write_config_summary_to(&config_path, &config).unwrap();
        let text = std::fs::read_to_string(&summary_path).unwrap();
        assert!(!text.contains("secret"));
        let summary = read_config_summary_from(&summary_path).unwrap();
        assert!(summary.enabled);
        assert!(summary.password_set);
        assert_eq!(summary.name, "lab");
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(all(test, windows))]
mod acl_tests {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};

    fn dacl_sddl(path: &Path) -> String {
        let path_wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let error = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(path_wide.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                &mut descriptor,
            )
        };
        assert_eq!(error.0, 0, "GetNamedSecurityInfoW failed");
        let mut text = PWSTR::null();
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                None,
            )
            .expect("convert DACL to SDDL");
        }
        let length = unsafe {
            let mut length = 0usize;
            while *text.0.add(length) != 0 {
                length += 1;
            }
            length
        };
        let sddl = unsafe { std::slice::from_raw_parts(text.0, length) };
        let sddl = String::from_utf16_lossy(sddl);
        unsafe {
            let _ = LocalFree(HLOCAL(descriptor.0));
            let _ = LocalFree(HLOCAL(text.0 as *mut core::ffi::c_void));
        }
        sddl
    }

    fn temp_path(label: &str) -> (PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "hive-control-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("agent.json");
        (directory, path)
    }

    #[test]
    fn service_config_write_is_system_and_admin_only() {
        let (directory, path) = temp_path("service-acl");
        let first = AgentConfigFile {
            password: "first-secret".into(),
            ..AgentConfigFile::default()
        };
        let second = AgentConfigFile {
            password: "second-secret".into(),
            ..AgentConfigFile::default()
        };
        write_config_to_impl(&path, &first, Some(ConfigAcl::ServiceOnly)).unwrap();
        write_config_to_impl(&path, &second, Some(ConfigAcl::ServiceOnly)).unwrap();

        let sddl = dacl_sddl(&path);
        assert!(sddl.starts_with("D:P"), "DACL must be protected: {sddl}");
        assert!(
            sddl.contains("(A;;FA;;;SY)"),
            "missing SYSTEM access: {sddl}"
        );
        assert!(
            sddl.contains("(A;;FA;;;BA)"),
            "missing Administrators access: {sddl}"
        );
        assert!(
            sddl.contains("(A;;0x130000;;;OW)"),
            "owner must keep only metadata/rename rights: {sddl}"
        );
        assert!(
            !sddl.contains(";;;AU)"),
            "Authenticated Users must not read config: {sddl}"
        );
        assert!(
            !sddl.contains(";;;BU)"),
            "Builtin Users must not read config: {sddl}"
        );
        assert!(
            std::fs::read(&path).is_err(),
            "non-administrator owner must not read or write the protected config"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ui_falls_back_to_summary_when_service_config_is_unreadable() {
        let (directory, path) = temp_path("ui-summary");
        let config = AgentConfigFile {
            enabled: true,
            listen: "0.0.0.0:47810".into(),
            password: "hidden-secret".into(),
            name: "lab-agent".into(),
        };
        write_config_to_impl(&path, &config, Some(ConfigAcl::ServiceOnly)).unwrap();
        write_config_summary_to(&path, &config).unwrap();

        assert!(read_config_from(&path).is_err());
        let ui = read_config_for_ui_from(&path);
        assert!(ui.config.enabled);
        assert_eq!(ui.config.name, "lab-agent");
        assert!(ui.config.password.is_empty());
        assert!(!ui.password_known);
        assert!(ui.password_set);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn portable_config_allows_owner_but_not_other_users() {
        let (directory, path) = temp_path("portable-acl");
        let config = AgentConfigFile {
            password: "portable-secret".into(),
            ..AgentConfigFile::default()
        };
        write_config_to_impl(&path, &config, Some(ConfigAcl::OwnerAndSystem)).unwrap();

        let sddl = dacl_sddl(&path);
        assert!(
            sddl.contains("(A;;FA;;;OW)"),
            "owner needs full access: {sddl}"
        );
        assert!(
            !sddl.contains(";;;AU)"),
            "Authenticated Users must not read config: {sddl}"
        );
        assert!(
            !sddl.contains(";;;BU)"),
            "Builtin Users must not read config: {sddl}"
        );
        assert_eq!(read_config_from(&path).unwrap().password, "portable-secret");
        std::fs::remove_dir_all(directory).unwrap();
    }
}
