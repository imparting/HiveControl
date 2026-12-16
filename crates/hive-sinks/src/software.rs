use std::collections::HashSet;
use std::mem::size_of;
use std::sync::Mutex;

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

pub struct WindowsSoftwareSink {
    rect: Mutex<ScreenRect>,
    state: Mutex<State>,
}

impl WindowsSoftwareSink {
    pub fn new(rect: RECT) -> Self {
        Self {
            rect: Mutex::new(ScreenRect::from_rect(rect)),
            state: Mutex::new(State::default()),
        }
    }

    pub fn set_rect(&self, rect: RECT) {
        *self.rect.lock().unwrap() = ScreenRect::from_rect(rect);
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
        let mut inputs = Vec::new();
        for scancode in state.keys.drain() {
            inputs.push(key_input(scancode, false));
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
        state.buttons = 0;
        if !inputs.is_empty() {
            send_inputs(&inputs)?;
        }
        Ok(())
    }
}

impl InputSink for WindowsSoftwareSink {
    fn kind(&self) -> SinkKind {
        SinkKind::Software
    }

    fn apply(&self, event: &InputEvent) -> Result<ApplyOutcome, SinkError> {
        if matches!(event, InputEvent::ReleaseAll) {
            self.release_all()?;
            return Ok(ApplyOutcome::Delivered);
        }
        let result = {
            let mut state = self.state.lock().unwrap();
            self.apply_locked(&mut state, event)
        };
        if result.is_err() {
            let _ = self.release_all();
        }
        result.map(|()| ApplyOutcome::Delivered)
    }

    fn release_all(&self) -> Result<(), SinkError> {
        let mut state = self.state.lock().unwrap();
        self.release_locked(&mut state)
    }
}

impl Drop for WindowsSoftwareSink {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            let _ = self.release_locked(&mut state);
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
}
