pub mod debug_session;
pub mod tools;

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use crossbeam_channel::Sender;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, info, warn};
use waydeck_compat_moonlight::MoonlightServer;

use waydeck_gpu::{GpuConfig, discover_devices, resolve_gpu};
use crate::apps::AppCatalog;
use crate::plugins::PluginCatalog;
use crate::session::ResolutionPreset;
use crate::web::{TuningConfig, TuningConfigPatch, WebCommand, WebSnapshot};

use self::debug_session::{DebugEngineConfig, DebugSessionManager};
use self::tools::{
    build_apps_json, build_plugins_json, build_server_status_json, dispatch_tool,
    list_tool_definitions, validate_tuning_patch, ToolDispatchError,
};

pub const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

const MCP_SERVER_INSTRUCTIONS: &str = "\
Waydeck MCP server controls the headless Wayland game streaming host.\n\
- Use `get_server_status`, `get_stream_config`, `set_stream_config`, and `control_stream` to inspect and tune live streaming parameters.\n\
- Use `list_apps`, `get_app`, `upsert_app`, `delete_app`, `launch_app`, `stop_app`, and `get_app_logs` to manage apps in apps.toml (changes hot-reload Moonlight).\n\
- Use `list_plugins`, `list_plugin_registry`, `install_plugin`, `create_plugin`, `configure_plugin`, `uninstall_plugin`, and `reload_plugins` to manage Waydeck plugins.\n\
- After configuring an app or plugin, use `test_app_launch` to verify whether it launches cleanly inside a completely isolated ephemeral Wayland (+ XWayland) session without affecting the host desktop or live stream, inspecting mapped windows, rendered frames, logs, and screenshots.\n\
- For multi-step UI debugging (dialogs, login screens, menus), use `start_debug_session`, `inspect_debug_session`, `send_debug_input`, and `stop_debug_session`.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpPersistedConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub auth_token: Option<String>,
    #[serde(default = "default_drm_device")]
    pub drm_device: String,
    #[serde(default)]
    pub vulkan_device_index: Option<i32>,
    #[serde(default = "default_true")]
    pub default_enable_xwayland: bool,
    #[serde(default)]
    pub disable_syncobj: bool,
}

fn default_true() -> bool {
    true
}

fn default_drm_device() -> String {
    waydeck_gpu::default_drm_device()
}

impl Default for McpPersistedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auth_token: None,
            drm_device: default_drm_device(),
            vulkan_device_index: None,
            default_enable_xwayland: true,
            disable_syncobj: false,
        }
    }
}

pub fn default_mcp_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("waydeck/mcp.toml");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".config/waydeck/mcp.toml");
    }
    PathBuf::from("/tmp/waydeck-mcp.toml")
}

