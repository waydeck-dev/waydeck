use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use crossbeam_channel::{Receiver, Sender};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use waydeck_proto::{InputEvent, KeyModifiers, PixelFormat, VideoCodec};
use waydeck_sync::{FramePacer, PacingMode, PllConfig, now_us};

use crate::apps::{
    default_state_dir, is_executable_available, read_log_tail, spawn_isolated_app,
    terminate_process_group, AppEntry, AppSpawnSpec, SessionLaunchContext,
};
use crate::audio::{enforce_isolated_audio_sink, NullAudioSink};
use crate::compositor::{
    CapturedFrame, CompositorConfig, CompositorDiagnostics, HeadlessCompositorHandle,
};
use crate::encode::{EncoderBackend, EncoderConfig, VideoEncoder};
use waydeck_gpu::PipelineGpu;

const MAX_CONCURRENT_DEBUG_SESSIONS: usize = 2;
const DEFAULT_DEBUG_TTL_SECS: u64 = 120;
const MAX_DEBUG_TTL_SECS: u64 = 600;
const SCREENSHOT_MAX_WIDTH: u32 = 960;

static DEBUG_SEQ: AtomicU64 = AtomicU64::new(1);
static FALLBACK_RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebugEngineConfig {
    pub drm_device: String,
    pub vulkan_device_index: Option<i32>,
    pub default_enable_xwayland: bool,
    #[serde(default)]
    pub disable_syncobj: bool,
}

impl DebugEngineConfig {
    /// Build a debug-engine config from the single resolved pipeline GPU.
    pub fn from_pipeline(
        pipeline: PipelineGpu,
        default_enable_xwayland: bool,
        disable_syncobj: bool,
    ) -> Self {
        Self {
            drm_device: pipeline.drm_node,
            vulkan_device_index: Some(pipeline.vulkan_device_index),
            default_enable_xwayland,
            disable_syncobj,
        }
    }

    /// Normalize the persisted DRM node + Vulkan index into one GPU pair.
    ///
    /// Debug sessions are pipelines too: compositor, XWayland, screenshot encoder and
    /// desktop capture must all use the same physical GPU. Missing Vulkan indices are
    /// filled from hardware discovery; mismatched DRM/Vulkan pairs are rejected rather
    /// than falling back to another GPU.
    pub fn resolved_pipeline(&self) -> Result<PipelineGpu> {
        waydeck_gpu::resolve_pipeline_pair(&self.drm_device, self.vulkan_device_index)
            .with_context(|| {
                format!(
                    "debug session GPU pair is invalid (drm_device={}, vulkan_device_index={:?}); \
                     the whole pipeline must use one GPU",
                    self.drm_device, self.vulkan_device_index
                )
            })
    }
}

impl Default for DebugEngineConfig {
    fn default() -> Self {
        Self {
            drm_device: waydeck_gpu::default_drm_device(),
            vulkan_device_index: None,
            default_enable_xwayland: true,
            disable_syncobj: false,
        }
    }
}

/// Ensure a valid `XDG_RUNTIME_DIR` exists so Smithay's `ListeningSocketSource` can bind an
/// isolated Wayland socket even in headless/test environments where `XDG_RUNTIME_DIR` is unset.
pub fn ensure_xdg_runtime_dir() -> Result<PathBuf> {
    if let Some(existing) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(existing);
        if !p.as_os_str().is_empty() {
            if !p.exists() {
                std::fs::create_dir_all(&p)?;
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700));
            }
            return Ok(p);
        }
    }
    let dir = FALLBACK_RUNTIME_DIR.get_or_init(|| {
        let uid = unsafe { libc::getuid() };
        let path = std::env::temp_dir().join(format!("waydeck-runtime-{uid}"));
        let _ = std::fs::create_dir_all(&path);
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
        // Safe: called at most once via OnceLock only when XDG_RUNTIME_DIR is absent.
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &path);
        }
        path
    });
    Ok(dir.clone())
}

