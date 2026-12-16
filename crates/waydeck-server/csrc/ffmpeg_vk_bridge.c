#define _GNU_SOURCE
#include "ffmpeg_vk_bridge.h"

#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/dict.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/pixfmt.h>

struct PlAvVkContext {
    PlAvVkConfig cfg;
    char codec_name[64];
    int is_p010;
    int has_hdr_meta;
    PlHdrMetadata hdr_meta;
    AVBufferRef *hw_dev_ctx;
    AVBufferRef *hw_frames_ctx;
    AVCodecContext *avctx;
    AVPacket *avpkt;
};

static PlHdrMetadata vk_default_hdr_meta(void) {
    PlHdrMetadata m;
    m.primaries_x[0] = 35400; m.primaries_y[0] = 14600;
    m.primaries_x[1] = 8500;  m.primaries_y[1] = 39850;
    m.primaries_x[2] = 6550;  m.primaries_y[2] = 2300;
    m.white_point_x = 15635;  m.white_point_y = 16450;
    m.max_display_luminance = 1000;
    m.min_display_luminance = 50;
    m.max_content_light_level = 1000;
    m.max_frame_average_light_level = 400;
    return m;
}

static void vk_attach_hdr_side_data(AVFrame *frame, const PlHdrMetadata *meta) {
    av_frame_remove_side_data(frame, AV_FRAME_DATA_MASTERING_DISPLAY_METADATA);
    av_frame_remove_side_data(frame, AV_FRAME_DATA_CONTENT_LIGHT_LEVEL);

    AVMasteringDisplayMetadata *mdm = av_mastering_display_metadata_create_side_data(frame);
    if (mdm) {
        for (int i = 0; i < 3; i++) {
            mdm->display_primaries[i][0] = av_make_q(meta->primaries_x[i], 50000);
            mdm->display_primaries[i][1] = av_make_q(meta->primaries_y[i], 50000);
        }
        mdm->white_point[0] = av_make_q(meta->white_point_x, 50000);
        mdm->white_point[1] = av_make_q(meta->white_point_y, 50000);
        mdm->max_luminance = av_make_q(meta->max_display_luminance, 1);
        mdm->min_luminance = av_make_q(meta->min_display_luminance, 10000);
        mdm->has_primaries = 1;
        mdm->has_luminance = 1;
    }

    if (meta->max_content_light_level > 0 || meta->max_frame_average_light_level > 0) {
        AVContentLightMetadata *cll = av_content_light_metadata_create_side_data(frame);
        if (cll) {
            cll->MaxCLL = meta->max_content_light_level;
            cll->MaxFALL = meta->max_frame_average_light_level;
        }
    }
}

static uint64_t vk_mono_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)(ts.tv_nsec / 1000ULL);
}

static void vk_set_err(char *buf, size_t len, const char *fmt, ...) {
    if (!buf || len == 0) return;
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, len, fmt, ap);
    va_end(ap);
}

static void vk_set_av_err(char *buf, size_t len, const char *prefix, int errnum) {
    char avbuf[AV_ERROR_MAX_STRING_SIZE] = {0};
    av_strerror(errnum, avbuf, sizeof(avbuf));
    vk_set_err(buf, len, "%s: %s (%d)", prefix, avbuf, errnum);
}

