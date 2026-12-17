# Waydeck 服务多进程拆分设计（第一阶段：waydeckd + waydeck-core）

> 状态：第一阶段已实施并验证（2026-12-18）
> 适用版本：v0.2.x 线（不推进版本号，见 `AGENT.md`）

## 一、问题背景与目标

当前 `waydeck-server run` 是单一进程：既承担服务入口与生命周期管理，又承载 Smithay 无头合成器、Vulkan 编码、Moonlight 传输、PipeWire 音频、uinput 输入、内嵌 WebUI/MCP。

串流卡死时，`compositor` 线程的 panic 兜底会直接 `std::process::exit(1)`（见 `crates/waydeck-server/src/compositor/mod.rs`），或者编码器/传输链路异常导致整个进程退出。此时：

- Moonlight 端口族（HTTPS 47984、PIN 47990、Video 47998、Control 47999、Audio 48000、RTSP 47910、UDP 47989）与 `_nvstream._tcp` mDNS 全部消失；
- 只能依赖 `systemd --user` 的 `Restart=on-failure` + `RestartSec=2` 拉起，重启时客户端已断连，且没有启动退避、崩溃统计和快速健康检查；
- 任何业务模块崩溃都会把入口一起带走，无法做到"串流挂了立刻自愈、入口常驻"。

**第一阶段目标**：引入常驻监管进程 `waydeckd`，把「入口 + 保活」从业务进程中剥离，业务进程改名为 `waydeck-core`。`waydeck-core` 崩溃/卡死后由 `waydeckd` 快速拉起，串流端口在秒级内恢复，且监管进程本身尽量不依赖图形/编解码库，极难崩溃。

**本阶段非目标**（留给后续阶段）：

- 不把合成器、编码器、WebUI/MCP、输入、音频拆成独立进程，也不引入新的跨进程 IPC 协议；`waydeck-core` 内部仍是多线程单体。
- 不改动 Moonlight / 原生 UDP 线协议、端口分配、配对身份与 `~/.config/waydeck/`、`~/.local/state/waydeck/` 的状态布局。
- 不推进版本号、不改发布流程的 tag 策略。

## 二、进程拓扑

```text
systemd --user  waydeck.service  (Type=simple, Restart=on-failure 作为最后兜底)
└── waydeckd                     (监管进程 / 服务唯一入口，常驻)
    └── waydeck-core run ...     (串流核心，崩溃/超时由 waydeckd 拉起)
        ├── Smithay wayland 线程 (panic → exit(1) 交给 waydeckd 重启)
        ├── Xwayland
        ├── avahi-publish (_nvstream._tcp)
        └── bwrap / 游戏应用进程组
```

职责边界：

| 进程 | 职责 | 不负责 |
| --- | --- | --- |
| `waydeckd` | 解析入口参数；定位并拉起 `waydeck-core`；子进程退出码/信号判定；指数退避重启；可选 HTTP 健康检查；转发 SIGTERM/SIGINT 并优雅停机；输出监管日志 | Wayland 合成、编码、传输、WebUI/MCP、配对状态 |
| `waydeck-core` | 原 `waydeck-server` 的全部业务能力（`run` 及 `probe-gpu` / `list-apps` / `list-plugins` / `benchmark` / `moonlight-pin` / `mcp` 工具子命令） | 自身重启与退避策略（panic 仍以非 0 退出，交给监管或 systemd） |

## 三、crate 与二进制划分

- **新增 `crates/waydeckd`**（package / bin 均为 `waydeckd`）：仅依赖 `anyhow`、`clap`、`libc`、`tracing`、`tracing-subscriber`，不链接 Smithay / FFmpeg / Vulkan / PipeWire，编译快、崩溃面小。
- **`crates/waydeck-server`**（库名保持不变，避免大范围改动 `waydeck_server::*` 引用）：`[[bin]]` 名称由 `waydeck-server` 改为 `waydeck-core`，`src/main.rs` 的 clap `name` 同步改为 `waydeck-core`。
- `waydeck-probe` 保持不变。

## 四、CLI 契约（waydeckd 作为 drop-in 入口）

`waydeckd` 支持监管选项 + 透传 `waydeck-core` 参数：

```text
waydeckd [监管选项] [--] <waydeck-core 子命令与参数...>
```

监管选项放在第一个位置参数（`run`、`probe-gpu` 等）**之前**，位置参数之后的所有内容原样透传给 `waydeck-core`（含 `--` 之后的原始参数）：

