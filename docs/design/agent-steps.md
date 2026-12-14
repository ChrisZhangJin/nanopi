# Agent steps：step 账本、四栏面板、焦点模型与后台 job

**状态：设计稿。** 日期：2026-12-14。分支 `feat/agent-observability`，在 [agent-observability.md](agent-observability.md)（timeline / 状态条 / watchdog / jobs）之上继续。文中的命令、数值与样例全部是合成数据。

目录：

1. 目标与非目标
2. step 模型
3. 面板
4. 焦点模型与按键
5. 后台 job
6. system-one 分析
7. 分期实施计划

文中「§x.y」指本文的小节；「观测稿 §x.y」指 `agent-observability.md` 里的小节。

## 1. 目标与非目标

### 1.1 目标

| # | 目标 | 用户要的是什么 | 本文落点 |
|---|------|----------------|----------|
| G1 | **观察** | agent 工作时能看到它在做什么。不只是判断「卡没卡住」，还要看到模型每一步的思考和动作，让用户能从中学习。 | §2 step 模型、§3 面板、§4 焦点模型 |
| G2 | **计时** | 把模型响应和工具执行的耗时全部采集下来。以后把这些数据交给模型做决策，例如把工作安排得更省时间。 | §2.3 `time_ms`、§2.6 `agent_steps` 表 |
| G3 | **双系统准备** | 下一个里程碑是双系统：system-one 快而简单，system-two 是现在的大模型。要采集每一步，分析哪些步可以交给 system-one。 | §2.3 `context` 特征、§6 system-one 分析 |

G3 里的两个系统：

- **system-one**：类似 Jev，快速但简单，是自建的 systemone 服务。协议是 `POST /v1/systemone`，body 为 `{state, questions}`；问题类型有 `choice`、`score`、`noul`；返回 `answers`，每个答案带 `confidence`。
- **system-two**：现在的大模型（Claude 等），也就是今天 agent loop 里的 provider 请求。

三个目标用的是同一份数据：每一次决策循环落一行 step 记录（§2.3）。G1 读它的展示视图，G2 读它的时间字段，G3 读它的决策和上下文字段。所以 step 账本是本期的核心，面板（§3）和分析（§6）都只是它的消费者。

### 1.2 非目标

| 非目标 | 说明 |
|--------|------|
| system-one 真正参与决策 | 本期只做**影子模式**：可以把 step 的 `context` 发给 system-one 并记录它的答案和 confidence，但答案不生效，agent 仍然只按 system-two 的输出行动。 |
| thinking 原文离开本机 | thinking 原文只在本机保存。step 账本、`stats.db`、技能中心、任何上传或共享的归档里只出现长度和位置（§2.3 `thinking`、§2.5）。 |
| 精确的「模型思考时间」 | 与观测稿一致：响应头等待包含网络、排队和服务端处理，不叫「模型思考」。step 只记录观测边界上的时长。 |
| 改变 agent 的工具协议或 prompt | 采集是旁路的，不改变模型看到的内容。唯一的例外是 thinking 条目在回放时的处理，见 §2.5.2，并且默认行为不变。 |

## 2. step 模型

### 2.1 定义

**一个 step 是一次决策循环**：模型看到当前上下文 → 想 → 决定做什么 → 做 → 看结果。四个阶段：

| 阶段 | 内容 | 观测边界 |
|------|------|----------|
| think | 一次模型请求：从发出到首字节，再到生成结束；包括 thinking 块。 | 请求发出 → Headers span 结束（首字节）→ Body span 结束（流结束） |
| decide | 模型选出的工具和参数；或者 `finish`（不再调用工具）。 | 流结束时从 assistant blocks 里取出 |
| act | 工具执行。 | 该请求产生的全部 tool span（按 `req` 关联） |
| observe | 结果是 ok 还是 error，以及输出大小。 | tool span 的 Outcome 与输出字节数 |

一个 step 的墙钟时间为：

```text
step_wall = queue_retry_wait + headers + body + tools + idle_after
            └──────── think ────────────┘          └─ act ─┘
```

`idle_after` 是 act 结束到下一个 step 的请求发出之间的空隙（例如 pause、审批、supervisor 调度）。把它单独列出来，是为了让 `step_wall` 加起来能对上 agent 的总时长，不会有说不清的时间。

### 2.2 边界

| 情况 | 规则 | 理由 |
|------|------|------|
| 一个响应里有多个 tool call（并行 batch） | 记为**一个 step、多个 action**：step 里有 `actions[]` 数组，每个 action 对应一个 tool call。 | 决策是在一次 think 里做出的；拆成多个 step 会把同一次 think 的时间重复计算，也会让 system-one 误以为是连续几次独立决策。 |
| 响应里只有文本、没有工具调用 | 记为 `finish` 或 `reply` 类 step（见 §2.4），`actions[]` 为空，`time_ms.tools = 0`。 | 这也是一次决策：决定停下或先回复用户。 |
| 请求失败后重试（try 2、try 3 …） | 所有 try 归入**同一个 step**，失败的 try 和退避等待都算进 `time_ms.queue_retry_wait`；`headers` / `body` 只取最终成功的那一个 try。 | 从决策角度看，重试并没有产生新的决策；把重试拆开会让 step 数随网关质量变化，不能跨运行比较。 |
| 请求最终失败（重试用尽） | 记一个 `decision.kind = "other"` 的 step，`result.error = 1`，没有 action。 | 保证时间能对上账。 |
| auto-continue 产生新的 proc | step 编号**接着往下编**，不从 1 重新开始；`ids.proc` 记录新的 proc。 | 对用户和分析来说，这是同一个 agent 的连续工作。 |
| 被后续 step 重做或撤销 | 不改写旧行；在旧 step 上标 `result.next_retried`（见 §2.3），由写入方在下一个 step 落盘前回填到内存中的上一行，再一起写出。 | 账本只追加；同时为 system-one 提供「这一步后来被推翻」的标签。 |

`next_retried` 的判断规则（启发式，宁可漏判）：下一个 step 对**同一个路径**再次 `edit` / `write`，或者对同一条命令再次执行 `check` / `build` / `run`，并且本 step 有 error；或者下一个 step 是对本 step 所改文件的 `git checkout` / `git restore`。

为了能回填，writer 总是比模型晚一个 step 落盘：step N 在 step N+1 的 decide 完成时写出；agent 结束时把最后一个 step 写出。崩溃时最多丢失最后一个 step，可以从 timeline 重建（观测稿 §5.4）。

### 2.3 `steps.jsonl` schema

位置：每个 agent 的归档目录里，与 `timeline.jsonl` 同级，即 `<agent 归档目录>/steps.jsonl`。一行一个 step，UTF-8 JSON，只追加。版本字段 `v = 1`；读取方遇到未知字段要忽略，遇到更高的 `v` 时只读它认识的字段。

字段分组：

| 组 | 字段 | 类型 | 含义 |
|----|------|------|------|
| ids | `v` | u8 | schema 版本，当前为 1 |
| | `run` | string | 父运行 id（dispatch 的 parent，例如 `20261214-102920-66bcfad5`） |
| | `agent` | string | agent id（例如 `a2`） |
| | `step` | u32 | 从 1 开始，跨 proc 连续编号 |
| | `proc` | string | 产生这个 step 的 worker 进程 id（timeline 的随机 128 位 id；auto-continue 后换新值） |
| | `req` | u32 | 本 step 的模型请求号（与 timeline 的 `req` 一致） |
| | `model` | string | 实际使用的模型，例如 `anthropic/claude-opus-5-5` |
| | `account` | string | 路由账号名 |
| | `difficulty` | string? | brief front matter 里的难度，可缺省 |
| | `plan_step` | u32? | 当前所处的计划步（最近一次 `step_done` 之后的下一步） |
| time_ms | `queue_retry_wait` | u64 | 发出前排队 + 失败的 try + 退避 |
| | `headers` | u64 | 最终 try 的首字节等待（Headers span 时长） |
| | `body` | u64 | 最终 try 的生成时长（Body span 时长） |
| | `tools` | u64 | 工具执行；并行 batch 取**墙钟时间**（最早开始到最晚结束），不是各工具之和 |
| | `idle_after` | u64 | act 结束到下一次请求发出 |
| tokens | `input` | u64 | 输入 token（不含 cache 命中部分） |
| | `output` | u64 | 输出 token（含 thinking，若 provider 这样计） |
| | `thinking` | u64? | thinking token；provider 不提供时为 null |
| | `cache_read` | u64 | 命中 prompt cache 的输入 token |
| decision | `kind` | enum | 见 §2.4；batch 时取优先级最高的那个 action 的 kind |
| | `tools` | string[] | 本 step 每个 action 的工具名，按调用顺序 |
| | `args_digest` | string[] | 每个 action 的参数摘要：脱敏后截断到 120 字符 |
| actions | `actions[]` | object[] | 每个 action：`{call, tool, kind, ms, ok, exit_code?, out_bytes}` |
| result | `ok` | u32 | 成功的 action 数 |
| | `error` | u32 | 失败的 action 数（含被拒绝、超时、取消） |
| | `out_bytes` | u64 | 所有 action 输出字节数之和 |
| | `next_retried` | bool | 下一个 step 是否重做或撤销了这一步（§2.2） |
| context | `prev_kind` | enum? | 上一个 step 的 `decision.kind` |
| | `prev_ok` | bool? | 上一个 step 是否全部成功 |
| | `last_tool_failed` | bool | 最近一次工具调用是否失败 |
| | `turn` | u32 | 用户轮次（与 timeline 的 `turn` 一致） |
| | `plan_step` | u32? | 同 ids.plan_step，冗余一份，便于 context 整体交给 system-one |
| | `recent_error_class` | string? | 最近一次错误的类别：`compile`、`test`、`lint`、`not_found`、`permission`、`timeout`、`edit_mismatch`、`other` |
| | `steps_since_edit` | u32 | 距离上一次 `edit` / `write` 过了几个 step |
| thinking | `chars` | u64 | thinking 文本的字符数；没有 thinking 时为 0 |
| | `ref` | object? | thinking 原文的位置（§2.5.2），例如 `{"file":"thinking.jsonl","line":12}`；**不存原文** |

`context` 只放**在做决策之前就已知**的信息。它就是以后交给 system-one 的 `state` 的原料，所以绝不能混入本 step 的结果（否则分析时会有信息泄漏）。

完整样例（为了阅读而换行，实际一行一条）：

```json
{
  "v": 1,
  "run": "20261214-102920-66bcfad5",
  "agent": "a2",
  "step": 7,
  "proc": "9f2c41d07ab34e1c8d5e6f7a0b1c2d3e",
  "req": 9,
  "model": "anthropic/claude-opus-5-5",
  "account": "office",
  "difficulty": "easy",
  "plan_step": 2,
  "time_ms": {
    "queue_retry_wait": 4120,
    "headers": 58310,
    "body": 6240,
    "tools": 1830,
    "idle_after": 15
  },
  "tokens": { "input": 2210, "output": 412, "thinking": 180, "cache_read": 18432 },
  "decision": {
    "kind": "check",
    "tools": ["bash", "read"],
    "args_digest": ["cargo clippy --all-targets", "src/stats/tool_durations.rs"]
  },
  "actions": [
    { "call": 14, "tool": "bash", "kind": "check", "ms": 1830, "ok": false, "exit_code": 101, "out_bytes": 5120 },
    { "call": 15, "tool": "read", "kind": "read",  "ms": 3,    "ok": true,  "out_bytes": 8811 }
  ],
  "result": { "ok": 1, "error": 1, "out_bytes": 13931, "next_retried": true },
  "context": {
    "prev_kind": "edit",
    "prev_ok": true,
    "last_tool_failed": false,
    "turn": 1,
    "plan_step": 2,
    "recent_error_class": null,
    "steps_since_edit": 1
  },
  "thinking": { "chars": 734, "ref": { "file": "thinking.jsonl", "line": 7 } }
}
```

