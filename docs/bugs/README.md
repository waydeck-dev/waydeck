# Bug 记录

这里收录已定位并修复的缺陷排查记录，每篇记录包含：现象、复现方式、排查过程、根因、修复方案与验证结果。

## 索引

- [2026-12-17 串流输出被卡在 ~32 FPS，且串流中切换分辨率档位后服务端停止出帧](2026-12-17-streaming-32fps-pacer-and-dmabuf-linear-resize.md)
- [2026-12-17 XWayland 游戏黑屏：Smithay `sequences_to_ignore` 吞掉所有 X11 事件](2026-12-17-xwayland-black-screen-smithay-sequence-ignore.md)
- [2026-12-17 串流游戏内手柄无输入：Wine `winedevice` 未枚举虚拟 Xbox 360 手柄（非 GameSir 协议问题）](2026-12-17-wine-virtual-gamepad-enumeration-missing.md)
- [2026-12-18 HDR10 串流下 OSD 控件文字发灰发虚：文字预乘 alpha 漏乘 255 + 203-nit PQ 映射压暗 UI](2026-12-18-hdr-osd-text-washed-out.md)
- [2026-12-18 Moonlight 启动 Steam Big Picture 更新后串流退出：wayland-backend 对象销毁路径 panic](2026-12-18-steam-bigpicture-stream-exit-on-launch.md)
- [2026-12-18 Moonlight 申请码率 4/5 Mbps 时服务端显示 7 Mbps 且实际峰值超过 10 Mbps：OSD 临时抬码 + 未按总预算扣除 FEC/音频](2026-12-18-moonlight-bitrate-overshoot-osd-boost.md)
- [2026-12-18 浮动工具栏按钮固定在右边缘无法拖动，且点开菜单后停在边缘不收回：命中区过小 + 吸附阈值余量不足丢失停靠态](2026-12-18-osd-toolbar-drag-and-retract.md)
- [2026-12-18 Steam 启动《赛博朋克 2077》黑屏/卡加载：XWayland 瞬时辅助窗口抢占 Direct Scanout 目标](2026-12-18-cyberpunk-helper-window-steals-scanout.md)
- [2026-12-19 赛博朋克 2077 在 Waydeck 串流中 0 帧冻结（有声音无画面）：Smithay XWM 把 `_NET_ACTIVE_WINDOW` 写成根窗口，Wine 将全屏游戏标记为 Iconic](2026-12-19-cyberpunk-2077-waydeck-stream-zero-frame.md)
- [2026-12-21 赛博朋克 2077 串流高延迟（46–66.7 ms）与帧率受限排查：异步 `sync_fd` + 1 帧重叠背压 + 移除 `PROTON_NO_NTSYNC=1`](2026-12-21-cyberpunk-2077-high-latency-async-syncfd-and-ntsync.md)
