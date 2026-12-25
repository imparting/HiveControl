use crate::sink::{SinkSelection, SinkStatus};
use crate::video::{DisplayMode, NegotiatedVideo, VideoProfile};
use crate::{ProtocolError, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlEnvelope {
    pub version: u16,
    pub request_id: u32,
    pub message: ControlMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    Hello {
        protocol: u16,
        host_id: Uuid,
        host_name: String,
        password: String,
        force: bool,
    },
    HelloAck {
        protocol: u16,
        accepted: bool,
        reject: Option<ControlReject>,
        agent_id: Option<Uuid>,
        lease_epoch: Option<u64>,
        udp_port: Option<u16>,
        udp_token: Option<u32>,
        display: Option<DisplayMode>,
    },
    ClaimConfirm {
        lease_epoch: u64,
    },
    LeaseGranted {
        lease_epoch: u64,
    },
    /// Controller is closing gracefully and hands the lease back immediately,
    /// instead of letting the Agent keep a reconnect-grace reservation that
    /// would reject a different HostId opening a fresh console right away.
    ReleaseLease {
        lease_epoch: u64,
    },
    LeaseReleased {
        lease_epoch: u64,
    },
    SetPaused {
        lease_epoch: u64,
        paused: bool,
    },
    Paused {
        lease_epoch: u64,
        paused: bool,
    },
    SetVideoProfile {
        lease_epoch: u64,
        profile: VideoProfile,
    },
    VideoProfileApplied {
        lease_epoch: u64,
        profile: VideoProfile,
        negotiated: NegotiatedVideo,
        #[serde(default)]
        first_frame_id: Option<u32>,
    },
    RequestKeyframe {
        lease_epoch: u64,
    },
    KeyframeRequested {
        lease_epoch: u64,
    },
    SetSink {
        lease_epoch: u64,
        selection: SinkSelection,
    },
    GetSinkStatus {
        lease_epoch: u64,
    },
    RequestDisplayModes {
        lease_epoch: u64,
    },
    DisplayModes {
        lease_epoch: u64,
        current: DisplayMode,
        modes: Vec<DisplayMode>,
    },
    SetDisplayMode {
        lease_epoch: u64,
        mode: DisplayMode,
    },
    DisplayModeApplied {
        lease_epoch: u64,
        previous: DisplayMode,
        current: DisplayMode,
        rollback_ms: u32,
    },
    ConfirmDisplayMode {
        lease_epoch: u64,
    },
    DisplayModeConfirmed {
        lease_epoch: u64,
    },
    GetClipboard {
        lease_epoch: u64,
    },
    ClipboardText {
        lease_epoch: u64,
        sequence: u32,
        text: Option<String>,
    },
    SetClipboard {
        lease_epoch: u64,
        text: String,
    },
    ClipboardApplied {
        lease_epoch: u64,
        sequence: u32,
    },
    /// Cheap clipboard poll: returns only the sequence number so the Host
    /// does not re-transfer the full clipboard contents every poll tick.
    GetClipboardSequence {
        lease_epoch: u64,
    },
    ClipboardSequence {
        lease_epoch: u64,
        sequence: u32,
    },
    RollbackDisplayMode {
        lease_epoch: u64,
    },
    DisplayModeRolledBack {
        lease_epoch: u64,
        current: DisplayMode,
    },
    SinkStatus {
        lease_epoch: u64,
        status: SinkStatus,
    },
    InputSafe {
        lease_epoch: u64,
        generation: u64,
    },
    SyncBarrier {
        lease_epoch: u64,
    },
    SyncAck {
        lease_epoch: u64,
    },
    Bye {
        reason: String,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlReject {
    BadPassword,
    Occupied,
    RoleLockedAsHost,
    ProtocolMismatch,
}

pub fn encode_control(envelope: &ControlEnvelope) -> Result<Vec<u8>, ProtocolError> {
    if envelope.version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion);
    }
    serde_json::to_vec(envelope).map_err(|error| ProtocolError::InvalidControl(error.to_string()))
}

pub fn decode_control(bytes: &[u8]) -> Result<ControlEnvelope, ProtocolError> {
    let envelope: ControlEnvelope = serde_json::from_slice(bytes)
        .map_err(|error| ProtocolError::InvalidControl(error.to_string()))?;
    if envelope.version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion);
    }
    Ok(envelope)
}
