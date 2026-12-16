use std::net::SocketAddr;
use std::time::Duration;

use hive_protocol::discovery::{AdvertisedDisplay, DiscoveryReply, DISCOVERY_VERSION};
use hive_transport::discovery::{discover_once, serve_discovery};
use tokio::net::UdpSocket;

#[tokio::test]
async fn discovery_request_gets_the_agent_announcement_from_a_loopback_responder() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = socket.local_addr().unwrap();
    let reply = DiscoveryReply {
        version: DISCOVERY_VERSION,
        tcp_port: 47810,
        media_port: 47811,
        name: "LAB-PC-01".into(),
        displays: vec![AdvertisedDisplay {
            id: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            primary: true,
            name: "Primary".into(),
        }],
        agent_enabled: true,
    };
    let task = tokio::spawn(serve_discovery(socket, reply.clone()));

    let found = discover_once(
        "0.0.0.0:0".parse().unwrap(),
        &[target],
        Duration::from_millis(500),
    )
    .await
    .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].address, target);
    assert_eq!(found[0].reply, reply);
    task.abort();
}

#[tokio::test]
async fn discover_once_returns_empty_when_nobody_answers() {
    let target: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let found = discover_once(
        "0.0.0.0:0".parse().unwrap(),
        &[target],
        Duration::from_millis(50),
    )
    .await
    .unwrap();
    assert!(found.is_empty());
}
