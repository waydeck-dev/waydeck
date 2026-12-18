#define _GNU_SOURCE
#include "pipewire_video_bridge.h"

#include <errno.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <drm/drm_fourcc.h>
#include <pipewire/pipewire.h>
#include <spa/param/buffers.h>
#include <spa/param/video/format-utils.h>
#include <spa/param/video/raw.h>
#include <spa/utils/result.h>

struct PlPwVideoCapture {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook stream_listener;

    pthread_mutex_t lock;
    pthread_cond_t cond;

    struct spa_video_info_raw format;
    bool have_format;
    uint32_t seq;
    int state; /* 0 idle, 1 connecting, 2 streaming, 3 error */
    bool shutting_down;
    bool logged_first_frame;
    char error[256];

    struct pw_buffer *pending;
    PlPwVideoFrame pending_meta;
    bool has_pending;

    struct pw_buffer *held;
    PlPwVideoFrame held_meta;
    bool held_valid;
};

static void set_err(PlPwVideoCapture *cap, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    char tmp[256];
    vsnprintf(tmp, sizeof(tmp), fmt, ap);
    va_end(ap);
    pthread_mutex_lock(&cap->lock);
    snprintf(cap->error, sizeof(cap->error), "%s", tmp);
    pthread_mutex_unlock(&cap->lock);
    fprintf(stderr, "[waydeck-pw-video] %s\n", tmp);
}

static uint32_t spa_format_to_drm(uint32_t fmt) {
    switch (fmt) {
    case SPA_VIDEO_FORMAT_BGRx:
        return DRM_FORMAT_XRGB8888;
    case SPA_VIDEO_FORMAT_BGRA:
        return DRM_FORMAT_ARGB8888;
    case SPA_VIDEO_FORMAT_RGBx:
        return DRM_FORMAT_XBGR8888;
    case SPA_VIDEO_FORMAT_RGBA:
        return DRM_FORMAT_ABGR8888;
    case SPA_VIDEO_FORMAT_xRGB_210LE:
        return DRM_FORMAT_XRGB2101010;
    case SPA_VIDEO_FORMAT_xBGR_210LE:
        return DRM_FORMAT_XBGR2101010;
    case SPA_VIDEO_FORMAT_ARGB_210LE:
        return DRM_FORMAT_ARGB2101010;
    case SPA_VIDEO_FORMAT_ABGR_210LE:
        return DRM_FORMAT_ABGR2101010;
    default:
        return 0;
    }
}

static uint32_t format_bpp(uint32_t fmt) {
    switch (fmt) {
    case SPA_VIDEO_FORMAT_xRGB_210LE:
    case SPA_VIDEO_FORMAT_xBGR_210LE:
    case SPA_VIDEO_FORMAT_ARGB_210LE:
    case SPA_VIDEO_FORMAT_ABGR_210LE:
        return 8;
    default:
        return 4;
    }
}

static void on_state_changed(
    void *userdata,
    enum pw_stream_state old,
    enum pw_stream_state state,
    const char *error
) {
    PlPwVideoCapture *cap = userdata;
    (void)old;
    if (state == PW_STREAM_STATE_ERROR) {
        set_err(cap, "PipeWire stream error: %s", error ? error : "unknown");
        pthread_mutex_lock(&cap->lock);
        cap->state = 3;
        pthread_cond_broadcast(&cap->cond);
        pthread_mutex_unlock(&cap->lock);
    } else if (state == PW_STREAM_STATE_STREAMING) {
        pthread_mutex_lock(&cap->lock);
        cap->state = 2;
        pthread_cond_broadcast(&cap->cond);
        pthread_mutex_unlock(&cap->lock);
    }
}

