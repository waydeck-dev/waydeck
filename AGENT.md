# AGENT.md

面向在本仓库中工作的 AI 编码代理与贡献者的开发指南。

## 项目概述

`waydeck` 是一个面向 Linux 的无头 Wayland 游戏串流服务端（基于 Smithay），兼容 Moonlight 客户端，并内嵌 Vue 3 管理后台（`webui/dist/index.html` 通过 `include_str!` 编译进 `waydeck-core`）。服务入口由常驻监管进程 `waydeckd` 承担，负责拉起并保活 `waydeck-core`（详见 `docs/process-split.md`）。

**客户端第一优先级：原版 Moonlight**（Moonlight / GameStream 协议，覆盖全平台）。本仓库不维护、也不绑定独立/自研 GUI 客户端；任何叠加在串流画面上的交互 UI（如浮动工具栏、虚拟键盘等）都必须是**客户端无关**的——由服务端合成进视频帧并统一接管输入，随流下发，任何 Moonlight 客户端都能直接使用。

### 工作区 crate 划分

- `crates/waydeck-proto`：线协议类型（`HdrMetadata`、`PixelFormat`、`VideoCodec`、`ControlMessage`、`InputEvent`）、Reed-Solomon FEC 以及音视频分包组帧。
- `crates/waydeck-sync`：时钟同步（`ClockPing`/`ClockPong`）、软件 PLL 帧节拍器（`FramePacer`）以及 WAN/LAN 自适应码率与码控策略（`AdaptiveLinkController`）。
- `crates/waydeck-compat-moonlight`：Moonlight / GameStream 兼容层（HTTP/HTTPS 配对、RTSP 协商、`_nvstream._tcp` mDNS、含 `PTYPE_HDR_INFO` `0x010e` 的 ENet 控制通道、RTP/FEC 音视频、键位映射）。
- `crates/waydeck-gpu`：GPU / 编码器抽象与探测库——统一 `GpuDevice` / `EncoderBackend`（Vulkan、VAAPI、NVENC、QSV）模型，AMD / NVIDIA / Intel 厂商适配器（后端优先级与 FFmpeg 编码器映射），DRM 节点 / Vulkan 物理设备（含 `VK_KHR_video_encode_*`、DMA-BUF 特性）/ libva 编码 profile 探测（`csrc/vaapi_probe.c`），auto 或显式设备/后端解析，以及 `~/.config/waydeck/gpu.toml`（可用 `WAYDECK_GPU_CONFIG` 覆盖）持久化。**单 GPU 管线约束**：每次串流只解析出一张 GPU 的 `PipelineGpu`（同一物理设备的 DRM render node + Vulkan 物理设备索引），合成器、XWayland、桌面捕获、DMA-BUF 协商与编码器全部复用该值，禁止任何阶段独立重选或回退到另一张卡（避免跨显卡拷贝）；同时具备两半的设备才可进入管线。NVENC / QSV 仅保留适配器与接口占位，尚未实现编码管线。
- `crates/waydeckd`：监管进程二进制（`waydeckd`），作为服务唯一入口解析参数、拉起 `waydeck-core`、提供崩溃退避重启、进程组信号转发与可选 HTTP 健康检查；不链接 Smithay/FFmpeg/Vulkan，见 `docs/process-split.md`。
- `crates/waydeck-desktop`：独立桌面串流应用二进制（`waydeck-desktop`），通过 xdg-desktop-portal ScreenCast + PipeWire 捕获当前桌面并复用 `waydeck-server` 库的会话循环/编码/传输/音频/输入/WebUI，见 `docs/features/desktop-capture.md`。
- `crates/waydeck-server`：核心库与串流核心二进制（`waydeck-core`）及探测工具（`waydeck-probe`），包含：
  - `compositor/`：无头 Smithay Wayland + XWayland 合成器、`wp_color_manager_v1`（`color_management.rs`）、`linux-dmabuf-v1`、`linux-drm-syncobj-v1`、光标隐藏、指针约束以及等比适配/焦点管理。
  - `encode/`、`shaders/` 与 `csrc/`：Vulkan 计算着色器（`bgra_to_nv12.comp`、`test_pattern_nv12.comp`，由 `glslc` 编译），以及动态链接系统 FFmpeg、libva、libdrm、PipeWire、Opus 的 C 桥接层（`ffmpeg_vk_bridge.c`、`ffmpeg_vaapi_bridge.c`、`pipewire_opus_bridge.c`、`pipewire_video_bridge.c`）。
  - `input/`：虚拟 `wl_seat` 键鼠注入与带 `FF_RUMBLE` 震动回传的 `/dev/uinput` Xbox 360 手柄；通过 `bubblewrap`（`bwrap`）隔离宿主机物理手柄。
  - `apps/` 与 `plugins/`：应用目录（`~/.config/waydeck/apps.toml`）、插件发现/仓库安装/本地创建/配置/卸载，以及基于 `rsvg-convert` 的 SVG/PNG 封面生成。
  - `capture/`：桌面串流捕获源（`xdg-desktop-portal` ScreenCast + PipeWire DMA-BUF，`ServerMode::Desktop` 使用）。
  - `web/`：内置 HTTP 管理后台（含「GPU 与编码器」配置页与 `/api/gpu` 接口）、配对接口/页面以及 Streamable HTTP MCP 端点（`/mcp`，默认端口 `47990`）。
  - `mcp/`：Model Context Protocol 服务（Streamable HTTP + `waydeck-core mcp` stdio 代理/独立模式），提供串流调优、应用/插件管理以及隔离 Wayland 启动调试（`test_app_launch`，支持输入注入与截图交互调试会话）。

