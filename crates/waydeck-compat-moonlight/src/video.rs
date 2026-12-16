use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use reed_solomon_erasure::galois_8::ReedSolomon;
use tracing::{debug, info, warn};

const RTP_FIXED_LEN: usize = 12;
const RTP_EXT_LEN: usize = 4;
const RTP_HEADER_LEN: usize = RTP_FIXED_LEN + RTP_EXT_LEN; // 16
const NV_VIDEO_PACKET_LEN: usize = 16;
const FRAME_HEADER_LEN: usize = 8;

const RTP_FLAG_V2_EXT: u8 = 0x90; // V=2 (0x80) | Extension (0x10)
const FLAG_CONTAINS_PIC_DATA: u8 = 0x01;
const FLAG_EOF: u8 = 0x02;
const FLAG_SOF: u8 = 0x04;

/// Maximum data shards per single FEC block (matches Sunshine / moonlight-common-c).
const MAX_DATA_SHARDS_PER_BLOCK: usize = 200;
const MAX_TOTAL_SHARDS: usize = 255;

#[derive(Debug, Clone, Copy)]
pub struct VideoStreamParams {
    pub packet_size: usize,
    pub fec_percentage: u8,
    pub min_required_fec_packets: usize,
    pub fps_num: u32,
    pub fps_den: u32,
    /// Spread packet sends across this fraction of a frame period (capped at `max_pacing_us`)
    /// to eliminate micro-burst router/Wi-Fi queue jitter.
    pub pacing_fraction: f64,
    pub max_pacing_us: u64,
}