static void on_param_changed(void *userdata, uint32_t id, const struct spa_pod *param) {
    PlPwVideoCapture *cap = userdata;
    if (id != SPA_PARAM_Format || param == NULL) {
        return;
    }
    struct spa_video_info info;
    if (spa_format_parse(param, &info.media_type, &info.media_subtype) < 0) {
        return;
    }
    if (info.media_type != SPA_MEDIA_TYPE_video || info.media_subtype != SPA_MEDIA_SUBTYPE_raw) {
        return;
    }
    if (spa_format_video_raw_parse(param, &info.info.raw) < 0) {
        return;
    }
    if (spa_format_to_drm(info.info.raw.format) == 0) {
        set_err(cap, "unsupported PipeWire video format %u", (unsigned)info.info.raw.format);
        return;
    }
    pthread_mutex_lock(&cap->lock);
    cap->format = info.info.raw;
    cap->have_format = true;
    pthread_mutex_unlock(&cap->lock);

    fprintf(
        stderr,
        "[waydeck-pw-video] format fixed: %ux%u spa_format=%u modifier=0x%llx\n",
        info.info.raw.size.width,
        info.info.raw.size.height,
        (unsigned)info.info.raw.format,
        (unsigned long long)info.info.raw.modifier
    );

    /* Ask the screencast producer for buffers. DMA-BUF frames are zero-copy; when the
     * producer did not fixate a modifier we also accept MemFd/MemPtr and copy on the CPU. */
    uint32_t bpp = format_bpp(info.info.raw.format);
    uint32_t stride = info.info.raw.size.width * bpp;
    uint32_t size = stride * info.info.raw.size.height;
    uint32_t data_type;
    if ((info.info.raw.flags & SPA_VIDEO_FLAG_MODIFIER) != 0) {
        data_type = 1u << SPA_DATA_DmaBuf;
    } else {
        data_type = (1u << SPA_DATA_MemFd) | (1u << SPA_DATA_MemPtr);
    }
    fprintf(
        stderr,
        "[waydeck-pw-video] requesting buffers: flags=0x%x data_type=0x%x\n",
        (unsigned)info.info.raw.flags,
        (unsigned)data_type
    );
    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod *params[1];
    params[0] = spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamBuffers,
        SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers,
        SPA_POD_CHOICE_RANGE_Int(3, 1, 8),
        SPA_PARAM_BUFFERS_blocks,
        SPA_POD_Int(1),
        SPA_PARAM_BUFFERS_size,
        SPA_POD_Int(size),
        SPA_PARAM_BUFFERS_stride,
        SPA_POD_Int(stride),
        SPA_PARAM_BUFFERS_dataType,
        SPA_POD_CHOICE_FLAGS_Int(data_type)
    );
    int rc = pw_stream_update_params(cap->stream, params, 1);
    if (rc < 0) {
        set_err(cap, "pw_stream_update_params(buffers) failed: %s", spa_strerror(rc));
    }
}

static void on_process(void *userdata) {
    PlPwVideoCapture *cap = userdata;
    struct pw_buffer *b = pw_stream_dequeue_buffer(cap->stream);
    if (!b) {
        return;
    }
    struct spa_buffer *sbuf = b->buffer;
    struct spa_data *d = (sbuf != NULL) ? &sbuf->datas[0] : NULL;
    if (d == NULL || d->chunk == NULL || d->chunk->size == 0) {
        pw_stream_queue_buffer(cap->stream, b);
        return;
    }
    if (!cap->logged_first_frame) {
        cap->logged_first_frame = true;
        fprintf(
            stderr,
            "[waydeck-pw-video] first frame: data_type=%u fd=%d chunk=%u@%u stride=%d\n",
            (unsigned)d->type,
            (int)d->fd,
            (unsigned)d->chunk->size,
            (unsigned)d->chunk->offset,
            d->chunk->stride
        );
    }

    pthread_mutex_lock(&cap->lock);
    if (!cap->have_format || cap->shutting_down) {
        pthread_mutex_unlock(&cap->lock);
        pw_stream_queue_buffer(cap->stream, b);
        return;
    }
    PlPwVideoFrame meta;
    memset(&meta, 0, sizeof(meta));
    meta.width = cap->format.size.width;
    meta.height = cap->format.size.height;
    meta.drm_fourcc = spa_format_to_drm(cap->format.format);
    meta.drm_modifier = (cap->format.flags & SPA_VIDEO_FLAG_MODIFIER) != 0
        ? cap->format.modifier
        : DRM_FORMAT_MOD_INVALID;
    uint32_t chunk_stride = d->chunk->stride > 0 ? (uint32_t)d->chunk->stride : 0;
    meta.stride = chunk_stride != 0 ? chunk_stride : meta.width * format_bpp(cap->format.format);
    meta.offset = d->chunk->offset;
    meta.seq = ++cap->seq;
    if (d->type == SPA_DATA_DmaBuf) {
        meta.is_dmabuf = 1;
        meta.fd = d->fd;
    } else {
        meta.is_dmabuf = 0;
        if (d->data == NULL) {
            pthread_mutex_unlock(&cap->lock);
            pw_stream_queue_buffer(cap->stream, b);
            return;
        }
        meta.data = (const uint8_t *)d->data + d->chunk->offset;
        meta.data_size = d->chunk->size;
    }

    /* Keep only the newest frame: drop any stale pending buffer back to the producer. */
    if (cap->has_pending && cap->pending != NULL) {
        pw_stream_queue_buffer(cap->stream, cap->pending);
    }
    cap->pending = b;
    cap->pending_meta = meta;
    cap->has_pending = true;
    pthread_cond_broadcast(&cap->cond);
    pthread_mutex_unlock(&cap->lock);
}

