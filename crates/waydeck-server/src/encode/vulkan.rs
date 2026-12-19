use std::ffi::{c_char, c_int, c_void, CStr};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use ash::vk;
use waydeck_proto::{PixelFormat, VideoCodec};
use tracing::debug;

use crate::compositor::SurfaceColorSpace;
use crate::encode::{ffi, DmabufDescriptor, EncoderConfig, VulkanDeviceInfo};
use crate::osd::OverlayFrame;

const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
const DRM_FORMAT_ABGR2101010: u32 = u32::from_le_bytes(*b"AB30");
const DRM_FORMAT_XBGR2101010: u32 = u32::from_le_bytes(*b"XB30");
const DRM_FORMAT_ARGB2101010: u32 = u32::from_le_bytes(*b"AR30");
const DRM_FORMAT_XRGB2101010: u32 = u32::from_le_bytes(*b"XR30");
const DRM_FORMAT_ABGR16161616F: u32 = u32::from_le_bytes(*b"AB4H");
const DRM_FORMAT_XBGR16161616F: u32 = u32::from_le_bytes(*b"XB4H");
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/* ---- Exact FFmpeg libavutil 61 (n9.1) `hwcontext_vulkan.h` C ABI structs ---- */

#[repr(C)]
#[derive(Copy, Clone)]
struct AvVulkanDeviceQueueFamily {
    idx: c_int,
    num: c_int,
    flags: vk::QueueFlags,
    video_caps: vk::VideoCodecOperationFlagsKHR,
}

#[repr(C)]
struct AvVulkanDeviceContext {
    alloc: *const vk::AllocationCallbacks<'static>,
    get_proc_addr: vk::PFN_vkGetInstanceProcAddr,
    inst: vk::Instance,
    phys_dev: vk::PhysicalDevice,
    act_dev: vk::Device,
    device_features: vk::PhysicalDeviceFeatures2<'static>,
    enabled_inst_extensions: *const *const c_char,
    nb_enabled_inst_extensions: c_int,
    enabled_dev_extensions: *const *const c_char,
    nb_enabled_dev_extensions: c_int,
    lock_queue: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
    unlock_queue: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
    qf: [AvVulkanDeviceQueueFamily; 64],
    nb_qf: c_int,
    queue_flags: vk::DeviceQueueCreateFlags,
}

#[repr(C)]
struct AvVulkanFramesContext {
    tiling: vk::ImageTiling,
    usage: vk::ImageUsageFlags,
    create_pnext: *mut c_void,
    alloc_pnext: [*mut c_void; 8],
    flags: u32, // enum AVVkFrameFlags (verified sizeof == 4 on x86_64 Linux)
    img_flags: vk::ImageCreateFlags,
    format: [vk::Format; 8],
    nb_layers: c_int,
    lock_frame: Option<unsafe extern "C" fn(*mut c_void, *mut AvVkFrame)>,
    unlock_frame: Option<unsafe extern "C" fn(*mut c_void, *mut AvVkFrame)>,
}

#[repr(C)]
struct AvVkFrame {
    img: [vk::Image; 8],
    tiling: vk::ImageTiling,
    mem: [vk::DeviceMemory; 8],
    size: [usize; 8],
    flags: vk::MemoryPropertyFlags,
    access: [vk::AccessFlags2; 8],
    layout: [vk::ImageLayout; 8],
    sem: [vk::Semaphore; 8],
    sem_value: [u64; 8],
    offset: [isize; 8],
    queue_family: [u32; 8],
    internal: *mut c_void,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct TestPatternPush {
    width: u32,
    height: u32,
    frame_id: u32,
    fps: u32,
    color_mode: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct BgraToYuvPush {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    color_mode: u32,
    swizzle_mode: u32,
    cursor_x: i32,
    cursor_y: i32,
    src_transfer: u32,
    src_is_linear: u32,
    src_format: u32,
    src_stride: u32,
    src_offset: u32,
    overlay_on: u32,
}

fn linear_format_mode(fourcc: u32) -> u32 {
    match fourcc {
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 => 0, // BGRA8 in memory
        DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888 => 1, // RGBA8 in memory
        DRM_FORMAT_ABGR2101010 | DRM_FORMAT_XBGR2101010 => 2,
        DRM_FORMAT_ARGB2101010 | DRM_FORMAT_XRGB2101010 => 3,
        DRM_FORMAT_ABGR16161616F | DRM_FORMAT_XBGR16161616F => 4,
        _ => 0,
    }
}

fn select_src_transfer(dst_fmt: PixelFormat, src_cs: SurfaceColorSpace) -> u32 {
    if dst_fmt.is_hdr() {
        match src_cs {
            SurfaceColorSpace::Hdr10Pq => 0,     // already BT.2020 PQ
            SurfaceColorSpace::Sdr => 1,         // sRGB -> BT.2020 PQ (203 nits)
            SurfaceColorSpace::ScRgbLinear => 2, // scRGB (80 nits) -> BT.2020 PQ
            SurfaceColorSpace::HdrHlg => 3,      // HLG -> BT.2020 PQ
        }
    } else {
        match src_cs {
            SurfaceColorSpace::Sdr => 0,
            SurfaceColorSpace::Hdr10Pq | SurfaceColorSpace::HdrHlg => 4, // PQ -> SDR tone-map
            SurfaceColorSpace::ScRgbLinear => 5,                         // scRGB -> SDR tone-map
        }
    }
}

fn as_u8_slice<T: Copy>(val: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts(val as *const T as *const u8, std::mem::size_of::<T>()) }
}

fn map_drm_fourcc(fourcc: u32) -> (vk::Format, u32) {
    match fourcc {
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 => (vk::Format::B8G8R8A8_UNORM, 0),
        DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888 => (vk::Format::R8G8B8A8_UNORM, 0),
        DRM_FORMAT_ABGR2101010 | DRM_FORMAT_XBGR2101010 => {
            (vk::Format::A2B10G10R10_UNORM_PACK32, 0)
        }
        DRM_FORMAT_ARGB2101010 | DRM_FORMAT_XRGB2101010 => {
            (vk::Format::A2R10G10B10_UNORM_PACK32, 0)
        }
        DRM_FORMAT_ABGR16161616F | DRM_FORMAT_XBGR16161616F => {
            (vk::Format::R16G16B16A16_SFLOAT, 0)
        }
        _ => (vk::Format::B8G8R8A8_UNORM, 0),
    }
}

pub fn probe_devices() -> Result<Vec<VulkanDeviceInfo>> {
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
        let mut drv_props = vk::PhysicalDeviceDriverProperties::default();
        let props = {
            let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drv_props);
            unsafe { inst.get_physical_device_properties2(pdev, &mut props2) };
            props2.properties
        };

        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let driver_name = unsafe { CStr::from_ptr(drv_props.driver_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();

        let exts = unsafe { inst.enumerate_device_extension_properties(pdev) }.unwrap_or_default();
        let has_ext = |target: &str| {
            exts.iter().any(|e| {
                unsafe { CStr::from_ptr(e.extension_name.as_ptr()) }
                    .to_str()
                    .map(|s| s == target)
                    .unwrap_or(false)
            })
        };

        out.push(VulkanDeviceInfo {
            index: idx as u32,
            name,
            driver_name,
            vendor_id: props.vendor_id,
            device_id: props.device_id,
            has_video_encode_h265: has_ext("VK_KHR_video_encode_h265"),
            has_video_encode_av1: has_ext("VK_KHR_video_encode_av1"),
            has_intra_refresh: has_ext("VK_KHR_video_encode_intra_refresh"),
            has_dmabuf_import: has_ext("VK_EXT_external_memory_dma_buf"),
            has_drm_modifier: has_ext("VK_EXT_image_drm_format_modifier"),
            has_external_semaphore_fd: has_ext("VK_KHR_external_semaphore_fd"),
        });
    }

    unsafe { inst.destroy_instance(None) };
    Ok(out)
}

fn select_best_device(requested: Option<i32>) -> Result<VulkanDeviceInfo> {
    let devs = probe_devices()?;
    if devs.is_empty() {
        bail!("no Vulkan GPU detected");
    }
    if let Some(idx) = requested
        && idx >= 0
        && (idx as usize) < devs.len()
    {
        return Ok(devs[idx as usize].clone());
    }

    // Prefer discrete AMD GPU (0x1002 = RX 9070 GRE) with H.265 video encode + DMA-BUF support.
    let best = devs
        .into_iter()
        .max_by_key(|d| {
            let mut score = 0i32;
            if d.has_video_encode_h265 {
                score += 100;
            }
            if d.has_dmabuf_import && d.has_drm_modifier {
                score += 50;
            }
            if d.has_intra_refresh {
                score += 20;
            }
            if d.vendor_id == 0x1002 {
                score += 30;
            }
            score
        })
        .unwrap();
    Ok(best)
}

pub fn query_drm_modifiers(requested_dev: Option<i32>, drm_fourcc: u32) -> Vec<u64> {
    let Ok(chosen) = select_best_device(requested_dev) else {
        return Vec::new();
    };
    let Ok(entry) = (unsafe { ash::Entry::load() }) else {
        return Vec::new();
    };
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"waydeck-mod-probe")
        .api_version(vk::API_VERSION_1_3);
    let ici = vk::InstanceCreateInfo::default().application_info(&app_info);
    let Ok(inst) = (unsafe { entry.create_instance(&ici, None) }) else {
        return Vec::new();
    };

