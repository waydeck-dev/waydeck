use std::net::UdpSocket;
use std::time::Duration;

use waydeck_proto::{
    AudioFrameDuration, Channel, ClientCapabilities, ClockPing, ControlMessage, DiscoveryRequest,
    DiscoveryResponse, HeaderFlags, Hello, InputEvent, InputPacket, PacketHeader, PixelFormat,
    ServerCapabilities, VideoCodec, VideoFrameFlags, VideoPacket, VideoReassembler,
    COMMON_HEADER_LEN, DEFAULT_LAN_MTU,
};
use waydeck_server::audio::{OpusDecoder, OpusEncoder};
use waydeck_server::encode::{
    probe_vulkan_devices, EncodedVideoFrame, EncoderBackend, EncoderConfig, VideoEncoder,
};
use waydeck_server::transport::{
    DiscoveryHandle, DiscoveryInfo, NativeUdpConfig, NativeUdpTransport, SessionTransport,
    TransportEvent,
};
use waydeck_sync::{now_us, ClockSyncEstimator};

#[test]
fn opus_2_5ms_and_5ms_roundtrip_preserves_signal() {
    for frame_samples in [120u16, 240u16] {
        let enc = OpusEncoder::new(48_000, 2, 128_000).expect("opus encoder");
        let dec = OpusDecoder::new(48_000, 2).expect("opus decoder");

        let mut pcm_in = vec![0.0f32; frame_samples as usize * 2];
        let mut opus_buf = vec![0u8; 1276];
        let mut pcm_out = vec![0.0f32; frame_samples as usize * 2];

        let mut rms_last = 0.0f64;
        for blk in 0..20u64 {
            for i in 0..frame_samples as usize {
                let t = (blk * frame_samples as u64 + i as u64) as f64 / 48_000.0;
                let s = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.25;
                pcm_in[i * 2] = s;
                pcm_in[i * 2 + 1] = s;
            }
            let n = enc
                .encode_f32(&pcm_in, frame_samples, &mut opus_buf)
                .expect("encode opus");
            assert!(n > 10, "encoded opus frame too small: {n}");
            let dec_n = dec
                .decode_f32(&opus_buf[..n], &mut pcm_out, frame_samples)
                .expect("decode opus");
            assert_eq!(dec_n, frame_samples as usize);
            let sum_sq: f64 = pcm_out.iter().map(|&v| (v as f64) * (v as f64)).sum();
            rms_last = (sum_sq / pcm_out.len() as f64).sqrt();
        }
        // Expected RMS of 0.25 peak sine wave is ~0.1768
        assert!(
            rms_last > 0.14 && rms_last < 0.21,
            "unexpected decoded Opus RMS {rms_last} for {frame_samples} samples"
        );
    }
}

