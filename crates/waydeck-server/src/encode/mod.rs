use std::ffi::{c_char, c_int, c_void, CString};
use std::os::fd::RawFd;

use anyhow::{anyhow, bail, Result};
use waydeck_proto::{HdrMetadata, PixelFormat, VideoCodec, VideoFrameFlags};

use crate::compositor::SurfaceColorSpace;

mod ffi;
mod vulkan;

static TEST_PATTERN_NV12_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/test_pattern_nv12.spv"));
static TEST_PATTERN_P010_SPV: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/test_pattern_p010.spv"));
static BGRA_TO_NV12_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bgra_to_nv12.spv"));
static BGRA_TO_P010_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bgra_to_p010.spv"));
static LINEAR_TO_NV12_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/linear_to_nv12.spv"));
static LINEAR_TO_P010_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/linear_to_p010.spv"));

#[derive(Debug, Clone)]
pub struct VulkanDeviceInfo {
    pub index: u32,
    pub name: String,
    pub driver_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub has_video_encode_h265: bool,
    pub has_video_encode_av1: bool,
    pub has_intra_refresh: bool,
    pub has_dmabuf_import: bool,
    pub has_drm_modifier: bool,
    pub has_external_semaphore_fd: bool,
}

pub fn probe_vulkan_devices() -> Result<Vec<VulkanDeviceInfo>> {
    vulkan::probe_devices()
}

pub fn query_vulkan_drm_modifiers(device_index: Option<i32>, drm_fourcc: u32) -> Vec<u64> {
    vulkan::query_drm_modifiers(device_index, drm_fourcc)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderBackend {
    /// Zero-copy Rust `ash` Vulkan Compute + FFmpeg `hevc_vulkan` / `av1_vulkan` (primary path).
    Vulkan,
    /// Fallback FFmpeg `hevc_vaapi` / `av1_vaapi` on `/dev/dri/renderD129`.
    Vaapi,
}

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub backend: EncoderBackend,
    pub vulkan_device_index: Option<i32>,
    pub drm_device: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub bitrate_kbps: u32,
    pub codec: VideoCodec,
    pub pixel_format: PixelFormat,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            backend: EncoderBackend::Vulkan,
            vulkan_device_index: None,
            drm_device: "/dev/dri/renderD129".into(),
            width: 2560,
            height: 1664,
            fps_num: 60,
            fps_den: 1,
            bitrate_kbps: 80_000,
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12FullBt601,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DmabufDescriptor {
    pub width: u32,
    pub height: u32,
    pub drm_fourcc: u32,
    pub drm_modifier: u64,
    pub num_planes: u32,
    pub fds: [RawFd; 4],
    pub offsets: [u32; 4],
    pub strides: [u32; 4],
    pub sync_fd: Option<RawFd>,
    pub color_space: SurfaceColorSpace,
}

#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub frame_id: u32,
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub frame_flags: VideoFrameFlags,
    pub render_done_us: u64,
    pub encode_done_us: u64,
    pub compute_us: u64,
    pub encode_us: u64,
}

/// Multiplier on the ABR/web UI base bitrate while the OSD toolbar is expanded.
const OSD_QUALITY_BOOST_FACTOR: f64 = 1.4;
/// Absolute headroom (kbps) guaranteed while boosting, even on heavily throttled links.
const OSD_QUALITY_BOOST_MIN_ADD_KBPS: u32 = 2_000;

/// Computes the temporary encoder bitrate used while the OSD panel is open.
/// `cap_kbps` is the session's hard ceiling (user-configured max bitrate); boost never
/// exceeds it and never lowers the current base bitrate.
pub(crate) fn osd_boost_bitrate(base_kbps: u32, cap_kbps: u32) -> u32 {
    let scaled = (base_kbps as f64 * OSD_QUALITY_BOOST_FACTOR).round() as u32;
    let boosted = scaled.max(base_kbps.saturating_add(OSD_QUALITY_BOOST_MIN_ADD_KBPS));
    boosted.min(cap_kbps.max(base_kbps))
}

enum InnerEncoder {
    Vulkan(Box<vulkan::VulkanZeroCopyEncoder>),
    Vaapi(*mut c_void),
}

// SAFETY: Encoder handle is exclusively owned by the encoding thread.
unsafe impl Send for InnerEncoder {}

