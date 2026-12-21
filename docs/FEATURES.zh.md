# Waydeck 详细特性说明

本文档详细汇总 **waydeck**（`v0.3.0`）当前已实现的全部核心功能与技术特性。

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
- **单 GPU 管线约束**：整个串流 pipeline 只选择一张显卡——合成器、`linux-dmabuf` feedback / Explicit Sync、XWayland `DRI_PRIME`、桌面捕获、DMA-BUF 格式协商、Vulkan Compute 与硬件编码器全部使用同一张 GPU 的 DRM render node 与 Vulkan 物理设备索引，禁止跨显卡拷贝；只具备 DRM 或 Vulkan 一半能力的设备不能进入管线，跨卡组合在启动、WebUI 保存与 MCP 调试配置阶段都会被拒绝。
- **GPU 抽象与多厂商适配（`waydeck-gpu`）**：统一枚举 DRM render node、Vulkan 物理设备与 PCI 信息，识别 AMD / NVIDIA / Intel 显卡；按厂商适配器探测编码后端（Vulkan Video `VK_KHR_video_encode_*`、VAAPI libva 编码 profile/entrypoint、DMA-BUF 零拷贝与 Intra Refresh 特性）及 H.264 / HEVC / AV1 编码协议矩阵。当前已实现 Vulkan Video 与 VAAPI，NVENC / QSV 仅保留适配器与接口占位（选择时显式提示未实现）。
- **WebUI「GPU 与编码器」配置页**：在管理后台查看当前生效的 GPU/后端与每张显卡的协议能力，选择「自动」或显式显卡与编码后端，保存到 `~/.config/waydeck/gpu.toml`（重启 `waydeck-core` 后生效）；命令行 `--gpu` / `--drm-device` / `--vulkan-device` / `--encoder` 可覆盖配置，`/api/status` 同步返回 `active_gpu`；WebUI 会标明单 GPU 管线约束并禁用缺少 DRM 或 Vulkan 能力的设备。
- **码控策略与自适应码率（ABR）**：支持多种码控策略、自适应 VBV 缓冲以及基于网络状态的实时硬件码率调节。
- **广域网（WAN）高延迟优化**：包含 `SO_SNDBUF` 发送缓冲上限控制、IDR 关键帧风暴冷却保护，以及基于 `reed-solomon-erasure` 的 UDP 前向纠错（FEC）。
- **硬件探测与基准测试工具**：提供 `waydeck-core probe-gpu`（检测 DRM 节点、Vulkan/VAAPI 编码能力与 `/dev/uinput`）及 `waydeck-core benchmark`（实测零拷贝计算与编码吞吐/延迟，支持 `--gpu` / `--encoder` 选择设备与后端）。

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

## 7. 内置 MCP 服务与独立 Wayland 应用启动调试

- **双传输协议支持**：
  - **Streamable HTTP**（`http://127.0.0.1:47990/mcp`）：随 `waydeck-server run` 同端口内置提供，支持可选 Bearer Token 鉴权（`--mcp-token` / `WAYDECK_MCP_TOKEN`）或通过 `--no-mcp` 关闭。
  - **Stdio 模式**（`waydeck-server mcp`）：自动检测并代理到正在运行的 `waydeck-server run` 实现实时串流调优与 Moonlight 列表热更新；未运行常驻服务端时自动回退至本地独立模式（`--standalone`）。
