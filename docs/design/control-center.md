# 控制中心：对话进行中也能操作（Immediate / Deferred / NeedsIdle）与独立面板

状态：设计稿（未实现）。分支 `feat/system-one`。
相关文档：`docs/design/agent-steps.md` §3（agent 面板）、§4（焦点模型，M1 已实现）、§7.5（M4 四个 tab）。

## 1. 问题与现状

### 1.1 问题

用户在对话进行中执行 `/profile`，被拒绝：「profile: a turn is in flight — try again once it finishes」。
用户的诉求有两点：

1. 和模型对话无关的操作，不必等对话结束；
2. 有一个独立于对话框的操作区域，操作结果不混进对话记录。

### 1.2 根因

一轮对话开始时，`Agent` 被**移出** `agent_slot`：`src/mode/tui/actions/handle.rs:940-942` 在 spawn 的任务里 `guard.take()`，跑完后才放回去（同文件 950-951 行）。
所以对话进行中，凡是要 `agent_slot.lock()` 读写 `Agent` 的命令都拿到 `None`。各处的处理方式各不相同，有三种：

- **明确拒绝**：例如 `src/mode/tui/profile_cmd.rs:581`（`agent.lock().await.is_none() || app.status == Status::Streaming || compacting(app)`）。
- **静默无效**：例如 `/new`、`/resume`、`/fork`、`/export` 在 slot 为空时直接 `return Ok(())`，用户看不到任何反馈。
- **误报**：例如 `/copy` 报「no assistant reply」，`/skills` 报「No skills loaded.」，`/tools` 列表为空。这些说法都是假的，只是因为读不到 Agent。

「是否在对话中」的判断散落在至少 15 处，条件也不统一：有的看 `Status::Streaming`，有的看 `turn_task.is_some()`，有的只看 slot 是否为空。

### 1.3 盘点：每个 SlashCmd 在对话进行中的当前行为

`SlashCmd` 枚举定义在 `src/mode/tui.rs:107`，`dispatch_slash` 在 `src/mode/tui/commands/dispatch.rs:418`。下表按枚举顺序逐个列出；有子命令、且子命令行为不同的拆成多行。路径省略前缀 `src/mode/tui/`。

| # | SlashCmd | 子命令 | 对话中当前行为 | 位置 |
|---|----------|--------|----------------|------|
| 1 | Compact | — | **拒绝**（只提示「/compact when it ends」，并**不排队**） | `actions/handle.rs:793-794` |
| 2 | Quit | — | 执行（`live_work` 不把当前这轮算进去） | `actions/handle.rs:42` |
| 3 | Base | 无参（show） | 执行 | `actions/handle.rs:54` |
| 4 | Base | `<path>`（迁移） | **拒绝**（`base_move_busy`） | `commands/dispatch.rs:221`、`actions/handle.rs:75` |
| 5 | Model | 无参（picker） | **拒绝** | `model_picker.rs:12-13` |
| 6 | Model | `<ref>`（切换） | **拒绝** | `actions/handle.rs:503-508` |
| 7 | Model | `refresh` | 刷新会执行，随后打开 picker 时被拒绝 | `actions/handle.rs:470-473` |
| 8 | Account | 无参（面板） | 执行；保存后 `try_lock` 失败时置 `account_routing_stale`，由 tick 补刷新 | `panels.rs:225-230`、`event_loop.rs:333` |
| 9 | Account | `list` / `show` | 执行 | `panels.rs:618` 起 |
| 10 | Account | `add` / `edit` / `remove` / `import` | **拒绝** | `actions/handle.rs:542-545` |
| 11 | Stats | — | 执行 | `actions/handle.rs:535` |
| 12 | Backup | — | **拒绝** | `actions/handle.rs:529-530` |
| 13 | NewSession | — | **静默无效**，而且先关掉 agent 面板、结束 goal/loop，副作用已经发生 | `actions/session.rs:13-14, 28` |
| 14 | Resume | picker | **静默无效** | `actions/session.rs:116` |
| 15 | Resume | 选中会话 | **静默无效**，副作用同 #13 | `actions/session.rs:209-210, 224` |
| 16 | Fork | — | **静默无效** | `actions/fork.rs:29-30` |
| 17 | Hotkeys | — | 执行 | `actions/show.rs:12` |
| 18 | ImageTest | — | 执行（只在 agent 面板打开时被挡） | `image.rs:15` |
| 19 | Image | — | 同上 | `image.rs:15` |
| 20 | WorkerUsage | — | 执行，但主 agent 用量显示为空（`unwrap_or_default`） | `actions/agents.rs:139-142` |
| 21 | Sessions | `list` / `clean` | 执行（当前会话回退到 `app.session_id`） | `actions/session.rs:386, 395` |
| 22 | Name | 无参（show） | **误报**「Usage: /name」 | `actions/session.rs:310-326` |
| 23 | Name | `<name>` | **静默无效** | `actions/session.rs:350` |
| 24 | Copy | — | **误报**「no assistant reply」 | `actions/handle.rs:595, 657` |
| 25 | Agents | 全部子命令 | 执行 | `actions/agents.rs:12-156` |
| 26 | Jobs | `list` / `<id>` / `clean` | 执行 | `actions/jobs.rs:117` |
| 27 | Jobs | `cancel` | 先询问再执行 | `commands/jobs.rs:38-40`、`actions/jobs.rs:118` |
| 28 | Export | — | **静默无效** | `actions/export_import.rs:16` |
| 29 | Import | — | **静默无效** | `actions/export_import.rs:125` |
| 30 | Skill(name) | — | 变成不带 draft 的 `StartTurn`；streaming 中走 889 行分支，由于 `draft` 为 `None`，**直接丢弃**（待核） | `commands/dispatch.rs:492`、`actions/handle.rs:889-898` |
| 31 | ListSkills | — | **误报**「No skills loaded.」 | `actions/show.rs:91-98` |
| 32 | ListTools | — | **误报**：列表为空 | `actions/show.rs:179` |
| 33 | Mcp | — | 执行（不碰 Agent） | `actions/show.rs:163` |
| 34 | Reload | — | 部分执行：会读配置，但不应用到 Agent，提示「nothing reloaded」 | `reload.rs:47-90`、`follow_up.rs:406` |
| 35 | Settings | — | 执行（只写 `settings.toml`） | `actions/show.rs:79`、`tui.rs:344` |
| 36 | Keybindings | — | 执行 | `actions/show.rs:84` |
| 37 | Plugin(name) | — | 执行；插件的 `SendUserMessage` 在对话中走 steer | `actions/handle.rs:982, 1034` |
| 38 | Orchestrator | 无参（show） | 执行 | `actions/agents.rs:188` |
| 39 | Orchestrator | `on` / `off` | **拒绝**（`RefusedBusy`） | `commands/dispatch.rs:713`、`actions/agents.rs:174-179` |
| 40 | Profile | `list` | 执行 | `profile_cmd.rs:169` |
| 41 | Profile | `show` | 执行 | `panels.rs:37` |
| 42 | Profile | `use <name>` | **拒绝**（即截图里的情况） | `profile_cmd.rs:579-584` |
| 43 | Profile | `use`（picker） | **拒绝** | `panels.rs:11` |
| 44 | Profile | `edit [name]` | **拒绝** | `profile_cmd.rs:193` |
| 45 | Profile | `create <name>`（向导） | **拒绝** | `profile_cmd.rs:203` |
| 46 | Profile | `create --copy`、`copy_as_new` | 执行 | `profile_cmd.rs:179, 236` |
| 47 | Profile | `rename` | 改的不是当前 profile 时执行；改当前 profile 时**拒绝** | `profile_cmd.rs:249, 317` |
| 48 | Profile | `delete` | 执行（当前 profile 本来就不允许删） | `profile_cmd.rs:172` |
| 49 | Goal | `status` / `clear` | 执行 | `goal/prep.rs:306, 312` |
| 50 | Goal | `<condition>` | 执行：开始对齐访谈（`goal_scout` 用 `try_lock`）。`actions/handle.rs:142-158` 的「a turn is running」分支疑似已成死代码（待核） | `goal/prep.rs:334-342` |
| 51 | Loop | — | 执行；迭代只在空闲时触发 | `goal/drive.rs:3` |
| 52 | Schedule | — | 执行 | `actions/handle.rs:164` |
| 53 | Background | — | 执行；对话中改为「本轮结束后再转后台」（`background_pending`） | `actions/handle.rs:384-396` |
| 54 | Memory | — | 执行；但取不到 endpoint，传空字符串（影响待核） | `actions/handle.rs:247` |
| 55 | Dream | `status` / `log` / `schedule` | 执行 | `actions/handle.rs:264-280` |
| 56 | Dream | 运行 | 执行（回退到 `app.session_conn`） | `actions/handle.rs:283-300` |
| 57 | Effort | 无参（show） | 执行 | `actions/handle.rs:226` |
| 58 | Effort | `<level>` | **拒绝** | `effort_background.rs:65-68` |
| — | （Shift+Tab `CycleThinking`，不是 SlashCmd，一并列出） | — | **静默无效** | `actions/handle.rs:480-481` |

