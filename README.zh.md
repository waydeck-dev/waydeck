<div align="center">
  <h1 align="center">waydeck</h1>
  <p align="center"><strong>搭建你自己的云游戏平台。</strong></p>
  <p align="center">基于 Wayland 协议的游戏串流服务端 —— 无需显示器，适配任意设备原生分辨率与刷新率，兼容 Moonlight 客户端</p>
  <p align="center"><a href="README.md">English</a> | 中文</p>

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
      <img src="./docs/images/demo-iphone.jpg" height="220" alt="iPhone 全屏串流游戏画面">
      <br><sub>iPhone — 原生比例全屏游戏串流实拍</sub>
    </td>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-macbook.jpg" height="220" alt="MacBook Air 原生分辨率串流 Arch Linux KDE Plasma 桌面">
      <br><sub>MacBook Air — 原生分辨率 Linux 桌面与游戏会话</sub>
    </td>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-iphone-osd-desktop.png" height="220" alt="iPhone 串流桌面会话并显示浮动控制条">
      <br><sub>iPhone — 串流中的桌面会话与浮动控制条</sub>
    </td>
  </tr>
  <tr>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-iphone-steam-gamepad.jpg" height="220" alt="iPhone 连接手柄，串流画面中显示 Steam 游戏库">
      <br><sub>iPhone + 手柄 — 串流会话中的 Steam 游戏库</sub>
    </td>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-iphone-cyberpunk-gamepad.jpg" height="220" alt="iPhone 连接手柄，通过 Moonlight 全屏运行赛博朋克 2077">
      <br><sub>iPhone + 手柄 — 通过 Moonlight 全屏运行《赛博朋克 2077》</sub>
    </td>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-osd-control-panel.jpg" height="220" alt="游戏中显示 Waydeck 串流控制侧栏，可实时调节串流参数">
      <br><sub>OSD 控制 — 游戏中通过独立侧栏实时调节串流参数，并可开启屏幕顶部精简信息浮窗</sub>
    </td>
  </tr>
</table>

**waydeck** 是一款面向 Linux 宿主机的游戏串流服务端，专注优化游戏场景。名称融合 `droiddeck` 与 `waydroid`，意为基于 Wayland 协议的掌机/客厅游戏串流服务端，让你在手机、平板、笔记本和电视上随时随地流畅开玩。

