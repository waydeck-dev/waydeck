use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use waydeck_proto::{DiscoveryRequest, DiscoveryResponse, ServerCapabilities};
use tracing::{debug, info};

#[derive(Debug, Clone)]
pub struct DiscoveryInfo {
    pub stream_port: u16,
    pub hostname: String,
    pub gpu_name: String,
    pub encoder_name: String,
    pub mode: String,
    pub capabilities: ServerCapabilities,
}

pub struct DiscoveryHandle {
    running: Arc<AtomicBool>,
    active_session: Arc<AtomicBool>,
    info: Arc<RwLock<DiscoveryInfo>>,
    thread: Option<JoinHandle<()>>,
}

impl DiscoveryHandle {
    pub fn spawn(bind_addr: SocketAddr, info: DiscoveryInfo) -> Result<Self> {
        let sock = UdpSocket::bind(bind_addr)
            .with_context(|| format!("failed to bind discovery UDP socket on {bind_addr}"))?;
        let _ = sock.set_broadcast(true);
        sock.set_read_timeout(Some(Duration::from_millis(100)))?;
        let local = sock.local_addr()?;
        info!(%local, "Waydeck LAN/Tailscale discovery responder listening");

        let running = Arc::new(AtomicBool::new(true));
        let active_session = Arc::new(AtomicBool::new(false));
        let shared_info = Arc::new(RwLock::new(info));

        let r_run = Arc::clone(&running);
        let r_act = Arc::clone(&active_session);
        let r_info = Arc::clone(&shared_info);

        let handle = thread::Builder::new()
            .name("waydeck-discovery".into())
            .spawn(move || {
                let mut buf = [0u8; 256];
                while r_run.load(Ordering::Relaxed) {
                    match sock.recv_from(&mut buf) {
                        Ok((n, src)) => {
                            if let Ok(req) = DiscoveryRequest::decode(&buf[..n]) {
                                let snap = r_info.read().unwrap().clone();
                                let resp = DiscoveryResponse {
                                    nonce: req.nonce,
                                    stream_port: snap.stream_port,
                                    hostname: snap.hostname,
                                    gpu_name: snap.gpu_name,
                                    encoder_name: snap.encoder_name,
                                    mode: snap.mode,
                                    capabilities: snap.capabilities,
                                    active_session: r_act.load(Ordering::Relaxed),
                                };
                                let bytes = resp.encode();
                                if let Err(e) = sock.send_to(&bytes, src) {
                                    debug!(%src, error = %e, "discovery reply failed");
                                }
                            }
                        }
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(e) => debug!(error = %e, "discovery recv error"),
                    }
                }
            })
            .context("failed to spawn discovery thread")?;

        Ok(Self {
            running,
            active_session,
            info: shared_info,
            thread: Some(handle),
        })
    }

    pub fn set_active_session(&self, active: bool) {
        self.active_session.store(active, Ordering::Relaxed);
    }

    pub fn update_info(&self, f: impl FnOnce(&mut DiscoveryInfo)) {
        let mut guard = self.info.write().unwrap();
        f(&mut guard);
    }
}

impl Drop for DiscoveryHandle {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}