static const struct pw_stream_events g_video_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_state_changed,
    .param_changed = on_param_changed,
    .process = on_process,
};

PlPwVideoCapture *pl_pw_video_start(
    int remote_fd,
    uint32_t node_id,
    const uint64_t *modifiers,
    size_t n_modifiers,
    char *err_buf,
    size_t err_buf_len
) {
    if (remote_fd < 0) {
        if (err_buf && err_buf_len > 0) {
            snprintf(err_buf, err_buf_len, "invalid PipeWire remote fd");
        }
        return NULL;
    }
    pw_init(NULL, NULL);

    PlPwVideoCapture *cap = calloc(1, sizeof(*cap));
    if (!cap) {
        close(remote_fd);
        if (err_buf && err_buf_len > 0) {
            snprintf(err_buf, err_buf_len, "out of memory");
        }
        return NULL;
    }
    cap->state = 1;
    pthread_mutex_init(&cap->lock, NULL);
    pthread_condattr_t cattr;
    pthread_condattr_init(&cattr);
    pthread_condattr_setclock(&cattr, CLOCK_MONOTONIC);
    pthread_cond_init(&cap->cond, &cattr);
    pthread_condattr_destroy(&cattr);

    cap->loop = pw_thread_loop_new("waydeck-pw-video", NULL);
    if (!cap->loop) {
        snprintf(err_buf, err_buf_len, "pw_thread_loop_new failed");
        goto fail;
    }
    cap->context = pw_context_new(pw_thread_loop_get_loop(cap->loop), NULL, 0);
    if (!cap->context) {
        snprintf(err_buf, err_buf_len, "pw_context_new failed");
        goto fail;
    }

    pw_thread_loop_lock(cap->loop);
    cap->core = pw_context_connect_fd(cap->context, remote_fd, NULL, 0);
    if (!cap->core) {
        int saved = errno;
        pw_thread_loop_unlock(cap->loop);
        snprintf(err_buf, err_buf_len, "pw_context_connect_fd failed: %s", strerror(saved));
        goto fail;
    }

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_NODE_NAME, "waydeck-desktop-capture",
        PW_KEY_NODE_DONT_RECONNECT, "true",
        NULL
    );
    cap->stream = pw_stream_new(cap->core, "waydeck-screen-capture", props);
    if (!cap->stream) {
        pw_thread_loop_unlock(cap->loop);
        snprintf(err_buf, err_buf_len, "pw_stream_new failed");
        goto fail;
    }
    pw_stream_add_listener(cap->stream, &cap->stream_listener, &g_video_stream_events, cap);

    struct spa_rectangle def_size = SPA_RECTANGLE(1920, 1080);
    struct spa_rectangle min_size = SPA_RECTANGLE(1, 1);
    struct spa_rectangle max_size = SPA_RECTANGLE(16384, 16384);
    struct spa_fraction def_rate = SPA_FRACTION(60, 1);
    struct spa_fraction min_rate = SPA_FRACTION(0, 1);
    struct spa_fraction max_rate = SPA_FRACTION(1000, 1);

    uint8_t pod_buf[2048];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod *params[2] = { NULL, NULL };
    /* CPU-visible formats first (MemFd/MemPtr fallback), then DMA-BUF with any modifier. */
    params[0] = spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_Format,
        SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType,
        SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype,
        SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format,
        SPA_POD_CHOICE_ENUM_Id(
            5,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBx,
            SPA_VIDEO_FORMAT_RGBA
        ),
        SPA_FORMAT_VIDEO_size,
        SPA_POD_CHOICE_RANGE_Rectangle(&def_size, &min_size, &max_size),
        SPA_FORMAT_VIDEO_framerate,
        SPA_POD_CHOICE_RANGE_Fraction(&def_rate, &min_rate, &max_rate)
    );
    uint64_t *mod_list = NULL;
    size_t n_mod = 0;
    if (modifiers != NULL && n_modifiers > 0) {
        mod_list = calloc(n_modifiers, sizeof(uint64_t));
        if (!mod_list) {
            pw_thread_loop_unlock(cap->loop);
            snprintf(err_buf, err_buf_len, "out of memory");
            goto fail;
        }
        for (size_t i = 0; i < n_modifiers; i++) {
            if (modifiers[i] != DRM_FORMAT_MOD_INVALID) {
                mod_list[n_mod++] = modifiers[i];
            }
        }
        if (n_mod == 0) {
            mod_list[n_mod++] = DRM_FORMAT_MOD_LINEAR;
        }
    }
    if (n_mod > 0) {
        /* DMA-BUF format with the exact modifier list supported by our Vulkan encoder. */
        struct spa_pod_frame obj_frame;
        spa_pod_builder_push_object(&b, &obj_frame, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat);
        spa_pod_builder_add(
            &b,
            SPA_FORMAT_mediaType,
            SPA_POD_Id(SPA_MEDIA_TYPE_video),
            SPA_FORMAT_mediaSubtype,
            SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
            SPA_FORMAT_VIDEO_format,
            SPA_POD_CHOICE_ENUM_Id(
                5,
                SPA_VIDEO_FORMAT_BGRx,
                SPA_VIDEO_FORMAT_BGRx,
                SPA_VIDEO_FORMAT_BGRA,
                SPA_VIDEO_FORMAT_RGBx,
                SPA_VIDEO_FORMAT_RGBA
            ),
            SPA_FORMAT_VIDEO_size,
            SPA_POD_CHOICE_RANGE_Rectangle(&def_size, &min_size, &max_size),
            SPA_FORMAT_VIDEO_framerate,
            SPA_POD_CHOICE_RANGE_Fraction(&def_rate, &min_rate, &max_rate),
            0
        );
        spa_pod_builder_prop(&b, SPA_FORMAT_VIDEO_modifier, 0);
        struct spa_pod_frame choice_frame;
        spa_pod_builder_push_choice(&b, &choice_frame, SPA_CHOICE_Enum, 0);
        for (size_t i = 0; i < n_mod; i++) {
            spa_pod_builder_long(&b, (int64_t)mod_list[i]);
        }
        spa_pod_builder_pop(&b, &choice_frame);
        params[1] = spa_pod_builder_pop(&b, &obj_frame);
    }
    free(mod_list);

    int n_params = (params[1] != NULL) ? 2 : 1;
    int rc = pw_stream_connect(
        cap->stream,
        PW_DIRECTION_INPUT,
        node_id,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS,
        params,
        (uint32_t)n_params
    );
    if (rc < 0) {
        pw_thread_loop_unlock(cap->loop);
        snprintf(err_buf, err_buf_len, "pw_stream_connect(node %u) failed: %s", node_id, spa_strerror(rc));
        goto fail;
    }
    rc = pw_thread_loop_start(cap->loop);
    pw_thread_loop_unlock(cap->loop);
    if (rc < 0) {
        snprintf(err_buf, err_buf_len, "pw_thread_loop_start failed: %s", spa_strerror(rc));
        goto fail;
    }
    fprintf(stderr, "[waydeck-pw-video] capture stream connected to node %u\n", node_id);
    return cap;

