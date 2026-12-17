use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use waydeck_proto::{AudioFrameDuration, PixelFormat, VideoCodec};
use tracing::{debug, info, warn};

use crate::crypto::{hex_encode, random_bytes};

/// Sunshine feature & encryption flags (advertised in RTSP DESCRIBE SDP).
const SS_FF_PEN_TOUCH_EVENTS: u32 = 0x01;
const SS_FF_CONTROLLER_TOUCH_EVENTS: u32 = 0x02;
const SS_ENC_CONTROL_V2: u32 = 0x01;

#[derive(Debug, Clone)]
pub struct PendingLaunchParams {
    pub app_numeric_id: u32,
    pub app_id: String,
    pub client_name: String,
    pub rikey: [u8; 16],
    pub rikeyid: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub hdr_mode: bool,
}

#[derive(Debug, Clone)]
pub struct NegotiatedRtspSession {
    pub peer: SocketAddr,
    pub client_name: String,
    pub app_id: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub codec: VideoCodec,
    pub pixel_format: PixelFormat,
    pub bitrate_kbps: u32,
    pub packet_size: usize,
    pub fec_percentage: u8,
    pub min_required_fec_packets: usize,
    pub audio_channels: u8,
    pub audio_frame_duration: AudioFrameDuration,
    pub audio_encrypted: bool,
    pub control_enc_v2: bool,
    pub rikey: [u8; 16],
    pub rikeyid: u32,
    pub video_ping_payload: [u8; 16],
    pub audio_ping_payload: [u8; 16],
}

pub struct RtspServerConfig {
    pub bind_addr: SocketAddr,
    pub video_port: u16,
    pub audio_port: u16,
    pub control_port: u16,
    pub default_width: u32,
    pub default_height: u32,
    pub default_fps: u32,
    pub default_bitrate_kbps: u32,
}

struct RtspHandshakeState {
    session_token: String,
    negotiated: NegotiatedRtspSession,
}

