use std::time::{Duration, Instant};

use cambus_proto::{
    compute_sas_pin, decode_control_frame, encode_control_frame, sanitize_display_name,
    CameraCapability, CameraPropId, CodecFormat, ControlMsg, Direction, DiscoveryBeacon,
    FecDecoder, FecEncoder, FecProfile, FrameReassembler, MediaCipher, NodeIdentity, NodeRole,
    NoiseHandshake, PairingMsg, ProtoError, ReassembleOutcome, ReplayWindow, RtmHeader,
    SessionMediaKeys, StreamFormat, TelemetryStats, DISCOVERY_MAGIC, FLAG_CONFIG_CHANGE,
    FLAG_FEC_PARITY, FLAG_KEYFRAME, MAX_ASSEMBLED_FRAME_BYTES, MAX_CONTROL_FRAME_BYTES,
    MAX_DATA_SHARDS, MAX_DISPLAY_NAME_BYTES, MAX_FEC_SHARDS, MAX_SHARD_PAYLOAD_BYTES,
    RTM_HEADER_BYTES, RTM_VERSION,
};
use zeroize::{Zeroize, ZeroizeOnDrop};

#[test]
fn rtm_header_roundtrip_is_28_bytes() {
    let hdr = RtmHeader {
        version: RTM_VERSION,
        flags: FLAG_KEYFRAME | FLAG_CONFIG_CHANGE,
        codec: CodecFormat::H264AnnexB,
        frame_id: 42_000,
        slice_idx: 3,
        data_count: 10,
        fec_count: 4,
        width: 1920,
        height: 1080,
        reserved: 517,
        pts_us: 987_654_321_012,
    };
    let raw = hdr.encode();
    assert_eq!(raw.len(), RTM_HEADER_BYTES);
    let decoded = RtmHeader::decode(&raw).unwrap();
    assert_eq!(hdr, decoded);
    assert!(decoded.is_keyframe());
    assert!(decoded.is_config_change());
    assert!(!decoded.is_fec_parity());
    assert_eq!(decoded.total_shards(), 14);
}

#[test]
fn fec_recovers_burst_and_tail_drops_byte_exact() {
    // 13,517 bytes -> 13 shards (last shard = 77 bytes, non-multiple of 1120)
    let payload: Vec<u8> = (0..13_517).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
    let encoded = FecEncoder::encode_frame(&payload, FecProfile::LossyWifi).unwrap();
    assert_eq!(encoded.data_count, 13);
    assert!(encoded.fec_count >= 6);
    assert_eq!(encoded.last_shard_len, 77);

    // Drop a 3-packet burst including the final data shard (indices 10, 11, 12) + shard 2!
    let total = encoded.data_count as usize + encoded.fec_count as usize;
    let mut rx: Vec<Option<Vec<u8>>> = Vec::with_capacity(total);
    for (i, d) in encoded.data_shards.iter().enumerate() {
        if i == 2 || (10..=12).contains(&i) {
            rx.push(None);
        } else {
            rx.push(Some(d.clone()));
        }
    }
    for p in &encoded.parity_shards {
        rx.push(Some(p.clone()));
    }

    assert!(FecDecoder::can_reconstruct(
        encoded.data_count,
        encoded.fec_count,
        &rx
    ));
    let (recovered, used_fec) = FecDecoder::reconstruct_frame(
        encoded.data_count,
        encoded.fec_count,
        encoded.last_shard_len,
        &rx,
    )
    .unwrap();
    assert!(used_fec);
    assert_eq!(recovered, payload);
}

