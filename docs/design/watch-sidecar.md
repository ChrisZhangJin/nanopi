# watch-sidecar：后台轮询、零 token 唤醒会话

**状态：设计稿（只读调研产出，未实现，未试点；已按 workbench 现状修订）。** 日期：2026-12-20（初稿 2026-12-19）。相关：[dual-flywheel.md](dual-flywheel.md)（pull-only 的 workbench 是第一个使用者）、`nanopi-workbench/docs/design/pull-inbox-poc.md`（inbox/ack 语义）、[agent-observability.md](agent-observability.md)。

目录：1. 背景与目标　2. 现状证据（注入路径、门、上限）　3. 配置格式与契约　4. 信任与安全　5. 轮询、去重与进程处理　6. 注入时机、措辞与限额　7. 三个层级　8. 失败处理与可观测性　9. 与 /loop、-p、后台 worker 等的交互　10. 分阶段实现与测试　11. 未决问题　12. 评审意见（2026-12-20）

证据约定：`文件:行号` 均为读到的工作区版本（工作区有大量未提交改动，行号可能漂移；2026-12-19 初稿，2026-12-20 修订时重新核实了 workbench 侧事实，见 §3.3、§4、§11）。**未能核实的内容一律标「未核实」**，不当作事实使用。

## 1. 背景与目标

1. 长时间开着的 nanopi TUI 会话需要「发现新工作」，但空闲时不能为此花模型 token。workbench 是 pull-only：服务器从不推送、唤醒 agent，拉取时机由客户端决定（pull-inbox-poc.md「模型」一节）。
2. 方案（已与用户商定）：nanopi 启动一个**只会轮询**的 sidecar；发现新东西时，由一个机制向用户会话**追加一条短消息**，会话再自己用 `wb next` 去拉。
3. 约束（已商定）：
   - **通用**，不绑定 workbench：一个 `[[watch]]` 配置项 = 一条命令 + 间隔 + 通知模板。
   - **Tier 1（默认）**：只轮询、零 token，注入**短通知**，**绝不注入远端内容**。会话随后自己 `wb next` 拉取；远端内容只经工具结果进入上下文，既限制 prompt injection，也保证唯一事实来源在服务器。
   - **Tier 2（可选）**：对白名单内的简单场景跑确定性脚本，仍零 token，不得做判断类动作。
   - **Tier 3（小模型分诊）**：延后（§7.3）。
   - **sidecar 永不 ack / 消费远端条目**。只有会话在处理完后 ack。因此需要 per-session 的去重记忆，重启即清空，使仍未处理的工作会被重新通知。
4. **非目标**：服务器侧推送、跨机器协调、在 `-p`/后台 worker 里轮询（§9）、把远端内容摘要进上下文。

## 2. 现状证据

### 2.1 一条排队消息如何变成一个 turn

| 环节 | 事实 | 证据 |
|------|------|------|
| 来源顺序 | `Agent::pending_follow_ups` → `follow_up_slot`（人的排队行）→ steer ledger → `agent_reports` → registry `take_reports()` → `plugin_send::take_pending()`（最后） | `src/mode/tui/follow_up.rs:138-175` |
| 「插件最后」是有意决定 | 人敲的行被用户看着落地；插件消息是软件替用户花钱 | `follow_up.rs:19-23` |
| 调用者义务 | `pick_follow_up*` 会**消费**所有来源，返回值必须真正走到 `KeyAction::StartTurn`；只有两个调用点，不要加第三个 | `follow_up.rs:28-38`；调用点 `event_loop.rs:268`（空闲 tick）、`event_loop.rs:613`（turn 结束） |
| 打字门 | `hold_unsolicited`：输入框非空，或最近一次编辑键距今 < `TYPING_QUIET`（3s） | `follow_up.rs:64`、`79-84`；`last_edit_key_at` 在 `keymap.rs:995` 写入 |
| 门只挡谁 | `hold=true` 只跳过 plugin overflow；**agent report 不受门限制**（ISSUE #2） | `follow_up.rs:71-78`、`168-174` |
| 其他软件发起源同样走这道门 | `/loop` 迭代、scheduled task、goal 的部分入口 | `goal/drive.rs:657-665`（`take_due_scheduled`）、`drive.rs:685`（`poll_loop`） |
| 空闲 tick 的前置条件 | 非 modal/compacting；`status != Streaming && turn_task.is_none()` 才 pick；Streaming 时只把 agent report 以 `SteerMessage::FollowUp` 送入运行中的 turn | `event_loop.rs:256-284` |
| 被门挡住的提示 | dock 显示「N plugin message(s) waiting · send or clear input to deliver」，只统计 plugin overflow | `follow_up.rs:90-97`、`event_loop.rs:262-267`、`draw/menus.rs:196` |
| turn 如何开始 | `QueuedTurn::Other(text)` → `KeyAction::StartTurn(text)`；`render_prompt_echo` 画一张灰色 user 卡片；`plugin_send::reset_turn()` 与 `install(Sink)` 在同一边界执行 | `tui.rs:2092-2110`；`actions/handle.rs:970`、`1031-1040` |
| 会话如何记录 | `run_turn` 把文本原样写成 `SessionEntry::Message { role: "user" }`，**没有来源字段** | `agent/loop_/turn.rs:265-270`；`session.rs:79` |
| 无人值守标记 | `unattended_automation_turn`：goal 在跑、loop 迭代、`schedule_turn` 时隐藏 `ask_user` | `commands/dispatch.rs:614-618`；`handle.rs:991-993` |

