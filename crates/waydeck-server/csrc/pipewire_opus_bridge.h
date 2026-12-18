#ifndef WAYDECK_PIPEWIRE_OPUS_BRIDGE_H
#define WAYDECK_PIPEWIRE_OPUS_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef void (*PlAudioPacketCallback)(
    void *userdata,
    const uint8_t *opus_data,
    size_t opus_len,
    uint64_t sample_idx,
    uint64_t pts_us,
    uint16_t frame_samples
);

typedef struct PlPwAudioCapture PlPwAudioCapture;

/* Creates an isolated PipeWire virtual Audio/Sink (`node_name`) capturing 48kHz stereo f32 PCM
 * and encoding it immediately into CBR low-latency Opus frames (120 = 2.5ms or 240 = 5ms). */
PlPwAudioCapture *pl_pw_audio_start(
    const char *node_name,
    const char *node_description,
    uint16_t frame_samples,
    uint32_t bitrate_bps,
    PlAudioPacketCallback callback,
    void *userdata,
    char *err_buf,
    size_t err_buf_len
);

/* Captures the monitor of the host's default audio output (or `target_object`, e.g.
 * "@DEFAULT_MONITOR@" / a sink name) and encodes it into Opus frames. Used by the desktop
 * streaming app so remote clients hear what the host is currently playing. */
PlPwAudioCapture *pl_pw_audio_monitor_start(
    const char *stream_name,
    const char *target_object,
    uint16_t frame_samples,
    uint32_t bitrate_bps,
    PlAudioPacketCallback callback,
    void *userdata,
    char *err_buf,
    size_t err_buf_len
);

void pl_pw_audio_stop(PlPwAudioCapture *cap);
uint32_t pl_pw_audio_node_id(const PlPwAudioCapture *cap);

/* Standalone Opus encoder/decoder helpers for synthetic tone mode & diagnostic probe verification */
typedef struct PlOpusEnc PlOpusEnc;
typedef struct PlOpusDec PlOpusDec;

PlOpusEnc *pl_opus_enc_create(uint32_t sample_rate, uint8_t channels, uint32_t bitrate_bps);
int pl_opus_enc_encode_f32(
    PlOpusEnc *enc,
    const float *pcm,
    int frame_samples,
    uint8_t *out_buf,
    int max_out_bytes
);
void pl_opus_enc_destroy(PlOpusEnc *enc);

PlOpusDec *pl_opus_dec_create(uint32_t sample_rate, uint8_t channels);
int pl_opus_dec_decode_f32(
    PlOpusDec *dec,
    const uint8_t *opus_data,
    int opus_len,
    float *out_pcm,
    int max_frame_samples
);
void pl_opus_dec_destroy(PlOpusDec *dec);

#ifdef __cplusplus
}
#endif

#endif /* WAYDECK_PIPEWIRE_OPUS_BRIDGE_H */
