//! Versioned wire protocol shared by HiveControl Host and Agent.

pub mod control;
pub mod discovery;
pub mod frame;
pub mod input;
pub mod sink;
pub mod timing;
pub mod types;
pub mod udp;
pub mod video;

pub use thiserror::Error;
pub use types::{AgentId, HostId, LeaseEpoch, SessionId};

/// HiveControl control-envelope protocol version.
pub const PROTOCOL_VERSION: u16 = 1;
pub const NO_UDP_MAGIC: u16 = 0x4c53;
/// Maximum TCP frame payload after the one-byte type.
pub const MAX_FRAME_PAYLOAD: usize = 1024 * 1024;

pub const T_HELLO: u8 = 0x01;
pub const T_HELLO_ACK: u8 = 0x02;
pub const T_BYE: u8 = 0x0b;
pub const T_HIVE: u8 = 0x40;
pub const BYE_REPLACED: u8 = 1;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("frame is truncated")]
    Truncated,
    #[error("frame has invalid type or length")]
    InvalidFrame,
    #[error("frame payload is too large")]
    FrameTooLarge,
    #[error("frame has trailing bytes")]
    TrailingBytes,
    #[error("payload is invalid: {0}")]
    InvalidPayload(&'static str),
    #[error("input event is not supported by this transport")]
    UnsupportedInput,
    #[error("unsupported control protocol version")]
    UnsupportedVersion,
    #[error("invalid control message: {0}")]
    InvalidControl(String),
}