### 2.2 `plugin_send` 在没有 `wasm` feature 时是否可用

- **模块无条件编译**：`pub mod plugin_send` 不带 cfg（`lib.rs:34-48`，`plugin_send.rs:5-12` 解释了原因）；`wasm` feature 默认关闭（`Cargo.toml:153-154`，`default = []`）。
- **TUI 一侧全部无 cfg**：启动时 `install(Sink{steer_tx:None})`（`tui.rs:1148`）、每个 turn 重新 `install`（`handle.rs:1037`）、ticker 里 `take_echoes()`（`event_loop.rs:243`）、`follow_up.rs:172` 取 overflow。对比之下 `wasm::notify::drain` 带 `#[cfg(feature = "wasm")]`。
- **唯一的非测试调用者在 wasm 里**：`wasm/loader/gates.rs:232` 调 `plugin_send::send`。无 feature 时没有人调用，「echo 为空」是现状（`plugin_send.rs:10-12`）。非 wasm 的 TUI 测试直接调 `send`（`tui/tests.rs:33`），说明代码路径在非 wasm 构建里可运行；是否每个测试构建都不带 feature：**未核实**。
- **结论**：技术上可用，但**不建议 watch 走 `plugin_send`**：
  1. 规则 1「每个插件最多一条 pending」和规则 2「不得在自己发起的 turn 内再发」是为插件循环设计的（`plugin_send.rs:194-203`），watch 没有「插件名」这个身份，硬塞会污染语义；
  2. **每会话每插件最多 20 个 turn**（`MAX_PLUGIN_TURNS_PER_SESSION=20`，`plugin_send.rs:79`、`207-212`）对长期运行的 watch 是错误的上限；
  3. 有 live steer 通道时走 `SteerMessage::Steering`，在 turn 中途直接写进上下文并显示 `[steer from <plugin>]`（`plugin_send.rs:224-231`、`event_loop.rs:243-245`），而 watch 通知我们希望**只在 turn 边界**投递；
  4. 它的 overflow 在 `follow_up.rs:172` 才取，没有 watch 自己的去重/暂停/观测位置。
- **决定**：watch 做 `pick_follow_up` 里的**新来源**，放在「agent report 之后、plugin overflow 之前」（§6.1）。借用 plugin_send 的**设计原则**（先 echo 后 send 的双条件、per-session 上限、硬门），不借用它的状态。

### 2.3 配置层与信任

| 事实 | 证据 |
|------|------|
| 配置 = 全局（active profile）+ 项目 `<cwd>/.nanopi/config.toml`，`merge()` 把 hooks、extensions 以「全局在前、项目在后」拼接 | `config.rs:1114-1160`、`1327-1379` |
| 项目层受限：不得设置 orchestrator/budget/verify/多数 workers 字段；sudo 项目层只能更严 | `config.rs:1175-1207`；`sudo.rs:62-75` |
| `Config` 是 `#[serde(default)]` 但**无 `deny_unknown_fields`**：旧版本遇到 `[[watch]]` 会静默忽略 | `config.rs:37-39` |
| hooks 来源：global/local config.toml + global/local settings.toml；`sh -c`、`env_clear`、`kill_on_drop`、默认 5000ms 超时 | `settings.rs:103-165`；`agent/hook.rs:402-414`、`559-606` |
| **hooks 不受项目信任门限制**；唯一总开关是 `--no-hooks` | `main.rs:95-97`；`agent/permission.rs:43-60` |
| 项目信任只管：项目 skills、`SYSTEM.md` 覆盖、子 agent 的 `ChildLimits.trust`。优先级：`-a`/`-N` > `~/.nanopi/trust/<key>=trusted` > 默认不信任 | `main.rs:99-105`、`1050-1068`、`1163`；`trust.rs:19-40`；`agent/build.rs:41-53`；`agent/prompt_override.rs:20,149` |
| `mcp.json` 刻意**只有全局**，理由是创建 `.nanopi/` 会让整个仓库翻成 NeedsPrompt | `mcp/config.rs:1-12` |
| 项目层「摘出再存」先例：`workers.pool` 从项目文件取出后存到 `project_pool` | `config.rs:1135-1141` |

> 顺带发现（现状，不在本设计内修复）：项目 `.nanopi/config.toml` 的 `[hooks.*]` 目前**不**经过 `project_trusted` 判断，即不信任的仓库也能挂 shell hook。watch 不应沿用这个缺口（§4）。

### 2.4 进程、jobs 与其他自动化的先例

| 先例 | 事实 | 证据 |
|------|------|------|
| `JobManager` | 面向模型的后台命令：每 agent ≤4、每会话 ≤16；进程组 `process_group(0)`；SIGTERM→3s→SIGKILL；输出落 0600 文件；`/jobs` 表带脱敏 label | `tool/job.rs:1-40`、`114-115`、`675-691`、`427-440` |
| 进程组杀 | `GroupKill`：仅在 leader 未被 reap 时发信号 | `tool/bash.rs:718-760` |
| hook 子进程 | `tokio::process::Command` + `kill_on_drop(true)` + `timeout` | `agent/hook.rs:559-606` |
| `schedule_task` | 进程内存、只在交互 TUI、`MAX_PENDING=5`；到点经 `take_due_scheduled` 起一个无人值守 turn，并打印一行 dim 提示 | `schedule.rs:1-30`、`36`；`goal/drive.rs:631-633`、`657-665` |
| `/loop` | 只在空闲触发，每会话一个，`MIN_INTERVAL=60s`，7 天过期 | `loops.rs:1-21`、`34-36`；`goal/drive.rs:640-700` |
| 后台 worker | 是 print 模式恢复同一会话，只跑 goal/loop；没有 TUI 事件循环 | `background.rs:1-22`、`579` |
| `-p` | 无 steer 通道、不装 sink | `plugin_send.rs:83-89` |
| 空闲压缩 | 需要队列全空且安静 | `draw/dock.rs:155-175`；`event_loop.rs:298-302` |
| orchestrator | 工具表是封闭列表，但通知是普通 user 文本，不依赖工具表 | `tool/mod.rs:773-798` |

