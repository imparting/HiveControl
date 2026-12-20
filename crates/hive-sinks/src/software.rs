use std::collections::HashSet;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hive_protocol::input::{InputEvent, MouseButton};
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::{ApplyOutcome, InputSink, SinkError, SinkKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    fn from_rect(rect: RECT) -> Self {
        Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }
}

#[derive(Default)]
struct State {
    keys: HashSet<u16>,
    buttons: u8,
}

/// Fixed cadence for applying coalesced pointer motion: 125 Hz. Matches the
/// controller pump so steady motion is applied immediately on arrival while
/// bursts collapse to the newest position instead of replaying stale samples
/// from the UDP receive buffer.
const MOTION_INTERVAL: Duration = Duration::from_millis(8);

/// Coalesced pointer motion waiting for the worker thread. Absolute positions
/// supersede everything before them; relative deltas after an absolute move
/// are accumulated.
#[derive(Default, Debug, PartialEq, Eq)]
struct PendingMotion {
    absolute: Option<(u16, u16)>,
    relative: (i32, i32),
}

impl PendingMotion {
    fn push(&mut self, event: &InputEvent) -> bool {
        match event {
            InputEvent::MouseAbsolute { x, y } => {
                self.absolute = Some((*x, *y));
                self.relative = (0, 0);
                true
            }
            InputEvent::MouseRelative { dx, dy } => {
                self.relative.0 = self.relative.0.saturating_add(i32::from(*dx));
                self.relative.1 = self.relative.1.saturating_add(i32::from(*dy));
                true
            }
            _ => false,
        }
    }

    fn has_motion(&self) -> bool {
        self.absolute.is_some() || self.relative != (0, 0)
    }

    fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

struct SoftwareSinkInner {
    rect: Mutex<ScreenRect>,
    state: Mutex<State>,
    motion: Mutex<PendingMotion>,
    motion_wake: Condvar,
    stop: AtomicBool,
}

pub struct WindowsSoftwareSink {
    inner: Arc<SoftwareSinkInner>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl WindowsSoftwareSink {
    pub fn new(rect: RECT) -> Self {
        hive_protocol::timing::ensure_high_resolution_timer();
        let inner = Arc::new(SoftwareSinkInner {
            rect: Mutex::new(ScreenRect::from_rect(rect)),
            state: Mutex::new(State::default()),
            motion: Mutex::new(PendingMotion::default()),
            motion_wake: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let worker_inner = Arc::clone(&inner);
        let worker = std::thread::Builder::new()
            .name("hive-software-motion".into())
            .spawn(move || run_motion_worker(worker_inner))
            .ok();
        Self { inner, worker }
    }

    pub fn set_rect(&self, rect: RECT) {
        *self.inner.rect.lock().unwrap() = ScreenRect::from_rect(rect);
    }

    pub fn set_display_geometry(&self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        self.set_rect(RECT {
            left: origin_x,
            top: origin_y,
            right: origin_x.saturating_add(width as i32),
            bottom: origin_y.saturating_add(height as i32),
        });
    }
}

fn run_motion_worker(inner: Arc<SoftwareSinkInner>) {
    let mut next_send = Instant::now();
    loop {
        {
            let mut motion = inner.motion.lock().unwrap();
            loop {
                if inner.stop.load(Ordering::Relaxed) {
                    return;
                }
                if motion.has_motion() {
                    let now = Instant::now();
                    if now >= next_send {
                        break;
                    }
                    let wait = next_send.saturating_duration_since(now);
                    motion = inner.motion_wake.wait_timeout(motion, wait).unwrap().0;
                } else {
                    motion = inner
                        .motion_wake
                        .wait_timeout(motion, Duration::from_millis(50))
                        .unwrap()
                        .0;
                }
            }
        }
        // Take the pending motion while holding the state lock so keys and
        // buttons cannot overtake a pointer sample that was queued earlier.
        let Ok(mut state) = inner.state.lock() else {
            continue;
        };
        let pending = inner.motion.lock().unwrap().take();
        if !pending.has_motion() {
            continue;
        }
        next_send = Instant::now() + MOTION_INTERVAL;
        if inner.apply_motion(pending).is_err() {
            let _ = inner.release_locked(&mut state);
        }
    }
}

impl SoftwareSinkInner {
    fn apply_motion(&self, pending: PendingMotion) -> Result<(), SinkError> {
        if let Some((x, y)) = pending.absolute {
            let point = stream_point(*self.rect.lock().unwrap(), x, y);
            send_inputs(&[absolute_move(point)])?;
        }
        let (mut dx, mut dy) = pending.relative;
        if dx != 0 || dy != 0 {
            let mut inputs = Vec::new();
            while dx != 0 || dy != 0 {
                let sx = dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
                let sy = dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
                dx -= sx;
                dy -= sy;
                inputs.push(mouse(sx, sy, 0, MOUSEEVENTF_MOVE));
            }
            send_inputs(&inputs)?;
        }
        Ok(())
    }

    fn apply_locked(&self, state: &mut State, event: &InputEvent) -> Result<(), SinkError> {
        match event {
            InputEvent::Key {
                scancode,
                down,
                repeat: _,
            } => {
                let scancode = normalize_scancode(*scancode);
                let input = key_input(scancode, *down);
                send_inputs(&[input])?;
                if *down {
                    state.keys.insert(scancode);
                } else {
                    state.keys.remove(&scancode);
                }
            }
            InputEvent::MouseButton {
                button,
                down,
                at_current,
                x,
                y,
            } => {
                let (flags, data) = mouse_button_flags(*button, *down);
                let button_input = mouse(0, 0, data, flags);
                if *at_current {
                    send_inputs(&[button_input])?;
                } else {
                    let point = stream_point(*self.rect.lock().unwrap(), *x, *y);
                    send_inputs(&[absolute_move(point), button_input])?;
                }
                let bit = 1u8 << mouse_index(*button);
                if *down {
                    state.buttons |= bit;
                } else {
                    state.buttons &= !bit;
                }
            }
            InputEvent::Scroll { dx, dy } => {
                let mut inputs = Vec::with_capacity(2);
                if *dy != 0 {
                    inputs.push(mouse(0, 0, i32::from(*dy), MOUSEEVENTF_WHEEL));
                }
                if *dx != 0 {
                    inputs.push(mouse(0, 0, i32::from(*dx), MOUSEEVENTF_HWHEEL));
                }
                if !inputs.is_empty() {
                    send_inputs(&inputs)?;
                }
            }
            InputEvent::MouseAbsolute { x, y } => {
                let point = stream_point(*self.rect.lock().unwrap(), *x, *y);
                send_inputs(&[absolute_move(point)])?;
            }
            InputEvent::MouseRelative { dx, dy } => {
                send_inputs(&[mouse(i32::from(*dx), i32::from(*dy), 0, MOUSEEVENTF_MOVE)])?;
            }
            InputEvent::ReleaseAll => unreachable!("handled before locking"),
        }
        Ok(())
    }

    fn release_locked(&self, state: &mut State) -> Result<(), SinkError> {
        self.motion.lock().unwrap().clear();
        let mut inputs = Vec::new();
        for scancode in &state.keys {
            inputs.push(key_input(*scancode, false));
        }
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ] {
            if state.buttons & (1 << mouse_index(button)) != 0 {
                let (flags, data) = mouse_button_flags(button, false);
                inputs.push(mouse(0, 0, data, flags));
            }
        }
        if !inputs.is_empty() {
            send_inputs(&inputs)?;
        }
        // Keep the held-input set until SendInput accepts the release so a
        // transient failure can be retried instead of forgetting a stuck key
        // or mouse button.
        state.keys.clear();
        state.buttons = 0;
        Ok(())
    }
}

impl InputSink for WindowsSoftwareSink {
    fn set_display_geometry(&self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        WindowsSoftwareSink::set_display_geometry(self, origin_x, origin_y, width, height)
    }

    fn kind(&self) -> SinkKind {
        SinkKind::Software
    }

    fn apply(&self, event: &InputEvent) -> Result<ApplyOutcome, SinkError> {
        if matches!(event, InputEvent::ReleaseAll) {
            self.release_all()?;
            return Ok(ApplyOutcome::Delivered);
        }
        {
            let mut motion = self.inner.motion.lock().unwrap();
            let was_idle = !motion.has_motion();
            if motion.push(event) {
                drop(motion);
                if was_idle {
                    self.inner.motion_wake.notify_one();
                }
                return Ok(ApplyOutcome::Delivered);
            }
        }
        // Keys, buttons and wheel are applied immediately after flushing any
        // queued pointer sample so input ordering stays deterministic.
        let result = {
            let mut state = self.inner.state.lock().unwrap();
            let pending = self.inner.motion.lock().unwrap().take();
            self.inner.motion_wake.notify_one();
            match self.inner.apply_motion(pending) {
                Ok(()) => self.inner.apply_locked(&mut state, event),
                Err(error) => Err(error),
            }
        };
        if result.is_err() {
            let _ = self.release_all();
        }
        result.map(|()| ApplyOutcome::Delivered)
    }

    fn release_all(&self) -> Result<(), SinkError> {
        let mut state = self.inner.state.lock().unwrap();
        self.inner.release_locked(&mut state)
    }
}

impl Drop for WindowsSoftwareSink {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        self.inner.motion_wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Ok(mut state) = self.inner.state.lock() {
            let _ = self.inner.release_locked(&mut state);
        }
    }
}

fn normalize_scancode(scancode: u16) -> u16 {
    if scancode == 0xe036 {
        0x36
    } else {
        scancode
    }
}

fn key_input(scancode: u16, down: bool) -> INPUT {
    if scancode == 0x45 || scancode == 0xe11d {
        let virtual_key = if scancode == 0x45 {
            VIRTUAL_KEY(0x90)
        } else {
            VIRTUAL_KEY(0x13)
        };
        let mut flags = if scancode == 0x45 {
            KEYEVENTF_EXTENDEDKEY
        } else {
            KEYBD_EVENT_FLAGS(0)
        };
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        return INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: virtual_key,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
    }
    let mut flags = KEYEVENTF_SCANCODE;
    if scancode & 0xff00 == 0xe000 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
        Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scancode & 0xff,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE,
        Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn absolute_move(point: (i32, i32)) -> INPUT {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);
        let nx = ((i64::from(point.0) - i64::from(vx)) * 65535 / (i64::from(vw) - 1)) as i32;
        let ny = ((i64::from(point.1) - i64::from(vy)) * 65535 / (i64::from(vh) - 1)) as i32;
        mouse(
            nx,
            ny,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), SinkError> {
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err(SinkError::Backend(format!(
            "SendInput accepted {sent} of {} events",
            inputs.len()
        )));
    }
    Ok(())
}

fn stream_point(rect: ScreenRect, x: u16, y: u16) -> (i32, i32) {
    let width = i64::from(rect.right - rect.left);
    let height = i64::from(rect.bottom - rect.top);
    (
        rect.left + (i64::from(x) * width / 65536) as i32,
        rect.top + (i64::from(y) * height / 65536) as i32,
    )
}

fn mouse_index(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::X1 => 3,
        MouseButton::X2 => 4,
    }
}

fn mouse_button_flags(button: MouseButton, down: bool) -> (MOUSE_EVENT_FLAGS, i32) {
    match (button, down) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, 1),
        (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, 2),
        (MouseButton::X1, false) => (MOUSEEVENTF_XUP, 1),
        (MouseButton::X2, false) => (MOUSEEVENTF_XUP, 2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_motion_coalesces_to_the_newest_pointer_state() {
        let mut pending = PendingMotion::default();
        assert!(pending.push(&InputEvent::MouseRelative { dx: 5, dy: -3 }));
        assert!(pending.push(&InputEvent::MouseAbsolute { x: 100, y: 200 }));
        assert_eq!(pending.absolute, Some((100, 200)));
        assert_eq!(pending.relative, (0, 0));
        assert!(pending.push(&InputEvent::MouseRelative { dx: 2, dy: 4 }));
        assert!(pending.push(&InputEvent::MouseRelative { dx: -1, dy: 1 }));
        assert_eq!(pending.relative, (1, 5));
        let taken = pending.take();
        assert_eq!(taken.absolute, Some((100, 200)));
        assert_eq!(taken.relative, (1, 5));
        assert!(!pending.has_motion());
        assert!(!pending.push(&InputEvent::Key {
            scancode: 0x1e,
            down: true,
            repeat: false,
        }));
    }

    #[test]
    fn set_display_geometry_remaps_the_stream_rect() {
        let sink = WindowsSoftwareSink::new(RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        });
        sink.set_display_geometry(100, 50, 1280, 720);
        let rect = *sink.inner.rect.lock().unwrap();
        assert_eq!(
            rect,
            ScreenRect {
                left: 100,
                top: 50,
                right: 1380,
                bottom: 770,
            }
        );
        // Center of the new rect, not the old 1920x1080 one.
        assert_eq!(stream_point(rect, 0x8000, 0x4000), (740, 230));
    }

