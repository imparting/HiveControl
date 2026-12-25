use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMode {
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
    pub primary: bool,
}

/// Bits per pixel per frame in hundredths. The default preserves the
/// original Ultra (0.15 bpp) profile for peers that do not send this field.
const fn default_bpp_hundredths() -> u16 {
    15
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoProfile {
    pub max_width: u16,
    pub max_height: u16,
    pub max_fps: u16,
    pub max_kbps: u32,
    #[serde(default = "default_bpp_hundredths")]
    pub bpp_hundredths: u16,
}

impl VideoProfile {
    /// One focused stream: keep the native panel up to 4K and high refresh.
    pub const fn solo() -> Self {
        Self {
            max_width: 3840,
            max_height: 2160,
            max_fps: 144,
            max_kbps: 120_000,
            bpp_hundredths: 15,
        }
    }

    /// uulan's "Smooth" sweet spot for a single LAN viewer: 1080p30 at
    /// 2-3 Mbit/s is far more responsive than pushing native 4K/144 fps over
    /// Wi-Fi or a busy remote encoder. Users can still select a higher manual
    /// profile when their link can sustain it.
    pub const fn smooth() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            max_kbps: 3_000,
            bpp_hundredths: 4,
        }
    }

    /// Four previews: clear enough to read while keeping aggregate LAN load sane.
    pub const fn grid4() -> Self {
        Self {
            max_width: 1280,
            max_height: 720,
            max_fps: 60,
            max_kbps: 24_000,
            bpp_hundredths: 15,
        }
    }

    /// Nine previews: compact thumbnails, not the default for one session.
    pub const fn grid9() -> Self {
        Self {
            max_width: 960,
            max_height: 540,
            max_fps: 30,
            max_kbps: 8_000,
            bpp_hundredths: 4,
        }
    }

    /// Four-session auto profile: 720p30 keeps four simultaneous encoders
    /// light enough for Wi-Fi and software encoders.
    pub const fn grid4_smooth() -> Self {
        Self {
            max_width: 1280,
            max_height: 720,
            max_fps: 30,
            max_kbps: 3_000,
            bpp_hundredths: 4,
        }
    }

    /// Nine-session auto profile: compact thumbnails at the same 30 fps
    /// cadence, with a lower per-stream cap.
    pub const fn grid9_smooth() -> Self {
        Self {
            max_width: 960,
            max_height: 540,
            max_fps: 30,
            max_kbps: 2_000,
            bpp_hundredths: 4,
        }
    }

    /// Manual "Original" profile: native resolution/refresh with uulan's
    /// near-lossless 0.30 bpp screen-content target.
    pub const fn native() -> Self {
        Self {
            max_width: 3840,
            max_height: 2160,
            max_fps: 144,
            max_kbps: 120_000,
            bpp_hundredths: 30,
        }
    }

    /// Manual "2K Ultra" profile (0.15 bpp).
    pub const fn qhd() -> Self {
        Self {
            max_width: 2560,
            max_height: 1440,
            max_fps: 120,
            max_kbps: 80_000,
            bpp_hundredths: 15,
        }
    }

    /// Manual "1080p High" profile (0.08 bpp).
    pub const fn full_hd() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            max_kbps: 20_000,
            bpp_hundredths: 8,
        }
    }

    /// Manual "720p High" profile (0.08 bpp).
    pub const fn hd() -> Self {
        Self {
            max_width: 1280,
            max_height: 720,
            max_fps: 60,
            max_kbps: 10_000,
            bpp_hundredths: 8,
        }
    }

    /// Unified default quality profile used by every layout until the
    /// console selects one of the user-editable five quality presets.
    pub const fn standard() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            max_kbps: 8_000,
            bpp_hundredths: 8,
        }
    }

    /// Lowest-bandwidth quality preset: 540p30 at 1.5 Mbit/s.
    pub const fn performance() -> Self {
        Self {
            max_width: 960,
            max_height: 540,
            max_fps: 30,
            max_kbps: 1_500,
            bpp_hundredths: 4,
        }
    }

    /// High quality preset: 1080p60 with a 0.12 bpp screen-content target.
    pub const fn high() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            max_kbps: 20_000,
            bpp_hundredths: 12,
        }
    }

    /// Ultra quality preset: up to 4K60 with a 0.20 bpp target.
    pub const fn ultra() -> Self {
        Self {
            max_width: 3840,
            max_height: 2160,
            max_fps: 60,
            max_kbps: 60_000,
            bpp_hundredths: 20,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegotiatedVideo {
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub max_kbps: u32,
}

/// Result of a successful `SetVideoProfile` command. `first_frame_id` is the
/// encoder-assigned id of the first frame produced by the replacement encoder;
/// `None` means the active encoder did not need rebuilding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedVideoProfile {
    pub negotiated: NegotiatedVideo,
    pub first_frame_id: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum VideoError {
    #[error("video profile is invalid")]
    InvalidProfile,
    #[error("display mode is invalid")]
    InvalidDisplay,
}

pub fn negotiate(
    profile: &VideoProfile,
    display: &DisplayMode,
) -> Result<NegotiatedVideo, VideoError> {
    if profile.max_width < 2
        || profile.max_height < 2
        || profile.max_fps == 0
        || profile.max_kbps == 0
        || profile.bpp_hundredths == 0
    {
        return Err(VideoError::InvalidProfile);
    }
    if display.width < 2 || display.height < 2 || display.refresh_hz == 0 {
        return Err(VideoError::InvalidDisplay);
    }

    let max_width = even_down(profile.max_width);
    let max_height = even_down(profile.max_height);
    let (width, height) = if display.width <= max_width && display.height <= max_height {
        (even_down(display.width), even_down(display.height))
    } else if u64::from(display.width) * u64::from(max_height)
        > u64::from(display.height) * u64::from(max_width)
    {
        let height = even_round_ratio(display.height, max_width, display.width)
            .min(max_height)
            .max(2);
        (max_width, height)
    } else {
        let width = even_round_ratio(display.width, max_height, display.height)
            .min(max_width)
            .max(2);
        (width, max_height)
    };

    let fps = profile.max_fps.min(display.refresh_hz);
    Ok(NegotiatedVideo {
        width,
        height,
        fps,
        // uulan's screen-content quality model: the selected profile's bits
        // per pixel per frame, a 3 Mbit/s floor, and the profile cap. Scaling
        // with resolution and refresh keeps low-rate previews light while
        // letting manual quality presets differ even when the panel caps the
        // negotiated resolution/refresh rate.
        max_kbps: target_kbps(width, height, fps, profile.max_kbps, profile.bpp_hundredths),
    })
}

fn target_kbps(width: u16, height: u16, fps: u16, cap_kbps: u32, bpp_hundredths: u16) -> u32 {
    let pixels_per_second = u64::from(width) * u64::from(height) * u64::from(fps);
    // bpp/100 bits per pixel, converted to kbit/s: pixels/s * bpp100 / 100_000.
    let desired = (pixels_per_second.saturating_mul(u64::from(bpp_hundredths)) / 100_000)
        .clamp(3_000, u64::from(cap_kbps).max(3_000));
    desired.min(u64::from(cap_kbps)) as u32
}

fn even_down(value: u16) -> u16 {
    value & !1
}

fn even_round_ratio(numerator: u16, scale: u16, denominator: u16) -> u16 {
    let numerator = u64::from(numerator) * u64::from(scale);
    let denominator = u64::from(denominator);
    let rounded = ((numerator + denominator / 2) / denominator).min(u64::from(u16::MAX)) as u16;
    rounded.saturating_add(rounded & 1)
}
