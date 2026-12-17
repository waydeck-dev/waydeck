# 2026-12-17 串流游戏内手柄无输入：Wine `winedevice` 未枚举虚拟 Xbox 360 手柄（非 GameSir 协议问题）

## 现象

- 客户端：iPhone 17，Moonlight iOS；手柄：盖世小鸡 X5 Lite（Type-C 直连，iOS 识别为 Switch Pro Controller，红色指示灯 Switch 模式）。
- 服务端：Waydeck `waydeck.service`，Lutris 隔离会话启动《绝区零》（`dwproton-11.0-14-ds` + `umu-run`）。
- 表现：进入游戏后完全无手柄输入，游戏不识别手柄。
- 对照：同一时间用 **macOS 上的 Moonlight 客户端 + 官方 Xbox 手柄** 串流同一服务端正常；但这不是同一客户端/同一次 Wine 启动，不能直接归因于手柄本身。

## 环境

- Arch Linux，`waydeck-server 0.2.0`（`/home/hao/projects/waydeck-dev/waydeck`，含未提交改动）
- 服务参数：`--mode compositor --transport moonlight --moonlight-port 47989 --web-bind 0.0.0.0:47990`
- 游戏会话：Lutris → `umu-run` → `dwproton-11.0-14-ds-x86_64` → `ZenlessZoneZero.exe`
- 故障会话启动时主机状态（19:55）：物理手柄 Sony DualSense 在线（`054c:0ce6`，`event13`–`event15`、`js0`/`js1`、`hidraw9`、`/dev/bus/usb/003/024`、DualSense 声卡节点），另有 `mouce-library-fake-mouse`（`2222:3333`）等虚拟输入设备
- 正常复测时主机状态（20:49）：DualSense 已断开（约 20:28 消失），只剩 `2222:3333` 伪鼠标节点

## 排查过程

### 1. 排除 Waydeck 输入接收与 uinput 注入

故障会话中 Moonlight 控制通道日志显示客户端输入正常到达、解析为 `Gamepad` 状态：

```text
INFO waydeck_compat_moonlight::control: received Moonlight input event channel_id=0 events=[
  Gamepad(GamepadState { gamepad_id: 0, buttons: GamepadButtons(B), left_trigger: 0, right_trigger: 0,
    left_stick_x: 0, left_stick_y: 0, right_stick_x: 0, right_stick_y: 0 })]
```

并持续收到左/右摇杆变化（`left_stick_x/y`、`right_stick_x/y` 的 `GamepadState` 更新）。

直接监听 `/dev/uinput` 生成的虚拟设备 `/dev/input/event256`（Waydeck Virtual Xbox 360 Controller），能读到按键与摇杆事件：

```text
event at ... code 304, type 01, val 01   # BTN_SOUTH (A)
event at ... code 304, type 01, val 00
event at ... code 305, type 01, val 01   # BTN_EAST (B)
event at ... code 308, type 01, val 01   # BTN_WEST
event at ... code 307, type 01, val 01   # BTN_NORTH
```

说明链路 `iPhone Moonlight → Waydeck 解析 → /dev/uinput / event256` 全程正常。

### 2. 断点定位到游戏侧 Wine 枚举

- 游戏运行期间检查发现，故障会话没有 `winedevice.exe` 持有 `/dev/input/event256`：

```bash
fuser -v /dev/input/event256 /dev/input/js3
```

故障会话运行期间输出为空（没有任何进程打开该设备）。而健康会话中应看到 `winedevice.exe`（Wine 的 `winebus.sys` 宿主进程）持有它。

- Wine 前缀（`/home/hao/Games/HoYoPlay/prefix/system.reg`）佐证同一结论：
  - 19:55 这次 wine 启动时，键鼠虚拟设备 `WINEBUS\VID_845E&PID_0001/0002` 的 `DeviceContainers` 时间戳更新为 `1797508533`（2026-12-17 19:55:33）；
  - 但虚拟 Xbox 360 手柄 `DeviceContainers\{028e045e-...}` 没有任何 19:55 的新条目，只有 13:37（`1797485848`）及更早的记录；
  - `WINEXINPUT\VID_045E&PID_028E&XI_00` / `IG_00` 记录同样是旧的（13:37 / 12-15）。