    let mut result = Vec::new();
    if let Ok(pdevs) = unsafe { inst.enumerate_physical_devices() }
        && let Some(&pdev) = pdevs.get(chosen.index as usize)
    {
        let (vk_fmt, _) = map_drm_fourcc(drm_fourcc);
        let mut count_list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fmt_props = vk::FormatProperties2::default().push_next(&mut count_list);
        unsafe { inst.get_physical_device_format_properties2(pdev, vk_fmt, &mut fmt_props) };

        let count = count_list.drm_format_modifier_count as usize;
        if count > 0 {
            let mut buf = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
            let mut fill_list = vk::DrmFormatModifierPropertiesListEXT::default()
                .drm_format_modifier_properties(&mut buf);
            let mut fmt_props2 = vk::FormatProperties2::default().push_next(&mut fill_list);
            unsafe { inst.get_physical_device_format_properties2(pdev, vk_fmt, &mut fmt_props2) };

            for p in buf {
                if p.drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
                    && p.drm_format_modifier_plane_count == 1
                {
                    result.push(p.drm_format_modifier);
                }
            }
        }
    }

    unsafe { inst.destroy_instance(None) };
    result
}

struct CachedFrameViews {
    img0: vk::Image,
    img1: vk::Image,
    y_view: vk::ImageView,
    uv_view: vk::ImageView,
}

struct ShmStaging {
    width: u32,
    height: u32,
    vk_fmt: vk::Format,
    buf: vk::Buffer,
    buf_mem: vk::DeviceMemory,
    mapped: *mut u8,
    img: vk::Image,
    img_mem: vk::DeviceMemory,
    img_view: vk::ImageView,
    img_layout: vk::ImageLayout,
}

/// Full-canvas RGBA8 overlay texture (server OSD) + host-visible staging buffer.
struct OverlayTexture {
    width: u32,
    height: u32,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    staging_buf: vk::Buffer,
    staging_mem: vk::DeviceMemory,
    staging_mapped: *mut u8,
    staging_size: u64,
    /// Image must be cleared to transparent before the next partial upload.
    pending_full_clear: bool,
}

// SAFETY: only touched by the single encoding thread that owns the encoder.
unsafe impl Send for OverlayTexture {}

fn pick_memory_type(
    instance: &ash::Instance,
    phys_dev: vk::PhysicalDevice,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
) -> Option<u32> {
    let props = unsafe { instance.get_physical_device_memory_properties(phys_dev) };
    (0..props.memory_type_count).find(|&i| {
        (type_bits & (1 << i)) != 0
            && props.memory_types[i as usize]
                .property_flags
                .contains(required)
    })
}

fn create_overlay_texture(
    device: &ash::Device,
    instance: &ash::Instance,
    phys_dev: vk::PhysicalDevice,
    width: u32,
    height: u32,
) -> Result<OverlayTexture> {
    let width = width.max(1);
    let height = height.max(1);
    let image = unsafe {
        device.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::R8G8B8A8_UNORM)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED),
            None,
        )
    }
    .context("vkCreateImage(OSD overlay) failed")?;
    let ireq = unsafe { device.get_image_memory_requirements(image) };
    let itype = pick_memory_type(
        instance,
        phys_dev,
        ireq.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )
    .or_else(|| pick_memory_type(instance, phys_dev, ireq.memory_type_bits, vk::MemoryPropertyFlags::empty()))
    .ok_or_else(|| anyhow!("no compatible memory type for OSD overlay image"))?;
    let memory = match unsafe {
        device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(ireq.size)
                .memory_type_index(itype),
            None,
        )
    } {
        Ok(m) => m,
        Err(e) => {
            unsafe { device.destroy_image(image, None) };
            return Err(e).context("vkAllocateMemory(OSD overlay) failed");
        }
    };
    unsafe { device.bind_image_memory(image, memory, 0) }?;
    let view = match unsafe {
        device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::R8G8B8A8_UNORM)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                }),
            None,
        )
    } {
        Ok(v) => v,
        Err(e) => {
            unsafe {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
            }
            return Err(e).context("vkCreateImageView(OSD overlay) failed");
        }
    };

    // Staging buffer sized for the full dirty rectangle (worst case: whole canvas).
    let staging_size = (width as u64) * (height as u64) * 4;
    let staging_buf = unsafe {
        device.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(staging_size)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE),
            None,
        )
    }?;
    let breq = unsafe { device.get_buffer_memory_requirements(staging_buf) };
    let btype = pick_memory_type(
        instance,
        phys_dev,
        breq.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )
    .or_else(|| pick_memory_type(instance, phys_dev, breq.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE))
    .ok_or_else(|| anyhow!("no host-visible memory type for OSD staging buffer"))?;
    let staging_mem = unsafe {
        device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(breq.size)
                .memory_type_index(btype),
            None,
        )
    }?;
    unsafe { device.bind_buffer_memory(staging_buf, staging_mem, 0) }?;
    let staging_mapped = unsafe {
        device.map_memory(staging_mem, 0, staging_size, vk::MemoryMapFlags::empty())
    }? as *mut u8;

    Ok(OverlayTexture {
        width,
        height,
        image,
        memory,
        view,
        staging_buf,
        staging_mem,
        staging_mapped,
        staging_size,
        pending_full_clear: true,
    })
}

fn destroy_overlay_texture(device: &ash::Device, tex: OverlayTexture) {
    unsafe {
        device.unmap_memory(tex.staging_mem);
        device.destroy_buffer(tex.staging_buf, None);
        device.free_memory(tex.staging_mem, None);
        device.destroy_image_view(tex.view, None);
        device.destroy_image(tex.image, None);
        device.free_memory(tex.memory, None);
    }
}

pub struct VulkanZeroCopyEncoder {
    cfg: EncoderConfig,
    gpu_name: String,
    codec_name: String,
    has_intra_refresh: bool,
    is_p010: bool,
    color_mode: u32,
    cursor_pos: (i32, i32),
    overlay: OverlayTexture,
    overlay_has_content: bool,
    overlay_pending_frame: Option<OverlayFrame>,
    /// Dirty rectangle `[x, y, w, h]` staged for upload in the next command buffer.
    overlay_upload: Option<[u32; 4]>,

    avvk_ctx: *mut c_void,
    hw_dev_raw: *mut c_void,
    vkdev_ptr: *mut AvVulkanDeviceContext,
    hw_frames_raw: *mut c_void,
    vkfc_ptr: *mut AvVulkanFramesContext,

    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    phys_dev: vk::PhysicalDevice,
    ext_mem_fd: ash::khr::external_memory_fd::Device,
    ext_sem_fd: ash::khr::external_semaphore_fd::Device,

    compute_qf: u32,
    compute_queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    compute_fence: vk::Fence,
    ext_sync_sem: vk::Semaphore,
    sampler: vk::Sampler,
    desc_pool: vk::DescriptorPool,

    tp_ds_layout: vk::DescriptorSetLayout,
    tp_ds: vk::DescriptorSet,
    tp_pipe_layout: vk::PipelineLayout,
    tp_pipe: vk::Pipeline,

    conv_ds_layout: vk::DescriptorSetLayout,
    conv_ds: vk::DescriptorSet,
    conv_pipe_layout: vk::PipelineLayout,
    conv_pipe: vk::Pipeline,

    linear_ds_layout: vk::DescriptorSetLayout,
    linear_ds: vk::DescriptorSet,
    linear_pipe_layout: vk::PipelineLayout,
    linear_pipe: vk::Pipeline,

    view_cache: Vec<CachedFrameViews>,
    shm: Option<ShmStaging>,
}

// SAFETY: Owned exclusively by the encoding thread; all mutating calls take `&mut self`.
unsafe impl Send for VulkanZeroCopyEncoder {}