static int vk_open_codec(PlAvVkContext *ctx, char *err_buf, size_t err_buf_len) {
    const AVCodec *codec = avcodec_find_encoder_by_name(ctx->codec_name);
    if (!codec) {
        vk_set_err(err_buf, err_buf_len, "FFmpeg encoder '%s' not found", ctx->codec_name);
        return -1;
    }

    AVCodecContext *new_avctx = avcodec_alloc_context3(codec);
    if (!new_avctx) {
        vk_set_err(err_buf, err_buf_len, "avcodec_alloc_context3 failed");
        return -1;
    }

    const PlAvVkConfig *cfg = &ctx->cfg;
    new_avctx->width = (int)cfg->width;
    new_avctx->height = (int)cfg->height;
    new_avctx->pix_fmt = AV_PIX_FMT_VULKAN;
    new_avctx->time_base = (AVRational){1, 1000000};
    new_avctx->framerate = (AVRational){(int)cfg->fps_num, (int)cfg->fps_den};
    new_avctx->max_b_frames = 0;
    /* Keep periodic IDRs disabled for minutes while keeping HEVC log2_max_pic_order_cnt_lsb_minus4 <= 12! */
    new_avctx->gop_size = 16384;
    new_avctx->keyint_min = 0;
    new_avctx->flags |= AV_CODEC_FLAG_CLOSED_GOP;

    int64_t bps = (int64_t)cfg->bitrate_kbps * 1000LL;
    new_avctx->bit_rate = bps;
    new_avctx->rc_max_rate = bps;
    int64_t fps = cfg->fps_num / (cfg->fps_den ? cfg->fps_den : 1);
    if (fps < 1) fps = 60;
    /* Use a relaxed 6-frame VBV buffer at low WAN bitrates (<=20 Mbps) to preserve VMAF and
     * bitrate accuracy, while keeping a tight 2-frame VBV buffer on high-bitrate LAN streams. */
    int64_t vbv_frames = (cfg->bitrate_kbps <= 20000) ? 6 : 2;
    new_avctx->rc_buffer_size = (int)((bps / fps) * vbv_frames);

    switch (cfg->pixel_format) {
        case PL_PIXFMT_NV12_BT601_FULL:
            /* Phase 1 zero-fork macOS gpui::surface() contract (`420f`, BT.601 Full-Range) */
            new_avctx->color_range = AVCOL_RANGE_JPEG;
            new_avctx->colorspace = AVCOL_SPC_BT470BG;
            new_avctx->color_primaries = AVCOL_PRI_BT470BG;
            new_avctx->color_trc = AVCOL_TRC_IEC61966_2_1;
            break;
        case PL_PIXFMT_NV12_BT709_LIMITED:
        case PL_PIXFMT_P010_BT709:
            new_avctx->color_range = AVCOL_RANGE_MPEG;
            new_avctx->colorspace = AVCOL_SPC_BT709;
            new_avctx->color_primaries = AVCOL_PRI_BT709;
            new_avctx->color_trc = AVCOL_TRC_BT709;
            break;
        case PL_PIXFMT_P010_BT2020:
            new_avctx->color_range = AVCOL_RANGE_MPEG;
            new_avctx->colorspace = AVCOL_SPC_BT2020_NCL;
            new_avctx->color_primaries = AVCOL_PRI_BT2020;
            new_avctx->color_trc = AVCOL_TRC_SMPTE2084;
            break;
    }

    new_avctx->hw_frames_ctx = av_buffer_ref(ctx->hw_frames_ctx);

    AVDictionary *opts = NULL;
    av_dict_set(&opts, "async_depth", "1", 0);
    av_dict_set(&opts, "tune", "ull", 0);
    av_dict_set(&opts, "usage", "stream", 0);
    av_dict_set(&opts, "content", "rendered", 0);
    av_dict_set(&opts, "rc_mode", "cbr", 0);
    av_dict_set(&opts, "idr_interval", "0", 0);
    if (cfg->codec == PL_CODEC_HEVC) {
        av_dict_set(&opts, "profile", ctx->is_p010 ? "main10" : "main", 0);
    }

    int ret = avcodec_open2(new_avctx, codec, &opts);
    av_dict_free(&opts);
    if (ret < 0) {
        vk_set_av_err(err_buf, err_buf_len, "avcodec_open2(vulkan) failed", ret);
        avcodec_free_context(&new_avctx);
        return -1;
    }

    if (ctx->avpkt) {
        av_packet_unref(ctx->avpkt);
    }
    if (ctx->avctx) {
        avcodec_free_context(&ctx->avctx);
    }
    ctx->avctx = new_avctx;
    return 0;
}