**结论（JobManager）**：不复用 `JobManager`。它是「模型启动、模型读输出」的工具面，有 4/16 并发上限、`/jobs` 可见、完成后经 `AgentRegistry` outbox 往上下文注入一条消息（`job.rs:63-64`），这些都与「模型不应察觉的零 token 轮询」相反。**复用的是它的手法**：`tokio::process` + 独立进程组 + `kill_on_drop` + `GroupKill`。

## 3. 配置格式与契约

### 3.1 配置

```toml
[[watch]]
name     = "workbench"                  # [a-z0-9_-]{1,32}，唯一
command  = "WB_TOKEN=$WB_WATCH_TOKEN wb inbox --watch"
interval = "30s"                        # 默认 30s，下限 5s，上限 1h
timeout  = "10s"                        # 默认 10s，上限 60s
# instructions = "Run `wb next` and handle the work item."   # 可选；旧名 notify；缺省用通用指引（Q10）
# 可选（默认值）：
# cooldown = "60s"       # 同一 watch 两次通知的最短间隔
# max_notices_per_hour = 20   # 滚动 1 小时窗口上限；超出则暂缓，窗口放开后再通知（Q7）
# enabled = true
```

- 上面的命令与 README「nanopi watch sidecar」一节（`README.md:68-84`）一致：`wb inbox --watch` 是为 sidecar 加的只读子命令，**不再需要 `jq` 适配**。
- 间隔解析复用 `loops::parse_duration`（`loops.rs:122`，支持 `30s/5m/2h`）；`/loop` 的 60s 下限是 `loops.rs:34` 的 clamp，不在解析函数里，watch 自己定下限 5s。
- 命令由 `util::shell::shell()` 以 `-c` 运行（同 hook/job，`job.rs:675-681`），cwd = 会话 cwd，stdin = null，**继承 nanopi 的环境变量**（workbench 需要 `WB_URL`/`WB_TOKEN`；hook 的 `env_clear` 在这里不适用——命令由用户自己写）。
- 加载期校验：name 字符集与唯一性、interval/timeout 范围、`instructions`/`notify`（若设置）非空、≤500 字符且只含已知占位符，二者不可同时设置。错误按 `ConfigError::Toml` 抛出（同 `check_account_placement` 做法，`config.rs:1211-1216`）。

### 3.2 命令契约

| 项 | 约定 |
|----|------|
| 退出码 | `0` = 本次轮询成功，解析 stdout。**任何非 0 = 失败**（含超时、被信号杀死），不改变去重状态，进入退避（§8）。不做 "exit 1 = 没有新东西" 这种约定，避免把失败误读成「没事」 |
| stdout | 一个 JSON 对象，只读取两个字段：`count`（非负整数，必需）和 `keys`（数组，元素为字符串或整数，可选） |
| `keys` | 去重用的稳定标识（workbench 用 inbox item id）。元素按字符串处理，要求匹配 `[A-Za-z0-9_.:-]{1,64}`，超限或不匹配的整次轮询视为解析失败。最多 1000 个（workbench 的 `inbox_summary` 返回 `ids[:1000]`，超出的 id 会像先消失又出现——当前规模无害，见 §12 第 5 点） |
| 无 `keys` | 退化为 count 去重：仅当 `count > last_notified_count` 才通知；`count == 0` 时清零 |
| stdout 上限 | 64 KiB，超出即失败并杀进程组。stderr 只保留末尾 2 KiB，仅用于 `/watch` 展示与 `note!`，**从不**进入会话 |
| 超时 | `timeout` 到期：SIGTERM 进程组，3s 后 SIGKILL（沿用 `job.rs:1-40` 的节奏）；用 `GroupKill` + `kill_on_drop` 兜底 |
| 其他字段 | 忽略。内容绝不进入通知 |

### 3.3 与 workbench 的对接（以及一处偏差）

- `wb inbox --watch` 是专为 sidecar 加的子命令（`wb:9-10`）：stdout 一行紧凑 JSON `{"count":N,"keys":["id",...]}`，只含 work item（chat 排除）、key 为字符串、只读、不 ack，出错走 stderr 且 exit 1。服务端是 `inbox_summary`（`workbench.py:268-279`）：count 精确，keys 截断到 1000。
- README「nanopi watch sidecar」（`README.md:68-84`）给出的配置就是 `command = "WB_TOKEN=$WB_WATCH_TOKEN wb inbox --watch"`，与 §3.1 示例一致。**旧的 `jq -c` 映射与 `--json` 偏差已不存在**（§11 Q2 据此关闭）。
- 轮询命令只读：`wb inbox --watch` 不 ack、不改状态，且 watch token 在其他端点一律 403（§4 第 9 点，§11 Q3 据此关闭）。`wb next` 会 ack 随带的 chat item（pull-inbox-poc.md `GET /next`），**所以 sidecar 绝不能调用 `wb next`**。
- 通知里的 `wb next` 是**会话**去执行的：SKILL 已写明 `[watch workbench]` 通知 = 跑 `wb next`（`skill/workbench/SKILL.md:10`），步骤是 `wb next` → 处理 → `wb submit … && wb ack N`（`SKILL.md:12-15`）。

