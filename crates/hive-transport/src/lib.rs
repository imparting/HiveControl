//! Host and Agent network sessions.

pub mod client;
pub mod discovery;
pub mod host;
pub mod presence;
pub mod server;

use std::io;

use hive_protocol::{frame::Frame, ProtocolError, MAX_FRAME_PAYLOAD};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("connection closed")]
    ConnectionClosed,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("unexpected control message: {0}")]
    UnexpectedControl(String),
    #[error("invalid message length: {0}")]
    InvalidLength(usize),
}

pub(crate) async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Frame,
) -> Result<(), TransportError> {
    if frame.kind == 0 || frame.payload.len() > MAX_FRAME_PAYLOAD {
        return Err(TransportError::InvalidLength(frame.payload.len()));
    }
    let len = u32::try_from(frame.payload.len() + 1)
        .map_err(|_| TransportError::InvalidLength(frame.payload.len()))?;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&[frame.kind]).await?;
    writer.write_all(&frame.payload).await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Frame, TransportError> {
    read_frame_limited(reader, MAX_FRAME_PAYLOAD).await
}

/// Reads one frame, rejecting lengths above `max_payload` before allocating
/// the body buffer. Pre-authentication callers use a small limit so a peer
/// that has not yet proved knowledge of the password cannot force a
/// ~1 MiB allocation per connection.
pub(crate) async fn read_frame_limited<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_payload: usize,
) -> Result<Frame, TransportError> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header).await.map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            TransportError::ConnectionClosed
        } else {
            TransportError::Io(error)
        }
    })?;
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > max_payload + 1 {
        return Err(TransportError::InvalidLength(len));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    let kind = body[0];
    if kind == 0 {
        return Err(TransportError::Protocol(ProtocolError::InvalidFrame));
    }
    Ok(Frame {
        kind,
        payload: body[1..].to_vec(),
    })
}

#[cfg(test)]
mod limited_frame_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, BufReader};

    #[tokio::test]
    async fn oversize_length_is_rejected_before_reading_the_body() {
        // Header claims ~1 MiB, limit is 1 KiB, and no body ever arrives:
        // rejection must happen from the header alone.
        let mut cursor = BufReader::new(std::io::Cursor::new(
            (1024 * 1024u32).to_le_bytes().to_vec(),
        ));
        let result = read_frame_limited(&mut cursor, 1024).await;
        assert!(matches!(result, Err(TransportError::InvalidLength(_))));
        // A well-formed small frame still parses under the same limit.
        let mut wire = Vec::new();
        wire.extend_from_slice(&4u32.to_le_bytes());
        wire.extend_from_slice(&[9, 1, 2, 3]);
        let mut cursor = BufReader::new(std::io::Cursor::new(wire));
        let frame = read_frame_limited(&mut cursor, 1024).await.unwrap();
        assert_eq!(frame.kind, 9);
        assert_eq!(frame.payload, vec![1, 2, 3]);
        let _ = AsyncReadExt::read(&mut cursor, &mut []).await;
    }
}
