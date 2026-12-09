use cambus_media::capture::{enumerate_capture_devices, yuy2_to_nv12_cpu_fallback};
use cambus_media::d3d11::compute_center_crop_rect;
use cambus_media::{
    classify_hresult_code, contains_idr_nal, contains_sps_pps, destride_nv12,
    destride_nv12_cropped_into, ensure_sps_pps_on_idr, generate_synthetic_nv12, nv12_mae,
    select_best_capability, validate_annex_b_access_unit, CameraCapability, CameraControlProp,
    CaptureSubtype, D3d11Context, D3d11VideoConverter, H264Decoder, H264DecoderConfig,
    H264Encoder, H264EncoderConfig, MediaError, MfRuntimeGuard, Nv12Frame, PropertyKind,
    RateControlMode, StagingNv12Ring, VideoProcAmpProp, Yuy2Frame, MAX_ANNEX_B_AU_BYTES,
    SW_FALLBACK_BITRATE_BPS, SW_FALLBACK_MAX_HEIGHT, SW_FALLBACK_MAX_WIDTH,
};
use cambus_shm::{ShmMappingNames, ShmReader, ShmWriter, CAMBUS_FOURCC_NV12};

fn cap(w: u32, h: u32, fps: u32, subtype: CaptureSubtype) -> CameraCapability {
    CameraCapability {
        width: w,
        height: h,
        fps_num: fps,
        fps_den: 1,
        fps: fps as f32,
        subtype,
        subtype_guid: [0u8; 16],
    }
}

#[test]
fn destride_nv12_fast_and_padded_paths() {
    let w = 64u32;
    let h = 32u32;
    let frame = generate_synthetic_nv12(w, h, 3, 1000);

    // 1) Fast path: RowPitch == width
    let tight = destride_nv12(&frame.data, w as usize, w, h).expect("fast path destride");
    assert_eq!(tight, frame.data);

    // 2) Padded stride path: RowPitch = 128 > width = 64, sentinel 0xAA in padding
    let pitch = 128usize;
    let total_rows = (h as usize) * 3 / 2;
    let mut strided = vec![0xAAu8; pitch * total_rows];
    for y in 0..(h as usize) {
        strided[y * pitch..y * pitch + w as usize]
            .copy_from_slice(&frame.y_plane()[y * w as usize..(y + 1) * w as usize]);
    }
    let uv_base = (h as usize) * pitch;
    for y in 0..(h as usize / 2) {
        strided[uv_base + y * pitch..uv_base + y * pitch + w as usize]
            .copy_from_slice(&frame.uv_plane()[y * w as usize..(y + 1) * w as usize]);
    }

    let unstrided = destride_nv12(&strided, pitch, w, h).expect("padded destride");
    assert_eq!(unstrided.len(), Nv12Frame::expected_bytes(w, h));
    assert_eq!(unstrided, frame.data);

    // 3) Coded height alignment path (e.g., 1088 coded rows -> 1080 active rows, padded pitch)
    let coded_h = 48u32;
    let mut coded_strided = vec![0x55u8; pitch * (coded_h as usize * 3 / 2)];
    for y in 0..(h as usize) {
        coded_strided[y * pitch..y * pitch + w as usize]
            .copy_from_slice(&frame.y_plane()[y * w as usize..(y + 1) * w as usize]);
    }
    let coded_uv_base = (coded_h as usize) * pitch;
    for y in 0..(h as usize / 2) {
        coded_strided[coded_uv_base + y * pitch..coded_uv_base + y * pitch + w as usize]
            .copy_from_slice(&frame.uv_plane()[y * w as usize..(y + 1) * w as usize]);
    }
    let mut cropped = Vec::new();
    destride_nv12_cropped_into(&coded_strided, pitch, coded_h, w, h, &mut cropped)
        .expect("coded cropped destride");
    assert_eq!(cropped, frame.data);
}

