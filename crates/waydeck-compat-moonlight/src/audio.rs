use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use reed_solomon_erasure::galois_8::ReedSolomon;
use tracing::{debug, info, warn};

use crate::crypto::aes_cbc_encrypt;

const RTP_AUDIO_PT: u8 = 97;
const RTP_AUDIO_FEC_PT: u8 = 127;
const RTPA_DATA_SHARDS: usize = 4;
const RTPA_FEC_SHARDS: usize = 2;

#[derive(Debug, Clone, Copy)]
pub struct AudioSessionCrypto {
    pub rikey: [u8; 16],
    pub rikeyid: u32,
    pub encrypted: bool,
}

struct AudioTxState {
    peer: Option<SocketAddr>,
    expected_ping: Option<[u8; 16]>,
    crypto: Option<AudioSessionCrypto>,
    rtp_seq: u16,
    rtp_timestamp: u32,
    ssrc: u32,
    fec_block_shards: Vec<Vec<u8>>,
    fec_base_seq: u16,
    fec_base_ts: u32,
}

/// UDP Audio RTP + Opus + AES-128-CBC + 4+2 RS-FEC sender (default port 48000).
pub struct MoonlightAudioSender {
    socket: Arc<UdpSocket>,
    state: Arc<Mutex<AudioTxState>>,
    rs: ReedSolomon,
    running: Arc<AtomicBool>,
    ping_thread: Option<JoinHandle<()>>,
}

