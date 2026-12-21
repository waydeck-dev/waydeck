use std::collections::{BTreeMap, HashMap, VecDeque};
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

use crate::apps::{AppCatalog, AppEntry};
use crate::mcp::debug_session::DebugEngineConfig;
use crate::mcp::{McpConfigPatch, McpState, DEFAULT_MCP_PROTOCOL_VERSION};
use crate::plugins::{
    fetch_plugin_registry, install_plugin_from_url, uninstall_plugin, PluginCatalog,
};
use crate::session::ResolutionPreset;
use crate::transport::SessionConfig;
use waydeck_gpu::{
    EncoderBackend, GpuConfig, GpuDevice, default_gpu_config_path, discover_devices, find_device,
    resolve_gpu,
};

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
    /// Active stream/encode width (after applying `resolution_preset`).
    pub width: u32,
    /// Active stream/encode height (after applying `resolution_preset`).
    pub height: u32,
    /// Original client-negotiated native width before scaling.
    pub negotiated_width: u32,
    /// Original client-negotiated native height before scaling.
    pub negotiated_height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub codec: String,
    pub pixel_format: String,
    pub hdr: bool,
    pub bitrate_kbps: u32,
}

impl ActiveSessionInfo {
    pub fn from_session(s: &SessionConfig, eff_width: u32, eff_height: u32) -> Self {
        Self {
            session_id: s.session_id,
            client_name: s.client_name.clone(),
            peer: s.peer.to_string(),
            width: eff_width,
            height: eff_height,
            negotiated_width: s.width,
            negotiated_height: s.height,
            fps_num: s.fps_num,
            fps_den: s.fps_den,
            codec: format!("{:?}", s.codec),
            pixel_format: format!("{:?}", s.pixel_format),
            hdr: s.pixel_format.is_hdr(),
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

fn default_rate_control_strategy() -> String {
    "balanced".into()
}

fn default_resolution_preset() -> String {
    "native".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TuningConfig {
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    #[serde(default = "default_rate_control_strategy")]
    pub rate_control_strategy: String,
    #[serde(default = "default_resolution_preset")]
    pub resolution_preset: String,
    pub pacing_fraction: f64,
    pub max_pacing_us: u64,
    pub fec_percentage: u8,
    pub min_required_fec_packets: usize,
    pub default_width: u32,
    pub default_height: u32,
    pub default_fps: u32,
    pub force_fixed_pacing: bool,
    #[serde(default)]
    pub macos_keymap: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TuningConfigPatch {
    pub bitrate_kbps: Option<u32>,
    pub max_bitrate_kbps: Option<u32>,
    pub rate_control_strategy: Option<String>,
    pub resolution_preset: Option<String>,
    pub pacing_fraction: Option<f64>,
    pub max_pacing_us: Option<u64>,
    pub fec_percentage: Option<u8>,
    pub min_required_fec_packets: Option<usize>,
    pub default_width: Option<u32>,
    pub default_height: Option<u32>,
    pub default_fps: Option<u32>,
    pub force_fixed_pacing: Option<bool>,
    pub macos_keymap: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppEntryInfo {
    pub id: String,
    pub title: String,
    pub category: String,
    pub description: String,
    pub cover: Option<String>,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub working_dir: Option<String>,
    pub isolated_dbus: bool,
    pub available: bool,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginEntryInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: String,
    pub category: String,
    pub description: String,
    pub entrypoint: String,
    pub dir: String,
    pub requires: Vec<String>,
    pub missing_requires: Vec<String>,
    pub entrypoint_executable: bool,
    pub available: bool,
    pub running: bool,
    pub user_installed: bool,
    pub source_url: Option<String>,
    pub is_official: bool,
    pub author: Option<String>,
    pub homepage: Option<String>,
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
    pub active_gpu: Option<ActiveGpuInfo>,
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
    pub active_fec_pct: u8,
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
    SyncApps(AppCatalog),
    SyncPlugins(PluginCatalog),
    UpdateConfig(TuningConfigPatch),
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveGpuInfo {
    pub device_id: String,
    pub device_name: String,
    pub vendor: String,
    pub backend: String,
    pub backend_label: String,
    pub drm_device: Option<String>,
    pub vulkan_device_index: Option<i32>,
    /// Default FFmpeg encoder label for this GPU/backend (e.g. `hevc_vulkan`).
    pub encoder_name: String,
    pub adapter_notes: String,
    /// Waydeck always runs the whole pipeline on this one GPU (no cross-GPU copies).
    pub single_gpu_pipeline: bool,
}

impl ActiveGpuInfo {
    pub fn from_resolved(resolved: &waydeck_gpu::ResolvedGpu) -> Self {
        Self {
            device_id: resolved.device.id.clone(),
            device_name: resolved.gpu_name().to_owned(),
            vendor: resolved.vendor().as_str().to_owned(),
            backend: resolved.backend.as_str().to_owned(),
            backend_label: resolved.backend.display_name().to_owned(),
            drm_device: resolved.drm_device().map(str::to_owned),
            vulkan_device_index: resolved.vulkan_device_index(),
            encoder_name: resolved.default_encoder_name(),
            adapter_notes: resolved.adapter_notes().to_owned(),
            single_gpu_pipeline: resolved.device.is_pipeline_ready(),
        }
    }
}

pub struct WebSnapshot {
    pub hostname: String,
    pub mode: String,
    pub transport: String,
    pub gpu_name: String,
    pub encoder_name: String,
    pub active_gpu: Option<ActiveGpuInfo>,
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
    pub active_fec_pct: u8,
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

#[derive(Debug, Clone)]
pub struct WebMcpConfig {
    pub enabled: bool,
    pub auth_token: Option<String>,
    pub debug_cfg: DebugEngineConfig,
    pub config_path: Option<std::path::PathBuf>,
}

impl Default for WebMcpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auth_token: None,
            debug_cfg: DebugEngineConfig::default(),
            config_path: None,
        }
    }
}

struct WebSharedContext {
    snapshot: Arc<Mutex<WebSnapshot>>,
    catalog: Arc<Mutex<AppCatalog>>,
    plugins: Arc<Mutex<PluginCatalog>>,
    moonlight: Option<Arc<MoonlightServer>>,
    cmd_tx: Sender<WebCommand>,
    mcp: Arc<McpState>,
}

/// Embedded Sunshine-style Vue 3 + Rust Web UI, JSON REST API & Streamable HTTP MCP server.
pub struct WebUiServer {
    local_addr: SocketAddr,
    snapshot: Arc<Mutex<WebSnapshot>>,
    cmd_rx: Receiver<WebCommand>,
    mcp: Arc<McpState>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WebUiServer {
    pub fn start(
        bind_addr: SocketAddr,
        initial_snapshot: WebSnapshot,
        catalog: AppCatalog,
        plugins: PluginCatalog,
        moonlight: Option<Arc<MoonlightServer>>,
        mcp_cfg: WebMcpConfig,
    ) -> Result<Self> {
        let listener = TcpListener::bind(bind_addr)
            .with_context(|| format!("failed to bind Waydeck Web UI on {bind_addr}"))?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let mut snap = initial_snapshot;
        snap.web_port = local_addr.port();
        let snapshot = Arc::new(Mutex::new(snap));
        let catalog_arc = Arc::new(Mutex::new(catalog));
        let plugins_arc = Arc::new(Mutex::new(plugins));
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<WebCommand>();
        let running = Arc::new(AtomicBool::new(true));

        let mcp = Arc::new(McpState::from_live(
            Arc::clone(&snapshot),
            Arc::clone(&catalog_arc),
            Arc::clone(&plugins_arc),
            moonlight.clone(),
            cmd_tx.clone(),
            mcp_cfg.enabled,
            mcp_cfg.debug_cfg,
            mcp_cfg.auth_token,
            mcp_cfg.config_path,
        ));

        let ctx = Arc::new(WebSharedContext {
            snapshot: Arc::clone(&snapshot),
            catalog: catalog_arc,
            plugins: plugins_arc,
            moonlight,
            cmd_tx,
            mcp: mcp.clone(),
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
            mcp_url = if mcp.is_enabled() {
                format!("http://{display_host}:{}/mcp", local_addr.port())
            } else {
                "disabled".to_owned()
            },
            bind = %local_addr,
            "Waydeck Sunshine-style Vue Web UI & MCP server listening"
        );

        Ok(Self {
            local_addr,
            snapshot,
            cmd_rx,
            mcp,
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
        let _ = self.mcp.debug_manager.stop_all();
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
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn handle_http_conn(mut stream: TcpStream, ctx: Arc<WebSharedContext>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));

    let Some(req) = read_http_req(&mut stream) else {
        return;
    };
    debug!(method = %req.method, path = %req.path, "Web UI HTTP request");

    if req.method == "OPTIONS" {
        let _ = write_resp_with_headers(&mut stream, "204 No Content", "text/plain", &[], b"");
        return;
    }

    // Streamable HTTP MCP endpoint (`/mcp`)
    if req.path == "/mcp" || req.path == "/mcp/" {
        let mcp = &ctx.mcp;
        if !mcp.is_enabled() {
            let _ = write_resp(
                &mut stream,
                "404 Not Found",
                "application/json; charset=utf-8",
                json_err("MCP endpoint is disabled").as_bytes(),
            );
            return;
        }

        let auth_hdr = req.headers.get("authorization").map(String::as_str);
        if !mcp.check_auth(auth_hdr) {
            let _ = write_resp_with_headers(
                &mut stream,
                "401 Unauthorized",
                "application/json; charset=utf-8",
                &[("WWW-Authenticate", "Bearer")],
                json_err("Unauthorized: invalid or missing MCP Bearer token").as_bytes(),
            );
            return;
        }

        let incoming_sid = req.headers.get("mcp-session-id").map(String::as_str);
        match req.method.as_str() {
            "POST" => {
                let res = mcp.handle_http_post(&req.body, incoming_sid);
                let mut extra: Vec<(&str, &str)> = Vec::new();
                if let Some(ref sid) = res.session_id {
                    extra.push(("Mcp-Session-Id", sid.as_str()));
                }
                let _ = write_resp_with_headers(
                    &mut stream,
                    res.status,
                    "application/json; charset=utf-8",
                    &extra,
                    res.body.as_bytes(),
                );
            }
            "DELETE" => {
                if let Some(sid) = incoming_sid {
                    mcp.delete_session(sid);
                }
                let _ = write_resp_with_headers(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &[],
                    br#"{"ok":true}"#,
                );
            }
            "GET" => {
                let _ = write_resp_with_headers(
                    &mut stream,
                    "405 Method Not Allowed",
                    "application/json; charset=utf-8",
                    &[("Allow", "POST, DELETE, OPTIONS")],
                    json_err("Use POST /mcp for Streamable HTTP MCP JSON-RPC requests").as_bytes(),
                );
            }
            _ => {
                let _ = write_resp_with_headers(
                    &mut stream,
                    "405 Method Not Allowed",
                    "application/json; charset=utf-8",
                    &[("Allow", "POST, DELETE, OPTIONS")],
                    json_err("Method not allowed on /mcp").as_bytes(),
                );
            }
        }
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

fn resolve_clipboard_display(
    requested: Option<&str>,
    active_app_id: Option<&str>,
) -> Option<(&'static str, String)> {
    let kde_sock_exists = std::env::var_os("XDG_RUNTIME_DIR")
        .map(|d| std::path::PathBuf::from(d).join("wayland-waydeck-kde").exists())
        .unwrap_or(false);
    let host_display = std::env::var("WAYLAND_DISPLAY").ok().filter(|s| !s.is_empty());

    match requested.unwrap_or("auto") {
        "kde" => Some(("kde", "wayland-waydeck-kde".into())),
        "host" => host_display.map(|d| ("host", d)),
        _ => {
            if active_app_id == Some("kde-desktop") && kde_sock_exists {
                Some(("kde", "wayland-waydeck-kde".into()))
            } else {
                host_display.map(|d| ("host", d))
            }
        }
    }
}

fn read_wayland_clipboard(wayland_display: &str) -> Result<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("wl-paste")
        .args(["--no-newline", "--type", "text/plain;charset=utf-8"])
        .env("WAYLAND_DISPLAY", wayland_display)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to execute wl-paste (install wl-clipboard)")?;

    let deadline = std::time::Instant::now() + Duration::from_millis(1500);
    loop {
        if let Some(status) = child.try_wait()? {
            let out = child.wait_with_output()?;
            if status.success() {
                return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
            }
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("Nothing is copied") || stderr.contains("no selection") {
                return Ok(String::new());
            }
            // Retry once with generic `text` MIME (some apps offer `text/plain` without charset),
            // never bare `wl-paste` so binary/image selections do not dump raw PNG bytes into JSON.
            let fallback = Command::new("wl-paste")
                .args(["--no-newline", "--type", "text"])
                .env("WAYLAND_DISPLAY", wayland_display)
                .output();
            if let Ok(fb) = fallback {
                if fb.status.success() {
                    return Ok(String::from_utf8_lossy(&fb.stdout).into_owned());
                }
                let fb_err = String::from_utf8_lossy(&fb.stderr);
                if fb_err.contains("Nothing is copied")
                    || fb_err.contains("no selection")
                    || fb_err.contains("not available")
                {
                    return Ok(String::new());
                }
            }
            if stderr.contains("not available") {
                return Ok(String::new());
            }
            anyhow::bail!("{}", stderr.trim());
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("wl-paste timed out");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn write_wayland_clipboard(wayland_display: &str, text: &str) -> Result<()> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("wl-copy")
        .args(["--type", "text/plain;charset=utf-8"])
        .env("WAYLAND_DISPLAY", wayland_display)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to execute wl-copy (install wl-clipboard)")?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    // `wl-copy` forks a background daemon to keep serving the selection and exits quickly.
    let status = child.wait()?;
    if !status.success() {
        anyhow::bail!("wl-copy exited with status {status}");
    }
    Ok(())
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
                active_gpu: snap.active_gpu.clone(),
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
                active_fec_pct: snap.active_fec_pct,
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

        ("GET", "/api/clipboard") => {
            let active_app_id = ctx.snapshot.lock().unwrap().active_app_id.clone();
            let requested = req.query.get("target").map(String::as_str);
            let Some((target, display)) =
                resolve_clipboard_display(requested, active_app_id.as_deref())
            else {
                return ("400 Bad Request", json_err("无法确定目标 Wayland 会话显示"));
            };
            match read_wayland_clipboard(&display) {
                Ok(text) => (
                    "200 OK",
                    serde_json::json!({
                        "ok": true,
                        "target": target,
                        "wayland_display": display,
                        "text": text,
                    })
                    .to_string(),
                ),
                Err(e) => ("500 Internal Server Error", json_err(&format!("读取剪贴板失败: {e}"))),
            }
        }

        ("POST", "/api/clipboard") => {
            #[derive(Deserialize)]
            struct ClipboardWriteReq {
                text: String,
                #[serde(default)]
                target: Option<String>,
            }
            let Ok(payload) = serde_json::from_slice::<ClipboardWriteReq>(&req.body) else {
                return ("400 Bad Request", json_err("invalid clipboard JSON"));
            };
            let active_app_id = ctx.snapshot.lock().unwrap().active_app_id.clone();
            let Some((target, display)) =
                resolve_clipboard_display(payload.target.as_deref(), active_app_id.as_deref())
            else {
                return ("400 Bad Request", json_err("无法确定目标 Wayland 会话显示"));
            };
            let bytes = payload.text.len();
            match write_wayland_clipboard(&display, &payload.text) {
                Ok(()) => (
                    "200 OK",
                    serde_json::json!({
                        "ok": true,
                        "target": target,
                        "wayland_display": display,
                        "bytes": bytes,
                        "message": "已写入远程桌面剪贴板"
                    })
                    .to_string(),
                ),
                Err(e) => ("500 Internal Server Error", json_err(&format!("写入剪贴板失败: {e}"))),
            }
        }

        ("POST", "/api/config") => {
            let Ok(patch) = serde_json::from_slice::<TuningConfigPatch>(&req.body) else {
                return ("400 Bad Request", json_err("invalid config patch JSON"));
            };
            if let Some(ref s) = patch.rate_control_strategy
                && waydeck_sync::RateControlStrategy::parse_str(s).is_none()
            {
                return (
                    "400 Bad Request",
                    json_err("未知的串流策略，仅支持 fixed / quality / balanced / smooth"),
                );
            }
            if let Some(ref r) = patch.resolution_preset
                && ResolutionPreset::parse_str(r).is_none()
            {
                return (
                    "400 Bad Request",
                    json_err("未知的分辨率档位，仅支持 native / 1080p / 860p / 720p"),
                );
            }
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
                if let Some(ref s) = patch.rate_control_strategy {
                    if let Some(parsed) = waydeck_sync::RateControlStrategy::parse_str(s) {
                        snap.config.rate_control_strategy = parsed.as_str().to_owned();
                    }
                }
                if let Some(ref r) = patch.resolution_preset {
                    if let Some(parsed) = ResolutionPreset::parse_str(r) {
                        snap.config.resolution_preset = parsed.as_str().to_owned();
                    }
                }
                if let Some(pf) = patch.pacing_fraction {
                    snap.config.pacing_fraction = pf.clamp(0.0, 0.5);
                }
                if let Some(mp) = patch.max_pacing_us {
                    snap.config.max_pacing_us = mp.min(8000);
                }
                if let Some(fp) = patch.fec_percentage {
                    let clamped_fp = fp.min(50);
                    snap.config.fec_percentage = clamped_fp;
                    snap.active_fec_pct = clamped_fp;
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
                if let Some(mk) = patch.macos_keymap {
                    snap.config.macos_keymap = mk;
                }
                snap.config.clone()
            };
            let _ = ctx.cmd_tx.send(WebCommand::UpdateConfig(patch));
            (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "config": updated,
                    "message": "串流策略与调优参数已更新（实时生效）"
                })
                .to_string(),
            )
        }

        ("GET", "/api/gpu") => {
            let devices = discover_devices();
            let saved = GpuConfig::load(None);
            let active = ctx.snapshot.lock().unwrap().active_gpu.clone();
            let body = build_gpu_status_json(active, &devices, &saved);
            ("200 OK", body.to_string())
        }

        ("POST", "/api/gpu") => {
            #[derive(Deserialize)]
            struct GpuConfigReq {
                device: Option<String>,
                backend: Option<String>,
            }
            let Ok(patch) = serde_json::from_slice::<GpuConfigReq>(&req.body) else {
                return (
                    "400 Bad Request",
                    json_err("invalid GPU config JSON: expected {\"device\":\"auto|<id>\",\"backend\":\"auto|vulkan|vaapi\"}"),
                );
            };
            let mut cfg = GpuConfig::load(None);
            if let Some(dev) = patch.device {
                cfg.device = dev;
            }
            if let Some(backend) = patch.backend {
                let raw = backend.trim();
                if raw.is_empty() || raw.eq_ignore_ascii_case(waydeck_gpu::AUTO) {
                    cfg.backend = waydeck_gpu::AUTO.to_owned();
                } else if let Some(parsed) = EncoderBackend::parse_str(raw) {
                    if !parsed.is_implemented() {
                        return (
                            "400 Bad Request",
                            json_err(&format!(
                                "编码后端 {} 在 Waydeck 中尚未实现（预留接口）",
                                parsed.display_name()
                            )),
                        );
                    }
                    cfg.backend = parsed.as_str().to_owned();
                } else {
                    return (
                        "400 Bad Request",
                        json_err(&format!(
                            "未知的编码后端 `{raw}`：仅支持 auto / vulkan / vaapi（nvenc / qsv 为预留接口）"
                        )),
                    );
                }
            }
            let cfg = cfg.normalized();
            let devices = discover_devices();
            if let Err(e) = resolve_gpu(&devices, &cfg) {
                return (
                    "400 Bad Request",
                    json_err(&format!("GPU / 编码器组合不可用：{e}")),
                );
            }
            let path = default_gpu_config_path();
            match cfg.save(Some(&path)) {
                Ok(written) => {
                    let active = ctx.snapshot.lock().unwrap().active_gpu.clone();
                    let mut body = build_gpu_status_json(active, &devices, &cfg);
                    let pending_restart = body
                        .get("pending_restart")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if let Some(obj) = body.as_object_mut() {
                        let message = if pending_restart {
                            format!(
                                "GPU 配置已保存到 {}，重启 waydeck-core 后生效",
                                written.display()
                            )
                        } else {
                            format!(
                                "GPU 配置已保存到 {}（与当前运行配置一致）",
                                written.display()
                            )
                        };
                        obj.insert("message".into(), serde_json::json!(message));
                    }
                    info!(path = %written.display(), device = %cfg.device, backend = %cfg.backend, "GPU config saved from Web UI");
                    ("200 OK", body.to_string())
                }
                Err(e) => (
                    "500 Internal Server Error",
                    json_err(&format!("保存 GPU 配置失败: {e}")),
                ),
            }
        }

        ("GET", "/api/apps") => {
            let active = ctx.snapshot.lock().unwrap().active_app_id.clone();
            let catalog = ctx.catalog.lock().unwrap();
            let proto_list = catalog.to_proto_list(active.as_deref());
            let apps: Vec<AppEntryInfo> = catalog
                .entries()
                .iter()
                .zip(proto_list.apps.into_iter())
                .map(|(entry, info)| AppEntryInfo {
                    id: info.id,
                    title: info.title,
                    category: info.category,
                    description: entry.description.clone(),
                    cover: entry.cover.clone(),
                    command: entry.command.clone(),
                    args: entry.args.clone(),
                    env: entry.env.clone(),
                    working_dir: entry.working_dir.clone(),
                    isolated_dbus: entry.isolated_dbus,
                    available: info.available,
                    running: info.running,
                })
                .collect();
            let active_app_id = active
                .as_deref()
                .filter(|id| catalog.find(id).is_some())
                .map(str::to_owned);
            (
                "200 OK",
                serde_json::json!({
                    "active_app_id": active_app_id,
                    "config_path": catalog.config_path().display().to_string(),
                    "apps": apps
                })
                .to_string(),
            )
        }

        ("POST", "/api/apps") => {
            #[derive(Deserialize)]
            struct UpsertAppReq {
                id: String,
                title: String,
                #[serde(default = "default_app_category")]
                category: String,
                #[serde(default)]
                description: String,
                #[serde(default)]
                cover: Option<String>,
                command: String,
                #[serde(default)]
                args: Vec<String>,
                #[serde(default)]
                env: Option<BTreeMap<String, String>>,
                #[serde(default)]
                working_dir: Option<String>,
                #[serde(default = "default_app_isolated_dbus")]
                isolated_dbus: bool,
            }
            fn default_app_category() -> String {
                "Launcher".into()
            }
            fn default_app_isolated_dbus() -> bool {
                true
            }
            let Ok(parsed) = serde_json::from_slice::<UpsertAppReq>(&req.body) else {
                return ("400 Bad Request", json_err("无效的应用 JSON 格式"));
            };
            let id = parsed.id.trim().to_owned();
            let title = parsed.title.trim().to_owned();
            let command = parsed.command.trim().to_owned();
            let category = if parsed.category.trim().is_empty() {
                "Launcher".to_owned()
            } else {
                parsed.category.trim().to_owned()
            };
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return (
                    "400 Bad Request",
                    json_err("应用 ID 仅支持字母、数字、- 和 _，且不能为空"),
                );
            }
            if title.is_empty() || command.is_empty() {
                return ("400 Bad Request", json_err("应用名称和启动命令不能为空"));
            }
            let args: Vec<String> = parsed
                .args
                .into_iter()
                .map(|a| a.trim().to_owned())
                .filter(|a| !a.is_empty())
                .collect();

            let mut catalog = ctx.catalog.lock().unwrap();
            let existing = catalog.find(&id).cloned();
            let cover = parsed
                .cover
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let entry = AppEntry {
                id: id.clone(),
                title,
                category,
                command,
                args,
                env: parsed
                    .env
                    .unwrap_or_else(|| existing.as_ref().map(|e| e.env.clone()).unwrap_or_default()),
                working_dir: parsed
                    .working_dir
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .or_else(|| existing.and_then(|e| e.working_dir)),
                description: parsed.description.trim().to_owned(),
                cover,
                isolated_dbus: parsed.isolated_dbus,
            };
            catalog.upsert(entry);
            if let Err(e) = catalog.save() {
                return ("500 Internal Server Error", json_err(&e.to_string()));
            }
            let updated = catalog.clone();
            drop(catalog);
            let _ = ctx.cmd_tx.send(WebCommand::SyncApps(updated));
            (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "message": format!("已保存应用 {id}（已热更新 Moonlight 列表）")
                })
                .to_string(),
            )
        }

        ("DELETE", p) if p.starts_with("/api/apps/") => {
            let app_id = url_decode(&p["/api/apps/".len()..]);
            let mut catalog = ctx.catalog.lock().unwrap();
            if !catalog.remove(&app_id) {
                return ("404 Not Found", json_err("未找到指定应用 ID"));
            }
            if let Err(e) = catalog.save() {
                return ("500 Internal Server Error", json_err(&e.to_string()));
            }
            let updated = catalog.clone();
            drop(catalog);
            let _ = ctx.cmd_tx.send(WebCommand::SyncApps(updated));
            (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "message": format!("已删除应用 {app_id}（已热更新 Moonlight 列表）")
                })
                .to_string(),
            )
        }

        ("GET", "/api/plugins") => {
            let active = ctx.snapshot.lock().unwrap().active_app_id.clone();
            let plugins_cat = ctx.plugins.lock().unwrap();
            let plugins: Vec<PluginEntryInfo> = plugins_cat
                .plugins()
                .iter()
                .map(|p| PluginEntryInfo {
                    id: p.manifest.id.clone(),
                    name: p.manifest.name.clone(),
                    version: p.manifest.version.clone(),
                    kind: p.manifest.kind.as_str().to_owned(),
                    category: p.manifest.category.clone(),
                    description: p.manifest.description.clone(),
                    entrypoint: p.entrypoint_path.display().to_string(),
                    dir: p.dir.display().to_string(),
                    requires: p.manifest.requires.clone(),
                    missing_requires: p.missing_requires.clone(),
                    entrypoint_executable: p.entrypoint_executable,
                    available: p.available,
                    running: active.as_deref() == Some(p.manifest.id.as_str()),
                    user_installed: p.user_installed,
                    source_url: p.source.as_ref().map(|s| s.url.clone()),
                    is_official: p.source.as_ref().is_some_and(|s| s.official),
                    author: p.manifest.author.clone(),
                    homepage: p.manifest.homepage.clone(),
                })
                .collect();
            let active_plugin_id = active
                .as_deref()
                .filter(|id| plugins_cat.find(id).is_some())
                .map(str::to_owned);
            let search_paths: Vec<String> = plugins_cat
                .search_paths()
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            (
                "200 OK",
                serde_json::json!({
                    "active_plugin_id": active_plugin_id,
                    "search_paths": search_paths,
                    "plugins": plugins
                })
                .to_string(),
            )
        }

        ("POST", "/api/plugins/launch") => {
            #[derive(Deserialize)]
            struct LaunchPluginReq {
                plugin_id: String,
            }
            let Ok(parsed) = serde_json::from_slice::<LaunchPluginReq>(&req.body) else {
                return ("400 Bad Request", json_err("expected {\"plugin_id\":\"...\"}"));
            };
            let plugins_cat = ctx.plugins.lock().unwrap();
            let Some(plugin) = plugins_cat.find(&parsed.plugin_id) else {
                return ("404 Not Found", json_err("未找到指定插件 ID"));
            };
            if !plugin.available {
                let reason = if !plugin.entrypoint_executable {
                    format!("插件入口不可执行: {}", plugin.entrypoint_path.display())
                } else {
                    format!("缺少系统依赖: {}", plugin.missing_requires.join(", "))
                };
                return ("400 Bad Request", json_err(&reason));
            }
            let plugin_name = plugin.manifest.name.clone();
            drop(plugins_cat);
            let _ = ctx.cmd_tx.send(WebCommand::LaunchApp {
                app_id: parsed.plugin_id.clone(),
            });
            (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "message": format!("正在启动插件 {plugin_name}")
                })
                .to_string(),
            )
        }

        ("POST", "/api/plugins/stop") => {
            let _ = ctx.cmd_tx.send(WebCommand::StopApp);
            ("200 OK", r#"{"ok":true,"message":"已发送停止插件指令"}"#.into())
        }

        ("POST", "/api/plugins/reload") => {
            let refreshed = PluginCatalog::load();
            let count = refreshed.plugins().len();
            *ctx.plugins.lock().unwrap() = refreshed.clone();
            let _ = ctx.cmd_tx.send(WebCommand::SyncPlugins(refreshed));
            (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "count": count,
                    "message": format!("已重新扫描插件，共发现 {count} 个（已热更新 Moonlight 列表）")
                })
                .to_string(),
            )
        }

        ("GET", "/api/plugins/registry") => {
            let override_url = req.query.get("url").map(String::as_str);
            match fetch_plugin_registry(override_url) {
                Ok((registry_url, reg)) => {
                    let installed_cat = ctx.plugins.lock().unwrap();
                    let entries: Vec<serde_json::Value> = reg
                        .plugins
                        .into_iter()
                        .map(|p| {
                            let existing = installed_cat.find(&p.id);
                            let installed_version =
                                existing.map(|e| e.manifest.version.clone());
                            let update_available = installed_version
                                .as_deref()
                                .is_some_and(|v| v != p.version);
                            serde_json::json!({
                                "id": p.id,
                                "name": p.name,
                                "version": p.version,
                                "kind": p.kind.as_str(),
                                "category": p.category,
                                "description": p.description,
                                "requires": p.requires,
                                "install_url": p.install_url,
                                "author": p.author,
                                "homepage": p.homepage,
                                "installed": existing.is_some(),
                                "installed_version": installed_version,
                                "update_available": update_available,
                            })
                        })
                        .collect();
                    (
                        "200 OK",
                        serde_json::json!({
                            "ok": true,
                            "registry_url": registry_url,
                            "updated_at": reg.updated_at,
                            "plugins": entries
                        })
                        .to_string(),
                    )
                }
                Err(e) => ("502 Bad Gateway", json_err(&e.to_string())),
            }
        }

        ("POST", "/api/plugins/install") => {
            #[derive(Deserialize)]
            struct InstallPluginReq {
                url: String,
                #[serde(default)]
                id: Option<String>,
                #[serde(default)]
                official: bool,
            }
            let Ok(parsed) = serde_json::from_slice::<InstallPluginReq>(&req.body) else {
                return ("400 Bad Request", json_err("无效的插件安装请求 JSON"));
            };
            match install_plugin_from_url(&parsed.url, parsed.id.as_deref(), parsed.official) {
                Ok(installed) => {
                    let refreshed = PluginCatalog::load();
                    *ctx.plugins.lock().unwrap() = refreshed.clone();
                    let _ = ctx.cmd_tx.send(WebCommand::SyncPlugins(refreshed));
                    (
                        "200 OK",
                        serde_json::json!({
                            "ok": true,
                            "id": installed.manifest.id,
                            "version": installed.manifest.version,
                            "message": format!(
                                "已安装插件 {} v{}（已热更新 Moonlight 列表）",
                                installed.manifest.name, installed.manifest.version
                            )
                        })
                        .to_string(),
                    )
                }
                Err(e) => ("400 Bad Request", json_err(&e.to_string())),
            }
        }

        ("DELETE", p) if p.starts_with("/api/plugins/") => {
            let plugin_id = url_decode(&p["/api/plugins/".len()..]);
            let active = ctx.snapshot.lock().unwrap().active_app_id.clone();
            if active.as_deref() == Some(plugin_id.as_str()) {
                return ("409 Conflict", json_err("请先停止该插件后再卸载"));
            }
            {
                let plugins_cat = ctx.plugins.lock().unwrap();
                if let Some(existing) = plugins_cat.find(&plugin_id)
                    && !existing.user_installed
                {
                    return (
                        "403 Forbidden",
                        json_err("系统级插件请通过系统包管理器卸载"),
                    );
                }
            }
            match uninstall_plugin(&plugin_id) {
                Ok(()) => {
                    let refreshed = PluginCatalog::load();
                    *ctx.plugins.lock().unwrap() = refreshed.clone();
                    let _ = ctx.cmd_tx.send(WebCommand::SyncPlugins(refreshed));
                    (
                        "200 OK",
                        serde_json::json!({
                            "ok": true,
                            "message": format!("已卸载插件 {plugin_id}（已热更新 Moonlight 列表）")
                        })
                        .to_string(),
                    )
                }
                Err(e) => ("400 Bad Request", json_err(&e.to_string())),
            }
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

        ("GET", "/api/mcp") => ("200 OK", build_mcp_status_json(ctx).to_string()),

        ("POST", "/api/mcp/config") => {
            let patch: McpConfigPatch = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(e) => return ("400 Bad Request", json_err(&format!("无效的 MCP 配置 JSON: {e}"))),
            };
            match ctx.mcp.apply_config_patch(patch, true) {
                Ok(_) => {
                    let mut body = build_mcp_status_json(ctx);
                    if let Some(obj) = body.as_object_mut() {
                        obj.insert("message".into(), serde_json::json!("MCP 配置已保存并热应用"));
                    }
                    ("200 OK", body.to_string())
                }
                Err(e) => ("400 Bad Request", json_err(&format!("保存 MCP 配置失败: {e}"))),
            }
        }

        ("POST", "/api/mcp/test") => {
            if !ctx.mcp.is_enabled() {
                return ("400 Bad Request", json_err("MCP 端点当前已禁用，请先开启后再测试"));
            }
            let t0 = std::time::Instant::now();
            let init_req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": DEFAULT_MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "waydeck-webui-selfcheck", "version": env!("CARGO_PKG_VERSION") }
                }
            });
            let (init_resp, sid) = ctx.mcp.handle_single_message(init_req);
            let list_req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            });
            let (list_resp, _) = ctx.mcp.handle_single_message(list_req);
            if let Some(ref s) = sid {
                ctx.mcp.delete_session(s);
            }
            let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let protocol_version = init_resp
                .as_ref()
                .and_then(|v| v.pointer("/result/protocolVersion"))
                .and_then(|v| v.as_str())
                .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION)
                .to_owned();
            let server_info = init_resp
                .as_ref()
                .and_then(|v| v.pointer("/result/serverInfo"))
                .cloned()
                .unwrap_or(serde_json::json!({}));
            let tool_count = list_resp
                .as_ref()
                .and_then(|v| v.pointer("/result/tools"))
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "latency_ms": (latency_ms * 100.0).round() / 100.0,
                    "protocol_version": protocol_version,
                    "tool_count": tool_count,
                    "server_info": server_info,
                    "message": format!("MCP 自检通过：{tool_count} 个工具可用（{latency_ms:.1} ms）")
                })
                .to_string(),
            )
        }

        ("POST", "/api/mcp/debug-sessions/stop-all") => {
            let stopped = ctx.mcp.debug_manager.stop_all();
            (
                "200 OK",
                serde_json::json!({
                    "ok": true,
                    "stopped": stopped,
                    "message": format!("已停止 {stopped} 个隔离调试会话")
                })
                .to_string(),
            )
        }

        ("DELETE", p) if p.starts_with("/api/mcp/debug-sessions/") => {
            let sid = url_decode(&p["/api/mcp/debug-sessions/".len()..]);
            match ctx.mcp.debug_manager.stop_session(&sid) {
                Ok(true) => (
                    "200 OK",
                    serde_json::json!({
                        "ok": true,
                        "message": format!("已停止隔离调试会话 {sid}")
                    })
                    .to_string(),
                ),
                Ok(false) => ("404 Not Found", json_err(&format!("未找到调试会话 {sid}"))),
                Err(e) => ("500 Internal Server Error", json_err(&format!("停止调试会话失败: {e}"))),
            }
        }

        _ => ("404 Not Found", json_err("API route not found")),
    }
}