#[test]
fn select_best_capability_priority_order() {
    let caps = vec![
        cap(1280, 720, 30, CaptureSubtype::Yuy2),
        cap(1280, 720, 30, CaptureSubtype::Mjpg),
        cap(1280, 720, 30, CaptureSubtype::Nv12),
        cap(1920, 1080, 15, CaptureSubtype::Yuy2),
        cap(1920, 1080, 30, CaptureSubtype::Mjpg),
    ];

    let c720 = select_best_capability(&caps, 1280, 720, 30).unwrap();
    assert_eq!(c720.subtype, CaptureSubtype::Nv12);

    // USB 2.0 1080p: MJPG@30 must beat YUY2@15
    let c1080 = select_best_capability(&caps, 1920, 1080, 30).unwrap();
    assert_eq!(c1080.subtype, CaptureSubtype::Mjpg);
    assert_eq!(c1080.fps_num, 30);

    // Closest resolution fallback
    let c480 = select_best_capability(&caps, 640, 480, 30).unwrap();
    assert_eq!((c480.width, c480.height), (1280, 720));
}

#[test]
fn center_crop_rect_preserves_aspect_ratio() {
    let r = compute_center_crop_rect(1280, 720, 640, 480);
    assert_eq!((r.left, r.top, r.right, r.bottom), (160, 0, 1120, 720));

    let r2 = compute_center_crop_rect(640, 480, 1280, 720);
    assert_eq!((r2.left, r2.top, r2.right, r2.bottom), (0, 60, 640, 420));
}

#[test]
fn annex_b_sps_pps_idr_helpers() {
    let sps_pps = vec![
        0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS
        0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
    ];
    let bare_idr = vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21];
    assert!(contains_idr_nal(&bare_idr));
    assert!(!contains_sps_pps(&bare_idr));

    let patched = ensure_sps_pps_on_idr(bare_idr, Some(&sps_pps), true);
    assert!(contains_idr_nal(&patched));
    assert!(contains_sps_pps(&patched));
    assert!(patched.starts_with(&sps_pps));

    // Non-IDR should not have SPS/PPS duplicated.
    let p_frame = vec![0, 0, 0, 1, 0x41, 0x9A, 0x01];
    let untouched = ensure_sps_pps_on_idr(p_frame.clone(), Some(&sps_pps), false);
    assert_eq!(untouched, p_frame);
}

#[test]
fn property_kind_wire_and_proto_roundtrip() {
    let props = [
        PropertyKind::VideoProcAmp(VideoProcAmpProp::Brightness),
        PropertyKind::VideoProcAmp(VideoProcAmpProp::WhiteBalance),
        PropertyKind::CameraControl(CameraControlProp::Exposure),
        PropertyKind::CameraControl(CameraControlProp::AutoExposurePriority),
    ];
    for p in props {
        let (g, id) = p.to_wire_ids();
        assert_eq!(PropertyKind::from_wire_ids(g, id), Some(p));
        let proto = p.to_proto().expect("proto mapping");
        assert_eq!(PropertyKind::from_proto(proto), p);
    }
}

#[test]
fn mf_webcam_enumeration_succeeds() {
    let _mf = MfRuntimeGuard::new().expect("MfRuntimeGuard");
    let devices = enumerate_capture_devices().expect("MFEnumDeviceSources");
    for d in &devices {
        assert!(!d.friendly_name.is_empty());
        assert!(!d.symbolic_link.is_empty());
    }
}

