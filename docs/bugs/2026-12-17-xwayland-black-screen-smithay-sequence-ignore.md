# 2026-12-17 XWayland 游戏黑屏：Smithay `sequences_to_ignore` 吞掉所有 X11 事件

## 现象

通过 Lutris 启动《原神》串流时只有声音、画面全黑；退出重连后画面停在加载界面。原生 Wayland 应用和 Wayland 游戏正常出帧，只有 XWayland（Proton / Wine / X11）窗口无法显示。

## 环境

- waydeck-server 0.2.0（`/home/hao/projects/waydeck-dev/waydeck`，未提交改动包含 MCP 调试会话功能）
- Smithay 0.7.0，XWayland（`:1`），AMD RX 9070 GRE（RADV）
- Arch Linux，`waydeck.service` 以 `--mode compositor --transport moonlight` 运行

## 复现方式

1. 通过 Web MCP 端点 `http://127.0.0.1:47990/mcp` 启动隔离调试会话（`start_debug_session`，`app_id=lutris`），模拟点击启动原神。
2. 或直接对运行中的服务触发任意 X11 客户端：`DISPLAY=:1 glxgears`。
3. 观察到 XWayland 客户端已创建窗口但 `map_state=0`（始终未映射），合成器日志中没有任何 `XwmHandler::new_window` / `map_window_request`，`total_commits` 也可为 0（仅 Lutris Wayland 窗口出帧时非 0）。

辅助观察：

```bash
# 窗口存在但没有被 WM map
DISPLAY=:1 timeout 3 glxgears >/dev/null 2>&1 &
DISPLAY=:1 xprop -root _NET_CLIENT_LIST      # 无该窗口
```

## 排查过程

1. `journalctl --user -u waydeck` 显示 XWayland 成功启动并挂上 `X11Wm`：
   `XWayland ready and X11Wm attached display=:1`，但之后没有任何窗口事件回调。
2. X11 根窗口事件掩码正常（`0x780000` 包含 `SubstructureRedirect` / `SubstructureNotify` / `PropertyChange` / `FocusChange`），`_NET_SUPPORTING_WM_CHECK` 等 EWMH 属性也已写入，说明 `X11Wm::start_wm` 初始化本身成功。
3. X11Wm 的事件线程存活且阻塞在 `poll()`（`ppoll`）；`glxgears` 执行时其上下文切换次数增加，说明事件确实通过 XWayland 的 `-wm` socket 送达并进入了 `X11Source` 的 calloop channel。
4. 临时以 `RUST_LOG='info,smithay::xwayland::xwm=debug'` 单独启动服务复现，看到第一现场：

   ```text
   DEBUG ... Got X11 event event=CreateNotify(...) should_ignore=false
   DEBUG ... Got X11 event event=MappingNotify(...) should_ignore=false
   DEBUG ... Got X11 event event=RandrNotify(...) should_ignore=true
   DEBUG ... Got X11 event event=CreateNotify(...) should_ignore=true
   DEBUG ... Got X11 event event=MapRequest(...) should_ignore=true
   ```

   从 `XWayland ready` 后紧接着的 `set_randr_primary_output` 引发 `RandrNotify` 开始，所有后续事件都被标成 `should_ignore=true`。

## 根因

Smithay 0.7.0 的 `X11Wm::set_randr_primary_output()` 在真正发送 `RandRSetOutputPrimary` 请求时，会把该请求的序列号压入 `X11Wm::sequences_to_ignore`，用于过滤此次操作触发的 `RandrNotify`：

```rust
// smithay-0.7.0/src/xwayland/xwm/mod.rs
let cookie = self.conn.randr_set_output_primary(self.screen.root, output_xid)?;
self.sequences_to_ignore
    .push(Reverse(cookie.sequence_number() as u16));
```

而 `handle_event()` 判断是否忽略事件时，只在该连接「服务端已处理的最后一个请求序列号」大于被忽略序列号后才弹出旧条目：

