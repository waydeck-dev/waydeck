//! Hardware discovery: DRM render nodes (sysfs) + Vulkan + VAAPI capabilities merged into
//! a vendor-neutral [`GpuDevice`] list.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use tracing::{debug, warn};
use waydeck_proto::VideoCodec;

use crate::adapters::adapter_for;
use crate::types::{
    BackendCapability, EncoderBackend, GpuDevice, GpuVendor,
};
use crate::vaapi::probe_vaapi_codecs;
use crate::vulkan::{VulkanDeviceInfo, probe_vulkan_devices};

const DRM_CLASS_DIR: &str = "/sys/class/drm";

#[derive(Debug, Clone)]
struct DrmNodeInfo {
    node_name: String,
    node_path: String,
    major: u32,
    minor: u32,
    vendor_id: u32,
    device_id: u32,
    pci_bus: Option<String>,
    driver: Option<String>,
    boot_vga: Option<bool>,
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn parse_hex_u32(s: &str) -> Option<u32> {
    let t = s.trim();
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    u32::from_str_radix(t, 16).ok()
}

fn read_uevent(dir: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(raw) = read_trimmed(&dir.join("uevent")) else {
        return map;
    };
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    map
}

/// Read a DRM render node's `(major, minor)` device numbers from its metadata.
pub fn drm_node_major_minor(node: &str) -> Option<(u32, u32)> {
    let meta = std::fs::metadata(node).ok()?;
    let rdev = meta.rdev();
    // Linux dev_t encoding (same as gnu_dev_major/minor in glibc).
    let major = (((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff)) as u32;
    let minor = ((rdev & 0xff) | ((rdev >> 12) & !0xff)) as u32;
    Some((major, minor))
}

fn scan_drm_nodes() -> Vec<DrmNodeInfo> {
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return Vec::new();
    };
    let mut nodes = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(node_name) = file_name.to_str() else {
            continue;
        };
        if !node_name.starts_with("renderD") {
            continue;
        }
        let node_path = entry.path();
        let Some((major, minor)) = drm_node_major_minor(&node_path.to_string_lossy()) else {
            continue;
        };

        let sys_dir = PathBuf::from(DRM_CLASS_DIR).join(node_name).join("device");
        let uevent = read_uevent(&sys_dir);

        let (vendor_id, device_id) = if let Some(pci_id) = uevent.get("PCI_ID") {
            match pci_id.split_once(':') {
                Some((v, d)) => (
                    parse_hex_u32(v).unwrap_or(0),
                    parse_hex_u32(d).unwrap_or(0),
                ),
                None => (0, 0),
            }
        } else {
            (
                read_trimmed(&sys_dir.join("vendor"))
                    .and_then(|s| parse_hex_u32(&s))
                    .unwrap_or(0),
                read_trimmed(&sys_dir.join("device"))
                    .and_then(|s| parse_hex_u32(&s))
                    .unwrap_or(0),
            )
        };

        let pci_bus = uevent.get("PCI_SLOT_NAME").cloned().or_else(|| {
            std::fs::canonicalize(&sys_dir)
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .filter(|name| name.contains(':'))
        });
        let driver = uevent
            .get("DRIVER")
            .cloned()
            .or_else(|| {
                std::fs::read_link(sys_dir.join("driver"))
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            });
        let boot_vga = read_trimmed(&sys_dir.join("boot_vga")).map(|s| s == "1");

        nodes.push(DrmNodeInfo {
            node_name: node_name.to_owned(),
            node_path: node_path.to_string_lossy().into_owned(),
            major,
            minor,
            vendor_id,
            device_id,
            pci_bus,
            driver,
            boot_vga,
        });
    }
    nodes.sort_by(|a, b| (a.major, a.minor).cmp(&(b.major, b.minor)));
    nodes
}

fn match_vulkan_index(
    node: &DrmNodeInfo,
    vk_devs: &[VulkanDeviceInfo],
    used: &[bool],
) -> Option<usize> {
    // 1. Exact DRM render node major:minor from VK_EXT_physical_device_drm.
    for (i, vk) in vk_devs.iter().enumerate() {
        if used.get(i).copied().unwrap_or(false) {
            continue;
        }
        if vk.drm_render_major == Some(node.major) && vk.drm_render_minor == Some(node.minor) {
            return Some(i);
        }
    }
    // 2. PCI bus address from VK_EXT_pci_bus_info.
    if let Some(slot) = &node.pci_bus {
        for (i, vk) in vk_devs.iter().enumerate() {
            if used.get(i).copied().unwrap_or(false) {
                continue;
            }
            if vk
                .pci_bus
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(slot))
            {
                return Some(i);
            }
        }
    }
    // 3. Fallback: unique matching vendor/device id.
    let mut candidates = vk_devs.iter().enumerate().filter(|(i, vk)| {
        !used.get(*i).copied().unwrap_or(false)
            && vk.vendor_id == node.vendor_id
            && (node.device_id == 0 || vk.device_id == node.device_id)
    });
    let first = candidates.next()?;
    if candidates.next().is_none() {
        Some(first.0)
    } else {
        None
    }
}

