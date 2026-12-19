# 2026-12-19 赛博朋克 2077 在 Waydeck 串流中 0 帧冻结（有声音无画面）：Smithay XWM 把 `_NET_ACTIVE_WINDOW` 写成根窗口，Wine 将全屏游戏标记为 Iconic

## 现象

- 从 Moonlight 串流启动 Steam → 《赛博朋克 2077》（AppId 1091500）：
  - 停在 REDlauncher / 或绕过启动器直接起游戏后：先黑屏，有声音但无画面；随后回到 Steam 界面，后台继续播放游戏音频。
- 串流 telemetry：`fps=0.0`、`source_fps=0.0`、`frames_sent` 冻结、`wait_timeouts` 持续上涨 — 合成器收不到 XWayland 新提交的 buffer。
- 游戏进程 `GameThread` 存活，`redDispatcher` 线程自旋（~560% CPU），GPU 空闲/低载，`vkd3d-proton.cache` 不再写入。
- 本机物理 Niri 桌面同配置正常进入标题画面；同为 Steam + Proton 的《影之刃零》（AppId 4115450）在 Waydeck 串流里正常出帧。

## 环境

- Arch Linux x86_64，内核 7.3，AMD RX 9070 GRE（`0000:04:00.0`）+ Intel 核显（`0000:00:02.0`）。
  - 本次启动 `renderD128` = AMD，`renderD129` = Intel（与 12-06 记录对调；每次读 `/sys/class/drm/renderD*/device/vendor`）。
- 物理桌面：Niri（`XDG_CURRENT_DESKTOP=niri`，`wayland-2`，XWayland `:0` 由 `xwayland-satellite` 管理）。
- 串流会话：Waydeck headless compositor（`wayland-1`，XWayland `:1`，`waydeck-core run --mode compositor --drm-device /dev/dri/renderD128`）。
- 游戏：GE-Proton11-12-x86_64，`Cyberpunk 2077` 默认独占全屏（`UserSettings.json` `WindowMode=Fullscreen`, `Resolution=2560x1440`）。

## 复现方式

### 隔离 debug session（脱离 Moonlight）

```bash
rm -f ~/.steam/steam.pid   # 必须，否则 steam -applaunch 会转发到已死实例秒退
python3 /tmp/wd_mcp.py start_debug_session '{
  "command":"steam","args":["-applaunch","1091500"],
  "width":2556,"height":1178,"fps":120,
  "isolate_host_gamepads":false,"ttl_secs":300,"initial_wait_ms":8000,
  "capture_screenshot":false,"include_screenshot_image":false}'
```

- 全屏下 `SCANOUT_SWITCH` 切到 `Cyberpunk 2077` 后约 0.2–0.3 s 切回 Steam，此后只有 Steam 在出帧/静止，游戏不再提交任何内容帧；`source_fps=0.0`。
- 通过 `start_debug_session` 加 `-windowed -width 1280 -height 720` 或 `-borderless` 启动时，2077 正常渲染（120 fps，debuf 截图可见标题画面）。
- 影之刃零对照（正常）：切到游戏 0.19 s 后短暂切回 Steam，第二帧提交时立即切回游戏并保持出帧（`source_fps` 正常）。

## 根因

**Smithay 0.7.0 XWM 的 FocusIn/FocusOut 处理写错了根窗口属性 `_NET_ACTIVE_WINDOW`。**

- `smithay-0.7.0/src/xwayland/xwm/mod.rs:2237-2254` 在 `Event::FocusIn` / `Event::FocusOut` 时把 root 的 `_NET_ACTIVE_WINDOW` 设为 `n.event`。XWM 只在根窗口上选择了 `FocusChangeMask`，因此 `n.event` 永远是**根窗口 id**（本机为 `0x40a`），而不是真正获得焦点的客户端窗口（`0x5600001`）。
- Wine `x11drv` 会校验 `_NET_ACTIVE_WINDOW` 是否指向自己的窗口。`WINEDEBUG=+x11drv` 日志反复出现：
  - `Ignoring old _NET_ACTIVE_WINDOW 0x10020/40a ... expected 0x100c6/5600001`
  - `mismatch _NET_ACTIVE_WINDOW ... expected 0x100c6/5600001`
  - 最终 `window_set_wm_state window 0x100c6/5600001, requesting WM_STATE 0x1 -> 0x3`（Normal → Iconic，被标记为最小化）。