fn build_gpu_status_json(
    active: Option<ActiveGpuInfo>,
    devices: &[GpuDevice],
    saved: &GpuConfig,
) -> serde_json::Value {
    let config_path = default_gpu_config_path().display().to_string();
    let config_device_id = if saved.device == waydeck_gpu::AUTO {
        None
    } else {
        find_device(devices, &saved.device).map(|d| d.id.clone())
    };
    let saved_resolved = resolve_gpu(devices, saved).ok();
    let pending_restart = match (&active, &saved_resolved) {
        (Some(a), Some(r)) => a.device_id != r.device.id || a.backend != r.backend.as_str(),
        (Some(_), None) => true,
        (None, _) => false,
    };
    let backends: Vec<serde_json::Value> = EncoderBackend::ALL
        .iter()
        .map(|b| {
            serde_json::json!({
                "backend": b.as_str(),
                "label": b.display_name(),
                "implemented": b.is_implemented(),
            })
        })
        .collect();
    let devices_json: Vec<serde_json::Value> = devices
        .iter()
        .map(|d| {
            let mut v = serde_json::to_value(d).unwrap_or_else(|_| serde_json::json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "pipeline_ready".into(),
                    serde_json::json!(d.is_pipeline_ready()),
                );
            }
            v
        })
        .collect();
    serde_json::json!({
        "ok": true,
        "config_path": config_path,
        "config": saved,
        "config_device_id": config_device_id,
        "pending_restart": pending_restart,
        "active": active,
        "single_gpu_pipeline": true,
        "pipeline_policy": "整个串流管线（合成器 / XWayland / DMA-BUF 零拷贝 / 桌面捕获 / 硬件编码）只使用所选的一张 GPU，禁止跨显卡拷贝；所选设备必须同时具备 DRM render node 与 Vulkan 物理设备。",
        "devices": devices_json,
        "backends": backends,
    })
}

