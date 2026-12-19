//! Resolve a [`GpuConfig`] (auto or explicit device + backend) against discovered devices.

use anyhow::{bail, Result};
use waydeck_proto::VideoCodec;

use crate::adapters::{adapter_for, ffmpeg_encoder_name};
use crate::config::GpuConfig;
use crate::types::{BackendCapability, EncoderBackend, GpuDevice, GpuVendor, PipelineGpu};

#[derive(Debug, Clone)]
pub struct ResolvedGpu {
    pub device: GpuDevice,
    pub backend: EncoderBackend,
}

impl ResolvedGpu {
    pub fn gpu_name(&self) -> &str {
        &self.device.name
    }

    pub fn backend_cap(&self) -> Option<&BackendCapability> {
        self.device.backend(self.backend)
    }

    pub fn drm_device(&self) -> Option<&str> {
        self.device.drm_node.as_deref()
    }

    pub fn vulkan_device_index(&self) -> Option<i32> {
        self.device.vulkan_device_index.map(|i| i as i32)
    }

    pub fn supports_codec(&self, codec: VideoCodec) -> bool {
        self.device.supports(self.backend, codec)
    }

    /// FFmpeg encoder name for the negotiated codec (e.g. `hevc_vulkan`).
    pub fn ffmpeg_encoder(&self, codec: VideoCodec) -> Option<&'static str> {
        if !self.supports_codec(codec) {
            return None;
        }
        ffmpeg_encoder_name(self.device.vendor, self.backend, codec)
    }

    /// HEVC encoder label if supported, otherwise the first supported codec's encoder.
    pub fn default_encoder_name(&self) -> String {
        for codec in [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264] {
            if let Some(name) = self.ffmpeg_encoder(codec) {
                return name.to_owned();
            }
        }
        ffmpeg_encoder_name(self.device.vendor, self.backend, VideoCodec::Hevc)
            .unwrap_or("unknown")
            .to_owned()
    }

    pub fn vendor(&self) -> GpuVendor {
        self.device.vendor
    }

    pub fn adapter_notes(&self) -> &str {
        &self.device.adapter_notes
    }

    /// The single GPU pair used by every stage of the streaming pipeline.
    ///
    /// Resolution has already verified that the chosen device exposes both a DRM render
    /// node and a Vulkan physical device; this remains fallible as a defense-in-depth
    /// check for hand-built values so no caller can accidentally mix GPUs.
    pub fn pipeline_gpu(&self) -> Result<PipelineGpu> {
        pipeline_gpu_from_device(&self.device)
    }
}

fn pipeline_gpu_from_device(device: &GpuDevice) -> Result<PipelineGpu> {
    let Some(drm_node) = device
        .drm_node
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        bail!(
            "GPU {} ({}) 缺少 DRM render node：Waydeck 单 GPU 管线要求合成器、桌面捕获与编码器使用同一张 GPU，禁止跨卡拷贝",
            device.name,
            device.id
        );
    };
    let Some(vk_index) = device.vulkan_device_index else {
        bail!(
            "GPU {} ({}) 未匹配到 Vulkan 物理设备：Waydeck 单 GPU 管线要求同一张 GPU 同时提供 DRM render node 与 Vulkan 设备（禁止跨卡拷贝）",
            device.name,
            device.id
        );
    };
    let vulkan_device_index = i32::try_from(vk_index).map_err(|_| {
        anyhow::anyhow!("Vulkan 物理设备索引 {} 超出支持范围", vk_index)
    })?;
    Ok(PipelineGpu {
        device_id: device.id.clone(),
        name: device.name.clone(),
        vendor: device.vendor,
        drm_node: drm_node.to_owned(),
        vulkan_device_index,
    })
}

