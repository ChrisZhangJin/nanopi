# Agent 可观测性（Observability）— 设计稿

**最终设计（已确认，按 M1→M4 实现）。** 分支 `feat/agent-observability`，基于 `feat/pr5-port`。文中命令、事件与数据均为合成示例。

## 0. 目标与非目标

优先回答：**任务结束后，58 分钟到底花在哪？** 先交付可从归档重开的、能对账的时间线，再让同一事实支撑实时状态条、确定性告警（只通知）、托管后台命令。所有耗时按观测边界解释；响应头等待包含客户端传输、网络、服务端排队与处理，不叫「模型思考」，不估算精确 token，不从安静推断死锁。

```text
 supervisor 生命周期 ─┐
 provider / SSE ───────┤   显式、安全类型             supervisor 增量 reader / reducer
 agent loop / bash ────┼─> worker event writer ─┬─> timeline.jsonl ─┬─> Live strip
 pause / JobManager ───┘                        └─> timeline.live ──┼─> Watchdog → 通知
                                                                    ├─> Detail / Timeline
                                                                    └─> Jobs 状态视图
 JobManager 另持有进程、退出通知与私有输出；不通过日志驱动控制操作。
```

- **持久化：** 归档内追加的 `timeline.jsonl`、终态可重建缓存 `timeline-summary.json`；短寿命覆盖文件 `timeline.live` 不作为历史。三者都位于 worker 的归档目录，只随归档一起由现有 `archive::{auto_prune,clean_runs}` 删除（§1.4）。工具时长基线只存每个哈希键最近的成功时长样本（§3.2）。Jobs 的私有输出缓冲与观测文件分开，归属会话，不随归档保留。
- **仅内存：** 活状态、读游标、权限/进程句柄、watchdog 去重、参数指纹及密钥（本功能不新增持久化；通知通道遵循 §7）。
- **观测面从不记录：** prompt、回复、命令/参数、路径、工具输出正文、原始错误、账号/端点、密钥和真实 provider call id。普通 transcript 与用户主动读取 job 输出不在观测面内。关闭 diagnostics 也可用；不读其输出。
- **始终开启：** worker 时间线没有配置开关；每个 worker 都写，非 worker 进程中 writer 是空操作。

**非目标（本版本）**

- orchestrator / 主会话（顶层 agent）不写时间线，也不在其上做状态条、watchdog 或 jobs 之外的改动；只覆盖 worker。
- 不做 LLM 复盘：确定性 watchdog 是唯一事实来源；原 `agent_watch` 的定时 LLM 状态检查已删除（§3.3，附录 A）。
- 不做任何自动处置：watchdog 只通知，不取消 job、不 kill、不 steer、不暂停。
- 不处理共享 `target/` 的 cargo 构建锁竞争：这是 orchestrator 的调度责任（§6.8）。

## 1. 共享事件模型

### 1.1 已有挂点与分流决策

| 位置 | 现在做什么 | 对时间线的意义 |
|---|---|---|
| `src/diagnostics/mod.rs` | `Metric::{Run, Turn, ProviderRequest, HttpHeaders, FirstByte, FirstContent, ResponseBody, RetryBackoff, ToolCall, ToolExecute, BashOutput, AutoContinue, RetryScheduled, ProviderError, StreamIdleTimeout, …}`；`Span`（有 id 和父 span，`Instant` 计时）、`backoff()`、`Body::chunk`、`heartbeat()` | **挂点正确，但输出不能复用**：只有显式开启才写；文件会轮转；writer 满了会丢弃（有 `dropped_total`）；`detailed` 级别会带命令前缀、错误文本等敏感内容；`heartbeat()` 只给 TUI 事件循环用。 |
| `src/provider/{anthropic,openai}.rs` | 每次 `ProviderRequest` span 内：`HttpHeaders` 子 span、`attempt` 计数、各重试分支里的 `diagnostics::backoff(...)` 和 `worker_events::record_retry_wait(...)` | 这里能精确切分：发请求 → 收到响应头 → 读取响应体 → 重试等待。 |
| `src/provider/sse.rs` `observed_bytes` / `with_idle_timeout` | 统计响应体字节数、首字节时间；空闲超时会发 `StreamIdleTimeout` | 复用字节计数和首字节挂点；响应体阶段不从首字节才开始。 |
| `src/agent/loop_.rs` `run_turn`（Turn span）、`FirstContent`、`ProviderError`、`maybe_compact` | 一轮对话、首个内容、provider 错误、上下文压缩 | 用于划分轮次和压缩时间。 |
| `src/agent/loop_.rs` `run_one_tool` / `run_one_tool_inner`（`ToolCall`、`ToolExecute`） | 每个工具调用一个 span；`execute_tool_calls` 可并行执行 | 工具时间，并行工具会重叠。 |
| `src/agent/worker_events.rs` | 每个 worker 目录下的 `events.jsonl`：`AttemptStart/Resume/ProviderFailure/RetryWait/AutoContinue/Recovered`，固定分类，加锁追加，**超过 200 行时裁剪到 100 行** | 重试/恢复语义已经确定，`ProviderState::from_events` 依赖它。会裁剪，所以**不能作为完整历史**。 |
| `src/tool/agent.rs` | `WorkerClock`（`Queue`/`Execution`）→ `worker-timings.json`（`LifecycleTimings`）；每次 attempt 前写 `AttemptStart`/`Resume`，失败写 `ProviderFailure`/`AutoContinue`，自动续跑后完成才写 `Recovered`；`archive_first_attempt` 把旧 transcript 移到 `first-attempt/` | supervisor 侧负责：排队、进程边界、跨进程的续跑和换路由。 |
| `src/watchdog/evidence.rs` `snapshot` / `deterministic_warning` | 读取 transcript 的 mtime（`quiet_secs`）和 `worker_events::tail(…,200)` | 现在的"安静"判断只看 transcript mtime。 |
| `src/mode/agents_strip.rs` `ProviderState::from_events`、`status_text`、`Phase` | 实时状态条：`starting… / ▶ tool / thinking · after X / replying / provider unavailable …` | `thinking · after` 这个说法实际上包含了服务端等待，属于本文要修正的措辞。 |
| `src/mode/agent_panel.rs`、`src/mode/agent_detail.rs` `load_card`/`render_card` | 只读面板和卡片；卡片已显示 `timings: queue · execution · merge …` | 时间线视图挂在这里，读的是磁盘目录，所以任务结束后或重新打开归档时都能用。 |
| `src/archive.rs` | `mark_interrupted`、`clean_runs`/`auto_prune` | 进程崩溃后的状态和归档保留期限。 |
| `src/tool/agent_ctl.rs` / `mode/worker_pause.rs` | `pause.request` / `pause.ack` | 暂停时间。 |

`worker_events::events.jsonl` 仍供旧消费者使用。它加锁追加且每次检查行数，200→100 行裁剪；混入阶段事件会挤掉失败证据、改变 `ProviderState::from_events`。独立 `worker_timeline` 共享**代码位置**，不共享 `diagnostics::Span` 的 ID、特性开关、轮转、有损输出或 `Detail`。时间线自身也是尽力记录，但显式报告缺口。`watchdog::snapshot` 今天还抽 transcript 活动，不作为时间线或 watchdog 的输入。

### 1.2 `TimelineLine` v1：字段及边界

每行必需 `v=1, seq, proc, at, mono, k`。`seq` 在同一 writer 进程单调递增，入队前分配，以 `(proc,seq)` 去重；`proc` 由 supervisor 为自身和每次启动分配随机 128-bit 实例 ID，不用 PID、文件最大值或 `--continue` 前的序号。`dispatch` 是同一次执行的随机 ID（文件内可有多次独立执行）；每个流的首条注册记录携带它。作用域如下：

