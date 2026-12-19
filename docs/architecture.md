# Waydeck 总体架构与设计思路

## 一、背景：从 Wolf + Moonlight 迁移的根本动因

在前期针对本机环境测试的 `wolf-streaming` 方案中，Moonlight + Docker Wolf 暴露了 4 个结构性瓶颈，无法通过参数调优根治：

1. **跨卡拷贝与零拷贝断裂**：Wolf 容器内因旧版 Mesa/GStreamer `DMA_DRM` modifier 协商失败及容器内 RX 9070 GRE VAAPI 26 FPS 异常，被迫开启 `WOLF_USE_ZERO_COPY=FALSE`，走 `AMD RX 9070 GRE 渲染 → CPU 内存回读 → 8 线程软件 videoconvertscale → Intel 核显 QSV 编码` 的高延迟路径。
2. **渲染与编码时钟脱耦**：容器内合成器与 GStreamer `interpipesrc` (`leaky-type=downstream`) + `appsink` (`drop=true`) 是异步抢帧关系，缺乏游戏 `Present` 到硬编的强同步，更无法根据客户端刷新率调节服务端出帧相位。
3. **Moonlight 协议天花板**：RTSP/RTP/ENet 语义固定，缺乏端到端 VSync 相位反馈环、Vulkan Video `Intra-Refresh` 无缝恢复、高精度时钟遥测与原生 Retina 像素步调配合。
4. **容器用户态滞后于宿主机内核/驱动**：宿主机运行 CachyOS 内核（`7.3.8-1-cachyos`）与最新 Mesa（`26.3.2`），而容器内 Mesa/库版本固定，需不断打 `bwrap`、Sway 快捷键、locale 等环境补丁。

---

## 二、核心哲学：不魔改游戏本体，如何复刻第一方云游戏？

第一方《云·绝区零》通常会在引擎层（Unity/自研 Cloud Build）直接替换 Swapchain、注入输入/音频回调、并接入云端调度节拍。要在**不修改任何游戏二进制**的前提下支持 Steam / HoYoPlay / Proton / 模拟器等多游戏并获得等价丝滑度，Waydeck 利用了 Linux Wayland 生态天然的系统级进程外拦截边界：

| 能力维度 | 第一方定制游戏分支 | Waydeck（Linux 无头合成器进程外边界） | 效果对比 |
| --- | --- | --- | --- |
| **帧捕获与显存路径** | 引擎内直接导出 RenderTarget 至编码器 | `Smithay` 无头合成器 Direct Scanout 接管游戏提交的 `DMA-BUF` + Explicit Sync (`linux-drm-syncobj-v1`)，同卡 Vulkan Compute + `hevc_vulkan` 编码 | **零 CPU 拷贝、零游戏进程注入（反作弊安全）** |
| **渲染节拍控制** | 引擎渲染循环等待云端编码信号 | 合成器通过精确控制 `wl_surface.frame` 回调与 `wl_buffer.release` 释放时机，直接牵引开启 VSync/FIFO 的游戏渲染循环 | **不改游戏实现 Render-to-Display 锁相** |
| **抗丢包与平稳码率** | 引擎语义提示 + Intra-Refresh / LTR | Vulkan Video `VK_KHR_video_encode_intra_refresh` + 自适应 FEC/NACK，消除周期性大体积 IDR 帧引发的网络排队抖动 | **同等抗抖动能力** |
| **音频与标准外设** | 引擎音频回调 + SDK 注入输入 | 每会话独立 PipeWire 低延迟虚拟 Sink（~5ms） + `/dev/uinput` 虚拟键鼠与标准 Xbox 360 手柄（含力反馈回传） | **通用兼容性与低延迟兼得** |
| **差异边界（约 5%）** | 支持 UI 与 3D 分离编码、动态内部分辨率（DRS）、手机专用触控布局 | 游戏输出单一混合画面，无法分离 UI 与 3D 分辨率；无原生手机 HUD 重排 | **在桌面键鼠/手柄串流场景几乎无感知，且局域网可用高码率完全弥补画质** |

---

## 三、系统架构（Moonlight 第一优先级）

> **客户端第一优先级：原版 Moonlight（Moonlight / GameStream 协议）**。所有串流体验改进（包括画面内 OSD 工具栏、虚拟键盘、实时调优等）都必须做成**客户端无关的服务端能力**，随视频画面一起下发、随输入通道统一交互，不绑定任何特定客户端。

