use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::path::Path;
use std::thread;
use std::time::Duration;

use libloading::Library;

use crate::SinkError;

use super::{Km04Backend, Km04Command, Km04Key, Km04MouseButton};

type OpenPathFn = unsafe extern "system" fn(*const c_char) -> c_int;
type VoidFn = unsafe extern "system" fn() -> c_int;
type OneIntFn = unsafe extern "system" fn(c_int) -> c_int;
type TwoIntFn = unsafe extern "system" fn(c_int, c_int) -> c_int;
type KeyNameFn = unsafe extern "system" fn(*const c_char) -> c_int;
type StringFn = unsafe extern "system" fn() -> *mut c_char;

pub struct WindowsKm04Backend {
    library: Library,
    path: Option<String>,
    connected: bool,
    absolute_mode: Option<bool>,
}

impl WindowsKm04Backend {
    pub fn open(
        library_path: impl AsRef<Path>,
        device_path: Option<&str>,
    ) -> Result<Self, SinkError> {
        let library = unsafe { Library::new(library_path.as_ref()) }
            .map_err(|error| SinkError::Backend(format!("load gbild64.dll: {error}")))?;
        let mut backend = Self {
            library,
            path: device_path.map(str::to_owned),
            connected: false,
            absolute_mode: None,
        };
        backend.open_device()?;
        Ok(backend)
    }

    pub fn sdk_version(&self) -> Result<String, SinkError> {
        self.read_string(b"sdkversion")
    }

    pub fn model(&self) -> Result<String, SinkError> {
        self.read_string(b"getmodel")
    }

    pub fn serial_number(&self) -> Result<String, SinkError> {
        self.read_string(b"getserialnumber")
    }

    pub fn firmware_version(&self) -> Result<String, SinkError> {
        self.read_string(b"getfirmwareversion")
    }

    /// Records the target geometry in an absolute-capable device. The SDK resets
    /// the device after a successful write, so the device is reopened and all
    /// deterministic timing settings are applied again.
    pub fn configure_absolute_screen(
        &mut self,
        width: i32,
        height: i32,
    ) -> Result<bool, SinkError> {
        let configured = self.call_two(b"setclientscreenresolution", width, height)? > 0;
        if !configured {
            self.absolute_mode = Some(false);
            return Ok(false);
        }
        self.connected = false;
        let _ = self.call_void(b"closedevice");
        thread::sleep(Duration::from_millis(500));
        self.open_device()?;
        self.absolute_mode = Some(true);
        Ok(true)
    }

    fn open_device(&mut self) -> Result<(), SinkError> {
        let opened = if let Some(path) = &self.path {
            let path = CString::new(path.as_str())
                .map_err(|_| SinkError::Backend("device path contains a NUL byte".into()))?;
            self.call_ptr(b"opendevicebypath", &path)?
        } else {
            self.call_one(b"opendevice", 0)?
        };
        if opened <= 0 {
            return Err(SinkError::Unavailable);
        }
        self.connected = true;
        self.apply_deterministic_timing()?;
        Ok(())
    }

    fn apply_deterministic_timing(&mut self) -> Result<(), SinkError> {
        self.require_positive(
            self.call_two(b"setpresskeydelay", 0, 0)?,
            "setpresskeydelay",
        )?;
        self.require_positive(
            self.call_two(b"setpressmousebuttondelay", 0, 0)?,
            "setpressmousebuttondelay",
        )?;
        self.require_positive(
            self.call_two(b"setmousemovementdelay", 0, 0)?,
            "setmousemovementdelay",
        )?;
        self.require_positive(
            self.call_one(b"setmousemovementmode", 3)?,
            "setmousemovementmode",
        )?;
        Ok(())
    }

    fn call_ptr(&self, name: &'static [u8], value: &CString) -> Result<c_int, SinkError> {
        let function = self.symbol::<OpenPathFn>(name)?;
        Ok(unsafe { function(value.as_ptr()) })
    }

    fn call_void(&self, name: &'static [u8]) -> Result<c_int, SinkError> {
        let function = self.symbol::<VoidFn>(name)?;
        Ok(unsafe { function() })
    }

    fn call_one(&self, name: &'static [u8], value: c_int) -> Result<c_int, SinkError> {
        let function = self.symbol::<OneIntFn>(name)?;
        Ok(unsafe { function(value) })
    }

    fn call_two(
        &self,
        name: &'static [u8],
        first: c_int,
        second: c_int,
    ) -> Result<c_int, SinkError> {
        let function = self.symbol::<TwoIntFn>(name)?;
        Ok(unsafe { function(first, second) })
    }