| 字段 | 含义 |
|---|---|
| `at, mono` | Unix 毫秒用于显示/跨重开排序；writer 进程内单调毫秒用于时长。 |
| `target_proc` | supervisor 的 `proc_start/exit` 所指子进程；记录的 `proc` 仍是 supervisor。 |
| `attempt, cont` | `attempt` 为路由尝试；换路由递增并将 `cont` 归零，同路由自动续跑递增 `cont` 并更换 `proc`；手动续跑是新 `dispatch`。 |
| `id, parent, turn, batch` | span 键 `(proc,id)`；`parent` 引用同进程 span；`turn` 与 `batch` 是进程内编号，批次由 `execute_tool_calls` 划定。 |
| `req, try` | provider 请求键 `(proc,req)`，物理尝试键 `(proc,req,try)`，`try` 从 0 开始；`retry_wait` 用失败 `try` 标记，后继为 `try+1`。 |
| `call, job, corr` | `call` 为该工具调用在本 dispatch transcript 中 `tool_call` 条目的 1 起序号（子进程续跑时从已有条目数继续；不存上游 call id，标签见 §5.3）；`job` 为会话内随机 128-bit ID，`corr` 为本地生成的跨生命周期随机关联键，连接启动调用、后台 lane 和等待调用，不授权访问。 |
| `ph, tool, outcome, status, cause, exit_code` | `ph` 见下表；`tool` 为固定枚举 `bash/read/write/edit/find/grep/ls/agent/job_start/job_output/job_wait/job_cancel/job_list/step_done/mcp/external`；`outcome` 为 `ok/error/cancelled/timeout/interrupted`；HTTP `status`、`provider::Diagnostic` 封闭 `cause`，以及 job 数值退出码；没有文本回退。 |
| `bytes, out_bytes, ttfb_ms, quiet_ms, wait_ms, from_mono, dropped` | 累计响应/工具字节，body 首字节偏移，距最近一次对应字节进展（从未有字节则从阶段开始算），计划等待长度；`from_mono` 用于后置完整 span；`dropped` 是 writer 本轮累计失败入队/写入数。未知不写，不等于零。 |
| `anchor_mono` | 同机器共享单调钟的可选采样，用于时间轴投影；不参与单进程时长计算。 |

`k` 的封闭值为 `run_start/run_end/proc_start/boot/proc_exit/begin/end/progress/recovered/step/cap_reached`。边界记录提供其作用域的 ID；`begin` 带 `id,ph` 和适用的关联字段，`end` 按 `id` 配对，带终态和可选计数；`end+from_mono+ph` 是自足的完整 span。`recovered` 带 `req,try`，发生在 adapter 确认完整响应成功时，不是收到 HTTP 2xx；即使它丢失，请求/进程终止边界也清除 live 标记。旧 `Recovered` 只作为兼容历史标记，不跨请求复用。`step` 只携带 1 起的步骤序号与公共事件元数据，不记录摘要、文件或检查内容。跨进程续跑失败不能伪造 `req`，仅由 supervisor 的 `(dispatch,attempt,cont)` 冷却阶段表示。

| `ph` | 起止与归因 |
|---|---|
| `queue`, `startup` | `WorkerClock::{start,stop}` 的排队；通过 spawn 前后的 supervisor 边界与 worker ready/首个实际操作决定启动结束，若二者都缺则启动后时段未知。 |
| `turn`, `request`, `proc` | `run_turn`、adapter `ProviderRequest`、监督进程生命周期的容器；不各自再分配墙钟。轮次开始也是进展。 |
| `headers`, `body` | `HttpHeaders` 挂点从开始发送到收到响应头或失败；`body` 从响应头交给 body reader 到消费完成、错误、取消/Drop。`observed_bytes` 统计字节，`FirstContent` 可推进活快照，不记录内容。收到响应头但未消费的非流式错误体只有实际读边界可用才计入。 |
| `retry_wait`, `pause` | `backoff` 实际 sleep；supervisor 续跑若确有冷却同样记录。暂停从有效 `pause.ack` 到恢复/退出，不从 `pause.request` 算。 |
| `tool`, `exec` | `run_one_tool` 外层至结果，`ToolExecute` 内层仅供展开；进展在工具完成或 `BashOutput` 累计字节增加。 |
| `compact`, `local`, `merge`, `verify` | 实际压缩（不计无操作 `maybe_compact`）；`local` 不写行，是聚合时「子进程存活但无叶子 span」的剩余时间；归档发布前的合并/验证。共享批次验证只作旁注，不在每个 worker 重复入账。 |
| `job` | `JobManager` 启动到退出/清理；单独 lane，不参与父 agent 墙钟。`job_wait` 是独立 `tool` span，使用相同 `corr`。 |

### 1.3 时间、进展、派生接口

总耗时是 supervisor `run_start→run_end` 的单调差值（排队至任务终态发布，不含日后归档打开）。同进程 span 用 `mono`；Linux 优先在 supervisor 与子进程同时记录同一系统单调基准 `anchor_mono`（仅同主机、同 boot 的继承执行），向父轴投影；移植回退用 `boot.at−proc_start.at` 作近似偏移，先与启动/退出边界及 `at`/`mono` 漂移校验。墙钟只用于排序、展示和近似定位，不直接相减分配时长。异常或冲突窗口标 `clock_jump` / 未对齐、计未知，不能夹取成伪精确段；系统休眠是否进入累计取决于所选单调钟语义，不用墙钟跳变补造休眠时长。重启绝不拼接不同时钟域；每个 `dispatch` 单独对账，若显示合计则只加各次运行。没有可信结尾则只有已观测下界。

`timeline.live`（每个 writer 单独作用域，替换而非追加）沿用 `TimelineLine` 身份和阶段字段：`progress` 快照含当前活跃 span（最多 32 个，保留请求/暂停和最长的工具）、当前字节统计和各自 `quiet_ms`；独立心跳内存槽每 15 s 更新 `proc,mono,seq`，即使进展未变。快照变更合并至多 1 Hz，writer 原子发布；丢失快照或 I/O 暂停都不是进程死亡证据。进展来自确知边界、收到 body 字节、完成工具、bash 输出增长和 `step` 提交；SSE ping/注释只算字节活跃、不是内容进展。暂停期间不延长业务进展静默。时间线 `progress` 仅有变化且每 span 最多 30 s 一条，不按块写。supervisor 的活句柄给出 `alive/dead/unknown`，不得用孤立旧 PID 判活。

以下是**同一 reducer 的派生投影**，不是第二套遥测：

- `LiveView`：当前 `dispatch,proc,attempt,cont`、`AgentState`、活跃 span、`elapsed_ms,quiet_ms,progress_age_ms,heartbeat_age_ms`、`liveness`（上述三值）、`data_quality`（`complete/partial/legacy`）。时龄基于同一单调轴或收到快照的本地时刻；失去可信采样时为未知。仅内存。
- `TimelineSummary`：`v, dispatch, elapsed_ms, coverage_ms`（可信截止；终态已知时可等于总长）、`data_quality, wall_ms`（按 `ph`，另有 `unknown`）、`unknown_ms, counts, top`（最多 10 个带身份、阶段、起止和实际时长的 span）。未知原因固定 `between_procs/crash_gap/dropped/clock_jump/no_data`；支持已知分母时算 `unknown_pct`。缓存结构另带 journal 的文件身份、长度及最后处理位置，仅本地用于验证，不上传。
- `Finding`：`rule` 为稳定枚举 `stream_silence/headers_slow/tool_overrun/tool_silent/same_failing_call/edit_failures/retry_storm/heartbeat_lost_alive/process_dead/no_progress/step_stalled/step_overdue/steps_unreported/unknown_high`（语义见 §3.2），`severity=info/warn`，匹配的 `dispatch/proc/req/id/job/tool` 按需，`observed, threshold` 与 `unit=ms/count/pct`；仅内存，不记渲染消息。参数诊断只向 reducer 提供同一指纹的失败计数；`fingerprint` 是**仅进程内**分组键，由内存中的每进程随机 `run_key` 计算（§3.2）；本地工具用时基线是独立统计库 `~/.nanopi/stats.db` 的 `tool_durations` 表，每个 `(repo, tool, class)` 一行汇总（`calls, total_ms, avg_ms, max_ms, last_ms, updated_at`），明文的 `repo` 是仓库根目录名、`class` 是命令类别或工具名（§3.2），不含完整命令、参数或路径。
- `JobView` 从同一身份和阶段派生：`job,corr,state,elapsed_ms,quiet_ms,out_bytes,outcome,exit_code`。任务操作的输入输出另有私有工具协议：`command,timeout_secs,max_wait_ms,cursor,max_bytes,next_cursor,output,truncated,lost_bytes,eof`，不进入遥测、基线或复盘；`state` 为 `running/cancelling/exited/failed/cancelled/timed_out`（超出并发上限直接拒绝，不排队；`failed` 指无法启动或被信号终止）。启动参数校验失败不创建 Job。

### 1.4 有界写读、故障与旧归档

`try_send` 到每 writer 1024 槽的有界队列，OS writer 批量加 `.timeline.lock` 追加（生产者不等锁/磁盘）；终态与损失计数保留一个有界发布槽，所有 I/O 失败不影响执行。按最大行 2 KiB 严格校验。每 worker 20 MiB：越过约 18 MiB 软阈值后停止记录 `progress` 采样及短的低优先 span，仍保留重要 span 的 `begin`/`end`（或带 `from_mono` 的完整 `end`）与固定汇总缓存，随后写一条 `cap_reached`；为 `cap_reached` 和终态预留尾部空间；超限改为未知，不用无位置的类别累计硬填墙钟。跨多个 writer 在侧锁内计额，运行中从不轮转、不删除已写的行。正常退出由后台 writer 排空并发布末端游标；supervisor 不阻塞 UI，若收不到确认则汇总标 partial，可重算，掉电不保证 fsync 持久化。

