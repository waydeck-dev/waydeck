use std::ffi::{c_char, c_int, c_void, CStr};

#[repr(C)]
pub struct PlAvVkConfig {
    pub device_index: c_int,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub bitrate_kbps: u32,
    pub codec: c_int,
    pub pixel_format: c_int,
}

#[repr(C)]
pub struct PlVaapiEncoderConfig {
    pub drm_device: *const c_char,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub bitrate_kbps: u32,
    pub codec: c_int,
    pub pixel_format: c_int,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct PlHdrMetadata {
    pub primaries_x: [u16; 3],
    pub primaries_y: [u16; 3],
    pub white_point_x: u16,
    pub white_point_y: u16,
    pub max_display_luminance: u16,
    pub min_display_luminance: u16,
    pub max_content_light_level: u16,
    pub max_frame_average_light_level: u16,
}

#[repr(C)]
#[derive(Default)]
pub struct PlEncodedPacket {
    pub data: *mut u8,
    pub size: usize,
    pub is_keyframe: c_int,
    pub pts_us: i64,
    pub compute_us: u64,
    pub encode_us: u64,
}

unsafe extern "C" {
    pub fn pl_avvk_create(
        cfg: *const PlAvVkConfig,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    pub fn pl_avvk_close_codec(ctx: *mut c_void);
    pub fn pl_avvk_destroy(ctx: *mut c_void);
    pub fn pl_avvk_codec_name(ctx: *const c_void) -> *const c_char;
    pub fn pl_avvk_hw_dev_raw(ctx: *mut c_void) -> *mut c_void;
    pub fn pl_avvk_vk_dev_ctx(ctx: *mut c_void) -> *mut c_void;
    pub fn pl_avvk_hw_frames_raw(ctx: *mut c_void) -> *mut c_void;
    pub fn pl_avvk_vk_frames_ctx(ctx: *mut c_void) -> *mut c_void;
    pub fn pl_avvk_alloc_frame(
        ctx: *mut c_void,
        out_avvk_frame: *mut *mut c_void,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    pub fn pl_avvk_free_frame(av_frame: *mut c_void);
    pub fn pl_avvk_encode_frame(
        ctx: *mut c_void,
        av_frame: *mut c_void,
        pts_us: i64,
        force_idr: c_int,
        compute_us: u64,
        out_pkt: *mut PlEncodedPacket,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;
    pub fn pl_avvk_set_bitrate(ctx: *mut c_void, bitrate_kbps: u32) -> c_int;
    pub fn pl_avvk_set_hdr_metadata(ctx: *mut c_void, meta: *const PlHdrMetadata);
    pub fn pl_encoded_packet_free(pkt: *mut PlEncodedPacket);

    pub fn pl_vaapi_enc_create(
        cfg: *const PlVaapiEncoderConfig,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    pub fn pl_vaapi_enc_destroy(enc: *mut c_void);
    pub fn pl_vaapi_enc_codec_name(enc: *const c_void) -> *const c_char;
    pub fn pl_vaapi_enc_set_bitrate(enc: *mut c_void, bitrate_kbps: u32) -> c_int;
    pub fn pl_vaapi_enc_set_hdr_metadata(enc: *mut c_void, meta: *const PlHdrMetadata);
    pub fn pl_vaapi_enc_encode_test_pattern(
        enc: *mut c_void,
        frame_id: u32,
        pts_us: i64,
        force_idr: c_int,
        out_pkt: *mut PlEncodedPacket,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;
    pub fn pl_vaapi_enc_encode_shm(
        enc: *mut c_void,
        pixels: *const u8,
        width: u32,
        height: u32,
        stride: u32,
        drm_fourcc: u32,
        pts_us: i64,
        force_idr: c_int,
        out_pkt: *mut PlEncodedPacket,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;
}

pub fn cstr_buf_to_string(buf: &[c_char]) -> String {
    let cstr = unsafe { CStr::from_ptr(buf.as_ptr()) };
    cstr.to_string_lossy().into_owned()
}

pub fn cptr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
}