impl Drop for InnerEncoder {
    fn drop(&mut self) {
        if let InnerEncoder::Vaapi(ptr) = *self {
            unsafe { ffi::pl_vaapi_enc_destroy(ptr) };
        }
    }
}

pub struct VideoEncoder {
    cfg: EncoderConfig,
    /// Bitrate requested by ABR / web UI / OSD actions, independent of any temporary boost.
    base_bitrate_kbps: u32,
    osd_quality_boost: bool,
    osd_boost_cap_kbps: u32,
    inner: InnerEncoder,
    gpu_name: String,
    codec_name: String,
    has_intra_refresh: bool,
}

impl VideoEncoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self> {
        let base_bitrate_kbps = cfg.bitrate_kbps;
        match cfg.backend {
            EncoderBackend::Vulkan => {
                let (tp_spv, conv_spv, linear_spv) = if cfg.pixel_format.is_10bit() {
                    (TEST_PATTERN_P010_SPV, BGRA_TO_P010_SPV, LINEAR_TO_P010_SPV)
                } else {
                    (TEST_PATTERN_NV12_SPV, BGRA_TO_NV12_SPV, LINEAR_TO_NV12_SPV)
                };
                let vk_enc = vulkan::VulkanZeroCopyEncoder::new(
                    cfg.clone(),
                    tp_spv,
                    conv_spv,
                    linear_spv,
                )?;
                let gpu_name = vk_enc.gpu_name().to_owned();
                let codec_name = vk_enc.codec_name().to_owned();
                let has_intra_refresh = vk_enc.has_intra_refresh();
                Ok(Self {
                    cfg,
                    base_bitrate_kbps,
                    osd_quality_boost: false,
                    osd_boost_cap_kbps: u32::MAX,
                    inner: InnerEncoder::Vulkan(Box::new(vk_enc)),
                    gpu_name,
                    codec_name,
                    has_intra_refresh,
                })
            }
            EncoderBackend::Vaapi => {
                let mut err_buf = [0 as c_char; 512];
                let c_dev = CString::new(cfg.drm_device.as_str())
                    .map_err(|_| anyhow!("invalid drm_device path"))?;
                let c_cfg = ffi::PlVaapiEncoderConfig {
                    drm_device: c_dev.as_ptr(),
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
                let ptr = unsafe {
                    ffi::pl_vaapi_enc_create(&c_cfg, err_buf.as_mut_ptr(), err_buf.len())
                };
                if ptr.is_null() {
                    bail!(
                        "VAAPI encoder init failed: {}",
                        ffi::cstr_buf_to_string(&err_buf)
                    );
                }
                let codec_name =
                    ffi::cptr_to_string(unsafe { ffi::pl_vaapi_enc_codec_name(ptr) });
                Ok(Self {
                    gpu_name: format!("VAAPI ({})", cfg.drm_device),
                    cfg,
                    base_bitrate_kbps,
                    osd_quality_boost: false,
                    osd_boost_cap_kbps: u32::MAX,
                    inner: InnerEncoder::Vaapi(ptr),
                    codec_name,
                    has_intra_refresh: false,
                })
            }
        }
    }

    pub fn config(&self) -> &EncoderConfig {
        &self.cfg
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
        if let InnerEncoder::Vulkan(vk) = &mut self.inner {
            vk.set_cursor_pos(pos);
        }
    }

    /// Uploads a dirty OSD overlay rectangle to be composited into subsequent encoded frames
    /// (Vulkan backend only; VAAPI fallback ignores the overlay).
    pub fn set_overlay_frame(&mut self, frame: crate::osd::OverlayFrame) {
        if let InnerEncoder::Vulkan(vk) = &mut self.inner {
            vk.set_overlay_frame(frame);
        }
    }

    /// Sets the ABR / web UI base bitrate. Any active OSD quality boost is layered on top
    /// so congestion backoff and recovery never clobber the temporary OSD headroom.
    pub fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<()> {
        self.base_bitrate_kbps = bitrate_kbps;
        self.apply_current_bitrate()
    }

