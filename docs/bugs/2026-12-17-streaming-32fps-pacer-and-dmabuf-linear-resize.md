# 2026-12-17 串流输出被卡在 ~32 FPS；热切换分辨率后停帧与彩色横纹

## 现象

- 客户端：iPhone 17，Moonlight iOS，协商 `2556x1178@120`，HEVC Main10 HDR（`P010Bt2020`）。
- 服务端：`waydeck-server 0.2.0`，`--mode compositor --transport moonlight`，AMD RX 9070 GRE（RADV GFX1201）＋ Intel Core Ultra 7 270K Plus 核显。
- 现象一：进入真实游戏画面后，无论码率设为 50 / 20 / 4 Mbps、分辨率档位为原生 / 1080p / 720p，服务端实际输出都只有约 31–35 FPS；纯 test-pattern 阶段是满速 120 FPS。
- 现象二：第一次修复 LINEAR DMA-BUF 导入后，串流中切换分辨率档位不再停帧，但画面变成无数彩色横纹，且输出仍约 34.8 FPS。

## 时间线与现场日志

```text
22:59:52 activating streaming pipeline ... effective_res="2344x1080" fps="120/1" codec=Hevc pixel_format=P010Bt2020
23:00:07 stream telemetry frames=182223 fps="119.8" encode_us=4404   # 游戏窗口尚未提交，还在发 test-pattern
23:00:11 stream telemetry frames=182549 fps="39.0"  encode_us=4196   # 真实捕获开始
23:00:19 stream telemetry frames=183260 fps="32.5"  encode_us=16491
23:00:44 stream telemetry frames=183858 fps="33.0"  encode_us=19762
23:01:14 activating streaming pipeline ... bitrate_kbps=4000
23:01:17 stream telemetry frames=184630 fps="32.1"  encode_us=19564
23:01:42 Info  compositor: updated virtual wl_output mode width=1564 height=720 refresh_mhz=120000
23:01:42 Info  session: Web UI hot-switched aspect-ratio-preserving stream resolution from_preset="1080p" to_preset="720p"
23:01:42 Warn  session: DMA-BUF encode failed error=vkCreateImage(DMA-BUF mod=0x0) failed frame_id=0
... 连续 579 次同样报错，frames 停在 185441，之后切回 1080p 也同样是 mod=0x0 ...
23:02:04 Info  session: tearing down session pipeline session_id=15 reason=Normal

# 第一次修复后（23:22）：
23:22:17 hot-switched 1080p -> 720p
23:22:20 stream telemetry frames=2430 fps="34.8" compute_us=137 encode_us=3694
23:22:30 stream telemetry frames=2790 fps="34.8" compute_us=135 encode_us=3514
# 不再停帧，但客户端画面为彩色横纹，帧率仍 34.8 FPS
```

关键点：原 `stream telemetry` 的 `fps` 字段取最近 250 ms 窗口却在每 2 s 日志里打印，会夹杂 `0.0`；帧数增量本身证明输出确实是 ~32–35 FPS。

## 根因一：120 Hz 节拍器在生产者超时后又叠加一个完整帧周期

`crates/waydeck-sync/src/pacer.rs` 的 `FramePacer::advance_deadline()` 在发现落后超过 1.5 个周期时：

```rust
if candidate + period * 0.5 < now_f {
    now_f + period   // 重新锚定到「现在 + 一个完整周期」
}
```

120 FPS 目标的周期为 `8333 µs`，判定阈值只有约 `12.5 ms`。当单帧捕获+编码（等待客户端 GPU 完成）超过 12.5 ms 时，节拍器会把下一次 deadline 设为 `now + 8333 µs`，在已经超时的生产者上再叠加一个完整周期的空睡，输出被进一步压低。

### 修复一

`advance_deadline()` 在落后超过阈值时跳过错过的 tick，立即返回 `now_f`，下一次 deadline 再从 `now` 起算。这样既不会突发补帧，也不会在慢生产者上叠加空睡；生产者恢复后自动回到正常节拍。

