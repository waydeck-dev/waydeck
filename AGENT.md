# AGENT.md

Guidance for AI coding agents and contributors working in the `waydeck` repository.

## Project Overview

`waydeck` is a headless Wayland (Smithay-based) game streaming server for Linux, compatible with Moonlight clients and bundling an embedded Vue 3 management WebUI (`webui/dist/index.html` compiled into `waydeck-server` via `include_str!`).

### Workspace Crates

- `crates/waydeck-proto`: Wire protocol types (`HdrMetadata`, `PixelFormat`, `VideoCodec`, `ControlMessage`, `InputEvent`), Reed-Solomon FEC, and audio/video packet framing.
- `crates/waydeck-sync`: Clock synchronization (`ClockPing`/`ClockPong`), software PLL frame pacer (`FramePacer`), and WAN/LAN adaptive bitrate & rate-control (`AdaptiveLinkController`).
- `crates/waydeck-compat-moonlight`: Moonlight / GameStream compatibility layer (HTTP/HTTPS pairing, RTSP negotiation, mDNS `_nvstream._tcp`, ENet control channel including `PTYPE_HDR_INFO` `0x010e`, RTP/FEC video & audio, keymap).
- `crates/waydeck-server`: Main server binary (`waydeck-server`) and probe utility (`waydeck-probe`), containing:
  - `compositor/`: Headless Smithay Wayland + XWayland compositor, `wp_color_manager_v1` (`color_management.rs`), `linux-dmabuf-v1`, `linux-drm-syncobj-v1`, cursor hiding, pointer constraints, and aspect-fit/focus handling.
  - `encode/` & `shaders/` & `csrc/`: Vulkan compute (`bgra_to_nv12.comp`, `test_pattern_nv12.comp`) compiled via `glslc`, plus C bridges (`ffmpeg_vk_bridge.c`, `ffmpeg_vaapi_bridge.c`, `pipewire_opus_bridge.c`) dynamically linked against system FFmpeg, libva, libdrm, PipeWire, and Opus.
  - `input/`: Virtual `wl_seat` keyboard/mouse injection and `/dev/uinput` Xbox 360 gamepad with `FF_RUMBLE` feedback; physical host gamepad isolation via `bubblewrap` (`bwrap`).
  - `apps/` & `plugins/`: App catalog (`~/.config/waydeck/apps.toml`), plugin discovery/registry install/uninstall, and SVG/PNG box-art cover generation (`rsvg-convert`).
  - `web/`: Built-in HTTP management & pairing API/UI (default port `47990`).

### Related Repositories

- `waydeck-dev/waydeck-aur`: Single source of truth for Arch Linux `PKGBUILD` (`waydeck/PKGBUILD` and `waydeck.install`). The release workflow checks it out directly.

## Build & Test

1. **WebUI must be built before Rust** whenever `webui/` changes, because `crates/waydeck-server/src/web/mod.rs` embeds `webui/dist/index.html` at compile time:
   ```bash
   cd webui && npm install --no-audit --no-fund && npm run build && cd ..
   ```
2. **Rust build & tests**:
   ```bash
   cargo test --workspace
   cargo build --release --bin waydeck-server --bin waydeck-probe
   ```
   Requires `clang`, `pkg-config`, `shaderc` (`glslc`), `libavcodec`, `libavutil`, `libva`, `libva-drm`, `libdrm`, `libpipewire-0.3`, `opus`, and `openssl`.

## Key Invariants & Pitfalls

- **Arch `PKGBUILD` `!lto`**: `waydeck-aur/waydeck/PKGBUILD` must keep `options=('!lto')`. `makepkg` defaults to GCC `-flto=auto`, which breaks linking `libwaydeck_native_bridges.a` with Rust `ld.lld` (`undefined symbol: pl_avvk_*`).
- **User state separation**: Never overwrite `~/.config/waydeck/` or `~/.local/state/waydeck/` during upgrades or packaging hooks. Use `systemctl --user try-restart waydeck.service` rather than killing active streaming sessions.
- **Shader & C bridge edits**: Changes to `crates/waydeck-server/shaders/*.comp` or `csrc/*` are compiled by `crates/waydeck-server/build.rs`. Run `cargo test` / `cargo build` after editing them to verify `glslc` and `cc` succeed.
- **Documentation**: Keep `README.md`, `README.zh.md`, `docs/FEATURES.md`, and `docs/FEATURES.zh.md` accurate to implemented features only.

## Versioning & Release Workflow

1. Bump `[workspace.package].version` in `Cargo.toml` and `"version"` in `webui/package.json` (and refresh `Cargo.lock`).
2. **Always write a dedicated changelog / release-notes document** under `.github/release-notes/v<ver>.md` (e.g. `.github/release-notes/v0.2.0.md`) for every `v0.x` (and future) release — `.github/workflows/release.yml` automatically uses `.github/release-notes/${TAG}.md` as the GitHub Release body. Follow the bilingual format (English first, then Chinese) used in `v0.1.0.md` and `v0.2.0.md`.
3. Update `pkgver` in `waydeck-aur/waydeck/PKGBUILD`, regenerate `.SRCINFO` (`makepkg --printsrcinfo > .SRCINFO`), commit and push `waydeck-aur`.
4. Commit and push `waydeck` `main`, then create and push tag `v<ver>` to trigger `.github/workflows/release.yml` (`.tar.gz`, `.deb`, `.rpm`, `.pkg.tar.zst`).