`TimelineReader` 记文件身份、长度、最后完整行后 offset；只读换行封闭记录，留半行待下轮，崩溃后续 append 先封闭坏尾，避免吞掉下一条完整行；跳过坏行，记录数据质量。替换或截断清缓存，从头重读；坏行、未知版本或字段值均不报 panic；可选字段向后兼容，破坏语义时升 `v`。首屏读取和后续增量均在 bounded blocking pool 完成，`offset` 按 agent 缓存且受可见范围和大小约束。摘要缓存上限 16 KiB、原子更换、必须验证源版本和游标，必要时从 journal 重算。

**保留期：** 时间线文件只存在于 agent 归档目录。`[agents] archive_keep_days`（默认 2，`0` = 永久保留）到期后，启动时的 `archive::auto_prune` 只把 run 瘦身（每个 agent 目录保留 `transcript.jsonl`、`timeline.jsonl`、`brief.md`、`report.md`、`plan.json`、`steps/`，run 目录保留 `index.md`、`run.pid` 并写 `.slim` 标记），用户显式的 `/agents clean`（`clean_runs`）才整目录删除；运行中或非终态的 worker 从不被清理。没有单独的时间线保留设置。

旧归档无 v1：读 `LifecycleTimings::load` 的排队/执行/合并/验证总量，各自保留原语义，不拼出总长；`events.jsonl` 只显示历史失败、尝试标记与**计划**冷却，不把 `wait_secs` 当实测；MVP 不猜 transcript 工具配对（没有可靠键与完整边界）。界面标「旧归档 · 无阶段对账」；时间线部分损坏时，不以这两类数据偷偷补洞。`archive::mark_interrupted` 保持终态来源；读归档不写入伪 `run_end`，也不恢复以前的 job。

## 2. 实时状态条（Live strip）

### 2.1 动机：今天的「stale retrying」

`status_text` 只要 `ProviderState::from_events` 返回 `Some` 就显示 `provider unavailable · … · retrying`。而 `from_events` 只在 `Recovered`（仅自动续跑后完成才写）、新 `AttemptStart` 或 10 min 衰减时清除；适配器内部 `record_retry_wait` 之后**成功**的请求不写任何东西。合成例子：

```text
12:00:00 retry_wait  (429, wait 20s, attempt=1)
12:00:20 try 1 成功 → 之后 9 分钟一直在跑 cargo build
strip 在 12:00:20–12:10:00 仍显示 "provider unavailable · rate limited · last: 429 · retrying"
```

用户看到的是错误事实（实际在运行工具），watchdog（`REPEATED_FAILURES`）也会被旧事件喂数据。

### 2.2 状态机

输入只有 §1.3 的 `LiveView`；无 `LiveView`（旧 worker/未写 timeline）时回退今天的 `Phase` 与 `ProviderState`，行为不变。优先级（从高到低取第一条满足的）：

| # | 状态 | 条件 | 退出 |
|---|---|---|---|
| 1 | finished / failed / stopped / interrupted | `AgentState` 为终态 | — |
| 2 | queued | `AgentState::Queued` 或活跃 `queue` | `queue` end |
| 3 | starting | 活跃 `startup`，或 `proc_start` 后尚无 `boot` | 首个 `turn`/`request` begin |
| 4 | paused | 活跃 `pause` | `pause` end |
| 5 | retry wait | 当前 `proc` 中有活跃 `retry_wait`，或 supervisor 续跑冷却 span 活跃 | 该 span end |
| 6 | compacting | 活跃 `compact` | end |
| 7 | tool running | ≥1 个活跃 `tool`；多个时显示最长的一个 `+N` | 全部 end |
| 8 | receiving | 活跃 `body` | end |
| 9 | waiting headers | 活跃 `headers` | end |
| 10 | idle between turns / local | 进程存活，无活跃叶子 span | 任何 begin |
| 11 | no data | `liveness=unknown` 且无快照 | 快照到达 |

「retrying / provider unavailable」的显示与清除规则：

1. **只看当前 `proc`**：`dispatch` 与 `proc` 都等于 `LiveView` 当前值的 `retry_wait`/失败才计入；旧 proc、旧 dispatch 的事件只出现在时间线历史中。
2. **只看打开的请求**：前缀「provider unavailable」仅在状态为 5（retry wait）或状态 9 且同一 `(proc,req)` 已有失败 `try` 时显示。
3. **成功即关闭**：同 `(proc,req)` 的 `recovered`，或该 `request` 的 `end`（任意 outcome），或 `proc_exit`，都清除该请求的重试标记。不依赖衰减计时器。
4. 续跑冷却（supervisor 层）只在冷却 span 活跃期间显示；新 `proc` 的 `boot` 到达即清除。
5. `events.jsonl` 和 `ProviderState` 保留给旧版 worker 和 watchdog 历史计数，但在有 `LiveView` 时**不再驱动**状态条文字。

### 2.3 显示文本

正常宽度的时长复用 `format_elapsed`（`42s`、`3m05s`、`1h02m`）；窄宽度只保留最大单位（`42s`、`3m`、`1h`）。`<tool>` 是固定枚举；宽版附带的命令标签来自本地 transcript（§5.3，经 `sanitize` 和截断），没有则用 `bash #14`。

| 状态 | 正常宽度（≥ 60 列可用） | 窄（< 60） |
|---|---|---|
| queued | `queued 42s` | `queued 42s` |
| starting | `starting… 5s` | `start 5s` |
| waiting headers | `waiting for response headers 41s` | `wait hdr 41s` |
| 同上，有失败 try | `provider unavailable · 429 · try 2 · waiting headers 12s` | `retry#2 hdr 12s` |
| receiving | `receiving 12s · 48 KB` | `recv 12s` |
| tool running | `▶ $ cargo build · 12m03s · quiet 9m10s` | `▶ bash 12m quiet 9m` |
| 多个工具 | `▶ $ cargo test · 3m10s · +2 more` | `▶ bash +2 3m` |
| retry wait | `provider unavailable · last: 429 · retry in 23s (try 2)` | `retry in 23s` |
| 续跑冷却 | `continuing in 30s (continuation 2) · last: connection reset` | `cont#2 in 30s` |
| paused | `paused 1m30s` | `paused 1m` |
| compacting | `compacting context 18s` | `compact 18s` |
| idle/local | `working (local) 3s` | `local 3s` |
| no data | `running · no live data` | `running` |
| 终态 | 不变（`outcome` 或状态名） | 同 |

`last:` 由 `status`/`cause` 经 `provider::Diagnostic::text` 渲染，不使用 `events.jsonl` 的分类文本。`quiet` 仅当 `quiet_ms ≥ 60 s` 才附加；不出现 stuck/hung/deadlock/thinking 字样。

### 2.4 刷新节奏

- writer 每 ≤ 1 Hz 发布 `timeline.live`；
- UI tick（120 ms）**只读内存中的 `LiveView`**，只用 `Instant` 推进倒计时与已用时间；
- 一个后台任务（`spawn_blocking`，与 `watchdog::warning_scan_due` 同样的门槛）每 1 s 对**可见**的 agent 读 `timeline.live`（≤ 4 KiB）和 `timeline.jsonl` 增量，结果通过 channel 交回；
- 折叠的行和不可见的 agent 降到 5 s 一次。

## 3. 确定性 watchdog

### 3.1 通用规则

- 输入：`LiveView` + reducer 的增量事件 + 本地基线；**只产出 `Finding`**（§1.3），每次扫描 ≤ 1 Hz，与 `warning_scan_due` 同频。
- 去重键：`(dispatch, rule, 作用域 ID)`。同一键首次触发后，只有 `observed` 越过下一档（×2）或冷却 10 min 后才再报（重报只写 scrollback）；只有报过 warn 的键在条件消失后写一行 `… cleared`（只写 scrollback，不入 registry）；info 键消失时静默。
- 去向按严重度：
  - **warn**：写入 scrollback 的 `⊙` 行（黄色）；同一异常的**首次** warn 报告经 `registry.push_entry` 作为后台通知注入 orchestrator 的上下文（与 agent 完成报告同一通道），只一次。
  - **info**：不写 scrollback、不入 registry，只在该 agent 的状态条行尾显示简短标记（`⊙ headers_slow 47s`，多条时 `+N`）并在 Agent 面板首行显示完整消息；条件消失即消失。
