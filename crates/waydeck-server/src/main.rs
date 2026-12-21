use std::fs::File;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand, ValueEnum};
use waydeck_proto::{
    PixelFormat, VideoCodec, DEFAULT_DISCOVERY_PORT, DEFAULT_SERVER_PORT,
};
use waydeck_gpu::{GpuConfig, discover_devices, find_device, resolve_gpu};
use waydeck_server::apps::AppCatalog;
use waydeck_server::plugins::PluginCatalog;
use waydeck_server::audio::AudioSourceMode;
use waydeck_server::encode::{EncoderConfig, VideoEncoder};
use waydeck_server::input::InputManagerConfig;
use waydeck_server::mcp::debug_session::DebugEngineConfig;
use waydeck_server::mcp::{run_stdio_mcp, StdioMcpOptions};
use waydeck_server::session::{
    run_server, ResolutionPreset, ServerMode, ServerRuntimeConfig, TransportKind,
};
use waydeck_sync::RateControlStrategy;
use tracing::info;

static GLOBAL_RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn handle_signal(_sig: libc::c_int) {
    GLOBAL_RUNNING.store(false, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliRateControl {
    /// Fixed bitrate and baseline FEC (no automatic server-side throttling)
    Fixed,
    /// Quality-first: conservative backoff on sustained loss, faster recovery
    Quality,
    /// Balanced dynamic bitrate (default)
    Balanced,
    /// Smoothness-first (aggressive ABR): lowers bitrate/quality aggressively to keep frames smooth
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
    /// Keep client's negotiated native resolution unchanged
    Native,
    /// Scale short edge to 1080px preserving client aspect ratio
    #[value(name = "1080p")]
    P1080,
    /// Scale short edge to 860px preserving client aspect ratio
    #[value(name = "860p")]
    P860,
    /// Scale short edge to 720px preserving client aspect ratio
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
enum CliMode {
    TestPattern,
    Compositor,
    /// Capture and stream the current desktop session via xdg-desktop-portal + PipeWire.
    Desktop,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliTransport {
    /// Moonlight / GameStream compatible host transport (default first receiver client)
    Moonlight,
    /// Waydeck native UDP transport (with Virtual VSync PLL)
    Native,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliBackend {
    Vulkan,
    Vaapi,
}

impl CliBackend {
    fn as_str(self) -> &'static str {
        match self {
            Self::Vulkan => "vulkan",
            Self::Vaapi => "vaapi",
        }
    }
}

fn build_gpu_config(
    persisted: GpuConfig,
    gpu: Option<String>,
    drm_device: Option<String>,
    vulkan_device: Option<i32>,
    encoder: Option<CliBackend>,
) -> GpuConfig {
    let mut cfg = persisted;
    if let Some(g) = gpu {
        cfg.device = g;
    }
    if let Some(drm) = drm_device {
        cfg.device = drm;
    }
    if let Some(vk) = vulkan_device {
        cfg.device = format!("vulkan:{vk}");
    }
    if let Some(enc) = encoder {
        cfg.backend = enc.as_str().to_owned();
    }
    cfg.normalized()
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliCodec {
    Hevc,
    Av1,
    H264,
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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliAudio {
    Pipewire,
    /// Capture the host desktop's default output monitor (desktop mode).
    Monitor,
    Tone,
    Disabled,
}

impl From<CliCodec> for VideoCodec {
    fn from(c: CliCodec) -> Self {
        match c {
            CliCodec::Hevc => VideoCodec::Hevc,
            CliCodec::Av1 => VideoCodec::Av1,
            CliCodec::H264 => VideoCodec::H264,
        }
    }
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

#[derive(Parser, Debug)]
#[command(
    name = "waydeck-core",
    about = "Waydeck core streaming server (Smithay headless Wayland + zero-copy Vulkan Compute/hevc_vulkan + Virtual VSync PLL); supervised by waydeckd"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Inspect Vulkan GPUs, video encode extensions, DRM render nodes, and /dev/uinput readiness.
    ProbeGpu,

    /// List configured Wolf-style headless launchers/apps and whether each binary is installed.
    ListApps {
        #[arg(long)]
        apps_config: Option<PathBuf>,
    },
    /// List installed Waydeck plugins (e.g. headless desktop environments) and dependency readiness.
    ListPlugins,

    /// Run a real zero-copy GPU Compute + hardware encode throughput & latency benchmark.
    Benchmark {
        /// Encoder backend override (default: `gpu.toml` / auto resolution).
        #[arg(long, value_enum)]
        encoder: Option<CliBackend>,
        #[arg(long, value_enum, default_value_t = CliCodec::Hevc)]
        codec: CliCodec,
        #[arg(long, value_enum, default_value_t = CliPixelFormat::Nv12Bt601Full)]
        pixel_format: CliPixelFormat,
        #[arg(long, default_value_t = 2560)]
        width: u32,
        #[arg(long, default_value_t = 1664)]
        height: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 80_000)]
        bitrate_kbps: u32,
        #[arg(long, default_value_t = 180)]
        frames: u32,
        /// GPU selector override: device id, DRM node (e.g. `/dev/dri/renderD128`) or `auto`.
        #[arg(long)]
        gpu: Option<String>,
        /// Legacy alias selecting the GPU by Vulkan physical device index.
        #[arg(long)]
        vulkan_device: Option<i32>,
        /// Legacy alias selecting the GPU by DRM render node.
        #[arg(long)]
        drm_device: Option<String>,
        /// Optional path to write the raw Annex-B HEVC/AV1 bitstream for ffprobe/ffmpeg validation.
        #[arg(long)]
        dump_bitstream: Option<PathBuf>,
    },

    /// Submit a 4-digit Moonlight pairing PIN to a running Waydeck server.
    MoonlightPin {
        /// 4-digit PIN displayed by Moonlight during pairing.
        pin: String,
        /// Local PIN admin port (defaults to moonlight_http_port + 1 = 47990).
        #[arg(long, default_value_t = 47990)]
        admin_port: u16,
    },

    /// Run a Model Context Protocol (MCP) server over stdio (proxies to running `waydeck-server run` or falls back to local standalone mode).
    Mcp {
        /// Base URL of a running `waydeck-server` management HTTP server (defaults to $WAYDECK_SERVER_URL or http://127.0.0.1:47990).
        #[arg(long)]
        server_url: Option<String>,
        /// Run purely locally without connecting to a running `waydeck-server` daemon.
        #[arg(long)]
        standalone: bool,
        /// Optional Bearer token when connecting to an authenticated Waydeck MCP endpoint (defaults to $WAYDECK_MCP_TOKEN).
        #[arg(long)]
        mcp_token: Option<String>,
        /// Optional TOML app catalog path when running in standalone mode.
        #[arg(long)]
        apps_config: Option<PathBuf>,
        /// Optional DRM render node for isolated Wayland debug sessions in standalone mode
        /// (default: auto-resolved GPU render node).
        #[arg(long)]
        drm_device: Option<String>,
        /// Optional Vulkan physical device index for isolated debug sessions.
        #[arg(long)]
        vulkan_device: Option<i32>,
        /// Disable XWayland by default in standalone debug sessions.
        #[arg(long)]
        no_xwayland: bool,
    },

    /// Start the Waydeck streaming server.
    Run {
        #[arg(long, value_enum, default_value_t = CliMode::TestPattern)]
        mode: CliMode,
        /// Streaming receiver transport (`moonlight` is the default first receiver client).
        #[arg(long, value_enum, default_value_t = CliTransport::Moonlight)]
        transport: CliTransport,
        /// Base HTTP port for Moonlight port family (HTTPS=port-5, PIN=port+1, Video=port+9, Ctrl=port+10, Audio=port+11, RTSP=port+21).
        #[arg(long, default_value_t = 47989)]
        moonlight_port: u16,
        /// Directory for persistent Moonlight RSA identity & paired client certs (default ~/.config/waydeck/moonlight).
        #[arg(long)]
        moonlight_state_dir: Option<PathBuf>,
        /// Disable Avahi `_nvstream._tcp` mDNS LAN discovery advertisement.
        #[arg(long)]
        no_mdns: bool,
        /// Optional fixed 4-digit PIN for headless/automated Moonlight pairing.
        #[arg(long)]
        moonlight_auto_pin: Option<String>,
        /// Fraction of frame interval over which multi-packet video frames are paced (reduces micro-burst jitter).
        #[arg(long, default_value_t = 0.25)]
        moonlight_pacing_fraction: f64,
        /// Maximum per-frame packet pacing window in microseconds.
        #[arg(long, default_value_t = 2500)]
        moonlight_max_pacing_us: u64,
        /// Bind address for the embedded Sunshine-style Vue Web UI & MCP server (defaults to `0.0.0.0:<moonlight_port + 1>`).
        #[arg(long)]
        web_bind: Option<SocketAddr>,
        /// Disable the embedded Vue Web UI & HTTP management server.
        #[arg(long)]
        no_web_ui: bool,
        /// Disable the embedded Streamable HTTP MCP endpoint (`/mcp`).
        #[arg(long)]
        no_mcp: bool,
        /// Optional Bearer token required on `Authorization: Bearer <token>` for `/mcp` requests (defaults to $WAYDECK_MCP_TOKEN).
        #[arg(long)]
        mcp_token: Option<String>,
        #[arg(long, default_value_t = format!("0.0.0.0:{DEFAULT_SERVER_PORT}").parse().unwrap())]
        bind: SocketAddr,
        #[arg(long, default_value_t = format!("0.0.0.0:{DEFAULT_DISCOVERY_PORT}").parse().unwrap())]
        discovery_bind: SocketAddr,
        #[arg(long)]
        no_discovery: bool,
        /// Encoder backend override (default: `gpu.toml`, then auto).
        #[arg(long, value_enum)]
        encoder: Option<CliBackend>,
        #[arg(long, value_enum, default_value_t = CliCodec::Hevc)]
        codec: CliCodec,
        #[arg(long, value_enum, default_value_t = CliPixelFormat::Nv12Bt601Full)]
        pixel_format: CliPixelFormat,
        #[arg(long, default_value_t = 2560)]
        width: u32,
        #[arg(long, default_value_t = 1664)]
        height: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 80_000)]
        bitrate_kbps: u32,
        #[arg(long, default_value_t = 150_000)]
        max_bitrate_kbps: u32,
        /// Adaptive rate-control strategy (`fixed`, `quality`, `balanced`, `smooth`)
        #[arg(long, value_enum, default_value_t = CliRateControl::Balanced)]
        rate_control: CliRateControl,
        /// Aspect-ratio-preserving resolution scale preset (`native`, `1080p`, `860p`, `720p`)
        #[arg(long, value_enum, default_value_t = CliResolutionPreset::Native)]
        resolution_preset: CliResolutionPreset,
        /// GPU selector override: device id, DRM node (e.g. `/dev/dri/renderD128`) or `auto`.
        #[arg(long)]
        gpu: Option<String>,
        /// Legacy alias selecting the GPU by Vulkan physical device index.
        #[arg(long)]
        vulkan_device: Option<i32>,
        /// Legacy alias selecting the GPU by DRM render node.
        #[arg(long)]
        drm_device: Option<String>,
        #[arg(long, default_value_t = 1)]
        base_fec_m: u16,
        #[arg(long, value_enum, default_value_t = CliAudio::Pipewire)]
        audio: CliAudio,
        #[arg(long, default_value = "waydeck-sink")]
        audio_sink_name: String,
        #[arg(long, default_value_t = 128_000)]
        audio_bitrate_bps: u32,
        #[arg(long)]
        wayland_socket: Option<String>,
        #[arg(long)]
        no_xwayland: bool,
        /// Optional TOML app catalog path (defaults to ~/.config/waydeck/apps.toml or built-in defaults).
        #[arg(long)]
        apps_config: Option<PathBuf>,
        #[arg(long)]
        no_uinput_gamepad: bool,
        /// Opt-in /dev/uinput keyboard & mouse (requires deploy/99-waydeck-uinput.rules to isolate host desktop).
        #[arg(long)]
        uinput_kbm: bool,
        /// Launch an application inside the isolated compositor session (e.g. `vkcube --wsi wayland --present_mode 2`).
        #[arg(long)]
        exec: Option<String>,
        #[arg(long)]
        lock_resolution: bool,
        /// Bypass Virtual VSync PLL and run fixed-period pacing (for A/B testing).
        #[arg(long)]
        fixed_pacing: bool,
        #[arg(long, default_value_t = 10)]
        session_timeout_secs: u64,
        #[arg(long)]
        max_frames: Option<u64>,
        /// Disable the server-composited floating toolbar (OSD) in compositor streaming sessions.
        #[arg(long)]
        no_osd: bool,
    },
}

fn cmd_probe_gpu() -> Result<()> {
    let devs = discover_devices();
    println!("Detected {} GPU device(s) via DRM/Vulkan/VAAPI:", devs.len());
    for d in &devs {
        println!(
            "  [{}] {} (vendor={} 0x{:04x}, device=0x{:04x}, discrete={}, pipeline_ready={})",
            d.id,
            d.name,
            d.vendor.as_str(),
            d.vendor_id,
            d.device_id,
            d.is_discrete,
            d.is_pipeline_ready()
        );
        println!(
            "      drm_node={} vulkan_index={} pci_bus={} pci_driver={} vulkan_driver={}",
            d.drm_node.as_deref().unwrap_or("-"),
            d.vulkan_device_index
                .map(|i| i.to_string())
                .unwrap_or_else(|| "-".into()),
            d.pci_bus.as_deref().unwrap_or("-"),
            d.pci_driver.as_deref().unwrap_or("-"),
            d.vulkan_driver.as_deref().unwrap_or("-"),
        );
        for b in &d.backends {
            let codecs: Vec<&str> = b
                .codecs
                .iter()
                .filter(|c| c.encode)
                .map(|c| c.codec.as_str())
                .collect();
            println!(
                "      backend {:<6} usable={} available={} implemented={} codecs=[{}] features=[{}] {}",
                b.backend.as_str(),
                b.usable,
                b.available,
                b.implemented,
                codecs.join(","),
                b.features.join(","),
                b.notes
            );
        }
    }
    match resolve_gpu(&devs, &GpuConfig::default()) {
        Ok(r) => match r.pipeline_gpu() {
            Ok(p) => println!(
                "Auto selection -> {} ({}) | backend={} | encoder={} | drm={} | vk_index={}",
                r.gpu_name(),
                p.device_id,
                r.backend.as_str(),
                r.default_encoder_name(),
                p.drm_node,
                p.vulkan_device_index
            ),
            Err(e) => println!("Auto selection has no single-GPU pipeline: {e}"),
        },
        Err(e) => println!("Auto selection failed: {e}"),
    }
    println!(
        "Single-GPU pipeline constraint: compositor / XWayland / DMA-BUF / encoder share one GPU (no cross-GPU copies); devices with pipeline_ready=false are rejected."
    );
    println!(
        "/dev/dri render nodes: {}",
        std::fs::read_dir("/dev/dri")
            .map(|rd| {
                let mut names: Vec<String> = rd
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.starts_with("renderD"))
                    .collect();
                names.sort();
                names.join(", ")
            })
            .unwrap_or_default()
    );
    println!(
        "/dev/uinput RW accessible: {}",
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/uinput")
            .is_ok()
    );
    println!(
        "Xwayland available: {}",
        std::path::Path::new("/usr/bin/Xwayland").exists()
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_benchmark(
    encoder: Option<CliBackend>,
    codec: CliCodec,
    pixel_format: CliPixelFormat,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    frames: u32,
    gpu: Option<String>,
    vulkan_device: Option<i32>,
    drm_device: Option<String>,
    dump_bitstream: Option<PathBuf>,
) -> Result<()> {
    let gpu_cfg = build_gpu_config(GpuConfig::load(None), gpu, drm_device, vulkan_device, encoder);
    let devices = discover_devices();
    let resolved = resolve_gpu(&devices, &gpu_cfg)?;
    let pipeline = resolved.pipeline_gpu()?;
    let codec_value: VideoCodec = codec.into();
    if !resolved.supports_codec(codec_value) {
        let supported: Vec<&str> = resolved
            .backend_cap()
            .map(|b| {
                b.codecs
                    .iter()
                    .filter(|c| c.encode)
                    .map(|c| c.codec.as_str())
                    .collect()
            })
            .unwrap_or_default();
        bail!(
            "selected GPU/backend does not advertise codec {:?} (supported: [{}])",
            codec_value,
            supported.join(", ")
        );
    }
    println!("Selected GPU : {} ({})", resolved.gpu_name(), resolved.device.id);
    println!(
        "Backend      : {} (encoder {})",
        resolved.backend.display_name(),
        resolved.ffmpeg_encoder(codec_value).unwrap_or("unknown")
    );
    println!(
        "DRM / Vulkan : {} / vk_index={} (single GPU pipeline)",
        pipeline.drm_node, pipeline.vulkan_device_index
    );
    let mut enc = VideoEncoder::new(EncoderConfig {
        backend: resolved.backend,
        pipeline,
        width,
        height,
        fps_num: fps,
        fps_den: 1,
        bitrate_kbps,
        codec: codec_value,
        pixel_format: pixel_format.into(),
    })?;

    info!(
        gpu = enc.gpu_name(),
        codec = enc.codec_name(),
        width,
        height,
        fps,
        bitrate_kbps,
        frames,
        "starting zero-copy GPU Compute + hardware encode benchmark"
    );

    let mut dump_file = match dump_bitstream {
        Some(path) => Some(File::create(path)?),
        None => None,
    };

    // Warmup 5 frames before measuring steady-state latency.
    for w in 0..5u32 {
        let _ = enc.encode_test_pattern(w, (w as u64) * 16_667, w == 0)?;
    }

    let mut compute_samples = Vec::with_capacity(frames as usize);
    let mut encode_samples = Vec::with_capacity(frames as usize);
    let mut total_samples = Vec::with_capacity(frames as usize);
    let mut total_bytes = 0usize;
    let mut idr_frames = 0u32;
    let mut idr_bytes = 0usize;
    let mut p_bytes = 0usize;

    let wall_start = Instant::now();
    for i in 0..frames {
        let fid = i + 5;
        let force_idr = i == 0;
        let t0 = Instant::now();
        let pkt = enc
            .encode_test_pattern(fid, (fid as u64) * 16_667, force_idr)?
            .ok_or_else(|| anyhow::anyhow!("encoder returned EAGAIN on frame {fid}"))?;
        let wall_us = t0.elapsed().as_micros() as u64;

        if let Some(ref mut f) = dump_file {
            f.write_all(&pkt.data)?;
        }

        compute_samples.push(pkt.compute_us);
        encode_samples.push(pkt.encode_us);
        total_samples.push(wall_us);
        total_bytes += pkt.data.len();
        if pkt.is_keyframe {
            idr_frames += 1;
            idr_bytes += pkt.data.len();
        } else {
            p_bytes += pkt.data.len();
        }
    }
    let wall_s = wall_start.elapsed().as_secs_f64();

    if total_samples.is_empty() {
        bail!("no frames encoded");
    }
    compute_samples.sort_unstable();
    encode_samples.sort_unstable();
    total_samples.sort_unstable();

    let n = total_samples.len();
    let pct = |v: &[u64], p: f64| -> u64 {
        let idx = ((v.len() as f64 * p).ceil() as usize)
            .saturating_sub(1)
            .min(v.len() - 1);
        v[idx]
    };
    let avg = |v: &[u64]| -> f64 { v.iter().sum::<u64>() as f64 / v.len() as f64 };

    let actual_fps = n as f64 / wall_s;
    let avg_kbps = (total_bytes as f64 * 8.0) / ((n as f64 / fps as f64) * 1000.0);

    println!("=== Waydeck GPU Zero-Copy Encode Benchmark ===");
    println!("GPU          : {}", enc.gpu_name());
    println!("Encoder      : {} ({}x{} @ {}fps, target {} kbps)", enc.codec_name(), width, height, fps, bitrate_kbps);
    println!("Frames       : {} in {:.3}s => {:.1} FPS", n, wall_s, actual_fps);
    println!("Bitrate      : {:.1} kbps avg (IDR frames: {}, avg IDR={} B, avg P={} B)",
        avg_kbps,
        idr_frames,
        if idr_frames > 0 { idr_bytes / idr_frames as usize } else { 0 },
        if n > idr_frames as usize { p_bytes / (n - idr_frames as usize) } else { 0 }
    );
    println!(
        "Compute (us) : avg={:.0}  p50={}  p95={}  p99={}",
        avg(&compute_samples),
        pct(&compute_samples, 0.50),
        pct(&compute_samples, 0.95),
        pct(&compute_samples, 0.99),
    );
    println!(
        "Encode  (us) : avg={:.0}  p50={}  p95={}  p99={}",
        avg(&encode_samples),
        pct(&encode_samples, 0.50),
        pct(&encode_samples, 0.95),
        pct(&encode_samples, 0.99),
    );
    println!(
        "Total   (us) : avg={:.0}  p50={}  p95={}  p99={}  (target < 3000 us)",
        avg(&total_samples),
        pct(&total_samples, 0.50),
        pct(&total_samples, 0.95),
        pct(&total_samples, 0.99),
    );
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let is_stdio_mcp = matches!(cli.command, Commands::Mcp { .. });

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if is_stdio_mcp {
        // Stdio MCP reserves stdout exclusively for JSON-RPC frames; route all logs to stderr.
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .init();
    }

    install_signal_handlers();

    match cli.command {
        Commands::ProbeGpu => cmd_probe_gpu(),
        Commands::ListApps { apps_config } => {
            let cat = AppCatalog::load(apps_config.as_deref())?;
            let list = cat.to_proto_list(None);
            println!("Waydeck Headless App Catalog ({} entries):", list.apps.len());
            for app in list.apps {
                let status = if app.available { "READY" } else { "not installed" };
                println!("  {:<12} {:<24} [{:<10}] {}", app.id, app.title, app.category, status);
            }
            Ok(())
        }
        Commands::ListPlugins => {
            let cat = PluginCatalog::load();
            println!("Waydeck Plugin Search Paths:");
            for p in cat.search_paths() {
                println!("  - {}", p.display());
            }
            println!(
                "\nDiscovered Waydeck Plugins ({} entries):",
                cat.plugins().len()
            );
            for p in cat.plugins() {
                let status = if p.available {
                    "READY".to_owned()
                } else if !p.entrypoint_executable {
                    format!("entrypoint not executable ({})", p.entrypoint_path.display())
                } else {
                    format!("missing: {}", p.missing_requires.join(", "))
                };
                println!(
                    "  {:<16} {:<24} v{:<8} [{:<8}] {}",
                    p.manifest.id,
                    p.manifest.name,
                    p.manifest.version,
                    p.manifest.kind.as_str(),
                    status
                );
                println!("    dir: {}", p.dir.display());
            }
            Ok(())
        }
        Commands::Benchmark {
            encoder,
            codec,
            pixel_format,
            width,
            height,
            fps,
            bitrate_kbps,
            frames,
            gpu,
            vulkan_device,
            drm_device,
            dump_bitstream,
        } => cmd_benchmark(
            encoder,
            codec,
            pixel_format,
            width,
            height,
            fps,
            bitrate_kbps,
            frames,
            gpu,
            vulkan_device,
            drm_device,
            dump_bitstream,
        ),
        Commands::MoonlightPin { pin, admin_port } => {
            let addr = format!("127.0.0.1:{admin_port}");
            let mut stream = TcpStream::connect(&addr)
                .map_err(|e| anyhow::anyhow!("failed connecting to Waydeck PIN admin at {addr}: {e}"))?;
            let req = format!(
                "POST /pin?pin={} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                pin.trim()
            );
            stream.write_all(req.as_bytes())?;
            let mut resp = String::new();
            stream.read_to_string(&mut resp)?;
            if resp.starts_with("HTTP/1.1 200") {
                println!("Moonlight pairing PIN accepted by server on {addr}.");
                Ok(())
            } else {
                bail!("server rejected PIN:\n{resp}");
            }
        }
        Commands::Mcp {
            server_url,
            standalone,
            mcp_token,
            apps_config,
            drm_device,
            vulkan_device,
            no_xwayland,
        } => {
            let resolved_url = server_url
                .or_else(|| std::env::var("WAYDECK_SERVER_URL").ok())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "http://127.0.0.1:47990".to_owned());
            let resolved_token = mcp_token
                .or_else(|| std::env::var("WAYDECK_MCP_TOKEN").ok())
                .filter(|s| !s.trim().is_empty());
            let drm_device = match drm_device {
                Some(d) => d,
                None => {
                    let devices = discover_devices();
                    let from_vk = vulkan_device.and_then(|idx| {
                        find_device(&devices, &format!("vulkan:{idx}"))
                            .and_then(|d| d.drm_node.clone())
                    });
                    from_vk.unwrap_or_else(waydeck_gpu::default_drm_device)
                }
            };
            let pair = waydeck_gpu::resolve_pipeline_pair(&drm_device, vulkan_device)?;
            run_stdio_mcp(StdioMcpOptions {
                server_url: resolved_url,
                standalone,
                mcp_token: resolved_token,
                apps_config,
                debug_cfg: DebugEngineConfig::from_pipeline(pair, !no_xwayland, false),
            })
        }
        Commands::Run {
            mode,
            transport,
            moonlight_port,
            moonlight_state_dir,
            no_mdns,
            moonlight_auto_pin,
            moonlight_pacing_fraction,
            moonlight_max_pacing_us,
            web_bind,
            no_web_ui,
            no_mcp,
            mcp_token,
            bind,
            discovery_bind,
            no_discovery,
            encoder,
            codec,
            pixel_format,
            width,
            height,
            fps,
            bitrate_kbps,
            max_bitrate_kbps,
            rate_control,
            resolution_preset,
            base_fec_m,
            audio,
            audio_sink_name,
            audio_bitrate_bps,
            gpu,
            vulkan_device,
            drm_device,
            wayland_socket,
            no_xwayland,
            apps_config,
            no_uinput_gamepad,
            uinput_kbm,
            exec,
            lock_resolution,
            fixed_pacing,
            session_timeout_secs,
            max_frames,
            no_osd,
        } => {
            let running = Arc::new(AtomicBool::new(true));
            let r_watcher = Arc::clone(&running);
            std::thread::spawn(move || {
                while GLOBAL_RUNNING.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                r_watcher.store(false, Ordering::SeqCst);
            });

            let runtime_cfg = ServerRuntimeConfig {
                mode: match mode {
                    CliMode::TestPattern => ServerMode::TestPattern,
                    CliMode::Compositor => ServerMode::Compositor,
                    CliMode::Desktop => ServerMode::Desktop,
                },
                transport: match transport {
                    CliTransport::Moonlight => TransportKind::Moonlight,
                    CliTransport::Native => TransportKind::Native,
                },
                bind_addr: bind,
                discovery_addr: if no_discovery { None } else { Some(discovery_bind) },
                moonlight_http_port: moonlight_port,
                moonlight_state_dir,
                moonlight_enable_mdns: !no_mdns,
                moonlight_auto_pin,
                moonlight_pacing_fraction,
                moonlight_max_pacing_us,
                web_bind_addr: if no_web_ui {
                    None
                } else {
                    Some(web_bind.unwrap_or_else(|| {
                        SocketAddr::new(bind.ip(), moonlight_port.saturating_add(1))
                    }))
                },
                mcp_enabled: !no_mcp,
                mcp_token: mcp_token
                    .or_else(|| std::env::var("WAYDECK_MCP_TOKEN").ok())
                    .filter(|s| !s.trim().is_empty()),
                gpu_config: build_gpu_config(
                    GpuConfig::load(None),
                    gpu,
                    drm_device,
                    vulkan_device,
                    encoder,
                ),
                width,
                height,
                fps_num: fps,
                fps_den: 1,
                codec: codec.into(),
                pixel_format: pixel_format.into(),
                bitrate_kbps,
                max_bitrate_kbps,
                rate_control_strategy: rate_control.into(),
                resolution_preset: resolution_preset.into(),
                base_fec_m,
                audio_mode: match audio {
                    CliAudio::Pipewire => AudioSourceMode::PipeWire,
                    CliAudio::Monitor => AudioSourceMode::Monitor,
                    CliAudio::Tone => AudioSourceMode::TestTone,
                    CliAudio::Disabled => AudioSourceMode::Disabled,
                },
                audio_sink_name,
                audio_bitrate_bps,
                input_cfg: InputManagerConfig {
                    enable_uinput_gamepad: !no_uinput_gamepad,
                    enable_uinput_kbm: uinput_kbm,
                    enable_uinput_abs_pointer: false,
                },
                wayland_socket,
                enable_xwayland: !no_xwayland,
                apps_config,
                desktop_config_dir: None,
                exec_command: exec,
                lock_server_resolution: lock_resolution,
                force_fixed_pacing: fixed_pacing,
                macos_keymap: matches!(
                    std::env::var("WAYDECK_MACOS_KEYMAP")
                        .ok()
                        .as_deref()
                        .map(|v| v.to_ascii_lowercase())
                        .as_deref(),
                    Some("1" | "true" | "yes" | "on")
                ),
                session_timeout_secs,
                max_frames,
                osd_enabled: !no_osd,
            };
            run_server(runtime_cfg, running)
        }
    }
}
