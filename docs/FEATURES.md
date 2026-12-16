# Waydeck Features

Detailed overview of all currently implemented capabilities in **waydeck** (`v0.2.0`).

---

## 1. Headless Wayland & XWayland Compositor

- **Zero-Monitor Operation**: Powered by Smithay, `waydeck-server --mode compositor` creates an isolated headless Wayland display (`wl_output`) without needing a physical monitor or HDMI/DP dummy plug. Your host desktop remains untouched.
- **Dynamic Resolution & Refresh Rate**: Automatically matches the Moonlight client's requested resolution and refresh rate, or applies configurable resolution presets (`native`, `1080p`, `1440p`, etc.) from the WebUI Tuning tab.
- **Aspect-Fit & Focus Management**: Automatically scales and letterboxes windows to fit the virtual output cleanly while maintaining proper keyboard/pointer focus across Wayland and XWayland apps.
- **Zero-Copy DMA-BUF & Explicit Sync**: Implements `zwp_linux_dmabuf_v1` and `wp_linux_drm_syncobj_v1` so GPU-rendered frames flow directly from games/compositors into the encoder without CPU readback.
- **Automatic Software Cursor Hiding**: Starts hidden until pointer activity arrives, and honors `CursorImageStatus::Hidden`, transparent XWayland/Wine/SDL cursor surfaces, `zwp_pointer_constraints_v1`, and `zwp_relative_pointer_manager_v1`.

## 2. End-to-End HDR10 & Wayland Color Management

- **Wayland `wp_color_manager_v1`**: Implements the Wayland color management protocol (`wp_color_manager_v1`, `wp_color_management_output_v1`, `wp_color_management_surface_v1`, `wp_color_management_surface_feedback_v1`), advertising SDR and HDR10 capabilities dynamically per session.
- **Multi-Color-Space Surface Support**: Handles `Sdr` (sRGB / BT.709), `Hdr10Pq` (BT.2020 + SMPTE ST.2084 PQ), `ScRgbLinear` (Windows/Wine/Proton scRGB `Abgr16161616f` / `Xbgr16161616f`), and `HdrHlg` (BT.2020 + HLG).
- **10-bit P010 Hardware Encoding**: Vulkan compute shader (`bgra_to_nv12.comp`) and Vulkan/VAAPI FFmpeg bridges convert 8-bit (`BGRA`/`RGBA`), 10-bit (`2101010`), and FP16 scRGB surfaces directly on the GPU to NV12 or 10-bit P010 (BT.2020 / PQ).
- **Live HDR10 Metadata Signaling**: Extracts mastering display primaries, white point, luminance, MaxCLL, and MaxFALL, injecting them into the encoded bitstream and sending Moonlight `PTYPE_HDR_INFO` (`0x010e`) ENet control packets to toggle client HDR in real time.

## 3. Zero-Copy GPU Video Encoding & WAN Optimization

- **Vulkan & VAAPI Backends**: Uses Vulkan compute + FFmpeg `hevc_vulkan` / `h264_vulkan` (with VAAPI fallback) for ultra-low-latency hardware encoding.
- **Rate-Control & Adaptive Bitrate (ABR)**: Supports configurable rate-control strategies, adaptive VBV sizing, and real-time hardware bitrate adjustment based on network feedback.
- **WAN / High-Latency Resilience**: Includes `SO_SNDBUF` capping to avoid bufferbloat, IDR storm cooldown guards, and Reed-Solomon forward error correction (`reed-solomon-erasure`) over UDP.
- **Built-in Benchmark & GPU Probe**: `waydeck-server probe-gpu` inspects Vulkan encode extensions, DRM render nodes, and `/dev/uinput`; `waydeck-server benchmark` measures zero-copy compute + encode throughput and latency.

## 4. Moonlight / GameStream Compatibility

- **Full Protocol Stack**: Built-in HTTP (`47989`), HTTPS (`47984`), RTSP (`48010`), ENet Control (`47999`), Video (`47998`), Audio (`48000`), and mDNS (`_nvstream._tcp`) LAN discovery.
- **Cross-Platform Clients**: Works out of the box with Moonlight on macOS, Windows, Linux, iOS, iPadOS, Android, and Apple TV / Android TV.
- **Custom Box Art & App Metadata**: Generates SVG/PNG box-art covers with embedded system logos (Steam, Lutris, KDE, etc.) via `rsvg-convert`, supporting custom covers and descriptions while hashing cover assets into app IDs to bust Moonlight client caches.

## 5. Audio Isolation, Input & Physical Gamepad Safety

- **Isolated PipeWire Audio**: Creates a dedicated PipeWire virtual sink (`waydeck-sink`) encoded with Opus, keeping remote game audio separated from host speakers.
- **Virtual Xbox 360 Controller & Rumble**: Exposes a `/dev/uinput` Xbox 360 gamepad (`045e:028e`) with `FF_RUMBLE` force-feedback forwarding to Moonlight clients.
- **Physical Host Gamepad Isolation**: Uses `bubblewrap` (`bwrap`) to mask host `event*`, `js*`, `hidraw*`, `/dev/bus/usb/*`, and matching ALSA nodes inside launched sessions so local controllers never conflict or rumble during remote play.
- **Direct Seat Keyboard & Mouse**: Injects keyboard and mouse events directly into the Smithay `wl_seat` in `--mode compositor` (no udev rules needed unless opting into `--uinput-kbm`).

## 6. Embedded WebUI, App Catalog & Plugin System

- **Single-File Vue 3 Console**: Statically embedded in `waydeck-server` (`http://127.0.0.1:47990/`), featuring five tabs: **Overview**, **Pairing**, **Tuning**, **Apps**, and **Plugins**.
- **Hot-Reloadable App Catalog**: Manage launchers in `~/.config/waydeck/apps.toml` (Steam Big Picture, Lutris, individual games, or full desktop sessions) with live reload.
- **Plugin Discovery & Online Registry**: Install, uninstall, and launch desktop/environment plugins directly from the WebUI or inspect them via `waydeck-server list-plugins`.
