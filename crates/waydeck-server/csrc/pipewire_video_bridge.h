#ifndef WAYDECK_PIPEWIRE_VIDEO_BRIDGE_H
#define WAYDECK_PIPEWIRE_VIDEO_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct PlPwVideoCapture PlPwVideoCapture;

/* One captured desktop frame. For DMA-BUF frames `fd`/`offset`/`stride` describe the
 * buffer and stay valid until `pl_pw_video_release()` is called. For MemFd/MemPtr frames
 * `data`/`data_size`/`stride` point at the mapped pixels (also valid until release). */
typedef struct PlPwVideoFrame {
    uint32_t width;
    uint32_t height;
    uint32_t drm_fourcc;
    uint64_t drm_modifier;
    int32_t fd;
    uint32_t offset;
    uint32_t stride;
    uint64_t seq;
    uint8_t is_dmabuf;
    const uint8_t *data;
    size_t data_size;
} PlPwVideoFrame;

/* Connects a PipeWire capture stream to `node_id` on the remote instance reachable through
 * `remote_fd` (taken from xdg-desktop-portal `OpenPipeWireRemote`). Takes ownership of
 * `remote_fd`. Prefers DMA-BUF buffers with one of the `modifiers` supported by our Vulkan
 * encoder device, and falls back to MemFd/MemPtr when no modifier is offered. */
PlPwVideoCapture *pl_pw_video_start(
    int remote_fd,
    uint32_t node_id,
    const uint64_t *modifiers,
    size_t n_modifiers,
    char *err_buf,
    size_t err_buf_len
);

/* Blocks until the capture stream reaches STREAMING (1), times out (0) or errors (-1). */
int pl_pw_video_wait_streaming(PlPwVideoCapture *cap, uint64_t timeout_us);

/* Blocks until a captured frame is pending or `timeout_us` elapses (0 = poll).
 * Returns 1 when a frame is available (without consuming it), 0 on timeout, -1 on error. */
int pl_pw_video_wait_ready(PlPwVideoCapture *cap, uint64_t timeout_us);

/* Acquires the latest pending frame. Returns 1 on success, 0 if no frame is pending,
 * -1 on error. The producer buffer stays held until `pl_pw_video_release()`. */
int pl_pw_video_acquire(
    PlPwVideoCapture *cap,
    PlPwVideoFrame *out,
    uint64_t timeout_us
);

/* Releases the buffer acquired by `pl_pw_video_acquire()` back to PipeWire. */
void pl_pw_video_release(PlPwVideoCapture *cap);

void pl_pw_video_stop(PlPwVideoCapture *cap);

/* Last stream error message (empty string when healthy). */
const char *pl_pw_video_error(const PlPwVideoCapture *cap);

#ifdef __cplusplus
}
#endif

#endif /* WAYDECK_PIPEWIRE_VIDEO_BRIDGE_H */
