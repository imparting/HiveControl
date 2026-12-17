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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoProfile {
    pub max_width: u16,
    pub max_height: u16,
    pub max_fps: u16,
    pub max_kbps: u32,
}

impl VideoProfile {
    /// One focused stream: keep the native panel up to 4K and high refresh.
    pub const fn solo() -> Self {
        Self {
            max_width: 3840,
            max_height: 2160,
            max_fps: 144,
            max_kbps: 120_000,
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
        }
    }

    /// Four previews: clear enough to read while keeping aggregate LAN load sane.
    pub const fn grid4() -> Self {
        Self {
            max_width: 1280,
            max_height: 720,
            max_fps: 60,
            max_kbps: 24_000,
        }
    }

    /// Nine previews: compact thumbnails, not the default for one session.
    pub const fn grid9() -> Self {
        Self {
            max_width: 960,
            max_height: 540,
            max_fps: 30,
            max_kbps: 8_000,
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
        }
    }

    pub const fn native() -> Self {
        Self::solo()
    }

    pub const fn qhd() -> Self {
        Self {
            max_width: 2560,
            max_height: 1440,
            max_fps: 120,
            max_kbps: 80_000,
        }
    }

    pub const fn full_hd() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            max_kbps: 20_000,
        }
    }

    pub const fn hd() -> Self {
        Self {
            max_width: 1280,
            max_height: 720,
            max_fps: 60,
            max_kbps: 10_000,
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
        // uulan's default "Ultra" screen-content quality model: 0.15 bits per
        // pixel per frame, a 3 Mbit/s floor, and the selected profile as a cap.
        // This scales bitrate with resolution and refresh instead of forcing a
        // large CBR target into a small or low-rate preview.
        max_kbps: target_kbps(width, height, fps, profile.max_kbps),
    })
}

fn target_kbps(width: u16, height: u16, fps: u16, cap_kbps: u32) -> u32 {
    let pixels_per_second = u64::from(width) * u64::from(height) * u64::from(fps);
    // 0.15 bpp = 3 / 20_000 when expressed in kbit/s.
    let desired =
        (pixels_per_second.saturating_mul(3) / 20_000).clamp(3_000, u64::from(cap_kbps).max(3_000));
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
