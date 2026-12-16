use hive_input::{map_scancode, normalize_point, CaptureRect, HostHotkey, HotkeyBindings};

#[test]
fn stream_coordinates_map_inside_negative_virtual_desktop_rects() {
    let rect = CaptureRect::new(-1920, 100, 0, 1180);
    assert_eq!(normalize_point(rect, -1920, 100), (0, 0));
    assert_eq!(normalize_point(rect, -1, 1179), (65535, 65535));
    let center = normalize_point(rect, -960, 640);
    assert!((center.0 as i32 - 32767).abs() <= 32);
    assert!((center.1 as i32 - 32767).abs() <= 32);
    assert_eq!(normalize_point(rect, -5000, 9999), (0, 65535));
}

#[test]
fn pc_set_1_scancodes_keep_extended_keys_distinct() {
    assert_eq!(map_scancode(0x1e, false), 0x1e);
    assert_eq!(map_scancode(0x4b, true), 0xe04b);
    assert_eq!(map_scancode(0x1c, true), 0xe01c);
    assert_eq!(map_scancode(0x36, false), 0x36);
}

#[test]
fn default_hotkeys_cover_safety_modes_layouts_and_focus_navigation() {
    let bindings = HotkeyBindings::default();
    assert_eq!(bindings.action_for(0x19), Some(HostHotkey::PauseToggle));
    assert_eq!(bindings.action_for(0x0e), Some(HostHotkey::ReleaseAll));
    assert_eq!(bindings.action_for(0x02), Some(HostHotkey::FocusSingle));
    assert_eq!(bindings.action_for(0x03), Some(HostHotkey::FocusBroadcast));
    assert_eq!(bindings.action_for(0x04), Some(HostHotkey::GlobalBroadcast));
    assert_eq!(bindings.action_for(0x3b), Some(HostHotkey::LayoutOne));
    assert_eq!(bindings.action_for(0x3e), Some(HostHotkey::LayoutFour));
    assert_eq!(bindings.action_for(0x43), Some(HostHotkey::LayoutNine));
    assert_eq!(bindings.action_for(0xe04d), Some(HostHotkey::FocusNext));
    assert_eq!(bindings.action_for(0xe04b), Some(HostHotkey::FocusPrevious));
}

#[test]
fn hotkey_bindings_are_case_insensitive_and_round_trip_through_json() {
    let bindings = HotkeyBindings {
        release_all: "F12".into(),
        ..Default::default()
    };
    assert_eq!(bindings.action_for(0x58), Some(HostHotkey::ReleaseAll));
    let json = serde_json::to_string(&bindings).unwrap();
    let decoded: HotkeyBindings = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, bindings);
}