这个样例里，`queue_retry_wait = 4120` 是一次 529 失败加退避；`tools = 1830` 是两个并行 action 的墙钟时间；`kind = check` 是因为 check 的优先级高于 read（§2.4）；`next_retried = true` 是因为 step 8 又修改了同一个文件，然后再次运行 clippy。

### 2.4 决策 kind 枚举与归类规则

每个 action 先单独归类，然后 step 的 `decision.kind` 取所有 action 中**优先级最高**的那个（数字小的优先）。归类只看工具名，`bash` / `job_start` 再看命令文本：去掉开头的 `cd … &&`、环境变量赋值和 `sudo`/`time`/`timeout N` 这类前缀之后，取首个词，或者在整条命令里匹配关键字。

| 优先级 | kind | 归类规则 | 说明 |
|-------:|------|----------|------|
| 1 | `dispatch` | 工具名 `agent`（派发子 agent） | 代价最大的决策 |
| 2 | `ask` | 向用户提问的工具 | 需要人参与 |
| 3 | `edit` | `edit`、`apply_patch` | 改已有文件 |
| 4 | `write` | `write` | 新建或整体覆盖文件 |
| 5 | `check` | bash 命令含 `test`、`clippy`、`check`、`lint` 关键字（例如 `cargo test`、`cargo clippy`、`cargo check`、`npm run lint`、`pytest`），或 `git diff --check` | 验证类；在 `build` 之前匹配 |
| 6 | `build` | bash 命令含 `build`、`make`、`cmake`、`cargo build`、`npm run build` 等 | |
| 7 | `git` | bash 首个词是 `git`、`gh`（但 `git diff --check` 归 `check`） | |
| 8 | `job_start` | 工具名 `job_start` | 命令文本只进 `args_digest`，不再细分 |
| 9 | `job_wait` | `job_wait`、`job_output`、`job_list`、`job_cancel`（统称 poll） | |
| 10 | `web` | bash 首个词是 `curl`、`wget`、`http`；或 web 类工具 | |
| 11 | `run` | 其他 bash 命令 | 兜底的 bash |
| 12 | `search` | `grep`、`find`、`session_recall`、`memory_search`；bash 首个词是 `grep`、`rg`、`find`、`fd` | |
| 13 | `list` | `ls`；bash 首个词是 `ls`、`tree` | |
| 14 | `read` | `read`；bash 首个词是 `cat`、`head`、`tail`、`sed -n`、`wc` | |
| 15 | `plan` | `step_done` 以及计划类工具 | 进度汇报 |
| 16 | `reply` | 没有 action；有文本，且 agent 之后还会继续（例如在等用户输入） | |
| 17 | `finish` | 没有 action；agent 在这一步结束 | |
| 18 | `other` | 未知工具；请求失败且没有响应 | |

规则说明：

- **bash 内部的优先级**：`check` > `build` > `git` > `web` > `search` / `list` / `read` > `run`。例如 `cargo build && cargo test` 归为 `check`。只读类 bash（`cat`、`grep`）只有在**整条**命令都是只读管道时才归 `read` / `search`，否则归 `run`。
- **为什么写操作优先**：step 的 kind 用来回答「这一步主要在做什么」。一个 batch 同时有 read 和 edit 时，edit 才是有后果的决策，也是 system-one 最需要学的。
- 归类函数是纯函数 `classify(tool, args) -> Kind`，与观测稿里的 `ToolKind`（`model.rs:200`）分开：`ToolKind` 描述工具执行的类型，`Kind` 描述决策的意图，两者粒度不同。
- `kind` 枚举只能新增值，不能改名；新增值的时候不需要提升 `v`。

### 2.5 字段来源

#### 2.5.1 字段来源表

「已有」表示现在的代码里已经有这个数据，step writer 只需要去读；「需新增采集」表示要在代码里加采集点。

| 字段 | 来源 | 说明 |
|------|------|------|
| `proc` | 已有：`src/agent/worker_timeline/model.rs:301`（`TimelineLine.proc`，写入进程的随机 128 位 id） | timeline 每行都带；这是 id，不是序号 |
| `run`、`agent` | 已有：归档目录名与 brief front matter（`id`、`parent`），读法同 `src/stats/outcome_archive.rs:155-175` | `Ids`（`model.rs:551`）里没有 run/agent |
| `req`、`turn` | 已有：`model.rs:551`（`Ids`） | |
| try、call、batch | 已有：`model.rs:551`（`Ids`） | 用来把 try 合并成 step，把 call 合并成 actions |
| `step` | 需新增采集 | writer 维护计数器；auto-continue 时从上一个 proc 的 `steps.jsonl` 最后一行接着编 |
| `model`、`account` | 已有：brief front matter，读取示例 `src/stats/outcome_archive.rs:162-163` | 只记录派发时的路由；请求级 (proc, req, try) 的组装复用 `src/mode/model_calls.rs:162`（`collect_with`） |
| `difficulty` | 已有：brief front matter 的 `difficulty` 字段，读取示例见 `src/stats/outcome_archive.rs:164` | worker 启动时读一次 |
| `plan_step` | 需新增采集 | writer 观察 `step_done` 调用，记录最近一次完成的步号 + 1 |
| `time_ms.queue_retry_wait` | 已有：`model.rs:119`（`Phase`）里的排队 / 重试 / 退避 span；组装复用 `model_calls.rs` | 失败 try 的整段时长也计入 |
| `time_ms.headers` | 已有：Headers span 的时长（`Phase`，`model.rs:119`） | `Fields.ttfb_ms`（`model.rs:499`）**没有任何地方写入**，所以不用它，用 Headers span 时长代替 |
| `time_ms.body` | 已有：Body span 的时长（`Phase`，`model.rs:119`） | |
| `time_ms.tools` | 已有：tool span 带 `req`（`src/agent/loop_/tools.rs:599`） | 按 req 聚合，取墙钟时间 |
| `time_ms.idle_after` | 已有：从相邻 span 的时间戳推导 | 不需要新的事件 |
| `tokens.input`、`output`、`cache_read` | 需新增采集 | `Usage`（`src/event.rs:186`）里有，但**不在 timeline 里**；需要按 req 记录 usage |
| `tokens.thinking` | 需新增采集 | `Usage`（`src/event.rs:186`）**没有** thinking token 字段，需要新增字段，并在各个 provider 解析 |
| `decision.kind` | 需新增采集 | §2.4 的 `classify`，输入是已有的工具名和参数 |
| `decision.tools`、`actions[].tool`、`call` | 已有：tool span（`tools.rs:599`）与 `ToolKind`（`model.rs:200`） | |
| `decision.args_digest` | 需新增采集 | 脱敏复用 `agents_strip::redact` 和 `agent_detail::CommandLabels`，然后截断到 120 字符 |
| `actions[].ok`、`result.ok` / `error` | 已有：`Outcome`（`model.rs:281`） | |
| `actions[].exit_code` | 需新增采集 | bash 工具的退出码目前没有进入 timeline；在 tool span 结束时加到 `Fields`（`model.rs:499`） |
| `actions[].out_bytes`、`result.out_bytes` | 需新增采集 | 在 tool 结束时记录输出字节数（截断前的大小） |
| `result.next_retried` | 需新增采集 | writer 按 §2.2 的启发式规则回填 |
| `context.prev_kind`、`prev_ok`、`last_tool_failed`、`steps_since_edit` | 需新增采集（从前面的 step 推导） | writer 在内存里维护，不需要新的事件 |
| `context.recent_error_class` | 需新增采集 | 对失败的工具输出做规则分类（编译错误、测试失败、`edit` 没找到 oldText 等） |
| `thinking.chars`、`thinking.ref` | 需新增采集 | 见 §2.5.2 |

#### 2.5.2 thinking：现状与存储方案

现状（已核实）：**thinking 没有进入 transcript。**

- `src/agent/loop_/iterate.rs:405-425` 组装的 `assistant_blocks` 只有 `Text` 和 `ToolCall`；
- `SessionEntry` 没有 thinking 变体；
- `src/agent/loop_/stream.rs:50-95` 只把 `ThinkingDelta` 缓冲起来给状态条用（最多 256 条、64 KiB），请求结束后就丢弃；
- 回放时，`src/provider/openai.rs:441` 跳过 thinking，`src/provider/anthropic.rs:152` 保留 thinking。

所以 thinking 的长度和位置都需要新增采集。有两种方案：

| | 方案 A：transcript 新增 `thinking` 条目 | 方案 B：单独的 `thinking.jsonl` |
|---|---|---|
| 做法 | `SessionEntry` 新增 `Thinking { req, text, signature? }` 变体，写在对应的 assistant 条目之前 | 在 agent 归档目录写 `thinking.jsonl`，一行一个请求：`{req, step, chars, text}` |
| `thinking.ref` | transcript 的条目 id | `{"file":"thinking.jsonl","line":N}` |
| 回放 | 所有 provider 都要显式处理新变体：openai 跳过，anthropic 要决定是否回放（signature 必须原样带回） | transcript 完全不变，不影响回放 |
| 隐私 | transcript 会被复制、共享、作为恢复依据，原文容易随之流出本机 | 单独一个文件，在打包和共享的地方按文件名排除即可 |
| 体积 | transcript 变大，恢复时读得更慢 | 可以单独设置上限和轮转 |
| 面板展示（§3） | 与消息天然交错 | 按 `req` 关联，代价很小 |

**推荐方案 B（单独的 `thinking.jsonl`）。** 理由：

1. **不改变模型看到的内容**：方案 A 会让 anthropic 的回放路径改变行为（signature、token 成本），违背 §1.2「采集是旁路的」；方案 B 对 transcript 和回放零影响。
2. **隐私边界清楚**：「thinking 原文不出本机」只需要一条规则：凡是导出、上传、共享归档的地方都排除 `thinking.jsonl`，并在测试里断言。方案 A 需要在每一个读 transcript 的地方都做过滤。
3. **体积可以单独管**：每个请求的 thinking 最多保存 64 KiB（与 stream.rs 现有的缓冲上限一致），超出部分截断并记录 `truncated: true`；`chars` 始终记录截断前的长度。

采集点：在 `stream.rs` 已有的 `ThinkingDelta` 处理处另外累积一份本请求的完整文本（不受状态条的 256 条限制，只受 64 KiB 限制），请求结束时交给 step writer。

### 2.6 `agent_steps` 表（`stats.db` schema v4）

`steps.jsonl` 是每个 agent 自己的明细；跨运行的统计（G2、G3）需要放进 `stats.db`。现有 `SCHEMA_VERSION = 3`（`src/stats/tool_durations.rs:140`），迁移方式是检查 `PRAGMA user_version`，然后执行 `CREATE TABLE IF NOT EXISTS`。v4 新增常量 `AGENT_STEPS_V4`：

```sql
CREATE TABLE IF NOT EXISTS agent_steps (
  run               TEXT    NOT NULL,
  agent             TEXT    NOT NULL,
  step              INTEGER NOT NULL,
  proc              TEXT    NOT NULL,
  req               INTEGER NOT NULL,
  model             TEXT    NOT NULL,
  account           TEXT    NOT NULL,
  difficulty        TEXT,
  plan_step         INTEGER,
  kind              TEXT    NOT NULL,   -- §2.4 枚举
  n_actions         INTEGER NOT NULL,
  tools             TEXT    NOT NULL,   -- 工具名用逗号连接，例如 "bash,read"
  queue_retry_wait_ms INTEGER NOT NULL,
  headers_ms        INTEGER NOT NULL,
  body_ms           INTEGER NOT NULL,
  tools_ms          INTEGER NOT NULL,
  idle_after_ms     INTEGER NOT NULL,
  tok_input         INTEGER,
  tok_output        INTEGER,
  tok_thinking      INTEGER,
  tok_cache_read    INTEGER,
  ok                INTEGER NOT NULL,
  error             INTEGER NOT NULL,
  out_bytes         INTEGER NOT NULL,
  next_retried      INTEGER NOT NULL,   -- 0/1
  prev_kind         TEXT,
  prev_ok           INTEGER,
  last_tool_failed  INTEGER NOT NULL,
  turn              INTEGER NOT NULL,
  recent_error_class TEXT,
  steps_since_edit  INTEGER NOT NULL,
  thinking_chars    INTEGER NOT NULL,
  started_at        INTEGER NOT NULL,   -- unix ms，本 step 请求发出的时间（timeline 的 `at`，model.rs:303）
  PRIMARY KEY (run, agent, step)
);
CREATE INDEX IF NOT EXISTS agent_steps_model_kind ON agent_steps(model, kind);
CREATE INDEX IF NOT EXISTS agent_steps_run        ON agent_steps(run, agent);
CREATE INDEX IF NOT EXISTS agent_steps_started    ON agent_steps(started_at);
```

