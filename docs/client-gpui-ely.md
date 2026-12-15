# GPUI + Ely 客户端设计与零拷贝渲染路径

## 一、依赖版本与构建约束（已对照上游仓库核实）

客户端 UI 与应用壳基于 **`Ely-GPUI-Components` (`v0.2.0` 主线)** 构建。对照上游 `Cargo.toml` 与 `README.md` 的最新依赖声明，使用如下统一固定方式：

```toml
[dependencies]
ely-gpui-component = { git = "https://github.com/ELY-Open-Source/Ely-GPUI-Components" }
gpui = { package = "gpui-pre", version = "=0.3.16" }
gpui_platform = { package = "gpui-pre-platform", version = "=0.3.16", features = ["font-kit"] } # Linux 端额外启用 "wayland", "x11"

[patch.crates-io]
gpui-pre = { git = "https://github.com/ELY-Open-Source/ely-gpui-pre.git", rev = "574a5d65c2af810fa252034a404efd0c366e7c22" }
gpui-pre-windows = { git = "https://github.com/ELY-Open-Source/ely-gpui-pre.git", rev = "574a5d65c2af810fa252034a404efd0c366e7c22" }
gpui-pre-macos = { git = "https://github.com/ELY-Open-Source/ely-gpui-pre.git", rev = "574a5d65c2af810fa252034a404efd0c366e7c22" }
gpui-pre-linux = { git = "https://github.com/ELY-Open-Source/ely-gpui-pre.git", rev = "574a5d65c2af810fa252034a404efd0c366e7c22" }
gpui-pre-d3d11 = { git = "https://github.com/ELY-Open-Source/ely-gpui-pre.git", rev = "574a5d65c2af810fa252034a404efd0c366e7c22" }
```

> [!IMPORTANT]
> `Ely-GPUI-Components` 当前 `rust-version = "1.100"`。宿主机 `archlinux` 已是 `rustc 1.100.1`，而实测 `MacBookAir.local` 当前为 `rustc 1.90.0`，在 macOS 端进入 Milestone 1 编译前需先执行 `rustup update`。

---

## 二、为什么选择 GPUI 也能做到零拷贝低延迟视频渲染？

通过直接检查本地缓存的 `gpui-pre` 与 `gpui-pre-apple` 渲染源码，确认了关键能力与约束：

### 1. macOS 已原生内建零拷贝视频通路
- `gpui-pre` 提供了 `gpui::surface(CFRetained<CVPixelBuffer>)` 元素与 `window.paint_surface(bounds, image_buffer)`。
- 在底层 `gpui-pre-apple` Metal 渲染器中：
  - 窗口刷新由 macOS 14+ 原生 **`CAMetalDisplayLink`（`MetalFrameSource`）** 驱动；
  - `draw_surfaces` 通过 `CVMetalTextureCache::create_texture_from_image` 将 `CVPixelBuffer` 的 Plane 0（`R8Unorm` Y 分量）和 Plane 1（`RG8Unorm` CbCr 分量）**零拷贝直接映射为 Metal 纹理**，在 Fragment Shader（`surface_fragment`）中一次性完成 YCbCr→RGB 采样绘制。

### 2. 必须对齐的颜色格式契约（关键实测发现）
在 `gpui-pre-apple`（`0.3.12` 已确认，`0.3.16` 需在 Milestone 1 拉取时复核）中，`draw_surfaces` 对像素格式做了严格校验，且 `surface_fragment` 使用 **BT.601 Full-Range** 转换矩阵：
- `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`（即 NV12 Full-Range，`420f`）。

**对应工程策略**：
- **Phase 1（零 Fork 快速打通）**：服务端 RX 9070 GRE Vulkan Compute Shader（`BGRA → NV12`）直接按 **BT.601 Full-Range** 系数输出 `NV12`，HEVC 码流标注 `color_range = pc / bt470bg`；macOS `VideoToolbox`（`VTDecompressionSession`）指定解码输出 `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` `CVPixelBuffer`，**直接送进 `gpui::surface()` 零拷贝渲染**，无需维护 GPUI 分支即可跑出最低延迟。
- **Phase 2（进阶扩展）**：如需解锁 **10-bit P010 HDR（BT.709 / BT.2020）** 或在 **Linux / Windows（`gpui-pre-wgpu`）** 实现同等 `Surface` 零拷贝渲染，可向 `ely-gpui-pre` 补齐 `R16Unorm`/`RG16Unorm` 采样与 wgpu external texture/NV12 shader（并可回馈上游社区）。

---

## 三、Client 内部线程与 GPUI 视图联动模型

遵循 GPUI 线程安全模型与 `Ely` 主题规范，严格隔离高频媒体线程与 UI 线程：

```text
[UDP Recv Thread] ──(帧就绪)──▶ [VideoToolbox Async Decode Callback]
                                         │
                             (无锁最新帧槽位 ArcSwap / AtomicSlot)
                                         ▼
[CAMetalDisplayLink -> GPUI Window::render()]
   ├── 1. 从 AtomicSlot 取出最新 CVPixelBuffer，渲染 gpui::surface()
   ├── 2. 叠层绘制 Ely 风格半透明控制栏 / 5段延迟曲线 HUD (按热键开关)
   ├── 3. 调用 window.request_animation_frame() 维持 VSync 连续驱动
   └── 4. 将本次呈递时间戳与 margin 回投给网络发送线程触发 PLL 反馈
```

- **绝不在 UI 主线程阻塞收包或等解码**：所有 UDP I/O、FEC 恢复、Opus 音频播放（`cpal` / CoreAudio）均运行在独立 Rust 高优先级线程。
- **仅重绘不抖动布局**：串流视图全屏占满 `CAMetalLayer`；遥测 HUD 通过独立采样降频（例如 `10~15Hz` 更新数字文本，`60Hz` 保持视频帧零拷贝直出），避免 Text Layout 拖慢主线程渲染预算。

---

## 四、客户端输入与 UI 界面规划

### 1. 输入采集（macOS 原生）
- **鼠标相对模式**：进入游戏会话后启用鼠标锁定（隐藏系统指针并锁定至窗口中心，读取原始硬件 `deltaX/deltaY`），避开 macOS 默认加速曲线；提供一键释放光标热键（例如 `Ctrl + Option + G`）。
- **键盘与组合键拦截**：在独占游戏状态下拦截 `Cmd+H`、`Cmd+Q`、`Ctrl+Arrow` 等避免误触发 macOS 桌面切换（保留可配置逃生热键）。
- **标准 Xbox 手柄**：优先接入 Apple `GameController`（`GCController`）框架，识别蓝牙/USB Xbox 手柄并映射至服务端 `uinput` Xbox 360 控制器；通过 `CoreHaptics` / `GCDeviceHaptics` 回放服务端传回的震动数据。

### 2. Ely-GPUI-Components 界面视图
遵循桌面端简洁与克制原则，客户端 UI 收敛为 3 个核心视图：
1. **主机连接与会话控制台**：自动发现局域网 / Tailscale 宿主机、显示宿主 GPU/合成器状态、预设档位（`2560×1664 @ 60fps` 原生清透 / 远程低码率节能等）及游戏快速启动入口（Steam / HoYoPlay / Lutris / 桌面）。
2. **串流全屏舞台视图**：`gpui::surface` 铺底，右上/左上角可切出简洁 **5 段实时延迟遥测条与曲线**（`Render | Encode | Net | Decode | VSync Margin` + 丢包/码率/PLL 偏移量）。
3. **调优与诊断面板**：编码格式（HEVC / AV1）、目标码率、FEC 策略、键鼠映射及热键设置。
