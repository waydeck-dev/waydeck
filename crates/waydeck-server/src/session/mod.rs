use std::collections::VecDeque;
use std::net::SocketAddr;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use tracing::{debug, info, warn};
use waydeck_compat_moonlight::{MoonlightAppEntry, MoonlightConfig, MoonlightPorts};
use waydeck_proto::{
    AppLifecycleState, AppStatus, HdrMetadata, InputEvent, PixelFormat, ServerCapabilities,
    ServerTelemetry, VideoCodec,
};
use waydeck_sync::{
    AdaptiveLinkConfig, AdaptiveLinkController, FramePacer, PacingMode, PllConfig, PllState,
    RateControlStrategy, now_us,
};

use crate::apps::{
    AppCatalog, AppManager, SessionLaunchContext, is_executable_available, render_app_box_art,
};
use crate::plugins::PluginCatalog;

use crate::audio::{
    AudioPipeline, AudioSourceMode, enforce_isolated_audio_sink, wait_for_pulse_sink,
};
use crate::capture::{
    DesktopCaptureConfig, DesktopCaptureHandle, default_desktop_config_dir,
};
use crate::compositor::{CapturedFrame, CompositorConfig, HeadlessCompositorHandle};
use crate::encode::{EncodedVideoFrame, EncoderBackend, EncoderConfig, VideoEncoder};
use waydeck_gpu::{GpuConfig, discover_devices, resolve_gpu};
use crate::input::{InputManager, InputManagerConfig};
use crate::mcp::debug_session::DebugEngineConfig;
use crate::mcp::{McpPersistedConfig, default_mcp_config_path};
use crate::osd::{NetQuality, OsdAction, OsdHandle, OsdStats};
use crate::transport::{
    DiscoveryHandle, DiscoveryInfo, MoonlightTransport, NativeUdpConfig, NativeUdpTransport,
    SessionConfig, SessionTransport, TransportEvent,
};
use crate::web::{
    ActiveGpuInfo, ActiveSessionInfo, TuningConfig, TuningConfigPatch, WebCommand, WebMcpConfig,
    WebSnapshot, WebUiServer,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// Moonlight / GameStream compatible host transport (primary client: original Moonlight).
    Moonlight,
    /// Waydeck native UDP transport (with Virtual VSync PLL & 5-stage telemetry).
    Native,
}

impl TransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Moonlight => "moonlight",
            Self::Native => "native",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerMode {
    /// Milestone 1 PoC: GPU Compute zero-copy dynamic test pattern -> hardware encode -> UDP + PLL.
    TestPattern,
    /// Milestone 2 Full Server: Smithay headless Wayland + XWayland Direct Scanout -> GPU Compute -> hardware encode.
    Compositor,
    /// Standalone desktop app: capture the host's current desktop via xdg-desktop-portal
    /// ScreenCast + PipeWire and stream it to Moonlight clients (Sunshine-style).
    Desktop,
}

impl ServerMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TestPattern => "test-pattern",
            Self::Compositor => "compositor",
            Self::Desktop => "desktop",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResolutionPreset {
    /// Keep the client's negotiated native resolution unchanged (e.g. MacBook 2560x1664, iPhone 2556x1179).
    #[default]
    Native,
    /// Scale short edge to 1080px while preserving the client's exact negotiated aspect ratio.
    P1080,
    /// Scale short edge to 860px while preserving the client's exact negotiated aspect ratio.
    P860,
    /// Scale short edge to 720px while preserving the client's exact negotiated aspect ratio.
    P720,
}