```text
+------------------------------------------+   +----------------------------------+
|  Primary Client: 原版 Moonlight           |   |  Prototype / Future Clients      |
|  - Win / macOS / Linux / iOS / Android   |   |  - Waydeck Native UDP (实验性)    |
|    / Android TV 全平台开箱即用             |   |  - Ch0~Ch3 + PLL + Intra-Refresh |
|  - 零分发成本，标准配对/画质/输入/音频       |   |  - 仅作协议预研，非发布重点         |
+--------------------+---------------------+   +----------------+-----------------+
                     | HTTPS/RTSP/ENet/RTP                    | Waydeck Native UDP
                     | (GameStream 协议子集)                    | (Ch0~Ch3 + PLL)
                     v                                          v
+---------------------------------------------------------------------------------+
|                    SessionTransport 抽象边界 (Capability Negotiation)            |
|  - 向上暴露统一契约：Annex-B 视频流 / Opus 音频 / 键鼠+手柄输入 / 震动回传         |
|  - 可选能力：PLL 相位反馈、Intra-Refresh、动态码率提示、5段遥测时间戳              |
+----------------------------------------+----------------------------------------+
                                         |
                                         v
+---------------------------------------------------------------------------------+
|                      Host Server Core (Arch / CachyOS Native Rust)              |
|  - waydeck-compositor: Smithay Headless Wayland + XWayland                    |
|    * 虚拟 wl_output 精确匹配客户端分辨率/刷新率 (e.g. 2560x1664@60Hz)            |
|    * Direct Scanout: 跳过桌面绘制, DMA-BUF + sync_file 直达 GPU 队列             |
|    * Frame Pacer: Moonlight 会话走宿主固定节拍；原生协议可选 Virtual VSync PLL   |
|  - waydeck-encode: Vulkan Compute (BGRA→NV12/P010) + hevc_vulkan              |
|    * 全程驻留 RX 9070 GRE 显存，async_depth=1, tune=ull, rc_mode=cbr            |
|  - waydeck-osd: 服务端合成进视频流的浮动工具栏 + 虚拟键盘 (客户端无关)          |
|  - waydeck-audio: PipeWire 虚拟 Sink -> libopus 编码                          |
|  - waydeck-input: /dev/uinput 虚拟键鼠 & xpad 手柄 (udev/seat 隔离)           |
+---------------------------------------------------------------------------------+
```

---

## 四、技术选型与关键工程决策

### 1. 为什么宿主机优先用 Rust 原生运行在 Arch / CachyOS？
- **直接吃到最新内核与驱动红利**：实测宿主机在 `7.3.8-1-cachyos` + `Mesa 26.3.2` + `FFmpeg n9.1` 下，`RX 9070 GRE` 的 `hevc_vulkan` 与 `hevc_vaapi` 吞吐均达 **389~500 FPS**（单帧仅 2~2.5ms），彻底消除了容器内环境与版本割裂问题。
- **Rust `smithay` 的无头控制力**：`smithay` 允许我们完全掌控 Wayland 协议事件循环，把“虚拟输出尺寸、Explicit Sync 栅栏、Direct Scanout 捕获、`frame` 回调派发时刻”写进同一段无锁/低锁 Rust 代码里，而不是像使用成品桌面合成器那样被黑盒调度逻辑限制。
- **可选轻隔离**：若未来需要多游戏环境隔离，优先采用 `systemd-run` / `bubblewrap` / `gamescope` 式轻量命名空间挂载宿主机 `/usr/lib` 与 Mesa 驱动，避免再引入与宿主机不同步的完整发行版容器镜像。