同时修正 `session/mod.rs` 中 2 s 日志的 `fps` 误用 250 ms 窗口的问题，改为按日志间隔内 `total_frames_sent` 增量计算真实平均 FPS，并新增诊断字段：`source_fps`（合成器总 commit 速率）、`wait_us`、`cap_us`、`enc_call_us`、`send_us`、`wait_timeouts`，以及 `captured DMA-BUF layout changed` 布局日志。

## 根因二：LINEAR DMA-BUF 的 Vulkan 图像行距与真实 stride 不一致

XWayland/Wine 在分辨率切换后会提交 `DRM_FORMAT_MOD_LINEAR`（modifier = `0x0`）的 DMA-BUF，且行距是紧凑的 `宽度 × 4`，例如：

- `1564x720` → `stride = 6256`（不是 64 字节的整数倍）
- `1868x860` → `stride = 7472`
- 缓冲池中也可能出现 `stride = 6400 / 7680` 的对齐版本

原代码把 `modifier != DRM_FORMAT_MOD_INVALID` 都当成显式 modifier 交给 `VkImageDrmFormatModifierExplicitCreateInfoEXT(drmFormatModifier=0)`；RADV 要求 LINEAR 的显式行距至少 64 字节对齐，`6256` 被拒绝，`vkCreateImage` 失败，因此每帧编码失败、帧计数冻结。

第一次修复改成普通 `VK_IMAGE_TILING_LINEAR` 后，`vkCreateImage` 能成功，但 RADV 为线性图像强制计算出的 `rowPitch` 是 256 字节对齐值（1564 宽时要求 `6400`），与客户端实际的 `6256` 不一致；着色器按 Vulkan 图像布局采样就会整行错位，表现为满屏彩色横纹。

### 修复二

`crates/waydeck-server/src/encode/vulkan.rs` 为 LINEAR DMA-BUF 增加独立的**存储缓冲（Storage Buffer）路径**：

- 用 `VkBuffer` + `VkExternalMemoryBufferCreateInfo(DMA_BUF_EXT)` 导入原始 dmabuf，不假设任何行距；
- 新增编译 `LINEAR_SRC` 变体的 `bgra_to_nv12.comp` / `bgra_to_p010` 着色器，按 `src_offset + y * src_stride + x * bpp` 从存储缓冲读取像素，支持 BGRA8 / RGBA8 / ABGR2101010 / ARGB2101010 / ABGR16161616F；
- 新增独立的线性描述符集与计算管线；tiled modifier 仍走原有 `VkImage` 采样路径；
- 记录捕获到的 DMA-BUF 宽高、fourcc、modifier、stride、offset（布局变化时输出日志）；
- `vkCreateImage`/`vkCreateBuffer` 错误带完整参数并在会话日志打印 `{e:#}` 错误链；热切换失败时回滚 `active_resolution_preset`。

## 根因三：Lutris 把《原神》固定到了 Intel 核显，游戏自身只有 ~35 FPS

修复节拍器后 720p 下 `encode_us` 已降到 3.5 ms，但输出仍恒定 34.8 FPS。检查游戏进程环境变量发现：

```text
DXVK_FILTER_DEVICE_UUID=8680677d060000000002000000000000
FPS_UNLOCK_TARGET=120
```

`8680677d-0600-0000-0002-000000000000` 是 `vulkaninfo` 中 **Intel(R) Graphics (ARL) 核显** 的设备 UUID；AMD RX 9070 GRE 的 UUID 是 `00000000-0400-0000-0000-000000000000`。来源是 Lutris 游戏配置 `~/.config/lutris/games/genshin-impact-cn-1794376024.yml` 中的：

```yaml
system:
  gpu: card0
```

