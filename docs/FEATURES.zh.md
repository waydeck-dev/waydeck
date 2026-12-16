# Waydeck 详细特性说明

本文档详细汇总 **waydeck**（`v0.2.0`）当前已实现的全部核心功能与技术特性。

---

## 1. 无头 Wayland 与 XWayland 合成器

- **无需物理显示器**：基于 Smithay 实现无头 Wayland 合成器（`waydeck-server --mode compositor`），无需连接物理屏幕或显卡欺骗器，完全不干扰宿主机本地桌面。
- **原生分辨率与刷新率适配**：自动按 Moonlight 客户端请求的分辨率与刷新率创建虚拟输出（`wl_output`），也支持在 WebUI「调优」页选择预设分辨率策略。
- **画面比例适配与焦点管理**：自动处理窗口缩放与等比居中适配（Aspect-Fit），并在 Wayland 与 XWayland 应用间维持准确的键盘与指针焦点。
- **零拷贝 DMA-BUF 与显式同步**：实现 `zwp_linux_dmabuf_v1` 与 `wp_linux_drm_syncobj_v1`，游戏渲染帧直接通过显存句柄进入编码管线，全程零 CPU 回读。
- **软件光标自动隐藏**：空闲或无指针活动时自动隐藏光标，完整遵循 `CursorImageStatus::Hidden`、Wine/SDL/XWayland 透明光标、`zwp_pointer_constraints_v1`（指针锁定）及 `zwp_relative_pointer_manager_v1`（相对指针）。

## 2. 端到端 HDR10 与 Wayland 色彩管理

- **Wayland `wp_color_manager_v1` 协议**：完整实现 `wp_color_manager_v1`、`wp_color_management_output_v1`、`wp_color_management_surface_v1` 与 `wp_color_management_surface_feedback_v1`，按会话动态通告 SDR / HDR10 能力。
- **多色彩空间 Surface 支持**：支持 `Sdr`（sRGB / BT.709）、`Hdr10Pq`（BT.2020 + SMPTE ST.2084 PQ）、`ScRgbLinear`（Windows/Wine/Proton scRGB `Abgr16161616f` / `Xbgr16161616f`）以及 `HdrHlg`（BT.2020 + HLG）。
- **10-bit P010 硬件编码管线**：通过 Vulkan Compute Shader（`bgra_to_nv12.comp`）与 Vulkan / VAAPI C 桥接层，将 8-bit（BGRA/RGBA）、10-bit（2101010）及 FP16 scRGB 画面直接在 GPU 上转换为 NV12 或 10-bit P010（BT.2020 / PQ）。
- **实时 HDR10 元数据信令**：提取母版显示色域（Primaries）、白点、亮度、MaxCLL 与 MaxFALL，写入编码码流并通过 Moonlight `PTYPE_HDR_INFO`（`0x010e`）ENet 控制包实时通知客户端切换 HDR 状态。

## 3. 零拷贝 GPU 视频编码与弱网优化

- **Vulkan 与 VAAPI 双后端**：优先使用 Vulkan Compute + FFmpeg `hevc_vulkan` / `h264_vulkan` 硬件编码，并提供 VAAPI 回退路径。
- **码控策略与自适应码率（ABR）**：支持多种码控策略、自适应 VBV 缓冲以及基于网络状态的实时硬件码率调节。
- **广域网（WAN）高延迟优化**：包含 `SO_SNDBUF` 发送缓冲上限控制、IDR 关键帧风暴冷却保护，以及基于 `reed-solomon-erasure` 的 UDP 前向纠错（FEC）。
- **硬件探测与基准测试工具**：提供 `waydeck-server probe-gpu`（检测 Vulkan 编码扩展、DRM 节点与 `/dev/uinput`）及 `waydeck-server benchmark`（实测零拷贝计算与编码吞吐/延迟）。

## 4. Moonlight / GameStream 协议兼容

- **完整协议栈**：内置 HTTP（`47989`）、HTTPS（`47984`）、RTSP（`48010`）、ENet 控制通道（`47999`）、RTP 视频（`47998`）、音频（`48000`）及 mDNS（`_nvstream._tcp`）局域网发现。
- **全平台 Moonlight 客户端**：原生兼容 macOS、Windows、Linux、iOS、iPadOS、Android 及 TV 端 Moonlight。
- **自定义封面与系统图标生成**：通过 `rsvg-convert` 自动合成带系统应用 Logo（Steam、Lutris、KDE 等）的封面图，支持自定义封面与描述，并将封面哈希融入 App ID 以自动刷新 Moonlight 客户端缓存。

## 5. 音频隔离、外设输入与主机手柄安全

- **独立 PipeWire 虚拟音频**：为串流会话创建专属 PipeWire 虚拟 Sink（`waydeck-sink`）并以 Opus 编码传输，游戏声音与宿主机本地扬声器完全隔离。
- **虚拟 Xbox 360 手柄与震动回传**：通过 `/dev/uinput` 创建标准 Xbox 360 手柄（`045e:028e`），支持 `FF_RUMBLE` 力反馈实时回传至客户端。
- **宿主机物理手柄隔离**：通过 `bubblewrap`（`bwrap`）在启动会话内屏蔽宿主机 `event*`、`js*`、`hidraw*`、`/dev/bus/usb/*` 及对应 ALSA 节点，防止远程游玩时误触或震动本地手柄。
- **原生 `wl_seat` 键鼠注入**：在 `--mode compositor` 下直接向 Smithay `wl_seat` 注入键鼠输入，无需额外配置 udev 规则（仅显式启用 `--uinput-kbm` 时才需要）。

## 6. 内置 Web 管理后台、应用目录与插件体系

- **单文件 Vue 3 控制台**：静态编译内嵌于 `waydeck-server`（默认地址 `http://127.0.0.1:47990/`），提供 **概览（Overview）**、**配对（Pairing）**、**调优（Tuning）**、**应用（Apps）** 与 **插件（Plugins）** 五大标签页。
- **应用配置热更新**：通过 `~/.config/waydeck/apps.toml` 管理 Steam Big Picture、Lutris、单款游戏或完整桌面会话，修改后无需重启即可热加载。
- **插件发现与在线仓库**：支持在 WebUI 中浏览、安装、卸载及启动桌面/环境插件，亦可通过 `waydeck-server list-plugins` 查看状态。
