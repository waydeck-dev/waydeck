//! Vendor-specific encoder protocol adapters.
//!
//! The rest of the codebase asks the adapter for backend priorities and FFmpeg encoder
//! names instead of hard-coding vendor checks.

use waydeck_proto::VideoCodec;

use crate::types::{EncoderBackend, GpuVendor};

pub trait VendorAdapter: Send + Sync {
    fn vendor(&self) -> GpuVendor;
    fn display_name(&self) -> &'static str;
    /// Backends that make sense for this vendor (shown in Web UI, including reserved ones).
    fn candidate_backends(&self) -> &'static [EncoderBackend];
    /// Order used by automatic backend selection; reserved/unavailable entries are skipped.
    fn backend_priority(&self) -> &'static [EncoderBackend];
    /// FFmpeg encoder name for backend + negotiated codec (e.g. `hevc_vulkan`).
    fn ffmpeg_encoder_name(
        &self,
        backend: EncoderBackend,
        codec: VideoCodec,
    ) -> Option<&'static str>;
    /// Short vendor-specific note for the Web UI.
    fn notes(&self) -> &'static str;
}

fn ffmpeg_name(backend: EncoderBackend, codec: VideoCodec) -> Option<&'static str> {
    let suffix = match backend {
        EncoderBackend::Vulkan => "vulkan",
        EncoderBackend::Vaapi => "vaapi",
        EncoderBackend::Nvenc => "nvenc",
        EncoderBackend::Qsv => "qsv",
    };
    let codec_name = match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Hevc => "hevc",
        VideoCodec::Av1 => "av1",
    };
    // Map to static strings so callers can store them without allocations.
    Some(match (codec_name, suffix) {
        ("h264", "vulkan") => "h264_vulkan",
        ("hevc", "vulkan") => "hevc_vulkan",
        ("av1", "vulkan") => "av1_vulkan",
        ("h264", "vaapi") => "h264_vaapi",
        ("hevc", "vaapi") => "hevc_vaapi",
        ("av1", "vaapi") => "av1_vaapi",
        ("h264", "nvenc") => "h264_nvenc",
        ("hevc", "nvenc") => "hevc_nvenc",
        ("av1", "nvenc") => "av1_nvenc",
        ("h264", "qsv") => "h264_qsv",
        ("hevc", "qsv") => "hevc_qsv",
        ("av1", "qsv") => "av1_qsv",
        _ => return None,
    })
}

pub struct AmdAdapter;
pub struct NvidiaAdapter;
pub struct IntelAdapter;
pub struct GenericAdapter;

const AMD_BACKENDS: &[EncoderBackend] = &[EncoderBackend::Vulkan, EncoderBackend::Vaapi];
const NVIDIA_BACKENDS: &[EncoderBackend] = &[
    EncoderBackend::Nvenc,
    EncoderBackend::Vulkan,
    EncoderBackend::Vaapi,
];
const INTEL_BACKENDS: &[EncoderBackend] = &[
    EncoderBackend::Vaapi,
    EncoderBackend::Vulkan,
    EncoderBackend::Qsv,
];
const GENERIC_BACKENDS: &[EncoderBackend] = &[EncoderBackend::Vulkan, EncoderBackend::Vaapi];

impl VendorAdapter for AmdAdapter {
    fn vendor(&self) -> GpuVendor {
        GpuVendor::Amd
    }
    fn display_name(&self) -> &'static str {
        "AMD"
    }
    fn candidate_backends(&self) -> &'static [EncoderBackend] {
        AMD_BACKENDS
    }
    fn backend_priority(&self) -> &'static [EncoderBackend] {
        AMD_BACKENDS
    }
    fn ffmpeg_encoder_name(
        &self,
        backend: EncoderBackend,
        codec: VideoCodec,
    ) -> Option<&'static str> {
        ffmpeg_name(backend, codec)
    }
    fn notes(&self) -> &'static str {
        "AMD：优先 Vulkan Video（RADV 零拷贝主路径），VAAPI 作为回退；编码协议以探测到的 VK_KHR_video_encode_* 与 VAAPI profile 为准。"
    }
}

impl VendorAdapter for NvidiaAdapter {
    fn vendor(&self) -> GpuVendor {
        GpuVendor::Nvidia
    }
    fn display_name(&self) -> &'static str {
        "NVIDIA"
    }
    fn candidate_backends(&self) -> &'static [EncoderBackend] {
        NVIDIA_BACKENDS
    }
    fn backend_priority(&self) -> &'static [EncoderBackend] {
        NVIDIA_BACKENDS
    }
    fn ffmpeg_encoder_name(
        &self,
        backend: EncoderBackend,
        codec: VideoCodec,
    ) -> Option<&'static str> {
        ffmpeg_name(backend, codec)
    }
    fn notes(&self) -> &'static str {
        "NVIDIA：NVENC 编码后端为预留接口（尚未接入，待 NVIDIA 硬件验证）；当前仅使用探测到的 Vulkan Video / VAAPI 能力。"
    }
}

impl VendorAdapter for IntelAdapter {
    fn vendor(&self) -> GpuVendor {
        GpuVendor::Intel
    }
    fn display_name(&self) -> &'static str {
        "Intel"
    }
    fn candidate_backends(&self) -> &'static [EncoderBackend] {
        INTEL_BACKENDS
    }
    fn backend_priority(&self) -> &'static [EncoderBackend] {
        INTEL_BACKENDS
    }
    fn ffmpeg_encoder_name(
        &self,
        backend: EncoderBackend,
        codec: VideoCodec,
    ) -> Option<&'static str> {
        ffmpeg_name(backend, codec)
    }
    fn notes(&self) -> &'static str {
        "Intel：优先 VAAPI（iHD 驱动），Vulkan Video 可用时也可选；QSV 编码后端为预留接口（尚未接入）。"
    }
}

impl VendorAdapter for GenericAdapter {
    fn vendor(&self) -> GpuVendor {
        GpuVendor::Other
    }
    fn display_name(&self) -> &'static str {
        "Other"
    }
    fn candidate_backends(&self) -> &'static [EncoderBackend] {
        GENERIC_BACKENDS
    }
    fn backend_priority(&self) -> &'static [EncoderBackend] {
        GENERIC_BACKENDS
    }
    fn ffmpeg_encoder_name(
        &self,
        backend: EncoderBackend,
        codec: VideoCodec,
    ) -> Option<&'static str> {
        ffmpeg_name(backend, codec)
    }
    fn notes(&self) -> &'static str {
        "未识别的 GPU 厂商：仅按探测到的通用 Vulkan / VAAPI 能力工作。"
    }
}

static AMD: AmdAdapter = AmdAdapter;
static NVIDIA: NvidiaAdapter = NvidiaAdapter;
static INTEL: IntelAdapter = IntelAdapter;
static GENERIC: GenericAdapter = GenericAdapter;

pub fn adapter_for(vendor: GpuVendor) -> &'static dyn VendorAdapter {
    match vendor {
        GpuVendor::Amd => &AMD,
        GpuVendor::Nvidia => &NVIDIA,
        GpuVendor::Intel => &INTEL,
        GpuVendor::Other => &GENERIC,
    }
}

pub fn ffmpeg_encoder_name(
    vendor: GpuVendor,
    backend: EncoderBackend,
    codec: VideoCodec,
) -> Option<&'static str> {
    adapter_for(vendor).ffmpeg_encoder_name(backend, codec)
}