## 4. 信任与安全

1. 命令以用户权限运行，与 hook 同级（`hook.rs:559-567`）。因此**谁能写 `[[watch]]` 就是谁能在用户机器上定时执行任意 shell**。
2. **哪些层可以定义**：
   - 用户全局（active profile 的 `config.toml`）：始终允许。
   - 项目层 `<cwd>/.nanopi/config.toml`：**仅当 `project_trusted`**（`main.rs:1063-1068`，`-a` 强制信任、`-N` 强制不信任、否则读 `~/.nanopi/trust/`）。不信任时忽略并打印一行：`ignored N project [[watch]] (project not trusted; run with -a)`。
   - 不新增 `watch.toml` / 项目独立文件，避免像 `mcp.json` 那样翻转 `NoProjectResources`（`mcp/config.rs:1-12`）。
3. **实现要点**：`merge()` 会把项目层拼进全局（`config.rs:1374-1379`），而 `load_config_layers` 不知道信任。照 `workers.project_pool` 的先例（`config.rs:1135-1141`）：项目层的 `watch` 在 `merge` 前被 `take` 出来存到 `Config::project_watch`，由 TUI 启动代码按 `project_trusted` 决定是否并入。
4. **总开关**：新增 `--no-watch`；同时 `--no-hooks`（定义为「紧急关闭自动执行」，`main.rs:95-97`）也关闭 watch。两者都只影响启动；`/watch pause all` 是运行期开关。
5. 展示脱敏：`/watch` 和状态行只显示 name 与截断后的命令（沿用 `job.rs:427-440` 的 label 规则：脱敏、≤60 字符）。**命令文本不进入会话、timeline、stats**。
6. **通知文本不含远端内容**：模板只允许 `{count}`、`{new}`、`{name}`；`{count}` 与 `{new}` 都是我们自己从 JSON 解析出的整数；`name` 来自配置。`keys` 不进入通知（P1 不提供 `{keys}` 占位符）。模板本身来自受信配置层，所以通知里的指令（`run wb next`）与用户自己打的一行等价。
7. 通知带固定前缀 `[watch <name>] `，由 sidecar 加，不依赖模板。这是会话记录里**唯一**的来源标记（`SessionEntry::Message` 无来源字段，`turn.rs:265-270`），也让模型和 `/resume` 后的人能认出它。
8. 不把 token 写进命令行；要求用户用环境变量。`/watch` 不展示环境变量。
9. **推荐用 watch token，不用 role token**：`POST /runs` 同时返回 `watch_tokens`（`workbench.py:226`），其唯一 scope 是 `read_inbox_summary`（`WATCH_SCOPES`，`workbench.py:22`；`_auth` 对 kind=watch 的 token 在其他任何端点一律 403，`workbench.py:100-110`）。命令写 `WB_TOKEN=$WB_WATCH_TOKEN wb inbox --watch`（README.md:68-84）；即使命令配错也无法 ack/consume/say/submit。role token（E/V/runner）只进模型环境，watch token 只进 `[[watch]]` 命令的环境。

## 5. 轮询、去重与进程处理

### 5.1 结构

- **每个 watch 一个 tokio task**（`tokio::spawn`），循环：`sleep(interval)` → 起子进程 → 等结果（带 timeout）→ 通过 `mpsc::Sender<WatchEvent>` 发给 TUI。**一次只有一个在途轮询**；下一次间隔从上一次**结束**起算，天然避免重叠。
- 子进程：`Command::new(shell()).arg("-c").arg(cmd).stdin(null).stdout(piped).stderr(piped).kill_on_drop(true).process_group(0)`（`job.rs:675-691` 的写法）；stdout 用 `take(64KiB+1)` 读，超限即失败。
- TUI 在 ticker 里 `try_recv` 清空事件（与 `take_echoes`、`notify::drain` 同一位置，`event_loop.rs:243`）。事件循环里不 await 子进程。
- 暂停/恢复/立即轮询：task 持有 `watch::Receiver<Control>`；`/watch pause|resume|run` 写控制通道。
- 退出：TUI 退出时 task 被 drop，`kill_on_drop` 回收子进程（正常 `should_exit` 路径 `quit.rs:267`；SIGKILL 退出的残留属于已知限制，同 `job.rs` 对 setsid 后代的说明）。

### 5.2 去重（sidecar 永不 ack）

每个 watch 维护 `notified: HashSet<String>`（仅在内存，**per session**）：

1. 轮询成功得到 `keys`：`new = keys − notified`。
2. `new` 非空 → 生成/更新一条通知，`notified ∪= new`。
3. **`notified` 里已不在 `keys` 的 key 被移除**（说明会话已 ack 或服务器撤销）。如果同一 id 之后再次出现，视为新工作，再次通知。
4. 无 `keys` 时用 `count`：`count > last_count` 才通知；`count < last_count` 只更新 `last_count`。
5. **重启/`/new`/会话切换时清空**：进程重启天然清空；`/new` 与会话切换在 `actions/session.rs:30`、`231` 已有 `end_goal_and_loop` 调用，在同处调用 `watch.reset()`（P1 要在这两处接线；其他会话切换入口是否还有：**未核实**）。清空后 pending 的工作会在下一次轮询被重新通知，这是想要的行为。
6. **去重只记「已通知」，不记「已处理」**。若会话收到通知但没处理（模型忘了、被 Esc 中断），同一批 key 不会再提醒——这是有意的，避免循环烧钱；补偿手段是可选的 `renotify = "30m"`（P2，默认关）与 `/watch` 里显示「已通知未消失」的数量。