当前内核下 `card0` 对应 Intel 核显（`0000:00:02.0`，vendor `0x8086`），`card1` 才是 AMD RX 9070 GRE（`0000:04:00.0`，vendor `0x1002`）。因此《原神》一直在核显上渲染，游戏自身约 35 FPS，服务端只是忠实转发；与码率、流分辨率无关，GPU 占用也仅 5% 左右（占用的是核显，不是独显）。

### 修复三

将 `~/.config/lutris/games/genshin-impact-cn-1794376024.yml` 的 `gpu: card0` 改为 `gpu: card1`，让 Lutris 生成的 `DXVK_FILTER_DEVICE_UUID` 指向 AMD RX 9070 GRE。该修改位于用户配置目录，重启 Lutris/重新启动游戏后生效。

## 验证

1. `cargo test -p waydeck-sync`：10 项通过，新增 `overrunning_producer_never_stacks_a_full_period_sleep`。
2. `cargo test -p waydeck-server --lib`：16 项通过。
3. `crates/waydeck-server/tests/linear_dmabuf_encode.rs`（手动启用）：用 `/dev/udmabuf` 创建 1564x720、stride=6256 的 LINEAR DMA-BUF，HEVC P010 BT.2020 / 4 Mbps / 120 fps 编码成功；另外用已知纯色（B=50, G=100, R=200）编码后经 ffmpeg 解码验证四角及中点像素均为 `(197,100,47)`（Limited BT.709 舍入误差范围内一致），无横纹错位。
4. `vulkaninfo` / 独立探针确认 RADV 普通 LINEAR 图像 1564 宽时行距为 `6400`，显式 LINEAR 传入 `6256` 返回 `ERROR_INVALID_DRM_FORMAT_MODIFIER_PLANE_LAYOUT_EXT`，传入 `6272+` 成功——印证纯图像路径无法表达紧凑行距。
5. 隔离环境端到端验证（原生 UDP 探针 + `--mode compositor --fixed-pacing --exec 'glxgears -geometry 1920x1080'`，120 FPS / 10 Mbps / 10 s）：
   - 串流期间连续热切换 `native → 860p → 720p → native`，日志出现 `captured DMA-BUF layout changed`（`stride=10224/10240 → 7472/7680 → 6256/6400`），全程无 `DMA-BUF encode failed`、无停帧；
   - 切换后遥测 `frames` 持续增长（`fps=111.5`，`source_fps=112.0`），`wait_timeouts=0`，最终探针汇总 `1143 frames (114.2 fps)`；
   - 纯 720p/120 稳态下 `fps=120.0, source_fps=120.0, wait_us≈5900, enc_call_us≈2300, send_us≈25`。
6. `cargo build --release --bin waydeck-server` 通过并已原子替换 `~/.local/bin/waydeck-server`；2026-12-17 23:29:57 重启 `waydeck.service`，新实例 PID `317014` 正常就绪。

## 设计语义修正（2026-12-17 23:57）：启动前档位 vs 串流中动态档位

之前把「等比分辨率档位」统一处理为「修改 Wayland 合成器输出分辨率」，这在**串流开始前**是正确的，但在**串流过程中**动态切换时会造成副作用：

- **启动前设定档位**：Moonlight 申请原生分辨率（如 `2556x1178`），服务端按当前档位换算出实际输出（如 860p → `1868x860`），合成器虚拟输出就是 `1868x860`，游戏窗口与 GPU 渲染分辨率也是 `1868x860`，编码器同尺寸编码。这样手机端不会出现黑边，同时游戏以较低分辨率运行。
- **串流中动态切换档位**：只应切换下游编码器的缩放目标（以及由此带来的码率和网络带宽变化），**不得**再调用 `comp.resize_output()` 改变合成器输出和游戏渲染分辨率。例如会话以原生 `2556x1178` 启动后，动态切到 1080p，游戏继续按 `2556x1178` 渲染，编码器的 `bgra_to_nv12` / 线性存储缓冲着色器在 GPU 上缩放到 `2344x1080` 后硬编发送；切回原生只把编码目标切回 `2556x1178`。