#[test]
fn d3d11_yuy2_to_nv12_and_staging_ring_gpu() {
    let _mf = MfRuntimeGuard::new().expect("MfRuntimeGuard");
    let ctx = D3d11Context::new_default().expect("D3d11Context");
    let mut conv = D3d11VideoConverter::new(&ctx).expect("D3d11VideoConverter");
    let mut ring = StagingNv12Ring::new(&ctx, 640, 480).expect("StagingNv12Ring");

    // Solid grey-green YUY2 frame (Y=180, U=100, V=140)
    let w = 640usize;
    let h = 480usize;
    let mut yuy2_bytes = Vec::with_capacity(w * h * 2);
    for _ in 0..(w * h / 2) {
        yuy2_bytes.extend_from_slice(&[180, 100, 180, 140]);
    }
    let yuy2 = Yuy2Frame {
        width: w as u32,
        height: h as u32,
        pts_us: 33_333,
        data: yuy2_bytes,
    };

    // Sanity check CPU fallback too
    let cpu_nv12 = yuy2_to_nv12_cpu_fallback(&yuy2).expect("CPU yuy2->nv12");
    assert_eq!(cpu_nv12.data.len(), Nv12Frame::expected_bytes(640, 480));

    // GPU VideoProcessorBlt + 2-slot staging ring download across 3 frames
    for idx in 0..3u64 {
        let gpu_yuy2 = ctx.upload_yuy2(&yuy2).expect("upload_yuy2");
        let gpu_nv12 = conv.yuy2_to_nv12(&ctx, &gpu_yuy2).expect("yuy2_to_nv12");
        let downloaded = ring
            .download_nv12(&ctx, &gpu_nv12, 0, idx * 33_333)
            .expect("staging ring download");
        assert_eq!(downloaded.width, 640);
        assert_eq!(downloaded.height, 480);
        assert_eq!(downloaded.data.len(), Nv12Frame::expected_bytes(640, 480));
        // Luma should be close to 180 (allowing limited/full range color matrix tolerance)
        let avg_y: u64 = downloaded.y_plane().iter().map(|&b| b as u64).sum::<u64>()
            / downloaded.y_plane().len() as u64;
        assert!(
            (150..=210).contains(&avg_y),
            "unexpected GPU YUY2->NV12 luma average: {avg_y}"
        );
    }
}

#[test]
fn synthetic_nv12_encode_decode_destride_loopback_hw() {
    let _mf = MfRuntimeGuard::new().expect("MfRuntimeGuard");
    let ctx = D3d11Context::new_default().expect("D3d11Context");

    let enc_cfg = H264EncoderConfig {
        width: 1280,
        height: 720,
        fps: 30,
        bitrate_bps: 3_500_000,
        rate_control: RateControlMode::Cbr,
        prefer_intra_refresh: true,
        intra_refresh_frames: 12,
        gop_seconds: 2,
        force_software: false,
    };
    let mut encoder = H264Encoder::new(Some(ctx.clone()), enc_cfg).expect("H264Encoder::new");

    let dec_cfg = H264DecoderConfig {
        width: encoder.config().width,
        height: encoder.config().height,
        fps: 30,
        force_software: false,
    };
    let mut decoder = H264Decoder::new(Some(ctx), dec_cfg).expect("H264Decoder::new");

    let mut inputs = Vec::new();
    let mut decoded_frames = Vec::new();
    let mut saw_initial_idr = false;
    let mut saw_pli_idr = false;

    for i in 0..12u64 {
        if i == 6 {
            encoder.force_keyframe().expect("force_keyframe");
            encoder.set_bitrate(2_200_000).expect("set_bitrate");
        }
        let synth = generate_synthetic_nv12(
            encoder.config().width,
            encoder.config().height,
            i,
            i * 33_333,
        );
        let aus = encoder.encode_nv12(&synth).expect("encode_nv12");
        inputs.push(synth);

        for au in aus {
            if au.is_keyframe {
                assert!(
                    contains_sps_pps(&au.data),
                    "keyframe AU must include SPS+PPS"
                );
                assert!(contains_idr_nal(&au.data), "keyframe AU must include IDR");
                if i <= 2 {
                    saw_initial_idr = true;
                } else if i >= 6 {
                    saw_pli_idr = true;
                }
            }
            let out = decoder.decode(&au.data, au.pts_us).expect("decode AU");
            decoded_frames.extend(out);
        }
    }

    for au in encoder.flush().expect("encoder flush") {
        let out = decoder.decode(&au.data, au.pts_us).expect("decode flush AU");
        decoded_frames.extend(out);
    }
    decoded_frames.extend(decoder.flush(None).expect("decoder flush"));

    assert!(saw_initial_idr, "encoder did not emit initial IDR");
    assert!(saw_pli_idr, "force_keyframe() did not emit IDR");
    assert!(
        decoded_frames.len() >= 10,
        "expected >=10 decoded frames, got {}",
        decoded_frames.len()
    );

    // Check tight NV12 layout and reconstruction accuracy on matched frames.
    let min_mae = decoded_frames
        .iter()
        .enumerate()
        .filter_map(|(idx, dec)| inputs.get(idx).and_then(|inp| nv12_mae(inp, dec)))
        .fold(f64::INFINITY, f64::min);
    assert!(
        min_mae < 18.0,
        "decoded synthetic NV12 frame diverged too much (min MAE={min_mae:.2})"
    );
}

