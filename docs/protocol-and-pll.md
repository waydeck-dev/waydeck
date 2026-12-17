# 传输协议与 Virtual VSync 软件 PLL 设计

## 一、为什么不用 Moonlight / RTSP / TCP

1. **Moonlight / GameStream 协议限制**：握手走 HTTPS/RTSP 状态机，视频包缺乏精细的帧生成阶段时间戳（渲染完成时刻、编码完成时刻），也没有标准化回传客户端 `DisplayLink` 真实上屏相位误差的通道，无法驱动服务端 PLL 调频调相。
2. **TCP / QUIC 流式队头阻塞（HOL Blocking）**：实时游戏帧要求“宁可单帧快速修复或跳过，绝不因 20ms 前一个丢包阻塞后续所有新帧”。因此媒体与输入均建立在 **裸 UDP（带自定义轻量可靠控制与可插拔加密）** 之上。

---

## 二、4 通道自定义 UDP 帧设计

所有数据包共享统一的 12 字节精简包头：

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
| Ver(4)|Ch(4)  |  Flags (8)    |          Session ID           |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        Sequence Number                        |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                     Sender Timestamp (us, low32)              |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

### 通道定义

| Channel | 名称 | 可靠性策略 | 载荷与关键字段 |
| --- | --- | --- | --- |
| `0` | **Control & Clock Sync** | 应用层 ACK 重传 | 会话握手（协商分辨率、FPS、色彩格式、码率）、双向 4-timestamp 时钟测距、**VSync 相位遥测反馈** |
| `1` | **Video Stream** | 不可靠 + **自适应 FEC + NACK/恢复帧** | `frame_id`, `slice_idx`, `slice_count`, `fec_k`, `fec_m`, `frame_flags (IDR / IntraRefresh)`, `render_done_us`, `encode_done_us`, Annex-B 负载 |
| `2` | **Audio Stream** | 不可靠（2.5/5ms 极小帧） | `sample_idx`, `pts_us`, Opus CBR 帧 |
| `3` | **Input & Feedback** | **高频幂等状态 + 增量冗余** | 500~1000Hz 键鼠增量/绝对坐标/按键位图 + 标准 Xbox 手柄状态（双摇杆/扳机/按键）；反向回传左右马达震动强度 |

---

## 三、全链路时钟同步与软件 PLL 算法

### 1. 双向时间基准对齐（Clock Offset Estimation）

由于服务端（`archlinux`）与客户端（`MacBookAir`）拥有各自独立的单调时钟，服务端不直接信任客户端的绝对时间，而是通过 Channel 0 周期性交换 4 个单调时间戳（微秒）：

- `t1`：客户端发送 `ClockPing` 时的客户端单调时间
- `t2`：服务端收到 `ClockPing` 时的服务端单调时间
- `t3`：服务端发出 `ClockPong` 时的服务端单调时间
- `t4`：客户端收到 `ClockPong` 时的客户端单调时间

链路往返延迟与时钟偏移为：
- `RTT = (t4 - t1) - (t3 - t2)`
- `offset = ((t2 - t1) + (t3 - t4)) / 2`（取 RTT 最小滑动窗口中的低抖动样本平滑滤波，过滤 Wi-Fi 突发队列尖峰）

### 2. 客户端上屏相位上报（仅支持该能力的原生协议客户端）

> 当前第一优先级客户端为原版 Moonlight，其协议不包含上屏相位反馈；在 Moonlight 下服务端停用积分项，退化为按目标刷新率平稳释放的固定节拍。以下机制仅在启用 `VSYNC_PHASE_FEEDBACK` 能力的原生协议通道（实验性 `NativeUdpTransport`）下生效。

支持该能力的客户端在每次渲染周期提交上屏帧时，采集：
- `target_vsync_ts`：本次或下一次目标上屏时间（转换至服务端时钟域）
- `frame_ready_ts`：本帧完成网络组帧与 `VideoToolbox` 硬解的时间戳
- `margin_us = target_vsync_ts - frame_ready_ts`（本帧距离错过显示器 VSync 还剩多少安全余量）
- `decode_us`、`net_oneway_us`、`jitter_p95_us`

### 3. 服务端 Virtual VSync 软件 PLL

假设目标刷新率为 `60 Hz`（周期 $T_0 = 16666.7\ \mu s$），设定目标安全余量：
$$\text{margin}_{\text{target}} = \max(2000\ \mu s,\ 1.5 \times \text{jitter}_{p95})$$

当客户端反馈的实际余量 $m$ 偏离目标值时，定义相位误差：
$$e = \text{margin}_{\text{target}} - m$$

- 若 $e > 0$（帧到达客户端太晚，贴近甚至错过 VSync 截止线）：服务端需要**提前**一点唤醒游戏渲染下一帧，即本周期虚拟 VSync 间隔略微缩短：
  $$T_{\text{next}} = T_0 - \text{clamp}(K_p \cdot e + K_i \sum e,\ -\Delta_{\max},\ +\Delta_{\max})$$
