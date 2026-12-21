#define _GNU_SOURCE
#include "ffmpeg_vaapi_bridge.h"

#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include <drm_fourcc.h>
#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/dict.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/pixfmt.h>

struct PlVaapiEncoder {
    PlVaapiEncoderConfig cfg;
    char codec_name[64];
    int is_p010;
    int has_hdr_meta;
    PlHdrMetadata hdr_meta;
    AVBufferRef *hw_dev_ctx;
    AVBufferRef *hw_frames_ctx;
    AVCodecContext *avctx;
    AVPacket *avpkt;
    AVFrame *sw_frame;
};

static PlHdrMetadata va_default_hdr_meta(void) {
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

static void va_attach_hdr_side_data(AVFrame *frame, const PlHdrMetadata *meta) {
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

static uint64_t va_mono_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)(ts.tv_nsec / 1000ULL);
}

static void va_set_err(char *buf, size_t len, const char *fmt, ...) {
    if (!buf || len == 0) return;
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, len, fmt, ap);
    va_end(ap);
}

static void va_set_av_err(char *buf, size_t len, const char *prefix, int errnum) {
    char avbuf[AV_ERROR_MAX_STRING_SIZE] = {0};
    av_strerror(errnum, avbuf, sizeof(avbuf));
    va_set_err(buf, len, "%s: %s (%d)", prefix, avbuf, errnum);
}

static int va_open_codec(PlVaapiEncoder *enc, char *err_buf, size_t err_buf_len) {
    const AVCodec *codec = avcodec_find_encoder_by_name(enc->codec_name);
    if (!codec) {
        va_set_err(err_buf, err_buf_len, "FFmpeg encoder '%s' not found", enc->codec_name);
        return -1;
    }

    AVCodecContext *new_avctx = avcodec_alloc_context3(codec);
    if (!new_avctx) {
        va_set_err(err_buf, err_buf_len, "avcodec_alloc_context3(VAAPI) failed");
        return -1;
    }

    const PlVaapiEncoderConfig *cfg = &enc->cfg;
    new_avctx->width = (int)cfg->width;
    new_avctx->height = (int)cfg->height;
    new_avctx->pix_fmt = AV_PIX_FMT_VAAPI;
    new_avctx->time_base = (AVRational){1, 1000000};
    new_avctx->framerate = (AVRational){(int)cfg->fps_num, (int)cfg->fps_den};
    new_avctx->max_b_frames = 0;
    new_avctx->gop_size = 1000000;
    new_avctx->keyint_min = 1000000;

    int64_t bps = (int64_t)cfg->bitrate_kbps * 1000LL;
    new_avctx->bit_rate = bps;
    new_avctx->rc_max_rate = bps;
    int64_t fps = cfg->fps_num / (cfg->fps_den ? cfg->fps_den : 1);
    if (fps < 1) fps = 60;
    int64_t vbv_frames = (cfg->bitrate_kbps <= 20000) ? 6 : 2;
    new_avctx->rc_buffer_size = (int)((bps / fps) * vbv_frames);

    if (cfg->pixel_format == PL_PIXFMT_NV12_BT601_FULL) {
        new_avctx->color_range = AVCOL_RANGE_JPEG;
        new_avctx->colorspace = AVCOL_SPC_BT470BG;
        new_avctx->color_primaries = AVCOL_PRI_BT470BG;
        new_avctx->color_trc = AVCOL_TRC_IEC61966_2_1;
    } else if (cfg->pixel_format == PL_PIXFMT_P010_BT2020) {
        new_avctx->color_range = AVCOL_RANGE_MPEG;
        new_avctx->colorspace = AVCOL_SPC_BT2020_NCL;
        new_avctx->color_primaries = AVCOL_PRI_BT2020;
        new_avctx->color_trc = AVCOL_TRC_SMPTE2084;
    } else {
        new_avctx->color_range = AVCOL_RANGE_MPEG;
        new_avctx->colorspace = AVCOL_SPC_BT709;
        new_avctx->color_primaries = AVCOL_PRI_BT709;
        new_avctx->color_trc = AVCOL_TRC_BT709;
    }

    new_avctx->hw_frames_ctx = av_buffer_ref(enc->hw_frames_ctx);

    AVDictionary *opts = NULL;
    av_dict_set(&opts, "async_depth", "1", 0);
    av_dict_set(&opts, "rc_mode", "CBR", 0);
    av_dict_set(&opts, "idr_interval", "0", 0);
    if (cfg->codec == PL_CODEC_HEVC) {
        av_dict_set(&opts, "profile", enc->is_p010 ? "main10" : "main", 0);
    }

    int ret = avcodec_open2(new_avctx, codec, &opts);
    av_dict_free(&opts);
    if (ret < 0) {
        va_set_av_err(err_buf, err_buf_len, "avcodec_open2(VAAPI) failed", ret);
        avcodec_free_context(&new_avctx);
        return -1;
    }

    if (enc->avctx) {
        avcodec_free_context(&enc->avctx);
    }
    enc->avctx = new_avctx;
    return 0;
}