    #[test]
    fn normalized_stream_coordinates_map_inside_the_selected_display() {
        let rect = ScreenRect {
            left: -1920,
            top: 100,
            right: 0,
            bottom: 1180,
        };
        assert_eq!(stream_point(rect, 0, 0), (-1920, 100));
        assert_eq!(stream_point(rect, 0x8000, 0x4000), (-960, 370));
        assert_eq!(stream_point(rect, 65535, 65535), (-1, 1179));
    }

    #[test]
    fn full_hd_round_trip_stays_within_one_pixel() {
        let rect = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        for pixel in 0..1920 {
            let normalized = pixel * 65535 / 1919;
            let decoded = stream_point(rect, normalized as u16, 0).0;
            assert!((decoded - pixel).abs() <= 1, "x={pixel} decoded={decoded}");
        }
        for pixel in 0..1080 {
            let normalized = pixel * 65535 / 1079;
            let decoded = stream_point(rect, 0, normalized as u16).1;
            assert!((decoded - pixel).abs() <= 1, "y={pixel} decoded={decoded}");
        }
    }

    #[test]
    fn all_five_mouse_buttons_have_distinct_win32_down_and_up_flags() {
        assert_eq!(
            mouse_button_flags(MouseButton::Left, true),
            (MOUSEEVENTF_LEFTDOWN, 0)
        );
        assert_eq!(
            mouse_button_flags(MouseButton::Left, false),
            (MOUSEEVENTF_LEFTUP, 0)
        );
        assert_eq!(
            mouse_button_flags(MouseButton::Right, true),
            (MOUSEEVENTF_RIGHTDOWN, 0)
        );
        assert_eq!(
            mouse_button_flags(MouseButton::Right, false),
            (MOUSEEVENTF_RIGHTUP, 0)
        );
        assert_eq!(
            mouse_button_flags(MouseButton::Middle, true),
            (MOUSEEVENTF_MIDDLEDOWN, 0)
        );
        assert_eq!(
            mouse_button_flags(MouseButton::Middle, false),
            (MOUSEEVENTF_MIDDLEUP, 0)
        );
        assert_eq!(
            mouse_button_flags(MouseButton::X1, true),
            (MOUSEEVENTF_XDOWN, 1)
        );
        assert_eq!(
            mouse_button_flags(MouseButton::X1, false),
            (MOUSEEVENTF_XUP, 1)
        );
        assert_eq!(
            mouse_button_flags(MouseButton::X2, true),
            (MOUSEEVENTF_XDOWN, 2)
        );
        assert_eq!(
            mouse_button_flags(MouseButton::X2, false),
            (MOUSEEVENTF_XUP, 2)
        );
    }
}
