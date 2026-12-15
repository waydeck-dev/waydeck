# Phase 0 硬件与工具链实测基线（2026-12-15）

本文件记录项目立项前在真实目标设备上执行命令得到的实测结果，用作后续工程选型的客观依据。

---

## 一、宿主机：`archlinux`

### 1. 系统与 GPU 拓扑
- **内核**：`Linux archlinux 7.3.8-1-cachyos #1 SMP PREEMPT_DYNAMIC x86_64`
- **独显（主渲染与编码目标）**：`AMD Radeon RX 9070 GRE (RADV GFX1201)`，`/dev/dri/renderD129`，驱动 `Mesa 26.3.2-arch3.2`，Vulkan `1.4.363`
- **核显**：`Intel(R) Graphics (ARL)`（`xe` 驱动，`/dev/dri/renderD128`）
- **关键 Vulkan 扩展（RX 9070 GRE 已实测支持）**：
  - `VK_EXT_external_memory_dma_buf`
  - `VK_KHR_video_encode_queue`
  - `VK_KHR_video_encode_h264`、`VK_KHR_video_encode_h265`、`VK_KHR_video_encode_av1`
  - `VK_KHR_video_encode_intra_refresh`
  - `VK_KHR_video_encode_quantization_map`
- **系统开发库（已就绪）**：
  - `rustc 1.100.1`、`cargo`、`clang++`、`cmake`、`ninja`
  - `ffmpeg n9.1`（`libavutil 61.19.100`，启用 `--enable-vulkan --enable-libdrm --enable-amf --enable-libopus`）
  - `libdrm 2.4.134`、`libva 1.24.0`、`vulkan 1.4.363`、`wayland-server 1.26.0`、`libpipewire-0.3 1.6.12`、`opus 1.6.1`

### 2. RX 9070 GRE 编码吞吐实测（`2560×1664 @ 120fps` 输入源，`80 Mbps` 码率，`B-frames=0`，300 帧）

采用 GPU 侧 `scale_vulkan` / `scale_vaapi` 缩放至 `2560×1664` 以排除 CPU 像素搬运干扰，实测结果如下：

| 后端与编码器 | 格式 / 参数 | 300 帧耗时 | 实测速度 | 换算单帧耗时 |
| --- | --- | --- | --- | --- |
| `hevc_vaapi` (`renderD129`) | `nv12`, `CBR 80M`, `bf=0` | `0.69s` | `3.61x` (~435 FPS) | ~2.30 ms |
| `hevc_vaapi` (`renderD129`) | `p010`, `CBR 80M`, `bf=0` | `0.62s` | `4.00x` (~484 FPS) | ~2.07 ms |
| `hevc_vaapi` (`renderD129`) | `p010`, `async_depth=1, CBR 80M` | `0.65s` | `3.79x` (~461 FPS) | ~2.17 ms |
| `hevc_vulkan` (`vk:0`) | `nv12`, `80M, bf=0` | `0.59s` | `4.21x` (~508 FPS) | ~1.97 ms |
| `hevc_vulkan` (`vk:0`) | `nv12`, `async_depth=1, tune=ull, usage=stream, rc_mode=cbr` | `0.60s` | `4.13x` (~500 FPS) | ~2.00 ms |
| `hevc_vulkan` (`vk:0`) | `p010`, `main10, async_depth=1, tune=ull, usage=stream, content=rendered, rc_mode=cbr` | `0.77s` | `3.22x` (~389 FPS) | ~2.57 ms |
| `h264_vaapi` (`renderD129`) | `nv12`, `CBR 80M, bf=0` | `0.84s` | `2.95x` (~354 FPS) | ~2.80 ms |
| `av1_vaapi` (`renderD129`) | `nv12`, `CBR 80M, bf=0` | `1.59s` | `1.57x` (~189 FPS) | ~5.30 ms |
| `av1_vulkan` (`vk:0`) | `nv12`, `80M, bf=0` | `1.53s` | `1.63x` (~195 FPS) | ~5.10 ms |

> **关键结论**：此前 Wolf 中观察到的“RX 9070 GRE VAAPI 26 FPS 瓶颈”源于容器旧版 Mesa / GStreamer 管线问题，宿主机原生驱动下 RX 9070 GRE 的 HEVC 同步单帧编码仅需 **~2.0 ms**，完全满足高刷低延迟同卡零拷贝要求。

---

## 二、客户端：`MacBookAir.local`

- **系统与硬件**：`macOS 27.2.1` (`BuildVersion 26B131`)，`arm64`（Apple M4，16GB）
- **内置显示器**：`Built-in Retina Display`
  - 物理分辨率：`2560 × 1664`
  - 当前 AppKit 逻辑视图尺寸：`(1470.0, 956.0)`，缩放因子 `2.0`，`maxFPS: 60`
- **本地工具链**：`/usr/bin/clang++`、`/usr/bin/swiftc`、`/usr/bin/xcodebuild`、`rustc 1.90.0`（编译最新 `Ely-GPUI-Components` 前需升级至 `1.100+`）

---

## 三、GPUI Surface 渲染契约（基于本地 `gpui-pre 0.3.12` 源码验证）

- `gpui::surface(CFRetained<CVPixelBuffer>)` 底层通过 `CVMetalTextureCache` 直接采样渲染双平面 `CVPixelBuffer`。
- 当前 `gpui-pre-apple` 的 `draw_surfaces` 校验像素格式为 `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`（`420f`），`surface_fragment` 着色器内置 **BT.601 Full-Range** 转换矩阵。
- Milestone 1 拉取 `gpui-pre =0.3.16` 后应第一时间复核对应版本 `draw_surfaces` 与 `shaders.metal` 是否保持一致（或已扩展 10-bit / BT.709）。
