//! Windows desktop capture, hardware video coding and D3D11 presentation.
//!
//! The low-level capture/encode/decode modules are adapted from uulan's MIT-licensed
//! Windows media implementation. HiveControl currently keeps one active capture
//! display per Agent and binds Media Foundation / D3D11 paths to its own session layer.

mod cursor;
#[allow(dead_code)]
mod d3d11va;
mod desktop;
mod hdr;
mod hevc;
#[allow(dead_code)]
mod mouse;
mod nvenc;
mod qsv;
mod reason;
mod win;

pub mod capture;
pub mod decoder;
pub mod displays;
pub mod encoder;
pub mod pixels;
pub mod renderer;
pub mod resolution;
pub mod session;
pub mod worker;

use std::sync::OnceLock;
use std::time::Instant;

pub use displays::Display;
pub use win::{ComGuard, MfGuard};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub main: bool,
    pub name: String,
}

pub(crate) fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

pub(crate) fn log(message: impl AsRef<str>) {
    eprintln!("hive-media: {}", message.as_ref());
}

pub(crate) fn log_crumb(message: &str) {
    eprintln!("hive-media crumb: {message}");
}

pub(crate) fn system_mode() -> bool {
    false
}