/// Validate/normalize a DRM render node + optional Vulkan physical-device index into
/// one single-GPU pipeline pair.
///
/// `drm_device` accepts any selector understood by [`find_device`] (full render node
/// path, node basename, PCI bus or device id). When `vulkan_device_index` is `None`,
/// the index paired with that DRM node during discovery is filled in; when provided,
/// both must belong to the same [`GpuDevice`]. Mismatches are rejected instead of
/// silently falling back to another GPU (which would force cross-GPU copies).
pub fn pipeline_pair_from_devices(
    devices: &[GpuDevice],
    drm_device: &str,
    vulkan_device_index: Option<i32>,
) -> Result<PipelineGpu> {
    let selector = drm_device.trim();
    if selector.is_empty() {
        bail!("DRM render node 为空：无法确定单 GPU 管线使用的显卡");
    }
    let Some(device) = find_device(devices, selector) else {
        bail!(
            "未找到 DRM render node / GPU `{}` 对应的设备（已探测：{}）",
            selector,
            if devices.is_empty() {
                "无".to_owned()
            } else {
                devices
                    .iter()
                    .map(|d| d.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
    };
    let pair = pipeline_gpu_from_device(device)?;
    let Some(idx) = vulkan_device_index else {
        return Ok(pair);
    };
    if idx < 0 {
        bail!("Vulkan 物理设备索引 {} 非法", idx);
    }
    let vk_device = devices
        .iter()
        .find(|d| d.vulkan_device_index == Some(idx as u32));
    let Some(vk_device) = vk_device else {
        bail!(
            "未找到 Vulkan 物理设备索引 {}（已探测：{}）",
            idx,
            devices
                .iter()
                .map(|d| format!(
                    "{}={}",
                    d.id,
                    d.vulkan_device_index
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "-".into())
                ))
                .collect::<Vec<_>>()
                .join(", ")
        );
    };
    if vk_device.id != device.id {
        bail!(
            "DRM 节点 `{}`（{}）与 Vulkan 设备索引 {}（{}）不属于同一张 GPU：Waydeck 管线只允许选择一张显卡，禁止跨显卡拷贝",
            pair.drm_node,
            device.name,
            idx,
            vk_device.name
        );
    }
    Ok(PipelineGpu {
        vulkan_device_index: idx,
        ..pair
    })
}

/// Discover hardware and normalize a DRM node + optional Vulkan index into a
/// single-GPU pipeline pair.
pub fn resolve_pipeline_pair(
    drm_device: &str,
    vulkan_device_index: Option<i32>,
) -> Result<PipelineGpu> {
    let devices = crate::discovery::discover_devices();
    pipeline_pair_from_devices(&devices, drm_device, vulkan_device_index)
}

/// Resolve a user device selector (id, DRM node, node basename, PCI address,
/// `vulkan:<idx>`, `vk:<idx>` or bare index) to a device.
pub fn find_device<'a>(devices: &'a [GpuDevice], selector: &str) -> Option<&'a GpuDevice> {
    let sel = selector.trim();
    if sel.is_empty() || sel.eq_ignore_ascii_case("auto") {
        return None;
    }
    if let Some(rest) = sel.strip_prefix("vulkan:").or_else(|| sel.strip_prefix("vk:")) {
        if let Ok(idx) = rest.trim().parse::<u32>() {
            return devices
                .iter()
                .find(|d| d.vulkan_device_index == Some(idx));
        }
    }
    if let Ok(idx) = sel.parse::<u32>() {
        if let Some(dev) = devices.iter().find(|d| d.vulkan_device_index == Some(idx)) {
            return Some(dev);
        }
    }
    devices.iter().find(|d| {
        d.id.eq_ignore_ascii_case(sel)
            || d.pci_bus
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(sel))
            || d.drm_node.as_deref().is_some_and(|node| {
                node == sel || node.rsplit('/').next() == Some(sel)
            })
    })
}

/// Heuristic auto-selection score. Capability-driven, with vendor adapter priority order
/// deciding which usable backend represents a device.
pub fn device_score(device: &GpuDevice, backend_filter: Option<EncoderBackend>) -> i32 {
    if !device.is_pipeline_ready() {
        // Single-GPU pipeline requires both the DRM render node and Vulkan device on the
        // same physical GPU; a device missing either half can never drive the pipeline.
        return i32::MIN;
    }
    let adapter = adapter_for(device.vendor);
    let mut best = i32::MIN;
    for (rank, &backend) in adapter.backend_priority().iter().enumerate() {
        if let Some(want) = backend_filter
            && want != backend
        {
            continue;
        }
        let Some(cap) = device.backend(backend) else {
            continue;
        };
        if !cap.usable {
            continue;
        }
        let mut score = 50 + (30 - (rank as i32) * 10).max(0);
        if cap.supports(VideoCodec::Hevc) {
            score += 60;
        }
        if cap.supports(VideoCodec::Av1) {
            score += 15;
        }
        if cap.supports(VideoCodec::H264) {
            score += 5;
        }
        if cap.features.iter().any(|f| f == "zero_copy_dmabuf") {
            score += 15;
        }
        if cap.features.iter().any(|f| f == "intra_refresh") {
            score += 5;
        }
        best = best.max(score);
    }
    if best == i32::MIN {
        return i32::MIN;
    }
    if device.is_discrete {
        // Prefer a discrete GPU over an iGPU when capabilities tie (e.g. both expose
        // the same VAAPI encode profiles).
        best += 20;
    }
    best
}

