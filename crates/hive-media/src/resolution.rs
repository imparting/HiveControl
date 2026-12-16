use std::collections::BTreeSet;
use std::os::windows::ffi::OsStrExt;

use anyhow::{bail, Context, Result};
use hive_protocol::video::DisplayMode;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_GLOBAL, CDS_TEST, CDS_UPDATEREGISTRY,
    DEVMODEW, DISP_CHANGE_SUCCESSFUL, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE,
};

use crate::displays::Display;

pub fn enumerate_modes(display: &Display) -> Result<Vec<DisplayMode>> {
    let raw = enumerate_raw(display)?;
    let mut unique = BTreeSet::new();
    for mode in raw {
        let width = mode.dmPelsWidth;
        let height = mode.dmPelsHeight;
        let refresh = mode.dmDisplayFrequency;
        if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX)
        {
            continue;
        }
        unique.insert((
            width as u16,
            height as u16,
            refresh.min(u32::from(u16::MAX)) as u16,
        ));
    }
    Ok(unique
        .into_iter()
        .map(|(width, height, refresh_hz)| DisplayMode {
            display_id: display.id,
            width,
            height,
            refresh_hz,
            primary: display.main,
        })
        .collect())
}

pub fn current_mode(display: &Display) -> Result<DisplayMode> {
    let device = wide(&display.device);
    let mut mode = empty_mode();
    let ok =
        unsafe { EnumDisplaySettingsW(PCWSTR(device.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode) };
    if !ok.as_bool() {
        bail!("EnumDisplaySettingsW failed for {}", display.device);
    }
    Ok(DisplayMode {
        display_id: display.id,
        width: mode.dmPelsWidth.min(u32::from(u16::MAX)) as u16,
        height: mode.dmPelsHeight.min(u32::from(u16::MAX)) as u16,
        refresh_hz: mode.dmDisplayFrequency.min(u32::from(u16::MAX)) as u16,
        primary: display.main,
    })
}

pub fn apply_mode(display: &Display, target: DisplayMode) -> Result<DisplayMode> {
    let device = wide(&display.device);
    let raw = enumerate_raw(display)?
        .into_iter()
        .find(|mode| {
            mode.dmPelsWidth == u32::from(target.width)
                && mode.dmPelsHeight == u32::from(target.height)
                && (target.refresh_hz == 0
                    || mode.dmDisplayFrequency == u32::from(target.refresh_hz))
        })
        .with_context(|| {
            format!(
                "display {} does not advertise {}x{}@{}",
                display.id, target.width, target.height, target.refresh_hz
            )
        })?;
    let ptr = PCWSTR(device.as_ptr());
    let test = unsafe { ChangeDisplaySettingsExW(ptr, Some(&raw), None, CDS_TEST, None) };
    if test != DISP_CHANGE_SUCCESSFUL {
        bail!("display mode test failed with status {}", test.0);
    }
    let changed = unsafe {
        ChangeDisplaySettingsExW(ptr, Some(&raw), None, CDS_UPDATEREGISTRY | CDS_GLOBAL, None)
    };
    if changed != DISP_CHANGE_SUCCESSFUL {
        bail!("display mode change failed with status {}", changed.0);
    }
    Ok(current_mode(display).unwrap_or(target))
}

fn enumerate_raw(display: &Display) -> Result<Vec<DEVMODEW>> {
    let device = wide(&display.device);
    let ptr = PCWSTR(device.as_ptr());
    let mut modes = Vec::new();
    for index in 0.. {
        let mut mode = empty_mode();
        if !unsafe { EnumDisplaySettingsW(ptr, ENUM_DISPLAY_SETTINGS_MODE(index), &mut mode) }
            .as_bool()
        {
            break;
        }
        modes.push(mode);
    }
    if modes.is_empty() {
        bail!("display {} reports no supported modes", display.device);
    }
    Ok(modes)
}

fn empty_mode() -> DEVMODEW {
    DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    }
}

fn wide(value: &str) -> Vec<u16> {
    std::ffi::OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}