| 选项 | 默认值 | 说明 |
| --- | --- | --- |
| `--core-bin <PATH>` | 自动探测 | 显式指定 `waydeck-core` 路径；否则依次查找 `$WAYDECK_CORE_BIN`、与 `waydeckd` 同目录的 `waydeck-core`、`$PATH` |
| `--restart-delay-secs <N>` | `1` | 初始重启延迟（秒） |
| `--max-restart-delay-secs <N>` | `10` | 指数退避上限（秒） |
| `--stable-secs <N>` | `60` | 子进程稳定运行超过该时长后重置退避计数 |
| `--max-restarts <N>` | `0`（不限） | 单次监管生命周期内最大重启次数；达到后 `waydeckd` 以非 0 退出，交给 systemd 处理 |
| `--shutdown-timeout-secs <N>` | `10` | 停机时等待子进程优雅退出上限，超时后 `SIGKILL` 整个进程组 |
| `--health-check-url <URL>` | 未启用（可由 `WAYDECK_HEALTH_URL` 提供） | 可选 HTTP GET 健康探针；连续失败达阈值即判定子进程卡死并重启 |
| `--health-check-interval-secs <N>` | `3` | 健康检查间隔 |
| `--health-check-failures <N>` | `3` | 连续失败次数阈值 |
| `--health-check-grace-secs <N>` | `5` | 子进程启动后多久才开始计入健康检查失败 |

行为约定：

- 命令为 `run`（或任何长驻子命令）时，`waydeckd` 进入监管循环；
- 一次性诊断子命令（`probe-gpu`、`list-apps`、`list-plugins`、`benchmark`、`moonlight-pin`、`mcp`）直接 `exec` `waydeck-core`，不额外启动监管循环，保持原有 CLI 用法；
- 系统服务默认启用方式（与现有 systemd unit 完全同参，只换入口）：

```bash
waydeckd run --mode compositor --transport moonlight --moonlight-port 47989 --web-bind 0.0.0.0:47990
```

## 五、保活机制设计

### 1. 监管循环

1. `spawn` `waydeck-core`：
   - `process_group(0)`：子进程独立进程组，便于向整个子树发信号（含 Xwayland / avahi-publish / 应用进程组）；
   - `pre_exec` 设置 `PR_SET_PDEATHSIG = SIGTERM`：若 `waydeckd` 被强杀，子进程不会变孤儿继续占用端口；
   - 继承 stdin/stdout/stderr：日志格式、journald 与 `deploy/run-server.sh` 的日志轮转保持不变。
2. 主循环用 `poll()` 同时监听自管道（信号唤醒）与 `waitpid(WNOHANG)`：
   - 子进程退出：记录退出码或被哪个信号终止、本次运行时长、累计重启次数；
   - 计算退避 `min(restart_delay * 2^(consecutive_restarts), max_restart_delay)`，若上次运行 ≥ `stable_secs` 则重置连续失败计数；
   - 延迟期间若收到停机信号立即终止等待；
   - 重启子进程并回到循环。
3. 一次性子命令：直接 `exec`（Unix `CommandExt::exec`），进程替换，无额外常驻进程。

### 2. 信号处理

- `SIGTERM` / `SIGINT` → 设置停机标志，写自管道唤醒监管循环，**不再重启**；
- 向子进程进程组发 `SIGTERM`（`kill(-pgid, SIGTERM)`），`waydeck-core` 自身的信号处理器会把 `GLOBAL_RUNNING` 置 false，主循环正常收尾；
- 等待至 `--shutdown-timeout-secs`，超时后 `kill(-pgid, SIGKILL)` 并 `waitpid` 回收；
- `waydeckd` 退出码 0。systemd 的 `Restart=on-failure` 仍作为 `waydeckd` 自身意外退出时的兜底。

### 3. 可选健康检查（卡死检测）

单纯依赖进程退出无法覆盖"进程还活着但串流完全卡住"的场景。因此提供可选 HTTP 探针：

- 每次间隔对 `--health-check-url`（默认建议 `http://127.0.0.1:47990/api/status`）发一次极简 `GET`，带 2 秒超时，只读状态行与响应头，不依赖 HTTP 客户端库；
- 连续失败达到 `--health-check-failures` 次后，记录告警并按崩溃处理：SIGTERM 子进程进程组 → 超时 SIGKILL → 退避重启；
- 子进程启动后的 `--health-check-grace-secs`（默认 5 秒）宽限期内不因健康检查失败而重启，避免启动绑定端口阶段误杀；
- **默认关闭**，仅在 systemd unit 中通过 `WAYDECK_HEALTH_URL` 显式开启（避免用户使用 `--no-web-ui` 时误判）。

### 4. 日志与可观测性

- 所有监管事件使用 `tracing` 输出，目标为 `waydeckd`，带 `child_pid`、`exit_status`、`uptime_secs`、`restart_delay_secs`、`restart_count` 字段，便于 `journalctl -u waydeck.service -t waydeckd` 过滤；
- `waydeck-core` 自身的日志原样透传，不需要改动日志采集链路。

## 六、打包与部署迁移清单