#[test]
fn software_fallback_cap_and_shm_loopback() {
    let _mf = MfRuntimeGuard::new().expect("MfRuntimeGuard");
    let ctx = D3d11Context::new_default().ok();

    // Request 1920x1080@60 with force_software=true -> must cap to 1280x720@30, 2.5 Mbps.
    let enc_cfg = H264EncoderConfig {
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_bps: 10_000_000,
        force_software: true,
        ..Default::default()
    };
    let mut encoder = H264Encoder::new(ctx.clone(), enc_cfg).expect("SW H264Encoder");
    assert!(!encoder.is_hardware());
    assert_eq!(encoder.config().width, SW_FALLBACK_MAX_WIDTH);
    assert_eq!(encoder.config().height, SW_FALLBACK_MAX_HEIGHT);
    assert_eq!(encoder.config().bitrate_bps, SW_FALLBACK_BITRATE_BPS);

    let mut decoder = H264Decoder::new(
        ctx,
        H264DecoderConfig {
            width: 1280,
            height: 720,
            fps: 30,
            force_software: true,
        },
    )
    .expect("SW H264Decoder");

    let pid = std::process::id();
    let names = ShmMappingNames {
        ring_name: format!("Local\\CamBusMediaTestRing_{pid}"),
        wake_event_name: format!("Local\\CamBusMediaTestWake_{pid}"),
        frame_event_name: format!("Local\\CamBusMediaTestFrame_{pid}"),
    };
    let mut writer =
        ShmWriter::open_or_create(&names, 4 * 1024 * 1024).expect("ShmWriter::open_or_create");
    let reader = ShmReader::open(&names).expect("ShmReader::open");

    let mut total_published = 0usize;
    for i in 0..6u64 {
        let synth = generate_synthetic_nv12(1280, 720, i, i * 33_333);
        let aus = encoder.encode_nv12(&synth).expect("SW encode");
        for au in aus {
            let n = decoder
                .decode_into_shm(&au.data, au.pts_us, &mut writer, None, au.is_keyframe)
                .expect("decode_into_shm");
            total_published += n;
        }
    }
    for au in encoder.flush().expect("SW flush") {
        total_published += decoder
            .decode_into_shm(&au.data, au.pts_us, &mut writer, None, au.is_keyframe)
            .expect("decode_into_shm flush");
    }

    assert!(total_published > 0, "expected >= 1 frame published to shm");
    let mut shm_buf = Vec::new();
    let mut last_seen = 0i32;
    let view = reader
        .read_latest_frame(&mut last_seen, &mut shm_buf)
        .expect("ShmReader::read_latest_frame")
        .expect("frame present in shm");
    assert_eq!(view.meta.width, 1280);
    assert_eq!(view.meta.height, 720);
    assert_eq!(view.meta.fourcc, CAMBUS_FOURCC_NV12);
    assert_eq!(view.meta.stride, 1280);
    assert_eq!(shm_buf.len(), Nv12Frame::expected_bytes(1280, 720));
}