impl McpPersistedConfig {
    pub fn load(path: Option<&Path>) -> Self {
        let p = path.map(PathBuf::from).unwrap_or_else(default_mcp_config_path);
        match std::fs::read_to_string(&p) {
            Ok(raw) => match toml::from_str::<McpPersistedConfig>(&raw) {
                Ok(mut cfg) => {
                    cfg.auth_token = cfg
                        .auth_token
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());
                    if cfg.drm_device.trim().is_empty() {
                        cfg.drm_device = default_drm_device();
                    }
                    cfg
                }
                Err(e) => {
                    warn!(path = %p.display(), error = %e, "failed to parse mcp.toml; using defaults");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create dir {}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).context("failed to serialize mcp.toml")?;
        std::fs::write(path, body)
            .with_context(|| format!("failed to write {}", path.display()))?;
        Ok(())
    }

    pub fn to_debug_engine_config(&self) -> DebugEngineConfig {
        DebugEngineConfig {
            drm_device: self.drm_device.clone(),
            vulkan_device_index: self.vulkan_device_index,
            default_enable_xwayland: self.default_enable_xwayland,
            disable_syncobj: self.disable_syncobj,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpConfigPatch {
    pub enabled: Option<bool>,
    pub auth_token: Option<String>,
    #[serde(default)]
    pub clear_auth_token: bool,
    pub drm_device: Option<String>,
    pub vulkan_device_index: Option<Option<i32>>,
    pub default_enable_xwayland: Option<bool>,
    pub disable_syncobj: Option<bool>,
}

pub struct McpState {
    pub snapshot: Arc<Mutex<WebSnapshot>>,
    pub catalog: Arc<Mutex<AppCatalog>>,
    pub plugins: Arc<Mutex<PluginCatalog>>,
    pub moonlight: Option<Arc<MoonlightServer>>,
    pub cmd_tx: Option<Sender<WebCommand>>,
    pub debug_manager: Arc<DebugSessionManager>,
    enabled: AtomicBool,
    auth_token: Mutex<Option<String>>,
    config_path: Mutex<PathBuf>,
    sessions: Mutex<HashSet<String>>,
}

impl McpState {
    pub fn from_live(
        snapshot: Arc<Mutex<WebSnapshot>>,
        catalog: Arc<Mutex<AppCatalog>>,
        plugins: Arc<Mutex<PluginCatalog>>,
        moonlight: Option<Arc<MoonlightServer>>,
        cmd_tx: Sender<WebCommand>,
        enabled: bool,
        debug_cfg: DebugEngineConfig,
        auth_token: Option<String>,
        config_path: Option<PathBuf>,
    ) -> Self {
        Self {
            snapshot,
            catalog,
            plugins,
            moonlight,
            cmd_tx: Some(cmd_tx),
            debug_manager: Arc::new(DebugSessionManager::new(debug_cfg)),
            enabled: AtomicBool::new(enabled),
            auth_token: Mutex::new(auth_token.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())),
            config_path: Mutex::new(config_path.unwrap_or_else(default_mcp_config_path)),
            sessions: Mutex::new(HashSet::new()),
        }
    }

    pub fn standalone(
        apps_config: Option<PathBuf>,
        debug_cfg: DebugEngineConfig,
    ) -> Result<Self> {
        let catalog = AppCatalog::load(apps_config.as_deref())?;
        let plugins = PluginCatalog::load();
        let devices = discover_devices();
        let resolved = resolve_gpu(&devices, &GpuConfig::default()).ok();
        let gpu_name = resolved
            .as_ref()
            .map(|r| r.gpu_name().to_owned())
            .unwrap_or_else(|| "Unknown GPU".into());
        let encoder_name = resolved
            .as_ref()
            .map(|r| r.default_encoder_name())
            .unwrap_or_else(|| "hevc_vulkan".into());
        let active_gpu = resolved
            .as_ref()
            .map(crate::web::ActiveGpuInfo::from_resolved);
        let hostname = get_hostname();
        let snap = WebSnapshot {
            hostname,
            mode: "standalone".into(),
            transport: "none".into(),
            gpu_name,
            encoder_name,
            active_gpu,
            wayland_display: None,
            web_port: 0,
            active_session: None,
            active_app_id: None,
            frames_sent: 0,
            idr_count: 0,
            fps: 0.0,
            compute_us: 0,
            encode_us: 0,
            bitrate_kbps: 80_000,
            fec_m: 1,
            active_fec_pct: 20,
            config: TuningConfig {
                bitrate_kbps: 80_000,
                max_bitrate_kbps: 150_000,
                rate_control_strategy: "balanced".into(),
                resolution_preset: "native".into(),
                pacing_fraction: 0.25,
                max_pacing_us: 2500,
                fec_percentage: 20,
                min_required_fec_packets: 2,
                default_width: 2560,
                default_height: 1664,
                default_fps: 60,
                force_fixed_pacing: false,
                macos_keymap: false,
            },
            history: VecDeque::new(),
        };
        Ok(Self {
            snapshot: Arc::new(Mutex::new(snap)),
            catalog: Arc::new(Mutex::new(catalog)),
            plugins: Arc::new(Mutex::new(plugins)),
            moonlight: None,
            cmd_tx: None,
            debug_manager: Arc::new(DebugSessionManager::new(debug_cfg)),
            enabled: AtomicBool::new(true),
            auth_token: Mutex::new(None),
            config_path: Mutex::new(default_mcp_config_path()),
            sessions: Mutex::new(HashSet::new()),
        })
    }

    pub fn is_live_daemon(&self) -> bool {
        self.cmd_tx.is_some()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn auth_token(&self) -> Option<String> {
        self.auth_token.lock().unwrap().clone()
    }

    pub fn config_path(&self) -> PathBuf {
        self.config_path.lock().unwrap().clone()
    }

    pub fn active_session_count(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }

    pub fn tool_definitions(&self) -> Value {
        list_tool_definitions()
    }

    pub fn current_config(&self) -> McpPersistedConfig {
        let debug_cfg = self.debug_manager.engine_config();
        McpPersistedConfig {
            enabled: self.is_enabled(),
            auth_token: self.auth_token(),
            drm_device: debug_cfg.drm_device,
            vulkan_device_index: debug_cfg.vulkan_device_index,
            default_enable_xwayland: debug_cfg.default_enable_xwayland,
            disable_syncobj: debug_cfg.disable_syncobj,
        }
    }

    pub fn apply_config_patch(&self, patch: McpConfigPatch, persist: bool) -> Result<McpPersistedConfig> {
        if let Some(enabled) = patch.enabled {
            self.set_enabled(enabled);
        }
        if patch.clear_auth_token {
            *self.auth_token.lock().unwrap() = None;
        } else if let Some(tok) = patch.auth_token {
            let clean = tok.trim().to_owned();
            *self.auth_token.lock().unwrap() = if clean.is_empty() { None } else { Some(clean) };
        }

        let mut debug_cfg = self.debug_manager.engine_config();
        if let Some(drm) = patch.drm_device {
            let clean = drm.trim().to_owned();
            if clean.is_empty() {
                bail!("drm_device cannot be empty");
            }
            debug_cfg.drm_device = clean;
        }
        if let Some(vk) = patch.vulkan_device_index {
            if let Some(idx) = vk && idx < 0 {
                bail!("vulkan_device_index must be >= 0");
            }
            debug_cfg.vulkan_device_index = vk;
        }
        if let Some(xw) = patch.default_enable_xwayland {
            debug_cfg.default_enable_xwayland = xw;
        }
        if let Some(disable) = patch.disable_syncobj {
            debug_cfg.disable_syncobj = disable;
        }
        // Normalize and validate the debug pipeline against one physical GPU: fill a
        // missing Vulkan index from discovery, reject DRM/Vulkan pairs from different
        // GPUs before mutating runtime state.
        let pair = waydeck_gpu::resolve_pipeline_pair(
            &debug_cfg.drm_device,
            debug_cfg.vulkan_device_index,
        )?;
        debug_cfg.drm_device = pair.drm_node;
        debug_cfg.vulkan_device_index = Some(pair.vulkan_device_index);
        self.debug_manager.update_engine_config(debug_cfg);

        let updated = self.current_config();
        if persist {
            let path = self.config_path();
            updated.save(&path)?;
        }
        Ok(updated)
    }

    pub fn check_auth(&self, auth_header: Option<&str>) -> bool {
        let guard = self.auth_token.lock().unwrap();
        let Some(ref expected) = *guard else {
            return true;
        };
        let Some(hdr) = auth_header else {
            return false;
        };
        let provided = hdr
            .strip_prefix("Bearer ")
            .or_else(|| hdr.strip_prefix("bearer "))
            .unwrap_or(hdr)
            .trim();
        provided == expected.trim()
    }

    pub fn apply_tuning_patch(&self, patch: TuningConfigPatch) -> Result<TuningConfig> {
        validate_tuning_patch(&patch)?;

        if let Some(ref ml) = self.moonlight {
            ml.update_video_tuning(
                patch.pacing_fraction,
                patch.max_pacing_us,
                patch.fec_percentage,
                patch.min_required_fec_packets,
            );
        }

        let updated = {
            let mut snap = self.snapshot.lock().unwrap();
            if let Some(b) = patch.bitrate_kbps {
                snap.config.bitrate_kbps = b.clamp(1_000, 300_000);
            }
            if let Some(mb) = patch.max_bitrate_kbps {
                snap.config.max_bitrate_kbps = mb.clamp(5_000, 300_000);
            }
            if let Some(ref s) = patch.rate_control_strategy
                && let Some(parsed) = waydeck_sync::RateControlStrategy::parse_str(s)
            {
                snap.config.rate_control_strategy = parsed.as_str().to_owned();
            }
            if let Some(ref r) = patch.resolution_preset
                && let Some(parsed) = ResolutionPreset::parse_str(r)
            {
                snap.config.resolution_preset = parsed.as_str().to_owned();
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
            snap.config.clone()
        };

        if let Some(ref tx) = self.cmd_tx {
            let _ = tx.send(WebCommand::UpdateConfig(patch));
        }

        Ok(updated)
    }

    fn allocate_session_id(&self) -> String {
        let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let sid = format!("wdmcp-{}-{seq}-{:x}", std::process::id(), ts & 0xffff_ffff);
        self.sessions.lock().unwrap().insert(sid.clone());
        sid
    }

    pub fn delete_session(&self, session_id: &str) -> bool {
        self.sessions.lock().unwrap().remove(session_id)
    }

    pub fn handle_http_post(&self, body: &[u8], incoming_session_id: Option<&str>) -> McpHttpResult {
        let parsed: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(e) => {
                let err = jsonrpc_error(Value::Null, -32700, format!("Parse error: {e}"));
                return McpHttpResult {
                    status: "400 Bad Request",
                    body: err.to_string(),
                    session_id: incoming_session_id.map(str::to_owned),
                };
            }
        };

        let mut assigned_session_id = incoming_session_id.map(str::to_owned);

        if let Value::Array(items) = parsed {
            if items.is_empty() {
                let err = jsonrpc_error(Value::Null, -32600, "Invalid Request: empty batch".into());
                return McpHttpResult {
                    status: "400 Bad Request",
                    body: err.to_string(),
                    session_id: assigned_session_id,
                };
            }
            let mut responses = Vec::new();
            for item in items {
                let (resp_opt, maybe_sid) = self.handle_single_message(item);
                if let Some(sid) = maybe_sid {
                    assigned_session_id = Some(sid);
                }
                if let Some(resp) = resp_opt {
                    responses.push(resp);
                }
            }
            if responses.is_empty() {
                return McpHttpResult {
                    status: "202 Accepted",
                    body: String::new(),
                    session_id: assigned_session_id,
                };
            }
            return McpHttpResult {
                status: "200 OK",
                body: Value::Array(responses).to_string(),
                session_id: assigned_session_id,
            };
        }

        let (resp_opt, maybe_sid) = self.handle_single_message(parsed);
        if let Some(sid) = maybe_sid {
            assigned_session_id = Some(sid);
        }
        match resp_opt {
            Some(resp) => McpHttpResult {
                status: "200 OK",
                body: resp.to_string(),
                session_id: assigned_session_id,
            },
            None => McpHttpResult {
                status: "202 Accepted",
                body: String::new(),
                session_id: assigned_session_id,
            },
        }
    }

    pub fn handle_single_message(&self, msg: Value) -> (Option<Value>, Option<String>) {
        let Some(obj) = msg.as_object() else {
            return (
                Some(jsonrpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: expected JSON object".into(),
                )),
                None,
            );
        };

        let id_opt = obj.get("id").cloned();
        let is_notification = id_opt.is_none();

        let Some(method) = obj.get("method").and_then(|v| v.as_str()) else {
            if is_notification {
                return (None, None);
            }
            return (
                Some(jsonrpc_error(
                    id_opt.unwrap_or(Value::Null),
                    -32600,
                    "Invalid Request: missing `method`".into(),
                )),
                None,
            );
        };

        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
        debug!(method, is_notification, "handling MCP JSON-RPC message");

        if is_notification {
            match method {
                "notifications/initialized" | "notifications/cancelled" => {}
                _ => debug!(method, "ignoring unknown MCP notification"),
            }
            return (None, None);
        }

        let id = id_opt.unwrap();
        match method {
            "initialize" => {
                let requested_ver = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION);
                let negotiated_ver = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested_ver) {
                    requested_ver
                } else {
                    DEFAULT_MCP_PROTOCOL_VERSION
                };
                let sid = self.allocate_session_id();
                let result = json!({
                    "protocolVersion": negotiated_ver,
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "resources": { "subscribe": false, "listChanged": false },
                    },
                    "serverInfo": {
                        "name": "waydeck-core",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": MCP_SERVER_INSTRUCTIONS,
                });
                (Some(jsonrpc_result(id, result)), Some(sid))
            }

            "ping" => (Some(jsonrpc_result(id, json!({}))), None),

            "tools/list" => (
                Some(jsonrpc_result(
                    id,
                    json!({
                        "tools": list_tool_definitions(),
                    }),
                )),
                None,
            ),

            "tools/call" => {
                let Some(tool_name) = params.get("name").and_then(|v| v.as_str()) else {
                    return (
                        Some(jsonrpc_error(
                            id,
                            -32602,
                            "Invalid params: missing `name` in tools/call".into(),
                        )),
                        None,
                    );
                };
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match dispatch_tool(self, tool_name, arguments) {
                    Ok(out) => (Some(jsonrpc_result(id, out.into_mcp_result())), None),
                    Err(ToolDispatchError::UnknownTool(unknown)) => (
                        Some(jsonrpc_error(
                            id,
                            -32602,
                            format!("Unknown tool `{unknown}`"),
                        )),
                        None,
                    ),
                }
            }

            "resources/list" => (
                Some(jsonrpc_result(
                    id,
                    json!({
                        "resources": [
                            {
                                "uri": "waydeck://status",
                                "name": "Waydeck Server Status",
                                "description": "Live server health, GPU/encoder, active streaming session, telemetry, and active debug sessions.",
                                "mimeType": "application/json"
                            },
                            {
                                "uri": "waydeck://config",
                                "name": "Waydeck Streaming Config",
                                "description": "Current streaming bitrate, rate-control strategy, resolution preset, pacing, and FEC settings.",
                                "mimeType": "application/json"
                            },
                            {
                                "uri": "waydeck://apps",
                                "name": "Waydeck App Catalog",
                                "description": "Configured applications in apps.toml.",
                                "mimeType": "application/json"
                            },
                            {
                                "uri": "waydeck://plugins",
                                "name": "Waydeck Plugins",
                                "description": "Installed Waydeck plugins and dependency status.",
                                "mimeType": "application/json"
                            },
                            {
                                "uri": "waydeck://debug-sessions",
                                "name": "Active Isolated Wayland Debug Sessions",
                                "description": "Currently running isolated Wayland debug sessions.",
                                "mimeType": "application/json"
                            }
                        ]
                    }),
                )),
                None,
            ),

            "resources/read" => {
                let Some(uri) = params.get("uri").and_then(|v| v.as_str()) else {
                    return (
                        Some(jsonrpc_error(
                            id,
                            -32602,
                            "Invalid params: missing `uri` in resources/read".into(),
                        )),
                        None,
                    );
                };
                let data = match uri {
                    "waydeck://status" => Some(build_server_status_json(self)),
                    "waydeck://config" => {
                        let cfg = self.snapshot.lock().unwrap().config.clone();
                        Some(json!(cfg))
                    }
                    "waydeck://apps" => Some(build_apps_json(self)),
                    "waydeck://plugins" => Some(build_plugins_json(self)),
                    "waydeck://debug-sessions" => {
                        Some(json!({ "sessions": self.debug_manager.list_sessions() }))
                    }
                    _ => None,
                };
                match data {
                    Some(val) => {
                        let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into());
                        (
                            Some(jsonrpc_result(
                                id,
                                json!({
                                    "contents": [{
                                        "uri": uri,
                                        "mimeType": "application/json",
                                        "text": text,
                                    }]
                                }),
                            )),
                            None,
                        )
                    }
                    None => (
                        Some(jsonrpc_error(
                            id,
                            -32002,
                            format!("Resource not found: {uri}"),
                        )),
                        None,
                    ),
                }
            }

            "prompts/list" => (Some(jsonrpc_result(id, json!({ "prompts": [] }))), None),

            _ => (
                Some(jsonrpc_error(
                    id,
                    -32601,
                    format!("Method not found: `{method}`"),
                )),
                None,
            ),
        }
    }
}

