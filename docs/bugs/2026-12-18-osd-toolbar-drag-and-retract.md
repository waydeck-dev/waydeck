# 2026-12-18 浮动工具栏按钮固定在右边缘无法拖动，且点开菜单后停在边缘不收回

## 现象

- 服务端 OSD 浮动按钮始终贴在屏幕最右侧垂直居中位置，按住拖动没有任何移动反馈，像被固定住。
- 第一次点击按钮打开主菜单后，即使按钮看起来仍在屏幕边缘，关闭菜单后它也不会收回为「50% 缩进屏幕 + 半透明」的停靠形态，而是继续保持完整可见、不透明。

## 复现方式

1. 以原生协商分辨率（如 `2556x1178`）建立串流会话，默认按钮停靠在右边缘半隐、45% 不透明。
2. 试图从右边缘半隐按钮处按下并拖动。
3. 点开主菜单（或带轻微指针抖动点击按钮）后点击菜单外区域关闭。

## 排查过程

- 在单元测试与合成器集成测试中直接注入按下/移动/抬起事件，状态机与输入路由本身可以完成拖动与收起，说明问题出在真实输入落点与状态边界条件，而非 Vulkan 覆盖层。
- 核对几何：停靠态的按钮圆心就在屏幕右边界上（`x = w`），只有左半圆约 `30u` 宽可见；命中测试使用原始绘制圆半径 `r`，触摸/鼠标落点稍有偏差（例如 `2556x1178` 下点在西侧 `r + 6u` 处）就完全漏过，按下事件被转发给游戏，自然「拖不动」。
- 核对停靠判定：`near_edge` 吸附阈值是 `r * 1.6`，而按钮被点开显现后的停靠位内缩量已经是 `r + 12u ≈ 1.4r`，只剩约 `0.2r`（1178p 下约 6px）余量。只要点击/拖动时指针向内抖动或拖动超过约 6px，松手时 `near_edge` 返回 `None`，状态机把 `dock` 清为 `None`。此后按钮转为自由悬浮态（按设计自由态始终不透明），即使它就在屏幕边缘，关闭菜单也只会看 `dock.is_none()` 而不会收回；而该位置会跨会话保留，导致后续每次串流都停在边缘不收回。
- 另发现点击判定阈值 `4u` 过小，触摸/鼠标点击的轻微抖动会被当成拖动；且 OSD 在静止画面上的重绘催促节流为 60ms，拖动时刷新仅约 16Hz。

## 根因

1. `UiLayout::button_contains` 仅按绘制圆半径判定，半隐停靠按钮在屏幕内的可点区域过小，实机容易按空。
2. `near_edge` 吸附阈值相对停靠显现内缩量余量过小，轻微向内移动即丢失 `dock`；`close_panel` / `reset_inputs` 在 `dock = None` 时不做边缘重新判定，导致边缘处的自由按钮永远不收回。
3. 拖动启动阈值 `4u` 过小，点击抖动易误判为拖动。
4. 静态画面 OSD 重绘催促间隔 60ms 偏大。

## 修复方案

- `osd/layout.rs`：`DOCK_SNAP_FACTOR` 由 `1.6` 提高到 `2.2`；新增 `BUTTON_HIT_SLOP = 10u`，`UiLayout::button_contains` 使用 `button_r + 10u` 作为命中半径。
- `osd/mod.rs`：新增 `DRAG_SLOP_FACTOR = 8.0` 作为拖动启动阈值；新增 `settle_edge_dock()`，在 `close_panel`、`reset_inputs`、`on_screen_resize` 后把位于边缘吸附区内的按钮重新停靠，并统一把 `revealed` 复位为 `false`，保证关闭/收起后回到 50% 隐藏半透明形态。
- `session/mod.rs`：静态画面 OSD 重绘催促间隔由 60ms 降为 16ms，拖动时刷新更跟手。
- 同步更新 `docs/features/floating-toolbar.md` 的交互说明与第九节。

## 验证结果

- 新增单元测试：
  - `docked_button_tolerates_tap_slop_and_jitter_then_retracts_on_close`（命中余量内点按 + 抖动打开菜单，关闭后收回半透明）；
  - `dragging_docked_button_inward_still_redocks_when_near_edge`（停靠按钮向内拖 30px 松手仍吸附并收回）；
  - `free_button_drag_redocks_at_edge_and_menu_close_retracts_edge_adjacent_button`（拖动到中间自由悬浮、拖回边缘重新停靠，以及边缘自由态关闭菜单后重新停靠收回）。
- 新增合成器集成测试 `osd_toolbar_drags_and_retracts_via_compositor_input`：经 `HeadlessCompositorHandle` 注入绝对指针事件，验证从右边缘拖动到屏幕中部、再拖回边缘重新停靠、带抖动点按打开菜单、点击外部收回半透明停靠态。
- `cargo test -p waydeck-server --lib osd::tests` 20 项全绿，`cargo test -p waydeck-server --test osd_compositor_input` 2 项全绿。
