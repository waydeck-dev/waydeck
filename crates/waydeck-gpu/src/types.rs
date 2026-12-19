//! Core GPU / encoder abstraction types shared by discovery, vendor adapters, the
//! server session loop and the Web UI JSON API.

use serde::{Deserialize, Serialize};
use waydeck_proto::VideoCodec;

/// All video codecs Waydeck can negotiate with a client.
pub const ALL_CODECS: [VideoCodec; 3] = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];

pub fn codec_key(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Hevc => "hevc",
        VideoCodec::Av1 => "av1",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuVendor {
    Amd,
    Nvidia,
    Intel,
    Other,
}

impl GpuVendor {
    pub fn from_pci_vendor(vendor_id: u32) -> Self {
        match vendor_id {
            0x1002 => Self::Amd,
            0x10de => Self::Nvidia,
            0x8086 => Self::Intel,
            _ => Self::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Amd => "amd",
            Self::Nvidia => "nvidia",
            Self::Intel => "intel",
            Self::Other => "other",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Amd => "AMD",
            Self::Nvidia => "NVIDIA",
            Self::Intel => "Intel",
            Self::Other => "Other",
        }
    }
}

/// Hardware encoding backend. `Vulkan` and `Vaapi` are implemented today; `Nvenc` and
/// `Qsv` are reserved slots in the abstraction so vendor adapters can advertise their
/// native protocol without pretending the FFmpeg bridge exists yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderBackend {
    Vulkan,
    Vaapi,
    Nvenc,
    Qsv,
}

impl EncoderBackend {
    pub const ALL: [Self; 4] = [Self::Vulkan, Self::Vaapi, Self::Nvenc, Self::Qsv];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vulkan => "vulkan",
            Self::Vaapi => "vaapi",
            Self::Nvenc => "nvenc",
            Self::Qsv => "qsv",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "vulkan" | "vk" => Some(Self::Vulkan),
            "vaapi" | "va" => Some(Self::Vaapi),
            "nvenc" | "nv" => Some(Self::Nvenc),
            "qsv" => Some(Self::Qsv),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Vulkan => "Vulkan Video",
            Self::Vaapi => "VAAPI",
            Self::Nvenc => "NVENC",
            Self::Qsv => "QSV",
        }
    }

    /// Whether a Waydeck encoder pipeline actually exists for this backend.
    pub fn is_implemented(self) -> bool {
        matches!(self, Self::Vulkan | Self::Vaapi)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodecCapability {
    /// Lowercase codec key: `h264` / `hevc` / `av1`.
    pub codec: String,
    pub encode: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendCapability {
    pub backend: EncoderBackend,
    pub label: String,
    /// Hardware/driver exposes this encoding protocol on this GPU.
    pub available: bool,
    /// Waydeck ships an encoder implementation for this backend.
    pub implemented: bool,
    /// `available && implemented` and at least one codec can encode.
    pub usable: bool,
    pub codecs: Vec<CodecCapability>,
    /// Extra detected features (e.g. `zero_copy_dmabuf`, `intra_refresh`).
    pub features: Vec<String>,
    /// Human-readable explanation for availability / missing features.
    pub notes: String,
}

impl BackendCapability {
    pub fn placeholder(backend: EncoderBackend, notes: impl Into<String>) -> Self {
        let implemented = backend.is_implemented();
        Self {
            backend,
            label: backend.display_name().to_owned(),
            available: false,
            implemented,
            usable: false,
            codecs: ALL_CODECS
                .iter()
                .map(|c| CodecCapability {
                    codec: codec_key(*c).to_owned(),
                    encode: false,
                })
                .collect(),
            features: Vec::new(),
            notes: notes.into(),
        }
    }

    pub fn with_codecs(
        backend: EncoderBackend,
        available: bool,
        codecs: impl Fn(VideoCodec) -> bool,
        features: Vec<String>,
        notes: impl Into<String>,
    ) -> Self {
        let implemented = backend.is_implemented();
        let codecs: Vec<CodecCapability> = ALL_CODECS
            .iter()
            .map(|c| CodecCapability {
                codec: codec_key(*c).to_owned(),
                encode: available && codecs(*c),
            })
            .collect();
        let usable = implemented && available && codecs.iter().any(|c| c.encode);
        Self {
            backend,
            label: backend.display_name().to_owned(),
            available,
            implemented,
            usable,
            codecs,
            features,
            notes: notes.into(),
        }
    }

    pub fn supports(&self, codec: VideoCodec) -> bool {
        self.usable
            && self
                .codecs
                .iter()
                .any(|c| c.codec == codec_key(codec) && c.encode)
    }

    pub fn supported_codecs(&self) -> Vec<VideoCodec> {
        ALL_CODECS
            .into_iter()
            .filter(|c| self.supports(*c))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuDevice {
    /// Stable selector persisted in `gpu.toml` (e.g. `pci-0000:04:00.0` or `drm-renderD128`).
    pub id: String,
    pub name: String,
    pub vendor: GpuVendor,
    pub vendor_id: u32,
    pub device_id: u32,
    pub pci_bus: Option<String>,
    pub pci_driver: Option<String>,
    /// DRM render node path, e.g. `/dev/dri/renderD128`.
    pub drm_node: Option<String>,
    /// Vulkan physical device index (matches FFmpeg `av_hwdevice_ctx_create(..., "N", ...)`).
    pub vulkan_device_index: Option<u32>,
    pub vulkan_driver: Option<String>,
    pub is_discrete: bool,
    /// Vendor adapter summary shown in Web UI.
    pub adapter_notes: String,
    pub backends: Vec<BackendCapability>,
}

impl GpuDevice {
    /// Whether this device exposes both a DRM render node and a Vulkan physical device.
    ///
    /// Waydeck's pipeline is single-GPU: the compositor's `linux-dmabuf` feedback/syncobj,
    /// XWayland glamor, desktop capture format negotiation and the encoder all run on one
    /// GPU. Devices missing either half cannot drive such a pipeline and must never be
    /// mixed with another device (which would force cross-GPU DMA-BUF copies).
    pub fn is_pipeline_ready(&self) -> bool {
        self.drm_node
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty())
            && self.vulkan_device_index.is_some()
    }

    pub fn backend(&self, backend: EncoderBackend) -> Option<&BackendCapability> {
        self.backends.iter().find(|b| b.backend == backend)
    }

    pub fn supports(&self, backend: EncoderBackend, codec: VideoCodec) -> bool {
        self.backend(backend)
            .map(|b| b.supports(codec))
            .unwrap_or(false)
    }

    pub fn usable_backends(&self) -> Vec<EncoderBackend> {
        self.backends
            .iter()
            .filter(|b| b.usable)
            .map(|b| b.backend)
            .collect()
    }
}

/// The single GPU selected for the entire Waydeck streaming pipeline.
///
/// Architecture constraint: every stage — DRM compositor + `linux-dmabuf` feedback /
/// syncobj, XWayland glamor (`DRI_PRIME`), desktop capture, Vulkan compute / DMA-BUF
/// modifiers, and the hardware encoder (Vulkan Video or VAAPI) — must use this one pair
/// of DRM render node + Vulkan physical-device index. No stage may independently select
/// or auto-fallback to another GPU, because that would force cross-GPU DMA-BUF copies
/// (or outright fail).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineGpu {
    pub device_id: String,
    pub name: String,
    pub vendor: GpuVendor,
    /// DRM render node on the selected GPU, e.g. `/dev/dri/renderD128`.
    pub drm_node: String,
    /// Vulkan physical-device index on the same GPU.
    pub vulkan_device_index: i32,
}