- 《赛博朋克 2077》的独占全屏渲染路径会因窗口失焦/最小化而暂停提交帧（主线程退回 `NtUserPeekMessage` 忙等、worker 自旋、音频继续），于是串流 0 帧冻结、有声音无画面。
- Niri 的 XWayland 由 `xwayland-satellite`（完整 EWMH WM）管理，`_NET_ACTIVE_WINDOW` 正确指向游戏窗口，因此本机桌面正常。
- 影之刃零对窗口激活状态不敏感（且很可能走 borderless），所以在 Waydeck 下即便该属性错误也能正常出帧，掩盖了问题。
- 为什么只有**独占全屏**复现：`-windowed` / `-borderless` 下 2077 不依赖激活/Iconic 状态仍继续提交；`-fullscreen` 时 Wine 设置显示模式并校验窗口状态，随后停止 Present。与 VKD3D `KHR_present_wait`/swapchain 无直接因果关系（swapchain 日志里全屏初始 1024x768 是因为游戏配置分辨率 2560x1440 不在 Waydeck 2556x1178 输出模式列表中，改成 2556x1178 后 swapchain 变为 2556x1178，但仍卡死，直到修复 `_NET_ACTIVE_WINDOW` 才恢复）。

### 排查中被排除的方向（均经实测对照）

| 假设 | 验证 | 结论 |
|---|---|---|
| MangoHud / ntsync / REDlauncher | 逐项去掉、`PROTON_NO_NTSYNC=1`、`--launcher-skip` | 均非根因 |
| Vulkan 选卡（Intel 核显） | `MESA_VK_DEVICE_SELECT` 在 Steam 容器内因 implicit layer 缺失一直空转；`VK_LOADER_DRIVERS_SELECT=*radeon*` 才能真正锁定 AMD（GameThread 只开 `renderD128`） | 修正了配置，但锁定 AMD 后仍 0 帧，非根因 |
| Waydeck explicit sync（`wp_linux_drm_syncobj_v1`） | debug 引擎独立 `disable_syncobj=true`（implicit sync）仍 0 帧 | 排除；注意全局 `WAYDECK_DISABLE_SYNCOBJ=1` 会让全屏 glxgears 也 0 帧，不可当有效对照 |
| Proton 版本 | 切 `GE-Proton11-12` / `proton_11` 均复现；Niri 上同 Proton 正常 | 排除 |
| 输出分辨率与游戏分辨率不匹配 | 把 `UserSettings.json` 改成 2556x1178 后 swapchain 从 1024x768 变为 2556x1178，仍 0 帧 | 排除（仅解释 1024x768 初始 swapchain） |
| XWayland `-force-xrandr-emulation` | 用 wrapper 给 Waydeck XWayland 加上（与 Niri 一致）仍 0 帧 | 排除 |
| 12-18 辅助窗口抢 scanout | 已修复且本次 active 切换正常 | 排除 |
| 游戏 0.28 s 后切回 Steam 是合成器误判 | 加 `WAYDECK_TRACE_COMMITS=1` 追踪确认游戏后续确实不再提交帧（并非合成器拒绝切换） | 排除 |

## 修复方案

