use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use libloading::Library;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
};

use crate::SinkError;

use super::{Km04Backend, Km04Command, Km04Key, Km04MouseButton};

type OpenPathFn = unsafe extern "system" fn(*const c_char) -> c_int;
type VoidFn = unsafe extern "system" fn() -> c_int;
type OneIntFn = unsafe extern "system" fn(c_int) -> c_int;
type TwoIntFn = unsafe extern "system" fn(c_int, c_int) -> c_int;
type KeyNameFn = unsafe extern "system" fn(*const c_char) -> c_int;
type StringFn = unsafe extern "system" fn() -> *mut c_char;

/// AP-KM04 drops closely-spaced HID reports; sub-2ms press/release pairs can
/// lose the release and leave a button stuck down. Keep a safety margin above
/// the measured 2ms minimum.
const MIN_HID_REPORT_GAP: Duration = Duration::from_millis(3);

const SNAP_MAX_REPORTS: usize = 4096;
const SNAP_MAX_DURATION: Duration = Duration::from_secs(10);

const MIN_SCALE: f64 = 0.01;
const MAX_SCALE: f64 = 16.0;
const MIN_MEASURED_SCALE: f64 = 0.003;
const MAX_MEASURED_SCALE: f64 = 32.0;

#[derive(Clone, Copy, Debug)]
struct RelativeReport {
    before_x: i32,
    before_y: i32,
    requested_x: i32,
    requested_y: i32,
}