- 若 $e < 0$（帧提前太久到达，在客户端等了超过半帧才上屏，白白增加输入延迟）：服务端将本周期虚拟 VSync 间隔略微拉长，使交付点向 VSync 前 `2~3ms` 贴近。
- **平滑限幅 $\Delta_{\max}$**：每帧调整幅度限制在周期的 $\pm 1\% \sim 2\%$（约 `±250 us/帧`），游戏本身完全感知不到帧率波动，却能在 1 秒内完成跨设备晶振漂移锁定，把端到端排队缓冲压到 **0~1 帧以内**。

---

## 四、弱网与丢包处理（告别“掉一帧卡一秒”）

1. **禁止周期性大 IDR 关键帧**：传统 1~2 秒一个的 IDR 帧体积可达 P 帧的 5~10 倍，在 5GHz Wi-Fi 或 Tailscale 链路上极易瞬间塞满发送队列造成几帧连卡。Waydeck 仅在连接建立或收到明确重置请求时发 IDR，正常流中通过分片级 FEC + **`Intra-Refresh`**（渐进宏块/CTU 刷新）平滑码率曲线。
2. **Slice / FEC 自适应**：局域网 5GHz/有线直连（RTT < 3ms，丢包 ≈ 0%）下默认仅开极低开销（如每帧 1~2 个 XOR 恢复包），仅在检测到真实丢包上升时动态提高 FEC 比率与触发 `NACK`/参考帧刷新。
3. **客户端迟到帧策略**：一旦某帧完整到达并硬解完成，若未落后最新帧，**哪怕略微错过了原本预定的 VSync 槽位，也在下一次显示周期立即展示**，并同时把正相位误差送回服务端 PLL 纠偏，绝不人为堆积 2~3 帧旧缓冲（Moonlight 客户端自身即遵循该低延迟呈现策略）。

---

## 五、`SessionTransport` 抽象与客户端能力协商（第一优先级：Moonlight）

**原版 Moonlight 是 Waydeck 的第一优先级客户端**：服务端核心（合成、编码、音频、输入）只面向统一的 `SessionTransport` 接口交互，由 `waydeck-compat-moonlight` 官方前端接入 Moonlight / GameStream 协议，并通过能力位（`TransportCapabilities`）动态决定是否启用高级特性。原生 UDP 传输仅作为协议预研/实验性通道保留。

### 1. 能力分级与优雅降级矩阵

| 能力维度 | 第一优先级：Moonlight / GameStream 前端 | 实验性：Waydeck 原生 UDP 通道 |
| --- | --- | --- |
| **宿主渲染与硬编** | `smithay` Direct Scanout + Vulkan Compute + `hevc_vulkan`（~2ms 零拷贝） | 完全一致（共享同一核心管线） |
| **视频编码格式** | HEVC / H.264 / AV1（按 Moonlight 握手协商） | HEVC（420f / P010）、可选 AV1 |
| **帧节拍调度** | **宿主固定节拍（Free-Run / Fixed Period）**，按目标刷新率平稳释放 `wl_surface.frame` | 可选 Virtual VSync PLL（按客户端 `margin_us` 动态调频调相） |
| **关键帧与抗丢包** | 标准 Moonlight RS-FEC + 按客户端 IDR 请求触发关键帧 | 自适应 XOR/FEC + `Intra-Refresh` |
| **音频与外设** | PipeWire + Opus；映射 ENet 控制/输入包至同一虚拟 seat / uinput 会话 | PipeWire + Opus（2.5/5ms）；高频键鼠 + Xbox 手柄 + 震动 |
| **遥测与诊断** | 保留宿主侧统计（编码耗时、帧率、码率、丢包/请求计数）并通过服务端内嵌 OSD 展示 | 5 段延迟（`render/encode/net/decode/margin`）与 PLL 偏移曲线 |
| **安全与配对** | 标准 GameStream HTTPS TLS + PIN 配对流程 | 局域网明文 PoC（未启用产品化） |

### 2. 设计约束：不让兼容层污染主协议
1. **独立的 Crate 边界**：所有 HTTPS/RTSP/ENet/RTP 与 RS-FEC 适配逻辑隔离在 `waydeck-compat-moonlight`（可选 Cargo Feature），不进入 `waydeck-proto` 与 `waydeck-sync`。
2. **协议无关的编码输出**：`waydeck-encode` 输出带时间戳的 Annex-B 帧单元与控制事件（`request_idr`、`set_bitrate`），由各自 `SessionTransport` 实现决定如何封包与重传。
3. **PLL 控制器安全旁路**：当 `TransportCapabilities::vsync_phase_feedback == false` 时，`FramePacer` 自动停用积分项（避免无反馈风吹积分饱和），退化为高精度单调定时器驱动的固定周期节拍。
