use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::apps::{
    app_log_path, base64_encode, is_executable_available, read_log_tail, validate_app_id, AppEntry,
};
use crate::encode::probe_vulkan_devices;
use crate::plugins::{
    create_user_plugin, fetch_plugin_registry, install_plugin_from_url, uninstall_plugin,
    update_user_plugin, PluginCatalog, PluginKind, PluginManifest, PluginManifestPatch,
};
use crate::session::ResolutionPreset;
use crate::web::{TuningConfigPatch, WebCommand};

use super::debug_session::{DebugInputAction, ResolvedDebugTarget, TestAppLaunchRequest};
use super::McpState;

pub struct ToolOutput {
    pub structured: Value,
    pub text: String,
    pub image_png: Option<Vec<u8>>,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(structured: Value) -> Self {
        let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| "{}".into());
        Self {
            structured,
            text,
            image_png: None,
            is_error: false,
        }
    }

    pub fn ok_with_image(structured: Value, image_png: Option<Vec<u8>>) -> Self {
        let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| "{}".into());
        Self {
            structured,
            text,
            image_png,
            is_error: false,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        let msg = msg.into();
        Self {
            structured: json!({ "ok": false, "error": msg }),
            text: msg,
            image_png: None,
            is_error: true,
        }
    }

    pub fn into_mcp_result(self) -> Value {
        let mut content = vec![json!({
            "type": "text",
            "text": self.text,
        })];
        if let Some(png) = self.image_png {
            content.push(json!({
                "type": "image",
                "data": base64_encode(&png),
                "mimeType": "image/png",
            }));
        }
        json!({
            "content": content,
            "structuredContent": self.structured,
            "isError": self.is_error,
        })
    }
}