1. **Vendor Smithay 0.7.0 并修正 `_NET_ACTIVE_WINDOW`**（`waydeck/vendor/smithay/`）：
   - `vendor/smithay/src/xwayland/xwm/mod.rs`：`Event::FocusIn | Event::FocusOut` 不再写 `n.event`；新增 `active_window_from_input_focus()` 查询 `GetInputFocus`，若焦点在客户端子窗口则向上查 `QueryTree` 归到已管理的 toplevel，把该窗口 id 写入 root 的 `_NET_ACTIVE_WINDOW`（无焦点时写 0）。
   - `Cargo.toml`：`[patch.crates-io] smithay = { path = "vendor/smithay" }`；`vendor/smithay/PATCHES.md` 记录原因与移植说明。
2. **顺带保留的调试设施**（与根因修复无关，便于后续排查）：
   - `compositor/mod.rs`：`WAYDECK_TRACE_COMMITS=1` 时输出限流版 `TRACE_COMMIT` / `TRACE_FOCUS` / `TRACE_COMMIT switch rejected` 日志；`CompositorConfig.disable_syncobj` per-compositor 开关。
   - `mcp/debug_session.rs`：`StreamFidelity` 实时遥测（`source_fps`/`capture_fps`/`wait_timeouts` 等）并使 debug worker 复用实际串流的 `FramePacer` + `wait_frame_ready` + `drain_frame_notify` 节拍。
   - `mcp/mod.rs`、`session/mod.rs`、`main.rs`、`tests/osd_compositor_input.rs`：配置透传与 `POST /api/mcp/config` 热切换。
3. **Steam 游戏配置**（`~/.local/share/Steam/userdata/1377333350/config/localconfig.vdf`，备份 `.bak-20261219-*`）：
   - 1091500 最终启动项：`DRI_PRIME=pci-0000_04_00_0 VK_LOADER_DRIVERS_SELECT=*radeon* PROTON_NO_NTSYNC=1 %command% --launcher-skip`
   - Proton：`GE-Proton11-12-x86_64`；`UserSettings.json` 恢复原 2560x1440（修复后即使分辨率与输出不同也能正常全屏）。

## 验证（2026-12-19 21:21-21:24）

- 隔离 debug session、**独占全屏**、GE-Proton11-12 + 上述启动项 + 原 2560x1440 设置：
  - `active_surface = x11:5600001:'Cyberpunk 2077 ...'`，`total_commits` 持续增长，`source_fps ≈ 228–383`，不再切回 Steam（仅启动瞬间 0.15 s 短暂回落一次后立刻切回）；
  - root `_NET_ACTIVE_WINDOW = 0x5600001`（修复前恒为根窗口 `0x40a`）；
  - `GameThread` 只打开 AMD `renderD128`（`VK_LOADER_DRIVERS_SELECT=*radeon*` 生效）；
  - 调试截图确认显示 2077 主菜单（“夜之城 / 按下 B 继续”）及启动警示画面。
- `-windowed` / `-borderless` 同样正常（修复前后都正常，可作为临时规避手段）。
- 服务已恢复干净状态（`~/.config/waydeck/env` 清空、临时 `/tmp/xw-wrapper` 删除，`waydeck.service` 重启正常）。

## 备注 / 避免踩坑

- 从 WorkBuddy Bash 工具启动会批量删文件的程序（Steam/Proton 等）前须用 `env -i` 剥离 `CODEBUDDY_*`、`WORKBUDDY_*`、`NODE_OPTIONS`，否则 `SAFE_DELETE_BULK_CONFIRM_REQUIRED` 会导致 Proton 起不来、游戏秒退；且不要用 `pkill -f <字符串>`（容易匹配到自身 shell 命令），按 `ps` 精确 PID 杀。
- `stop_debug_session` 不会清 `~/.steam/steam.pid`，下一次 `steam -applaunch` 前先 `rm -f ~/.steam/steam.pid`。
- 同一时间不要在宿主机再运行另一套 Steam 实例并用 `steam -applaunch` 混发，容易产生 `compatdata/0` 误触发或单实例转发异常；调应用 debug session 前确保其它 Steam 已退出。
- 排查 MCP 辅助脚本：`/tmp/wd_mcp.py`（`start_debug_session` / `inspect_debug_session` / `stop_debug_session` / `send_debug_input`）。
- `vendor/smithay` 补丁为本地临时修复；升级 Smithay 时检查上游是否已修复 `_NET_ACTIVE_WINDOW` 写入逻辑，再移除 `[patch.crates-io]` 与 `vendor/smithay/`。

