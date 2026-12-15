use std::process::{Child, Command, Stdio};

use tracing::{debug, info, warn};

/// Optional zero-config mDNS publisher for `_nvstream._tcp` so Moonlight clients
/// on the LAN automatically discover this Waydeck host without manual IP entry.
pub struct MdnsPublisher {
    child: Option<Child>,
}

impl MdnsPublisher {
    pub fn spawn(service_name: &str, http_port: u16) -> Self {
        let res = Command::new("avahi-publish")
            .args([
                "-s",
                service_name,
                "_nvstream._tcp",
                &http_port.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();

        match res {
            Ok(child) => {
                info!(
                    service = service_name,
                    port = http_port,
                    "published _nvstream._tcp via avahi-publish for Moonlight LAN discovery"
                );
                Self { child: Some(child) }
            }
            Err(e) => {
                debug!(
                    error = %e,
                    "avahi-publish unavailable; Moonlight clients can still connect by IP:port"
                );
                Self { child: None }
            }
        }
    }
}

impl Drop for MdnsPublisher {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Err(e) = child.kill() {
                warn!(error = %e, "failed to stop avahi-publish");
            }
            let _ = child.wait();
        }
    }
}