共覆盖 38 个枚举变体。「静默无效」包括 6 个变体的至少一个操作（NewSession、Resume、Fork、Name、Export、Import）；Copy、ListSkills、ListTools 则会误报。普通文本不是 SlashCmd：对话中按 Enter 走 `SteerTurn`（`submit.rs:239, 269`）。

最值得注意的是**静默无效和误报**这一类：它们比明确拒绝更糟。本设计第 1 期必须一起修掉。

### 1.4 已有的「延后生效」机制

代码里已有四种延后机制；只将模型应用纳入统一配置提交路径，其他机制保留各自的生命周期：

| 机制 | 记下 | 生效 |
|------|------|------|
| `model_probe` | `/model` 选中后开始探测 | `apply_ready_model_probe` 只在非 Streaming 时应用（`model_picker.rs:248`），轮末经 `finish_model_probe`（`event_loop.rs:568`） |
| `account_routing_stale` | 账户面板保存时拿不到锁（`panels.rs:230`） | tick 里 `try_lock` 成功后刷新（`event_loop.rs:333`） |
| `background_pending` | 对话中执行 `/background`（`actions/handle.rs:384`） | 轮末交给后台 |
| `compact_queue` | compaction 期间提交的提示（`actions/handle.rs:866, 878`） | 并入 `follow_up_slot`（`event_loop.rs:183, 589`） |

### 1.5 本轮结束时的处理顺序（`src/mode/tui/event_loop.rs`）

| 行 | 动作 |
|----|------|
| 445 | `None =>` 分支：事件通道关闭，本轮结束 |
| 512 | `refresh_status` |
| 513 | `turn_task.take()` 并 await：正常返回或普通 turn 错误时 Agent 已归还；任务 panic 或 slot 异常时不能假定已归还 |
| 568 | `finish_model_probe` |
| 585 | 取 Agent 内的 `pending_follow_ups` |
| 589 | `compact_queue` 并入 `follow_up_slot` |
| 592 | `pick_follow_up_held` 选出下一条 |
| 594 | `after_loop_iteration` |
| 605 | `handle_action(next)`：**下一轮从这里开始** |

空闲 tick 里的顺序：244 `finish_model_probe` → 253 模态守卫 → 264 取 follow-up 并开始新一轮 → 291 计算 `idle` → 305 `turn_retry` → 322 `poll_goal_and_loop`。

结论：在轮末 **585 之前**、空闲 tick **253 之前**设置统一提交门，接管原 568、244 行的模型探测提交。下一轮从提交门放行后才开始，详见 §3.4。

## 2. 命令三分类

### 2.1 定义

| 类 | 含义 | 是否需要 Agent | 对话中的新行为 |
|----|------|----------------|----------------|
| **A. Immediate** | 只读，或者只读写磁盘上的配置文件和全局注册表，不碰 `Agent` | 否（读 `App` 上的快照） | 立即执行；结果显示在控制中心面板或 dock，不写入对话记录，不打断模型输出 |
| **B. Deferred** | 改变「下一轮」用的状态：provider、模型、思考强度、工具集、system prompt | 是（应用时） | 立即**校验**；校验通过就进 `pending_changes`，回复「已记下，本轮结束后生效」；状态栏显示 `⏭`；本轮结束、拿回 Agent 后、下一轮开始前按顺序应用 |
| **C. NeedsIdle** | 要动会话本身：换会话、改写上下文、迁移数据 | 是，而且要求整个会话空闲 | 明确提示「需等本轮结束」；有现成队列的沿用。**不再允许静默无效或误报** |

判定规则（实现为 `TurnPolicy`，§2.4）：

1. 命令只读 `App` 上已有的字段，或只读写磁盘配置、全局注册表 → **A**。
2. 命令要写 `Agent` 的字段，但写入只影响下一次请求 → **B**。
3. 命令要替换 Agent、改写 `context.messages`，或要求没有任何在途工作 → **C**。
4. 原本「需要 Agent，但其实只是读」的命令，改成读 `App` 快照（由 `refresh_status` 维护，`follow_up.rs:316`），从而升级到 A。缺少的快照在第 1 期补上（§2.3）。

### 2.2 分类表

「#」对应 §1.3 的行号。「新行为」一栏只写对话进行中的行为；空闲时一律照旧，立即执行。

| # | 命令 | 类 | 理由 | 需要 Agent | 对话中的新行为 |
|---|------|----|------|-----------|----------------|
| 1 | `/compact` | C | 要改写 `context.messages` | 是 | **排队**：本轮结束后自动开始 compaction，提示「⏭ compact」。现在只是拒绝，并没有排队（§9 偏离 1） |
| 2 | `/quit` | A | 已有在途工作确认框 | 否 | 照旧 |
| 3 | `/base` 查看 | A | 只读 | 否 | 照旧 |
| 4 | `/base <path>` | C | 要求整个进程空闲（`base_move_busy`） | — | 照旧拒绝，文案统一 |
| 5 | `/model` picker | A | 列表来自磁盘缓存；当前模型取 `app.model`、`app.account_id` | 否 | 打开 picker；选中后按 #6 处理 |
| 6 | `/model <ref>` | B | 换 provider 或模型 | 应用时 | 立即校验参数格式并入队；在提交边界解析并探测，成功才替换 endpoint |
| 7 | `/model refresh` | A | 只刷新磁盘缓存 | 否 | 照旧；之后打开 picker 不再被拒 |
| 8 | `/account` 面板 | A | 读写 `accounts.toml` | 否 | 立即打开；保存后将运行态路由刷新提交给 §3 队列 |
| 9 | `/account list/show` | A | 只读 | 否 | 照旧 |
| 10 | `/account add/edit/import` | A | 只写 `accounts.toml`；当前这轮的 provider 已经建好，不受影响 | 否 | 立即执行文件操作；运行态路由刷新提交给 §3 队列 |
| 10' | `/account remove` | 待定 | 删除的若是当前这轮正在用的账户，轮末刷新路由时会失效 | 否 | 待定：需要用户决定是「拒绝删除正在使用的账户」，还是「允许删除，下一轮报错」。建议前者 |
| 11 | `/stats` | A | 只读 stats.db | 否 | 照旧 |
| 12 | `/backup export` | 待定 | 读全局数据目录；当前会话文件正在追加，导出可能截在半行 | 否 | 待定：需确认 `crate::backup` 对正在写入的 JSONL 是否容错（按行读、丢弃最后一个不完整行即可）。容错则归 A，否则归 C |
| 12' | `/backup import` | C | 会覆盖全局数据 | — | 照旧拒绝 |
| 13 | `/new` | C | 替换 Agent | 是 | 明确提示「需等本轮结束」；**副作用（关面板、结束 goal）移到检查之后**。不排队：换会话是重大动作，不应在用户看不到的时候发生 |
| 14 | `/resume` picker | A | 只读会话列表；当前会话路径取 `app.session_id` | 否 | 可以打开并浏览 |
| 15 | `/resume` 选中 | C | 替换 Agent | 是 | 同 #13 |
| 16 | `/fork` | C | 替换 Agent | 是 | 同 #13；picker 本身只读，但 Esc-Esc 在对话中不会触发（`keymap.rs` 已限定），保持一致直接拒绝 |
| 17 | `/hotkeys` | A | 只读 | 否 | 照旧 |
| 18–19 | `/image-test`、`/image` | A | 只读本地图片并渲染，不访问 Agent | 否 | 在独立预览中显示，不插入对话滚动区 |
| 20 | `/usage` | A | 主 agent 用量改读 `app.endpoint_usage` 快照 | 否 | 修复：对话中不再显示为空 |
| 21 | `/sessions` | A | 只读或清理其他会话；当前会话按 `app.session_id` 保护 | 否 | 照旧 |
| 22 | `/name`（查看） | A | 读会话文件头；路径改由 `app.session_id` 推出 | 否 | 修复误报 |
| 23 | `/name <name>` | B | `set_session_name` 会整文件重写，与 Agent 的追加写竞争（`session.rs:778`） | 应用时 | 进队列，轮末写入 |
| 24 | `/copy` | A | 改读 `App` 上的「上一条回复」快照 | 否 | 修复误报；复制的是上一轮已完成的回复 |
| 25 | `/agents …` | A | 读写全局注册表 | 否 | 照旧 |
| 26 | `/jobs list/<id>/clean` | A | 只读或清理已结束的 job | 否 | 照旧 |
| 27 | `/jobs cancel` | A | 已有确认（`commands/jobs.rs:38`） | 否 | 照旧（询问） |
| 28 | `/export` | 待定 | 只读会话文件，但当前这轮写到一半 | 否 | 待定：可以按 A 处理，只导出已落盘的部分，并注明「不含进行中的这一轮」；也可以归 C。建议 A |
| 29 | `/import` | C | 替换 Agent | 是 | 同 #13 |
| 30 | `/skill:<name>` | — | 不是控制操作，而是一条用户消息 | — | 修复丢弃：和普通文本一样，对话中作为 steer（走 `SteerTurn`） |
| 31 | `/skills` | A | 改读 `app.skills_cache`（`follow_up.rs:328` 已维护） | 否 | 修复误报 |
| 32 | `/tools` | A | 改读新增的 `app.tools_cache` 快照 | 否 | 修复误报 |
| 33 | `/mcp` | A | 只读 manager 状态 | 否 | 照旧 |
| 34 | `/reload` | B | 只改 Agent 的 skills、hooks、注册表、system prompt，影响下一次请求，不动会话 | 应用时 | 磁盘读取和解析立即做（错误立即报告）；应用部分进队列（§9 偏离 2：初稿归 C） |
| 35 | `/settings` | A | 只写 `settings.toml`；其中 Thinking 一行改的是**默认值**，不影响当前 Agent | 否 | 照旧 |
| 36 | `/keybindings` | A | 只写 `settings.toml` | 否 | 照旧 |
| 37 | 插件命令 | A | 插件在自己的任务里运行；它发出的用户消息已走 steer | 否 | 照旧 |
| 38 | `/orchestrator` 查看 | A | 读 `app.orchestrator` | 否 | 照旧 |
| 39 | `/orchestrator on/off` | B | 换注册表和 system prompt | 应用时 | 进队列 |
| 40–41 | `/profile list/show` | A | 只读 | 否 | 照旧；`show` 加无效引用提示（§4） |
| 42 | `/profile use <name>` | B | 换 provider | 应用时 | 立即离线校验（`resolve_endpoint_in`，`profile_cmd.rs:606` 起），失败当场报错、不入队；成功则入队 |
| 43 | `/profile use`（picker） | A→B | 选择是 A，选中之后按 #42 处理 | 否 | 可以打开 |
| 44 | `/profile edit` | A / B | 编辑器只读写 profile 文件，属于 A；保存的若是当前 profile，需要重新加载（`panels.rs:198`），这一步属于 B | 仅应用时 | 可以打开和保存；当前 profile 的重新加载进队列 |
| 45 | `/profile create`（向导） | A | 只写新 profile 目录；探测不需要 Agent | 否 | 允许 |
| 46 | `/profile create --copy`、`copy_as_new` | A | 只写文件 | 否 | 照旧 |
| 47 | `/profile rename` | A / C | 非当前仅改文件；当前涉及目录、启动规格与 Agent 标签，不能分两次提交 | 改当前时需要 | 非当前立即改；当前要求空闲且无继承旧名的 live/queued agent，直到提交前均不得先改文件 |
| 48 | `/profile delete` | A | 当前 profile 本来就禁止删 | 否 | 照旧；若队列里有 `use` 指向它，删除时一并取消并提示 |
| 49 | `/goal status/clear` | A | 只改 `App` | 否 | 照旧 |
| 50 | `/goal <condition>` | A | 对齐访谈已在后台运行 | 否 | 照旧 |
| 51–52 | `/loop`、`/schedule` | A | 只改 `App` 状态，迭代只在空闲时触发 | 否 | 照旧 |
| 53 | `/background` | A | 已有自己的 pending（`background_pending`） | 否 | 照旧；§3.6 规定它与 `pending_changes` 的先后 |
| 54 | `/memory` | A | endpoint 改读 `app.session_conn` | 否 | 修复空 endpoint |
| 55–56 | `/dream` | A | 已有 `session_conn` 回退 | 否 | 照旧 |
| 57 | `/effort`（查看） | A | 读 `app.thinking` | 否 | 照旧 |
| 58 | `/effort <level>` 与 Shift+Tab | B | 改 `context.thinking` | 应用时 | 进队列。Shift+Tab 在对话中按「队列里的值」循环，状态栏实时显示 `⏭ effort→high` |

