use crate::{frame::Frame, ProtocolError};

pub const T_KEY: u8 = 0x03;
pub const T_MOUSE_BUTTON: u8 = 0x04;
pub const T_SCROLL: u8 = 0x05;
pub const T_RELEASE_ALL: u8 = 0x09;
pub const U_MOUSE_MOVE: u8 = 0x12;
pub const U_MOUSE_RELATIVE: u8 = 0x17;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl MouseButton {
    fn to_wire(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Right => 1,
            Self::Middle => 2,
            Self::X1 => 3,
            Self::X2 => 4,
        }
    }

    fn from_wire(value: u8) -> Result<Self, ProtocolError> {
        match value {
            0 => Ok(Self::Left),
            1 => Ok(Self::Right),
            2 => Ok(Self::Middle),
            3 => Ok(Self::X1),
            4 => Ok(Self::X2),
            _ => Err(ProtocolError::InvalidPayload("unknown mouse button")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Key {
        scancode: u16,
        down: bool,
        repeat: bool,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
        at_current: bool,
        x: u16,
        y: u16,
    },
    Scroll {
        dx: i16,
        dy: i16,
    },
    ReleaseAll,
    MouseAbsolute {
        x: u16,
        y: u16,
    },
    MouseRelative {
        dx: i16,
        dy: i16,
    },
}

pub fn encode_tcp_event(event: &InputEvent) -> Result<Frame, ProtocolError> {
    match event {
        InputEvent::Key {
            scancode,
            down,
            repeat,
        } => {
            let mut payload = Vec::with_capacity(3);
            payload.extend_from_slice(&scancode.to_le_bytes());
            payload.push((*down as u8) | ((*repeat as u8) << 1));
            Ok(Frame {
                kind: T_KEY,
                payload,
            })
        }
        InputEvent::MouseButton {
            button,
            down,
            at_current,
            x,
            y,
        } => Ok(Frame {
            kind: T_MOUSE_BUTTON,
            payload: vec![
                button.to_wire(),
                (*down as u8) | ((*at_current as u8) << 1),
                x.to_le_bytes()[0],
                x.to_le_bytes()[1],
                y.to_le_bytes()[0],
                y.to_le_bytes()[1],
            ],
        }),
        InputEvent::Scroll { dx, dy } => {
            let mut payload = Vec::with_capacity(4);
            payload.extend_from_slice(&dx.to_le_bytes());
            payload.extend_from_slice(&dy.to_le_bytes());
            Ok(Frame {
                kind: T_SCROLL,
                payload,
            })
        }
        InputEvent::ReleaseAll => Ok(Frame {
            kind: T_RELEASE_ALL,
            payload: Vec::new(),
        }),
        InputEvent::MouseAbsolute { .. } | InputEvent::MouseRelative { .. } => {
            Err(ProtocolError::UnsupportedInput)
        }
    }
}

pub fn decode_tcp_event(frame: &Frame) -> Result<InputEvent, ProtocolError> {
    match frame.kind {
        T_KEY => {
            if frame.payload.len() != 3 {
                return Err(ProtocolError::InvalidPayload("key payload must be 3 bytes"));
            }
            let scancode = u16::from_le_bytes([frame.payload[0], frame.payload[1]]);
            let flags = frame.payload[2];
            if flags & !0b11 != 0 {
                return Err(ProtocolError::InvalidPayload("unknown key flags"));
            }
            Ok(InputEvent::Key {
                scancode,
                down: flags & 1 != 0,
                repeat: flags & 2 != 0,
            })
        }
        T_MOUSE_BUTTON => {
            if frame.payload.len() != 6 {
                return Err(ProtocolError::InvalidPayload(
                    "mouse button payload must be 6 bytes",
                ));
            }
            let button = MouseButton::from_wire(frame.payload[0])?;
            let flags = frame.payload[1];
            if flags & !0b11 != 0 {
                return Err(ProtocolError::InvalidPayload("unknown mouse button flags"));
            }
            Ok(InputEvent::MouseButton {
                button,
                down: flags & 1 != 0,
                at_current: flags & 2 != 0,
                x: u16::from_le_bytes([frame.payload[2], frame.payload[3]]),
                y: u16::from_le_bytes([frame.payload[4], frame.payload[5]]),
            })
        }
        T_SCROLL => {
            if frame.payload.len() != 4 {
                return Err(ProtocolError::InvalidPayload(
                    "scroll payload must be 4 bytes",
                ));
            }
            Ok(InputEvent::Scroll {
                dx: i16::from_le_bytes([frame.payload[0], frame.payload[1]]),
                dy: i16::from_le_bytes([frame.payload[2], frame.payload[3]]),
            })
        }
        T_RELEASE_ALL if frame.payload.is_empty() => Ok(InputEvent::ReleaseAll),
        T_RELEASE_ALL => Err(ProtocolError::InvalidPayload(
            "release-all payload must be empty",
        )),
        _ => Err(ProtocolError::InvalidPayload("not a TCP input frame")),
    }
}

pub fn encode_udp_event(event: &InputEvent, seq: u32) -> Result<(u8, Vec<u8>), ProtocolError> {
    match event {
        InputEvent::MouseAbsolute { x, y } => {
            let mut payload = Vec::with_capacity(8);
            payload.extend_from_slice(&seq.to_le_bytes());
            payload.extend_from_slice(&x.to_le_bytes());
            payload.extend_from_slice(&y.to_le_bytes());
            Ok((U_MOUSE_MOVE, payload))
        }
        InputEvent::MouseRelative { dx, dy } => {
            let mut payload = Vec::with_capacity(8);
            payload.extend_from_slice(&seq.to_le_bytes());
            payload.extend_from_slice(&dx.to_le_bytes());
            payload.extend_from_slice(&dy.to_le_bytes());
            Ok((U_MOUSE_RELATIVE, payload))
        }
        _ => Err(ProtocolError::UnsupportedInput),
    }
}

pub fn decode_udp_event(kind: u8, payload: &[u8]) -> Result<(u32, InputEvent), ProtocolError> {
    if payload.len() != 8 {
        return Err(ProtocolError::InvalidPayload(
            "mouse movement payload must be 8 bytes",
        ));
    }
    let seq = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let event = match kind {
        U_MOUSE_MOVE => InputEvent::MouseAbsolute {
            x: u16::from_le_bytes([payload[4], payload[5]]),
            y: u16::from_le_bytes([payload[6], payload[7]]),
        },
        U_MOUSE_RELATIVE => InputEvent::MouseRelative {
            dx: i16::from_le_bytes([payload[4], payload[5]]),
            dy: i16::from_le_bytes([payload[6], payload[7]]),
        },
        _ => return Err(ProtocolError::InvalidPayload("not a UDP input packet")),
    };
    Ok((seq, event))
}