pub fn list_tool_definitions() -> Value {
    let tools: Vec<Value> = vec![
        json!({
            "name": "get_server_status",
            "description": "Inspect Waydeck server status, GPU/encoder, Wayland display, ports, active streaming session, active app/plugin, live telemetry, paired clients, current streaming config, and active isolated Wayland debug sessions.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_stream_config",
            "description": "Read the current Waydeck streaming and tuning parameters (bitrate, max bitrate, rate-control strategy, resolution preset, packet pacing, FEC, default resolution/fps, fixed pacing).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "set_stream_config",
            "description": "Update one or more Waydeck streaming parameters live (partial update). Changes apply immediately to active encoders, adaptive rate-control, compositor resolution scaling, and Moonlight packet pacing/FEC.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bitrate_kbps": { "type": "integer", "minimum": 1000, "maximum": 300000, "description": "Target stream bitrate cap in kbps (1000..300000)." },
                    "max_bitrate_kbps": { "type": "integer", "minimum": 5000, "maximum": 300000, "description": "Maximum allowed stream bitrate in kbps (5000..300000)." },
                    "rate_control_strategy": { "type": "string", "enum": ["fixed", "quality", "balanced", "smooth"], "description": "Adaptive bitrate strategy: fixed (no ABR), quality (conservative), balanced (default), smooth (aggressive ABR)." },
                    "resolution_preset": { "type": "string", "enum": ["native", "1080p", "860p", "720p"], "description": "Aspect-ratio-preserving stream resolution scale preset." },
                    "pacing_fraction": { "type": "number", "minimum": 0.0, "maximum": 0.5, "description": "Fraction of frame interval over which multi-packet video frames are paced (0.0..0.5)." },
                    "max_pacing_us": { "type": "integer", "minimum": 0, "maximum": 8000, "description": "Maximum per-frame packet pacing window in microseconds (0..8000)." },
                    "fec_percentage": { "type": "integer", "minimum": 0, "maximum": 50, "description": "Moonlight Reed-Solomon FEC overhead percentage (0..50)." },
                    "min_required_fec_packets": { "type": "integer", "minimum": 0, "maximum": 10, "description": "Minimum FEC parity packets per frame (0..10)." },
                    "default_width": { "type": "integer", "minimum": 640, "maximum": 7680, "description": "Default virtual display width in pixels (640..7680)." },
                    "default_height": { "type": "integer", "minimum": 480, "maximum": 4320, "description": "Default virtual display height in pixels (480..4320)." },
                    "default_fps": { "type": "integer", "minimum": 24, "maximum": 240, "description": "Default virtual display refresh rate / FPS (24..240)." },
                    "force_fixed_pacing": { "type": "boolean", "description": "Bypass Virtual VSync PLL and force fixed-period frame pacing." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "control_stream",
            "description": "Send a live control action to the active Waydeck streaming session: force an immediate IDR keyframe (`force_idr`) or disconnect/stop the active streaming session (`stop_session`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["force_idr", "stop_session"], "description": "Live session control action." }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_apps",
            "description": "List all configured applications in Waydeck's app catalog (`apps.toml`), including command, args, env, working_dir, cover, isolated_dbus, availability, and running state.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_app",
            "description": "Get detailed configuration, executable availability, running status, and log file path for a single app by ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "App ID in apps.toml." }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "upsert_app",
            "description": "Add a new application or update an existing application in Waydeck's `apps.toml` and hot-reload the Moonlight app list. When updating an existing app ID, omitted optional fields preserve their previous values.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Unique app ID (ASCII alphanumeric, `-`, `_`)." },
                    "title": { "type": "string", "description": "Display title shown in Moonlight and WebUI (required when creating a new app)." },
                    "command": { "type": "string", "description": "Executable name in PATH or absolute path (required when creating a new app)." },
                    "category": { "type": "string", "description": "App category label (e.g. Launcher, Game, Desktop, Tool). Defaults to Launcher for new apps." },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "Command-line arguments passed to the executable." },
                    "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Environment variable map set when launching the app." },
                    "working_dir": { "type": ["string", "null"], "description": "Working directory for the process (pass null or empty string to clear)." },
                    "description": { "type": "string", "description": "Short description shown on generated box art and UI." },
                    "cover": { "type": ["string", "null"], "description": "Optional custom PNG/SVG box art path (pass null or empty string to clear)." },
                    "isolated_dbus": { "type": "boolean", "description": "Wrap launch in `dbus-run-session` to isolate single-instance apps from host desktop (default true)." }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "delete_app",
            "description": "Delete an application entry from Waydeck's `apps.toml` by ID and hot-reload the Moonlight app list.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "App ID to delete." }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "launch_app",
            "description": "Launch a configured app, installed plugin, or `test-pattern` inside the live Waydeck streaming server session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app_id": { "type": "string", "description": "App ID, plugin ID, or `test-pattern` to launch in the live session." }
                },
                "required": ["app_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "stop_app",
            "description": "Stop the currently running app or plugin in the live Waydeck streaming server session.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_app_logs",
            "description": "Read the trailing log lines from a live-launched app or plugin's stdout/stderr log file (`~/.local/state/waydeck/logs/app-<id>.log`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app_id": { "type": "string", "description": "App or plugin ID." },
                    "lines": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 120, "description": "Maximum number of trailing log lines to return." }
                },
                "required": ["app_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_plugins",
            "description": "List all installed Waydeck plugins across search paths, including manifest fields (`args`, `env`, `requires`), missing dependencies, availability, and user/system install status.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_plugin_registry",
            "description": "Fetch the remote Waydeck plugin registry JSON and compare available plugins against currently installed plugins.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Optional custom registry JSON URL (defaults to official Waydeck registry)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "install_plugin",
            "description": "Install or update a Waydeck plugin into `~/.local/share/waydeck/plugins/<id>` from a Git repository URL, `.tar.gz`/`.tgz`/`.tar` archive URL, or an official registry plugin ID, then hot-reload Moonlight.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Git repository URL or .tar.gz/.tgz/.tar archive URL (https://, http://, or file://)." },
                    "registry_id": { "type": "string", "description": "Alternative to `url`: plugin ID to look up and install from the plugin registry." },
                    "registry_url": { "type": "string", "description": "Optional registry URL when using `registry_id`." },
                    "expected_id": { "type": "string", "description": "Optional expected plugin ID to verify against the downloaded plugin.toml." },
                    "official": { "type": "boolean", "description": "Mark source metadata as official (auto-set when using `registry_id`)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "create_plugin",
            "description": "Create a new local user Waydeck plugin in `~/.local/share/waydeck/plugins/<id>` with a `plugin.toml` manifest and optional executable entrypoint script, then hot-reload Moonlight.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Unique plugin ID (ASCII alphanumeric, `-`, `_`)." },
                    "name": { "type": "string", "description": "Display name of the plugin." },
                    "version": { "type": "string", "default": "0.1.0", "description": "Plugin version string." },
                    "kind": { "type": "string", "enum": ["desktop", "session", "tool"], "default": "desktop", "description": "Plugin kind." },
                    "category": { "type": "string", "default": "Desktop", "description": "Category label." },
                    "description": { "type": "string", "default": "", "description": "Short plugin description." },
                    "entrypoint": { "type": "string", "default": "start.sh", "description": "Relative path to the entrypoint executable inside the plugin directory." },
                    "entrypoint_script": { "type": "string", "description": "Optional script content to write to `entrypoint` (automatically chmod +x)." },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "Default arguments passed to the entrypoint." },
                    "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Environment variables set for the plugin." },
                    "requires": { "type": "array", "items": { "type": "string" }, "description": "Required host executables checked for readiness." },
                    "isolated_dbus": { "type": "boolean", "default": true, "description": "Run inside `dbus-run-session`." },
                    "cover": { "type": "string", "description": "Optional relative cover image path inside plugin directory." },
                    "author": { "type": "string", "description": "Optional author name." },
                    "homepage": { "type": "string", "description": "Optional homepage URL." },
                    "overwrite": { "type": "boolean", "default": false, "description": "Overwrite existing user plugin directory with the same ID." }
                },
                "required": ["id", "name"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "configure_plugin",
            "description": "Configure an existing user-installed Waydeck plugin by updating fields in its `plugin.toml` and/or replacing its entrypoint script, then hot-reloading Moonlight. System-installed plugins are read-only.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "User-installed plugin ID to configure." },
                    "name": { "type": "string" },
                    "version": { "type": "string" },
                    "kind": { "type": "string", "enum": ["desktop", "session", "tool"] },
                    "category": { "type": "string" },
                    "description": { "type": "string" },
                    "entrypoint": { "type": "string" },
                    "entrypoint_script": { "type": "string", "description": "Optional replacement script content written to `entrypoint` with chmod +x." },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "requires": { "type": "array", "items": { "type": "string" } },
                    "isolated_dbus": { "type": "boolean" },
                    "cover": { "type": ["string", "null"] },
                    "author": { "type": ["string", "null"] },
                    "homepage": { "type": ["string", "null"] }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "uninstall_plugin",
            "description": "Uninstall a user-installed Waydeck plugin by ID and hot-reload Moonlight. Refuses to uninstall currently running or system-level plugins.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "User-installed plugin ID to remove." }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "reload_plugins",
            "description": "Rescan all Waydeck plugin search paths from disk and hot-reload the Moonlight app list.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "test_app_launch",
            "description": "Debug & verify whether an app, plugin, or ad-hoc command launches smoothly in a completely isolated ephemeral Wayland (+ optional XWayland) session without touching the host desktop or live streaming session. Captures mapped Wayland/X11 windows, frame commits (DMA-BUF/SHM), startup timings, stdout/stderr logs, optional PNG screenshot, verdict, and diagnostic hints, then tears everything down cleanly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app_id": { "type": "string", "description": "Configured app ID (from apps.toml) or installed plugin ID to test." },
                    "command": { "type": "string", "description": "Ad-hoc executable command to test (optional if `app_id` is provided; overrides app command if both provided)." },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments override (or ad-hoc args)." },
                    "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Additional environment variables merged on top of the app's configured env." },
                    "working_dir": { "type": "string", "description": "Optional working directory override." },
                    "isolated_dbus": { "type": "boolean", "description": "Override `isolated_dbus` setting (default: app's setting, or true for ad-hoc commands)." },
                    "width": { "type": "integer", "minimum": 320, "maximum": 3840, "default": 1280, "description": "Isolated virtual Wayland output width." },
                    "height": { "type": "integer", "minimum": 240, "maximum": 2160, "default": 720, "description": "Isolated virtual Wayland output height." },
                    "fps": { "type": "integer", "minimum": 15, "maximum": 120, "default": 60, "description": "Isolated virtual Wayland output refresh rate." },
                    "enable_xwayland": { "type": "boolean", "default": true, "description": "Start a dedicated isolated XWayland instance for X11/Wine/Proton/Steam apps." },
                    "isolate_host_gamepads": { "type": "boolean", "default": true, "description": "Apply Waydeck's bwrap physical gamepad isolation during the test." },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 60, "default": 10, "description": "Maximum seconds to wait for window mapping and frame rendering." },
                    "settle_ms": { "type": "integer", "minimum": 0, "maximum": 10000, "default": 800, "description": "Milliseconds to keep running after first window+frame to catch immediate post-init crashes." },
                    "capture_screenshot": { "type": "boolean", "default": true, "description": "Capture a PNG screenshot of the rendered frame (SHM or DMA-BUF) if available." },
                    "include_screenshot_image": { "type": "boolean", "default": true, "description": "Include the captured PNG inline as an MCP image content block." },
                    "max_log_lines": { "type": "integer", "minimum": 10, "maximum": 1000, "default": 120, "description": "Maximum trailing lines of stdout/stderr log to return." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "start_debug_session",
            "description": "Start a persistent interactive isolated Wayland (+ optional XWayland) debug session for an app, plugin, or ad-hoc command. Use `inspect_debug_session`, `send_debug_input`, and `stop_debug_session` to interactively debug dialogs, menus, or multi-stage launches. Auto-expires after `ttl_secs`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app_id": { "type": "string", "description": "Configured app ID or installed plugin ID." },
                    "command": { "type": "string", "description": "Ad-hoc command (or override)." },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "working_dir": { "type": "string" },
                    "isolated_dbus": { "type": "boolean" },
                    "width": { "type": "integer", "minimum": 320, "maximum": 3840, "default": 1280 },
                    "height": { "type": "integer", "minimum": 240, "maximum": 2160, "default": 720 },
                    "fps": { "type": "integer", "minimum": 15, "maximum": 120, "default": 60 },
                    "enable_xwayland": { "type": "boolean", "default": true },
                    "isolate_host_gamepads": { "type": "boolean", "default": true },
                    "ttl_secs": { "type": "integer", "minimum": 15, "maximum": 600, "default": 120, "description": "Idle safety timeout before automatic teardown." },
                    "initial_wait_ms": { "type": "integer", "minimum": 100, "maximum": 15000, "default": 2000, "description": "Initial startup wait before returning the first inspection snapshot." },
                    "capture_screenshot": { "type": "boolean", "default": true },
                    "include_screenshot_image": { "type": "boolean", "default": true }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "inspect_debug_session",
            "description": "Inspect an active interactive isolated Wayland debug session: process status, mapped Wayland/X11 windows, frame commits, recent logs, and optional live PNG screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Debug session ID returned by `start_debug_session`." },
                    "capture_screenshot": { "type": "boolean", "default": true },
                    "include_screenshot_image": { "type": "boolean", "default": true },
                    "max_log_lines": { "type": "integer", "minimum": 10, "maximum": 1000, "default": 120 }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "send_debug_input",
            "description": "Inject keyboard or mouse input actions into an active interactive isolated Wayland debug session's virtual seat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Debug session ID." },
                    "actions": {
                        "type": "array",
                        "minItems": 1,
                        "description": "Ordered list of input actions to inject.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "type": { "type": "string", "enum": ["key_press", "key_down", "key_up", "type_text", "mouse_move", "mouse_click", "mouse_wheel"] },
                                "key": { "type": "string", "description": "Key name (enter, escape, tab, space, up, down, left, right, f1..f12, a..z, 0..9, ctrl, alt, shift, super) or numeric evdev keycode." },
                                "hold_ms": { "type": "integer", "minimum": 10, "maximum": 2000 },
                                "text": { "type": "string", "description": "ASCII text to type for `type_text`." },
                                "delay_ms": { "type": "integer", "minimum": 5, "maximum": 250 },
                                "x": { "type": "integer", "description": "Pixel X coordinate in output space." },
                                "y": { "type": "integer", "description": "Pixel Y coordinate in output space." },
                                "button": { "type": "string", "enum": ["left", "right", "middle"] },
                                "delta_x": { "type": "integer" },
                                "delta_y": { "type": "integer" }
                            },
                            "required": ["type"]
                        }
                    }
                },
                "required": ["session_id", "actions"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "stop_debug_session",
            "description": "Cleanly stop an active isolated Wayland debug session (killing its process group and shutting down its Wayland compositor), or stop all active debug sessions with `all: true`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Debug session ID to stop." },
                    "all": { "type": "boolean", "default": false, "description": "Stop all active debug sessions." }
                },
                "additionalProperties": false
            }
        }),
    ];
    Value::Array(tools)
}