PlAvVkContext *pl_avvk_create(const PlAvVkConfig *cfg, char *err_buf, size_t err_buf_len) {
    if (!cfg || cfg->width < 64 || cfg->height < 64) {
        vk_set_err(err_buf, err_buf_len, "invalid encoder dimensions");
        return NULL;
    }

    PlAvVkContext *ctx = calloc(1, sizeof(PlAvVkContext));
    if (!ctx) {
        vk_set_err(err_buf, err_buf_len, "out of memory");
        return NULL;
    }
    ctx->cfg = *cfg;
    ctx->is_p010 = (cfg->pixel_format == PL_PIXFMT_P010_BT709 ||
                    cfg->pixel_format == PL_PIXFMT_P010_BT2020);
    if (cfg->pixel_format == PL_PIXFMT_P010_BT2020) {
        ctx->has_hdr_meta = 1;
        ctx->hdr_meta = vk_default_hdr_meta();
    }

    char dev_str[16];
    snprintf(dev_str, sizeof(dev_str), "%d", cfg->device_index >= 0 ? cfg->device_index : 0);

    int ret = av_hwdevice_ctx_create(&ctx->hw_dev_ctx, AV_HWDEVICE_TYPE_VULKAN, dev_str, NULL, 0);
    if (ret < 0) {
        vk_set_av_err(err_buf, err_buf_len, "av_hwdevice_ctx_create(VULKAN) failed", ret);
        pl_avvk_destroy(ctx);
        return NULL;
    }

    ctx->hw_frames_ctx = av_hwframe_ctx_alloc(ctx->hw_dev_ctx);
    if (!ctx->hw_frames_ctx) {
        vk_set_err(err_buf, err_buf_len, "av_hwframe_ctx_alloc(VULKAN) failed");
        pl_avvk_destroy(ctx);
        return NULL;
    }
    AVHWFramesContext *fc = (AVHWFramesContext *)ctx->hw_frames_ctx->data;
    fc->format = AV_PIX_FMT_VULKAN;
    fc->sw_format = ctx->is_p010 ? AV_PIX_FMT_P010LE : AV_PIX_FMT_NV12;
    fc->width = (int)cfg->width;
    fc->height = (int)cfg->height;
    fc->initial_pool_size = 6;

    ret = av_hwframe_ctx_init(ctx->hw_frames_ctx);
    if (ret < 0) {
        vk_set_av_err(err_buf, err_buf_len, "av_hwframe_ctx_init(VULKAN) failed", ret);
        pl_avvk_destroy(ctx);
        return NULL;
    }

    const char *cname = "hevc_vulkan";
    if (cfg->codec == PL_CODEC_AV1) cname = "av1_vulkan";
    else if (cfg->codec == PL_CODEC_H264) cname = "h264_vulkan";
    snprintf(ctx->codec_name, sizeof(ctx->codec_name), "%s", cname);

    if (vk_open_codec(ctx, err_buf, err_buf_len) < 0) {
        pl_avvk_destroy(ctx);
        return NULL;
    }

    ctx->avpkt = av_packet_alloc();
    if (!ctx->avpkt) {
        vk_set_err(err_buf, err_buf_len, "av_packet_alloc failed");
        pl_avvk_destroy(ctx);
        return NULL;
    }

    return ctx;
}

void pl_avvk_close_codec(PlAvVkContext *ctx) {
    if (!ctx) return;
    if (ctx->avpkt) av_packet_free(&ctx->avpkt);
    if (ctx->avctx) avcodec_free_context(&ctx->avctx);
}

void pl_avvk_destroy(PlAvVkContext *ctx) {
    if (!ctx) return;
    pl_avvk_close_codec(ctx);
    if (ctx->hw_frames_ctx) av_buffer_unref(&ctx->hw_frames_ctx);
    if (ctx->hw_dev_ctx) av_buffer_unref(&ctx->hw_dev_ctx);
    free(ctx);
}

const char *pl_avvk_codec_name(const PlAvVkContext *ctx) {
    return ctx ? ctx->codec_name : "";
}

void *pl_avvk_hw_dev_raw(PlAvVkContext *ctx) {
    if (!ctx || !ctx->hw_dev_ctx) return NULL;
    return ctx->hw_dev_ctx->data;
}

void *pl_avvk_vk_dev_ctx(PlAvVkContext *ctx) {
    if (!ctx || !ctx->hw_dev_ctx) return NULL;
    AVHWDeviceContext *d = (AVHWDeviceContext *)ctx->hw_dev_ctx->data;
    return d->hwctx;
}

void *pl_avvk_hw_frames_raw(PlAvVkContext *ctx) {
    if (!ctx || !ctx->hw_frames_ctx) return NULL;
    return ctx->hw_frames_ctx->data;
}

void *pl_avvk_vk_frames_ctx(PlAvVkContext *ctx) {
    if (!ctx || !ctx->hw_frames_ctx) return NULL;
    AVHWFramesContext *f = (AVHWFramesContext *)ctx->hw_frames_ctx->data;
    return f->hwctx;
}

void *pl_avvk_alloc_frame(
    PlAvVkContext *ctx,
    void **out_avvk_frame,
    char *err_buf,
    size_t err_buf_len
) {
    if (!ctx || !out_avvk_frame) return NULL;
    AVFrame *frame = av_frame_alloc();
    if (!frame) {
        vk_set_err(err_buf, err_buf_len, "av_frame_alloc failed");
        return NULL;
    }
    int ret = av_hwframe_get_buffer(ctx->hw_frames_ctx, frame, 0);
    if (ret < 0) {
        av_frame_free(&frame);
        vk_set_av_err(err_buf, err_buf_len, "av_hwframe_get_buffer failed", ret);
        return NULL;
    }
    *out_avvk_frame = frame->data[0];
    return frame;
}