pub struct McpHttpResult {
    pub status: &'static str,
    pub body: String,
    pub session_id: Option<String>,
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i32, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn get_hostname() -> String {
    let mut buf = [0u8; 128];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        "localhost".into()
    }
}

/* ---- Stdio MCP Transport (`waydeck-server mcp`) ---- */

#[derive(Debug, Clone)]
pub struct StdioMcpOptions {
    pub server_url: String,
    pub standalone: bool,
    pub mcp_token: Option<String>,
    pub apps_config: Option<PathBuf>,
    pub debug_cfg: DebugEngineConfig,
}

struct ParsedHttpUrl {
    host_port: String,
    host_header: String,
    path: String,
}

fn parse_http_mcp_url(raw: &str) -> Result<ParsedHttpUrl> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("stdio proxy only supports http:// URLs (got `{raw}`)"))?;
    let (authority, path_part) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, "/mcp".to_owned()),
    };
    let path = if path_part == "/" {
        "/mcp".to_owned()
    } else if path_part.ends_with("/mcp") {
        path_part
    } else {
        format!("{path_part}/mcp")
    };
    let host_port = if authority.contains(':') {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };
    Ok(ParsedHttpUrl {
        host_port,
        host_header: authority.to_owned(),
        path,
    })
}

fn forward_jsonrpc_over_http(
    url: &ParsedHttpUrl,
    token: Option<&str>,
    session_id: &mut Option<String>,
    payload: &str,
) -> Result<Option<String>> {
    let mut stream = TcpStream::connect(&url.host_port)
        .with_context(|| format!("failed connecting to Waydeck MCP endpoint {}", url.host_port))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        url.path,
        url.host_header,
        payload.len()
    );
    if let Some(tok) = token.filter(|t| !t.trim().is_empty()) {
        req.push_str(&format!("Authorization: Bearer {}\r\n", tok.trim()));
    }
    if let Some(sid) = session_id.as_deref() {
        req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut raw_resp = Vec::new();
    stream.read_to_end(&mut raw_resp)?;

    let header_end = raw_resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from Waydeck MCP server"))?;
    let header_text = String::from_utf8_lossy(&raw_resp[..header_end]);
    let body_bytes = &raw_resp[header_end + 4..];

    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);

    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("mcp-session-id")
        {
            let sid = v.trim();
            if !sid.is_empty() {
                *session_id = Some(sid.to_owned());
            }
        }
    }

    if status_code == 202 || body_bytes.is_empty() {
        return Ok(None);
    }
    if status_code == 401 {
        bail!("Waydeck MCP server rejected authentication (401 Unauthorized); pass `--mcp-token`");
    }
    if status_code >= 500 {
        bail!(
            "Waydeck MCP server returned HTTP {status_code}: {}",
            String::from_utf8_lossy(body_bytes).trim()
        );
    }
    Ok(Some(String::from_utf8_lossy(body_bytes).trim().to_owned()))
}

