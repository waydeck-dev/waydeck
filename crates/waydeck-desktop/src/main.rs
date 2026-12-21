//! `waydeck-desktop`: standalone Sunshine-style desktop streaming app.
//!
//! Captures the host's *current* graphical session (xdg-desktop-portal ScreenCast + PipeWire),
//! encodes it with Waydeck's zero-copy Vulkan/VAAPI pipeline and serves it to Moonlight clients
//! using the existing Moonlight-compatible transport. It never starts a headless compositor and
//! runs as a separate binary/service from `waydeck-core`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, ValueEnum};
use tracing::{info, warn};
use waydeck_gpu::GpuConfig;
use waydeck_proto::{PixelFormat, VideoCodec};
use waydeck_server::audio::AudioSourceMode;
use waydeck_server::capture::default_desktop_config_dir;
use waydeck_server::input::InputManagerConfig;
use waydeck_server::session::{
    ResolutionPreset, ServerMode, ServerRuntimeConfig, TransportKind, run_server,
};
use waydeck_sync::RateControlStrategy;

static GLOBAL_RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn handle_signal(_sig: libc::c_int) {
    GLOBAL_RUNNING.store(false, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_signal as *const () as libc::sighandler_t,
        );
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliRateControl {
    Fixed,
    Quality,
    Balanced,
    Smooth,
}

impl From<CliRateControl> for RateControlStrategy {
    fn from(v: CliRateControl) -> Self {
        match v {
            CliRateControl::Fixed => Self::Fixed,
            CliRateControl::Quality => Self::Quality,
            CliRateControl::Balanced => Self::Balanced,
            CliRateControl::Smooth => Self::Smooth,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliResolutionPreset {
    Native,
    #[value(name = "1080p")]
    P1080,
    #[value(name = "860p")]
    P860,
    #[value(name = "720p")]
    P720,
}

impl From<CliResolutionPreset> for ResolutionPreset {
    fn from(v: CliResolutionPreset) -> Self {
        match v {
            CliResolutionPreset::Native => Self::Native,
            CliResolutionPreset::P1080 => Self::P1080,
            CliResolutionPreset::P860 => Self::P860,
            CliResolutionPreset::P720 => Self::P720,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliBackend {
    Vulkan,
    Vaapi,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliPixelFormat {
    /// NV12 8-bit Full-Range BT.601 (`420f`)
    Nv12Bt601Full,
    /// NV12 8-bit Limited-Range BT.709
    Nv12Bt709,
    /// P010 10-bit BT.709
    P010Bt709,
    /// P010 10-bit BT.2020 PQ
    P010Bt2020,
}

impl From<CliPixelFormat> for PixelFormat {
    fn from(p: CliPixelFormat) -> Self {
        match p {
            CliPixelFormat::Nv12Bt601Full => PixelFormat::Nv12FullBt601,
            CliPixelFormat::Nv12Bt709 => PixelFormat::Nv12LimitedBt709,
            CliPixelFormat::P010Bt709 => PixelFormat::P010Bt709,
            CliPixelFormat::P010Bt2020 => PixelFormat::P010Bt2020,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliAudio {
    /// Capture the host desktop's default output monitor (what is playing locally).
    Monitor,
    /// Synthetic test tone (diagnostics only).
    Tone,
    /// Disable audio streaming.
    Disabled,
}

impl From<CliAudio> for AudioSourceMode {
    fn from(a: CliAudio) -> Self {
        match a {
            CliAudio::Monitor => AudioSourceMode::Monitor,
            CliAudio::Tone => AudioSourceMode::TestTone,
            CliAudio::Disabled => AudioSourceMode::Disabled,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliCodecArg {
    Hevc,
    Av1,
    H264,
}

impl From<CliCodecArg> for VideoCodec {
    fn from(c: CliCodecArg) -> Self {
        match c {
            CliCodecArg::Hevc => VideoCodec::Hevc,
            CliCodecArg::Av1 => VideoCodec::Av1,
            CliCodecArg::H264 => VideoCodec::H264,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "waydeck-desktop",
    about = "Waydeck Desktop — capture and stream the current desktop session to Moonlight clients (Sunshine-style)"
)]
struct Cli {
    /// Base HTTP port for the Moonlight port family (HTTPS=port-5, PIN=port+1, Video=port+9,
    /// Ctrl=port+10, Audio=port+11, RTSP=port+21). Defaults to 48989 so it coexists with the
    /// headless waydeck service on 47989.
    #[arg(long, default_value_t = 48989)]
    moonlight_port: u16,

    /// Config directory for the portal restore token and Moonlight pairing state.
    #[arg(long)]
    config_dir: Option<PathBuf>,

    /// Directory for persistent Moonlight RSA identity & paired client certs
    /// (default `<config-dir>/moonlight`).
    #[arg(long)]
    state_dir: Option<PathBuf>,

    /// Bind address for the embedded Web UI & MCP server (default `0.0.0.0:<moonlight_port + 1>`).
    #[arg(long)]
    web_bind: Option<SocketAddr>,

    /// Disable the embedded Web UI & HTTP management server.
    #[arg(long)]
    no_web_ui: bool,

    /// Disable the embedded Streamable HTTP MCP endpoint (`/mcp`).
    #[arg(long)]
    no_mcp: bool,

    /// Optional Bearer token for `/mcp` requests (defaults to $WAYDECK_MCP_TOKEN).
    #[arg(long)]
    mcp_token: Option<String>,

    /// Disable Avahi `_nvstream._tcp` mDNS LAN discovery advertisement.
    #[arg(long)]
    no_mdns: bool,

    /// Optional fixed 4-digit PIN for automated Moonlight pairing.
    #[arg(long)]
    moonlight_auto_pin: Option<String>,

    /// Encoder backend override (default: `gpu.toml`, then auto).
    #[arg(long, value_enum)]
    encoder: Option<CliBackend>,

    #[arg(long, value_enum, default_value_t = CliCodecArg::Hevc)]
    codec: CliCodecArg,

    #[arg(long, value_enum, default_value_t = CliPixelFormat::Nv12Bt709)]
    pixel_format: CliPixelFormat,

    /// Default streaming resolution advertised to clients (actual frames come from the desktop).
    #[arg(long, default_value_t = 2560)]
    width: u32,

    #[arg(long, default_value_t = 1440)]
    height: u32,

    #[arg(long, default_value_t = 60)]
    fps: u32,

    #[arg(long, default_value_t = 20_000)]
    bitrate_kbps: u32,

    #[arg(long, default_value_t = 150_000)]
    max_bitrate_kbps: u32,

    #[arg(long, value_enum, default_value_t = CliRateControl::Balanced)]
    rate_control: CliRateControl,

    /// Aspect-ratio-preserving stream scaling preset (`native`, `1080p`, `860p`, `720p`).
    #[arg(long, value_enum, default_value_t = CliResolutionPreset::Native)]
    resolution_preset: CliResolutionPreset,

    #[arg(long, default_value_t = 1)]
    base_fec_m: u16,

    #[arg(long, value_enum, default_value_t = CliAudio::Monitor)]
    audio: CliAudio,

    #[arg(long, default_value_t = 128_000)]
    audio_bitrate_bps: u32,

    /// GPU selector override: device id, DRM node (e.g. `/dev/dri/renderD128`) or `auto`.
    #[arg(long)]
    gpu: Option<String>,

    #[arg(long)]
    vulkan_device: Option<i32>,

    /// Legacy alias selecting the GPU by DRM render node.
    #[arg(long)]
    drm_device: Option<String>,

    #[arg(long)]
    no_uinput_gamepad: bool,

    /// Bypass Virtual VSync PLL and run fixed-period pacing.
    #[arg(long)]
    fixed_pacing: bool,

    #[arg(long, default_value_t = 10)]
    session_timeout_secs: u64,

    #[arg(long)]
    max_frames: Option<u64>,
}

fn cmd_run(args: Cli) -> Result<()> {
    let config_dir = args
        .config_dir
        .clone()
        .unwrap_or_else(default_desktop_config_dir);
    let state_dir = args
        .state_dir
        .clone()
        .unwrap_or_else(|| config_dir.join("moonlight"));

    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        warn!(
            "WAYLAND_DISPLAY is not set; the desktop portal screen picker may not be able to open. \
             Run waydeck-desktop inside the graphical user session."
        );
    }
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        warn!(
            "DBUS_SESSION_BUS_ADDRESS is not set; xdg-desktop-portal ScreenCast will likely fail."
        );
    }

    let running = Arc::new(AtomicBool::new(true));
    let r_watcher = Arc::clone(&running);
    std::thread::spawn(move || {
        while GLOBAL_RUNNING.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
        r_watcher.store(false, Ordering::SeqCst);
    });

    let moonlight_port = args.moonlight_port;
    let web_bind_addr = if args.no_web_ui {
        None
    } else {
        Some(args.web_bind.unwrap_or_else(|| {
            SocketAddr::new(
                "0.0.0.0".parse().expect("valid ipv4"),
                moonlight_port.saturating_add(1),
            )
        }))
    };

    info!(
        moonlight_http_port = moonlight_port,
        moonlight_https_port = moonlight_port.saturating_sub(5),
        rtsp_port = moonlight_port.saturating_add(21),
        web = ?web_bind_addr,
        config_dir = %config_dir.display(),
        state_dir = %state_dir.display(),
        "starting waydeck-desktop (desktop capture streaming app)"
    );

    let mut gpu_cfg = GpuConfig::load(None);
    if let Some(g) = args.gpu.clone() {
        gpu_cfg.device = g;
    }
    if let Some(d) = args.drm_device.clone() {
        gpu_cfg.device = d;
    }
    if let Some(vk) = args.vulkan_device {
        gpu_cfg.device = format!("vulkan:{vk}");
    }
    if let Some(enc) = args.encoder {
        gpu_cfg.backend = match enc {
            CliBackend::Vulkan => "vulkan",
            CliBackend::Vaapi => "vaapi",
        }
        .to_owned();
    }
    let gpu_config = gpu_cfg.normalized();

    let runtime_cfg = ServerRuntimeConfig {
        mode: ServerMode::Desktop,
        transport: TransportKind::Moonlight,
        bind_addr: "0.0.0.0:47989".parse().expect("valid bind addr"),
        discovery_addr: None,
        moonlight_http_port: moonlight_port,
        moonlight_state_dir: Some(state_dir),
        moonlight_enable_mdns: !args.no_mdns,
        moonlight_auto_pin: args.moonlight_auto_pin,
        moonlight_pacing_fraction: 0.25,
        moonlight_max_pacing_us: 2500,
        web_bind_addr,
        mcp_enabled: !args.no_mcp,
        mcp_token: args
            .mcp_token
            .or_else(|| std::env::var("WAYDECK_MCP_TOKEN").ok())
            .filter(|s| !s.trim().is_empty()),
        gpu_config,
        width: args.width,
        height: args.height,
        fps_num: args.fps,
        fps_den: 1,
        codec: args.codec.into(),
        pixel_format: args.pixel_format.into(),
        bitrate_kbps: args.bitrate_kbps,
        max_bitrate_kbps: args.max_bitrate_kbps,
        rate_control_strategy: args.rate_control.into(),
        resolution_preset: args.resolution_preset.into(),
        base_fec_m: args.base_fec_m,
        audio_mode: args.audio.into(),
        audio_sink_name: "waydeck-sink".into(),
        audio_bitrate_bps: args.audio_bitrate_bps,
        input_cfg: InputManagerConfig {
            enable_uinput_gamepad: !args.no_uinput_gamepad,
            enable_uinput_kbm: true,
            enable_uinput_abs_pointer: true,
        },
        wayland_socket: None,
        enable_xwayland: false,
        apps_config: None,
        desktop_config_dir: Some(config_dir),
        exec_command: None,
        lock_server_resolution: false,
        force_fixed_pacing: args.fixed_pacing,
        macos_keymap: matches!(
            std::env::var("WAYDECK_MACOS_KEYMAP")
                .ok()
                .as_deref()
                .map(|v| v.to_ascii_lowercase())
                .as_deref(),
            Some("1" | "true" | "yes" | "on")
        ),
        session_timeout_secs: args.session_timeout_secs,
        max_frames: args.max_frames,
        osd_enabled: false,
    };

    run_server(runtime_cfg, running)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();
    install_signal_handlers();
    let cli = Cli::parse();
    cmd_run(cli)
}