### 5.3 多会话、多实例

同一机器上多个 nanopi 会话各自轮询、各自去重，会各自收到同一批 item 的通知。因为 ack 在服务器上，先处理者 ack 后其余会话下一次轮询就看不到了。**不做跨进程协调**（P1）；代价是多一次轮询和可能的一次重复通知。

## 6. 注入时机、措辞与限额

### 6.1 新来源与顺序

在 `pick_follow_up_with_registry_held` 增加参数 `watch: &mut VecDeque<WatchNotice>`，插入位置：

```
pending_follow_ups → follow_up_slot → steer ledger → agent_reports → registry reports
   → watch 通知（受 hold 门限制）→ plugin overflow（受 hold 门限制）
```

理由：
- watch 是**软件替用户花钱**（一个通知 = 一个完整 turn），与 plugin 同类，必须低于一切人写的行，也应受打字门（`follow_up.rs:19-23` 的论据原样适用）。
- 排在 plugin 之前：watch 是用户在配置里显式声明的，plugin overflow 是通用兜底（`follow_up.rs:17-18`）。**这是设计决定，需同步修改 `follow_up.rs:17-23` 的文档注释**。
- 与 agent report 不同，**受 `hold_unsolicited` 约束**：agent report 免门是因为后台 agent 是用户主动派的活（`follow_up.rs:71-78`），watch 是被动通知，没有理由抢在用户打字时开 turn。
- `unsolicited_waiting()`（`follow_up.rs:90-92`）改为 plugin + watch 之和，提示文案去掉 "plugin"（`follow_up.rs:95-97`）。

签名改动面：两个 `#[cfg(test)]` 包装（`follow_up.rs:48-61`、`126-134`）传空队列即可保持测试调用不变；直接调 `pick_follow_up_with_registry_held` 的测试（如 `tests.rs` 约 9836-9860 的打字门测试）要补参数，数量**未核实**。

### 6.2 不在 turn 中途注入

P1 只在 **turn 边界**投递：空闲 tick（`event_loop.rs:268`）和 turn 结束（`event_loop.rs:613`）。Streaming 时不像 agent report 那样 `SteerMessage::FollowUp`（`event_loop.rs:284`）。原因：通知在 turn 中途插入会打断模型当前推理；而 turn 结束的 pick 一定会发生。若以后需要，再评估走 `send_agent_reports_to_turn` 同款路径。

### 6.3 通知如何显示和记录

- turn 以 `QueuedTurn::Other(text)` 起，`render_prompt_echo` 画成普通灰色用户卡片（`handle.rs:970`）。文本是 `[watch workbench] Workbench has 2 new work item(s); run \`wb next\`.`，**不是** agent report，不会走折叠预览（`cards.rs:181-185` 只认 `[agent aN finished: …]`、`[chain …]`、`[batch …]`）。
- 会话 JSONL 里就是这一行 user 消息（`turn.rs:265-270`），`/resume`、`/fork`、`/export` 都看得到。
- 起 turn 前 `dim_line` 一行 `◉ watch workbench: 2 new`（仿 `drive.rs:631-633` 的 `⏲ running a scheduled task`），让用户知道这不是自己输入的。
- 无人值守标记：**已决定标为无人值守，隐藏 `ask_user`**（§11 Q5，0.19.3 已实现；原 P1 草案是不标）。

### 6.4 通知合并与限额

| 机制 | 默认 | 目的 |
|------|------|------|
| 每 watch 同时最多 1 条待投递通知 | 固定 | 等待打字门期间又来新 key，更新这一条的 `{count}`/`{new}`，不排多条 |
| `cooldown` | 60s | 两次通知的最短间隔，防 flapping |
| `max_notices_per_hour` | 20/小时/watch（滚动窗口） | **已决定（Q7，0.19.3 已实现）**：按小时滚动窗口，不再按会话；超限不再自动暂停：通知被暂缓（`Throttled`），key 保持未通知，窗口放开后再发。草案原为 20/会话、超限自动暂停（沿用 `plugin_send.rs:71-76` 的取舍） |
| 轮询退避 | 见 §8 | 失败时降低命令频率 |
| 全局上限 | 所有 watch 合计 60/小时（滚动窗口） | 多个 watch 之和的兜底（Q7 已决定，0.19.3 已实现） |

### 6.5 与 turn 状态的细节

- 去重状态在**入队时**更新，不是在投递时：门挡住期间不会重复入队。
- 排队中的通知若在投递前其 key 已消失（会话/他人已 ack），**投递前不再复查**（那需要再跑一次命令）；代价是偶尔多一个 turn，`wb next` 返回 `item: null`（SKILL.md:12）即结束。要不要在投递前同步复核一次：见 §11 Q6。
- Esc 取消运行中的 turn 不影响已入队但未投递的通知；Esc 对「已被 pick 出的通知」的影响：**未核实**。

## 7. 三个层级

### 7.1 Tier 1：通知（P1，默认）

即 §3–§6 全部内容。零 token（轮询阶段），投递后一个完整 turn 的开销由会话承担。

### 7.2 Tier 2：确定性脚本动作（P3，不进 v1）