列的取舍：

- **不含任何自由文本**：没有 `args_digest`，没有 thinking 原文或 `thinking.ref`，没有错误信息原文。`kind`、`tools`、`recent_error_class` 都是封闭的枚举或工具名。`stats.db` 可能被导出给模型分析，所以只放结构化的数值和枚举。
- `actions[]` 不单独建表：每个工具的耗时已经在现有的 tool durations 表里；这里只保留 `n_actions` 和 `tools`。
- 所有表名、列名都是新增的，v3 的表不变；v3 → v4 只做 `CREATE ... IF NOT EXISTS`，然后把 `user_version` 设为 4。旧版本二进制打开 v4 数据库时会忽略这张表。

写入时机：

| 时机 | 做法 |
|------|------|
| worker 结束时 | supervisor 读取该 agent 的 `steps.jsonl`，在一个事务里批量 `INSERT OR REPLACE`。以主键 `(run, agent, step)` 保证幂等，重复导入不会产生重复行。 |
| backfill | 新增 `backfill-steps` 子命令，参照现有的 `backfill-outcomes`：遍历归档目录，对有 `steps.jsonl` 的 agent 导入；对只有 `timeline.jsonl` 的旧归档，可以选择 `--from-timeline` 重建时间和动作字段（token、thinking 等留空）。 |

导入时坏行（JSON 无法解析、`v` 比当前高且缺少必需字段）跳过并计数，不让整批失败。

## 限制与决定（第 1–2 节）

| # | 决定 | 理由 |
|---|------|------|
| D1 | 并行 batch 记为一个 step、多个 action | 一次 think 只算一次；step 数不随并行度变化 |
| D2 | 重试归入同一个 step 的 `queue_retry_wait` | step 数不随网关质量变化 |
| D3 | 首字节等待用 Headers span 时长，不用 `Fields.ttfb_ms` | 后者没有地方写入 |
| D4 | thinking 原文存 `thinking.jsonl`，不进 transcript | 不影响回放；隐私边界只有一条规则 |
| D5 | `stats.db` 不存自由文本 | 数据库会交给模型分析 |
| D6 | writer 比模型晚一个 step 落盘 | 为了回填 `next_retried`；崩溃时最多丢一步，可以从 timeline 重建 |

后续各节的「限制与决定」由负责它们的作者追加；全文定稿时合并成一节。

## 3. 面板

本节内容已经和用户确认。现有面板至少有五个 tab（dialog、model calls、timeline、timeline · detail、brief；具体变体以 `Tab` 枚举为准），内容彼此重叠。本节把它们合并为四个 tab，每个 tab 回答一个问题：

| tab | 回答的问题 | 取代 |
|-----|-----------|------|
| `1 Live` | 现在在做什么、每一步做了什么 | dialog、model calls |
| `2 Time` | 时间花在哪里 | timeline、timeline · detail |
| `3 Steps` | 每一步是什么决策，哪些可以交给 system-one | （新增） |
| `4 Brief` | 任务是什么，计划进展到哪 | brief（并收拢所有 plan 显示） |

### 3.1 tab 栏

面板顶部一行 tab 栏：

```
 1 Live │ 2 Time │ 3 Steps │ 4 Brief
 ▔▔▔▔▔▔
```

- 当前 tab 反色高亮（与现有选中样式一致），其余 tab 用普通前景色。宽度不够时退化为 `1 L│2 T│3 S│4 B`。
- tab 名只有一个来源：`Tab::label()`。tab 栏、`switch_tab`、状态提示都调用它（见 §3.7 第 5 条）。
- 编号就是 Panel 焦点下的直达键 `1`–`4`（§4.4）。
- agent 运行中时默认打开 `Live`；agent 已结束（打开归档）时默认打开 `Time`，因为这时用户关心的是复盘。

### 3.2 Live

运行中的默认 tab。按 step 显示卡片，最新的在下面；**当前 step 钉在顶部**，不随滚动移动。

```
┌ a3 · Galileo ─────────────── 1 Live │2 Time│3 Steps│4 Brief ┐
│ ▶ #13 think 41s / 预期 ~35s          opus-5-5 · office      │
│   tool_expect: bash cargo test  ~2m (n=14)                  │
│   watch: 首字节慢于 p90，网关排队中                          │
├──────────────────────────────────────────────────────────────┤
│ #10 ⏱ think 22s → read docs/design/agent-steps.md → ok 0.0s │
│ #11 ⏱ think 18s → edit src/x.rs → ok 0.2s                   │
│     ▸ thinking 734 字（Enter 展开）                          │
│ #12 ⏱ think 9s  → bash cargo clippy ‖ read src/y.rs         │
│     → 1 ok · 1 err (exit 101) 1.8s                          │
│ #12 job j-4821 cargo test  running 1m12s                    │
│                                                              │
└──────────────────────────────────────────────────────────────┘
```

- **卡片一行**：`#<step> ⏱ think <headers+body> → <动作摘要> → <结果> <tools 耗时>`。动作摘要取 `decision.tools` 加 `args_digest` 的截断；并行 batch 用 `‖` 分隔，超宽时显示 `+N`。结果来自 `result.ok` / `result.error`，失败时附上 `exit_code`。
- **thinking 默认折叠**：只显示 `▸ thinking N 字`（`thinking.chars`）。光标所在卡片按 Enter 展开，按 `thinking.ref` 从本机 `thinking.jsonl` 读原文并就地显示，最多 40 行，超出部分提示「… 余 N 行」。再按 Enter 折叠。原文只在本机渲染，不进任何导出（D4）。
- **钉住的当前 step**：显示已用时间与预期时间。预期时间、预期工具耗时和 watchdog 提示直接复用现有的两行固定行 `tool_expect` 和 `watch_note`，不新写逻辑。还没有响应时第一行显示 `#13 waiting 12s`（queue/headers 阶段），收到 body 后变成 `think`，进入工具执行后变成 `act`。
- **worker 自己启动的 job**：在启动它的 step 卡片下方插一行 `job <id> <命令摘要> <状态> <耗时>`，状态变化时原地更新。job 的完整视图在 §5。
- 数据源：`steps.jsonl`（已落盘的 step）+ `timeline.jsonl`（当前 step 的实时 span，以及 D6 中尚未落盘的最后一步）+ transcript（需要回答文本时）。
- 没有 `steps.jsonl` 的旧归档：卡片退化为由 timeline 重建，token 和 thinking 列显示 `–`。

### 3.3 Time

回答「时间花在哪里」。

```
┌ a3 · Galileo ─────────────── 1 Live│ 2 Time │3 Steps│4 Brief ┐
│ 总计 14m02s · 13 steps                                       │
│ ████████████████▓▓▓▓▓░░░░░░░░░░░░░···                        │
│ █ think 6m40s 47%  ▓ tool 2m05s 15%                          │
│ ░ wait/retry 4m31s 32%  · idle 46s 6%                        │
├ 按决策 kind ────────────────────────────────────────────────┤
│ check   4 步  5m10s  37%  ██████████                         │
│ edit    3 步  3m02s  22%  ██████                             │
│ read    4 步  2m11s  16%  ████                               │
│ plan    2 步  1m05s   8%  ██                                 │
├ 最慢的 step ────────────────────────────────────────────────┤
│ #7  check  2m31s  (wait 1m04s · think 58s · tool 29s)        │
│ #12 check  1m58s  (think 9s · tool 1m49s)                    │
│ #3  edit   1m40s  (wait 52s · think 48s)                     │
│                                         d 展开 span 细节     │
└──────────────────────────────────────────────────────────────┘
```

- **总条**：贯穿整个运行时长，按时间顺序着色，一个字符代表 `总时长 / 条宽`。四段的定义直接对应 `time_ms`：think = `headers + body`，tool = `tools`，wait/retry = `queue_retry_wait`，idle = `idle_after` 加 step 之间未被覆盖的空隙。一个字符内混合多段时取占比最大的那段。
- **按 kind 的耗时占比**：按 `decision.kind` 分组，耗时是该组 step 四段之和；按耗时降序，只显示前 6 组，其余合并成 `其他`。
- **最慢的若干个 step**：取总耗时前 5 名，括号里列出占比最大的两到三段，方便一眼看出是网关慢还是工具慢。
- **`d` 展开细节**：切换到 span 级视图，即现在「timeline · detail」显示的内容（每个 try 的 queue / headers / body、每个工具 span、退避）。再按 `d` 回到汇总视图。detail 不再是一个单独的 tab，而是 Time 的一个状态。
- 数据源：`timeline.jsonl` 为主，step 分组来自 `steps.jsonl`；没有 steps 的旧归档只显示总条和 span 细节，kind 分组显示「无 step 数据」。

### 3.4 Steps

每个 step 一行，供复盘和 system-one 分析（§6）使用。

```
┌ a3 · Galileo ─────────────── 1 Live│2 Time│ 3 Steps │4 Brief ┐
│ 6/13 步可交给 system-one，约 2m50s think                     │
├──────────────────────────────────────────────────────────────┤
│  #  kind     think   tok(in/out)  结果     S1  理由          │
│  1  read      12s    2.1k/0.2k   ok       ◆  首步固定读 brief │
│  2  search    15s    2.4k/0.3k   ok       ◆  上步 read 成功   │
│  3  edit      48s    3.0k/1.9k   ok                           │
│  4  check     20s    3.2k/0.1k   err 101                      │
│  5  edit      51s    4.1k/1.2k   ok          next_retried     │
│  6  check     17s    4.3k/0.1k   ok       ◆  edit 后必跑 check│
│  7  plan       9s    4.4k/0.2k   ok       ◆  check 通过后汇报 │
│ …                                                            │
└──────────────────────────────────────────────────────────────┘
```

- 列：`#`（step）、`kind`（`decision.kind`）、`think`（`headers + body`）、`tok`（`tokens.input` / `tokens.output`，cache 命中在 detail 中显示）、`结果`（`ok` / `err` 加 exit code / `retried`）、`S1`（system-one 候选标记 `◆`）、`理由`。
- **S1 标记与理由**来自 §6 的规则判定，不是实时调用 system-one：本稿只确定显示位置，判定规则由 §6 定义。影子模式下，若有 system-one 的实际回答，在理由后附 `≡`（与大模型一致）或 `≠`（不一致）。
- **顶部汇总**：`N/M 步可交给 system-one，约 X think`，X 为候选 step 的 think 耗时之和，即用 system-one 替代后理论上能省下的时间上限。
- Enter 在一行上展开该 step 的完整 JSON（去掉 `args_digest` 以外的自由文本），再按一次收起。

### 3.5 Brief

- 显示任务（brief 的 Task 段）、Goals 及验收条件、plan 进度（每步 `[x]` / `[ ]` 加 `step_done` 的 summary 首行）。
- **plan 只在这里出现**。Live、Time、Steps 都不再显示 plan；Live 钉住行里最多显示一个 `plan 2/3` 的计数。
- 内容沿用现有 `brief_lines`，去掉在 dialog 里重复的 brief 开头（§3.7 第 4 条）。

```
┌ a3 · Galileo ─────────────── 1 Live│2 Time│3 Steps│ 4 Brief ┐
│ 任务：在设计文档里追加第 3–4 节                              │
│ Goal 1  追加第 3–4 节：四栏面板、焦点模型与按键              │
│   验收：每节 150–300 行；键位冲突核对写进正文                │
│ Plan  1/2                                                    │
│   [x] 1 追加第 3 节 — 追加 §3，共 N 行                       │
│   [ ] 2 追加第 4 节                                          │
└──────────────────────────────────────────────────────────────┘
```