pub fn dispatch_tool(state: &McpState, name: &str, args: Value) -> Result<ToolOutput, ToolDispatchError> {
    let res = match name {
        "get_server_status" => tool_get_server_status(state),
        "get_stream_config" => tool_get_stream_config(state),
        "set_stream_config" => tool_set_stream_config(state, args),
        "control_stream" => tool_control_stream(state, args),
        "list_apps" => tool_list_apps(state),
        "get_app" => tool_get_app(state, args),
        "upsert_app" => tool_upsert_app(state, args),
        "delete_app" => tool_delete_app(state, args),
        "launch_app" => tool_launch_app(state, args),
        "stop_app" => tool_stop_app(state),
        "get_app_logs" => tool_get_app_logs(state, args),
        "list_plugins" => tool_list_plugins(state),
        "list_plugin_registry" => tool_list_plugin_registry(state, args),
        "install_plugin" => tool_install_plugin(state, args),
        "create_plugin" => tool_create_plugin(state, args),
        "configure_plugin" => tool_configure_plugin(state, args),
        "uninstall_plugin" => tool_uninstall_plugin(state, args),
        "reload_plugins" => tool_reload_plugins(state),
        "test_app_launch" => tool_test_app_launch(state, args),
        "start_debug_session" => tool_start_debug_session(state, args),
        "inspect_debug_session" => tool_inspect_debug_session(state, args),
        "send_debug_input" => tool_send_debug_input(state, args),
        "stop_debug_session" => tool_stop_debug_session(state, args),
        _ => return Err(ToolDispatchError::UnknownTool(name.to_owned())),
    };

    Ok(match res {
        Ok(out) => out,
        Err(e) => ToolOutput::err(e.to_string()),
    })
}

pub enum ToolDispatchError {
    UnknownTool(String),
}

