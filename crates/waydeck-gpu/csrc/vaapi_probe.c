#define _GNU_SOURCE
#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <unistd.h>

#include <va/va.h>
#include <va/va_drm.h>

#define PL_VA_CODEC_H264 (1u << 0)
#define PL_VA_CODEC_HEVC (1u << 1)
#define PL_VA_CODEC_AV1 (1u << 2)

static int entrypoints_have_encode(const VAEntrypoint *entrypoints, int num_entrypoints) {
    for (int i = 0; i < num_entrypoints; i++) {
        if (entrypoints[i] == VAEntrypointEncSlice ||
            entrypoints[i] == VAEntrypointEncSliceLP) {
            return 1;
        }
    }
    return 0;
}

static int profiles_support_encode(
    VADisplay dpy,
    const VAProfile *profiles,
    int num_profiles,
    const VAProfile *targets,
    int num_targets
) {
    for (int t = 0; t < num_targets; t++) {
        for (int i = 0; i < num_profiles; i++) {
            if (profiles[i] != targets[t]) continue;
            int max_ep = vaMaxNumEntrypoints(dpy);
            if (max_ep <= 0) return 0;
            VAEntrypoint *eps = calloc((size_t)max_ep, sizeof(VAEntrypoint));
            if (!eps) return 0;
            int num_ep = 0;
            VAStatus st = vaQueryConfigEntrypoints(dpy, profiles[i], eps, &num_ep);
            int supported = 0;
            if (st == VA_STATUS_SUCCESS && num_ep > 0) {
                supported = entrypoints_have_encode(eps, num_ep);
            }
            free(eps);
            if (supported) return 1;
        }
    }
    return 0;
}

/*
 * Probe VAAPI encode capabilities for a DRM render node.
 * Returns a codec bitmask on success (0 = VAAPI initialized but no encode profiles),
 * or a negative error code:
 *   -1 open failed, -2 vaGetDisplayDRM failed, -3 vaInitialize failed, -4 query failed.
 */
int pl_vaapi_probe_codecs(const char *device_path) {
    if (!device_path || !*device_path) return -1;

    int fd = open(device_path, O_RDWR | O_CLOEXEC);
    if (fd < 0) return -1;

    VADisplay dpy = vaGetDisplayDRM(fd);
    if (!dpy) {
        close(fd);
        return -2;
    }

    int major = 0;
    int minor = 0;
    VAStatus st = vaInitialize(dpy, &major, &minor);
    if (st != VA_STATUS_SUCCESS) {
        close(fd);
        return -3;
    }

    int max_profiles = vaMaxNumProfiles(dpy);
    if (max_profiles <= 0) {
        vaTerminate(dpy);
        close(fd);
        return -4;
    }
    VAProfile *profiles = calloc((size_t)max_profiles, sizeof(VAProfile));
    if (!profiles) {
        vaTerminate(dpy);
        close(fd);
        return -4;
    }
    int num_profiles = 0;
    st = vaQueryConfigProfiles(dpy, profiles, &num_profiles);
    if (st != VA_STATUS_SUCCESS) {
        free(profiles);
        vaTerminate(dpy);
        close(fd);
        return -4;
    }

    static const VAProfile h264_targets[] = {
        VAProfileH264High,
        VAProfileH264Main,
        VAProfileH264ConstrainedBaseline,
    };
    static const VAProfile hevc_targets[] = {
        VAProfileHEVCMain,
        VAProfileHEVCMain10,
    };
    // VAProfileAV1Profile2 (VAProfile value 39) is absent from older libva headers
    // such as Ubuntu 24.04's; use the stable numeric enum value so the probe builds
    // everywhere and still detects drivers exposing AV1 Profile 2.
    static const VAProfile av1_targets[] = {
        VAProfileAV1Profile0,
        VAProfileAV1Profile1,
        (VAProfile)39,
    };

    int mask = 0;
    if (profiles_support_encode(
            dpy, profiles, num_profiles,
            h264_targets, (int)(sizeof(h264_targets) / sizeof(h264_targets[0])))) {
        mask |= PL_VA_CODEC_H264;
    }
    if (profiles_support_encode(
            dpy, profiles, num_profiles,
            hevc_targets, (int)(sizeof(hevc_targets) / sizeof(hevc_targets[0])))) {
        mask |= PL_VA_CODEC_HEVC;
    }
    if (profiles_support_encode(
            dpy, profiles, num_profiles,
            av1_targets, (int)(sizeof(av1_targets) / sizeof(av1_targets[0])))) {
        mask |= PL_VA_CODEC_AV1;
    }

    free(profiles);
    vaTerminate(dpy);
    close(fd);
    return mask;
}
