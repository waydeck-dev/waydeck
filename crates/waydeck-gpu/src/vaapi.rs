//! Minimal VAAPI encode-capability probe backed by a small C shim in `csrc/vaapi_probe.c`
//! (uses the same system libva / libva-drm already linked by waydeck-server).

use std::ffi::{c_char, c_int, CString};

use anyhow::{bail, Result};
use waydeck_proto::VideoCodec;

const VA_CODEC_H264: u32 = 1 << 0;
const VA_CODEC_HEVC: u32 = 1 << 1;
const VA_CODEC_AV1: u32 = 1 << 2;

unsafe extern "C" {
    fn pl_vaapi_probe_codecs(device_path: *const c_char) -> c_int;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VaapiCodecMask(pub u32);

impl VaapiCodecMask {
    pub fn supports_h264(self) -> bool {
        self.0 & VA_CODEC_H264 != 0
    }
    pub fn supports_hevc(self) -> bool {
        self.0 & VA_CODEC_HEVC != 0
    }
    pub fn supports_av1(self) -> bool {
        self.0 & VA_CODEC_AV1 != 0
    }
    pub fn supports(self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => self.supports_h264(),
            VideoCodec::Hevc => self.supports_hevc(),
            VideoCodec::Av1 => self.supports_av1(),
        }
    }
    pub fn any(self) -> bool {
        self.0 != 0
    }
}

pub fn probe_vaapi_codecs(device_path: &str) -> Result<VaapiCodecMask> {
    let c_path = CString::new(device_path)?;
    let rc = unsafe { pl_vaapi_probe_codecs(c_path.as_ptr()) };
    if rc < 0 {
        let reason = match rc {
            -1 => "打开 DRM render node 失败",
            -2 => "vaGetDisplayDRM 失败（驱动可能未提供 libva-drm 支持）",
            -3 => "vaInitialize 失败（缺少 VAAPI 驱动或节点不支持）",
            -4 => "vaQueryConfigProfiles 失败",
            _ => "未知 libva 错误",
        };
        bail!("{reason} (rc={rc})");
    }
    Ok(VaapiCodecMask(rc as u32))
}