```toml
[[watch]]
name = "workbench"
...
on_new = "chat-ack-bot"      # 仅允许 ~/.nanopi/watch/ 下的可执行文件名，不是任意命令
```

- 触发：去重后有 `new` 时运行**一个**脚本，环境变量 `WATCH_NAME`、`WATCH_COUNT`、`WATCH_NEW`（逗号分隔，已按 §3.2 校验字符集）；与轮询命令同样的 timeout/stdout 上限/进程组处理。
- 仅**全局层**可定义；脚本必须放在用户家目录的固定目录里；项目层即使受信也不能定义。
- 用途限于「不需要判断」的事：打一行日志、桌面通知、写一个本地标记文件。**不得**写 candidate/verdict/ack——sidecar 无法技术上强制（workbench 的 token 是按 role 而不是按动词授权，pull-inbox-poc.md「Roles 与 scopes」），所以这一条只能靠白名单目录 + 人工审查 + 不提供 token 传递来约束。
- **为什么不进 v1**：(a) 没有已知的刚需，Tier 1 的 `command` 本身就可以顺手做副作用；(b) 它把「只读轮询」变成「会执行写动作的后台任务」，需要单独的审计与失败语义（脚本失败是否重试、是否重复执行）；(c) 去重语义变复杂（脚本成功才记为已处理？那就等于 sidecar 在消费）。

### 7.3 Tier 3：小模型分诊（延后）

延后的原因：
1. **零 token 的前提被打破**，而且会让**远端内容进入模型**——正是 Tier 1 刻意避免的 prompt injection 面；
2. 分诊是判断动作，需要独立 system prompt、独立模型路由与预算（与 smart-auto-routing.md 的问题重叠），还要决定「分诊出错时谁兜底」；
3. 其输出又要再注入主会话，注入内容变成**模型生成的文本**，信任模型比 Tier 1 的固定模板更弱；
4. 没有 Tier 1 的实际数据（误报率、通知后处理率）就无法判断是否值得。
重新评估的条件：P1/P2 跑过一段时间，且观察到「通知多、真正需要处理的少」。

## 8. 失败处理与可观测性

### 8.1 失败

| 情形 | 处理 |
|------|------|
| spawn 失败（shell 不存在等） | 视为失败；3 次连续失败即暂停并报错（配置级错误，重试无意义） |
| 非 0 退出 / 超时 / stdout 超限 / JSON 解析失败 / key 字符集不符 | 失败：**不更新去重状态**，`consecutive_failures += 1` |
| 退避 | 下一次间隔 = `interval × 2^min(failures, 4)`，上限 10 分钟；成功即复位 |
| 连续失败 ≥ 5 | 自动暂停，打印一行 dim（不进上下文）：`watch workbench paused after 5 failures: <stderr 末行>`；`/watch resume` 恢复 |
| 通知期间服务器恢复 | 下一次成功轮询自然把 `notified` 与服务器对齐 |
| 命令持续成功但 `count>0` 一直不降 | 属于「会话没处理」，不是 watch 故障；见 §5.2 第 6 条 |

所有诊断走现有 `note!`（`render::raw_tty::drain`，`event_loop.rs` 的 drain 段），保持「不进模型上下文」。

### 8.2 可观测性

- `/watch`（或 `/watch list`）：每个 watch 一行：name、状态（running/paused/backoff）、上次轮询时间与耗时、上次 count、已通知条数/上限、连续失败数、截断后的命令。
- `/watch pause <name|all>`、`/watch resume <name|all>`、`/watch run <name>`（立即轮询一次，不受 interval 限制，但仍受 cooldown）。
- 状态行徽标：仿 `⚙ N jobs`（`draw/menus.rs:15-50`、`jobs_indicator.rs`），仅在「有 watch 暂停/失败/有待投递」时显示，如 `◉ watch 1 held`。
- 接线：`command.rs:109-135` 的 `RESERVED_COMMAND_NAMES` 加 `"watch"`（且 `tui` 里有测试要求它与 `slash_items()` 同步，`command.rs:100-108`）；`submit.rs:467` 一带加菜单项；`commands/dispatch.rs:460` 一带加分发；新建 `commands/watch.rs`。
- diagnostics：沿用 `crate::diagnostics::emit` 的 Metric 机制（`follow_up.rs:325-333` 用法）加 `WatchPoll/WatchNotice`，具体 Metric 枚举位置**未核实**。

## 9. 与其他机制的交互

