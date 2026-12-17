pub mod connections;
pub mod model;
pub mod theme;
pub mod view;

#[cfg(windows)]
pub mod tray;

use model::UiModel;

pub fn run(model: UiModel) -> anyhow::Result<()> {
    view::run(model)
}
