use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_LISTEN: &str = "0.0.0.0:47810";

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

pub fn config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("HIVECONTROL_AGENT_CONFIG") {
        return PathBuf::from(path);
    }
    let program_data = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    program_data.join("HiveControl").join("agent.json")
}

pub fn read_config() -> AgentConfigFile {
    read_config_from(&config_path()).unwrap_or_default()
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

pub fn write_config(config: &AgentConfigFile) -> Result<()> {
    write_config_to(&config_path(), config)
}

pub fn write_config_to(path: &Path, config: &AgentConfigFile) -> Result<()> {
    validate_config(config)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let stored = AgentConfigFile {
        password: crate::dpapi::encode_secret(&config.password, true),
        ..config.clone()
    };
    let bytes = serde_json::to_vec_pretty(&stored).context("serialize Agent configuration")?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("agent.json");
    let temporary = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("write {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("flush {}", temporary.display()))?;
    }
    if let Err(error) = replace_file(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("replace {}", path.display()));
    }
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
