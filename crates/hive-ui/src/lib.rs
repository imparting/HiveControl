pub mod connections;
pub mod model;
pub mod theme;
pub mod view;
pub mod workspaces;

#[cfg(windows)]
mod instance;
#[cfg(windows)]
pub mod tray;

use gpui_kit::{AssetSource, SharedString};
use model::UiModel;

gpui_kit::assets::icon_assets!(ExtraIcons, [Monitor, ScreenShare, Users]);

/// Default GPUI component assets plus the few Lucide icons used by the
/// HiveControl navigation. The default bundle intentionally contains only a
/// subset, so using Monitor/ScreenShare/Users without this wrapper left the
/// Control, This PC and Groups entries blank.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

pub fn run(mut model: UiModel) -> anyhow::Result<()> {
    if let Some(dark) = theme::load_dark_preference() {
        model.dark = dark;
    }
    #[cfg(windows)]
    let _instance = match crate::instance::acquire()? {
        crate::instance::Acquired::Primary(guard) => guard,
        crate::instance::Acquired::Secondary => {
            let activated = crate::instance::activate_existing_with_retry();
            let _ = hive_service::logging::append_startup_event(
                if activated { "info" } else { "warn" },
                "single_instance",
                if activated {
                    "existing HiveControl instance was activated; second process exits"
                } else {
                    "existing HiveControl instance is starting but has no activation window yet; second process exits"
                },
            );
            return Ok(());
        }
    };
    view::run(model)
}

#[cfg(test)]
mod asset_tests {
    use super::*;

    #[test]
    fn navigation_icons_are_embedded() {
        for path in [
            "icons/monitor.svg",
            "icons/screen-share.svg",
            "icons/users.svg",
            "icons/sun.svg",
            "icons/moon.svg",
        ] {
            assert!(
                AppAssets.load(path).unwrap().is_some(),
                "missing navigation icon {path}"
            );
        }
    }
}
