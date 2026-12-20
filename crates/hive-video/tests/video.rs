use hive_protocol::udp::{decode_datagram, Datagram, U_NACK};
use hive_video::{
    decode_nack_datagram, decode_video_datagram, encode_nack_datagrams, fragment_frame, Nack,
    Reassembler, ReassemblyEvent, VideoError,
};

fn payload(bytes: usize) -> Vec<u8> {
    (0..bytes).map(|value| (value % 251) as u8).collect()
}

#[test]
fn fragments_use_uulan_header_and_reassemble_in_order() {
    let data = payload(3000);
    let datagrams = fragment_frame(77, 9, true, false, 123_456, &data).unwrap();
    assert_eq!(datagrams.len(), 3);
    let packets: Vec<_> = datagrams
        .iter()
        .map(|bytes| decode_video_datagram(&decode_datagram(bytes).unwrap()).unwrap())
        .collect();
    assert_eq!(packets[0].index, 0);
    assert_eq!(packets[0].count, 3);
    assert_eq!(packets[0].capture_us, 123_456);
    assert!(packets[0].key);

    let mut reassembler = Reassembler::new();
    let mut delivered = Vec::new();
    for packet in packets {
        for event in reassembler.ingest(packet, 0).unwrap() {
            if let ReassemblyEvent::Frame(frame) = event {
                delivered.push(frame);
            }
        }
    }
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].id, 9);
    assert!(delivered[0].key);
    assert_eq!(&*delivered[0].data, data.as_slice());
}

#[test]
fn out_of_order_and_duplicate_fragments_are_handled_without_corruption() {
    let data = payload(2800);
    let mut datagrams = fragment_frame(1, 10, true, false, 0, &data).unwrap();
    let packets: Vec<_> = datagrams
        .drain(..)
        .map(|bytes| decode_video_datagram(&decode_datagram(&bytes).unwrap()).unwrap())
        .collect();
    let mut reassembler = Reassembler::new();
    assert!(reassembler
        .ingest(packets[2].clone(), 0)
        .unwrap()
        .is_empty());
    assert!(reassembler
        .ingest(packets[0].clone(), 0)
        .unwrap()
        .is_empty());
    assert!(reassembler
        .ingest(packets[0].clone(), 0)
        .unwrap()
        .is_empty());
    let events = reassembler.ingest(packets[1].clone(), 0).unwrap();
    assert!(
        matches!(&events[..], [ReassemblyEvent::Frame(frame)] if &*frame.data == data.as_slice())
    );
}

#[test]
fn missing_fragments_generate_a_nack_and_retransmission_completes_the_frame() {
    let data = payload(2800);
    let datagrams = fragment_frame(5, 42, true, false, 0, &data).unwrap();
    let packets: Vec<_> = datagrams
        .iter()
        .map(|bytes| decode_video_datagram(&decode_datagram(bytes).unwrap()).unwrap())
        .collect();
    let mut reassembler = Reassembler::new();
    reassembler.ingest(packets[0].clone(), 0).unwrap();
    reassembler.ingest(packets[2].clone(), 0).unwrap();

    let events = reassembler.poll(25).unwrap();
    let nack = events
        .iter()
        .find_map(|event| match event {
            ReassemblyEvent::Nack(nack) => Some(nack.clone()),
            _ => None,
        })
        .expect("missing middle fragment requires a NACK");
    assert_eq!(nack.frame_id, 42);
    assert_eq!(nack.indices, vec![1]);
    let encoded = hive_video::encode_nack_datagram(5, &nack).unwrap();
    let decoded_datagram = decode_datagram(&encoded).unwrap();
    assert_eq!(decoded_datagram.kind, U_NACK);
    assert_eq!(decode_nack_datagram(&decoded_datagram).unwrap(), nack);

    let events = reassembler.ingest(packets[1].clone(), 26).unwrap();
    assert!(events
        .iter()
        .any(|event| matches!(event, ReassemblyEvent::Frame(frame) if frame.id == 42 && &*frame.data == data.as_slice())));
}

#[test]
fn initial_prediction_frames_wait_for_a_complete_keyframe() {
    let p = fragment_frame(1, 1, false, false, 0, b"prediction").unwrap();
    let key = fragment_frame(1, 2, true, false, 0, b"keyframe").unwrap();
    let p_packet = decode_video_datagram(&decode_datagram(&p[0]).unwrap()).unwrap();
    let key_packet = decode_video_datagram(&decode_datagram(&key[0]).unwrap()).unwrap();
    let mut reassembler = Reassembler::new();
    assert!(reassembler.ingest(p_packet, 0).unwrap().is_empty());
    let events = reassembler.ingest(key_packet, 1).unwrap();
    let frames: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            ReassemblyEvent::Frame(frame) => Some(frame),
            _ => None,
        })
        .collect();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].id, 2);
    assert_eq!(&*frames[0].data, b"keyframe");
}

#[test]
fn malformed_packets_and_oversized_frames_are_rejected() {
    assert_eq!(
        fragment_frame(1, 1, false, false, 0, &[]),
        Err(VideoError::EmptyFrame)
    );
    assert!(matches!(
        fragment_frame(0, 1, false, false, 0, b"x"),
        Err(VideoError::InvalidToken)
    ));
    let too_large = fragment_frame(
        1,
        1,
        false,
        false,
        0,
        &vec![0; hive_video::MAX_FRAME_BYTES + 1],
    );
    assert_eq!(too_large, Err(VideoError::FrameTooLarge));
    let datagram = Datagram {
        flags: 0,
        token: 1,
        kind: 0x12,
        payload: vec![],
    };
    assert!(matches!(
        decode_video_datagram(&datagram),
        Err(VideoError::WrongPacketType)
    ));
}

