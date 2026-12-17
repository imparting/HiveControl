use hive_protocol::video::{negotiate, DisplayMode, VideoError, VideoProfile};

fn display(width: u16, height: u16, refresh_hz: u16) -> DisplayMode {
    DisplayMode {
        display_id: 1,
        width,
        height,
        refresh_hz,
        primary: true,
    }
}

#[test]
fn default_profiles_match_the_locked_performance_baseline() {
    assert_eq!(
        VideoProfile::solo(),
        VideoProfile {
            max_width: 3840,
            max_height: 2160,
            max_fps: 144,
            max_kbps: 120_000
        }
    );
    assert_eq!(
        VideoProfile::grid4(),
        VideoProfile {
            max_width: 1280,
            max_height: 720,
            max_fps: 60,
            max_kbps: 24_000
        }
    );
    assert_eq!(
        VideoProfile::grid9(),
        VideoProfile {
            max_width: 960,
            max_height: 540,
            max_fps: 30,
            max_kbps: 8_000
        }
    );
}

#[test]
fn negotiation_never_upscales_and_preserves_a_landscape_aspect_ratio() {
    let hd = negotiate(&VideoProfile::solo(), &display(1920, 1080, 60)).unwrap();
    assert_eq!(
        (hd.width, hd.height, hd.fps, hd.max_kbps),
        (1920, 1080, 60, 18_662)
    );

    let small = negotiate(&VideoProfile::solo(), &display(1366, 768, 144)).unwrap();
    assert_eq!(
        (small.width, small.height, small.fps, small.max_kbps),
        (1366, 768, 144, 22_660)
    );

    let wide_source = negotiate(&VideoProfile::grid4(), &display(3000, 2000, 60)).unwrap();
    assert_eq!(
        (
            wide_source.width,
            wide_source.height,
            wide_source.fps,
            wide_source.max_kbps
        ),
        (1080, 720, 60, 6_998)
    );
}

#[test]
fn portrait_displays_fit_within_the_profile_and_stay_even_sized() {
    let portrait = negotiate(&VideoProfile::grid9(), &display(1080, 1920, 60)).unwrap();
    assert_eq!(
        (
            portrait.width,
            portrait.height,
            portrait.fps,
            portrait.max_kbps
        ),
        (304, 540, 30, 3_000)
    );
    assert!(portrait.width % 2 == 0 && portrait.height % 2 == 0);
}

#[test]
fn low_refresh_and_odd_source_sizes_are_handled_without_exceeding_caps() {
    let result = negotiate(&VideoProfile::solo(), &display(1921, 1081, 24)).unwrap();
    assert_eq!(
        (result.width, result.height, result.fps, result.max_kbps),
        (1920, 1080, 24, 7_464)
    );
    assert!(negotiate(&VideoProfile::solo(), &display(0, 1080, 60)).is_err());
    assert_eq!(
        negotiate(
            &VideoProfile {
                max_width: 640,
                max_height: 360,
                max_fps: 0,
                max_kbps: 1000
            },
            &display(1920, 1080, 60),
        ),
        Err(VideoError::InvalidProfile)
    );
}
