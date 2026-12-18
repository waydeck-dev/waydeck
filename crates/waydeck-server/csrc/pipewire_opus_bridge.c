#define _GNU_SOURCE
#include "pipewire_opus_bridge.h"

#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include <opus/opus.h>
#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>

#define PL_AUDIO_RATE 48000
#define PL_AUDIO_CHANNELS 2
#define PL_OPUS_MAX_PACKET 1276

struct PlPwAudioCapture {
    struct pw_thread_loop *loop;
    struct pw_stream *stream;
    struct spa_hook stream_listener;
    OpusEncoder *opus;

    uint16_t frame_samples;
    PlAudioPacketCallback callback;
    void *userdata;

    /* Interleaved f32 ring accumulation buffer for exact 120/240-sample Opus frames */
    float *accum_pcm;
    size_t accum_frames;
    size_t accum_cap_frames;
    uint64_t sample_idx;
    uint8_t opus_buf[PL_OPUS_MAX_PACKET];
};

static uint64_t audio_mono_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)(ts.tv_nsec / 1000ULL);
}

static void pw_set_err(char *buf, size_t len, const char *fmt, ...) {
    if (!buf || len == 0) return;
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, len, fmt, ap);
    va_end(ap);
}

static void on_pw_process(void *userdata) {
    PlPwAudioCapture *cap = (PlPwAudioCapture *)userdata;
    struct pw_buffer *b = pw_stream_dequeue_buffer(cap->stream);
    if (!b) return;

    struct spa_buffer *buf = b->buffer;
    if (buf->datas[0].data == NULL || buf->datas[0].chunk == NULL) {
        pw_stream_queue_buffer(cap->stream, b);
        return;
    }

    const uint8_t *base = (const uint8_t *)buf->datas[0].data + buf->datas[0].chunk->offset;
    uint32_t n_bytes = buf->datas[0].chunk->size;
    size_t n_frames = n_bytes / (sizeof(float) * PL_AUDIO_CHANNELS);
    const float *samples = (const float *)base;

    size_t offset = 0;
    while (offset < n_frames) {
        size_t space = cap->accum_cap_frames - cap->accum_frames;
        size_t take = (n_frames - offset) < space ? (n_frames - offset) : space;
        memcpy(
            cap->accum_pcm + cap->accum_frames * PL_AUDIO_CHANNELS,
            samples + offset * PL_AUDIO_CHANNELS,
            take * PL_AUDIO_CHANNELS * sizeof(float)
        );
        cap->accum_frames += take;
        offset += take;

        while (cap->accum_frames >= cap->frame_samples) {
            int encoded = opus_encode_float(
                cap->opus,
                cap->accum_pcm,
                (int)cap->frame_samples,
                cap->opus_buf,
                PL_OPUS_MAX_PACKET
            );
            if (encoded > 0 && cap->callback) {
                cap->callback(
                    cap->userdata,
                    cap->opus_buf,
                    (size_t)encoded,
                    cap->sample_idx,
                    audio_mono_us(),
                    cap->frame_samples
                );
            }
            cap->sample_idx += cap->frame_samples;

            size_t rem = cap->accum_frames - cap->frame_samples;
            if (rem > 0) {
                memmove(
                    cap->accum_pcm,
                    cap->accum_pcm + cap->frame_samples * PL_AUDIO_CHANNELS,
                    rem * PL_AUDIO_CHANNELS * sizeof(float)
                );
            }
            cap->accum_frames = rem;
        }
    }

    pw_stream_queue_buffer(cap->stream, b);
}

static const struct pw_stream_events g_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .process = on_pw_process,
};