#[test]
fn vulkan_zero_copy_test_pattern_shm_and_ondemand_idr() {
    let devs = probe_vulkan_devices().expect("probe vulkan devices");
    assert!(
        devs.iter().any(|d| d.has_video_encode_h265),
        "expected at least one GPU supporting VK_KHR_video_encode_h265"
    );

    let mut enc = VideoEncoder::new(EncoderConfig {
        backend: EncoderBackend::Vulkan,
        width: 1280,
        height: 720,
        fps_num: 60,
        fps_den: 1,
        bitrate_kbps: 20_000,
        codec: VideoCodec::Hevc,
        pixel_format: PixelFormat::Nv12FullBt601,
        ..Default::default()
    })
    .expect("create Vulkan zero-copy encoder");

    // 1. Frame 0 = IDR, frames 1..=5 = P-frames, frame 6 = explicit on-demand IDR!
    let mut idr_indices = Vec::new();
    for fid in 0..8u32 {
        let force_idr = fid == 0 || fid == 6;
        let frame = enc
            .encode_test_pattern(fid, fid as u64 * 16_667, force_idr)
            .expect("encode test pattern")
            .expect("expected immediate packet with async_depth=1");
        assert!(frame.data.len() > 64, "encoded frame {fid} unexpectedly tiny");
        // Verify Annex-B start code (00 00 00 01 or 00 00 01)
        assert!(
            frame.data.starts_with(&[0, 0, 0, 1]) || frame.data.starts_with(&[0, 0, 1]),
            "frame {fid} missing HEVC Annex-B start code"
        );
        if frame.is_keyframe {
            idr_indices.push(fid);
        }
    }
    assert_eq!(idr_indices, vec![0, 6], "expected IDRs strictly at frames 0 and 6");

    // 2. Dynamic bitrate adjustment
    enc.set_bitrate_kbps(12_000).expect("set bitrate");

    // 3. Software SHM BGRA -> GPU Compute -> hevc_vulkan path
    let mut bgra = vec![0u8; 640 * 360 * 4];
    for px in bgra.as_chunks_mut::<4>().0 {
        px[0] = 20;  // B
        px[1] = 220; // G
        px[2] = 40;  // R
        px[3] = 255; // A
    }
    let drm_xrgb8888 = u32::from_le_bytes(*b"XR24");
    let shm_pkt = enc
        .encode_shm(8, &bgra, 640, 360, 640 * 4, drm_xrgb8888, 8 * 16_667, true)
        .expect("encode shm")
        .expect("expected SHM packet");
    assert!(shm_pkt.is_keyframe);
    assert!(shm_pkt.data.len() > 64);
}

