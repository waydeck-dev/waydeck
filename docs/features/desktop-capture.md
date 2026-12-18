# 桌面串流应用（waydeck-desktop）

> 状态：已在 `feat/desktop-capture` 分支实现并本机验证（2026-12-18）。

## 定位

实现 Sunshine 式的「捕获并串流当前桌面」能力，提供两种使用形态：

1. **内置 `Desktop` 应用（推荐）**：`waydeck-core --mode compositor` 的 Moonlight 应用列表内置一个 `Desktop` 条目（与 `Waydeck Test`、Lutris 等并列）。**已配对的 Moonlight 设备无需重新配对**，刷新应用列表即可看到并启动 `Desktop`；启动后本次会话的帧源切换为 portal + PipeWire 桌面捕获，音频切换为默认输出 monitor 捕获，键鼠经 `/dev/uinput` 注入真实桌面会话，会话结束后自动恢复无头合成器 / 隔离虚拟音频 sink。
2. **独立应用 `waydeck-desktop`**：不启动无头合成器，直接作为独立进程捕获当前桌面（默认端口族 48989 系列、WebUI 48990、配置目录 `~/.config/waydeck-desktop`），适合只想远程桌面、不跑无头游戏会话的场景。

两种形态共用同一套捕获/编码/音频/输入管线，均复用 waydeck 现有的 Moonlight 协议栈、零拷贝 Vulkan/VAAPI 编码管线、PipeWire Opus 音频桥与 WebUI/MCP。

## 架构

```text
当前桌面会话 (niri / KWin)
   │  xdg-desktop-portal ScreenCast (D-Bus)
   │  → OpenPipeWireRemote → PipeWire 屏幕流
   ▼
DesktopCaptureHandle (capture/desktop.rs)
   │  后台线程完成 portal 握手并启动 C 桥 pipewire_video_bridge.c
   │  tick_and_capture() / release_frame()
   ▼
session 主循环（compositor 模式的 Desktop 应用 或 ServerMode::Desktop）
   │  FramePacer 驱动 → encode_dmabuf / encode_shm（现有 Vulkan / VAAPI 编码）
   │  桌面分辨率 → 客户端协商分辨率由 bgra_to_nv12.comp 等比缩放 + 黑边
   ▼
Moonlight 传输（waydeck-compat-moonlight，复用）
   ├── 音频：AudioSourceMode::Monitor，抓默认输出 monitor → Opus
   └── 输入：/dev/uinput 虚拟键盘鼠标 + 绝对指针 + Xbox 360 手柄
```

### 内置 Desktop 应用（compositor 模式）的会话切换

- `LaunchApp("desktop")`：`desktop_app_selected = true`，懒加载创建 `DesktopCaptureHandle`（portal 握手在后台线程）；若当前有通过无头合成器运行的游戏会先停止；帧源切换为桌面捕获，首帧到达前输出测试图。
- 音频：原本常驻的隔离虚拟 sink 在会话开始时被替换为默认输出 monitor 捕获；`SessionEnded` / `StopSession` / `StopApp` 后停止 monitor 并重建持久虚拟 sink。
- 输入：输入泵线程共享原子标志 `desktop_input_active`；桌面会话期间非手柄事件路由到懒创建的 `/dev/uinput` 桌面键鼠（`Waydeck Desktop Keyboard & Mouse`）+ 绝对指针，手柄仍走原 Xbox 360 uinput 设备；会话结束或切换应用时发送 `ResetAll` 防止按键卡住。
- 恢复/重连：`desktop_app_selected` 跨 `SessionEnded` 保持，Moonlight `/resume` 不触发 `LaunchApp` 时仍能继续桌面捕获。
- `StopApp` / 启动其他应用 / `Waydeck Test`：清除选中状态，帧源回到无头合成器。

### 关键实现点

- **Portal 握手**（`crates/waydeck-server/src/capture/desktop.rs`）
  - 使用 `zbus` 阻塞 API 调用 `org.freedesktop.portal.ScreenCast`：`CreateSession` → `SelectSources`（`types=1` 显示器、`cursor_mode=2` 嵌入光标、`persist_mode=2`）→ `Start` → `OpenPipeWireRemote`。
  - `restore_token` 持久化到 `<config-dir>/portal.json`，后续连接静默恢复；令牌失效时自动清除并重新授权一次。
  - 握手在后台线程执行，主循环在首帧到达前输出测试图维持客户端连接。
- **PipeWire 视频桥**（`crates/waydeck-server/csrc/pipewire_video_bridge.c`）
  - 协商 BGRx/BGRA/RGBx/RGBA，优先 DMA-BUF：把 Vulkan 编码设备支持的 DRM modifier 列表（`query_vulkan_drm_modifiers`）提供给 portal 生产者，实现零拷贝导入（实测本机固定为 AMD tiled modifier `0x200000000082305`，2560x1440）。
  - 若生产者不支持 DMA-BUF，则回退 MemFd/MemPtr 并由 CPU 拷贝为 SHM 帧交给现有 `encode_shm`。
  - 单帧持有语义：`acquire` 取出最新帧，编码完成后 `release` 归还 PipeWire buffer；静态桌面不产生新帧时该 tick 不发送视频包。