static PlPwAudioCapture *pw_audio_start_common(
    int monitor,
    const char *node_name,
    const char *node_description,
    const char *target_object,
    uint16_t frame_samples,
    uint32_t bitrate_bps,
    PlAudioPacketCallback callback,
    void *userdata,
    char *err_buf,
    size_t err_buf_len
) {
    if (frame_samples != 120 && frame_samples != 240 && frame_samples != 480) {
        frame_samples = 240; /* 5ms @ 48kHz default */
    }
    if (bitrate_bps < 32000) bitrate_bps = 128000;

    pw_init(NULL, NULL);

    PlPwAudioCapture *cap = calloc(1, sizeof(PlPwAudioCapture));
    if (!cap) {
        pw_set_err(err_buf, err_buf_len, "out of memory");
        return NULL;
    }

    cap->frame_samples = frame_samples;
    cap->callback = callback;
    cap->userdata = userdata;
    cap->accum_cap_frames = 4096;
    cap->accum_pcm = calloc(cap->accum_cap_frames * PL_AUDIO_CHANNELS, sizeof(float));
    if (!cap->accum_pcm) {
        pw_set_err(err_buf, err_buf_len, "out of memory");
        pl_pw_audio_stop(cap);
        return NULL;
    }

    int opus_err = 0;
    cap->opus = opus_encoder_create(
        PL_AUDIO_RATE,
        PL_AUDIO_CHANNELS,
        OPUS_APPLICATION_RESTRICTED_LOWDELAY,
        &opus_err
    );
    if (!cap->opus || opus_err != OPUS_OK) {
        pw_set_err(err_buf, err_buf_len, "opus_encoder_create failed: %d", opus_err);
        pl_pw_audio_stop(cap);
        return NULL;
    }
    opus_encoder_ctl(cap->opus, OPUS_SET_BITRATE(bitrate_bps));
    opus_encoder_ctl(cap->opus, OPUS_SET_VBR(0)); /* CBR for deterministic packet pacing */
    opus_encoder_ctl(cap->opus, OPUS_SET_SIGNAL(OPUS_SIGNAL_MUSIC));

    cap->loop = pw_thread_loop_new("waydeck-pw-audio", NULL);
    if (!cap->loop) {
        pw_set_err(err_buf, err_buf_len, "pw_thread_loop_new failed");
        pl_pw_audio_stop(cap);
        return NULL;
    }

    char latency_str[32];
    snprintf(latency_str, sizeof(latency_str), "%u/%u", frame_samples, PL_AUDIO_RATE);

    pw_thread_loop_lock(cap->loop);

    struct pw_properties *props;
    if (monitor) {
        /* Capture the host's default output monitor (what is currently playing on the desktop). */
        props = pw_properties_new(
            PW_KEY_MEDIA_TYPE, "Audio",
            PW_KEY_MEDIA_CATEGORY, "Capture",
            PW_KEY_MEDIA_ROLE, "Music",
            PW_KEY_NODE_NAME, node_name ? node_name : "waydeck-monitor-capture",
            PW_KEY_NODE_DESCRIPTION,
            node_description ? node_description : "Waydeck Desktop Audio Monitor",
            PW_KEY_NODE_LATENCY, latency_str,
            PW_KEY_STREAM_CAPTURE_SINK, "true",
            NULL
        );
        if (target_object && target_object[0]) {
            pw_properties_set(props, PW_KEY_TARGET_OBJECT, target_object);
        }
    } else {
        /* Virtual Audio/Sink isolated from host default output (priority 0 so host DAC stays untouched!) */
        props = pw_properties_new(
            PW_KEY_MEDIA_TYPE, "Audio",
            PW_KEY_MEDIA_CATEGORY, "Capture",
            PW_KEY_MEDIA_ROLE, "Game",
            PW_KEY_MEDIA_CLASS, "Audio/Sink",
            PW_KEY_NODE_NAME, node_name ? node_name : "waydeck-sink",
            PW_KEY_NODE_DESCRIPTION, node_description ? node_description : "Waydeck Virtual Audio Sink",
            PW_KEY_NODE_LATENCY, latency_str,
            PW_KEY_NODE_VIRTUAL, "true",
            PW_KEY_NODE_DONT_RECONNECT, "true",
            "priority.session", "0",
            "priority.driver", "0",
            "audio.position", "[ FL FR ]",
            NULL
        );
    }

    cap->stream = pw_stream_new_simple(
        pw_thread_loop_get_loop(cap->loop),
        node_name ? node_name : "waydeck-sink",
        props,
        &g_stream_events,
        cap
    );
    if (!cap->stream) {
        pw_thread_loop_unlock(cap->loop);
        pw_set_err(err_buf, err_buf_len, "pw_stream_new_simple failed (is PipeWire running?)");
        pl_pw_audio_stop(cap);
        return NULL;
    }

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod *params[1];
    struct spa_audio_info_raw audio_info = SPA_AUDIO_INFO_RAW_INIT(
        .format = SPA_AUDIO_FORMAT_F32,
        .channels = PL_AUDIO_CHANNELS,
        .rate = PL_AUDIO_RATE
    );
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &audio_info);

    int rc = pw_stream_connect(
        cap->stream,
        PW_DIRECTION_INPUT,
        PW_ID_ANY,
        PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS,
        params,
        1
    );
    if (rc < 0) {
        pw_thread_loop_unlock(cap->loop);
        pw_set_err(err_buf, err_buf_len, "pw_stream_connect failed: %d", rc);
        pl_pw_audio_stop(cap);
        return NULL;
    }

    rc = pw_thread_loop_start(cap->loop);
    pw_thread_loop_unlock(cap->loop);
    if (rc < 0) {
        pw_set_err(err_buf, err_buf_len, "pw_thread_loop_start failed: %d", rc);
        pl_pw_audio_stop(cap);
        return NULL;
    }

    return cap;
}

