use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use anyhow::{bail, Result};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

use crate::encoder::{EncStats, Output};
use crate::worker::Blocking;

pub fn enabled() -> bool {
    false
}
pub fn describe() -> Vec<String> {
    Vec::new()
}
pub fn mark_broken() {}

pub struct QsvEncoder {
    pub hevc: bool,
    #[allow(dead_code)]
    pub chroma_444: bool,
    pub name: String,
}

impl QsvEncoder {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        _device: &ID3D11Device,
        _device_id: u32,
        _old_igpu: bool,
        _w: u32,
        _h: u32,
        _fps: u32,
        _kbps: u32,
        _codecs: &[bool],
        _next_id: Arc<AtomicU32>,
        _out: Output,
        _stats: Arc<EncStats>,
    ) -> Result<Self> {
        bail!("native Quick Sync backend is not enabled in this build")
    }

    pub fn request_keyframe(&self) {}
    pub fn set_rate(&self, _fps: u32, _kbps: u32) {}
}

impl Blocking<ID3D11Texture2D> for QsvEncoder {
    fn encode(&self, _picture: &ID3D11Texture2D, _capture_us: u64) -> Result<()> {
        bail!("native Quick Sync backend is not enabled in this build")
    }
}