impl ResolutionPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::P1080 => "1080p",
            Self::P860 => "860p",
            Self::P720 => "720p",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "native" | "original" | "auto" => Some(Self::Native),
            "1080p" | "1080" | "fhd" => Some(Self::P1080),
            "860p" | "860" => Some(Self::P860),
            "720p" | "720" | "hd" => Some(Self::P720),
            _ => None,
        }
    }

    pub fn target_short_edge(self) -> Option<u32> {
        match self {
            Self::Native => None,
            Self::P1080 => Some(1080),
            Self::P860 => Some(860),
            Self::P720 => Some(720),
        }
    }

    /// Computes effective `(width, height)` by scaling the client's negotiated resolution
    /// down to `target_short_edge` while preserving its exact aspect ratio (zero black bars)
    /// and aligning dimensions to multiples of 4 for NV12/P010 hardware encoders.
    /// Never upscales above the client's negotiated resolution.
    pub fn resolve(self, negotiated_w: u32, negotiated_h: u32) -> (u32, u32) {
        let w = negotiated_w.max(64);
        let h = negotiated_h.max(64);
        let Some(target) = self.target_short_edge() else {
            return (w, h);
        };
        let short_edge = w.min(h);
        if short_edge <= target {
            return (w, h);
        }
        let scale = target as f64 / short_edge as f64;
        let align4 = |v: f64| -> u32 { (((v / 4.0).round() as u32) * 4).max(64) };
        if w >= h {
            (align4(w as f64 * scale), align4(target as f64))
        } else {
            (align4(target as f64), align4(h as f64 * scale))
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServerRuntimeConfig {
    pub mode: ServerMode,
    pub transport: TransportKind,
    pub bind_addr: SocketAddr,
    pub discovery_addr: Option<SocketAddr>,
    pub moonlight_http_port: u16,
    pub moonlight_state_dir: Option<PathBuf>,
    pub moonlight_enable_mdns: bool,
    pub moonlight_auto_pin: Option<String>,
    pub moonlight_pacing_fraction: f64,
    pub moonlight_max_pacing_us: u64,
    pub web_bind_addr: Option<SocketAddr>,
    pub mcp_enabled: bool,
    pub mcp_token: Option<String>,
    /// Desired GPU / encoder backend selection (persisted in `gpu.toml`, overridable by CLI).
    /// Resolved once at server startup into a concrete device + backend.
    pub gpu_config: GpuConfig,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub codec: VideoCodec,
    pub pixel_format: PixelFormat,
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub rate_control_strategy: RateControlStrategy,
    pub resolution_preset: ResolutionPreset,
    pub base_fec_m: u16,
    pub audio_mode: AudioSourceMode,
    pub audio_sink_name: String,
    pub audio_bitrate_bps: u32,
    pub input_cfg: InputManagerConfig,
    pub wayland_socket: Option<String>,
    pub enable_xwayland: bool,
    pub apps_config: Option<PathBuf>,
    /// Config directory for the desktop app (portal restore token); defaults to
    /// `~/.config/waydeck-desktop`.
    pub desktop_config_dir: Option<PathBuf>,
    pub exec_command: Option<String>,
    pub lock_server_resolution: bool,
    pub force_fixed_pacing: bool,
    pub macos_keymap: bool,
    pub session_timeout_secs: u64,
    pub max_frames: Option<u64>,
    /// Enable the server-composited stream OSD (floating toolbar + virtual keyboard).
    pub osd_enabled: bool,
}

fn host_name() -> String {
    let mut buf = [0u8; 128];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        "waydeck-host".into()
    }
}

fn stable_moonlight_app_id(id: &str, box_art_png: Option<&[u8]>) -> u32 {
    // Deterministic 31-bit positive FNV-1a hash over app ID AND rendered cover PNG bytes.
    // Adding/removing/reordering other apps never shifts IDs, while changing an app's title,
    // description, or cover art automatically rotates its ID so Moonlight clients (desktop,
    // iOS, macOS, Android) immediately invalidate their permanent box-art cache and pull the
    // new `/appasset`.
    let mut h: u32 = 2166136261;
    for b in id.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    if let Some(png) = box_art_png {
        h ^= 0xff;
        h = h.wrapping_mul(16777619);
        for &b in png {
            h ^= b as u32;
            h = h.wrapping_mul(16777619);
        }
    }
    let masked = h & 0x7fff_ffff;
    if masked == 0 { 1 } else { masked }
}

fn build_server_capabilities(
    cfg: &ServerRuntimeConfig,
    encoder_backend: EncoderBackend,
    has_intra_refresh: bool,
) -> ServerCapabilities {
    let mut caps = ServerCapabilities::VSYNC_PLL
        | ServerCapabilities::FIVE_STAGE_TELEMETRY
        | ServerCapabilities::DYNAMIC_BITRATE
        | ServerCapabilities::ADAPTIVE_FEC;

    if has_intra_refresh {
        caps |= ServerCapabilities::INTRA_REFRESH;
    }
    if cfg.audio_mode != AudioSourceMode::Disabled {
        caps |= ServerCapabilities::AUDIO_OPUS;
    }
    if cfg.input_cfg.enable_uinput_gamepad {
        caps |= ServerCapabilities::RUMBLE_FEEDBACK;
    }
    match encoder_backend {
        EncoderBackend::Vulkan => caps |= ServerCapabilities::HEVC_VULKAN,
        EncoderBackend::Vaapi => caps |= ServerCapabilities::HEVC_VAAPI,
        // NVENC / QSV are reserved in the abstraction and never resolved as active backends.
        EncoderBackend::Nvenc | EncoderBackend::Qsv => {}
    }
    if cfg.mode == ServerMode::Compositor {
        caps |= ServerCapabilities::DIRECT_SCANOUT;
    }
    caps
}

fn spawn_child_app(
    cmd_str: &str,
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
    pipewire_sink: Option<&str>,
) -> Result<Child> {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(cmd_str);
    if let Some(wd) = wayland_display {
        cmd.env("WAYLAND_DISPLAY", wd);
    }
    if let Some(xd) = x11_display {
        cmd.env("DISPLAY", xd);
    } else {
        // Avoid accidentally popping up X11 apps onto the host desktop!
        cmd.env_remove("DISPLAY");
    }
    if let Some(sink) = pipewire_sink {
        cmd.env("PULSE_SINK", sink);
        cmd.env("PIPEWIRE_NODE", sink);
    }
    info!(
        cmd = cmd_str,
        wayland_display = wayland_display.unwrap_or(""),
        x11_display = x11_display.unwrap_or(""),
        pipewire_sink = pipewire_sink.unwrap_or(""),
        "launching isolated session application"
    );
    // Put the launched app in its own process group so clean server shutdown tears down
    // both `/bin/sh` and any grandchild game process without leaving orphans.
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    cmd.spawn()
        .with_context(|| format!("failed spawning session app `{cmd_str}`"))
}

fn desktop_moonlight_app() -> MoonlightAppEntry {
    let art = render_app_box_art(
        "desktop",
        "Desktop",
        "Desktop",
        "Stream the current desktop session",
        None,
    );
    MoonlightAppEntry {
        numeric_id: stable_moonlight_app_id("desktop", art.as_deref()),
        id: "desktop".into(),
        title: "Desktop".into(),
        box_art_png: art,
    }
}

fn get_or_create_desktop_capture(
    slot: &mut Option<Arc<DesktopCaptureHandle>>,
    cfg: &ServerRuntimeConfig,
    pipeline: &waydeck_gpu::PipelineGpu,
) -> Arc<DesktopCaptureHandle> {
    if let Some(existing) = slot {
        existing.retry_if_needed();
        return Arc::clone(existing);
    }
    let handle = Arc::new(DesktopCaptureHandle::new(DesktopCaptureConfig {
        config_dir: cfg
            .desktop_config_dir
            .clone()
            .unwrap_or_else(default_desktop_config_dir),
        pipeline: pipeline.clone(),
    }));
    handle.spawn_start();
    *slot = Some(Arc::clone(&handle));
    handle
}

/// Starts the persistent isolated PipeWire virtual sink used by compositor mode.
fn start_isolated_audio_sink(
    cfg: &ServerRuntimeConfig,
    transport: Arc<dyn SessionTransport>,
) -> Option<AudioPipeline> {
    if cfg.audio_mode != AudioSourceMode::PipeWire {
        return None;
    }
    match AudioPipeline::start(
        AudioSourceMode::PipeWire,
        &cfg.audio_sink_name,
        0,
        waydeck_proto::AudioFrameDuration::Ms5,
        cfg.audio_bitrate_bps,
        transport,
    ) {
        Ok(pipe) => {
            let _ = wait_for_pulse_sink(&cfg.audio_sink_name, Duration::from_millis(600));
            Some(pipe)
        }
        Err(e) => {
            warn!(error = %e, "failed starting persistent PipeWire virtual sink");
            None
        }
    }
}

/// After a desktop-app session ends in compositor mode, restore the persistent virtual sink
/// so subsequently launched games keep their isolated audio route.
fn restore_compositor_audio_sink(
    cfg: &ServerRuntimeConfig,
    transport: Arc<dyn SessionTransport>,
    pipeline: &mut Option<AudioPipeline>,
) {
    if cfg.mode != ServerMode::Compositor || cfg.audio_mode != AudioSourceMode::PipeWire {
        return;
    }
    if pipeline.as_ref().and_then(|p| p.sink_name()).is_some() {
        return;
    }
    *pipeline = start_isolated_audio_sink(cfg, transport);
}

pub fn run_server(mut cfg: ServerRuntimeConfig, running: Arc<AtomicBool>) -> Result<()> {
    if cfg.mode == ServerMode::Desktop {
        // Desktop streaming injects into the real graphical session via /dev/uinput:
        // keyboard/relative mouse + an absolute pointer for Moonlight's desktop mouse mode.
        cfg.input_cfg.enable_uinput_kbm = true;
        cfg.input_cfg.enable_uinput_abs_pointer = true;
    }
    let gpu_devices = discover_devices();
    let resolved_gpu = resolve_gpu(&gpu_devices, &cfg.gpu_config)
        .context("failed resolving GPU/encoder selection")?;
    // Single-GPU architecture constraint: resolve one (device, DRM node, Vulkan index)
    // tuple up front and feed it to every stage (compositor, XWayland, desktop capture,
    // encoder). No downstream stage is allowed to re-select or auto-fallback to a GPU.
    let pipeline_gpu = resolved_gpu
        .pipeline_gpu()
        .context("selected GPU cannot drive Waydeck's single-GPU pipeline")?;
    let encoder_backend = resolved_gpu.backend;
    let gpu_name = resolved_gpu.gpu_name().to_owned();
    let has_ir = resolved_gpu
        .backend_cap()
        .map(|c| c.features.iter().any(|f| f == "intra_refresh"))
        .unwrap_or(false);
    let srv_caps = build_server_capabilities(&cfg, encoder_backend, has_ir);
    let enc_label_init = resolved_gpu.default_encoder_name();
    let active_gpu_info = ActiveGpuInfo::from_resolved(&resolved_gpu);
    info!(
        gpu = %gpu_name,
        gpu_id = %pipeline_gpu.device_id,
        backend = %encoder_backend.as_str(),
        encoder = %resolved_gpu.default_encoder_name(),
        drm_device = %pipeline_gpu.drm_node,
        vulkan_device_index = pipeline_gpu.vulkan_device_index,
        state = if cfg.gpu_config.device == "auto" { "auto" } else { cfg.gpu_config.device.as_str() },
        "resolved single GPU and hardware encoder pipeline (no cross-GPU copies)"
    );

    // Optional headless Smithay Wayland + XWayland compositor.
    let compositor = if cfg.mode == ServerMode::Compositor {
        let comp = HeadlessCompositorHandle::start(CompositorConfig {
            socket_name: cfg.wayland_socket.clone(),
            pipeline: pipeline_gpu.clone(),
            width: cfg.width,
            height: cfg.height,
            fps_num: cfg.fps_num,
            fps_den: cfg.fps_den,
            enable_xwayland: cfg.enable_xwayland,
            enable_osd: cfg.osd_enabled,
            disable_syncobj: false,
        })?;
        Some(Arc::new(comp))
    } else {
        None
    };

    let osd: Option<OsdHandle> = compositor.as_ref().and_then(|c| c.osd());

    // Standalone desktop mode (or the built-in Desktop app in compositor mode): capture the
    // host's real Wayland session via portal + PipeWire. In compositor mode the handle is
    // created lazily when the Moonlight client launches the "Desktop" app.
    let mut desktop_capture: Option<Arc<DesktopCaptureHandle>> = if cfg.mode == ServerMode::Desktop {
        let handle = get_or_create_desktop_capture(&mut None, &cfg, &pipeline_gpu);
        Some(handle)
    } else {
        None
    };

    let catalog = AppCatalog::load(cfg.apps_config.as_deref())?;
    let plugins = PluginCatalog::load();
    let mut app_manager = AppManager::new(catalog, plugins);
    info!(
        apps = app_manager.catalog().entries().len(),
        plugins = app_manager.plugins().plugins().len(),
        "loaded Waydeck headless app catalog and plugin catalog"
    );

    let (transport_dyn, discovery, moonlight_arc): (
        Arc<dyn SessionTransport>,
        Option<DiscoveryHandle>,
        Option<Arc<waydeck_compat_moonlight::MoonlightServer>>,
    ) = match cfg.transport {
        TransportKind::Moonlight => {
            let ml_apps = build_moonlight_apps(cfg.mode, &app_manager);
            info!(
                count = ml_apps.len(),
                apps = ?ml_apps.iter().map(|a| format!("{}({})", a.title, a.numeric_id)).collect::<Vec<_>>(),
                "published Moonlight app list (stable hashed IDs, filtered to installed executables & ready plugins)"
            );

            let ml_transport = Arc::new(MoonlightTransport::start(
                MoonlightConfig {
                    bind_ip: cfg.bind_addr.ip(),
                    ports: MoonlightPorts::from_http_port(cfg.moonlight_http_port),
                    hostname: host_name(),
                    state_dir: cfg.moonlight_state_dir.clone(),
                    default_width: cfg.width,
                    default_height: cfg.height,
                    default_fps: cfg.fps_num / cfg.fps_den.max(1),
                    default_bitrate_kbps: cfg.bitrate_kbps,
                    apps: ml_apps,
                    enable_mdns: cfg.moonlight_enable_mdns,
                    enable_builtin_pin_admin: cfg.web_bind_addr.is_none(),
                    auto_pin: cfg.moonlight_auto_pin.clone(),
                    pacing_fraction: cfg.moonlight_pacing_fraction,
                    max_pacing_us: cfg.moonlight_max_pacing_us,
                },
                srv_caps,
            )?);
            let ml_arc = ml_transport.server_arc();
            (
                ml_transport as Arc<dyn SessionTransport>,
                None,
                Some(ml_arc),
            )
        }
        TransportKind::Native => {
            let udp = Arc::new(NativeUdpTransport::bind(NativeUdpConfig {
                bind_addr: cfg.bind_addr,
                default_width: cfg.width,
                default_height: cfg.height,
                default_fps_num: cfg.fps_num,
                default_fps_den: cfg.fps_den,
                default_bitrate_kbps: cfg.bitrate_kbps,
                max_bitrate_kbps: cfg.max_bitrate_kbps,
                server_capabilities: srv_caps,
                session_timeout: Duration::from_secs(cfg.session_timeout_secs),
                lock_server_resolution: cfg.lock_server_resolution,
            })?);
            let disc = if let Some(disc_addr) = cfg.discovery_addr {
                let stream_port = udp.local_addr()?.port();
                match DiscoveryHandle::spawn(
                    disc_addr,
                    DiscoveryInfo {
                        stream_port,
                        hostname: host_name(),
                        gpu_name: gpu_name.clone(),
                        encoder_name: enc_label_init.clone(),
                        mode: cfg.mode.as_str().into(),
                        capabilities: srv_caps,
                    },
                ) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        warn!(error = %e, %disc_addr, "discovery responder disabled");
                        None
                    }
                }
            } else {
                None
            };
            (udp as Arc<dyn SessionTransport>, disc, None)
        }
    };

    let web_ui = if let Some(web_addr) = cfg.web_bind_addr {
        let initial_snap = WebSnapshot {
            hostname: host_name(),
            mode: cfg.mode.as_str().into(),
            transport: cfg.transport.as_str().into(),
            gpu_name: gpu_name.clone(),
            encoder_name: enc_label_init.clone(),
            active_gpu: Some(active_gpu_info),
            wayland_display: compositor.as_ref().map(|c| c.wayland_display().to_owned()),
            web_port: web_addr.port(),
            active_session: None,
            active_app_id: None,
            frames_sent: 0,
            idr_count: 0,
            fps: 0.0,
            compute_us: 0,
            encode_us: 0,
            bitrate_kbps: 0,
            fec_m: cfg.base_fec_m,
            active_fec_pct: 20,
            config: TuningConfig {
                bitrate_kbps: cfg.bitrate_kbps,
                max_bitrate_kbps: cfg.max_bitrate_kbps,
                rate_control_strategy: cfg.rate_control_strategy.as_str().to_owned(),
                resolution_preset: cfg.resolution_preset.as_str().to_owned(),
                pacing_fraction: cfg.moonlight_pacing_fraction,
                max_pacing_us: cfg.moonlight_max_pacing_us,
                fec_percentage: 20,
                min_required_fec_packets: 2,
                default_width: cfg.width,
                default_height: cfg.height,
                default_fps: cfg.fps_num / cfg.fps_den.max(1),
                force_fixed_pacing: cfg.force_fixed_pacing,
                macos_keymap: cfg.macos_keymap,
            },
            history: std::collections::VecDeque::new(),
        };
        let mcp_config_path = default_mcp_config_path();
        let mcp_cfg = if mcp_config_path.exists() {
            let persisted = McpPersistedConfig::load(Some(&mcp_config_path));
            // Persisted MCP debug settings may come from an older mcp.toml without a
            // Vulkan index; normalize them into one GPU pair and reject cross-GPU mixes,
            // falling back to the active single-GPU pipeline if invalid.
            let debug_cfg = match waydeck_gpu::resolve_pipeline_pair(
                &persisted.drm_device,
                persisted.vulkan_device_index,
            ) {
                Ok(pair) => DebugEngineConfig::from_pipeline(
                    pair,
                    persisted.default_enable_xwayland,
                    persisted.disable_syncobj,
                ),
                Err(e) => {
                    warn!(
                        error = %e,
                        drm_device = %persisted.drm_device,
                        vulkan_device_index = ?persisted.vulkan_device_index,
                        "MCP debug GPU pair is invalid for the single-GPU pipeline; falling back to active pipeline GPU"
                    );
                    DebugEngineConfig::from_pipeline(
                        pipeline_gpu.clone(),
                        persisted.default_enable_xwayland,
                        persisted.disable_syncobj,
                    )
                }
            };
            WebMcpConfig {
                enabled: cfg.mcp_enabled && persisted.enabled,
                auth_token: cfg.mcp_token.clone().or(persisted.auth_token.clone()),
                debug_cfg,
                config_path: Some(mcp_config_path),
            }
        } else {
            WebMcpConfig {
                enabled: cfg.mcp_enabled,
                auth_token: cfg.mcp_token.clone(),
                debug_cfg: DebugEngineConfig::from_pipeline(
                    pipeline_gpu.clone(),
                    cfg.enable_xwayland,
                    false,
                ),
                config_path: Some(mcp_config_path),
            }
        };
        match WebUiServer::start(
            web_addr,
            initial_snap,
            app_manager.catalog().clone(),
            app_manager.plugins().clone(),
            moonlight_arc.clone(),
            mcp_cfg,
        ) {
            Ok(w) => Some(w),
            Err(e) => {
                warn!(error = %e, %web_addr, "failed starting Waydeck Web UI");
                None
            }
        }
    } else {
        None
    };

    // Dedicated ultra-low-latency input pump thread (decoupled from video encode & frame pacing!).
    // When the built-in Desktop app is streaming (compositor mode) or in standalone desktop mode,
    // KBM events must be injected into the real host session via /dev/uinput instead of the
    // headless compositor's wl_seat.
    let desktop_input_active = Arc::new(AtomicBool::new(false));
    let input_desktop_flag = Arc::clone(&desktop_input_active);
    let macos_keymap_active = Arc::new(AtomicBool::new(cfg.macos_keymap));
    let input_macos_flag = Arc::clone(&macos_keymap_active);
    let input_rx = transport_dyn.input_receiver();
    let input_running = Arc::clone(&running);
    let input_comp = compositor.clone();
    let input_cfg = cfg.input_cfg;
    let input_transport = transport_dyn.clone();
    let input_thread = thread::Builder::new()
        .name("waydeck-input".into())
        .spawn(move || {
            let mut mgr = InputManager::new(input_cfg, Some(input_transport));
            let mut desktop_kbm: Option<InputManager> = None;
            let mut was_desktop = false;
            while input_running.load(Ordering::Relaxed) {
                match input_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(batch) => {
                        let desktop = input_desktop_flag.load(Ordering::Relaxed);
                        was_desktop = desktop;
                        for ev in batch {
                            let ev = if input_macos_flag.load(Ordering::Relaxed) {
                                crate::input::remap_macos_key_event(ev)
                            } else {
                                ev
                            };
                            if desktop {
                                match ev {
                                    InputEvent::Gamepad(_) => {
                                        let _ = mgr.handle_event(ev);
                                    }
                                    other => {
                                        if matches!(other, InputEvent::ResetAll) {
                                            let _ = mgr.handle_event(InputEvent::ResetAll);
                                        }
                                        let kbm = desktop_kbm.get_or_insert_with(|| {
                                            InputManager::new(
                                                InputManagerConfig {
                                                    enable_uinput_gamepad: false,
                                                    enable_uinput_kbm: true,
                                                    enable_uinput_abs_pointer: true,
                                                },
                                                None,
                                            )
                                        });
                                        let _ = kbm.handle_event(other);
                                    }
                                }
                            } else {
                                let forward_wayland = mgr.handle_event(ev);
                                if forward_wayland && let Some(ref comp) = input_comp {
                                    comp.inject_input(ev);
                                }
                            }
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                        // Release any keys/buttons still held when a desktop stream ends.
                        if was_desktop && !input_desktop_flag.load(Ordering::Relaxed) {
                            if let Some(ref mut kbm) = desktop_kbm {
                                let _ = kbm.handle_event(InputEvent::ResetAll);
                            }
                            was_desktop = false;
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
            }
            if let Some(ref mut kbm) = desktop_kbm {
                let _ = kbm.handle_event(InputEvent::ResetAll);
            }
            debug!(
                events = mgr.total_events_processed(),
                "input pump thread stopped"
            );
        })
        .context("failed to spawn input pump thread")?;

    // If `--exec` was provided in compositor mode, start it immediately if requested,
    // or wait briefly for XWayland ready so DISPLAY is populated too.
    let mut child_app: Option<Child> = None;
    if let (Some(cmd_str), Some(comp)) = (cfg.exec_command.as_deref(), compositor.as_ref()) {
        if cfg.enable_xwayland {
            for _ in 0..20 {
                if comp.x11_display().is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
        let sink_env =
            (cfg.audio_mode == AudioSourceMode::PipeWire).then_some(cfg.audio_sink_name.as_str());
        match spawn_child_app(
            cmd_str,
            Some(comp.wayland_display()),
            comp.x11_display().as_deref(),
            sink_env,
        ) {
            Ok(child) => child_app = Some(child),
            Err(e) => warn!(error = %e, "failed to start --exec application"),
        }
    }

    info!(
        mode = cfg.mode.as_str(),
        transport = cfg.transport.as_str(),
        gpu = %gpu_name,
        endpoint = %transport_dyn.local_endpoint_label(),
        wayland_display = compositor.as_ref().map(|c| c.wayland_display()).unwrap_or("none"),
        "Waydeck server ready and waiting for client connection"
    );

    let mut active_session: Option<SessionConfig> = None;
    let mut encoder: Option<VideoEncoder> = None;
    let mut active_resolution_preset = cfg.resolution_preset;
    // Actual virtual wl_output / game render resolution. Only changes before a session starts,
    // when a new session starts, or while the server is idle. Mid-stream preset switches must
    // NOT touch this: the game keeps rendering at the session's configured output resolution and
    // only the encoder's scaling target / network bandwidth changes.
    let mut compositor_output_size: (u32, u32) =
        cfg.resolution_preset.resolve(cfg.width, cfg.height);
    // Current encoder target resolution (stream resolution after preset scaling).
    let mut active_stream_size: (u32, u32) = cfg.resolution_preset.resolve(cfg.width, cfg.height);
    // Start PipeWire isolated virtual sink persistently for the server's lifetime so launched
    // games (Lutris/Wine/Proton/Steam) NEVER fail over to the host desktop's speakers on reconnect!
    let mut audio_pipeline: Option<AudioPipeline> = if cfg.audio_mode == AudioSourceMode::PipeWire {
        match AudioPipeline::start(
            AudioSourceMode::PipeWire,
            &cfg.audio_sink_name,
            0,
            waydeck_proto::AudioFrameDuration::Ms5,
            cfg.audio_bitrate_bps,
            transport_dyn.clone(),
        ) {
            Ok(pipe) => {
                let _ = wait_for_pulse_sink(&cfg.audio_sink_name, Duration::from_millis(600));
                Some(pipe)
            }
            Err(e) => {
                warn!(error = %e, "failed starting persistent PipeWire virtual sink");
                None
            }
        }
    } else {
        None
    };

    // Dedicated background thread for audio jail so `pactl` / `/proc` scans NEVER stall 60fps pacing!
    let jail_root_pid = Arc::new(std::sync::atomic::AtomicU32::new(
        child_app.as_ref().map(|c| c.id()).unwrap_or(0),
    ));
    let _audio_jail_thread = if let (Some(comp), Some(sink)) = (
        compositor.as_ref(),
        audio_pipeline.as_ref().and_then(|a| a.sink_name()),
    ) {
        let jail_running = Arc::clone(&running);
        let jail_pid = Arc::clone(&jail_root_pid);
        let jail_sink = sink.to_owned();
        let jail_wl = comp.wayland_display().to_owned();
        thread::Builder::new()
            .name("waydeck-audio-jail".into())
            .spawn(move || {
                while jail_running.load(Ordering::Relaxed) {
                    let pid = jail_pid.load(Ordering::Relaxed);
                    enforce_isolated_audio_sink(&jail_sink, &jail_wl, (pid != 0).then_some(pid));
                    for _ in 0..10 {
                        if !jail_running.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .ok()
    } else {
        None
    };
    let mut pacer = FramePacer::new(
        cfg.fps_num,
        cfg.fps_den,
        PacingMode::FixedPeriod,
        PllConfig::default(),
    );
    let mut link_ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig {
        strategy: cfg.rate_control_strategy,
        initial_bitrate_kbps: cfg.bitrate_kbps,
        max_bitrate_kbps: cfg.max_bitrate_kbps,
        base_fec_m: cfg.base_fec_m,
        ..Default::default()
    });

    let mut frame_id = 0u32;
    let mut total_frames_sent = 0u64;
    let mut total_desktop_frames = 0u64;
    // Built-in "Desktop" app selection: always active in standalone desktop mode, toggled by
    // LaunchApp/StopApp in compositor mode (persists across Moonlight resume/reconnect).
    let mut desktop_app_selected = cfg.mode == ServerMode::Desktop;
    let mut idr_count = 0u32;
    let mut need_idr = true;
    let mut ever_got_wayland_frame = false;
    let mut compositor_waiting_commit = false;
    let mut desktop_waiting_frame = false;
    let mut last_dmabuf_sig: Option<(u32, u32, u32, u64, u32, u32)> = None;
    let mut active_hdr_metadata: Option<HdrMetadata> = None;

    // WAN / low-bitrate adaptive control & IDR storm guard state
    let mut last_idr_sent_us = 0u64;
    let mut last_bitrate_apply_us = 0u64;
    let mut last_applied_bitrate_kbps = cfg.bitrate_kbps;
    let mut session_base_fec_pct: u8 = 20;
    let mut last_applied_fec_pct: u8 = 20;
    let mut last_clean_tick_us = now_us();

    let mut last_telemetry_us = now_us();
    let mut last_log_us = now_us();
    let mut last_log_total_frames = 0u64;
    let mut last_log_total_commits = 0u64;
    let mut stat_wait_us = 0u64;
    let mut stat_cap_us = 0u64;
    let mut stat_enc_call_us = 0u64;
    let mut stat_send_us = 0u64;
    let mut stat_wait_timeouts = 0u32;
    let mut stat_frames = 0u32;
    let mut stat_q_depth_sum = 0u64;
    let mut stat_q_depth_n = 0u64;
    let mut stat_log_latency_sum_us = 0u64;
    let mut stat_log_latency_n = 0u64;
    let mut stat_log_cap_lat_sum_us = 0u64;
    let mut stat_log_cap_lat_n = 0u64;
    let mut window_frames = 0u32;
    let mut last_render_us = 0u32;
    let mut last_encode_us = 0u32;
    let video_tx = AsyncVideoSender::spawn(transport_dyn.clone());

    // OSD live-telemetry accumulators (reset every 250 ms telemetry window).
    let mut last_sent_overlay_rev: u64 = 0;
    // Client-requested total network budget (video + FEC + audio + protocol overhead) and
    // the encoder-side video budget derived from it for the active session.
    let mut active_session_total_cap_kbps: u32 =
        cfg.bitrate_kbps.min(cfg.max_bitrate_kbps).max(500);
    let mut active_session_video_cap_kbps: u32 = active_session_total_cap_kbps;
    let mut session_audio_kbps: u32 = 0;
    let mut session_requested_fec_pct: u8 = 20;
    let mut session_fec_max_pct: u8 = 50;
    let mut stat_window_bytes: u64 = 0;
    let mut stat_window_frames: u64 = 0;
    let mut stat_window_latency_sum_us: u64 = 0;
    let mut stat_window_latency_n: u64 = 0;
    let mut recent_loss: VecDeque<(u64, u32)> = VecDeque::new();
    let mut last_osd_repaint_nudge_us: u64 = 0;

    while running.load(Ordering::Relaxed) {
        let iter_t0 = now_us();
        // 1. Drain control/transport events + Web UI commands.
        let mut pending_events = transport_dyn.poll_events();
        let mut web_cmds: Vec<WebCommand> = web_ui
            .as_ref()
            .map(|wui| wui.poll_commands())
            .unwrap_or_default();
        if let Some(ref osd_handle) = osd {
            for action in osd_handle.lock().unwrap().take_commands() {
                let patch = match action {
                    OsdAction::SetStrategy(strategy) => TuningConfigPatch {
                        rate_control_strategy: Some(strategy.to_owned()),
                        ..Default::default()
                    },
                    OsdAction::SetResolutionPreset(preset) => TuningConfigPatch {
                        resolution_preset: Some(preset.to_owned()),
                        ..Default::default()
                    },
                };
                web_cmds.push(WebCommand::UpdateConfig(patch));
            }
        }
        {
            for cmd in web_cmds {
                match cmd {
                    WebCommand::ForceIdr => {
                        need_idr = true;
                        info!("Web UI forced immediate IDR keyframe");
                    }
                    WebCommand::StopSession => {
                        if let Some(sess) = active_session.take() {
                            info!(
                                session_id = sess.session_id,
                                "Web UI stopped active session"
                            );
                            encoder = None;
                            last_sent_overlay_rev = 0;
                            active_hdr_metadata = None;
                            desktop_input_active.store(false, Ordering::Relaxed);
                            desktop_waiting_frame = false;
                            if let Some(ref comp) = compositor {
                                comp.set_hdr_mode(false);
                            }
                            if cfg.mode == ServerMode::Desktop
                                || cfg.audio_mode != AudioSourceMode::PipeWire
                            {
                                audio_pipeline = None;
                            } else if desktop_app_selected && cfg.mode == ServerMode::Compositor {
                                restore_compositor_audio_sink(
                                    &cfg,
                                    transport_dyn.clone(),
                                    &mut audio_pipeline,
                                );
                            }
                            if let Some(ref disc) = discovery {
                                disc.set_active_session(false);
                            }
                        }
                    }
                    WebCommand::LaunchApp { app_id } => {
                        pending_events.push(TransportEvent::LaunchApp { app_id });
                    }
                    WebCommand::StopApp => {
                        pending_events.push(TransportEvent::StopApp);
                    }
                    WebCommand::SyncApps(new_catalog) => {
                        let count = new_catalog.entries().len();
                        app_manager.replace_catalog(new_catalog);
                        if let Some(ref ml) = moonlight_arc {
                            ml.update_apps(build_moonlight_apps(cfg.mode, &app_manager));
                        }
                        info!(
                            count,
                            "Web UI updated app catalog (Moonlight applist hot-reloaded)"
                        );
                    }
                    WebCommand::SyncPlugins(new_plugins) => {
                        let count = new_plugins.plugins().len();
                        app_manager.replace_plugins(new_plugins);
                        if let Some(ref ml) = moonlight_arc {
                            ml.update_apps(build_moonlight_apps(cfg.mode, &app_manager));
                        }
                        info!(
                            count,
                            "Web UI reloaded plugins (Moonlight applist hot-reloaded)"
                        );
                    }
                    WebCommand::UpdateConfig(patch) => {
                        if let Some(mb) = patch.max_bitrate_kbps {
                            cfg.max_bitrate_kbps = mb.clamp(5_000, 300_000);
                        }
                        if let Some(ff) = patch.force_fixed_pacing {
                            cfg.force_fixed_pacing = ff;
                        }
                        if let Some(mk) = patch.macos_keymap {
                            cfg.macos_keymap = mk;
                            macos_keymap_active.store(mk, Ordering::Relaxed);
                        }
                        let mut default_mode_changed = false;
                        if let Some(w) = patch.default_width {
                            cfg.width = w.clamp(640, 7680);
                            default_mode_changed = true;
                        }
                        if let Some(h) = patch.default_height {
                            cfg.height = h.clamp(480, 4320);
                            default_mode_changed = true;
                        }
                        if let Some(f) = patch.default_fps {
                            cfg.fps_num = f.clamp(24, 240);
                            cfg.fps_den = 1;
                            default_mode_changed = true;
                        }
                        if default_mode_changed && active_session.is_none() {
                            let (new_w, new_h) =
                                active_resolution_preset.resolve(cfg.width, cfg.height);
                            active_stream_size = (new_w, new_h);
                            compositor_output_size = (new_w, new_h);
                            if let Some(ref comp) = compositor {
                                comp.resize_output(new_w, new_h, cfg.fps_num, cfg.fps_den);
                            }
                        }
                        let mut budget_changed = false;
                        if let Some(fp) = patch.fec_percentage {
                            let clamped_fp = fp.min(50);
                            session_requested_fec_pct = clamped_fp;
                            session_base_fec_pct = clamped_fp;
                            last_applied_fec_pct = clamped_fp;
                            budget_changed = true;
                        }
                        if let Some(ref raw) = patch.rate_control_strategy
                            && let Some(strategy) = RateControlStrategy::parse_str(raw)
                        {
                            let prev = link_ctrl.strategy();
                            link_ctrl.set_strategy(strategy);
                            info!(
                                from = prev.as_str(),
                                to = strategy.as_str(),
                                "Web UI updated live rate-control strategy"
                            );
                            if strategy == RateControlStrategy::Fixed {
                                if let Some(ref ml) = moonlight_arc
                                    && last_applied_fec_pct != session_base_fec_pct
                                {
                                    ml.update_video_tuning(
                                        None,
                                        None,
                                        Some(session_base_fec_pct),
                                        None,
                                    );
                                    last_applied_fec_pct = session_base_fec_pct;
                                }
                                if let Some(enc) = encoder.as_mut() {
                                    let target = link_ctrl.current_bitrate_kbps();
                                    if enc.set_bitrate_kbps(target).is_ok() {
                                        last_applied_bitrate_kbps = target;
                                        last_bitrate_apply_us = now_us();
                                        need_idr = true;
                                    }
                                }
                            }
                        }
                        if let Some(bps) = patch.bitrate_kbps {
                            let clamped =
                                bps.clamp(1_000, 300_000).min(cfg.max_bitrate_kbps).max(500);
                            cfg.bitrate_kbps = clamped;
                            active_session_total_cap_kbps = clamped;
                            budget_changed = true;
                        }
                        // Re-derive the encoder-side video budget from the client-facing
                        // total bitrate whenever the user edits bitrate/FEC. Without this,
                        // changing FEC or the total cap could push wire rate over the cap.
                        if budget_changed && let Some(ref sess) = active_session {
                            let total_cap = active_session_total_cap_kbps
                                .min(cfg.max_bitrate_kbps)
                                .max(500);
                            active_session_total_cap_kbps = total_cap;
                            let fps = (sess.fps_num as f64 / sess.fps_den.max(1) as f64).max(1.0);
                            let (video_cap, fec_pct) = if moonlight_arc.is_some() {
                                let budget = plan_moonlight_budget(
                                    total_cap,
                                    session_audio_kbps,
                                    fps,
                                    sess.mtu as usize,
                                    session_requested_fec_pct,
                                );
                                (budget.video_kbps, budget.fec_pct)
                            } else {
                                (total_cap, session_requested_fec_pct)
                            };
                            active_session_video_cap_kbps = video_cap;
                            session_base_fec_pct = fec_pct;
                            last_applied_fec_pct = fec_pct;
                            session_fec_max_pct = if fec_pct == 0 {
                                0
                            } else {
                                fec_pct.saturating_add(10).min(50)
                            };
                            if let Some(ref ml) = moonlight_arc {
                                ml.update_video_tuning(None, None, Some(fec_pct), Some(0));
                            }
                            let strategy = link_ctrl.strategy();
                            link_ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig {
                                strategy,
                                min_bitrate_kbps: session_min_video_bitrate(video_cap),
                                initial_bitrate_kbps: video_cap,
                                max_bitrate_kbps: video_cap,
                                base_fec_m: cfg.base_fec_m,
                                ..Default::default()
                            });
                            if let Some(enc) = encoder.as_mut() {
                                if let Err(e) = enc.set_bitrate_kbps(video_cap) {
                                    warn!(
                                        error = %e,
                                        video_cap_kbps = video_cap,
                                        "live encoder bitrate update failed"
                                    );
                                } else {
                                    last_applied_bitrate_kbps = video_cap;
                                    last_bitrate_apply_us = now_us();
                                    need_idr = true;
                                    info!(
                                        total_cap_kbps = total_cap,
                                        video_cap_kbps = video_cap,
                                        fec_pct,
                                        "Web UI updated session network budget"
                                    );
                                }
                            }
                            if let Some(ref wui) = web_ui
                                && let Ok(mut snap) = wui.snapshot().lock()
                            {
                                snap.config.bitrate_kbps = total_cap;
                                snap.config.fec_percentage = session_requested_fec_pct;
                                snap.active_fec_pct = fec_pct;
                                snap.config.min_required_fec_packets = 0;
                            }
                        }
                        if let Some(ref raw_res) = patch.resolution_preset
                            && let Some(preset) = ResolutionPreset::parse_str(raw_res)
                        {
                            let prev = active_resolution_preset;
                            active_resolution_preset = preset;
                            if let Some(ref sess) = active_session {
                                let (new_w, new_h) = preset.resolve(sess.width, sess.height);
                                if (new_w, new_h) != active_stream_size {
                                    let enc_cfg = EncoderConfig {
                                        backend: encoder_backend,
                                        pipeline: pipeline_gpu.clone(),
                                        width: new_w,
                                        height: new_h,
                                        fps_num: sess.fps_num,
                                        fps_den: sess.fps_den,
                                        bitrate_kbps: last_applied_bitrate_kbps,
                                        codec: sess.codec,
                                        pixel_format: sess.pixel_format,
                                    };
                                    match VideoEncoder::new(enc_cfg) {
                                        Ok(mut new_enc) => {
                                            new_enc.set_hdr_metadata(active_hdr_metadata);
                                            // Mid-stream preset switch is strictly downstream:
                                            // keep the compositor / game render resolution untouched
                                            // and only let the encoder scale into the new target size.
                                            encoder = Some(new_enc);
                                            // New encoder has a fresh overlay texture: re-push full OSD.
                                            last_sent_overlay_rev = 0;
                                            let old_size = active_stream_size;
                                            active_stream_size = (new_w, new_h);
                                            need_idr = true;
                                            if let Some(ref wui) = web_ui
                                                && let Ok(mut snap) = wui.snapshot().lock()
                                            {
                                                snap.active_session =
                                                    Some(ActiveSessionInfo::from_session(
                                                        sess, new_w, new_h,
                                                    ));
                                            }
                                            info!(
                                                from_preset = prev.as_str(),
                                                to_preset = preset.as_str(),
                                                negotiated =
                                                    format!("{}x{}", sess.width, sess.height),
                                                game_render_res = format!(
                                                    "{}x{}",
                                                    compositor_output_size.0,
                                                    compositor_output_size.1
                                                ),
                                                stream_from =
                                                    format!("{}x{}", old_size.0, old_size.1),
                                                stream_to = format!("{new_w}x{new_h}"),
                                                "Web UI hot-switched stream encode scaling (compositor/game resolution unchanged)"
                                            );
                                        }
                                        Err(e) => {
                                            active_resolution_preset = prev;
                                            warn!(
                                                error = %format!("{e:#}"),
                                                preset = preset.as_str(),
                                                target = format!("{new_w}x{new_h}"),
                                                "live encoder resize failed; keeping previous stream resolution"
                                            );
                                        }
                                    }
                                }
                            } else {
                                let (new_w, new_h) = preset.resolve(cfg.width, cfg.height);
                                active_stream_size = (new_w, new_h);
                                compositor_output_size = (new_w, new_h);
                                if let Some(ref comp) = compositor {
                                    comp.resize_output(new_w, new_h, cfg.fps_num, cfg.fps_den);
                                }
                                info!(
                                    from_preset = prev.as_str(),
                                    to_preset = preset.as_str(),
                                    standby_res = format!("{new_w}x{new_h}"),
                                    "Web UI updated resolution preset for upcoming sessions"
                                );
                            }
                        }
                    }
                }
            }
        }
        for ev in pending_events {
            match ev {
                TransportEvent::SessionStarted(sess) => {
                    let (eff_w, eff_h) = active_resolution_preset.resolve(sess.width, sess.height);
                    let is_hdr = sess.pixel_format.is_hdr();
                    // Whether this session streams the host desktop (standalone desktop mode or
                    // the built-in Desktop app in compositor mode).
                    let use_desktop_source = cfg.mode == ServerMode::Desktop
                        || (cfg.mode == ServerMode::Compositor && desktop_app_selected);
                    // In compositor mode the persistent audio pipeline is an isolated virtual
                    // sink for games; a Desktop-app session captures the host output monitor.
                    let session_audio_mode = if use_desktop_source
                        && cfg.audio_mode == AudioSourceMode::PipeWire
                    {
                        AudioSourceMode::Monitor
                    } else {
                        cfg.audio_mode
                    };
                    info!(
                        session_id = sess.session_id,
                        client = %sess.client_name,
                        negotiated_res = format!("{}x{}", sess.width, sess.height),
                        effective_res = format!("{eff_w}x{eff_h}"),
                        resolution_preset = active_resolution_preset.as_str(),
                        fps = format!("{}/{}", sess.fps_num, sess.fps_den),
                        codec = ?sess.codec,
                        pixel_format = ?sess.pixel_format,
                        hdr = is_hdr,
                        requested_bitrate_kbps = sess.bitrate_kbps,
                        pll_enabled = sess.capabilities.vsync_phase_feedback && !cfg.force_fixed_pacing,
                        "activating streaming pipeline for session"
                    );

                    if let Some(ref comp) = compositor {
                        if !use_desktop_source {
                            comp.resize_output(eff_w, eff_h, sess.fps_num, sess.fps_den);
                            comp.set_hdr_mode(is_hdr);
                        }
                    }
                    if use_desktop_source {
                        // Ensure the portal/PipeWire capture exists (compositor mode creates it
                        // lazily on LaunchApp) and retry if the previous attempt failed.
                        let _ = get_or_create_desktop_capture(
                            &mut desktop_capture,
                            &cfg,
                            &pipeline_gpu,
                        );
                    }
                    desktop_input_active.store(use_desktop_source, Ordering::Relaxed);
                    compositor_output_size = (eff_w, eff_h);

                    // Moonlight's configured bitrate is a total network budget (video + FEC
                    // + audio + control/AV overhead), not a raw encoder target. Derive a
                    // packet-aware video budget that also accounts for the per-frame FEC
                    // minimum, and only shrink FEC when the requested cap cannot fit it.
                    let total_cap_kbps = sess.bitrate_kbps.min(cfg.max_bitrate_kbps).max(500);
                    session_audio_kbps = if sess.audio_enabled
                        && session_audio_mode != AudioSourceMode::Disabled
                    {
                        cfg.audio_bitrate_bps.div_ceil(1_000)
                    } else {
                        0
                    };
                    let session_fps = (sess.fps_num as f64 / sess.fps_den.max(1) as f64).max(1.0);
                    let requested_fec_pct = moonlight_arc
                        .as_ref()
                        .map(|ml| ml.current_video_params().fec_percentage)
                        .unwrap_or(20);
                    session_requested_fec_pct = requested_fec_pct;
                    let (video_cap_kbps, effective_fec_pct) = if moonlight_arc.is_some() {
                        let budget = plan_moonlight_budget(
                            total_cap_kbps,
                            session_audio_kbps,
                            session_fps,
                            sess.mtu as usize,
                            requested_fec_pct,
                        );
                        info!(
                            total_cap_kbps,
                            video_cap_kbps = budget.video_kbps,
                            requested_fec_pct,
                            effective_fec_pct = budget.fec_pct,
                            max_packets_per_frame = budget.max_packets_per_frame,
                            data_packets = budget.data_packets,
                            parity_packets = budget.parity_packets,
                            "planned Moonlight network budget"
                        );
                        (budget.video_kbps, budget.fec_pct)
                    } else {
                        (total_cap_kbps, requested_fec_pct)
                    };
                    active_session_total_cap_kbps = total_cap_kbps;
                    active_session_video_cap_kbps = video_cap_kbps;
                    session_base_fec_pct = effective_fec_pct;
                    last_applied_fec_pct = effective_fec_pct;
                    session_fec_max_pct = if moonlight_arc.is_none() {
                        50
                    } else if effective_fec_pct == 0 {
                        0
                    } else {
                        effective_fec_pct.saturating_add(10).min(50)
                    };

                    let enc_cfg = EncoderConfig {
                        backend: encoder_backend,
                        pipeline: pipeline_gpu.clone(),
                        width: eff_w,
                        height: eff_h,
                        fps_num: sess.fps_num,
                        fps_den: sess.fps_den,
                        bitrate_kbps: video_cap_kbps,
                        codec: sess.codec,
                        pixel_format: sess.pixel_format,
                    };
                    match VideoEncoder::new(enc_cfg) {
                        Ok(mut enc) => {
                            if is_hdr {
                                let default_meta = HdrMetadata::default_bt2020_1000nit();
                                enc.set_hdr_metadata(Some(default_meta));
                                let _ = transport_dyn.send_hdr_mode(true, default_meta);
                                active_hdr_metadata = Some(default_meta);
                            } else {
                                enc.set_hdr_metadata(None);
                                active_hdr_metadata = None;
                            }
                            if let Some(ref disc) = discovery {
                                let gname = enc.gpu_name().to_owned();
                                let cname = enc.codec_name().to_owned();
                                disc.update_info(|info| {
                                    info.gpu_name = gname;
                                    info.encoder_name = cname;
                                });
                                disc.set_active_session(true);
                            }
                            encoder = Some(enc);
                            last_sent_overlay_rev = 0;
                        }
                        Err(e) => {
                            warn!(error = %e, "failed initializing VideoEncoder for session");
                            encoder = None;
                            active_session = None;
                            continue;
                        }
                    }

                    let pacing_mode =
                        if sess.capabilities.vsync_phase_feedback && !cfg.force_fixed_pacing {
                            PacingMode::VirtualVsyncPll
                        } else {
                            PacingMode::FixedPeriod
                        };
                    pacer = FramePacer::new(
                        sess.fps_num,
                        sess.fps_den,
                        pacing_mode,
                        PllConfig::default(),
                    );
                    // Every new stream starts from the collapsed docked button (position kept).
                    if let Some(ref osd_handle) = osd {
                        osd_handle.lock().unwrap().reset_inputs();
                    }
                    recent_loss.clear();
                    stat_window_bytes = 0;
                    stat_window_frames = 0;
                    stat_window_latency_sum_us = 0;
                    stat_window_latency_n = 0;
                    let active_strategy = link_ctrl.strategy();
                    link_ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig {
                        strategy: active_strategy,
                        min_bitrate_kbps: session_min_video_bitrate(video_cap_kbps),
                        initial_bitrate_kbps: video_cap_kbps,
                        max_bitrate_kbps: video_cap_kbps,
                        base_fec_m: cfg.base_fec_m,
                        ..Default::default()
                    });
                    last_applied_bitrate_kbps = video_cap_kbps;
                    last_bitrate_apply_us = now_us();
                    last_idr_sent_us = 0;
                    last_clean_tick_us = now_us();

                    // For low-bitrate / WAN sessions (<= 15 Mbps), mildly smooth micro-burst
                    // pacing and cap kernel SO_SNDBUF to ~192 KB to prevent multi-second
                    // bufferbloat without inflating small-frame FEC overhead.
                    if let Some(ref ml) = moonlight_arc {
                        if total_cap_kbps <= 15_000 {
                            let wan_pacing_frac = cfg.moonlight_pacing_fraction.max(0.35);
                            let wan_max_pacing_us = cfg.moonlight_max_pacing_us.max(5_000);
                            ml.update_video_tuning(
                                Some(wan_pacing_frac),
                                Some(wan_max_pacing_us),
                                Some(session_base_fec_pct),
                                Some(0),
                            );
                            ml.set_video_send_buffer_bytes(192 * 1024);
                        } else {
                            ml.update_video_tuning(None, None, Some(session_base_fec_pct), Some(0));
                            ml.set_video_send_buffer_bytes(4 * 1024 * 1024);
                        }
                    }

                    // Ensure session audio pipeline is active (keep persistent PipeWire sink alive!).
                    if sess.audio_enabled && session_audio_mode != AudioSourceMode::Disabled {
                        if session_audio_mode != cfg.audio_mode {
                            // Desktop-app session: replace the persistent virtual sink with the
                            // host output monitor capture for the duration of this session.
                            audio_pipeline = None;
                        }
                        let need_start = match session_audio_mode {
                            AudioSourceMode::PipeWire => audio_pipeline.is_none(),
                            AudioSourceMode::Monitor => audio_pipeline.is_none(),
                            AudioSourceMode::TestTone => true,
                            AudioSourceMode::Disabled => false,
                        };
                        if need_start {
                            audio_pipeline = None;
                            match AudioPipeline::start(
                                session_audio_mode,
                                &cfg.audio_sink_name,
                                sess.session_id,
                                sess.audio_frame_duration,
                                cfg.audio_bitrate_bps,
                                transport_dyn.clone(),
                            ) {
                                Ok(pipe) => {
                                    if session_audio_mode == AudioSourceMode::PipeWire {
                                        let _ = wait_for_pulse_sink(
                                            &cfg.audio_sink_name,
                                            Duration::from_millis(500),
                                        );
                                    }
                                    audio_pipeline = Some(pipe);
                                }
                                Err(e) => {
                                    warn!(error = %e, "failed starting audio pipeline; continuing video-only")
                                }
                            }
                        }
                    } else if session_audio_mode != AudioSourceMode::PipeWire {
                        audio_pipeline = None;
                    }

                    frame_id = 0;
                    idr_count = 0;
                    need_idr = true;
                    let app_already_active = !use_desktop_source
                        && app_manager.active_app_id().is_some()
                        && compositor
                            .as_ref()
                            .and_then(|c| c.inspect_state().ok())
                            .is_some_and(|d| !d.windows.is_empty());
                    ever_got_wayland_frame = app_already_active;
                    compositor_waiting_commit = false;
                    desktop_waiting_frame = false;
                    if app_already_active && let Some(ref comp) = compositor {
                        comp.wake_for_resume();
                    }
                    if let Some(ref wui) = web_ui
                        && let Ok(mut snap) = wui.snapshot().lock()
                    {
                        snap.active_session =
                            Some(ActiveSessionInfo::from_session(&sess, eff_w, eff_h));
                        snap.bitrate_kbps = 0;
                        snap.active_fec_pct = last_applied_fec_pct;
                        snap.config.bitrate_kbps = total_cap_kbps;
                        snap.config.fec_percentage = session_requested_fec_pct;
                        if let Some(ref ml) = moonlight_arc {
                            let cur_params = ml.current_video_params();
                            snap.config.pacing_fraction = cur_params.pacing_fraction;
                            snap.config.max_pacing_us = cur_params.max_pacing_us;
                            snap.config.min_required_fec_packets = 0;
                        }
                        if let Some(ref enc) = encoder {
                            snap.encoder_name = enc.codec_name().to_owned();
                            snap.gpu_name = enc.gpu_name().to_owned();
                        }
                    }
                    active_stream_size = (eff_w, eff_h);
                    active_session = Some(sess);
                    video_tx.bump_generation();
                }
                TransportEvent::SessionEnded { session_id, reason } => {
                    if active_session.as_ref().map(|s| s.session_id) == Some(session_id) {
                        info!(session_id, ?reason, "tearing down session pipeline");
                        video_tx.bump_generation();
                        active_session = None;
                        encoder = None;
                        last_sent_overlay_rev = 0;
                        active_hdr_metadata = None;
                        desktop_waiting_frame = false;
                        ever_got_wayland_frame = false;
                        desktop_input_active.store(false, Ordering::Relaxed);
                        if let Some(ref comp) = compositor {
                            comp.set_hdr_mode(false);
                        }
                        // Keep PipeWire virtual sink alive if in PipeWire mode so any running game
                        // never fails over to the host desktop speakers! A Desktop-app session
                        // temporarily used the output monitor, so restore the virtual sink now.
                        if cfg.mode == ServerMode::Desktop
                            || cfg.audio_mode != AudioSourceMode::PipeWire
                        {
                            audio_pipeline = None;
                        } else if desktop_app_selected && cfg.mode == ServerMode::Compositor {
                            restore_compositor_audio_sink(
                                &cfg,
                                transport_dyn.clone(),
                                &mut audio_pipeline,
                            );
                        }
                        if let Some(ref disc) = discovery {
                            disc.set_active_session(false);
                        }
                        if let Some(ref wui) = web_ui
                            && let Ok(mut snap) = wui.snapshot().lock()
                        {
                            snap.active_session = None;
                            snap.fps = 0.0;
                            snap.bitrate_kbps = 0;
                        }
                    }
                }
                TransportEvent::VsyncFeedback(fb) => {
                    let st = pacer.on_vsync_feedback(&fb, now_us());
                    debug!(
                        frame_id = fb.frame_id,
                        margin_us = fb.margin_us,
                        target_us = st.target_margin_us as i64,
                        adjust_us = st.adjust_us as i64,
                        state = ?st.state,
                        "PLL feedback applied"
                    );
                }
                TransportEvent::VideoNack {
                    frame_id: nack_fid,
                    missing_slices,
                    request_idr,
                } => {
                    let now = now_us();
                    if osd.is_some() {
                        recent_loss.push_back((now, missing_slices.max(1)));
                        while recent_loss.len() > 256 {
                            recent_loss.pop_front();
                        }
                    }
                    if request_idr {
                        // IDR storm cooldown: on high-RTT / congested WAN links, clients may emit
                        // rapid duplicate IDR requests while a keyframe is already in flight.
                        let idr_cooldown_us = if last_applied_bitrate_kbps <= 15_000 {
                            300_000
                        } else {
                            200_000
                        };
                        if last_idr_sent_us == 0
                            || now.saturating_sub(last_idr_sent_us) >= idr_cooldown_us
                        {
                            need_idr = true;
                        } else {
                            debug!(
                                nack_fid,
                                since_last_idr_ms = now.saturating_sub(last_idr_sent_us) / 1000,
                                "suppressed duplicate IDR request inside cooldown window"
                            );
                        }
                    }
                    // Consume both unrecoverable-drop NACKs (IDR requests) and FEC-recovered
                    // loss feedback (`request_idr == false`, Moonlight PTYPE_FRAME_FEC_STATUS).
                    // FEC-recovered events only raise FEC protection pressure and never slash
                    // bitrate on their own.
                    let bitrate_checkpoint = link_ctrl.bitrate_checkpoint();
                    let rec = link_ctrl.on_nack_with_severity(
                        if request_idr {
                            missing_slices.max(2)
                        } else {
                            missing_slices.max(1)
                        },
                        request_idr,
                        now,
                    );
                    let active_fec_pct = if let Some(ref ml) = moonlight_arc {
                        let desired_fec_pct = link_ctrl
                            .recommended_moonlight_fec_pct(session_base_fec_pct)
                            .min(session_fec_max_pct);
                        if desired_fec_pct != last_applied_fec_pct {
                            ml.update_video_tuning(None, None, Some(desired_fec_pct), None);
                            last_applied_fec_pct = desired_fec_pct;
                        }
                        desired_fec_pct
                    } else {
                        session_base_fec_pct
                    };

                    if request_idr {
                        let target_video_kbps = link_ctrl
                            .video_bitrate_with_fec_budget(session_base_fec_pct, active_fec_pct);
                        let delta_pct = if last_applied_bitrate_kbps > 0 {
                            (last_applied_bitrate_kbps.abs_diff(target_video_kbps) as f64)
                                / (last_applied_bitrate_kbps as f64)
                        } else {
                            1.0
                        };
                        let since_apply_us = now.saturating_sub(last_bitrate_apply_us);
                        let (min_delta_pct, min_cooldown_us) =
                            link_ctrl.strategy().backoff_apply_gate();
                        // Only reconfigure hardware encoder bitrate on actual bitrate changes
                        // driven by unrecoverable congestion (never on benign FEC-only reordering).
                        let mut backoff_applied = false;
                        if rec.bitrate_changed
                            && delta_pct >= min_delta_pct
                            && since_apply_us >= min_cooldown_us
                        {
                            if target_video_kbps == last_applied_bitrate_kbps {
                                backoff_applied = true;
                            } else if let Some(enc) = encoder.as_mut()
                                && enc.set_bitrate_kbps(target_video_kbps).is_ok()
                            {
                                info!(
                                    strategy = link_ctrl.strategy().as_str(),
                                    from_kbps = last_applied_bitrate_kbps,
                                    to_kbps = target_video_kbps,
                                    fec_pct = active_fec_pct,
                                    "adaptive WAN backoff applied to encoder"
                                );
                                last_applied_bitrate_kbps = target_video_kbps;
                                last_bitrate_apply_us = now;
                                // Codec reopen starts cleanly on an IDR frame.
                                need_idr = true;
                                backoff_applied = true;
                            }
                        }
                        if rec.bitrate_changed && !backoff_applied {
                            // Encoder was not reconfigured (apply gate, missing encoder or
                            // encoder error). Roll back the controller bitrate so the next
                            // backoff cuts from the encoder's actual bitrate instead of
                            // drifting away from it.
                            link_ctrl.restore_bitrate_checkpoint(bitrate_checkpoint);
                            debug!(
                                nack_fid,
                                missing_slices,
                                target_kbps = target_video_kbps,
                                applied_kbps = last_applied_bitrate_kbps,
                                delta_pct,
                                since_apply_ms = since_apply_us / 1000,
                                "adaptive WAN backoff deferred; rolled back controller bitrate"
                            );
                        }
                    }
                    debug!(
                        nack_fid,
                        missing_slices,
                        request_idr,
                        fec_m = rec.fec_m,
                        fec_pct = active_fec_pct,
                        bitrate_kbps = link_ctrl.current_bitrate_kbps(),
                        applied_kbps = last_applied_bitrate_kbps,
                        "handled VideoNack"
                    );
                }
                TransportEvent::BitrateHint(hint) => {
                    let rec = link_ctrl.on_link_metrics(
                        Some(hint.target_bitrate_kbps),
                        hint.packet_loss_permille,
                        hint.rtt_us,
                        now_us(),
                    );
                    if rec.bitrate_changed
                        && let Some(enc) = encoder.as_mut()
                    {
                        let _ = enc.set_bitrate_kbps(rec.target_bitrate_kbps);
                    }
                }
                TransportEvent::InputBatch(_) => {}
                TransportEvent::ListApps { peer, session_id } => {
                    let list = app_manager.app_list();
                    let _ = transport_dyn.send_app_list(peer, session_id, list);
                }
                TransportEvent::LaunchApp { app_id } => {
                    if app_id == "desktop" {
                        // Built-in Desktop app: available in compositor mode (existing Moonlight
                        // host) and standalone desktop mode. Switches the session frame source to
                        // portal + PipeWire desktop capture.
                        if cfg.mode == ServerMode::Compositor {
                            let _ = app_manager.stop();
                            if let Some(ref comp) = compositor {
                                comp.clear_frames();
                            }
                            jail_root_pid.store(0, Ordering::Relaxed);
                        }
                        desktop_app_selected = true;
                        desktop_input_active.store(true, Ordering::Relaxed);
                        ever_got_wayland_frame = false;
                        desktop_waiting_frame = false;
                        need_idr = true;
                        let _ = get_or_create_desktop_capture(
                            &mut desktop_capture,
                            &cfg,
                            &pipeline_gpu,
                        );
                        let _ = transport_dyn.send_app_status(AppStatus {
                            app_id,
                            state: AppLifecycleState::Running,
                            detail: "streaming current desktop".into(),
                        });
                    } else if app_id == "test-pattern" {
                        desktop_app_selected = false;
                        desktop_input_active.store(false, Ordering::Relaxed);
                        desktop_waiting_frame = false;
                        let _ = app_manager.stop();
                        if let Some(ref comp) = compositor {
                            comp.clear_frames();
                        }
                        jail_root_pid.store(0, Ordering::Relaxed);
                        ever_got_wayland_frame = false;
                        need_idr = true;
                        let _ = transport_dyn.send_app_status(AppStatus {
                            app_id,
                            state: AppLifecycleState::Running,
                            detail: "GPU zero-copy test pattern".into(),
                        });
                    } else if let Some(ref comp) = compositor {
                        desktop_app_selected = false;
                        desktop_input_active.store(false, Ordering::Relaxed);
                        desktop_waiting_frame = false;
                        comp.clear_frames();
                        if cfg.enable_xwayland && comp.x11_display().is_none() {
                            for _ in 0..20 {
                                if comp.x11_display().is_some() {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(25));
                            }
                        }
                        let sink_name = audio_pipeline
                            .as_ref()
                            .and_then(|a| a.sink_name())
                            .or_else(|| {
                                (cfg.audio_mode == AudioSourceMode::PipeWire)
                                    .then_some(cfg.audio_sink_name.as_str())
                            });
                        let session_ctx = SessionLaunchContext {
                            width: Some(compositor_output_size.0),
                            height: Some(compositor_output_size.1),
                            fps: active_session
                                .as_ref()
                                .map(|s| s.fps_num / s.fps_den.max(1))
                                .or(Some(cfg.fps_num / cfg.fps_den.max(1))),
                            web_port: web_ui.as_ref().map(|w| w.local_addr().port()),
                        };
                        let status = match app_manager.launch(
                            &app_id,
                            comp.wayland_display(),
                            comp.x11_display().as_deref(),
                            sink_name,
                            &session_ctx,
                        ) {
                            Ok(st) => {
                                jail_root_pid.store(
                                    app_manager.active_pid().unwrap_or(0),
                                    Ordering::Relaxed,
                                );
                                ever_got_wayland_frame = false;
                                need_idr = true;
                                st
                            }
                            Err(e) => {
                                warn!(app_id = %app_id, error = %e, "LaunchApp failed");
                                AppStatus {
                                    app_id,
                                    state: AppLifecycleState::Failed,
                                    detail: e.to_string(),
                                }
                            }
                        };
                        let _ = transport_dyn.send_app_status(status);
                    } else if cfg.mode == ServerMode::Desktop {
                        let _ = transport_dyn.send_app_status(AppStatus {
                            app_id,
                            state: AppLifecycleState::Failed,
                            detail: "desktop mode only exposes the Desktop app".into(),
                        });
                    } else {
                        let _ = transport_dyn.send_app_status(AppStatus {
                            app_id,
                            state: AppLifecycleState::Failed,
                            detail: "server is running in test-pattern mode; start with --mode compositor".into(),
                        });
                    }
                }
                TransportEvent::StopApp => {
                    if desktop_app_selected && cfg.mode == ServerMode::Compositor {
                        desktop_app_selected = false;
                        desktop_input_active.store(false, Ordering::Relaxed);
                        desktop_waiting_frame = false;
                        ever_got_wayland_frame = false;
                        need_idr = true;
                        if cfg.audio_mode == AudioSourceMode::PipeWire {
                            restore_compositor_audio_sink(
                                &cfg,
                                transport_dyn.clone(),
                                &mut audio_pipeline,
                            );
                        }
                        let _ = transport_dyn.send_app_status(AppStatus {
                            app_id: "desktop".into(),
                            state: AppLifecycleState::Idle,
                            detail: "desktop stream stopped".into(),
                        });
                    }
                    if let Some(st) = app_manager.stop() {
                        if let Some(ref comp) = compositor {
                            comp.clear_frames();
                        }
                        jail_root_pid.store(0, Ordering::Relaxed);
                        ever_got_wayland_frame = false;
                        need_idr = true;
                        let _ = transport_dyn.send_app_status(st);
                    }
                }
            }
        }

        // Poll whether the currently running launcher/game exited on its own.
        if let Some(exit_status) = app_manager.poll_exit() {
            if let Some(ref comp) = compositor {
                comp.clear_frames();
            }
            jail_root_pid.store(0, Ordering::Relaxed);
            ever_got_wayland_frame = false;
            need_idr = true;
            let _ = transport_dyn.send_app_status(exit_status);
        }

        // Idle wait when no client is connected (still keep Web UI snapshot fresh!).
        if active_session.is_none() || encoder.is_none() {
            if let Some(ref wui) = web_ui
                && let Ok(mut snap) = wui.snapshot().lock()
            {
                snap.active_app_id = app_manager
                    .active_app_id()
                    .map(str::to_owned)
                    .or_else(|| desktop_app_selected.then(|| "desktop".to_owned()));
                snap.active_session = None;
            }
            thread::sleep(Duration::from_millis(15));
            continue;
        }

        // 2. Wait for next Virtual VSync PLL / Fixed Period tick — or wake immediately on
        //    the next Wayland commit / portal frame when a previous tick missed.
        let desktop_source_active = cfg.mode == ServerMode::Desktop
            || (cfg.mode == ServerMode::Compositor && desktop_app_selected);
        let effective_mode = if desktop_source_active {
            ServerMode::Desktop
        } else {
            cfg.mode
        };
        let tick_actual_us = if cfg.mode == ServerMode::Compositor
            && !desktop_source_active
            && compositor_waiting_commit
            && ever_got_wayland_frame
        {
            let comp = compositor.as_ref().unwrap();
            if comp.wait_frame_ready(Duration::from_millis(12)) {
                let now = now_us();
                pacer.reanchor(now);
                now
            } else {
                stat_wait_timeouts = stat_wait_timeouts.saturating_add(1);
                now_us()
            }
        } else if desktop_source_active
            && desktop_waiting_frame
            && ever_got_wayland_frame
            && let Some(ref desktop) = desktop_capture
        {
            // Wake early when the portal PipeWire stream delivers a new desktop frame.
            if desktop.wait_frame_ready(Duration::from_millis(12)) {
                let now = now_us();
                pacer.reanchor(now);
                now
            } else {
                stat_wait_timeouts = stat_wait_timeouts.saturating_add(1);
                now_us()
            }
        } else {
            pacer.wait_next_tick().actual_us
        };
        stat_wait_us = stat_wait_us.saturating_add(now_us().saturating_sub(iter_t0));
        if !running.load(Ordering::Relaxed) {
            break;
        }

        let enc = encoder.as_mut().unwrap();
        let force_idr = need_idr || frame_id == 0;

        let mut frame_committed_us: Option<u64> = None;
        let mut frame_ready_us: Option<u64> = None;

        // 3. Acquire & encode frame (zero-copy GPU test pattern OR Smithay Direct Scanout DMA-BUF).
        let encoded_opt = match effective_mode {
            ServerMode::TestPattern => {
                let render_done_us = now_us();
                let enc_t0 = now_us();
                let res = enc.encode_test_pattern(frame_id, render_done_us, force_idr);
                stat_enc_call_us = stat_enc_call_us.saturating_add(now_us().saturating_sub(enc_t0));
                match res {
                    Ok(opt) => opt,
                    Err(e) => {
                        warn!(error = %e, frame_id, "test-pattern encode failed");
                        None
                    }
                }
            }
            ServerMode::Compositor => {
                let comp = compositor.as_ref().unwrap();
                enc.set_cursor_pos(comp.cursor_pos());
                let pres_ms = (tick_actual_us / 1000) as u32;
                let cap_t0 = now_us();
                let cap_res = comp.tick_and_capture(pres_ms);
                stat_cap_us = stat_cap_us.saturating_add(now_us().saturating_sub(cap_t0));
                match cap_res {
                    Ok(Some(captured)) => {
                        ever_got_wayland_frame = true;
                        compositor_waiting_commit = false;
                        comp.drain_frame_notify();
                        if active_session
                            .as_ref()
                            .is_some_and(|s| s.pixel_format.is_hdr())
                        {
                            let desired_meta = captured
                                .hdr_metadata()
                                .unwrap_or_else(HdrMetadata::default_bt2020_1000nit);
                            if active_hdr_metadata != Some(desired_meta) {
                                enc.set_hdr_metadata(Some(desired_meta));
                                let _ = transport_dyn.send_hdr_mode(true, desired_meta);
                                active_hdr_metadata = Some(desired_meta);
                                info!(
                                    color_space = ?captured.color_space(),
                                    max_nits = desired_meta.max_display_luminance,
                                    max_cll = desired_meta.max_content_light_level,
                                    max_fall = desired_meta.max_frame_average_light_level,
                                    "updated live HDR10 mastering metadata"
                                );
                            }
                        }
                        let committed_us = captured.committed_us();
                        frame_committed_us = Some(committed_us);
                        frame_ready_us = Some(captured.ready_us());
                        match captured {
                            CapturedFrame::Dmabuf {
                                release_token,
                                pending_unready_depth,
                                ..
                            } => {
                                stat_q_depth_sum =
                                    stat_q_depth_sum.saturating_add(pending_unready_depth as u64);
                                stat_q_depth_n = stat_q_depth_n.saturating_add(1);
                                let desc = captured.as_dmabuf_descriptor().unwrap();
                                let sig = (
                                    desc.width,
                                    desc.height,
                                    desc.drm_fourcc,
                                    desc.drm_modifier,
                                    desc.strides[0],
                                    desc.offsets[0],
                                );
                                if last_dmabuf_sig != Some(sig) {
                                    info!(
                                        width = desc.width,
                                        height = desc.height,
                                        fourcc = format!("0x{:08x}", desc.drm_fourcc),
                                        modifier = format!("0x{:x}", desc.drm_modifier),
                                        stride = desc.strides[0],
                                        offset = desc.offsets[0],
                                        planes = desc.num_planes,
                                        "captured DMA-BUF layout changed"
                                    );
                                    last_dmabuf_sig = Some(sig);
                                }
                                push_osd_overlay(&osd, enc, &mut last_sent_overlay_rev);
                                let enc_t0 = now_us();
                                let mut release_token = Some(release_token);
                                // Low-latency backpressure: when the producer already has another
                                // queued frame waiting in the compositor (`pending_unready_depth > 0`),
                                // hold the wl_buffer / frame-callback release until VCN encode finishes
                                // (~1.6 ms) instead of releasing early, gently curbing GPU render-queue
                                // bloat while keeping zero-delay early release when the queue is empty.
                                let defer_release_for_backpressure = pending_unready_depth > 0;
                                let res = enc.encode_dmabuf_with_source_ready(
                                    frame_id,
                                    &desc,
                                    committed_us,
                                    force_idr,
                                    || {
                                        if !defer_release_for_backpressure
                                            && let Some(token) = release_token.take()
                                        {
                                            comp.release_dmabuf_and_signal(token, pres_ms);
                                        }
                                    },
                                );
                                stat_enc_call_us = stat_enc_call_us
                                    .saturating_add(now_us().saturating_sub(enc_t0));
                                // Release either on deferred backpressure or as a fallback if the
                                // encoder failed before reaching the source-ready callback.
                                if let Some(token) = release_token {
                                    comp.release_dmabuf_and_signal(token, pres_ms);
                                }
                                match res {
                                    Ok(opt) => opt,
                                    Err(e) => {
                                        warn!(error = %format!("{e:#}"), frame_id, "DMA-BUF encode failed");
                                        None
                                    }
                                }
                            }
                            CapturedFrame::Shm {
                                pixels,
                                width,
                                height,
                                stride,
                                drm_fourcc,
                                committed_us,
                                ..
                            } => {
                                push_osd_overlay(&osd, enc, &mut last_sent_overlay_rev);
                                let enc_t0 = now_us();
                                let res = enc.encode_shm(
                                    frame_id,
                                    &pixels,
                                    width,
                                    height,
                                    stride,
                                    drm_fourcc,
                                    committed_us,
                                    force_idr,
                                );
                                stat_enc_call_us = stat_enc_call_us
                                    .saturating_add(now_us().saturating_sub(enc_t0));
                                match res {
                                    Ok(opt) => opt,
                                    Err(e) => {
                                        warn!(error = %e, frame_id, "SHM encode failed");
                                        None
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        // Before any Wayland app has committed a frame, output GPU standby test-pattern
                        // so client displays live video and locks its PLL immediately!
                        if !ever_got_wayland_frame {
                            let render_done_us = now_us();
                            enc.encode_test_pattern(frame_id, render_done_us, force_idr)
                                .ok()
                                .flatten()
                        } else {
                            // Client was static or missed this tick slightly; wake immediately on next commit.
                            compositor_waiting_commit = true;
                            // If the OSD changed while the game is static, nudge the client to
                            // repaint (frame callbacks / cached SHM re-emit) so OSD updates show up.
                            // Keep the nudge near a frame interval so dragging the floating button
                            // stays responsive on a static game frame instead of stepping at 16 Hz.
                            let now_nudge = now_us();
                            if now_nudge.saturating_sub(last_osd_repaint_nudge_us) >= 16_000
                                && osd
                                    .as_ref()
                                    .is_some_and(|h| h.lock().unwrap().has_pending_frame())
                            {
                                last_osd_repaint_nudge_us = now_nudge;
                                comp.request_repaint();
                            }
                            None
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "compositor tick_and_capture failed");
                        None
                    }
                }
            }
            ServerMode::Desktop => {
                let desktop = desktop_capture.as_ref().unwrap();
                // Cursor is embedded by the host compositor (portal cursor_mode=Embedded).
                enc.set_cursor_pos(None);
                let cap_t0 = now_us();
                let cap_res = desktop.tick_and_capture();
                stat_cap_us = stat_cap_us.saturating_add(now_us().saturating_sub(cap_t0));
                match cap_res {
                    Ok(Some(captured)) => {
                        ever_got_wayland_frame = true;
                        desktop_waiting_frame = false;
                        total_desktop_frames = total_desktop_frames.saturating_add(1);
                        let committed_us = captured.committed_us();
                        frame_committed_us = Some(committed_us);
                        frame_ready_us = Some(captured.ready_us());
                        match captured {
                            CapturedFrame::Dmabuf { .. } => {
                                let desc = captured.as_dmabuf_descriptor().unwrap();
                                let sig = (
                                    desc.width,
                                    desc.height,
                                    desc.drm_fourcc,
                                    desc.drm_modifier,
                                    desc.strides[0],
                                    desc.offsets[0],
                                );
                                if last_dmabuf_sig != Some(sig) {
                                    info!(
                                        width = desc.width,
                                        height = desc.height,
                                        fourcc = format!("0x{:08x}", desc.drm_fourcc),
                                        modifier = format!("0x{:x}", desc.drm_modifier),
                                        stride = desc.strides[0],
                                        offset = desc.offsets[0],
                                        planes = desc.num_planes,
                                        "desktop capture DMA-BUF layout"
                                    );
                                    last_dmabuf_sig = Some(sig);
                                }
                                let enc_t0 = now_us();
                                let res =
                                    enc.encode_dmabuf(frame_id, &desc, committed_us, force_idr);
                                stat_enc_call_us = stat_enc_call_us
                                    .saturating_add(now_us().saturating_sub(enc_t0));
                                desktop.release_frame();
                                match res {
                                    Ok(opt) => opt,
                                    Err(e) => {
                                        warn!(error = %format!("{e:#}"), frame_id, "desktop DMA-BUF encode failed");
                                        None
                                    }
                                }
                            }
                            CapturedFrame::Shm {
                                pixels,
                                width,
                                height,
                                stride,
                                drm_fourcc,
                                committed_us,
                                ..
                            } => {
                                let enc_t0 = now_us();
                                let res = enc.encode_shm(
                                    frame_id,
                                    &pixels,
                                    width,
                                    height,
                                    stride,
                                    drm_fourcc,
                                    committed_us,
                                    force_idr,
                                );
                                stat_enc_call_us = stat_enc_call_us
                                    .saturating_add(now_us().saturating_sub(enc_t0));
                                desktop.release_frame();
                                match res {
                                    Ok(opt) => opt,
                                    Err(e) => {
                                        warn!(error = %e, frame_id, "desktop SHM encode failed");
                                        None
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        if !ever_got_wayland_frame {
                            // Portal capture still starting: keep the client alive with test pattern.
                            let render_done_us = now_us();
                            let enc_t0 = now_us();
                            let res = enc.encode_test_pattern(frame_id, render_done_us, force_idr);
                            stat_enc_call_us = stat_enc_call_us
                                .saturating_add(now_us().saturating_sub(enc_t0));
                            match res {
                                Ok(opt) => opt,
                                Err(e) => {
                                    warn!(error = %e, frame_id, "test-pattern encode failed");
                                    None
                                }
                            }
                        } else {
                            // Static desktop: no new frame this tick, wait for the next one.
                            desktop_waiting_frame = true;
                            None
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "desktop capture tick failed");
                        desktop_waiting_frame = true;
                        None
                    }
                }
            }
        };

        if let Some(encoded) = encoded_opt {
            last_render_us = encoded.compute_us as u32;
            last_encode_us = encoded.encode_us as u32;

            let fec_m = link_ctrl.current_fec_m();
            if encoded.is_keyframe {
                // Clear immediately so the next frame does not emit a duplicate IDR while the
                // async sender thread is transmitting this keyframe; if the UDP peer was not
                // yet learned (`packets_sent == 0`), the outcome handler re-arms `need_idr`.
                need_idr = false;
            }
            frame_id = frame_id.wrapping_add(1);
            video_tx.submit(encoded, fec_m, frame_committed_us, frame_ready_us);
        }

        // Drain completed async video transmissions and fold their stats into telemetry.
        for outcome in video_tx.drain_outcomes() {
            stat_send_us = stat_send_us.saturating_add(outcome.send_us);
            stat_frames = stat_frames.saturating_add(1);
            if outcome.ok {
                stat_window_bytes = stat_window_bytes.saturating_add(outcome.bytes_sent as u64);
                if outcome.packets_sent > 0 {
                    if let Some(ready_us) = outcome.ready_us {
                        let cap_lat_us = outcome.completed_us.saturating_sub(ready_us);
                        stat_log_cap_lat_sum_us =
                            stat_log_cap_lat_sum_us.saturating_add(cap_lat_us);
                        stat_log_cap_lat_n = stat_log_cap_lat_n.saturating_add(1);
                    }
                    if let Some(committed_us) = outcome.committed_us {
                        let lat_us = outcome.completed_us.saturating_sub(committed_us);
                        stat_log_latency_sum_us = stat_log_latency_sum_us.saturating_add(lat_us);
                        stat_log_latency_n = stat_log_latency_n.saturating_add(1);
                        if osd.is_some() {
                            stat_window_latency_sum_us =
                                stat_window_latency_sum_us.saturating_add(lat_us);
                            stat_window_latency_n = stat_window_latency_n.saturating_add(1);
                        }
                    }
                    if osd.is_some() {
                        stat_window_frames = stat_window_frames.saturating_add(1);
                    }
                    if outcome.is_keyframe {
                        idr_count += 1;
                        last_idr_sent_us = outcome.completed_us;
                    }
                    total_frames_sent += 1;
                    window_frames += 1;
                } else if outcome.is_keyframe {
                    // Peer UDP endpoint not yet learned (e.g. awaiting Moonlight VideoPing):
                    // keep requesting IDR so the very first delivered frame is a clean keyframe!
                    need_idr = true;
                }
            }
        }

        if let Some(limit) = cfg.max_frames
            && total_frames_sent >= limit
        {
            info!(
                total_frames_sent,
                "reached --max-frames limit; stopping cleanly"
            );
            break;
        }

        // 4. Periodic 1Hz clean-link recovery tick (gradually relaxes FEC & recovers bitrate)
        //    plus 4Hz server telemetry & concise status log (0.5Hz).
        let now = now_us();
        if active_session.is_some() && now.saturating_sub(last_clean_tick_us) >= 1_000_000 {
            last_clean_tick_us = now;
            let recovery_checkpoint = link_ctrl.bitrate_checkpoint();
            let _rec = link_ctrl.on_clean_tick(now);
            let active_fec_pct = if let Some(ref ml) = moonlight_arc {
                let desired_fec_pct = link_ctrl
                    .recommended_moonlight_fec_pct(session_base_fec_pct)
                    .min(session_fec_max_pct);
                if desired_fec_pct != last_applied_fec_pct {
                    ml.update_video_tuning(None, None, Some(desired_fec_pct), None);
                    last_applied_fec_pct = desired_fec_pct;
                }
                desired_fec_pct
            } else {
                session_base_fec_pct
            };
            let target_video_kbps =
                link_ctrl.video_bitrate_with_fec_budget(session_base_fec_pct, active_fec_pct);
            let delta_pct = if last_applied_bitrate_kbps > 0 {
                (last_applied_bitrate_kbps.abs_diff(target_video_kbps) as f64)
                    / (last_applied_bitrate_kbps as f64)
            } else {
                0.0
            };
            let (rec_min_delta_pct, rec_min_cooldown_us) =
                link_ctrl.strategy().recovery_apply_gate();
            if target_video_kbps > last_applied_bitrate_kbps
                && delta_pct >= rec_min_delta_pct
                && now.saturating_sub(last_bitrate_apply_us) >= rec_min_cooldown_us
                && let Some(enc) = encoder.as_mut()
            {
                if enc.set_bitrate_kbps(target_video_kbps).is_ok() {
                    info!(
                        strategy = link_ctrl.strategy().as_str(),
                        from_kbps = last_applied_bitrate_kbps,
                        to_kbps = target_video_kbps,
                        fec_pct = active_fec_pct,
                        "adaptive WAN bitrate recovery applied"
                    );
                    last_applied_bitrate_kbps = target_video_kbps;
                    last_bitrate_apply_us = now;
                    need_idr = true;
                } else {
                    // Encoder rejected the recovery target: keep the controller anchored to
                    // the bitrate the encoder is actually running so telemetry and the next
                    // backoff calculation stay truthful.
                    link_ctrl.restore_bitrate_checkpoint(recovery_checkpoint);
                }
            }
        }
        if now.saturating_sub(last_telemetry_us) >= 250_000 {
            let elapsed_s = (now - last_telemetry_us) as f64 / 1_000_000.0;
            let fps_x100 = ((window_frames as f64 / elapsed_s.max(0.001)) * 100.0)
                .clamp(0.0, u16::MAX as f64) as u16;
            let measured_video_kbps = if elapsed_s > 0.0 {
                ((stat_window_bytes as f64 * 8.0) / elapsed_s / 1000.0).round() as u32
            } else {
                0
            };
            // The user-facing egress number includes the reserved/estimated Opus audio
            // stream, matching the client-requested total network budget.
            let measured_total_kbps = measured_video_kbps.saturating_add(session_audio_kbps);
            let actual_fps_pm = if elapsed_s > 0.0 {
                (((stat_window_frames as f64) / elapsed_s) * 100.0).round() as u32
            } else {
                0
            };
            let host_latency_us = if stat_window_latency_n > 0 {
                (stat_window_latency_sum_us / stat_window_latency_n).min(u32::MAX as u64) as u32
            } else {
                0
            };
            let pll_st = pacer.pll_status();
            let telemetry = ServerTelemetry {
                render_us: last_render_us,
                encode_us: last_encode_us,
                bitrate_kbps: last_applied_bitrate_kbps,
                pll_adjust_us: pll_st.adjust_us.round() as i32,
                pll_period_us: pll_st.current_period_us.round() as u32,
                fec_m: link_ctrl.current_fec_m(),
                fps_x100,
                idr_count,
                pll_locked: pll_st.state == PllState::Locked,
            };
            let _ = transport_dyn.send_telemetry(telemetry);

            if let Some(ref wui) = web_ui
                && let Ok(mut snap) = wui.snapshot().lock()
            {
                snap.frames_sent = total_frames_sent;
                snap.idr_count = idr_count;
                snap.fec_m = link_ctrl.current_fec_m();
                snap.active_fec_pct = last_applied_fec_pct;
                snap.active_app_id = app_manager
                    .active_app_id()
                    .map(str::to_owned)
                    .or_else(|| desktop_app_selected.then(|| "desktop".to_owned()));
                snap.push_telemetry(
                    fps_x100 as f64 / 100.0,
                    last_render_us,
                    last_encode_us,
                    measured_total_kbps,
                );
            }

            // Feed the server-side OSD (floating toolbar) with authoritative live stats.
            if let Some(ref osd_handle) = osd {
                while let Some(&(ts, _)) = recent_loss.front() {
                    if now.saturating_sub(ts) > 3_000_000 {
                        recent_loss.pop_front();
                    } else {
                        break;
                    }
                }
                let loss_events = recent_loss.len() as u32;
                let cap_kbps = active_session_video_cap_kbps.max(1);
                let current_kbps = last_applied_bitrate_kbps;
                let throttled_pct = if current_kbps < cap_kbps {
                    (((cap_kbps - current_kbps) as f64 / cap_kbps as f64) * 100.0).round() as i32
                } else {
                    0
                };
                let quality = if loss_events == 0 && throttled_pct < 3 {
                    NetQuality::Excellent
                } else if loss_events <= 2 && throttled_pct <= 35 {
                    NetQuality::Good
                } else if loss_events <= 6 || throttled_pct <= 60 {
                    NetQuality::Fair
                } else {
                    NetQuality::Poor
                };
                let target_fps = active_session
                    .as_ref()
                    .map(|sess| (sess.fps_num / sess.fps_den.max(1)).max(1))
                    .unwrap_or_else(|| (cfg.fps_num / cfg.fps_den.max(1)).max(1));
                let stats = OsdStats {
                    strategy: Some(link_ctrl.strategy().as_str()),
                    resolution_preset: Some(active_resolution_preset.as_str()),
                    stream_w: active_stream_size.0,
                    stream_h: active_stream_size.1,
                    refreshed: true,
                    target_fps,
                    actual_fps_pm,
                    bitrate_kbps: measured_total_kbps,
                    cap_bitrate_kbps: active_session_total_cap_kbps,
                    host_latency_us,
                    quality,
                    quality_detail: loss_events.min(u8::MAX as u32) as u8,
                };
                osd_handle.lock().unwrap().update_stats(stats);
            }
            stat_window_bytes = 0;
            stat_window_frames = 0;
            stat_window_latency_sum_us = 0;
            stat_window_latency_n = 0;

            if now.saturating_sub(last_log_us) >= 2_000_000 {
                let log_elapsed_s = now.saturating_sub(last_log_us) as f64 / 1_000_000.0;
                let log_fps = total_frames_sent.saturating_sub(last_log_total_frames) as f64
                    / log_elapsed_s.max(0.001);
                let denom = stat_frames.max(1) as u64;
                let avg_wait_us = stat_wait_us / denom;
                let avg_cap_us = stat_cap_us / denom;
                let avg_enc_call_us = stat_enc_call_us / denom;
                let avg_send_us = stat_send_us / denom;
                let total_commits = if desktop_source_active {
                    total_desktop_frames
                } else {
                    compositor
                        .as_ref()
                        .and_then(|c| c.inspect_state().ok())
                        .map(|d| d.total_commits)
                        .unwrap_or(last_log_total_commits)
                };
                let source_fps = total_commits.saturating_sub(last_log_total_commits) as f64
                    / log_elapsed_s.max(0.001);
                let avg_host_lat_ms = if stat_log_latency_n > 0 {
                    (stat_log_latency_sum_us as f64 / stat_log_latency_n as f64) / 1000.0
                } else {
                    0.0
                };
                let avg_cap_lat_ms = if stat_log_cap_lat_n > 0 {
                    (stat_log_cap_lat_sum_us as f64 / stat_log_cap_lat_n as f64) / 1000.0
                } else {
                    0.0
                };
                let avg_q_depth = if stat_q_depth_n > 0 {
                    stat_q_depth_sum as f64 / stat_q_depth_n as f64
                } else {
                    0.0
                };
                info!(
                    frames = total_frames_sent,
                    fps = format!("{:.1}", log_fps),
                    source_fps = format!("{:.1}", source_fps),
                    wait_us = avg_wait_us,
                    cap_us = avg_cap_us,
                    enc_call_us = avg_enc_call_us,
                    send_us = avg_send_us,
                    host_lat_ms = format!("{:.1}", avg_host_lat_ms),
                    cap_lat_ms = format!("{:.1}", avg_cap_lat_ms),
                    q_depth = format!("{:.2}", avg_q_depth),
                    wait_timeouts = stat_wait_timeouts,
                    compute_us = last_render_us,
                    encode_us = last_encode_us,
                    pll_state = ?pll_st.state,
                    pll_adj_us = pll_st.adjust_us.round() as i64,
                    margin_us = pll_st.last_margin_us.round() as i64,
                    fec_m = link_ctrl.current_fec_m(),
                    bitrate_kbps = last_applied_bitrate_kbps,
                    controller_bitrate_kbps = link_ctrl.current_bitrate_kbps(),
                    "stream telemetry"
                );
                last_log_us = now;
                last_log_total_frames = total_frames_sent;
                last_log_total_commits = total_commits;
                stat_wait_us = 0;
                stat_cap_us = 0;
                stat_enc_call_us = 0;
                stat_send_us = 0;
                stat_wait_timeouts = 0;
                stat_frames = 0;
                stat_q_depth_sum = 0;
                stat_q_depth_n = 0;
                stat_log_latency_sum_us = 0;
                stat_log_latency_n = 0;
                stat_log_cap_lat_sum_us = 0;
                stat_log_cap_lat_n = 0;
            }

            window_frames = 0;
            last_telemetry_us = now;
        }
    }

    // Clean teardown: stop managed apps, child process group, audio, encoder, input pump, then join compositor cleanly.
    video_tx.shutdown();
    let _ = app_manager.stop();
    drop(audio_pipeline);
    drop(encoder);
    if let Some(ref wui) = web_ui {
        wui.shutdown();
    }
    transport_dyn.shutdown();
    if let Some(mut child) = child_app {
        let pgid = -(child.id() as libc::pid_t);
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
        }
        thread::sleep(Duration::from_millis(80));
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
        let _ = child.wait();
    }
    if let Some(ref comp) = compositor {
        comp.shutdown();
    }
    let _ = input_thread.join();
    drop(compositor);
    if let Some(ref desktop) = desktop_capture {
        desktop.shutdown();
    }
    drop(desktop_capture);
    Ok(())
}

struct VideoSendJob {
    generation: u64,
    frame: EncodedVideoFrame,
    fec_m: u16,
    committed_us: Option<u64>,
    ready_us: Option<u64>,
}

struct VideoSendOutcome {
    generation: u64,
    ok: bool,
    bytes_sent: usize,
    packets_sent: usize,
    send_us: u64,
    is_keyframe: bool,
    committed_us: Option<u64>,
    ready_us: Option<u64>,
    completed_us: u64,
}

/// Dedicated background thread for UDP video packetization and inter-packet pacing,
/// overlapping ~2 ms Moonlight network pacing with the next frame's GPU capture/encode.
struct AsyncVideoSender {
    generation: Arc<AtomicU64>,
    job_tx: Option<mpsc::SyncSender<VideoSendJob>>,
    outcome_rx: mpsc::Receiver<VideoSendOutcome>,
    worker: Option<thread::JoinHandle<()>>,
}

impl AsyncVideoSender {
    fn spawn(transport: Arc<dyn SessionTransport>) -> Self {
        let generation = Arc::new(AtomicU64::new(1));
        let worker_gen = Arc::clone(&generation);
        // Depth 2 lets the encode loop stay one frame ahead of UDP pacing while applying
        // natural backpressure if the network socket genuinely stalls.
        let (job_tx, job_rx) = mpsc::sync_channel::<VideoSendJob>(2);
        let (outcome_tx, outcome_rx) = mpsc::channel::<VideoSendOutcome>();
        let worker = thread::Builder::new()
            .name("waydeck-video-tx".into())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    if job.generation != worker_gen.load(Ordering::Relaxed) {
                        continue;
                    }
                    let send_t0 = now_us();
                    let res = transport.send_video_frame(&job.frame, job.fec_m);
                    let completed_us = now_us();
                    let send_us = completed_us.saturating_sub(send_t0);
                    let outcome = match res {
                        Ok(stats) => VideoSendOutcome {
                            generation: job.generation,
                            ok: true,
                            bytes_sent: stats.bytes_sent,
                            packets_sent: stats.packets_sent,
                            send_us,
                            is_keyframe: job.frame.is_keyframe,
                            committed_us: job.committed_us,
                            ready_us: job.ready_us,
                            completed_us,
                        },
                        Err(e) => {
                            debug!(error = %e, frame_id = job.frame.frame_id, "send_video_frame failed");
                            VideoSendOutcome {
                                generation: job.generation,
                                ok: false,
                                bytes_sent: 0,
                                packets_sent: 0,
                                send_us,
                                is_keyframe: job.frame.is_keyframe,
                                committed_us: job.committed_us,
                                ready_us: job.ready_us,
                                completed_us,
                            }
                        }
                    };
                    let _ = outcome_tx.send(outcome);
                }
            })
            .expect("spawn waydeck-video-tx thread");
        Self {
            generation,
            job_tx: Some(job_tx),
            outcome_rx,
            worker: Some(worker),
        }
    }

    fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        while self.outcome_rx.try_recv().is_ok() {}
    }

    fn submit(
        &self,
        frame: EncodedVideoFrame,
        fec_m: u16,
        committed_us: Option<u64>,
        ready_us: Option<u64>,
    ) {
        if let Some(ref tx) = self.job_tx {
            let job = VideoSendJob {
                generation: self.generation.load(Ordering::Relaxed),
                frame,
                fec_m,
                committed_us,
                ready_us,
            };
            let _ = tx.send(job);
        }
    }

    fn drain_outcomes(&self) -> Vec<VideoSendOutcome> {
        let cur = self.generation.load(Ordering::Relaxed);
        let mut out = Vec::new();
        while let Ok(item) = self.outcome_rx.try_recv() {
            if item.generation == cur {
                out.push(item);
            }
        }
        out
    }

    fn shutdown(mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.job_tx.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MoonlightBudget {
    /// Video encoder target in kbps.
    video_kbps: u32,
    /// FEC percentage that fits inside the total network budget (0 when packet budget is tight).
    fec_pct: u8,
    data_packets: u32,
    parity_packets: u32,
    max_packets_per_frame: u32,
}

/// Plans the encoder-side video budget for a Moonlight session from the client's
/// user-selected total bitrate.
///
/// Moonlight's `configuredBitrateKbps` is a total network budget. The RTP sender adds
/// 32 bytes of header per 1424-byte wire packet plus Reed-Solomon parity packets, and
/// audio/control traffic also consumes part of the budget. This helper converts the total
/// cap into an integer data/parity packet plan per frame, disables FEC when the budget
/// cannot fit useful video plus parity, and leaves 10% encoder fill headroom for
/// keyframes/VBV bursts so average egress stays below the requested cap.
fn plan_moonlight_budget(
    total_kbps: u32,
    audio_kbps: u32,
    fps: f64,
    packet_size: usize,
    requested_fec_pct: u8,
) -> MoonlightBudget {
    let fps = fps.max(1.0);
    let packet_size = packet_size.clamp(512, 1456) & !0x0f;
    let data_per_pkt = packet_size.saturating_sub(16);
    let wire_per_pkt = packet_size + 32; // RTP 16B + NV video packet 16B
    let wire_bits_per_second_per_packet = wire_per_pkt as f64 * 8.0 * fps;
    let control_reserve_kbps = ((total_kbps as f64) * 0.10).min(500.0);
    let available_bps =
        ((total_kbps as f64 - audio_kbps as f64 - control_reserve_kbps).max(0.0)) * 1000.0;
    let max_packets_per_frame =
        ((available_bps / wire_bits_per_second_per_packet).floor() as u32).max(1);

    let requested_fec_pct = requested_fec_pct.min(50);
    let mut data_packets = max_packets_per_frame;
    let mut parity_packets = 0u32;
    let mut fec_pct = 0u8;
    // At very high FPS / very low bitrate the packet budget may be only 1-2 packets per
    // frame; spending one of those on 20% FEC would make video useless, so skip FEC.
    if requested_fec_pct > 0 && max_packets_per_frame >= 3 {
        for k in (1..=max_packets_per_frame).rev() {
            let m = (k * requested_fec_pct as u32).div_ceil(100);
            if k + m <= max_packets_per_frame {
                data_packets = k;
                parity_packets = m;
                fec_pct = requested_fec_pct;
                break;
            }
        }
    }

    // Derive encoder video bitrate from continuous net payload capacity (accounting for
    // RTP/NV header overhead and effective FEC ratio) with a 5% pacing/RC headroom, rather
    // than compounding a whole-packet `floor()` truncation with another 10% cut (which at
    // 120 fps / 10 Mbps slashes the video target down to ~5.9 Mbps).
    let payload_efficiency = data_per_pkt as f64 / wire_per_pkt as f64;
    let fec_divisor = 1.0 + (fec_pct as f64 / 100.0);
    let continuous_video_kbps = (available_bps / 1000.0) * payload_efficiency / fec_divisor * 0.95;
    let video_kbps = (continuous_video_kbps.round() as u32).clamp(500, total_kbps.max(500));
    MoonlightBudget {
        video_kbps,
        fec_pct,
        data_packets,
        parity_packets,
        max_packets_per_frame,
    }
}

fn session_min_video_bitrate(video_cap_kbps: u32) -> u32 {
    1_500
        .min(video_cap_kbps / 2)
        .max(500)
        .min(video_cap_kbps.max(500))
}

/// Pulls the next dirty OSD overlay rectangle (if any) and queues it into the encoder right
/// before an encode call consumes it, so incremental dirty rects are never dropped when the
/// encoder does not emit a packet for a tick.
fn push_osd_overlay(osd: &Option<OsdHandle>, enc: &mut VideoEncoder, last_sent_rev: &mut u64) {
    let Some(handle) = osd else {
        return;
    };
    let next_frame = {
        let mut guard = handle.lock().unwrap();
        if *last_sent_rev == 0 {
            guard.request_full_frame();
        }
        guard.next_overlay_frame()
    };
    if let Some(frame) = next_frame {
        *last_sent_rev = frame.rev;
        enc.set_overlay_frame(frame);
    }
}

fn build_moonlight_apps(mode: ServerMode, app_manager: &AppManager) -> Vec<MoonlightAppEntry> {
    let mut ml_apps = Vec::new();
    if mode == ServerMode::Desktop {
        // Desktop app: expose a single static "Desktop" entry that streams the current session.
        ml_apps.push(desktop_moonlight_app());
        return ml_apps;
    }
    // Always include the zero-copy GPU diagnostic test pattern first so users can
    // immediately verify smoothness/latency without waiting for a game launcher.
    let test_art = render_app_box_art(
        "test-pattern",
        "Waydeck Test",
        "Diagnostic",
        "Frame pacing & encode latency test",
        None,
    );
    ml_apps.push(MoonlightAppEntry {
        numeric_id: stable_moonlight_app_id("test-pattern", test_art.as_deref()),
        id: "test-pattern".into(),
        title: "Waydeck Test".into(),
        box_art_png: test_art,
    });
    if mode == ServerMode::Compositor {
        // Built-in Desktop app: capture and stream the host's current desktop session.
        ml_apps.push(desktop_moonlight_app());
        let mut published_ids = std::collections::HashSet::new();
        published_ids.insert("test-pattern".to_owned());
        published_ids.insert("desktop".to_owned());

        for entry in app_manager.catalog().entries() {
            if !is_executable_available(&entry.command) || !published_ids.insert(entry.id.clone()) {
                continue;
            }
            let cover = entry.cover.as_deref().map(std::path::Path::new);
            let art = render_app_box_art(
                &entry.id,
                &entry.title,
                &entry.category,
                &entry.description,
                cover,
            );
            ml_apps.push(MoonlightAppEntry {
                numeric_id: stable_moonlight_app_id(&entry.id, art.as_deref()),
                id: entry.id.clone(),
                title: entry.title.clone(),
                box_art_png: art,
            });
        }

        for plugin in app_manager.plugins().plugins() {
            if !plugin.available || !published_ids.insert(plugin.manifest.id.clone()) {
                continue;
            }
            let art = render_app_box_art(
                &plugin.manifest.id,
                &plugin.manifest.name,
                &plugin.manifest.category,
                &plugin.manifest.description,
                plugin.cover_path.as_deref(),
            );
            ml_apps.push(MoonlightAppEntry {
                numeric_id: stable_moonlight_app_id(&plugin.manifest.id, art.as_deref()),
                id: plugin.manifest.id.clone(),
                title: plugin.manifest.name.clone(),
                box_art_png: art,
            });
        }
    }
    ml_apps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_mode_reports_desktop_name() {
        assert_eq!(ServerMode::Desktop.as_str(), "desktop");
    }

    #[test]
    fn resolution_preset_preserves_mac_and_iphone_aspect_ratios() {
        // MacBook Air 2560x1664
        assert_eq!(ResolutionPreset::Native.resolve(2560, 1664), (2560, 1664));
        assert_eq!(ResolutionPreset::P1080.resolve(2560, 1664), (1660, 1080));
        assert_eq!(ResolutionPreset::P860.resolve(2560, 1664), (1324, 860));
        assert_eq!(ResolutionPreset::P720.resolve(2560, 1664), (1108, 720));

        // iPhone landscape 2556x1179
        assert_eq!(ResolutionPreset::P1080.resolve(2556, 1179), (2340, 1080));
        assert_eq!(ResolutionPreset::P860.resolve(2556, 1179), (1864, 860));
        assert_eq!(ResolutionPreset::P720.resolve(2556, 1179), (1560, 720));

        // Portrait 1179x2556 scales short edge (width) cleanly
        assert_eq!(ResolutionPreset::P720.resolve(1179, 2556), (720, 1560));

        // Standard 16:9 4K
        assert_eq!(ResolutionPreset::P1080.resolve(3840, 2160), (1920, 1080));
        assert_eq!(ResolutionPreset::P860.resolve(3840, 2160), (1528, 860));
        assert_eq!(ResolutionPreset::P720.resolve(3840, 2160), (1280, 720));

        // Never upscales when client is already at or below target
        assert_eq!(ResolutionPreset::P1080.resolve(1280, 720), (1280, 720));
    }

    #[test]
    fn resolution_preset_parses_aliases() {
        assert_eq!(
            ResolutionPreset::parse_str("native"),
            Some(ResolutionPreset::Native)
        );
        assert_eq!(
            ResolutionPreset::parse_str("1080p"),
            Some(ResolutionPreset::P1080)
        );
        assert_eq!(
            ResolutionPreset::parse_str("860p"),
            Some(ResolutionPreset::P860)
        );
        assert_eq!(
            ResolutionPreset::parse_str("720p"),
            Some(ResolutionPreset::P720)
        );
        assert_eq!(ResolutionPreset::parse_str("invalid"), None);
    }

    fn planned_wire_kbps(
        budget: MoonlightBudget,
        total_kbps: u32,
        audio_kbps: u32,
        fps: f64,
    ) -> f64 {
        let packet_kbps = (1392.0 + 32.0) * 8.0 * fps / 1000.0;
        let reserve = (total_kbps as f64 * 0.10).min(500.0);
        (budget.data_packets + budget.parity_packets) as f64 * packet_kbps
            + audio_kbps as f64
            + reserve
    }

    #[test]
    fn moonlight_budget_keeps_requested_4mbps_cap_at_60_and_120fps() {
        for fps in [60.0, 120.0] {
            let budget = plan_moonlight_budget(4000, 128, fps, 1392, 20);
            assert!(
                budget.video_kbps <= 4000,
                "video target must not exceed requested cap"
            );
            assert!(
                planned_wire_kbps(budget, 4000, 128, fps) <= 4000.0,
                "planned wire rate must stay within 4 Mbps at {fps} fps"
            );
            assert!(
                budget.video_kbps >= 2000,
                "budget should still leave useful video bitrate"
            );
        }
        let at_60 = plan_moonlight_budget(4000, 128, 60.0, 1392, 20);
        assert_eq!(at_60.fec_pct, 20);
        let at_120 = plan_moonlight_budget(4000, 128, 120.0, 1392, 20);
        assert_eq!(at_120.fec_pct, 0);
        assert_eq!(at_120.parity_packets, 0);
    }

    #[test]
    fn moonlight_budget_respects_high_bitrate_cap_and_keeps_fec() {
        let budget = plan_moonlight_budget(100_000, 128, 60.0, 1392, 20);
        assert_eq!(budget.fec_pct, 20);
        assert!(budget.parity_packets > 0);
        assert!(planned_wire_kbps(budget, 100_000, 128, 60.0) <= 100_000.0);
        assert!(budget.video_kbps > 60_000);
    }

    #[test]
    fn moonlight_budget_10mbps_and_20mbps_at_120fps_avoid_excessive_underutilization() {
        let at_10m = plan_moonlight_budget(10_000, 256, 120.0, 1392, 20);
        assert_eq!(at_10m.fec_pct, 20);
        assert!(
            at_10m.video_kbps >= 6_800 && at_10m.video_kbps <= 7_800,
            "10 Mbps @ 120fps with 20% FEC should yield ~7 Mbps video, got {}",
            at_10m.video_kbps
        );
        assert!(planned_wire_kbps(at_10m, 10_000, 256, 120.0) <= 10_000.0);

        let at_20m = plan_moonlight_budget(20_000, 256, 120.0, 1392, 20);
        assert_eq!(at_20m.fec_pct, 20);
        assert!(
            at_20m.video_kbps >= 14_000 && at_20m.video_kbps <= 16_000,
            "20 Mbps @ 120fps with 20% FEC should yield ~14.7 Mbps video, got {}",
            at_20m.video_kbps
        );
        assert!(planned_wire_kbps(at_20m, 20_000, 256, 120.0) <= 20_000.0);
    }

    #[test]
    fn session_min_video_bitrate_never_exceeds_cap() {
        assert_eq!(session_min_video_bitrate(80_000), 1_500);
        assert_eq!(session_min_video_bitrate(2_400), 1_200);
        assert_eq!(session_min_video_bitrate(800), 500);
        assert_eq!(session_min_video_bitrate(500), 500);
    }
}
