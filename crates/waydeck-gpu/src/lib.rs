//! Vendor-neutral GPU & hardware-encoder abstraction for Waydeck.
//!
//! Layers:
//! - `types`: vendor / backend / codec capability model (`GpuDevice`, `BackendCapability`).
//! - `adapters`: AMD / NVIDIA / Intel / generic vendor adapters (backend priority, FFmpeg
//!   encoder names, notes; NVENC / QSV are reserved placeholders for now).
//! - `vulkan`, `vaapi`, `discovery`: probe DRM render nodes, Vulkan Video extensions and
//!   VAAPI encode profiles, then merge them into stable [`GpuDevice`] entries.
//! - `config`, `resolve`: persisted `gpu.toml` selection and auto/explicit resolution.

pub mod adapters;
pub mod config;
pub mod discovery;
pub mod resolve;
pub mod types;
pub mod vaapi;
pub mod vulkan;

pub use adapters::{VendorAdapter, adapter_for, ffmpeg_encoder_name};
pub use config::{AUTO, GpuConfig, default_gpu_config_path};
pub use discovery::{default_drm_device, discover_devices, drm_node_major_minor};
pub use resolve::{
    ResolvedGpu, device_score, find_device, pipeline_pair_from_devices, resolve_gpu,
    resolve_pipeline_pair,
};
pub use types::{
    ALL_CODECS, BackendCapability, CodecCapability, EncoderBackend, GpuDevice, GpuVendor,
    PipelineGpu, codec_key,
};
pub use vaapi::{VaapiCodecMask, probe_vaapi_codecs};
pub use vulkan::{VulkanDeviceInfo, probe_vulkan_devices};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_config_path(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "waydeck-gpu-test-{}-{}-{}.toml",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        p
    }

    #[test]
    fn vendor_mapping() {
        assert_eq!(GpuVendor::from_pci_vendor(0x1002), GpuVendor::Amd);
        assert_eq!(GpuVendor::from_pci_vendor(0x10de), GpuVendor::Nvidia);
        assert_eq!(GpuVendor::from_pci_vendor(0x8086), GpuVendor::Intel);
        assert_eq!(GpuVendor::from_pci_vendor(0x1234), GpuVendor::Other);
    }

    #[test]
    fn vendor_adapters_expose_expected_protocols() {
        let amd = adapter_for(GpuVendor::Amd);
        assert_eq!(
            amd.backend_priority(),
            &[EncoderBackend::Vulkan, EncoderBackend::Vaapi]
        );
        assert_eq!(
            amd.ffmpeg_encoder_name(EncoderBackend::Vulkan, waydeck_proto::VideoCodec::Hevc),
            Some("hevc_vulkan")
        );
        assert_eq!(
            amd.ffmpeg_encoder_name(EncoderBackend::Vaapi, waydeck_proto::VideoCodec::Av1),
            Some("av1_vaapi")
        );

        let nv = adapter_for(GpuVendor::Nvidia);
        assert_eq!(nv.backend_priority()[0], EncoderBackend::Nvenc);
        assert!(!EncoderBackend::Nvenc.is_implemented());
        assert_eq!(
            nv.ffmpeg_encoder_name(EncoderBackend::Nvenc, waydeck_proto::VideoCodec::H264),
            Some("h264_nvenc")
        );

        let intel = adapter_for(GpuVendor::Intel);
        assert_eq!(intel.backend_priority()[0], EncoderBackend::Vaapi);
        assert_eq!(
            intel.ffmpeg_encoder_name(EncoderBackend::Vaapi, waydeck_proto::VideoCodec::Hevc),
            Some("hevc_vaapi")
        );
        assert_eq!(
            intel.ffmpeg_encoder_name(EncoderBackend::Qsv, waydeck_proto::VideoCodec::Av1),
            Some("av1_qsv")
        );
        assert!(!EncoderBackend::Qsv.is_implemented());
    }

    #[test]
    fn config_roundtrip_and_normalization() {
        let path = temp_config_path("roundtrip");
        let cfg = GpuConfig::new("pci-0000:04:00.0", "VAAPI");
        cfg.save(Some(&path)).unwrap();
        let loaded = GpuConfig::load(Some(&path));
        assert_eq!(loaded.device, "pci-0000:04:00.0");
        assert_eq!(loaded.backend, "vaapi");
        let _ = std::fs::remove_file(&path);

        let fallback = GpuConfig::new("  ", "bogus");
        assert_eq!(fallback.device, "auto");
        assert_eq!(fallback.backend, "auto");
    }

    #[test]
    fn backend_parsing() {
        assert_eq!(EncoderBackend::parse_str("Vulkan"), Some(EncoderBackend::Vulkan));
        assert_eq!(EncoderBackend::parse_str("va"), Some(EncoderBackend::Vaapi));
        assert_eq!(EncoderBackend::parse_str("nvenc"), Some(EncoderBackend::Nvenc));
        assert_eq!(EncoderBackend::parse_str("qsv"), Some(EncoderBackend::Qsv));
        assert_eq!(EncoderBackend::parse_str("unknown"), None);
    }
}