### 实现

`session/mod.rs` 拆分两个尺寸状态：

- `compositor_output_size`：虚拟 `wl_output` 与游戏实际渲染分辨率，只在待机改档、会话启动 `SessionStarted` 时修改并 `resize_output()`；
- `active_stream_size`：当前编码器目标分辨率，动态切档只更新它并重建 `VideoEncoder`。

动态切档日志改为：

```text
Web UI hot-switched stream encode scaling (compositor/game resolution unchanged)
  from_preset="native" to_preset="720p" game_render_res="2556x1178"
  stream_from="2556x1178" stream_to="1564x720"
```

`LaunchApp` 传给应用的 `SessionLaunchContext` 也改用 `compositor_output_size`，避免动态切档后新启动的应用被错误告知编码目标尺寸。

### 隔离验证

1. 会话以原生 `2556x1178` 启动（`glxgears` + 原生 UDP 探针，120 FPS），动态依次切 `720p`、`860p`：
   - 日志只出现 `hot-switched stream encode scaling (compositor/game resolution unchanged)`，`game_render_res="2556x1178"` 保持不变；
   - 没有 `updated virtual wl_output mode`，也没有新的 `captured DMA-BUF layout changed`（捕获缓冲区始终是 `2556x1178`）；
   - 探针 12 秒共收 `1386` 帧（平均 `115.4 FPS`，含两次重建编码器的短暂恢复），无停帧/无编码失败。
2. 启动前预先指定 `--resolution-preset 860p`，探针仍申请原生 `2556x1178`：
   - `activating streaming pipeline ... negotiated_res="2556x1178" effective_res="1868x860" resolution_preset="860p"`；
   - 合成器输出为 `1868x860`，捕获到的游戏缓冲区也为 `1868x860`（`stride=7472/7680`），说明游戏确实按缩放后的分辨率渲染，稳态 120 FPS。

## 附录：旧行为下 1080p 掉档的实机观测（23:47–23:51，已被上述设计修正取代）

以下数据发生在 23:57 修正之前：当时动态切档会同时 `comp.resize_output()`，真的把游戏渲染分辨率改成了 1080p/原生，因此观测到游戏 GPU 打满与 `encode_us` 变化；修正后动态切档不再改变游戏分辨率，本节保留作为问题定位记录。

2026-12-17 23:47–23:50 实机串流（《原神》已改为 AMD RX 9070 GRE，`DXVK_FILTER_DEVICE_UUID=00000000-0400-...`）遥测如下：

| 时刻 | 档位/实际缓冲 | fps | source_fps | wait_us | enc_call_us | encode_us | GPU 占用 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 23:47:37 | native `2556x1178` | 120.0 | 120.0 | 3324 | 2195 | 2390 | — |
| 23:47:56 | 1080p `2344x1080` | 98.5 | 98.5 | 8 | 7341 | 8015 | — |
| 23:48:02 | 1080p `2344x1080` | 89.9 | 89.9 | 7 | 8301 | 8111 | — |
| 23:48:14 | native `2556x1178` | 92.6 | 92.6 | 8 | 7978 | 8591 | — |
| 23:48:25 | native `2556x1178` | 84.6 | 84.6 | 7 | 8992 | 8861 | — |
| 23:48:35 | 720p `1564x720` | 120.0 | 120.0 | 4302 | 1227 | 1110 | — |
| 23:49:01 | native `2556x1178` | 85.8 | 85.8 | 8 | 8854 | 8648 | 85%（23:50 实测） |
| 23:50:52 | native `2556x1178` | 72.4 | 72.4 | 8 | 10982 | 10803 | — |
| 23:50:58 | 720p `1564x720` | 120.0 | 120.0 | 4346 | 1191 | 862 | — |

结论：