- **只通知：不自动取消任何东西（包括 job）、不 kill、不 steer、不暂停。**
- 排队中、尚未启动 worker 进程的 agent（时间线里只有 supervisor 的 `run_start`/queue，没有 `proc_start`/`boot`）不评估心跳/进度/存活类规则（`stream_silence`、`headers_slow`、`tool_*`、`no_progress`、`heartbeat_lost_alive`、`process_dead`）。
- 自动续跑后，已 `proc_exit` 的旧进程上未关闭的 span 不算 active（`live_view`），不会再触发 `headers_slow`/`stream_silence`。
- 阈值全部可在 `[watchdog]` 配置中覆盖；`enabled = true` 默认开启（无模型调用，成本仅本地 I/O）。

### 3.2 规则目录

| `rule` | 信号 / 所需字段 | 默认阈值 | 防误报 | 严重度 | 消息（合成） |
|---|---|---|---|---|---|
| `stream_silence` | 活跃 `body`，`progress_age_ms`（SSE ping 只刷新 `quiet_ms`，不刷新内容进展，故以 `progress_age_ms` 为准，`quiet_ms` 写入消息作对照） | `max(60 s, 0.5 × NANOPI_STREAM_IDLE_TIMEOUT_SECS)` | 适配器自身的 120 s 空闲超时仍是唯一的终止者；只要有字节进展就重置 | info→warn（≥ 2×） | `a3: response stream quiet 2m10s (req 18, receiving)` |
| `headers_slow` | 活跃 `headers` 的已用时间（span `mono` 差）、`try` | 45 s（= 适配器首次响应头超时 60 s 的 3/4；重试时超时逐次加长：60 s → 120 s → 180 s 封顶，`provider::header_timeout_for`；阈值必须低于首次超时，否则 span 先被超时截断、规则不可达） | 去重按 agent（不按单次请求 span）：同一 agent 的多个慢请求只有一个键；不升级、不通知（只在状态条/面板显示） | info | `a3: waiting 3m05s for response headers (try 0)` |
| `tool_overrun` | 活跃 `tool`/`job` 的已用时间，对比该类别的 `avg_ms`；`tool`、`out_bytes` | info：`> max(avg × 3, avg + 2 min)`；warn：`> max(avg × 6, avg + 10 min)` 且该工具无输出；无论如何 `elapsed ≥ 2 min` 才评估 | `calls < 5` 时冷启动：30 min（bash/job）、5 min（其他），有输出进展时降为 info | info / warn | `a3: cargo test running 6m10s, usually ~1m12s` |
| `tool_silent` | 活跃 `tool`/`job`，`quiet_ms`，`liveness=alive` | 10 min | 仅 `bash`/`job`；进程存活才报；心跳缺失时改走 `heartbeat_*` | info→warn（20 min） | `a3: bash has printed nothing for 10m (process alive)` |
| `same_failing_call` | 同一 `fingerprint` 的工具连续失败计数 | 3 次（与 `STUCK_LIMIT` 一致） | 只对 `outcome=error`；指纹碰撞见下 | warn | `a3: the same tool call failed 3 times in a row`（所有工具，不只 bash） |
| `edit_failures` | 连续 `tool ∈ {edit, write}` 的 `end` 且 `outcome=error` | 4 次（任意参数） | 任一成功的 edit/write 清零 | warn | `a3: 4 edit/write failures in a row` |
| `retry_storm` | 当前 `proc` 内 `retry_wait` 计数与累计 `wait_ms`、`status`/`cause`；跨 proc 的 `cont` | 10 min 内 ≥ 5 次，或累计等待 ≥ 5 min，或 `cont ≥ 2` 且仍未成功 | 被 `recovered` 后计数衰减为 0 | warn | `a3: 6 provider retries in 10m (429 ×5, connection reset ×1)` |
| `heartbeat_lost_alive` | `heartbeat_age_ms`，supervisor 句柄 `alive` | > 180 s | 系统挂起（`clock_jump`）窗口排除；排队中尚未启动 worker 的 agent 不评估；只报一次 | warn | `a3: no heartbeat for 3m05s but the process is alive` |
| `process_dead` | 句柄 `dead`，`AgentState` 非终态 | 退出持续 ≥ 30 s | `report.md` front matter 的 `state` 已是终态则不报；自动续跑等待中（`continuing`/`retry_wait`，或新进程尚未启动——30 s 宽限覆盖）不报 | warn | `a3: worker process exited without a final state` |
| `no_progress` | `progress_age_ms` 且心跳正常 | 15 min（不在 pause/retry_wait/job_wait 内） | 进展定义见 §1.3，`step_done` 的 `step` 事件也算进展；长工具已有 `tool_overrun`/`tool_silent` 时合并为一条 | info→warn（30 min） | `a3: no progress for 15m (heartbeats normal, phase: local)` |
| `step_stalled` | `step` 事件（不同步骤数 `steps_done`、距上次提交 `step_age_ms`）、`elapsed_ms`、距上次工具输出/模型内容 `output_age_ms` | 距上次步骤（或开始）> max(预期单步×3, 20 min)；预期单步 = 已用时 ÷ 已完成步数，第一步前 15 min | 仅有有效 `plan.json`、进程存活、未暂停或等待重试且未全部提交；排队/启动中与自动续跑间隙不报；按 agent 去重 | info（始终 info，不升 warn；硬上限由 `step_overdue` 负责） | `a3: no plan step submitted for 46m (0/6 done, limit 45m)` |
| `step_overdue` | `step` 事件（`steps_done`、当前步已用时 `step_age_ms`）、计划步骤数 | 单步（距上次 `step_done` 或开始）> `[watchdog] step_max_minutes`（默认 30 min；0 关闭） | 同 `step_stalled` 的前提：有效 `plan.json`、进程存活、未全部提交；暂停、重试等待（`retry_wait`）、排队/启动中、自动续跑间隙不报；按 agent+步骤去重，同一步只通知一次 | warn | `a3: step 2/6 running 31m (limit 30m) — stop it, review the brief, split the remaining work into smaller steps and redispatch` |
| `no_edits` | transcript 增量读取：首次改文件（edit/write/apply_patch、写入项目的 shell 命令，/tmp 不算）或 `step_done` 之前的工具调用数；换模型后重新计数 | 调用数 ≥ `[watchdog] no_edit_calls`（默认 40；0 关闭），两倍时第二级 | 仅运行中且任务为改文件（intent `implement`，或无 intent 且 tag `coding`），有写工具，评估未给出 `files_changed` 0 或 `open_cause`；两级各通知一次编排者 | warn | `a3: 40 tool calls and no file change yet — send it a message to apply the decided approach now` |
| `steps_unreported` | agent 终态时已归档的 `steps/NN.md` 数量与计划步骤数 | 已提交 < 计划 | 只评估一次终态读取；最终 `report.md` 同步写 `steps_unreported: k/N planned steps submitted` | info | `a3: steps_unreported: 2/6 planned steps submitted` |
| `unknown_high` | `TimelineSummary.unknown_pct` | > 10% 且 `unknown_ms ≥ 60 s` | 只对终态或 `coverage_ms ≥ 10 min` | info | `a3: 14% of elapsed time is unaccounted (dropped records)` |

消息只由 `rule` + 数字 + 固定枚举模板渲染，任何地方都不说「卡住/死锁」。

**基线（`tool_overrun`）：**
- 存储：独立统计库 `~/.nanopi/stats.db`（目录 0700、文件 0600，`PRAGMA user_version = 2`）的表 `tool_durations(repo, tool, class, calls, total_ms, avg_ms, max_ms, last_ms, updated_at)`，主键 `(repo, tool, class)`，索引 `tool_durations_class(tool, class)`。每个类别一行汇总，不存逐次记录；
- 键：`repo` = 仓库根目录名（不是完整路径；链接 worktree 归入主仓库）；`tool` = `bash/read/grep/edit/…`；`class` 沿用命令类别规则——**固定名单中的程序名或程序与子命令组合**（如 `grep`、`cargo build`）；未识别的命令统一记为 `shell`，非 bash 工具就是工具名。前台 bash 与后台 job 合并统计（都记 `tool=bash`）。明文存储，但只有这三个标签和数字；
- 每次**成功**调用（`outcome=ok`）一次 UPSERT：`calls+1`、`total_ms+本次`、`max_ms=max`、`last_ms=本次`、`avg_ms` 为指数移动平均（首次 = 本次，之后 `avg × 0.9 + 本次 × 0.1`）。从 transcript（前台调用）与 timeline（job lane）增量收集已完成的调用，内存中记住已记录的调用 id，每条只记一次；
- 写入在一个后台线程上批量进行（排队中的批次合并为一个事务），该线程复用自己的连接；读取只在出现新的工具调用时查一次，在该调用运行期间复用；
- 首次打开 `stats.db` 时把旧的 `~/.nanopi/feedback/ratings.db` 改名为同目录带时间戳的备份（保留，不删除），并删除旧的 `~/.nanopi/cache/tool-durations.json` 与 `baseline.key`（只删这两个文件，缺失即忽略），旧数据不迁移；
- 显示：Agent 面板在正在运行的工具上方固定一行 `cargo test · 1m12s / expected ~45s`，状态条宽行在工具用时后附 `/ expected ~45s`；无基线时不显示；
- 模型响应样本：同库表 `model_responses(id, at, model, ok, total_ms, headers_ms, body_ms, retries, retry_wait_ms)`（v2 新增，保留 30 天、最多 50000 行）。每个已结束的请求一行（含失败），`headers_ms/body_ms` 为最后一次尝试，未测到为 NULL；只含 `account/model` 标识与数字。`/stats model-response [过滤词]` 按模型跨会话汇总：成功数、失败数（单列）、均值/p50/p95（仅成功请求，含重试）、响应头、响应体、重试次数、重试等待；缺样本显示 `—`。
- `/stats tools [--all] [过滤词]`：默认当前仓库，`--all` 所有仓库（加仓库列），过滤词按 class 子串匹配；按 `total_ms` 降序，最多 50 行；列：工具、类别、调用次数、平均（`avg_ms`）、最长、最近一次。

