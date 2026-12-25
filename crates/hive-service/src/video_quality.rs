//! Fixed five-level quality presets shared by the main UI and every console
//! window. Resolution, frame rate and bitrate are intentionally hard-coded;
//! users choose a tier instead of entering arbitrary numbers. A brief startup
//! probe checks local encode/decode capability and disables tiers that the
//! machine may not support.

use std::sync::OnceLock;

use hive_protocol::video::VideoProfile;
use serde::{Deserialize, Serialize};

pub const QUALITY_PRESET_COUNT: usize = 5;
pub const QUALITY_PRESET_DEFAULT_INDEX: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedQualityPreset {
    pub name: &'static str,
    pub profile: VideoProfile,
}

pub const QUALITY_PRESETS: [FixedQualityPreset; QUALITY_PRESET_COUNT] = [
    FixedQualityPreset {
        name: "性能",
        profile: VideoProfile::performance(),
    },
    FixedQualityPreset {
        name: "流畅",
        profile: VideoProfile::grid4_smooth(),
    },
    FixedQualityPreset {
        name: "标准",
        profile: VideoProfile::standard(),
    },
    FixedQualityPreset {
        name: "高清",
        profile: VideoProfile::high(),
    },
    FixedQualityPreset {
        name: "超高清",
        profile: VideoProfile::ultra(),
    },
];

pub fn preset(index: usize) -> Option<&'static FixedQualityPreset> {
    QUALITY_PRESETS.get(index)
}

pub fn name(index: usize) -> &'static str {
    preset(index).map(|preset| preset.name).unwrap_or("标准")
}

pub fn profile(index: usize) -> VideoProfile {
    preset(index)
        .map(|preset| preset.profile)
        .unwrap_or_else(VideoProfile::standard)
}

/// Per-user visibility of the five fixed quality buttons in the console
/// title bar. Values themselves are not persisted because they are fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QualitySettings {
    pub visible: [bool; QUALITY_PRESET_COUNT],
}

impl Default for QualitySettings {
    fn default() -> Self {
        Self {
            visible: [true; QUALITY_PRESET_COUNT],
        }
    }
}

impl QualitySettings {
    pub fn normalized(self) -> Self {
        self
    }
}

/// Selects the startup/fallback tier. Prefer visible and supported tiers
/// closest to the standard tier, preferring the higher tier on a tie.
pub fn default_quality_index(
    settings: &QualitySettings,
    supported: &[bool; QUALITY_PRESET_COUNT],
) -> usize {
    let pick = |require_visible: bool, require_supported: bool| -> Option<usize> {
        let mut chosen = None;
        let mut best_key = (usize::MAX, usize::MAX);
        for index in 0..QUALITY_PRESET_COUNT {
            if require_visible && !settings.visible[index] {
                continue;
            }
            if require_supported && !supported[index] {
                continue;
            }
            let key = (
                index.abs_diff(QUALITY_PRESET_DEFAULT_INDEX),
                usize::MAX - index,
            );
            if chosen.is_none() || key < best_key {
                chosen = Some(index);
                best_key = key;
            }
        }
        chosen
    };
    pick(true, true)
        .or_else(|| pick(false, true))
        .or_else(|| pick(true, false))
        .unwrap_or(QUALITY_PRESET_DEFAULT_INDEX)
}

/// Runs the brief local encode/decode capability probe once per process.
/// The result is cached for the rest of the process lifetime.
pub fn quality_supported() -> [bool; QUALITY_PRESET_COUNT] {
    static SUPPORT: OnceLock<[bool; QUALITY_PRESET_COUNT]> = OnceLock::new();
    *SUPPORT.get_or_init(|| {
        if std::env::var_os("HIVECONTROL_SKIP_QUALITY_PROBE").is_some() {
            return [true; QUALITY_PRESET_COUNT];
        }
        let profiles = QUALITY_PRESETS.map(|preset| preset.profile);
        let worker = std::thread::Builder::new()
            .name("hive-quality-probe".into())
            .spawn(move || hive_media::capability::probe_quality_support(&profiles));
        let result = match worker {
            Ok(handle) => handle.join().ok(),
            Err(_) => None,
        };
        match result {
            Some(values) if values.len() == QUALITY_PRESET_COUNT => {
                std::array::from_fn(|index| values[index])
            }
            _ => [true; QUALITY_PRESET_COUNT],
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_quality_presets_cover_five_tiers() {
        let names: Vec<&str> = QUALITY_PRESETS.iter().map(|preset| preset.name).collect();
        assert_eq!(names, vec!["性能", "流畅", "标准", "高清", "超高清"]);
        assert_eq!(
            QUALITY_PRESETS.map(|preset| preset.profile),
            [
                VideoProfile::performance(),
                VideoProfile::grid4_smooth(),
                VideoProfile::standard(),
                VideoProfile::high(),
                VideoProfile::ultra(),
            ]
        );
        assert_eq!(name(QUALITY_PRESET_DEFAULT_INDEX), "标准");
        assert_eq!(profile(99), VideoProfile::standard());
    }

    #[test]
    fn quality_visibility_settings_default_and_migrate() {
        let settings = QualitySettings::default();
        assert_eq!(settings.visible, [true; QUALITY_PRESET_COUNT]);

        // Older settings persisted full editable presets; those fields are
        // ignored now and visibility falls back to all visible.
        let migrated: QualitySettings =
            serde_json::from_str(r#"{"presets":[{"name":"old"}]}"#).unwrap();
        assert_eq!(migrated.visible, [true; QUALITY_PRESET_COUNT]);
        let hidden: QualitySettings =
            serde_json::from_str(r#"{"visible":[true,false,true,false,true]}"#).unwrap();
        assert_eq!(hidden.visible, [true, false, true, false, true]);
    }

    #[test]
    fn default_quality_index_prefers_supported_visible_tiers_near_standard() {
        let settings = QualitySettings::default();
        assert_eq!(
            default_quality_index(&settings, &[true; QUALITY_PRESET_COUNT]),
            2
        );

        let mut hidden = settings;
        hidden.visible[2] = false;
        assert_eq!(
            default_quality_index(&hidden, &[true; QUALITY_PRESET_COUNT]),
            3
        );

        // If standard is unsupported, prefer the next visible supported tier.
        assert_eq!(
            default_quality_index(&settings, &[true, true, false, false, false]),
            1
        );
        // A hidden tier is chosen only when nothing visible is supported.
        assert_eq!(
            default_quality_index(&hidden, &[true, true, false, false, false]),
            1
        );
        // If everything is unsupported, fall back to standard.
        assert_eq!(
            default_quality_index(&settings, &[false; QUALITY_PRESET_COUNT]),
            QUALITY_PRESET_DEFAULT_INDEX
        );
    }
}
