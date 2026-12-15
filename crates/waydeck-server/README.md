# waydeck-server

Native Arch / CachyOS host streaming server for **Waydeck**, built with:
- **Zero-copy Vulkan Compute + FFmpeg `hevc_vulkan` (`ash` + `AVVulkanDeviceContext` / `AVVkFrame`)** with `hevc_vaapi` fallback
- **Smithay 0.7 headless Wayland + XWayland compositor** (`zwp_linux_dmabuf_v1` v4 + `wp_linux_drm_syncobj_v1` Explicit Sync + Direct Scanout + isolated `wl_seat` with relative pointer & pointer constraints)
- **Virtual VSync Software PLL & dual-mode `FramePacer`** (`waydeck-sync`) locking `wl_surface.frame` to the client's `CAMetalDisplayLink` phase (with safe `FixedPeriod` bypass for third-party fallback transports)
- **4-channel native UDP transport + GF(2^8) adaptive XOR/Cauchy FEC + LAN discovery** (`waydeck-proto` + `SessionTransport`)
- **Isolated PipeWire virtual `Audio/Sink` + 48 kHz CBR Opus** (2.5 ms / 5 ms)
- **`/dev/uinput` virtual Xbox 360 controller (`045e:028e`) with `FF_RUMBLE` feedback** + direct Wayland seat keyboard/mouse injection

## Quick Start

### 1. Probe Host Hardware Readiness

```bash
cargo run --release -p waydeck-server --bin waydeck-server -- probe-gpu
```

### 2. Zero-Copy RX 9070 GRE Encode Benchmark

```bash
cargo run --release -p waydeck-server --bin waydeck-server -- benchmark \
  --encoder vulkan --width 2560 --height 1664 --fps 60 --bitrate-kbps 80000 --frames 180
```

### 3. Milestone 1 PoC Mode (GPU Compute Test Pattern + PLL + UDP)

```bash
# Terminal 1: Start server
./target/release/waydeck-server run \
  --mode test-pattern \
  --width 2560 --height 1664 --fps 60 --bitrate-kbps 80000 \
  --audio tone

# Terminal 2: Loopback diagnostic probe (with discovery, synthetic drop FEC test, +120ppm drift PLL test)
./target/release/waydeck-probe \
  --server 127.0.0.1:47990 \
  --discover 127.0.0.1:47991 \
  --duration-secs 10 \
  --drop-one-slice-every-n-frames 10 \
  --drift-ppm 120 \
  --send-test-input \
  --request-midstream-idr
```

### 4. Milestone 2 Headless Wayland + XWayland Compositor Mode

```bash
# Launch isolated headless Wayland session with Direct Scanout + PipeWire virtual sink + Xbox uinput:
./target/release/waydeck-server run \
  --mode compositor \
  --wayland-socket waydeck-0 \
  --audio pipewire \
  --audio-sink-name waydeck-sink \
  --width 2560 --height 1664 --fps 60 --bitrate-kbps 80000 \
  --exec "vkcube --wsi wayland --present_mode 2 --gpu_number 0 --width 2560 --height 1664"
```

Games launched manually can attach to the isolated session without disturbing the host desktop:

```bash
WAYLAND_DISPLAY=waydeck-0 PULSE_SINK=waydeck-sink PIPEWIRE_NODE=waydeck-sink steam -gamepadui
```

> **Note on host desktop isolation**: In `--mode compositor`, keyboard and relative/absolute mouse input are injected directly into Waydeck's isolated Smithay `wl_seat`, never touching the host KDE/Niri desktop. Only install `deploy/99-waydeck-uinput.rules` if you explicitly opt into `--uinput-kbm`.