fn choose_backend(device: &GpuDevice, requested: Option<EncoderBackend>) -> Result<EncoderBackend> {
    let adapter = adapter_for(device.vendor);
    if let Some(backend) = requested {
        let Some(cap) = device.backend(backend) else {
            bail!(
                "GPU {} ({}) 不支持编码后端 {}",
                device.name,
                device.id,
                backend.display_name()
            );
        };
        if !cap.implemented {
            bail!(
                "编码后端 {} 在 Waydeck 中尚未实现（预留接口）",
                backend.display_name()
            );
        }
        if !cap.usable {
            bail!(
                "GPU {} 无法使用 {}：{}",
                device.name,
                backend.display_name(),
                if cap.notes.is_empty() {
                    "驱动未探测到可用编码能力"
                } else {
                    cap.notes.as_str()
                }
            );
        }
        return Ok(backend);
    }

    for &backend in adapter.backend_priority() {
        if let Some(cap) = device.backend(backend)
            && cap.usable
        {
            return Ok(backend);
        }
    }
    let details: Vec<String> = adapter
        .candidate_backends()
        .iter()
        .filter_map(|b| device.backend(*b).map(|c| format!("{}: {}", b.display_name(), c.notes)))
        .collect();
    bail!(
        "GPU {} ({}) 没有可用的 Waydeck 编码后端。{}",
        device.name,
        device.id,
        details.join("；")
    )
}

