# 2026-12-21 赛博朋克 2077 串流高延迟（46–66.7 ms）与帧率受限（~90–106 fps）排查与调优

## 环境与基线

- **主机**：Arch Linux（内核 `7.3.9-1-cachyos`，支持 `/dev/ntsync`），Intel Core Ultra 7 270K Plus + AMD Radeon RX 9070 GRE（RADV GFX1201，`pci-0000:04:00.0`）
- **串流服务端**：`waydeck`（`hevc_vulkan` 单 GPU 零拷贝管线，Moonlight `2556x1178@120` HDR10 / P010）
- **排查起点提交**：`b20e5e6`（已引入 `MAX_PENDING_DMABUFS = 2` 有界 FIFO 队列与 `q_depth` 遥测）

---

## 一、现象

`b20e5e6` 部署后实测《赛博朋克 2077》（`2026-12-21 01:00:15 ~ 01:04:22`），重负载场景下延迟依然高达 **46.2 ~ 66.7 ms**：

| 时段 | 场景 | `fps / source_fps` | `wait_us` | `enc_call_us` | `encode_us` | `send_us` | `q_depth` | `host_lat_ms` |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `01:00:21 - 01:00:41` | Steam 大屏幕 | `120.0 / 120.0` | `~6500` | `~1820` | `~1450` | `~1900` | `0.00` | `9.2 - 9.4 ms` |
| `01:00:54 - 01:01:14` | 2077 高帧率菜单 | `120.0 / 300.0` | `~3340` | `~4950` | `~1410` | `~1900` | `1.00` | `11.8 - 12.1 ms` |
| `01:01:49 - 01:02:51` | 2077 轻负载 | `98 - 105 / 98 - 105` | `~7800` | `~2120` | `~1490` | `~1960` | `0.00` | `4.1 - 4.3 ms` |
| `01:02:55 - 01:03:10` | 2077 中负载 | `95 - 105 / 95 - 105` | `~600` | `~9500` | `~1530` | `~1970` | `0.00` | `10.7 - 12.5 ms` |
| **`01:03:26 - 01:03:57`** | **2077 重负载** | **`44.2 - 62.6`** | **`11 - 13`** | **`15635 - 22368`** | **`1703 - 2899`** | **`~1980`** | **`0.94 - 1.00`** | **`46.2 - 66.7 ms`** |

*(全程码率稳定在 `13498 kbps / fec_m=1`，无网络退避；`cap_us = 24 ~ 177 us`，`compute_us = 40 ~ 139 us`。)*

---

## 二、排查与根因定位

### 根因 1：Waydeck 同步阻塞等待游戏 `sync_fd` + 2 帧未就绪队列堆积（`66.7 ms` 主因）

1. **`enc_call_us` 暴涨的真相**：
   - 在 `crates/waydeck-server/src/encode/vulkan.rs` 中，`encode_dmabuf_impl` 将游戏的 `dmabuf.sync_fd` 作为 `wait_sem` 提交给计算着色器后，在 `session` 线程**同步阻塞**于 `wait_for_fences(&[self.compute_fence])`。
   - `compute_us` 在 `wait_for_fences` **之前**记录（因此日志显示仅 `~100 us`），实际 `wait_for_fences` 等了游戏 GPU 渲染一整帧（`~19 - 20 ms`）。
   - VCN 编码（`encode_us = 1.7 ~ 2.9 ms`）与 UDP 发包（`send_us = ~2.0 ms`）本身都很快。
2. **固定多压 2 帧（`3 × 22 ms ≈ 66 ms`）**：
   - `compositor/mod.rs` 原先 `MAX_PENDING_DMABUFS = 2`，队列里同时囤积 2 帧未就绪帧，加上 `session` 正在编码的 1 帧，一共 **3 帧在途**（`q_depth = 1.00`）。
   - `pop_next_dmabuf` 在无就绪帧时按 FIFO 弹出最老未就绪帧，导致每帧依次等待前面 2 帧阻塞完（`~44 ms`）+ 自身渲染等待（`~20 ms`）+ 编码发包（`~4 ms`）= **`66.7 ms`**。
   - `defer_release_for_backpressure` 只把释放推迟到 `on_source_ready`（`wait_for_fences` 之后），仅晚了 `~1.8 ms`，无法排空队列。

### 根因 2（二次调优发现）：过严的 `frame.done` 背压把 CPU/GPU 串行化（`90 fps` 瓶颈）