fn create_pipeline(
    device: &ash::Device,
    spv_bytes: &[u8],
    layout: vk::PipelineLayout,
) -> Result<vk::Pipeline> {
    if spv_bytes.is_empty() || !spv_bytes.len().is_multiple_of(4) {
        bail!("invalid SPIR-V shader length {}", spv_bytes.len());
    }
    let words: Vec<u32> = spv_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();
    let smci = vk::ShaderModuleCreateInfo::default().code(&words);
    let module = unsafe { device.create_shader_module(&smci, None) }
        .context("vkCreateShaderModule failed")?;
    let stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(module)
        .name(c"main");
    let cpci = vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(layout);
    let res = unsafe { device.create_compute_pipelines(vk::PipelineCache::null(), &[cpci], None) };
    unsafe { device.destroy_shader_module(module, None) };
    let pipes = res.map_err(|(_, e)| anyhow!("vkCreateComputePipelines failed: {e}"))?;
    Ok(pipes[0])
}

impl VulkanZeroCopyEncoder {
    pub fn new(
        cfg: EncoderConfig,
        test_pattern_spv: &[u8],
        bgra_to_yuv_spv: &[u8],
        linear_to_yuv_spv: &[u8],
    ) -> Result<Self> {
        let chosen = select_best_device(cfg.vulkan_device_index)?;
        let is_p010 = cfg.pixel_format.is_10bit();
        let color_mode = match cfg.pixel_format {
            PixelFormat::Nv12FullBt601 => 0,
            PixelFormat::Nv12LimitedBt709 | PixelFormat::P010Bt709 => 1,
            PixelFormat::P010Bt2020 => 3,
        };

        let c_cfg = ffi::PlAvVkConfig {
            device_index: chosen.index as c_int,
            width: cfg.width,
            height: cfg.height,
            fps_num: cfg.fps_num,
            fps_den: cfg.fps_den,
            bitrate_kbps: cfg.bitrate_kbps,
            codec: match cfg.codec {
                VideoCodec::Hevc => 0,
                VideoCodec::Av1 => 1,
                VideoCodec::H264 => 2,
            },
            pixel_format: match cfg.pixel_format {
                PixelFormat::Nv12FullBt601 => 0,
                PixelFormat::Nv12LimitedBt709 => 1,
                PixelFormat::P010Bt709 => 2,
                PixelFormat::P010Bt2020 => 3,
            },
        };

        let mut err_buf = [0 as c_char; 512];
        let avvk_ctx =
            unsafe { ffi::pl_avvk_create(&c_cfg, err_buf.as_mut_ptr(), err_buf.len()) };
        if avvk_ctx.is_null() {
            bail!(
                "FFmpeg Vulkan encoder init failed: {}",
                ffi::cstr_buf_to_string(&err_buf)
            );
        }

        let codec_name = ffi::cptr_to_string(unsafe { ffi::pl_avvk_codec_name(avvk_ctx) });
        let hw_dev_raw = unsafe { ffi::pl_avvk_hw_dev_raw(avvk_ctx) };
        let vkdev_ptr = unsafe { ffi::pl_avvk_vk_dev_ctx(avvk_ctx) } as *mut AvVulkanDeviceContext;
        let hw_frames_raw = unsafe { ffi::pl_avvk_hw_frames_raw(avvk_ctx) };
        let vkfc_ptr =
            unsafe { ffi::pl_avvk_vk_frames_ctx(avvk_ctx) } as *mut AvVulkanFramesContext;

        let vkdev = unsafe { &*vkdev_ptr };
        let entry = unsafe { ash::Entry::load() }.context("failed to load libvulkan.so.1")?;
        let instance = unsafe { ash::Instance::load(entry.static_fn(), vkdev.inst) };
        let device = unsafe { ash::Device::load(instance.fp_v1_0(), vkdev.act_dev) };
        let phys_dev = vkdev.phys_dev;
        let ext_mem_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
        let ext_sem_fd = ash::khr::external_semaphore_fd::Device::new(&instance, &device);

        // Pick a compute queue family enabled by FFmpeg.
        let nb_qf = (vkdev.nb_qf as usize).min(64);
        let mut found_qf = None;
        for qf in &vkdev.qf[..nb_qf] {
            if qf.flags.contains(vk::QueueFlags::COMPUTE) {
                found_qf = Some(qf.idx as u32);
                if !qf.flags.contains(vk::QueueFlags::GRAPHICS) {
                    break;
                }
            }
        }
        let compute_qf = match found_qf {
            Some(idx) => idx,
            None => {
                unsafe { ffi::pl_avvk_destroy(avvk_ctx) };
                bail!("no Vulkan compute queue family in AVVulkanDeviceContext");
            }
        };
        let queue_info = vk::DeviceQueueInfo2::default()
            .flags(vkdev.queue_flags)
            .queue_family_index(compute_qf)
            .queue_index(0);
        let compute_queue = unsafe { device.get_device_queue2(&queue_info) };
        if compute_queue == vk::Queue::null() {
            unsafe { ffi::pl_avvk_destroy(avvk_ctx) };
            bail!(
                "vkGetDeviceQueue2 returned NULL for qf={} flags={:?}",
                compute_qf,
                vkdev.queue_flags
            );
        }
        debug!(
            gpu = %chosen.name,
            codec = %codec_name,
            compute_qf,
            nb_qf,
            "attached Rust ash compute engine to FFmpeg AVVulkanDeviceContext"
        );

        let init_vk = || -> Result<_> {
            let cp_ci = vk::CommandPoolCreateInfo::default()
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                .queue_family_index(compute_qf);
            let cmd_pool = unsafe { device.create_command_pool(&cp_ci, None) }?;
            let cb_ai = vk::CommandBufferAllocateInfo::default()
                .command_pool(cmd_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            let cmd_buf = unsafe { device.allocate_command_buffers(&cb_ai) }?[0];
            let compute_fence =
                unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }?;
            let ext_sync_sem =
                unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }?;

            let samp_ci = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .max_lod(1.0);
            let sampler = unsafe { device.create_sampler(&samp_ci, None) }?;

            let pool_sizes = [
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(8),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(8),
            ];
            let dp_ci = vk::DescriptorPoolCreateInfo::default()
                .max_sets(6)
                .pool_sizes(&pool_sizes);
            let desc_pool = unsafe { device.create_descriptor_pool(&dp_ci, None) }?;

            // Pipeline 1: test_pattern
            let tp_bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ];
            let tp_dsl = unsafe {
                device.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&tp_bindings),
                    None,
                )
            }?;
            let tp_ds = unsafe {
                device.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(&[tp_dsl]),
                )
            }?[0];
            let tp_pcr = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .offset(0)
                .size(std::mem::size_of::<TestPatternPush>() as u32)];
            let tp_pl = unsafe {
                device.create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&[tp_dsl])
                        .push_constant_ranges(&tp_pcr),
                    None,
                )
            }?;
            let tp_pipe = create_pipeline(&device, test_pattern_spv, tp_pl)?;

            // Pipeline 2: bgra_to_nv12
            let conv_bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(2)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(3)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ];
            let conv_dsl = unsafe {
                device.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&conv_bindings),
                    None,
                )
            }?;
            let conv_ds = unsafe {
                device.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(&[conv_dsl]),
                )
            }?[0];
            let conv_pcr = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .offset(0)
                .size(std::mem::size_of::<BgraToYuvPush>() as u32)];
            let conv_pl = unsafe {
                device.create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&[conv_dsl])
                        .push_constant_ranges(&conv_pcr),
                    None,
                )
            }?;
            let conv_pipe = create_pipeline(&device, bgra_to_yuv_spv, conv_pl)?;

            // Pipeline 2b: linear DMA-BUF path reads raw bytes through a storage buffer
            // with the real stride/offset instead of a Vulkan LINEAR image's forced pitch.
            let linear_bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(2)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(3)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ];
            let linear_dsl = unsafe {
                device.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&linear_bindings),
                    None,
                )
            }?;
            let linear_ds = unsafe {
                device.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(&[linear_dsl]),
                )
            }?[0];
            let linear_pl = unsafe {
                device.create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&[linear_dsl])
                        .push_constant_ranges(&conv_pcr),
                    None,
                )
            }?;
            let linear_pipe = create_pipeline(&device, linear_to_yuv_spv, linear_pl)?;

            Ok((
                cmd_pool,
                cmd_buf,
                compute_fence,
                ext_sync_sem,
                sampler,
                desc_pool,
                tp_dsl,
                tp_ds,
                tp_pl,
                tp_pipe,
                conv_dsl,
                conv_ds,
                conv_pl,
                conv_pipe,
                linear_dsl,
                linear_ds,
                linear_pl,
                linear_pipe,
            ))
        };

        let (
            cmd_pool,
            cmd_buf,
            compute_fence,
            ext_sync_sem,
            sampler,
            desc_pool,
            tp_ds_layout,
            tp_ds,
            tp_pipe_layout,
            tp_pipe,
            conv_ds_layout,
            conv_ds,
            conv_pipe_layout,
            conv_pipe,
            linear_ds_layout,
            linear_ds,
            linear_pipe_layout,
            linear_pipe,
        ) = match init_vk() {
            Ok(v) => v,
            Err(e) => {
                unsafe { ffi::pl_avvk_destroy(avvk_ctx) };
                return Err(e);
            }
        };

        // Placeholder 1x1 transparent overlay texture so binding 3 is always valid for the
        // shader's static sampler declaration (real frames recreate it to output size).
        let overlay = match create_overlay_texture(&device, &instance, phys_dev, 1, 1) {
            Ok(t) => t,
            Err(e) => {
                unsafe { ffi::pl_avvk_destroy(avvk_ctx) };
                return Err(e);
            }
        };
        {
            let ov_info = [vk::DescriptorImageInfo::default()
                .sampler(sampler)
                .image_view(overlay.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let writes = [
                vk::WriteDescriptorSet::default()
                    .dst_set(conv_ds)
                    .dst_binding(3)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&ov_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(linear_ds)
                    .dst_binding(3)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&ov_info),
            ];
            unsafe { device.update_descriptor_sets(&writes, &[]) };
        }

        Ok(Self {
            cfg,
            gpu_name: chosen.name,
            codec_name,
            has_intra_refresh: chosen.has_intra_refresh,
            is_p010,
            color_mode,
            cursor_pos: (-1, -1),
            overlay,
            overlay_has_content: false,
            overlay_pending_frame: None,
            overlay_upload: None,
            avvk_ctx,
            hw_dev_raw,
            vkdev_ptr,
            hw_frames_raw,
            vkfc_ptr,
            _entry: entry,
            instance,
            device,
            phys_dev,
            ext_mem_fd,
            ext_sem_fd,
            compute_qf,
            compute_queue,
            cmd_pool,
            cmd_buf,
            compute_fence,
            ext_sync_sem,
            sampler,
            desc_pool,
            tp_ds_layout,
            tp_ds,
            tp_pipe_layout,
            tp_pipe,
            conv_ds_layout,
            conv_ds,
            conv_pipe_layout,
            conv_pipe,
            linear_ds_layout,
            linear_ds,
            linear_pipe_layout,
            linear_pipe,
            view_cache: Vec::with_capacity(16),
            shm: None,
        })
    }

    pub fn gpu_name(&self) -> &str {
        &self.gpu_name
    }

    pub fn codec_name(&self) -> &str {
        &self.codec_name
    }

    pub fn has_intra_refresh(&self) -> bool {
        self.has_intra_refresh
    }

    pub fn set_cursor_pos(&mut self, pos: Option<(i32, i32)>) {
        self.cursor_pos = pos.unwrap_or((-1, -1));
    }

    /// Queues a dirty OSD overlay rectangle for upload with the next encoded frame.
    pub fn set_overlay_frame(&mut self, frame: OverlayFrame) {
        self.overlay_pending_frame = Some(frame);
    }

    fn prepare_overlay(&mut self) -> Result<()> {
        let Some(frame) = self.overlay_pending_frame.take() else {
            return Ok(());
        };
        let [dx, dy, dw, dh] = frame.dirty;
        if dw == 0 || dh == 0 || dx + dw > frame.width || dy + dh > frame.height {
            return Ok(());
        }
        let expected = (dw as usize) * (dh as usize) * 4;
        if frame.pixels.len() < expected {
            bail!(
                "OSD overlay dirty pixels too small: {} < {}",
                frame.pixels.len(),
                expected
            );
        }
        if self.overlay.width != frame.width || self.overlay.height != frame.height {
            let next = create_overlay_texture(
                &self.device,
                &self.instance,
                self.phys_dev,
                frame.width,
                frame.height,
            )?;
            let old = std::mem::replace(&mut self.overlay, next);
            destroy_overlay_texture(&self.device, old);
            let ov_info = [vk::DescriptorImageInfo::default()
                .sampler(self.sampler)
                .image_view(self.overlay.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let writes = [
                vk::WriteDescriptorSet::default()
                    .dst_set(self.conv_ds)
                    .dst_binding(3)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&ov_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(self.linear_ds)
                    .dst_binding(3)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&ov_info),
            ];
            unsafe { self.device.update_descriptor_sets(&writes, &[]) };
            self.overlay.pending_full_clear = true;
        }
        if expected as u64 > self.overlay.staging_size {
            bail!("OSD overlay dirty rect exceeds staging capacity");
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                frame.pixels.as_ptr(),
                self.overlay.staging_mapped,
                expected,
            );
        }
        self.overlay_upload = Some(frame.dirty);
        self.overlay_has_content = true;
        Ok(())
    }

    /// Records the overlay upload (barriers + optional clear + buffer->image copy) in the
    /// current command buffer. Must be called after `begin_command_buffer`.
    fn record_overlay_upload(&self) {
        let Some([dx, dy, dw, dh]) = self.overlay_upload else {
            return;
        };
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let buf_bar = [vk::BufferMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::HOST)
            .src_access_mask(vk::AccessFlags2::HOST_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
            .buffer(self.overlay.staging_buf)
            .offset(0)
            .size(vk::WHOLE_SIZE)];
        unsafe {
            self.device.cmd_pipeline_barrier2(
                self.cmd_buf,
                &vk::DependencyInfo::default().buffer_memory_barriers(&buf_bar),
            );
        }
        let old_layout = if self.overlay.pending_full_clear {
            vk::ImageLayout::UNDEFINED
        } else {
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        };
        let b1 = [vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .src_access_mask(vk::AccessFlags2::empty())
            .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(old_layout)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(self.overlay.image)
            .subresource_range(range)];
        unsafe {
            self.device.cmd_pipeline_barrier2(
                self.cmd_buf,
                &vk::DependencyInfo::default().image_memory_barriers(&b1),
            );
        }
        if self.overlay.pending_full_clear {
            let clear = vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 0.0],
            };
            unsafe {
                self.device.cmd_clear_color_image(
                    self.cmd_buf,
                    self.overlay.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &clear,
                    &[range],
                );
            }
        }
        let copy = [vk::BufferImageCopy::default()
            .buffer_offset(0)
            .buffer_row_length(0)
            .buffer_image_height(0)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_offset(vk::Offset3D {
                x: dx as i32,
                y: dy as i32,
                z: 0,
            })
            .image_extent(vk::Extent3D {
                width: dw,
                height: dh,
                depth: 1,
            })];
        unsafe {
            self.device.cmd_copy_buffer_to_image(
                self.cmd_buf,
                self.overlay.staging_buf,
                self.overlay.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &copy,
            );
        }
        let b2 = [vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(self.overlay.image)
            .subresource_range(range)];
        unsafe {
            self.device.cmd_pipeline_barrier2(
                self.cmd_buf,
                &vk::DependencyInfo::default().image_memory_barriers(&b2),
            );
        }
    }

    fn finish_overlay_upload(&mut self) {
        self.overlay_upload = None;
        self.overlay.pending_full_clear = false;
    }

    pub fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<()> {
        let rc = unsafe { ffi::pl_avvk_set_bitrate(self.avvk_ctx, bitrate_kbps) };
        if rc < 0 {
            bail!("failed updating Vulkan encoder bitrate to {bitrate_kbps}");
        }
        self.cfg.bitrate_kbps = bitrate_kbps;
        Ok(())
    }

    pub fn set_hdr_metadata(&mut self, meta: Option<ffi::PlHdrMetadata>) {
        match meta {
            Some(m) => unsafe { ffi::pl_avvk_set_hdr_metadata(self.avvk_ctx, &m) },
            None => unsafe { ffi::pl_avvk_set_hdr_metadata(self.avvk_ctx, std::ptr::null()) },
        }
    }

    fn find_memory_type(&self, type_bits: u32, req_flags: vk::MemoryPropertyFlags) -> Option<u32> {
        let props = unsafe { self.instance.get_physical_device_memory_properties(self.phys_dev) };
        for i in 0..props.memory_type_count {
            if (type_bits & (1 << i)) != 0
                && props.memory_types[i as usize]
                    .property_flags
                    .contains(req_flags)
            {
                return Some(i);
            }
        }
        (0..props.memory_type_count).find(|&i| (type_bits & (1 << i)) != 0)
    }

    fn get_or_create_views(&mut self, vkf: &AvVkFrame) -> Result<(vk::ImageView, vk::ImageView)> {
        for entry in &self.view_cache {
            if entry.img0 == vkf.img[0] && entry.img1 == vkf.img[1] {
                return Ok((entry.y_view, entry.uv_view));
            }
        }

        let vkfc = unsafe { &*self.vkfc_ptr };
        let multi_image = vkf.img[1] != vk::Image::null();
        let (y_fmt, uv_fmt) = if multi_image && vkfc.format[0] != vk::Format::UNDEFINED {
            (vkfc.format[0], vkfc.format[1])
        } else if self.is_p010 {
            (vk::Format::R16_UNORM, vk::Format::R16G16_UNORM)
        } else {
            (vk::Format::R8_UNORM, vk::Format::R8G8_UNORM)
        };

        let mut usage_ci =
            vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::STORAGE);
        let y_ci = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage_ci)
            .image(vkf.img[0])
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(y_fmt)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: if multi_image {
                    vk::ImageAspectFlags::COLOR
                } else {
                    vk::ImageAspectFlags::PLANE_0
                },
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let y_view = unsafe { self.device.create_image_view(&y_ci, None) }
            .context("vkCreateImageView(Y) failed")?;

        let mut usage_ci2 =
            vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::STORAGE);
        let uv_ci = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage_ci2)
            .image(if multi_image { vkf.img[1] } else { vkf.img[0] })
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(uv_fmt)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: if multi_image {
                    vk::ImageAspectFlags::COLOR
                } else {
                    vk::ImageAspectFlags::PLANE_1
                },
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let uv_view = match unsafe { self.device.create_image_view(&uv_ci, None) } {
            Ok(v) => v,
            Err(e) => {
                unsafe { self.device.destroy_image_view(y_view, None) };
                return Err(e).context("vkCreateImageView(UV) failed");
            }
        };

        self.view_cache.push(CachedFrameViews {
            img0: vkf.img[0],
            img1: vkf.img[1],
            y_view,
            uv_view,
        });
        Ok((y_view, uv_view))
    }

    fn record_dst_barriers(&self, vkf: &AvVkFrame, num_imgs: usize) {
        let mut barriers = Vec::with_capacity(num_imgs);
        for i in 0..num_imgs {
            let src_qf = vkf.queue_family[i];
            let dst_qf = if src_qf == vk::QUEUE_FAMILY_IGNORED {
                vk::QUEUE_FAMILY_IGNORED
            } else {
                self.compute_qf
            };
            barriers.push(
                vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                    .src_access_mask(vkf.access[i])
                    .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                    .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                    .old_layout(vkf.layout[i])
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(src_qf)
                    .dst_queue_family_index(dst_qf)
                    .image(vkf.img[i])
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
            );
        }
        let dep = vk::DependencyInfo::default().image_memory_barriers(&barriers);
        unsafe { self.device.cmd_pipeline_barrier2(self.cmd_buf, &dep) };
    }

    fn submit_for_avvk(
        &self,
        vkf: &mut AvVkFrame,
        num_imgs: usize,
        extra_wait_sem: vk::Semaphore,
    ) -> Result<()> {
        let mut waits = Vec::with_capacity(num_imgs + 1);
        let mut signals = Vec::with_capacity(num_imgs);

        if extra_wait_sem != vk::Semaphore::null() {
            waits.push(
                vk::SemaphoreSubmitInfo::default()
                    .semaphore(extra_wait_sem)
                    .value(0)
                    .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER),
            );
        }

        for i in 0..num_imgs {
            waits.push(
                vk::SemaphoreSubmitInfo::default()
                    .semaphore(vkf.sem[i])
                    .value(vkf.sem_value[i])
                    .stage_mask(
                        vk::PipelineStageFlags2::COMPUTE_SHADER
                            | vk::PipelineStageFlags2::TRANSFER,
                    ),
            );
            signals.push(
                vk::SemaphoreSubmitInfo::default()
                    .semaphore(vkf.sem[i])
                    .value(vkf.sem_value[i] + 1)
                    .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER),
            );
        }

        let cb_infos = [vk::CommandBufferSubmitInfo::default().command_buffer(self.cmd_buf)];
        let submit = vk::SubmitInfo2::default()
            .wait_semaphore_infos(&waits)
            .command_buffer_infos(&cb_infos)
            .signal_semaphore_infos(&signals);

        let vkdev = unsafe { &*self.vkdev_ptr };
        unsafe {
            self.device.reset_fences(&[self.compute_fence])?;
            if let Some(lock) = vkdev.lock_queue {
                lock(self.hw_dev_raw, self.compute_qf, 0);
            }
            let res =
                self.device
                    .queue_submit2(self.compute_queue, &[submit], self.compute_fence);
            if let Some(unlock) = vkdev.unlock_queue {
                unlock(self.hw_dev_raw, self.compute_qf, 0);
            }
            res.context("vkQueueSubmit2 failed")?;
        }

        for i in 0..num_imgs {
            vkf.layout[i] = vk::ImageLayout::GENERAL;
            vkf.access[i] = vk::AccessFlags2::SHADER_STORAGE_WRITE;
            if vkf.queue_family[i] != vk::QUEUE_FAMILY_IGNORED {
                vkf.queue_family[i] = self.compute_qf;
            }
            vkf.sem_value[i] += 1;
        }
        Ok(())
    }

    pub fn encode_test_pattern(
        &mut self,
        frame_id: u32,
        pts_us: i64,
        force_idr: bool,
    ) -> Result<Option<ffi::PlEncodedPacket>> {
        let t0 = Instant::now();
        let mut err_buf = [0 as c_char; 512];
        let mut avvk_raw: *mut c_void = std::ptr::null_mut();
        let av_frame = unsafe {
            ffi::pl_avvk_alloc_frame(
                self.avvk_ctx,
                &mut avvk_raw,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if av_frame.is_null() {
            bail!(
                "pl_avvk_alloc_frame failed: {}",
                ffi::cstr_buf_to_string(&err_buf)
            );
        }

        let vkf = unsafe { &mut *(avvk_raw as *mut AvVkFrame) };
        let num_imgs = if vkf.img[1] != vk::Image::null() { 2 } else { 1 };
        let (y_view, uv_view) = match self.get_or_create_views(vkf) {
            Ok(v) => v,
            Err(e) => {
                unsafe { ffi::pl_avvk_free_frame(av_frame) };
                return Err(e);
            }
        };

        let y_info = [vk::DescriptorImageInfo::default()
            .image_view(y_view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let uv_info = [vk::DescriptorImageInfo::default()
            .image_view(uv_view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(self.tp_ds)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&y_info),
            vk::WriteDescriptorSet::default()
                .dst_set(self.tp_ds)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&uv_info),
        ];
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };

        let vkfc = unsafe { &*self.vkfc_ptr };
        if let Some(lock) = vkfc.lock_frame {
            unsafe { lock(self.hw_frames_raw, vkf) };
        }

        let submit_res = (|| -> Result<()> {
            unsafe {
                self.device
                    .reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())?;
                self.device.begin_command_buffer(
                    self.cmd_buf,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                self.record_dst_barriers(vkf, num_imgs);
                self.device.cmd_bind_pipeline(
                    self.cmd_buf,
                    vk::PipelineBindPoint::COMPUTE,
                    self.tp_pipe,
                );
                self.device.cmd_bind_descriptor_sets(
                    self.cmd_buf,
                    vk::PipelineBindPoint::COMPUTE,
                    self.tp_pipe_layout,
                    0,
                    &[self.tp_ds],
                    &[],
                );
                let fps = (self.cfg.fps_num / self.cfg.fps_den.max(1)).max(1);
                let push = TestPatternPush {
                    width: self.cfg.width,
                    height: self.cfg.height,
                    frame_id,
                    fps,
                    color_mode: self.color_mode,
                };
                self.device.cmd_push_constants(
                    self.cmd_buf,
                    self.tp_pipe_layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    as_u8_slice(&push),
                );
                self.device.cmd_dispatch(
                    self.cmd_buf,
                    self.cfg.width.div_ceil(16),
                    self.cfg.height.div_ceil(16),
                    1,
                );
                self.device.end_command_buffer(self.cmd_buf)?;
            }
            self.submit_for_avvk(vkf, num_imgs, vk::Semaphore::null())
        })();

        if let Some(unlock) = vkfc.unlock_frame {
            unsafe { unlock(self.hw_frames_raw, vkf) };
        }
        let compute_us = t0.elapsed().as_micros() as u64;

        if let Err(e) = submit_res {
            unsafe { ffi::pl_avvk_free_frame(av_frame) };
            return Err(e);
        }

        let mut pkt = ffi::PlEncodedPacket::default();
        let rc = unsafe {
            ffi::pl_avvk_encode_frame(
                self.avvk_ctx,
                av_frame,
                pts_us,
                c_int::from(force_idr),
                compute_us,
                &mut pkt,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        let _ = unsafe {
            self.device
                .wait_for_fences(&[self.compute_fence], true, 2_000_000_000)
        };
        unsafe { ffi::pl_avvk_free_frame(av_frame) };

        if rc < 0 {
            bail!(
                "hevc_vulkan encode failed: {}",
                ffi::cstr_buf_to_string(&err_buf)
            );
        }
        if rc == 1 {
            return Ok(None);
        }
        Ok(Some(pkt))
    }

    pub fn encode_dmabuf(
        &mut self,
        dmabuf: &DmabufDescriptor,
        pts_us: i64,
        force_idr: bool,
    ) -> Result<Option<ffi::PlEncodedPacket>> {
        self.encode_dmabuf_impl(dmabuf, pts_us, force_idr, || {})
    }

    /// Like [`Self::encode_dmabuf`], but invokes `on_source_ready` as soon as the GPU has
    /// finished reading the source DMA-BUF (i.e. the producer's acquire fence was waited and
    /// the BGRA->YUV conversion completed), before the video encoder finishes its packet.
    /// Callers use this to release the producer's `wl_buffer` and send frame callbacks early,
    /// so the next game frame can render while the encoder + network send run.
    pub fn encode_dmabuf_with_source_ready<F: FnOnce()>(
        &mut self,
        dmabuf: &DmabufDescriptor,
        pts_us: i64,
        force_idr: bool,
        on_source_ready: F,
    ) -> Result<Option<ffi::PlEncodedPacket>> {
        self.encode_dmabuf_impl(dmabuf, pts_us, force_idr, on_source_ready)
    }

    fn encode_dmabuf_impl<F: FnOnce()>(
        &mut self,
        dmabuf: &DmabufDescriptor,
        pts_us: i64,
        force_idr: bool,
        on_source_ready: F,
    ) -> Result<Option<ffi::PlEncodedPacket>> {
        if dmabuf.num_planes == 0 || dmabuf.num_planes > 4 {
            bail!("invalid DMA-BUF plane count {}", dmabuf.num_planes);
        }
        self.prepare_overlay()?;
        let t0 = Instant::now();
        let mut on_source_ready = Some(on_source_ready);
        let (src_fmt, swizzle_mode) = map_drm_fourcc(dmabuf.drm_fourcc);
        // DRM_FORMAT_MOD_LINEAR == 0 and DRM_FORMAT_MOD_INVALID means "no explicit modifier".
        // Linear buffers (often emitted by XWayland/Wine after an output resize) go through
        // the storage-buffer shader path: their real row pitch / offset are passed explicitly,
        // because a Vulkan LINEAR image's implementation pitch (RADV: 6400 for 1564px BGRA)
        // does not match tightly packed client buffers (6256/6272) and corrupts the picture.
        let is_linear = dmabuf.drm_modifier == 0 || dmabuf.drm_modifier == DRM_FORMAT_MOD_INVALID;
        if is_linear && dmabuf.num_planes != 1 {
            bail!(
                "linear DMA-BUF with {} planes is not supported",
                dmabuf.num_planes
            );
        }
        let linear_buf_size = dmabuf.offsets[0] as u64
            + (dmabuf.strides[0] as u64).saturating_mul(dmabuf.height as u64);

        let mut src_img = vk::Image::null();
        if !is_linear {
            let mut layouts = [vk::SubresourceLayout::default(); 4];
            for i in 0..dmabuf.num_planes as usize {
                layouts[i].offset = dmabuf.offsets[i] as u64;
                layouts[i].row_pitch = dmabuf.strides[i] as u64;
            }
            let active_layouts = &layouts[..dmabuf.num_planes as usize];

            let mut ext_img_ci = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut mod_ci = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
                .drm_format_modifier(dmabuf.drm_modifier)
                .plane_layouts(active_layouts);
            let img_ci = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(src_fmt)
                .extent(vk::Extent3D {
                    width: dmabuf.width,
                    height: dmabuf.height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::SAMPLED)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut ext_img_ci)
                .push_next(&mut mod_ci);

            src_img = unsafe { self.device.create_image(&img_ci, None) }.with_context(|| {
                format!(
                    "vkCreateImage(DMA-BUF {}x{} fourcc=0x{:x} mod=0x{:x}) failed",
                    dmabuf.width, dmabuf.height, dmabuf.drm_fourcc, dmabuf.drm_modifier,
                )
            })?;
        }

        let mut src_mem = vk::DeviceMemory::null();
        let mut src_view = vk::ImageView::null();
        let mut src_buf = vk::Buffer::null();
        let mut av_frame: *mut c_void = std::ptr::null_mut();

        let run = (|| -> Result<Option<ffi::PlEncodedPacket>> {
            let (mem_type_bits, alloc_size) = if is_linear {
                let mut ext_buf_ci = vk::ExternalMemoryBufferCreateInfo::default()
                    .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                let buf_ci = vk::BufferCreateInfo::default()
                    .size(linear_buf_size.max(64))
                    .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .push_next(&mut ext_buf_ci);
                src_buf = unsafe { self.device.create_buffer(&buf_ci, None) }.with_context(|| {
                    format!(
                        "vkCreateBuffer(DMA-BUF {}x{} stride={} offset={} size={}) failed",
                        dmabuf.width,
                        dmabuf.height,
                        dmabuf.strides[0],
                        dmabuf.offsets[0],
                        linear_buf_size
                    )
                })?;
                let req = unsafe { self.device.get_buffer_memory_requirements(src_buf) };
                (req.memory_type_bits, req.size)
            } else {
                let req = unsafe { self.device.get_image_memory_requirements(src_img) };
                (req.memory_type_bits, req.size)
            };
            let mut fd_props = vk::MemoryFdPropertiesKHR::default();
            unsafe {
                self.ext_mem_fd.get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    dmabuf.fds[0],
                    &mut fd_props,
                )
            }
            .context("vkGetMemoryFdPropertiesKHR failed")?;

            let mem_type = self
                .find_memory_type(mem_type_bits & fd_props.memory_type_bits, vk::MemoryPropertyFlags::empty())
                .ok_or_else(|| anyhow!("no compatible Vulkan memory type for DMA-BUF"))?;

            let dup_fd = unsafe { libc::dup(dmabuf.fds[0]) };
            if dup_fd < 0 {
                bail!("dup(dmabuf fd) failed");
            }
            let mut ded_ai = if is_linear {
                vk::MemoryDedicatedAllocateInfo::default().buffer(src_buf)
            } else {
                vk::MemoryDedicatedAllocateInfo::default().image(src_img)
            };
            let mut imp_ai = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(dup_fd);
            let alloc_ai = vk::MemoryAllocateInfo::default()
                .allocation_size(alloc_size)
                .memory_type_index(mem_type)
                .push_next(&mut ded_ai)
                .push_next(&mut imp_ai);

            src_mem = match unsafe { self.device.allocate_memory(&alloc_ai, None) } {
                Ok(m) => m,
                Err(e) => {
                    unsafe { libc::close(dup_fd) };
                    return Err(e).context("vkAllocateMemory(DMA-BUF) failed");
                }
            };
            if is_linear {
                unsafe { self.device.bind_buffer_memory(src_buf, src_mem, 0) }?;
            } else {
                unsafe { self.device.bind_image_memory(src_img, src_mem, 0) }?;
                let view_ci = vk::ImageViewCreateInfo::default()
                    .image(src_img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(src_fmt)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    });
                src_view = unsafe { self.device.create_image_view(&view_ci, None) }?;
            }

            let mut wait_sem = vk::Semaphore::null();
            if let Some(sfd) = dmabuf.sync_fd {
                let dup_sfd = unsafe { libc::dup(sfd) };
                if dup_sfd >= 0 {
                    let imp_sem = vk::ImportSemaphoreFdInfoKHR::default()
                        .semaphore(self.ext_sync_sem)
                        .flags(vk::SemaphoreImportFlags::TEMPORARY)
                        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
                        .fd(dup_sfd);
                    if unsafe { self.ext_sem_fd.import_semaphore_fd(&imp_sem) }.is_ok() {
                        wait_sem = self.ext_sync_sem;
                    } else {
                        unsafe { libc::close(dup_sfd) };
                    }
                }
            }

            let mut err_buf = [0 as c_char; 512];
            let mut avvk_raw: *mut c_void = std::ptr::null_mut();
            av_frame = unsafe {
                ffi::pl_avvk_alloc_frame(
                    self.avvk_ctx,
                    &mut avvk_raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if av_frame.is_null() {
                bail!(
                    "pl_avvk_alloc_frame failed: {}",
                    ffi::cstr_buf_to_string(&err_buf)
                );
            }

            let vkf = unsafe { &mut *(avvk_raw as *mut AvVkFrame) };
            let num_imgs = if vkf.img[1] != vk::Image::null() { 2 } else { 1 };
            let (y_view, uv_view) = self.get_or_create_views(vkf)?;

            let y_info = [vk::DescriptorImageInfo::default()
                .image_view(y_view)
                .image_layout(vk::ImageLayout::GENERAL)];
            let uv_info = [vk::DescriptorImageInfo::default()
                .image_view(uv_view)
                .image_layout(vk::ImageLayout::GENERAL)];
            if is_linear {
                let buf_info = [vk::DescriptorBufferInfo::default()
                    .buffer(src_buf)
                    .offset(0)
                    .range(vk::WHOLE_SIZE)];
                let writes = [
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.linear_ds)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(&buf_info),
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.linear_ds)
                        .dst_binding(1)
                        .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                        .image_info(&y_info),
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.linear_ds)
                        .dst_binding(2)
                        .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                        .image_info(&uv_info),
                ];
                unsafe { self.device.update_descriptor_sets(&writes, &[]) };
            } else {
                let src_info = [vk::DescriptorImageInfo::default()
                    .sampler(self.sampler)
                    .image_view(src_view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                let writes = [
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.conv_ds)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&src_info),
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.conv_ds)
                        .dst_binding(1)
                        .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                        .image_info(&y_info),
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.conv_ds)
                        .dst_binding(2)
                        .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                        .image_info(&uv_info),
                ];
                unsafe { self.device.update_descriptor_sets(&writes, &[]) };
            }

            let vkfc = unsafe { &*self.vkfc_ptr };
            if let Some(lock) = vkfc.lock_frame {
                unsafe { lock(self.hw_frames_raw, vkf) };
            }

            let sub_res = (|| -> Result<()> {
                unsafe {
                    self.device.reset_command_buffer(
                        self.cmd_buf,
                        vk::CommandBufferResetFlags::empty(),
                    )?;
                    self.device.begin_command_buffer(
                        self.cmd_buf,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )?;
                    self.record_overlay_upload();

                    if is_linear {
                        let buf_barrier = [vk::BufferMemoryBarrier2::default()
                            .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                            .src_access_mask(vk::AccessFlags2::empty())
                            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                            .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_READ)
                            .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                            .dst_queue_family_index(self.compute_qf)
                            .buffer(src_buf)
                            .offset(0)
                            .size(vk::WHOLE_SIZE)];
                        self.device.cmd_pipeline_barrier2(
                            self.cmd_buf,
                            &vk::DependencyInfo::default().buffer_memory_barriers(&buf_barrier),
                        );
                    } else {
                        let src_barrier = [vk::ImageMemoryBarrier2::default()
                            .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                            .src_access_mask(vk::AccessFlags2::empty())
                            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
                            .old_layout(vk::ImageLayout::GENERAL)
                            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                            .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                            .dst_queue_family_index(self.compute_qf)
                            .image(src_img)
                            .subresource_range(vk::ImageSubresourceRange {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                base_mip_level: 0,
                                level_count: 1,
                                base_array_layer: 0,
                                layer_count: 1,
                            })];
                        self.device.cmd_pipeline_barrier2(
                            self.cmd_buf,
                            &vk::DependencyInfo::default().image_memory_barriers(&src_barrier),
                        );
                    }

                    self.record_dst_barriers(vkf, num_imgs);

                    let (pipe, pipe_layout, desc_set) = if is_linear {
                        (self.linear_pipe, self.linear_pipe_layout, self.linear_ds)
                    } else {
                        (self.conv_pipe, self.conv_pipe_layout, self.conv_ds)
                    };
                    self.device.cmd_bind_pipeline(
                        self.cmd_buf,
                        vk::PipelineBindPoint::COMPUTE,
                        pipe,
                    );
                    self.device.cmd_bind_descriptor_sets(
                        self.cmd_buf,
                        vk::PipelineBindPoint::COMPUTE,
                        pipe_layout,
                        0,
                        &[desc_set],
                        &[],
                    );
                    let push = BgraToYuvPush {
                        src_w: dmabuf.width,
                        src_h: dmabuf.height,
                        dst_w: self.cfg.width,
                        dst_h: self.cfg.height,
                        color_mode: self.color_mode,
                        swizzle_mode,
                        cursor_x: self.cursor_pos.0,
                        cursor_y: self.cursor_pos.1,
                        src_transfer: select_src_transfer(
                            self.cfg.pixel_format,
                            dmabuf.color_space,
                        ),
                        src_is_linear: u32::from(is_linear),
                        src_format: if is_linear {
                            linear_format_mode(dmabuf.drm_fourcc)
                        } else {
                            0
                        },
                        src_stride: dmabuf.strides[0],
                        src_offset: dmabuf.offsets[0],
                        overlay_on: u32::from(self.overlay_has_content),
                    };
                    self.device.cmd_push_constants(
                        self.cmd_buf,
                        pipe_layout,
                        vk::ShaderStageFlags::COMPUTE,
                        0,
                        as_u8_slice(&push),
                    );
                    self.device.cmd_dispatch(
                        self.cmd_buf,
                        self.cfg.width.div_ceil(16),
                        self.cfg.height.div_ceil(16),
                        1,
                    );
                    self.device.end_command_buffer(self.cmd_buf)?;
                }
                self.submit_for_avvk(vkf, num_imgs, wait_sem)
            })();

            if let Some(unlock) = vkfc.unlock_frame {
                unsafe { unlock(self.hw_frames_raw, vkf) };
            }
            sub_res?;
            self.finish_overlay_upload();
            let compute_us = t0.elapsed().as_micros() as u64;
            // Finish the conversion (which also waited on the producer's acquire sync point)
            // before handing the source buffer back to its producer. The encoder reads the
            // converted P010/NV12 image, not the source dmabuf, so releasing now is safe and
            // lets the game render its next frame while VCN encode + network send proceed.
            let _ = unsafe {
                self.device
                    .wait_for_fences(&[self.compute_fence], true, 2_000_000_000)
            };
            if let Some(cb) = on_source_ready.take() {
                cb();
            }

            let mut pkt = ffi::PlEncodedPacket::default();
            let rc = unsafe {
                ffi::pl_avvk_encode_frame(
                    self.avvk_ctx,
                    av_frame,
                    pts_us,
                    c_int::from(force_idr),
                    compute_us,
                    &mut pkt,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if rc < 0 {
                bail!(
                    "hevc_vulkan DMA-BUF encode failed: {}",
                    ffi::cstr_buf_to_string(&err_buf)
                );
            }
            if rc == 1 {
                return Ok(None);
            }
            Ok(Some(pkt))
        })();

        unsafe {
            if !av_frame.is_null() {
                ffi::pl_avvk_free_frame(av_frame);
            }
            if src_view != vk::ImageView::null() {
                self.device.destroy_image_view(src_view, None);
            }
            if src_img != vk::Image::null() {
                self.device.destroy_image(src_img, None);
            }
            if src_buf != vk::Buffer::null() {
                self.device.destroy_buffer(src_buf, None);
            }
            if src_mem != vk::DeviceMemory::null() {
                self.device.free_memory(src_mem, None);
            }
        }
        run
    }

    fn destroy_shm(&mut self) {
        if let Some(s) = self.shm.take() {
            unsafe {
                self.device.destroy_image_view(s.img_view, None);
                self.device.destroy_image(s.img, None);
                self.device.free_memory(s.img_mem, None);
                self.device.unmap_memory(s.buf_mem);
                self.device.destroy_buffer(s.buf, None);
                self.device.free_memory(s.buf_mem, None);
            }
        }
    }

    fn ensure_shm(&mut self, width: u32, height: u32, vk_fmt: vk::Format) -> Result<()> {
        if let Some(ref s) = self.shm
            && s.width == width
            && s.height == height
            && s.vk_fmt == vk_fmt
        {
            return Ok(());
        }
        self.destroy_shm();

        let size = (width as u64) * (height as u64) * 4;
        let buf = unsafe {
            self.device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
        }?;
        let breq = unsafe { self.device.get_buffer_memory_requirements(buf) };
        let btype = self
            .find_memory_type(
                breq.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .ok_or_else(|| anyhow!("no host-visible memory type for SHM"))?;
        let buf_mem = unsafe {
            self.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(breq.size)
                    .memory_type_index(btype),
                None,
            )
        }?;
        unsafe { self.device.bind_buffer_memory(buf, buf_mem, 0) }?;
        let mapped = unsafe {
            self.device
                .map_memory(buf_mem, 0, size, vk::MemoryMapFlags::empty())
        }? as *mut u8;

        let img = unsafe {
            self.device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk_fmt)
                    .extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )
        }?;
        let ireq = unsafe { self.device.get_image_memory_requirements(img) };
        let itype = self
            .find_memory_type(ireq.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .ok_or_else(|| anyhow!("no device-local memory type for SHM image"))?;
        let img_mem = unsafe {
            self.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(ireq.size)
                    .memory_type_index(itype),
                None,
            )
        }?;
        unsafe { self.device.bind_image_memory(img, img_mem, 0) }?;
        let img_view = unsafe {
            self.device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk_fmt)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )
        }?;

        self.shm = Some(ShmStaging {
            width,
            height,
            vk_fmt,
            buf,
            buf_mem,
            mapped,
            img,
            img_mem,
            img_view,
            img_layout: vk::ImageLayout::UNDEFINED,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn encode_shm(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        drm_fourcc: u32,
        pts_us: i64,
        force_idr: bool,
    ) -> Result<Option<ffi::PlEncodedPacket>> {
        let t0 = Instant::now();
        let (vk_fmt, swizzle_mode) = map_drm_fourcc(drm_fourcc);
        self.ensure_shm(width, height, vk_fmt)?;
        self.prepare_overlay()?;

        let (shm_buf, shm_img, shm_view, old_layout) = {
            let s = self.shm.as_mut().unwrap();
            let row_bytes = (width as usize) * 4;
            if stride as usize == row_bytes {
                unsafe {
                    std::ptr::copy_nonoverlapping(pixels.as_ptr(), s.mapped, row_bytes * height as usize);
                }
            } else {
                for y in 0..height as usize {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            pixels.as_ptr().add(y * stride as usize),
                            s.mapped.add(y * row_bytes),
                            row_bytes,
                        );
                    }
                }
            }
            let old = s.img_layout;
            s.img_layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
            (s.buf, s.img, s.img_view, old)
        };

        let mut err_buf = [0 as c_char; 512];
        let mut avvk_raw: *mut c_void = std::ptr::null_mut();
        let av_frame = unsafe {
            ffi::pl_avvk_alloc_frame(
                self.avvk_ctx,
                &mut avvk_raw,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if av_frame.is_null() {
            bail!(
                "pl_avvk_alloc_frame failed: {}",
                ffi::cstr_buf_to_string(&err_buf)
            );
        }

        let vkf = unsafe { &mut *(avvk_raw as *mut AvVkFrame) };
        let num_imgs = if vkf.img[1] != vk::Image::null() { 2 } else { 1 };
        let (y_view, uv_view) = match self.get_or_create_views(vkf) {
            Ok(v) => v,
            Err(e) => {
                unsafe { ffi::pl_avvk_free_frame(av_frame) };
                return Err(e);
            }
        };

        let src_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(shm_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let y_info = [vk::DescriptorImageInfo::default()
            .image_view(y_view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let uv_info = [vk::DescriptorImageInfo::default()
            .image_view(uv_view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(self.conv_ds)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&src_info),
            vk::WriteDescriptorSet::default()
                .dst_set(self.conv_ds)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&y_info),
            vk::WriteDescriptorSet::default()
                .dst_set(self.conv_ds)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&uv_info),
        ];
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };

        let vkfc = unsafe { &*self.vkfc_ptr };
        if let Some(lock) = vkfc.lock_frame {
            unsafe { lock(self.hw_frames_raw, vkf) };
        }

        let sub_res = (|| -> Result<()> {
            unsafe {
                self.device
                    .reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())?;
                self.device.begin_command_buffer(
                    self.cmd_buf,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                self.record_overlay_upload();

                let b1 = [vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                    .src_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
                    .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                    .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                    .old_layout(old_layout)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .image(shm_img)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })];
                self.device.cmd_pipeline_barrier2(
                    self.cmd_buf,
                    &vk::DependencyInfo::default().image_memory_barriers(&b1),
                );

                let copy = [vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    })];
                self.device.cmd_copy_buffer_to_image(
                    self.cmd_buf,
                    shm_buf,
                    shm_img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &copy,
                );

                let b2 = [vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                    .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                    .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                    .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .image(shm_img)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })];
                self.device.cmd_pipeline_barrier2(
                    self.cmd_buf,
                    &vk::DependencyInfo::default().image_memory_barriers(&b2),
                );

                self.record_dst_barriers(vkf, num_imgs);

                self.device.cmd_bind_pipeline(
                    self.cmd_buf,
                    vk::PipelineBindPoint::COMPUTE,
                    self.conv_pipe,
                );
                self.device.cmd_bind_descriptor_sets(
                    self.cmd_buf,
                    vk::PipelineBindPoint::COMPUTE,
                    self.conv_pipe_layout,
                    0,
                    &[self.conv_ds],
                    &[],
                );
                let push = BgraToYuvPush {
                    src_w: width,
                    src_h: height,
                    dst_w: self.cfg.width,
                    dst_h: self.cfg.height,
                    color_mode: self.color_mode,
                    swizzle_mode,
                    cursor_x: self.cursor_pos.0,
                    cursor_y: self.cursor_pos.1,
                    src_transfer: select_src_transfer(
                        self.cfg.pixel_format,
                        SurfaceColorSpace::Sdr,
                    ),
                    src_is_linear: 0,
                    src_format: 0,
                    src_stride: 0,
                    src_offset: 0,
                    overlay_on: u32::from(self.overlay_has_content),
                };
                self.device.cmd_push_constants(
                    self.cmd_buf,
                    self.conv_pipe_layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    as_u8_slice(&push),
                );
                self.device.cmd_dispatch(
                    self.cmd_buf,
                    self.cfg.width.div_ceil(16),
                    self.cfg.height.div_ceil(16),
                    1,
                );
                self.device.end_command_buffer(self.cmd_buf)?;
            }
            self.submit_for_avvk(vkf, num_imgs, vk::Semaphore::null())
        })();

        if let Some(unlock) = vkfc.unlock_frame {
            unsafe { unlock(self.hw_frames_raw, vkf) };
        }
        let compute_us = t0.elapsed().as_micros() as u64;

        if let Err(e) = sub_res {
            unsafe { ffi::pl_avvk_free_frame(av_frame) };
            return Err(e);
        }
        self.finish_overlay_upload();

        let mut pkt = ffi::PlEncodedPacket::default();
        let rc = unsafe {
            ffi::pl_avvk_encode_frame(
                self.avvk_ctx,
                av_frame,
                pts_us,
                c_int::from(force_idr),
                compute_us,
                &mut pkt,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        let _ = unsafe {
            self.device
                .wait_for_fences(&[self.compute_fence], true, 2_000_000_000)
        };
        unsafe { ffi::pl_avvk_free_frame(av_frame) };

        if rc < 0 {
            bail!(
                "hevc_vulkan SHM encode failed: {}",
                ffi::cstr_buf_to_string(&err_buf)
            );
        }
        if rc == 1 {
            return Ok(None);
        }
        Ok(Some(pkt))
    }
}