impl Default for VideoStreamParams {
    fn default() -> Self {
        Self {
            packet_size: 1392,
            fec_percentage: 20,
            min_required_fec_packets: 2,
            fps_num: 60,
            fps_den: 1,
            pacing_fraction: 0.25,
            max_pacing_us: 2500,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VideoSendResult {
    pub packets_sent: usize,
    pub bytes_sent: usize,
    pub fec_k: u16,
    pub fec_m: u16,
}

struct VideoTxState {
    peer: Option<SocketAddr>,
    expected_ping: Option<[u8; 16]>,
    params: VideoStreamParams,
    rtp_seq: u16,
    stream_packet_index: u32,
    frame_index: u32,
    first_frame_ts_us: Option<u64>,
}

/// UDP Video RTP + `NV_VIDEO_PACKET` + Reed-Solomon FEC + micro-burst packet pacer (default port 47998).
pub struct MoonlightVideoSender {
    socket: Arc<UdpSocket>,
    state: Arc<Mutex<VideoTxState>>,
    running: Arc<AtomicBool>,
    ping_thread: Option<JoinHandle<()>>,
}

impl MoonlightVideoSender {
    pub fn bind(bind_addr: SocketAddr) -> Result<Self> {
        let socket = UdpSocket::bind(bind_addr)
            .with_context(|| format!("failed to bind Moonlight video UDP socket on {bind_addr}"))?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        // Enlarge kernel UDP send buffer to absorb large keyframes smoothly.
        let _ = set_udp_sndbuf(&socket, 4 * 1024 * 1024);

        let socket = Arc::new(socket);
        let state = Arc::new(Mutex::new(VideoTxState {
            peer: None,
            expected_ping: None,
            params: VideoStreamParams::default(),
            rtp_seq: 1,
            stream_packet_index: 0,
            frame_index: 1,
            first_frame_ts_us: None,
        }));
        let running = Arc::new(AtomicBool::new(true));

        let rx_sock = Arc::clone(&socket);
        let rx_state = Arc::clone(&state);
        let rx_run = Arc::clone(&running);
        let ping_thread = thread::Builder::new()
            .name("moonlight-video-ping".into())
            .spawn(move || {
                let mut buf = [0u8; 256];
                while rx_run.load(Ordering::Relaxed) {
                    match rx_sock.recv_from(&mut buf) {
                        Ok((n, src)) => {
                            let mut st = rx_state.lock().unwrap();
                            let matched = if let Some(exp) = st.expected_ping {
                                (n >= 16 && buf[..16] == exp)
                                    || (n == 4 && &buf[..4] == b"PING")
                            } else {
                                n >= 4
                            };
                            if matched && st.peer != Some(src) {
                                info!(%src, "learned Moonlight video UDP peer from ping");
                                st.peer = Some(src);
                            }
                        }
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(e) => {
                            if rx_run.load(Ordering::Relaxed) {
                                debug!(error = %e, "Moonlight video ping recv error");
                            }
                        }
                    }
                }
            })?;

        Ok(Self {
            socket,
            state,
            running,
            ping_thread: Some(ping_thread),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    pub fn prepare_session(&self, expected_ping: [u8; 16], params: VideoStreamParams) {
        let mut st = self.state.lock().unwrap();
        st.peer = None;
        st.expected_ping = Some(expected_ping);
        st.params = params;
        st.rtp_seq = 1;
        st.stream_packet_index = 0;
        st.frame_index = 1;
        st.first_frame_ts_us = None;
    }

    /// Tune kernel UDP `SO_SNDBUF` for the active link regime so congested WAN uplinks
    /// cannot build multi-second socket queue bufferbloat behind stale frames.
    pub fn set_send_buffer_bytes(&self, bytes: i32) {
        let _ = set_udp_sndbuf(&self.socket, bytes.clamp(64 * 1024, 4 * 1024 * 1024));
    }

    pub fn clear_session(&self) {
        let mut st = self.state.lock().unwrap();
        st.peer = None;
        st.expected_ping = None;
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.state.lock().unwrap().peer
    }

    pub fn current_params(&self) -> VideoStreamParams {
        self.state.lock().unwrap().params
    }

    /// Live-update micro-burst pacing and FEC parameters without interrupting an active stream.
    pub fn update_live_params(
        &self,
        pacing_fraction: Option<f64>,
        max_pacing_us: Option<u64>,
        fec_percentage: Option<u8>,
        min_required_fec_packets: Option<usize>,
    ) -> VideoStreamParams {
        let mut st = self.state.lock().unwrap();
        if let Some(frac) = pacing_fraction {
            st.params.pacing_fraction = frac.clamp(0.0, 0.85);
        }
        if let Some(max_us) = max_pacing_us {
            st.params.max_pacing_us = max_us.min(16_000);
        }
        if let Some(pct) = fec_percentage {
            st.params.fec_percentage = pct.min(50);
        }
        if let Some(min_fec) = min_required_fec_packets {
            st.params.min_required_fec_packets = min_fec.min(10);
        }
        st.params
    }

    /// Packetize and pace an encoded Annex-B (HEVC/H.264) or OBU (AV1) frame to Moonlight.
    pub fn send_frame(
        &self,
        payload: &[u8],
        is_keyframe: bool,
        render_done_us: u64,
        host_processing_us: u64,
    ) -> Result<VideoSendResult> {
        if payload.is_empty() {
            return Ok(VideoSendResult::default());
        }

        let (peer, params, frame_index, rtp_timestamp, start_seq, start_spi) = {
            let mut st = self.state.lock().unwrap();
            let Some(peer) = st.peer else {
                return Ok(VideoSendResult::default());
            };
            let base_ts = *st.first_frame_ts_us.get_or_insert(render_done_us);
            let delta_us = render_done_us.saturating_sub(base_ts);
            // 90 kHz RTP clock
            let rtp_ts = ((delta_us.saturating_mul(90)) / 1000) as u32;
            let fi = st.frame_index;
            st.frame_index = st.frame_index.wrapping_add(1);
            if st.frame_index == 0 {
                st.frame_index = 1;
            }
            (peer, st.params, fi, rtp_ts, st.rtp_seq, st.stream_packet_index)
        };

        let packet_size = params.packet_size.clamp(512, 1456) & !0x0f; // 16-byte aligned
        let data_per_pkt = packet_size.saturating_sub(NV_VIDEO_PACKET_LEN);
        if data_per_pkt <= FRAME_HEADER_LEN {
            return Ok(VideoSendResult::default());
        }

        // Prepend Moonlight's 8-byte frame header before the bitstream.
        let total_stream_len = FRAME_HEADER_LEN + payload.len();
        let total_data_packets = total_stream_len.div_ceil(data_per_pkt);
        let last_pkt_payload_len = {
            let rem = total_stream_len % data_per_pkt;
            if rem == 0 { data_per_pkt } else { rem }
        };

        let host_latency_tenth_ms = ((host_processing_us / 100).min(u16::MAX as u64)) as u16;
        let frame_type: u8 = if is_keyframe { 2 } else { 1 };
        let mut frame_hdr = [0u8; FRAME_HEADER_LEN];
        frame_hdr[0] = 0x01; // 8-byte header marker (for appversion 7.1.431.-1)
        frame_hdr[1..3].copy_from_slice(&host_latency_tenth_ms.to_le_bytes());
        frame_hdr[3] = frame_type;
        frame_hdr[4..6].copy_from_slice(&(last_pkt_payload_len as u16).to_le_bytes());

        // Split into up to 4 multi-FEC blocks (Moonlight supports 2-bit block index: max 4 blocks).
        let num_blocks = total_data_packets.div_ceil(MAX_DATA_SHARDS_PER_BLOCK).min(4);
        let last_block_idx = (num_blocks - 1) as u8;
        let shards_per_block_base = total_data_packets.div_ceil(num_blocks);

        // Build all packets for this frame (data + optional RS parity), then pace them smoothly!
        let mut out_packets: Vec<Vec<u8>> = Vec::with_capacity(total_data_packets + 32);
        let mut cur_seq = start_seq;
        let mut cur_spi = start_spi;
        let mut stream_offset = 0usize;
        let mut total_k = 0usize;
        let mut total_m = 0usize;

        for block_idx in 0..num_blocks {
            let remaining_pkts = total_data_packets - (stream_offset / data_per_pkt);
            let block_k = if block_idx == num_blocks - 1 {
                remaining_pkts
            } else {
                shards_per_block_base.min(remaining_pkts)
            };
            if block_k == 0 {
                break;
            }

            // Determine FEC percentage for this block so k + m <= 255.
            let (fec_pct, block_m) = compute_block_fec(
                block_k,
                params.fec_percentage,
                params.min_required_fec_packets,
            );
            let multi_fec_blocks = ((last_block_idx & 0x3) << 6) | ((block_idx as u8 & 0x3) << 4);
            let shard_len = RTP_HEADER_LEN + packet_size;

            let mut block_shards: Vec<Vec<u8>> = Vec::with_capacity(block_k + block_m);

            for idx_in_block in 0..block_k {
                let is_first_of_frame = block_idx == 0 && idx_in_block == 0;
                let is_last_of_frame =
                    block_idx == num_blocks - 1 && idx_in_block == block_k - 1;

                let mut flags = FLAG_CONTAINS_PIC_DATA;
                if is_first_of_frame {
                    flags |= FLAG_SOF;
                }
                if is_last_of_frame {
                    flags |= FLAG_EOF;
                }

                let fec_info: u32 = ((block_k as u32 & 0x3ff) << 22)
                    | ((idx_in_block as u32 & 0x3ff) << 12)
                    | ((fec_pct as u32 & 0xff) << 4);

                let chunk_end = (stream_offset + data_per_pkt).min(total_stream_len);
                let chunk_len = chunk_end - stream_offset;

                // Allocate full shard_len zero-padded for RS encoding, track actual wire_len.
                let mut pkt = vec![0u8; shard_len];
                write_rtp_header(&mut pkt, cur_seq, rtp_timestamp);
                write_nv_video_packet(
                    &mut pkt[RTP_HEADER_LEN..],
                    (cur_spi & 0x00ff_ffff) << 8,
                    frame_index,
                    flags,
                    0,
                    0x10,
                    multi_fec_blocks,
                    fec_info,
                );

                // Copy slice from virtual `[frame_hdr || payload]` buffer.
                let dest = &mut pkt[RTP_HEADER_LEN + NV_VIDEO_PACKET_LEN
                    ..RTP_HEADER_LEN + NV_VIDEO_PACKET_LEN + chunk_len];
                copy_frame_slice(&frame_hdr, payload, stream_offset, dest);

                stream_offset = chunk_end;
                cur_seq = cur_seq.wrapping_add(1);
                cur_spi = cur_spi.wrapping_add(1);

                // Push wire-sized data packet to send list, keep zero-padded shard for RS if block_m > 0.
                let wire_len = RTP_HEADER_LEN + NV_VIDEO_PACKET_LEN + chunk_len;
                if block_m > 0 {
                    out_packets.push(pkt[..wire_len].to_vec());
                    block_shards.push(pkt);
                } else {
                    pkt.truncate(wire_len);
                    out_packets.push(pkt);
                }
            }

            if block_m > 0 {
                // Allocate parity shards and compute Reed-Solomon GF(2^8) parity.
                for _ in 0..block_m {
                    block_shards.push(vec![0u8; shard_len]);
                }
                match ReedSolomon::new(block_k, block_m) {
                    Ok(rs) => {
                        if let Err(e) = rs.encode(&mut block_shards) {
                            warn!(error = %e, block_k, block_m, "RS video FEC encode failed");
                        } else {
                            for p_idx in 0..block_m {
                                let fec_index = block_k + p_idx;
                                let fec_info: u32 = ((block_k as u32 & 0x3ff) << 22)
                                    | ((fec_index as u32 & 0x3ff) << 12)
                                    | ((fec_pct as u32 & 0xff) << 4);

                                let mut parity = std::mem::take(&mut block_shards[fec_index]);
                                // Overwrite ONLY RTP header + frameIndex + multiFec* + fecInfo
                                // (preserving streamPacketIndex/flags/payload parity bytes per RtpVideoQueue.c!)
                                write_rtp_header(&mut parity, cur_seq, rtp_timestamp);
                                parity[RTP_HEADER_LEN + 4..RTP_HEADER_LEN + 8]
                                    .copy_from_slice(&frame_index.to_le_bytes());
                                parity[RTP_HEADER_LEN + 10] = 0x10;
                                parity[RTP_HEADER_LEN + 11] = multi_fec_blocks;
                                parity[RTP_HEADER_LEN + 12..RTP_HEADER_LEN + 16]
                                    .copy_from_slice(&fec_info.to_le_bytes());

                                cur_seq = cur_seq.wrapping_add(1);
                                out_packets.push(parity);
                            }
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, block_k, block_m, "failed to create ReedSolomon encoder");
                    }
                }
            }

            total_k += block_k;
            total_m += block_m;
        }

        // Persist updated sequence counters.
        {
            let mut st = self.state.lock().unwrap();
            st.rtp_seq = cur_seq;
            st.stream_packet_index = cur_spi;
        }

        // Smoothness-first micro-burst pacing:
        // Spread multi-packet frames evenly across a short bounded pacing window
        // so keyframes and high-bitrate P-frames never spike router/Wi-Fi queues.
        let pkt_count = out_packets.len();
        let frame_period_us = if params.fps_num > 0 {
            (1_000_000u64.saturating_mul(params.fps_den.max(1) as u64)) / (params.fps_num as u64)
        } else {
            16_667
        };
        let pacing_window_us = if is_keyframe && pkt_count >= 12 {
            // Smooth large keyframes across ~55% of a frame period so WAN/VPN TBF queues
            // are not overwhelmed by a single keyframe micro-burst.
            let idr_frac = params.pacing_fraction.max(0.55);
            let idr_cap = 9_000u64.max(params.max_pacing_us);
            ((frame_period_us as f64 * idr_frac) as u64).min(idr_cap)
        } else if pkt_count >= 6 {
            ((frame_period_us as f64 * params.pacing_fraction) as u64).min(params.max_pacing_us)
        } else {
            0
        };

        let t_start = Instant::now();
        let mut bytes_sent = 0usize;
        for (i, pkt) in out_packets.iter().enumerate() {
            if pacing_window_us > 0 && i > 0 {
                let target_us = (pacing_window_us * i as u64) / (pkt_count as u64);
                pace_until(t_start, target_us);
            }
            if let Ok(n) = self.socket.send_to(pkt, peer) {
                bytes_sent += n;
            }
        }

        Ok(VideoSendResult {
            packets_sent: pkt_count,
            bytes_sent,
            fec_k: total_k as u16,
            fec_m: total_m as u16,
        })
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for MoonlightVideoSender {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(h) = self.ping_thread.take() {
            let _ = h.join();
        }
    }
}

fn compute_block_fec(block_k: usize, requested_pct: u8, min_fec_pkts: usize) -> (u8, usize) {
    if requested_pct == 0 || block_k == 0 || block_k >= MAX_TOTAL_SHARDS {
        return (0, 0);
    }
    let mut pct = requested_pct.min(100);
    let mut m = (block_k * pct as usize).div_ceil(100);
    if m < min_fec_pkts && block_k + min_fec_pkts <= MAX_TOTAL_SHARDS {
        // Bump pct minimally so client's `(k * pct + 99) / 100` matches `m`!
        let needed_pct = ((min_fec_pkts * 100).div_ceil(block_k)).min(100) as u8;
        pct = pct.max(needed_pct);
        m = (block_k * pct as usize).div_ceil(100);
    }
    while block_k + m > MAX_TOTAL_SHARDS && pct > 0 {
        pct -= 1;
        m = (block_k * pct as usize).div_ceil(100);
    }
    if block_k + m > MAX_TOTAL_SHARDS {
        return (0, 0);
    }
    (pct, m)
}

fn write_rtp_header(buf: &mut [u8], seq: u16, timestamp: u32) {
    buf[0] = RTP_FLAG_V2_EXT;
    buf[1] = 0x00; // video payload type 0
    buf[2..4].copy_from_slice(&seq.to_be_bytes());
    buf[4..8].copy_from_slice(&timestamp.to_be_bytes());
    buf[8..12].copy_from_slice(&0u32.to_be_bytes()); // ssrc = 0
    buf[12..16].copy_from_slice(&0u32.to_be_bytes()); // 4-byte RTP extension placeholder
}

#[allow(clippy::too_many_arguments)]
fn write_nv_video_packet(
    buf: &mut [u8],
    stream_packet_index: u32,
    frame_index: u32,
    flags: u8,
    extra_flags: u8,
    multi_fec_flags: u8,
    multi_fec_blocks: u8,
    fec_info: u32,
) {
    buf[0..4].copy_from_slice(&stream_packet_index.to_le_bytes());
    buf[4..8].copy_from_slice(&frame_index.to_le_bytes());
    buf[8] = flags;
    buf[9] = extra_flags;
    buf[10] = multi_fec_flags;
    buf[11] = multi_fec_blocks;
    buf[12..16].copy_from_slice(&fec_info.to_le_bytes());
}

fn copy_frame_slice(hdr: &[u8], payload: &[u8], offset: usize, dest: &mut [u8]) {
    let mut written = 0usize;
    let mut pos = offset;
    if pos < hdr.len() {
        let take = (hdr.len() - pos).min(dest.len());
        dest[..take].copy_from_slice(&hdr[pos..pos + take]);
        written += take;
        pos += take;
    }
    if written < dest.len() {
        let p_off = pos - hdr.len();
        let take = dest.len() - written;
        dest[written..].copy_from_slice(&payload[p_off..p_off + take]);
    }
}

fn pace_until(start: Instant, target_us: u64) {
    loop {
        let elapsed = start.elapsed().as_micros() as u64;
        if elapsed >= target_us {
            break;
        }
        let remain = target_us - elapsed;
        if remain > 200 {
            thread::sleep(Duration::from_micros(remain - 100));
        } else {
            std::hint::spin_loop();
        }
    }
}

#[cfg(unix)]
fn set_udp_sndbuf(sock: &UdpSocket, size: i32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            &size as *const i32 as *const libc::c_void,
            std::mem::size_of::<i32>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fec_percentage_matches_moonlight_formula() {
        for k in [1usize, 5, 20, 80, 200] {
            let (pct, m) = compute_block_fec(k, 20, 2);
            // Moonlight computes: (k * pct + 99) / 100
            let moonlight_m = (k * pct as usize + 99) / 100;
            assert_eq!(m, moonlight_m, "mismatch for k={k}");
            assert!(k + m <= 255);
        }
    }
}
