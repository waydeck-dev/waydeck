<div align="center">
  <h1 align="center">waydeck</h1>
  <p align="center"><strong>Build Your Own Cloud Gaming Platform.</strong></p>
  <p align="center">A Wayland-based game streaming server — no monitor required, native resolution &amp; refresh rate for every device, compatible with Moonlight.</p>
  <p align="center">English | <a href="README.zh.md">中文</a></p>

  <img src="https://img.shields.io/badge/License-MIT%20%7C%20Apache--2.0-green" alt="License">
  <img src="https://img.shields.io/badge/Wayland-Native-FFBC00" alt="Wayland">
  <img src="https://img.shields.io/badge/Linux-x86__64-informational" alt="Linux x86_64">
  <img src="https://img.shields.io/badge/Rust-Server-000000" alt="Rust">
  <img src="https://img.shields.io/badge/Moonlight-Compatible-5865F2" alt="Moonlight Compatible">
  <br>
  <a href="https://github.com/waydeck-dev/waydeck/stargazers"><img src="https://img.shields.io/github/stars/waydeck-dev/waydeck.svg" alt="GitHub stars"></a>
</div>

---

<table align="center">
  <tr>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-iphone.jpg" height="220" alt="Streaming Genshin Impact full screen on iPhone">
      <br><sub>iPhone — full-screen game streaming at native aspect ratio</sub>
    </td>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-macbook.jpg" height="220" alt="Streaming Arch Linux KDE Plasma desktop on MacBook Air">
      <br><sub>MacBook Air — native-resolution Linux desktop &amp; gaming session</sub>
    </td>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-iphone-osd-desktop.png" height="220" alt="iPhone streaming a desktop session with the floating control overlay visible">
      <br><sub>iPhone — streamed desktop session with the floating control overlay</sub>
    </td>
  </tr>
  <tr>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-iphone-steam-gamepad.jpg" height="220" alt="iPhone with a gamepad showing a Steam game library in the streamed session">
      <br><sub>iPhone + gamepad — Steam game library in the streamed session</sub>
    </td>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-iphone-cyberpunk-gamepad.jpg" height="220" alt="iPhone with a gamepad running Cyberpunk 2077 full screen over Moonlight">
      <br><sub>iPhone + gamepad — Cyberpunk 2077 full-screen over Moonlight</sub>
    </td>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-osd-control-panel.jpg" height="220" alt="In-game Waydeck OSD control panel for live streaming settings">
      <br><sub>OSD panel — live strategy, resolution and virtual keyboard controls, plus an optional compact top HUD</sub>
    </td>
  </tr>
</table>

**waydeck** is a game streaming server designed for Linux hosts that turns your PC into a ready-to-play gaming host for any screen. Blending the spirit of *droiddeck* and *waydroid*, it runs on Wayland so your games stream smoothly to phones, tablets, laptops, and TVs with zero monitor setup.