1. **不是服务端节拍或硬件编码器变慢**。慢档位下 `wait_us` 只有 7–8 µs（节拍器没有等待），且 `fps == source_fps`（游戏提交多少帧，服务端就发多少帧）；`compute_us` 仅 0.13–0.19 ms。对同一台机器的 2344x1080 P010 test-pattern 基准为 752 FPS、编码均值 1.3 ms。
2. 这里的 `encode_us` 统计的是 `pl_avvk_encode_frame()`（FFmpeg `avcodec_send_frame/receive_packet`）的耗时。显式同步链路上，计算队列先等待客户端 dmabuf 的 acquire sync-fd，FFmpeg 再等待计算队列的信号量；**游戏 GPU 没画完这一帧时，这段等待全部记在 `encode_us` 里**，所以 8–11 ms 实际是「等游戏出帧」，不是 VK 硬编耗时。
3. 游戏此时运行在 AMD 独显上（`DXVK_FILTER_DEVICE_UUID=00000000-0400-0000-0000-000000000000`），进程 CPU 276%、独显 `gpu_busy_percent=85%`；`1080p/native` 下游戏自身渲染能力只有约 72–98 FPS（随场景波动），`720p` 下低于 120 FPS 上限才回到 120 FPS。原生档位在会话最初 20 秒能跑 120 FPS，是当时场景/窗口负载较轻；切到 1080p 后进入重负载场景，再切回原生仍受游戏 GPU 负载限制；切到 720p 像素量骤降后恢复满帧。
4. `send_us≈2740 µs` 是 Moonlight 视频包在单帧内平滑发包的固定耗时，在 720p 下与 `encode_us(≈0.9 ms) + wait_us(≈4.3 ms)` 刚好拼成 8.33 ms 周期（120 FPS），不是当前掉帧原因。

因此该现象属于**游戏在 1080p/原生分辨率下 GPU 负载打满**，而非串流服务端限速。要在 1080p/native 下稳定 120 FPS，需要降低游戏图形负载（检查游戏内「渲染精度/渲染倍率」是否为 1.0，降低阴影/反射/体积雾/抗锯齿等画质项，或开启 FSR/降低流分辨率档位）；若游戏只能跑到 ~90 FPS，可把游戏帧率上限设为 90 以减少抖动。

## 后续实机复测点

- **启动前档位**：例如先在 Web UI 选 860p/720p，再让 Moonlight 以原生 `2556x1178` 开会话；日志应显示 `effective_res` 为缩放后尺寸，`captured DMA-BUF layout changed` 的游戏缓冲宽高也应是缩放后尺寸（如 `1868x860`/`1564x720`）。
- **串流中动态切档**：例如原生会话中切 1080p/720p，再切回原生；日志应为 `hot-switched stream encode scaling (compositor/game resolution unchanged)`，`game_render_res` 始终是启动时的尺寸，不出现 `updated virtual wl_output mode` 或游戏缓冲宽高变化，帧率不应因游戏重配分辨率而下降；画面应正常缩放且无彩色横纹。
- 遥测里的 `source_fps` 仍应与游戏实际出帧一致；`encode_us` 仍包含等待客户端 dmabuf acquire sync-fd 的时间（游戏 GPU 出帧慢时会变大），真实硬编性能可参考 `compute_us` 与 `benchmark` 结果。

## 涉及文件

- `crates/waydeck-sync/src/pacer.rs`
- `crates/waydeck-server/src/encode/vulkan.rs`
- `crates/waydeck-server/src/encode/mod.rs`
- `crates/waydeck-server/shaders/bgra_to_nv12.comp`
- `crates/waydeck-server/build.rs`
- `crates/waydeck-server/src/session/mod.rs`
- `crates/waydeck-server/tests/linear_dmabuf_encode.rs`
- `~/.config/lutris/games/genshin-impact-cn-1794376024.yml`（用户配置：`gpu: card0 → card1`）
