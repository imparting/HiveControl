use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hive_protocol::discovery::{AdvertisedDisplay, DiscoveryReply, DISCOVERY_VERSION};
use hive_protocol::sink::{SinkKind, SinkSelection, SinkStatus};
use hive_transport::discovery::{discover_once, serve_discovery, serve_discovery_with_status};
use tokio::net::UdpSocket;
use uuid::Uuid;

#[tokio::test]
async fn discovery_request_gets_the_agent_announcement_from_a_loopback_responder() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = socket.local_addr().unwrap();
    let reply = DiscoveryReply {
        version: DISCOVERY_VERSION,
        agent_id: Uuid::from_u128(0x1111),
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
        sink_status: Some(SinkStatus {
            desired: SinkSelection::Km04,
            active: Some(SinkKind::Km04),
            hardware_present: true,
            fallback_active: false,
            faulted: false,
            error_count: 0,
        }),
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

#[tokio::test]
async fn discovery_reports_live_sink_status_changes() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = socket.local_addr().unwrap();
    let hardware_mode = Arc::new(AtomicBool::new(true));
    let reply = DiscoveryReply {
        version: DISCOVERY_VERSION,
        agent_id: Uuid::from_u128(0x1111),
        tcp_port: 47810,
        media_port: 47811,
        name: "LAB-PC-02".into(),
        displays: vec![],
        agent_enabled: true,
        sink_status: None,
    };
    let mode = hardware_mode.clone();
    let task = tokio::spawn(serve_discovery_with_status(socket, reply, move || {
        if mode.load(Ordering::SeqCst) {
            SinkStatus {
                desired: SinkSelection::Km04,
                active: Some(SinkKind::Km04),
                hardware_present: true,
                fallback_active: false,
                faulted: false,
                error_count: 0,
            }
        } else {
            SinkStatus {
                desired: SinkSelection::Km04WithSoftwareFallback,
                active: Some(SinkKind::Software),
                hardware_present: true,
                fallback_active: true,
                faulted: false,
                error_count: 7,
            }
        }
    }));

    let first = discover_once(
        "0.0.0.0:0".parse().unwrap(),
        &[target],
        Duration::from_millis(250),
    )
    .await
    .unwrap();
    assert_eq!(
        first[0].reply.sink_status.as_ref().unwrap().active,
        Some(SinkKind::Km04)
    );

    hardware_mode.store(false, Ordering::SeqCst);
    let second = discover_once(
        "0.0.0.0:0".parse().unwrap(),
        &[target],
        Duration::from_millis(250),
    )
    .await
    .unwrap();
    let status = second[0].reply.sink_status.as_ref().unwrap();
    assert_eq!(status.active, Some(SinkKind::Software));
    assert!(status.fallback_active);
    assert_eq!(status.error_count, 7);
    task.abort();
}

#[tokio::test]
async fn discovery_reaches_an_interface_broadcast_responder() {
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let reply = DiscoveryReply {
        version: DISCOVERY_VERSION,
        agent_id: Uuid::from_u128(0x1111),
        tcp_port: 47810,
        media_port: 47811,
        name: "LAN-BROADCAST".into(),
        displays: vec![],
        agent_enabled: true,
        sink_status: None,
    };
    let task = tokio::spawn(serve_discovery(socket, reply.clone()));
    let targets = vec![SocketAddr::from(([255, 255, 255, 255], port))];
    let found = discover_once(
        "0.0.0.0:0".parse().unwrap(),
        &targets,
        Duration::from_millis(700),
    )
    .await
    .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].reply, reply);
    task.abort();
}