### 3.6 刷新

沿用现有的 stamp 机制，不引入新的刷新路径：

1. `TimelineKey` 按 tab 只取 metadata（文件长度和 mtime），不读内容。每个 tab 的 key 覆盖它的数据源：
   - Live：`steps.jsonl` + `timeline.jsonl` + transcript +（展开时）`thinking.jsonl`
   - Time：`timeline.jsonl` + `steps.jsonl`
   - Steps：`steps.jsonl` + `timeline.jsonl`（最后一步）+ transcript
   - Brief：brief 文件 + plan / step 提交目录
2. 每 1 秒检查一次（`TIMELINE_CHECK`）。key 不变就复用上次的行缓存，只重画。
3. key 变化时把重建任务放到 blocking 池，完成后替换缓存；重建期间继续显示旧缓存，不闪烁。
4. Live 钉住行里的「已用时间」每次重画时用当前时间计算，不依赖重建，所以不受 1 秒检查的影响。
5. 切换 tab 时，若该 tab 没有缓存或 key 已过期，立即触发一次重建。

### 3.7 消除现有的重复

逐条说明：

1. **timeline 与 timeline · detail**：两者是同一个函数 `timeline_lines(dir, detail, width)`，只差 `detail` 开关，却占了两个 tab。改为 Time 一个 tab，`d` 切换 `detail`，函数签名不变。
2. **model calls 与 timeline**：两者都读 `timeline.jsonl`，每次请求的耗时和 token 在两处各显示一次。合并后，每次请求的信息只出现在 Live 卡片（按 step 汇总）和 Time 的 span 细节（按 try 展开）里；`src/mode/model_calls.rs` 里的格式化函数保留，供 Time detail 复用，tab 本身删除。
3. **plan 出现两次**：brief 和 model calls 里各显示一次。改为只在 Brief 显示（§3.5）。
4. **dialog 重复 brief 开头**：`agent_detail.rs:542` 在 dialog 顶部又显示了一遍 brief 开头。Live 取代 dialog 后不再显示 brief 内容，这段删除。
5. **tab 名硬编码两份**：`switch_tab`（`agent_panel.rs` 约 426–440 行）里把 tab 名又写了一遍字符串。改为统一调用 `Tab::label()`，`switch_tab` 只处理枚举值。以后新增 tab 只需改 `Tab` 枚举和 `label()`。

### 3.8 代码落点

| 位置 | 现状 | 改动 |
|------|------|------|
| `src/mode/agent_panel.rs:117` `Tab` 枚举 | 现有各 tab 变体 | 改为 `Live`、`Time`、`Steps`、`Brief`；加 `label()`、`index()`、`from_digit()` |
| `agent_panel.rs` 约 426 行 `switch_tab` | 硬编码 tab 名 | 只按枚举循环切换，名字来自 `label()` |
| `agent_panel.rs` 约 721 行 `draw_panel` | 画单个 tab 的内容 | 先画 tab 栏，再分派到各 tab；Live 额外画钉住区；根据焦点选择边框样式（§4.3） |
| `agent_panel.rs` `brief_lines` | brief + plan | 成为 Brief tab 的唯一实现 |
| `src/mode/agent_detail.rs` `panel_lines` | 生成 dialog | 改写为 Live 的卡片生成；删除 542 行处的 brief 开头 |
| `agent_detail.rs` `timeline_lines` | timeline 两个 tab | Time tab 的 detail 视图；汇总视图新写 `time_summary_lines` |
| `src/mode/model_calls.rs` | model calls tab | 删除 tab，格式化函数供 Time detail 复用 |
| `draw_split` | 左 dock、右面板 | 布局不变；把焦点状态传给左右两侧，用于变暗（§4.3） |

新增 `steps_lines`（Steps tab）放在 `agent_detail.rs` 旁边的新模块 `src/mode/agent_steps.rs`，读取 `steps.jsonl` 的解析代码与 §2.6 的导入共用。

## 限制与决定（第 3 节）

| # | 决定 | 理由 |
|---|------|------|
| D7 | 现有 tab 合并为四个 | 每个 tab 只回答一个问题；数据只出现一次 |
| D8 | timeline detail 改为 Time 内的 `d` 状态 | 同一个函数、同一份数据，没理由占两个 tab |
| D9 | plan 只在 Brief 显示 | 用户确认；Live 只留一个 `plan x/y` 计数 |
| D10 | thinking 默认折叠，Enter 时才读 `thinking.jsonl` | 原文体积大，且只应在本机按需显示 |
| D11 | Steps 的 S1 标记只是规则判定，不实时调用 system-one | 面板不应产生模型调用；判定规则在 §6 |
| D12 | 刷新沿用 stamp + 1 秒检查 + blocking 池 | 已验证可用，避免引入第二套刷新路径 |

## 4. 焦点模型与按键

用户新提的要求，是本稿的重点。

### 4.1 问题

现在没有焦点的概念，也没有任何焦点标识。用户想关面板时按 Esc，经常把 TUI 里正在运行的任务中断掉：同一个 Esc，在面板「看起来是前台」时是关面板，在其他时候是中断，而用户无法从屏幕上看出当前是哪一种。

### 4.2 现状

`src/mode/tui/keymap.rs` 约 513–560 行的「Live agent panel」段：只要面板开着，就**不区分焦点**地截获下面这些键：

| 键 | 截获条件 | 面板里的作用 |
|----|----------|--------------|
| PgUp / PgDn | 面板打开 | 滚动面板 |
| Shift+↑ / Shift+↓ | 面板打开且输入框为空 | 滚动面板 |
| Home / End | 面板打开且输入框为空 | 面板到顶 / 到底 |
| Tab | 面板打开且输入框为空 | 切 tab |
| Esc | 面板打开、不在 streaming 且输入框为空 | 关闭面板 |

问题出在条件上：Esc 是否关面板，取决于「是否在 streaming」和「输入框是否为空」这两个用户看不见的状态。正在 streaming 时 Esc 落到中断；输入框有字时 Esc 落到输入框。用户只想关面板，结果却取决于时机。Tab、Home/End 也一样，输入框里多一个字符，行为就完全不同。

### 4.3 设计：两种焦点

引入显式焦点 `Focus { Console, Panel }`，只在面板打开时有意义；面板关闭时焦点固定为 Console。

**视觉标记**（必须一眼看出焦点在哪）：

| | Panel 焦点 | Console 焦点 |
|---|-----------|--------------|
| 面板边框 | 双线（`╔═╗`）或加粗，换成高亮色 | 单线，变暗（dim） |
| 面板标题 | 末尾加 `● focus` | 不加 |
| 左侧 dock 与输入框 | 变暗；输入框提示行显示「焦点在面板 · F2 返回」 | 正常 |
| 光标 | 隐藏输入框光标 | 输入框光标正常 |

```
Panel 焦点：
 dock（暗）            ╔ a3 · Galileo ● focus ══ 1 Live│2 Time… ╗
 …                     ║ ▶ #13 think 41s / 预期 ~35s             ║
 > 焦点在面板 · F2 返回  ╚═════════════════════════════════════════╝

Console 焦点：
 dock                  ┌ a3 · Galileo ──────── 1 Live│2 Time… ┐（暗）
 …                     │ ▶ #13 think 41s / 预期 ~35s            │
 > █                   └────────────────────────────────────────┘
```

不能只依赖颜色：在单色或配色不全的终端上，双线边框和 `● focus` 文本仍然能区分两种焦点。`draw_split` 把焦点状态同时传给 dock 和 `draw_panel`（§3.8）。

### 4.4 切换键：F2

**推荐 F2**，在 Console 和 Panel 之间互切。面板关闭时按 F2 不做任何事（不打开面板），以免和 `/agents <id>` 的打开语义混淆。

候选键的核对结果：

| 候选 | 结论 | 依据 |
|------|------|------|
| **F2** | **采用** | 全仓库没有处理任何 F 键，不会冲突；所有常见终端都发送稳定的序列，crossterm 解析为 `KeyCode::F(2)`；F1 常被终端或桌面占用作帮助，所以不用 F1 |
| Ctrl+] | 不采用 | 仓库里没有处理它，但它产生 0x1D，crossterm 0.29 会把它解析成 `Char('5')` + CONTROL，在不同终端下不可靠 |
| Alt+← / Alt+→ | 不采用 | 在部分终端（尤其 macOS 默认配置）会变成 Alt+B / Alt+F，和输入框的按词移动冲突。`render/text_buffer` 已经占用了 Alt+B/F/Enter，以及 Ctrl+C/D/A/E/K/U/W/Y/Z/-/_/H/J |
| Alt+R | 不采用 | 已被 `keymap.rs:810` 占用 |
| Ctrl+O（备用候选） | 不采用 | 已被某个 `ActionId` 占用。改绑会破坏用户已有的习惯和 keybinding 配置；为焦点切换去重排现有绑定不值得 |

需要配套的改动（**已定：F2 为默认值，可在热键设置里改绑**）：

- `src/keys.rs` 的 `KeySpec` 目前不认任何 F 键。`FromStr` 和 `Display` **都要**扩展为支持 `f1`–`f12`（解析不区分大小写，显示为小写 `f2`），否则改绑后写回 `settings.toml` 或在菜单里显示时会出错。
- 在 `ActionId` 枚举（`src/keys.rs:15`）新增 `ActionId::FocusSwitch`，序列化名 `focus_switch`，`label()` 为 "Switch focus: console / agent panel"；加入 `all()`；`KeyBindings::default()`（`src/keys.rs:162`）默认绑定 `f2`。不要把 F2 硬编码在 keymap 里。
- 因为 `build_keybindings_menu`（`src/mode/tui.rs:310`）和 `/hotkeys` 都遍历 `ActionId::all()`，`FocusSwitch` 会**自动**出现在 /settings → Keybindings 和 `/hotkeys` 里；在菜单里按 Enter 经 `capture_key_for`（`keymap.rs:376`）捕获新键，写入 `settings.toml` 的 `[keybindings]`。无需为它单独写设置界面。
- 首次打开面板时在状态行提示一次「F2 切换焦点，可以在 /settings → Keybindings 中修改」。提示里的键名取 `FocusSwitch` 当前实际绑定的 `KeySpec` 的 `Display`，不写死 F2；本文其余处写的「F2」也都指这个绑定。

### 4.5 鼠标：列为可选后续

现在做不到「点击哪边，焦点就给哪边」：crossterm 只启用了 `events`、`event-stream`、`bracketed-paste` 三个 feature，仓库里没有 `EnableMouseCapture`，也没有处理 `Event::Mouse`。

开启鼠标捕获的代价是：终端原生的拖选复制会失效或需要按住 Shift，而用户经常从 TUI 里复制命令和路径。所以本期不做。后续如果要做，应作为配置项默认关闭，并且只用来切换焦点和滚动。

### 4.6 按键表：Panel 焦点

| 键 | 行为 |
|----|------|
| Tab / Shift+Tab | 下一个 / 上一个 tab（循环） |
| `1` `2` `3` `4` | 直达 Live / Time / Steps / Brief |
| ↑ / ↓ | 滚动一行；Live、Steps 中同时移动光标所在的卡片或行 |
| PgUp / PgDn | 滚动一页 |
| Home / End | 到顶 / 到底；在 Live 中按 End 恢复「跟随最新」 |
| Enter | 展开 / 折叠光标所在项（Live 的 thinking、Steps 的 step JSON） |
| `d` | Time 中切换 span 细节；在其他 tab 中无效果 |
| **Esc** | **只关闭面板，绝不中断任务**。关闭后焦点回到 Console |
| F2 | 焦点切到 Console，面板保持打开 |
| `[` / `]` | 切到上一个 / 下一个 agent（循环），保持当前 tab，滚动重置到底部（§4.12） |
| 其他可打印字符 | 不进入输入框；状态行提示「F2 回控制台输入」，2 秒后消失 |
| Ctrl+C | 保持全局语义（与 Console 焦点下相同） |