PlVaapiEncoder *pl_vaapi_enc_create(
    const PlVaapiEncoderConfig *cfg,
    char *err_buf,
    size_t err_buf_len
) {
    if (!cfg || cfg->width < 64 || cfg->height < 64) {
        va_set_err(err_buf, err_buf_len, "invalid VAAPI encoder dimensions");
        return NULL;
    }

    PlVaapiEncoder *enc = calloc(1, sizeof(PlVaapiEncoder));
    if (!enc) {
        va_set_err(err_buf, err_buf_len, "out of memory");
        return NULL;
    }
    enc->cfg = *cfg;
    enc->is_p010 = (cfg->pixel_format == PL_PIXFMT_P010_BT709 ||
                    cfg->pixel_format == PL_PIXFMT_P010_BT2020);
    if (cfg->pixel_format == PL_PIXFMT_P010_BT2020) {
        enc->has_hdr_meta = 1;
        enc->hdr_meta = va_default_hdr_meta();
    }

    if (!cfg->drm_device || !cfg->drm_device[0]) {
        va_set_err(err_buf, err_buf_len, "drm_device is required for VAAPI encoder");
        pl_vaapi_enc_destroy(enc);
        return NULL;
    }
    const char *dev_path = cfg->drm_device;

    int ret = av_hwdevice_ctx_create(&enc->hw_dev_ctx, AV_HWDEVICE_TYPE_VAAPI, dev_path, NULL, 0);
    if (ret < 0) {
        va_set_av_err(err_buf, err_buf_len, "av_hwdevice_ctx_create(VAAPI) failed", ret);
        pl_vaapi_enc_destroy(enc);
        return NULL;
    }

    enc->hw_frames_ctx = av_hwframe_ctx_alloc(enc->hw_dev_ctx);
    if (!enc->hw_frames_ctx) {
        va_set_err(err_buf, err_buf_len, "av_hwframe_ctx_alloc(VAAPI) failed");
        pl_vaapi_enc_destroy(enc);
        return NULL;
    }
    AVHWFramesContext *fc = (AVHWFramesContext *)enc->hw_frames_ctx->data;
    fc->format = AV_PIX_FMT_VAAPI;
    fc->sw_format = enc->is_p010 ? AV_PIX_FMT_P010LE : AV_PIX_FMT_NV12;
    fc->width = (int)cfg->width;
    fc->height = (int)cfg->height;
    fc->initial_pool_size = 8;

    ret = av_hwframe_ctx_init(enc->hw_frames_ctx);
    if (ret < 0) {
        va_set_av_err(err_buf, err_buf_len, "av_hwframe_ctx_init(VAAPI) failed", ret);
        pl_vaapi_enc_destroy(enc);
        return NULL;
    }

    const char *cname = "hevc_vaapi";
    if (cfg->codec == PL_CODEC_AV1) cname = "av1_vaapi";
    else if (cfg->codec == PL_CODEC_H264) cname = "h264_vaapi";
    snprintf(enc->codec_name, sizeof(enc->codec_name), "%s", cname);

    if (va_open_codec(enc, err_buf, err_buf_len) < 0) {
        pl_vaapi_enc_destroy(enc);
        return NULL;
    }

    enc->avpkt = av_packet_alloc();
    enc->sw_frame = av_frame_alloc();
    if (!enc->avpkt || !enc->sw_frame) {
        va_set_err(err_buf, err_buf_len, "failed allocating VAAPI packet/frame");
        pl_vaapi_enc_destroy(enc);
        return NULL;
    }
    enc->sw_frame->format = enc->is_p010 ? AV_PIX_FMT_P010LE : AV_PIX_FMT_NV12;
    enc->sw_frame->width = (int)cfg->width;
    enc->sw_frame->height = (int)cfg->height;
    if (av_frame_get_buffer(enc->sw_frame, 32) < 0) {
        va_set_err(err_buf, err_buf_len, "av_frame_get_buffer(VAAPI sw) failed");
        pl_vaapi_enc_destroy(enc);
        return NULL;
    }

    return enc;
}