**参数指纹（`same_failing_call`）：**
- `fingerprint = HMAC-SHA256(run_key, tool || 0x00 || canonical_json(args))` 截断 16 字节；`run_key` 每个 worker 进程启动时随机生成、只在内存中，进程退出即丢弃，因此指纹无法跨进程关联，也无法离线字典攻击；
- 指纹从不写入 `timeline.jsonl`、`Finding` 或通知；reducer 内只保留最近 8 个指纹及计数；
- 碰撞：128 位截断下概率可忽略；即使碰撞，后果只是多报一条 warn，不会有破坏性动作。
- 这与 `loop_.rs` 的 `STUCK_LIMIT` 互补：后者在进程内以原始参数比较并**终止 turn**，保留不变；watchdog 只负责让父侧看到。

派发契约：每个任务附 `goals`（1–2 项，含验收标准）及 `plan.steps`（1–12 项，每步指向一个目标）。worker 完成一步立即调用 `step_done({step, summary, files?, checks?})`；步骤文件原子写入 `steps/NN.md`，同一步重新提交覆盖原文件。完成、停止和失败统一从步骤归档拼接 `report.md`，按目标列验收、步骤链接和未完成项，最后附总结；终态计数以步骤文件为准，不因时间线丢弃事件而少计。Brief 页按目标展示 `k/n`，有界读取步骤文件头，显示完成时间及摘要首行；运行中的首个未完成步骤高亮。

### 3.3 与旧 `agent_watch` 的关系（现 `src/watchdog/`）

- `deterministic_warning` 与 `REPEATED_FAILURES`/`PROLONGED_CONTINUATIONS` 由 `retry_storm` 取代：条件相同或更严（加入作用域与成功清除），使用同一个通知行格式；旧函数保留给没有 `timeline.jsonl` 的 worker。
- `AgentStatus.quiet_secs`（transcript mtime）被 `progress_age_ms` 取代；没有时间线时回退 mtime。
- 原定时 LLM 状态检查（`agent_watch::check`，"next check" 调度）已删除；确定性 watchdog 是唯一事实来源。结构化复盘见附录 A（未计划）。代码现位于 `src/watchdog/`（rules / notifier / baseline / evidence / runner）。

## 4. LLM 复盘（本版本不做）

已移至附录 A「Future (not planned)」。本版本不发送任何复盘请求；§3 的确定性 watchdog 是唯一事实来源，原 `agent_watch` 的定时 LLM 状态检查已删除。

## 5. 任务结束后的时间线（详情视图 Timeline 页签）

这是**第一个交付**。数据只来自 agent 目录，按顺序取：`timeline-summary.json`（校验游标）→ 从 `timeline.jsonl` 重算 → §1.4 旧归档回退。所以运行中（标注「进行中，截至现在」）、刚结束、从 `.nanopi/agents/<run>/<id>/` 重新打开，显示方式相同。

### 5.1 聚合：`worker_timeline::aggregate(lines) -> TimelineSummary`

纯函数，输入可乱序、可缺行，按 `dispatch` 分开计算。

1. **重建 span**：按 `(proc,id)` 配对 `begin/end`，或用 `end+from_mono` 的自足记录。缺 `end` 的 span 依次截止于：该 proc 的 `proc_exit`（supervisor 写，`target_proc`）、该 proc 最后一次心跳或最后一行；标记为未闭合，截止之后的时间是未知 `crash_gap`。
2. **投影到 supervisor 时间轴**（§1.3）。
3. **扫描线分配**：对叶子 span 端点排序，每个小区间只给**一个**类别——取活跃 span 中优先级最高的：
   `pause > retry_wait > tool > compact > headers > body > startup > queue > merge > verify`。
   - 容器（`turn`、`request`、`proc`）和 `job` lane 不参与分配；
   - 子进程存活而无叶子 span → `local`（循环开销、钩子、写会话、解析）；
   - 子进程不存活且不在 supervisor 已知阶段 → `unknown`，原因为 §1.3 的固定枚举（`between_procs`、`crash_gap`、`dropped`、`clock_jump`、`no_data`）。
4. **并发工具**：同一时刻多个 `tool` 活跃时，墙钟只计一次，归入 `tool`；按 `batch` 分组。另给「累计工具时间 = Σ 各工具时长」，并明确标注「累计（并行重叠，不等于墙钟）」。
5. **单个工具的归因**：批次内，墙钟归给该批次中最后结束的工具（关键路径）；其余工具只显示自身时长。
6. **重试**：同 `(proc,req)` 的各个 `try` 分别产生 `headers`/`body`/`retry_wait`；失败 `try` 的 `headers` 进入「等待响应头（失败尝试）」子行，与成功尝试分开列出。
7. **job**：后台 job 不计入 agent 墙钟；agent 在 `job_wait` 中等待它的时间已经是一个 `tool` span（同一 `corr`），在 drill-down 中两者链接。
8. **对账**：`Σ wall_ms[ph] + unknown_ms == elapsed_ms`（毫秒取整误差并入 unknown）。不成立时 `data_quality=partial`，界面给出警告，但照常显示。

### 5.2 示例：一次 58 分钟的长任务（合成数据）

```text
a3 · done · 58:12 wall · 4 procs (3 auto-continues, 1 after crash; 0 route switch) · data: complete

Where the time went (wall, non-overlapping)
  tools                     34:05  58.6%  ██████████████████████
  receiving responses       11:24  19.6%  ███████
  waiting for headers        6:10  10.6%  ████     (31 requests; 3 failed tries 0:52)
  retry waits                2:30   4.3%  ██       (3 waits: 429 ×2, connection reset ×1)
  paused                     1:30   2.6%  █
  context compaction         0:48   1.4%
  queue                      0:42   1.2%
  local processing           0:37   1.1%
  startup (4 procs)          0:06   0.2%
  unknown                    0:20   0.6%  (crash_gap 0:14 · clock_jump 0:06)
  ─────────────────────────────────────
  total                     58:12  100%    ✓ reconciled

Tools (wall 34:05 · cumulative 36:32, parallel overlap 2:27)
  bash ×9                   30:12   ▸ expand
  parallel batches ×4        1:13 wall (3:40 cumulative)
  read/grep/edit ×41         2:40

Background jobs (not in wall time)
  job cargo test --workspace  14:20  exit 0   (waited 2:05 in job_wait, turn 15)

Longest spans
  1. 21:40  tool bash   $ cargo build --release   turn 7  · out 1.2 MB · quiet at end 0:00
  2.  8:12  tool bash   $ cargo test               turn 12 · out 310 KB
  3.  3:05  receiving   req 18 (turn 9) · 96 KB · ttfb 1:10
  4.  1:30  paused
  5.  1:20  retry wait  req 22 try 1→2 · 429
```

对账（分:秒）：34:05 + 11:24 + 6:10 + 2:30 + 1:30 + 0:48 + 0:42 + 0:37 + 0:06 + 0:20 = 58:12。工具：30:12 + 1:13 + 2:40 = 34:05（墙钟）；累计 36:32 − 重叠 2:27 = 34:05。百分比各自按一位小数四舍五入，相加为 100.2%（舍入误差，界面不强制凑整）。unknown 0:14 + 0:06 = 0:20；并行批次 3:40 累计 − 1:13 墙钟 = 2:27，即上方的并行重叠。