初版异步化修复上线后，`enc_call_us` 已降至 `1.74 ~ 1.90 ms`、`cap_lat_ms` 降至 `3.8 ~ 4.0 ms`，但实测 `fps` 被卡在 `90.4 ~ 100.1 fps`、`q_depth = 0.00`（GPU 占用 `87%`，纯渲染仅 `~7.1 ms`）：
- 原因是初版在 `TickAndCapture` 中只要 `pending_unready_dmabufs` 非空（哪怕只有 **1 帧**在渲染）就扣住 `wl_surface.frame` 回调，导致游戏退化为**严格串行**：
  `CPU 提交 N (~2.5 ms) → GPU 渲染 N (~7.1 ms) → Waydeck ReleaseDmabuf (~1.3 ms) → CPU 才能准备 N+1`
- 合计 `~10.9 ms/帧`（恰好 `~91.7 fps`）。

### 根因 3（游戏环境侧）：Steam 启动项 `PROTON_NO_NTSYNC=1` 拖死主线程（`~100W` 功耗限制）

放开 1 帧重叠后，Waydeck 帧率提升至 `106 ~ 109 fps`，但整机 GPU 功耗仍停在 `96 ~ 114 W`（无论串流还是本地 `165 Hz` 显示器直出均如此）：
- 使用 `top -H -p <Cyberpunk2077 PID>` 发现：`GameThread` **单核占用 `94.7% ~ 99.6%`**，14 个 `redDispatcher` 工作线程各占 `42% ~ 50%`。
- 检查 `~/.local/share/Steam/userdata/1377333350/config/localconfig.vdf` 发现 `1091500` 的 `LaunchOptions` 包含：
  ```
  DRI_PRIME=pci-0000_04_00_0 VK_LOADER_DRIVERS_SELECT=*radeon* PROTON_NO_NTSYNC=1 %command% --launcher-skip
  ```
- 本机内核 `7.3.9-1-cachyos` 已启用 **`/dev/ntsync`**。`PROTON_NO_NTSYNC=1` 强制 Proton 禁用内核态 `ntsync`，回退到高开销同步路径，导致 2077 多线程同步严重拖死 `GameThread` 单核，显卡因等主线程提交只能跑 `~100W`。

### 附带排查与处理

1. **MangoHud**：在 `~/.config/MangoHud/MangoHud.conf` 保留 `no_display`（默认隐藏）与 `toggle_hud=Shift_L+m`，并将 `mangohud` 写入 2077 的 Steam `LaunchOptions`。
2. **Steam 游戏时长显示回退（`58h → 54.5h`）**：`localconfig.vdf` 缓存了旧的 `Playtime = 3270`（`54.5h`）与 `Playtime2wks = 607`，与服务端失步；备份配置（`localconfig.vdf.bak-20261221-050445`）并清理这两个缓存键后重启 Steam，由服务器重新拉取权威时长。

---

## 三、修复方案

### 1. 事件驱动异步 `sync_fd` + 单槽位 `latest_ready`（`compositor/mod.rs`）

- 将 DMA-BUF 缓冲拆分为两级：
  - `pending_unready_dmabufs`（上限 `MAX_PENDING_UNREADY_DMABUFS = 3`，匹配三缓冲 swapchain，不提前驱逐渲染中帧）；
  - 单槽位 `latest_ready_dmabuf`（零队列，新就绪帧直接覆盖并释放旧帧 lease）。
- 提交未就绪 DMA-BUF 时导出 `acquire_sync_fd` 注册到 `calloop`（`Generic` + `Interest::READ` + `OneShot`）；仅当 `sync_fd` 可读（GPU 渲染完成）时晋升到 `latest_ready_dmabuf`、记录 `ready_us` 并唤醒 `session`。
- `capture_latest_frame()` **只返回已就绪帧**，`session` 不再在 `wait_for_fences` 上等待游戏 GPU。
- **同批次警告消除**：`cancel_sync_watch()` 在 `sync_fd` 已 signaled 时交由 `OneShot` 回调自然返回 `PostAction::Remove`，消除高帧率下 `calloop` 的 `Received an event for non-existent source` 警告。

### 2. 允许 1 帧 CPU/GPU 重叠的 `frame.done` 背压（`compositor/mod.rs`）

- `enqueue_committed_dmabuf()` 在 `pending_unready_dmabufs.len() == 1 && inflight_leases.is_empty()` 时立即下发 `frame_callbacks`。
- `TickAndCapture` 与 `ReleaseDmabuf` 将放行条件改为 `pending_unready_dmabufs.len() <= 1`：保留 `CPU(N+1)` 与 `GPU(N)` 的 1 帧并行重叠，一旦达到 2 帧未就绪立即扣住回调施加背压。