pub fn build_server_status_json(state: &McpState) -> Value {
    let snap = state.snapshot.lock().unwrap();
    let (unique_id, ports, pending_pin, paired_count) = if let Some(ref ml) = state.moonlight {
        let p = ml.ports();
        let pend = ml.pairing().pending_request().map(|r| {
            json!({
                "unique_id": r.unique_id,
                "client_name": r.client_name,
                "age_secs": r.created_at.elapsed().as_secs(),
            })
        });
        (
            Some(ml.identity().unique_id.clone()),
            Some(json!({
                "http": p.http,
                "https": p.https,
                "rtsp": p.rtsp,
                "video": p.video,
                "control": p.control,
                "audio": p.audio,
                "web": snap.web_port,
            })),
            pend,
            ml.identity().paired_count(),
        )
    } else {
        (None, None, None, 0)
    };

    let apps_count = state.catalog.lock().unwrap().entries().len();
    let plugins_count = state.plugins.lock().unwrap().plugins().len();
    let debug_sessions = state.debug_manager.list_sessions();

    let mut out = json!({
        "live_daemon": state.is_live_daemon(),
        "hostname": snap.hostname,
        "mode": snap.mode,
        "transport": snap.transport,
        "gpu_name": snap.gpu_name,
        "encoder_name": snap.encoder_name,
        "wayland_display": snap.wayland_display,
        "unique_id": unique_id,
        "ports": ports,
        "active_session": snap.active_session,
        "active_app_id": snap.active_app_id,
        "pending_pin": pending_pin,
        "paired_count": paired_count,
        "frames_sent": snap.frames_sent,
        "idr_count": snap.idr_count,
        "fps": snap.fps,
        "compute_us": snap.compute_us,
        "encode_us": snap.encode_us,
        "bitrate_kbps": snap.bitrate_kbps,
        "fec_m": snap.fec_m,
        "active_fec_pct": snap.active_fec_pct,
        "config": snap.config,
        "apps_count": apps_count,
        "plugins_count": plugins_count,
        "active_debug_sessions": debug_sessions,
    });

    if !state.is_live_daemon()
        && let Ok(devs) = probe_vulkan_devices()
    {
        out["vulkan_devices"] = json!(devs
            .into_iter()
            .map(|d| json!({
                "index": d.index,
                "name": d.name,
                "driver": d.driver_name,
                "hevc_encode": d.has_video_encode_h265,
                "av1_encode": d.has_video_encode_av1,
                "dmabuf_import": d.has_dmabuf_import,
            }))
            .collect::<Vec<_>>());
    }
    out
}

pub fn build_apps_json(state: &McpState) -> Value {
    let active = state.snapshot.lock().unwrap().active_app_id.clone();
    let catalog = state.catalog.lock().unwrap();
    let apps: Vec<Value> = catalog
        .entries()
        .iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "title": entry.title,
                "category": entry.category,
                "command": entry.command,
                "args": entry.args,
                "env": entry.env,
                "working_dir": entry.working_dir,
                "description": entry.description,
                "cover": entry.cover,
                "isolated_dbus": entry.isolated_dbus,
                "available": is_executable_available(&entry.command),
                "running": active.as_deref() == Some(entry.id.as_str()),
                "log_path": app_log_path(&entry.id).display().to_string(),
            })
        })
        .collect();
    let active_app_id = active
        .as_deref()
        .filter(|id| catalog.find(id).is_some())
        .map(str::to_owned);
    json!({
        "active_app_id": active_app_id,
        "config_path": catalog.config_path().display().to_string(),
        "apps": apps,
    })
}