fn is_discrete_gpu(vendor: GpuVendor, _boot_vga: Option<bool>) -> bool {
    match vendor {
        GpuVendor::Nvidia => true,
        GpuVendor::Intel => false,
        // `boot_vga` only tells which GPU owns the boot VGA device; a discrete AMD GPU
        // is frequently the primary boot device, so vendor classification is more useful
        // for adapter scoring and UI labels (AMD APUs simply get the same treatment).
        GpuVendor::Amd => true,
        GpuVendor::Other => false,
    }
}

fn build_backends(
    vendor: GpuVendor,
    vk: Option<&VulkanDeviceInfo>,
    drm_node: Option<&str>,
) -> Vec<BackendCapability> {
    let adapter = adapter_for(vendor);
    adapter
        .candidate_backends()
        .iter()
        .map(|&backend| match backend {
            EncoderBackend::Vulkan => {
                let Some(vk) = vk else {
                    return BackendCapability::placeholder(
                        EncoderBackend::Vulkan,
                        "未匹配到 Vulkan 物理设备",
                    );
                };
                let has_any = vk.has_any_video_encode();
                let zero_copy = vk.has_zero_copy_import();
                let mut features = Vec::new();
                if zero_copy {
                    features.push("zero_copy_dmabuf".to_owned());
                }
                if vk.has_intra_refresh {
                    features.push("intra_refresh".to_owned());
                }
                let notes = if !has_any {
                    "驱动未暴露 VK_KHR_video_encode_* 编码扩展".to_owned()
                } else if !zero_copy {
                    "存在 Vulkan Video 编码扩展，但缺少零拷贝 DMA-BUF / DRM modifier / 外部信号量支持"
                        .to_owned()
                } else {
                    "Vulkan Video（VK_KHR_video_encode_* + DMA-BUF 零拷贝）".to_owned()
                };
                let available = has_any && zero_copy;
                BackendCapability::with_codecs(
                    EncoderBackend::Vulkan,
                    available,
                    |codec| vk.supports_codec(codec),
                    features,
                    notes,
                )
            }
            EncoderBackend::Vaapi => {
                let Some(node) = drm_node else {
                    return BackendCapability::placeholder(
                        EncoderBackend::Vaapi,
                        "缺少 DRM render node，无法使用 VAAPI",
                    );
                };
                match probe_vaapi_codecs(node) {
                    Ok(mask) => {
                        let available = mask.any();
                        let notes = if available {
                            "VAAPI（libva 探测到 H.264/HEVC/AV1 编码 profile）".to_owned()
                        } else {
                            "VAAPI 已初始化，但未探测到 H.264/HEVC/AV1 编码 profile".to_owned()
                        };
                        BackendCapability::with_codecs(
                            EncoderBackend::Vaapi,
                            available,
                            |codec| mask.supports(codec),
                            Vec::new(),
                            notes,
                        )
                    }
                    Err(e) => BackendCapability::placeholder(
                        EncoderBackend::Vaapi,
                        format!("VAAPI 探测失败：{e}"),
                    ),
                }
            }
            EncoderBackend::Nvenc => BackendCapability::placeholder(
                EncoderBackend::Nvenc,
                if vendor == GpuVendor::Nvidia {
                    "NVENC 后端预留：尚未接入 FFmpeg nvenc 编码桥（待 NVIDIA 硬件验证）"
                } else {
                    "NVENC 仅适用于 NVIDIA GPU"
                },
            ),
            EncoderBackend::Qsv => BackendCapability::placeholder(
                EncoderBackend::Qsv,
                if vendor == GpuVendor::Intel {
                    "QSV 后端预留：尚未接入 FFmpeg qsv 编码桥（待验证）"
                } else {
                    "QSV 仅适用于 Intel GPU"
                },
            ),
        })
        .collect()
}