void pl_vaapi_enc_destroy(PlVaapiEncoder *enc) {
    if (!enc) return;
    if (enc->avctx) avcodec_free_context(&enc->avctx);
    if (enc->avpkt) av_packet_free(&enc->avpkt);
    if (enc->sw_frame) av_frame_free(&enc->sw_frame);
    if (enc->hw_frames_ctx) av_buffer_unref(&enc->hw_frames_ctx);
    if (enc->hw_dev_ctx) av_buffer_unref(&enc->hw_dev_ctx);
    free(enc);
}

const char *pl_vaapi_enc_codec_name(const PlVaapiEncoder *enc) {
    return enc ? enc->codec_name : "";
}

int pl_vaapi_enc_set_bitrate(PlVaapiEncoder *enc, uint32_t bitrate_kbps) {
    if (!enc || !enc->avctx || bitrate_kbps < 500) return -1;
    if (enc->cfg.bitrate_kbps == bitrate_kbps) return 0;
    uint32_t prev = enc->cfg.bitrate_kbps;
    enc->cfg.bitrate_kbps = bitrate_kbps;
    char err[256] = {0};
    if (va_open_codec(enc, err, sizeof(err)) < 0) {
        enc->cfg.bitrate_kbps = prev;
        return -1;
    }
    return 0;
}

static int upload_and_encode_sw(
    PlVaapiEncoder *enc,
    int64_t pts_us,
    int force_idr,
    uint64_t prep_us,
    PlEncodedPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
) {
    AVFrame *hw = av_frame_alloc();
    if (!hw) {
        va_set_err(err_buf, err_buf_len, "av_frame_alloc failed");
        return -1;
    }
    int ret = av_hwframe_get_buffer(enc->hw_frames_ctx, hw, 0);
    if (ret < 0) {
        av_frame_free(&hw);
        va_set_av_err(err_buf, err_buf_len, "av_hwframe_get_buffer(VAAPI) failed", ret);
        return -1;
    }
    ret = av_hwframe_transfer_data(hw, enc->sw_frame, 0);
    if (ret < 0) {
        av_frame_free(&hw);
        va_set_av_err(err_buf, err_buf_len, "av_hwframe_transfer_data(VAAPI) failed", ret);
        return -1;
    }

    hw->pts = pts_us;
    hw->color_range = enc->avctx->color_range;
    hw->colorspace = enc->avctx->colorspace;
    hw->color_primaries = enc->avctx->color_primaries;
    hw->color_trc = enc->avctx->color_trc;
    if (enc->has_hdr_meta) {
        va_attach_hdr_side_data(hw, &enc->hdr_meta);
    }
    if (force_idr) {
        hw->pict_type = AV_PICTURE_TYPE_I;
        hw->flags |= AV_FRAME_FLAG_KEY;
    } else {
        hw->pict_type = AV_PICTURE_TYPE_NONE;
        hw->flags &= ~AV_FRAME_FLAG_KEY;
    }

    uint64_t t0 = va_mono_us();
    ret = avcodec_send_frame(enc->avctx, hw);
    av_frame_free(&hw);
    if (ret < 0) {
        va_set_av_err(err_buf, err_buf_len, "avcodec_send_frame(VAAPI) failed", ret);
        return -1;
    }

    av_packet_unref(enc->avpkt);
    ret = avcodec_receive_packet(enc->avctx, enc->avpkt);
    uint64_t t1 = va_mono_us();
    if (ret == AVERROR(EAGAIN)) {
        memset(out_pkt, 0, sizeof(*out_pkt));
        out_pkt->compute_us = prep_us;
        out_pkt->encode_us = t1 - t0;
        return 1;
    }
    if (ret < 0) {
        va_set_av_err(err_buf, err_buf_len, "avcodec_receive_packet(VAAPI) failed", ret);
        return -1;
    }

    uint8_t *copy = malloc((size_t)enc->avpkt->size);
    if (!copy) {
        va_set_err(err_buf, err_buf_len, "out of memory");
        return -1;
    }
    memcpy(copy, enc->avpkt->data, (size_t)enc->avpkt->size);
    out_pkt->data = copy;
    out_pkt->size = (size_t)enc->avpkt->size;
    out_pkt->is_keyframe = (enc->avpkt->flags & AV_PKT_FLAG_KEY) ? 1 : 0;
    out_pkt->pts_us = enc->avpkt->pts;
    out_pkt->compute_us = prep_us;
    out_pkt->encode_us = t1 - t0;
    return 0;
}