fail:
    if (err_buf && err_buf_len > 0 && err_buf[0] == '\0') {
        snprintf(err_buf, err_buf_len, "failed to start PipeWire video capture");
    }
    pl_pw_video_stop(cap);
    return NULL;
}

int pl_pw_video_wait_streaming(PlPwVideoCapture *cap, uint64_t timeout_us) {
    if (!cap) {
        return -1;
    }
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    uint64_t nsec = (uint64_t)ts.tv_nsec + (timeout_us % 1000000ULL) * 1000ULL;
    ts.tv_sec += (time_t)(timeout_us / 1000000ULL) + (time_t)(nsec / 1000000000ULL);
    ts.tv_nsec = (long)(nsec % 1000000000ULL);

    pthread_mutex_lock(&cap->lock);
    while (cap->state < 2 && cap->state != 3 && !cap->shutting_down) {
        if (timeout_us == 0) {
            break;
        }
        int rc = pthread_cond_timedwait(&cap->cond, &cap->lock, &ts);
        if (rc == ETIMEDOUT) {
            break;
        }
    }
    int result = cap->state == 2 ? 1 : (cap->state == 3 ? -1 : 0);
    pthread_mutex_unlock(&cap->lock);
    return result;
}

int pl_pw_video_wait_ready(PlPwVideoCapture *cap, uint64_t timeout_us) {
    if (!cap) {
        return -1;
    }
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    uint64_t nsec = (uint64_t)ts.tv_nsec + (timeout_us % 1000000ULL) * 1000ULL;
    ts.tv_sec += (time_t)(timeout_us / 1000000ULL) + (time_t)(nsec / 1000000000ULL);
    ts.tv_nsec = (long)(nsec % 1000000000ULL);

    pthread_mutex_lock(&cap->lock);
    while (!cap->has_pending && cap->state != 3 && !cap->shutting_down) {
        if (timeout_us == 0) {
            break;
        }
        int rc = pthread_cond_timedwait(&cap->cond, &cap->lock, &ts);
        if (rc == ETIMEDOUT) {
            break;
        }
    }
    int result = cap->has_pending ? 1 : (cap->state == 3 ? -1 : 0);
    pthread_mutex_unlock(&cap->lock);
    return result;
}