**统计**（按上表 56 行计）：A 36 行；B 6 行（#6、#23、#34、#39、#42、#58）；混合 3 行（#43、#44 为 A/B，#47 为 A/C）；C 7 行（#1、#4、#12'、#13、#15、#16、#29）；待定 3 行（#10'、#12、#28）；#30 是用户消息，不属于控制操作。最终计数在实现时以 `TurnPolicy` 的单元测试为准。

待定项在拍板前按保守默认实施：`/backup export`、`/export` 对话中明确拒绝；`/account remove` 不允许删现用端点或当前 profile 引用的账户，其他删除仍须确认。`/profile use` picker 本身不持有 Agent；具体选择在确认时再分类。`TurnPolicy` 对需要 App 状态的子动作使用规范化意图（如当前 profile rename），不是按命令字符串猜测。

### 2.3 为升级到 A 需要补的快照

| 快照 | 现状 | 补充 |
|------|------|------|
| `app.skills_cache` | 已有（`follow_up.rs:328`） | `/skills` 改读它 |
| `app.tools_cache: Vec<(String, ToolSource)>` | 无 | 在 `refresh_status` 里从 `a.registry.entries()` 复制 |
| `app.last_reply: Option<String>` | 无 | 在 `refresh_status` 里取最后一条助手文本 |
| `app.session_path: PathBuf` | 只有 `app.session_id` | 在 `refresh_status` 里复制 `a.session_path` |
| `app.endpoint_usage` | 已有 | `/usage` 的主 agent 部分改读它 |
| `app.session_conn` | 已有（`goal/drive.rs:790`） | `/memory` 改读它 |

### 2.4 `TurnPolicy`

新模块 `src/mode/tui/turn_policy.rs`：

```rust
pub(in crate::mode::tui) enum TurnClass { Immediate, Deferred, NeedsIdle, Prompt }

/// 纯函数：只看动作本身，不看 App。
pub(in crate::mode::tui) fn classify(action: &KeyAction) -> TurnClass;

/// 「本轮是否在进行」的唯一判断。取代散落的
/// `agent.lock().await.is_none() || app.status == Status::Streaming || compacting(app)`。
pub(in crate::mode::tui) fn turn_busy(app: &App, turn_task_live: bool) -> bool;
```

- 分类按 `KeyAction` 而不是 `SlashCmd` 来做。理由：同一个 `SlashCmd` 的不同子命令分类不同（`/profile show` 是 A，`/profile use` 是 B），而 `dispatch_slash` 已经把子命令解析成了不同的 `KeyAction`；按键触发的动作（Shift+Tab、面板里的按键）也会产生同样的 `KeyAction`。
- `handle_action`（`actions/handle.rs` 开头）在 `match` 之前统一判断：`turn_busy` 为真时，Deferred 转去 `pending::enqueue`，NeedsIdle 走统一的拒绝或排队，Immediate 照常执行。
- 各处原有的就地检查（§1.3 中标为「拒绝」的位置）在第 1 期保留为防御性断言：正常路径下已经不会走到。第 3 期确认无误后删除。
- `classify` 用穷举 `match`、不写 `_ =>`：新增 `KeyAction` 时编译器会强制作者给它分类。

## 3. `pending_changes` 语义

### 3.1 数据结构

新模块 `src/mode/tui/pending.rs`：

```rust
pub(in crate::mode::tui) enum PendingChange {
    Profile { name: String },                    // /profile use
    Model { choice: ModelChoice },               // 只存意图，不存凭据或已解析 endpoint
    Effort(Option<ThinkingLevel>),               // /effort、Shift+Tab
    Orchestrator(bool),                          // /orchestrator on|off
    Reload,                                      // /reload、保存当前 profile
    RefreshAccountRouting,                       // 账户保存后的运行态刷新
    ReapplyProfile { name: String },             // 当前 profile 保存后的应用，不切换 profile
    SessionName(Option<String>),                 // /name <name>
}

pub(in crate::mode::tui) struct Pending {
    items: Vec<(u64 /*seq*/, PendingChange)>,
    next_seq: u64,
}
```

字段放在 `App` 上：`app.pending: Pending`，条目另带入队时刻及会话代号。`/compact` 是 C，单独保留一个可撤销的 `compact_requested`，不要混同提示队列；`/pending` 可以一起展示。

### 3.2 合并规则

每个变体有一个「键」，按键合并：

1. **同键后者覆盖前者**，并移到队尾。例如连续两次 `/profile use`，只保留最后一次。
2. **回到原值就删除**：例如 `/effort high` 之后又 `/effort` 回到当前值，这一项直接移除，提示「已取消」。
3. **不同键不互相删除**：按提交顺序应用，Profile 成功时使用其配置本来就会覆盖相关运行态；Profile 失败时仍保留先前成功的 Model/Effort。取消中间项后不复活已合并项。仅当不存在可改变该值的前序项时，才用第 2 条省略无变化的操作。
4. `Reload` 只保留一项。
5. `compact_requested` 只保留一次，配置队列完成后再启动 compaction，见 §3.6。

### 3.3 立即校验

入队之前先做所有**不需要 Agent** 的校验，失败就当场报错，不入队：

- `Profile`：profile 是否存在、TOML 能否加载、`resolve_endpoint_in` 能否解析（这一步只读 `accounts.toml`，离线）。这正好覆盖了用户遇到的「unknown account `default`」：现在是切换时才报错，改为下命令时立即报错。
- `Model`：立即校验参数格式；到队首时按此前已应用的 profile 和最新账户配置解析（`picked_endpoint` 依赖 Agent），再启动带超时的后台 `ModelProbe`。
- `Reload`：磁盘读取和解析立即做，解析错误立即报告；应用时会重新读一遍，以防这期间文件又被改了。

### 3.4 应用时机与顺序

**唯一的入口** `apply_pending(term, app, &agent_slot)`，在以下三处调用：

