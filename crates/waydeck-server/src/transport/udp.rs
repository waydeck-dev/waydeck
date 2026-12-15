use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use waydeck_proto::{
    fragment_video_frame, AppList, AppStatus, AudioPacket, Channel, ClientCapabilities, ClockPong,
    ControlAck, ControlMessage, DisconnectReason, HapticFeedback, HeaderFlags, HelloAck,
    InputEvent, InputPacket, PacketHeader, ServerCapabilities, ServerTelemetry, VideoCodec,
    COMMON_HEADER_LEN, DEFAULT_LAN_MTU, MIN_MTU,
};
use waydeck_sync::now_us;
use tracing::{debug, info, warn};

use crate::encode::EncodedVideoFrame;
use crate::transport::{
    EncodedAudioPacket, SendVideoStats, SessionConfig, SessionTransport, TransportCapabilities,
    TransportEvent,
};

#[derive(Debug, Clone)]
pub struct NativeUdpConfig {
    pub bind_addr: SocketAddr,
    pub default_width: u32,
    pub default_height: u32,
    pub default_fps_num: u32,
    pub default_fps_den: u32,
    pub default_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub server_capabilities: ServerCapabilities,
    /// Disconnect idle client if no packets arrive within this timeout.
    pub session_timeout: Duration,
    /// Force server's configured resolution/format instead of client request (useful for fixed PoC).
    pub lock_server_resolution: bool,
}

struct ActivePeer {
    session: SessionConfig,
    last_rx_us: u64,
    last_input_seq: Option<u32>,
}

struct SharedState {
    peer: Mutex<Option<ActivePeer>>,
    next_session_id: AtomicU32,
    ctrl_seq: AtomicU32,
    video_seq: AtomicU32,
    audio_seq: AtomicU32,
    input_tx_seq: AtomicU32,
    running: AtomicBool,
    cfg: NativeUdpConfig,
}

pub struct NativeUdpTransport {
    socket: Arc<UdpSocket>,
    state: Arc<SharedState>,
    event_rx: Receiver<TransportEvent>,
    input_rx: Receiver<Vec<InputEvent>>,
    rx_thread: Option<JoinHandle<()>>,
}

