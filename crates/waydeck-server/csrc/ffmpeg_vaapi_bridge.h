#ifndef WAYDECK_FFMPEG_VAAPI_BRIDGE_H
#define WAYDECK_FFMPEG_VAAPI_BRIDGE_H

#include "ffmpeg_vk_bridge.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    const char *drm_device; /* e.g. "/dev/dri/renderD129" */
    uint32_t width;
    uint32_t height;
    uint32_t fps_num;
    uint32_t fps_den;
    uint32_t bitrate_kbps;
    PlVideoCodec codec;
    PlPixelFormat pixel_format;
} PlVaapiEncoderConfig;

typedef struct PlVaapiEncoder PlVaapiEncoder;

PlVaapiEncoder *pl_vaapi_enc_create(
    const PlVaapiEncoderConfig *cfg,
    char *err_buf,
    size_t err_buf_len
);
void pl_vaapi_enc_destroy(PlVaapiEncoder *enc);

const char *pl_vaapi_enc_codec_name(const PlVaapiEncoder *enc);
int pl_vaapi_enc_set_bitrate(PlVaapiEncoder *enc, uint32_t bitrate_kbps);
void pl_vaapi_enc_set_hdr_metadata(PlVaapiEncoder *enc, const PlHdrMetadata *meta);

int pl_vaapi_enc_encode_test_pattern(
    PlVaapiEncoder *enc,
    uint32_t frame_id,
    int64_t pts_us,
    int force_idr,
    PlEncodedPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
);

int pl_vaapi_enc_encode_shm(
    PlVaapiEncoder *enc,
    const uint8_t *pixels,
    uint32_t width,
    uint32_t height,
    uint32_t stride,
    uint32_t drm_fourcc,
    int64_t pts_us,
    int force_idr,
    PlEncodedPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
);

#ifdef __cplusplus
}
#endif

#endif /* WAYDECK_FFMPEG_VAAPI_BRIDGE_H */
