use thiserror::Error;

pub mod audio;
pub mod control;
pub mod fec;
pub mod header;
pub mod input;
pub mod video;

pub use audio::{AudioPacket, AudioPacketHeader};
pub use control::{
    AppInfo, AppLifecycleState, AppList, AppStatus, AudioFrameDuration, BitrateHint,
    ClientCapabilities, ClockPing, ClockPong, ControlAck, ControlMessage, DisconnectReason,
    DiscoveryRequest, DiscoveryResponse, HdrMetadata, Hello, HelloAck, LaunchApp, PixelFormat,
    ServerCapabilities, ServerTelemetry, VideoCodec, VideoNack, VsyncFeedback,
};
pub use fec::{encode_fec_shards, reconstruct_data_shards, FecError};
pub use header::{Channel, HeaderFlags, PacketHeader, COMMON_HEADER_LEN, PROTOCOL_VERSION};
pub use input::{
    GamepadButtons, GamepadState, HapticFeedback, InputEvent, InputPacket, KeyModifiers,
};
pub use video::{
    fragment_video_frame, CompletedVideoFrame, VideoFrameFlags, VideoPacket, VideoPacketHeader,
    VideoReassembler, VIDEO_HEADER_LEN,
};

/// Default UDP port for Waydeck native streaming sessions (Ch0..Ch3 multiplexed).
pub const DEFAULT_SERVER_PORT: u16 = 47990;

/// Default UDP port for LAN / Tailscale host discovery.
pub const DEFAULT_DISCOVERY_PORT: u16 = 47991;

/// Default safe UDP payload MTU for wired / 5GHz LAN (avoids IPv4 1500B fragmentation).
pub const DEFAULT_LAN_MTU: u16 = 1400;

/// Conservative UDP payload MTU for Tailscale / WireGuard tunnels (1280B outer MTU).
pub const TAILSCALE_SAFE_MTU: u16 = 1200;

/// Minimum allowed UDP payload MTU.
pub const MIN_MTU: u16 = 512;

/// Maximum data + parity shards per video frame supported by GF(2^8) FEC.
pub const MAX_FEC_TOTAL_SHARDS: usize = 255;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("packet buffer too short: expected at least {expected} bytes, got {actual}")]
    BufferTooShort { expected: usize, actual: usize },

    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),

    #[error("unknown channel id: {0}")]
    UnknownChannel(u8),

    #[error("unknown message or event discriminant: {0}")]
    UnknownTag(u8),

    #[error("invalid field value: {0}")]
    InvalidValue(&'static str),

    #[error("invalid UTF-8 string in packet")]
    InvalidUtf8,

    #[error("FEC error: {0}")]
    Fec(#[from] FecError),
}

pub type Result<T> = std::result::Result<T, ProtoError>;
