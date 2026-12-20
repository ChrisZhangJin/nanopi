# 试用问题记录（2026-12-17）

**状态索引：** #1–#12 全部已完成并验证（2026-12-18，未提交），#13–#15 已完成并验证（2026-12-19），证据与已知限制见各项状态行。早期试用反馈见 [0.19.1 TODO](docs/todo-0.19.1.md)（#1–#7 已完成）。

## 1. `/stats outcomes` 中三行「未知账户/未知模型」

状态：已完成并验证（2026-12-18，未提交）。证据：新派发记录实际 RouteRecord 身份；`/stats outcomes --unknown` 诊断视图；2026-12-17 已按用户确认备份并删除 740 条异常行（备份 /root/.nanopi/stats.db.pre-clean-20261217T180313-4786e8b7.bak）；重复统计输出未复现，仅加单次输出回归。

### 现象

`/stats outcomes` 截图中出现三行外观相同的「未知账户/未知模型」，用户无法区分它们分别代表什么。

### 已核实证据（只读 SQL 查询本地 `dispatch_outcomes`，未修改统计库）

- 账户为空、模型为 `(inherit)`、无难度：128 条，均带评分。
- 账户为空、模型为 `(inherit)`、难度 easy：62 条，均带评分。
- 账户与模型均为空、无难度：16 条，均带评分。
- 合计 206 条，与 [TODO #6](docs/todo-0.19.1.md#6-stats-outcomes-数据隔离与显示) 记录的「190 条空账户/`(inherit)` + 16 条账户模型均空」一致。

### 结论

- 这些行是历史记录中未保存身份，或只保存了继承占位 `(inherit)`，而不是解析后的实际账户/模型；不是某个真实账户名。
- 未证实为测试数据：它们与 fixture 记录处于同一时间段，但没有对上任何残留归档（见 todo #6「处理进展」）。
- 已被 `stats::outcome::routable_identity` 排除，不参与路由（`worker_routing::load_outcomes`/`load_tag_outcomes`）；数据仍保留，未删除。

### 原待查（已解决，见本节状态行）

- 写入来源：哪条代码路径在写 outcome 时只拿到空账户或 `(inherit)`，而不是实际解析出的身份（对照 todo #6「原待查」中占位或缺失模型一项）。
- 能否在写入时保存实际解析出的 `account/model`，让新记录不再出现占位身份；历史记录无法补全的部分如实保留。
- 显示：三行外观相同，需要说明各自含义（如区分「继承占位」与「身份缺失」，并显示难度），不能让用户误以为是重复输出或同一模型。

### 预期验收

- 新派发的 outcome 记录实际解析身份，不再写入空账户或 `(inherit)`；有测试覆盖。
- `/stats outcomes` 中三类未知行可相互区分，并标注不参与路由及原因。
- 不按名称（空值、`(inherit)`）批量清理或删除记录；如需清理，须先证实来源并单独确认。

## 2. 草稿未清空时 agent 报告被搁置

状态：已完成并验证（2026-12-18，未提交）。证据：有草稿时 agent 报告也即时投递，草稿/光标/附件/焦点不变；plugin 消息与 scheduled task 维持原策略。

### 现象

TUI 底部提示：`1 agent report(s) waiting · send or clear input to deliver`。用户误以为 agent 未完成；实际 agent 已完成，报告在等待投递。

### 已核实证据（代码阅读）

- `src/mode/tui/follow_up.rs::App::hold_unsolicited`：输入框非空，或最近按键在 `TYPING_QUIET` 内，即返回 true。
- `src/mode/tui/follow_up.rs::reports_waiting_hint` 生成上述提示；`unsolicited_waiting` 计数含 agent 报告槽、registry 待投递报告和 `plugin_send` 待投递消息。
- `src/mode/tui/event_loop.rs`：idle ticker 和 turn-end 都通过 `hold_unsolicited` 决定 `pick_follow_up_held` 的 `hold`；hold 时只取用户自己的来源，报告留在队列中不动。
- `src/mode/tui/tests.rs::draft_in_editor_holds_agent_report` 固定了这一行为：有草稿时报告不投递、保持排队。

### 结论

这是现有的防打断 gate（避免在用户输入时开启新轮次），不是 agent 未完成或报告丢失。问题在于 gate 把「报告展示/投递」和「主模型何时处理」绑在一起，迫使用户提交或清空草稿。

### 需求

- 报告到达即可投递到会话，无需用户提交或清空草稿。
- 投递时保留草稿文本、光标位置、附件（chip）和输入焦点，不改动编辑器内容。
- 区分展示与模型执行时机：主模型空闲或忙碌时，报告都在安全边界（如轮次结束、工具调用之间）被消费；不在用户输入中途强行抢占编辑器。
- 每条报告只投递一次，不重复展示、不重复交给模型。
- 不顺带更改 plugin 消息和 scheduled task 的现有投递策略；如共用 gate，需拆分后各自保持原行为。

### 预期验收

- 纯文本草稿：报告到达后被投递，草稿文本与光标不变。
- 带附件草稿：报告投递后附件 chip 与输入焦点保持不变。
- 多条报告：草稿期间到达的多条报告各投递一次，顺序保持，无重复、无遗漏。
- 主模型忙时到达的报告，在安全边界被消费一次。
- plugin 消息与 scheduled task 的行为与改动前一致，有测试覆盖。
- 替换或更新 `draft_in_editor_holds_agent_report` 以反映新行为。

## 3. 上下文压缩改成「同会话内追加摘要」并加可观测度量

状态：已完成并验证（2026-12-18，未提交）。证据：compact_now 先候选、原子 Checkpoint 提交后才切 live，失败不改；--continue 与实际换 orchestrator 触发资格检查（短会话零请求、版本去重、超窗 OverWindow 阻止）；`/stats compaction` 度量；同前缀追加 Provider::stream_prefix_append 已实现，但开启缓存时缓存标记移动会回退到独立摘要（已知限制）。

### 现象（对照现有实现）

- `src/agent/compact.rs::compact_with_pin`：把切分点之前的消息压缩成一条 `[Prior conversation summary]` 用户消息（`PRIOR_SUMMARY_PREFIX`），随后**重建整个消息数组**（`messages.clear()` 后 push 摘要 + tail）。摘要本身另起一次独立 LLM 请求（`summarize_via_provider`）。切分逻辑 `find_compact_boundary` 已保证不在 Tool 结果处起 cut，`is_valid_cut_point` 保留。
- 因此现状每次压缩：前缀全部失效 provider 缓存，消息数组被整体重建，压缩失败时构造摘要/占位符后的数组与原语境 inertia 不一致（LLM 失败会退化成纯截断占位符，但数组仍然被改写）。
- 没有任何成本/耗时/缓存命中的度量记录，压缩是否「划算」无法判断。

### 需求

- 优先在同一会话内压缩：维持 provider 实际请求的既有前缀不变——模型、工具定义与顺序、消息内容与顺序、缓存标记都不得改写；只在合法消息边界（User/Assistant，不含 Tool 结果）**追加**摘要指令，不触发前缀失效。
- 压缩成功后再原子切换检查点：切换前先落盘检查点原子（写临时文件后 rename），失败/中断可回滚到切换前状态，不留下半压缩的上下文。
- 失败保留原上下文：摘要请求失败、返回空或检查点提交失败时，保留原消息数组和原检查点，不以截断或占位符替代失败的压缩。
- 统一的 compact 资格检查：以下两种事件各在首次正常模型请求前，于合法消息边界（不在工具调用与结果之间）触发一次内部检查。触发检查不等于一定发出摘要请求。
  - 每次显式 `nanopi --continue` 成功恢复已有会话；
  - 当前会话的 orchestrator 实际换模（在新模型首次处理该会话前）。同模型重选、仅改配置但尚未对该会话生效、切换 worker 均不触发。
- 检查跳过条件：没有可压缩的合法历史；会话太短，或已压缩且自上次检查点以来未明显增长；预计收益不足。跳过时不发模型请求、不写检查点，只记录简洁的 outcome/reason。
- 窗口安全优先：目标模型窗口（恢复时的当前模型，或换模后的新模型）有超限风险时，即使收益规则本会跳过，也要优先评估安全压缩；不静默截断，也不发送已知超窗的请求。
- 去重：恢复与换模重叠时，同一会话版本至多一次检查和一次摘要尝试；压缩出现变更或失败时，均不覆盖原历史。
- 换模压缩优先用仍可用的旧模型，复用其原请求前缀；旧模型不可用时，走兼容的独立摘要请求路径，不假定缓存可跨模型复用。仅在摘要成功且检查点原子提交后才切换上下文；若保留或压缩后的上下文仍超过新模型窗口，告知用户并阻止该请求，不截断历史，也不发送已知超窗的请求。
- 对照现有 `src/agent/compact.rs` 的单独摘要请求路径做独立度量：压缩成本 + 后续续跑（turn 数、字符数）的总成本、每个 turn 耗时、缓存命中（provider usage 的 cache hit / miss）、关键约束（用户显式要求、被否方案、未解决问题）被摘要保留的比例。
- 度量仅记录，不改行为；阈值先从现有占位（`MAX_CONTEXT_CHARS`、`KEEP_RECENT_TOKENS`）出发，不引入新的硬编码常量。

### 预期验收

- 同一 provider + 同一会话，连续两轮请求的前缀字节级一致（除合法边界追加的摘要指令外）；有测试断言序列化前缀不变。
- 压缩失败的会话，压缩前后消息数组逐条相等；切分点仍不落在 Tool 结果上。
- `--continue` 资格检查：短会话恢复时跳过，模型请求为零、检查点未写入，并记录 outcome/reason；长会话恢复时在首次正常请求前恰好调用一次摘要；同一会话重复恢复、自上次检查点以来未明显增长时跳过，零请求。
- 带可压缩历史的会话实际更换 orchestrator 模型时，复用同一资格检查，且只触发一次检查，发生在合法消息边界、新模型首次处理前；同模型重选、未生效的配置修改、worker 切换均不触发。空会话和无可压缩历史的会话直接跳过。
- 收益规则判定为跳过、但目标窗口有超限风险时，仍会评估安全压缩，不静默截断，零已知超窗请求。恢复与换模重叠时，同一会话版本至多一次检查和摘要尝试；变更或失败后原历史保持不变。
- 旧模型可用时验证其请求前缀未变；不可用时验证走兼容摘要路径、不依赖跨模型缓存。摘要失败、为空或提交失败时，历史及检查点不变；仍能放入新模型窗口时可用保留的上下文继续，超窗时有明确提示且零已知超窗请求，不截断历史。
- 检查点切换失败可回滚：切换中途崩溃后重载，回到的状态与切换前一致，不出现摘要与 tail 重复或丢失。
- 度量表可输出：总成本（token 计费）、压缩耗时、续跑耗时、缓存命中率、关键约束保留计数；无度量数据的会话不报错。

## 4. 分离可更新的工作检查点与可检索的原始历史

状态：已完成并验证（2026-12-18，未提交）。证据：结构化 Checkpoint 内嵌会话 JSONL，原始历史按行号可检索，fork 重定位引用，旧 Compaction 兼容。

### 需求（优先于空闲压缩一节记录）

- 把压缩材料分成两类：
  - **工作检查点**（可更新）：当前目标、约束（用户显式要求与被否方案）、进度、接下来做什么、证据链接。压缩产出这类结构化的检查点条目，而不是自由文本流水账。
  - **原始历史**（可检索，不改写）：会话记录、工具结果、失败证据。保留在本地存储中供检索与回看，压缩不触碰其存储与可检索性。
- 压缩**只改变发送给模型的内容**：向 provider 请求中呈现的消息可以换成摘要，但本地原记录（原始历史）不删除、不截断、不改写；摘要不得替代或覆盖原始记录的可检索性。
- **不把摘要当事实**：摘要中的目标/约束/进度标记为「模型生成的历史摘要」，不是权威状态；引擎或用户须能从原始历史（含失败证据）回查，摘要与原始记录冲突时以原始记录为准。
- 现有 `compact.rs` 的摘要是一条自由文本 user 消息，无结构化字段；改进要落在这两个分离上，而不膨胀摘要文本。

### 预期验收

- 压缩后，原始消息记录（工具结果、失败证据）在本地存储中仍可按 id/序号检索，未被删除或截断；有测试断言历史存储条目数不因压缩减少。
- 检查点条目含目标、约束、进度、下一步、证据链接五要素的可解析结构（字段固定），可由摘要呼出而不写回原始历史。
- 摘要内容标记为摘要来源；抽查约束与原始记录一致时通过，冲突时以原始记录为准且不自动改写检查点（需人工确认）。
- 压缩前后，向 provider 发送的消息发生替换，本地存储条目数不变。

## 5. 空闲触发的主动压缩（本地元数据时间，非注入消息）

状态：已完成并验证（2026-12-18，未提交）。证据：`[experimental] idle_compact_after_secs` 默认关闭；三门槛；IdleCompactAttempt 条目跨重启去重；最后活动时间仅本地，启动/resume 恢复计时；用户输入优先。预算无余额来源时视为可用（已知限制）。

### 现象

现在压缩只由 `Context::estimate_chars()` 超过阈值触发；会话空闲（用户离开）期间不压缩，回到会话先面对一个已经超窗/昂贵的历史。

### 需求

- 会话记录的"最后活动时间"作为**本地元数据**保存，不默认把时间戳注入给模型的消息内容（不做"现在几点"之类的注入，避免污染上下文和 provider 缓存前缀）。
- 空闲主动压缩是**后续可配置实验**，默认关闭；只在同时满足以下条件时触发：
  - 会话达到体量或成本门槛（与压缩触发阈值同一套度量）；
  - 有可用预算（未超预算/钱包额度）；
  - 无进行中任务/turn（不在工具调用或模型推理中途）。
- 用户回到会话时**不阻塞、不覆盖**新输入：用户已发的新消息在空闲压缩完成前不会被压缩处理或丢弃；空闲压缩对用户可见的 turn 直接让步（用户消息优先），压缩结果只影响其后的历史。
- 同一压缩结果按检查点/版本**去重**：会话未变（版本号相同）不重复压缩，不重复发送摘要请求；版本去重覆盖保存的会话状态。
- 近期会话（体量/成本未达门槛）和小会话不做；**不假设通用缓存 TTL**（不同 provider 的 TTL 不同，度量作为事实记录，不做跨 provider 的 TTL 假设或优化）。

### 预期验收

- 时间戳不出现在任何发给 provider 的消息里；测试断言消息序列不含时间戳字段。
- 空闲压缩仅在满足三门槛时触发；任一不满足时不发起压缩请求（零网络调用可验证）。
- 用户新消息与空闲压缩并发时，新消息不阻塞、不丢失、不被改写；压缩完成后其仍在历史中原样存在。
- 未压缩会话恢复成本可度量：对比空闲压缩会话 vs 未压缩（回到时触发压缩）会话的恢复成本与耗时；记录未恢复（空闲压缩后用户再未回来）会话多出的摘要请求开销。
- 同一版本重复触发被去重；实验开关默认关闭时行为与现状（阈值触发）一致。


## 6. 标签路由让位规则的比较方案与候选对比表

状态：已完成并验证（2026-12-18，未提交）。证据：同标签逐对比较（双方≥3 可信样本，严格>15pp），无证据第三方不插队；route.json 结构化记录与 Brief 宽/窄屏对比表；旧归档不补造（已知限制）。

### 现象（对照现有实现）

- `src/worker_routing.rs::WorkerRouting::score_tagged`：用 `tag_clearly_worse` 判定标签匹配的偏好模型是否让位，条件是「该模型在任务标签上的平滑成功率至少 [`TAG_WORSE_MIN_SAMPLES`](3) 个样本，且低于「最佳非匹配候选」的常规可靠性估计值 [`TAG_WORSE_MARGIN`](15 个百分点) 以上」。
- 「最佳非匹配候选」目前取所有非匹配候选的常规估计最大值（`outcome_layer` 逐层回落到层级先验），不管该候选是否有标签以外的证据、样本是否达到最低门槛。
- 实际派发 a9（标签 `coding`）：让位的是 `glm/glm-5.3-flash`，其同标签估计为 `0.63 (n=4)`；最终由 Xing 入选。日志里的 Xing `0.65` 是先验，不是已知的让位比较值。旧规则比较的是最佳非匹配候选的常规估计；日志未记录实际对手及其分数，无法重建这次比较，也不能将 `0.65 − 0.63` 当成让位差值。

### 已核实证据（只读代码阅读，未改代码/配置/数据）

- 比较函数：`tag_clearly_worse(row, prior, best_other)`（`src/worker_routing.rs`）：`row.n < 3` 直接返回 `None`（不让位）；`rate = smoothed_success(w_succ, w_fail, prior)`；仅当 `best_other` 存在且 `rate < best_other - 0.15` 才返回 `Some(rate)`。
- 最佳非匹配候选的估计：`best_other` 是非匹配候选常规估计（`w_succ/w_fail` 按层级协议回落到 `tier_prior`，强度 `PRIOR_STRENGTH=4`）的 `max`，不检查其样本门槛，也不区分「有证据」与「仅先验」。
- 被比较两侧的口径不同：偏好模型用标签层估计（`TagOutcome`），对手用常规层估计；对手不必有同标签证据。
- 日志：`route_meta`（`src/tool/agent/routing.rs`）已结构化记录 `chosen`、`reason`、`candidates`（`route_candidates_json`：`id/p/utility/n/explored/close/layer`），但没有完整的逐对让位证据。`tag_note` 只在可能被截断的自由文本 `route_reason` 中，不应解析该文本来补齐对手或差值。

### 结论

- 旧规则只检查匹配方的样本门槛，且混用标签估计和常规估计。新规则改为同标签、同口径的逐对比较，不因一对候选发生让位而撤销全局的匹配优先。

### 建议规则（首版，数值为待验证默认）

1. 对称门槛：匹配方与非匹配对手，各自都须有当前任务同一标签下至少 3 条可信样本，双方采用同口径的标签层 `smoothed_success`。缺同标签数据、仅先验或样本不足的任一方均不参与让位比较。
2. 逐对越过：仅当对手的同标签估计减去匹配方的同标签估计严格大于 15 个百分点时，该对手才可越过该匹配方；恰等于阈值不让位。其他匹配方仍保有优先权，无达标证据的第三者不能借机插队。
3. 匹配优先与回退：有可用匹配时，常规估计在候选对比中仅作展示，不参与让位、门槛或差值计算。无可用匹配时，不做让位比较，正常回退到常规 Auto 排序。
4. 将每次让位的匹配方和对手 id、标签、双侧估计与样本量、差值和阈值结构化记录，独立于最终获选者。首版沿用 `TAG_WORSE_MIN_SAMPLES=3`、`TAG_WORSE_MARGIN=0.15` 作为待验证默认。

### 候选对比表（拟用 route_meta 为来源）

短决策摘要 + 候选表；以结构化 `route_meta` 为来源，不解析 `route_reason`。按需展开抽样、成本、速度、负载；区分均值与抽样、真实样本与先验，无数据显示 `—`。旧日志没有新增字段时保留旧显示；窄屏改为逐候选换行或折叠次要列，关键对比信息不截断。

下表为**假想示例**（标签 `coding`），不用于还原实际派发 a9：

| 模型 | 标签匹配 | 同标签估计与样本 | 常规估计与来源（仅展示） | 决策 |
| --- | --- | --- | --- | --- |
| A | 匹配 | `0.55 (n=5)` | — | 仅对 B 让位 |
| B | 不匹配 | `0.75 (n=6)` | — | 领先 20pp，越过 A |
| C | 不匹配 | — | `0.90（仅先验）` | 无同标签证据，不得越过 A |

### 预期验收（含明确标注假想的例子）

- 双侧样本门槛：任一方缺同标签行、仅有先验或可信样本 `n<3` 时，不让位；常规估计再高也不能补足证据。
- 严格差值（假想）：双方达标且匹配方同标签估计为 `0.55` 时，挑战方同标签估计为 `0.69` 或 `0.70`（领先 14pp 或恰好 15pp）均不越过；`0.75`（领先 20pp）才可逐对越过。各方常规估计的变化不影响该判定。
- 逐对优先（假想）：按表中数据，B 可越过 A，但 C 不得借机越过 A；若另有达标的匹配方且 B 对它未严格领先 15pp，则 B 也不得越过它。日志记录每一对实际让位的双方 id、标签、估计与样本量、差值和阈值，获选者单独展示。
- 无可用匹配时正常回退到常规排序（`score` 路径），不因标签层阻塞；仅缺同标签证据不等于匹配候选不可用。
- 旧日志无新字段时按旧逻辑显示，不报错或补造比较数据。以 a9 为实际兼容案例：Xing 的 `0.65` 标为先验，实际让位对手、分数及差值不作推断。新日志使用结构化对比表，窄屏以换行或缩列回退，不截断关键字段。

## 7. 手动 compact 后退出再进入（--continue）又触发一次 compact

状态：已完成并验证（2026-12-18，未提交）。证据：终端实测 `/compact` → 退出 → `--continue`，首条输入前在 `/stats compaction` 看到 `skipped (resume, below-size)`，发出首条消息后未再次触发检查。单测覆盖跨重启 `recent-compact` 去重，以及 `[compaction] auto_compact = false` 时仅保留接近窗口上限的安全压缩和手动 `/compact`。

### 现象

- 刚执行 `/compact` 然后退出，再用 `--continue` 进来又触发一次 compact。
- 用户要求：
  1. 已经 compact 过就不应再 compact，可记录最小间隔或最小新增对话轮数；
  2. 新增配置项 AutoCompact 控制该行为：开 = 按本轮定义的自动 compact（--continue/换模型资格检查、idle 等）；关 = 恢复原来的逻辑（仅原有的接近窗口上限的安全压缩）。

### 已核实代码事实

- `src/agent/loop_/compact_gate.rs` 的 `check()`：`checked_history` 是内存中的 fingerprint，进程重启后丢失。
- 去重仅靠 `find_compact_boundary(..., KEEP_RECENT_TOKENS)` 返回 `Some(1)` 且 `has_prior_summary` 时判 `no-growth`。
- 手动 compact 后保留的尾部若超过 `KEEP_RECENT_TOKENS`，边界会 >1，于是 resume 时再次总结（疑似根因，待复现确认）；另一可能是手动 compact 产出的摘要未被 `has_prior_summary` 识别。
- Idle 路径已有持久化 `SessionEntry::IdleCompactAttempt` 去重，resume 路径没有对应的持久化记录。

### 原建议方案（实际验证范围见状态行）

- 原建议：持久化上次 compact（任何来源：手动 / resume / 换模型 / idle）的时间与 history 版本；resume 时若之后新增用户轮数 < 最小轮数（原提议如 4）或距上次 compact 时间 < 最小间隔则跳过（超窗安全压缩除外）。
- 配置 `[compaction] auto_compact = true|false`：关闭时 --continue / 换模型 / idle 均不主动压缩，仅保留原安全阈值逻辑与手动 `/compact`。

### 预期验收

- `/compact` → 退出 → `--continue` 不再出现第二次压缩；`/stats compaction` 显示 skipped 及原因。
- `auto_compact = false` 时行为与改动前一致。
- 超窗安全压缩仍生效。
- 单元测试覆盖跨重启去重。

## 8. Personality：命令补全与 footer 文案

状态：已完成并验证（2026-12-18，未提交）
证据：`/personality e` + Tab 补全为 `/personality efficient`；footer 实测显示 `· efficient ·`，窄屏 `eff`/`caut` 由单元测试覆盖；全量 `cargo test --offline --all-targets` 退出 0（lib 2859 passed）。遗留：旧命令别名 `cau` 仍保留，与 footer 的 `caut` 不一致。关联：[TODO #7](docs/todo-0.19.1.md#7-personality)。

### 现象

- `/personality` 参数没有 Tab 自动补全。
- footer 显示 `p:efficient`，带 `p:` 前缀很奇怪。

### 改动前的代码事实

- footer 在 `src/mode/tui/draw/footer.rs` 约第 180 行：宽屏 `format!("p:{}", label)`，窄屏 `short_footer()`（`p:eff` 等）。
- 参数取值为 `efficient` | `cautious` | `off`。

### 已实施方案

- footer 宽屏显示 `efficient` / `cautious`，窄屏显示 `eff` / `caut`，均无 `p:` 前缀。
- `/personality ` 后 Tab 补全 `efficient`、`cautious`、`off`，与其他命令参数补全机制一致。

### 预期验收

- term-use 中 `/personality e` + Tab 补全为 `efficient`。
- footer 显示 `efficient`，无 `p:` 前缀。
- 未设置 personality 时 footer 不变。

## 9. Agent Panel：Brief 中的 tag 加颜色/背景色突出显示

状态：已完成并验证（2026-12-18，未提交）。证据：用本地假服务派发带 `coding` 标签的 worker，完成后打开 `/agents a1` 的 Brief；`term-use snapshot --attrs` 显示 `║     Tag:  ⟦coding⟧`，缩进与上一行 `Acceptance:` 对齐，标签值保留高亮。修正版 `agent_panel` 测试 32 项通过。

### 现象

- Agent Panel 的 Brief 页里 tag（如 `Tag: coding`）不醒目，用户希望用背景色或前景色标记。

### 改动前的代码事实

- brief.md 由 `src/agent/brief.rs` 约第 611 行为每个目标写出 `   Tag: <tag>` 行。
- Routing 区域在 `src/mode/agent_panel.rs` 约第 785-789 行输出 `  Task tag: <tag>`。
- Panel 行着色按 `src/mode/agent_detail.rs` 约第 542 行的 `LineKind`（Header / Section / Body / RouteRow / Dim / Error），以整行为单位，目前没有行内片段着色。

### 方案（实际验证范围见状态行）

- tag 值采用青底黑字的行内高亮；方案覆盖 Brief 正文的 `Tag:` 行和 Routing 的 `Task tag:` 行。
- 渲染层需支持行内 span（新增 `LineKind`，或在渲染时识别 `Tag:` 前缀）。
- 颜色需在深色/浅色终端都可读；窄屏换行时不破坏高亮。

### 预期验收

- term-use 截图中 tag 值带颜色/背景（若 term-use snapshot 不能显示颜色，则以单元测试断言 Span style 为准）。
- 不影响其他行。
- 未设置 tag 时显示无变化。

## 10. 「Unsent prompt saved」提示：看不出内容，也无法丢弃

状态：已完成并验证（2026-12-18，未提交）。证据：用本地慢速假服务实测，按 Esc 撤回后提示显示草稿前缀；清空编辑器并按 Alt+D 后提示消失且显示 `discarded`。空编辑器按 Alt+R 取回由单测覆盖。

### 现象

- 用户重启后发出「binary updated. 指导我再测试一下」，这条消息正好碰上 resume 压缩，在 Pending 区等待。
- 之后它被撤回，没有发出（会话 JSONL 中查不到这条消息）。
- 界面一直显示 `Unsent prompt saved · Alt+R in empty editor`。用户以为自己没输入过任何东西，感到困惑。提示要等用户在空输入框按 Alt+R 取回才会消失。

### 改动前的代码事实

- 提示文本在 `src/mode/tui/draw/menus.rs` 约第 126-128 行：`recovered_chats` 非空且 `pending_chat` 为空时显示。
- 保存发生在 `src/mode/tui/commands/dispatch.rs` 约第 163 行 `recover_pending_chat`：输入框非空或有浮层、表单打开时，把草稿 push 进 `app.recovered_chats`（`src/mode/tui.rs` 约第 1574 行的 `VecDeque<String>`）；否则直接恢复到输入框。
- 调用方：撤回（`dispatch.rs` 约第 143 行）、回合结束（`event_loop.rs` 约第 505 行）。
- 取回：`src/mode/tui/keymap.rs` 约第 930 行的 Alt+R，只在输入框为空时 `pop_back`。
- 没有丢弃入口，提示里也不显示内容。

### 方案（用户已确认）

- 提示显示消息开头几个字，例如 `Unsent prompt saved: "binary updated. 指导我…" · Alt+R restore · Alt+D discard`；多条时显示数量。
- 空编辑器按 Alt+D 丢弃，按 Alt+R 取回。
- 截断按显示宽度处理，中英文都不能错位。

### 预期验收

- term-use 实测：消息在压缩或撤回中被保存后，提示显示内容前缀；丢弃后提示消失；Alt+R 取回仍可用。
- 有单元测试覆盖截断和丢弃。

## 11. 路由读统计库失败被当成「无历史」（n=0 / prior）

状态：已完成并验证（2026-12-18，未提交）。证据：stats.db 写入端切 WAL（旧 DELETE 库可迁移），路由走独立只读连接不建表不切模式；BUSY/LOCKED 短退避重试最多 3 次，失败不缓存、成功才缓存；重试耗尽时路由按先验继续，route reason 以 `stats unavailable (<来源>); priors used` 开头，Brief 写 `route_stats: unavailable`，面板显示 stats unavailable 不再冒充 prior (n=0)；旧归档兼容。单测覆盖：并发写事务下读到已提交样本、错误码重试、空库/失败/缓存区分、失败不进缓存。聚焦测试与全量 `cargo test --offline --all-targets`（lib 2888 passed）退出 0。

### 现象

- Brief 面板 Routing 显示所有候选 `prior … (n=0)`，Tag mean 全为 —，但 stats.db 中实际有数据：glm-5.3-flash easy 16 条（coding 13），opus-5-5 easy coding 24、docs 14、无 tag 46。
- 近两天的 brief 中，同样配置有时是 `success 0.92 (n=84)`，有时整体回落成 prior，只有「全有」和「全无」两种。

### 已核实代码事实

- stats.db 是 rollback journal 模式（`pragma journal_mode` = delete）。
- 多个 nanopi 进程同时写这个库；观察到一个进程持有写锁，期间 stats.db-journal 存在。
- `src/worker_routing.rs` 的 `load_outcomes`（约第 1363 行）和 `load_tag_outcomes`（约第 1395 行）用 `Store::open_with_timeout(path, 200ms)`，失败时 `unwrap_or_default()` 吞掉错误、返回空表。
- `load_outcomes` 会把空结果缓存 60 秒。
- 连接在 `src/stats/tool_durations.rs:177` 的 `open_with_timeout` 中打开。

### 方案（用户已确认）

1. stats.db 改为 WAL。
2. 读失败不缓存，短退避重试，最多 3 次。
3. 仍失败时，路由说明和面板明确显示 `stats unavailable`，不冒充 prior (n=0)。
4. 加并发读写测试。

### 预期验收

- 持有写事务时路由仍能读到数据。
- 失败路径显示 `stats unavailable`。
- 失败不进缓存。
- 测试覆盖以上三点。

## 12. 路由打分改造：统一成功率、Economy 阈值、tag 加分、网络延迟惩罚、价格可见可改

状态：已完成并验证（2026-12-18，未提交）。证据：三模式统一 Regular estimate（层回退→档次先验，LAYER_MIN_SAMPLES=5）；删除 Tag mean、tag 让位、Qualified comparisons 及面板旧列；Economy 合格线 0.6（`QUALIFIED_MIN_SUCCESS`），合格按总分（成本每贵一倍 1 分封顶 3、速度每慢一倍 0.5 封顶、网络惩罚、负载/余额、tag+1），无合格者取最高成功率；Auto 仅 Thompson+explore，`[orchestrator] auto_strategy` 废弃提示一次（README 双语同步）；网络惩罚按账户/模型 1h headers_ms 中位数 vs 自身 7d（≥1.5×−0.5、≥2.5×−1、坏率>20%−0.5、封顶 1.5、1h<10 不罚）；`/account` 模型详情显示价格与来源并可修改/清除（ModelSettings 按账户覆盖，路由立即采用）；面板候选表 7 列（Candidate│Success│Est. cost│Latency 1h/7d│Penalty│Tag│Score），缺字段显示 —，旧归档兼容。单测覆盖各规则；term-use 实测 `cargo run`：`Finished dev … in 1m 03s`、TUI 正常、手动 compact 后 `--continue` 记录 `skipped (resume, below-size)`，两次退出 exited(0)。全量 `cargo test --offline --all-targets` 退出 0（lib 2888 passed，17 个目标全 ok）。

### 现象

- Economy 实际按「最高成功率 ±0.05 的领先组」选，而且偏好 tag 无条件排第一，不是「够格的里面选最便宜」。
- Tag mean 与 Regular estimate 两列并存，难理解；tag 会变动，tag 数据不可靠。
- office 账户网络变慢（12-17 14–18 时首字节 20–37s，平时约 5–10s；glm 约 2.3s），路由没有感知。
- 模型价格只在打分内部使用，界面上看不到，也不能改。

### 已核实代码事实

- `src/worker_routing.rs`：`score_candidates`（约第 1017 行）中的 `RELIABILITY_GROUP_MARGIN` 0.05、`weights`（Economy 成本权重 2）、`normalise` 按 min-max 缩放、偏好 tag 在排序中优先。
- `src/worker_routing.rs`：`score_tagged`（约第 500 行）中的 `tag_evidence` 与 `tag_clearly_worse`（`TAG_WORSE_MARGIN` 0.15、`TAG_WORSE_MIN_SAMPLES` 3）。
- `src/worker_routing.rs`：`outcome_layer`（约第 774 行，`LAYER_MIN_SAMPLES` 5）。
- 价格来源：`~/.nanopi/models.json` 的 `price_in`/`price_out`（美元/百万 tokens，`src/model_catalogue.rs`），没有任何显示入口。
- 延迟数据：stats.db 的 `model_responses` 表（at、model=账户/模型、ok、total_ms、headers_ms、retries）。
- `[orchestrator] auto_strategy`：`src/config.rs:264/1018/1163`；`auto_random`：`worker_routing.rs:90/261/415`、`tool/agent/routing.rs:870`、`agent/system_prompt.rs:431`；`README.md:589`、`README_zh.md:468`。
- 账户模型设置：`src/account.rs:154` 的 `ModelSettings`（含 tags）。

### 方案（用户已确认）

1. 成功率：三种模式都只用 Regular estimate（逐层回退：账户+模型+难度 → 模型+难度 → 账户+模型 → 档次默认值），删除 Tag mean、tag 让位和 Qualified comparisons。
2. 成本：按相对最便宜者的倍数计分，每贵一倍 1 分，封顶 3 分。速度同理，每慢一倍 0.5 分。
3. tag 加分：Economy 和 Auto 总分 +1；High Quality 只在领先组（成功率差 ≤0.05）内优先。
4. Economy：成功率 ≥0.6 为合格，不分难度。合格者按总分选，总分 = −成本 − 速度 − 网络惩罚 − 负载/余额 + tag。没有合格者时选成功率最高的。
5. Auto：只保留 Thompson 抽样；删除 random 和 `[orchestrator] auto_strategy`（旧配置只提示一次「已废弃并忽略」，不报错），同步改 README 和系统提示。
6. 网络惩罚，只看网络，不看模型思考时间。按账户/模型，把近 1 小时首字节中位数与它自身 7 天中位数比：
   - ≥1.5 倍扣 0.5，≥2.5 倍扣 1；
   - 近 1 小时重试或失败超过 20%，再扣 0.5；
   - 封顶 1.5；近 1 小时样本少于 10 个不罚。
7. 价格：`/account` 模型详情显示输入/输出单价及来源（内置 / models.json / 手动），可以手动修改或清除，按账户保存在 `ModelSettings`，立即生效。
8. 面板候选表的列：Candidate │ Success（含层与 n）│ Est. cost │ Latency 1h/7d │ Penalty │ Tag │ Score。

### 预期验收

- 单测覆盖 Economy 阈值选择、tag 加分、网络惩罚（office 变慢时降分、恢复后回到原分）、手动价格生效、auto_strategy 废弃提示。
- term-use 实测面板新列，以及 `/account` 改价格后路由立即变化。

## 13. /account 面板对带厂商前缀的模型 id 显示 Price: unknown（model_price_of 精确匹配落空）

状态：已完成并验证（2026-12-19，未提交）。根因：`model_price_of`（src/worker_routing.rs）对模型表做 `eq_ignore_ascii_case` 精确匹配，网关上报的带前缀 id（如 office 账户 `anthropic/claude-opus-5-5`）与表内裸 id（`claude-opus-5-5`，price 4.0/20.0）不匹配 → None → 面板 "unknown"。路由打分因另有 `m.tags` 回退（`models::lookup` 的厂商前缀模糊解析）不受影响。修复：`model_price_of` 改走 `models::lookup` 解析，保留 manual > ModelsJson > Builtin 来源语义；补带前缀 id 单测。

## 14. stats.db "database disk image is malformed"（POSIX 锁丢失后 WAL 被删）

状态：已完成并验证（2026-12-19）。根因：`Store::open_with_timeout` 每次打开都用 std `OpenOptions` 预创建文件；关闭该 fd 会释放本进程对同一文件持有的 SQLite POSIX advisory 锁（包括活跃 SQLite 连接的锁），另一进程随即认为自己是最后一个连接，checkpoint 并删除仍在使用的 `-wal`/`-shm`，孤立 WAL 读出 "database disk image is malformed"。修复：`precreate_private` 只在文件尚不存在时用 `create_new` 创建（此时不可能有连接，关闭 fd 安全），已存在则不再打开；0600 改按路径 `set_permissions`（不开 fd）。回归测试：`open_never_touches_an_existing_db_file`。

## 15. agent panel 路由 id 显示 `***`（tencent/deepseek-v4.1-flash-1214 被当成密钥）

状态：已完成并验证（2026-12-19）。根因：`redact` 的 `looks_secret` 把 32 字符以上的连续串都当作密钥，路由 id（如 `tencent/deepseek-v4.1-flash-1214` 去掉前缀后的长 id）也被掩码成 `***`，面板看不出实际路由。修复：`routing_lines` 的 `safe` 只做终端安全净化（不再套密钥脱敏），候选 id、层、任务 tag 全量显示；task/plan 文本仍走 `redact`（`brief_line`），密钥照常打码。测试：`routing_ids_render_in_full_and_task_secrets_stay_redacted`。