#[test]
fn sender_history_answers_nacks_and_receiver_recovers_the_frame() {
    use hive_video::{encode_nack_datagram, Nack, VideoReceiver, VideoSender};

    let data = payload(4200);
    let mut sender = VideoSender::new(9);
    let packets = sender.send_frame(true, false, 55, &data).unwrap();
    assert_eq!(packets.len(), 4);

    let mut receiver = VideoReceiver::new(9);
    for (index, bytes) in packets.iter().enumerate() {
        if index == 1 {
            continue;
        }
        let datagram = decode_datagram(bytes).unwrap();
        let events = receiver.receive(&datagram, 0).unwrap();
        assert!(!events
            .iter()
            .any(|event| matches!(event, ReassemblyEvent::Frame(_))));
    }

    let polled = receiver.poll(25).unwrap();
    let nack = polled
        .iter()
        .find_map(|event| match event {
            ReassemblyEvent::Nack(nack) => Some(nack.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        nack,
        Nack {
            frame_id: 0,
            indices: vec![1]
        }
    );
    let nack_packet = decode_datagram(&encode_nack_datagram(9, &nack).unwrap()).unwrap();
    let decoded_nack = decode_nack_datagram(&nack_packet).unwrap();
    let repairs = sender.retransmit(&decoded_nack).unwrap();
    assert_eq!(repairs, vec![packets[1].clone()]);

    let events = receiver
        .receive(&decode_datagram(&repairs[0]).unwrap(), 26)
        .unwrap();
    let frames: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            ReassemblyEvent::Frame(frame) => Some(frame),
            _ => None,
        })
        .collect();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].id, 0);
    assert_eq!(&*frames[0].data, data.as_slice());
}

#[test]
fn whole_frame_nack_and_history_expiry_are_explicit() {
    use hive_video::{Nack, VideoSender};

    let mut sender = VideoSender::new(3);
    let first = sender.send_frame(true, false, 0, b"first").unwrap();
    assert_eq!(
        sender
            .retransmit(&Nack {
                frame_id: 0,
                indices: vec![]
            })
            .unwrap(),
        first
    );
    for _ in 0..32 {
        sender.send_frame(false, false, 0, b"next").unwrap();
    }
    assert!(sender
        .retransmit(&Nack {
            frame_id: 0,
            indices: vec![]
        })
        .unwrap()
        .is_empty());
}

#[test]
fn frame_end_heartbeat_nacks_a_lost_tail_fragment_immediately() {
    let data = payload(4200);
    let datagrams = fragment_frame(7, 11, true, false, 0, &data).unwrap();
    let heartbeat =
        decode_datagram(&hive_video::encode_heartbeat_datagram(7, 11).unwrap()).unwrap();
    let mut receiver = hive_video::VideoReceiver::new(7);
    for datagram in datagrams.iter().take(datagrams.len() - 1) {
        let datagram = decode_datagram(datagram).unwrap();
        assert!(receiver.receive(&datagram, 0).unwrap().is_empty());
    }
    let events = receiver.receive(&heartbeat, 5).unwrap();
    assert_eq!(
        events,
        vec![ReassemblyEvent::Nack(hive_video::Nack {
            frame_id: 11,
            indices: vec![(datagrams.len() - 1) as u16],
        })]
    );
}

#[test]
fn stalled_frame_requests_a_fresh_keyframe_instead_of_freezing() {
    let data = payload(2800);
    let datagrams = fragment_frame(3, 20, true, false, 0, &data).unwrap();
    let mut receiver = hive_video::VideoReceiver::new(3);
    for datagram in datagrams.iter().take(2) {
        let datagram = decode_datagram(datagram).unwrap();
        assert!(receiver.receive(&datagram, 10).unwrap().is_empty());
    }
    let events = receiver.poll(200).unwrap();
    assert_eq!(events, vec![ReassemblyEvent::NeedKeyframe]);

    let key = fragment_frame(3, 21, true, false, 0, b"fresh key").unwrap();
    let events = receiver
        .receive(&decode_datagram(&key[0]).unwrap(), 210)
        .unwrap();
    assert!(matches!(
        events.as_slice(),
        [ReassemblyEvent::Frame(frame)] if frame.id == 21 && &*frame.data == b"fresh key"
    ));
}

#[test]
fn large_nacks_are_split_into_bounded_datagrams() {
    let nack = Nack {
        frame_id: 42,
        indices: (0..600).collect(),
    };
    let datagrams = encode_nack_datagrams(5, &nack).unwrap();
    assert_eq!(datagrams.len(), 3);
    let mut joined = Vec::new();
    for datagram in &datagrams {
        assert!(
            datagram.len() < 2048,
            "each chunk must fit the UDP receive buffer"
        );
        let decoded = decode_nack_datagram(&decode_datagram(datagram).unwrap()).unwrap();
        assert!(decoded.indices.len() <= 256);
        joined.extend(decoded.indices);
    }
    assert_eq!(joined, nack.indices);
}