```rust
while let Some(&Reverse(to_ignore)) = xwm.sequences_to_ignore.peek() {
    if to_ignore.wrapping_sub(seqno) <= u16::MAX / 2 {
        should_ignore = to_ignore == seqno;
        break;
    }
    xwm.sequences_to_ignore.pop();
}
```

X11 事件里的 `sequence` 是该客户端连接「服务端最后处理的请求」的序列号。由于 `X11Wm` 连接在 `set_randr_primary_output` 之后不再发送任何请求，后续由其它客户端触发的事件（`CreateNotify`、`MapRequest`…）仍然携带同一个序列号，恰好等于 `sequences_to_ignore` 里的条目，于是被无限期判定为 `should_ignore=true` 并丢弃，X11 窗口永远无法 map。

该问题由 v0.1.1（commit `8ac0d61`）在启动和 `resize_output()` 中加入 `set_randr_primary_output(Some(&self.output))` 后触发。`waydeck` 的输出名是 `WAYDECK-1`，启动早期若 XWayland 当前 primary 尚未对上，就会实际发出 RandR 请求，从而踩中该 bug；不同 display 实例偶发成功/失败也由此解释。Smithay 0.7.1 中该逻辑未变。

## 修复方案

在 `crates/waydeck-server/src/compositor/mod.rs` 中新增包装函数，并在启动与 `resize_output()` 两处调用点统一使用：

```rust
fn set_randr_primary_output_advancing_seq(xwm: &mut X11Wm, output: &Output) {
    let _ = xwm.set_randr_primary_output(Some(output));
    // 查询 round-trip 推进连接序列号，避免后续事件继续命中 sequences_to_ignore
    let _ = xwm.get_randr_primary_output();
}
```

`get_randr_primary_output()` 会向同一连接发送一次只读查询并等待回复，使该连接的序列号前进到被忽略值之后；之后产生的 X11 事件序列号不再等于被忽略的序列号，`should_ignore` 恢复为 `false`。

同时在排查期间临时开启的 `XWayland::spawn(... Stdio::inherit())` 已还原为 `Stdio::null()`。

> 备注：根因在 Smithay 的 `sequences_to_ignore` 生命周期管理，后续升级 Smithay 时应复核上游是否修复；若已修复可移除该包装函数。

## 验证

1. `cargo build --release --bin waydeck-server` 后安装到 `~/.local/bin/waydeck-server` 并重启 `waydeck.service`。
2. `DISPLAY=:1 glxgears` 触发：
   - 日志出现 `XwmHandler::new_window` → `XwmHandler::map_window_request` → `XWayland surface associated; promoting to top x11_win=4194306`；
   - `xprop -root _NET_CLIENT_LIST` 中能看到该窗口。
3. 通过 MCP 隔离调试会话启动 Lutris 并触发原神启动器，28 秒统计：
   - 窗口列表包含 X11 的「米哈游启动器」及其对话框，截图正常显示启动器界面；
   - `total_commits=47`（`dmabuf=29`、`shm=18`），不再黑屏。

## 涉及文件

- `crates/waydeck-server/src/compositor/mod.rs`
  - 新增 `set_randr_primary_output_advancing_seq()`
  - `run_compositor_loop()` 的 XWayland `Ready` 分支改用该函数
  - `CompositorStateInner::resize_output()` 改用该函数

## 经验

- 遇到「窗口存在但 WM 完全收不到事件」时，先确认 WM 连接本身是否收到事件；X11 `sequence` 是每条连接独立的最后请求序号，配合 Smithay 的 `sequences_to_ignore` 容易产生永久吞事件的问题。
- 对依赖库的内部过滤状态，仅凭 info 日志会被表象（`_NET_SUPPORTED` 已设置、线程存活）误导，打开目标模块的 `debug` 日志可直接定位 `should_ignore=true`。
- 类似「启动后偶发失效、偶发正常」的 X11 问题，优先检查依赖库中与请求序列号相关的缓存/忽略逻辑。