| 位置 | 时机 |
|------|------|
| `event_loop.rs` 原 568 行 `finish_model_probe` 处、585 行取 follow-up 之前 | 本轮结束，统一门接管旧探测提交 |
| `event_loop.rs` 原 244 行 `finish_model_probe` 处、253 行开始新一轮之前 | 空闲 tick，统一门接管旧探测提交 |
| `CompactFinished` 处理之后（`event_loop.rs:166` 一段） | compaction 结束 |

前提条件：turn 已 join、slot 可用、不在 compaction 中。暂时不可用则下个 tick 再试，缺失 Agent 且无法归还时报告错误、不发起新 turn。需要等待模型探测时挂起**发起新轮**，但不等待网络 future：事件循环继续处理按键、取消、退出与重绘。探测完成、超时或撤销后恢复 drain；队首阻塞期间不越过它提交后续项。

轮末 `handle_action(next)`（605）和空闲 tick 的 follow-up、retry、goal/loop 应在选择或移除条目前通过同一个提交门；`StartTurn` / `ChatTurn` 入口也做最后防线，避免按键、插件或递归动作绕过。提交门未开时保留原顺序、draft 和来源；已取出的 Agent follow-up 应移到保序暂存区，不能被 idle tick 遗忘。用同一机制接管旧 `model_probe` 的提交，避免迟到结果覆盖更新的配置；撤销及会话切换使旧探测代号失效。

应用顺序 = 队列顺序（合并规则已经处理好依赖）。每一项调用现有函数，不写第二套逻辑：

| 变体 | 调用 |
|------|------|
| `Profile` | `handle_profile_use(.., activate = true)`（`profile_cmd.rs:560`），去掉其中的 busy 检查 |
| `Model` | 复用 `ModelProbe` 判定和 endpoint swap；未完成时显示「验证模型中，下轮等待」，超时/失败即清除本项并继续 |
| `Effort` | `apply_effort`（`effort_background.rs:57`） |
| `Orchestrator` | `try_apply_orchestrator_toggle`（`commands/dispatch.rs:699`） |
| `Reload` | `handle_reload`（`reload.rs:3`） |
| `ReapplyProfile` / `RefreshAccountRouting` | 前者仅在目标仍是当前 profile 时按保存后的配置重载；后者在边界重建路由快照，不静默替换现用 endpoint |
| `SessionName` | `session::set_session_name` |
| 独立的 `compact_requested` | 配置应用结束后启动 compaction，优先于取出下一条提示 |

### 3.5 失败处理

- 每一项独立应用。一项失败只输出一行红色错误，例如 `⏭ profile→work 未生效：unknown account \`default\``，然后继续应用其余各项。
- 失败的项从队列移除，不重试：配置错误重试也不会好，用户修好之后再下一次命令即可。
- 成功、失败、入队确认统一写入有界操作结果区，不进入对话滚动区；保留现有用于回放的结构化 `ThinkingChange` 等会话元数据，但不为操作新增用户或助手消息。复用现有函数前拆出无 UI 的应用结果，不能把已经打印并返回 `Ok(())` 当作应用成功。

### 3.6 与其他队列的先后

本轮结束时，顺序固定为：

1. 回收本轮任务及 Agent，不单独提交旧模型探测结果。
2. **`apply_pending`**：按队列顺序结算 profile、模型、思考强度等改动；成功项生效，失败项报告后移除。
3. `pending_follow_ups` → `compact_queue` → `pick_follow_up_held`（已有）
4. `after_loop_iteration`、goal 评估、`background_pending` 交接（已有）

理由：

- 用户在本轮中既改了 profile、又 steer 了一句话：steer 留在 ledger 里，成为下一轮的输入。下一轮应该用新的 profile，因为两件事都是在本轮中提出的，用户期待的就是「下一轮用新配置回答我」。
- 如有 `compact_requested`，配置提交后、取出 follow-up 前启动；完成后恢复统一提交门。仅从未完成的 `compact_queue` 中回放提示，不因取不到 Agent 而丢失其内部 follow-up。
- goal/loop 的下一次迭代、turn retry 都在第 4 步之后的 tick 中开始，同样使用新配置。
- `/background` 交接前也等队列提交；worker 仍按既有交接协议继承配置，不能假定所有会话级覆盖都会被序列化。

### 3.7 撤销与查看：`/pending`

| 命令 | 行为 |
|------|------|
| `/pending` | 列出队列：序号、内容、入队时间 |
| `/pending cancel <n>` | 删除第 n 项 |
| `/pending cancel all` | 清空 |

控制中心面板里也有同样的操作（§5）。`/pending` 是 A 类。

### 3.8 状态栏

在页脚 `operational` 段（`draw/footer.rs:173` 附近，和 `streaming` 并列）加一段：

- 一项：`⏭ profile→work`
- 多项：`⏭ profile→work +2`
- 颜色用青色，和 `streaming`（黄）、goal/loop（品红）区分开。
- 宽度不够时退化为 `⏭3`。

### 3.9 退出时

- 仅在确认退出后（不是打开或取消确认框）丢弃队列及未提交探测，不阻止退出；在终端退出摘要里显示 `⏭ 2 项未生效的改动已丢弃：profile→work, effort→high`。
- 不在退出时「顺手应用」：退出前去改 profile 当前值（`profile::switch` 会写磁盘），会在用户没看到结果时改变下次启动的行为。是否要提供「退出时仍保存 profile 切换」的选项，列为**待定**（§9）。
- 用户按 Esc 取消本轮：队列照常应用。取消的是这一轮，不是用户的配置意图。

## 4. `/profile show` 标出无效的账户引用

### 4.1 问题

用户的 config：

```toml
[orchestrator]
model = "default/anthropic/claude-opus-5-5"
```

账户库里没有叫 `default` 的账户。`/profile show` 不提示，直到 `/profile use` 时 `resolve_named` 才报「unknown account `default`」（`src/account.rs:1009`）。

现在 `routing_show_lines`（`src/mode/tui/routing.rs:58`）对 worker pool 的条目已经会显示「unavailable: account not configured」（同文件 150 行附近），但对 `[orchestrator] model` 只在「Profile model」一行原样显示（约 100–108 行），不做校验；`[workers] default` 也不校验。

### 4.2 设计

新增纯函数（`routing.rs`）：

```rust
pub(super) struct RefProblem { field: &'static str, reference: String, reason: String }

pub(super) fn profile_ref_problems(
    profile: &str,
    cfg: &Config,
    account_ids: &[&str],   // AccountStore::accounts() 的键
) -> Vec<RefProblem>;
```

检查以下引用；带账户前缀的引用，账户必须存在于 `account_ids` 中，或者等于隐式账户 `@<profile>`：

| 字段 | 来源 |
|------|------|
| `[orchestrator] model` | `cfg.orchestrator.model` |
| `[workers] default` | `cfg.workers.default`（`config.rs:302`） |
| `[workers] pool` 每一项 | `cfg.workers.pool` |
| `[workers] tiers`、`max_difficulty` 的键 | 只给警告（不影响切换） |

显示：

- `/profile show` 的顶部（「Orchestrator」块之前）出现红色块：
  ```
  ✗ [orchestrator] model = default/anthropic/claude-opus-5-5
    账户 `default` 不存在 —— /profile use 会失败
    修复：/profile edit，或 /account add default
  ```
- `/profile list`（`profile_cmd.rs:29` 的 `profile_list_lines`）在有问题的 profile 名后标 `✗ 1 个无效引用`。
- 控制中心 Profiles 页签同样标红（§5）。
- `/profile use` 入队前复用这组诊断；切换失败原因仍由实际解析器裁定（例如可跳过的 worker pool 项不必阻断切换）。隐式账户和无前缀继承采用解析器的规则，不把离线发现列表当作账户存在性的依据。

只读 `accounts.toml`，离线、不发请求，所以在对话中也能执行，属于 A 类。

## 5. 控制中心面板

### 5.1 现有面板与浮层

| 名称 | 实现 | 显示位置 | 与对话的关系 |
|------|------|---------|-------------|
| agent 面板 | `src/mode/agent_panel.rs`（`enum Tab` 在 117 行，`Focus` 在 256 行） | **alternate screen**：左侧是对话和 dock，右侧是面板（`dock_layout.rs:283` `draw_split`，`agent_panel.rs:658` `split`） | 打开期间 scrollback 输出先暂存（`agent_panel::hold`），关闭时补写；支持 F2 切换焦点 |
| `/account` 面板 | `src/mode/account_panel.rs`（`Tab`：Settings / Models / Stats） | dock 内（`draw/dock.rs:197`），高度由 `AccountPanel::wanted_height` 决定（`dock_layout.rs:74`） | **独占键盘**（`keymap.rs:304`）；打开期间 tick 不开始新一轮（`event_loop.rs:253`） |
| 各种 picker 和菜单 | `dock_overlay_open`（`dock_layout.rs:40`） | dock 内 | 独占键盘 |

有两个问题：

1. `/account` 面板打开时，`event_loop.rs:253` 和 291 行把它当作模态框，**暂停了 follow-up 和 goal/loop**。控制中心要在对话进行中长时间开着，不能沿用这种行为。
2. agent 面板已经实现了「左边对话、右边面板、F2 切换焦点」，这正好是控制中心需要的外壳。

