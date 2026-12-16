use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use hive_protocol::discovery::{
    decode_reply, decode_request, encode_reply, encode_request, DiscoveryReply,
};
use hive_protocol::sink::SinkStatus;
use tokio::net::UdpSocket;
use tokio::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredAgent {
    pub address: SocketAddr,
    pub reply: DiscoveryReply,
}

pub async fn serve_discovery(socket: UdpSocket, reply: DiscoveryReply) -> io::Result<()> {
    let encoded =
        encode_reply(&reply).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let mut buffer = [0u8; 512];
    loop {
        let (length, source) = socket.recv_from(&mut buffer).await?;
        if decode_request(&buffer[..length]).is_err() {
            continue;
        }
        let _ = socket.send_to(&encoded, source).await;
    }
}

pub async fn serve_discovery_with_status(
    socket: UdpSocket,
    mut reply: DiscoveryReply,
    status: impl Fn() -> SinkStatus + Send + Sync,
) -> io::Result<()> {
    let mut buffer = [0u8; 512];
    loop {
        let (length, source) = socket.recv_from(&mut buffer).await?;
        if decode_request(&buffer[..length]).is_err() {
            continue;
        }
        reply.sink_status = Some(status());
        let encoded = encode_reply(&reply)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let _ = socket.send_to(&encoded, source).await;
    }
}
pub fn default_ipv4_targets(port: u16) -> Vec<SocketAddr> {
    vec![
        SocketAddr::from(([255, 255, 255, 255], port)),
        SocketAddr::from(([127, 0, 0, 1], port)),
    ]
}

pub async fn discover_once(
    bind: SocketAddr,
    targets: &[SocketAddr],
    timeout: Duration,
) -> io::Result<Vec<DiscoveredAgent>> {
    let socket = UdpSocket::bind(bind).await?;
    socket.set_broadcast(true)?;
    let request = encode_request();
    let mut sent = 0usize;
    let mut last_error = None;
    for target in targets {
        match socket.send_to(&request, *target).await {
            Ok(_) => sent += 1,
            Err(error) => last_error = Some(error),
        }
    }
    if sent == 0 {
        if let Some(error) = last_error {
            return Err(error);
        }
    }

    let deadline = Instant::now() + timeout;
    let mut found = BTreeMap::<(SocketAddr, u16, String), DiscoveryReply>::new();
    let mut buffer = [0u8; 1024];
    loop {
        let received = tokio::time::timeout_at(deadline, socket.recv_from(&mut buffer)).await;
        let Ok(Ok((length, source))) = received else {
            break;
        };
        let Ok(reply) = decode_reply(&buffer[..length]) else {
            continue;
        };
        found.insert((source, reply.tcp_port, reply.name.clone()), reply);
    }

    Ok(found
        .into_iter()
        .map(|((address, _, _), reply)| DiscoveredAgent { address, reply })
        .collect())
}