| 文件 | 变更 |
| --- | --- |
| `Cargo.toml`（workspace） | 加入 `crates/waydeckd` 成员 |
| `crates/waydeck-server/Cargo.toml` | bin `waydeck-server` → `waydeck-core` |
| `packaging/systemd/waydeck.service` | `ExecStart` 改为 `/usr/bin/waydeckd run ...`，保留 `Restart=on-failure` 兜底，注释掉 `WAYDECK_HEALTH_URL` 示例 |
| `deploy/run-server.sh` | 拉起 / 停止 / 检测目标改为 `waydeckd`，PID 文件改为 `waydeckd.pid` |
| `packaging/nfpm.yaml` | 增加 `waydeckd`，`waydeck-server` → `waydeck-core` |
| `.github/workflows/release.yml` | 构建与便携包安装 `waydeckd`、`waydeck-core`、`waydeck-probe` |
| `waydeck-aur/waydeck/PKGBUILD`、`waydeck-aur/waydeck-git/PKGBUILD` | 构建与安装 `waydeckd`、`waydeck-core`、`waydeck-probe` |
| `AGENT.md`、`README.md`、`README.zh.md`、`docs/architecture.md` | 更新入口命令、构建命令与 crate 划分说明 |

**状态与兼容性**：不修改 `~/.config/waydeck/` 与 `~/.local/state/waydeck/` 下任何已有状态；Moonlight 配对身份、应用目录、插件目录、调优配置全部沿用。代码内历史文档字符串与错误提示中残留的 `waydeck-server` 字样，以及 `waydeck-dev.github.io` 文档站中的 CLI 文案，作为后续统一清理项，不影响第一阶段运行。

## 七、验证结果（2026-12-18）

1. `cargo test --workspace` 全部通过（含新增 `waydeckd` 退避与健康 URL 校验单测，以及 `mcp_e2e` 对 `CARGO_BIN_EXE_waydeck-core` 的适配）。
2. `cargo build --release --bin waydeckd --bin waydeck-core --bin waydeck-probe` 通过。
3. 模拟子进程验证通过：
   - 连续 `SIGKILL` → 重启延迟 1s → 2s 指数退避；
   - 停机 SIGTERM 转发到子进程进程组，优雅退出且不重启，无残留子进程；
   - 健康检查连续失败达到阈值后杀掉无响应子进程并重启；达到 `--max-restarts` 后监管进程以非 0 退出交给 systemd；
   - 一次性子命令（`probe-gpu`）经 `waydeckd` 直接 `exec` 透传。
4. 真实核心烟雾验证通过（隔离端口 48889/48890）：`/api/status` 正常、`SIGKILL` `waydeck-core` 后 1s 内重建且 `unique_id` 与端口族保持一致、`SIGTERM` `waydeckd` 后子进程/Xwayland/avahi 全部清理。
5. 本机用户服务已切换到 `waydeckd`（`~/.config/systemd/user/waydeck.service`，启用 `WAYDECK_HEALTH_URL=http://127.0.0.1:47990/api/status`）：`MainPID` 为 `waydeckd`，`waydeck-core` 为其子进程；在线 `SIGKILL` `waydeck-core` 后 1s 拉起新核心，Moonlight 配对身份与 47984~48010 端口族保持不变。旧 `waydeck-server` 二进制与服务单元备份保留在 `~/.local/bin/waydeck-server` 与 `~/.config/systemd/user/waydeck.service.bak-waydeckd`，便于回滚。

### 验证中发现并加固的问题

上线首轮在线验证时，健康检查持续误判并反复重启 `waydeck-core`（`health_failures=3` → `health check timeout`），尽管 `/api/status` 用 `curl` 可正常访问。

- **根因**：`http_health_ok()` 用 `(authority, 80).to_socket_addrs()` 解析 `127.0.0.1:47990`，把含端口的 authority 当主机名再拼 `:80`，导致地址解析失败。
- **修复**：新增 `resolve_authority()`，优先按 `SocketAddr` 直接解析 `host:port`，裸主机名才补默认端口 80。
- **加固与复验**：新增 `resolve_authority_keeps_explicit_port` 与 `http_health_ok_accepts_200_and_rejects_500` 单测（覆盖 200/500 与带端口 URL）；重建并重启本机服务后连续健康检查无失败，`waydeck-core` 稳定运行。

## 八、后续阶段展望

- **第二阶段**：把 WebUI/MCP 管理面从串流核心拆出为独立进程，通过本地 IPC/HTTP 提供状态与控制，使 WebUI 重启不影响活跃串流会话；
- **第三阶段**：按 `docs/architecture.md` 的模块边界继续拆出合成器/编码、输入、音频等独立进程，并定义带版本号的本地 IPC 协议与崩溃隔离策略；
- **长期**：`waydeckd` 演进为带状态查询与 `waydeckctl` 控制通道的 systemd 友好守护进程，提供 `status` / `restart` / `stop` 等运维命令。