pub fn build_plugins_json(state: &McpState) -> Value {
    let active = state.snapshot.lock().unwrap().active_app_id.clone();
    let plugins_cat = state.plugins.lock().unwrap();
    let plugins: Vec<Value> = plugins_cat
        .plugins()
        .iter()
        .map(|p| {
            json!({
                "id": p.manifest.id,
                "name": p.manifest.name,
                "version": p.manifest.version,
                "kind": p.manifest.kind.as_str(),
                "category": p.manifest.category,
                "description": p.manifest.description,
                "cover": p.manifest.cover,
                "entrypoint": p.manifest.entrypoint,
                "entrypoint_path": p.entrypoint_path.display().to_string(),
                "args": p.manifest.args,
                "env": p.manifest.env,
                "dir": p.dir.display().to_string(),
                "requires": p.manifest.requires,
                "missing_requires": p.missing_requires,
                "isolated_dbus": p.manifest.isolated_dbus,
                "entrypoint_executable": p.entrypoint_executable,
                "available": p.available,
                "running": active.as_deref() == Some(p.manifest.id.as_str()),
                "user_installed": p.user_installed,
                "source_url": p.source.as_ref().map(|s| s.url.clone()),
                "is_official": p.source.as_ref().is_some_and(|s| s.official),
                "author": p.manifest.author,
                "homepage": p.manifest.homepage,
            })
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
    json!({
        "active_plugin_id": active_plugin_id,
        "search_paths": search_paths,
        "plugins": plugins,
    })
}

fn tool_get_server_status(state: &McpState) -> Result<ToolOutput> {
    Ok(ToolOutput::ok(build_server_status_json(state)))
}

fn tool_get_stream_config(state: &McpState) -> Result<ToolOutput> {
    let cfg = state.snapshot.lock().unwrap().config.clone();
    Ok(ToolOutput::ok(json!({
        "live_daemon": state.is_live_daemon(),
        "config": cfg,
    })))
}

fn tool_set_stream_config(state: &McpState, args: Value) -> Result<ToolOutput> {
    let patch: TuningConfigPatch =
        serde_json::from_value(args).map_err(|e| anyhow!("invalid stream config patch: {e}"))?;
    let updated = state.apply_tuning_patch(patch)?;
    Ok(ToolOutput::ok(json!({
        "ok": true,
        "live_daemon": state.is_live_daemon(),
        "config": updated,
        "message": if state.is_live_daemon() {
            "Streaming parameters updated and applied live."
        } else {
            "Streaming parameters validated and updated in standalone MCP state (start `waydeck-server run` for live streaming)."
        }
    })))
}

fn tool_control_stream(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct ControlReq {
        action: String,
    }
    let req: ControlReq = serde_json::from_value(args)?;
    let cmd_tx = state.cmd_tx.as_ref().ok_or_else(|| {
        anyhow!("`control_stream` requires a live running `waydeck-server run` daemon")
    })?;
    match req.action.as_str() {
        "force_idr" => {
            let _ = cmd_tx.send(WebCommand::ForceIdr);
            Ok(ToolOutput::ok(json!({
                "ok": true,
                "action": "force_idr",
                "message": "Forced immediate IDR keyframe."
            })))
        }
        "stop_session" => {
            if let Some(ref ml) = state.moonlight {
                ml.disconnect_active_session();
            }
            let _ = cmd_tx.send(WebCommand::StopSession);
            Ok(ToolOutput::ok(json!({
                "ok": true,
                "action": "stop_session",
                "message": "Requested termination of active streaming session."
            })))
        }
        other => bail!("unsupported action `{other}` (use `force_idr` or `stop_session`)"),
    }
}

fn tool_list_apps(state: &McpState) -> Result<ToolOutput> {
    Ok(ToolOutput::ok(build_apps_json(state)))
}

fn tool_get_app(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct GetAppReq {
        id: String,
    }
    let req: GetAppReq = serde_json::from_value(args)?;
    let active = state.snapshot.lock().unwrap().active_app_id.clone();
    let catalog = state.catalog.lock().unwrap();
    let entry = catalog
        .find(req.id.trim())
        .ok_or_else(|| anyhow!("app `{}` not found in apps catalog", req.id.trim()))?;
    let log_path = app_log_path(&entry.id);
    Ok(ToolOutput::ok(json!({
        "id": entry.id,
        "title": entry.title,
        "category": entry.category,
        "command": entry.command,
        "args": entry.args,
        "env": entry.env,
        "working_dir": entry.working_dir,
        "description": entry.description,
        "cover": entry.cover,
        "isolated_dbus": entry.isolated_dbus,
        "available": is_executable_available(&entry.command),
        "running": active.as_deref() == Some(entry.id.as_str()),
        "log_path": log_path.display().to_string(),
        "log_exists": log_path.is_file(),
        "config_path": catalog.config_path().display().to_string(),
    })))
}

fn tool_upsert_app(state: &McpState, args: Value) -> Result<ToolOutput> {
    let obj = args
        .as_object()
        .ok_or_else(|| anyhow!("arguments must be a JSON object"))?;
    let id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("`id` is required"))?
        .trim()
        .to_owned();
    validate_app_id(&id)?;

    let mut catalog = state.catalog.lock().unwrap();
    let existing = catalog.find(&id).cloned();

    let title = match obj.get("title").and_then(|v| v.as_str()) {
        Some(t) => {
            let trimmed = t.trim().to_owned();
            if trimmed.is_empty() {
                bail!("`title` cannot be empty");
            }
            trimmed
        }
        None => existing
            .as_ref()
            .map(|e| e.title.clone())
            .ok_or_else(|| anyhow!("`title` is required when creating new app `{id}`"))?,
    };

    let command = match obj.get("command").and_then(|v| v.as_str()) {
        Some(c) => {
            let trimmed = c.trim().to_owned();
            if trimmed.is_empty() {
                bail!("`command` cannot be empty");
            }
            trimmed
        }
        None => existing
            .as_ref()
            .map(|e| e.command.clone())
            .ok_or_else(|| anyhow!("`command` is required when creating new app `{id}`"))?,
    };

    let category = match obj.get("category").and_then(|v| v.as_str()) {
        Some(c) if !c.trim().is_empty() => c.trim().to_owned(),
        _ => existing
            .as_ref()
            .map(|e| e.category.clone())
            .unwrap_or_else(|| "Launcher".into()),
    };

    let parsed_args = match obj.get("args") {
        Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
            .map_err(|e| anyhow!("invalid `args`: {e}"))?,
        None => existing
            .as_ref()
            .map(|e| e.args.clone())
            .unwrap_or_default(),
    };

    let env = match obj.get("env") {
        Some(v) => serde_json::from_value::<BTreeMap<String, String>>(v.clone())
            .map_err(|e| anyhow!("invalid `env`: {e}"))?,
        None => existing
            .as_ref()
            .map(|e| e.env.clone())
            .unwrap_or_default(),
    };

    let working_dir = match obj.get("working_dir") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => bail!("`working_dir` must be a string or null"),
        None => existing.as_ref().and_then(|e| e.working_dir.clone()),
    };

    let description = match obj.get("description").and_then(|v| v.as_str()) {
        Some(d) => d.trim().to_owned(),
        None => existing
            .as_ref()
            .map(|e| e.description.clone())
            .unwrap_or_default(),
    };

    let cover = match obj.get("cover") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => bail!("`cover` must be a string or null"),
        None => existing.as_ref().and_then(|e| e.cover.clone()),
    };

    let isolated_dbus = match obj.get("isolated_dbus") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| anyhow!("`isolated_dbus` must be a boolean"))?,
        None => existing.as_ref().map(|e| e.isolated_dbus).unwrap_or(true),
    };

    let created = existing.is_none();
    let entry = AppEntry {
        id: id.clone(),
        title,
        category,
        command,
        args: parsed_args,
        env,
        working_dir,
        description,
        cover,
        isolated_dbus,
    };
    let available = is_executable_available(&entry.command);
    catalog.upsert(entry.clone());
    catalog.save()?;
    let config_path = catalog.config_path().display().to_string();
    let updated = catalog.clone();
    drop(catalog);

    if let Some(ref tx) = state.cmd_tx {
        let _ = tx.send(WebCommand::SyncApps(updated));
    }

    Ok(ToolOutput::ok(json!({
        "ok": true,
        "action": if created { "created" } else { "updated" },
        "hot_reloaded": state.is_live_daemon(),
        "config_path": config_path,
        "available": available,
        "app": entry,
    })))
}

fn tool_delete_app(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct DeleteAppReq {
        id: String,
    }
    let req: DeleteAppReq = serde_json::from_value(args)?;
    let id = req.id.trim().to_owned();
    let mut catalog = state.catalog.lock().unwrap();
    if !catalog.remove(&id) {
        bail!("app `{id}` not found");
    }
    catalog.save()?;
    let updated = catalog.clone();
    drop(catalog);

    if let Some(ref tx) = state.cmd_tx {
        let _ = tx.send(WebCommand::SyncApps(updated));
    }
    Ok(ToolOutput::ok(json!({
        "ok": true,
        "deleted_id": id,
        "hot_reloaded": state.is_live_daemon(),
    })))
}

fn tool_launch_app(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct LaunchReq {
        app_id: String,
    }
    let req: LaunchReq = serde_json::from_value(args)?;
    let app_id = req.app_id.trim().to_owned();
    let cmd_tx = state.cmd_tx.as_ref().ok_or_else(|| {
        anyhow!("`launch_app` requires a live running `waydeck-server run` daemon (use `test_app_launch` or `start_debug_session` to test in an isolated Wayland session)")
    })?;

    if app_id != "test-pattern" {
        let in_apps = state.catalog.lock().unwrap().find(&app_id).is_some();
        if !in_apps {
            let plugins = state.plugins.lock().unwrap();
            let plugin = plugins
                .find(&app_id)
                .ok_or_else(|| anyhow!("unknown app or plugin id `{app_id}`"))?;
            if !plugin.available {
                if !plugin.entrypoint_executable {
                    bail!(
                        "plugin `{app_id}` entrypoint `{}` is not executable",
                        plugin.entrypoint_path.display()
                    );
                }
                bail!(
                    "plugin `{app_id}` is missing required executables: {}",
                    plugin.missing_requires.join(", ")
                );
            }
        }
    }

    let _ = cmd_tx.send(WebCommand::LaunchApp {
        app_id: app_id.clone(),
    });
    Ok(ToolOutput::ok(json!({
        "ok": true,
        "app_id": app_id,
        "message": format!("Requested live launch of `{app_id}`."),
    })))
}

fn tool_stop_app(state: &McpState) -> Result<ToolOutput> {
    let cmd_tx = state.cmd_tx.as_ref().ok_or_else(|| {
        anyhow!("`stop_app` requires a live running `waydeck-server run` daemon")
    })?;
    let _ = cmd_tx.send(WebCommand::StopApp);
    Ok(ToolOutput::ok(json!({
        "ok": true,
        "message": "Requested stopping the active live app/plugin."
    })))
}

