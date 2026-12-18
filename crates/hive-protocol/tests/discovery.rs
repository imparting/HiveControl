use hive_protocol::discovery::{
    decode_reply, decode_request, encode_reply, encode_request, AdvertisedDisplay, DiscoveryReply,
    DISCOVERY_VERSION, D_REPLY, D_REQUEST,
};
use hive_protocol::sink::{SinkKind, SinkSelection, SinkStatus};
use hive_protocol::NO_UDP_MAGIC;
use uuid::Uuid;

#[test]
fn discovery_request_uses_the_common_uulan_udp_header_with_token_zero() {
    let bytes = encode_request();
    assert_eq!(&bytes[0..2], &NO_UDP_MAGIC.to_le_bytes());
    assert_eq!(bytes[2], D_REQUEST);
    assert_eq!(&bytes[4..8], &[0, 0, 0, 0]);
    assert_eq!(decode_request(&bytes).unwrap(), DISCOVERY_VERSION);
}

#[test]
fn discovery_reply_round_trips_media_port_and_primary_display() {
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
            error_count: 3,
        }),
    };
    let bytes = encode_reply(&reply).unwrap();
    assert_eq!(bytes[2], D_REPLY);
    assert_eq!(decode_reply(&bytes).unwrap(), reply);
}

#[test]
fn discovery_packets_reject_wrong_magic_type_and_trailing_bytes() {
    let mut request = encode_request();
    request[0] ^= 0xff;
    assert!(decode_request(&request).is_err());

    let reply = DiscoveryReply {
        version: DISCOVERY_VERSION,
        agent_id: Uuid::from_u128(0x1111),
        tcp_port: 47810,
        media_port: 47811,
        name: "PC".into(),
        displays: vec![],
        agent_enabled: false,
        sink_status: None,
    };
    let mut bytes = encode_reply(&reply).unwrap();
    bytes[2] = D_REQUEST;
    assert!(decode_reply(&bytes).is_err());
    let mut extra = encode_reply(&reply).unwrap();
    extra.push(1);
    assert!(decode_reply(&extra).is_err());
}