### 2. 为什么视频编码走“Vulkan Compute + FFmpeg `libavcodec` (`hevc_vulkan`)”？
- 直接用 `ash` 手写完整 `VK_KHR_video_encode_h265` 需要自行维护 SPS/PPS/VPS 比特流打包与 DPB 参考帧状态机，维护成本极高。
- 宿主机 `FFmpeg n9.1`（`libavutil 61.19`）已原生编译开启 `--enable-vulkan --enable-libdrm --enable-libopus`，支持 `AVVulkanFramesContext` 与 `hevc_vulkan`（含 `async_depth=1`、`tune=ull`、`usage=stream`、`content=rendered`、`rc_mode=cbr`）。
- 我们用 Rust `ash` 通过 `VK_EXT_external_memory_dma_buf` + `VK_EXT_image_drm_modifier` 导入合成器 `DMA-BUF`，在 RX 9070 GRE 上执行轻量 Compute Shader 完成色彩空间与格式转换（`BGRA → NV12 420f` / `P010`），再通过 `AVVulkanFramesContext` 零拷贝交由 `hevc_vulkan` 编码，同时保留 `hevc_vaapi` 作为可切换后端。
- 显卡与编码后端选择已抽离到 `waydeck-gpu` crate（DRM/Vulkan/VAAPI 能力探测、AMD / NVIDIA / Intel 厂商适配器、auto 或显式解析以及 `gpu.toml` 持久化），WebUI 提供「GPU 与编码器」配置页；默认仍以 AMD Vulkan Video 零拷贝为主路径，VAAPI 作为通用回退，NVIDIA 的 NVENC 与 Intel 的 QSV 已预留适配器与占位接口但尚未接入编码管线。
- **单 GPU 管线约束（避免跨显卡拷贝）**：Waydeck 的一次串流 pipeline 只允许选择一张显卡。启动时 `waydeck-gpu` 解析出唯一的 `PipelineGpu`——同一张物理 GPU 的 DRM render node（如 `/dev/dri/renderD128`）与 Vulkan 物理设备索引——并强制同时具备这两半（缺任一者会被自动选择跳过、显式选择直接报错）。合成器 `linux-dmabuf` feedback / `linux-drm-syncobj`、XWayland `DRI_PRIME`、桌面捕获 PipeWire modifier 协商、`build_dmabuf_formats`、Vulkan Compute 零拷贝导入与 FFmpeg `*_vulkan` / VAAPI 编码器全部复用这一对值；`CompositorConfig`、`DesktopCaptureConfig`、`EncoderConfig` 直接携带 `PipelineGpu`，下层 Vulkan 设备选择不再做独立评分回退，且 Vulkan 设备会按 `VK_EXT_physical_device_drm` 的 major/minor 校验与 DRM 节点同卡。MCP 调试会话的 DRM 节点 + Vulkan 索引也会归一化校验，跨卡组合直接拒绝，避免游戏在一张卡渲染、编码器在另一张卡读取而退化为跨卡 DMA-BUF / CPU 拷贝。

### 3. 为什么把原版 Moonlight 作为第一优先级客户端？
- **零分发与全平台开箱即用**：Moonlight 已覆盖 macOS、Windows、Linux、iOS / iPadOS、Android 与 Android TV / Apple TV，配对、解码、音频、键鼠/手柄、HDR 均由成熟客户端完成，Waydeck 无需维护独立客户端即可让所有设备直接开玩。
- **服务端专注核心价值**：把工程投入集中在无头合成器、零拷贝硬编、弱网 ABR、会话隔离与内置管理/MCP 上，而不是重复建设客户端 UI 与各平台解码/输入适配。
- **功能与客户端解耦**：需要叠加在串流画面上的能力（如浮动工具栏、虚拟键盘、实时参数显示与调整）一律由服务端合成进视频帧并统一接管输入，任何 Moonlight 客户端都能获得一致体验，不依赖客户端改造。
- **回归清晰**：Moonlight 是外部稳定参照，便于直接做 A/B 延迟与顺滑度对照；`SessionTransport` 抽象继续保留，`waydeck-compat-moonlight` 是唯一官方收口的前端。

### 4. 为什么保留 `SessionTransport` 抽象与原生 UDP 传输？
- **架构解耦**：把 `smithay`、Vulkan Compute、`hevc_vulkan`、PipeWire、`uinput` 与协议层通过 `SessionTransport` 隔离，`waydeck-compat-moonlight` 作为第一优先级前端复用同一套宿主核心。
- **客户端无关的宿主核心**：Moonlight 接入时**不引入额外拷贝或降级为软件编码**，仅在调度层按能力位选择固定节拍 `wl_surface.frame`（`vsync_phase_feedback == false`）；原生 UDP 传输仅作为协议预研/实验性通道保留，不是当前产品重点，也不会与任何自研 GUI 客户端绑定。
- **未来扩展留白**：若后续引入 Phase 反馈或 Intra-Refresh 等增强，可继续沿用 `SessionTransport` 能力协商，而不影响 Moonlight 主路径。

---

## 五、进程级高可用：waydeckd + waydeck-core

上文描述的是**单进程内部的模块架构**。为隔离串流卡死/合成器 panic 带来的端口失联风险，服务入口已拆分为常驻监管进程 `waydeckd`：它不参与合成与编码，只负责拉起 `waydeck-core`、检测退出与健康状态、按指数退避重启并转发停机信号。第一阶段保持 `waydeck-core` 内部模块划分不变，后续按 `docs/process-split.md` 的规划逐步拆出管理面与音视频/输入进程。
