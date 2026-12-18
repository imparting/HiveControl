pub mod connections;
pub mod model;
pub mod theme;
pub mod view;

#[cfg(windows)]
mod instance;
#[cfg(windows)]
pub mod tray;

use model::UiModel;

pub fn run(model: UiModel) -> anyhow::Result<()> {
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