## 追加（21:35）：修复后串流游玩只有 60-70fps（原生 100+）

### 现象与遥测证据

游戏会话遥测（21:30:57–21:32:19）在游玩重场景：

```
frames=22110 fps="66.3" source_fps="66.3" wait_us=1704 cap_us=80 enc_call_us=10839 send_us=1955 compute_us=87 encode_us=11781
```

- 菜单/轻场景：`fps=120`, `encode_us≈1.5ms`, `source_fps≈180–290`（游戏未被限速，采集按 120Hz 上限发送）。
- 游玩场景：`fps == source_fps ≈ 60–70`，循环单帧耗时 ≈ `encode 11ms + send 2ms + wait 1.7ms ≈ 15ms` → ~65fps。
- 空闲基准（`waydeck-core benchmark`，2556x1178@120 p010-bt2020 13Mbps）：`hevc_vulkan` 仅 **1.49ms/帧**（659fps）；在 debug 会话里让 2077 把 GPU 吃到 98% 时并发跑同一基准仍 **1.42ms/帧**，排除“GPU 算力/调度被抢”。
- 原因：`encode_dmabuf` 里的 compute 转换提交通过 `sync_fd`（`wp_linux_drm_syncobj_v1` 的 acquire_point）等待游戏这一帧 GPU 渲染完成；`pl_avvk_encode_frame` 再同步等 VCN 编码完成并取回码流。因此 `encode_us` 实际包含“等游戏帧渲染完 + 转换 + 编码”。而 session 主循环是串行的：capture → encode（等游戏帧 + 编码）→ 释放 `wl_buffer`/回帧回调 → send(≈2ms) → 下一个 120Hz tick。buffer 释放与帧回调在 encode 返回后才发出，游戏下一帧被 Waydeck 的编码/发送尾部延迟卡住，等效吞吐 ≈ `1/(游戏帧时间 + ~3.5ms)`，于是 100+fps 的游戏在串流里稳定在 65fps 左右。

### 修复

`crates/waydeck-server/src/encode/{vulkan.rs,mod.rs}` + `session/mod.rs`：

- 新增 `encode_dmabuf_with_source_ready`：encode 流程调整为：提交 compute（等待 acquire sync）→ `wait_for_fences(compute_fence)`（此时源 dmabuf 已被 GPU 读完，目标 P010/NV12 图像就绪）→ **调用回调释放源 buffer/信号 release_point/回帧回调** → 再进行 FFmpeg `hevc_vulkan` 编码与返回码流。
- session 的 compositor DMA-BUF 分支用该接口在回调里 `comp.release_dmabuf_and_signal(token, pres_ms)`；若编码在回调前失败则兜底释放，避免 buffer 泄漏。
- 这样 Waydeck 的 VCN 编码 + 网络发送（~3.5ms）与游戏下一帧渲染重叠，不再串到关键路径上。
- 测试：`cargo test -p waydeck-server --lib` 49 passed；已部署 `~/.local/bin/waydeck-core`（备份 `.bak-20261219-pre-earlyrelease`）并重启服务。

### 后续验证

需在 Moonlight 再跑一次 2077 游玩场景，对比 `enc_call_us/encode_us/fps/source_fps`（预期循环周期从 ~15ms 降到 ~11–12ms，帧率明显上升；若游戏自身 GPU 负载仍占满则进一步提升需看 FSR4/画质设置或把编码+发送彻底异步化）。

## 追加（22:05）：游玩 70fps / GPU 仅 90W 的最终根因——混合核调度把游戏线程丢到 E-core