### 3. 新增 `cap_lat_ms` 纯采集编码延迟遥测（`session/mod.rs`、`capture/desktop.rs`）

- 在 `CapturedFrame::Dmabuf` 增加 `ready_us`，并在 `stream telemetry` 中新增 `cap_lat_ms = completed_us - ready_us`，与 `host_lat_ms = completed_us - committed_us` 并列输出，清晰区分游戏渲染耗时与 Waydeck 串流耗时。

### 4. 清理游戏启动参数（Steam `LaunchOptions`）

- 移除 `PROTON_NO_NTSYNC=1`（及冗余选卡前缀），恢复 `/dev/ntsync` 内核同步，最终启动项为：
  ```
  mangohud %command% --launcher-skip
  ```

---

## 四、验证结果

### 1. 单元测试与隔离压测

- `cargo test -p waydeck-server --lib`：**55 passed / 0 failed**（含 4 个新增异步就绪槽位与未就绪池单测）。
- `waydeck-core benchmark --encoder vulkan --codec hevc --width 2556 --height 1178 --fps 120`：`Compute avg=18 us (p99=39 us)`，`Encode avg=1467 us (p99=1616 us)`，`Total avg=1496 us`（`668.2 FPS`）。
- MCP `start_debug_session`（`2556x1178@120`，`has_syncobj=true`）：
  - `vkcube --present_mode 2`（Wayland FIFO）：`source_fps=120.0`，`capture_fps=120.0`，平均 `cap_us=68 us`，`wait_timeouts=0`
  - `vkcube --present_mode 1`（Wayland MAILBOX）：`source_fps=32638`，`capture_fps=120.0`，平均 `cap_us=25 us`，`wait_timeouts=0`
  - `vkcube --wsi xcb --present_mode 1`（XWayland MAILBOX，2077 同路径）：`source_fps=32050`，`capture_fps=120.0`，平均 `cap_us=25 us`，`wait_timeouts=0`
- 压测后 `waydeck-core` FD 数为 `72`（无泄漏），`calloop` 警告数为 `0`。

### 2. 赛博朋克 2077 实测前后对比

| 阶段 | `fps / source_fps` | `enc_call_us` | `cap_lat_ms` | `host_lat_ms` | `q_depth` | GPU 功耗 / 占用 |
| --- | --- | --- | --- | --- | --- | --- |
| 修复前（`b20e5e6`，重负载） | `44.2 - 62.6` | `15.6 - 22.4 ms` | —（未拆分） | **`46.2 - 66.7 ms`** | `0.94 - 1.00` | — |
| 异步化初版（严格串行，含 `NO_NTSYNC`） | `90.4 - 100.1` | `1.74 - 1.90 ms` | `3.8 - 4.0 ms` | `10.6 - 11.2 ms` | `0.00` | `~87%` / `~100W` |
| 放开 1 帧重叠（含 `NO_NTSYNC`） | `106 - 109` | `1.72 - 1.88 ms` | `3.9 - 4.0 ms` | `10.7 - 11.0 ms` | `0.00` | `83%` / `~100W` |
| **最终（移除 `NO_NTSYNC`，高负载/满载场景 `05:19`）** | **`120.0 / 131 - 143`** | **`1.76 - 1.88 ms`** | **`7.1 - 7.8 ms`** | **`12.3 - 14.0 ms`** | `0.64 - 1.21` | **`92%` / `237W` / `3026 MHz`** |
| **最终（复杂 CPU 场景 `05:26`）** | **`98.1 - 115.3`** | **`1.72 - 1.86 ms`** | **`4.0 - 4.6 ms`** | **`9.7 - 11.1 ms`** | **`0.00 - 0.04`** | `84%` / `85W`（受 `GameThread` 单核 96% 限制） |

---

## 五、后续调优建议

- 当 `source_fps` 高于 `120 fps`（如 `05:19` 的 `135 fps`）时，就绪帧在单槽位中等待下一个 120 Hz 节拍会使 `cap_lat_ms` 升至 `~7.5 ms`；在游戏内将**帧率上限设为 `120`** 可把 `q_depth` 压回 `0.00`、`host_lat_ms` 稳在 `~10 ms` 且消除 `16 - 22 ms` 偶发尖峰。
- 复杂场景下如希望维持满 `120 fps`，瓶颈已完全在游戏 `GameThread` 单核，可适度降低人群密度等吃主线程的选项。
- 避免再为 Proton 游戏添加 `PROTON_NO_NTSYNC=1`。
