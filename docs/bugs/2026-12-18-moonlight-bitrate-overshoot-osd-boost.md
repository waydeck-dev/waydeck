# 2026-12-18 Moonlight 申请码率 4/5 Mbps 时服务端显示 7 Mbps 且实际峰值超过 10 Mbps

## 现象

- 在 Moonlight 客户端将串流码率设为 4–5 Mbps 并连接 Waydeck 后，WebUI 顶栏/码率卡片与串流内 OSD 工具栏显示的目标/实时码率升高到约 7 Mbps。
- 客户端侧网络监控观察到实际视频流量明显超过目标值，短时峰值可达到约 10 Mbps。
- 打开浮动工具栏或虚拟键盘后现象更容易复现，收起工具栏后回落。

## 复现方式

1. 启动 `waydeck.service`（Moonlight 传输、Vulkan 编码、OSD 默认开启）。
2. 在 Moonlight 客户端选择 4–5 Mbps 码率并串流；观察日志：
   ```text
   Moonlight RTSP ANNOUNCE parsed ... bitrate_kbps=5000 ... fec_pct=20
   stream telemetry ... bitrate_kbps=5000
   OSD temporary quality boost applied enabled=true effective_kbps=7000
   ```
3. 打开/关闭 OSD 主菜单，观察 WebUI 顶栏码率与抓包/路由器流量。

## 排查过程

1. 查看 RTSP ANNOUNCE 解析：Moonlight 同时发送
   - `x-ml-video.configuredBitrateKbps`：用户在客户端选择的码率（例如 5000）；
   - `x-nv-vqos[0].bw.maximumBitrateKbps`：Moonlight 自行扣除自身 FEC/音频余量后的编码器预算（例如 4000）。
   服务端此前按 SDP 顺序覆盖同一字段，最终把「用户申请总码率」直接当作视频编码码率使用，没有扣除 FEC、音频与协议开销。
2. 抓日志发现打开 OSD 时 `update_osd_quality_boost` 把编码码率从 5000 临时提升到 `5000 × 1.4 = 7000`，且通过 `set_osd_quality_boost` 重新打开编码器；关闭后恢复 5000。这解释了工具栏/服务端显示 7 Mbps。
3. 实际流量超出 7 Mbps 由两层叠加：
   - Moonlight SDP 要求 `minRequiredFecPackets: 2`，每帧即使只有少数数据包也会生成至少 2 个 FEC 校验包；低码率下每帧数据包很少，FEC/包头开销占比远高于标称 20%。
   - 编码器目标本身没有把 FEC 校验包、音频与协议开销纳入总预算，叠加 OSD 抬码和 IDR/大帧 VBV 突发后出现 10 Mbps 短时峰值。

## 根因

1. OSD 展开时临时抬码 `×1.4`（至少 `+2000 kbps`），突破客户端申请上限。
2. Moonlight `configuredBitrateKbps` 被直接当作视频编码目标，没有把总网络预算换算为视频预算；没有考虑 Moonlight 逐帧 RTP 包头、FEC 校验包（尤其 `minRequiredFecPackets=2`）与 Opus 音频开销。
3. WebUI/OSD 的「实时码率」曾使用编码器目标而非实际发送字节数，导致显示值不能反映真实线速率。

## 修复方案

- **删除 OSD 临时抬码**：移除 `encode/mod.rs` 的 `osd_boost_bitrate`、`set_osd_quality_boost` 与 `session/mod.rs` 的 `update_osd_quality_boost` 及全部调用；展开/收起 OSD 不再改变编码码率。
- **明确 RTSP 码率语义**：`waydeck-compat-moonlight/src/rtsp.rs` 分别解析 `configuredBitrateKbps` 与 `maximumBitrateKbps`，优先采用 `configuredBitrateKbps` 作为客户端申请总预算，旧客户端缺省回退到 `maximumBitrateKbps`，不再依赖 SDP 行顺序。
- **逐帧包预算规划**：`session/mod.rs` 新增 `plan_moonlight_budget`：
  - 以客户端申请总码率扣除 Opus 音频码率与上限 500 kbps（10%）的控制/协议预留；
  - 按 Moonlight 包大小（默认 1392 B，线上 1424 B 含 RTP+NV 头）、目标帧率计算每帧可用的整数数据包/校验包数量；
  - 校验包按请求 FEC 百分比逐帧分配；当包预算不足以同时容纳有效视频与校验包时关闭该会话 FEC（同时把 `minRequiredFecPackets` 置 0，避免小帧强制 2 个校验包放大开销）；
  - 视频编码目标按数据包容量并留 10% 编码填充余量，确保平均线速率不超过申请上限；
  - 自适应 ABR 的 FEC 增量被会话 FEC 上限钳制，避免再次突破总预算；WebUI 修改码率/FEC 时重新规划。
- **显示实测总输出**：OSD/WebUI 顶栏、历史曲线与 Tuning 面板的「实时输出」改为按发送字节数统计的视频线速率加上音频估算，并同时显示客户端申请上限；`OsdStats` 字段改为 `bitrate_kbps`（实测总输出）+ `cap_bitrate_kbps`（申请上限）。

## 验证结果

- `cargo test --workspace` 全绿，新增：
  - `configured_bitrate_wins_over_encoder_budget_regardless_of_order`、`legacy_client_falls_back_to_maximum_bitrate`（RTSP 语义与顺序）；
  - `moonlight_budget_keeps_requested_4mbps_cap_at_60_and_120fps`（60/120 FPS 下规划线速率 ≤ 4 Mbps，低包预算时自动关闭 FEC）；
  - `moonlight_budget_respects_high_bitrate_cap_and_keeps_fec`（高码率保留 FEC 且不超上限）；
  - OSD HUD 开关、顶部居中渲染与 HUD 状态刷新单元测试。
- 部署后以 Moonlight 实际连接验证：日志打印 `planned Moonlight network budget`，OSD/WebUI 实测码率不再出现 `×1.4` 的 7 Mbps 抬码；在 4 Mbps 申请下规划目标与实测输出均不超过 4 Mbps（具体值随 FPS/包预算变化）。实际峰值仍会受编码器 VBV 与 IDR 瞬时突发影响，但不再存在持续超上限的抬码与 FEC 预算漏洞。