- 结论：该次启动中 `winebus.sys` / SDL 后端没有枚举到 `045e:028e` 虚拟手柄，游戏侧没有可用的 XInput 设备；GameSir 输入已经到达 `event256`，但游戏根本没打开该设备。此时即使换成官方 Xbox 手柄，游戏同样收不到输入。

### 3. 在隔离链中复现枚举（验证 Waydeck 虚拟手柄本身可用）

按 Waydeck 实际启动方式的等价条件手工复现：

```bash
export WINEPREFIX=/home/hao/Games/HoYoPlay/prefix \
       PROTONPATH=/home/hao/.local/share/lutris/runners/wine/dwproton-11.0-14-ds-x86_64 \
       UMU_ID=umu-zenlesszonezero UMU_USE_STEAM=1 WINEDEBUG=+winebus,+hid \
       SDL_GAMECONTROLLER_IGNORE_DEVICES='0x054c/0x0ce6,0x2222/0x3333' \
       SDL_JOYSTICK_IGNORE_DEVICES='0x054c/0x0ce6,0x2222/0x3333' \
       PROTON_DISABLE_HIDRAW=1 PROTON_ENABLE_HIDRAW=0 \
       SDL_JOYSTICK_HIDAPI_PS5=0 SDL_JOYSTICK_HIDAPI_PS4=0
bwrap --die-with-parent --dev-bind / / ... -- \
  /home/hao/.local/share/lutris/runtime/umu/umu-run \
  /home/hao/Games/HoYoPlay/prefix/drive_c/windows/system32/cmd.exe /c "ping -n 4 127.0.0.1 > nul"
```

`WINEDEBUG=+winebus` 日志中出现：

```text
sdl_bus_init ...
sdl_add_device controller id 0, axis_offset 0, desc {vid 045e, pid 028e, version 0110, input -1,
  uid 00000000, is_gamepad 1, is_hidraw 0, bus_type 0}.
driver_add_device Adding device to PDO ..., id L"WINEXINPUT\\VID_045E&PID_028E&XI_00"...
driver_add_device Adding device to PDO ..., id L"WINEXINPUT\\VID_045E&PID_028E&IG_00"...
```

说明在 `bwrap + umu-run + 隔离环境变量` 下，`winebus` 的 SDL 后端可以通过 `/dev/input/event256` 枚举到 Waydeck 虚拟手柄并创建 `Wine XInput compatible device`。另用临时 Web API 应用（`POST /api/apps` + `POST /api/apps/launch`）走真实 `spawn_isolated_app` 链路（含 `dbus-run-session` 与屏蔽列表）也得到相同枚举结果。

### 4. 故障会话与正常会话的差异

| 项目 | 19:55 故障会话 | 20:49 正常会话 |
| --- | --- | --- |
| 主机物理手柄 | DualSense `054c:0ce6` 在线 | DualSense 已断开 |
| 会话隔离遮蔽 | `event13/14/15/31`、`js0/1/2`、`mouse2/3`、`hidraw9`、`/dev/bus/usb/003/024`、DualSense 声卡节点等 | 仅 `event14`、`js0`、`mouse2`（`2222:3333` 伪鼠标） |
| `ignore_vid_pids` | `0x054c/0x0ce6,0x2222/0x3333` | `0x2222/0x3333` |
| Wine 是否打开 `event256` | 否，`fuser` 为空 | 是：`winedevice.exe`（pid 162350）持有 `/dev/input/event256` ×2 |
| 游戏表现 | 无手柄输入 | GameSir 手柄识别正常 |

20:49 复测期间实时监控结果：

```text
/dev/input/event256: hao 162350 F.... winedevice.exe
EV 20:50:04 type=3 code=0 val=-27930 ...   # 左摇杆
EV 20:50:04 type=1 code=304 val=1/0 ...    # A 键
EV 20:50:04 type=1 code=305 val=1/0 ...    # B 键
```