fn check_daemon_reachable(url: &ParsedHttpUrl) -> bool {
    TcpStream::connect(&url.host_port).is_ok()
}

/// Run the MCP server over `stdin`/`stdout` (newline-delimited JSON-RPC 2.0).
/// Automatically proxies to a running `waydeck-server run` HTTP `/mcp` endpoint when reachable
/// (so streaming config changes & Moonlight app reloads take effect live), and seamlessly
/// falls back to standalone mode if no daemon is running or `--standalone` is set.
pub fn run_stdio_mcp(opts: StdioMcpOptions) -> Result<()> {
    let proxy_url = if !opts.standalone {
        let parsed = parse_http_mcp_url(&opts.server_url)?;
        if check_daemon_reachable(&parsed) {
            info!(
                endpoint = %format!("http://{}{}", parsed.host_port, parsed.path),
                "waydeck-server mcp running in live HTTP proxy mode"
            );
            Some(parsed)
        } else {
            warn!(
                server_url = %opts.server_url,
                "no running waydeck-server detected; running MCP in standalone local mode"
            );
            None
        }
    } else {
        info!("waydeck-server mcp running in standalone local mode");
        None
    };

    let local_state = if proxy_url.is_none() {
        Some(McpState::standalone(opts.apps_config, opts.debug_cfg)?)
    } else {
        None
    };

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut session_id: Option<String> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(ref url) = proxy_url {
            match forward_jsonrpc_over_http(
                url,
                opts.mcp_token.as_deref(),
                &mut session_id,
                trimmed,
            ) {
                Ok(Some(resp_json)) => {
                    writeln!(writer, "{resp_json}")?;
                    writer.flush()?;
                }
                Ok(None) => {}
                Err(e) => {
                    let id = serde_json::from_str::<Value>(trimmed)
                        .ok()
                        .and_then(|v| v.get("id").cloned())
                        .unwrap_or(Value::Null);
                    if !id.is_null() {
                        let err = jsonrpc_error(id, -32603, e.to_string());
                        writeln!(writer, "{err}")?;
                        writer.flush()?;
                    }
                }
            }
        } else if let Some(ref state) = local_state {
            let res = state.handle_http_post(trimmed.as_bytes(), session_id.as_deref());
            if let Some(sid) = res.session_id {
                session_id = Some(sid);
            }
            if !res.body.is_empty() {
                writeln!(writer, "{}", res.body)?;
                writer.flush()?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_state(label: &str) -> (McpState, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "waydeck-mcp-test-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let apps_path = dir.join("apps.toml");
        std::fs::write(
            &apps_path,
            r#"
[[apps]]
id = "demo"
title = "Demo App"
category = "Launcher"
command = "sh"
args = ["-c", "echo hi"]
"#,
        )
        .unwrap();
        let state = McpState::standalone(Some(apps_path), DebugEngineConfig::default()).unwrap();
        (state, dir)
    }

    #[test]
    fn mcp_initialize_list_tools_and_resources() {
        let (state, dir) = make_test_state("init");
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }
        });
        let resp = state.handle_http_post(init_req.to_string().as_bytes(), None);
        assert_eq!(resp.status, "200 OK");
        assert!(resp.session_id.is_some());
        let body: Value = serde_json::from_str(&resp.body).unwrap();
        assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(body["result"]["serverInfo"]["name"], "waydeck-core");

        // Notification returns 202 Accepted with empty body
        let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let notif_resp = state.handle_http_post(notif.to_string().as_bytes(), resp.session_id.as_deref());
        assert_eq!(notif_resp.status, "202 Accepted");
        assert!(notif_resp.body.is_empty());

        // tools/list returns all expected tools
        let list_req = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let list_resp = state.handle_http_post(list_req.to_string().as_bytes(), resp.session_id.as_deref());
        let list_body: Value = serde_json::from_str(&list_resp.body).unwrap();
        let tools = list_body["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for required in [
            "get_server_status",
            "get_stream_config",
            "set_stream_config",
            "list_apps",
            "upsert_app",
            "delete_app",
            "list_plugins",
            "create_plugin",
            "configure_plugin",
            "test_app_launch",
            "start_debug_session",
            "inspect_debug_session",
            "send_debug_input",
            "stop_debug_session",
        ] {
            assert!(names.contains(&required), "missing tool `{required}`");
        }

        // resources/read works
        let res_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "resources/read",
            "params": { "uri": "waydeck://apps" }
        });
        let res_resp = state.handle_http_post(res_req.to_string().as_bytes(), resp.session_id.as_deref());
        let res_body: Value = serde_json::from_str(&res_resp.body).unwrap();
        assert!(res_body["result"]["contents"][0]["text"].as_str().unwrap().contains("Demo App"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_stream_config_and_app_crud_roundtrip() {
        let (state, dir) = make_test_state("crud");

        // 1. Update streaming parameters via set_stream_config
        let set_cfg = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "set_stream_config",
                "arguments": {
                    "bitrate_kbps": 45000,
                    "rate_control_strategy": "smooth",
                    "resolution_preset": "1080p",
                    "fec_percentage": 25
                }
            }
        });
        let r = state.handle_http_post(set_cfg.to_string().as_bytes(), None);
        let b: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(b["result"]["isError"], false);
        assert_eq!(b["result"]["structuredContent"]["config"]["bitrate_kbps"], 45000);
        assert_eq!(b["result"]["structuredContent"]["config"]["rate_control_strategy"], "smooth");
        assert_eq!(b["result"]["structuredContent"]["config"]["resolution_preset"], "1080p");
        assert_eq!(b["result"]["structuredContent"]["config"]["fec_percentage"], 25);

        // 2. Reject invalid rate control strategy
        let bad_cfg = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "set_stream_config",
                "arguments": { "rate_control_strategy": "invalid_mode" }
            }
        });
        let r = state.handle_http_post(bad_cfg.to_string().as_bytes(), None);
        let b: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(b["result"]["isError"], true);

        // 3. Upsert new app with env & working_dir
        let upsert = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "upsert_app",
                "arguments": {
                    "id": "vkcube-test",
                    "title": "VKCube Test",
                    "category": "Diagnostic",
                    "command": "vkcube",
                    "args": ["--wsi", "wayland"],
                    "env": { "MESA_VK_WSI_PRESENT_MODE": "mailbox" },
                    "working_dir": "/tmp",
                    "isolated_dbus": false
                }
            }
        });
        let r = state.handle_http_post(upsert.to_string().as_bytes(), None);
        let b: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(b["result"]["isError"], false);
        assert_eq!(b["result"]["structuredContent"]["action"], "created");

        // 4. Partial update preserves previous env & args
        let patch_app = json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "upsert_app",
                "arguments": {
                    "id": "vkcube-test",
                    "description": "Updated desc"
                }
            }
        });
        let r = state.handle_http_post(patch_app.to_string().as_bytes(), None);
        let b: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(b["result"]["isError"], false);
        assert_eq!(b["result"]["structuredContent"]["action"], "updated");
        assert_eq!(b["result"]["structuredContent"]["app"]["description"], "Updated desc");
        assert_eq!(b["result"]["structuredContent"]["app"]["args"], json!(["--wsi", "wayland"]));
        assert_eq!(
            b["result"]["structuredContent"]["app"]["env"]["MESA_VK_WSI_PRESENT_MODE"],
            "mailbox"
        );

        // 5. Delete app
        let del = json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "delete_app",
                "arguments": { "id": "vkcube-test" }
            }
        });
        let r = state.handle_http_post(del.to_string().as_bytes(), None);
        let b: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(b["result"]["isError"], false);
        assert_eq!(b["result"]["structuredContent"]["deleted_id"], "vkcube-test");

        let _ = std::fs::remove_dir_all(dir);
    }
}