- **输入**
  - 桌面模式强制启用 `/dev/uinput`：键盘 + 相对鼠标（设备名 `Waydeck Desktop Keyboard & Mouse`，不会被可选的 `99-waydeck-uinput.rules` 隔离规则屏蔽）、绝对指针（`Waydeck Virtual Absolute Pointer`，ABS_X/ABS_Y 0..=65535，对应 Moonlight 远程桌面鼠标模式）、虚拟 Xbox 360 手柄。
- **音频**
  - `AudioSourceMode::Monitor` 通过 `pl_pw_audio_monitor_start` 捕获默认输出设备的 monitor（`stream.capture.sink=true`），Opus 编码后随现有音频通道发送；会话结束即停止。
- **应用列表与生命周期**
  - Moonlight 应用列表只暴露单个 `Desktop` 条目（稳定哈希 ID），启动该条目不会拉起任何进程；会话结束时停止音频 monitor 捕获。
  - 默认端口族基于 `48989`（HTTPS 48984、PIN 48990、Video 48998、Ctrl 48999、Audio 49000、RTSP 49010），WebUI/MCP 默认 `48990`，可与 `waydeck.service`（47989 系列）同时运行。

## 使用

```bash
# 编译
cargo build --release --bin waydeck-desktop

# 在图形会话中运行（首次会弹出合成器的屏幕共享授权框，选择要串流的显示器）
./target/release/waydeck-desktop

# 常用参数
#   --config-dir ~/.config/waydeck-desktop   portal restore_token 与 Moonlight 配对状态目录
#   --moonlight-port 48989                   Moonlight 端口族基准
#   --audio monitor|tone|disabled            默认 monitor（捕获系统正在播放的声音）
#   --codec hevc|av1|h264  --bitrate-kbps 20000  --fps 60
#   --resolution-preset native|1080p|860p|720p
#   --no-web-ui / --no-mcp / --no-mdns / --no-uinput-gamepad
```

systemd 用户服务模板见 `packaging/systemd/waydeck-desktop.service`。服务需要运行在图形用户会话中，以便获得 `WAYLAND_DISPLAY`、会话 D-Bus、PipeWire 与 `/dev/uinput` 访问权限。

## 验证结果（本机，2026-12-18）

- 环境：Arch Linux，niri（Wayland）+ `xdg-desktop-portal` ScreenCast，AMD RX 9070 GRE（RADV GFX1201）。
- `desktop_capture_acquires_and_encodes_a_frame` 手动测试：捕获 2560x1440 BGRx DMA-BUF（modifier `0x200000000082305`），编码为 HEVC 关键帧，解码回放确认画面、颜色与嵌入光标正确。
- 真实 Moonlight 客户端（`moonlight` CLI，720p@60 / 8 Mbps）：配对、应用列表显示 `Desktop`、串流 12 秒以上，服务端遥测稳定 60.0 FPS，客户端统计 0% 丢帧，主机处理延迟约 1.4 ms；音频 monitor 捕获正常启动/停止，输入事件（相对鼠标、手柄状态）正常注入。
- 内置 Desktop 应用验证：在 `--mode compositor` 实例（47989）中，Moonlight 应用列表返回 `Waydeck Test / Desktop / Lutris / Steam Big Picture / KDE Plasma Desktop`；启动 `Desktop` 后 portal 捕获激活、虚拟 sink 自动切换为输出 monitor、桌面键鼠 uinput 设备懒创建，串流 60.01 FPS / 0% 丢帧 / 主机延迟 1.2 ms；会话结束恢复 `waydeck-sink`。
- 手动测试命令：

```bash
WAYDECK_DESKTOP_TEST_CONFIG=/tmp/waydeck-desktop-test \
  cargo test -p waydeck-server --test desktop_capture -- --ignored --nocapture
```

## 已知限制

- 仅支持 SDR（8-bit BGRx/BGRA/RGBx/RGBA → NV12）；HDR 桌面捕获尚未实现。
- 相比无头合成器模式多一层「宿主机合成器合成 → ScreenCast 导出」的延迟，游戏场景优先使用无头模式。
- 首次连接需在宿主机本地确认屏幕共享授权；`restore_token` 的持久化能力取决于 portal 后端。
- 桌面分辨率/显示器热插拔会触发 PipeWire 重协商，目前由 C 桥更新格式并沿用现有编码器目标尺寸（未自动重建编码器）。
- 输入注入会与宿主机真实键鼠并存，主机同时操作时会互相影响。
