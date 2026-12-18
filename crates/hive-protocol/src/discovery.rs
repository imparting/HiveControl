use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::sink::{SinkKind, SinkSelection, SinkStatus};
use crate::NO_UDP_MAGIC;

pub const D_REQUEST: u8 = 0x30;
pub const D_REPLY: u8 = 0x31;
pub const DISCOVERY_VERSION: u16 = 3;
pub const DEFAULT_DISCOVERY_PORT: u16 = 47812;
const HEADER_LEN: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvertisedDisplay {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
    pub primary: bool,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryReply {
    pub version: u16,
    /// Stable machine-derived Agent id. Hosts use this to keep workbench slots
    /// attached when the controlled machine is renamed or changes IP.
    pub agent_id: Uuid,
    pub tcp_port: u16,
    pub media_port: u16,
    pub name: String,
    pub displays: Vec<AdvertisedDisplay>,
    pub agent_enabled: bool,
    pub sink_status: Option<SinkStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DiscoveryError {
    #[error("discovery packet is truncated")]
    Truncated,
    #[error("discovery packet has the wrong magic or type")]
    InvalidHeader,
    #[error("unsupported discovery protocol version")]
    UnsupportedVersion,
    #[error("discovery string exceeds 255 bytes")]
    StringTooLong,
    #[error("discovery packet has invalid data: {0}")]
    InvalidData(&'static str),
    #[error("discovery packet has trailing bytes")]
    TrailingBytes,
}

pub fn encode_request() -> Vec<u8> {
    let mut bytes = header(D_REQUEST);
    bytes.extend_from_slice(&DISCOVERY_VERSION.to_le_bytes());
    bytes
}

pub fn decode_request(bytes: &[u8]) -> Result<u16, DiscoveryError> {
    if bytes.len() < HEADER_LEN + 2 {
        return Err(DiscoveryError::Truncated);
    }
    check_header(bytes, D_REQUEST)?;
    if bytes.len() > HEADER_LEN + 2 {
        return Err(DiscoveryError::TrailingBytes);
    }
    let version = u16::from_le_bytes([bytes[8], bytes[9]]);
    if version != DISCOVERY_VERSION {
        return Err(DiscoveryError::UnsupportedVersion);
    }
    Ok(version)
}

pub fn encode_reply(reply: &DiscoveryReply) -> Result<Vec<u8>, DiscoveryError> {
    if reply.version != DISCOVERY_VERSION {
        return Err(DiscoveryError::UnsupportedVersion);
    }
    if reply.displays.len() > 255 {
        return Err(DiscoveryError::InvalidData("too many displays"));
    }
    let mut bytes = header(D_REPLY);
    bytes.extend_from_slice(&reply.version.to_le_bytes());
    bytes.extend_from_slice(&reply.tcp_port.to_le_bytes());
    bytes.extend_from_slice(&reply.media_port.to_le_bytes());
    push_str8(&mut bytes, &reply.name)?;
    bytes.extend_from_slice(reply.agent_id.as_bytes());
    bytes.push(reply.displays.len() as u8);
    for display in &reply.displays {
        bytes.extend_from_slice(&display.id.to_le_bytes());
        bytes.extend_from_slice(&display.width.to_le_bytes());
        bytes.extend_from_slice(&display.height.to_le_bytes());
        bytes.extend_from_slice(&display.refresh_hz.to_le_bytes());
        bytes.push(u8::from(display.primary));
        push_str8(&mut bytes, &display.name)?;
    }
    bytes.push(u8::from(reply.agent_enabled));
    match &reply.sink_status {
        Some(status) => {
            bytes.push(1);
            encode_sink_status(&mut bytes, status)?;
        }
        None => bytes.push(0),
    }
    Ok(bytes)
}

fn encode_sink_status(bytes: &mut Vec<u8>, status: &SinkStatus) -> Result<(), DiscoveryError> {
    bytes.push(match status.desired {
        SinkSelection::Software => 0,
        SinkSelection::Km04 => 1,
        SinkSelection::Km04WithSoftwareFallback => 2,
    });
    bytes.push(match status.active {
        Some(SinkKind::Software) => 0,
        Some(SinkKind::Km04) => 1,
        None => 255,
    });
    let mut flags = 0u8;
    if status.hardware_present {
        flags |= 1;
    }
    if status.fallback_active {
        flags |= 2;
    }
    if status.faulted {
        flags |= 4;
    }
    bytes.push(flags);
    bytes.extend_from_slice(&status.error_count.to_le_bytes());
    Ok(())
}

fn decode_sink_status(cursor: &mut Cursor<'_>) -> Result<SinkStatus, DiscoveryError> {
    let desired = match cursor.u8()? {
        0 => SinkSelection::Software,
        1 => SinkSelection::Km04,
        2 => SinkSelection::Km04WithSoftwareFallback,
        _ => return Err(DiscoveryError::InvalidData("unknown sink selection")),
    };
    let active = match cursor.u8()? {
        0 => Some(SinkKind::Software),
        1 => Some(SinkKind::Km04),
        255 => None,
        _ => return Err(DiscoveryError::InvalidData("unknown active sink")),
    };
    let flags = cursor.u8()?;
    if flags & !7 != 0 {
        return Err(DiscoveryError::InvalidData("unknown sink status flags"));
    }
    let error_count = cursor.u64()?;
    Ok(SinkStatus {
        desired,
        active,
        hardware_present: flags & 1 != 0,
        fallback_active: flags & 2 != 0,
        faulted: flags & 4 != 0,
        error_count,
    })
}

pub fn decode_reply(bytes: &[u8]) -> Result<DiscoveryReply, DiscoveryError> {
    if bytes.len() < HEADER_LEN + 6 {
        return Err(DiscoveryError::Truncated);
    }
    check_header(bytes, D_REPLY)?;
    let mut cursor = Cursor::new(bytes, HEADER_LEN);
    let version = cursor.u16()?;
    if version != DISCOVERY_VERSION {
        return Err(DiscoveryError::UnsupportedVersion);
    }
    let tcp_port = cursor.u16()?;
    let media_port = cursor.u16()?;
    let name = cursor.str8()?;
    let agent_id = Uuid::from_slice(cursor.take(16)?)
        .map_err(|_| DiscoveryError::InvalidData("invalid agent id"))?;
    let count = cursor.u8()?;
    let mut displays = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        displays.push(AdvertisedDisplay {
            id: cursor.u32()?,
            width: cursor.u16()?,
            height: cursor.u16()?,
            refresh_hz: cursor.u16()?,
            primary: cursor.u8()? != 0,
            name: cursor.str8()?,
        });
    }
    let agent_enabled = cursor.u8()? != 0;
    let sink_status = match cursor.u8()? {
        0 => None,
        1 => Some(decode_sink_status(&mut cursor)?),
        _ => {
            return Err(DiscoveryError::InvalidData(
                "invalid sink status presence flag",
            ))
        }
    };
    if cursor.remaining() != 0 {
        return Err(DiscoveryError::TrailingBytes);
    }
    Ok(DiscoveryReply {
        version,
        agent_id,
        tcp_port,
        media_port,
        name,
        displays,
        agent_enabled,
        sink_status,
    })
}

fn header(kind: u8) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(&NO_UDP_MAGIC.to_le_bytes());
    bytes.push(kind);
    bytes.push(0);
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes
}

fn check_header(bytes: &[u8], expected: u8) -> Result<(), DiscoveryError> {
    if bytes.len() < HEADER_LEN {
        return Err(DiscoveryError::Truncated);
    }
    if u16::from_le_bytes([bytes[0], bytes[1]]) != NO_UDP_MAGIC
        || bytes[2] != expected
        || u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) != 0
    {
        return Err(DiscoveryError::InvalidHeader);
    }
    Ok(())
}

fn push_str8(bytes: &mut Vec<u8>, value: &str) -> Result<(), DiscoveryError> {
    let encoded = value.as_bytes();
    let length = u8::try_from(encoded.len()).map_err(|_| DiscoveryError::StringTooLong)?;
    bytes.push(length);
    bytes.extend_from_slice(encoded);
    Ok(())
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8], offset: usize) -> Self {
        Self { bytes, offset }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], DiscoveryError> {
        if self.remaining() < count {
            return Err(DiscoveryError::Truncated);
        }
        let start = self.offset;
        self.offset += count;
        Ok(&self.bytes[start..self.offset])
    }

    fn u8(&mut self) -> Result<u8, DiscoveryError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, DiscoveryError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, DiscoveryError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, DiscoveryError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn str8(&mut self) -> Result<String, DiscoveryError> {
        let length = usize::from(self.u8()?);
        let bytes = self.take(length)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| DiscoveryError::InvalidData("string is not UTF-8"))
    }
}
