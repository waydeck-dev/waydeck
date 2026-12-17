# 2026-12-18 Moonlight 启动 Steam Big Picture 更新后串流退出：wayland-backend 在对象销毁路径上 panic

## 现象

- 客户端：Moonlight 连接 Waydeck 服务端（`waydeckd` + `waydeck-core`）。
- 操作：在 Moonlight 应用列表中选择 **Steam Big Picture** 启动。
- 表现：先是 Steam 的更新检查/验证窗口正常显示在串流画面中；等更新检查结束、真正的 Steam Big Picture 主界面出现时，串流立即断开，客户端退回应用列表。日志中 `waydeck-core` 在界面临近出现的时刻退出，随后被 `waydeckd` 重启。

## 复现方式

服务端稳定运行时，通过管理接口触发与 Moonlight `/launch` 相同的应用启动路径：

```bash
curl -s -X POST http://127.0.0.1:47990/api/apps/launch \
  -H 'Content-Type: application/json' --data '{"app_id":"steam"}'
```

约 10 秒后（Steam 完成更新检查并切换到 Big Picture 主界面时）`waydeck-core` 崩溃退出，串流会话被中断。该问题每次启动均能复现。

## 排查过程

### 1. 排除 Steam 自身退出

`~/.local/share/Steam/logs/console-linux.txt` 与 `~/.local/share/Steam/logs/bootstrap_log.txt` 显示：

```text
Startup - updater built Dec 16 2026 16:39:02
Checking for update on startup
正在检查可用更新...
Manifest download: finished
Download skipped: ... installed version 1797451042
正在验证安装...
Verification complete
Shutdown

Startup - updater built Dec 16 2026 16:39:02
Startup - Steam Client launched with: '.../steamrt64/steam' '-steam-lifetime-fd=3' '-srt-logger-opened' '-gamepadui'
ReexecSteamLinux: re-launching steam in SteamRT runtime
```

Steam 只是按正常流程完成启动阶段并进入真正的客户端主界面；`waydeck_server::apps` 也没有打印 `headless app exited`，说明 `AppManager` 仍认为应用在运行。

### 2. 定位到合成器线程 panic

`journalctl --user -u waydeck.service` 在 Steam 主界面窗口出现的时间点记录了：

```text
thread 'waydeck-wayland' panicked at .../wayland-backend-0.3.17/src/rs/server_impl/common_poll.rs:284:38:
called `Result::unwrap()` on an `Err` value: ()
...
ERROR waydeck_server::compositor: Wayland compositor thread panicked; exiting for supervisor restart is_debug_compositor=false
WARN waydeckd::supervisor: waydeck-core exited; scheduling restart ... reason=exit code 1
```

`compositor/mod.rs` 中已有的 `catch_unwind` 只是把 compositor 线程的 panic 转成整个进程退出，让 `waydeckd` 拉起新进程；它无法保住当前串流会话，也不能阻止 panic 本身。

### 3. 查看 panic 源码

`wayland-backend-0.3.17/src/rs/server_impl/common_poll.rs:278-285`：

```rust
(Some(child_id), Some(child_data)) => {
    if let Ok(client) = state.clients.get_client_mut(client_id.clone()) {
        client
            .map
            .with(child_id.id, |obj| obj.data.user_data = child_data)
            .unwrap();
    }
}
```

请求创建新对象时，backend 会先往 `client.map` 插入占位对象；在用户回调执行期间，该对象可能因为客户端错误/断连、对象被显式 destroy、或收到 destructor 事件（如 `wp_presentation_feedback.presented`/`discarded`）而被从 map 移除。回调返回对象数据后，再执行 `map.with(child_id.id, ...)` 就会得到 `Err(())`，而这里的 `.unwrap()` 直接把整个合成器线程 panic 掉。

相邻分支 `(Some(child_id), None)` 已经对“客户端已死亡/已 killed”的情况做了容忍；`(Some(child_id), Some(child_data))` 分支漏掉了同样的处理。这是上游 `wayland-backend` 的缺陷，Smithay 的 `compositor/presentation` 等回调在 Steam Big Picture 创建窗口/反馈对象时触发了这条路径。

## 根因

`wayland-backend 0.3.17` 在服务端对象创建回调返回后，对已被销毁对象的 `map.with(...).unwrap()` 没有容错，触发未捕获 panic；`waydeck-core` 的合成器线程 panic 后按设计退出进程，导致正在进行的 Moonlight 串流会话被中断。Steam 的更新阶段与 `waydeck` 本身均无异常，问题发生在 Steam 主界面出现时创建 Wayland 对象的路径上。

## 修复方案

1. 将 `wayland-backend 0.3.17` 源码固化到 `waydeck/vendor/wayland-backend/`，在 `server_impl/common_poll.rs` 中把该处 `.unwrap()` 改为忽略已失效对象 ID（丢弃迟到的对象数据），与相邻分支的容错语义一致。补丁说明见 `vendor/wayland-backend/PATCHES.md`。
2. 在工作区 `Cargo.toml` 增加 `[patch.crates-io] wayland-backend = { path = "vendor/wayland-backend" }`，并刷新 `Cargo.lock`；发布/打包从源码快照构建时会自动使用该补丁。
3. 保留合成器线程的 `catch_unwind` 兜底，作为其它未预期 Wayland 后端 panic 的最后保护。

## 验证

- `cargo test --workspace`：`waydeck-proto`、`waydeck-compat-moonlight`、`waydeck-sync`、`waydeck-server` 单元测试均通过；沙箱内无 Vulkan 设备，`e2e_server` 中依赖 GPU 的两个 Vulkan 编码测试因 `vkEnumeratePhysicalDevices failed` 无法运行（与本次修改无关）。
- 重新构建 `waydeckd` / `waydeck-core` / `waydeck-probe`，部署到 `~/.local/bin/` 并重启 `waydeck.service` 后，通过 `POST /api/apps/launch {"app_id":"steam"}` 复测：Steam 完成更新检查并成功创建 `Steam 大屏幕模式` 窗口（`map_window_request ... title=Steam 大屏幕模式 class=steam`），日志中不再出现 `Wayland compositor thread panicked`，`waydeck-core` 保持运行、`/api/status` 显示 `active_app_id=steam`；随后通过 `/api/apps/stop` 正常停止测试会话。

## 涉及文件

- `vendor/wayland-backend/src/rs/server_impl/common_poll.rs`（核心修复）
- `vendor/wayland-backend/PATCHES.md`（补丁说明）
- `Cargo.toml`、`Cargo.lock`（本地 patch 接线与锁定）
- `crates/waydeck-server/src/compositor/mod.rs`（已有 panic 兜底注释与重启逻辑）

## 后续

- 升级 `wayland-backend` 时检查上游是否已修复该路径；若已修复，可删除 `vendor/wayland-backend/` 与 `[patch.crates-io]` 条目。
- 此次故障说明“合成器 panic → 退出进程 → 由 waydeckd 重启”只能恢复服务本身，无法保留当前串流。长期仍需在合成器 panic 前避免触发后端缺陷，并评估合成器线程独立重启能力。