#[test]
fn d3d11va_decoder_resolution_mismatch_guard() {
    let _mf = MfRuntimeGuard::new().expect("MfRuntimeGuard");
    let ctx = D3d11Context::new_default().expect("D3d11Context");

    let mut encoder = H264Encoder::new(
        Some(ctx.clone()),
        H264EncoderConfig {
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_bps: 2_500_000,
            ..Default::default()
        },
    )
    .expect("H264Encoder");
    let mut decoder = H264Decoder::new(
        Some(ctx),
        H264DecoderConfig {
            width: 1280,
            height: 720,
            fps: 30,
            force_software: false,
        },
    )
    .expect("H264Decoder");

    let mut cropped = Vec::new();
    for i in 0..5u64 {
        let synth = generate_synthetic_nv12(
            encoder.config().width,
            encoder.config().height,
            i,
            i * 33_333,
        );
        for au in encoder.encode_nv12(&synth).expect("encode") {
            cropped.extend(
                decoder
                    .decode_with_target(&au.data, au.pts_us, Some((640, 480)))
                    .expect("decode_with_target"),
            );
        }
    }
    for au in encoder.flush().expect("flush") {
        cropped.extend(
            decoder
                .decode_with_target(&au.data, au.pts_us, Some((640, 480)))
                .expect("decode_with_target flush"),
        );
    }

    assert!(!cropped.is_empty(), "expected cropped decoded frames");
    for f in &cropped {
        assert_eq!(f.width, 640);
        assert_eq!(f.height, 480);
        assert_eq!(f.data.len(), Nv12Frame::expected_bytes(640, 480));
    }
}

#[test]
fn hresult_error_classification_and_hints() {
    use windows::Win32::Foundation::E_ACCESSDENIED;
    use windows::Win32::Graphics::Dxgi::{
        DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    };
    use windows::Win32::Media::MediaFoundation::{
        MF_E_DXGI_DEVICE_NOT_INITIALIZED, MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED,
        MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED,
    };

    for hr in [
        DXGI_ERROR_DEVICE_REMOVED.0,
        DXGI_ERROR_DEVICE_HUNG.0,
        DXGI_ERROR_DEVICE_RESET.0,
        MF_E_DXGI_DEVICE_NOT_INITIALIZED.0,
    ] {
        let err = classify_hresult_code("test_gpu", hr, Some(DXGI_ERROR_DEVICE_HUNG.0))
            .expect("must classify GPU loss");
        assert!(err.is_device_lost());
        assert!(!err.is_camera_recoverable());
        assert!(err.remediation_hint().is_some());
    }

    // Even a generic E_FAIL must classify as DeviceLost when GetDeviceRemovedReason is non-zero.
    let elevated = classify_hresult_code("generic_tdr", -2147467259, Some(DXGI_ERROR_DEVICE_REMOVED.0))
        .expect("must classify elevated TDR");
    assert!(elevated.is_device_lost());

    let disc = classify_hresult_code("cam_unplug", MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED.0, None)
        .expect("must classify disconnect");
    assert!(matches!(disc, MediaError::CameraDisconnected { .. }));
    assert!(disc.is_camera_recoverable());

    let priv_err = classify_hresult_code("cam_privacy", E_ACCESSDENIED.0, None)
        .expect("must classify access denied");
    assert!(matches!(priv_err, MediaError::CameraPrivacyBlocked { .. }));
    assert!(!priv_err.is_camera_recoverable());
    assert!(priv_err
        .remediation_hint()
        .unwrap()
        .contains("Settings"));

    let preempt = classify_hresult_code("cam_preempt", MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED.0, None)
        .expect("must classify preemption");
    assert!(matches!(preempt, MediaError::CameraPreempted { .. }));
    assert!(preempt.is_camera_recoverable());
}

