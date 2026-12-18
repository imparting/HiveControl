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
            max_kbps: 120_000,
            bpp_hundredths: 15
        }
    );
    assert_eq!(
        VideoProfile::grid4(),
        VideoProfile {
            max_width: 1280,
            max_height: 720,
            max_fps: 60,
            max_kbps: 24_000,
            bpp_hundredths: 15
        }
    );
    assert_eq!(
        VideoProfile::grid9(),
        VideoProfile {
            max_width: 960,
            max_height: 540,
            max_fps: 30,
            max_kbps: 8_000,
            bpp_hundredths: 4
        }
    );
    assert_eq!(
        VideoProfile::smooth(),
        VideoProfile {
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            max_kbps: 3_000,
            bpp_hundredths: 4
        }
    );
    assert_eq!(
        VideoProfile::grid4_smooth(),
        VideoProfile {
            max_width: 1280,
            max_height: 720,
            max_fps: 30,
            max_kbps: 3_000,
            bpp_hundredths: 4
        }
    );
    assert_eq!(
        VideoProfile::grid9_smooth(),
        VideoProfile {
            max_width: 960,
            max_height: 540,
            max_fps: 30,
            max_kbps: 2_000,
            bpp_hundredths: 4
        }
    );
}

#[test]
fn smooth_profile_matches_uulans_lan_target() {
    let result = negotiate(&VideoProfile::smooth(), &display(2560, 1440, 144)).unwrap();
    assert_eq!(
        (result.width, result.height, result.fps, result.max_kbps),
        (1920, 1080, 30, 3_000)
    );
    let four = negotiate(&VideoProfile::grid4_smooth(), &display(1920, 1080, 60)).unwrap();
    assert_eq!(
        (four.width, four.height, four.fps, four.max_kbps),
        (1280, 720, 30, 3_000)
    );
    let nine = negotiate(&VideoProfile::grid9_smooth(), &display(1920, 1080, 60)).unwrap();
    assert_eq!(
        (nine.width, nine.height, nine.fps, nine.max_kbps),
        (960, 540, 30, 2_000)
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
                max_kbps: 1000,
                bpp_hundredths: 15
            },
            &display(1920, 1080, 60),
        ),
        Err(VideoError::InvalidProfile)
    );
}

#[test]
fn manual_quality_profiles_stay_distinct_on_a_sub_1080p_display() {
    let small = display(1774, 996, 60);
    let fhd = negotiate(&VideoProfile::full_hd(), &small).unwrap();
    let qhd = negotiate(&VideoProfile::qhd(), &small).unwrap();
    let native = negotiate(&VideoProfile::native(), &small).unwrap();

    assert_eq!((fhd.width, fhd.height, fhd.fps), (1774, 996, 60));
    assert_eq!((qhd.width, qhd.height, qhd.fps), (1774, 996, 60));
    assert_eq!((native.width, native.height, native.fps), (1774, 996, 60));
    assert_eq!(
        (fhd.max_kbps, qhd.max_kbps, native.max_kbps),
        (8_481, 15_902, 31_804)
    );

    let hd = negotiate(&VideoProfile::hd(), &small).unwrap();
    assert_eq!(
        (hd.width, hd.height, hd.fps, hd.max_kbps),
        (1280, 720, 60, 4_423)
    );
}
