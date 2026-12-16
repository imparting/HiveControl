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
    pub const fn solo() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            max_kbps: 20_000,
        }
    }

    pub const fn grid4() -> Self {
        Self {
            max_width: 960,
            max_height: 540,
            max_fps: 30,
            max_kbps: 8_000,
        }
    }

    pub const fn grid9() -> Self {
        Self {
            max_width: 640,
            max_height: 360,
            max_fps: 30,
            max_kbps: 4_000,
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

    Ok(NegotiatedVideo {
        width,
        height,
        fps: profile.max_fps.min(display.refresh_hz),
        max_kbps: profile.max_kbps,
    })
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
