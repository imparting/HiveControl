use hive_console::backend::common_display_resolution;
use hive_protocol::video::DisplayMode;

fn mode(w: u16, h: u16, refresh: u16) -> DisplayMode {
    DisplayMode {
        display_id: 1,
        width: w,
        height: h,
        refresh_hz: refresh,
        primary: true,
    }
}

#[test]
fn common_resolution_prefers_the_highest_shared_area_then_refresh() {
    let reports = vec![
        (
            mode(1920, 1080, 60),
            vec![mode(1920, 1080, 60), mode(1280, 720, 60)],
        ),
        (
            mode(1280, 720, 60),
            vec![
                mode(3840, 2160, 60),
                mode(1280, 720, 60),
                mode(1280, 720, 75),
            ],
        ),
    ];
    assert_eq!(common_display_resolution(&reports), Some((1280, 720, 60)));
}

#[test]
fn no_shared_mode_is_reported_as_none() {
    let reports = vec![
        (mode(1920, 1080, 60), vec![mode(1920, 1080, 60)]),
        (mode(1280, 720, 60), vec![mode(1280, 720, 60)]),
    ];
    assert_eq!(common_display_resolution(&reports), None);
}
