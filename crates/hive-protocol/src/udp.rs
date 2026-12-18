use crate::{ProtocolError, NO_UDP_MAGIC};
use std::time::{SystemTime, UNIX_EPOCH};

/// UTC wall-clock microseconds shared by capture and clock-sync timestamps.
pub fn wall_time_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        .min(u128::from(u64::MAX)) as u64
}

pub const U_VIDEO: u8 = 0x10;
pub const U_HELLO: u8 = 0x11;
pub const U_NACK: u8 = 0x13;
pub const U_HEARTBEAT: u8 = 0x16;
pub const U_SYNC: u8 = 0x1a;
pub const U_SYNC_ACK: u8 = 0x1b;
pub const U_CLOCK: u8 = 0x1c;
pub const U_CLOCK_ACK: u8 = 0x1d;
pub const UDP_HEADER_LEN: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Datagram {
    pub flags: u8,
    pub token: u32,
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn encode_datagram(datagram: &Datagram) -> Result<Vec<u8>, ProtocolError> {
    if datagram.token == 0 || datagram.kind == 0 {
        return Err(ProtocolError::InvalidFrame);
    }
    let mut encoded = Vec::with_capacity(UDP_HEADER_LEN + datagram.payload.len());
    encoded.extend_from_slice(&NO_UDP_MAGIC.to_le_bytes());
    encoded.push(datagram.kind);
    encoded.push(datagram.flags);
    encoded.extend_from_slice(&datagram.token.to_le_bytes());
    encoded.extend_from_slice(&datagram.payload);
    Ok(encoded)
}

pub fn decode_datagram(bytes: &[u8]) -> Result<Datagram, ProtocolError> {
    if bytes.len() < UDP_HEADER_LEN {
        return Err(ProtocolError::InvalidPayload("UDP datagram is truncated"));
    }
    let magic = u16::from_le_bytes([bytes[0], bytes[1]]);
    if magic != NO_UDP_MAGIC {
        return Err(ProtocolError::InvalidPayload("invalid UDP magic"));
    }
    let kind = bytes[2];
    let flags = bytes[3];
    let token = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if token == 0 || kind == 0 {
        return Err(ProtocolError::InvalidPayload("invalid UDP header"));
    }
    Ok(Datagram {
        flags,
        token,
        kind,
        payload: bytes[8..].to_vec(),
    })
}