fn tool_get_app_logs(state: &McpState, args: Value) -> Result<ToolOutput> {
    let _ = state;
    #[derive(Deserialize)]
    struct LogsReq {
        app_id: String,
        #[serde(default = "default_log_lines")]
        lines: usize,
    }
    let req: LogsReq = serde_json::from_value(args)?;
    let app_id = req.app_id.trim();
    validate_app_id(app_id)?;
    let path = app_log_path(app_id);
    if !path.is_file() {
        return Ok(ToolOutput::ok(json!({
            "app_id": app_id,
            "log_path": path.display().to_string(),
            "exists": false,
            "lines": "",
        })));
    }
    let tail = read_log_tail(&path, req.lines.clamp(1, 1000), 128 * 1024)?;
    Ok(ToolOutput::ok(json!({
        "app_id": app_id,
        "log_path": path.display().to_string(),
        "exists": true,
        "lines": tail,
    })))
}

fn default_log_lines() -> usize {
    120
}

fn tool_list_plugins(state: &McpState) -> Result<ToolOutput> {
    Ok(ToolOutput::ok(build_plugins_json(state)))
}

fn tool_list_plugin_registry(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize, Default)]
    struct RegReq {
        url: Option<String>,
    }
    let req: RegReq = serde_json::from_value(args).unwrap_or_default();
    let (registry_url, reg) = fetch_plugin_registry(req.url.as_deref())?;
    let installed_cat = state.plugins.lock().unwrap();
    let entries: Vec<Value> = reg
        .plugins
        .into_iter()
        .map(|p| {
            let existing = installed_cat.find(&p.id);
            let installed_version = existing.map(|e| e.manifest.version.clone());
            let update_available = installed_version
                .as_deref()
                .is_some_and(|v| v != p.version);
            json!({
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
    Ok(ToolOutput::ok(json!({
        "ok": true,
        "registry_url": registry_url,
        "updated_at": reg.updated_at,
        "plugins": entries,
    })))
}

fn tool_install_plugin(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct InstallReq {
        url: Option<String>,
        registry_id: Option<String>,
        registry_url: Option<String>,
        expected_id: Option<String>,
        #[serde(default)]
        official: bool,
    }
    let req: InstallReq = serde_json::from_value(args)?;
    let (install_url, expected_id, official) = if let Some(url) = req.url.filter(|s| !s.trim().is_empty()) {
        (url, req.expected_id, req.official)
    } else if let Some(reg_id) = req.registry_id.filter(|s| !s.trim().is_empty()) {
        let (_, reg) = fetch_plugin_registry(req.registry_url.as_deref())?;
        let found = reg
            .plugins
            .into_iter()
            .find(|p| p.id == reg_id.trim())
            .ok_or_else(|| anyhow!("plugin `{}` not found in plugin registry", reg_id.trim()))?;
        (found.install_url, Some(found.id), true)
    } else {
        bail!("provide either `url` or `registry_id`");
    };

    let installed = install_plugin_from_url(&install_url, expected_id.as_deref(), official)?;
    let refreshed = PluginCatalog::load();
    *state.plugins.lock().unwrap() = refreshed.clone();
    if let Some(ref tx) = state.cmd_tx {
        let _ = tx.send(WebCommand::SyncPlugins(refreshed));
    }

    Ok(ToolOutput::ok(json!({
        "ok": true,
        "id": installed.manifest.id,
        "name": installed.manifest.name,
        "version": installed.manifest.version,
        "dir": installed.dir.display().to_string(),
        "available": installed.available,
        "missing_requires": installed.missing_requires,
        "hot_reloaded": state.is_live_daemon(),
    })))
}

fn parse_plugin_kind(raw: &str) -> Result<PluginKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "desktop" => Ok(PluginKind::Desktop),
        "session" => Ok(PluginKind::Session),
        "tool" => Ok(PluginKind::Tool),
        other => bail!("invalid plugin kind `{other}` (allowed: desktop, session, tool)"),
    }
}

fn tool_create_plugin(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct CreatePluginReq {
        id: String,
        name: String,
        #[serde(default = "default_plugin_ver")]
        version: String,
        #[serde(default = "default_plugin_kind_str")]
        kind: String,
        #[serde(default = "default_plugin_cat")]
        category: String,
        #[serde(default)]
        description: String,
        #[serde(default = "default_plugin_entry")]
        entrypoint: String,
        entrypoint_script: Option<String>,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        requires: Vec<String>,
        #[serde(default = "default_true")]
        isolated_dbus: bool,
        cover: Option<String>,
        author: Option<String>,
        homepage: Option<String>,
        #[serde(default)]
        overwrite: bool,
    }
    fn default_plugin_ver() -> String {
        "0.1.0".into()
    }
    fn default_plugin_kind_str() -> String {
        "desktop".into()
    }
    fn default_plugin_cat() -> String {
        "Desktop".into()
    }
    fn default_plugin_entry() -> String {
        "start.sh".into()
    }
    fn default_true() -> bool {
        true
    }

    let req: CreatePluginReq = serde_json::from_value(args)?;
    let manifest = PluginManifest {
        id: req.id,
        name: req.name,
        version: req.version,
        kind: parse_plugin_kind(&req.kind)?,
        category: req.category,
        description: req.description,
        cover: req.cover.filter(|s| !s.trim().is_empty()),
        entrypoint: req.entrypoint,
        args: req.args,
        env: req.env,
        requires: req.requires,
        isolated_dbus: req.isolated_dbus,
        author: req.author.filter(|s| !s.trim().is_empty()),
        homepage: req.homepage.filter(|s| !s.trim().is_empty()),
    };

    let created = create_user_plugin(manifest, req.entrypoint_script.as_deref(), req.overwrite)?;
    let refreshed = PluginCatalog::load();
    *state.plugins.lock().unwrap() = refreshed.clone();
    if let Some(ref tx) = state.cmd_tx {
        let _ = tx.send(WebCommand::SyncPlugins(refreshed));
    }

    Ok(ToolOutput::ok(json!({
        "ok": true,
        "id": created.manifest.id,
        "name": created.manifest.name,
        "version": created.manifest.version,
        "dir": created.dir.display().to_string(),
        "entrypoint_path": created.entrypoint_path.display().to_string(),
        "entrypoint_executable": created.entrypoint_executable,
        "missing_requires": created.missing_requires,
        "available": created.available,
        "hot_reloaded": state.is_live_daemon(),
    })))
}

fn tool_configure_plugin(state: &McpState, args: Value) -> Result<ToolOutput> {
    let obj = args
        .as_object()
        .ok_or_else(|| anyhow!("arguments must be a JSON object"))?;
    let id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("`id` is required"))?
        .trim()
        .to_owned();

    let mut patch = PluginManifestPatch::default();
    if let Some(v) = obj.get("name").and_then(|v| v.as_str()) {
        patch.name = Some(v.to_owned());
    }
    if let Some(v) = obj.get("version").and_then(|v| v.as_str()) {
        patch.version = Some(v.to_owned());
    }
    if let Some(v) = obj.get("kind").and_then(|v| v.as_str()) {
        patch.kind = Some(parse_plugin_kind(v)?);
    }
    if let Some(v) = obj.get("category").and_then(|v| v.as_str()) {
        patch.category = Some(v.to_owned());
    }
    if let Some(v) = obj.get("description").and_then(|v| v.as_str()) {
        patch.description = Some(v.to_owned());
    }
    if let Some(v) = obj.get("entrypoint").and_then(|v| v.as_str()) {
        patch.entrypoint = Some(v.to_owned());
    }
    if let Some(v) = obj.get("args") {
        patch.args = Some(serde_json::from_value(v.clone())?);
    }
    if let Some(v) = obj.get("env") {
        patch.env = Some(serde_json::from_value(v.clone())?);
    }
    if let Some(v) = obj.get("requires") {
        patch.requires = Some(serde_json::from_value(v.clone())?);
    }
    if let Some(v) = obj.get("isolated_dbus") {
        patch.isolated_dbus = Some(
            v.as_bool()
                .ok_or_else(|| anyhow!("`isolated_dbus` must be a boolean"))?,
        );
    }
    if let Some(v) = obj.get("cover") {
        patch.cover = Some(v.as_str().map(str::to_owned));
    }
    if let Some(v) = obj.get("author") {
        patch.author = Some(v.as_str().map(str::to_owned));
    }
    if let Some(v) = obj.get("homepage") {
        patch.homepage = Some(v.as_str().map(str::to_owned));
    }
    let entrypoint_script = obj
        .get("entrypoint_script")
        .and_then(|v| v.as_str());

    let updated = update_user_plugin(&id, patch, entrypoint_script)?;
    let refreshed = PluginCatalog::load();
    *state.plugins.lock().unwrap() = refreshed.clone();
    if let Some(ref tx) = state.cmd_tx {
        let _ = tx.send(WebCommand::SyncPlugins(refreshed));
    }

    Ok(ToolOutput::ok(json!({
        "ok": true,
        "id": updated.manifest.id,
        "name": updated.manifest.name,
        "version": updated.manifest.version,
        "dir": updated.dir.display().to_string(),
        "entrypoint_path": updated.entrypoint_path.display().to_string(),
        "entrypoint_executable": updated.entrypoint_executable,
        "missing_requires": updated.missing_requires,
        "available": updated.available,
        "hot_reloaded": state.is_live_daemon(),
    })))
}