impl MoonlightAudioSender {
    pub fn bind(bind_addr: SocketAddr) -> Result<Self> {
        let socket = UdpSocket::bind(bind_addr)
            .with_context(|| format!("failed to bind Moonlight audio UDP socket on {bind_addr}"))?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;

        let rs = ReedSolomon::new(RTPA_DATA_SHARDS, RTPA_FEC_SHARDS)
            .context("failed to initialize 4+2 audio Reed-Solomon encoder")?;

        let socket = Arc::new(socket);
        let state = Arc::new(Mutex::new(AudioTxState {
            peer: None,
            expected_ping: None,
            crypto: None,
            rtp_seq: 0,
            rtp_timestamp: 0,
            ssrc: 0,
            fec_block_shards: Vec::with_capacity(RTPA_DATA_SHARDS),
            fec_base_seq: 0,
            fec_base_ts: 0,
        }));
        let running = Arc::new(AtomicBool::new(true));

        let rx_sock = Arc::clone(&socket);
        let rx_state = Arc::clone(&state);
        let rx_run = Arc::clone(&running);
        let ping_thread = thread::Builder::new()
            .name("moonlight-audio-ping".into())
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
                                info!(%src, "learned Moonlight audio UDP peer from ping");
                                st.peer = Some(src);
                            }
                        }
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(e) => {
                            if rx_run.load(Ordering::Relaxed) {
                                debug!(error = %e, "Moonlight audio ping recv error");
                            }
                        }
                    }
                }
            })?;

        Ok(Self {
            socket,
            state,
            rs,
            running,
            ping_thread: Some(ping_thread),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    pub fn prepare_session(&self, expected_ping: [u8; 16], crypto: AudioSessionCrypto) {
        let mut st = self.state.lock().unwrap();
        st.peer = None;
        st.expected_ping = Some(expected_ping);
        st.crypto = Some(crypto);
        st.rtp_seq = 0;
        st.rtp_timestamp = 0;
        st.ssrc = 0;
        st.fec_block_shards.clear();
        st.fec_base_seq = 0;
        st.fec_base_ts = 0;
    }

    pub fn clear_session(&self) {
        let mut st = self.state.lock().unwrap();
        st.peer = None;
        st.expected_ping = None;
        st.crypto = None;
        st.fec_block_shards.clear();
    }

    /// Send one Opus frame (typically 5ms = 240 samples @ 48 kHz) over Moonlight Audio RTP.
    pub fn send_opus(&self, opus_payload: &[u8], frame_samples: u16) -> Result<()> {
        if opus_payload.is_empty() {
            return Ok(());
        }

        let mut st = self.state.lock().unwrap();
        let Some(peer) = st.peer else {
            return Ok(());
        };
        let Some(crypto) = st.crypto else {
            return Ok(());
        };

        let seq = st.rtp_seq;
        let ts = st.rtp_timestamp;
        let ssrc = st.ssrc;

        let wire_payload = if crypto.encrypted {
            // AudioStream.c: IV = [be32(avRiKeyId + rtp_seq), 0..0]
            let mut iv = [0u8; 16];
            let iv_seq = crypto.rikeyid.wrapping_add(seq as u32);
            iv[0..4].copy_from_slice(&iv_seq.to_be_bytes());
            aes_cbc_encrypt(&crypto.rikey, &iv, opus_payload)?
        } else {
            opus_payload.to_vec()
        };

        let mut pkt = Vec::with_capacity(12 + wire_payload.len());
        pkt.push(0x80); // V=2, no extension
        pkt.push(RTP_AUDIO_PT);
        pkt.extend_from_slice(&seq.to_be_bytes());
        pkt.extend_from_slice(&ts.to_be_bytes());
        pkt.extend_from_slice(&ssrc.to_be_bytes());
        pkt.extend_from_slice(&wire_payload);

        let _ = self.socket.send_to(&pkt, peer);

        // Track 4-packet audio FEC block (only emit parity if all 4 packets have identical payload size,
        // per RtpAudioQueue.c's strict constant-blockSize check!).
        if seq % (RTPA_DATA_SHARDS as u16) == 0 {
            st.fec_block_shards.clear();
            st.fec_base_seq = seq;
            st.fec_base_ts = ts;
        }
        st.fec_block_shards.push(wire_payload);

        st.rtp_seq = st.rtp_seq.wrapping_add(1);
        st.rtp_timestamp = st.rtp_timestamp.wrapping_add(frame_samples as u32);

        if st.fec_block_shards.len() == RTPA_DATA_SHARDS {
            let block_len = st.fec_block_shards[0].len();
            let uniform_size = st.fec_block_shards.iter().all(|s| s.len() == block_len);
            if uniform_size && block_len > 0 {
                let mut shards = Vec::with_capacity(RTPA_DATA_SHARDS + RTPA_FEC_SHARDS);
                for s in &st.fec_block_shards {
                    shards.push(s.clone());
                }
                for _ in 0..RTPA_FEC_SHARDS {
                    shards.push(vec![0u8; block_len]);
                }
                if let Err(e) = self.rs.encode(&mut shards) {
                    warn!(error = %e, "audio RS-FEC encode failed");
                } else {
                    for fec_idx in 0..RTPA_FEC_SHARDS {
                        let mut fpkt = Vec::with_capacity(12 + 12 + block_len);
                        // RTP header for FEC packet
                        fpkt.push(0x80);
                        fpkt.push(RTP_AUDIO_FEC_PT);
                        fpkt.extend_from_slice(&st.fec_base_seq.to_be_bytes());
                        fpkt.extend_from_slice(&st.fec_base_ts.to_be_bytes());
                        fpkt.extend_from_slice(&ssrc.to_be_bytes());
                        // AUDIO_FEC_HEADER (12 bytes)
                        fpkt.push(fec_idx as u8);
                        fpkt.push(RTP_AUDIO_PT);
                        fpkt.extend_from_slice(&st.fec_base_seq.to_be_bytes());
                        fpkt.extend_from_slice(&st.fec_base_ts.to_be_bytes());
                        fpkt.extend_from_slice(&ssrc.to_be_bytes());
                        // Parity shard bytes
                        fpkt.extend_from_slice(&shards[RTPA_DATA_SHARDS + fec_idx]);
                        let _ = self.socket.send_to(&fpkt, peer);
                    }
                }
            }
            st.fec_block_shards.clear();
        }

        Ok(())
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for MoonlightAudioSender {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(h) = self.ping_thread.take() {
            let _ = h.join();
        }
    }
}