pub struct WindowsKm04Backend {
    library: Library,
    path: Option<String>,
    connected: bool,
    last_hid_report: Option<Instant>,
    cursor_scale_x: f64,
    cursor_scale_y: f64,
    last_relative_report: Option<RelativeReport>,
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
            last_hid_report: None,
            cursor_scale_x: 1.0,
            cursor_scale_y: 1.0,
            last_relative_report: None,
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
        self.configure_device()?;
        Ok(())
    }

    /// The SDK's default case-sensitive mapping automatically adds Shift for
    /// uppercase letter names. HiveControl forwards physical key scancodes and
    /// Shift separately, so disable that translation and use lowercase names.
    fn configure_device(&mut self) -> Result<(), SinkError> {
        self.require_positive(self.call_one(b"setcasesensitive", 0)?, "setcasesensitive")
    }

    fn cursor_position(&self) -> Result<POINT, SinkError> {
        let mut point = POINT::default();
        unsafe { GetCursorPos(&mut point) }
            .map_err(|error| SinkError::Backend(format!("GetCursorPos failed: {error}")))?;
        Ok(point)
    }

    fn wait_hid_report_gap(&self) {
        if let Some(last) = self.last_hid_report {
            let deadline = last + MIN_HID_REPORT_GAP;
            let now = Instant::now();
            if deadline > now {
                thread::sleep(deadline - now);
            }
        }
    }

    fn move_relative_raw(&mut self, dx: c_int, dy: c_int) -> Result<(), SinkError> {
        self.wait_hid_report_gap();
        let result = self.call_two(b"movemouserelative", dx, dy);
        self.last_hid_report = Some(Instant::now());
        let value = result?;
        self.require_positive(value, "movemouserelative")
    }

    fn consume_relative_feedback(&mut self, current: POINT) {
        if let Some(report) = self.last_relative_report.take() {
            self.update_scale_from_report(report, current);
        }
    }

    fn update_scale_from_report(&mut self, report: RelativeReport, current: POINT) {
        let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) };

        if report.requested_x.abs() >= 8 {
            let actual = current.x - report.before_x;
            let away_from_edge =
                screen_width <= 1 || (current.x > 0 && current.x < screen_width - 1);
            if actual != 0 && away_from_edge {
                let measured = f64::from(actual) / f64::from(report.requested_x);
                if (MIN_MEASURED_SCALE..=MAX_MEASURED_SCALE).contains(&measured) {
                    if report.requested_x.abs() >= 16 {
                        self.cursor_scale_x = measured;
                    } else {
                        self.cursor_scale_x = self.cursor_scale_x * 0.75 + measured * 0.25;
                    }
                }
            }
        }

        if report.requested_y.abs() >= 8 {
            let actual = current.y - report.before_y;
            let away_from_edge =
                screen_height <= 1 || (current.y > 0 && current.y < screen_height - 1);
            if actual != 0 && away_from_edge {
                let measured = f64::from(actual) / f64::from(report.requested_y);
                if (MIN_MEASURED_SCALE..=MAX_MEASURED_SCALE).contains(&measured) {
                    if report.requested_y.abs() >= 16 {
                        self.cursor_scale_y = measured;
                    } else {
                        self.cursor_scale_y = self.cursor_scale_y * 0.75 + measured * 0.25;
                    }
                }
            }
        }
    }

    fn cursor_tolerance(&self) -> i32 {
        tolerance_for(self.cursor_scale_x.max(self.cursor_scale_y))
    }

    /// Sends at most one report toward `(target_x, target_y)` and returns
    /// whether the target has been reached. Used for the continuous 125Hz
    /// absolute-motion stream so one tick never blocks for a long move.
    fn step_toward_once(&mut self, target_x: i32, target_y: i32) -> Result<bool, SinkError> {
        self.require_connected()?;
        self.wait_hid_report_gap();
        let current = self.cursor_position()?;
        self.consume_relative_feedback(current);

        let error_x = target_x - current.x;
        let error_y = target_y - current.y;
        let tolerance = self.cursor_tolerance();
        if error_x.abs() <= tolerance && error_y.abs() <= tolerance {
            return Ok(true);
        }

        let dx = counts_for(error_x, self.cursor_scale_x);
        let dy = counts_for(error_y, self.cursor_scale_y);
        self.move_relative_raw(dx, dy)?;
        self.last_relative_report = Some(RelativeReport {
            before_x: current.x,
            before_y: current.y,
            requested_x: dx,
            requested_y: dy,
        });
        Ok(false)
    }

    /// Synchronously converges on an absolute target before a click or scroll.
    /// The feedback loop works for every Windows pointer speed and never
    /// assumes a fixed pixels-per-HID-count ratio.
    fn snap_to_position(&mut self, target_x: i32, target_y: i32) -> Result<(), SinkError> {
        self.require_connected()?;
        let start = Instant::now();
        let mut reports = 0usize;
        let mut stalled = 0u32;
        let mut converged = false;

        while reports < SNAP_MAX_REPORTS && start.elapsed() < SNAP_MAX_DURATION {
            self.wait_hid_report_gap();
            let current = self.cursor_position()?;
            self.consume_relative_feedback(current);

            let tolerance = self.cursor_tolerance();
            let error_x = target_x - current.x;
            let error_y = target_y - current.y;
            if error_x.abs() <= tolerance && error_y.abs() <= tolerance {
                converged = true;
                break;
            }

            let dx = counts_for(error_x, self.cursor_scale_x);
            let dy = counts_for(error_y, self.cursor_scale_y);
            let before = current;
            self.move_relative_raw(dx, dy)?;
            self.wait_hid_report_gap();

            let mut after = self.cursor_position()?;
            let poll_end = Instant::now() + Duration::from_millis(15);
            while after.x == before.x && after.y == before.y && Instant::now() < poll_end {
                thread::sleep(Duration::from_millis(1));
                after = self.cursor_position()?;
            }

            if after.x == before.x && after.y == before.y {
                stalled = stalled.saturating_add(1);
            } else {
                stalled = 0;
            }
            self.update_scale_from_report(
                RelativeReport {
                    before_x: before.x,
                    before_y: before.y,
                    requested_x: dx,
                    requested_y: dy,
                },
                after,
            );
            reports += 1;
            if stalled >= 5 {
                break;
            }
        }

        let final_position = self.cursor_position()?;
        let tolerance = self.cursor_tolerance();
        if converged
            || ((target_x - final_position.x).abs() <= tolerance
                && (target_y - final_position.y).abs() <= tolerance)
        {
            Ok(())
        } else {
            Err(SinkError::Backend(format!(
                "KM04 cursor did not converge to ({target_x}, {target_y}) within {SNAP_MAX_DURATION:?} (reports={reports})"
            )))
        }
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
                self.wait_hid_report_gap();
                let result = unsafe { function(name.as_ptr()) };
                self.last_hid_report = Some(Instant::now());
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
                let function = self.symbol::<OneIntFn>(symbol)?;
                self.wait_hid_report_gap();
                let result = unsafe { function(number) };
                self.last_hid_report = Some(Instant::now());
                self.require_positive(result, "mouse button command")
            }
            Km04Command::StepToward(x, y) => self.step_toward_once(*x, *y).map(|_| ()),
            Km04Command::SetAbsolutePosition(x, y) => self.snap_to_position(*x, *y),
            Km04Command::MoveRelative { dx, dy } => {
                if *dx == 0 && *dy == 0 {
                    return Ok(());
                }
                // Do not mix a relative input command with scale feedback from
                // an earlier absolute step.
                self.last_relative_report = None;
                self.move_relative_raw(i32::from(*dx), i32::from(*dy))
            }
            Km04Command::Wheel(notches) => {
                let mut remaining = *notches;
                while remaining != 0 {
                    let chunk = remaining.clamp(-127, 127);
                    self.wait_hid_report_gap();
                    let result = self.call_one(b"movemousewheel", chunk);
                    self.last_hid_report = Some(Instant::now());
                    let value = result?;
                    self.require_positive(value, "movemousewheel")?;
                    remaining -= chunk;
                }
                Ok(())
            }
        }
    }

    fn step_toward(&mut self, x: i32, y: i32) -> Result<bool, SinkError> {
        self.step_toward_once(x, y)
    }

    fn release_all_key(&mut self) -> Result<(), SinkError> {
        if !self.connected {
            return Err(SinkError::Unavailable);
        }
        self.wait_hid_report_gap();
        let result = self.call_void(b"releaseallkey");
        self.last_hid_report = Some(Instant::now());
        self.last_relative_report = None;
        let value = result?;
        self.require_positive(value, "releaseallkey")
    }

    fn release_all_mouse(&mut self) -> Result<(), SinkError> {
        if !self.connected {
            return Err(SinkError::Unavailable);
        }
        self.wait_hid_report_gap();
        let result = self.call_void(b"releaseallmousebutton");
        self.last_hid_report = Some(Instant::now());
        self.last_relative_report = None;
        let value = result?;
        self.require_positive(value, "releaseallmousebutton")
    }
}