fn tool_uninstall_plugin(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct UninstallReq {
        id: String,
    }
    let req: UninstallReq = serde_json::from_value(args)?;
    let id = req.id.trim().to_owned();

    let active = state.snapshot.lock().unwrap().active_app_id.clone();
    if active.as_deref() == Some(id.as_str()) {
        bail!("plugin `{id}` is currently running; stop it first via `stop_app`");
    }
    {
        let plugins_cat = state.plugins.lock().unwrap();
        if let Some(existing) = plugins_cat.find(&id)
            && !existing.user_installed
        {
            bail!("plugin `{id}` is system-installed and must be removed via the system package manager");
        }
    }

    uninstall_plugin(&id)?;
    let refreshed = PluginCatalog::load();
    *state.plugins.lock().unwrap() = refreshed.clone();
    if let Some(ref tx) = state.cmd_tx {
        let _ = tx.send(WebCommand::SyncPlugins(refreshed));
    }
    Ok(ToolOutput::ok(json!({
        "ok": true,
        "uninstalled_id": id,
        "hot_reloaded": state.is_live_daemon(),
    })))
}

fn tool_reload_plugins(state: &McpState) -> Result<ToolOutput> {
    let refreshed = PluginCatalog::load();
    let count = refreshed.plugins().len();
    *state.plugins.lock().unwrap() = refreshed.clone();
    if let Some(ref tx) = state.cmd_tx {
        let _ = tx.send(WebCommand::SyncPlugins(refreshed));
    }
    Ok(ToolOutput::ok(json!({
        "ok": true,
        "count": count,
        "hot_reloaded": state.is_live_daemon(),
    })))
}

/* ---- Isolated Wayland Debug Tools ---- */

fn resolve_debug_target(
    state: &McpState,
    app_id: Option<&str>,
    command: Option<&str>,
    args_override: Option<Vec<String>>,
    working_dir_override: Option<String>,
    isolated_dbus_override: Option<bool>,
) -> Result<ResolvedDebugTarget> {
    let mut target = if let Some(id) = app_id.map(str::trim).filter(|s| !s.is_empty()) {
        let from_apps = state.catalog.lock().unwrap().find(id).cloned();
        if let Some(entry) = from_apps {
            ResolvedDebugTarget {
                entry,
                source: "app".into(),
            }
        } else {
            let plugins = state.plugins.lock().unwrap();
            let plugin = plugins
                .find(id)
                .ok_or_else(|| anyhow!("unknown app or plugin id `{id}`"))?;
            ResolvedDebugTarget {
                entry: plugin.to_app_entry(),
                source: "plugin".into(),
            }
        }
    } else if let Some(cmd) = command.map(str::trim).filter(|s| !s.is_empty()) {
        ResolvedDebugTarget {
            entry: AppEntry {
                id: "adhoc".into(),
                title: cmd.to_owned(),
                category: "Debug".into(),
                command: cmd.to_owned(),
                args: Vec::new(),
                env: BTreeMap::new(),
                working_dir: None,
                description: String::new(),
                cover: None,
                isolated_dbus: true,
            },
            source: "adhoc".into(),
        }
    } else {
        bail!("provide either `app_id` (configured app or plugin ID) or `command`");
    };

    if let Some(cmd) = command.map(str::trim).filter(|s| !s.is_empty()) {
        target.entry.command = cmd.to_owned();
    }
    if let Some(a) = args_override {
        target.entry.args = a;
    }
    if let Some(wd) = working_dir_override {
        let trimmed = wd.trim();
        target.entry.working_dir = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(iso) = isolated_dbus_override {
        target.entry.isolated_dbus = iso;
    }
    Ok(target)
}

fn tool_test_app_launch(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize, Default)]
    struct TestLaunchArgs {
        app_id: Option<String>,
        command: Option<String>,
        args: Option<Vec<String>>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        working_dir: Option<String>,
        isolated_dbus: Option<bool>,
        #[serde(default = "default_dbg_width")]
        width: u32,
        #[serde(default = "default_dbg_height")]
        height: u32,
        #[serde(default = "default_dbg_fps")]
        fps: u32,
        #[serde(default = "default_true")]
        enable_xwayland: bool,
        #[serde(default = "default_true")]
        isolate_host_gamepads: bool,
        #[serde(default = "default_timeout_secs")]
        timeout_secs: u64,
        #[serde(default = "default_settle_ms")]
        settle_ms: u64,
        #[serde(default = "default_true")]
        capture_screenshot: bool,
        #[serde(default = "default_true")]
        include_screenshot_image: bool,
        #[serde(default = "default_log_lines")]
        max_log_lines: usize,
    }
    let req: TestLaunchArgs = serde_json::from_value(args)?;
    let target = resolve_debug_target(
        state,
        req.app_id.as_deref(),
        req.command.as_deref(),
        req.args,
        req.working_dir,
        req.isolated_dbus,
    )?;

    let report = state.debug_manager.run_one_shot(TestAppLaunchRequest {
        target,
        extra_env: req.env,
        width: req.width,
        height: req.height,
        fps: req.fps,
        enable_xwayland: req.enable_xwayland,
        isolate_host_gamepads: req.isolate_host_gamepads,
        timeout_secs: req.timeout_secs,
        settle_ms: req.settle_ms,
        capture_screenshot: req.capture_screenshot,
        max_log_lines: req.max_log_lines,
    })?;

    let image = if req.include_screenshot_image {
        report.screenshot_png.clone()
    } else {
        None
    };
    let structured = serde_json::to_value(&report)?;
    Ok(ToolOutput::ok_with_image(structured, image))
}