void pl_avvk_free_frame(void *av_frame) {
    if (!av_frame) return;
    AVFrame *f = (AVFrame *)av_frame;
    av_frame_free(&f);
}

int pl_avvk_encode_frame(
    PlAvVkContext *ctx,
    void *av_frame,
    int64_t pts_us,
    int force_idr,
    uint64_t compute_us,
    PlEncodedPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
) {
    if (!ctx || !av_frame || !out_pkt) return -1;
    AVFrame *frame = (AVFrame *)av_frame;
    frame->pts = pts_us;
    frame->color_range = ctx->avctx->color_range;
    frame->colorspace = ctx->avctx->colorspace;
    frame->color_primaries = ctx->avctx->color_primaries;
    frame->color_trc = ctx->avctx->color_trc;
    if (ctx->has_hdr_meta) {
        vk_attach_hdr_side_data(frame, &ctx->hdr_meta);
    }
    if (force_idr) {
        frame->pict_type = AV_PICTURE_TYPE_I;
        frame->flags |= AV_FRAME_FLAG_KEY;
    } else {
        frame->pict_type = AV_PICTURE_TYPE_NONE;
        frame->flags &= ~AV_FRAME_FLAG_KEY;
    }

    uint64_t t0 = vk_mono_us();
    int ret = avcodec_send_frame(ctx->avctx, frame);
    if (ret < 0) {
        vk_set_av_err(err_buf, err_buf_len, "avcodec_send_frame(vulkan) failed", ret);
        return -1;
    }

    av_packet_unref(ctx->avpkt);
    ret = avcodec_receive_packet(ctx->avctx, ctx->avpkt);
    uint64_t t1 = vk_mono_us();
    if (ret == AVERROR(EAGAIN)) {
        memset(out_pkt, 0, sizeof(*out_pkt));
        out_pkt->compute_us = compute_us;
        out_pkt->encode_us = t1 - t0;
        return 1;
    }
    if (ret < 0) {
        vk_set_av_err(err_buf, err_buf_len, "avcodec_receive_packet(vulkan) failed", ret);
        return -1;
    }

    uint8_t *copy = malloc((size_t)ctx->avpkt->size);
    if (!copy) {
        vk_set_err(err_buf, err_buf_len, "out of memory copying packet");
        return -1;
    }
    memcpy(copy, ctx->avpkt->data, (size_t)ctx->avpkt->size);
    out_pkt->data = copy;
    out_pkt->size = (size_t)ctx->avpkt->size;
    out_pkt->is_keyframe = (ctx->avpkt->flags & AV_PKT_FLAG_KEY) ? 1 : 0;
    out_pkt->pts_us = ctx->avpkt->pts;
    out_pkt->compute_us = compute_us;
    out_pkt->encode_us = t1 - t0;
    av_packet_unref(ctx->avpkt);
    return 0;
}

int pl_avvk_set_bitrate(PlAvVkContext *ctx, uint32_t bitrate_kbps) {
    if (!ctx || !ctx->avctx || bitrate_kbps < 500) return -1;
    if (ctx->cfg.bitrate_kbps == bitrate_kbps) return 0;
    uint32_t prev = ctx->cfg.bitrate_kbps;
    ctx->cfg.bitrate_kbps = bitrate_kbps;
    char err[256] = {0};
    /* FFmpeg's Vulkan Video encoder caches RC parameters at avcodec_open2(); atomically reopen
     * the codec context while reusing hw_dev_ctx and hw_frames_ctx so the new bitrate takes
     * immediate effect in hardware. */
    if (vk_open_codec(ctx, err, sizeof(err)) < 0) {
        ctx->cfg.bitrate_kbps = prev;
        return -1;
    }
    return 0;
}

void pl_avvk_set_hdr_metadata(PlAvVkContext *ctx, const PlHdrMetadata *meta) {
    if (!ctx) return;
    if (meta) {
        ctx->hdr_meta = *meta;
        ctx->has_hdr_meta = 1;
    } else {
        ctx->has_hdr_meta = 0;
    }
}

void pl_encoded_packet_free(PlEncodedPacket *pkt) {
    if (!pkt) return;
    free(pkt->data);
    pkt->data = NULL;
    pkt->size = 0;
}