int pl_vaapi_enc_encode_test_pattern(
    PlVaapiEncoder *enc,
    uint32_t frame_id,
    int64_t pts_us,
    int force_idr,
    PlEncodedPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !out_pkt) return -1;
    uint64_t t0 = va_mono_us();
    uint32_t w = enc->cfg.width;
    uint32_t h = enc->cfg.height;
    uint32_t bar_x = (frame_id * 8u) % w;

    if (!enc->is_p010) {
        for (uint32_t y = 0; y < h; y++) {
            uint8_t *row = enc->sw_frame->data[0] + (size_t)y * enc->sw_frame->linesize[0];
            memset(row, 32, w);
            for (uint32_t dx = 0; dx < 48 && bar_x + dx < w; dx++) {
                row[bar_x + dx] = 245;
            }
        }
        for (uint32_t y = 0; y < h / 2; y++) {
            uint8_t *uv = enc->sw_frame->data[1] + (size_t)y * enc->sw_frame->linesize[1];
            memset(uv, 128, w);
        }
    } else {
        for (uint32_t y = 0; y < h; y++) {
            uint16_t *row = (uint16_t *)(enc->sw_frame->data[0] + (size_t)y * enc->sw_frame->linesize[0]);
            for (uint32_t x = 0; x < w; x++) {
                row[x] = (x >= bar_x && x < bar_x + 48) ? 62000 : 8000;
            }
        }
        for (uint32_t y = 0; y < h / 2; y++) {
            uint16_t *uv = (uint16_t *)(enc->sw_frame->data[1] + (size_t)y * enc->sw_frame->linesize[1]);
            for (uint32_t x = 0; x < w; x++) uv[x] = 32768;
        }
    }
    uint64_t prep_us = va_mono_us() - t0;
    return upload_and_encode_sw(enc, pts_us, force_idr, prep_us, out_pkt, err_buf, err_buf_len);
}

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
) {
    if (!enc || !pixels || !out_pkt || enc->is_p010) {
        va_set_err(err_buf, err_buf_len, "VAAPI SHM path requires 8-bit NV12");
        return -1;
    }
    uint64_t t0 = va_mono_us();
    int is_bgr = (drm_fourcc == DRM_FORMAT_XRGB8888 || drm_fourcc == DRM_FORMAT_ARGB8888);
    uint32_t cw = width < enc->cfg.width ? width : enc->cfg.width;
    uint32_t ch = height < enc->cfg.height ? height : enc->cfg.height;

    for (uint32_t y = 0; y < enc->cfg.height; y++) {
        uint8_t *yrow = enc->sw_frame->data[0] + (size_t)y * enc->sw_frame->linesize[0];
        if (y >= ch) {
            memset(yrow, 0, enc->cfg.width);
            continue;
        }
        const uint8_t *src = pixels + (size_t)y * stride;
        for (uint32_t x = 0; x < cw; x++) {
            uint8_t r = is_bgr ? src[x * 4 + 2] : src[x * 4 + 0];
            uint8_t g = src[x * 4 + 1];
            uint8_t b = is_bgr ? src[x * 4 + 0] : src[x * 4 + 2];
            int yv = (77 * r + 150 * g + 29 * b) >> 8;
            yrow[x] = (uint8_t)(yv < 0 ? 0 : (yv > 255 ? 255 : yv));
        }
        if (cw < enc->cfg.width) memset(yrow + cw, 0, enc->cfg.width - cw);
    }
    for (uint32_t y = 0; y < enc->cfg.height / 2; y++) {
        uint8_t *uvrow = enc->sw_frame->data[1] + (size_t)y * enc->sw_frame->linesize[1];
        if (y * 2 >= ch) {
            memset(uvrow, 128, enc->cfg.width);
            continue;
        }
        const uint8_t *src = pixels + (size_t)(y * 2) * stride;
        for (uint32_t x = 0; x < cw / 2; x++) {
            uint32_t sx = x * 2;
            uint8_t r = is_bgr ? src[sx * 4 + 2] : src[sx * 4 + 0];
            uint8_t g = src[sx * 4 + 1];
            uint8_t b = is_bgr ? src[sx * 4 + 0] : src[sx * 4 + 2];
            int u = ((-43 * r - 85 * g + 128 * b) >> 8) + 128;
            int v = ((128 * r - 107 * g - 21 * b) >> 8) + 128;
            uvrow[x * 2 + 0] = (uint8_t)(u < 0 ? 0 : (u > 255 ? 255 : u));
            uvrow[x * 2 + 1] = (uint8_t)(v < 0 ? 0 : (v > 255 ? 255 : v));
        }
    }
    uint64_t prep_us = va_mono_us() - t0;
    return upload_and_encode_sw(enc, pts_us, force_idr, prep_us, out_pkt, err_buf, err_buf_len);
}

void pl_vaapi_enc_set_hdr_metadata(PlVaapiEncoder *enc, const PlHdrMetadata *meta) {
    if (!enc) return;
    if (meta) {
        enc->hdr_meta = *meta;
        enc->has_hdr_meta = 1;
    } else {
        enc->has_hdr_meta = 0;
    }
}
