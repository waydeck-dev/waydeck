# 2026-12-18 Steam 启动《赛博朋克 2077》黑屏/卡加载：XWayland 瞬时辅助窗口抢占 Direct Scanout 目标

## 现象

- 串流中通过 Steam 启动《赛博朋克 2077》：先经过 REDlauncher 点击开始，游戏窗口出现后画面全黑但能听到游戏声音。
- 退出 Moonlight 串流再重新连接：仍能听到声音，但画面一直停在之前的黑屏/加载画面，不再更新。
- 本次 X11 事件工作正常（`map_window_request`、`surface associated`、`promoting to top` 均有日志），与 2026-12-17 的 `sequences_to_ignore` 问题（X11 事件全部被吞）不是同一根因。

## 环境

- `waydeck-core 0.2.3`（分支 `feat/desktop-capture`，`waydeck.service` 以 `--mode compositor --transport moonlight` 运行）
- Smithay 0.7.0，XWayland `:1`，AMD RX 9070 GRE（RADV），虚拟输出 `WAYDECK-1`
- Steam Big Picture 启动，游戏通过 Proton（GE-Proton11-12）运行，Steam 客户端与游戏均在 XWayland 上

## 复现与现场证据

1. 20:57:10.602–10.680：`Cyberpunk 2077` 窗口（`161480705`，`class=steam_app_1091500`）完成 `map_window_request` 与 `surface associated`，被设为 active，随后连续出帧：`frames_sent=21167`（`fps=36.0`, `source_fps=36.0`）。
2. 20:57:12.222：一个无标题、无 class 的 override-redirect 辅助窗口 `58720260` 被创建并 `associated; promoting to top`。
   - 20:57:13 的遥测：`frames=21168 fps=0.5 source_fps=0.5` —— 只额外提交了 **1 帧**（该辅助窗口映射时的初始空白缓冲）；
   - 之后直到 20:58 重连前：`frames=21168 fps=0.0 source_fps=0.0`，`source_fps` 恒为 0，串流画面冻结在最后一帧。
3. 之后每隔数秒又反复出现一批 `class=steam_proton` / 空标题的 override-redirect 窗口（Steam overlay / gameoverlayui、CEF helper 等），同样被 `promote_x11` 推上栈顶成为 active surface，但都不会持续提交内容帧。
4. 退出重连后（session 8、9），`frames_sent` 仍为 21168，说明冻结的是合成器的活动目标选择，不是 Moonlight 会话本身。

## 排查过程

1. 圈定帧源：串流 telemetry 中 `frames_sent` 与 `source_fps` 同时归零，说明 `HeadlessCompositorHandle::tick_and_capture()` 持续返回 `None`，`capture` 没有错误也没有超时。
2. 关联窗口事件：归零时间点与 override-redirect 辅助窗口 `58720260` 的 `surface_associated → promote_x11 → ensure_focus → active_surface` 完全重合。
3. 代码确认：`CompositorStateInner::ensure_focus()` 原先只按 `window_stack` 从后往前找第一个有 `wl_surface` 的窗口当作 `active_surface`，不判断该窗口是否真的提交过画面内容；`promote_x11()` 对所有映射/关联的窗口无条件入栈（仅过滤小于 64×64 的 OR 窗口）。
4. 用隔离调试会话做了合成复现（C/Xlib）：
   - 窗口 A（1024×600）每 16 ms 重绘；
   - 1.5 s 后映射 override-redirect 窗口 B（同尺寸，映射后不再绘制）；
   - 旧逻辑：B `associated` 后立刻成为 active，`total_commits` 停在 46，此后 A 持续绘制但捕获帧数不再增长，与线上现象一致（B 映射时的首帧提交也正是线上那 1 帧 `0.5 fps`）。
5. 又发现补上“只允许提交过内容的窗口当 active”后仍有一个反例：合成窗口 B 映射时会提交一次初始缓冲（XWayland 为 OR 窗口初始化空白内容），提交一次后静默；它拿过一次 active 后便永远不下台。线上 `source_fps=0.5` 随后归零正说明 Steam 的辅助窗口也是“映射时一次提交，随后静默”。

## 根因

