use hive_session::policy::Layout;
use hive_ui::model::{TileStatus, UiModel};

#[test]
fn demo_control_view_has_nine_slots_and_respects_connected_capacity() {
    let mut model = UiModel::demo();
    assert_eq!(model.layout, Layout::Nine);
    assert_eq!(model.visible_tiles().len(), 9);
    assert_eq!(model.connected_count(), 3);
    assert!(!model.can_set_layout(Layout::One));
    assert!(model.can_set_layout(Layout::Four));
    assert!(model.set_layout(Layout::One).is_err());
    model.set_layout(Layout::Four).unwrap();
    assert_eq!(model.visible_tiles().len(), 4);
}

#[test]
fn focused_and_zoomed_tiles_must_exist_and_offline_tiles_cannot_be_focused() {
    let mut model = UiModel::demo();
    model.focus(2).unwrap();
    assert_eq!(model.focused, Some(2));
    model.zoom(2).unwrap();
    assert_eq!(model.zoomed, Some(2));
    assert!(model.focus(8).is_err());
    assert!(model.zoom(8).is_err());
    assert_eq!(
        model.tiles.iter().find(|tile| tile.id == 8).unwrap().status,
        TileStatus::Offline
    );
}

#[test]
fn agent_switch_and_theme_toggle_are_local_ui_state() {
    let mut model = UiModel::demo();
    assert!(!model.agent_enabled);
    assert!(model.dark);
    model.agent_enabled = true;
    model.dark = false;
    assert!(model.agent_enabled);
    assert!(!model.dark);
}
