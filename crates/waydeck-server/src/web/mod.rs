use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use waydeck_compat_moonlight::MoonlightServer;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::apps::AppCatalog;
use crate::transport::SessionConfig;

/// Single-file Vue 3 + TypeScript + Vite bundle embedded directly in `waydeck-server`.
const EMBEDDED_WEBUI_HTML: &str = include_str!("../../../../webui/dist/index.html");

const MAX_TELEMETRY_HISTORY: usize = 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryPoint {
    pub ts_ms: u64,
    pub fps: f64,
    pub compute_us: u32,
    pub encode_us: u32,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveSessionInfo {
    pub session_id: u16,
    pub client_name: String,
    pub peer: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub codec: String,
    pub bitrate_kbps: u32,
}

impl From<&SessionConfig> for ActiveSessionInfo {
    fn from(s: &SessionConfig) -> Self {
        Self {
            session_id: s.session_id,
            client_name: s.client_name.clone(),
            peer: s.peer.to_string(),
            width: s.width,
            height: s.height,
            fps_num: s.fps_num,
            fps_den: s.fps_den,
            codec: format!("{:?}", s.codec),
            bitrate_kbps: s.bitrate_kbps,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingPinInfo {
    pub unique_id: String,
    pub client_name: String,
    pub age_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MoonlightPortsInfo {
    pub http: u16,
    pub https: u16,
    pub rtsp: u16,
    pub video: u16,
    pub control: u16,
    pub audio: u16,
    pub web: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TuningConfig {
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub pacing_fraction: f64,
    pub max_pacing_us: u64,
    pub fec_percentage: u8,
    pub min_required_fec_packets: usize,
    pub default_width: u32,
    pub default_height: u32,
    pub default_fps: u32,
    pub force_fixed_pacing: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TuningConfigPatch {
    pub bitrate_kbps: Option<u32>,
    pub max_bitrate_kbps: Option<u32>,
    pub pacing_fraction: Option<f64>,
    pub max_pacing_us: Option<u64>,
    pub fec_percentage: Option<u8>,
    pub min_required_fec_packets: Option<usize>,
    pub default_width: Option<u32>,
    pub default_height: Option<u32>,
    pub default_fps: Option<u32>,
    pub force_fixed_pacing: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppEntryInfo {
    pub id: String,
    pub title: String,
    pub category: String,
    pub command: String,
    pub available: bool,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairedClientInfo {
    pub unique_id: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatusResponse {
    pub hostname: String,
    pub mode: String,
    pub transport: String,
    pub gpu_name: String,
    pub encoder_name: String,
    pub wayland_display: Option<String>,
    pub unique_id: Option<String>,
    pub ports: Option<MoonlightPortsInfo>,
    pub active_session: Option<ActiveSessionInfo>,
    pub active_app_id: Option<String>,
    pub pending_pin: Option<PendingPinInfo>,
    pub paired_count: usize,
    pub frames_sent: u64,
    pub idr_count: u32,
    pub fps: f64,
    pub compute_us: u32,
    pub encode_us: u32,
    pub bitrate_kbps: u32,
    pub fec_m: u16,
    pub config: TuningConfig,
    pub history: Vec<TelemetryPoint>,
}

/// Commands dispatched asynchronously from the Web UI to the main streaming session loop.
#[derive(Debug, Clone)]
pub enum WebCommand {
    ForceIdr,
    StopSession,
    LaunchApp { app_id: String },
    StopApp,
    UpdateConfig(TuningConfigPatch),
}

pub struct WebSnapshot {
    pub hostname: String,
    pub mode: String,
    pub transport: String,
    pub gpu_name: String,
    pub encoder_name: String,
    pub wayland_display: Option<String>,
    pub web_port: u16,
    pub active_session: Option<ActiveSessionInfo>,
    pub active_app_id: Option<String>,
    pub frames_sent: u64,
    pub idr_count: u32,
    pub fps: f64,
    pub compute_us: u32,
    pub encode_us: u32,
    pub bitrate_kbps: u32,
    pub fec_m: u16,
    pub config: TuningConfig,
    pub history: VecDeque<TelemetryPoint>,
}

impl WebSnapshot {
    pub fn push_telemetry(&mut self, fps: f64, compute_us: u32, encode_us: u32, bitrate_kbps: u32) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.fps = fps;
        self.compute_us = compute_us;
        self.encode_us = encode_us;
        self.bitrate_kbps = bitrate_kbps;
        self.history.push_back(TelemetryPoint {
            ts_ms,
            fps,
            compute_us,
            encode_us,
            bitrate_kbps,
        });
        while self.history.len() > MAX_TELEMETRY_HISTORY {
            self.history.pop_front();
        }
    }
}

struct WebSharedContext {
    snapshot: Arc<Mutex<WebSnapshot>>,
    catalog: AppCatalog,
    moonlight: Option<Arc<MoonlightServer>>,
    cmd_tx: Sender<WebCommand>,
}

/// Embedded Sunshine-style Vue 3 + Rust Web UI & JSON REST API server.
pub struct WebUiServer {
    local_addr: SocketAddr,
    snapshot: Arc<Mutex<WebSnapshot>>,
    cmd_rx: Receiver<WebCommand>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WebUiServer {
    pub fn start(
        bind_addr: SocketAddr,
        initial_snapshot: WebSnapshot,
        catalog: AppCatalog,
        moonlight: Option<Arc<MoonlightServer>>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(bind_addr)
            .with_context(|| format!("failed to bind Waydeck Web UI on {bind_addr}"))?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let mut snap = initial_snapshot;
        snap.web_port = local_addr.port();
        let snapshot = Arc::new(Mutex::new(snap));
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<WebCommand>();
        let running = Arc::new(AtomicBool::new(true));

        let ctx = Arc::new(WebSharedContext {
            snapshot: Arc::clone(&snapshot),
            catalog,
            moonlight,
            cmd_tx,
        });

        let loop_running = Arc::clone(&running);
        let thread = thread::Builder::new()
            .name("waydeck-webui".into())
            .spawn(move || {
                while loop_running.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let ctx_c = Arc::clone(&ctx);
                            thread::spawn(move || handle_http_conn(stream, ctx_c));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => {
                            warn!(error = %e, "Web UI accept error");
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
            })?;

        let display_host = if local_addr.ip().is_unspecified() {
            "127.0.0.1".to_owned()
        } else {
            local_addr.ip().to_string()
        };
        info!(
            url = format!("http://{display_host}:{}/", local_addr.port()),
            bind = %local_addr,
            "Waydeck Sunshine-style Vue Web UI listening"
        );

        Ok(Self {
            local_addr,
            snapshot,
            cmd_rx,
            running,
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn snapshot(&self) -> &Arc<Mutex<WebSnapshot>> {
        &self.snapshot
    }

    pub fn poll_commands(&self) -> Vec<WebCommand> {
        let mut out = Vec::new();
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            out.push(cmd);
        }
        out
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for WebUiServer {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

struct HttpReq {
    method: String,
    path: String,
    query: HashMap<String, String>,
    body: Vec<u8>,
}

fn handle_http_conn(mut stream: TcpStream, ctx: Arc<WebSharedContext>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let Some(req) = read_http_req(&mut stream) else {
        return;
    };
    debug!(method = %req.method, path = %req.path, "Web UI HTTP request");

    if req.method == "OPTIONS" {
        let _ = write_resp(&mut stream, "204 No Content", "text/plain", b"");
        return;
    }

    // Legacy CLI /pin?pin=1234 endpoint compatibility (`waydeck-server moonlight-pin <PIN>`)
    if req.path == "/pin" && req.method == "POST" {
        let pin = req
            .query
            .get("pin")
            .cloned()
            .or_else(|| {
                let s = String::from_utf8_lossy(&req.body);
                s.split('&')
                    .find_map(|kv| kv.strip_prefix("pin="))
                    .map(|v| v.trim().to_owned())
                    .or_else(|| Some(s.trim().to_owned()))
            })
            .unwrap_or_default();
        if let Some(ref ml) = ctx.moonlight {
            match ml.pairing().submit_pin(&pin) {
                Ok(()) => {
                    let _ = write_resp(&mut stream, "200 OK", "text/plain", b"PIN accepted\n");
                }
                Err(e) => {
                    let _ = write_resp(
                        &mut stream,
                        "400 Bad Request",
                        "text/plain",
                        format!("Error: {e}\n").as_bytes(),
                    );
                }
            }
        } else {
            let _ = write_resp(
                &mut stream,
                "400 Bad Request",
                "text/plain",
                b"Moonlight transport is not active\n",
            );
        }
        return;
    }

    // JSON REST API
    if req.path.starts_with("/api/") {
        let (status, body) = dispatch_api(&req, &ctx);
        let _ = write_resp(&mut stream, status, "application/json; charset=utf-8", body.as_bytes());
        return;
    }

    // Embedded Vue 3 single-file SPA
    let _ = write_resp(
        &mut stream,
        "200 OK",
        "text/html; charset=utf-8",
        EMBEDDED_WEBUI_HTML.as_bytes(),
    );
}

fn dispatch_api(req: &HttpReq, ctx: &WebSharedContext) -> (&'static str, String) {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/status") => {
            let snap = ctx.snapshot.lock().unwrap();
            let (unique_id, ports, pending_pin, paired_count) = if let Some(ref ml) = ctx.moonlight {
                let p = ml.ports();
                let pend = ml.pairing().pending_request().map(|r| PendingPinInfo {
                    unique_id: r.unique_id,
                    client_name: r.client_name,
                    age_secs: r.created_at.elapsed().as_secs(),
                });
                (
                    Some(ml.identity().unique_id.clone()),
                    Some(MoonlightPortsInfo {
                        http: p.http,
                        https: p.https,
                        rtsp: p.rtsp,
                        video: p.video,
                        control: p.control,
                        audio: p.audio,
                        web: snap.web_port,
                    }),
                    pend,
                    ml.identity().paired_count(),
                )
            } else {
                (None, None, None, 0)
            };

            let resp = ServerStatusResponse {
                hostname: snap.hostname.clone(),
                mode: snap.mode.clone(),
                transport: snap.transport.clone(),
                gpu_name: snap.gpu_name.clone(),
                encoder_name: snap.encoder_name.clone(),
                wayland_display: snap.wayland_display.clone(),
                unique_id,
                ports,
                active_session: snap.active_session.clone(),
                active_app_id: snap.active_app_id.clone(),
                pending_pin,
                paired_count,
                frames_sent: snap.frames_sent,
                idr_count: snap.idr_count,
                fps: snap.fps,
                compute_us: snap.compute_us,
                encode_us: snap.encode_us,
                bitrate_kbps: snap.bitrate_kbps,
                fec_m: snap.fec_m,
                config: snap.config.clone(),
                history: snap.history.iter().cloned().collect(),
            };
            ("200 OK", serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into()))
        }

        ("POST", "/api/pin") => {
            #[derive(Deserialize)]
            struct PinReq {
                pin: String,
            }
            let Ok(parsed) = serde_json::from_slice::<PinReq>(&req.body) else {
                return ("400 Bad Request", json_err("invalid JSON body: expected {\"pin\":\"1234\"}"));
            };
            let Some(ref ml) = ctx.moonlight else {
                return ("400 Bad Request", json_err("Moonlight transport is not enabled"));
            };
            match ml.pairing().submit_pin(&parsed.pin) {
                Ok(()) => ("200 OK", r#"{"ok":true,"message":"PIN 已提交，配对进行中"}"#.into()),
                Err(e) => ("400 Bad Request", json_err(&e.to_string())),
            }
        }

        ("GET", "/api/clients") => {
            let clients: Vec<PairedClientInfo> = ctx
                .moonlight
                .as_ref()
                .map(|ml| {
                    ml.paired_clients()
                        .into_iter()
                        .map(|c| PairedClientInfo {
                            unique_id: c.unique_id,
                            fingerprint: c.fingerprint,
                        })
                        .collect()
                })
                .unwrap_or_default();
            (
                "200 OK",
                serde_json::json!({ "clients": clients }).to_string(),
            )
        }

        ("DELETE", p) if p.starts_with("/api/clients/") => {
            let uid = url_decode(&p["/api/clients/".len()..]);
            let Some(ref ml) = ctx.moonlight else {
                return ("400 Bad Request", json_err("Moonlight transport is not enabled"));
            };
            match ml.unpair_client(&uid) {
                Ok(true) => ("200 OK", r#"{"ok":true}"#.into()),
                Ok(false) => ("404 Not Found", json_err("client unique_id not found")),
                Err(e) => ("500 Internal Server Error", json_err(&e.to_string())),
            }
        }

        ("GET", "/api/config") => {
            let cfg = ctx.snapshot.lock().unwrap().config.clone();
            ("200 OK", serde_json::to_string(&cfg).unwrap_or_else(|_| "{}".into()))
        }

        ("POST", "/api/config") => {
            let Ok(patch) = serde_json::from_slice::<TuningConfigPatch>(&req.body) else {
                return ("400 Bad Request", json_err("invalid config patch JSON"));
            };
            // Apply live pacing & FEC immediately on MoonlightVideoSender if active.
            if let Some(ref ml) = ctx.moonlight {
                ml.update_video_tuning(
                    patch.pacing_fraction,
                    patch.max_pacing_us,
                    patch.fec_percentage,
                    patch.min_required_fec_packets,
                );
            }
            // Update snapshot immediately so UI reflects new values right away.
            let updated = {
                let mut snap = ctx.snapshot.lock().unwrap();
                if let Some(b) = patch.bitrate_kbps {
                    snap.config.bitrate_kbps = b.clamp(1_000, 300_000);
                }
                if let Some(mb) = patch.max_bitrate_kbps {
                    snap.config.max_bitrate_kbps = mb.clamp(5_000, 300_000);
                }
                if let Some(pf) = patch.pacing_fraction {
                    snap.config.pacing_fraction = pf.clamp(0.0, 0.5);
                }
                if let Some(mp) = patch.max_pacing_us {
                    snap.config.max_pacing_us = mp.min(8000);
                }
                if let Some(fp) = patch.fec_percentage {
                    snap.config.fec_percentage = fp.min(50);
                }
                if let Some(mf) = patch.min_required_fec_packets {
                    snap.config.min_required_fec_packets = mf.min(10);
                }
                if let Some(w) = patch.default_width {
                    snap.config.default_width = w.clamp(640, 7680);
                }
                if let Some(h) = patch.default_height {
                    snap.config.default_height = h.clamp(480, 4320);
                }
                if let Some(f) = patch.default_fps {
                    snap.config.default_fps = f.clamp(24, 240);
                }
                if let Some(ff) = patch.force_fixed_pacing {
                    snap.config.force_fixed_pacing = ff;
                }
                snap.config.clone()
            };
            let _ = ctx.cmd_tx.send(WebCommand::UpdateConfig(patch));
            (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "config": updated,
                    "message": "参数已更新（码率、发包整形与 FEC 已热生效）"
                })
                .to_string(),
            )
        }

        ("GET", "/api/apps") => {
            let active = ctx.snapshot.lock().unwrap().active_app_id.clone();
            let proto_list = ctx.catalog.to_proto_list(active.as_deref());
            let apps: Vec<AppEntryInfo> = ctx
                .catalog
                .entries()
                .iter()
                .zip(proto_list.apps.into_iter())
                .map(|(entry, info)| AppEntryInfo {
                    id: info.id,
                    title: info.title,
                    category: info.category,
                    command: entry.command.clone(),
                    available: info.available,
                    running: info.running,
                })
                .collect();
            (
                "200 OK",
                serde_json::json!({
                    "active_app_id": active,
                    "apps": apps
                })
                .to_string(),
            )
        }

        ("POST", "/api/apps/launch") => {
            #[derive(Deserialize)]
            struct LaunchReq {
                app_id: String,
            }
            let Ok(parsed) = serde_json::from_slice::<LaunchReq>(&req.body) else {
                return ("400 Bad Request", json_err("expected {\"app_id\":\"...\"}"));
            };
            let _ = ctx.cmd_tx.send(WebCommand::LaunchApp {
                app_id: parsed.app_id.clone(),
            });
            (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "message": format!("正在启动应用 {}", parsed.app_id)
                })
                .to_string(),
            )
        }

        ("POST", "/api/apps/stop") => {
            let _ = ctx.cmd_tx.send(WebCommand::StopApp);
            ("200 OK", r#"{"ok":true,"message":"已发送停止应用指令"}"#.into())
        }

        ("POST", "/api/control/idr") => {
            let _ = ctx.cmd_tx.send(WebCommand::ForceIdr);
            ("200 OK", r#"{"ok":true,"message":"已触发强制关键帧 (IDR)"}"#.into())
        }

        ("POST", "/api/control/stop-session") => {
            if let Some(ref ml) = ctx.moonlight {
                ml.disconnect_active_session();
            }
            let _ = ctx.cmd_tx.send(WebCommand::StopSession);
            ("200 OK", r#"{"ok":true,"message":"已终止活动串流会话"}"#.into())
        }

        _ => ("404 Not Found", json_err("API route not found")),
    }
}

fn json_err(msg: &str) -> String {
    serde_json::json!({ "ok": false, "error": msg }).to_string()
}

fn read_http_req(stream: &mut TcpStream) -> Option<HttpReq> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        match stream.read(&mut tmp) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return None,
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_str.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_uppercase();
    let target = parts.next()?;
    let (path, query_str) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q),
        None => (target.to_owned(), ""),
    };

    let mut query = HashMap::new();
    for pair in query_str.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            query.insert(k.to_owned(), url_decode(v));
        }
    }

    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }

    let body_start = header_end + 4;
    let total_needed = body_start + content_len.min(1024 * 1024);
    while buf.len() < total_needed {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let body = buf[body_start..total_needed.min(buf.len())].to_vec();
    Some(HttpReq {
        method,
        path,
        query,
        body,
    })
}

fn write_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex_str, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