#[test]
fn corrupted_annex_b_input_rejected() {
    let _mf = MfRuntimeGuard::new().expect("MfRuntimeGuard");
    let ctx = D3d11Context::new_default().ok();
    let mut decoder = H264Decoder::new(
        ctx,
        H264DecoderConfig {
            width: 640,
            height: 480,
            fps: 30,
            force_software: true,
        },
    )
    .expect("H264Decoder");

    // 1) Empty
    assert!(matches!(
        validate_annex_b_access_unit(&[]),
        Err(MediaError::CorruptedBitstream(_))
    ));
    assert!(matches!(
        decoder.decode(&[], 0),
        Err(MediaError::CorruptedBitstream(_))
    ));

    // 2) Missing start codes / random garbage
    let garbage = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x12, 0x34, 0x56, 0x78];
    assert!(matches!(
        decoder.decode(&garbage, 100),
        Err(MediaError::CorruptedBitstream(_))
    ));

    // 3) Forbidden zero bit == 1 (0x85)
    let forbidden = vec![0x00, 0x00, 0x00, 0x01, 0x85, 0x88, 0x84];
    assert!(matches!(
        decoder.decode(&forbidden, 200),
        Err(MediaError::CorruptedBitstream(_))
    ));

    // 4) Illegal NAL unit type 0
    let bad_type = vec![0x00, 0x00, 0x01, 0x00, 0x11, 0x22];
    assert!(matches!(
        decoder.decode(&bad_type, 300),
        Err(MediaError::CorruptedBitstream(_))
    ));

    // 5) Oversized payload > MAX_ANNEX_B_AU_BYTES
    let mut oversized = vec![0u8; MAX_ANNEX_B_AU_BYTES + 16];
    oversized[0..5].copy_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65]);
    assert!(matches!(
        validate_annex_b_access_unit(&oversized),
        Err(MediaError::CorruptedBitstream(_))
    ));
}

#[test]
fn gpu_context_encoder_and_decoder_rebuild_paths() {
    let _mf = MfRuntimeGuard::new().expect("MfRuntimeGuard");
    let mut ctx = D3d11Context::new_default().expect("D3d11Context");
    assert!(!ctx.is_device_lost());
    let mut conv = D3d11VideoConverter::new(&ctx).expect("D3d11VideoConverter");
    let mut ring = StagingNv12Ring::new(&ctx, 1280, 720).expect("StagingNv12Ring");

    ctx.rebuild().expect("D3d11Context::rebuild");
    conv.reset(&ctx).expect("D3d11VideoConverter::reset");
    ring.reset(&ctx).expect("StagingNv12Ring::reset");

    let mut encoder = H264Encoder::new(
        Some(ctx.clone()),
        H264EncoderConfig {
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_bps: 3_000_000,
            ..Default::default()
        },
    )
    .expect("H264Encoder");
    let mut decoder = H264Decoder::new(
        Some(ctx),
        H264DecoderConfig {
            width: encoder.config().width,
            height: encoder.config().height,
            fps: 30,
            force_software: false,
        },
    )
    .expect("H264Decoder");

    // Pre-rebuild encode/decode
    for i in 0..3u64 {
        let f = generate_synthetic_nv12(encoder.config().width, encoder.config().height, i, i * 33_333);
        for au in encoder.encode_nv12(&f).expect("pre-rebuild encode") {
            let _ = decoder.decode(&au.data, au.pts_us).expect("pre-rebuild decode");
        }
    }

    // Simulate GPU TDR recovery
    encoder.rebuild(None).expect("H264Encoder::rebuild");
    decoder.rebuild(None).expect("H264Decoder::rebuild");

    let mut post_frames = Vec::new();
    let mut post_idr_seen = false;
    for i in 10..15u64 {
        let f = generate_synthetic_nv12(encoder.config().width, encoder.config().height, i, i * 33_333);
        for au in encoder.encode_nv12(&f).expect("post-rebuild encode") {
            if au.is_keyframe {
                assert!(contains_sps_pps(&au.data));
                post_idr_seen = true;
            }
            post_frames.extend(decoder.decode(&au.data, au.pts_us).expect("post-rebuild decode"));
        }
    }
    for au in encoder.flush().expect("post-rebuild flush") {
        if au.is_keyframe {
            post_idr_seen = true;
        }
        post_frames.extend(decoder.decode(&au.data, au.pts_us).expect("post-rebuild flush decode"));
    }
    post_frames.extend(decoder.flush(None).expect("decoder flush"));

    assert!(post_idr_seen, "rebuilt encoder must emit IDR with SPS+PPS");
    assert!(!post_frames.is_empty(), "rebuilt decoder must emit decoded frames");
    for pf in &post_frames {
        assert_eq!(pf.width, encoder.config().width);
        assert_eq!(pf.height, encoder.config().height);
    }
}
