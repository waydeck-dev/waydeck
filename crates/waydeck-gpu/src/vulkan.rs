//! Vulkan physical device probing (moved out of `waydeck-server::encode::vulkan`).

use std::ffi::CStr;

use anyhow::{Context, Result};
use ash::vk;

use crate::types::GpuVendor;

#[derive(Debug, Clone)]
pub struct VulkanDeviceInfo {
    pub index: u32,
    pub name: String,
    pub driver_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub has_video_encode_h265: bool,
    pub has_video_encode_av1: bool,
    pub has_video_encode_h264: bool,
    pub has_intra_refresh: bool,
    pub has_dmabuf_import: bool,
    pub has_drm_modifier: bool,
    pub has_external_semaphore_fd: bool,
    /// DRM render node major/minor reported by `VK_EXT_physical_device_drm`.
    pub drm_render_major: Option<u32>,
    pub drm_render_minor: Option<u32>,
    /// PCI bus address (`domain:bus:device.function`) from `VK_EXT_pci_bus_info`.
    pub pci_bus: Option<String>,
}

impl VulkanDeviceInfo {
    pub fn vendor(&self) -> GpuVendor {
        GpuVendor::from_pci_vendor(self.vendor_id)
    }

    pub fn supports_codec(&self, codec: waydeck_proto::VideoCodec) -> bool {
        match codec {
            waydeck_proto::VideoCodec::H264 => self.has_video_encode_h264,
            waydeck_proto::VideoCodec::Hevc => self.has_video_encode_h265,
            waydeck_proto::VideoCodec::Av1 => self.has_video_encode_av1,
        }
    }

    pub fn has_any_video_encode(&self) -> bool {
        self.has_video_encode_h264 || self.has_video_encode_h265 || self.has_video_encode_av1
    }

    /// Zero-copy DMA-BUF import pipeline requirements in addition to Vulkan Video encode.
    pub fn has_zero_copy_import(&self) -> bool {
        self.has_dmabuf_import && self.has_drm_modifier && self.has_external_semaphore_fd
    }

    /// Whether this Vulkan physical device is backed by the given DRM render node.
    ///
    /// Uses `VK_EXT_physical_device_drm` render major/minor when the driver exposes it.
    /// Drivers without that extension return `true` here because device pairing was
    /// already performed during discovery (PCI bus / vendor:device), keeping this a
    /// mismatch guard rather than a second discovery mechanism.
    pub fn matches_drm_node(&self, drm_node: &str) -> bool {
        match (self.drm_render_major, self.drm_render_minor) {
            (Some(major), Some(minor)) => {
                crate::discovery::drm_node_major_minor(drm_node) == Some((major, minor))
            }
            _ => true,
        }
    }
}

pub fn probe_vulkan_devices() -> Result<Vec<VulkanDeviceInfo>> {
    let entry = unsafe { ash::Entry::load() }.context("failed to load libvulkan.so.1")?;
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"waydeck-probe")
        .api_version(vk::API_VERSION_1_3);
    let ici = vk::InstanceCreateInfo::default().application_info(&app_info);
    let inst = unsafe { entry.create_instance(&ici, None) }
        .context("vkCreateInstance failed during GPU probe")?;

    let phys_devs = unsafe { inst.enumerate_physical_devices() }
        .context("vkEnumeratePhysicalDevices failed")?;

    let mut out = Vec::with_capacity(phys_devs.len());
    for (idx, pdev) in phys_devs.into_iter().enumerate() {
        let exts = unsafe { inst.enumerate_device_extension_properties(pdev) }.unwrap_or_default();
        let has_ext = |target: &str| {
            exts.iter().any(|e| {
                unsafe { CStr::from_ptr(e.extension_name.as_ptr()) }
                    .to_str()
                    .map(|s| s == target)
                    .unwrap_or(false)
            })
        };

        let mut drv_props = vk::PhysicalDeviceDriverProperties::default();
        let mut pci_props = vk::PhysicalDevicePCIBusInfoPropertiesEXT::default();
        let mut drm_props = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let props = {
            let mut props2 = vk::PhysicalDeviceProperties2::default()
                .push_next(&mut drv_props)
                .push_next(&mut pci_props)
                .push_next(&mut drm_props);
            unsafe { inst.get_physical_device_properties2(pdev, &mut props2) };
            props2.properties
        };

        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let driver_name = unsafe { CStr::from_ptr(drv_props.driver_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();

        let has_drm = has_ext("VK_EXT_physical_device_drm");
        let (drm_render_major, drm_render_minor) = if has_drm && drm_props.has_render == vk::TRUE {
            (
                Some(drm_props.render_major.max(0) as u32),
                Some(drm_props.render_minor.max(0) as u32),
            )
        } else {
            (None, None)
        };

        let pci_bus = if has_ext("VK_EXT_pci_bus_info") {
            Some(format!(
                "{:04x}:{:02x}:{:02x}.{:x}",
                pci_props.pci_domain,
                pci_props.pci_bus,
                pci_props.pci_device,
                pci_props.pci_function
            ))
        } else {
            None
        };

        out.push(VulkanDeviceInfo {
            index: idx as u32,
            name,
            driver_name,
            vendor_id: props.vendor_id,
            device_id: props.device_id,
            has_video_encode_h265: has_ext("VK_KHR_video_encode_h265"),
            has_video_encode_av1: has_ext("VK_KHR_video_encode_av1"),
            has_video_encode_h264: has_ext("VK_KHR_video_encode_h264"),
            has_intra_refresh: has_ext("VK_KHR_video_encode_intra_refresh"),
            has_dmabuf_import: has_ext("VK_EXT_external_memory_dma_buf"),
            has_drm_modifier: has_ext("VK_EXT_image_drm_format_modifier"),
            has_external_semaphore_fd: has_ext("VK_KHR_external_semaphore_fd"),
            drm_render_major,
            drm_render_minor,
            pci_bus,
        });
    }

    unsafe { inst.destroy_instance(None) };
    Ok(out)
}