| 机制 | 结论 |
|------|------|
| `/loop` | 互不依赖。两者都只在空闲时开 turn：空闲 tick 先 `pick_follow_up_held`（`event_loop.rs:268`），之后才 `poll_goal_and_loop`（`event_loop.rs:337`）；watch turn 一旦开始，`status==Streaming`，loop 本 tick 就让位，下一个空闲 tick 再触发，且仍受同一个 `hold_unsolicited`（`drive.rs:685`）。watch 不是 loop 的迭代，不改 `app.loop_turn` |
| `/goal` | watch 的 turn 与 plugin/agent report 的 turn 一样，会被 goal 评估看作一个 turn（turn 结束后的 `after_goal_turn`，`event_loop.rs` 约 600-640）。可能干扰 goal 判定：**未做针对性核实**，见 §11 Q4 |
| `schedule_task` | 同类（进程内、仅 TUI、受打字门），但不共享队列 |
| `-p` | **不适用**：没有 steer 通道也没有 sink（`plugin_send.rs:83-89`），一次性运行也没有「长期轮询」的语义。`-p` 不启动 sidecar，`--worker` 同理 |
| 后台 worker（`/background`） | **v1 不支持**：worker 是 print 模式循环（`background.rs:1-22`），无 TUI 事件循环、无注入点。`/background` 时 TUI 退出，watch 随之结束（`effort_background.rs:404`）。若要让 worker 也能被唤醒，需要在 `run_worker` 里加一个轮询点，且 worker 不能 `ask_user`，作为 P3 单独设计 |
| orchestrator 模式 | 通知是普通 user 文本，不依赖工具表，可用；orchestrator 的工具表封闭（`tool/mod.rs:773-798`）但含 `bash`，能执行 `wb next`。需要注意：通知里写的工具名必须是该模式可用的。`/reload` 路径的 orchestrator 特殊处理（`follow_up.rs:529-551`）与 watch 无关 |
| idle compaction | 待投递的 watch 通知**必须**计入 `queues_empty`（`event_loop.rs:300`），否则压缩可能和通知抢时机；通知投递后 turn 在跑，`idle=false` 会重置 `last_activity`（`event_loop.rs:298-302`） |
| Esc / 退出 | Esc 不管 watch；退出时 task 被 drop。watch **不计入** `live_work`（`quit.rs:64-76`，统计未结束的 agent、待执行的 scheduled task、未结束的 job），退出不弹确认 |
| `/new`、`/resume`、`/fork` | 清空去重（§5.2 第 5 条）；这些入口在 `actions/session.rs:30`、`231`。watch 配置本身不重读（`/reload` 是否重读见 §10 P2） |
| 多会话 | §5.3 |

## 10. 分阶段实现与测试

### P1：Tier 1 最小可用

| 文件 | 改动 |
|------|------|
| `src/watch.rs`（新）+ `src/watch/tests.rs` | `WatchConfig`、输出解析、去重、上限计算、轮询 task、事件类型 |
| `src/lib.rs` | `pub mod watch;`（无 cfg，理由同 `lib.rs:34-48`） |
| `src/config.rs` | `Config::watch` 与 `project_watch`（§4 第 3 点）、加载期校验；`merge` 不合并 `watch` |
| `src/main.rs` | `--no-watch`；`--no-hooks` 蕴含关闭；把 `project_trusted` 传给 TUI（`main.rs:1063-1068` 已算出） |
| `src/mode/tui.rs`、`event_loop.rs` | `App` 增加 `watch_notices`、`watch` 句柄；启动 sidecar；ticker 里 drain 事件并入队；`queues_empty` 计入；`/new`、会话切换处 reset |
| `src/mode/tui/follow_up.rs` | 新来源与顺序、更新文档注释、`unsolicited_waiting` 与提示文案 |
| `src/command.rs`、`submit.rs`、`commands/dispatch.rs`、`commands/watch.rs`（新） | `/watch list|pause|resume|run` |
| `src/mode/tui/draw/menus.rs` | 状态徽标 |

**单元测试**（`src/watch/tests.rs`，沿用 `plugin_send.rs:306-307` 的 `mod tests` 惯例）：
- 解析：合法 `{count, keys}`；缺 `keys`；负数/小数 `count`；`keys` 含非法字符/超长/超 1000 个；stdout 超 64 KiB；非 JSON；额外字段被忽略。
- 去重：同 key 不重复通知；key 消失后重新出现会再通知；无 keys 时 count 增/减；`reset()` 后 pending 重新通知。
- 限额：cooldown 内不通知；达到每小时上限则暂缓、窗口放开后再发（Q7）；同一 watch 排队中新 key 合并为一条。
- 退避：失败次数 → 间隔序列与 10 分钟上限；5 次失败暂停；成功复位。
- 通知渲染：前缀固定；未知占位符加载期拒绝；`{count}/{new}/{name}` 替换；**远端 JSON 里的任意字符串字段不会出现在输出里**。
- 配置：项目层 `[[watch]]` 在不受信时不生效、受信时生效；`--no-watch`/`--no-hooks` 关闭；name 重复被拒绝。
- 进程（`#[cfg(unix)]`）：超时杀进程组（命令里 `sleep` 子进程一起死）；不重叠（慢命令期间不会起第二个）。

**TUI 层测试**（`src/mode/tui/tests.rs`，仿 `tests.rs:30-71` 的顺序测试与 `tests.rs:9839-9861` 的打字门测试）：
- 顺序：同时装入 pending_follow_up / human slot / agent report / watch / plugin overflow，逐个 pick，断言 `agent → human → report → watch → plugin`。
- 打字门：输入框非空或 `last_edit_key_at` 在 3s 内，`pick(hold=true)` 返回 `None`，watch 通知仍在队列（「kept, untouched」），`unsolicited_waiting()` 计入；安静后取出。
- agent report 不受门限（回归，沿用现有测试）。
- 结构性测试：仿 `tests.rs:96-120` 的 `include_str!` 做法，断言 `event_loop.rs` 只有一个地方把 watch 通知交给 `pick_follow_up_held`（防止出现第三个调用点，`follow_up.rs:28-38`）。

### P2：可用性

`renotify`（§5.2 第 6 条）；`/reload` 重读 `[[watch]]`（`reload.rs:27-36` 已重读 config 与 hooks；`Config` 当前未参与 reload 的 watch 部分，需接线）；投递前复核（Q6）；日志写入 `~/.nanopi/` 下的 watch 日志（路径待定）。

### P3：延后项