关于 Ctrl+C：它是用户在任何状态下都依赖的「逃生键」，在终端程序里语义统一。如果在 Panel 焦点下让它变成「关面板」或者干脆不响应，用户在紧急时刻会先要判断焦点在哪，正好重现本节要解决的问题。Esc 的问题是同一个键有两种含义；Ctrl+C 只有一种含义，所以保持不变。

关于可打印字符：不自动把焦点切回 Console 再输入。否则在 Panel 焦点下按 `d`、`1` 时，一旦当前 tab 不响应这个键，字符就会意外落进输入框，行为又要取决于看不见的状态。改为只提示，由用户显式按 F2。

### 4.7 按键表：Console 焦点

所有键恢复成**没有面板时**的行为，面板不截获任何键：

| 键 | 行为 |
|----|------|
| Esc | 和现在一样：streaming 时中断，否则交给输入框 |
| PgUp / PgDn、Shift+↑/↓、Home / End、Tab | 交给对话区或输入框，和面板关闭时一样 |
| F2 | 焦点切到 Panel |
| Ctrl+C | 全局语义 |

也就是说，`keymap.rs` 约 513–560 行那一段的条件从「面板打开（且输入框为空…）」改成「面板打开**且焦点为 Panel**」，并去掉「输入框为空」「不在 streaming」这些隐式条件。Panel 焦点下输入框不接收输入，这些条件已经没有意义。

### 4.8 默认焦点

| 场景 | 焦点 | 理由 |
|------|------|------|
| `/agents <id>` 或 picker 打开面板 | **Panel** | 用户刚刚主动要求看它，下一步最可能的是切 tab、滚动、展开；按 Esc 也正好就是关面板 |
| 面板已打开时再次执行 `/agents <id>` | Panel，在原面板内切换到该 agent（§4.12） | 和首次打开一致 |
| 关闭面板（Esc、`/agents close-panel`、agent 列表变空） | Console | 面板不在了，焦点没有其他去处 |

规则只有一条：**打开面板时焦点给 Panel，关闭后焦点回 Console**。已核实打开面板只有 `OpenAgentPanel` 一个入口（来自 `/agents <id>` 或 picker），不存在自动打开，本设计也不新增自动打开。

### 4.9 关闭命令：`/agents close-panel`

现状：`/agents close`，在 `src/mode/tui/commands/agents.rs` 约 123 行处理，用法字符串 `AGENTS_USAGE` 在同文件第 5 行。

改为 `/agents close-panel`：

- `close` 容易被理解成「关闭 agent」（停掉 agent），而它实际只关面板。`close-panel` 把对象说清楚，也给以后可能出现的「停掉某个 agent」留出名字。
- 旧的 `close` **保留一个版本作为隐藏别名**：照常关闭面板，同时在状态行提示「`/agents close` 已改名为 `/agents close-panel`，下个版本移除」。它不出现在 `AGENTS_USAGE` 和补全里。理由：用户的肌肉记忆和已有的笔记或脚本里还在用 `close`；直接删除会让它落到「未知子命令」报错，而且报错里不会告诉用户新名字。一个版本的过渡期足够，到期后删除，避免永久保留两套名字。

### 4.10 `/agent` 别名

用户口头说的是 `/agent close-panel`。现在没有命令别名机制：`slash_items` 在 `src/mode/tui.rs:428`，其中 `/agents` 在 468–471 行；子命令补全在 `submit.rs:412`；未知命令在 `submit.rs:160` 被拒绝。

**结论：加 `/agent` 作为 `/agents` 的别名，在 classify 阶段归一化，不出现在补全菜单里。**

- 在 `submit.rs` 拒绝未知命令之前（约 160 行之前）的命令分类阶段，把首词 `/agent` 改写为 `/agents`，后面的流程（子命令解析、`AGENTS_USAGE`、补全）完全不变。用一张小的 `ALIASES: &[(&str, &str)]` 表实现，而不是在各处写 `if`，以后加别名只改这张表。
- 不进补全菜单：`/agent` 和 `/agents` 同时出现在补全里只会让菜单变长、让人犹豫选哪个；别名的作用是容错，不是推荐用法。
- 子命令补全（`submit.rs:412`）应该在归一化之后进行，这样输入 `/agent ` 时也能补全 `close-panel`。
- 考虑过的替代方案：把命令正式改名为 `/agent`。不采用，因为 `/agents` 不带参数时显示的是 agent **列表**，复数更准确，而且改名会让现有用法全部失效。

### 4.11 实现落点

| 位置 | 改动 |
|------|------|
| `src/mode/tui/keymap.rs` 约 513–560 行 | 条件改为「面板打开且 `focus == Panel`」；加入 §4.6 的全部键；Esc 分支只关面板 |
| `src/keys.rs` `KeySpec` | `FromStr` 与 `Display` 都支持 `f1`–`f12` |
| `src/keys.rs` `ActionId` | 新增 `FocusSwitch`（`focus_switch`，label "Switch focus: console / agent panel"），加入 `all()`，`KeyBindings::default()` 绑定 `f2`；自动进入 /settings → Keybindings 与 `/hotkeys`（§4.4） |
| 面板状态（`agent_panel.rs`） | 新增 `focus` 字段；打开 / 关闭时按 §4.8 设置；记录首次打开提示是否已显示；当前 agent 的切换（§4.12） |
| `src/mode/tui/dock_layout.rs:304` `open_agent_panel` | 面板已打开时不再先 close 再 open，改为原地切换 agent（§4.12） |
| `draw_split` / `draw_panel` / dock / 输入框 | 按焦点画边框、标题和变暗效果（§4.3） |
| `commands/agents.rs` | `close-panel`；`close` 作为隐藏别名并给出提示；更新 `AGENTS_USAGE` |
| `submit.rs` | 在 classify 阶段把 `/agent` 归一化为 `/agents` |

测试要点（实现阶段写，本稿不跑）：Panel 焦点 + streaming 时按 Esc 只关面板，任务继续运行；Console 焦点下按 Esc 能中断；Panel 焦点下按可打印字符，输入框保持为空；`/agent close-panel` 与 `/agents close-panel` 效果相同；`/agents close` 能关面板并给出提示。

### 4.12 多 agent 切换

多个 agent 同时运行时，**只用一个面板，在面板里切换 agent**。不做多面板，也不做 Overview tab。不做多面板的理由：终端宽度不够；焦点会从 2 个变成 N 个，Esc 的含义又会变模糊。

- **标题**：`◀ a3 Curie ● running · 2/4 ▶`。顺序：先列运行中的（按启动时间），再列已结束的（按结束时间倒序）；复用 `agent_detail::collect_rows`（`src/mode/agent_detail.rs:263`）和 `order_rows`（同文件 291 行），不另写排序。
- **按键**：Panel 焦点下 `[` 切到上一个 agent，`]` 切到下一个，循环切换；切换时保持当前 tab，滚动位置重置到底部（live）。Console 焦点下这两个键不生效（照常输入字符）。已 grep 确认 `keymap.rs` 和 `agent_panel.rs` 里 `[`、`]` 未被占用。
- **`/agents <id>`**：面板已打开时直接在原面板里切到该 agent，不重建 alternate screen。现在的 `open_agent_panel`（`src/mode/tui/dock_layout.rs:304`）会先 close 再 open，要改成原地切换。
- **状态变化不抢显示**：任何 agent 启动或结束都不会自动切换当前显示的 agent，只更新标题里的 `2/4` 和状态。所看 agent 结束后面板保持不动，由用户自己按 `]` 切走。
- **底部提示**加上 `[ ] agent`，例如 `Tab tab · [ ] agent · F2 console · Esc close`。

## 限制与决定（第 4 节）

| # | 决定 | 理由 |
|---|------|------|
| D13 | 显式焦点 Console / Panel，面板只在 Panel 焦点下截获按键 | Esc 的行为不再取决于 streaming、输入框是否为空这些看不见的状态 |
| D14 | 切换键 F2，可经 `KeySpec` 改绑 | 全仓库没有处理任何 F 键；Ctrl+] 解析不可靠；Alt+←/→ 会和按词移动冲突；Alt+R、Ctrl+O 已被占用 |
| D15 | Panel 焦点下 Esc 只关面板 | 本节要解决的核心问题 |
| D16 | Ctrl+C 在两种焦点下都保持全局语义 | 逃生键只能有一种含义 |
| D17 | 打开面板时焦点给 Panel，关闭后回 Console；不自动打开 | 打开面板的唯一入口是用户主动的 `/agents <id>` 或 picker，用户想操作面板 |
| D18 | 不做鼠标捕获 | 会破坏终端原生的选中复制 |
| D19 | `close` 改名为 `close-panel`，旧名保留一个版本作隐藏别名 | 名字说清对象；给用户一个过渡期 |
| D20 | `/agent` 在 classify 阶段归一化为 `/agents`，不进补全 | 只用来容错，不让补全菜单变长 |
| D20a | 多 agent 只用一个面板，Panel 焦点下 `[` / `]` 循环切换；状态变化不自动切换（§4.12） | 终端宽度不够放多面板；焦点从 2 个变成 N 个会让 Esc 的含义再度模糊 |

## 5. 后台 job

### 5.1 问题

orchestrator 用 `job_start` 起的后台命令（长编译、测试、下载）在 TUI 里看不到。用户不知道有没有命令还在跑、跑了多久、是否已经失败，只能等模型自己调用 `job_list` 后在对话里转述。worker 的 job 更不可见。

### 5.2 现状（已核实）

- `src/tool/job.rs`：`JobManager`（387 行）是进程级单例，通过 `shared()`（403 行）/ `shared_peeked()`（417 行）取得。
- `list()`（780 行）是私有方法，返回给模型看的 `ToolOutput`，字段有 `job`、`job_id`、`corr`、`state`、`elapsed_ms`、`quiet_ms`、`out_bytes`、`outcome`、`exit_code`。
- `Job` 结构体**不保存命令文本**。文件头约 51 行的约束「No command text, path or output body ever…」针对的是 timeline 文件：命令文本、路径和输出内容不能写进 `timeline.jsonl`。
- 输出 spill 文件在 job 结束 10 分钟后删除。

### 5.3 `JobManager::views()`

新增 `pub fn views(&self) -> Vec<JobView>`，返回结构化快照，供 TUI 使用；`list()` 继续给模型用，内部改为基于 `views()` 格式化，保证两边字段一致。

```rust
pub struct JobView {
    pub short_id: String,      // 与 list() 的 `job` 相同，例如 "j-1234"
    pub job_id: String,
    pub corr: Option<String>,
    pub state: JobState,       // running / finished / failed / cancelled / timed_out
    pub elapsed_ms: u64,
    pub quiet_ms: u64,
    pub out_bytes: u64,
    pub exit_code: Option<i32>,
    pub outcome: Option<String>,
    pub label: Option<String>, // §5.4，仅 TUI 进程内存
}
```

`views()` 只持锁复制字段，不读输出文件，可以在 UI 线程上调用。

### 5.4 命令标签与隐私取舍

`/jobs` 如果只显示 id 和状态，用户仍然认不出哪个 job 是哪条命令。所以需要一个命令标签，但要守住第 51 行的约束。

- **只在 TUI 进程的内存里**保存标签：`job_start` 在本进程执行时，把命令文本经 `agents_strip::redact` 脱敏，再截断到约 60 个字符（按字符边界，超出加 `…`），存进 `Job` 的新字段 `label: Option<String>`。
- **不写盘**：不进 `timeline.jsonl`、不进 `steps.jsonl`、不进 `stats.db`、不进 spill 文件名。
- **不给模型看**：`list()` 的输出不含 `label`，模型本来就知道自己发出的命令，加进去只会多花 token。
- **不给 worker 看**，也不从 worker 那里取：worker 的 job 只显示 timeline 里已有的信息（§5.7）。
- 与第 51 行约束的关系：该约束保护的是**落盘**的 timeline——它会被归档、复制、交给模型分析。内存标签随进程结束消失，与 TUI 已经在对话区显示的工具调用参数同级，没有扩大暴露面。实现时在 `job.rs` 文件头补一句说明，并加测试断言 timeline 里不出现标签（T-J4）。

