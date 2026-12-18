use std::collections::VecDeque;

use hive_protocol::udp::{Datagram, U_HEARTBEAT, U_VIDEO};

use crate::packet::{decode_video_datagram, fragment_frame, Nack, VideoPacket};
use crate::{Reassembler, ReassemblyEvent, VideoError};

const HISTORY_FRAMES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoFrame {
    pub id: u32,
    pub key: bool,
    pub capture_us: u64,
    pub data: Vec<u8>,
}

pub struct VideoSender {
    token: u32,
    next_frame_id: u32,
    history: VecDeque<(u32, Vec<Vec<u8>>)>,
}

impl VideoSender {
    pub fn new(token: u32) -> Self {
        Self {
            token,
            next_frame_id: 0,
            history: VecDeque::with_capacity(HISTORY_FRAMES),
        }
    }

    pub fn send_frame(
        &mut self,
        key: bool,
        small: bool,
        capture_us: u64,
        data: &[u8],
    ) -> Result<Vec<Vec<u8>>, VideoError> {
        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        self.push_frame(frame_id, key, small, capture_us, data)
    }

    /// Sends a frame using the encoder's own monotonically increasing id. The
    /// id is shared across quality/profile switches so the viewer can map a
    /// stream descriptor to the exact first frame of the replacement encoder.
    pub fn send_frame_at(
        &mut self,
        frame_id: u32,
        key: bool,
        small: bool,
        capture_us: u64,
        data: &[u8],
    ) -> Result<Vec<Vec<u8>>, VideoError> {
        self.next_frame_id = frame_id.wrapping_add(1);
        self.push_frame(frame_id, key, small, capture_us, data)
    }

    fn push_frame(
        &mut self,
        frame_id: u32,
        key: bool,
        small: bool,
        capture_us: u64,
        data: &[u8],
    ) -> Result<Vec<Vec<u8>>, VideoError> {
        let packets = fragment_frame(self.token, frame_id, key, small, capture_us, data)?;
        self.history.push_back((frame_id, packets.clone()));
        while self.history.len() > HISTORY_FRAMES {
            self.history.pop_front();
        }
        Ok(packets)
    }

    pub fn last_frame_id(&self) -> Option<u32> {
        self.history.back().map(|(frame_id, _)| *frame_id)
    }

    pub fn retransmit(&self, nack: &Nack) -> Result<Vec<Vec<u8>>, VideoError> {
        let Some((_, packets)) = self
            .history
            .iter()
            .find(|(frame_id, _)| *frame_id == nack.frame_id)
        else {
            return Ok(Vec::new());
        };
        if nack.indices.is_empty() {
            return Ok(packets.clone());
        }
        let mut repairs = Vec::with_capacity(nack.indices.len());
        for index in &nack.indices {
            let Some(packet) = packets.get(usize::from(*index)) else {
                return Err(VideoError::InvalidPayload("NACK fragment is out of range"));
            };
            repairs.push(packet.clone());
        }
        Ok(repairs)
    }
}

pub struct VideoReceiver {
    token: u32,
    reassembler: Reassembler,
}

impl VideoReceiver {
    pub fn new(token: u32) -> Self {
        Self {
            token,
            reassembler: Reassembler::new(),
        }
    }

    pub fn receive(
        &mut self,
        datagram: &Datagram,
        now_ms: u64,
    ) -> Result<Vec<ReassemblyEvent>, VideoError> {
        if datagram.token != self.token {
            return Ok(Vec::new());
        }
        if datagram.kind == U_HEARTBEAT {
            let bytes: [u8; 4] =
                datagram.payload.as_slice().try_into().map_err(|_| {
                    VideoError::InvalidPayload("video heartbeat must carry a frame id")
                })?;
            return self
                .reassembler
                .note_heartbeat(u32::from_le_bytes(bytes), now_ms);
        }
        if datagram.kind != U_VIDEO {
            return Err(VideoError::WrongPacketType);
        }
        let packet: VideoPacket = decode_video_datagram(datagram)?;
        self.reassembler.ingest(packet, now_ms)
    }

    pub fn poll(&mut self, now_ms: u64) -> Result<Vec<ReassemblyEvent>, VideoError> {
        self.reassembler.poll(now_ms)
    }
}