### 相关仓库

- `waydeck-dev/waydeck-aur`：Arch Linux `PKGBUILD` 的唯一真源（`waydeck/PKGBUILD` 与 `waydeck.install`），发布工作流会直接检出使用。

## 构建与测试

1. 只要改动了 `webui/`，**必须先构建 WebUI 再编译 Rust**，因为 `crates/waydeck-server/src/web/mod.rs` 会在编译期嵌入 `webui/dist/index.html`：
   ```bash
   cd webui && npm install --no-audit --no-fund && npm run build && cd ..
   ```
2. **Rust 构建与测试**：
   ```bash
   cargo test --workspace
   cargo build --release --bin waydeckd --bin waydeck-core --bin waydeck-probe
   ```
   依赖：`clang`、`pkg-config`、`shaderc`（`glslc`）、`libavcodec`、`libavutil`、`libva`、`libva-drm`、`libdrm`、`libpipewire-0.3`、`opus`、`openssl`。
   在本机编译前遵循 `adaptive-rust-build` 技能选择 CPU 模式（有游戏/重负载时用 `ecore`，否则用 `all`）。

## 关键约束与常见坑

- **Arch `PKGBUILD` 必须 `!lto`**：`waydeck-aur/waydeck/PKGBUILD` 必须保留 `options=('!lto')`。`makepkg` 默认启用 GCC `-flto=auto`，会导致 `libwaydeck_native_bridges.a` 与 Rust `ld.lld` 链接失败（`undefined symbol: pl_avvk_*`）。
- **程序与用户状态严格分离**：升级或打包钩子绝不能覆盖 `~/.config/waydeck/` 与 `~/.local/state/waydeck/`。重启服务优先用 `systemctl --user try-restart waydeck.service`，不要在 post-install 中强杀活跃串流会话。
- **着色器与 C 桥接改动**：修改 `crates/waydeck-server/shaders/*.comp` 或 `csrc/*` 后必须重新执行 `cargo test` / `cargo build`，确认 `glslc` 与 `cc` 均能通过。
- **本地 crate 补丁**：
  - `vendor/wayland-backend/`：修复 `wayland-backend 0.3.17` 服务端对象创建回调后 `map.with(...).unwrap()` 导致合成器线程 panic 的问题（见 `vendor/wayland-backend/PATCHES.md` 与 `docs/bugs/2026-12-18-steam-bigpicture-stream-exit-on-launch.md`）。
  - `vendor/smithay/`：修复 Smithay 0.7.0 XWM 在 FocusIn/FocusOut 时把 `_NET_ACTIVE_WINDOW` 写成根窗口而不是焦点客户端窗口的问题，否则 Wine 会把全屏游戏窗口标记为 Iconic 并停止出帧（2077 声音正常但串流 0 帧，见 `vendor/smithay/PATCHES.md` 与 `docs/bugs/2026-12-19-cyberpunk-2077-waydeck-stream-zero-frame.md`）。
  - 升级对应 crate 后需确认上游是否已包含同等修复，再决定是否移除补丁。