`waydeck` 的合成器是“单窗口 Direct Scanout”模型：`active_surface` 决定采集谁。原实现的 `ensure_focus()` 只看窗口栈里谁最新、谁有 `wl_surface`，把“窗口映射/关联”等同于“该窗口开始显示”。

但 XWayland（Steam UI/CEF/Proton overlay/IME/空 class 辅助窗口）会在游戏全屏时映射大量 override-redirect 窗口：

- 它们可能根本没有内容帧（0 次提交），也可能只在映射时提交 1 帧初始空白缓冲，随后永久静默；
- 它们一旦被 `promote_x11` 推上栈顶，就把 `active_surface` 抢走；真正在持续出帧的游戏窗口提交被当作“非目标”直接释放丢弃；
- 旧逻辑没有任何“活动度”判断与回退，`active_surface` 从此卡在这个静默窗口上，采集永远返回 `None`（`frames_sent`、`source_fps` 归零），串流画面定格在最后一帧，而游戏音频线程/进程仍在运行 → “黑屏/卡加载但有声音”，重连也无法恢复。

## 修复方案

文件：`crates/waydeck-server/src/compositor/mod.rs`

1. **解耦“显示目标”与“输入焦点”**
   - `active_surface`（Direct Scanout 采集目标）改为粘性、由内容活动度驱动切换，不再因窗口映射/关联而切换；
   - 新映射的真实窗口立即获得临时输入焦点/激活（`configure` + `set_fullscreen` + `set_activated` + `raise_window` + 键盘焦点），避免 Wine/Proton/DXGI 窗口因“不被 WM 激活”而不开始加载/渲染；辅助窗口不参与焦点候选；
   - `apply_focus()` 拆分为 `surface_changed` 与 `focus_changed` 两部分独立处理：只换焦点时不再清空已采集的待发帧；活动度驱动的切换只改扫描目标，不改输入焦点。

2. **过滤瞬时 XWayland 辅助窗口**（`is_transient_x11_helper_parts()`）
   - 规则：`title` 或 `WM_CLASS` 为空、`title == "Default IME"`、或 `class == "steam_proton"` 视为辅助窗口（样本来自 2026-12-18 的日志，含 `steam_proton`、`Default IME`、`rundll32`、空标题/空 class 的 `steam_app_1091500` 辅助窗口）；
   - 辅助窗口不拿临时焦点、不进入 `consider_active_switch()` 候选、`ensure_focus()` 兜底时排在真实窗口之后；
   - 真实游戏/启动器/对话框（如 `Cyberpunk 2077 (C) 2020 by CD Projekt RED` / `steam_app_1091500`、`REDlauncher`）保持为焦点与扫描候选。

3. **跟踪每个根表面的内容提交活动度**
   - 新增 `surface_activity: HashMap<ObjectId, SurfaceActivity>`（`last_commit_us`、`burst_start_us`、`burst_commits`），`record_content_commit()` 记录真实内容帧；
   - 只有尺寸 ≥ 64×64 的真实缓冲（`buffer_has_content()`，DMA-BUF 或 SHM）才算内容提交；
   - 在 `commit()` 的非目标分支先对缓冲做只读预判（不消费缓冲）：若本次提交是内容且所属窗口满足切换条件，先切换 `active_surface`，再按目标分支正常消费并采集这一帧。

4. **切换判据（`should_switch_active()`）**
   - 无存活 `active_surface`（启动/上个窗口关闭）：允许切换；
   - 当前 `active_surface` 已空闲（`ACTIVE_IDLE_US = 150 ms` 内无内容提交）：任何真实窗口的内容提交都可接管（静态对话框切换、以及辅助窗口/一次性窗口抢占后的自愈；此路径不改变输入焦点，正在加载的游戏不会被反激活）；
   - 当前 active 仍在持续出帧时，只允许栈位更高的真实窗口接管，且满足：该窗口已持有临时焦点（新游戏/启动器首帧）或 burst 内已提交 `SUSTAINED_COMMITS = 3` 帧（`SUSTAINED_WINDOW_US = 500 ms`）；
   - 无焦点且下方栈位的后台窗口不会抢走正在出帧的 active。