Drill-down 层级：类别 → 分组（工具名 / 批次 / 轮次 / 请求）→ 单个 span → 跳转到 transcript 中第 `call` 个 `tool_call`（复用 `agent_panel` 的滚动）。每个 span 显示：相对开始的起止、时长、`proc/attempt/cont/turn/req/try`、数字字段、未闭合标记。

### 5.3 命令标签（隐私）

`timeline.jsonl` 和 `timeline-summary.json` 只保存 `tool` 枚举与 `call` 序号。像 `$ cargo build --release` 这样的可读标签由界面在显示时，从本地 `transcript.jsonl`（或 `first-attempt/`）的第 `call` 个 `tool_call` 生成，复用 `agent_detail::parse_activity` 的清洗与截断。transcript 不存在时显示 `bash #14`。

### 5.4 恢复、崩溃与重启

| 情况 | 处理 |
|---|---|
| 子进程崩溃，最后一行只写了一半 | 跳过半行；未闭合 span 截止于 supervisor 的 `proc_exit`（`outcome=interrupted`）；之后计入 `crash_gap` |
| supervisor（TUI）也崩溃 | 无 `run_end`/`proc_exit`；`archive::mark_interrupted` 置为 `interrupted`；只显示「截至最后可信时间」的下界，不写伪 `run_end` |
| `--continue` / 从归档重新运行 | 新 `dispatch`、新随机 `proc`；两次运行分开对账，中间的时间显示为「未运行」分隔条，**不计入**墙钟或 unknown |
| 自动续跑 | 新 `proc`、`cont+1`；冷却为 `retry_wait`，其余空隙为 `between_procs` |
| `archive_first_attempt` 移走旧 transcript | `timeline.jsonl` **不移动**；按 `attempt` 区分；标签从 `first-attempt/` 取 |
| 旧归档 | §1.4：「旧归档 · 无阶段对账」 |
| 文件截断/损坏 | 跳过坏行，`data_quality=partial` |

## 6. 托管后台命令（jobs）

### 6.1 API 选择

**推荐独立的工具组**：`job_start` / `job_output` / `job_wait` / `job_cancel` / `job_list`，而不是给 `bash` 加 `background:true`。理由：

- `bash` 的返回契约是「完成后的输出 + 退出状态」；加开关会让同一工具有两种完全不同的返回形状，模型容易混用，测试矩阵翻倍；
- 读取增量输出、等待、取消都需要 job id 作为参数，本来就要新工具；
- 权限规则（§6.6）可以把 `job_start` 视作 `bash` 的同类，而不改 `bash` 本身。

| 工具 | 参数 | 返回 |
|---|---|---|
| `job_start` | `command`，`timeout_secs`（1..=86400，默认 3600） | `{job, state}`，立即返回 |
| `job_output` | `job`，`cursor`（默认 0），`max_bytes`（≤ 30 KB，默认 30 KB） | `{output, next_cursor, truncated, lost_bytes, eof, state, quiet_ms}` |
| `job_wait` | `job`，`max_wait_ms`（≤ 600 000，默认 300 000） | 结束：`{state, exit_code, outcome, out_bytes, next_cursor}`；超时：当前 `state`，`quiet_ms` |
| `job_cancel` | `job` | `{state}`（`cancelling`→`cancelled`） |
| `job_list` | — | 每个 job 的 `JobView`（§1.3） |

参数与返回只用 §1.3 列出的字段。`job` 是会话内随机 ID，展示为短前缀 `j-7f3a`。

### 6.2 输出与内存

- 每个 job 复用 `bash` 的 spill 机制：内存中仅保留 ≤ `DEFAULT_MAX_BYTES`（30 KB）的尾部预览；完整输出流式写入 0600 私有溢出文件，上限 `MAX_OVERFLOW_BYTES`（64 MiB）。超出后继续排空管道但不再写入，未保存的字节累计为 `lost_bytes`（丢的是**尾部**，与 `bash` 一致），尾部预览仍反映最新输出。
- `cursor` 是溢出文件中的字节偏移；`job_output` 从 `cursor` 读至多 `max_bytes`，在 UTF-8 边界截断，返回 `next_cursor`。读到已保存内容的末尾且溢出已封顶时返回 `truncated=true` 和 `lost_bytes`；job 结束且读完时 `eof=true`。
- 溢出文件归属会话，不进入归档，不进入时间线；会话结束（或 job 清理后 10 min）删除。

### 6.3 状态与成功判定

`state` 为 §1.3 的封闭集合。`quiet_ms` 是距最近一次输出字节的时间。**成功只由退出码决定**：`exit_code == 0` → `outcome=ok`，非零 → `error`，超时 → `timeout`，取消 → `cancelled`，被信号杀死 → `error`（`exit_code` 为空）。不扫描输出文本猜测成败。

### 6.4 完成通知

job 结束时，`JobManager` 通过与后台 agent 完成报告相同的注入通道，给拥有它的 agent 发一条通知：`[job j-7f3a exited 0 after 14m20s · 1.2 MB output · use job_output to read]`（不带输出正文）。用户在 scrollback 看到同样的 `⊙` 行。worker 子进程中的 job 通知写进该 worker 自己的上下文，而父侧通过时间线的 `job` span 看到。

### 6.5 取消、清理与生命周期

- 进程组规则完全复用 `bash.rs` 的 `pgroup::GroupKill`：独立进程组、在 leader 未回收时发 SIGKILL、回收后解除；已知限制相同（`setsid`/double-fork 的后代不在组内）。
- `job_cancel`：**新增**先向组发 SIGTERM、3 s 宽限，然后走 `GroupKill` 现有的 SIGKILL 与解除规则；`timeout_secs` 到期同样处理并 `state=timed_out`。
- **所属 agent/会话退出时默认全部停止**（同样的取消流程），并写入 `job` span 的 `end`（`outcome=cancelled`）。**不提供 detach**：脱离父进程的 job 无法被可靠清理或通知，与 `bash` 的安全模型冲突；需要常驻服务的用户应自行使用 systemd 等工具。
- **归属：** job 只属于启动它的 worker；其他 agent（包括 orchestrator 与其他 worker）不能读取其输出、等待或取消它。
- worker 暂停时 job 继续运行（暂停是 agent 的回合暂停，不是进程挂起）。

### 6.6 权限与限额

- `job_start` 的权限检查与 `bash` 完全相同：同一 `PermissionGate` 规则、`tool_execution_start` 钩子按工具名 `bash` 匹配（另外也匹配 `job_start`），同一 deny 列表与工作目录；orchestrator 若无 `bash` 也就无 `job_start`。`job_output/wait/list` 只读，且只能看到本 worker 自己启动的 job；`job_cancel` 只能作用于自己启动的 job。
- 限额：每个 agent 并发 ≤ 4 个 running job，每个会话 ≤ 16；超出时 `job_start` 返回带内错误，不排队。

### 6.7 与 strip / timeline / watchdog 的衔接

- `JobManager` 为每个 job 写 `job` span（`job`、`corr`、`tool=bash`、`out_bytes` 的 `progress`、`end` 带 `outcome`/`exit_code`）；
- `job_start` 和 `job_wait` 的 `tool` span 带同一个 `corr`，时间线据此把三者连成一条 lane；
- strip：工具行之后附 `· 1 job` 计数；宽版显示 `⧗ j-7f3a cargo test 4m12s · quiet 1m`（标签来自 transcript 中该 `job_start` 的调用）；
- watchdog：`tool_overrun`、`tool_silent` 也作用于 job；job 与前台 bash 的用时合并记入同一基线行（`tool=bash`，§3.2）；只通知，从不自动取消 job。

### 6.8 解决的问题

- 去掉 `sleep 60; tail -n 50 log` 轮询：模型用 `job_wait`（阻塞等待，有上限）和 `job_output`（按游标增量读取）替代，系统提示中写明「不要用 sleep 轮询 job」，与已有的「Never poll or sleep waiting for background agents」一致；
- 长 `cargo build` 不再受 `bash` 3600 s 上限和单次调用阻塞限制，agent 可以同时读代码；
- **cargo 构建锁**：多个 agent 共享同一个 `target/` 时，`Blocking waiting for file lock on build directory` 的等待是另一个问题（锁竞争），jobs 只能把等待变得可见（`tool_silent` + 输出中出现的锁提示由用户/模型阅读），不能消除它。**这是 orchestrator 的调度责任**：不要把并行的 cargo build/test 派发到同一个 target 目录。worker 与 job 不做任何队列或加锁处理。

## 7. 隐私与性能预算

**隐私（所有部分）**