说明 GameSir 配合 iPhone Moonlight 本身是可以工作的，问题不在手柄或 iOS 端协议。

## 根因（当前结论）

已定位到 **游戏侧 Wine/Proton 的 `winebus` 未枚举 Waydeck 虚拟 Xbox 360 手柄（`045e:028e`）** 导致该次会话没有任何 XInput 设备；不是：

- 不是 GameSir X5 Lite 的 Switch 模式按键/摇杆数据未被 Moonlight 或 Waydeck 解析；
- 不是 Waydeck `/dev/uinput` 虚拟设备未创建或事件未写入；
- 不是“国产手柄不兼容游戏”（同一套 iPhone + Moonlight + Waydeck 在 20:49 正常识别）。

触发条件锁定为**主机物理手柄隔离相关状态**：故障会话启动时主机连着 DualSense，Waydeck 把 DualSense 的 `event*`、`js*`、`hidraw9`、USB 节点及声卡节点大量 `--ro-bind /dev/null` 遮蔽，并设置 `SDL_*_IGNORE_DEVICES` 含 `0x054c/0x0ce6`；而在 DualSense 断开后（20:49）同样代码的会话立即恢复正常。具体是 `hidraw9`/USB 节点遮蔽还是多物理手柄下的 `winebus` 枚举竞态导致，尚需在主机接回 DualSense 后复现进一步确认（当前状态已无法用真实 DualSense 复测）。

## 规避与后续

- 临时规避：串流启动 Lutris/游戏前断开主机上的物理手柄（如 DualSense）；若已出现无输入，重启该次 Lutris/Waydeck 会话。
- 快速判定是否复发：

```bash
fuser -v /dev/input/event256 /dev/input/js3
# 健康状态必须包含 winedevice.exe；若没有，说明 Wine 未枚举虚拟手柄，
# 不要继续排查 Moonlight/手柄协议。
```

- 后续改进方向：在 `spawn_isolated_app` 启动游戏后检查/记录虚拟手柄是否被 Wine 打开，或评估物理手柄隔离对 `hidraw`/USB 节点使用更安全的处理方式（避免 `--ro-bind /dev/null` 遮蔽后干扰 `winebus` 枚举），并补充回归测试。

## 验证

- 20:49:36 Waydeck 会话（GameSir + iPhone 17 Moonlight）启动《绝区零》；
- 20:50:04–20:53:44 后台监控持续确认 `winedevice.exe`（pid 162350）持有 `/dev/input/event256`，`event256` 上收到摇杆轴与 `BTN_SOUTH/EAST/NORTH/WEST` 按键事件；
- 用户确认游戏内手柄识别与操作正常。

## 涉及文件/代码路径

本次排查未修改 Waydeck 源码；排查涉及的代码路径：

- `crates/waydeck-compat-moonlight/src/control.rs`（Moonlight `MULTI_CONTROLLER` 报文解析；`parse_moonlight_input`）
- `crates/waydeck-server/src/input/mod.rs`（`VirtualXboxGamepad` 创建与 `apply_state` uinput 注入）
- `crates/waydeck-server/src/apps/mod.rs`（`discover_host_gamepad_isolation`、`spawn_isolated_app` 的 bwrap 遮蔽与 `SDL_*IGNORE*` 环境变量）

## 经验

- 对比“官方手柄可以”时必须确认是否**同一客户端、同一会话类型、同一次 Wine 启动**；跨客户端（macOS Moonlight vs iPhone Moonlight）的对比不能证明手柄兼容性。
- 看到 Waydeck 收到 `Gamepad` 日志、`event256` 有事件，只证明服务端接收/注入正常；还要查**游戏侧是否真的打开并枚举了虚拟设备**：`fuser -v /dev/input/event256` 是否出现 `winedevice.exe`，以及 Wine 前缀 `system.reg` 的 `DeviceContainers\{028e045e...}` 是否在本次启动时间更新。
- 物理手柄隔离使用 `bwrap --ro-bind /dev/null` 遮蔽设备节点时，可能影响容器内 `winebus` 对其它输入设备的枚举；出问题时优先对比主机接入物理手柄与隔离前后的差异。