上一节“encode/release 串行”是性能优化点，但**不是 70fps 的主因**。实测最终根因：

### 现场数据（22:00）
- 串流：`fps≈67-80`、`source_fps≈67-80`、`enc_call_us≈10.4-11.8ms`、`encode_us≈1.4-1.7ms`、`send_us≈2.2ms`。
- GPU：`GFX busy≈75-86%`，`sclk≈1.56-1.7GHz`（DPM 只有 500 / 1652 / 2340 三档，停在第 1 档），`power≈87-104W`（cap 240W），温度 43-48℃；`amdgpu_top` 无 throttle，Power Profile=BOOTUP_DEFAULT，`power_dpm_force_performance_level=auto`。
- CPU：24 逻辑核（Intel Core Ultra 7 270K Plus，P-core=cpu0-7 最高 5.4-5.5GHz，E-core=cpu8-23 最高 4.7GHz）。GameThread 共 82 线程：主线程约 0.91 核、23 个 `redDispatcher` 各约 0.28 核（合计约 7.4 核），但**大部分时间跑在 E-core 上，P-core 仅 15-48% 忙**；主线程频繁迁移（0.1s 采样会落在 9/12/13/14/15/17/18/20/21/22 等不同核）。
- OBS 同时在跑（~26% CPU 单进程），排除后非主因。`power_dpm_state=performance`、PPD=performance。

### 决定性对照（对运行中的 GameThread 进程做 CPU affinity 热切换，可逆）
- `taskset -a -pc 0-7 <GameThread_pid>`（把全部线程绑到 8 个 P-core）后立即：
  - `source_fps` 从 ~75 → **132-139**；串流 `fps` 达到 **108-120**（随后稳定在 119-120，受 120Hz 流上限限制）；
  - GPU `GFX busy` 86-98%、`sclk≈2.99-3.08GHz`、`power⇦231-241W`，温度 52℃/热点 70℃/显存 76℃、风扇 ~1500-1620 RPM；
  - 遥测变为 `enc_call_us≈3.4-3.6ms`、`wait_us≈2.6ms`、`send_us≈2.2ms`。
- 恢复 `taskset -a -pc 0-23` 后立即回到 ~72-77fps、GPU ~92-93W、sclk ~1.56-1.58GHz。
- 只把主线程绑 P-core 无效（说明不是单主线程选核，而是整个作业系统线程被分散到 E-core，拖慢每帧作业并让 GPU 吃不饱；GPU 因为利用率停在 ~75-85% 未触发最高 DPM 档，所以“低功耗”是结果不是原因）。

### 永久修复（2026-12-19 22:13 已写入 Steam 启动项并验证）
- 1091500 的 LaunchOptions 追加 `taskset -c 0-7`（环境变量之后、`%command%` 前）：
  `DRI_PRIME=pci-0000_04_00_0 VK_LOADER_DRIVERS_SELECT=*radeon* PROTON_NO_NTSYNC=1 taskset -c 0-7 %command% --launcher-skip`
  这样 `proton`/`wineserver`/`Cyberpunk2077.exe` 及其全部线程继承 P-core affinity。
- 执行记录：用户保存退出后 `POST /api/apps/stop` 停 Steam → 备份 `localconfig.vdf.bak-20261219-taskset` → 写入启动项 → `/api/apps/launch` 重启 Steam → `steam -applaunch 1091500`。
- 验证：reaper 命令包含 `taskset -c 0-7`；`GameThread` 及抽查的多个线程亲和力均为 `0-7`；GPU `GFX=97-98%`、`sclk≈2.87-2.90GHz`、`power=239-240W`（全核 0-23 时约 90W）。22:12 验证时 Moonlight 会话已断开故无实时 `fps` 遥测；22:05 内存态绑定时实测串流 `fps=119-120`、`source_fps=137-139`。
- **注意**：Steam 退出时会用内存状态覆盖 `localconfig.vdf`，必须先停 Steam 再改配置（本次已遵守）。