#[test]
fn fec_single_xor_parity_and_large_multiblock_frame() {
    // Single-parity XOR path
    let small: Vec<u8> = (0..3500).map(|i| (i ^ 0x5A) as u8).collect();
    let enc_xor =
        FecEncoder::encode_frame(&small, FecProfile::Custom { group_k: 10, parity_p: 1 }).unwrap();
    assert_eq!(enc_xor.fec_count, 1);
    let mut rx_xor: Vec<Option<Vec<u8>>> = enc_xor.data_shards.iter().cloned().map(Some).collect();
    rx_xor[1] = None;
    rx_xor.push(Some(enc_xor.parity_shards[0].clone()));
    let (dec_xor, used) = FecDecoder::reconstruct_frame(
        enc_xor.data_count,
        enc_xor.fec_count,
        enc_xor.last_shard_len,
        &rx_xor,
    )
    .unwrap();
    assert!(used);
    assert_eq!(dec_xor, small);

    // Large frame (>128 shards => >143 KB, spans 2 RS blocks)
    let large: Vec<u8> = (0..160_000).map(|i| ((i * 13) & 0xFF) as u8).collect();
    let enc_big = FecEncoder::encode_frame(&large, FecProfile::NormalWifi).unwrap();
    assert!(enc_big.data_count > 128);
    let mut rx_big: Vec<Option<Vec<u8>>> = enc_big.data_shards.iter().cloned().map(Some).collect();
    // Drop 2 shards in block 0 and 2 shards in block 1
    rx_big[5] = None;
    rx_big[6] = None;
    rx_big[135] = None;
    rx_big[140] = None;
    for p in &enc_big.parity_shards {
        rx_big.push(Some(p.clone()));
    }
    let (dec_big, used_big) = FecDecoder::reconstruct_frame(
        enc_big.data_count,
        enc_big.fec_count,
        enc_big.last_shard_len,
        &rx_big,
    )
    .unwrap();
    assert!(used_big);
    assert_eq!(dec_big, large);
}

#[test]
fn noise_ik_aead_aad_and_replay_window() {
    let client = NodeIdentity::generate();
    let server = NodeIdentity::generate();

    let mut init = NoiseHandshake::new_initiator(&client.x25519_secret, &server.x25519_public).unwrap();
    let mut resp = NoiseHandshake::new_responder(&server.x25519_secret).unwrap();

    let mut m1 = [0u8; 256];
    let mut m2 = [0u8; 256];
    let mut payload_out = [0u8; 256];

    let n1 = init.write_message(b"hello-server", &mut m1).unwrap();
    let r1 = resp.read_message(&m1[..n1], &mut payload_out).unwrap();
    assert_eq!(&payload_out[..r1], b"hello-server");
    assert_eq!(resp.remote_static_pub(), Some(client.x25519_public));

    let n2 = resp.write_message(b"hello-client", &mut m2).unwrap();
    let r2 = init.read_message(&m2[..n2], &mut payload_out).unwrap();
    assert_eq!(&payload_out[..r2], b"hello-client");

    assert!(init.is_finished());
    assert!(resp.is_finished());

    let (mut c_chan, c_keys, c_hash) = init.into_transport().unwrap();
    let (mut s_chan, s_keys, s_hash) = resp.into_transport().unwrap();
    assert_eq!(c_hash, s_hash);
    assert_eq!(c_keys, s_keys);
    assert_eq!(compute_sas_pin(&c_hash).len(), 6);
    assert_eq!(compute_sas_pin(&c_hash), compute_sas_pin(&s_hash));

    // Encrypted TCP control channel roundtrip
    let ct_ctrl = c_chan.encrypt(b"CMD_WAKE").unwrap();
    let pt_ctrl = s_chan.decrypt(&ct_ctrl).unwrap();
    assert_eq!(pt_ctrl, b"CMD_WAKE");

    // UDP AEAD with 28-byte AAD header protection
    let c_media = MediaCipher::from_session_keys(&c_keys, Direction::ClientToServer);
    let s_media = MediaCipher::from_session_keys(&s_keys, Direction::ClientToServer);

    let hdr = RtmHeader {
        version: RTM_VERSION,
        flags: FLAG_KEYFRAME,
        codec: CodecFormat::H264AnnexB,
        frame_id: 100,
        slice_idx: 0,
        data_count: 1,
        fec_count: 0,
        width: 1280,
        height: 720,
        reserved: 5,
        pts_us: 12345,
    };
    let mut pkt = c_media.encrypt_packet(&hdr, b"nalu0").unwrap();
    let (dec_hdr, dec_pt) = s_media.decrypt_packet(&pkt).unwrap();
    assert_eq!(dec_hdr, hdr);
    assert_eq!(dec_pt, b"nalu0");

    // Tamper header (AAD) -> must reject before touching payload
    let mut tampered_hdr = pkt.clone();
    tampered_hdr[7] ^= 0x01; // mutate frame_id
    assert!(matches!(
        s_media.decrypt_packet(&tampered_hdr),
        Err(ProtoError::CryptoAuthFailed)
    ));

    // Tamper ciphertext
    let last = pkt.len() - 1;
    pkt[last] ^= 0x80;
    assert!(matches!(
        s_media.decrypt_packet(&pkt),
        Err(ProtoError::CryptoAuthFailed)
    ));

    // Replay window checks
    let mut rw = ReplayWindow::default();
    rw.accept(100, 0).unwrap();
    assert!(matches!(
        rw.accept(100, 0),
        Err(ProtoError::ReplayRejected {
            frame_id: 100,
            slice_idx: 0
        })
    ));
    rw.mark_frame_completed(100);
    assert!(matches!(
        rw.accept(35, 0), // 35 + 64 < 100
        Err(ProtoError::ReplayRejected {
            frame_id: 35,
            slice_idx: 0
        })
    ));
}

