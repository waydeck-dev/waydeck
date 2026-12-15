use std::fs::File;
use std::io::{self, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use waydeck_proto::{
    AppList, AudioFrameDuration, AudioPacket, Channel, ClientCapabilities, ClockPing,
    ControlMessage, DisconnectReason, DiscoveryRequest, DiscoveryResponse, GamepadButtons,
    GamepadState, HeaderFlags, Hello, InputEvent, InputPacket, LaunchApp, PacketHeader,
    PixelFormat, VideoCodec, VideoNack, VideoPacket, VideoReassembler, VsyncFeedback,
    COMMON_HEADER_LEN, DEFAULT_LAN_MTU,
};
use waydeck_server::audio::OpusDecoder;
use waydeck_sync::{now_us, ClockSyncEstimator};

/// Diagnostic Waydeck native UDP client for end-to-end server verification:
/// tests discovery, Hello/HelloAck, 4-timestamp clock sync, video slice+FEC reassembly
/// (with optional artificial packet loss), simulated DisplayLink Virtual VSync PLL feedback,
/// Opus audio decode verification, and Channel 3 input injection.
#[derive(Parser, Debug)]
#[command(name = "waydeck-probe")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:47990")]
    server: SocketAddr,
    #[arg(long)]
    discover: Option<SocketAddr>,
    #[arg(long, default_value_t = 2560)]
    width: u16,
    #[arg(long, default_value_t = 1664)]
    height: u16,
    #[arg(long, default_value_t = 60)]
    fps: u16,
    #[arg(long, default_value_t = 80_000)]
    bitrate_kbps: u32,
    #[arg(long, default_value_t = 5)]
    duration_secs: u64,
    /// Simulated synthetic single-slice drop every N frames to prove live FEC recovery (0 = off).
    #[arg(long, default_value_t = 0)]
    drop_one_slice_every_n_frames: u32,
    /// Simulated client DisplayLink clock drift in ppm (e.g. 120.0) to stress-test Server PLL lock.
    #[arg(long, default_value_t = 120.0)]
    drift_ppm: f64,
    /// Send a sample input burst (key + mouse + Xbox gamepad) during the session.
    #[arg(long)]
    send_test_input: bool,
    /// Request an explicit on-demand IDR mid-stream via VideoNack to verify recovery.
    #[arg(long)]
    request_midstream_idr: bool,
    /// Query and display the server's Wolf-style headless app catalog and exit.
    #[arg(long)]
    list_apps: bool,
    /// Interactive app selector: fetch catalog from server, let user pick an app, and launch it.
    #[arg(long)]
    select_app: bool,
    /// Launch a specific app ID (e.g. `lutris`, `steam`, `vkcube`) right after connecting.
    #[arg(long)]
    launch_app: Option<String>,
    /// Send StopApp before disconnecting (useful for automated tests).
    #[arg(long)]
    stop_app_on_exit: bool,
    /// Optional path to write reassembled Annex-B HEVC frames.
    #[arg(long)]
    dump_hevc: Option<PathBuf>,
}

fn query_app_list(sock: &UdpSocket, server: SocketAddr, session_id: u16, seq: &mut u32) -> Result<AppList> {
    send_ctrl(
        sock,
        server,
        session_id,
        seq,
        &ControlMessage::ListApps,
        HeaderFlags::empty(),
    )?;
    let mut buf = vec![0u8; 65536];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok((n, _)) = sock.recv_from(&mut buf)
            && let Ok(hdr) = PacketHeader::decode(&buf[..n])
            && hdr.channel == Channel::Control
            && let Ok(ControlMessage::AppList(list)) = ControlMessage::decode(&buf[COMMON_HEADER_LEN..n])
        {
            return Ok(list);
        }
    }
    bail!("timed out waiting for AppList from server");
}

