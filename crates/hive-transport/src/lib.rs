//! Host and Agent network sessions.

pub mod client;
pub mod discovery;
pub mod host;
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
    let mut header = [0u8; 4];
    reader.read_exact(&mut header).await.map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            TransportError::ConnectionClosed
        } else {
            TransportError::Io(error)
        }
    })?;
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_PAYLOAD + 1 {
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
