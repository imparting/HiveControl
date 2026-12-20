use hive_protocol::udp::{encode_datagram, Datagram, U_HEARTBEAT, U_NACK, U_VIDEO};

use crate::VideoError;

pub const MAX_VIDEO_PAYLOAD: usize = 1376;
pub const SMALL_VIDEO_PAYLOAD: usize = 1176;
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
pub const VIDEO_FLAG_KEY: u8 = 1;
pub const VIDEO_FLAG_SMALL: u8 = 2;
const VIDEO_HEADER: usize = 16;
const VIDEO_FLAGS: u8 = VIDEO_FLAG_KEY | VIDEO_FLAG_SMALL;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPacket {
    pub frame_id: u32,
    pub index: u16,
    pub count: u16,
    pub capture_us: u64,
    pub key: bool,
    pub small: bool,
    pub payload: Vec<u8>,
}

impl VideoPacket {
    fn unit(&self) -> usize {
        if self.small {
            SMALL_VIDEO_PAYLOAD
        } else {
            MAX_VIDEO_PAYLOAD
        }
    }

    pub fn validate(&self) -> Result<(), VideoError> {
        if self.count == 0 || self.index >= self.count {
            return Err(VideoError::InvalidPayload("fragment index is out of range"));
        }
        let unit = self.unit();
        if self.payload.is_empty() || self.payload.len() > unit {
            return Err(VideoError::InvalidPayload(
                "fragment payload length is invalid",
            ));
        }
        if self.index + 1 < self.count && self.payload.len() != unit {
            return Err(VideoError::InvalidPayload(
                "non-final fragment must be full sized",
            ));
        }
        let total = usize::from(self.count) * unit;
        if total > MAX_FRAME_BYTES {
            return Err(VideoError::FrameTooLarge);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nack {
    pub frame_id: u32,
    pub indices: Vec<u16>,
}

pub fn fragment_frame(
    token: u32,
    frame_id: u32,
    key: bool,
    small: bool,
    capture_us: u64,
    data: &[u8],
) -> Result<Vec<Vec<u8>>, VideoError> {
    if token == 0 {
        return Err(VideoError::InvalidToken);
    }
    if data.is_empty() {
        return Err(VideoError::EmptyFrame);
    }
    if data.len() > MAX_FRAME_BYTES {
        return Err(VideoError::FrameTooLarge);
    }
    let unit = if small {
        SMALL_VIDEO_PAYLOAD
    } else {
        MAX_VIDEO_PAYLOAD
    };
    let count = data.len().div_ceil(unit);
    let count_u16 = u16::try_from(count).map_err(|_| VideoError::TooManyFragments)?;
    let mut datagrams = Vec::with_capacity(count);
    for index in 0..count {
        let start = index * unit;
        let end = (start + unit).min(data.len());
        let packet = VideoPacket {
            frame_id,
            index: index as u16,
            count: count_u16,
            capture_us,
            key,
            small,
            payload: data[start..end].to_vec(),
        };
        datagrams.push(encode_video_packet(token, &packet)?);
    }
    Ok(datagrams)
}

pub fn encode_video_packet(token: u32, packet: &VideoPacket) -> Result<Vec<u8>, VideoError> {
    if token == 0 {
        return Err(VideoError::InvalidToken);
    }
    packet.validate()?;
    let mut payload = Vec::with_capacity(VIDEO_HEADER + packet.payload.len());
    payload.extend_from_slice(&packet.frame_id.to_le_bytes());
    payload.extend_from_slice(&packet.index.to_le_bytes());
    payload.extend_from_slice(&packet.count.to_le_bytes());
    payload.extend_from_slice(&packet.capture_us.to_le_bytes());
    payload.extend_from_slice(&packet.payload);
    let mut flags = 0;
    if packet.key {
        flags |= VIDEO_FLAG_KEY;
    }
    if packet.small {
        flags |= VIDEO_FLAG_SMALL;
    }
    encode_datagram(&Datagram {
        flags,
        token,
        kind: U_VIDEO,
        payload,
    })
    .map_err(|_| VideoError::InvalidPayload("could not encode UDP video packet"))
}

pub fn decode_video_datagram(datagram: &Datagram) -> Result<VideoPacket, VideoError> {
    if datagram.kind != U_VIDEO {
        return Err(VideoError::WrongPacketType);
    }
    if datagram.flags & !VIDEO_FLAGS != 0 {
        return Err(VideoError::InvalidPayload("unknown video flags"));
    }
    if datagram.payload.len() <= VIDEO_HEADER {
        return Err(VideoError::InvalidPayload("video payload is truncated"));
    }
    let p = &datagram.payload;
    let packet = VideoPacket {
        frame_id: u32::from_le_bytes([p[0], p[1], p[2], p[3]]),
        index: u16::from_le_bytes([p[4], p[5]]),
        count: u16::from_le_bytes([p[6], p[7]]),
        capture_us: u64::from_le_bytes([p[8], p[9], p[10], p[11], p[12], p[13], p[14], p[15]]),
        key: datagram.flags & VIDEO_FLAG_KEY != 0,
        small: datagram.flags & VIDEO_FLAG_SMALL != 0,
        payload: p[VIDEO_HEADER..].to_vec(),
    };
    packet.validate()?;
    Ok(packet)
}

/// Maximum NACK indices per datagram. Each index is two bytes, so this
/// keeps every NACK datagram near 520 bytes on the wire: a heavily lost
/// keyframe can need tens of thousands of indices, which must be split
/// across datagrams instead of exceeding the receiver's buffer.
pub const MAX_NACK_INDICES_PER_DATAGRAM: usize = 256;

pub fn encode_nack_datagrams(token: u32, nack: &Nack) -> Result<Vec<Vec<u8>>, VideoError> {
    if nack.indices.is_empty() {
        return Ok(vec![encode_nack_datagram(token, nack)?]);
    }
    let mut datagrams = Vec::new();
    for chunk in nack.indices.chunks(MAX_NACK_INDICES_PER_DATAGRAM) {
        datagrams.push(encode_nack_datagram(
            token,
            &Nack {
                frame_id: nack.frame_id,
                indices: chunk.to_vec(),
            },
        )?);
    }
    Ok(datagrams)
}

pub fn encode_nack_datagram(token: u32, nack: &Nack) -> Result<Vec<u8>, VideoError> {
    if token == 0 {
        return Err(VideoError::InvalidToken);
    }
    let count = u16::try_from(nack.indices.len())
        .map_err(|_| VideoError::InvalidPayload("too many NACK indices"))?;
    let mut payload = Vec::with_capacity(6 + nack.indices.len() * 2);
    payload.extend_from_slice(&nack.frame_id.to_le_bytes());
    payload.extend_from_slice(&count.to_le_bytes());
    for index in &nack.indices {
        payload.extend_from_slice(&index.to_le_bytes());
    }
    encode_datagram(&Datagram {
        flags: 0,
        token,
        kind: U_NACK,
        payload,
    })
    .map_err(|_| VideoError::InvalidPayload("could not encode NACK packet"))
}

pub fn decode_nack_datagram(datagram: &Datagram) -> Result<Nack, VideoError> {
    if datagram.kind != U_NACK {
        return Err(VideoError::WrongNackType);
    }
    if datagram.payload.len() < 6 {
        return Err(VideoError::InvalidPayload("NACK payload is truncated"));
    }
    let p = &datagram.payload;
    let frame_id = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
    let count = usize::from(u16::from_le_bytes([p[4], p[5]]));
    if p.len() != 6 + count * 2 {
        return Err(VideoError::InvalidPayload(
            "NACK index count does not match payload",
        ));
    }
    let indices = (0..count)
        .map(|position| {
            let offset = 6 + position * 2;
            u16::from_le_bytes([p[offset], p[offset + 1]])
        })
        .collect();
    Ok(Nack { frame_id, indices })
}

pub fn encode_heartbeat_datagram(token: u32, last_frame_id: u32) -> Result<Vec<u8>, VideoError> {
    if token == 0 {
        return Err(VideoError::InvalidToken);
    }
    encode_datagram(&Datagram {
        flags: 0,
        token,
        kind: U_HEARTBEAT,
        payload: last_frame_id.to_le_bytes().to_vec(),
    })
    .map_err(|_| VideoError::InvalidPayload("could not encode UDP video heartbeat"))
}
