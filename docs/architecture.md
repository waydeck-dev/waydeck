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

## 三、四层系统架构

```text
+------------------------------------------+   +----------------------------------+
|  Primary Client (Rust + Ely-GPUI)        |   |  Fallback 3rd-Party Clients      |
|  - VideoToolbox -> gpui::surface()       |   |  - 原版 Moonlight (Win/iOS/TV等)  |
|  - 5段延迟曲线 HUD + VSync 相位反馈       |   |  - 零分发成本，标准画质/输入/音频 |
+--------------------+---------------------+   +----------------+-----------------+
                     | Waydeck Native UDP                     | HTTPS/RTSP/ENet/RTP
                     | (Ch0~Ch3 + PLL + Intra-Refresh)          | (GameStream 兼容子集)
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
|    * Frame Pacer: 原生客户端走 Virtual VSync PLL；第三方回退走宿主固定节拍       |
|  - waydeck-encode: Vulkan Compute (BGRA→NV12/P010) + hevc_vulkan              |
|    * 全程驻留 RX 9070 GRE 显存，async_depth=1, tune=ull, rc_mode=cbr            |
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

### 3. 为什么客户端采用 `Ely-GPUI-Components`？
- **跨平台原生性能与现代桌面 UI 兼顾**：GPUI 底层在 macOS 直连 Metal + `CAMetalDisplayLink`（`gpui-pre-apple`），在 Linux/Windows 走 `wgpu`/DirectX；`Ely-GPUI-Components` 提供了高质量桌面级控件、明暗主题体系与图表原语（可直接绘制实时 5 段延迟波形图、码率监控面板、会话配置表单），且代码架构纯 Rust，未来非常适合交给社区扩展 Linux/Windows 客户端。
- **已验证的视频零拷贝通路**：检查 `gpui-pre` 源码确认其 macOS 渲染管线内置 `gpui::surface(CFRetained<CVPixelBuffer>)`，通过 `CVMetalTextureCache` 直接将双平面 YCbCr `CVPixelBuffer` 绑定至 Metal 渲染管线，零 CPU 拷贝、零额外纹理上传开销。

### 4. 为什么要预留 `SessionTransport` 与 Moonlight 兼容回退？
- **不把鸡蛋放在多端分发的篮子里**：自研协议与 `Ely-GPUI-Components` 客户端始终是**第一优先级**，承担全链路 PLL 锁相与原生体验；但 Windows / iOS / Android / Apple TV 等端短期内不可能全量维护。
- **零成本共享宿主机核心**：把 `smithay`、Vulkan Compute、`hevc_vulkan`、PipeWire、`uinput` 与协议层通过 `SessionTransport` 解耦后，只需挂一个独立的 `waydeck-compat-moonlight` 前端，就能让**原版 Moonlight** 直接复用宿主机原生零拷贝管线——既解决了未覆盖平台“临时/应急可玩”的问题，也能作为客观基准与自研客户端做 A/B 延迟/顺滑度对照。
- **优雅降级边界明确**：第三方客户端接入时，核心管线**不引入额外拷贝或降级为软件编码**，仅在调度层平滑回退（固定节奏 `wl_surface.frame`、禁用 PLL 相位反馈与 5 段遥测、按需启用兼容 IDR/RS-FEC 语义）。
