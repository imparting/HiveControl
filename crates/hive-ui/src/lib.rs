pub mod model;
pub mod theme;
pub mod view;

use model::UiModel;

pub fn run(model: UiModel) {
    view::run(model);
}