### 5.5 指示器

- 状态条右侧（dock 打开时显示在 dock 标题上）显示 `⚙ 2 jobs`，只统计 running；没有运行中的 job 时不显示。
- 有 job 结束时，指示器高亮约 3 秒：成功为普通高亮 `⚙ j-1234 done`，failed / timed_out 为红色 `⚙ j-1234 failed (exit 101)`。失败的 job 在 `/jobs clean` 之前，指示器尾部保留一个红色 `!`。
- 数据来自 `views()`，跟随现有的 1 秒检查（§3.6）刷新，不新增定时器。

### 5.6 `/jobs` 命令

| 命令 | 作用 | streaming 时 |
|------|------|--------------|
| `/jobs` | 表格：短 id、状态、用时、静默时长、输出字节数、退出码、命令标签；running 在前，其余按结束时间倒序 | 可以执行（只读） |
| `/jobs <id>` | 显示该 job 输出的尾部约 40 行；spill 文件已删除时提示「输出已清理（结束超过 10 分钟）」 | 可以执行（只读） |
| `/jobs cancel <id\|all>` | 取消 job，走与 `job_cancel` 相同的路径（SIGTERM，3 秒后 SIGKILL） | 需要确认：`取消 j-1234？模型可能正在等它 [y/N]` |
| `/jobs clean` | 从列表里移除已结束的 job，清掉失败标记 | 可以执行；不影响正在跑的 job |

样例：

```
/jobs
 id      状态      用时     静默    输出    exit  命令
 j-1234  running   4m12s   0s     1.2MB   -     cargo test --workspace
 j-0981  failed    1m03s   -      88KB    101   cargo clippy --all-targets -- -D w…
 j-0977  done      12s     -      2KB     0     npm run build
 workers: a3 1 running · a5 0
```

- 不加 `/jobs wait <id>`：TUI 里等待没有意义（指示器会在结束时提醒），而阻塞输入框只会让人以为界面卡住。
- `cancel` 在 streaming 时需要确认，因为模型可能马上 `job_wait` 这个 job；取消后模型会看到 `cancelled`，这是预期结果，不是错误。
- 补全：在 `submit.rs:435` 的子命令补全里加入 `cancel`、`clean` 和当前 job 的短 id。

### 5.7 worker 自己的 job

worker 在子进程里跑，它的 `JobManager` 不在本进程，`views()` 拿不到。

- 来源：该 agent 的 `timeline.jsonl` 里的 `Phase::Job` span（开始、结束、exit code、out_bytes），不含命令文本。
- 展示：
  - agent 面板 Live tab：运行中的 job 显示在当前 step 卡片下方，例如 `⚙ j-5521 running 2m10s`（§3.2 已预留）。
  - agent 面板 Time tab：job 作为单独一条 lane，与 step 的总条对齐。
  - `/jobs` 底部一行汇总：`workers: a3 1 running · a5 0`，只统计正在运行的 worker。
- worker 的 job 不能从 TUI 单独取消：结束 worker 进程本身（`/agents stop <id|name-prefix|all>`）会连带结束它的 job。

### 5.8 其他值得加的命令

只加真正有用的两条：

| 命令 | 用途 | 落点 |
|------|------|------|
| `/agents steps <id>` | 用文本打印该 agent 的 step 表（与 Steps tab 同样的列），方便复制到 issue 或对话里；面板是交互视图，这个是可复制的快照 | `commands/agents.rs`，复用 Steps tab 的行格式化函数 |
| `/stats steps` | TUI 里的 `nanopi stats steps`（§6.2），看跨 run 的汇总，不必离开 TUI | `/stats` 的解析在 `tool_durations.rs:101`，补全在 `submit.rs:435`；CLI 入口在 `main.rs:272/674` |

不加 `/jobs log`、`/jobs tail -f` 之类：`/jobs <id>` 已经覆盖，持续跟踪交给面板。

## 6. system-one 分析

> **已被取代（2026-12-15）**：本节由 [system-one.md](system-one.md) 取代，依据见 [system-one-research.md](system-one-research.md) §4–§5。S1 不再预测下一步 kind；R1–R7 只保留为离线分析标签；`--jev` 导出（§6.3）和影子模式（§6.4）不再实施；`nanopi stats steps`（§6.2）中「按 kind 的耗时」和「常见序列」两块输出改由 system-one.md §7.2 S1-M0 实现。下面的原文作为历史记录保留。

本节回答 G3：哪些 step 可以交给 system-one，能省多少时间。顺序是先用规则离线统计（§6.1–6.2），再导出数据让 systemone 学（§6.3），最后用影子模式在线比对（§6.4）。本期不让 system-one 做任何实际决策。

### 6.1 候选规则

规则是纯函数 `s1_candidate(step, prev) -> Option<Reason>`，只读 `steps.jsonl` 的字段，不看 thinking 原文。Steps tab 的 `◆` 和理由（§3.4）就是它的输出。

| # | 规则 | 判定（字段） | 理由 | 预计节省 |
|---|------|--------------|------|----------|
| R1 | edit 之后跑 check | `context.prev_kind ∈ {edit, write}` 且 `prev_ok` 且 `decision.kind = check` 且 `tokens.output` < 300 | 改完就验证几乎是固定动作 | 每次约 15–30s think |
| R2 | check 失败后读报错指向的文件 | `prev_kind = check` 且 `last_tool_failed` 且 `kind = read`，读的文件出现在上一步输出里 | 下一步由报错直接决定 | 每次约 10–20s |
| R3 | search 之后读匹配项 | `prev_kind = search` 且 `prev_ok` 且 `kind = read` | 读第一个匹配是默认选择 | 每次约 10–15s |
| R4 | job_start 之后 poll | `prev_kind = job_start` 且 `kind = job_wait` | 起了后台命令就要等它 | 每次约 10s；job 多的任务收益大 |
| R5 | 连续重复同类决策 | `kind = prev_kind` 且 `kind ∈ {read, search, list, job_wait}` 且 `prev_ok` | 连续读、连续 poll 的下一步高度可预测 | 每次约 10s |
| R6 | 结尾的 finish / report | `kind ∈ {finish, reply}` 且上一步是最后一次 `plan` 或 check 通过 | 收尾格式固定 | 约 20–60s（报告往往输出多，但结构固定） |
| R7 | 低难度任务里的进度汇报 | `difficulty = easy` 且 `kind = plan` | 汇报内容来自刚完成的动作 | 每次约 10s |

- 共同前提：`tokens.output` 小（默认 < 300，R6 除外），说明大模型本身也没想太多。
- 排除：`dispatch`、`ask`、`edit`、`write`、`git` 永远不是候选——它们是有后果的决策。
- 「预计节省」是基于观测稿样例的量级估计，§6.2 的统计会给出真实值；规则表随统计结果调整，规则编号只增不改。

### 6.2 `nanopi stats steps`

从 `stats.db` 的 `agent_steps` 表（§2.6）跨 run、跨模型汇总。参数：`--model`、`--since 7d`、`--run X`、`--json`。

输出四块：

1. **按 kind 的耗时**：每个 kind 的步数、think（`headers_ms + body_ms`）、tool、wait 的总和与中位数。
2. **常见序列**：最常见的 kind 二元组、三元组（例如 `edit→check`、`check→read→edit`）及次数、后一步的条件概率。条件概率高的序列就是规则的候选来源。
3. **候选步数**：按 R1–R7 分组的命中步数、占总步数的比例。
4. **可节省的 think 时间**：候选 step 的 think 时间之和（上限），以及按模型分列。

```
nanopi stats steps --since 7d
kind     steps  think      tool     wait
check      412  2h01m     3h12m    41m
read       388  1h22m        4m    37m
...
top bigrams:  edit→check 0.81 (301) · job_start→job_wait 0.97 (88) · search→read 0.74 (140)
s1 candidates: 1032/2290 steps (45%)  R1 301 · R3 104 · R4 85 · R5 290 · R6 61 · R7 191
think saved (upper bound): 4h48m of 11h30m (42%)
```

上面数字是合成数据。`/stats steps`（§5.8）调用同一个函数。

### 6.3 `nanopi steps export --jev [--run X]`

每个 step 导出一条 systemone 请求（JSONL，一行一条），另写一个标签文件。用来离线评估 systemone 在这些 step 上能否选出和大模型相同的 kind。

- `state`：只来自 `context` 组，加上 ids 里的 `difficulty`；`model`、`account`、`run` 不导出——避免学到「哪个模型」而不是「什么局面」。`context` 是决策前已知的信息（§2.3），不会泄漏本 step 的结果。
- `questions`：只有一个 `next_kind`，类型 `choice`，`criteria` 是 §2.4 的 kind 枚举加一句说明。
- 标签：实际的 `decision.kind`，写在单独的 `labels.jsonl` 里，以 `id` 关联；请求文件里不含答案。
- 脱敏：所有字符串经 `agents_strip::redact`；不含 thinking 原文、不含 `args_digest`、不含路径和命令文本。上一步的工具名保留（封闭集合）。

请求样例（一行，为阅读换行）：

```json
{
  "id": "20261214-102920-66bcfad5/a2/7",
  "state": {
    "difficulty": "easy",
    "plan_step": 2,
    "turn": 1,
    "prev_kind": "edit",
    "prev_ok": true,
    "prev_tools": ["edit"],
    "last_tool_failed": false,
    "recent_error_class": null,
    "steps_since_edit": 1,
    "step_index": 7
  },
  "questions": {
    "next_kind": {
      "type": "choice",
      "instructions": "根据 agent 当前的局面，预测它下一步最可能做的一类决策。只选一项。",
      "criteria": {
        "read": "读取文件内容",
        "search": "按内容或文件名搜索",
        "list": "列目录",
        "edit": "修改已有文件",
        "write": "新建或覆盖文件",
        "check": "运行测试、lint、类型检查等验证",
        "build": "编译或打包",
        "run": "运行其他 shell 命令",
        "git": "git 操作",
        "job_start": "启动后台命令",
        "job_wait": "等待或查看后台命令",
        "web": "网络请求",
        "plan": "汇报计划进度",
        "dispatch": "派发子 agent",
        "ask": "向用户提问",
        "reply": "回复文本并继续",
        "finish": "结束任务",
        "other": "以上都不是"
      }
    }
  }
}
```

对应的标签行（`labels.jsonl`）：

```json
{"id": "20261214-102920-66bcfad5/a2/7", "next_kind": "check", "s1_rule": "R1", "think_ms": 64550}
```

systemone 响应里取 `answers.next_kind.choice` 和 `confidence`，与标签比对。`think_ms` 用来按「省下多少时间」加权计算一致率，而不仅仅是按步数。

### 6.4 影子模式（只写设计，本期不实施）

- **做法**：每个 step 开始时（`context` 已知、请求发出前），在后台异步向 systemone 发一次与 §6.3 相同格式的请求。不阻塞、不影响实际决策，失败或超时（默认 3 秒）就放弃。
- **记录**：结果写进 `steps.jsonl` 的新字段 `shadow`：

  ```json
  "shadow": { "choice": "check", "confidence": 0.92, "match": true, "ms": 410 }
  ```

  `match` = `choice == decision.kind`。新增字段不需要提升 `v`（读取方忽略未知字段，§2.3）。没有请求或请求失败时不写 `shadow`。
- **统计**：`nanopi stats steps --shadow` 按 kind × 置信度分桶（< 0.5、0.5–0.8、0.8–0.95、≥ 0.95）统计一致率，并给出按 think 时间加权的版本。Steps tab 显示 `≡` / `≠`（§3.4）。
- **切换条件**：只有某个 kind 在高置信桶的一致率持续高（例如 ≥ 95%、样本 ≥ 200）时，之后才考虑为这个 kind 打开实际切换的开关。开关是另一份设计，不在本文范围。
- **配置**：endpoint 从配置 `[systemone] endpoint` 读，token 从环境变量 `SYSTEMONE_TOKEN` 读；都没有时影子模式自动关闭。不硬编码任何地址或 token。默认关闭，需显式 `[systemone] shadow = true`。
- **代价**：每个 step 一次小请求；请求内容是 §6.3 的脱敏 state，不含代码或 thinking。

