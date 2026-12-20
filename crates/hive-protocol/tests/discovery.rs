use hive_protocol::discovery::{
    decode_announce, decode_bye, decode_reply, decode_request, encode_announce, encode_bye,
    encode_reply, encode_request, AdvertisedDisplay, DiscoveryReply, PresenceMessage, PresenceRole,
    DISCOVERY_VERSION, D_ANNOUNCE, D_BYE, D_REPLY, D_REQUEST, PRESENCE_VERSION,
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

fn agent_reply() -> DiscoveryReply {
    DiscoveryReply {
        version: DISCOVERY_VERSION,
        agent_id: Uuid::from_u128(0x2222),
        tcp_port: 47810,
        media_port: 47811,
        name: "LAB-AGENT".into(),
        displays: vec![],
        agent_enabled: true,
        sink_status: None,
    }
}

#[test]
fn presence_announcement_round_trips_role_boot_sequence_and_reply() {
    let message = PresenceMessage {
        role: PresenceRole::Agent,
        boot_id: Uuid::from_u128(0x3333),
        seq: 42,
        reply: agent_reply(),
    };
    let bytes = encode_announce(&message).unwrap();
    assert_eq!(&bytes[0..2], &NO_UDP_MAGIC.to_le_bytes());
    assert_eq!(bytes[2], D_ANNOUNCE);
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), PRESENCE_VERSION);
    assert_eq!(decode_announce(&bytes).unwrap(), message);
}

#[test]
fn presence_goodbye_round_trips_controller_identity() {
    let message = PresenceMessage {
        role: PresenceRole::Controller,
        boot_id: Uuid::from_u128(0x4444),
        seq: 7,
        reply: DiscoveryReply {
            version: DISCOVERY_VERSION,
            agent_id: Uuid::from_u128(0x5555),
            tcp_port: 0,
            media_port: 0,
            name: "LAB-CONTROLLER".into(),
            displays: vec![],
            agent_enabled: false,
            sink_status: None,
        },
    };
    let bytes = encode_bye(&message).unwrap();
    assert_eq!(bytes[2], D_BYE);
    assert_eq!(decode_bye(&bytes).unwrap(), message);
}

#[test]
fn presence_packets_reject_wrong_type_version_role_and_truncation() {
    let message = PresenceMessage {
        role: PresenceRole::Controller,
        boot_id: Uuid::from_u128(0x3333),
        seq: 9,
        reply: agent_reply(),
    };
    let announce = encode_announce(&message).unwrap();
    assert!(decode_bye(&announce).is_err());

    let mut wrong_version = announce.clone();
    wrong_version[8] = wrong_version[8].wrapping_add(1);
    assert!(decode_announce(&wrong_version).is_err());

    let mut wrong_role = announce.clone();
    wrong_role[10] = 99;
    assert!(decode_announce(&wrong_role).is_err());

    assert!(decode_announce(&announce[..announce.len() - 1]).is_err());
    assert!(decode_announce(&announce[..12]).is_err());
}