fn build_device(
    id: String,
    name: String,
    vendor_id: u32,
    device_id: u32,
    pci_bus: Option<String>,
    pci_driver: Option<String>,
    drm_node: Option<String>,
    vk: Option<&VulkanDeviceInfo>,
    is_discrete: bool,
) -> GpuDevice {
    let vendor = GpuVendor::from_pci_vendor(vendor_id);
    let backends = build_backends(vendor, vk, drm_node.as_deref());
    GpuDevice {
        id,
        name,
        vendor,
        vendor_id,
        device_id,
        pci_bus,
        pci_driver,
        drm_node,
        vulkan_device_index: vk.map(|d| d.index),
        vulkan_driver: vk.map(|d| d.driver_name.clone()),
        is_discrete,
        adapter_notes: adapter_for(vendor).notes().to_owned(),
        backends,
    }
}

/// Probe all GPUs visible to Vulkan and DRM/VAAPI.
///
/// Failures in one subsystem are non-fatal: a machine with no Vulkan still reports VAAPI
/// devices, and a machine with no DRM nodes still reports Vulkan devices.
pub fn discover_devices() -> Vec<GpuDevice> {
    let drm_nodes = scan_drm_nodes();
    let vk_devs = match probe_vulkan_devices() {
        Ok(d) => d,
        Err(e) => {
            debug!(error = %e, "Vulkan GPU probe unavailable; falling back to DRM/VAAPI only");
            Vec::new()
        }
    };

    let mut used = vec![false; vk_devs.len()];
    let mut devices = Vec::new();

    for node in &drm_nodes {
        let matched = match_vulkan_index(node, &vk_devs, &used);
        if let Some(idx) = matched {
            used[idx] = true;
        }
        let vk = matched.map(|idx| &vk_devs[idx]);
        let vendor = GpuVendor::from_pci_vendor(node.vendor_id);
        let name = vk
            .map(|d| d.name.clone())
            .unwrap_or_else(|| {
                format!(
                    "{} GPU ({})",
                    vendor.display_name(),
                    node.pci_bus
                        .as_deref()
                        .unwrap_or(node.node_name.as_str())
                )
            });
        let id = match &node.pci_bus {
            Some(slot) => format!("pci-{slot}"),
            None => format!("drm-{}", node.node_name),
        };
        devices.push(build_device(
            id,
            name,
            node.vendor_id,
            node.device_id,
            node.pci_bus.clone(),
            node.driver.clone(),
            Some(node.node_path.clone()),
            vk,
            is_discrete_gpu(vendor, node.boot_vga),
        ));
    }

    // Vulkan devices that did not map to a DRM render node (unusual, but possible in
    // containers / software Vulkan setups). Keep them visible so they can still be selected.
    for (idx, vk) in vk_devs.iter().enumerate() {
        if used.get(idx).copied().unwrap_or(false) {
            continue;
        }
        let vendor = vk.vendor();
        let id = format!("vulkan-{}", vk.index);
        let vendor_id = if vk.vendor_id != 0 {
            vk.vendor_id
        } else {
            // A software Vulkan device with no meaningful vendor id.
            0
        };
        let device_id = vk.device_id;
        devices.push(build_device(
            id,
            vk.name.clone(),
            vendor_id,
            device_id,
            vk.pci_bus.clone(),
            None,
            None,
            Some(vk),
            is_discrete_gpu(vendor, None),
        ));
    }

    if devices.is_empty() {
        warn!("no GPU devices discovered via DRM or Vulkan");
    }
    devices
}

/// Best DRM render node for callers that still need a sensible default (e.g. MCP debug
/// sessions). Prefers the auto-resolved GPU, otherwise the first render node, otherwise
/// `/dev/dri/renderD128`.
pub fn default_drm_device() -> String {
    let devices = discover_devices();
    if let Ok(resolved) = crate::resolve::resolve_gpu(&devices, &crate::config::GpuConfig::default())
        && let Some(node) = resolved.drm_device()
    {
        return node.to_owned();
    }
    devices
        .iter()
        .filter_map(|d| d.drm_node.clone())
        .next()
        .unwrap_or_else(|| "/dev/dri/renderD128".to_owned())
}

/// Codec helper used by tests and UI labels.
pub fn supported_codec_keys(device: &GpuDevice, backend: EncoderBackend) -> Vec<VideoCodec> {
    device
        .backend(backend)
        .map(|b| b.supported_codecs())
        .unwrap_or_default()
}