int pl_pw_video_acquire(PlPwVideoCapture *cap, PlPwVideoFrame *out, uint64_t timeout_us) {
    if (!cap || !out) {
        return -1;
    }
    if (pl_pw_video_wait_ready(cap, timeout_us) != 1) {
        pthread_mutex_lock(&cap->lock);
        int result = cap->state == 3 ? -1 : 0;
        pthread_mutex_unlock(&cap->lock);
        return result;
    }
    pthread_mutex_lock(&cap->lock);
    if (!cap->has_pending || cap->pending == NULL) {
        int result = cap->state == 3 ? -1 : 0;
        pthread_mutex_unlock(&cap->lock);
        return result;
    }
    if (cap->held_valid && cap->held != NULL) {
        /* Defensive: caller forgot to release the previous buffer. */
        struct pw_buffer *stale = cap->held;
        cap->held = NULL;
        cap->held_valid = false;
        pthread_mutex_unlock(&cap->lock);
        pw_stream_queue_buffer(cap->stream, stale);
        pthread_mutex_lock(&cap->lock);
    }
    cap->held = cap->pending;
    cap->held_meta = cap->pending_meta;
    cap->held_valid = true;
    cap->pending = NULL;
    cap->has_pending = false;
    *out = cap->held_meta;
    pthread_mutex_unlock(&cap->lock);
    return 1;
}

void pl_pw_video_release(PlPwVideoCapture *cap) {
    if (!cap) {
        return;
    }
    pthread_mutex_lock(&cap->lock);
    struct pw_buffer *b = cap->held;
    cap->held = NULL;
    cap->held_valid = false;
    bool shutting_down = cap->shutting_down;
    pthread_mutex_unlock(&cap->lock);
    if (b != NULL && !shutting_down && cap->stream != NULL) {
        pw_stream_queue_buffer(cap->stream, b);
    }
}

void pl_pw_video_stop(PlPwVideoCapture *cap) {
    if (!cap) {
        return;
    }
    pthread_mutex_lock(&cap->lock);
    cap->shutting_down = true;
    cap->has_pending = false;
    cap->pending = NULL;
    cap->held_valid = false;
    cap->held = NULL;
    pthread_cond_broadcast(&cap->cond);
    pthread_mutex_unlock(&cap->lock);

    if (cap->loop) {
        pw_thread_loop_stop(cap->loop);
        pw_thread_loop_lock(cap->loop);
        if (cap->stream) {
            pw_stream_destroy(cap->stream);
            cap->stream = NULL;
        }
        if (cap->context) {
            pw_context_destroy(cap->context);
            cap->context = NULL;
            cap->core = NULL;
        }
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_destroy(cap->loop);
        cap->loop = NULL;
    } else if (cap->context) {
        pw_context_destroy(cap->context);
        cap->context = NULL;
        cap->core = NULL;
    }
    pthread_cond_destroy(&cap->cond);
    pthread_mutex_destroy(&cap->lock);
    free(cap);
}

const char *pl_pw_video_error(const PlPwVideoCapture *cap) {
    if (!cap) {
        return "capture not initialized";
    }
    return cap->error;
}