    fn symbol<T: Copy>(&self, name: &'static [u8]) -> Result<T, SinkError> {
        unsafe { self.library.get::<T>(name).map(|symbol| *symbol) }.map_err(|error| {
            SinkError::Backend(format!(
                "resolve {}: {error}",
                String::from_utf8_lossy(name)
            ))
        })
    }

    fn read_string(&self, name: &'static [u8]) -> Result<String, SinkError> {
        let function = self.symbol::<StringFn>(name)?;
        let pointer = unsafe { function() };
        if pointer.is_null() {
            return Ok(String::new());
        }
        Ok(unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned())
    }

    fn require_positive(&self, value: c_int, operation: &str) -> Result<(), SinkError> {
        if value > 0 {
            Ok(())
        } else {
            Err(SinkError::Backend(format!("{operation} returned {value}")))
        }
    }

    fn require_connected(&self) -> Result<(), SinkError> {
        if self.connected {
            Ok(())
        } else {
            Err(SinkError::Unavailable)
        }
    }
}

impl Drop for WindowsKm04Backend {
    fn drop(&mut self) {
        if self.connected {
            let _ = self.call_void(b"releaseallkey");
            let _ = self.call_void(b"releaseallmousebutton");
            let _ = self.call_void(b"closedevice");
        }
    }
}

impl Km04Backend for WindowsKm04Backend {
    fn apply(&mut self, command: &Km04Command) -> Result<(), SinkError> {
        self.require_connected()?;
        match command {
            Km04Command::Key { key, down } => {
                let Km04Key::Name(name) = key;
                let name = CString::new(*name)
                    .map_err(|_| SinkError::Backend("key name contains a NUL byte".into()))?;
                let symbol: &'static [u8] = if *down {
                    b"presskeybyname"
                } else {
                    b"releasekeybyname"
                };
                let function = self.symbol::<KeyNameFn>(symbol)?;
                let result = unsafe { function(name.as_ptr()) };
                self.require_positive(result, "key name command")
            }
            Km04Command::MouseButton { button, down } => {
                let number = match button {
                    Km04MouseButton::Left => 1,
                    Km04MouseButton::Middle => 2,
                    Km04MouseButton::Right => 3,
                    Km04MouseButton::X1 => 4,
                    Km04MouseButton::X2 => 5,
                };
                let symbol: &'static [u8] = if *down {
                    b"pressmousebutton"
                } else {
                    b"releasemousebutton"
                };
                self.require_positive(self.call_one(symbol, number)?, "mouse button command")
            }
            Km04Command::SetAbsolutePosition(x, y) => {
                if self.absolute_mode != Some(false)
                    && self.call_two(b"setmouseabsoluteposition", *x, *y)? > 0
                {
                    self.absolute_mode = Some(true);
                    return Ok(());
                }
                self.require_positive(
                    self.call_two(b"setmouseposition", *x, *y)?,
                    "setmouseposition",
                )?;
                self.absolute_mode = Some(false);
                Ok(())
            }
            Km04Command::MoveRelative { dx, dy } => self.require_positive(
                self.call_two(b"movemouserelative", i32::from(*dx), i32::from(*dy))?,
                "movemouserelative",
            ),
            Km04Command::Wheel(notches) => {
                let mut remaining = *notches;
                while remaining != 0 {
                    let chunk = remaining.clamp(-127, 127);
                    self.require_positive(
                        self.call_one(b"movemousewheel", chunk)?,
                        "movemousewheel",
                    )?;
                    remaining -= chunk;
                }
                Ok(())
            }
        }
    }

    fn release_all_key(&mut self) -> Result<(), SinkError> {
        if !self.connected {
            return Err(SinkError::Unavailable);
        }
        self.require_positive(self.call_void(b"releaseallkey")?, "releaseallkey")
    }

    fn release_all_mouse(&mut self) -> Result<(), SinkError> {
        if !self.connected {
            return Err(SinkError::Unavailable);
        }
        self.require_positive(
            self.call_void(b"releaseallmousebutton")?,
            "releaseallmousebutton",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn bundled_runtime_loads_and_reports_its_sdk_version() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../third_party/km04/gbild64.dll");
        let library = unsafe { Library::new(path) }.expect("bundled KM04 runtime must load");
        let function =
            unsafe { library.get::<StringFn>(b"sdkversion") }.expect("sdkversion export");
        let pointer = unsafe { function() };
        assert!(!pointer.is_null());
        let version = unsafe { CStr::from_ptr(pointer) }.to_string_lossy();
        assert!(!version.is_empty());
    }
}