### 5.2 决定：控制中心就是 agent 面板的外壳加上页签

**不新做第二个面板。** 把 agent 面板泛化成「右侧面板」。外壳保持不变：alternate screen、`draw_split`、`Focus`、F2、Esc 关闭、scrollback 暂存。内容按顶层页签分派：

```
 Profiles │ Accounts │ Agents │ Jobs │ Pending
```

- **Agents** 页签就是现在的 agent 面板。它内部的二级 tab 原样保留，作为这个页签的子视图：现在是 Brief / ModelCalls / Activity / Timeline / TimelineDetail，M4 之后是 Live / Time / Steps / Brief。
- 每个页签实现同一个小 trait，外壳只负责分派：

```rust
pub trait PanelPage {
    fn title(&self) -> &'static str;
    fn hints(&self) -> &'static str;
    fn handle_key(&mut self, k: KeyEvent) -> PageEvent;  // Action(KeyAction) | Note(String) | None
    fn draw(&self, buf: &mut Buffer, area: Rect);
    fn refresh(&mut self, now: Instant);                  // 沿用 stamp + 1 秒检查
}
```

- 页签里的操作一律返回 `KeyAction`，交给 `handle_action`，由 `TurnPolicy` 分类（§2.4）。面板**不自己**判断是否在对话中。

### 5.3 打开与关闭

| 方式 | 行为 |
|------|------|
| **F3**：新增 `ActionId::ControlCenter`，序列化名 `control_center`，可以在 /settings → Keybindings 改绑 | 面板没开时，打开到上次的页签，焦点给 Panel。面板已开时，把焦点给 Panel，等同于用 F2 切到面板。不做「再按一次关闭」，以免和 F2 混淆 |
| `/panel [profiles\|accounts\|agents\|jobs\|pending]` | 打开到指定页签 |
| `/agents <id>`、agents picker | 打开到 Agents 页签并选中该 agent（与现在一致） |
| `/account`（无参） | 第 2 期起改为打开控制中心的 Accounts 页签，取代 dock 内的面板 |
| Esc（焦点在面板上） | 关闭面板，焦点回 Console；**绝不中断本轮**（沿用 agent-steps.md D15） |
| `/agents close-panel`、`/panel close` | 关闭 |

为什么选 F3：`src/keys.rs` 里已经支持 F1–F12（112、149 行），目前只有 F2 被占用；F1 常被终端占作帮助键（agent-steps.md §4.4 的结论）；F3 紧挨着 F2，好记。如果终端不上报 F3，可以改绑，或者用 `/panel`。快捷键最终由用户拍板（§9）。

### 5.4 焦点与按键

焦点模型完全沿用 M1（agent-steps.md §4.3–§4.7，实现在 `keymap.rs:551-600`）：

- **焦点在面板（Panel）**：按键只交给当前页签，可打印字符不会进入输入框。
- **焦点在控制台（Console）**：面板只认 F2、F3，其他按键一概不截获。输入框照常可用：对话进行中按回车，仍然经 `submit_or_chat`（`submit.rs:239`）变成 `SteerTurn`（`submit.rs:269`）。

外壳的公共按键（所有页签相同）：

| 键 | 行为 |
|----|------|
| F2 | 切换焦点 |
| Esc | 关闭面板 |
| `{` / `}`，备用 Ctrl+PgUp / Ctrl+PgDn | 切到上一个 / 下一个顶层页签 |
| `1`–`5`（Agents 页签除外） | 直接跳到对应的顶层页签 |
| Ctrl+C | 全局语义，不变 |

在 Agents 页签里，`Tab`、`1`–`4`、`[` / `]` 保持 M1/M4 的含义：切换子 tab、切换 agent。所以顶层页签不用 `Tab` 切换，免得和子 tab 冲突。顶层改用 `{` / `}`（Shift+`[` / `]`），和切换 agent 的 `[` / `]` 成对，好记。

各页签的按键：

| 页签 | 键 | 动作 | 分类 |
|------|----|------|------|
| Profiles | ↑ / ↓ | 选择 profile | — |
| | Enter | `use` 选中的 profile | B（对话中入队） |
| | `e` | 打开 profile 编辑器 | A；保存的是当前 profile 时，重新加载按 B 处理 |
| | `n` / `c` | 新建 / 复制为新的 | A |
| | `r` | 改名（在底部一行内输入） | A / B |
| | `d` | 删除（沿用 `profile_delete` 的确认） | A |
| | `s` | 展开路由详情，即 `/profile show`，包含 §4 的标红 | A |
| Accounts | 沿用 `AccountPanel::handle_key` | 设置、启用或停用模型、统计 | A |
| Agents | 沿用 M1/M4 | 查看、切换 agent | A |
| | `x` | 停止选中的 agent（需确认） | A |
| Jobs | ↑ / ↓、Enter | 选择 job，查看输出尾部 | A |
| | `x` | 取消 job（对话中先确认，沿用 `jobs_gate`） | A |
| Pending | ↑ / ↓、`x` / Del | 选中一项、撤销这一项 | A |
| | `X` | 全部撤销 | A |

### 5.5 布局

```
┌ 对话（焦点在面板时变暗）─────────────┐╔ 控制中心 ● focus ═══════════════════╗
│ …模型正在输出…                       │║ Profiles│Accounts│Agents│Jobs│Pending║
│                                      │║ ▸ default        (active)           ║
│                                      │║   work      ✗ 1 个无效引用           ║
│                                      │║   cheap                             ║
├ dock ────────────────────────────────┤║─────────────────────────────────────║
│ streaming · ⏭ profile→work           │║ ✓ 已记下：本轮结束后切到 work        ║
│ > █                                  │║ Enter use · e edit · s show · Esc   ║
└──────────────────────────────────────┘╚═════════════════════════════════════╝
```

- 宽屏沿用 `agent_panel::split`：右侧约 45%，两列各至少 40 列。窄于 80 列时，按焦点全宽显示 Console 或 Panel；F2 往返，保留已输入的草稿及页签状态。
- 面板底部两行：**结果行**，显示本次操作的确认或错误；**按键提示行**。
- 状态栏里的 `⏭` 标记显示在左侧的 dock 页脚中（§3.8），面板关闭后仍然可见。

### 5.6 与对话滚动区的关系：结果不写入对话记录

- **A 类**：在面板里操作的结果，只显示在结果行和页签内容里，**不调用 `insert_line`**，所以不进 scrollback。会话 JSONL 本来就不记录这些输出；这里的保证是，屏幕上的对话流也不会被它们弄乱。
- **A 和 B 类使用同一个有界、可翻页的操作结果区**。输入框里执行也走结果区；面板关闭时在输入框上方的 dock 显示摘要，可用 dock 结果视图查阅全量内容。结果视图不自动抢焦点；OS 剪贴板等特殊副作用保留，`/image` 改用单独预览而非对话记录。B 类在结果行和页脚提示入队，在同一结果区报告生效或失败。主动发给模型的 Skill/插件消息不是操作结果。
- 面板打开期间，模型输出照常先暂存，关闭面板后补写（`agent_panel::hold` / `release`，见 `dock_layout.rs:478` 起的 `close_agent_panel`），不丢失，也不会和面板内容交错。

### 5.7 面板不再按模态框处理

控制中心打开时，**不暂停** follow-up 和 goal/loop：`event_loop.rs` 253 行和 291 行的守卫列表里不加控制中心。理由：用户开着面板，就是想一边看一边让对话继续跑。

`/account` 的 dock 面板（`app.account_panel`）在第 2 期被 Accounts 页签取代，届时从这两处守卫里移除。account editor、profile editor、各种确认框这类**真正的模态框**，仍然留在守卫里。

## 6. 与 M1 / M4 的关系及合并方案

### 6.1 关系

| 里程碑 | 状态 | 与本设计的关系 |
|--------|------|---------------|
| M1：焦点模型、F2、`close-panel`、`/agent` 别名 | **已完成**（提交 b433907） | 控制中心直接复用：`Focus`、`FocusSwitch`、Esc 只关面板、`draw_split` 的变暗和双线边框 |
| M4：agent 面板改成四个 tab（Live / Time / Steps / Brief） | 未开始，依赖 M3 | 这四个 tab 成为控制中心 **Agents 页签内部**的子 tab |

### 6.2 合并方案

1. **只有一套外壳。** `App` 上的 `agent_panel: Option<AgentPanel>`（`tui.rs:1453`）改名为 `side_panel: Option<SidePanel>`，增加 `page: TopTab` 字段和各页签的状态。`app.agent_panel_id` 移入 Agents 页签自己的状态。
2. **两级 tab。** 顶层是 `TopTab { Profiles, Accounts, Agents, Jobs, Pending }`；Agents 页签内部是 `agent_panel::Tab`。M4 只改内部这一级，与顶层无关。
3. **按键分层。** 外壳先处理 F2、F3、Esc、`{` / `}`，其余按键交给当前页签。M4 的 `1`–`4` 只在 Agents 页签内生效，与 §5.4 的规则一致。
4. **代码落点。** 新模块 `src/mode/side_panel.rs` 放外壳和页签分派。`agent_panel.rs` 保留 agent 视图，包成 `AgentsPage`。`account_panel.rs` 保留，`AccountPanel` 实现 `PanelPage`，绘制位置从 dock 内改到右侧面板。
5. **合并顺序。** 第 2 期先做外壳和 Profiles、Accounts 两个页签；Agents 页签先直接包住现有的 agent 视图，5 个旧 tab 原样保留。M4 放在第 2 期之前或之后做都可以，前提是 M4 不改外壳。agent-steps.md §7.5 的 M4 计划需要补一句：「`Tab` 枚举和 `draw_panel` 现在是 Agents 页签的内部实现」。第 3 期做 Jobs、Pending 两个页签并清理旧代码；若 M4 尚未合入，3b 接手原 M4 的内部视图交付。
6. **不做两套。** `/agents <id>` 和 `/panel agents` 打开的是同一个面板，`/account` 和 `/panel accounts` 也一样。

