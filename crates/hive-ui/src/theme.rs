use std::path::PathBuf;

use gpui_kit::component::{Theme, ThemeMode, ThemeRegistry};
use gpui_kit::*;
use serde::{Deserialize, Serialize};

pub const LIGHT: &str = "HiveControl Light";
pub const DARK: &str = "HiveControl Dark";
const THEMES: &str = include_str!("themes.json");

pub fn init(cx: &mut App) {
    let registry = ThemeRegistry::global_mut(cx);
    if let Err(error) = registry.load_themes_from_str(THEMES) {
        eprintln!("HiveControl theme: {error:#}");
        return;
    }
    let light = registry.themes().get(LIGHT).cloned();
    let dark = registry.themes().get(DARK).cloned();
    if !cx.has_global::<Theme>() {
        Theme::change(ThemeMode::Dark, None, cx);
    }
    // Use Theme::update rather than mutating the global directly so the
    // component/base theme projections are rebuilt and every window is
    // refreshed after installing our custom color tables.
    Theme::update(cx, |theme| {
        if let Some(config) = light {
            theme.light_theme = config;
        }
        if let Some(config) = dark {
            theme.dark_theme = config;
        }
    });
}

pub fn apply(dark: bool, window: Option<&mut Window>, cx: &mut App) {
    Theme::change(
        if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        },
        window,
        cx,
    );
    cx.refresh_windows();
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct UiSettings {
    dark: Option<bool>,
}

fn settings_path() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir)
        .join("HiveControl")
        .join("settings.json")
}

/// Loads the last theme choice. Missing or malformed files fall back to the
/// caller's default (dark) instead of blocking application startup.
pub fn load_dark_preference() -> Option<bool> {
    std::fs::read(settings_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<UiSettings>(&bytes).ok())
        .and_then(|settings| settings.dark)
}

/// Persists the theme choice next to the other per-user HiveControl data.
/// Failure is non-fatal: the active theme still changes for this session.
pub fn save_dark_preference(dark: bool) {
    let path = settings_path();
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec_pretty(&UiSettings { dark: Some(dark) }) else {
        return;
    };
    let temporary = path.with_extension("json.tmp");
    if std::fs::write(&temporary, &bytes).is_err() {
        return;
    }
    if std::fs::rename(&temporary, &path).is_err() {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::rename(&temporary, &path);
    }
}
