//! Small dependency-free rolling file logger for Agent/service diagnostics.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

pub const LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const LOG_BACKUPS: usize = 5;
pub const AGENT_LOG_FILE: &str = "agent.log";

static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Main log directory. Installed service workers use ProgramData; development
/// runs that cannot write there fall back to LocalAppData.
pub fn log_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("HIVECONTROL_LOG_DIR") {
        return PathBuf::from(path);
    }
    let program_data = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    program_data.join("HiveControl").join("logs")
}

fn fallback_log_dir() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    local.join("HiveControl").join("logs")
}

/// Appends one structured line and rotates `file_name` when it exceeds 4 MiB.
pub fn append_event(file_name: &str, level: &str, scope: &str, message: &str) -> Result<()> {
    let primary = log_dir();
    match append_event_in(&primary, file_name, level, scope, message) {
        Ok(()) => Ok(()),
        Err(primary_error) if std::env::var_os("HIVECONTROL_LOG_DIR").is_none() => {
            let fallback = fallback_log_dir();
            append_event_in(&fallback, file_name, level, scope, message).with_context(|| {
                format!(
                    "append log in {} (primary {} failed: {primary_error:#})",
                    fallback.display(),
                    primary.display()
                )
            })
        }
        Err(error) => Err(error),
    }
}

pub fn append_event_in(
    directory: &Path,
    file_name: &str,
    level: &str,
    scope: &str,
    message: &str,
) -> Result<()> {
    append_event_with_limit(
        directory,
        file_name,
        level,
        scope,
        message,
        LOG_MAX_BYTES,
        LOG_BACKUPS,
    )
}

fn append_event_with_limit(
    directory: &Path,
    file_name: &str,
    level: &str,
    scope: &str,
    message: &str,
    max_bytes: u64,
    backups: usize,
) -> Result<()> {
    let file_name = safe_file_name(file_name);
    let line = format!(
        "{} {:<5} {:<16} {}\n",
        utc_timestamp(),
        clean_field(level, 12),
        clean_field(scope, 24),
        clean_message(message),
    );
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create log directory {}", directory.display()))?;

    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = directory.join(&file_name);
    let current_size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    if current_size > 0 && current_size.saturating_add(line.len() as u64) > max_bytes {
        rotate(directory, &file_name, backups)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open log {}", path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("write log {}", path.display()))?;
    file.flush().ok();
    Ok(())
}

fn rotate(directory: &Path, file_name: &str, backups: usize) -> Result<()> {
    let path = directory.join(file_name);
    if backups == 0 {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    for index in (1..backups).rev() {
        let source = directory.join(format!("{file_name}.{index}"));
        let destination = directory.join(format!("{file_name}.{}", index + 1));
        let _ = std::fs::remove_file(&destination);
        if source.exists() {
            std::fs::rename(&source, &destination)
                .with_context(|| format!("rotate log {}", source.display()))?;
        }
    }
    let oldest = directory.join(format!("{file_name}.1"));
    let _ = std::fs::remove_file(&oldest);
    if path.exists() {
        std::fs::rename(&path, &oldest)
            .with_context(|| format!("rotate log {}", path.display()))?;
    }
    Ok(())
}

fn safe_file_name(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "hivecontrol.log".into()
    } else {
        cleaned
    }
}

fn clean_field(value: &str, max_chars: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| if ch.is_control() { '_' } else { ch })
        .take(max_chars)
        .collect();
    if cleaned.is_empty() {
        "-".into()
    } else {
        cleaned
    }
}

fn clean_message(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch == '\r' || ch == '\n' || ch == '\t' {
                ' '
            } else {
                ch
            }
        })
        .take(4096)
        .collect()
}

fn utc_timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (seconds / 86_400) as i64;
    let time = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = time / 3600;
    let minute = (time % 3600) / 60;
    let second = time % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "hivecontrol-log-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn rotates_old_logs_and_keeps_the_newest_entries() {
        let directory = temp_dir("rotate");
        for index in 0..30 {
            append_event_with_limit(
                &directory,
                AGENT_LOG_FILE,
                "info",
                "test",
                &format!("entry-{index:02}-padding-padding-padding"),
                160,
                3,
            )
            .unwrap();
        }
        let current = std::fs::read_to_string(directory.join(AGENT_LOG_FILE)).unwrap();
        assert!(current.contains("entry-29"));
        assert!(directory.join("agent.log.1").exists());
        assert!(directory.join("agent.log.3").exists());
        assert!(!directory.join("agent.log.4").exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn sanitizes_file_names_and_multiline_messages() {
        let directory = temp_dir("sanitize");
        append_event_with_limit(
            &directory,
            "../outside.log",
            "error",
            "sink",
            "line one\nline two",
            1024,
            1,
        )
        .unwrap();
        let path = directory.join("..outside.log");
        assert!(path.exists());
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("line one line two"));
        assert_eq!(text.lines().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