## 7. 风险与测试清单

### 7.1 竞态

| 风险 | 分析 | 对策 / 测试 |
|------|------|------------|
| 本轮结束与入队同时发生 | 两者都在同一个事件循环里处理（`handle_action` 和 `None =>` 分支在同一个 `select!` 中），不会真正并发。但入队时，本轮可能已经结束，而 `app.status` 还没切回 Idle | 入队后如果 `turn_busy` 已经为假，立即调用一次 `apply_pending`。测试：`pending_applies_immediately_when_turn_already_ended` |
| 应用时 slot 被 compaction 拿走 | 轮末应用之前，Compact 项可能已经启动 | 合并规则保证 `Compact` 永远最后应用；`apply_pending` 发现 slot 为空，就把整个队列推迟到下一个调用点。测试：`pending_waits_while_compacting` |
| 探测还没完成 | `Model` 项要等探测结果 | 保持事件循环可操作，并阻止启动新一轮；超时后继续。测试：`pending_model_kept_until_probe_finishes` |
| 应用期间又有新的入队 | `apply_pending` 执行期间不处理按键 | 先 `take` 走整个队列再逐项应用，期间新入队的项进入新队列 |

### 7.2 锁

- Agent 已归还后才提交。用 `try_lock` 做短时间提交，不能持 guard 调用会再取同一把锁的函数，也不能跨网络、磁盘长 I/O 或 redraw 持锁；按准备/提交拆分。锁暂不可用时保留队列并保持提交门关闭。
- 面板的按键处理**绝不**调用 `lock().await`，沿用 `account_panel_event` 的做法（`panels.rs:221-230` 的注释：「Never wait on the agent from a key press」）。测试 `panel_keys_never_wait_on_agent_lock`：让一个任务一直持有 slot 的锁，同时向面板发送按键，断言处理不阻塞。

### 7.3 Prompt cache

- Profile、模型、工具列表或 system prompt 变化可能降低下一轮缓存命中率（Claude 缓存断点见提交 228979b），取决于 provider 和实际前缀；入队、查看及撤销本身不改本轮 prompt。避免重复重建同一配置，不承诺缓存命中或失效次数。

### 7.4 Windows

- 在 Windows Terminal 和 conhost 实测 F2/F3 的键码上报及改绑；被宿主截获时用 `/panel`。
- 在非美式键盘上，`{` / `}` 可能要按 AltGr，crossterm 在 Windows 上会把它报告成 Ctrl+Alt 组合。匹配时要忽略这种修饰键，并保留 Ctrl+PgUp / Ctrl+PgDn 作为备用。测试：`top_tab_keys_accept_altgr_brackets`。
- Windows 实测 alternate screen 的 resize、异常退出与回到主屏后的光标恢复，不假定扩展后的外壳已验证。

### 7.5 行为回归

| 风险 | 测试 |
|------|------|
| 正在进行的这一轮被中途换了 provider | `deferred_never_touches_running_turn`：模拟本轮进行中（slot 为空），依次执行 `/profile use x`、`/model y`、`/effort high`，断言 Agent 没被修改，队列里有 3 项 |
| 下一轮没有用上新配置 | `pending_applied_before_follow_up_starts`：队列里有 profile 切换，同时有一条 steer；本轮结束后，断言新一轮开始时 `app.active_profile` 已经是新值 |
| 一项失败挡住了其他项 | `pending_failure_does_not_block_others` |
| 又出现静默无效 | `needs_idle_commands_always_answer`：对每个 C 类动作，在对话中执行，断言 scrollback 或结果行里有一行提示 |
| `/new` 在检查之前就产生了副作用 | `new_session_mid_turn_keeps_goal_and_panel` |
| 控制中心打开时 follow-up 停了 | `control_center_does_not_pause_follow_ups` |
| 分类有遗漏 | `turn_policy_classifies_every_action`：靠穷举 `match` 在编译期保证；另加一张表驱动测试，覆盖 §2.2 的每一行 |

## 8. 分期任务拆解

总原则：

- 每期由 1 个 agent 完成，不超过 8 步，每步 20 分钟内能完成。**验证只放在最后一步**：先跑定向测试，再跑一次全量 `cargo test` 和 `cargo clippy --all-targets`。
- **新测试一律写在新模块自己的 `tests.rs` 里**，例如 `src/mode/tui/turn_policy/tests.rs`、`src/mode/tui/pending/tests.rs`，不要往 `src/mode/tui/tests.rs` 里加：那个文件有 1 万多行，另一个 agent 正在改它，冲突概率最高。确实需要 `App` 测试夹具时，从 `tests.rs` 里 `pub(super)` 导出现有的构造函数，只改一行。
- 冲突热点：`keymap.rs`、`event_loop.rs`、`actions/handle.rs`、`tui.rs`（`App` 字段）。同一时间只让一期去改它们。

### 总览

| 期 | 内容 | 依赖 | 可否并行 |
|----|------|------|---------|
| 1a | `TurnPolicy`、快照、修复静默无效和误报、`/profile show` 标红 | 无 | 否（改 handle.rs） |
| 1b | `pending_changes`：B 类入队、轮末应用、状态栏 `⏭`、`/pending` | 1a | 否 |
| 2a | 右侧面板外壳 `SidePanel`、F3、`/panel`、把 Agents 页签包进来 | 1b | 可以和 M3 并行；不能和 M4 并行 |
| 2b | Profiles、Accounts 两个页签；`/account` 改为打开页签 | 2a | 否 |
| 3 | Jobs、Pending 两个页签；移除冗余入口检查；与 M4 对齐 | 2b | 否 |
| 3b（如需） | 将 M4 四个子页实装在同一控制中心 | 3、M3；M4 已交付则不重做 | 不与 M5 并行 |

### 第 1a 期：TurnPolicy 与诚实的回复

- **目标**：对话进行中，每个命令要么执行，要么明确说明为什么不能执行。不再出现静默无效或误报。只读命令改读快照，对话中也能用。`/profile show` 标出无效的账户引用。
- **改动文件**：新建 `src/mode/tui/turn_policy.rs`（以及 `turn_policy/tests.rs`）；`src/mode/tui.rs`（声明模块，`App` 新增 `tools_cache`、`last_reply`、`session_path`）；`src/mode/tui/follow_up.rs`（`refresh_status` 填快照）；`src/mode/tui/actions/handle.rs`（入口分类、Copy、Memory）；`src/mode/tui/actions/show.rs`（ListSkills、ListTools）；`src/mode/tui/actions/session.rs`（Name，以及 NewSession/Resume 的副作用顺序）；`src/mode/tui/actions/agents.rs`（WorkerUsage）；`src/mode/tui/commands/dispatch.rs`（Skill 改为 steer）；`src/mode/tui/routing.rs`（`profile_ref_problems`）；`src/mode/tui/panels.rs`（show）；`src/mode/tui/profile_cmd.rs`（list 标记）。
- **步骤**：
  1. 新建 `turn_policy.rs`：`TurnClass`、对 `KeyAction` 穷举 `match` 的 `classify`（照 §2.2 分类；B 类在本期先按 C 处理，即明确拒绝，1b 再改为入队）、`turn_busy(app, turn_task_live)`。
  2. 在 `handle_action` 开头接入：`turn_busy` 且为 NeedsIdle 或 Deferred 时，统一输出一行黄色提示「本轮进行中：<命令> 需等本轮结束」，然后返回。`Compact` 维持原样，1b 再改。
  3. `refresh_status` 新增三个快照（§2.3）。
  4. `/skills`、`/tools`、`/copy`、`/name`（查看）、`/usage`、`/memory` 改读快照或 `session_conn`（§2.2 #20、#22、#24、#31、#32、#54）。
  5. `NewSession`、`ResumeSession` 中的 `close_agent_panel`、`end_goal_and_loop` 挪到 Agent 检查之后（`actions/session.rs:13-14, 209-210`）。
  6. `SlashCmd::Skill` 在对话中改为 `SteerTurn`（`commands/dispatch.rs:492`）；先确认 §1.3 #30 的「被丢弃」确实存在。
  7. `routing.rs` 新增 `profile_ref_problems`；接入 `show_active_profile`（`panels.rs:37`）和 `profile_list_lines`（`profile_cmd.rs:29`），按 §4.2 显示红色块和 `✗` 标记。
  8. 验证：先跑新测试，再全量 `cargo test`、`cargo clippy --all-targets`。
