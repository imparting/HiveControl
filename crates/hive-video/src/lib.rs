//! HiveControl video packetization, reassembly and NACK generation.

mod link;
mod packet;
mod reassembler;

pub use link::{EncodedVideoFrame, VideoReceiver, VideoSender};
pub use packet::{
    decode_nack_datagram, decode_video_datagram, encode_heartbeat_datagram, encode_nack_datagram,
    encode_nack_datagrams, fragment_frame, Nack, VideoPacket, MAX_FRAME_BYTES,
    MAX_NACK_INDICES_PER_DATAGRAM, MAX_VIDEO_PAYLOAD, SMALL_VIDEO_PAYLOAD, VIDEO_FLAG_KEY,
    VIDEO_FLAG_SMALL,
};
pub use reassembler::{AssembledFrame, Reassembler, ReassemblyEvent};

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VideoError {
    #[error("a video frame cannot be empty")]
    EmptyFrame,
    #[error("video frame exceeds the configured limit")]
    FrameTooLarge,
    #[error("the UDP session token is invalid")]
    InvalidToken,
    #[error("UDP packet is not a video packet")]
    WrongPacketType,
    #[error("UDP packet is not a NACK packet")]
    WrongNackType,
    #[error("invalid video payload: {0}")]
    InvalidPayload(&'static str),
    #[error("frame has too many fragments")]
    TooManyFragments,
}