**Contact**: QQ Group `945039348` · [GitHub Issues](https://github.com/waydeck-dev/waydeck/issues)

## Features

- **No Monitor Required** — Headless Smithay Wayland + XWayland compositor with zero-copy DMA-BUF (`linux-dmabuf-v1` / `linux-drm-syncobj-v1`) and isolated host desktop.
- **HDR10 & Color Management** — Wayland `wp_color_manager_v1` (SDR, HDR10 PQ, Windows scRGB, HLG) with 10-bit P010 GPU encoding and live Moonlight `PTYPE_HDR_INFO` metadata signaling.
- **Native Resolution & Adaptive Streaming** — Matches client resolution and refresh rate (or tuning presets), with Vulkan/VAAPI hardware encoding, adaptive bitrate (ABR), and WAN congestion guards.
- **Moonlight First** — Original Moonlight is the primary client, working out of the box on macOS, Windows, Linux, iOS, Android, and TV with custom box-art covers; in-stream enhancements (e.g. floating toolbar) are server-composited and client-agnostic.
- **Isolated Audio & Input** — Dedicated PipeWire + Opus virtual sink, virtual Xbox 360 gamepad with `FF_RUMBLE`, `bwrap` host gamepad isolation, and automatic cursor hiding.
- **Embedded WebUI & Plugins** — Built-in Vue 3 console (`http://127.0.0.1:47990/`) for PIN pairing, tuning, hot-reloadable apps, and plugin management.
- **In-Stream Floating Toolbar** — Server-composited floating button (draggable, half-hidden and translucent at screen edges, revealed on click) offering live rate-control strategy / resolution preset switching, real-time bitrate, resolution, refresh rate, latency and network quality readouts, a virtual keyboard, and an optional compact top-center stats HUD toggled from the toolbar; any click elsewhere collapses it, fully client-agnostic. Moonlight's requested bitrate is treated as the total video + FEC + audio budget so actual egress stays within the client cap.
- **Desktop Streaming (built-in Desktop app / `waydeck-desktop`)** — Sunshine-style desktop capture: the compositor-mode host exposes a built-in `Desktop` entry in its Moonlight app list (already-paired devices need no re-pairing; launching it switches the session to the current desktop, system audio monitor, and `/dev/uinput` input injection), plus a standalone `waydeck-desktop` app (see `docs/features/desktop-capture.md`).
- **Supervisor Daemon** — `waydeckd` launches and keeps `waydeck-core` alive with exponential-backoff restarts and optional HTTP hang detection, so a crashed streaming process recovers quickly instead of leaving the ports offline (see `docs/process-split.md`).
- **Built-in MCP Server & Isolated App Debugging** — Native Model Context Protocol support over Streamable HTTP (`http://127.0.0.1:47990/mcp`) and stdio (`waydeck-core mcp`) for live streaming tuning, app/plugin management, and testing app startups inside isolated ephemeral Wayland sessions with window/frame telemetry, logs, input injection, and PNG screenshots.

For full technical details, see **[docs/FEATURES.md](docs/FEATURES.md)**.

## Quick Start

### 1. Build & run the server

```bash
cargo build --release --bin waydeckd --bin waydeck-core --bin waydeck-probe
./target/release/waydeckd run --mode compositor
```

### 2. Pair with Moonlight

1. Open **Moonlight** on your phone, tablet, laptop, or TV and select the host.
2. Submit the 4-digit pairing PIN shown by Moonlight using either method:
   - **Web UI**: open `http://127.0.0.1:47990/`
   - **CLI**: `waydeck-core moonlight-pin <PIN>`
3. Pick an app or desktop session and start playing.

## Supported Clients

| Platform | Client |
| --- | --- |
| macOS / Windows / Linux | Moonlight |
| iOS / iPadOS | Moonlight |
| Android Phone / Tablet / TV | Moonlight |

## Repository Layout

```text
waydeck/
├── crates/
│   ├── waydeckd/                 # Supervisor daemon (entry point & keep-alive)
│   ├── waydeck-desktop/          # Standalone desktop streaming app (capture current desktop → Moonlight)
│   ├── waydeck-server/           # waydeck-core: Wayland streaming server & built-in web UI
│   ├── waydeck-compat-moonlight/ # Moonlight / GameStream compatibility layer
│   ├── waydeck-proto/            # Wire protocol & packet handling
│   └── waydeck-sync/             # Clock sync & frame pacing
├── webui/                        # Web management console
├── deploy/                       # Launch scripts, app catalog & udev rules
└── docs/                         # Screenshots & design notes
```

## Acknowledgements

waydeck builds on ideas and open-source components from the Linux gaming and streaming ecosystem:

- **[Wolf](https://github.com/games-on-whales/wolf)** (MIT) — inspiration for headless Wayland game streaming architecture, virtual seat handling, and session isolation.
- **[Sunshine](https://github.com/LizardByte/Sunshine)** (GPL-3.0) — protocol reference for Moonlight / GameStream pairing, RTSP, ENet control, and video/audio streaming compatibility.
- **[Moonlight](https://github.com/moonlight-stream)** — open-source client ecosystem and streaming protocol documentation.
- **Core Rust & native libraries**:
  - **[Smithay](https://github.com/Smithay/smithay)** (MIT) — Wayland compositor framework powering the headless display & XWayland server.
  - **[ash](https://github.com/ash-rs/ash)** (MIT OR Apache-2.0) — Vulkan bindings for zero-copy GPU compute & encoding.
  - **[evdev](https://github.com/emberian/evdev)** (Apache-2.0 OR MIT) — Linux `/dev/uinput` virtual Xbox 360 gamepad and `FF_RUMBLE` force-feedback bridge.
  - **[rusty_enet](https://github.com/jakobhellermann/rusty_enet)** (MIT) — pure-Rust ENet implementation for Moonlight control & input streams.
  - **[reed-solomon-erasure](https://github.com/rust-rse/reed-solomon-erasure)** (MIT) — forward error correction for UDP video packets.
  - **[calloop](https://github.com/Smithay/calloop)**, **[wayland-rs](https://github.com/Smithay/wayland-rs)**, **[openssl](https://github.com/sfackler/rust-openssl)**, **[tokio/tracing](https://github.com/tokio-rs/tracing)**, **[clap](https://github.com/clap-rs/clap)**, **[serde](https://github.com/serde-rs/serde)**.
  - System libraries linked dynamically: **[FFmpeg](https://ffmpeg.org/)** (`libavcodec`, `libavutil`), **[PipeWire](https://pipewire.org/)**, **[Opus](https://opus-codec.org/)**, **[libva](https://github.com/intel/libva)**, **[libdrm](https://gitlab.freedesktop.org/mesa/drm)**.
  - Web UI: **[Vue 3](https://vuejs.org/)** and **[Vite](https://vite.dev/)**.

## License

waydeck is dual-licensed under `MIT OR Apache-2.0` (see [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)).

All direct and transitive Rust crate dependencies are permissively licensed and compatible with `MIT OR Apache-2.0` (including `MIT`, `Apache-2.0`, `BSD-3-Clause`, and tri-licensed `MIT OR Apache-2.0 OR LGPL-2.1-or-later`). Native libraries (including FFmpeg, PipeWire, Opus, libva, and libdrm) are linked dynamically against the host system packages. Wolf and Sunshine are credited as architectural and protocol references only; no GPL source code from Sunshine is copied into this repository.