    /// Temporarily raises the hardware encoder bitrate while the OSD panel is expanded so
    /// toolbar text and edges stay legible even when ABR has throttled the game stream.
    /// `cap_kbps` is the session's hard ceiling; the encoder is only reconfigured when the
    /// effective bitrate actually changes (avoids repeated `avcodec_open2` churn).
    pub fn set_osd_quality_boost(&mut self, enabled: bool, cap_kbps: u32) -> Result<()> {
        let cap = cap_kbps.max(self.base_bitrate_kbps);
        if self.osd_quality_boost == enabled && (!enabled || self.osd_boost_cap_kbps == cap) {
            return Ok(());
        }
        self.osd_quality_boost = enabled;
        self.osd_boost_cap_kbps = cap;
        self.apply_current_bitrate()
    }

    pub fn osd_quality_boost_active(&self) -> bool {
        self.osd_quality_boost
    }

    /// Effective bitrate currently applied to the hardware encoder (base + optional boost).
    pub fn effective_bitrate_kbps(&self) -> u32 {
        if self.osd_quality_boost {
            osd_boost_bitrate(self.base_bitrate_kbps, self.osd_boost_cap_kbps)
        } else {
            self.base_bitrate_kbps
        }
    }

    fn apply_current_bitrate(&mut self) -> Result<()> {
        let target = self.effective_bitrate_kbps();
        if self.cfg.bitrate_kbps == target {
            return Ok(());
        }
        match &mut self.inner {
            InnerEncoder::Vulkan(vk) => vk.set_bitrate_kbps(target)?,
            InnerEncoder::Vaapi(ptr) => {
                let rc = unsafe { ffi::pl_vaapi_enc_set_bitrate(*ptr, target) };
                if rc < 0 {
                    bail!("failed to update VAAPI bitrate to {target} kbps");
                }
            }
        }
        self.cfg.bitrate_kbps = target;
        Ok(())
    }

    pub fn set_hdr_metadata(&mut self, meta: Option<HdrMetadata>) {
        let c_meta = meta.map(|m| ffi::PlHdrMetadata {
            primaries_x: [
                m.display_primaries[0].0,
                m.display_primaries[1].0,
                m.display_primaries[2].0,
            ],
            primaries_y: [
                m.display_primaries[0].1,
                m.display_primaries[1].1,
                m.display_primaries[2].1,
            ],
            white_point_x: m.white_point.0,
            white_point_y: m.white_point.1,
            max_display_luminance: m.max_display_luminance,
            min_display_luminance: m.min_display_luminance,
            max_content_light_level: m.max_content_light_level,
            max_frame_average_light_level: m.max_frame_average_light_level,
        });
        match &mut self.inner {
            InnerEncoder::Vulkan(vk) => vk.set_hdr_metadata(c_meta),
            InnerEncoder::Vaapi(ptr) => match c_meta {
                Some(m) => unsafe { ffi::pl_vaapi_enc_set_hdr_metadata(*ptr, &m) },
                None => unsafe { ffi::pl_vaapi_enc_set_hdr_metadata(*ptr, std::ptr::null()) },
            },
        }
    }

    fn base_frame_flags(&self, is_keyframe: bool) -> VideoFrameFlags {
        let mut flags = VideoFrameFlags::empty();
        if is_keyframe {
            flags |= VideoFrameFlags::KEYFRAME_IDR;
        }
        if self.cfg.pixel_format == PixelFormat::Nv12FullBt601 {
            flags |= VideoFrameFlags::BT601_FULL;
        }
        if self.cfg.pixel_format.is_10bit() {
            flags |= VideoFrameFlags::P010_10BIT;
        }
        match self.cfg.codec {
            VideoCodec::Hevc => {}
            VideoCodec::Av1 => flags |= VideoFrameFlags::CODEC_AV1,
            VideoCodec::H264 => flags |= VideoFrameFlags::CODEC_H264,
        }
        flags
    }

    fn finalize_packet(
        &self,
        frame_id: u32,
        render_done_us: u64,
        mut pkt: ffi::PlEncodedPacket,
    ) -> EncodedVideoFrame {
        let data = if !pkt.data.is_null() && pkt.size > 0 {
            unsafe { std::slice::from_raw_parts(pkt.data, pkt.size).to_vec() }
        } else {
            Vec::new()
        };
        let is_keyframe = pkt.is_keyframe != 0;
        let compute_us = pkt.compute_us;
        let encode_us = pkt.encode_us;
        unsafe { ffi::pl_encoded_packet_free(&mut pkt) };

        let encode_done_us = waydeck_sync::now_us();
        EncodedVideoFrame {
            frame_id,
            data,
            is_keyframe,
            frame_flags: self.base_frame_flags(is_keyframe),
            render_done_us,
            encode_done_us,
            compute_us,
            encode_us,
        }
    }