5. **XWayland 与合成器使用同一 GPU（`DRI_PRIME`）**
   - `XWayland::spawn` 时根据 `--drm-device`（经 `/sys/class/drm/<node>/device` 解析 PCI 地址）设置 `DRI_PRIME=pci-DDDD:BB:DD.F`，保证 glamor 与合成器/编码器在同一块 GPU 上；
   - 同时修复了本机服务配置：`~/.config/systemd/user/waydeck.service` 的 `ExecStart` 增加 `--drm-device /dev/dri/renderD128`（本机 `renderD128` 为 AMD RX 9070 GRE，`renderD129` 为 Intel 核显）。
   - 部署时同步更新 `~/.local/bin/waydeckd`、`~/.local/bin/waydeck-core`、`~/.local/bin/waydeck-probe`。

6. `ensure_focus()` 兜底从“栈顶有 `wl_surface` 者”改为“真实窗口优先：有内容提交 > 栈顶 > 辅助窗口有内容 > 辅助窗口栈顶”，并清理 `surface_activity` 中已不在窗口栈的条目。

## 验证（2026-12-19）

- 单元测试：`cargo test -p waydeck-server --lib` 共 **49 passed**，含新增回归测试：
  `one_shot_unfocused_window_above_live_game_does_not_steal`、`focused_new_window_takes_over_on_first_content_frame`、`sustained_new_window_above_live_game_takes_over`、`background_window_below_live_game_never_steals`、`idle_active_hands_off_to_painting_window`、`transient_x11_helper_classification`。
- 合成 X11 复现（`/tmp/xtest_steal`，经 MCP `start_debug_session`）：
  - `junk`（主窗口持续重绘 + 1.5 s 后映射只提交初始帧的 OR 辅助窗口）：修复后 active 始终为主窗口 `MAIN`，commits 持续增长；
  - `paint`（新窗口映射后持续重绘）：active 正常切到新窗口；
  - `idle`（主窗口先停止重绘，再映射只提交初始帧的窗口）：active 正常切到新窗口。
- 构建与部署：`cargo build --release --bin waydeckd --bin waydeck-core --bin waydeck-probe` 成功，已同步到 `~/.local/bin/` 并经 `systemctl --user try-restart waydeck.service` 重启；服务 active，`/api/status` 正常；调试会话的 XWayland 环境为 `DRI_PRIME=pci-0000:04:00.0`，打开的渲染节点为 `renderD128`（与合成器一致）。
- 真实 Steam → REDlauncher → Cyberpunk 2077 会话（隔离调试会话 `start_debug_session`）：到了游戏窗口**存在但尚未产出任何内容帧**的阶段（游戏 `Cyberpunk2077.exe` 单核满载进行 vkd3d 管线缓存重编译，耗时 > 8 分钟；该阶段正在出帧的 Steam/REDlauncher 窗口不会被抢占，符合预期）。**尚未在本次会话中等到游戏主画面并截到真实游戏帧**，游戏加载完成后的真机出帧与本修复的最终效果仍需用户在真实 Moonlight 串流里确认。
- 另外观察到：在隔离调试会话里（与本次修复无关的既有现象），Cyberpunk 的 `vkEnumeratePhysicalDevices failed` / `BInit - Unable to initialize Vulkan!` 间歇出现在 Proton 内的 Steam/Helper 进程日志中，但游戏本体 `Cyberpunk2077.exe` 已绑定并打开 `renderD128` 与 `renderD129`（Vulkan 初始化成功），加载阶段仍在进行，建议后续单独排查该日志噪声。

## 经验

- “单窗口采集/直通”模型下，`map/associate` ≠ `display`：新窗口映射只应影响输入焦点/激活，采集目标必须以真实内容帧和活动度为依据。
- XWayland 辅助窗口（override-redirect、空标题/class、`steam_proton`）常常“映射即一次性提交空白帧然后静默”；`source_fps` 出现恰好 0.5（一帧/2s 窗口）随即归零，是这种窗口抢帧的典型指纹。
- 修复切换逻辑时还要兼顾“旧逻辑依赖映射时立即激活”的外部副作用：Wine/Proton 游戏窗口若迟迟不被 WM 激活，可能停留在加载/不提交首帧，必须把“激活”和“显示切换”拆开处理。
- 对存在跨帧状态的过滤/选择逻辑，用可控制映射时序的合成 X11 程序复现非常高效；把判定抽成纯函数后可直接做单元测试。