Tier 2 脚本动作（§7.2）；后台 worker 支持；turn 中途 steer 投递；跨会话协调；Tier 3（§7.3）。

## 11. 未决问题

1. **名字与形状**：`[[watch]]` 是否够用，还是放进 `[sidecar]` 下以备将来容纳别的后台任务？
2. **契约形状 — 已解决（2026-12-20）**：`wb inbox --watch` 原生输出本契约的 `{"count":N,"keys":["id",...]}`（`wb:9-10`、`workbench.py:268-279`），不需要 `jq`、`count_path`/`keys_path` 或 `--summary`。证据：README「nanopi watch sidecar」（`README.md:68-84`）直接给出 `command = "WB_TOKEN=$WB_WATCH_TOKEN wb inbox --watch"`，与 §3.1 示例一致。
3. **「永不 ack」如何强制 — 已解决（2026-12-20）**：workbench 已有 watch token。`POST /runs` 返回 `watch_tokens`（`workbench.py:226`），`WATCH_SCOPES = {"read_inbox_summary"}`（`workbench.py:22`），`_auth` 对 kind=watch 的 token 在非 `watch_ok` 端点一律 403（`workbench.py:100-110`），`inbox_summary` 本身只读。由服务端 token scope 强制，不再依赖命令作者的约定（§4 第 9 点）。
4. **goal 期间是否允许 watch 开 turn**：与 plugin/agent report 一致即可，还是在 goal live 时只通知不开 turn？
5. **无人值守标记 — 已决定（0.19.3 已实现）：隐藏 `ask_user`**。watch 触发的 turn 计入 `unattended_automation_turn`（`app.watch_turn`，`commands/dispatch.rs:618-623`），与 scheduled task 一致。原问题：watch 触发的 turn 是否隐藏 `ask_user`（像 scheduled task，`dispatch.rs:614-618`）？默认「否」，因为用户可能在场，且 `ask_user` 只是挂起；但用户不在场时 turn 会一直挂着。
6. **投递前复核**：通知排队期间 key 可能已被 ack。是否在投递前同步再跑一次命令（多一次进程，少一个空 turn）？
7. **上限数值 — 已决定（0.19.3 已实现）：按小时滚动窗口，每 watch 默认 20/h，全局 60/h**（`max_notices_per_hour`，`GLOBAL_MAX_PER_HOUR = 60`，`src/watch.rs`）；`cooldown=60s` 不变。原问题：`cooldown=60s`、`max_notices=20`、全局 60 是否合适？20 沿用了 plugin 的数，但 watch 的「正常使用」可能一天几十次，是否改为按小时滚动窗口（与 `plugin_send.rs:71-76` 的取舍相反）？
8. **项目层 hooks 未受信任门限制**（§2.3 的顺带发现）是否要单独开 issue？watch 不跟随这个行为。
9. **多会话重复通知**可接受吗？或者需要一个本机的 lock/leader 文件？
10. **通知语言与措辞**：前缀固定为英文 `[watch <name>]`，模板由用户写。**已决定（v0.19.3）**：`notify` 改为可选，另增可选 `instructions`（`notify` 是其旧名，二者同时设置为配置错误）。默认通知是结构化事实——`[watch <name>] <new> new item(s), <count> pending, from <反引号包裹的命令（已脱敏、≤200 字符）>.`、最多 20 个已校验的 `New keys`（无 keys 时省略）以及一行通用指引；如何处理由模型自行判断。只有 `count` 与通过字符集校验的 `keys` 能进入模型，stdout 其它文本仍然不能。

> Q5（无人值守标记）与 Q7（上限数值）已在 0.19.3 决定并实现：watch turn 隐藏 `ask_user`；上限改为按小时滚动窗口，每 watch 默认 20/h，全局 60/h。

## 12. 评审意见（2026-12-20）

以下是评审发现的缺口，作为**建议**记录；其中 Q5（建议 2）与 Q7（建议 4）已在 0.19.3 采纳并实现，其余仍是建议。

1. **退出清理（建议：P1 必做）**。watch task 由 `tokio::spawn` 起，TUI 退出时不会被 drop；`process::exit` 路径什么都不 drop，`kill_on_drop` 永远不会执行。且命令以 `process_group(0)` 起在自己的进程组里（`job.rs:691`），可能比 nanopi 活得久。建议：所有退出路径显式 abort 每个 watch task 并杀其进程组（复用 `GroupKill`）。注意 `b9c01cc` 之后 quit 默认保留 worker agent；watch **不得**继承该行为。
2. **Q5：建议在 watch 触发的 turn 里隐藏 `ask_user`**，与 scheduled task 同样处理（`unattended_automation_turn`，`commands/dispatch.rs:614-618`）。否则无人值守的 turn 会一直挂在提问上。Q5 已决定并实现（0.19.3）。
3. **从未处理的通知不会被重复提醒**（§5.2 第 6 条）。建议把 `renotify` 提前进 P1，或至少在状态行显示「已通知但仍 pending」的数量。
4. **`max_notices = 20` 每会话对一轮 workbench run 太小**：每个 E→V→runner 步骤都是新 item。建议改为按小时滚动窗口（Q7）。
5. **`keys` 被 summary 截断到 1000**（`workbench.py` `inbox_summary` 返回 `ids[:1000]`），超出的 id 看起来像先消失又出现。当前规模无害；已在 §3.2 契约表记录该行为。
6. **项目层 hooks 不受信任门限制**（§2.3、Q8）需要单独开 issue。评审者标为**未核实**。
