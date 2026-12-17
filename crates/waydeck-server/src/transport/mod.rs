use std::net::SocketAddr;

use anyhow::Result;
use waydeck_proto::{
    AppList, AppStatus, AudioFrameDuration, BitrateHint, DisconnectReason, HapticFeedback,
    HdrMetadata, InputEvent, PixelFormat, ServerCapabilities, ServerTelemetry, VideoCodec,
    VsyncFeedback,
};

use crate::encode::EncodedVideoFrame;

pub mod discovery;
pub mod moonlight;
pub mod udp;

pub use discovery::{DiscoveryHandle, DiscoveryInfo};
pub use moonlight::MoonlightTransport;
pub use udp::{NativeUdpConfig, NativeUdpTransport};

/// Capability negotiation matrix (`docs/protocol-and-pll.md` §5.1).
///
/// Original Moonlight (the primary supported client) uses fixed-period pacing with standard
/// RS-FEC and IDR-on-request. The experimental native UDP transport can opt into the full
/// feature set (Virtual VSync PLL, Intra-Refresh, 5-stage telemetry, adaptive FEC, rumble);
/// `waydeck-compat-moonlight` sets `vsync_phase_feedback = false`, cleanly bypassing the PLL
/// into fixed-period pacing without touching the zero-copy GPU encode core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportCapabilities {
    pub vsync_phase_feedback: bool,
    pub intra_refresh: bool,
    pub five_stage_telemetry: bool,
    pub dynamic_bitrate_hint: bool,
    pub rumble_feedback: bool,
    pub adaptive_fec: bool,
}

impl Default for TransportCapabilities {
    fn default() -> Self {
        Self {
            vsync_phase_feedback: true,
            intra_refresh: false,
            five_stage_telemetry: true,
            dynamic_bitrate_hint: true,
            rumble_feedback: true,
            adaptive_fec: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub session_id: u16,
    pub peer: SocketAddr,
    pub client_name: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub codec: VideoCodec,
    pub pixel_format: PixelFormat,
    pub bitrate_kbps: u32,
    pub mtu: u16,
    pub audio_enabled: bool,
    pub audio_frame_duration: AudioFrameDuration,
    pub capabilities: TransportCapabilities,
}

#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub sample_idx: u64,
    pub pts_us: u64,
    pub channels: u8,
    pub frame_samples: u16,
    pub opus_payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SendVideoStats {
    pub packets_sent: usize,
    pub bytes_sent: usize,
    pub fec_k: u16,
    pub fec_m: u16,
}

#[derive(Debug, Clone)]
pub enum TransportEvent {
    SessionStarted(SessionConfig),
    SessionEnded {
        session_id: u16,
        reason: DisconnectReason,
    },
    VsyncFeedback(VsyncFeedback),
    VideoNack {
        frame_id: u32,
        missing_slices: u32,
        request_idr: bool,
    },
    BitrateHint(BitrateHint),
    InputBatch(Vec<InputEvent>),
    ListApps {
        peer: SocketAddr,
        session_id: u16,
    },
    LaunchApp {
        app_id: String,
    },
    StopApp,
}

/// Protocol-agnostic server transport contract (`docs/architecture.md` §3).
///
/// Decouples the host streaming core (Smithay + Vulkan Compute + `hevc_vulkan` + PipeWire + uinput)
/// from wire protocol implementations (primary: `waydeck-compat-moonlight` for original Moonlight;
/// experimental: `NativeUdpTransport`).
pub trait SessionTransport: Send + Sync {
    fn server_capabilities(&self) -> ServerCapabilities;
    fn active_session(&self) -> Option<SessionConfig>;
    fn send_video_frame(&self, frame: &EncodedVideoFrame, fec_m: u16) -> Result<SendVideoStats>;
    fn send_audio_packet(&self, packet: &EncodedAudioPacket) -> Result<()>;
    fn send_haptic_feedback(&self, feedback: HapticFeedback) -> Result<()>;
    fn send_hdr_mode(&self, _enabled: bool, _metadata: HdrMetadata) -> Result<()> {
        Ok(())
    }
    fn send_telemetry(&self, telemetry: ServerTelemetry) -> Result<()>;
    fn send_app_list(&self, peer: SocketAddr, session_id: u16, list: AppList) -> Result<()>;
    fn send_app_status(&self, status: AppStatus) -> Result<()>;
    fn poll_events(&self) -> Vec<TransportEvent>;
    fn try_recv_input(&self) -> Option<Vec<InputEvent>>;
    fn input_receiver(&self) -> crossbeam_channel::Receiver<Vec<InputEvent>>;
    fn shutdown(&self);
    fn local_endpoint_label(&self) -> String;
}
