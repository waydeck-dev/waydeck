# 2026-12-18 HDR10 串流下 OSD 控件文字发灰发虚

## 现象

Moonlight 以 `P010Bt2020`（`hdr=true`）串流时，游戏画面清晰锐利，但服务端 OSD 浮动工具栏（主菜单、虚拟键盘）的字体明显发虚、发灰：白色标题最大亮度仅约 0.69，蓝色高亮按钮上的白字变成深灰蓝色；而同一条编码链路输出的 SDR 画面下文字却正常。

## 复现方式

1. 服务端以 HDR10（`--pixel-format p010-bt2020` / Moonlight 协商 `P010Bt2020`）启动串流会话。
2. 打开 OSD 主菜单，抓取客户端画面。
3. 用 `VideoEncoder` + `OverlayFrame` 在程序中编码一帧 HEVC（P010Bt2020）并用 FFmpeg 解码，同样复现灰字。

## 排查过程

- 对比 CPU 渲染原始 RGBA 画布：文字为纯白 `(255,255,255)`、锐利，排除字体/光栅化问题。
- 用同一帧分别走 SDR（`Nv12FullBt601`）与 HDR（`P010Bt2020`）编码链路：SDR 白字锐利，HDR 复现出与用户截图一致的灰字与灰蓝底，锁定问题在 HDR 叠加分支。
- 逐像素检查原始 RGBA，发现白色文字像素是 `(255,255,255,1)`——**alpha 只有 1 而非 255**，违反预乘 RGBA 约束。
- 追踪 SDR 之所以正常：着色器 `ov.rgb / ov.a * ov.a` 的反预乘与再预乘恰好抵消，掩盖了错误 alpha；HDR 分支对反预乘结果做了 sRGB→线性→PQ 转换与 clamp，把 255 截断为 1，再乘 `ov.a = 1/255`，文字对比度塌陷。

## 根因

`crates/waydeck-server/src/osd/render.rs` 中 `draw_text` 手动写入预乘 RGBA8 时，RGB 通道按 0..255 计算，但 alpha 通道写成 `ca * a`（`ca`、`a` 均为 0..1），漏乘 255，导致所有文字 alpha 只有 1/255。此外，HDR10 PQ 下把 UI 的 203-nit SDR 参考白映射到 PQ ≈0.58，客户端 tone-map 后约为 0.69 灰，而游戏 HDR 高光接近纯白，进一步放大了控件灰暗感。

## 修复方案

1. `draw_text` 的 alpha 计算改为 `ca * 255.0 * a`，保证预乘 RGBA 合法（文字 alpha = 255）。
2. `shaders/bgra_to_nv12.comp` 的 `apply_overlay` 去掉 HDR10 PQ 下 203-nit 物理亮度映射：UI 以显示空间设计色直接作为 PQ 码值叠加，白字 → 满 PQ 码值（客户端 tone-map 后亮白），暗色面板底 → 低 PQ 码值（仍深暗），保持设计的对比度。

## 验证结果

- 新增单元测试 `rendered_panel_has_opaque_background_and_bold_bright_text` 中的预乘不变量断言（`alpha >= max(R,G,B) - 2`），`cargo test --workspace` 全绿。
- 用 `VideoEncoder` 分别以 `P010Bt2020`（HDR10 PQ）与 `Nv12FullBt601`（SDR）编码 OSD 帧并 FFmpeg 解码：HDR 下标题与高亮按钮文字恢复纯白锐利、暗底保持深色，SDR 无回归。

## 后续：白绿配色与 HDR 眩光（同日）

修复 alpha 后实机反馈黑蓝配色（深黑底 + 满码值白字 + 高饱和亮蓝）在 HDR 游戏高光旁过于晃眼。随后将 OSD 改为柔和白绿配色（浅白绿底 + 深墨绿字 + 中等亮度绿强调），并让 `apply_overlay` 在 HDR10 PQ 分支对 UI 显示码值做线性缩放 `ui *= SDR_WHITE_PQ`（约 0.58，203-nit 上限，与软件光标一致）——与最初被移除的「sRGB→线性→BT.2020→PQ 映射」不同，线性码值缩放不会抬亮暗部，因此既保住文字对比度，又消除了满码值白板眩光。详见 `docs/features/floating-toolbar.md` 第八节。