fn tool_start_debug_session(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize, Default)]
    struct StartDbgArgs {
        app_id: Option<String>,
        command: Option<String>,
        args: Option<Vec<String>>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        working_dir: Option<String>,
        isolated_dbus: Option<bool>,
        #[serde(default = "default_dbg_width")]
        width: u32,
        #[serde(default = "default_dbg_height")]
        height: u32,
        #[serde(default = "default_dbg_fps")]
        fps: u32,
        #[serde(default = "default_true")]
        enable_xwayland: bool,
        #[serde(default = "default_true")]
        isolate_host_gamepads: bool,
        #[serde(default = "default_ttl_secs")]
        ttl_secs: u64,
        #[serde(default = "default_initial_wait_ms")]
        initial_wait_ms: u64,
        #[serde(default = "default_true")]
        capture_screenshot: bool,
        #[serde(default = "default_true")]
        include_screenshot_image: bool,
    }
    let req: StartDbgArgs = serde_json::from_value(args)?;
    let target = resolve_debug_target(
        state,
        req.app_id.as_deref(),
        req.command.as_deref(),
        req.args,
        req.working_dir,
        req.isolated_dbus,
    )?;

    let snap = state.debug_manager.start_session(
        target,
        req.env,
        req.width,
        req.height,
        req.fps,
        req.enable_xwayland,
        req.isolate_host_gamepads,
        req.ttl_secs,
        req.initial_wait_ms,
        req.capture_screenshot,
    )?;
    let image = if req.include_screenshot_image {
        snap.screenshot_png.clone()
    } else {
        None
    };
    let structured = serde_json::to_value(&snap)?;
    Ok(ToolOutput::ok_with_image(structured, image))
}

fn tool_inspect_debug_session(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct InspectArgs {
        session_id: String,
        #[serde(default = "default_true")]
        capture_screenshot: bool,
        #[serde(default = "default_true")]
        include_screenshot_image: bool,
        #[serde(default = "default_log_lines")]
        max_log_lines: usize,
    }
    let req: InspectArgs = serde_json::from_value(args)?;
    let snap = state.debug_manager.inspect_session(
        req.session_id.trim(),
        req.capture_screenshot,
        req.max_log_lines,
    )?;
    let image = if req.include_screenshot_image {
        snap.screenshot_png.clone()
    } else {
        None
    };
    let structured = serde_json::to_value(&snap)?;
    Ok(ToolOutput::ok_with_image(structured, image))
}

fn tool_send_debug_input(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct InputArgs {
        session_id: String,
        actions: Vec<DebugInputAction>,
    }
    let req: InputArgs = serde_json::from_value(args)?;
    if req.actions.is_empty() {
        bail!("`actions` must contain at least one input action");
    }
    let events_sent = state
        .debug_manager
        .send_input(req.session_id.trim(), &req.actions)?;
    Ok(ToolOutput::ok(json!({
        "ok": true,
        "session_id": req.session_id.trim(),
        "events_sent": events_sent,
    })))
}

fn tool_stop_debug_session(state: &McpState, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize, Default)]
    struct StopArgs {
        session_id: Option<String>,
        #[serde(default)]
        all: bool,
    }
    let req: StopArgs = serde_json::from_value(args).unwrap_or_default();
    if req.all {
        let stopped = state.debug_manager.stop_all();
        return Ok(ToolOutput::ok(json!({
            "ok": true,
            "stopped_count": stopped,
        })));
    }
    let sid = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("provide `session_id` or set `all: true`"))?;
    let found = state.debug_manager.stop_session(sid)?;
    Ok(ToolOutput::ok(json!({
        "ok": found,
        "session_id": sid,
        "message": if found {
            format!("Stopped debug session `{sid}`.")
        } else {
            format!("Debug session `{sid}` was not active.")
        }
    })))
}

fn default_dbg_width() -> u32 {
    1280
}
fn default_dbg_height() -> u32 {
    720
}
fn default_dbg_fps() -> u32 {
    60
}
fn default_timeout_secs() -> u64 {
    10
}
fn default_settle_ms() -> u64 {
    800
}
fn default_ttl_secs() -> u64 {
    120
}
fn default_initial_wait_ms() -> u64 {
    2000
}
fn default_true() -> bool {
    true
}

pub fn validate_tuning_patch(patch: &TuningConfigPatch) -> Result<()> {
    if let Some(ref s) = patch.rate_control_strategy
        && waydeck_sync::RateControlStrategy::parse_str(s).is_none()
    {
        bail!("unknown rate_control_strategy `{s}` (allowed: fixed, quality, balanced, smooth)");
    }
    if let Some(ref r) = patch.resolution_preset
        && ResolutionPreset::parse_str(r).is_none()
    {
        bail!("unknown resolution_preset `{r}` (allowed: native, 1080p, 860p, 720p)");
    }
    Ok(())
}