- **GPU / 编码器选择（单 GPU 管线约束）**：`waydeck-gpu` 负责设备探测与后端解析；`~/.config/waydeck/gpu.toml`（或 `WAYDECK_GPU_CONFIG`）持久化所选设备与后端，CLI 的 `--gpu` / `--drm-device` / `--vulkan-device` / `--encoder` 会覆盖配置文件，WebUI「GPU 与编码器」页保存后需重启 `waydeck-core` 生效。**整个 pipeline 只能选用一张显卡**：启动时一次性解析 `PipelineGpu`（同一 `GpuDevice` 的 DRM render node + Vulkan 物理设备索引），合成器/`linux-dmabuf` feedback/XWayland `DRI_PRIME`/桌面捕获/Vulkan 格式 modifier/VAAPI 或 Vulkan 编码器必须全部使用这一对值；新代码不得在各子系统内独立探测或自动回退选卡（`CompositorConfig` / `DesktopCaptureConfig` / `EncoderConfig` 直接携带 `PipelineGpu`，下层 Vulkan 设备选择不再做评分 fallback，DRM/Vulkan 不匹配直接报错），以免产生跨显卡 DMA-BUF 拷贝。不要在业务代码中硬编码 `/dev/dri/renderD*` 或按 `vendor_id == 0x1002` 偏置；新增厂商或编码后端应在 `waydeck-gpu` 的 `VendorAdapter` / `BackendCapability` 与各 `encode/` 实现中扩展，未实现的 NVENC / QSV 必须显式占位并报错。
- **文档语言统一用中文**：`AGENT.md`、`docs/`（含 `docs/bugs/`）下的文档一律使用简体中文撰写；代码标识符、协议字段、原始日志与命令可保留英文。每篇 Bug 记录需包含现象、复现方式（如有）、排查过程、根因、修复方案与验证结果，并在 `docs/bugs/README.md` 中登记。对外英文入口 `README.md` 与 `README.zh.md` 保持双语对应；`docs/FEATURES.md` 与 `docs/FEATURES.zh.md` 均为中文内容，需同步更新。
- **文档与实现一致**：`README.md`、`README.zh.md`、`docs/FEATURES.md` 与 `docs/FEATURES.zh.md` 只写已经实现并验证过的功能。

## 版本号规则

- **暂不允许发布正式版本 `v1.0.0`**：在收到进一步明确许可前，所有版本号必须保持在 `v0.x.y` 范围内，禁止将版本推进到 `v1.0.0`（或任何 `v1+` 正式版本）。
- **推进功能版本**：仅在用户明确要求「推进功能版本」时推进次版本号，即 `v0.x.y → v0.(x+1).0`（例如 `v0.2.1 → v0.3.0`），并同步更新 `Cargo.toml`、`webui/package.json`、`Cargo.lock`、相关文档版本引用与 `.github/release-notes/v<版本>.md`。**推送到 GitHub 前必须先请求用户确认**，得到确认后才能推送。
- **推进补丁版本**：仅在用户明确要求「推进补丁版本」时推进末位修订号，保持在当前 `v0.x` 线上递增，即 `v0.x.y → v0.x.(y+1)`（例如 `v0.2.1 → v0.2.2`）。
- **禁止擅自升级版本号**：用户未明确要求推进版本时，不得修改 `Cargo.toml` / `webui/package.json` 中的版本号，也不得创建或推送版本标签。

## 版本与发布流程

1. 更新 `Cargo.toml` 中的 `[workspace.package].version` 与 `webui/package.json` 的 `"version"`（并刷新 `Cargo.lock`）。
2. **每个 `v<版本>` 发布都必须编写独立的发布说明文档**，放在 `.github/release-notes/v<版本>.md`（例如 `.github/release-notes/v0.2.0.md`）——`.github/workflows/release.yml` 会自动把该文件作为 GitHub Release 正文。沿用 `v0.1.0.md` 与 `v0.2.0.md` 的中英双语格式（英文在前，中文在后）。
3. 更新 `waydeck-aur/waydeck/PKGBUILD` 中的 `pkgver`，重新生成 `.SRCINFO`（`makepkg --printsrcinfo > .SRCINFO`），提交并推送 `waydeck-aur`。
4. 提交并推送 `waydeck` 的 `main` 分支，然后创建并推送 `v<版本>` 标签。注意：`.github/workflows/release.yml` 仅对功能版本标签（`v[0-9]*.[0-9]*.0`）自动触发构建（生成 `.tar.gz`、`.deb`、`.rpm`、`.pkg.tar.zst`），补丁版本（`v0.x.y`，`y > 0`）不自动触发构建，如需构建可手动 `workflow_dispatch`。
