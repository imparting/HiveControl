use crate::{ProtocolError, MAX_FRAME_PAYLOAD};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, ProtocolError> {
    if frame.kind == 0 {
        return Err(ProtocolError::InvalidFrame);
    }
    if frame.payload.len() > MAX_FRAME_PAYLOAD {
        return Err(ProtocolError::FrameTooLarge);
    }
    let len = u32::try_from(frame.payload.len() + 1).map_err(|_| ProtocolError::FrameTooLarge)?;
    let mut encoded = Vec::with_capacity(4 + len as usize);
    encoded.extend_from_slice(&len.to_le_bytes());
    encoded.push(frame.kind);
    encoded.extend_from_slice(&frame.payload);
    Ok(encoded)
}

pub fn decode_frame(bytes: &[u8]) -> Result<Frame, ProtocolError> {
    if bytes.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if len == 0 {
        return Err(ProtocolError::InvalidFrame);
    }
    if len > MAX_FRAME_PAYLOAD + 1 {
        return Err(ProtocolError::FrameTooLarge);
    }
    let expected = 4 + len;
    if bytes.len() < expected {
        return Err(ProtocolError::Truncated);
    }
    if bytes.len() > expected {
        return Err(ProtocolError::TrailingBytes);
    }
    let kind = bytes[4];
    if kind == 0 {
        return Err(ProtocolError::InvalidFrame);
    }
    Ok(Frame {
        kind,
        payload: bytes[5..].to_vec(),
    })
}
