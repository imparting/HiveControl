pub mod config;
pub mod dpapi;
pub mod logging;
pub mod ui_settings;
pub mod video_quality;

#[cfg(windows)]
pub mod role;
#[cfg(windows)]
pub mod windows_service;