fn configure_udp_socket(sock: &UdpSocket) {
    let fd = sock.as_raw_fd();
    let buf_size: libc::c_int = 4 * 1024 * 1024; // 4 MiB socket buffers for burst 80Mbps+ frames
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            &buf_size as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &buf_size as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

impl NativeUdpTransport {
    pub fn bind(cfg: NativeUdpConfig) -> Result<Self> {
        let socket = UdpSocket::bind(cfg.bind_addr)
            .with_context(|| format!("failed to bind Waydeck UDP socket on {}", cfg.bind_addr))?;
        configure_udp_socket(&socket);
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .context("failed to set UDP read timeout")?;

        let local_addr = socket.local_addr()?;
        info!(%local_addr, "Waydeck native UDP transport listening");

        let socket = Arc::new(socket);
        let state = Arc::new(SharedState {
            peer: Mutex::new(None),
            next_session_id: AtomicU32::new(1),
            ctrl_seq: AtomicU32::new(1),
            video_seq: AtomicU32::new(1),
            audio_seq: AtomicU32::new(1),
            input_tx_seq: AtomicU32::new(1),
            running: AtomicBool::new(true),
            cfg,
        });

        let (event_tx, event_rx) = crossbeam_channel::bounded(512);
        let (input_tx, input_rx) = crossbeam_channel::bounded(1024);

        let rx_sock = Arc::clone(&socket);
        let rx_state = Arc::clone(&state);
        let rx_thread = thread::Builder::new()
            .name("waydeck-udp-rx".into())
            .spawn(move || rx_loop(rx_sock, rx_state, event_tx, input_tx))
            .context("failed to spawn UDP RX thread")?;

        Ok(Self {
            socket,
            state,
            event_rx,
            input_rx,
            rx_thread: Some(rx_thread),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    /// Directly expose the dedicated low-latency input receiver for compositor / uinput threads.
    pub fn input_receiver(&self) -> Receiver<Vec<InputEvent>> {
        self.input_rx.clone()
    }

    fn send_control(&self, peer: SocketAddr, session_id: u16, msg: &ControlMessage, flags: HeaderFlags) -> Result<()> {
        let seq = self.state.ctrl_seq.fetch_add(1, Ordering::Relaxed);
        let ts = now_us();
        let mut buf = Vec::with_capacity(64);
        PacketHeader::new(Channel::Control, flags, session_id, seq, ts).encode_vec(&mut buf);
        msg.encode(&mut buf);
        self.socket.send_to(&buf, peer)?;
        Ok(())
    }

    pub fn shutdown(&self) {
        self.state.running.store(false, Ordering::SeqCst);
        if let Some(peer) = self.state.peer.lock().unwrap().take() {
            let _ = self.send_control(
                peer.session.peer,
                peer.session.session_id,
                &ControlMessage::Disconnect(DisconnectReason::ServerShutdown),
                HeaderFlags::empty(),
            );
        }
    }
}

impl Drop for NativeUdpTransport {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(handle) = self.rx_thread.take() {
            let _ = handle.join();
        }
    }
}

impl SessionTransport for NativeUdpTransport {
    fn server_capabilities(&self) -> ServerCapabilities {
        self.state.cfg.server_capabilities
    }

    fn active_session(&self) -> Option<SessionConfig> {
        self.state
            .peer
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.session.clone())
    }

    fn send_video_frame(&self, frame: &EncodedVideoFrame, fec_m: u16) -> Result<SendVideoStats> {
        let session = match self.active_session() {
            Some(s) => s,
            None => return Ok(SendVideoStats::default()),
        };

        let effective_fec = if session.capabilities.adaptive_fec {
            fec_m
        } else {
            0
        };
        let mut seq = self.state.video_seq.load(Ordering::Relaxed);
        let packets = fragment_video_frame(
            session.session_id,
            &mut seq,
            frame.frame_id,
            &frame.data,
            frame.frame_flags,
            frame.render_done_us,
            frame.encode_done_us,
            now_us(),
            session.mtu,
            effective_fec,
        )?;
        self.state.video_seq.store(seq, Ordering::Relaxed);

        let mut bytes_sent = 0usize;
        let packets_sent = packets.len();
        let fec_k = packets_sent.saturating_sub(effective_fec as usize) as u16;

        // Smooth burst micro-pacing: avoid overflowing Wi-Fi AP / receiver kernel sk_buff queues
        // on large 80Mbps+ P-frames or IDR frames (>120 packets) while keeping spread < 1ms.
        let pace_batch = 8usize;
        let pace_pause_us = if packets_sent > 24 { 25u64 } else { 0u64 };

        for (idx, pkt) in packets.iter().enumerate() {
            bytes_sent += self.socket.send_to(pkt, session.peer)?;
            if pace_pause_us > 0 && idx + 1 < packets_sent && (idx + 1) % pace_batch == 0 {
                let target = now_us() + pace_pause_us;
                while now_us() < target {
                    std::hint::spin_loop();
                }
            }
        }

        Ok(SendVideoStats {
            packets_sent,
            bytes_sent,
            fec_k,
            fec_m: effective_fec,
        })
    }

    fn send_audio_packet(&self, packet: &EncodedAudioPacket) -> Result<()> {
        let session = match self.active_session() {
            Some(s) if s.audio_enabled => s,
            _ => return Ok(()),
        };
        let seq = self.state.audio_seq.fetch_add(1, Ordering::Relaxed);
        let wire = AudioPacket::new(
            session.session_id,
            seq,
            now_us(),
            packet.sample_idx,
            packet.pts_us,
            packet.channels,
            packet.frame_samples,
            packet.opus_payload.clone(),
        )
        .encode_to_vec();
        self.socket.send_to(&wire, session.peer)?;
        Ok(())
    }

    fn send_haptic_feedback(&self, feedback: HapticFeedback) -> Result<()> {
        let session = match self.active_session() {
            Some(s) if s.capabilities.rumble_feedback => s,
            _ => return Ok(()),
        };
        let seq = self.state.input_tx_seq.fetch_add(1, Ordering::Relaxed);
        let wire = feedback.encode_packet(session.session_id, seq, now_us());
        self.socket.send_to(&wire, session.peer)?;
        Ok(())
    }

    fn send_telemetry(&self, telemetry: ServerTelemetry) -> Result<()> {
        let session = match self.active_session() {
            Some(s) if s.capabilities.five_stage_telemetry => s,
            _ => return Ok(()),
        };
        self.send_control(
            session.peer,
            session.session_id,
            &ControlMessage::ServerTelemetry(telemetry),
            HeaderFlags::empty(),
        )
    }

    fn send_app_list(&self, peer: SocketAddr, session_id: u16, list: AppList) -> Result<()> {
        self.send_control(
            peer,
            session_id,
            &ControlMessage::AppList(list),
            HeaderFlags::empty(),
        )
    }

    fn send_app_status(&self, status: AppStatus) -> Result<()> {
        let session = match self.active_session() {
            Some(s) => s,
            None => return Ok(()),
        };
        self.send_control(
            session.peer,
            session.session_id,
            &ControlMessage::AppStatus(status),
            HeaderFlags::empty(),
        )
    }

    fn poll_events(&self) -> Vec<TransportEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    fn try_recv_input(&self) -> Option<Vec<InputEvent>> {
        self.input_rx.try_recv().ok()
    }

    fn input_receiver(&self) -> Receiver<Vec<InputEvent>> {
        self.input_rx.clone()
    }

    fn shutdown(&self) {
        NativeUdpTransport::shutdown(self);
    }

    fn local_endpoint_label(&self) -> String {
        self.local_addr()
            .map(|a| format!("native-udp({a})"))
            .unwrap_or_else(|_| "native-udp".into())
    }
}

fn send_ctrl_raw(
    sock: &UdpSocket,
    state: &SharedState,
    peer: SocketAddr,
    session_id: u16,
    msg: &ControlMessage,
    flags: HeaderFlags,
) {
    let seq = state.ctrl_seq.fetch_add(1, Ordering::Relaxed);
    let ts = now_us();
    let mut buf = Vec::with_capacity(96);
    PacketHeader::new(Channel::Control, flags, session_id, seq, ts).encode_vec(&mut buf);
    msg.encode(&mut buf);
    if let Err(e) = sock.send_to(&buf, peer) {
        debug!(%peer, error = %e, "UDP control send failed");
    }
}

fn rx_loop(
    sock: Arc<UdpSocket>,
    state: Arc<SharedState>,
    event_tx: Sender<TransportEvent>,
    input_tx: Sender<Vec<InputEvent>>,
) {
    let mut buf = vec![0u8; 65536];
    let timeout_us = state.cfg.session_timeout.as_micros() as u64;

    while state.running.load(Ordering::Relaxed) {
        match sock.recv_from(&mut buf) {
            Ok((len, src)) => {
                // Capture receive timestamp IMMEDIATELY for minimal ClockPing t2 jitter!
                let rx_ts_us = now_us();
                let data = &buf[..len];
                let hdr = match PacketHeader::decode(data) {
                    Ok(h) => h,
                    Err(e) => {
                        debug!(%src, error = %e, "ignoring malformed Waydeck packet");
                        continue;
                    }
                };

                match hdr.channel {
                    Channel::Control => {
                        let msg = match ControlMessage::decode(&data[COMMON_HEADER_LEN..]) {
                            Ok(m) => m,
                            Err(e) => {
                                debug!(%src, error = %e, "ignoring malformed Ch0 control message");
                                continue;
                            }
                        };
                        handle_control(&sock, &state, &event_tx, src, hdr, msg, rx_ts_us);
                    }
                    Channel::Input => {
                        if hdr.flags.contains(HeaderFlags::REVERSE_FEEDBACK) {
                            continue;
                        }
                        match InputPacket::decode(data) {
                            Ok(pkt) => {
                                let mut guard = state.peer.lock().unwrap();
                                if let Some(active) = guard.as_mut()
                                    && active.session.session_id == hdr.session_id
                                    && active.session.peer == src
                                {
                                    active.last_rx_us = rx_ts_us;
                                    // Accept monotonically newer or wrapped input sequences.
                                    let accept = match active.last_input_seq {
                                        None => true,
                                        Some(prev) => pkt.input_seq.wrapping_sub(prev) < 0x8000_0000,
                                    };
                                    if accept {
                                        active.last_input_seq = Some(pkt.input_seq);
                                        let _ = input_tx.try_send(pkt.events);
                                    }
                                }
                            }
                            Err(e) => debug!(%src, error = %e, "malformed Ch3 input packet"),
                        }
                    }
                    Channel::Video | Channel::Audio => {
                        // Server does not expect upstream video/audio packets.
                    }
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                // Periodic idle session timeout check.
                let now = now_us();
                let timed_out = {
                    let mut guard = state.peer.lock().unwrap();
                    if let Some(active) = guard.as_ref()
                        && now.saturating_sub(active.last_rx_us) > timeout_us
                    {
                        let old = guard.take().unwrap();
                        Some(old.session)
                    } else {
                        None
                    }
                };
                if let Some(old) = timed_out {
                    warn!(
                        session_id = old.session_id,
                        peer = %old.peer,
                        "client session timed out"
                    );
                    let _ = event_tx.try_send(TransportEvent::SessionEnded {
                        session_id: old.session_id,
                        reason: DisconnectReason::Timeout,
                    });
                }
            }
            Err(e) => {
                if state.running.load(Ordering::Relaxed) {
                    warn!(error = %e, "UDP recv_from error");
                }
            }
        }
    }
}

fn handle_control(
    sock: &UdpSocket,
    state: &SharedState,
    event_tx: &Sender<TransportEvent>,
    src: SocketAddr,
    hdr: PacketHeader,
    msg: ControlMessage,
    rx_ts_us: u64,
) {
    // Reply with ControlAck immediately if sender requested reliable delivery.
    if hdr.flags.contains(HeaderFlags::ACK_REQUIRED) && !matches!(msg, ControlMessage::Hello(_)) {
        send_ctrl_raw(
            sock,
            state,
            src,
            hdr.session_id,
            &ControlMessage::ControlAck(ControlAck { ack_seq: hdr.seq }),
            HeaderFlags::IS_ACK,
        );
    }

    match msg {
        ControlMessage::ClockPing(ping) => {
            // Fast-path ClockPong directly on RX thread with minimal t3 - t2 turnaround!
            let t3_server_us = now_us();
            let pong = ControlMessage::ClockPong(ClockPong {
                ping_id: ping.ping_id,
                t1_client_us: ping.t1_client_us,
                t2_server_us: rx_ts_us,
                t3_server_us,
            });
            send_ctrl_raw(sock, state, src, hdr.session_id, &pong, HeaderFlags::empty());

            let mut guard = state.peer.lock().unwrap();
            if let Some(active) = guard.as_mut()
                && active.session.peer == src
            {
                active.last_rx_us = rx_ts_us;
            }
        }
        ControlMessage::Hello(hello) => {
            let new_id = (state.next_session_id.fetch_add(1, Ordering::Relaxed) % 65000 + 1) as u16;
            let cfg = &state.cfg;

            let (width, height, fps_num, fps_den) = if cfg.lock_server_resolution {
                (
                    cfg.default_width,
                    cfg.default_height,
                    cfg.default_fps_num,
                    cfg.default_fps_den,
                )
            } else {
                let w = if hello.width >= 320 && hello.width <= 7680 {
                    (hello.width as u32) & !1 // ensure even dimensions for 4:2:0
                } else {
                    cfg.default_width
                };
                let h = if hello.height >= 240 && hello.height <= 4320 {
                    (hello.height as u32) & !1
                } else {
                    cfg.default_height
                };
                let fn_ = if hello.fps_num >= 15 && hello.fps_num <= 240 {
                    hello.fps_num as u32
                } else {
                    cfg.default_fps_num
                };
                let fd_ = if hello.fps_den >= 1 {
                    hello.fps_den as u32
                } else {
                    cfg.default_fps_den
                };
                (w, h, fn_, fd_)
            };

            let bitrate_kbps = if hello.bitrate_kbps > 0 {
                hello.bitrate_kbps.clamp(2_000, cfg.max_bitrate_kbps)
            } else {
                cfg.default_bitrate_kbps
            };
            let mtu = hello.mtu.clamp(MIN_MTU, DEFAULT_LAN_MTU);

            let codec = match hello.codec {
                VideoCodec::Hevc => VideoCodec::Hevc,
                VideoCodec::Av1 => VideoCodec::Av1,
                VideoCodec::H264 => VideoCodec::Hevc, // prefer HEVC on Waydeck native
            };
            let pixel_format = hello.pixel_format;

            let srv_caps = cfg.server_capabilities;
            let cli_caps = hello.capabilities;
            let negotiated_caps = TransportCapabilities {
                vsync_phase_feedback: cli_caps.contains(ClientCapabilities::VSYNC_PHASE_FEEDBACK)
                    && srv_caps.contains(ServerCapabilities::VSYNC_PLL),
                intra_refresh: cli_caps.contains(ClientCapabilities::INTRA_REFRESH)
                    && srv_caps.contains(ServerCapabilities::INTRA_REFRESH),
                five_stage_telemetry: cli_caps.contains(ClientCapabilities::FIVE_STAGE_TELEMETRY)
                    && srv_caps.contains(ServerCapabilities::FIVE_STAGE_TELEMETRY),
                dynamic_bitrate_hint: cli_caps.contains(ClientCapabilities::DYNAMIC_BITRATE_HINT)
                    && srv_caps.contains(ServerCapabilities::DYNAMIC_BITRATE),
                rumble_feedback: cli_caps.contains(ClientCapabilities::RUMBLE_FEEDBACK)
                    && srv_caps.contains(ServerCapabilities::RUMBLE_FEEDBACK),
                adaptive_fec: cli_caps.contains(ClientCapabilities::ADAPTIVE_FEC)
                    && srv_caps.contains(ServerCapabilities::ADAPTIVE_FEC),
            };
            let audio_enabled =
                hello.audio_enabled && srv_caps.contains(ServerCapabilities::AUDIO_OPUS);

            let session = SessionConfig {
                session_id: new_id,
                peer: src,
                client_name: hello.client_name.clone(),
                width,
                height,
                fps_num,
                fps_den,
                codec,
                pixel_format,
                bitrate_kbps,
                mtu,
                audio_enabled,
                audio_frame_duration: hello.audio_frame_duration,
                capabilities: negotiated_caps,
            };

            let prev = {
                let mut guard = state.peer.lock().unwrap();
                guard.replace(ActivePeer {
                    session: session.clone(),
                    last_rx_us: rx_ts_us,
                    last_input_seq: None,
                })
            };

            if let Some(old) = prev {
                if old.session.peer != src {
                    send_ctrl_raw(
                        sock,
                        state,
                        old.session.peer,
                        old.session.session_id,
                        &ControlMessage::Disconnect(DisconnectReason::ReplacedByNewSession),
                        HeaderFlags::empty(),
                    );
                }
                let _ = event_tx.try_send(TransportEvent::SessionEnded {
                    session_id: old.session.session_id,
                    reason: DisconnectReason::ReplacedByNewSession,
                });
            }

            let ack = ControlMessage::HelloAck(HelloAck {
                accepted: true,
                reject_code: 0,
                session_id: new_id,
                width: width as u16,
                height: height as u16,
                fps_num: fps_num as u16,
                fps_den: fps_den as u16,
                codec,
                pixel_format,
                bitrate_kbps,
                mtu,
                audio_enabled,
                audio_frame_duration: hello.audio_frame_duration,
                capabilities: srv_caps,
            });
            send_ctrl_raw(sock, state, src, new_id, &ack, HeaderFlags::IS_ACK);

            info!(
                session_id = new_id,
                peer = %src,
                client = %session.client_name,
                width,
                height,
                fps = fps_num as f64 / fps_den.max(1) as f64,
                bitrate_kbps,
                pll = negotiated_caps.vsync_phase_feedback,
                "Waydeck native session established"
            );
            let _ = event_tx.try_send(TransportEvent::SessionStarted(session));
        }
        ControlMessage::VsyncFeedback(fb) => {
            let valid = {
                let mut guard = state.peer.lock().unwrap();
                if let Some(active) = guard.as_mut()
                    && active.session.session_id == hdr.session_id
                    && active.session.peer == src
                {
                    active.last_rx_us = rx_ts_us;
                    true
                } else {
                    false
                }
            };
            if valid {
                let _ = event_tx.try_send(TransportEvent::VsyncFeedback(fb));
            }
        }
        ControlMessage::VideoNack(nack) => {
            let valid = {
                let mut guard = state.peer.lock().unwrap();
                if let Some(active) = guard.as_mut()
                    && active.session.session_id == hdr.session_id
                    && active.session.peer == src
                {
                    active.last_rx_us = rx_ts_us;
                    true
                } else {
                    false
                }
            };
            if valid {
                let _ = event_tx.try_send(TransportEvent::VideoNack {
                    frame_id: nack.frame_id,
                    missing_slices: nack.missing_bitmap.count_ones(),
                    request_idr: nack.request_idr,
                });
            }
        }
        ControlMessage::BitrateHint(hint) => {
            let valid = {
                let mut guard = state.peer.lock().unwrap();
                if let Some(active) = guard.as_mut()
                    && active.session.session_id == hdr.session_id
                    && active.session.peer == src
                {
                    active.last_rx_us = rx_ts_us;
                    true
                } else {
                    false
                }
            };
            if valid {
                let _ = event_tx.try_send(TransportEvent::BitrateHint(hint));
            }
        }
        ControlMessage::KeepAlive => {
            let mut guard = state.peer.lock().unwrap();
            if let Some(active) = guard.as_mut()
                && active.session.session_id == hdr.session_id
                && active.session.peer == src
            {
                active.last_rx_us = rx_ts_us;
            }
        }
        ControlMessage::Disconnect(reason) => {
            let removed = {
                let mut guard = state.peer.lock().unwrap();
                if let Some(active) = guard.as_ref()
                    && active.session.session_id == hdr.session_id
                    && active.session.peer == src
                {
                    guard.take().map(|a| a.session)
                } else {
                    None
                }
            };
            if let Some(sess) = removed {
                info!(session_id = sess.session_id, peer = %src, ?reason, "client disconnected");
                let _ = event_tx.try_send(TransportEvent::SessionEnded {
                    session_id: sess.session_id,
                    reason,
                });
            }
        }
        ControlMessage::ListApps => {
            // Works both pre-session (Wolf-style app selector UI before streaming) and in-session.
            let _ = event_tx.try_send(TransportEvent::ListApps {
                peer: src,
                session_id: hdr.session_id,
            });
        }
        ControlMessage::LaunchApp(req) => {
            let valid = {
                let mut guard = state.peer.lock().unwrap();
                if let Some(active) = guard.as_mut()
                    && active.session.session_id == hdr.session_id
                    && active.session.peer == src
                {
                    active.last_rx_us = rx_ts_us;
                    true
                } else {
                    false
                }
            };
            if valid {
                let _ = event_tx.try_send(TransportEvent::LaunchApp { app_id: req.app_id });
            }
        }
        ControlMessage::StopApp => {
            // Allow StopApp both in-session AND pre-session (from the client's Console UI
            // when the user disconnected the stream earlier and now wants to quit the running game).
            let valid = {
                let mut guard = state.peer.lock().unwrap();
                match guard.as_mut() {
                    Some(active) => {
                        if active.session.session_id == hdr.session_id && active.session.peer == src
                        {
                            active.last_rx_us = rx_ts_us;
                            true
                        } else {
                            false
                        }
                    }
                    None => true,
                }
            };
            if valid {
                let _ = event_tx.try_send(TransportEvent::StopApp);
            }
        }
        ControlMessage::ControlAck(_)
        | ControlMessage::HelloAck(_)
        | ControlMessage::ClockPong(_)
        | ControlMessage::ServerTelemetry(_)
        | ControlMessage::AppList(_)
        | ControlMessage::AppStatus(_) => {}
    }
}
