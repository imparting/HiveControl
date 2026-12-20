use std::collections::VecDeque;

use hive_protocol::udp::{Datagram, U_HEARTBEAT, U_VIDEO};

use crate::packet::{decode_video_datagram, fragment_frame, Nack, VideoPacket};
use crate::{Reassembler, ReassemblyEvent, VideoError};

const HISTORY_FRAMES: usize = 32;
/// Byte ceiling for the retransmission history (Agent side). Counting
/// only frames let large keyframes accumulate without bound.
const HISTORY_MAX_BYTES: usize = 256 * 1024 * 1024;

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
    history_bytes: usize,
}

impl VideoSender {
    pub fn new(token: u32) -> Self {
        Self {
            token,
            next_frame_id: 0,
            history: VecDeque::with_capacity(HISTORY_FRAMES),
            history_bytes: 0,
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
        self.history_bytes += packets.iter().map(|p| p.len()).sum::<usize>();
        self.history.push_back((frame_id, packets.clone()));
        self.trim_history();
        Ok(packets)
    }

    fn trim_history(&mut self) {
        while self.history.len() > HISTORY_FRAMES || self.history_bytes > HISTORY_MAX_BYTES {
            let Some((_, evicted)) = self.history.pop_front() else {
                break;
            };
            self.history_bytes -= evicted.iter().map(|p| p.len()).sum::<usize>();
        }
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
        // Deduplicate before retransmitting: a NACK repeating one index
        // must not multiply bandwidth and allocation by its repetition
        // count.
        let indices: std::collections::BTreeSet<u16> = nack.indices.iter().copied().collect();
        let mut repairs = Vec::with_capacity(indices.len());
        for index in indices {
            let Some(packet) = packets.get(usize::from(index)) else {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retransmit_deduplicates_repeated_nack_indices() {
        let mut sender = VideoSender::new(7);
        sender.send_frame(true, false, 0, &vec![9u8; 3000]).unwrap();
        let repairs = sender
            .retransmit(&Nack {
                frame_id: 0,
                indices: vec![1, 1, 1, 0, 0, 2, 2],
            })
            .unwrap();
        assert_eq!(repairs.len(), 3, "each fragment retransmitted exactly once");
    }

    #[test]
    fn history_trimming_enforces_the_byte_budget() {
        let mut sender = VideoSender::new(7);
        // 4 frames of ~100 MiB of (fake) packets each crosses the byte cap
        // long before the 32-frame cap matters.
        for id in 0..4u32 {
            let packets = vec![vec![0u8; 1024 * 1024]; 100];
            sender.history_bytes += packets.iter().map(|p| p.len()).sum::<usize>();
            sender.history.push_back((id, packets));
        }
        sender.trim_history();
        assert!(
            sender.history_bytes <= HISTORY_MAX_BYTES,
            "history must stay within the byte budget, got {}",
            sender.history_bytes
        );
        assert_eq!(sender.history.len(), 2);
        assert_eq!(sender.history.front().unwrap().0, 2, "oldest evicted first");
    }
}