/// RTSP/1.0 TCP server (default port 48010) implementing Moonlight's full handshake:
/// `OPTIONS -> DESCRIBE -> SETUP(audio, video, control) -> ANNOUNCE -> PLAY`.
///
/// Note: `moonlight-common-c` (`RtspConnection.c`) opens a fresh TCP connection for each
/// RTSP request and reads until the server closes the connection (EOF). Therefore handshake
/// state is preserved across connections and each handler closes its socket after replying.
pub struct MoonlightRtspServer {
    local_addr: SocketAddr,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MoonlightRtspServer {
    pub fn start(
        cfg: RtspServerConfig,
        pending_launch: Arc<Mutex<Option<PendingLaunchParams>>>,
        on_play: Arc<dyn Fn(NegotiatedRtspSession) + Send + Sync>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(cfg.bind_addr)
            .with_context(|| format!("failed to bind Moonlight RTSP TCP on {}", cfg.bind_addr))?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let running = Arc::new(AtomicBool::new(true));
        let loop_running = Arc::clone(&running);
        let cfg = Arc::new(cfg);
        let handshake_state: Arc<Mutex<Option<RtspHandshakeState>>> = Arc::new(Mutex::new(None));

        let thread = thread::Builder::new()
            .name("moonlight-rtsp".into())
            .spawn(move || {
                while loop_running.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            let cfg_c = Arc::clone(&cfg);
                            let pend_c = Arc::clone(&pending_launch);
                            let hs_c = Arc::clone(&handshake_state);
                            let on_play_c = Arc::clone(&on_play);
                            thread::spawn(move || {
                                if let Err(e) = handle_rtsp_request(
                                    stream, peer, cfg_c, pend_c, hs_c, on_play_c,
                                ) {
                                    debug!(%peer, error = %e, "RTSP request ended with error");
                                }
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => {
                            warn!(error = %e, "RTSP accept error");
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
            })?;

        Ok(Self {
            local_addr,
            running,
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for MoonlightRtspServer {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn new_handshake_state(
    peer: SocketAddr,
    cfg: &RtspServerConfig,
    pending_launch: &Mutex<Option<PendingLaunchParams>>,
) -> Result<RtspHandshakeState> {
    let launch = pending_launch
        .lock()
        .unwrap()
        .clone()
        .unwrap_or(PendingLaunchParams {
            app_numeric_id: 1,
            app_id: "default".into(),
            client_name: "Moonlight".into(),
            rikey: [0u8; 16],
            rikeyid: 0,
            width: cfg.default_width,
            height: cfg.default_height,
            fps: cfg.default_fps,
            hdr_mode: false,
        });

    let session_token = hex_encode(&random_bytes(8)?);
    let video_ping_raw: [u8; 16] = random_bytes(16)?.try_into().unwrap();
    let audio_ping_raw: [u8; 16] = random_bytes(16)?.try_into().unwrap();

    Ok(RtspHandshakeState {
        session_token,
        negotiated: NegotiatedRtspSession {
            peer,
            client_name: launch.client_name,
            app_id: launch.app_id,
            width: launch.width,
            height: launch.height,
            fps_num: launch.fps.max(1),
            fps_den: 1,
            codec: VideoCodec::Hevc,
            pixel_format: if launch.hdr_mode {
                PixelFormat::P010Bt2020
            } else {
                PixelFormat::Nv12LimitedBt709
            },
            bitrate_kbps: cfg.default_bitrate_kbps,
            packet_size: 1392,
            fec_percentage: 20,
            min_required_fec_packets: 2,
            audio_channels: 2,
            audio_frame_duration: AudioFrameDuration::Ms5,
            audio_encrypted: false,
            control_enc_v2: true,
            rikey: launch.rikey,
            rikeyid: launch.rikeyid,
            video_ping_payload: hex_ascii_16(&video_ping_raw),
            audio_ping_payload: hex_ascii_16(&audio_ping_raw),
        },
    })
}

fn handle_rtsp_request(
    mut stream: TcpStream,
    peer: SocketAddr,
    cfg: Arc<RtspServerConfig>,
    pending_launch: Arc<Mutex<Option<PendingLaunchParams>>>,
    handshake_state: Arc<Mutex<Option<RtspHandshakeState>>>,
    on_play: Arc<dyn Fn(NegotiatedRtspSession) + Send + Sync>,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let mut read_buf = Vec::with_capacity(8192);
    let Some((method, target, headers, body)) = read_rtsp_request(&mut stream, &mut read_buf)? else {
        return Ok(());
    };
    let cseq = headers.get("cseq").cloned().unwrap_or_else(|| "1".into());
    debug!(%peer, %method, %target, %cseq, "RTSP request");

    let response = match method.as_str() {
        "OPTIONS" => {
            // Start a fresh RTSP handshake state on OPTIONS.
            let fresh = new_handshake_state(peer, &cfg, &pending_launch)?;
            *handshake_state.lock().unwrap() = Some(fresh);
            format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: OPTIONS, DESCRIBE, SETUP, ANNOUNCE, PLAY, TEARDOWN\r\n\r\n"
            )
        }
        "DESCRIBE" => {
            let sdp = format!(
                "v=0\r\n\
                 o=- 0 0 IN IP4 0.0.0.0\r\n\
                 s=Waydeck Stream\r\n\
                 t=0 0\r\n\
                 a=x-ss-general.featureFlags:{}\r\n\
                 a=x-ss-general.encryptionSupported:{}\r\n\
                 a=x-ss-general.encryptionRequested:{}\r\n\
                 sprop-parameter-sets=AAAAAU\r\n\
                 a=fmtp:97 surround-params=611012345\r\n\
                 a=fmtp:97 surround-params=81101234567\r\n",
                SS_FF_PEN_TOUCH_EVENTS | SS_FF_CONTROLLER_TOUCH_EVENTS,
                SS_ENC_CONTROL_V2,
                SS_ENC_CONTROL_V2,
            );
            format!(
                "RTSP/1.0 200 OK\r\n\
                 CSeq: {cseq}\r\n\
                 Content-Type: application/sdp\r\n\
                 Content-Length: {}\r\n\r\n\
                 {sdp}",
                sdp.len()
            )
        }
        "SETUP" => {
            let mut guard = handshake_state.lock().unwrap();
            if guard.is_none() {
                *guard = Some(new_handshake_state(peer, &cfg, &pending_launch)?);
            }
            let st = guard.as_ref().unwrap();
            let (server_port, extra_hdr) = if target.contains("audio") {
                (
                    cfg.audio_port,
                    format!(
                        "Session: {};timeout=90\r\nX-SS-Ping-Payload: {}\r\n",
                        st.session_token,
                        String::from_utf8_lossy(&st.negotiated.audio_ping_payload)
                    ),
                )
            } else if target.contains("video") {
                (
                    cfg.video_port,
                    format!(
                        "Session: {};timeout=90\r\nX-SS-Ping-Payload: {}\r\n",
                        st.session_token,
                        String::from_utf8_lossy(&st.negotiated.video_ping_payload)
                    ),
                )
            } else {
                (
                    cfg.control_port,
                    format!("Session: {};timeout=90\r\n", st.session_token),
                )
            };
            format!(
                "RTSP/1.0 200 OK\r\n\
                 CSeq: {cseq}\r\n\
                 {extra_hdr}\
                 Transport: unicast;server_port={server_port}\r\n\r\n"
            )
        }
        "ANNOUNCE" => {
            let mut guard = handshake_state.lock().unwrap();
            if guard.is_none() {
                *guard = Some(new_handshake_state(peer, &cfg, &pending_launch)?);
            }
            let st = guard.as_mut().unwrap();
            let sdp_str = String::from_utf8_lossy(&body);
            parse_announce_sdp(&sdp_str, &mut st.negotiated);
            info!(
                %peer,
                res = format!(
                    "{}x{}@{}/{}",
                    st.negotiated.width, st.negotiated.height, st.negotiated.fps_num, st.negotiated.fps_den
                ),
                codec = ?st.negotiated.codec,
                pixel_format = ?st.negotiated.pixel_format,
                bitrate_kbps = st.negotiated.bitrate_kbps,
                packet_size = st.negotiated.packet_size,
                fec_pct = st.negotiated.fec_percentage,
                audio_enc = st.negotiated.audio_encrypted,
                ctrl_v2 = st.negotiated.control_enc_v2,
                "Moonlight RTSP ANNOUNCE parsed"
            );
            format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: {}\r\n\r\n",
                st.session_token
            )
        }
        "PLAY" => {
            let (session_token, neg) = {
                let mut guard = handshake_state.lock().unwrap();
                if guard.is_none() {
                    *guard = Some(new_handshake_state(peer, &cfg, &pending_launch)?);
                }
                let st = guard.as_ref().unwrap();
                (st.session_token.clone(), st.negotiated.clone())
            };
            on_play(neg);
            format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: {session_token}\r\n\r\n")
        }
        _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"),
    };

    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

/// Convert 16 random bytes into 16 uppercase hex ASCII characters (Moonlight `X-SS-Ping-Payload` is 16 bytes!).
fn hex_ascii_16(raw: &[u8; 16]) -> [u8; 16] {
    let hex = hex_encode(&raw[..8]);
    let mut out = [0u8; 16];
    out.copy_from_slice(&hex.as_bytes()[..16]);
    out
}

fn parse_announce_sdp(sdp: &str, out: &mut NegotiatedRtspSession) {
    let mut csc_mode: Option<u32> = None;
    let mut dynamic_range: u32 = 0;
    // Moonlight sends two bitrate attributes: `x-nv-vqos[0].bw.maximumBitrateKbps`
    // carries the encoder budget after its own FEC/audio headroom, while
    // `x-ml-video.configuredBitrateKbps` is the bitrate the user actually selected in
    // the client UI. The latter is the authoritative total network budget; older/non-
    // Moonlight clients may only send the former.
    let mut maximum_bitrate_kbps: Option<u32> = None;
    let mut configured_bitrate_kbps: Option<u32> = None;

    for raw_line in sdp.lines() {
        let line = raw_line.trim();
        let Some(rest) = line.strip_prefix("a=") else {
            continue;
        };
        let Some((key, val_raw)) = rest.split_once(':') else {
            continue;
        };
        let val = val_raw.trim();
        match key {
            "x-nv-video[0].clientViewportWd" => {
                if let Ok(v) = val.parse::<u32>()
                    && v >= 320
                {
                    out.width = v;
                }
            }
            "x-nv-video[0].clientViewportHt" => {
                if let Ok(v) = val.parse::<u32>()
                    && v >= 240
                {
                    out.height = v;
                }
            }
            "x-nv-video[0].maxFPS" => {
                if let Ok(v) = val.parse::<u32>()
                    && v > 0
                {
                    out.fps_num = v;
                    out.fps_den = 1;
                }
            }
            "x-nv-video[0].packetSize" => {
                if let Ok(v) = val.parse::<usize>()
                    && (512..=1456).contains(&v)
                {
                    out.packet_size = v;
                }
            }
            "x-nv-vqos[0].bitStreamFormat" => match val.parse::<u32>().unwrap_or(1) {
                0 => out.codec = VideoCodec::H264,
                1 => out.codec = VideoCodec::Hevc,
                2 => out.codec = VideoCodec::Av1,
                _ => out.codec = VideoCodec::Hevc,
            },
            "x-nv-vqos[0].bw.maximumBitrateKbps" => {
                if let Ok(v) = val.parse::<u32>()
                    && v >= 500
                {
                    maximum_bitrate_kbps = Some(v);
                }
            }
            "x-ml-video.configuredBitrateKbps" => {
                if let Ok(v) = val.parse::<u32>()
                    && v >= 500
                {
                    configured_bitrate_kbps = Some(v);
                }
            }
            "x-nv-vqos[0].fec.repairPercent" => {
                if let Ok(v) = val.parse::<u8>() {
                    out.fec_percentage = v.min(50);
                }
            }
            "x-nv-vqos[0].fec.minRequiredFecPackets" => {
                if let Ok(v) = val.parse::<usize>() {
                    out.min_required_fec_packets = v.min(10);
                }
            }
            "x-nv-video[0].dynamicRangeMode" => {
                dynamic_range = val.parse::<u32>().unwrap_or(0);
            }
            "x-nv-video[0].encoderCscMode" => {
                csc_mode = val.parse::<u32>().ok();
            }
            "x-nv-audio.surround.numChannels" => {
                if let Ok(v) = val.parse::<u8>()
                    && v >= 2
                {
                    out.audio_channels = v;
                }
            }
            "x-nv-aqos.packetDuration" => {
                out.audio_frame_duration = AudioFrameDuration::Ms5;
            }
            "x-nv-general.featureFlags" => {
                if let Ok(flags) = val.parse::<u32>()
                    && (flags & 0x20) != 0
                {
                    out.audio_encrypted = true;
                }
            }
            "x-ss-general.encryptionEnabled" => {
                if let Ok(flags) = val.parse::<u32>() {
                    out.control_enc_v2 = (flags & SS_ENC_CONTROL_V2) != 0;
                    if (flags & 0x04) != 0 {
                        out.audio_encrypted = true;
                    }
                }
            }
            _ => {}
        }
    }

    if dynamic_range != 0 {
        out.pixel_format = PixelFormat::P010Bt2020;
    } else if let Some(csc) = csc_mode {
        out.pixel_format = match csc {
            1 => PixelFormat::Nv12FullBt601,
            4 | 5 => PixelFormat::P010Bt2020,
            _ => PixelFormat::Nv12LimitedBt709,
        };
    }

    if let Some(configured) = configured_bitrate_kbps.or(maximum_bitrate_kbps) {
        out.bitrate_kbps = configured;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn base_session() -> NegotiatedRtspSession {
        NegotiatedRtspSession {
            peer: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345),
            client_name: "Moonlight".into(),
            app_id: "test".into(),
            width: 1280,
            height: 720,
            fps_num: 60,
            fps_den: 1,
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12LimitedBt709,
            bitrate_kbps: 20_000,
            packet_size: 1392,
            fec_percentage: 20,
            min_required_fec_packets: 2,
            audio_channels: 2,
            audio_frame_duration: AudioFrameDuration::Ms5,
            audio_encrypted: false,
            control_enc_v2: true,
            rikey: [0u8; 16],
            rikeyid: 0,
            video_ping_payload: [0u8; 16],
            audio_ping_payload: [0u8; 16],
        }
    }

    #[test]
    fn configured_bitrate_wins_over_encoder_budget_regardless_of_order() {
        let mut first = base_session();
        parse_announce_sdp(
            "a=x-ml-video.configuredBitrateKbps:4000\r\n\
             a=x-nv-vqos[0].bw.maximumBitrateKbps:3200\r\n",
            &mut first,
        );
        assert_eq!(first.bitrate_kbps, 4000);

        let mut second = base_session();
        parse_announce_sdp(
            "a=x-nv-vqos[0].bw.maximumBitrateKbps:2700\r\n\
             a=x-ml-video.configuredBitrateKbps:4000\r\n",
            &mut second,
        );
        assert_eq!(second.bitrate_kbps, 4000);
    }

    #[test]
    fn legacy_client_falls_back_to_maximum_bitrate() {
        let mut session = base_session();
        parse_announce_sdp(
            "a=x-nv-vqos[0].bw.maximumBitrateKbps:4500\r\n",
            &mut session,
        );
        assert_eq!(session.bitrate_kbps, 4500);
    }
}

#[allow(clippy::type_complexity)]
fn read_rtsp_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<Option<(String, String, HashMap<String, String>, Vec<u8>)>> {
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_double_crlf(buf) {
            break pos;
        }
        let n = match stream.read(&mut tmp) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 256 * 1024 {
            anyhow::bail!("RTSP header exceeded 256 KiB");
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_str.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_uppercase();
    let target = parts.next().unwrap_or("/").to_owned();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let body_start = header_end + 4;
    let total_needed = body_start + content_len;
    while buf.len() < total_needed {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }

    let body_end = total_needed.min(buf.len());
    let body = buf[body_start..body_end].to_vec();
    buf.drain(..body_end);

    Ok(Some((method, target, headers, body)))
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}