    pub fn encode_test_pattern(
        &mut self,
        frame_id: u32,
        render_done_us: u64,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>> {
        let pkt_opt = match &mut self.inner {
            InnerEncoder::Vulkan(vk) => {
                vk.encode_test_pattern(frame_id, render_done_us as i64, force_idr)?
            }
            InnerEncoder::Vaapi(ptr) => {
                let mut err_buf = [0 as c_char; 512];
                let mut pkt = ffi::PlEncodedPacket::default();
                let rc = unsafe {
                    ffi::pl_vaapi_enc_encode_test_pattern(
                        *ptr,
                        frame_id,
                        render_done_us as i64,
                        c_int::from(force_idr),
                        &mut pkt,
                        err_buf.as_mut_ptr(),
                        err_buf.len(),
                    )
                };
                if rc < 0 {
                    bail!(
                        "VAAPI test pattern encode failed: {}",
                        ffi::cstr_buf_to_string(&err_buf)
                    );
                }
                if rc == 1 { None } else { Some(pkt) }
            }
        };
        Ok(pkt_opt.map(|p| self.finalize_packet(frame_id, render_done_us, p)))
    }

    pub fn encode_dmabuf(
        &mut self,
        frame_id: u32,
        dmabuf: &DmabufDescriptor,
        render_done_us: u64,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>> {
        let pkt_opt = match &mut self.inner {
            InnerEncoder::Vulkan(vk) => {
                vk.encode_dmabuf(dmabuf, render_done_us as i64, force_idr)?
            }
            InnerEncoder::Vaapi(_) => {
                bail!("DMA-BUF direct compute import requires the Vulkan encoder backend");
            }
        };
        Ok(pkt_opt.map(|p| self.finalize_packet(frame_id, render_done_us, p)))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn encode_shm(
        &mut self,
        frame_id: u32,
        pixels: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        drm_fourcc: u32,
        render_done_us: u64,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>> {
        let required = (stride as usize).saturating_mul(height as usize);
        if pixels.len() < required {
            bail!("SHM buffer too small: {} < {}", pixels.len(), required);
        }
        let pkt_opt = match &mut self.inner {
            InnerEncoder::Vulkan(vk) => vk.encode_shm(
                pixels,
                width,
                height,
                stride,
                drm_fourcc,
                render_done_us as i64,
                force_idr,
            )?,
            InnerEncoder::Vaapi(ptr) => {
                let mut err_buf = [0 as c_char; 512];
                let mut pkt = ffi::PlEncodedPacket::default();
                let rc = unsafe {
                    ffi::pl_vaapi_enc_encode_shm(
                        *ptr,
                        pixels.as_ptr(),
                        width,
                        height,
                        stride,
                        drm_fourcc,
                        render_done_us as i64,
                        c_int::from(force_idr),
                        &mut pkt,
                        err_buf.as_mut_ptr(),
                        err_buf.len(),
                    )
                };
                if rc < 0 {
                    bail!(
                        "VAAPI SHM encode failed: {}",
                        ffi::cstr_buf_to_string(&err_buf)
                    );
                }
                if rc == 1 { None } else { Some(pkt) }
            }
        };
        Ok(pkt_opt.map(|p| self.finalize_packet(frame_id, render_done_us, p)))
    }
}

#[cfg(test)]
mod tests {
    use super::osd_boost_bitrate;

    #[test]
    fn osd_boost_adds_headroom_within_cap() {
        assert_eq!(osd_boost_bitrate(80_000, 150_000), 112_000);
        assert_eq!(osd_boost_bitrate(1_500, 150_000), 3_500);
        assert_eq!(osd_boost_bitrate(10_000, 150_000), 14_000);
    }

    #[test]
    fn osd_boost_respects_cap_and_never_lowers_base() {
        assert_eq!(osd_boost_bitrate(100_000, 110_000), 110_000);
        assert_eq!(osd_boost_bitrate(120_000, 100_000), 120_000);
        assert_eq!(osd_boost_bitrate(0, 0), 0);
    }
}