#[test]
fn udp_transport_discovery_handshake_clock_fec_and_input() {
    let caps = ServerCapabilities::VSYNC_PLL
        | ServerCapabilities::ADAPTIVE_FEC
        | ServerCapabilities::FIVE_STAGE_TELEMETRY
        | ServerCapabilities::HEVC_VULKAN;

    let transport = NativeUdpTransport::bind(NativeUdpConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        default_width: 1920,
        default_height: 1080,
        default_fps_num: 60,
        default_fps_den: 1,
        default_bitrate_kbps: 40_000,
        max_bitrate_kbps: 150_000,
        server_capabilities: caps,
        session_timeout: Duration::from_secs(5),
        lock_server_resolution: false,
    })
    .expect("bind udp transport");
    let srv_addr = transport.local_addr().unwrap();

    let disc = DiscoveryHandle::spawn(
        "127.0.0.1:0".parse().unwrap(),
        DiscoveryInfo {
            stream_port: srv_addr.port(),
            hostname: "test-host".into(),
            gpu_name: "RX 9070 GRE".into(),
            encoder_name: "hevc_vulkan".into(),
            mode: "test-pattern".into(),
            capabilities: caps,
        },
    )
    .expect("spawn discovery");

    let cli = UdpSocket::bind("127.0.0.1:0").unwrap();
    cli.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

    // 1. Hello handshake
    let mut pkt = Vec::new();
    PacketHeader::new(Channel::Control, HeaderFlags::ACK_REQUIRED, 0, 1, now_us())
        .encode_vec(&mut pkt);
    ControlMessage::Hello(Hello {
        width: 2560,
        height: 1664,
        fps_num: 60,
        fps_den: 1,
        codec: VideoCodec::Hevc,
        pixel_format: PixelFormat::Nv12FullBt601,
        bitrate_kbps: 60_000,
        mtu: DEFAULT_LAN_MTU,
        audio_enabled: false,
        audio_frame_duration: AudioFrameDuration::Ms5,
        capabilities: ClientCapabilities::VSYNC_PHASE_FEEDBACK | ClientCapabilities::ADAPTIVE_FEC,
        client_name: "unit-test-client".into(),
    })
    .encode(&mut pkt);
    cli.send_to(&pkt, srv_addr).unwrap();

    let mut rbuf = vec![0u8; 65536];
    let (n, _) = cli.recv_from(&mut rbuf).unwrap();
    let ack = match ControlMessage::decode(&rbuf[COMMON_HEADER_LEN..n]).unwrap() {
        ControlMessage::HelloAck(a) => a,
        other => panic!("expected HelloAck, got {other:?}"),
    };
    assert!(ack.accepted);
    assert_eq!(ack.width, 2560);
    assert_eq!(ack.height, 1664);

    let events = transport.poll_events();
    assert!(events
        .iter()
        .any(|e| matches!(e, TransportEvent::SessionStarted(s) if s.session_id == ack.session_id)));

    // 2. 4-timestamp ClockPing / ClockPong
    let mut est = ClockSyncEstimator::new(8);
    for pid in 0..4u32 {
        let t1 = now_us();
        let mut p = Vec::new();
        PacketHeader::new(Channel::Control, HeaderFlags::empty(), ack.session_id, 10 + pid, t1)
            .encode_vec(&mut p);
        ControlMessage::ClockPing(ClockPing {
            ping_id: pid,
            t1_client_us: t1,
        })
        .encode(&mut p);
        cli.send_to(&p, srv_addr).unwrap();
        let (n, _) = cli.recv_from(&mut rbuf).unwrap();
        let t4 = now_us();
        if let ControlMessage::ClockPong(pong) =
            ControlMessage::decode(&rbuf[COMMON_HEADER_LEN..n]).unwrap()
        {
            est.record_exchange(pong.t1_client_us, pong.t2_server_us, pong.t3_server_us, t4);
        } else {
            panic!("expected ClockPong");
        }
    }
    assert!(est.snapshot().synced);
    assert!(est.snapshot().min_rtt_us < 10_000);

    // 3. Send fragmented video with fec_m=2, deliberately drop 2 slices on receive, verify exact recovery!
    let fake_hevc: Vec<u8> = (0..18_000).map(|i| ((i * 19 + 3) & 0xFF) as u8).collect();
    let frame = EncodedVideoFrame {
        frame_id: 77,
        data: fake_hevc.clone(),
        is_keyframe: true,
        frame_flags: VideoFrameFlags::KEYFRAME_IDR | VideoFrameFlags::BT601_FULL,
        render_done_us: 1000,
        encode_done_us: 3000,
        compute_us: 25,
        encode_us: 2000,
    };
    let stats = transport.send_video_frame(&frame, 2).unwrap();
    assert_eq!(stats.fec_m, 2);

    let mut reasm = VideoReassembler::new(4);
    let mut recovered = None;
    for i in 0..stats.packets_sent {
        let (n, _) = cli.recv_from(&mut rbuf).unwrap();
        // Drop data slices 1 and 5!
        if i == 1 || i == 5 {
            continue;
        }
        let vpkt = VideoPacket::decode(&rbuf[..n]).unwrap();
        if let Some(done) = reasm.push_packet(vpkt).unwrap() {
            recovered = Some(done);
            break;
        }
    }
    let done = recovered.expect("FEC must recover 2 dropped slices over live UDP");
    assert_eq!(done.data, fake_hevc);
    assert_eq!(done.fec_recovered_slices, 2);

    // 4. Send Channel 3 InputPacket and verify immediate delivery on input channel
    let inp = InputPacket::new(
        ack.session_id,
        1,
        1,
        now_us(),
        vec![InputEvent::MouseMoveRelative { dx: -5, dy: 9 }],
    );
    cli.send_to(&inp.encode_to_vec(), srv_addr).unwrap();
    let mut got_input = None;
    for _ in 0..20 {
        if let Some(ev) = transport.try_recv_input() {
            got_input = Some(ev);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        got_input,
        Some(vec![InputEvent::MouseMoveRelative { dx: -5, dy: 9 }])
    );

    // Keep discovery handle alive through test
    let _ = (DiscoveryRequest { nonce: 1 }, DiscoveryResponse::decode);
    drop(disc);
    transport.shutdown();
}
