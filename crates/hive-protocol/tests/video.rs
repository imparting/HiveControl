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
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            max_kbps: 20_000
        }
    );
    assert_eq!(
        VideoProfile::grid4(),
        VideoProfile {
            max_width: 960,
            max_height: 540,
            max_fps: 30,
            max_kbps: 8_000
        }
    );
    assert_eq!(
        VideoProfile::grid9(),
        VideoProfile {
            max_width: 640,
            max_height: 360,
            max_fps: 30,
            max_kbps: 4_000
        }
    );
}

#[test]
fn negotiation_never_upscales_and_preserves_a_landscape_aspect_ratio() {
    let hd = negotiate(&VideoProfile::solo(), &display(1920, 1080, 60)).unwrap();
    assert_eq!(
        (hd.width, hd.height, hd.fps, hd.max_kbps),
        (1920, 1080, 60, 20_000)
    );

    let small = negotiate(&VideoProfile::solo(), &display(1366, 768, 144)).unwrap();
    assert_eq!((small.width, small.height, small.fps), (1366, 768, 60));

    let wide_source = negotiate(&VideoProfile::grid4(), &display(3000, 2000, 60)).unwrap();
    assert_eq!((wide_source.width, wide_source.height), (810, 540));
}

#[test]
fn portrait_displays_fit_within_the_profile_and_stay_even_sized() {
    let portrait = negotiate(&VideoProfile::grid9(), &display(1080, 1920, 60)).unwrap();
    assert_eq!((portrait.width, portrait.height), (204, 360));
    assert_eq!(portrait.fps, 30);
    assert!(portrait.width % 2 == 0 && portrait.height % 2 == 0);
}

#[test]
fn low_refresh_and_odd_source_sizes_are_handled_without_exceeding_caps() {
    let result = negotiate(&VideoProfile::solo(), &display(1921, 1081, 24)).unwrap();
    assert_eq!((result.width, result.height, result.fps), (1920, 1080, 24));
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