fn send_ctrl(
    sock: &UdpSocket,
    server: SocketAddr,
    session_id: u16,
    seq: &mut u32,
    msg: &ControlMessage,
    flags: HeaderFlags,
) -> Result<()> {
    let mut buf = Vec::with_capacity(96);
    PacketHeader::new(Channel::Control, flags, session_id, *seq, now_us()).encode_vec(&mut buf);
    *seq = seq.wrapping_add(1);
    msg.encode(&mut buf);
    sock.send_to(&buf, server)?;
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();

    if let Some(disc_addr) = args.discover {
        let dsock = UdpSocket::bind("0.0.0.0:0")?;
        dsock.set_read_timeout(Some(Duration::from_secs(2)))?;
        let req = DiscoveryRequest { nonce: 0x504C_0001 };
        dsock.send_to(&req.encode(), disc_addr)?;
        let mut buf = [0u8; 512];
        let (n, from) = dsock
            .recv_from(&mut buf)
            .context("no discovery response received")?;
        let resp = DiscoveryResponse::decode(&buf[..n])?;
        println!(
            "Discovery OK from {from}: host={} gpu=\"{}\" encoder={} mode={} port={} active={}",
            resp.hostname, resp.gpu_name, resp.encoder_name, resp.mode, resp.stream_port, resp.active_session
        );
    }

    let sock = UdpSocket::bind("0.0.0.0:0")?;
    let rcvbuf: libc::c_int = 4 * 1024 * 1024;
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &rcvbuf as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    sock.set_read_timeout(Some(Duration::from_millis(10)))?;

    let mut ctrl_seq = 1u32;
    let mut input_seq = 1u32;

    let mut chosen_app_id = args.launch_app.clone();
    if args.list_apps || args.select_app {
        let list = query_app_list(&sock, args.server, 0, &mut ctrl_seq)?;
        println!(
            "Host App Catalog (active={:?}):",
            list.active_app_id.as_deref().unwrap_or("none")
        );
        for (idx, app) in list.apps.iter().enumerate() {
            let state = if app.running {
                "RUNNING"
            } else if app.available {
                "READY"
            } else {
                "not installed"
            };
            println!(
                "  [{}] {:<12} {:<24} ({:<10}) {}",
                idx + 1,
                app.id,
                app.title,
                app.category,
                state
            );
        }
        if args.list_apps && !args.select_app {
            return Ok(());
        }
        if args.select_app {
            print!("Select app number to launch (or Enter to stream standby): ");
            io::stdout().flush()?;
            let mut line = String::new();
            io::stdin().read_line(&mut line)?;
            if let Ok(num) = line.trim().parse::<usize>()
                && num >= 1
                && num <= list.apps.len()
            {
                chosen_app_id = Some(list.apps[num - 1].id.clone());
            }
        }
    }

    // 1. Send Hello handshake
    let hello = ControlMessage::Hello(Hello {
        width: args.width,
        height: args.height,
        fps_num: args.fps,
        fps_den: 1,
        codec: VideoCodec::Hevc,
        pixel_format: PixelFormat::Nv12FullBt601,
        bitrate_kbps: args.bitrate_kbps,
        mtu: DEFAULT_LAN_MTU,
        audio_enabled: true,
        audio_frame_duration: AudioFrameDuration::Ms5,
        capabilities: ClientCapabilities::VSYNC_PHASE_FEEDBACK
            | ClientCapabilities::FIVE_STAGE_TELEMETRY
            | ClientCapabilities::DYNAMIC_BITRATE_HINT
            | ClientCapabilities::RUMBLE_FEEDBACK
            | ClientCapabilities::ADAPTIVE_FEC
            | ClientCapabilities::AUDIO_OPUS,
        client_name: "waydeck-probe".into(),
    });
    send_ctrl(
        &sock,
        args.server,
        0,
        &mut ctrl_seq,
        &hello,
        HeaderFlags::ACK_REQUIRED,
    )?;

    // Wait for HelloAck
    let mut buf = vec![0u8; 65536];
    let ack = loop {
        let (n, _) = sock
            .recv_from(&mut buf)
            .context("timed out waiting for HelloAck from server")?;
        let hdr = PacketHeader::decode(&buf[..n])?;
        if hdr.channel == Channel::Control
            && let Ok(ControlMessage::HelloAck(a)) = ControlMessage::decode(&buf[COMMON_HEADER_LEN..n])
        {
            break a;
        }
    };
    if !ack.accepted {
        bail!("server rejected Hello handshake (code={})", ack.reject_code);
    }
    let session_id = ack.session_id;
    println!(
        "Handshake OK: session_id={} {}x{}@{}/{}fps bitrate={}kbps mtu={} audio={}",
        session_id,
        ack.width,
        ack.height,
        ack.fps_num,
        ack.fps_den,
        ack.bitrate_kbps,
        ack.mtu,
        ack.audio_enabled
    );

    if let Some(ref app_id) = chosen_app_id {
        println!("Requesting LaunchApp: {app_id}");
        send_ctrl(
            &sock,
            args.server,
            session_id,
            &mut ctrl_seq,
            &ControlMessage::LaunchApp(LaunchApp {
                app_id: app_id.clone(),
            }),
            HeaderFlags::ACK_REQUIRED,
        )?;
    }

    let mut dump_file = match args.dump_hevc {
        Some(ref p) => Some(File::create(p)?),
        None => None,
    };

    let mut clock_sync = ClockSyncEstimator::new(32);
    let mut reasm = VideoReassembler::new(4);
    let opus_dec = OpusDecoder::new(48_000, 2)?;
    let mut pcm_scratch = vec![0.0f32; 960 * 2];

    // Simulated client CAMetalDisplayLink clock with optional crystal drift!
    let base_period_us = 1_000_000.0 / args.fps as f64;
    let client_vsync_period_us = base_period_us * (1.0 + args.drift_ppm / 1_000_000.0);
    // Deliberately start misaligned by +6.5ms to watch the server's VirtualVsyncPll converge!
    let mut next_client_vsync_us: f64 = now_us() as f64 + 6_500.0;

    let start = Instant::now();
    let deadline = start + Duration::from_secs(args.duration_secs);
    let mut last_ping = Instant::now() - Duration::from_secs(1);
    let mut ping_id = 1u32;

    let mut video_frames_ok = 0u64;
    let mut video_keyframes = 0u64;
    let mut video_bytes = 0usize;
    let mut dropped_synthetic_slices = 0u64;
    let mut audio_packets_ok = 0u64;
    let mut audio_rms_acc = 0.0f64;
    let mut telemetry_received = 0u64;
    let mut last_pll_locked = false;
    let mut last_pll_adj = 0i32;
    let mut margins_last_sec: Vec<i32> = Vec::new();
    let mut sent_midstream_idr = false;
    let mut sent_test_input = false;

    while Instant::now() < deadline {
        // Send ClockPing at 10 Hz
        if last_ping.elapsed() >= Duration::from_millis(100) {
            let t1 = now_us();
            send_ctrl(
                &sock,
                args.server,
                session_id,
                &mut ctrl_seq,
                &ControlMessage::ClockPing(ClockPing {
                    ping_id,
                    t1_client_us: t1,
                }),
                HeaderFlags::empty(),
            )?;
            ping_id += 1;
            last_ping = Instant::now();
        }

        if args.send_test_input && !sent_test_input && start.elapsed() >= Duration::from_millis(500)
        {
            let pkt = InputPacket::new(
                session_id,
                input_seq,
                input_seq,
                now_us(),
                vec![
                    InputEvent::MouseMoveRelative { dx: 12, dy: -8 },
                    InputEvent::Key {
                        evdev_code: 17, // KEY_W
                        pressed: true,
                        modifiers: Default::default(),
                    },
                    InputEvent::Key {
                        evdev_code: 17,
                        pressed: false,
                        modifiers: Default::default(),
                    },
                    InputEvent::Gamepad(GamepadState {
                        gamepad_id: 0,
                        buttons: GamepadButtons::A,
                        left_trigger: 100,
                        right_trigger: 0,
                        left_stick_x: 16000,
                        left_stick_y: -8000,
                        right_stick_x: 0,
                        right_stick_y: 0,
                    }),
                ],
            );
            input_seq += 1;
            sock.send_to(&pkt.encode_to_vec(), args.server)?;
            sent_test_input = true;
        }

        if args.request_midstream_idr
            && !sent_midstream_idr
            && video_frames_ok >= 30
        {
            send_ctrl(
                &sock,
                args.server,
                session_id,
                &mut ctrl_seq,
                &ControlMessage::VideoNack(VideoNack {
                    frame_id: 29,
                    first_slice_idx: 0,
                    missing_bitmap: 0b1,
                    request_idr: true,
                }),
                HeaderFlags::empty(),
            )?;
            sent_midstream_idr = true;
        }

        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                let t_rx = now_us();
                let Ok(hdr) = PacketHeader::decode(&buf[..n]) else {
                    continue;
                };
                match hdr.channel {
                    Channel::Control => {
                        if let Ok(msg) = ControlMessage::decode(&buf[COMMON_HEADER_LEN..n]) {
                            match msg {
                                ControlMessage::ClockPong(p) => {
                                    clock_sync.record_exchange(
                                        p.t1_client_us,
                                        p.t2_server_us,
                                        p.t3_server_us,
                                        t_rx,
                                    );
                                }
                                ControlMessage::ServerTelemetry(t) => {
                                    telemetry_received += 1;
                                    last_pll_locked = t.pll_locked;
                                    last_pll_adj = t.pll_adjust_us;
                                }
                                ControlMessage::AppStatus(st) => {
                                    println!(
                                        "AppStatus: app={} state={:?} detail=\"{}\"",
                                        st.app_id, st.state, st.detail
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    Channel::Video => {
                        if let Ok(vpkt) = VideoPacket::decode(&buf[..n]) {
                            // Optional synthetic slice loss injection to exercise live FEC recovery!
                            if args.drop_one_slice_every_n_frames > 0
                                && vpkt.video.frame_id % args.drop_one_slice_every_n_frames == 0
                                && vpkt.video.slice_idx == 0
                                && vpkt.video.fec_m >= 1
                            {
                                dropped_synthetic_slices += 1;
                                continue;
                            }

                            if let Ok(Some(frame)) = reasm.push_packet(vpkt) {
                                video_frames_ok += 1;
                                video_bytes += frame.data.len();
                                if frame.frame_flags.contains(waydeck_proto::VideoFrameFlags::KEYFRAME_IDR) {
                                    video_keyframes += 1;
                                }
                                if let Some(ref mut f) = dump_file {
                                    f.write_all(&frame.data)?;
                                }

                                // Simulate 1.2ms VideoToolbox decode and compute VSync margin!
                                let decode_us = 1_200u64;
                                let frame_ready_client_us = t_rx + decode_us;
                                while next_client_vsync_us < frame_ready_client_us as f64 {
                                    next_client_vsync_us += client_vsync_period_us;
                                }
                                let margin_us = (next_client_vsync_us - frame_ready_client_us as f64).round() as i32;
                                if deadline.saturating_duration_since(Instant::now())
                                    <= Duration::from_secs(1)
                                {
                                    margins_last_sec.push(margin_us);
                                }

                                let snap = clock_sync.snapshot();
                                let frame_ready_srv = clock_sync
                                    .client_to_server_us(frame_ready_client_us)
                                    .unwrap_or(frame_ready_client_us);
                                let target_vsync_srv = clock_sync
                                    .client_to_server_us(next_client_vsync_us as u64)
                                    .unwrap_or(next_client_vsync_us as u64);
                                let net_oneway_us = frame_ready_srv
                                    .saturating_sub(decode_us)
                                    .saturating_sub(frame.encode_done_us)
                                    .min(100_000) as u32;

                                let fb = ControlMessage::VsyncFeedback(VsyncFeedback {
                                    frame_id: frame.frame_id,
                                    target_vsync_server_us: target_vsync_srv,
                                    frame_ready_server_us: frame_ready_srv,
                                    margin_us,
                                    decode_us: decode_us as u32,
                                    net_oneway_us,
                                    jitter_p95_us: snap.jitter_p95_us.max(400),
                                    dropped_frames: reasm.total_dropped_incomplete as u16,
                                    late_frames: u16::from(margin_us < 0),
                                });
                                let _ = send_ctrl(
                                    &sock,
                                    args.server,
                                    session_id,
                                    &mut ctrl_seq,
                                    &fb,
                                    HeaderFlags::empty(),
                                );
                            }
                        }
                    }
                    Channel::Audio => {
                        if let Ok(apkt) = AudioPacket::decode(&buf[..n])
                            && let Ok(decoded_samples) = opus_dec.decode_f32(
                                &apkt.opus_payload,
                                &mut pcm_scratch,
                                apkt.audio.frame_samples,
                            )
                        {
                            audio_packets_ok += 1;
                            let count = decoded_samples * apkt.audio.channels as usize;
                            let sum_sq: f64 = pcm_scratch[..count]
                                .iter()
                                .map(|&s| (s as f64) * (s as f64))
                                .sum();
                            audio_rms_acc += (sum_sq / count.max(1) as f64).sqrt();
                        }
                    }
                    Channel::Input => {}
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e.into()),
        }
    }

    if args.stop_app_on_exit {
        let _ = send_ctrl(
            &sock,
            args.server,
            session_id,
            &mut ctrl_seq,
            &ControlMessage::StopApp,
            HeaderFlags::empty(),
        );
        std::thread::sleep(Duration::from_millis(150));
    }

    // Send graceful Disconnect
    let _ = send_ctrl(
        &sock,
        args.server,
        session_id,
        &mut ctrl_seq,
        &ControlMessage::Disconnect(DisconnectReason::Normal),
        HeaderFlags::empty(),
    );

    let snap = clock_sync.snapshot();
    let elapsed_s = start.elapsed().as_secs_f64();
    let avg_margin = if margins_last_sec.is_empty() {
        0.0
    } else {
        margins_last_sec.iter().map(|&m| m as f64).sum::<f64>() / margins_last_sec.len() as f64
    };
    let avg_audio_rms = if audio_packets_ok > 0 {
        audio_rms_acc / audio_packets_ok as f64
    } else {
        0.0
    };

    println!("=== Waydeck Probe Summary ({:.2}s) ===", elapsed_s);
    println!(
        "Video   : {} frames ({:.1} fps), {} keyframes, {:.2} MB, dropped_incomplete={}",
        video_frames_ok,
        video_frames_ok as f64 / elapsed_s,
        video_keyframes,
        video_bytes as f64 / (1024.0 * 1024.0),
        reasm.total_dropped_incomplete
    );
    println!(
        "FEC     : synthetic_drops={} fec_recovered_frames={} fec_recovered_slices={}",
        dropped_synthetic_slices,
        reasm.total_fec_recovered_frames,
        reasm.total_fec_recovered_slices
    );
    println!(
        "Clock   : samples={} min_rtt={}us jitter_p95={}us offset={}us",
        snap.sample_count, snap.min_rtt_us, snap.jitter_p95_us, snap.offset_us
    );
    println!(
        "PLL     : telemetry_pkts={} locked={} last_adj={}us last_1s_avg_margin={:.0}us",
        telemetry_received, last_pll_locked, last_pll_adj, avg_margin
    );
    println!(
        "Audio   : opus_pkts_decoded={} avg_pcm_rms={:.4}",
        audio_packets_ok, avg_audio_rms
    );

    if video_frames_ok == 0 {
        bail!("received 0 video frames!");
    }
    Ok(())
}
