use gpui_kit::component::{Theme, ThemeMode, ThemeRegistry};
use gpui_kit::*;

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

/// Loads the last theme choice from the shared UI settings. Missing or
/// malformed files fall back to the caller's default (dark).
pub fn load_dark_preference() -> Option<bool> {
    hive_service::ui_settings::load_ui_settings().dark
}

/// Persists the theme choice while preserving the other console preferences
/// stored in the same settings file.
pub fn save_dark_preference(dark: bool) {
    let mut settings = hive_service::ui_settings::load_ui_settings();
    settings.dark = Some(dark);
    let _ = hive_service::ui_settings::save_ui_settings(&settings);
}