## 7. 分期实施计划

原则：每期不超过 8 步，单独合并、单独可测；每期结束时 `cargo test` 和 `cargo clippy --all-targets` 通过。测试名用 T 编号，实现时落成 `#[test] fn t_<编号>_<描述>`。

### 7.1 总览

| 期 | 内容 | 依赖 | 可并行 |
|----|------|------|--------|
| M1 | 焦点模型、F2、`/agents close-panel`、`/agent` 别名 | 无 | 可与 M2、M3 并行 |
| M2 | `/jobs`、指示器、`JobManager::views()` | 无 | 可与 M1、M3 并行 |
| M3 | step 账本：`steps.jsonl`、按请求的 usage、thinking 记录、`agent_steps` v4、backfill | 无 | 可与 M1、M2 并行 |
| M4 | 面板改为 4 个 tab，消除重复 | M1、M3 | 不并行（与 M1 同写面板文件） |
| M5 | 候选规则、`nanopi stats steps`、`--jev` 导出、`/agents steps` | M3、M4（第 6 步改 Steps tab） | 不与 M4 并行（同写 Steps tab）；可与 M2 并行 |
| M6 | 影子模式 | M5 | 否 |

写入范围：M1 写 `keymap.rs`、`keys.rs`、`agent_panel.rs`、`dock_layout.rs`、`commands/agents.rs`、`submit.rs`；M2 写 `tool/job.rs`、新 `commands/jobs.rs`、状态条；M3 写 `agent/loop_/stream.rs`、step writer、`stats/tool_durations.rs`、`main.rs`。三者唯一的交叉是 `submit.rs`（M1 加别名，M2 加 `/jobs` 补全）和 `main.rs`/`commands` 注册表，冲突仅限相邻的几行，按合并顺序 rebase 即可；若要严格不重叠，M2 的补全改动放到 M1 合并之后。

### 7.2 M1：焦点模型与 F2

- **用户感受**：Panel 焦点下按 Esc 只关面板，不再误中断任务；F2 在面板和输入框之间切换，可在 /settings → Keybindings 改绑，边框和提示说明焦点在哪；多个 agent 在同一个面板里用 `[` / `]` 切换；`/agent` 打错也能用。
- **改动文件**：`src/keys.rs`（`KeySpec`、`ActionId`）、`src/mode/tui/keymap.rs`、`agent_panel.rs`、`src/mode/tui/dock_layout.rs`、`draw_split` / `draw_panel` 所在的绘制模块、`src/mode/tui/commands/agents.rs`、`submit.rs`。
- **步骤**（8 步）：
  1. `KeySpec` 的 `FromStr` / `Display` 支持 `f1`–`f12`；新增 `ActionId::FocusSwitch`（`focus_switch`），默认 `f2`，经 `all()` 自动进入 /settings → Keybindings 与 `/hotkeys`（§4.4）。
  2. 面板状态加 `focus`；按 §4.8 设置打开 / 关闭时的焦点；首次打开时提示一次切换键与改绑位置，键名取当前绑定。
  3. `keymap.rs` 513–560 行的截获条件改为「面板打开且 `focus == Panel`」，实现 §4.6、§4.7 两张表。
  4. 按焦点绘制边框、`● focus` 标题、变暗和输入框提示（§4.3）。
  5. 面板内切换 agent（§4.12）：标题 `◀ … 2/4 ▶`、`[` / `]`、底部提示 `[ ] agent`；状态变化不自动切换。
  6. `open_agent_panel`（`dock_layout.rs:304`）在面板已打开时原地切换 agent，不再 close 再 open。
  7. `close-panel`；`close` 作为隐藏别名并提示；更新 `AGENTS_USAGE`。
  8. classify 阶段的 `ALIASES` 表，`/agent` → `/agents`。
- **测试**：T1 Panel 焦点 + streaming 时 Esc 只关面板，任务继续；T2 Console 焦点 Esc 中断；T3 Panel 焦点下可打印字符不进入输入框；T4 F2 往返切换；T5 `KeySpec` 解析 `f2` / `F12`，拒绝 `f13`，且 `Display` 往返一致；T6 `/agent close-panel` 与 `/agents close-panel` 等价；T7 `/agents close` 关闭面板并提示新名字；T8 `/agent` 不出现在补全里；T9 在 Keybindings 菜单里重绑 `FocusSwitch` 后新键生效、旧键失效；T10 `[` / `]` 循环切换 agent 且保持当前 tab；T11 面板已打开时执行 `/agents <id>`，在原面板内切换、不重新打开；T12 另一个 agent 启动或结束时，当前显示的 agent 不变。
- **风险**：部分终端（tmux 旧配置、某些 SSH 客户端）不上报 F2——可改绑缓解，在 `/help` 里写明；面板外的键行为被意外改变——T2 覆盖。

### 7.3 M2：`/jobs` 与指示器

- **用户感受**：状态条上能看到 `⚙ 2 jobs`，job 失败时变红；`/jobs` 列出所有后台命令，能看尾部输出、能取消。
- **改动文件**：`src/tool/job.rs`、新建 `src/mode/tui/commands/jobs.rs`、状态条 / dock 绘制处、`submit.rs`（`/jobs` 补全）、命令注册表。
- **步骤**（6 步）：
  1. `JobView` 和 `pub fn views()`；`list()` 改为基于 `views()` 格式化。
  2. `Job` 新增内存字段 `label`，`job_start` 时 redact + 截断；`job.rs` 文件头补充说明。
  3. 状态条 / dock 指示器和结束高亮。
  4. `/jobs`、`/jobs <id>` 两个只读命令。
  5. `/jobs cancel <id|all>`（streaming 时确认）、`/jobs clean`。
  6. 补全；`/jobs` 底部的 worker 汇总（读 timeline 的 `Phase::Job`）。
- **测试**：T-J1 `views()` 与 `list()` 字段一致；T-J2 标签被 redact 且不超过 60 字符；T-J3 `list()` 输出不含标签；T-J4 job 跑完后 `timeline.jsonl` 里不出现标签文本；T-J5 spill 删除后 `/jobs <id>` 给出提示而不是报错；T-J6 streaming 时 `cancel` 需要确认，只读命令不需要；T-J7 `clean` 不移除运行中的 job。
- **风险**：`views()` 持锁过久阻塞工具线程——只复制字段，不读文件；标签泄漏到落盘路径——T-J4 守住。

### 7.4 M3：step 账本

- **用户感受**：暂时没有新界面；每个 agent 归档里多了 `steps.jsonl` 和 `thinking.jsonl`，`nanopi backfill-steps` 能导入旧数据。这是 M4–M6 的数据基础。
- **改动文件**：`src/agent/loop_/stream.rs`、`src/agent/loop_/iterate.rs`（usage 与 step 边界）、新建 step writer 和 `classify` 模块、`src/stats/tool_durations.rs`（v4 迁移、导入）、`main.rs`（`backfill-steps`）、归档打包 / 共享路径。
- **步骤**（8 步）：
  1. `Kind` 枚举和纯函数 `classify(tool, args)`（§2.4）。
  2. 按请求记录 usage（input / output / thinking / cache_read）。
  3. `stream.rs` 累积每个请求的 thinking 文本（64 KiB 上限），写 `thinking.jsonl`。
  4. step writer：从 timeline span 和 usage 组装 §2.3 的一行，晚一步落盘以回填 `next_retried`（D6）。
  5. `context` 特征的计算（`prev_kind`、`recent_error_class`、`steps_since_edit` 等）。
  6. `stats.db` v4：`AGENT_STEPS_V4`、迁移、worker 结束时批量导入。
  7. `backfill-steps` 子命令，含 `--from-timeline`。
  8. 打包和共享路径排除 `thinking.jsonl`。
- **测试**：T10 `classify` 覆盖 §2.4 每一行（含 `cargo build && cargo test` → check、`git diff --check` → check）；T11 并行 batch 记为一个 step，`tools` 取墙钟时间；T12 重试计入 `queue_retry_wait`；T13 `context` 不含本 step 的结果；T14 thinking 超过 64 KiB 截断，`chars` 记原长；T15 v3 → v4 迁移后旧表不变；T16 重复导入幂等；T17 坏行跳过并计数；T18 共享 / 导出的归档里不含 `thinking.jsonl`。
- **风险**：step 边界与 timeline 不一致——T11、T12；provider 不给 thinking token——字段允许 null；采集影响模型可见内容——方案 B 不碰 transcript（D4）。

### 7.5 M4：四个 tab

- **用户感受**：面板变成 `1 Live 2 Time 3 Steps 4 Brief`，每样信息只出现一次；能看到每一步的思考和耗时。
- **改动文件**：新建 `src/mode/agent_steps.rs`、`agent_panel.rs`（`Tab` 枚举、`switch_tab`）、`draw_panel` / `brief_lines` / `panel_lines` / `timeline_lines` / `model_calls` 所在模块（§3.8）、`keymap.rs`（数字键，仅 Panel 焦点分支）。
- **步骤**（7 步）：
  1. 新模块 `src/mode/agent_steps.rs`：读 `steps.jsonl` 加 timeline 加 transcript，按 stamp 缓存（§3.6）。
  2. `Tab` 枚举改为四个变体，tab 栏和数字键。
  3. Live tab：step 卡片、钉住当前 step、thinking 折叠 / Enter 展开。
  4. Time tab：总条、按 kind 占比、最慢 step、`d` 细节视图。
  5. Steps tab：表格和顶部汇总（`◆` 列先留空，M5 填）。
  6. Brief tab：任务、目标、plan 进度。
  7. 删除被取代的 dialog / model calls / detail 代码路径（§3.7）。
- **测试**：T20 没有 `steps.jsonl` 的旧归档各 tab 降级显示而不崩溃；T21 plan 只在 Brief 出现；T22 Enter 才读 `thinking.jsonl`；T23 `d` 在 Time 内往返；T24 刷新只在 stamp 变化时重读；T25 Panel 焦点下 1–4 切换 tab（依赖 M1）。
- **风险**：删除旧 tab 让习惯旧布局的用户困惑——在发布说明里列出对照；大归档渲染慢——读取放 blocking 池，只渲染可见行。

### 7.6 M5：分析与导出

> **已被取代（2026-12-15）**：由 [system-one.md](system-one.md) §7 的 S1-M0 到 S1-M4 取代，本期不再实施；原文作为历史记录保留。

- **用户感受**：Steps tab 出现 `◆` 和理由；`nanopi stats steps` / `/stats steps` 看到哪些步可以交给 system-one、能省多少；`/agents steps <id>` 打印可复制的 step 表；可以导出 systemone 训练 / 评估数据。
- **改动文件**：新建 `s1_candidate` 规则模块、`src/stats/tool_durations.rs`（`stats steps` 查询、`/stats` 解析）、`main.rs`（`stats steps`、`steps export`）、`submit.rs`（补全）、`commands/agents.rs`（`steps` 子命令）、`src/mode/agent_steps.rs`（Steps tab 的 `◆` 列）。
- **步骤**（6 步）：
  1. `s1_candidate()` 实现 R1–R7。
  2. `nanopi stats steps`（四块输出，`--json`）。
  3. `/stats steps`：接入 `tool_durations.rs:101` 的解析和 `submit.rs:435` 的补全。
  4. `nanopi steps export --jev [--run X]`：请求文件和 `labels.jsonl`。
  5. `/agents steps <id>`。
  6. Steps tab 填入 `◆` 列。
- **测试**：T30 R1–R7 各有命中和不命中的样例；T31 `dispatch`/`ask`/`edit`/`write`/`git` 永不命中；T32 导出的请求不含 thinking、`args_digest`、路径；T33 请求里不含标签，`labels.jsonl` 以 `id` 关联；T34 二元组条件概率在合成数据上与手算一致；T35 `/stats steps` 与 CLI 输出相同。
- **风险**：规则过宽导致估计虚高——显示的是上限，且有 `think_ms` 加权；脱敏漏项——T32 用含路径和 token 的合成数据断言。