**联系我们**：QQ 交流群 `945039348` · [GitHub Issues](https://github.com/waydeck-dev/waydeck/issues)

## 核心特性

- **无需显示器** — 基于 Smithay 的无头 Wayland + XWayland 合成器，支持零拷贝 DMA-BUF（`linux-dmabuf-v1` / `linux-drm-syncobj-v1`），完全隔离且不干扰宿主机桌面。
- **端到端 HDR10 与色彩管理** — 完整实现 Wayland `wp_color_manager_v1`（SDR、HDR10 PQ、Windows scRGB、HLG），配合 10-bit P010 GPU 硬编与实时 Moonlight HDR 元数据信令。
- **自适应分辨率与弱网优化** — 自动适配任意设备原生分辨率与刷新率（或调优预设），支持 Vulkan / VAAPI 硬件编码、自适应码率（ABR）与 WAN 抗抖动保护。
- **以 Moonlight 为第一优先级客户端** — 开箱即用支持 macOS、Windows、Linux、iOS、Android 与电视端原版 Moonlight，支持自定义封面与系统图标生成；串流内增强（如浮动工具栏）由服务端合成进画面，客户端无关。
- **音频与外设隔离** — 独立 PipeWire + Opus 虚拟音频、支持 `FF_RUMBLE` 震动的虚拟 Xbox 360 手柄、`bwrap` 宿主机手柄隔离以及软件光标自动隐藏。
- **内置 WebUI 与插件体系** — 内嵌 Vue 3 管理后台（`http://127.0.0.1:47990/`），支持 PIN 配对、参数调优、应用热加载与插件在线安装管理。
- **串流画面内浮动工具栏** — 服务端合成的浮动按钮（可拖动、贴边半隐藏半透明、点击显现），提供串流策略/分辨率实时调整、实时码率/分辨率/刷新率/延迟/网络质量显示、虚拟键盘，以及可在工具栏内开关的顶部居中精简信息浮窗；点击其他区域即收回，客户端无关。Moonlight 客户端申请的码率按视频 + FEC + 音频总预算处理，实际输出不会突破客户端上限。
- **桌面串流（内置 Desktop 应用 / waydeck-desktop）** — Sunshine 式桌面捕获：无头合成器主机的 Moonlight 应用列表内置 `Desktop` 条目（已配对设备无需重新配对，启动即切换为当前桌面画面、系统音频 monitor 与 `/dev/uinput` 输入注入），同时提供独立 `waydeck-desktop` 应用（见 `docs/features/desktop-capture.md`）。
- **监管进程与保活自愈** — `waydeckd` 作为服务入口拉起并监控 `waydeck-core`，提供指数退避重启与可选 HTTP 卡死检测，避免串流进程退出后整个串流端口长期失联（见 `docs/process-split.md`）。
- **内置 MCP 服务与独立 Wayland 应用调试** — 原生提供 Streamable HTTP（`http://127.0.0.1:47990/mcp`）与 Stdio（`waydeck-core mcp`）双模式 MCP 接口，支持 AI Agent 实时调整串流参数、管理应用与插件，并通过独立隔离的 Wayland 会话测试应用能否正常启动（采集窗口/帧提交、日志、截图及交互输入）。

完整特性与技术细节请参阅 **[docs/FEATURES.zh.md](docs/FEATURES.zh.md)**。

## 快速上手

### 1. 编译并启动服务端

```bash
cargo build --release --bin waydeckd --bin waydeck-core --bin waydeck-probe
./target/release/waydeckd run --mode compositor
```

### 2. Moonlight 配对

1. 在手机、平板、电脑或电视上打开 **Moonlight**，找到宿主机并点击配对；
2. 通过以下任意一种方式输入 Moonlight 显示的 4 位 PIN 码：
   - **网页界面**：访问 `http://127.0.0.1:47990/`
   - **命令行**：`waydeck-core moonlight-pin <PIN>`
3. 选择应用或桌面会话即可开始游玩。

## 支持客户端

| 平台 | 客户端 |
| --- | --- |
| macOS / Windows / Linux | Moonlight |
| iOS / iPadOS | Moonlight |
| Android 手机 / 平板 / 电视 | Moonlight |

## 仓库结构

```text
waydeck/
├── crates/
│   ├── waydeckd/                 # 监管守护进程（服务入口与保活）
│   ├── waydeck-desktop/          # 独立桌面串流应用（捕获当前桌面 → Moonlight）
│   ├── waydeck-server/           # waydeck-core：Wayland 串流核心与内置管理界面
│   ├── waydeck-compat-moonlight/ # Moonlight / GameStream 兼容层
│   ├── waydeck-proto/            # 传输协议与封包
│   └── waydeck-sync/             # 时钟同步与帧节拍控制
├── webui/                        # 网页管理后台源码
├── deploy/                       # 启动脚本、应用配置示例与 udev 规则
└── docs/                         # 效果展示图与设计文档
```

## 致谢

waydeck 的设计与实现得益于以下开源项目与核心组件：

- **[Wolf](https://github.com/games-on-whales/wolf)**（MIT）— 为无显示器 Wayland 串流架构、虚拟 seat 管理与会话隔离提供了重要设计启发。
- **[Sunshine](https://github.com/LizardByte/Sunshine)**（GPL-3.0）— 为 Moonlight / GameStream 配对流程、RTSP、ENet 控制通道及音视频兼容提供了协议参考。
- **[Moonlight](https://github.com/moonlight-stream)** — 优秀的开源客户端生态与协议文档。
- **核心 Rust 与原生依赖库**：
  - **[Smithay](https://github.com/Smithay/smithay)**（MIT）— 驱动无头 Wayland 合成器与 XWayland 的核心 Rust 合成器框架。
  - **[ash](https://github.com/ash-rs/ash)**（MIT OR Apache-2.0）— 用于零拷贝 GPU 计算与视频编码的 Vulkan 绑定。
  - **[evdev](https://github.com/emberian/evdev)**（Apache-2.0 OR MIT）— 驱动 `/dev/uinput` 虚拟 Xbox 360 手柄与 `FF_RUMBLE` 力反馈回传。
  - **[rusty_enet](https://github.com/jakobhellermann/rusty_enet)**（MIT）— 纯 Rust ENet 实现，用于 Moonlight 控制与输入通道。
  - **[reed-solomon-erasure](https://github.com/rust-rse/reed-solomon-erasure)**（MIT）— 视频 UDP 分片的前向纠错（FEC）。
  - **[calloop](https://github.com/Smithay/calloop)**、**[wayland-rs](https://github.com/Smithay/wayland-rs)**、**[openssl](https://github.com/sfackler/rust-openssl)**、**[tracing](https://github.com/tokio-rs/tracing)**、**[clap](https://github.com/clap-rs/clap)**、**[serde](https://github.com/serde-rs/serde)**。
  - 动态链接的系统库：**[FFmpeg](https://ffmpeg.org/)**（`libavcodec`、`libavutil`）、**[PipeWire](https://pipewire.org/)**、**[Opus](https://opus-codec.org/)**、**[libva](https://github.com/intel/libva)**、**[libdrm](https://gitlab.freedesktop.org/mesa/drm)**。
  - 管理界面：**[Vue 3](https://vuejs.org/)** 与 **[Vite](https://vite.dev/)**。

## License

waydeck 采用 `MIT OR Apache-2.0` 双协议开源。

本项目全部直接与传递 Rust 依赖均采用宽松许可证并与 `MIT OR Apache-2.0` 兼容（`MIT`、`Apache-2.0`、`BSD-3-Clause` 以及三选一许可 `MIT OR Apache-2.0 OR LGPL-2.1-or-later`）。原生 C 库（FFmpeg、PipeWire、Opus、libva、libdrm）均通过动态链接使用宿主机系统库。Wolf 与 Sunshine 仅作为架构设计与协议参考致谢，本仓库不包含复制自 Sunshine 的 GPL 源码。