- **串流参数实时配置与控制**：提供 `get_server_status`、`get_stream_config`、`set_stream_config`（码率、码率上限、码控策略、等比分辨率档位、发包平滑、FEC、默认分辨率/帧率、固定帧节拍）与 `control_stream`（强制 IDR、终止会话）。
- **应用与插件全生命周期管理**：覆盖应用的增删改查、启停与日志查看（`list_apps`、`get_app`、`upsert_app`、`delete_app`、`launch_app`、`stop_app`、`get_app_logs`），以及插件的查询、在线安装、本地创建、配置修改、卸载与热重载（`list_plugins`、`list_plugin_registry`、`install_plugin`、`create_plugin`、`configure_plugin`、`uninstall_plugin`、`reload_plugins`）。
- **独立 Wayland 会话启动调试**：
  - **`test_app_launch`**：在不干扰宿主机桌面与线上串流的前提下，拉起全新独立的临时无头 Wayland（+ 可选 XWayland）合成器，复用 Waydeck 生产级隔离规则启动目标应用/插件，自动采集 Wayland/X11 窗口映射、DMA-BUF/SHM 帧提交计数、首帧耗时、stdout/stderr 日志、可选 PNG 截图（内嵌 MCP 图像与落盘路径）、健康判定与排障建议，测试完成后自动清理进程组与 socket。
  - **交互式调试会话**：提供 `start_debug_session`、`inspect_debug_session`、`send_debug_input`（向独立虚拟 seat 注入按键、文本输入、鼠标移动/点击/滚轮）与 `stop_debug_session`，支持空闲 TTL 自动回收。

## 8. 串流画面内浮动工具栏（服务端 OSD）

- **客户端无关的串流内 UI**：浮动按钮、参数菜单与虚拟键盘全部由服务端合成进视频帧（Vulkan Compute 在色彩转换着色器中叠加 RGBA 覆盖纹理），并通过同一输入通道交互；任何 Moonlight 客户端无需改造即可使用。依赖 Vulkan 编码后端（`--encoder vaapi` 回退路径不叠加 OSD）。
- **浮动按钮**：默认停靠屏幕右边缘并隐藏 50%、半透明；可自由拖动，松手时靠近任一边缘即吸附回半隐藏形态，点击后完整显现并打开菜单。
- **串流参数实时调整**：串流策略（画质优先 / 均衡 / 流畅优先）与分辨率预设（原生 / 1080p / 860p / 720p），与 WebUI / MCP 共用同一热更新路径，切换立即生效。
- **实时参数显示**：实时码率（实测总输出 / 客户端申请上限）、编码分辨率、刷新率（目标 + 实测 FPS）、宿主管线延迟与网络质量分级，约 4Hz 刷新。
- **顶部精简信息浮窗**：主菜单内提供「顶部精简信息」开关按钮；开启后在屏幕最上方居中用小字显示码率、延迟、帧率与网络状况，仅展示不拦截输入，关闭后立即消失；主菜单展开期间自动让位给侧栏。
- **虚拟键盘**：QWERTY 软键盘（含 Esc / Tab / Shift / Backspace / Enter / Space 与上档符号），点击即向当前焦点窗口注入 evdev 按键。
- **统一收起规则**：主菜单或虚拟键盘打开时，点击任何其他区域立即收回，且该次点击不穿透给游戏。
- **相对指针锁定场景**：游戏锁定指针时 OSD 仍维护独立虚拟指针，悬停到按钮上临时显示软件光标并由 OSD 接管点击。
- **按原生分辨率等比缩放**：主菜单为贴边全高侧栏（宽 = 协商原生宽度的 2/5），虚拟键盘宽 = 屏幕宽的 90%；文字、控件、间距与描边按统一因子等比放大，极高宽比下按高度夹紧防溢出。
- **码率预算与低码率清晰度**：不再因展开 OSD 而抬高码率；Moonlight 客户端申请的 `configuredBitrateKbps` 作为视频 + FEC + 音频 + 协议开销的总预算，视频编码目标按逐帧数据/校验包数量换算并保证实际输出不超过申请值；UI 采用粗体字形、不透明实色底与加粗高对比描边，抵消低码率量化。
- **白绿配色与 HDR 舒适亮度**：柔和浅白绿不透明底、深墨绿文字与叶绿色高亮；HDR10 PQ 输出对 UI 显示码值做线性缩放至 203-nit 上限（与软件光标一致），保留对比度且避免满码值白板在 HDR 游戏高光旁眩光。
- **可关闭**：启动参数 `--no-osd`。