| 数据 | 落盘位置 | 内容约束 |
|---|---|---|
| `timeline.jsonl` / `timeline.live` / `timeline-summary.json` | agent 归档目录 | 只有 §1.2 字段；固定枚举 + 数字 + 随机 ID |
| `tool_durations` 表 | `~/.nanopi/stats.db`，0600 | 仓库根目录名、工具名、命令类别（固定标签）与汇总用时；无完整命令、参数、路径 |
| 参数指纹、`run_key` | 仅内存 | 进程退出即丢弃 |
| `Finding`、`LiveView` | 仅内存 | 只有 §1.3 字段 |
| job 输出溢出文件 | 会话私有目录，0600 | 用户命令的原始输出（与今天的 bash 溢出相同），会话结束删除 |

通用约束：任何新增文件都不包含 prompt、回复、命令、参数、路径、原始错误、账号/端点、密钥。用合成机密 fixture（§8 T10、T23）在 CI 中 grep 验证。本版本不向任何模型发送观测数据。

**性能**

| 项目 | 预算 |
|---|---|
| 生产者开销 | 每个挂点一次 `try_send`（不分配大对象），从不阻塞、不等锁 |
| 写入量 | 每个 span ≤ 2 行；每个长 span ≤ 1 行 / 30 s；`timeline.live` ≤ 1 Hz、≤ 4 KiB；心跳 15 s |
| 单文件上限 | `timeline.jsonl` ≤ 20 MiB / worker（软阈值约 18 MiB）；摘要 ≤ 16 KiB；基线 ≤ 256 KiB |
| UI tick | 0 次文件 I/O；只读内存 |
| reader | 可见 agent 1 Hz，其余 5 s；只读新增字节；在 bounded blocking pool |
| watchdog | ≤ 1 Hz；纯内存计算 |
| jobs | 每 job 内存 ≤ 30 KB 预览；磁盘 ≤ 64 MiB；并发 4 / agent、16 / 会话 |

## 8. 交付计划

推荐顺序与依赖：

```text
M1 事件模型 + post-run 时间线 ──┬─> M2 状态条修正（含 stale retrying）
                                 ├─> M3 确定性 watchdog（只通知）
                                 └─> M4 托管 jobs（strip/timeline/watchdog 接入）
```

先做 M1：它建立所有后续部分共用的 writer/reader/reducer，且用户立即能回答「时间花在哪」。M2 紧随其后，因为 stale retrying 是正在误导用户的已知缺陷，且只需 M1 的 `LiveView`；如果需要更早修复，可以先做 M2 的一个**独立小补丁**（`retry_wait` 之后的成功请求写 `Recovered`，作用域限定为同一 attempt），不依赖 M1。M4 只依赖 M1 的 writer，可与 M3 并行。本实现的交付顺序：M1 核心 + Timeline 页签；M2 状态条；M3 watchdog；M4 jobs。

### M1：事件模型 + 任务结束后的时间线（MVP）

用户可用：任意 worker 结束后（或从归档重开）在详情面板的 Timeline 页签看到对账表、工具分组、top 10、drill-down；旧归档显示粗略数据。

内容：`src/agent/worker_timeline.rs`（`TimelineLine`、writer 线程、`TimelineReader`、`aggregate`）；§1.2 全部挂点；`timeline-summary.json`；Timeline 页签。

| # | 场景 | 断言 |
|---|---|---|
| T1 | 并行批次：3 个工具 [0,10]、[2,30]、[5,12] s | 工具墙钟 30 s，累计 45 s，关键路径为第 2 个；对账成立 |
| T2 | 长 cargo build：bash span 21:40，`progress` 中 `out_bytes` 递增 | top1 是它；标签来自 transcript 第 `call` 个调用；无 quiet 提示 |
| T3 | 无输出 bash：12 min，`out_bytes` 不变，心跳正常 | 时间线显示 quiet 12:00；文本中无 stuck/deadlock |
| T4 | 重试成功：req 9 try0 headers 60 s 超时 → retry_wait 30 s → try1 成功 | 失败 try 与重试等待分别列出；成功 try 的 headers/body 正常归类 |
| T5 | 旧 proc 的重试：proc A 有未闭合 retry_wait，proc B 在运行工具 | 未闭合 span 截止于 proc A 的 `proc_exit`；proc B 的时间归 tool |
| T6 | 子进程崩溃，最后一行半行、无 end | 不 panic；截止于 `proc_exit`；之后计 `crash_gap`；对账成立 |
| T7 | supervisor 崩溃并 `--continue` | 第一次运行只给下界；新 `dispatch`、新 `proc`；运行间隔不计入 |
| T8 | 旧归档：只有 `worker-timings.json`、`events.jsonl`、transcript | 显示「旧归档 · 无阶段对账」；排队/执行与 `LifecycleTimings` 一致；冷却标为计划值 |
| T9 | 时钟跳变：`at` 回退 1 h，`mono` 正常 | 无负时长；记 `clock_jump` |
| T10 | 隐私：transcript、参数、错误中含 `sk-SECRET`、`https://u:p@h`、`/home/x/secret.txt`、上游 call id `toolu_SECRET` | 三个 timeline 文件中均不出现；未知工具名为 `external` |
| T11 | 低 I/O：10 万次 body chunk、2000 个工具 | 行数 ≤ 2 × span 数 + progress 行；≤ 20 MiB；越过约 18 MiB 后不再有 `progress`、重要 span 的 begin/end 仍在；超限后有 `cap_reached`；已写行从不被删除；满队列时生产者不阻塞，`dropped` > 0 |
| T12 | reader offset：在行中间读一次，补齐后再读 | 不重复、不遗漏 |
| T13 | 摘要缓存与重算一致 | 字节级相等；游标不匹配时重算 |
| T14 | UI tick 不做 I/O | 120 ms tick 不触发读取（计时门槛测试） |
| T15 | 属性测试：随机重叠 span | `Σ wall_ms + unknown_ms == elapsed_ms` 恒成立 |

### M2：实时状态条

用户可用：状态条准确显示排队/启动/等待响应头/接收/工具（含 quiet）/重试倒计时/暂停/压缩/本地；不再出现过期的「retrying」。

| # | 场景 | 断言 |
|---|---|---|
| T16 | **stale retry**：retry_wait(429) → 同一 req 的 try1 成功 → 工具运行 9 min | 成功后立即不再显示 provider unavailable/retrying；显示 `▶ … · quiet …` |
| T17 | 续跑冷却：proc A 失败 → 冷却 30 s → proc B `boot` | 冷却期间显示 `continuing … in Ns`；`boot` 后清除 |
| T18 | 未闭合旧 retry_wait 但 proc 已退出 | 不显示 retrying |
| T19 | 各状态在 80 列和 40 列下的字符串 | 与 §2.3 表格逐字一致（快照测试） |
| T20 | 无 `timeline.live`（旧 worker） | 回退旧 `status_text` 行为，现有测试全部通过 |

### M3：确定性 watchdog

用户可用：`⊙` 行给出带数字证据的提示；orchestrator 收到同样的通知；旧的 `deterministic_warning` 由 `retry_storm` 取代。

| # | 场景 | 断言 |
|---|---|---|
| T21 | 每条规则各一个触发 fixture 和一个刚好低于阈值的 fixture | 触发/不触发；消息与模板逐字一致 |
| T22 | 去重与冷却：同一 finding 持续 30 min | 首报 1 次，翻倍时 1 次，冷却后 1 次；解除时 1 条 info |
| T23 | 指纹隐私：参数含合成机密，连续失败 3 次 | 触发 `same_failing_call`；任何文件、finding、通知中都没有指纹或原参数；两个进程的同一参数指纹不同 |
| T24 | 基线冷启动：`calls < 5` | 使用 30 min 冷启动阈值；第 5 次成功调用后用 `avg_ms` 分级（info `max(avg×3, avg+2min)`、warn `max(avg×6, avg+10min)` 且无输出）；`tool_durations` 只有仓库名、工具、类别与数字，失败调用不计，同一调用只计一次 |
| T25 | heartbeat：快照停止更新 + 进程存活 / 进程已死 | 分别触发 `heartbeat_lost_alive`（> 180 s）/ `process_dead`（退出 ≥ 30 s）；`clock_jump` 窗口不触发 |
| T26 | 只通知：`tool_silent`/`tool_overrun` 作用于 job 持续 1 h | 从不调用 `job_cancel`、不 kill、不暂停；只有通知行 |

### M4：托管 jobs

用户可用：长构建/测试在后台运行，agent 可同时工作，结束时收到通知；不再需要 `sleep; tail`。

