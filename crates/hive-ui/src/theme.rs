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
    let theme = Theme::global_mut(cx);
    if let Some(config) = light {
        theme.light_theme = config;
    }
    if let Some(config) = dark {
        theme.dark_theme = config;
    }
}

pub fn apply(dark: bool, cx: &mut App) {
    Theme::change(
        if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        },
        None,
        cx,
    );
}
