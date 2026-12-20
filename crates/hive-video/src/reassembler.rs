use std::collections::BTreeMap;
use std::sync::Arc;

use crate::packet::{Nack, VideoPacket, MAX_FRAME_BYTES};
use crate::{VideoError, MAX_VIDEO_PAYLOAD, SMALL_VIDEO_PAYLOAD};

const FIRST_NACK_MS: u64 = 4;
const NACK_RETRY_MS: u64 = 20;
const HEARTBEAT_NACK_DEDUPE_MS: u64 = 4;
const PREDICTION_STALL_MS: u64 = 120;
const KEYFRAME_STALL_MS: u64 = 150;
const MAX_FRAME_AGE_MS: u64 = 400;
/// Resource ceilings for buffered (incomplete or undelivered) frames. A
/// sender that claims many distinct frame ids could otherwise force a
/// `count * unit` allocation per id until the stall logic reaps the head
/// frame: a handful of tiny packets could pin gigabytes. Legitimate
/// streams hold only a few incomplete frames at 60 fps.
const MAX_BUFFERED_FRAMES: usize = 32;
const MAX_BUFFERED_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledFrame {
    pub id: u32,
    pub key: bool,
    pub capture_us: u64,
    /// Shared ownership: the console fan-out clones frames into every
    /// mirror slot, and with `Arc` those clones are reference bumps
    /// instead of full-frame copies.
    pub data: Arc<[u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReassemblyEvent {
    Frame(AssembledFrame),
    Nack(Nack),
    NeedKeyframe,
}

struct Assembly {
    count: u16,
    unit: usize,
    data: Vec<u8>,
    have: Vec<bool>,
    got: usize,
    highest: Option<u16>,
    last_len: usize,
    key: bool,
    capture_us: u64,
    first_seen_ms: u64,
    last_progress_ms: u64,
    last_nack_ms: Option<u64>,
}

impl Assembly {
    fn complete(&self) -> bool {
        self.got == usize::from(self.count)
    }

    fn missing(&self) -> Vec<u16> {
        self.have
            .iter()
            .enumerate()
            .filter_map(|(index, have)| (!have).then_some(index as u16))
            .collect()
    }

    fn finish(mut self) -> AssembledFrame {
        let length = (usize::from(self.count) - 1) * self.unit + self.last_len;
        self.data.truncate(length);
        AssembledFrame {
            id: 0,
            key: self.key,
            capture_us: self.capture_us,
            data: self.data.into(),
        }
    }
}

pub struct Reassembler {
    next: Option<u32>,
    frames: BTreeMap<u32, Assembly>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self {
            next: None,
            frames: BTreeMap::new(),
        }
    }

    pub fn ingest(
        &mut self,
        packet: VideoPacket,
        now_ms: u64,
    ) -> Result<Vec<ReassemblyEvent>, VideoError> {
        packet.validate()?;
        if self.next.is_some_and(|next| packet.frame_id < next) {
            return Ok(Vec::new());
        }

        let unit = if packet.small {
            SMALL_VIDEO_PAYLOAD
        } else {
            MAX_VIDEO_PAYLOAD
        };
        let id = packet.frame_id;
        if !self.frames.contains_key(&id) {
            let total = usize::from(packet.count) * unit;
            if total > MAX_FRAME_BYTES {
                return Err(VideoError::FrameTooLarge);
            }
            let buffered_bytes: usize = self.frames.values().map(|a| a.data.len()).sum();
            if self.frames.len() >= MAX_BUFFERED_FRAMES
                || buffered_bytes.saturating_add(total) > MAX_BUFFERED_BYTES
            {
                // Over budget: drop this frame's fragments. The poll
                // stall logic abandons the head frame and requests a
                // fresh keyframe, which resynchronizes the stream.
                return Ok(Vec::new());
            }
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = self.frames.entry(id) {
            let total = usize::from(packet.count) * unit;
            entry.insert(Assembly {
                count: packet.count,
                unit,
                data: vec![0u8; total],
                have: vec![false; usize::from(packet.count)],
                got: 0,
                highest: None,
                last_len: 0,
                key: packet.key,
                capture_us: packet.capture_us,
                first_seen_ms: now_ms,
                last_progress_ms: now_ms,
                last_nack_ms: None,
            });
        }

        let assembly = self.frames.get_mut(&id).unwrap();
        if assembly.count != packet.count
            || assembly.unit != unit
            || assembly.key != packet.key
            || assembly.capture_us != packet.capture_us
        {
            return Ok(Vec::new());
        }
        let index = usize::from(packet.index);
        if assembly.have[index] {
            return Ok(Vec::new());
        }
        let offset = index * unit;
        assembly.data[offset..offset + packet.payload.len()].copy_from_slice(&packet.payload);
        assembly.have[index] = true;
        assembly.got += 1;
        assembly.highest = Some(
            assembly
                .highest
                .map_or(index as u16, |high| high.max(index as u16)),
        );
        assembly.last_progress_ms = now_ms;
        if index + 1 == usize::from(packet.count) {
            assembly.last_len = packet.payload.len();
        }
        if self.next.is_none() && packet.key {
            self.next = Some(id);
        }

        let mut events = Vec::new();
        self.try_deliver(&mut events);
        Ok(events)
    }

    pub fn poll(&mut self, now_ms: u64) -> Result<Vec<ReassemblyEvent>, VideoError> {
        // No head established (or the head assembly is gone): expire
        // aged-out assemblies anyway. Without this, a buffer filled with
        // bogus frame ids would never drain: every later keyframe would
        // be rejected by the cap and the stream would never recover.
        let head_missing = self.next.is_none()
            || self
                .next
                .is_some_and(|next| !self.frames.contains_key(&next));
        if head_missing {
            let before = self.frames.len();
            self.frames.retain(|_, assembly| {
                now_ms.saturating_sub(assembly.first_seen_ms) < MAX_FRAME_AGE_MS
            });
            if self.frames.len() < before {
                self.next = None;
                let mut events = vec![ReassemblyEvent::NeedKeyframe];
                self.try_deliver(&mut events);
                return Ok(events);
            }
            if self.next.is_some() {
                self.next = None;
                let mut events = Vec::new();
                self.try_deliver(&mut events);
                return Ok(events);
            }
            return Ok(Vec::new());
        }
        let Some(next) = self.next else {
            return Ok(Vec::new());
        };
        let Some(assembly) = self.frames.get_mut(&next) else {
            return Ok(Vec::new());
        };
        if assembly.complete() {
            return Ok(Vec::new());
        }
        let stall_limit = if assembly.key || assembly.count > 80 {
            KEYFRAME_STALL_MS
        } else {
            PREDICTION_STALL_MS
        };
        let stalled = now_ms.saturating_sub(assembly.last_progress_ms) >= stall_limit;
        let too_old = now_ms.saturating_sub(assembly.first_seen_ms) >= MAX_FRAME_AGE_MS;
        if stalled || too_old {
            // The retransmit history is finite. Once this head can no longer
            // be repaired in time, abandon it and resume at a fresh keyframe
            // rather than freezing on one lost fragment forever.
            self.frames.remove(&next);
            let newer_key = self
                .frames
                .iter()
                .rev()
                .find(|(id, assembly)| **id > next && assembly.complete() && assembly.key)
                .map(|(id, _)| *id);
            if let Some(key_id) = newer_key {
                self.drop_before(key_id);
                self.next = Some(key_id);
            } else {
                self.frames.clear();
                self.next = None;
            }
            let mut events = vec![ReassemblyEvent::NeedKeyframe];
            self.try_deliver(&mut events);
            return Ok(events);
        }
        // Only NACK fragments that are provably lost/reordered: holes below
        // the highest fragment already received. A missing tail may simply
        // still be on the wire at a paced send rate; the sender's frame-end
        // heartbeat NACKs that case immediately. This mirrors uulan and avoids
        // duplicate retransmits that turn mild Wi-Fi jitter into stutter.
        let hole_end = assembly.highest.map_or(0, usize::from);
        let missing: Vec<u16> = assembly
            .missing()
            .into_iter()
            .filter(|index| usize::from(*index) < hole_end)
            .collect();
        if missing.is_empty() {
            return Ok(Vec::new());
        }
        if now_ms.saturating_sub(assembly.last_progress_ms) < FIRST_NACK_MS
            || assembly
                .last_nack_ms
                .is_some_and(|last| now_ms.saturating_sub(last) < NACK_RETRY_MS)
        {
            return Ok(Vec::new());
        }
        assembly.last_nack_ms = Some(now_ms);
        Ok(vec![ReassemblyEvent::Nack(Nack {
            frame_id: next,
            indices: missing,
        })])
    }

    /// A frame-end heartbeat says the host finished sending `last_frame_id`.
    /// Any fragments still missing from that frame (or an older one) are
    /// definitely lost, so NACK them without waiting for the normal poll delay.
    pub fn note_heartbeat(
        &mut self,
        last_frame_id: u32,
        now_ms: u64,
    ) -> Result<Vec<ReassemblyEvent>, VideoError> {
        let mut events = Vec::new();
        if let Some(next) = self.next {
            if next <= last_frame_id {
                if let Some(assembly) = self.frames.get_mut(&next) {
                    if !assembly.complete()
                        && assembly.last_nack_ms.is_none_or(|last| {
                            now_ms.saturating_sub(last) >= HEARTBEAT_NACK_DEDUPE_MS
                        })
                    {
                        assembly.last_nack_ms = Some(now_ms);
                        events.push(ReassemblyEvent::Nack(Nack {
                            frame_id: next,
                            indices: assembly.missing(),
                        }));
                    }
                }
            }
        }
        self.try_deliver(&mut events);
        Ok(events)
    }

    fn try_deliver(&mut self, events: &mut Vec<ReassemblyEvent>) {
        if self.next.is_none() {
            let Some(key_id) = self
                .frames
                .iter()
                .rev()
                .find(|(_, assembly)| assembly.complete() && assembly.key)
                .map(|(id, _)| *id)
            else {
                return;
            };
            self.drop_before(key_id);
            self.next = Some(key_id);
        }

        loop {
            let Some(next) = self.next else {
                return;
            };
            if self.frames.get(&next).is_some_and(Assembly::complete) {
                let mut frame = self.frames.remove(&next).unwrap().finish();
                frame.id = next;
                self.next = Some(next.wrapping_add(1));
                events.push(ReassemblyEvent::Frame(frame));
                continue;
            }

            let newer_key = self
                .frames
                .iter()
                .rev()
                .find(|(id, assembly)| **id > next && assembly.complete() && assembly.key)
                .map(|(id, _)| *id);
            if let Some(key_id) = newer_key {
                self.drop_before(key_id);
                self.next = Some(key_id);
                continue;
            }
            return;
        }
    }

    fn drop_before(&mut self, id: u32) {
        self.frames = self.frames.split_off(&id);
    }
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{VideoPacket, MAX_VIDEO_PAYLOAD};

    fn first_fragment(frame_id: u32) -> VideoPacket {
        VideoPacket {
            frame_id,
            index: 0,
            count: 10,
            capture_us: 0,
            key: false,
            small: false,
            payload: vec![1u8; MAX_VIDEO_PAYLOAD],
        }
    }

    #[test]
    fn buffered_frames_are_capped_regardless_of_claimed_frame_ids() {
        let mut reassembler = Reassembler::new();
        for id in 0..64 {
            reassembler.ingest(first_fragment(id), 0).unwrap();
        }
        assert_eq!(reassembler.frames.len(), MAX_BUFFERED_FRAMES);

        // Frames beyond the cap were dropped, not queued; after the stall
        // eviction clears the buffer a new frame is accepted again.
        let events = reassembler.poll(1_000).unwrap();
        assert!(events
            .iter()
            .any(|e| matches!(e, ReassemblyEvent::NeedKeyframe)));
        reassembler.ingest(first_fragment(1_000), 1_000).unwrap();
        assert_eq!(reassembler.frames.len(), 1);
    }
}