| # | 场景 | 断言 |
|---|---|---|
| T27 | 生命周期：`job_start` → running → exit 0 | `job_wait` 返回 `outcome=ok, exit_code=0`；通知注入一次；时间线 `job` span 与两个 `tool` span 同 `corr` |
| T28 | 退出码决定成败：输出含 "error" 但 exit 0；输出 "success" 但 exit 2 | 前者 ok，后者 error |
| T29 | 输出游标：分 3 次以 `max_bytes=10` 读取多字节 UTF-8 输出 | 不重复、不截断字符；超过 64 MiB 时 `lost_bytes` 正确 |
| T30 | 取消：job 含后台子进程（同组） | 组内全部进程退出；`state=cancelled`；已知限制（`setsid` 后代）有文档化测试 |
| T31 | agent 退出时有 2 个 running job | 全部停止，`outcome=cancelled` |
| T32 | 权限：deny 规则拒绝 `bash` 的命令 | `job_start` 同样被拒；hook 按 `bash` 匹配生效 |
| T33 | 并发上限：第 5 个 job | 带内错误，不排队 |

## 9. 限制与决定

**限制**

- 「等待响应头」无法区分网络、网关排队与模型推理；
- 并行工具的单工具归因是近似（关键路径）；
- 无 `anchor_mono` 时跨进程对齐依赖墙钟，有数十毫秒误差；
- 命令标签依赖 transcript 仍在；插件/MCP 只显示为 `mcp`/`external`；
- 20 MiB 上限触发后，细节只剩汇总和 unknown；
- 进程组清理无法覆盖 `setsid`/double-fork 的后代；
- 基线只按固定命令标签分组，同类命令的不同规模会混在一起。

**决定（已确认）**

1. 时间线对 worker **始终开启**，没有配置开关；
2. 只覆盖 worker；orchestrator/主会话是非目标；
3. 每个 worker 的 `timeline.jsonl` 上限 20 MiB，约 18 MiB 软阈值后停写 progress 与短低优先 span，保留重要 span 的 begin/end，然后 `cap_reached`；运行中从不轮转或删除已写行；
4. 保留期跟随归档：仅由 `archive::auto_prune`/`clean_runs` 随归档删除（`[agents] archive_keep_days`，默认 2，`0` = 永久）；运行中或非终态 worker 不清理；无单独设置；
5. 本版本不做 LLM 复盘（附录 A）；确定性 watchdog 是事实来源，原 `agent_watch` 的定时 LLM 状态检查已删除；
6. watchdog 只通知，不自动取消任何东西；
7. 共享 `target/` 的 cargo 构建锁由 orchestrator 调度避免；worker 与 job 不做处理；
8. jobs 使用独立工具组，归属启动它的 worker，其他 agent 不能读取或取消，worker 退出时全部停止，不提供 detach；`timeout_secs` 默认 3600、上限 86400；
9. 心跳 15 s；`heartbeat_lost_alive` 阈值 180 s；
10. 命令标签从不写入时间线文件，显示时从本地 transcript 生成，回退 `bash #N`；
11. Timeline 作为现有详情面板（`agent_detail`/`agent_panel`）中的一个**页签**；
12. 交付顺序：M1 核心 + Timeline 页签 → M2 状态条 → M3 watchdog → M4 jobs。

**待决（实现中确定，不影响共享 API）**

13. 30 s progress 间隔是否合适（需实测）；
14. 暂停边界：supervisor 观察 `pause.ack`（精度约 1 s）还是子进程在 ack 时自写 span；
15. `diagnostics::Span` 加「影子」同时写时间线，还是在挂点显式调用两次。

## 附录 A. Future (not planned)：基于结构化摘要的 LLM 复盘

本附录保留原设计供以后参考，**不在本版本实现**，也不在 M1–M4 测试计划中。若将来实现，它只消费下述匿名结构，且 §3 watchdog 仍是事实来源。

接口：`ReviewInput` 是 `v, truncated, agents[]`：每条只有匿名 `ref`、`state, ph, elapsed_ms, phase_ms, progress_age_ms, unknown_pct, findings[]`，finding 只取 `rule,severity,observed,threshold,unit`；缺值用 `null`，`phase_ms` 为当前阶段年龄。`ReviewOutput`：`v, observations[]`（元素 `ref, rule, recommendation`）、`insufficient[]`（匿名 `ref`）；`recommendation=inspect_phase/check_provider/inspect_job/check_storage/wait_for_evidence`。

### A.1 输入：`ReviewInput`

字段见本附录开头，不添加新字段。上限：≤ 8 KiB 序列化 JSON，≤ 16 个 agent，每个 ≤ 8 条 finding；超出时按严重度和时长裁剪并设 `truncated=true`。`ref` 是本次请求内的序号（`agent-1` …），映射只存在于内存中。

```json
{
  "v": 1,
  "truncated": false,
  "agents": [
    {
      "ref": "agent-1", "state": "running", "ph": "tool",
      "elapsed_ms": 2460000, "phase_ms": 1300000, "progress_age_ms": 660000,
      "unknown_pct": 0.6,
      "findings": [
        {"rule": "tool_silent", "severity": "info", "observed": 660000, "threshold": 600000, "unit": "ms"},
        {"rule": "tool_overrun", "severity": "info", "observed": 1300000, "threshold": 1080000, "unit": "ms"}
      ]
    },
    {
      "ref": "agent-2", "state": "running", "ph": "retry_wait",
      "elapsed_ms": 900000, "phase_ms": 20000, "progress_age_ms": 30000,
      "unknown_pct": null,
      "findings": [
        {"rule": "retry_storm", "severity": "warn", "observed": 6, "threshold": 5, "unit": "count"}
      ]
    }
  ]
}
```

**排除：** transcript 文本、prompt、任务/brief、label、角色、模型名、账号、命令/参数/路径、工具输出、原始错误、HTTP 主体、指纹、基线键。

### A.2 何时运行、预算

- 触发：任一 `warn` finding 新出现（去重后），或终态时 `unknown_high`；可选间隔（默认关闭，开启时 ≥ 15 min）。单次 finding 不会对同一 `(dispatch, rule)` 再触发；
- 限速：全局 ≤ 1 次 / 5 min，≤ 12 次 / 天；单次请求 `max_tokens ≤ 400`，超时 30 s；失败不重试，记一行 `⊙ review unavailable`；
- 预算消耗计入 `main_usage` 的单独条目，在 `/usage` 中可见。

### A.3 模型选择

（若将来实现）参照已删除的 `agent_watch::pick_reviewer`：`canonical_model` 必须不同于所有被观察 agent 的模型，并跳过健康保持中的路由。文本如实说明：这只保证**模型名不同**；同一网关/账号会共享故障，网关别名可能把同一模型藏在不同名字后面，因此 UI 不使用「独立」一词。无候选时使用 `UNAVAILABLE_LINE` 的同类文字，仅做确定性检查。

### A.4 输出与展示

模型必须只回一个 `ReviewOutput` JSON（见本附录开头）。解析严格：未知 `ref`、`rule`、`recommendation` 丢弃；`observations` ≤ 8。不接受自由文本——所以显示由本地模板渲染：

```text
⊙ review (model-generated, structured data only):
  agent-1 → a3 · tool_silent → inspect the running job/tool
  agent-2 → a5 · retry_storm → check provider health
  insufficient data: a7
```

输出同时以后台通知形式交给 orchestrator（与 watchdog 同通道），标记为 `model-generated`；不触发任何动作。

### A.5 升级路径

当 `insufficient` 非空，界面提供一个**用户必须确认**的操作：「Share a limited excerpt with the reviewer?」。确认后，仅本次请求附上该 agent transcript 最后 ≤ 20 行**经 `panel_lines` 渲染并截断到 2 KiB** 的活动摘要（与面板所见相同），同一会话内单 agent 最多一次、不自动续用；orchestrator 不能代替用户确认。

### A.6 默认值

**推荐默认关闭**（`review.enabled = false`）：它花钱、依赖另一个模型、价值依赖确定性规则先成熟。确定性 watchdog 默认开启。（旧的定时 LLM 状态检查已删除。）

### A.7 测试（若将来实现）

用户可用：开启后，在出现 warn 时得到一条模型生成、标注来源的结构化建议。

| # | 场景 | 断言 |
|---|---|---|
| T34 | `ReviewInput` 大小：20 个 agent，每个 12 条 finding | ≤ 8 KiB，`truncated=true`，保留最严重的 |
| T35 | 复盘隐私：所有来源字段含合成机密 | 序列化输入中只出现本附录开头列出的字段，不出现任何机密/label/模型名 |
| T36 | 模型选择：被观察模型名与候选相同（不同账号） | 排除；无候选时显示 unavailable 行，无请求发出 |
| T37 | 输出解析：未知 `ref`/`rule`/`recommendation`、额外文本 | 丢弃未知项；渲染只用本地模板 |
| T38 | 限速：1 min 内 3 个 warn | 只发 1 次请求 |
| T39 | 升级：`insufficient` 非空 | 未经用户确认不发送摘录；确认后摘录 ≤ 2 KiB 且只用一次 |