- **新增测试**：
  - `turn_policy_table_matches_design`：§2.2 每一行对应的 `KeyAction`，分类正确。
  - `turn_busy_single_source`：Streaming、`turn_task` 存活、compacting 三种状态都判定为 busy。
  - `needs_idle_commands_always_answer`：对话中执行每个 C 类动作，都有一行提示。
  - `new_session_mid_turn_keeps_goal_and_panel`。
  - `skills_tools_copy_answer_mid_turn`：slot 为空时，三者都读快照，并给出非空的正确结果。
  - `skill_invocation_mid_turn_steers`。
  - `profile_ref_problems_flags_missing_account`：用户的真实情况，`default/anthropic/claude-opus-5-5` 且没有 `default` 账户。
  - `profile_ref_problems_accepts_implicit_account`：`@<profile>` 不报错。
  - `profile_list_marks_invalid_profile`。
- **验收**：对话中裸 `/profile` 仍列出 profiles；`/profile use <name>` 在 1a 明确提示等待，1b 改为入队。§1.3 中标为「静默无效」或「误报」的 9 个命令，全部给出正确结果或明确提示。用户的 config 执行 `/profile show` 时出现红色块。`cargo test`、clippy 通过。
- **依赖**：无。
- **冲突**：`actions/handle.rs`、`tui.rs`、`follow_up.rs`。另一个 agent 正在改 `src/mode/tui/tests.rs`，本期不碰它。

### 第 1b 期：pending_changes

- **目标**：B 类命令在对话中立即校验、入队，本轮结束后、下一轮开始前按顺序应用；单项失败不影响其他项；可以查看和撤销；状态栏显示 `⏭`。`/compact` 改为真正排队。
- **改动文件**：新建 `src/mode/tui/pending.rs`（以及 `pending/tests.rs`）；`src/mode/tui/turn_policy.rs`（Deferred 走入队）；`src/mode/tui/event_loop.rs`（三个应用点）；`src/mode/tui/profile_cmd.rs`（`handle_profile_use` 拆成校验和应用两部分）；`src/mode/tui/effort_background.rs`；`src/mode/tui/actions/handle.rs`（SwapModel、CycleThinking、Compact）；`src/mode/tui/actions/agents.rs`（SetOrchestrator）；`src/mode/tui/reload.rs`；`src/mode/tui/draw/footer.rs`；`src/mode/tui.rs`（`SlashCmd::Pending`、`slash_items`、`App.pending`）；`src/mode/tui/commands/dispatch.rs`；`src/mode/tui/quit.rs`。
- **步骤**：
  1. `pending.rs`：`PendingChange`、`Pending`、按 §3.2 的合并规则实现 `enqueue`（纯函数，不依赖 `App`）。
  2. 各 B 类动作的入队前校验（§3.3）：把 `handle_profile_use` 拆成 `validate_profile_use`（离线、复用 `profile_ref_problems`）和 `apply_profile_use`；`/model` 先验格式、轮末解析并异步探测；`/reload` 先做解析。
  3. `apply_pending`：按队首次序推进，等待探测时不越过它；逐项提交，失败写操作结果区。
  4. 接入 §3.4 三个边界及 `StartTurn` / `ChatTurn` 的提交门；探测未完成时保留 follow-up 并继续响应 UI。`Compact` 走独立请求位。
  5. Deferred 入队并确认；Shift+Tab 按队列里的值循环。解除已确认的 A 类命令入口拒绝，先接 dock 结果视图，后续页签复用。当前 profile 保存及账户写入与运行态应用分开。
  6. 在页脚的 `operational` 段加 `⏭`（`draw/footer.rs:173` 附近），按 §3.8 退化显示。
  7. `/pending`、`/pending cancel <n>|all`；退出时丢弃并打印一行（§3.9）；`/profile delete` 同时取消队列中指向被删 profile 的项。
  8. 验证：先跑新测试，再全量 `cargo test`、`cargo clippy --all-targets`。
- **新增测试**（另加 `pending_commit_gate_keeps_ui_responsive`：探测等待时可撤销、可重绘，且不提前启动 follow-up、goal/loop、retry 或手动下一轮）：
  - `pending_merge_last_profile_wins`
  - `pending_back_to_current_removes`
  - `pending_profile_failure_keeps_earlier_successes`
  - `pending_model_after_profile_is_kept`
  - `pending_validation_rejects_unknown_account`：报错文案与 §4 一致，不入队。
  - `deferred_never_touches_running_turn`
  - `pending_applied_before_follow_up_starts`
  - `pending_failure_does_not_block_others`
  - `pending_waits_while_compacting`
  - `pending_model_kept_until_probe_finishes`
  - `pending_applies_immediately_when_turn_already_ended`
  - `compact_mid_turn_queues_and_runs_after`
  - `footer_shows_pending_marker_and_degrades`
  - `pending_cancel_by_index_and_all`
  - `quit_discards_pending_with_notice`
- **验收**：对话中执行 `/profile use work`，立即回复「已记下」，状态栏显示 `⏭ profile→work`；本轮不受影响；下一轮用 work。配置引用了不存在的账户时，当场报错。`/pending cancel` 能撤销。`cargo test`、clippy 通过。
- **依赖**：1a。
- **冲突**：`event_loop.rs`、`actions/handle.rs`、`tui.rs`、`draw/footer.rs`（另一个 agent 改过 `draw/dock.rs`，`footer.rs` 与它相邻，注意 rebase）。

### 第 2a 期：右侧面板外壳与 F3

- **目标**：把 agent 面板泛化为带顶层页签的 `SidePanel`；新增 F3 和 `/panel`；Agents 页签原样包住现有的 agent 视图，行为不变；面板打开时不暂停对话的后续动作。
- **改动文件**：新建 `src/mode/side_panel.rs`（以及 `side_panel/tests.rs`）；`src/mode/mod.rs`（声明模块）；`src/mode/agent_panel.rs`（实现 `PanelPage`）；`src/mode/tui.rs`（`agent_panel` 字段改为 `side_panel`、`SlashCmd::Panel`）；`src/mode/tui/dock_layout.rs`（`open_agent_panel`、`close_agent_panel`、`draw_split`）；`src/mode/tui/keymap.rs`（551 行那一段改为外壳按键 + 页签分派）；`src/keys.rs`（`ActionId::ControlCenter`，默认 F3）；`src/mode/tui/commands/dispatch.rs`。
- **步骤**：
  1. `side_panel.rs`：`TopTab`、`PanelPage` trait、`PageEvent`、`SidePanel`（外壳状态：页签、焦点、结果行）；页签栏的绘制。
  2. `agent_panel` 的视图实现 `PanelPage`，成为 `AgentsPage`；`app.agent_panel_id` 移入其中。
  3. `App.agent_panel` 改为 `side_panel`，`dock_layout.rs` 中打开、关闭、绘制的函数跟着改；`/agents <id>` 打开 Agents 页签。
  4. `keys.rs` 新增 `ControlCenter`（`control_center`，默认 `f3`，加进 `all()`）。
  5. `keymap.rs`：外壳按键（F2、F3、Esc、`{` / `}`、Ctrl+PgUp/PgDn、页签以外的数字键），其余按键交给 `PanelPage::handle_key`；在 Agents 页签里保持 M1 的全部按键。
  6. `/panel [tab|close]`：加 `SlashCmd::Panel`，加进 `slash_items`，补全页签名；其余页签先显示「第 2b/3 期实现」占位。
  7. 结果行，以及 `PageEvent::Action` 交给 `handle_action` 的通路；确认 `event_loop.rs:253/291` 的守卫中没有 side panel。
  8. 验证：先跑新测试和现有的 M1 面板测试，再全量 `cargo test`、`cargo clippy --all-targets`。
- **新增测试**：
  - `f3_opens_control_center_and_focuses_panel`
  - `panel_command_opens_named_tab`
  - `agents_tab_keeps_m1_keys`：Tab、`[`、`]`、Esc、F2 的行为和 M1 一致（复用 M1 测试的断言）。
  - `top_tab_keys_cycle_pages`
  - `top_tab_keys_accept_altgr_brackets`
  - `control_center_does_not_pause_follow_ups`
  - `panel_keys_never_wait_on_agent_lock`
  - `control_center_rebind_in_keybindings_menu`
- **验收**：F3 打开面板，`{` / `}` 切换页签；`/agents <id>` 的体验与现在完全相同；面板开着时，对话、steer、goal/loop 照常进行。现有的 M1 测试全部通过，`cargo test`、clippy 通过。
- **依赖**：1b（Pending 页签的数据来源；外壳本身不依赖，但为了避免同时改 `keymap.rs`，排在 1b 之后）。
- **冲突**：`agent_panel.rs`、`keymap.rs`、`dock_layout.rs`。**不能和 M4 同时进行**；如果 M4 先合入，本期第 2 步改为包住 M4 的四个 tab。

### 第 2b 期：Profiles 与 Accounts 页签