#[test]
fn reassembler_1_frame_eviction_and_grace_window() {
    let mut reasm = FrameReassembler::new(Duration::from_millis(4));
    let t0 = Instant::now();

    // Frame 10 has 2 data shards + 1 parity; only shard 0 arrives
    let h10_0 = RtmHeader {
        version: RTM_VERSION,
        flags: 0,
        codec: CodecFormat::H264AnnexB,
        frame_id: 10,
        slice_idx: 0,
        data_count: 2,
        fec_count: 1,
        width: 1280,
        height: 720,
        reserved: 10,
        pts_us: 1000,
    };
    assert_eq!(
        reasm.push_shard(&h10_0, vec![1u8; MAX_SHARD_PAYLOAD_BYTES], t0).unwrap(),
        ReassembleOutcome::Pending
    );

    // Frame 11 arrives at t0 + 1ms; shard 0 arrives -> stored in `latest`, in_flight <= 2
    let h11_0 = RtmHeader {
        frame_id: 11,
        slice_idx: 0,
        data_count: 2,
        fec_count: 0,
        reserved: 5,
        pts_us: 2000,
        ..h10_0
    };
    assert_eq!(
        reasm
            .push_shard(&h11_0, vec![2u8; MAX_SHARD_PAYLOAD_BYTES], t0 + Duration::from_millis(1))
            .unwrap(),
        ReassembleOutcome::Pending
    );
    assert_eq!(reasm.in_flight_count(), 2);

    // Frame 11 shard 1 arrives at t0 + 2ms -> `latest` completes, evicting incomplete Frame 10!
    let h11_1 = RtmHeader {
        slice_idx: 1,
        ..h11_0
    };
    let out = reasm
        .push_shard(&h11_1, vec![3u8; 5], t0 + Duration::from_millis(2))
        .unwrap();
    match out {
        ReassembleOutcome::FrameReady {
            frame,
            evicted_incomplete,
        } => {
            assert_eq!(frame.frame_id, 11);
            assert_eq!(evicted_incomplete, Some(10));
            assert_eq!(frame.data.len(), MAX_SHARD_PAYLOAD_BYTES + 5);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    assert_eq!(reasm.in_flight_count(), 0);

    // Late shard for frame 10 must be dropped immediately
    let h10_1 = RtmHeader {
        slice_idx: 1,
        flags: FLAG_FEC_PARITY,
        ..h10_0
    };
    // Make slice_idx 2 parity valid
    let h10_2 = RtmHeader {
        slice_idx: 2,
        ..h10_1
    };
    assert_eq!(
        reasm
            .push_shard(&h10_2, vec![9u8; 10], t0 + Duration::from_millis(3))
            .unwrap(),
        ReassembleOutcome::DroppedLate
    );

    // Test 4ms grace timeout eviction
    let h12_0 = RtmHeader {
        frame_id: 12,
        ..h11_0
    };
    let h13_0 = RtmHeader {
        frame_id: 13,
        ..h11_0
    };
    reasm
        .push_shard(&h12_0, vec![4u8; MAX_SHARD_PAYLOAD_BYTES], t0 + Duration::from_millis(10))
        .unwrap();
    reasm
        .push_shard(&h13_0, vec![5u8; MAX_SHARD_PAYLOAD_BYTES], t0 + Duration::from_millis(11))
        .unwrap();
    assert_eq!(
        reasm.poll_expired(t0 + Duration::from_millis(14)),
        None
    );
    assert_eq!(
        reasm.poll_expired(t0 + Duration::from_millis(15)),
        Some(12)
    );
}

#[test]
fn control_msg_and_beacon_roundtrip() {
    let id = NodeIdentity::generate();
    let mut beacon = DiscoveryBeacon {
        magic: DISCOVERY_MAGIC,
        device_id: id.device_id,
        display_name: "Client-Cam".to_string(),
        ed25519_pub_prefix: id.ed25519_public()[..8].try_into().unwrap(),
        x25519_pub: id.x25519_public,
        control_port: 47771,
        media_port: 47772,
        role: NodeRole::Client,
        signature: Vec::new(),
    };
    beacon.signature = id.sign(&beacon.signable_bytes()).to_vec();
    let sig: [u8; 64] = beacon.signature.clone().try_into().unwrap();
    assert!(NodeIdentity::verify(
        &id.ed25519_public(),
        &beacon.signable_bytes(),
        &sig
    ));

    let msgs = vec![
        ControlMsg::Pairing(PairingMsg::Request {
            device_id: id.device_id,
            display_name: "Server".into(),
            ed25519_pub: id.ed25519_public(),
            x25519_pub: id.x25519_public,
        }),
        ControlMsg::Caps(vec![CameraCapability {
            width: 1280,
            height: 720,
            fps_num: 30,
            fps_den: 1,
            fourcc: 0x3231564E,
        }]),
        ControlMsg::Wake(StreamFormat {
            width: 1280,
            height: 720,
            fps_num: 30,
            fps_den: 1,
            fourcc: 0x3231564E,
        }),
        ControlMsg::Sleep,
        ControlMsg::SetFormat(StreamFormat {
            width: 1920,
            height: 1080,
            fps_num: 30,
            fps_den: 1,
            fourcc: 0x3231564E,
        }),
        ControlMsg::Pli { frame_id: 77 },
        ControlMsg::PropGet {
            prop: CameraPropId::Brightness,
        },
        ControlMsg::PropSet {
            prop: CameraPropId::LowLightComp,
            value: 0,
            auto_flag: false,
        },
        ControlMsg::Telemetry(TelemetryStats {
            pkt_loss_pct: 0.5,
            rtt_ms: 4.2,
            jitter_ms: 0.8,
            fec_recovered_pct: 100.0,
            rx_fps: 30.0,
            bitrate_kbps: 4500,
        }),
        ControlMsg::Kill {
            reason: "panic hotkey".into(),
        },
    ];

    let mut wire = Vec::new();
    for m in &msgs {
        wire.extend_from_slice(&encode_control_frame(m).unwrap());
    }
    let mut offset = 0;
    for expected in &msgs {
        let (decoded, used) = decode_control_frame(&wire[offset..]).unwrap();
        assert_eq!(&decoded, expected);
        offset += used;
    }
    assert_eq!(offset, wire.len());
}

#[test]
fn dos_bounds_and_crafted_oversized_headers_rejected() {
    let base = RtmHeader {
        version: RTM_VERSION,
        flags: FLAG_KEYFRAME,
        codec: CodecFormat::H264AnnexB,
        frame_id: 1,
        slice_idx: 0,
        data_count: 10,
        fec_count: 2,
        width: 1280,
        height: 720,
        reserved: 100,
        pts_us: 1000,
    };

    // 1) data_count > 8192
    let too_many_data = RtmHeader {
        data_count: MAX_DATA_SHARDS + 1,
        ..base
    };
    assert!(matches!(
        RtmHeader::decode(&too_many_data.encode()),
        Err(ProtoError::InvalidShardGeometry { .. })
    ));

    // 2) fec_count > 2048
    let too_many_fec = RtmHeader {
        fec_count: MAX_FEC_SHARDS + 1,
        ..base
    };
    assert!(matches!(
        RtmHeader::decode(&too_many_fec.encode()),
        Err(ProtoError::InvalidShardGeometry { .. })
    ));

    // 3) Total assembled frame > 8 MiB (7490 * 1120 = 8,388,800 > 8,388,608)
    let over_8mib = RtmHeader {
        data_count: 7490,
        fec_count: 0,
        reserved: 0,
        ..base
    };
    assert!(matches!(
        RtmHeader::decode(&over_8mib.encode()),
        Err(ProtoError::FrameTooLarge(_))
    ));

    // 4) Width/height out of 16..=4096 and odd dimensions for RawNv12
    for &(w, h, codec) in &[
        (8u16, 720u16, CodecFormat::H264AnnexB),
        (4098, 720, CodecFormat::H264AnnexB),
        (1280, 12, CodecFormat::RawNv12),
        (1281, 720, CodecFormat::RawNv12),
        (1280, 721, CodecFormat::RawNv12),
    ] {
        let bad_dim = RtmHeader {
            width: w,
            height: h,
            codec,
            ..base
        };
        assert!(matches!(
            RtmHeader::decode(&bad_dim.encode()),
            Err(ProtoError::InvalidDimensions { .. })
        ));
    }

    // 5) Reassembler rejects oversized header BEFORE allocating shard vectors
    let mut reasm = FrameReassembler::default();
    assert!(matches!(
        reasm.push_shard(&over_8mib, vec![0u8; 16], Instant::now()),
        Err(ProtoError::FrameTooLarge(_))
    ));
    assert_eq!(reasm.in_flight_count(), 0);

    // 6) Oversized FEC encode (> 8 MiB) rejected before shard allocation
    let big = vec![0u8; MAX_ASSEMBLED_FRAME_BYTES + 1];
    assert!(matches!(
        FecEncoder::encode_frame(&big, FecProfile::GbE),
        Err(ProtoError::FrameTooLarge(_))
    ));

    // 7) Oversized control frame (> 64 KiB) rejected before allocation
    let mut huge_len = ((MAX_CONTROL_FRAME_BYTES as u32) + 1).to_be_bytes().to_vec();
    huge_len.extend_from_slice(&[0u8; 16]);
    assert!(matches!(
        decode_control_frame(&huge_len),
        Err(ProtoError::Serialization(_))
    ));

    // 8) Deterministic header fuzz across 1000 pseudo-random 28-byte headers
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    for _ in 0..1000 {
        let mut raw = [0u8; RTM_HEADER_BYTES];
        for b in &mut raw {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *b = (seed & 0xFF) as u8;
        }
        raw[0] = 0xCB;
        raw[1] = 0x52;
        raw[2] = (RTM_VERSION << 4) | (raw[2] & 0x0F);
        raw[3] = (raw[3] % 3) + 1;
        if let Ok(parsed) = RtmHeader::decode(&raw) {
            assert!(parsed.data_count >= 1 && parsed.data_count <= MAX_DATA_SHARDS);
            assert!(parsed.fec_count <= MAX_FEC_SHARDS);
            assert!((16..=4096).contains(&parsed.width));
            assert!((16..=4096).contains(&parsed.height));
        }
    }
}

#[test]
fn nonce_uniqueness_exhaustion_and_zeroize() {
    fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
    assert_zeroize_on_drop::<NodeIdentity>();
    assert_zeroize_on_drop::<SessionMediaKeys>();
    assert_zeroize_on_drop::<MediaCipher>();
    assert_zeroize_on_drop::<NoiseHandshake>();

    let mut keys_a = SessionMediaKeys::derive_from_secret(&[0x11u8; 32], 0);
    let keys_b = SessionMediaKeys::derive_from_secret(&[0x22u8; 32], 0);
    let keys_rot = keys_a.rotate();
    assert_ne!(keys_a.session_salt, keys_b.session_salt);
    assert_ne!(keys_a.session_salt, keys_rot.session_salt);

    let cipher_a =
        MediaCipher::from_session_keys(&keys_a, Direction::ClientToServer).with_max_frame_id(10);
    let cipher_b = MediaCipher::from_session_keys(&keys_b, Direction::ClientToServer);
    assert_ne!(
        cipher_a.derive_nonce_bytes(1, 0),
        cipher_b.derive_nonce_bytes(1, 0)
    );

    let mut hdr = RtmHeader {
        version: RTM_VERSION,
        flags: FLAG_KEYFRAME,
        codec: CodecFormat::H264AnnexB,
        frame_id: 5,
        slice_idx: 0,
        data_count: 1,
        fec_count: 0,
        width: 1280,
        height: 720,
        reserved: 4,
        pts_us: 100,
    };
    cipher_a.encrypt_packet(&hdr, b"test").unwrap();

    // Duplicate (frame_id, slice_idx) on TX must fail with NonceExhausted
    assert!(matches!(
        cipher_a.encrypt_packet(&hdr, b"test"),
        Err(ProtoError::NonceExhausted)
    ));

    // Regressing frame_id on TX must fail with NonceExhausted
    hdr.frame_id = 4;
    assert!(matches!(
        cipher_a.encrypt_packet(&hdr, b"test"),
        Err(ProtoError::NonceExhausted)
    ));

    // Reaching max_frame_id cap must fail with NonceExhausted
    hdr.frame_id = 10;
    assert!(matches!(
        cipher_a.encrypt_packet(&hdr, b"test"),
        Err(ProtoError::NonceExhausted)
    ));

    // Explicit zeroize clears secret material
    keys_a.zeroize();
    assert_eq!(keys_a.client_to_server_key, [0u8; 32]);
    assert_eq!(keys_a.server_to_client_key, [0u8; 32]);
    assert_eq!(keys_a.session_salt, [0u8; 4]);
}

#[test]
fn beacon_and_pairing_display_name_sanitized() {
    let dirty = "  \x1b[31mEvil\x1b[0m\r\n\tCam\u{202E}Host\0" .to_string() + &"A".repeat(100);
    let clean = sanitize_display_name(&dirty);
    assert!(!clean.contains('\x1b'));
    assert!(!clean.contains('\n'));
    assert!(!clean.contains('\0'));
    assert!(!clean.contains('\u{202E}'));
    assert!(clean.starts_with("EvilCamHostA"));
    assert!(clean.len() <= MAX_DISPLAY_NAME_BYTES);

    let id = NodeIdentity::generate();
    let raw_beacon = DiscoveryBeacon {
        magic: DISCOVERY_MAGIC,
        device_id: id.device_id,
        display_name: "\x1b[32mLaptop\x07\n_Host".into(),
        ed25519_pub_prefix: [1; 8],
        x25519_pub: id.x25519_public,
        control_port: 47771,
        media_port: 47772,
        role: NodeRole::Client,
        signature: vec![],
    };
    let json = serde_json::to_vec(&raw_beacon).unwrap();
    let decoded: DiscoveryBeacon = serde_json::from_slice(&json).unwrap();
    assert_eq!(decoded.display_name, "Laptop_Host");

    let dirty_ctrl = ControlMsg::Pairing(PairingMsg::Request {
        device_id: id.device_id,
        display_name: "\x1b[1mAttacker\r\nFakeLog".into(),
        ed25519_pub: id.ed25519_public(),
        x25519_pub: id.x25519_public,
    });
    let frame = encode_control_frame(&dirty_ctrl).unwrap();
    let (decoded_ctrl, _) = decode_control_frame(&frame).unwrap();
    match decoded_ctrl {
        ControlMsg::Pairing(PairingMsg::Request { display_name, .. }) => {
            assert_eq!(display_name, "AttackerFakeLog");
        }
        other => panic!("unexpected msg: {other:?}"),
    }
}