impl Drop for VulkanZeroCopyEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            // Close AVCodecContext first so all encoder jobs finish before releasing views/pipelines.
            ffi::pl_avvk_close_codec(self.avvk_ctx);
            self.destroy_shm();
            // `OverlayTexture` owns raw Vulkan handles without a Drop impl; a bitwise read is
            // safe here and matches the manual teardown of the other GPU resources.
            let overlay = std::ptr::read(&self.overlay);
            destroy_overlay_texture(&self.device, overlay);
            for v in self.view_cache.drain(..) {
                self.device.destroy_image_view(v.y_view, None);
                self.device.destroy_image_view(v.uv_view, None);
            }
            self.device.destroy_pipeline(self.linear_pipe, None);
            self.device.destroy_pipeline_layout(self.linear_pipe_layout, None);
            self.device.destroy_descriptor_set_layout(self.linear_ds_layout, None);
            self.device.destroy_pipeline(self.conv_pipe, None);
            self.device.destroy_pipeline_layout(self.conv_pipe_layout, None);
            self.device.destroy_descriptor_set_layout(self.conv_ds_layout, None);
            self.device.destroy_pipeline(self.tp_pipe, None);
            self.device.destroy_pipeline_layout(self.tp_pipe_layout, None);
            self.device.destroy_descriptor_set_layout(self.tp_ds_layout, None);
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_semaphore(self.ext_sync_sem, None);
            self.device.destroy_fence(self.compute_fence, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            ffi::pl_avvk_destroy(self.avvk_ctx);
        }
    }
}