fn build_mcp_status_json(ctx: &WebSharedContext) -> serde_json::Value {
    let cfg = ctx.mcp.current_config();
    let web_port = ctx.snapshot.lock().unwrap().web_port;
    let debug_sessions = ctx.mcp.debug_manager.list_sessions();
    let raw_tools = ctx.mcp.tool_definitions();
    let tools: Vec<serde_json::Value> = raw_tools
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|t| {
                    let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let description = t.get("description").and_then(|v| v.as_str()).unwrap_or("");
                    let category = if name.contains("stream") || name == "get_server_status" {
                        "stream"
                    } else if name.contains("plugin") {
                        "plugins"
                    } else if name.contains("debug") || name == "test_app_launch" {
                        "debug"
                    } else {
                        "apps"
                    };
                    serde_json::json!({
                        "name": name,
                        "category": category,
                        "description": description,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let exe_path = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "waydeck-server".to_owned());

    serde_json::json!({
        "ok": true,
        "enabled": cfg.enabled,
        "auth_enabled": cfg.auth_token.is_some(),
        "auth_token": cfg.auth_token,
        "config_path": ctx.mcp.config_path().display().to_string(),
        "protocol_version": DEFAULT_MCP_PROTOCOL_VERSION,
        "web_port": web_port,
        "executable_path": exe_path,
        "active_mcp_sessions": ctx.mcp.active_session_count(),
        "tool_count": tools.len(),
        "tools": tools,
        "debug_engine": {
            "drm_device": cfg.drm_device,
            "vulkan_device_index": cfg.vulkan_device_index,
            "default_enable_xwayland": cfg.default_enable_xwayland,
        },
        "debug_sessions": debug_sessions,
    })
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
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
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
        headers,
        body,
    })
}

fn write_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write_resp_with_headers(stream, status, content_type, &[], body)
}

fn write_resp_with_headers(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut hdr = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Authorization, Mcp-Session-Id, MCP-Protocol-Version\r\n\
         Access-Control-Expose-Headers: Mcp-Session-Id\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        hdr.push_str(&format!("{k}: {v}\r\n"));
    }
    hdr.push_str("\r\n");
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
