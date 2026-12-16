//! Wire contracts for one synthetic camera. No sockets, files, secrets or decoder.
#![allow(clippy::expect_used)]
use corvette_config::{CorvetteConfig, import_frigate_yaml};
use corvette_domain::{HardwareTier, StreamRole};
use corvette_media::{FragmentSample, build_media_fragment, parse_top_level_boxes};
use proptest::{prelude::*, test_runner::RngSeed};
use retina::rtp::PacketHeader;
use rtsp_types::{Message, Method, ParseError, headers};

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64, rng_seed: RngSeed::Fixed(0xC015_0009),
        failure_persistence: None, ..ProptestConfig::default()
    })]

    // @REQ-SEC-009
    #[test]
    fn parser_contract_camera_role_and_url_survive_both_yaml_paths(index in any::<u16>()) {
        let name = format!("cam_{index}");
        let url = format!("rtsp://192.0.2.1/{name}");
        let yaml = format!("cameras:\n  {name}:\n    ffmpeg:\n      inputs:\n        - path: {url}\n          roles: [record]\n");
        let native = CorvetteConfig::from_yaml_str(&yaml).expect("native");
        let imported = import_frigate_yaml(&yaml, HardwareTier::Balanced).expect("import");
        for config in [native, imported.config] {
            prop_assert_eq!(config.cameras.len(), 1);
            let streams = &config.cameras[&name].streams;
            prop_assert_eq!(streams.len(), 1);
            prop_assert_eq!(streams[0].url.expose_unredacted(), url.as_str());
            prop_assert_eq!(&streams[0].roles, &[StreamRole::Record]);
        }
    }

    // @REQ-SEC-009
    #[test]
    fn parser_contract_rtsp_consumes_one_request(sequence in 1..=65_535u16) {
        let number = sequence.to_string();
        let request = format!("OPTIONS * RTSP/1.0\r\nCSeq: {number}\r\n\r\n");
        let pair = request.repeat(2);
        let (message, consumed) = Message::<Vec<u8>>::parse(pair.as_bytes()).expect("OPTIONS");
        prop_assert_eq!(consumed, request.len());
        let Message::Request(req) = message else { panic!("expected request") };
        prop_assert_eq!(req.method(), &Method::Options);
        prop_assert_eq!(req.header(&headers::CSEQ).expect("sequence").as_str(), number.as_str());
    }

    // @REQ-SEC-009
    #[test]
    fn parser_contract_rtp_payload_survives_fragment(sequence in any::<u16>(), clock in any::<u32>(), size in 1..=1200usize) {
        let mut wire = vec![0x80, 0xe0];
        wire.extend(sequence.to_be_bytes());
        wire.extend(clock.to_be_bytes());
        wire.extend(42_u32.to_be_bytes());
        let payload = vec![0x65; size];
        wire.extend_from_slice(&payload);
        let (header, range) = PacketHeader::validate(wire.as_slice()).expect("RTP");
        prop_assert_eq!(header.sequence_number(), sequence);
        prop_assert_eq!(header.timestamp(), clock);
        prop_assert_eq!(range.clone(), 12..wire.len() as u16);
        let sample = FragmentSample {
            duration: 3000,
            is_keyframe: true,
            payload: wire[usize::from(range.start)..usize::from(range.end)].to_vec().into(),
        };
        let bytes = build_media_fragment(1, 1, u64::from(header.timestamp()), &[sample]).expect("fragment");
        let boxes = parse_top_level_boxes(&bytes).expect("boxes");
        prop_assert_eq!(boxes.len(), 2);
        prop_assert_eq!(boxes[0], (*b"moof",bytes.len() - size - 8));
        prop_assert_eq!(boxes[1], (*b"mdat",size + 8));
        prop_assert_eq!(&bytes[boxes[0].1 + 8..], payload.as_slice());
    }
}

// @REQ-SEC-009
#[test]
fn parser_contract_incomplete_headers_do_not_produce_messages() {
    assert!(matches!(
        Message::<Vec<u8>>::parse(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n"),
        Err(ParseError::Incomplete(_))
    ));
    assert!(PacketHeader::validate(&[0x80; 11][..]).is_err());
    assert!(parse_top_level_boxes(b"\x00\x00\x00\x09mdat").is_err());
}
