#ifndef WAYDECK_FFMPEG_VK_BRIDGE_H
#define WAYDECK_FFMPEG_VK_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum {
    PL_CODEC_HEVC = 0,
    PL_CODEC_AV1  = 1,
    PL_CODEC_H264 = 2,
} PlVideoCodec;

typedef enum {
    PL_PIXFMT_NV12_BT601_FULL    = 0,
    PL_PIXFMT_NV12_BT709_LIMITED = 1,
    PL_PIXFMT_P010_BT709         = 2,
    PL_PIXFMT_P010_BT2020        = 3,
} PlPixelFormat;

typedef struct {
    int device_index;
    uint32_t width;
    uint32_t height;
    uint32_t fps_num;
    uint32_t fps_den;
    uint32_t bitrate_kbps;
    PlVideoCodec codec;
    PlPixelFormat pixel_format;
} PlAvVkConfig;

typedef struct {
    uint8_t *data;
    size_t size;
    int is_keyframe;
    int64_t pts_us;
    uint64_t compute_us;
    uint64_t encode_us;
} PlEncodedPacket;

typedef struct {
    uint16_t primaries_x[3]; /* RGB order, normalized to 50,000 */
    uint16_t primaries_y[3];
    uint16_t white_point_x;
    uint16_t white_point_y;
    uint16_t max_display_luminance; /* nits */
    uint16_t min_display_luminance; /* 1/10000th nit */
    uint16_t max_content_light_level; /* nits */
    uint16_t max_frame_average_light_level; /* nits */
} PlHdrMetadata;

typedef struct PlAvVkContext PlAvVkContext;

/* Pure FFmpeg Vulkan HWDevice/HWFrames/AVCodecContext wrapper (no vulkan-headers needed).
 * Exposes raw AVHWDeviceContext / AVVulkanDeviceContext / AVHWFramesContext / AVVulkanFramesContext
 * pointers directly to Rust `ash` for zero-copy GPU Compute into AVVkFrame VRAM images! */
PlAvVkContext *pl_avvk_create(const PlAvVkConfig *cfg, char *err_buf, size_t err_buf_len);
void pl_avvk_close_codec(PlAvVkContext *ctx);
void pl_avvk_destroy(PlAvVkContext *ctx);

const char *pl_avvk_codec_name(const PlAvVkContext *ctx);
void *pl_avvk_hw_dev_raw(PlAvVkContext *ctx);
void *pl_avvk_vk_dev_ctx(PlAvVkContext *ctx);
void *pl_avvk_hw_frames_raw(PlAvVkContext *ctx);
void *pl_avvk_vk_frames_ctx(PlAvVkContext *ctx);

/* Allocates a frame from AVHWFramesContext; writes `AVVkFrame*` to *out_avvk_frame. */
void *pl_avvk_alloc_frame(
    PlAvVkContext *ctx,
    void **out_avvk_frame,
    char *err_buf,
    size_t err_buf_len
);
void pl_avvk_free_frame(void *av_frame);

int pl_avvk_encode_frame(
    PlAvVkContext *ctx,
    void *av_frame,
    int64_t pts_us,
    int force_idr,
    uint64_t compute_us,
    PlEncodedPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
);

int pl_avvk_set_bitrate(PlAvVkContext *ctx, uint32_t bitrate_kbps);
void pl_avvk_set_hdr_metadata(PlAvVkContext *ctx, const PlHdrMetadata *meta);
void pl_encoded_packet_free(PlEncodedPacket *pkt);

#ifdef __cplusplus
}
#endif

#endif /* WAYDECK_FFMPEG_VK_BRIDGE_H */
