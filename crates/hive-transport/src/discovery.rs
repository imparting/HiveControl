use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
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

#[derive(Clone, Copy)]
struct LocalNet {
    ip: u32,
    mask: u32,
    tunnel: bool,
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

#[cfg(windows)]
fn local_nets() -> Vec<LocalNet> {
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    let mut out = Vec::new();
    unsafe {
        let mut size = 32 * 1024u32;
        let mut buf = vec![0u8; size as usize];
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut r = GetAdaptersAddresses(
            AF_INET.0 as u32,
            flags,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            &mut size,
        );
        if r == 111 {
            // ERROR_BUFFER_OVERFLOW
            buf = vec![0u8; size as usize];
            r = GetAdaptersAddresses(
                AF_INET.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                &mut size,
            );
        }
        if r != 0 {
            return out;
        }
        let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !adapter.is_null() {
            if (*adapter).OperStatus == IfOperStatusUp {
                let mut unicast = (*adapter).FirstUnicastAddress;
                while !unicast.is_null() {
                    let sockaddr = (*unicast).Address.lpSockaddr;
                    if !sockaddr.is_null() && (*sockaddr).sa_family == AF_INET {
                        let sin = &*(sockaddr as *const SOCKADDR_IN);
                        let ip = u32::from_be(sin.sin_addr.S_un.S_addr);
                        let prefix = (*unicast).OnLinkPrefixLength as u32;
                        if prefix > 0 && prefix < 31 && (ip >> 24) != 127 && (ip >> 16) != 0xA9FE {
                            let mask = u32::MAX << (32 - prefix);
                            // IF_TYPE_TUNNEL = 131, IF_TYPE_PPP = 23
                            let tunnel = matches!((*adapter).IfType, 131 | 23);
                            out.push(LocalNet { ip, mask, tunnel });
                        }
                    }
                    unicast = (*unicast).Next;
                }
            }
            adapter = (*adapter).Next;
        }
    }
    out
}

#[cfg(not(windows))]
fn local_nets() -> Vec<LocalNet> {
    Vec::new()
}

fn drain_replies(
    channels: &[(UdpSocket, Vec<SocketAddr>)],
    found: &mut BTreeMap<(u16, String), (SocketAddr, DiscoveryReply)>,
    buffer: &mut [u8; 2048],
) {
    for (socket, _) in channels {
        loop {
            match socket.try_recv_from(buffer) {
                Ok((length, source)) => {
                    if let Ok(reply) = decode_reply(&buffer[..length]) {
                        // A machine with several active NICs answers once per
                        // interface. Keep one row per device, preferring a real
                        // LAN source over a loopback duplicate.
                        let key = (reply.tcp_port, reply.name.clone());
                        let replace = found.get(&key).is_none_or(|(old, _)| {
                            old.ip().is_loopback() && !source.ip().is_loopback()
                        });
                        if replace {
                            found.insert(key, (source, reply));
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
                Err(_) => break,
            }
        }
    }
}

async fn send_round(channels: &[(UdpSocket, Vec<SocketAddr>)], request: &[u8]) {
    for (socket, targets) in channels {
        for target in targets {
            let _ = socket.send_to(request, *target).await;
        }
    }
}

pub async fn discover_once(
    bind: SocketAddr,
    targets: &[SocketAddr],
    timeout: Duration,
) -> io::Result<Vec<DiscoveredAgent>> {
    let main = UdpSocket::bind(bind).await?;
    main.set_broadcast(true)?;
    let request = encode_request();
    let port = targets.first().map(SocketAddr::port).unwrap_or(47812);
    let mut channels: Vec<(UdpSocket, Vec<SocketAddr>)> = vec![(main, targets.to_vec())];

    // Like uulan: broadcast from a socket bound to each physical IPv4
    // interface, not only from 0.0.0.0. On multi-homed PCs, VPNs and Wi-Fi the
    // default-route socket only reaches one interface and discovery silently
    // misses the others.
    if bind.ip().is_unspecified() {
        for net in local_nets().into_iter().filter(|net| !net.tunnel) {
            let ip = Ipv4Addr::from(net.ip);
            if ip.is_loopback() || ip.is_unspecified() {
                continue;
            }
            let Ok(socket) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(ip), 0)).await else {
                continue;
            };
            let _ = socket.set_broadcast(true);
            let subnet = Ipv4Addr::from(net.ip | !net.mask);
            let mut dests = vec![
                SocketAddr::from(([255, 255, 255, 255], port)),
                SocketAddr::new(IpAddr::V4(subnet), port),
            ];
            dests.sort_by_key(|address| match address.ip() {
                IpAddr::V4(ip) => (u32::from(ip), address.port()),
                IpAddr::V6(_) => (u32::MAX, address.port()),
            });
            dests.dedup();
            channels.push((socket, dests));
        }
    }

    let start = Instant::now();
    let deadline = start + timeout;
    let retry_step = timeout / 3;
    let mut retries = 0u32;
    let mut buffer = [0u8; 2048];
    let mut found = BTreeMap::<(u16, String), (SocketAddr, DiscoveryReply)>::new();

    // Send immediately, then retry twice (half/third splits) so a lost Wi-Fi
    // broadcast does not make a whole scan come up empty.
    send_round(&channels, &request).await;
    while Instant::now() < deadline {
        while retries < 2 && Instant::now() >= start + retry_step * (retries + 1) {
            send_round(&channels, &request).await;
            retries += 1;
        }
        drain_replies(&channels, &mut found, &mut buffer);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drain_replies(&channels, &mut found, &mut buffer);

    Ok(found
        .into_iter()
        .map(|(_, (address, reply))| DiscoveredAgent { address, reply })
        .collect())
}