#[derive(Debug, Clone, Serialize)]
pub struct DebugTargetInfo {
    pub id: String,
    pub title: String,
    pub source: String, // "app", "plugin", or "adhoc"
    pub command: String,
    pub args: Vec<String>,
    pub working_dir: Option<String>,
    pub isolated_dbus: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DebugIsolationInfo {
    pub wayland_display: String,
    pub x11_display: Option<String>,
    pub xdg_runtime_dir: String,
    pub used_bwrap: bool,
    pub used_dbus_session: bool,
    pub masked_gamepad_nodes: Vec<String>,
    /// Private discard-only PipeWire sink the debug app's audio is routed to (never the host DAC).
    pub audio_sink: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessStatusInfo {
    pub pid: Option<u32>,
    pub alive: bool,
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub status_detail: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct LaunchTimings {
    pub elapsed_ms: u64,
    pub time_to_first_client_ms: Option<u64>,
    pub time_to_first_window_ms: Option<u64>,
    pub time_to_first_frame_ms: Option<u64>,
}

/// Mirrors `session::stream telemetry` so an isolated debug session can be compared
/// directly against a live Moonlight stream to tell "compositor got no frame commit"
/// apart from "encoder/network did not send".
#[derive(Debug, Clone, Serialize, Default)]
pub struct StreamFidelity {
    /// Pacing mode matching the real streaming loop (`FixedPeriod` for Moonlight clients).
    pub pacing_mode: String,
    pub ticks: u64,
    pub captures: u64,
    pub wait_timeouts: u64,
    pub wait_us: u64,
    pub cap_us: u64,
    /// Commit rate derived from compositor `total_commits` over the last sampling window.
    pub source_fps: f64,
    /// Capture rate derived from `tick_and_capture` successes over the last sampling window.
    pub capture_fps: f64,
    pub last_total_commits: u64,
    pub last_dmabuf_commits: u64,
    pub last_shm_commits: u64,
}

impl StreamFidelity {
    fn fixed_period() -> Self {
        Self {
            pacing_mode: "FixedPeriod".into(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedDebugTarget {
    pub entry: AppEntry,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct TestAppLaunchRequest {
    pub target: ResolvedDebugTarget,
    pub extra_env: BTreeMap<String, String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub enable_xwayland: bool,
    pub isolate_host_gamepads: bool,
    pub timeout_secs: u64,
    pub settle_ms: u64,
    pub capture_screenshot: bool,
    pub max_log_lines: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestAppLaunchReport {
    pub verdict: String,
    pub passed: bool,
    pub summary: String,
    pub hints: Vec<String>,
    pub target: DebugTargetInfo,
    pub isolation: DebugIsolationInfo,
    pub process: ProcessStatusInfo,
    pub compositor: CompositorDiagnostics,
    pub timings: LaunchTimings,
    pub log_path: String,
    pub log_tail: String,
    pub screenshot_path: Option<String>,
    pub screenshot_note: Option<String>,
    #[serde(skip_serializing)]
    pub screenshot_png: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DebugSessionSnapshot {
    pub session_id: String,
    pub active: bool,
    pub ttl_secs: u64,
    pub age_secs: u64,
    pub target: DebugTargetInfo,
    pub isolation: DebugIsolationInfo,
    pub process: ProcessStatusInfo,
    pub compositor: CompositorDiagnostics,
    pub timings: LaunchTimings,
    pub stream_fidelity: StreamFidelity,
    pub log_path: String,
    pub log_tail: String,
    pub screenshot_path: Option<String>,
    pub screenshot_note: Option<String>,
    #[serde(skip_serializing)]
    pub screenshot_png: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DebugSessionSummary {
    pub session_id: String,
    pub target_id: String,
    pub target_title: String,
    pub wayland_display: String,
    pub x11_display: Option<String>,
    pub process_alive: bool,
    pub age_secs: u64,
    pub ttl_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DebugInputAction {
    KeyPress {
        key: String,
        #[serde(default = "default_hold_ms")]
        hold_ms: u64,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    TypeText {
        text: String,
        #[serde(default = "default_type_delay_ms")]
        delay_ms: u64,
    },
    MouseMove {
        x: i32,
        y: i32,
    },
    MouseClick {
        #[serde(default = "default_mouse_button")]
        button: String,
        x: Option<i32>,
        y: Option<i32>,
    },
    MouseWheel {
        #[serde(default)]
        delta_x: i16,
        #[serde(default)]
        delta_y: i16,
    },
}

fn default_hold_ms() -> u64 {
    40
}

fn default_type_delay_ms() -> u64 {
    20
}

fn default_mouse_button() -> String {
    "left".into()
}

fn next_debug_id(prefix: &str) -> (u64, String) {
    let seq = DEBUG_SEQ.fetch_add(1, Ordering::Relaxed);
    (seq, format!("{prefix}-{seq}"))
}

fn debug_state_dir() -> PathBuf {
    let preferred = default_state_dir();
    let logs = preferred.join("logs");
    if std::fs::create_dir_all(&logs).is_ok() {
        let probe = logs.join(format!(".write-probe-{}", std::process::id()));
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(&probe);
            return preferred;
        }
    }
    let fallback = std::env::temp_dir().join("waydeck");
    let _ = std::fs::create_dir_all(fallback.join("logs"));
    fallback
}

fn make_debug_log_path(target_id: &str, seq: u64) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let safe_id: String = target_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    debug_state_dir()
        .join("logs")
        .join(format!("debug-{safe_id}-{ts}-{seq}.log"))
}

fn make_screenshot_path(target_id: &str, seq: u64) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let safe_id: String = target_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    debug_state_dir()
        .join("debug")
        .join(format!("screenshot-{safe_id}-{ts}-{seq}.png"))
}

fn wait_for_xwayland(comp: &HeadlessCompositorHandle, enable: bool, max_wait: Duration) -> Option<String> {
    if !enable || !Path::new("/usr/bin/Xwayland").exists() {
        return None;
    }
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if let Some(d) = comp.x11_display() {
            return Some(d);
        }
        thread::sleep(Duration::from_millis(25));
    }
    comp.x11_display()
}

fn poll_child_status(child: &mut Child, current: &mut ProcessStatusInfo) {
    if current.exited {
        return;
    }
    match child.try_wait() {
        Ok(Some(status)) => {
            current.alive = false;
            current.exited = true;
            current.exit_code = status.code();
            current.exit_signal = status.signal();
            current.status_detail = match (status.code(), status.signal()) {
                (Some(code), _) => format!("exited with code {code}"),
                (None, Some(sig)) => format!("terminated by signal {sig}"),
                (None, None) => "exited".into(),
            };
        }
        Ok(None) => {
            current.alive = true;
        }
        Err(e) => {
            warn!(error = %e, "try_wait on debug child failed");
        }
    }
}

/// Run a one-shot isolated Wayland startup test for an app, plugin, or ad-hoc command.
/// Spins up a completely independent headless Wayland (+ optional XWayland) compositor,
/// launches the target with Waydeck's exact isolation rules, observes windows/frames/logs,
/// optionally captures a PNG screenshot, and tears everything down cleanly before returning.
pub fn run_one_shot_launch_test(
    engine_cfg: &DebugEngineConfig,
    req: TestAppLaunchRequest,
) -> Result<TestAppLaunchReport> {
    let width = req.width.clamp(320, 3840);
    let height = req.height.clamp(240, 2160);
    let fps = req.fps.clamp(15, 120);
    let timeout_secs = req.timeout_secs.clamp(1, 60);
    let settle_ms = req.settle_ms.clamp(0, 10_000);
    let max_log_lines = req.max_log_lines.clamp(10, 1000);

    let (seq, _) = next_debug_id("test");
    let rt_dir = ensure_xdg_runtime_dir()?;
    let socket_name = format!("waydeck-debug-{}-{seq}", std::process::id());
    let log_path = make_debug_log_path(&req.target.entry.id, seq);

    let target_info = DebugTargetInfo {
        id: req.target.entry.id.clone(),
        title: req.target.entry.title.clone(),
        source: req.target.source.clone(),
        command: req.target.entry.command.clone(),
        args: req.target.entry.args.clone(),
        working_dir: req.target.entry.working_dir.clone(),
        isolated_dbus: req.target.entry.isolated_dbus,
    };

    // Fast pre-flight check before starting compositor if binary does not exist.
    if !is_executable_available(&req.target.entry.command) {
        let diag = CompositorDiagnostics {
            wayland_display: socket_name.clone(),
            x11_display: None,
            output_width: width,
            output_height: height,
            has_syncobj: false,
            connected_clients_total: 0,
            active_clients: 0,
            windows: Vec::new(),
            active_surface_desc: None,
            active_surface_idle_ms: u64::MAX,
            active_frame_size: None,
            total_commits: 0,
            total_dmabuf_commits: 0,
            total_shm_commits: 0,
            last_buffer_type: None,
            last_drm_fourcc: None,
            last_color_space: None,
            pointer_locked: false,
        };
        return Ok(TestAppLaunchReport {
            verdict: "spawn_failed".into(),
            passed: false,
            summary: format!(
                "Executable `{}` was not found in PATH or is not executable.",
                req.target.entry.command
            ),
            hints: vec![
                format!(
                    "Verify `{}` is installed and executable (chmod +x), or update the app's `command` via `upsert_app`.",
                    req.target.entry.command
                ),
            ],
            target: target_info,
            isolation: DebugIsolationInfo {
                wayland_display: socket_name,
                x11_display: None,
                xdg_runtime_dir: rt_dir.display().to_string(),
                used_bwrap: false,
                used_dbus_session: false,
                masked_gamepad_nodes: Vec::new(),
                audio_sink: None,
            },
            process: ProcessStatusInfo {
                pid: None,
                alive: false,
                exited: true,
                exit_code: None,
                exit_signal: None,
                status_detail: "not spawned (executable missing)".into(),
            },
            compositor: diag,
            timings: LaunchTimings::default(),
            log_path: log_path.display().to_string(),
            log_tail: String::new(),
            screenshot_path: None,
            screenshot_note: None,
            screenshot_png: None,
        });
    }

    let pipeline = engine_cfg.resolved_pipeline()?;
    let comp = HeadlessCompositorHandle::start(CompositorConfig {
        socket_name: Some(socket_name.clone()),
        pipeline,
        width,
        height,
        fps_num: fps,
        fps_den: 1,
        enable_xwayland: req.enable_xwayland,
        enable_osd: false,
        disable_syncobj: engine_cfg.disable_syncobj,
    })
    .context("failed starting isolated Wayland debug compositor")?;

    let x11_display = wait_for_xwayland(&comp, req.enable_xwayland, Duration::from_millis(1200));

    let session_ctx = SessionLaunchContext {
        width: Some(width),
        height: Some(height),
        fps: Some(fps),
        web_port: None,
    };

    // Isolate the debug app's audio: route it to a private null sink drained by PipeWire so it
    // never plays on the host's speakers/DAC, and never gets recorded by host apps.
    let null_sink = NullAudioSink::start(&format!("{}-{seq}", std::process::id()));
    let spawn_res = spawn_isolated_app(&AppSpawnSpec {
        entry: &req.target.entry,
        wayland_display: comp.wayland_display(),
        x11_display: x11_display.as_deref(),
        pipewire_sink: null_sink.as_ref().map(NullAudioSink::sink_name),
        session_ctx: &session_ctx,
        xdg_runtime_dir: Some(&rt_dir),
        log_path: log_path.clone(),
        extra_env: &req.extra_env,
        isolate_host_gamepads: req.isolate_host_gamepads,
    });

    let mut spawned = match spawn_res {
        Ok(s) => s,
        Err(e) => {
            let diag = comp.inspect_state().unwrap_or(CompositorDiagnostics {
                wayland_display: comp.wayland_display().to_owned(),
                x11_display: x11_display.clone(),
                output_width: width,
                output_height: height,
                has_syncobj: comp.has_syncobj(),
                connected_clients_total: 0,
                active_clients: 0,
                windows: Vec::new(),
                active_surface_desc: None,
                active_surface_idle_ms: u64::MAX,
                active_frame_size: None,
                total_commits: 0,
                total_dmabuf_commits: 0,
                total_shm_commits: 0,
                last_buffer_type: None,
                last_drm_fourcc: None,
                last_color_space: None,
                pointer_locked: false,
            });
            comp.shutdown();
            return Ok(TestAppLaunchReport {
                verdict: "spawn_failed".into(),
                passed: false,
                summary: format!("Failed to spawn process: {e}"),
                hints: vec![
                    "Check `command`, `working_dir`, and executable permissions.".into(),
                ],
                target: target_info,
                isolation: DebugIsolationInfo {
                    wayland_display: comp.wayland_display().to_owned(),
                    x11_display,
                    xdg_runtime_dir: rt_dir.display().to_string(),
                    used_bwrap: false,
                    used_dbus_session: false,
                    masked_gamepad_nodes: Vec::new(),
                    audio_sink: None,
                },
                process: ProcessStatusInfo {
                    pid: None,
                    alive: false,
                    exited: true,
                    exit_code: None,
                    exit_signal: None,
                    status_detail: format!("spawn error: {e}"),
                },
                compositor: diag,
                timings: LaunchTimings::default(),
                log_path: log_path.display().to_string(),
                log_tail: String::new(),
                screenshot_path: None,
                screenshot_note: None,
                screenshot_png: None,
            });
        }
    };

    let isolation = DebugIsolationInfo {
        wayland_display: comp.wayland_display().to_owned(),
        x11_display: x11_display.clone(),
        xdg_runtime_dir: rt_dir.display().to_string(),
        used_bwrap: spawned.used_bwrap,
        used_dbus_session: spawned.used_dbus_session,
        masked_gamepad_nodes: spawned.masked_gamepad_nodes.clone(),
        audio_sink: null_sink.as_ref().map(|s| s.sink_name().to_owned()),
    };

    let mut proc_status = ProcessStatusInfo {
        pid: Some(spawned.child.id()),
        alive: true,
        exited: false,
        exit_code: None,
        exit_signal: None,
        status_detail: format!("running (pid {})", spawned.child.id()),
    };

    let start = Instant::now();
    let deadline = start + Duration::from_secs(timeout_secs);
    let mut timings = LaunchTimings::default();
    let mut ever_saw_window = false;
    let mut ever_saw_frame = false;
    let mut ready_since: Option<Instant> = None;
    let mut screenshot_png: Option<Vec<u8>> = None;
    let mut screenshot_note: Option<String> = None;
    let mut latest_shm: Option<StoredShmSnapshot> = None;

    // Actively tick the isolated Wayland compositor while monitoring the app.
    let mut last_audio_jail = Instant::now();
    while Instant::now() < deadline {
        if let Some(ref sink) = null_sink
            && last_audio_jail.elapsed() >= Duration::from_millis(300)
        {
            last_audio_jail = Instant::now();
            enforce_isolated_audio_sink(
                sink.sink_name(),
                comp.wayland_display(),
                Some(spawned.child.id()),
            );
        }
        let pres_ms = (now_us() / 1000) as u32;
        if let Ok(Some(frame)) = comp.tick_and_capture(pres_ms) {
            ever_saw_frame = true;
            if timings.time_to_first_frame_ms.is_none() {
                timings.time_to_first_frame_ms = Some(start.elapsed().as_millis() as u64);
            }
            match frame {
                CapturedFrame::Dmabuf {
                    release_token,
                    ..
                } => {
                    // Capture DMA-BUF screenshot once settled (or if we don't have one yet and
                    // have either waited settle_ms or are approaching timeout).
                    let should_grab = req.capture_screenshot
                        && screenshot_png.is_none()
                        && ready_since.is_some_and(|t| t.elapsed() >= Duration::from_millis(settle_ms.min(400)));
                    if should_grab {
                        match capture_dmabuf_png(&frame, engine_cfg) {
                            Ok(png) => screenshot_png = Some(png),
                            Err(e) => {
                                screenshot_note = Some(format!(
                                    "DMA-BUF frame rendered successfully, but PNG readback was unavailable: {e}"
                                ));
                            }
                        }
                    }
                    comp.release_dmabuf_and_signal(release_token, pres_ms);
                }
                CapturedFrame::Shm {
                    pixels,
                    width,
                    height,
                    stride,
                    drm_fourcc,
                    ..
                } => {
                    latest_shm = Some(StoredShmSnapshot {
                        pixels,
                        width,
                        height,
                        stride,
                        drm_fourcc,
                    });
                }
            }
        }

        if let Ok(diag) = comp.inspect_state() {
            if diag.connected_clients_total > 0 && timings.time_to_first_client_ms.is_none() {
                timings.time_to_first_client_ms = Some(start.elapsed().as_millis() as u64);
            }
            if !diag.windows.is_empty() {
                ever_saw_window = true;
                if timings.time_to_first_window_ms.is_none() {
                    timings.time_to_first_window_ms = Some(start.elapsed().as_millis() as u64);
                }
            }
            if diag.total_commits > 0 {
                ever_saw_frame = true;
                if timings.time_to_first_frame_ms.is_none() {
                    timings.time_to_first_frame_ms = Some(start.elapsed().as_millis() as u64);
                }
            }
        }

        poll_child_status(&mut spawned.child, &mut proc_status);
        if proc_status.exited {
            // Give compositor one brief final dispatch to flush any last commits/windows.
            thread::sleep(Duration::from_millis(60));
            let _ = comp.tick_and_capture((now_us() / 1000) as u32);
            break;
        }

        if ever_saw_window && ever_saw_frame {
            let since = *ready_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(settle_ms) {
                // If DMA-BUF screenshot wasn't captured yet, give one quick frame attempt.
                if req.capture_screenshot && screenshot_png.is_none() && latest_shm.is_none() {
                    for _ in 0..8 {
                        let pms = (now_us() / 1000) as u32;
                        if let Ok(Some(frame)) = comp.tick_and_capture(pms) {
                            match frame {
                                CapturedFrame::Dmabuf { release_token, .. } => {
                                    match capture_dmabuf_png(&frame, engine_cfg) {
                                        Ok(png) => screenshot_png = Some(png),
                                        Err(e) => {
                                            screenshot_note = Some(format!(
                                                "DMA-BUF frame rendered, screenshot unavailable: {e}"
                                            ));
                                        }
                                    }
                                    comp.release_dmabuf_and_signal(release_token, pms);
                                    break;
                                }
                                CapturedFrame::Shm {
                                    pixels,
                                    width,
                                    height,
                                    stride,
                                    drm_fourcc,
                                    ..
                                } => {
                                    latest_shm = Some(StoredShmSnapshot {
                                        pixels,
                                        width,
                                        height,
                                        stride,
                                        drm_fourcc,
                                    });
                                    break;
                                }
                            }
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                }
                break;
            }
        }

        thread::sleep(Duration::from_millis(30));
    }

    timings.elapsed_ms = start.elapsed().as_millis() as u64;
    let final_diag = comp.inspect_state().unwrap_or(CompositorDiagnostics {
        wayland_display: comp.wayland_display().to_owned(),
        x11_display,
        output_width: width,
        output_height: height,
        has_syncobj: comp.has_syncobj(),
        connected_clients_total: 0,
        active_clients: 0,
        windows: Vec::new(),
        active_surface_desc: None,
        active_surface_idle_ms: u64::MAX,
        active_frame_size: None,
        total_commits: 0,
        total_dmabuf_commits: 0,
        total_shm_commits: 0,
        last_buffer_type: None,
        last_drm_fourcc: None,
        last_color_space: None,
        pointer_locked: false,
    });

    if req.capture_screenshot && screenshot_png.is_none()
        && let Some(ref shm) = latest_shm
    {
        match encode_shm_to_png(shm) {
            Ok(png) => screenshot_png = Some(png),
            Err(e) => screenshot_note = Some(format!("SHM screenshot encoding failed: {e}")),
        }
    }

    // Save screenshot to disk if we captured one.
    let screenshot_path = if let Some(ref png) = screenshot_png {
        let p = make_screenshot_path(&req.target.entry.id, seq);
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(&p, png) {
            Ok(()) => Some(p.display().to_string()),
            Err(e) => {
                warn!(error = %e, path = %p.display(), "failed saving debug screenshot PNG");
                None
            }
        }
    } else {
        None
    };

    // Always cleanly tear down the app process group AND isolated compositor before returning!
    let was_running_at_end = !proc_status.exited;
    if was_running_at_end {
        terminate_process_group(&mut spawned.child);
    }
    comp.shutdown();
    drop(comp);

    let log_tail = read_log_tail(&log_path, max_log_lines, 64 * 1024).unwrap_or_default();

    let (verdict, passed, summary, hints) = classify_launch_result(
        &target_info,
        &proc_status,
        &final_diag,
        ever_saw_window,
        ever_saw_frame,
        timeout_secs,
        &log_tail,
    );

    info!(
        target = %target_info.id,
        verdict = %verdict,
        passed,
        windows = final_diag.windows.len(),
        commits = final_diag.total_commits,
        elapsed_ms = timings.elapsed_ms,
        "completed isolated Wayland app launch test"
    );

    Ok(TestAppLaunchReport {
        verdict,
        passed,
        summary,
        hints,
        target: target_info,
        isolation,
        process: proc_status,
        compositor: final_diag,
        timings,
        log_path: log_path.display().to_string(),
        log_tail,
        screenshot_path,
        screenshot_note,
        screenshot_png,
    })
}

fn classify_launch_result(
    target: &DebugTargetInfo,
    proc_status: &ProcessStatusInfo,
    diag: &CompositorDiagnostics,
    ever_saw_window: bool,
    ever_saw_frame: bool,
    timeout_secs: u64,
    log_tail: &str,
) -> (String, bool, String, Vec<String>) {
    let mut hints = Vec::new();
    let lower_log = log_tail.to_ascii_lowercase();

    if !proc_status.exited {
        if ever_saw_window && ever_saw_frame {
            let win_desc = diag
                .windows
                .last()
                .map(|w| {
                    format!(
                        "{} window `{}` ({}x{})",
                        w.protocol,
                        w.title
                            .as_deref()
                            .or(w.app_id.as_deref())
                            .unwrap_or("untitled"),
                        w.width,
                        w.height
                    )
                })
                .unwrap_or_else(|| "window".into());
            let summary = format!(
                "`{}` launched cleanly in isolated Wayland session ({}): mapped {win_desc} and committed {} frame(s) ({}).",
                target.id,
                diag.wayland_display,
                diag.total_commits,
                diag.last_buffer_type.as_deref().unwrap_or("buffer")
            );
            return ("passed".into(), true, summary, hints);
        }
        if ever_saw_window && !ever_saw_frame {
            hints.push(
                "A window was mapped, but no frame buffer was committed before timeout. Try increasing `timeout_secs` or launching an interactive debug session to inspect startup progress.".into(),
            );
            return (
                "window_without_frame".into(),
                false,
                format!(
                    "`{}` opened a window in isolated Wayland session, but did not commit any frames within {timeout_secs}s.",
                    target.id
                ),
                hints,
            );
        }
        if diag.total_commits > 0 {
            return (
                "passed".into(),
                true,
                format!(
                    "`{}` stayed running and committed {} frame(s) on the isolated Wayland display.",
                    target.id, diag.total_commits
                ),
                hints,
            );
        }
        hints.push(
            "Process remained alive but never mapped a Wayland or X11 window. Check `log_tail` to see if it is still loading (try larger `timeout_secs`), waiting for a daemon, or ignoring `WAYLAND_DISPLAY`/`DISPLAY`.".into(),
        );
        if diag.x11_display.is_none() {
            hints.push("XWayland was disabled or unavailable; if this is an X11/Wine/Proton app, enable `enable_xwayland: true`.".into());
        }
        return (
            "running_no_window".into(),
            false,
            format!(
                "`{}` stayed running for {timeout_secs}s without opening a window on the isolated Wayland session.",
                target.id
            ),
            hints,
        );
    }

    // Process exited before timeout.
    if ever_saw_window && ever_saw_frame && proc_status.exit_code == Some(0) {
        hints.push(
            "App rendered successfully and exited cleanly with code 0 (typical for short-lived tests or launcher wrappers).".into(),
        );
        return (
            "exited_cleanly_after_window".into(),
            true,
            format!(
                "`{}` mapped a window, committed {} frame(s), and exited cleanly (code 0).",
                target.id, diag.total_commits
            ),
            hints,
        );
    }

    if proc_status.exit_code == Some(0) && !ever_saw_window {
        hints.push(
            "Process exited with code 0 without opening a window. Single-instance apps (Electron/GTK/Qt/Steam) may have delegated to another instance if `isolated_dbus` is false, or the command may be CLI-only.".into(),
        );
        if !target.isolated_dbus {
            hints.push("Try setting `isolated_dbus: true` so the app runs in its own isolated D-Bus session.".into());
        }
        return (
            "exited_early".into(),
            false,
            format!(
                "`{}` exited early with code 0 without mapping a window.",
                target.id
            ),
            hints,
        );
    }

    // Non-zero exit or killed by signal.
    if lower_log.contains("cannot open display")
        || lower_log.contains("couldn't open display")
        || lower_log.contains("unable to open display")
        || lower_log.contains("no display")
    {
        if diag.x11_display.is_none() {
            hints.push("App requires an X11 DISPLAY, but XWayland is not active (either disabled via `enable_xwayland: false`, `/usr/bin/Xwayland` missing, or `/tmp/.X11-unix` permissions prevented XWayland startup).".into());
        } else {
            hints.push("App complained about missing X11 display; ensure `enable_xwayland: true` or pass native Wayland flags.".into());
        }
    }
    if lower_log.contains("failed to connect to wayland") || lower_log.contains("could not connect to display") {
        hints.push("App failed to connect to Wayland display; check toolkit env vars (`GDK_BACKEND`, `QT_QPA_PLATFORM`, `SDL_VIDEODRIVER`).".into());
    }
    if lower_log.contains("permission denied") || lower_log.contains("operation not permitted") {
        hints.push("Permission error detected in logs; check file permissions or `bwrap` sandbox restrictions.".into());
    }
    if hints.is_empty() {
        hints.push("Inspect `log_tail` for the exact error, adjust `args`/`env`/`working_dir` via `upsert_app`, and re-run `test_app_launch`.".into());
    }
    let summary = format!(
        "`{}` failed during startup ({}) after {}ms (windows={}, frames={}).",
        target.id,
        proc_status.status_detail,
        0,
        diag.windows.len(),
        diag.total_commits
    )
    .replace(" after 0ms", "");
    ("crashed".into(), false, summary, hints)
}

/* ---- Interactive Persistent Debug Sessions ---- */

#[derive(Clone)]
struct StoredShmSnapshot {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    stride: u32,
    drm_fourcc: u32,
}

type ScreenshotReply = Sender<Result<(Vec<u8>, Option<String>), String>>;

enum DebugWorkerCmd {
    CaptureScreenshot {
        reply: ScreenshotReply,
    },
    Stop,
}

struct DebugSessionSharedState {
    target: DebugTargetInfo,
    isolation: DebugIsolationInfo,
    process: ProcessStatusInfo,
    timings: LaunchTimings,
    stream_fidelity: StreamFidelity,
    log_path: PathBuf,
    created_at: Instant,
    last_activity: Instant,
    ttl_secs: u64,
    active: bool,
}

struct ActiveDebugSession {
    compositor: Arc<HeadlessCompositorHandle>,
    shared: Arc<Mutex<DebugSessionSharedState>>,
    worker_cmd_tx: Sender<DebugWorkerCmd>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    seq: u64,
}

impl ActiveDebugSession {
    fn stop_and_join(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.worker_cmd_tx.send(DebugWorkerCmd::Stop);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        self.compositor.shutdown();
    }
}

impl Drop for ActiveDebugSession {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

pub struct DebugSessionManager {
    engine_cfg: Mutex<DebugEngineConfig>,
    sessions: Mutex<HashMap<String, ActiveDebugSession>>,
}

impl DebugSessionManager {
    pub fn new(engine_cfg: DebugEngineConfig) -> Self {
        Self {
            engine_cfg: Mutex::new(engine_cfg),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn engine_config(&self) -> DebugEngineConfig {
        self.engine_cfg.lock().unwrap().clone()
    }

    pub fn update_engine_config(&self, cfg: DebugEngineConfig) {
        *self.engine_cfg.lock().unwrap() = cfg;
    }

    pub fn run_one_shot(&self, req: TestAppLaunchRequest) -> Result<TestAppLaunchReport> {
        self.reap_inactive();
        let engine_cfg = self.engine_config();
        run_one_shot_launch_test(&engine_cfg, req)
    }

    fn reap_inactive(&self) {
        let mut map = self.sessions.lock().unwrap();
        let expired: Vec<String> = map
            .iter()
            .filter_map(|(id, sess)| {
                let st = sess.shared.lock().unwrap();
                let timed_out = st.last_activity.elapsed() >= Duration::from_secs(st.ttl_secs);
                if !st.active || timed_out {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect();
        for id in expired {
            if let Some(mut sess) = map.remove(&id) {
                info!(session_id = %id, "reaping expired/inactive Wayland debug session");
                sess.stop_and_join();
            }
        }
    }

    pub fn list_sessions(&self) -> Vec<DebugSessionSummary> {
        self.reap_inactive();
        let map = self.sessions.lock().unwrap();
        map.iter()
            .map(|(id, sess)| {
                let st = sess.shared.lock().unwrap();
                DebugSessionSummary {
                    session_id: id.clone(),
                    target_id: st.target.id.clone(),
                    target_title: st.target.title.clone(),
                    wayland_display: st.isolation.wayland_display.clone(),
                    x11_display: st.isolation.x11_display.clone(),
                    process_alive: st.process.alive,
                    age_secs: st.created_at.elapsed().as_secs(),
                    ttl_secs: st.ttl_secs,
                }
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_session(
        &self,
        target: ResolvedDebugTarget,
        extra_env: BTreeMap<String, String>,
        width: u32,
        height: u32,
        fps: u32,
        enable_xwayland: bool,
        isolate_host_gamepads: bool,
        ttl_secs: u64,
        initial_wait_ms: u64,
        capture_screenshot: bool,
    ) -> Result<DebugSessionSnapshot> {
        self.reap_inactive();
        {
            let map = self.sessions.lock().unwrap();
            if map.len() >= MAX_CONCURRENT_DEBUG_SESSIONS {
                bail!(
                    "maximum concurrent debug sessions ({MAX_CONCURRENT_DEBUG_SESSIONS}) reached; stop an existing session with `stop_debug_session` first"
                );
            }
        }

        let width = width.clamp(320, 3840);
        let height = height.clamp(240, 2160);
        let fps = fps.clamp(15, 120);
        let ttl_secs = if ttl_secs == 0 {
            DEFAULT_DEBUG_TTL_SECS
        } else {
            ttl_secs.clamp(15, MAX_DEBUG_TTL_SECS)
        };
        let initial_wait_ms = initial_wait_ms.clamp(100, 15_000);

        let (seq, session_id) = next_debug_id("dbg");
        let rt_dir = ensure_xdg_runtime_dir()?;
        let socket_name = format!("waydeck-debug-{}-{seq}", std::process::id());
        let log_path = make_debug_log_path(&target.entry.id, seq);

        let engine_cfg = self.engine_config();
        let pipeline = engine_cfg.resolved_pipeline()?;
        let comp = Arc::new(
            HeadlessCompositorHandle::start(CompositorConfig {
                socket_name: Some(socket_name),
                pipeline,
                width,
                height,
                fps_num: fps,
                fps_den: 1,
                enable_xwayland,
                enable_osd: false,
                disable_syncobj: engine_cfg.disable_syncobj,
            })
            .context("failed starting isolated Wayland debug compositor")?,
        );

        let x11_display = wait_for_xwayland(&comp, enable_xwayland, Duration::from_millis(1200));
        let session_ctx = SessionLaunchContext {
            width: Some(width),
            height: Some(height),
            fps: Some(fps),
            web_port: None,
        };

        // Isolate the debug app's audio: route it to a private null sink drained by PipeWire so
        // it never plays on the host's speakers/DAC or gets recorded by host apps.
        let null_sink = NullAudioSink::start(&format!("{}-{seq}", std::process::id()));
        let spawned = spawn_isolated_app(&AppSpawnSpec {
            entry: &target.entry,
            wayland_display: comp.wayland_display(),
            x11_display: x11_display.as_deref(),
            pipewire_sink: null_sink.as_ref().map(NullAudioSink::sink_name),
            session_ctx: &session_ctx,
            xdg_runtime_dir: Some(&rt_dir),
            log_path: log_path.clone(),
            extra_env: &extra_env,
            isolate_host_gamepads,
        })?;

        let now = Instant::now();
        let pid = spawned.child.id();
        let shared = Arc::new(Mutex::new(DebugSessionSharedState {
            target: DebugTargetInfo {
                id: target.entry.id.clone(),
                title: target.entry.title.clone(),
                source: target.source,
                command: target.entry.command.clone(),
                args: target.entry.args.clone(),
                working_dir: target.entry.working_dir.clone(),
                isolated_dbus: target.entry.isolated_dbus,
            },
            isolation: DebugIsolationInfo {
                wayland_display: comp.wayland_display().to_owned(),
                x11_display,
                xdg_runtime_dir: rt_dir.display().to_string(),
                used_bwrap: spawned.used_bwrap,
                used_dbus_session: spawned.used_dbus_session,
                masked_gamepad_nodes: spawned.masked_gamepad_nodes,
                audio_sink: null_sink.as_ref().map(|s| s.sink_name().to_owned()),
            },
            process: ProcessStatusInfo {
                pid: Some(pid),
                alive: true,
                exited: false,
                exit_code: None,
                exit_signal: None,
                status_detail: format!("running (pid {pid})"),
            },
            timings: LaunchTimings::default(),
            stream_fidelity: StreamFidelity::fixed_period(),
            log_path: log_path.clone(),
            created_at: now,
            last_activity: now,
            ttl_secs,
            active: true,
        }));

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (worker_cmd_tx, worker_cmd_rx) = crossbeam_channel::unbounded::<DebugWorkerCmd>();

        let bg_comp = Arc::clone(&comp);
        let bg_shared = Arc::clone(&shared);
        let bg_stop = Arc::clone(&stop_flag);
        let bg_engine = engine_cfg;
        let bg_sid = session_id.clone();
        let bg_fps = fps;
        let bg_audio_guard = spawned.audio_isolation_guard;

        let worker = thread::Builder::new()
            .name(format!("waydeck-{session_id}"))
            .spawn(move || {
                let _audio_guard = bg_audio_guard;
                let null_sink = null_sink;
                let audio_jail = null_sink.as_ref().map(|s| {
                    (
                        s.sink_name().to_owned(),
                        bg_comp.wayland_display().to_owned(),
                        spawned.child.id(),
                    )
                });
                run_debug_session_worker(
                    bg_sid,
                    spawned.child,
                    bg_comp,
                    bg_shared,
                    bg_stop,
                    worker_cmd_rx,
                    bg_engine,
                    audio_jail,
                    bg_fps,
                );
                drop(null_sink);
            })
            .context("failed spawning debug session worker thread")?;

        {
            let mut map = self.sessions.lock().unwrap();
            map.insert(
                session_id.clone(),
                ActiveDebugSession {
                    compositor: comp,
                    shared,
                    worker_cmd_tx,
                    stop_flag,
                    worker: Some(worker),
                    seq,
                },
            );
        }

        // Wait briefly so the initial response already includes first window / frame telemetry.
        let wait_deadline = Instant::now() + Duration::from_millis(initial_wait_ms);
        while Instant::now() < wait_deadline {
            let done_early = {
                let map = self.sessions.lock().unwrap();
                if let Some(sess) = map.get(&session_id) {
                    let st = sess.shared.lock().unwrap();
                    st.process.exited
                        || (st.timings.time_to_first_window_ms.is_some()
                            && st.timings.time_to_first_frame_ms.is_some())
                } else {
                    true
                }
            };
            if done_early {
                thread::sleep(Duration::from_millis(150));
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }

        self.inspect_session(&session_id, capture_screenshot, 120)
    }

    pub fn inspect_session(
        &self,
        session_id: &str,
        capture_screenshot: bool,
        max_log_lines: usize,
    ) -> Result<DebugSessionSnapshot> {
        self.reap_inactive();
        let max_log_lines = max_log_lines.clamp(10, 1000);

        let (comp, shared, cmd_tx, seq) = {
            let map = self.sessions.lock().unwrap();
            let sess = map
                .get(session_id)
                .ok_or_else(|| anyhow!("debug session `{session_id}` not found or already expired"))?;
            (
                Arc::clone(&sess.compositor),
                Arc::clone(&sess.shared),
                sess.worker_cmd_tx.clone(),
                sess.seq,
            )
        };

        let compositor = comp.inspect_state()?;
        let mut screenshot_png = None;
        let mut screenshot_note = None;

        if capture_screenshot {
            let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
            if cmd_tx
                .send(DebugWorkerCmd::CaptureScreenshot { reply: reply_tx })
                .is_ok()
            {
                match reply_rx.recv_timeout(Duration::from_secs(5)) {
                    Ok(Ok((png, note))) => {
                        screenshot_png = Some(png);
                        screenshot_note = note;
                    }
                    Ok(Err(note)) => {
                        screenshot_note = Some(note);
                    }
                    Err(_) => {
                        screenshot_note = Some("timed out waiting for screenshot capture".into());
                    }
                }
            }
        }

        let (target, isolation, process, mut timings, stream_fidelity, log_path, age_secs, ttl_secs, active) = {
            let mut st = shared.lock().unwrap();
            st.last_activity = Instant::now();
            (
                st.target.clone(),
                st.isolation.clone(),
                st.process.clone(),
                st.timings.clone(),
                st.stream_fidelity.clone(),
                st.log_path.clone(),
                st.created_at.elapsed().as_secs(),
                st.ttl_secs,
                st.active,
            )
        };
        timings.elapsed_ms = age_secs * 1000;

        let screenshot_path = if let Some(ref png) = screenshot_png {
            let p = make_screenshot_path(&target.id, seq);
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&p, png).ok().map(|()| p.display().to_string())
        } else {
            None
        };

        let log_tail = read_log_tail(&log_path, max_log_lines, 64 * 1024).unwrap_or_default();

        Ok(DebugSessionSnapshot {
            session_id: session_id.to_owned(),
            active,
            ttl_secs,
            age_secs,
            target,
            isolation,
            process,
            compositor,
            timings,
            stream_fidelity,
            log_path: log_path.display().to_string(),
            log_tail,
            screenshot_path,
            screenshot_note,
            screenshot_png,
        })
    }

    pub fn send_input(&self, session_id: &str, actions: &[DebugInputAction]) -> Result<usize> {
        self.reap_inactive();
        let (comp, shared) = {
            let map = self.sessions.lock().unwrap();
            let sess = map
                .get(session_id)
                .ok_or_else(|| anyhow!("debug session `{session_id}` not found or already expired"))?;
            (Arc::clone(&sess.compositor), Arc::clone(&sess.shared))
        };

        let diag = comp.inspect_state()?;
        let out_w = diag.output_width.max(1);
        let out_h = diag.output_height.max(1);

        let mut events_sent = 0usize;
        for action in actions {
            match action {
                DebugInputAction::KeyPress { key, hold_ms } => {
                    let code = resolve_evdev_key(key)?;
                    comp.inject_input(InputEvent::Key {
                        evdev_code: code,
                        pressed: true,
                        modifiers: KeyModifiers::empty(),
                    });
                    events_sent += 1;
                    thread::sleep(Duration::from_millis((*hold_ms).clamp(10, 2000)));
                    comp.inject_input(InputEvent::Key {
                        evdev_code: code,
                        pressed: false,
                        modifiers: KeyModifiers::empty(),
                    });
                    events_sent += 1;
                }
                DebugInputAction::KeyDown { key } => {
                    let code = resolve_evdev_key(key)?;
                    comp.inject_input(InputEvent::Key {
                        evdev_code: code,
                        pressed: true,
                        modifiers: KeyModifiers::empty(),
                    });
                    events_sent += 1;
                }
                DebugInputAction::KeyUp { key } => {
                    let code = resolve_evdev_key(key)?;
                    comp.inject_input(InputEvent::Key {
                        evdev_code: code,
                        pressed: false,
                        modifiers: KeyModifiers::empty(),
                    });
                    events_sent += 1;
                }
                DebugInputAction::TypeText { text, delay_ms } => {
                    let delay = Duration::from_millis((*delay_ms).clamp(5, 250));
                    for ch in text.chars() {
                        if let Some((code, need_shift)) = char_to_evdev(ch) {
                            if need_shift {
                                comp.inject_input(InputEvent::Key {
                                    evdev_code: 42, // KEY_LEFTSHIFT
                                    pressed: true,
                                    modifiers: KeyModifiers::empty(),
                                });
                            }
                            comp.inject_input(InputEvent::Key {
                                evdev_code: code,
                                pressed: true,
                                modifiers: KeyModifiers::empty(),
                            });
                            thread::sleep(delay);
                            comp.inject_input(InputEvent::Key {
                                evdev_code: code,
                                pressed: false,
                                modifiers: KeyModifiers::empty(),
                            });
                            if need_shift {
                                comp.inject_input(InputEvent::Key {
                                    evdev_code: 42,
                                    pressed: false,
                                    modifiers: KeyModifiers::empty(),
                                });
                            }
                            events_sent += 2;
                            thread::sleep(delay);
                        }
                    }
                }
                DebugInputAction::MouseMove { x, y } => {
                    let (xn, yn) = normalize_coords(*x, *y, out_w, out_h);
                    comp.inject_input(InputEvent::MouseMoveAbsolute {
                        x_norm: xn,
                        y_norm: yn,
                    });
                    events_sent += 1;
                }
                DebugInputAction::MouseClick { button, x, y } => {
                    if let (Some(px), Some(py)) = (x, y) {
                        let (xn, yn) = normalize_coords(*px, *py, out_w, out_h);
                        comp.inject_input(InputEvent::MouseMoveAbsolute {
                            x_norm: xn,
                            y_norm: yn,
                        });
                        events_sent += 1;
                        thread::sleep(Duration::from_millis(15));
                    }
                    let (mask, bit) = match button.trim().to_ascii_lowercase().as_str() {
                        "left" | "1" => (1u8, 0u8),
                        "right" | "2" => (2u8, 1u8),
                        "middle" | "3" => (4u8, 2u8),
                        other => bail!("unsupported mouse button `{other}` (use left, right, middle)"),
                    };
                    comp.inject_input(InputEvent::MouseButton {
                        button_mask: mask,
                        changed_button: bit,
                        pressed: true,
                    });
                    thread::sleep(Duration::from_millis(30));
                    comp.inject_input(InputEvent::MouseButton {
                        button_mask: 0,
                        changed_button: bit,
                        pressed: false,
                    });
                    events_sent += 2;
                }
                DebugInputAction::MouseWheel { delta_x, delta_y } => {
                    comp.inject_input(InputEvent::MouseWheel {
                        delta_x: *delta_x,
                        delta_y: *delta_y,
                    });
                    events_sent += 1;
                }
            }
        }

        if let Ok(mut st) = shared.lock() {
            st.last_activity = Instant::now();
        }
        Ok(events_sent)
    }

    pub fn stop_session(&self, session_id: &str) -> Result<bool> {
        let removed = {
            let mut map = self.sessions.lock().unwrap();
            map.remove(session_id)
        };
        if let Some(mut sess) = removed {
            info!(session_id = %session_id, "stopping interactive Wayland debug session");
            sess.stop_and_join();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn stop_all(&self) -> usize {
        let sessions: Vec<(String, ActiveDebugSession)> = {
            let mut map = self.sessions.lock().unwrap();
            map.drain().collect()
        };
        let count = sessions.len();
        for (id, mut sess) in sessions {
            info!(session_id = %id, "stopping Wayland debug session");
            sess.stop_and_join();
        }
        count
    }
}

impl Drop for DebugSessionManager {
    fn drop(&mut self) {
        let _ = self.stop_all();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_debug_session_worker(
    session_id: String,
    mut child: Child,
    comp: Arc<HeadlessCompositorHandle>,
    shared: Arc<Mutex<DebugSessionSharedState>>,
    stop_flag: Arc<AtomicBool>,
    cmd_rx: Receiver<DebugWorkerCmd>,
    engine_cfg: DebugEngineConfig,
    audio_jail: Option<(String, String, u32)>,
    fps: u32,
) {
    let mut latest_shm: Option<StoredShmSnapshot> = None;
    let mut pending_screenshot_replies: Vec<ScreenshotReply> = Vec::new();
    let mut last_audio_jail = Instant::now();

    // Drive the isolated compositor with the SAME pacing/frame-notify semantics as the live
    // Moonlight session (`session/mod.rs`): a FixedPeriod FramePacer that wakes early on
    // `wait_frame_ready` once the active surface has committed at least one frame, and counts
    // `wait_timeouts` when the app stops committing. This makes the debug session's telemetry
    // directly comparable to `stream telemetry` (source_fps=0.0 / wait_timeouts growing).
    let mut pacer = FramePacer::new(fps, 1, PacingMode::FixedPeriod, PllConfig::default());
    let mut ever_got_frame = false;
    let mut waiting_commit = false;
    let mut ticks: u64 = 0;
    let mut captures: u64 = 0;
    let mut wait_timeouts: u64 = 0;
    let mut wait_us: u64 = 0;
    let mut cap_us: u64 = 0;
    let mut fps_window = Instant::now();
    let mut window_commits: u64 = 0;
    let mut window_captures: u64 = 0;
    let mut last_total_commits: u64 = 0;

    while !stop_flag.load(Ordering::Relaxed) {
        if let Some((sink, wayland_display, root_pid)) = &audio_jail
            && last_audio_jail.elapsed() >= Duration::from_millis(300)
        {
            last_audio_jail = Instant::now();
            enforce_isolated_audio_sink(sink, wayland_display, Some(*root_pid));
        }
        // Drain worker commands.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                DebugWorkerCmd::CaptureScreenshot { reply } => {
                    pending_screenshot_replies.push(reply);
                }
                DebugWorkerCmd::Stop => {
                    stop_flag.store(true, Ordering::SeqCst);
                }
            }
        }
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        let iter_t0 = now_us();
        let tick_actual_us = if ever_got_frame && waiting_commit {
            if comp.wait_frame_ready(Duration::from_millis(12)) {
                let now = now_us();
                pacer.reanchor(now);
                now
            } else {
                wait_timeouts = wait_timeouts.saturating_add(1);
                now_us()
            }
        } else {
            pacer.wait_next_tick().actual_us
        };
        wait_us = wait_us.saturating_add(now_us().saturating_sub(iter_t0));
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        let pres_ms = (tick_actual_us / 1000) as u32;
        ticks = ticks.saturating_add(1);
        let cap_t0 = now_us();
        let cap_res = comp.tick_and_capture(pres_ms);
        cap_us = cap_us.saturating_add(now_us().saturating_sub(cap_t0));
        if let Ok(Some(frame)) = cap_res {
            ever_got_frame = true;
            waiting_commit = false;
            comp.drain_frame_notify();
            captures = captures.saturating_add(1);
            window_captures = window_captures.saturating_add(1);
            match frame {
                CapturedFrame::Dmabuf { release_token, .. } => {
                    if !pending_screenshot_replies.is_empty() {
                        let res = capture_dmabuf_png(&frame, &engine_cfg)
                            .map(|png| (png, None))
                            .map_err(|e| format!("DMA-BUF screenshot unavailable: {e}"));
                        for reply in pending_screenshot_replies.drain(..) {
                            let _ = reply.send(res.clone());
                        }
                    }
                    comp.release_dmabuf_and_signal(release_token, pres_ms);
                }
                CapturedFrame::Shm {
                    pixels,
                    width,
                    height,
                    stride,
                    drm_fourcc,
                    ..
                } => {
                    let snap = StoredShmSnapshot {
                        pixels,
                        width,
                        height,
                        stride,
                        drm_fourcc,
                    };
                    if !pending_screenshot_replies.is_empty() {
                        let res = encode_shm_to_png(&snap)
                            .map(|png| (png, None))
                            .map_err(|e| format!("SHM screenshot encode failed: {e}"));
                        for reply in pending_screenshot_replies.drain(..) {
                            let _ = reply.send(res.clone());
                        }
                    }
                    latest_shm = Some(snap);
                }
            }
        } else {
            if cap_res.is_ok() && ever_got_frame {
                waiting_commit = true;
            }
            if !pending_screenshot_replies.is_empty()
                && let Some(ref shm) = latest_shm
            {
                let res = encode_shm_to_png(shm)
                    .map(|png| (png, None))
                    .map_err(|e| format!("SHM screenshot encode failed: {e}"));
                for reply in pending_screenshot_replies.drain(..) {
                    let _ = reply.send(res.clone());
                }
            }
        }

        let diag_opt = comp.inspect_state().ok();
        let should_expire = {
            let mut st = shared.lock().unwrap();
            poll_child_status(&mut child, &mut st.process);
            let elapsed_ms = st.created_at.elapsed().as_millis() as u64;
            st.timings.elapsed_ms = elapsed_ms;
            if let Some(ref d) = diag_opt {
                if d.connected_clients_total > 0 && st.timings.time_to_first_client_ms.is_none() {
                    st.timings.time_to_first_client_ms = Some(elapsed_ms);
                }
                if !d.windows.is_empty() && st.timings.time_to_first_window_ms.is_none() {
                    st.timings.time_to_first_window_ms = Some(elapsed_ms);
                }
                if d.total_commits > 0 && st.timings.time_to_first_frame_ms.is_none() {
                    st.timings.time_to_first_frame_ms = Some(elapsed_ms);
                }
                let cur_commits = d.total_commits;
                window_commits = window_commits.saturating_add(cur_commits.saturating_sub(last_total_commits));
                last_total_commits = cur_commits;
                st.stream_fidelity.last_total_commits = cur_commits;
                st.stream_fidelity.last_dmabuf_commits = d.total_dmabuf_commits;
                st.stream_fidelity.last_shm_commits = d.total_shm_commits;
            }
            let dt = fps_window.elapsed();
            if dt >= Duration::from_millis(500) {
                let secs = dt.as_secs_f64().max(0.001);
                st.stream_fidelity.source_fps = window_commits as f64 / secs;
                st.stream_fidelity.capture_fps = window_captures as f64 / secs;
                st.stream_fidelity.ticks = ticks;
                st.stream_fidelity.captures = captures;
                st.stream_fidelity.wait_timeouts = wait_timeouts;
                st.stream_fidelity.wait_us = wait_us;
                st.stream_fidelity.cap_us = cap_us;
                fps_window = Instant::now();
                window_commits = 0;
                window_captures = 0;
            }
            st.last_activity.elapsed() >= Duration::from_secs(st.ttl_secs)
        };

        if !pending_screenshot_replies.is_empty() && diag_opt.as_ref().is_none_or(|d| d.total_commits == 0) {
            for reply in pending_screenshot_replies.drain(..) {
                let _ = reply.send(Err("no frame has been committed by the app yet".into()));
            }
        }

        if should_expire {
            debug!(session_id = %session_id, "debug session TTL expired; shutting down");
            break;
        }
    }

    for reply in pending_screenshot_replies.drain(..) {
        let _ = reply.send(Err("debug session stopped".into()));
    }
    terminate_process_group(&mut child);
    if let Ok(mut st) = shared.lock() {
        st.active = false;
        poll_child_status(&mut child, &mut st.process);
    }
}

/* ---- Screenshot Encoding (SHM & DMA-BUF) ---- */

fn capture_dmabuf_png(frame: &CapturedFrame, engine_cfg: &DebugEngineConfig) -> Result<Vec<u8>> {
    let desc = frame
        .as_dmabuf_descriptor()
        .ok_or_else(|| anyhow!("expected DMA-BUF frame"))?;
    if !is_executable_available("ffmpeg") {
        bail!("`ffmpeg` is required for DMA-BUF screenshot decoding");
    }

    let (enc_w, enc_h) = scale_even_fit(desc.width, desc.height, SCREENSHOT_MAX_WIDTH);
    let pipeline = engine_cfg.resolved_pipeline()?;
    let mut enc = VideoEncoder::new(EncoderConfig {
        backend: EncoderBackend::Vulkan,
        pipeline: pipeline.clone(),
        width: enc_w,
        height: enc_h,
        fps_num: 30,
        fps_den: 1,
        bitrate_kbps: 15_000,
        codec: VideoCodec::Hevc,
        pixel_format: PixelFormat::Nv12FullBt601,
    })
    .or_else(|_| {
        VideoEncoder::new(EncoderConfig {
            backend: EncoderBackend::Vaapi,
            pipeline,
            width: enc_w,
            height: enc_h,
            fps_num: 30,
            fps_den: 1,
            bitrate_kbps: 15_000,
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12FullBt601,
        })
    })
    .context("failed initializing hardware encoder for DMA-BUF screenshot")?;

    let pkt = enc
        .encode_dmabuf(0, &desc, frame.committed_us(), true)?
        .ok_or_else(|| anyhow!("encoder returned no packet for DMA-BUF screenshot"))?;

    let mut child = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "hevc",
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed spawning ffmpeg for DMA-BUF PNG decode")?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&pkt.data);
    }
    let out = child.wait_with_output()?;
    if !out.status.success() || out.stdout.len() < 64 {
        bail!(
            "ffmpeg failed decoding DMA-BUF keyframe to PNG: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

fn scale_even_fit(w: u32, h: u32, max_w: u32) -> (u32, u32) {
    let w = w.max(64);
    let h = h.max(64);
    if w <= max_w {
        return ((w / 2) * 2, (h / 2) * 2);
    }
    let scale = max_w as f64 / w as f64;
    let nw = ((w as f64 * scale).round() as u32 / 2).max(32) * 2;
    let nh = ((h as f64 * scale).round() as u32 / 2).max(32) * 2;
    (nw, nh)
}

fn encode_shm_to_png(shm: &StoredShmSnapshot) -> Result<Vec<u8>> {
    let src_w = shm.width as usize;
    let src_h = shm.height as usize;
    let stride = shm.stride as usize;
    if src_w == 0 || src_h == 0 || stride < src_w * 4 || shm.pixels.len() < stride * src_h {
        bail!("invalid SHM buffer dimensions");
    }

    let is_bgr = matches!(
        shm.drm_fourcc.to_le_bytes(),
        [b'X', b'R', b'2', b'4'] | [b'A', b'R', b'2', b'4']
    );

    let (dst_w, dst_h) = scale_even_fit(shm.width, shm.height, SCREENSHOT_MAX_WIDTH);
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    let mut rgb = Vec::with_capacity(dw * dh * 3);
    for y in 0..dh {
        let sy = (y * src_h) / dh;
        let row_off = sy * stride;
        for x in 0..dw {
            let sx = (x * src_w) / dw;
            let px = row_off + sx * 4;
            if is_bgr {
                rgb.push(shm.pixels[px + 2]);
                rgb.push(shm.pixels[px + 1]);
                rgb.push(shm.pixels[px]);
            } else {
                rgb.push(shm.pixels[px]);
                rgb.push(shm.pixels[px + 1]);
                rgb.push(shm.pixels[px + 2]);
            }
        }
    }

    // Prefer ffmpeg for compact zlib-compressed PNG if installed; fall back to pure-Rust PNG!
    if is_executable_available("ffmpeg")
        && let Ok(mut child) = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-s",
                &format!("{dw}x{dh}"),
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&rgb);
        }
        if let Ok(out) = child.wait_with_output()
            && out.status.success()
            && out.stdout.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10])
        {
            return Ok(out.stdout);
        }
    }

    Ok(encode_rgb24_png_uncompressed(dst_w, dst_h, &rgb))
}

fn encode_rgb24_png_uncompressed(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let row_bytes = (width as usize) * 3;
    let mut raw = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for y in 0..(height as usize) {
        raw.push(0); // filter type 0 (None)
        let start = y * row_bytes;
        raw.extend_from_slice(&rgb[start..start + row_bytes]);
    }

    // Build zlib stream using stored deflate blocks (max 65535 bytes per block).
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut offset = 0usize;
    while offset < raw.len() {
        let remaining = raw.len() - offset;
        let chunk_len = remaining.min(65535);
        let is_final = offset + chunk_len >= raw.len();
        zlib.push(if is_final { 1 } else { 0 });
        let len16 = chunk_len as u16;
        let nlen16 = !len16;
        zlib.extend_from_slice(&len16.to_le_bytes());
        zlib.extend_from_slice(&nlen16.to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    let adler = adler32(&raw);
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(2); // RGB
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = crc32_png(chunk_type, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + b as u32) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

fn crc32_png(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in chunk_type.iter().chain(data.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/* ---- Input Keycode & Coordinate Helpers ---- */

fn normalize_coords(x: i32, y: i32, out_w: u32, out_h: u32) -> (u16, u16) {
    let max_x = out_w.saturating_sub(1).max(1) as f64;
    let max_y = out_h.saturating_sub(1).max(1) as f64;
    let xn = ((x.clamp(0, out_w as i32) as f64 / max_x) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as u16;
    let yn = ((y.clamp(0, out_h as i32) as f64 / max_y) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as u16;
    (xn, yn)
}

pub fn resolve_evdev_key(key: &str) -> Result<u16> {
    let trimmed = key.trim();
    if let Ok(code) = trimmed.parse::<u16>() {
        return Ok(code);
    }
    let lower = trimmed.to_ascii_lowercase();
    let code = match lower.as_str() {
        "esc" | "escape" => 1,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "0" => 11,
        "minus" | "-" => 12,
        "equal" | "=" => 13,
        "backspace" => 14,
        "tab" => 15,
        "q" => 16,
        "w" => 17,
        "e" => 18,
        "r" => 19,
        "t" => 20,
        "y" => 21,
        "u" => 22,
        "i" => 23,
        "o" => 24,
        "p" => 25,
        "[" | "leftbrace" => 26,
        "]" | "rightbrace" => 27,
        "enter" | "return" => 28,
        "ctrl" | "lctrl" | "leftctrl" | "control" => 29,
        "a" => 30,
        "s" => 31,
        "d" => 32,
        "f" => 33,
        "g" => 34,
        "h" => 35,
        "j" => 36,
        "k" => 37,
        "l" => 38,
        ";" | "semicolon" => 39,
        "'" | "apostrophe" => 40,
        "`" | "grave" => 41,
        "shift" | "lshift" | "leftshift" => 42,
        "\\" | "backslash" => 43,
        "z" => 44,
        "x" => 45,
        "c" => 46,
        "v" => 47,
        "b" => 48,
        "n" => 49,
        "m" => 50,
        "," | "comma" => 51,
        "." | "dot" | "period" => 52,
        "/" | "slash" => 53,
        "rshift" | "rightshift" => 54,
        "alt" | "lalt" | "leftalt" => 56,
        "space" | " " => 57,
        "capslock" => 58,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "rctrl" | "rightctrl" => 97,
        "ralt" | "rightalt" => 100,
        "home" => 102,
        "up" => 103,
        "pageup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" => 109,
        "insert" => 110,
        "delete" | "del" => 111,
        "super" | "meta" | "win" | "leftmeta" => 125,
        _ => bail!("unknown key `{key}` (provide a standard key name like `enter`, `escape`, `a`, `f1`, `up` or numeric Linux evdev keycode)"),
    };
    Ok(code)
}

fn char_to_evdev(c: char) -> Option<(u16, bool)> {
    let pair = match c {
        'a'..='z' => (resolve_evdev_key(&c.to_string()).ok()?, false),
        'A'..='Z' => (resolve_evdev_key(&c.to_ascii_lowercase().to_string()).ok()?, true),
        '0'..='9' => (resolve_evdev_key(&c.to_string()).ok()?, false),
        ' ' => (57, false),
        '\n' | '\r' => (28, false),
        '\t' => (15, false),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        '\\' => (43, false),
        '|' => (43, true),
        '!' => (2, true),
        '@' => (3, true),
        '#' => (4, true),
        '$' => (5, true),
        '%' => (6, true),
        '^' => (7, true),
        '&' => (8, true),
        '*' => (9, true),
        '(' => (10, true),
        ')' => (11, true),
        '`' => (41, false),
        '~' => (41, true),
        _ => return None,
    };
    Some(pair)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncompressed_png_has_valid_header_and_chunks() {
        let rgb = vec![255u8, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let png = encode_rgb24_png_uncompressed(2, 2, &rgb);
        assert!(png.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
        assert!(png.windows(4).any(|w| w == b"IHDR"));
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert!(png.windows(4).any(|w| w == b"IEND"));
    }

    #[test]
    fn resolves_evdev_keys_and_ascii_chars() {
        assert_eq!(resolve_evdev_key("enter").unwrap(), 28);
        assert_eq!(resolve_evdev_key("Escape").unwrap(), 1);
        assert_eq!(resolve_evdev_key("28").unwrap(), 28);
        assert_eq!(char_to_evdev('A'), Some((30, true)));
        assert_eq!(char_to_evdev('a'), Some((30, false)));
    }
}
