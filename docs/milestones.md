# 分阶段实施路线图

## Milestone 0：硬件与工具链基线验证（已完成）

- 验证宿主机 `archlinux`（`7.3.8-1-cachyos`, `Mesa 26.3.2`, `FFmpeg n9.1`）下 RX 9070 GRE 编码性能：`hevc_vulkan` `2560×1664` 达 ~500 FPS（8-bit）/ 389 FPS（10-bit），彻底定位并排除 Wolf 容器内的 26 FPS 误导瓶颈。
- 验证客户端 `MacBookAir.local`（Apple M4, `macOS 27.2.1`）显示规格（`2560×1664 @ 60Hz`）及工具链（`swiftc`, `xcodebuild`, `clang++`, `cargo`）。
- 验证 `gpui-pre` macOS `surface(CVPixelBuffer)` 与 `CAMetalDisplayLink` 零拷贝渲染契约。

---

## Milestone 1：零拷贝硬编 + 锁相协议 + GPUI 原生上屏 PoC

**目标**：先不接入复杂游戏窗口，用最小闭环验证“服务端 Vulkan 硬编 → UDP → GPUI macOS `surface()` 上屏 → 5 段延迟 HUD 与 PLL 锁相”全部跑通，实测局域网端到端耗时与帧稳定性。

- 初始化 Cargo Workspace（`waydeck-proto`、`waydeck-sync`、`waydeck-server`、`waydeck-client`）。
- `waydeck-server`（PoC 模式）：使用 Vulkan Compute 在 RX 9070 GRE 显存生成高对比度动态测试图（含实时帧号与滚动条纹，直观暴露撕裂/跳帧）→ `hevc_vulkan` (`async_depth=1, tune=ull, rc_mode=cbr`, BT.601 Full-Range) 零拷贝编码。
- `waydeck-proto` & `waydeck-sync`：实现 UDP 分片收发、4-timestamp 时钟同步与软件 PLL 计算器。
- `waydeck-client`：基于 `Ely-GPUI-Components` 启动桌面窗口，接入 `VideoToolbox` 异步硬解输出 `420f` `CVPixelBuffer`，经 `gpui::surface()` + `window.request_animation_frame()` 上屏，并叠加实时延迟/帧间隔遥测 HUD。
- **验收标准**：`2560×1664 @ 60fps` 下主机编码稳定 `< 3ms`，客户端硬解 `< 2ms`，局域网连续运行 5 分钟 `VSync Margin` 波动收敛且肉眼滚动条纹无周期性顿挫。

---

## Milestone 2：无头 Wayland 合成器 + 键鼠/Xbox 手柄 + 音频闭环

**目标**：真正能够在 MacBook Air 上流畅启动并游玩宿主机 Steam / HoYoPlay / Lutris 游戏。

- 在 `waydeck-server` 接入 `smithay` 无头 Wayland + XWayland 合成器：
  - 实现虚拟 `wl_output`（精确匹配客户端分辨率与刷新率）；
  - 实现 `linux-dmabuf-v1` + `linux-drm-syncobj-v1` Direct Scanout，将游戏渲染提交的 `DMA-BUF` 直接馈入 Milestone 1 的 Vulkan 管线；
  - 抽象 `SessionTransport` 与 `TransportCapabilities` 边界，并将 `wl_surface.frame` / `wl_buffer.release` 接入支持“PLL / 固定节拍”双模式的 `FramePacer`（原生客户端优先走 PLL）。
- 接入 `pipewire-rs` 虚拟低延迟 Audio Sink + Opus 编解码与客户端 CoreAudio 播放。
- 接入 `/dev/uinput` 虚拟键盘、相对/绝对鼠标（含 Wayland `pointer-constraints` / `relative-pointer` 支持）以及标准 Xbox 360 手柄与震动回传；配合 udev 规则实现与宿主机 KDE 桌面完全隔离。
- **验收标准**：不干扰宿主机本地 `2560×1440` KDE 桌面，成功从 MacBook Air 启动宿主机游戏（例如《绝区零》或 Steam 游戏）并使用键鼠/Xbox 手柄流畅游玩。

---

## Milestone 3：商业级稳定性、弱网适应与社区化整理

**目标**：打磨极致弱网/远端可用性，完善配置与多端扩展底座。

- **编码与抗抖动进阶**：接入 Vulkan Video `Intra-Refresh` 替代周期 IDR，启用自适应 FEC 与基于丢包率/RTT 的动态码率调整（适配局域网高码率与 Tailscale 远程场景）。
- **macOS 客户端体验打磨**：快捷键冲突拦截、全屏独占与鼠标捕获优化、音频/画质/主机管理面板（完整 `Ely` 主题化界面）。
- **社区扩展预留**：整理跨平台 Surface 抽象层与 `gpui-pre-wgpu`（Linux/Windows 零拷贝纹理渲染）及 DualSense 原生 HID 透传扩展文档，形成可直接发布的开源仓库基线。
- **第三方客户端兼容回退（可选并行）**：在不影响主客户端节奏的前提下，基于 M2 抽离的 `SessionTransport` 落地独立的 `waydeck-compat-moonlight` 前端（HTTPS/RTSP/ENet/RTP + RS-FEC 子集），让原版 Moonlight 客户端（Windows / iOS / Android / Apple TV 等）可直接复用宿主机原生零拷贝管线，并用于与 Waydeck 原生客户端做延迟/顺滑度 A/B 对照。