- **目标**：在面板里查看、切换、编辑 profile，并看到无效引用的标红；Accounts 页签取代 dock 里的 `/account` 面板；面板里的操作不写 scrollback。
- **改动文件**：新建 `src/mode/side_panel/profiles.rs`；`src/mode/account_panel.rs`（实现 `PanelPage`，绘制位置改到右侧面板）；`src/mode/tui/panels.rs`（`handle_account_command` 无参时改为打开页签；`account_panel_event`）；`src/mode/tui/event_loop.rs`（253、291 行守卫去掉 `account_panel`）；`src/mode/tui/draw/dock.rs`（去掉 197 行的 dock 内绘制）；`src/mode/tui/dock_layout.rs`（74 行的高度分支）；`src/mode/tui/keymap.rs`（去掉 304 行的独占分支）。
- **步骤**：
  1. `ProfilesPage`：列表、active 标记、`profile_ref_problems` 的 `✗` 标记；`s` 展开路由详情（复用 `routing_show_lines`，输出到页签而不是 scrollback）。
  2. Profiles 的动作：Enter 对应 use（B）、`e` 编辑、`n` / `c` 新建或复制、`r` 改名、`d` 删除，全部转成现有的 `KeyAction`。
  3. 接入共用操作结果区；profile 编辑、创建、复制、删除等命令与面板共用处理器，去掉旧的 turn 禁止项。不在事件循环里等待向导探测。
  4. `AccountPanel` 实现 `PanelPage`；`/account` 无参时打开 Accounts 页签。
  5. 删除 dock 内的 `account_panel` 绘制、独占按键分支、高度分支和模态守卫。
  6. profile 编辑器和账户编辑器仍然作为模态框，从面板里打开；关闭后回到原页签。
  7. 将账户写入与运行态路由刷新分开；文件操作可立即执行，刷新入队，禁止对话中删除当前引用的账户（待拍板前的保守默认）。
  8. 验证：先跑新测试和现有的 account panel 测试，再全量 `cargo test`、`cargo clippy --all-targets`。
- **新增测试**：
  - `profiles_tab_marks_invalid_refs`
  - `profiles_tab_use_mid_turn_enqueues`
  - `profiles_tab_actions_do_not_write_scrollback`
  - `account_command_opens_accounts_tab`
  - `accounts_tab_no_longer_pauses_turns`
  - `editor_from_panel_returns_to_tab`
- **验收**：用户截图的场景，在对话中按 F3 → Profiles → Enter，就能完成「已记下，本轮结束后生效」；面板操作不在对话区留下任何内容；`/account` 打开的是面板里的页签。`cargo test`、clippy 通过。
- **依赖**：2a。
- **冲突**：`account_panel.rs`、`panels.rs`、`event_loop.rs`、`draw/dock.rs`（另一个 agent 改过这个文件，开工前先确认它已合入）。

### 第 3 期：Jobs、Pending 页签与收尾

- **目标**：补齐 Jobs、Pending 两个页签；删除第 1a 期保留的防御性就地检查；与 M4 对齐文档。
- **改动文件**：新建 `src/mode/side_panel/jobs.rs`、`src/mode/side_panel/pending.rs`；`src/mode/tui/actions/jobs.rs`；`src/mode/tui/commands/jobs.rs`；`src/mode/tui/profile_cmd.rs`（复核并移除已由策略覆盖的入口检查，保留 Agent 实际归还的断言）；`src/mode/tui/panels.rs`（11 行）；`src/mode/tui/model_picker.rs`（13 行）；`src/mode/tui/actions/handle.rs`（508、530、545、794 行）；`src/mode/tui/actions/agents.rs`（179 行）；`src/mode/tui/effort_background.rs`（65-68 行）；`src/mode/tui/follow_up.rs`（406 行的文案）；`docs/design/agent-steps.md`（§7.5 补一句说明）。
- **步骤**：
  1. `JobsPage`：列表、尾部输出、`x` 取消（对话中沿用 `jobs_gate` 先确认），数据来自 `JobManager::shared_peeked`。
  2. `PendingPage`：列出队列，`x` / Del 撤销一项，`X` 全部撤销；队列为空时显示说明文字。
  3. Agents 页签加 `x` 停止 agent（需确认），复用 `StopAgents`。
  4. 移除已由 `TurnPolicy` 覆盖的重复命令入口检查，保留 slot 所有权、任务状态和业务保护断言。
  5. 当前 profile rename 的空闲及 live/queued agent 检查必须在改盘之前，且面板和命令共用。
  6. 在 agent-steps.md §7.5 补上「`Tab` 是 Agents 页签的内部实现」，在 §1 加上对本文档的引用。
  7. 清理：`dock_overlay_open` 和模态守卫里不再出现面板相关的字段。
  8. 验证：先跑新测试，再全量 `cargo test`、`cargo clippy --all-targets`。
- **新增测试**：
  - `jobs_tab_cancel_confirms_mid_turn`
  - `pending_tab_cancel_updates_footer`
  - `agents_tab_stop_requires_confirm`
  - `command_entries_share_turn_policy`：快捷键、面板动作、slash 对同一语义动作给出相同的 busy 处置。
- **验收**：五个顶层页签全部可用；命令的忙态策略由 `TurnPolicy` 统一决定；`cargo test`、clippy 通过。
- **依赖**：2b。M4 已合入则做兼容验收；否则进入下列 3b，不另做一套面板。
- **冲突**：`actions/handle.rs`、`profile_cmd.rs`；`docs/design/agent-steps.md`（如果 M4 正在改这个文档，由协调者合并）。

### 第 3b 期（M4 尚未合入时）：Agents 四个子页

- **目标与验收**：同一控制中心内实现 `Live / Time / Steps / Brief`；旧归档降级可读，不保留重复视图；F2、Esc、1–4 与 Agents 范围一致。
- **改动文件**：`src/mode/agent_panel.rs`、`src/mode/agent_detail.rs`、`src/mode/model_calls.rs`、`src/mode/mod.rs`、`src/mode/tui/keymap.rs`；新建 `src/mode/agent_steps.rs` 及其测试模块。
- **步骤**（各 ≤20 分钟）：1. 接 M3 数据适配与 stamp 缓存；2. 定义四子页，接数字键；3. Live 卡片及展开；4. Time 汇总及 `d` 细节；5. Steps 表；6. Brief 归拢 plan 并删除重复入口；7. 运行定向测试、M1 回归及一次全量验证。
- **新增测试**：`agents_legacy_archive_degrades`（无账本可读）、`agents_plan_only_in_brief`（不重复）、`agents_thinking_loaded_on_expand`（按需读）、`agents_time_detail_toggles`（往返）、`agents_refresh_only_when_stamp_changes`（更新不过量）、`agents_digits_only_switch_child_tabs`（不串到顶层）。
- **依赖和冲突**：第 3 期与 M3；与 M5 按顺序做，不并写 `agent_panel.rs` 或 `keymap.rs`。

## 9. 决定、偏离与待定

### 9.1 对协调者初稿的修正

| # | 初稿 | 本稿 | 理由 |
|---|------|------|------|
| 1 | `/compact` 归 C，「已有排队」 | C，但需要**新做**排队 | 核实发现 `actions/handle.rs:793-794` 只提示「/compact when it ends」，没有任何排队；有排队的是 compaction 期间提交的**提示**（`compact_queue`） |
| 2 | `/reload` 归 C | B | reload 只改 Agent 的 skills、hooks、注册表和 system prompt，不动会话，和 `/profile use` 的性质相同（`/profile use` 本身末尾就会调用 `handle_reload`） |
| 3 | `/account` 面板是 A，未提子命令 | `add`、`edit`、`import` 也归 A；`remove` 待定 | 这些只写 `accounts.toml`，正在进行的这一轮已经建好 provider；路由刷新已经有 `account_routing_stale` 机制 |
| 4 | `/profile create` 是 A | 带向导的 `create` 也是 A | 向导的探测不需要 Agent；现在的拒绝（`profile_cmd.rs:203`）没有必要 |
| 5 | 第 1 期一期完成 | 拆成 1a、1b | 合起来超过 8 步；1a（分类、修误报）单独就有价值 |
| 6 | 第 2 期一期完成 | 拆成 2a（外壳）、2b（页签） | 外壳的改动和 M1/M4 的冲突面最大，单独一期便于审查 |
| 7 | 新增 | 修复静默无效和误报（9 个命令） | 初稿的盘点没有覆盖到这一类，它们比明确拒绝更糟 |
| 8 | 操作结果不写入对话记录 | 面板和输入框命令使用同一操作结果区 | 两种入口一致，对话不插入管理命令输出 |
| 9 | 新面板 | 复用 agent 面板外壳，`/account` 并入 | 避免出现两套面板（初稿也要求合并） |

### 9.2 需要用户拍板

1. **快捷键**：控制中心用 F3 吗？顶层页签用 `{` / `}` 切换（备用 Ctrl+PgUp/PgDn）吗？
2. **`/account remove`** 删的是正在使用的账户时：拒绝（建议），还是允许、等下一轮再报错？
3. **`/backup export`、`/export`** 在对话中：只导出已落盘的部分并注明（建议），还是要求等本轮结束？
4. **退出时**队列里还有未生效的改动：只丢弃并提示（建议），还是提供「退出时仍保存 profile 切换」的选项？
5. **`/new`、`/resume`、`/fork`、`/import`** 在对话中：明确拒绝（建议），还是也排队到本轮结束？
6. **`/profile rename`** 改当前 profile、而 live agent 还在继承旧名字时：继续拒绝（建议）？