### 7.7 M6：影子模式

> **已被取代（2026-12-15）**：影子模式改为对块级筛选做影子运行，见 [system-one.md](system-one.md) §4.6 与 §7.4 S1-M2；本期不再实施，原文作为历史记录保留。

- **用户感受**：开启后 Steps tab 出现 `≡` / `≠`，`nanopi stats steps --shadow` 显示一致率；不开启时无任何变化。
- **改动文件**：配置模块（`[systemone]` 段）、新建 systemone 客户端模块、step writer（`shadow` 字段）、`src/stats/tool_durations.rs`（`--shadow`）、`src/mode/agent_steps.rs`（`≡` / `≠`）。
- **步骤**（5 步）：
  1. `[systemone]` 配置和 `SYSTEMONE_TOKEN` 读取，缺任一项自动关闭。
  2. 异步请求（3 秒超时，失败丢弃），不阻塞主循环。
  3. 写 `shadow` 字段。
  4. `--shadow` 分桶统计。
  5. Steps tab 显示 `≡` / `≠`。
- **测试**：T40 未配置时不发请求；T41 systemone 超时不延迟 step；T42 `shadow.match` 计算正确；T43 分桶边界；T44 token 不出现在任何日志和落盘文件里。
- **风险**：后台请求的成本和网络依赖——默认关闭；systemone 不可用时噪声日志——失败只计数，不逐条报。

## 限制与决定（全文）

第 1–4 节的 D1–D20a 见各节（D17 已按用户决定改写，D20a 为新增），下面补充第 5–6 节的决定，并汇总全文最关键的几条。

| # | 决定 | 理由 |
|---|------|------|
| D21 | 新增 `JobManager::views()`，`list()` 基于它格式化 | TUI 需要结构化数据；两边字段不会走样 |
| D22 | 命令标签只存在 TUI 进程内存，redact 后截断约 60 字符；不写盘、不给模型、不给 worker | 守住第 51 行「timeline 不落命令文本」的约束，同时让用户认得出 job |
| D23 | 不加 `/jobs wait` | 指示器会提醒结束；阻塞输入框像卡住 |
| D24 | streaming 时只读的 `/jobs` 命令直接执行，`cancel` 需要确认 | 模型可能正在等这个 job |
| D25 | worker 的 job 只从 timeline 的 `Phase::Job` 读，TUI 不能单独取消 | 不跨进程访问 `JobManager`；取消 worker 会连带结束 |
| D26 | system-one 候选先用规则 R1–R7 离线判定 | 不产生模型调用，数据可复盘 |
| D27 | `--jev` 导出的 state 不含模型名、命令、路径、thinking；标签分文件 | 学「局面」而不是「模型」；避免答案泄漏和隐私外流 |
| D28 | 影子模式默认关闭，只记录不决策；切换开关另行设计 | 先拿到一致率证据再谈切换 |

全文关键决定汇总：切换键 F2，可在 /settings → Keybindings 改绑（D14）；打开面板时焦点给 Panel，不自动打开（D17）；多 agent 在一个面板内用 `[` / `]` 切换（D20a）；`close` → `close-panel`，旧名保留一个版本（D19）；命令标签仅存内存（D22）；thinking 原文存 `thinking.jsonl`，不进 transcript（D4）；并行 batch 记为一个 step（D1）。

已定（原待用户拍板的 5 条）：

1. **F2 是否可接受**：已定。默认 F2；`ActionId::FocusSwitch` 自动进入 /settings → Keybindings 与 `/hotkeys`，可改绑；首次打开面板时提示一次，键名按当前绑定显示（§4.4）。
2. **自动打开面板**：已定。不自动打开；已核实只有 `OpenAgentPanel` 一个入口，§4.8 与 D17 的自动打开分支已删除。
3. **`thinking.jsonl` 的保留期**：已定。跟随 agent 归档一起清理（`/agents clean --older`），不单独设保留期。
4. **M4 删除旧 tab**：已定。一次性替换，不保留切回旧布局的开关。
5. **影子模式的 systemone endpoint**：已定。用哪个部署到 M6 再定；在此之前默认关闭（与 D28 一致）。

## 8. 退出时的在途工作

### 8.1 现状

退出有 5 条路径，目前都不确认，直接杀掉在途工作：

| # | 入口 | 位置 | 现在的结果 |
|---|------|------|-----------|
| 1 | `/quit`、`/exit` | `commands/dispatch.rs`，`SlashCmd::Quit` | `KeyAction::Exit` |
| 2 | Ctrl+C，不在 streaming | `keymap.rs`，`TbAction::Cancel` | `KeyAction::Exit` |
| 3 | Ctrl+D，输入框为空 | `keymap.rs`，`TbAction::Exit` | `KeyAction::Exit` |
| 4 | SIGTERM / SIGHUP | `event_loop.rs`，`exit_signals.recv()` | 直接 return 143 / 129 |
| 5 | 以上 1–3 的汇合点 | `actions/handle.rs`，`KeyAction::Exit` | `should_exit = true` |

收尾在 `run_tui_mode`：`close_agent_panel`，`agent_registry::kill_all()`（杀进程组，标 Stopped），关闭 MCP，`fire_session_shutdown("quit")`。定时任务（`schedule.rs`）只在内存里，进程一退就丢；job 随 `JobManager` drop 被停。用户事先不知道，也事后查不到丢了什么。

### 8.2 确认框

在途工作 = registry 里状态不是 terminal 的 agent + 待执行的定时任务 + 未结束的 job。三者都为空时不弹框，行为与现在完全一致。

```
  退出 nanopi？还有未完成的工作：

  agent（2）
    a3  Curie            已运行 4m12s
    a4  Hopper           已运行 38s
  定时任务（2）
    #4  检查 CI 是否变绿 …   还有 12m
    #5  提醒我合并 …         还有 1h05m
  job（1）
    j-1a2b  cargo test    已运行 2m03s

  ▸ 保留运行并退出      agent 在后台继续跑（Q2）
    全部停止并退出      agent、定时任务、job 都会结束
    不退出              Esc
```

- 选项用枚举 `QuitChoice { Keep, Stop, Stay }` 表示，按 `MenuState<QuitChoice>` 绘制。Q1 只放 `Stop`、`Stay`，默认选中 `Stay`；Q2 在最前面插入 `Keep` 并设为默认。
- Esc = 不退出。弹窗打开时再按 Ctrl+C = 选「全部停止并退出」。
- 各类条目最多显示 3 条，其余折叠为「… 另有 N 个」。任务文字截断到约 30 字符。

### 8.3 各类工作在两种选择下的行为

| 工作 | 保留并退出（Q2） | 全部停止并退出 |
|------|------------------|----------------|
| agent | 从父进程剥离，继续跑；`quit_state{mode:"keep"}` 记录；恢复时重新接回 | 先 `mark_stop_source(all, "user")`，再 `kill_all()`；`quit_state{mode:"stop"}` |
| 定时任务 | 不能触发（只存内存、要经过本进程的模型回合）；记入 `quit_state.tasks`，恢复时重新排上（过期的标 `[late by Xm]`，见 8.8） | 丢弃；记入 `quit_state.tasks` |
| job | **仍然停止**：输出要经过 TUI，进程没了没人读；计入 `jobs_stopped` | 停止；计入 `jobs_stopped` |
| goal / loop | 沿用 `/background`（`hand_off_to_background`） | 随进程结束 |

### 8.4 信号

- SIGHUP（终端没了）按「保留」处理，由 Q2 实现；Q1 仍按旧行为（停止，返回 129），但写 `quit_state{mode:"stop"}`。
- SIGTERM 按「停止」处理，返回 143，同样写 `quit_state`。
- 信号路径不弹窗：终端可能已经不存在。

### 8.5 设置项

`settings.toml` 的 `on_quit_with_work`：`"ask"`（默认）| `"keep"` | `"stop"`。其他取值一律按 `ask`。`/settings` 里加一行，回车循环切换。`stop` 时不弹窗，直接走停止路径。Q1 中 `keep` 尚未实现，暂按 `ask` 处理（代码注释标明由 Q2 接上）。

### 8.6 `quit_state` 的 schema

session 文件里追加一行 `SessionEntry::QuitState`（`type = "quit_state"`），所有字段 `#[serde(default)]`，旧文件照常读取：

```json
{"type":"quit_state","timestamp":"2026-12-14T15:49:38+08:00","mode":"stop",
 "agents":[{"id":"a3","label":"Curie","dir":"/…/agents/a3","state":"running","pid":4242}],
 "tasks":[{"id":4,"text":"检查 CI 是否变绿","due_unix":1797239000}],
 "jobs_stopped":1}
```

写入时机：设置 `should_exit` 之前。它不进模型的 transcript，不参与 token 计数、compact、fork。

恢复会话（`nanopi --resume`、`/resume`、启动时恢复）读最后一条 `quit_state`；`mode` 为 `"stop"` 时，在滚动区显示一段黄色提示，列出停掉的 agent（附 brief 路径与 `/agents continue <id>`）和未触发的定时任务。提示只给用户看，不自动发给模型：用户可能已不想继续，自动注入会让模型擅自重启工作。

### 8.7 分期

- **Q1（本期）**：`KeyAction::RequestQuit`，汇总在途工作，确认框（停止 / 不退出），`on_quit_with_work`，停止路径与 `quit_state` 写入，恢复提示，测试。
- **Q2**：「保留运行并退出」，agent 从父进程剥离，恢复时重新接回，SIGHUP 按保留处理，`keep` 设置生效。
- **Q3（可选）**：后台 worker 触发定时任务，使「保留」下的定时任务也能执行。需要把任务落盘，并决定谁来发提示，另行设计。

### 8.8 实现说明：恢复时接回（Q2c）

- 入口：启动时恢复（`tui.rs` 的 `SessionChoice::Resume`）和 `/resume`（`actions/session.rs`），都在 `show_quit_resume_hint` 之后调用 `reattach::reattach_on_resume`。只处理最后一条 `quit_state` 为 `keep` 且其后没有新 message 的会话。
- 判定（`reattach::classify`，纯函数）：`report.md` 非空 → Finished；否则 pid（取自 `detached.json`，缺省用 `quit_state` 里的）存活 → Running，否则 Lost。Linux 上还要求 `/proc/<pid>/stat` 第 22 字段等于 `detached.json` 的 `proc_start`，防 pid 复用。**其他 Unix 只看 `pid_alive`**：pid 被复用时会被误判为仍在运行，直到那个进程退出后再按 Lost 处理。
- 重新注册：`AgentRegistry::reattach` 用 `p<N>` 作 id（N 取原来的 `a<N>`，冲突时顺延），不与新 run 的 `a1…` 冲突；`dir` 指向旧 run，`pid` 保留，状态 Running。`is_agent_id` / 排序都接受 `p<N>`。
- 等待：每个 Running 的 agent 起一个 tokio 任务，每 2 秒查一次 `report.md` 与进程；出现 report 后按 front matter 的 `state`、`cap_report` 截断，用 `push_report` 送达（与普通后台 agent 同格式，经 `take_reports` 进入 orchestrator），同时回写 brief 的 `state`。进程消失 5 秒仍无 report → Lost，滚动区提示。任务在会话切换（`end_goal_and_loop`）、再次 resume 和退出时取消。
- 不重复送达：送达或判为 Lost 后在 agent 目录写 `collected.json`（`session_id`、`collected_at`、`outcome`），之后的 resume 跳过；加上「quit_state 之后有 message 就不处理」的规则。
- 启动时的 `archive::mark_interrupted` 跳过 `detached.json` 里 pid 仍存活的 agent，否则新进程会先把保留的 agent 标成 interrupted。
- 定时任务：`Schedule::restore` 按 `due_unix - now` 换算 due，绕开工具入口的 60 秒下限，但仍遵守 `MAX_PENDING`，超出的只提示不恢复。已过期的立即到期，内容前加 `[late by Xm]`，触发消息仍是 `[Scheduled task #N, set … ago]`。
