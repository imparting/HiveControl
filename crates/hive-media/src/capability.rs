//! Brief startup capability probe for the fixed quality tiers.
//!
//! This checks the local GPU pipeline without opening a display capture: for
//! the highest tier first, it creates the H.264 encoder and decoder at the
//! tier's resolution/fps, encodes one synthetic NV12 frame and decodes it
//! back. The first tier that passes marks all lower tiers supported; tiers
//! above it are considered unsupported and disabled in the UI. The probe is
//! only run once per process at startup.

use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use hive_protocol::video::VideoProfile;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice};

use crate::decoder::Decoder;
use crate::encoder::{EncStats, Encoded, Encoder, Output};

fn log(message: impl AsRef<str>) {
    crate::log(format!("quality probe: {}", message.as_ref()));
}

/// Returns one bool per input profile. A tier is enabled only when the local
/// machine can quickly encode and decode a frame at that tier. Probe errors
/// fail open (all tiers enabled) so a transient probe failure never locks the
/// user out of video entirely.
pub fn probe_quality_support(profiles: &[VideoProfile]) -> Vec<bool> {
    let count = profiles.len();
    if count == 0 {
        return Vec::new();
    }
    match std::panic::catch_unwind(|| probe(profiles)) {
        Ok(Ok(supported)) => supported,
        Ok(Err(error)) => {
            log(format!("failed ({error:#}), keeping all tiers enabled"));
            vec![true; count]
        }
        Err(_) => {
            log("panicked, keeping all tiers enabled");
            vec![true; count]
        }
    }
}

fn probe(profiles: &[VideoProfile]) -> Result<Vec<bool>> {
    let _com = crate::ComGuard::init();
    let _mf = crate::MfGuard::startup().context("start Media Foundation")?;
    let (device, vendor) = open_probe_device()?;
    let mut supported = vec![false; profiles.len()];
    for index in (0..profiles.len()).rev() {
        let profile = &profiles[index];
        if probe_tier(&device, vendor, profile) {
            log(format!(
                "supported up to tier {index}: {}x{}@{} ({} kbps)",
                profile.max_width, profile.max_height, profile.max_fps, profile.max_kbps
            ));
            for slot in supported.iter_mut().take(index + 1) {
                *slot = true;
            }
            return Ok(supported);
        }
    }
    log("no tier passed; keeping all tiers enabled");
    Ok(vec![true; profiles.len()])
}

fn open_probe_device() -> Result<(ID3D11Device, u32)> {
    unsafe {
        let displays = crate::displays::all();
        let display = displays
            .iter()
            .find(|display| display.main)
            .or_else(|| displays.first());
        let adapter = display
            .and_then(crate::displays::open)
            .map(|(adapter, _)| adapter);
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let mut device = None;
        let mut context = None;
        let result = if let Some(adapter) = &adapter {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        } else {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        result.context("create D3D11 video device")?;
        let device: ID3D11Device = device.ok_or_else(|| anyhow!("no D3D11 device"))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let vendor = device
            .cast::<IDXGIDevice>()
            .ok()
            .and_then(|device| device.GetAdapter().ok())
            .and_then(|adapter| adapter.cast::<IDXGIAdapter1>().ok())
            .and_then(|adapter| adapter.GetDesc1().ok())
            .map(|desc| desc.VendorId)
            .unwrap_or(0);
        Ok((device, vendor))
    }
}

fn probe_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        if device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .is_err()
        {
            desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .context("create probe NV12 texture")?;
        }
        texture.ok_or_else(|| anyhow!("no probe NV12 texture"))
    }
}

fn probe_tier(device: &ID3D11Device, vendor: u32, profile: &VideoProfile) -> bool {
    let width = u32::from(profile.max_width);
    let height = u32::from(profile.max_height);
    let fps = u32::from(profile.max_fps);
    let kbps = profile.max_kbps.max(1);
    if width == 0 || height == 0 || fps == 0 {
        return false;
    }
    let label = format!("{width}x{height}@{fps}");
    let signal = Arc::new((Mutex::new(None::<Encoded>), Condvar::new()));
    let sink = Arc::clone(&signal);
    let output: Output = Arc::new(move |encoded: Encoded| {
        let (lock, cv) = &*sink;
        *lock.lock().unwrap() = Some(encoded);
        cv.notify_all();
    });
    let encoder = match Encoder::new(
        device,
        vendor,
        width,
        height,
        fps,
        kbps,
        false,
        false,
        false,
        Arc::new(AtomicU32::new(0)),
        output,
        Arc::new(EncStats::default()),
    ) {
        Ok(encoder) => encoder,
        Err(error) => {
            log(format!("{label}: encoder unavailable: {error:#}"));
            return false;
        }
    };
    let software = encoder.software;
    encoder.request_keyframe();
    let ready_deadline = Instant::now() + Duration::from_millis(300);
    while !encoder.wait_ready(Duration::from_millis(5)) {
        if Instant::now() >= ready_deadline {
            log(format!("{label}: encoder did not request input"));
            return false;
        }
    }
    let texture = if software {
        None
    } else {
        match probe_texture(device, width, height) {
            Ok(texture) => Some(texture),
            Err(error) => {
                log(format!("{label}: {error:#}"));
                return false;
            }
        }
    };
    let interval_ms = 1000.0 / f64::from(fps);
    // Allow about five frame intervals for the first encoded frame. The first
    // frame includes keyframe and encoder pipeline startup overhead (especially
    // for a cold hardware MFT), so a tight single-frame budget would falsely
    // disable a tier the machine can actually handle.
    let allowed = Duration::from_millis((interval_ms * 5.0).clamp(150.0, 350.0) as u64);
    let submit_started = Instant::now();
    let submit = if let Some(texture) = &texture {
        encoder.submit(texture, 1)
    } else {
        let nv12 = vec![0x80u8; width as usize * height as usize * 3 / 2];
        encoder.submit_nv12(&nv12, 1)
    };
    if let Err(error) = submit {
        log(format!("{label}: submit failed: {error:#}"));
        return false;
    }
    let deadline = Instant::now() + allowed + Duration::from_millis(100);
    let (lock, cv) = &*signal;
    let mut guard = lock.lock().unwrap();
    while guard.is_none() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (next, _) = cv.wait_timeout(guard, remaining).unwrap();
        guard = next;
    }
    let encoded = guard.take();
    drop(guard);
    drop(texture);
    drop(encoder);
    let Some(encoded) = encoded else {
        log(format!("{label}: encode timed out after {allowed:?}"));
        return false;
    };
    let elapsed = submit_started.elapsed();
    if elapsed > allowed {
        log(format!("{label}: too slow ({elapsed:?} > {allowed:?})"));
        return false;
    }
    match Decoder::new(device, false, width, height, fps) {
        Ok(mut decoder) => match decoder.decode(&encoded.data, encoded.id) {
            Ok(Some(_)) => true,
            Ok(None) => {
                log(format!("{label}: decoder produced no picture"));
                false
            }
            Err(error) => {
                log(format!("{label}: decode failed: {error:#}"));
                false
            }
        },
        Err(error) => {
            log(format!("{label}: decoder unavailable: {error:#}"));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "runs the real GPU encode/decode probe for the fixed startup test"]
    fn probe_reports_support_for_the_startup_tiers() {
        let profiles = [
            VideoProfile::performance(),
            VideoProfile::grid4_smooth(),
            VideoProfile::standard(),
            VideoProfile::high(),
            VideoProfile::ultra(),
        ];
        let supported = probe_quality_support(&profiles);
        assert_eq!(supported.len(), profiles.len());
        eprintln!("quality probe result: {supported:?}");
    }
}
