use hive_protocol::{
    control::{decode_control, encode_control, ControlEnvelope, ControlMessage, ControlReject},
    frame::{decode_frame, encode_frame, Frame},
    input::{
        decode_tcp_event, decode_udp_event, encode_tcp_event, encode_udp_event, InputEvent,
        MouseButton, T_KEY, T_MOUSE_BUTTON, T_RELEASE_ALL, T_SCROLL, U_MOUSE_MOVE,
        U_MOUSE_RELATIVE,
    },
    ProtocolError, MAX_FRAME_PAYLOAD,
};

#[test]
fn tcp_frame_uses_u32_length_then_type_and_payload() {
    let frame = Frame {
        kind: T_KEY,
        payload: vec![0x4b, 0xe0, 0x01],
    };
    assert_eq!(
        encode_frame(&frame).unwrap(),
        vec![0x04, 0x00, 0x00, 0x00, 0x03, 0x4b, 0xe0, 0x01]
    );
    assert_eq!(decode_frame(&encode_frame(&frame).unwrap()).unwrap(), frame);
}

#[test]
fn frame_decoder_rejects_bad_lengths_and_oversized_payloads() {
    assert!(matches!(
        decode_frame(&[3, 0, 0]),
        Err(ProtocolError::Truncated)
    ));
    assert!(matches!(
        decode_frame(&[0, 0, 0, 0]),
        Err(ProtocolError::InvalidFrame)
    ));
    assert!(matches!(
        decode_frame(&[4, 0, 0, 0, 3, 0, 0, 0, 1]),
        Err(ProtocolError::TrailingBytes)
    ));
    let oversized = u32::try_from(MAX_FRAME_PAYLOAD + 2).unwrap().to_le_bytes();
    assert!(matches!(
        decode_frame(&[oversized[0], oversized[1], oversized[2], oversized[3], 3]),
        Err(ProtocolError::FrameTooLarge)
    ));
}

#[test]
fn key_and_mouse_button_frames_match_uulan_v2_payloads() {
    let key = InputEvent::Key {
        scancode: 0xe04b,
        down: true,
        repeat: false,
    };
    assert_eq!(
        encode_tcp_event(&key).unwrap(),
        Frame {
            kind: T_KEY,
            payload: vec![0x4b, 0xe0, 0x01]
        }
    );

    let button = InputEvent::MouseButton {
        button: MouseButton::Left,
        down: true,
        at_current: false,
        x: 0x8000,
        y: 0x4000,
    };
    let frame = encode_tcp_event(&button).unwrap();
    assert_eq!(frame.kind, T_MOUSE_BUTTON);
    assert_eq!(frame.payload, vec![0, 1, 0, 0x80, 0, 0x40]);
    assert_eq!(decode_tcp_event(&frame).unwrap(), button);
}

#[test]
fn all_standard_mouse_buttons_keep_uulan_v2_wire_codes() {
    let buttons = [
        (MouseButton::Left, 0u8),
        (MouseButton::Right, 1),
        (MouseButton::Middle, 2),
        (MouseButton::X1, 3),
        (MouseButton::X2, 4),
    ];
    for (button, wire) in buttons {
        let event = InputEvent::MouseButton {
            button,
            down: true,
            at_current: true,
            x: 0x1234,
            y: 0xabcd,
        };
        let frame = encode_tcp_event(&event).unwrap();
        assert_eq!(frame.kind, T_MOUSE_BUTTON);
        assert_eq!(frame.payload[0], wire);
        assert_eq!(frame.payload[1], 3);
        assert_eq!(decode_tcp_event(&frame).unwrap(), event);
    }
}

#[test]
fn scroll_release_and_mouse_motion_keep_exact_wire_semantics() {
    let scroll = InputEvent::Scroll { dx: 0, dy: -240 };
    assert_eq!(
        encode_tcp_event(&scroll).unwrap(),
        Frame {
            kind: T_SCROLL,
            payload: vec![0, 0, 0x10, 0xff]
        }
    );
    assert_eq!(
        encode_tcp_event(&InputEvent::ReleaseAll).unwrap(),
        Frame {
            kind: T_RELEASE_ALL,
            payload: vec![]
        }
    );

    let absolute = InputEvent::MouseAbsolute { x: 1, y: u16::MAX };
    let (kind, payload) = encode_udp_event(&absolute, 7).unwrap();
    assert_eq!(kind, U_MOUSE_MOVE);
    assert_eq!(payload, vec![7, 0, 0, 0, 1, 0, 0xff, 0xff]);
    assert_eq!(decode_udp_event(kind, &payload).unwrap(), (7, absolute));

    let relative = InputEvent::MouseRelative { dx: -5, dy: 9 };
    let (kind, payload) = encode_udp_event(&relative, 8).unwrap();
    assert_eq!(kind, U_MOUSE_RELATIVE);
    assert_eq!(payload, vec![8, 0, 0, 0, 0xfb, 0xff, 9, 0]);
    assert_eq!(decode_udp_event(kind, &payload).unwrap(), (8, relative));
}

#[test]
fn malformed_input_payloads_are_rejected_instead_of_clamped() {
    assert!(matches!(
        decode_tcp_event(&Frame {
            kind: T_KEY,
            payload: vec![1, 2]
        }),
        Err(ProtocolError::InvalidPayload(_))
    ));
    assert!(matches!(
        decode_tcp_event(&Frame {
            kind: T_MOUSE_BUTTON,
            payload: vec![9, 1, 0, 0, 0, 0]
        }),
        Err(ProtocolError::InvalidPayload(_))
    ));
    assert!(matches!(
        decode_udp_event(U_MOUSE_MOVE, &[0, 0, 0, 0, 1, 2]),
        Err(ProtocolError::InvalidPayload(_))
    ));
}

#[test]
fn control_messages_round_trip_with_version_and_request_id() {
    let envelope = ControlEnvelope {
        version: 1,
        request_id: 42,
        message: ControlMessage::Hello {
            protocol: 1,
            host_id: uuid::Uuid::nil(),
            host_name: "host".into(),
            password: "secret".into(),
            force: false,
        },
    };
    let encoded = encode_control(&envelope).unwrap();
    let frame = Frame {
        kind: hive_protocol::T_HIVE,
        payload: encoded,
    };
    let decoded_frame = decode_frame(&encode_frame(&frame).unwrap()).unwrap();
    let decoded = decode_control(&decoded_frame.payload).unwrap();
    assert_eq!(decoded, envelope);

    let request = ControlEnvelope {
        version: 1,
        request_id: 43,
        message: ControlMessage::RequestKeyframe { lease_epoch: 7 },
    };
    assert_eq!(
        decode_control(&encode_control(&request).unwrap()).unwrap(),
        request
    );
}

#[test]
fn unsupported_control_versions_and_malformed_json_are_rejected() {
    let unsupported = ControlEnvelope {
        version: 2,
        request_id: 1,
        message: ControlMessage::HelloAck {
            protocol: 1,
            accepted: false,
            reject: Some(ControlReject::BadPassword),
            agent_id: None,
            lease_epoch: None,
            udp_port: None,
            udp_token: None,
            display: None,
        },
    };
    assert!(matches!(
        encode_control(&unsupported),
        Err(ProtocolError::UnsupportedVersion)
    ));
    assert!(matches!(
        decode_control(b"not json"),
        Err(ProtocolError::InvalidControl(_))
    ));
}