fn counts_for(error: i32, scale: f64) -> i32 {
    if error == 0 {
        return 0;
    }
    let scale = if scale.is_finite() {
        scale.clamp(MIN_SCALE, MAX_SCALE)
    } else {
        1.0
    };
    let mut count = (f64::from(error) / scale).round().clamp(-127.0, 127.0) as i32;
    if count == 0 {
        count = if error > 0 { 1 } else { -1 };
    }
    count
}

fn tolerance_for(scale: f64) -> i32 {
    // Windows maps one HID count to ~4px at the maximum pointer speed. Once a
    // single count can move more than 2px, a 1px stopping window is not
    // reachable for every target residue; 2px is the contract boundary and
    // still guarantees an accurate click without an endless correction loop.
    if scale > 2.0 {
        2
    } else {
        1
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

    #[test]
    fn counts_for_rounds_clamps_and_never_emits_a_zero_step() {
        assert_eq!(counts_for(0, 0.75), 0);
        assert_eq!(counts_for(5, 0.75), 7);
        assert_eq!(counts_for(-5, 0.75), -7);
        assert_eq!(counts_for(500, 0.75), 127);
        assert_eq!(counts_for(-500, 0.75), -127);
        assert_eq!(counts_for(1, 32.0), 1);
        assert_eq!(counts_for(-1, 32.0), -1);
        assert_eq!(counts_for(3, f64::NAN), 3);
    }

    #[test]
    fn tolerance_widens_only_when_one_hid_count_can_exceed_two_pixels() {
        assert_eq!(tolerance_for(0.031), 1);
        assert_eq!(tolerance_for(0.75), 1);
        assert_eq!(tolerance_for(2.0), 1);
        assert_eq!(tolerance_for(2.5), 2);
        assert_eq!(tolerance_for(3.5), 2);
        assert_eq!(tolerance_for(4.01), 2);
    }
}