pub fn resolve_gpu(devices: &[GpuDevice], cfg: &GpuConfig) -> Result<ResolvedGpu> {
    let cfg = cfg.clone().normalized();
    let requested_backend = cfg.requested_backend();
    if let Some(backend) = requested_backend
        && !backend.is_implemented()
    {
        bail!(
            "编码后端 {} 在 Waydeck 中尚未实现（预留接口）",
            backend.display_name()
        );
    }

    let device = if cfg.device == "auto" {
        devices
            .iter()
            .filter(|d| device_score(d, requested_backend) != i32::MIN)
            .max_by_key(|d| device_score(d, requested_backend))
            .cloned()
            .ok_or_else(|| {
                let wanted = requested_backend
                    .map(|b| format!("（要求后端 {}）", b.display_name()))
                    .unwrap_or_default();
                anyhow::anyhow!(
                    "未找到可用的 GPU 编码后端{wanted}：已探测 {} 个设备{}；单 GPU 管线要求同一张显卡同时具备 DRM render node 与 Vulkan 物理设备",
                    devices.len(),
                    if devices.is_empty() {
                        "；请检查 /dev/dri 与 Vulkan/VAAPI 驱动".to_owned()
                    } else {
                        format!(
                            "（{}）",
                            devices
                                .iter()
                                .map(|d| d.name.as_str())
                                .collect::<Vec<_>>()
                                .join("、")
                        )
                    }
                )
            })?
    } else {
        find_device(devices, &cfg.device)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "未找到指定的 GPU 设备 `{}`（已探测：{}）",
                    cfg.device,
                    if devices.is_empty() {
                        "无".to_owned()
                    } else {
                        devices
                            .iter()
                            .map(|d| d.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                )
            })?
    };

    // Explicit selections also have to be pipeline-complete: reject DRM-only or
    // Vulkan-only entries instead of later letting a stage auto-pick another GPU.
    pipeline_gpu_from_device(&device)?;
    let backend = choose_backend(&device, requested_backend)?;
    Ok(ResolvedGpu { device, backend })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CodecCapability, EncoderBackend, GpuDevice, GpuVendor};

    fn cap(backend: EncoderBackend, codecs: &[VideoCodec], features: &[&str]) -> BackendCapability {
        let implemented = backend.is_implemented();
        let codecs_vec: Vec<CodecCapability> = crate::types::ALL_CODECS
            .iter()
            .map(|c| CodecCapability {
                codec: crate::types::codec_key(*c).to_owned(),
                encode: implemented && codecs.contains(c),
            })
            .collect();
        let usable = implemented && codecs_vec.iter().any(|c| c.encode);
        BackendCapability {
            backend,
            label: backend.display_name().to_owned(),
            available: !codecs.is_empty(),
            implemented,
            usable,
            codecs: codecs_vec,
            features: features.iter().map(|s| s.to_string()).collect(),
            notes: "test".into(),
        }
    }

    fn device(
        id: &str,
        name: &str,
        vendor: GpuVendor,
        drm: Option<&str>,
        vk_idx: Option<u32>,
        discrete: bool,
        backends: Vec<BackendCapability>,
    ) -> GpuDevice {
        GpuDevice {
            id: id.into(),
            name: name.into(),
            vendor,
            vendor_id: 0,
            device_id: 0,
            pci_bus: Some(id.trim_start_matches("pci-").to_owned()),
            pci_driver: None,
            drm_node: drm.map(str::to_owned),
            vulkan_device_index: vk_idx,
            vulkan_driver: None,
            is_discrete: discrete,
            adapter_notes: adapter_for(vendor).notes().into(),
            backends,
        }
    }

    fn sample_devices() -> Vec<GpuDevice> {
        vec![
            device(
                "pci-0000:04:00.0",
                "AMD Radeon RX 9070 GRE",
                GpuVendor::Amd,
                Some("/dev/dri/renderD128"),
                Some(0),
                true,
                vec![
                    cap(
                        EncoderBackend::Vulkan,
                        &[VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
                        &["zero_copy_dmabuf", "intra_refresh"],
                    ),
                    cap(
                        EncoderBackend::Vaapi,
                        &[VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
                        &[],
                    ),
                ],
            ),
            device(
                "pci-0000:00:02.0",
                "Intel Graphics (ARL)",
                GpuVendor::Intel,
                Some("/dev/dri/renderD129"),
                Some(1),
                false,
                vec![
                    cap(
                        EncoderBackend::Vaapi,
                        &[VideoCodec::H264, VideoCodec::Hevc],
                        &[],
                    ),
                    BackendCapability::placeholder(EncoderBackend::Vulkan, "no encode"),
                    BackendCapability::placeholder(EncoderBackend::Qsv, "reserved"),
                ],
            ),
            device(
                "pci-0000:01:00.0",
                "NVIDIA GeForce RTX",
                GpuVendor::Nvidia,
                Some("/dev/dri/renderD130"),
                Some(2),
                true,
                vec![
                    BackendCapability::placeholder(EncoderBackend::Nvenc, "reserved"),
                    BackendCapability::placeholder(EncoderBackend::Vulkan, "no encode"),
                    BackendCapability::placeholder(EncoderBackend::Vaapi, "not supported"),
                ],
            ),
        ]
    }

    #[test]
    fn auto_selects_discrete_vulkan_amd() {
        let devs = sample_devices();
        let resolved = resolve_gpu(&devs, &GpuConfig::default()).unwrap();
        assert_eq!(resolved.device.id, "pci-0000:04:00.0");
        assert_eq!(resolved.backend, EncoderBackend::Vulkan);
        assert_eq!(resolved.default_encoder_name(), "hevc_vulkan");
        assert_eq!(resolved.vulkan_device_index(), Some(0));
        assert_eq!(resolved.drm_device(), Some("/dev/dri/renderD128"));
    }

    #[test]
    fn explicit_device_and_backend_selection() {
        let devs = sample_devices();
        let cfg = GpuConfig::new("renderD129", "vaapi");
        let resolved = resolve_gpu(&devs, &cfg).unwrap();
        assert_eq!(resolved.device.name, "Intel Graphics (ARL)");
        assert_eq!(resolved.backend, EncoderBackend::Vaapi);
        assert!(resolved.supports_codec(VideoCodec::Hevc));
        assert!(!resolved.supports_codec(VideoCodec::Av1));
        assert_eq!(resolved.default_encoder_name(), "hevc_vaapi");
    }

    #[test]
    fn selector_aliases_match_device() {
        let devs = sample_devices();
        assert_eq!(find_device(&devs, "pci-0000:00:02.0").unwrap().vendor, GpuVendor::Intel);
        assert_eq!(find_device(&devs, "/dev/dri/renderD128").unwrap().vendor, GpuVendor::Amd);
        assert_eq!(find_device(&devs, "vulkan:2").unwrap().vendor, GpuVendor::Nvidia);
        assert!(find_device(&devs, "auto").is_none());
    }

    #[test]
    fn unimplemented_backend_is_rejected() {
        let devs = sample_devices();
        let cfg = GpuConfig::new("pci-0000:01:00.0", "nvenc");
        let err = resolve_gpu(&devs, &cfg).unwrap_err().to_string();
        assert!(err.contains("NVENC") && err.contains("尚未实现"), "{err}");
        // Even with automatic device selection, reserved backends fail early with a clear error.
        let cfg = GpuConfig::new("auto", "qsv");
        let err = resolve_gpu(&devs, &cfg).unwrap_err().to_string();
        assert!(err.contains("QSV") && err.contains("尚未实现"), "{err}");
    }

    #[test]
    fn unavailable_codec_backend_errors_with_notes() {
        let devs = sample_devices();
        let cfg = GpuConfig::new("pci-0000:00:02.0", "vulkan");
        let err = resolve_gpu(&devs, &cfg).unwrap_err().to_string();
        assert!(err.contains("Vulkan Video") && err.contains("no encode"), "{err}");
    }

    #[test]
    fn explicit_backend_with_auto_device_scores_matching_backends() {
        let devs = sample_devices();
        let cfg = GpuConfig::new("auto", "vaapi");
        let resolved = resolve_gpu(&devs, &cfg).unwrap();
        // AMD VAAPI (HEVC+AV1+discrete) outranks Intel VAAPI (HEVC only).
        assert_eq!(resolved.device.vendor, GpuVendor::Amd);
        assert_eq!(resolved.backend, EncoderBackend::Vaapi);
    }

    #[test]
    fn discrete_device_wins_capability_tie_for_explicit_backend() {
        let amd = device(
            "pci-0000:04:00.0",
            "AMD dGPU",
            GpuVendor::Amd,
            Some("/dev/dri/renderD128"),
            Some(0),
            true,
            vec![cap(
                EncoderBackend::Vaapi,
                &[VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
                &[],
            )],
        );
        let intel = device(
            "pci-0000:00:02.0",
            "Intel iGPU",
            GpuVendor::Intel,
            Some("/dev/dri/renderD129"),
            Some(1),
            false,
            vec![cap(
                EncoderBackend::Vaapi,
                &[VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
                &[],
            )],
        );
        // Order Intel first to prove the tie-break is not insertion order.
        let devs = vec![intel, amd];
        let resolved = resolve_gpu(&devs, &GpuConfig::new("auto", "vaapi")).unwrap();
        assert_eq!(resolved.device.vendor, GpuVendor::Amd);
    }

    #[test]
    fn unknown_device_errors() {
        let devs = sample_devices();
        let cfg = GpuConfig::new("pci-0000:99:00.0", "auto");
        let err = resolve_gpu(&devs, &cfg).unwrap_err().to_string();
        assert!(err.contains("未找到指定的 GPU 设备"), "{err}");
    }

    #[test]
    fn pipeline_requires_same_gpu_with_drm_and_vulkan() {
        let mut devs = sample_devices();
        // DRM-only (VAAPI-capable) and Vulkan-only entries cannot form the pipeline.
        devs.push(device(
            "pci-0000:05:00.0",
            "AMD VAAPI only",
            GpuVendor::Amd,
            Some("/dev/dri/renderD130"),
            None,
            true,
            vec![cap(
                EncoderBackend::Vaapi,
                &[VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
                &[],
            )],
        ));
        devs.push(device(
            "vulkan-3",
            "Vulkan only",
            GpuVendor::Amd,
            None,
            Some(3),
            true,
            vec![cap(
                EncoderBackend::Vulkan,
                &[VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
                &["zero_copy_dmabuf"],
            )],
        ));

        // Auto still picks the main AMD which has both halves.
        let resolved = resolve_gpu(&devs, &GpuConfig::default()).unwrap();
        assert_eq!(resolved.device.id, "pci-0000:04:00.0");
        let pair = resolved.pipeline_gpu().unwrap();
        assert_eq!(pair.device_id, "pci-0000:04:00.0");
        assert_eq!(pair.drm_node, "/dev/dri/renderD128");
        assert_eq!(pair.vulkan_device_index, 0);

        let err = resolve_gpu(&devs, &GpuConfig::new("pci-0000:05:00.0", "auto"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Vulkan") && err.contains("禁止跨卡拷贝"), "{err}");
        let err = resolve_gpu(&devs, &GpuConfig::new("vulkan:3", "vulkan"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("DRM") && err.contains("禁止跨卡拷贝"), "{err}");
    }

    #[test]
    fn pipeline_pair_normalizes_and_rejects_cross_gpu_mix() {
        let devs = sample_devices();
        let pair = pipeline_pair_from_devices(&devs, "/dev/dri/renderD129", None).unwrap();
        assert_eq!(pair.device_id, "pci-0000:00:02.0");
        assert_eq!(pair.drm_node, "/dev/dri/renderD129");
        assert_eq!(pair.vulkan_device_index, 1);

        let same = pipeline_pair_from_devices(&devs, "renderD129", Some(1)).unwrap();
        assert_eq!(same, pair);

        // renderD129 belongs to Intel (vk 1); pairing it with AMD vk 0 must fail.
        let err = pipeline_pair_from_devices(&devs, "/dev/dri/renderD129", Some(0))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("不属于同一张 GPU") && err.contains("禁止跨显卡拷贝"),
            "{err}"
        );
    }
}
