use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::video_quality::QualitySettings;
use serde::{Deserialize, Serialize};

pub const DEFAULT_OVERLAY_OPACITY_PERCENT: u8 = 65;

pub const OVERLAY_FIELD_COUNT: usize = 7;
pub const OVERLAY_FIELD_LABELS: [&str; OVERLAY_FIELD_COUNT] =
    ["名称", "分辨率", "编码", "FPS", "延迟", "码率", "重放"];

/// Per-item visibility for the floating metrics HUD in the control window.
/// Stored in the shared per-user settings file so the main UI can edit it and
/// the console reads the same values (including for standalone `control` runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayFields {
    pub name: bool,
    pub resolution: bool,
    pub codec: bool,
    pub fps: bool,
    pub latency: bool,
    pub bitrate: bool,
    pub replay: bool,
}

impl Default for OverlayFields {
    fn default() -> Self {
        Self {
            name: true,
            resolution: true,
            codec: true,
            fps: true,
            latency: true,
            bitrate: true,
            replay: true,
        }
    }
}

impl OverlayFields {
    pub fn enabled(self, index: usize) -> bool {
        match index {
            0 => self.name,
            1 => self.resolution,
            2 => self.codec,
            3 => self.fps,
            4 => self.latency,
            5 => self.bitrate,
            6 => self.replay,
            _ => false,
        }
    }

    pub fn set(&mut self, index: usize, value: bool) {
        match index {
            0 => self.name = value,
            1 => self.resolution = value,
            2 => self.codec = value,
            3 => self.fps = value,
            4 => self.latency = value,
            5 => self.bitrate = value,
            6 => self.replay = value,
            _ => {}
        }
    }

    pub fn count(self) -> usize {
        (0..OVERLAY_FIELD_COUNT)
            .filter(|index| self.enabled(*index))
            .count()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub dark: Option<bool>,
    pub overlay_fields: OverlayFields,
    /// Background opacity of the floating HUD in the console window, 0-100%.
    pub overlay_opacity_percent: u8,
    /// Visibility of the five fixed quality presets in the console button group.
    pub quality: QualitySettings,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            dark: None,
            overlay_fields: OverlayFields::default(),
            overlay_opacity_percent: DEFAULT_OVERLAY_OPACITY_PERCENT,
            quality: QualitySettings::default(),
        }
    }
}

impl UiSettings {
    pub fn normalized(mut self) -> Self {
        self.overlay_opacity_percent = self.overlay_opacity_percent.min(100);
        self.quality = self.quality.normalized();
        self
    }
}

pub fn settings_path() -> PathBuf {
    if let Some(path) = std::env::var_os("HIVECONTROL_UI_SETTINGS") {
        return PathBuf::from(path);
    }
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir)
        .join("HiveControl")
        .join("settings.json")
}

/// Loads the shared UI settings. Missing files or unknown/malformed fields
/// fall back to defaults instead of blocking startup.
pub fn load_ui_settings() -> UiSettings {
    std::fs::read(settings_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<UiSettings>(&bytes).ok())
        .unwrap_or_default()
        .normalized()
}

/// Persists the shared UI settings atomically.
pub fn save_ui_settings(settings: &UiSettings) -> bool {
    let settings = settings.clone().normalized();
    let Ok(bytes) = serde_json::to_vec_pretty(&settings) else {
        return false;
    };
    save_bytes(&settings_path(), &bytes).is_ok()
}

fn save_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temporary = path.with_extension(format!(
        "json.{}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        nanos
    ));
    {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    match crate::config::replace_file(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video_quality::QUALITY_PRESET_COUNT;

    #[test]
    fn old_theme_only_settings_keep_overlay_defaults() {
        let settings: UiSettings = serde_json::from_str(r#"{"dark":false}"#).unwrap();
        assert_eq!(settings.dark, Some(false));
        assert_eq!(settings.overlay_fields, OverlayFields::default());
        assert_eq!(settings.overlay_fields.count(), OVERLAY_FIELD_COUNT);
        assert_eq!(
            settings.overlay_opacity_percent,
            DEFAULT_OVERLAY_OPACITY_PERCENT
        );
        assert_eq!(settings.quality, QualitySettings::default());
        assert_eq!(settings.quality.visible.len(), QUALITY_PRESET_COUNT);
    }

    #[test]
    fn overlay_fields_can_be_toggled_individually() {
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
        assert_eq!(
            UiSettings::default().overlay_opacity_percent,
            DEFAULT_OVERLAY_OPACITY_PERCENT
        );
        let clamped = UiSettings {
            overlay_opacity_percent: 250,
            ..Default::default()
        }
        .normalized();
        assert_eq!(clamped.overlay_opacity_percent, 100);
    }
}