PlPwAudioCapture *pl_pw_audio_start(
    const char *node_name,
    const char *node_description,
    uint16_t frame_samples,
    uint32_t bitrate_bps,
    PlAudioPacketCallback callback,
    void *userdata,
    char *err_buf,
    size_t err_buf_len
) {
    return pw_audio_start_common(
        0,
        node_name,
        node_description,
        NULL,
        frame_samples,
        bitrate_bps,
        callback,
        userdata,
        err_buf,
        err_buf_len
    );
}

PlPwAudioCapture *pl_pw_audio_monitor_start(
    const char *stream_name,
    const char *target_object,
    uint16_t frame_samples,
    uint32_t bitrate_bps,
    PlAudioPacketCallback callback,
    void *userdata,
    char *err_buf,
    size_t err_buf_len
) {
    return pw_audio_start_common(
        1,
        stream_name,
        NULL,
        target_object,
        frame_samples,
        bitrate_bps,
        callback,
        userdata,
        err_buf,
        err_buf_len
    );
}

void pl_pw_audio_stop(PlPwAudioCapture *cap) {
    if (!cap) return;
    if (cap->loop) {
        pw_thread_loop_stop(cap->loop);
        if (cap->stream) {
            pw_stream_destroy(cap->stream);
            cap->stream = NULL;
        }
        pw_thread_loop_destroy(cap->loop);
        cap->loop = NULL;
    }
    if (cap->opus) {
        opus_encoder_destroy(cap->opus);
        cap->opus = NULL;
    }
    free(cap->accum_pcm);
    free(cap);
}

uint32_t pl_pw_audio_node_id(const PlPwAudioCapture *cap) {
    if (!cap || !cap->stream) return 0;
    return pw_stream_get_node_id(cap->stream);
}

/* Standalone Opus encoder/decoder */
struct PlOpusEnc {
    OpusEncoder *enc;
};

struct PlOpusDec {
    OpusDecoder *dec;
};

PlOpusEnc *pl_opus_enc_create(uint32_t sample_rate, uint8_t channels, uint32_t bitrate_bps) {
    int err = 0;
    OpusEncoder *enc = opus_encoder_create((opus_int32)sample_rate, (int)channels, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &err);
    if (!enc || err != OPUS_OK) return NULL;
    opus_encoder_ctl(enc, OPUS_SET_BITRATE(bitrate_bps));
    opus_encoder_ctl(enc, OPUS_SET_VBR(0));
    PlOpusEnc *w = calloc(1, sizeof(PlOpusEnc));
    if (!w) {
        opus_encoder_destroy(enc);
        return NULL;
    }
    w->enc = enc;
    return w;
}

int pl_opus_enc_encode_f32(
    PlOpusEnc *enc,
    const float *pcm,
    int frame_samples,
    uint8_t *out_buf,
    int max_out_bytes
) {
    if (!enc || !enc->enc || !pcm || !out_buf) return -1;
    return opus_encode_float(enc->enc, pcm, frame_samples, out_buf, max_out_bytes);
}

void pl_opus_enc_destroy(PlOpusEnc *enc) {
    if (!enc) return;
    if (enc->enc) opus_encoder_destroy(enc->enc);
    free(enc);
}

PlOpusDec *pl_opus_dec_create(uint32_t sample_rate, uint8_t channels) {
    int err = 0;
    OpusDecoder *dec = opus_decoder_create((opus_int32)sample_rate, (int)channels, &err);
    if (!dec || err != OPUS_OK) return NULL;
    PlOpusDec *w = calloc(1, sizeof(PlOpusDec));
    if (!w) {
        opus_decoder_destroy(dec);
        return NULL;
    }
    w->dec = dec;
    return w;
}

int pl_opus_dec_decode_f32(
    PlOpusDec *dec,
    const uint8_t *opus_data,
    int opus_len,
    float *out_pcm,
    int max_frame_samples
) {
    if (!dec || !dec->dec || !opus_data || !out_pcm) return -1;
    return opus_decode_float(dec->dec, opus_data, opus_len, out_pcm, max_frame_samples, 0);
}

void pl_opus_dec_destroy(PlOpusDec *dec) {
    if (!dec) return;
    if (dec->dec) opus_decoder_destroy(dec->dec);
    free(dec);
}
