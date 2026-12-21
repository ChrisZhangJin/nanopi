# 规则式 worker 模型路由与范围受限的 brief（System One 第一版）

状态：设计稿（未实现） · 基线：`origin/feat/system-one` 58250a2 · 范围：nanopi 派发 worker 时怎么选模型，以及 orchestrator 怎样把 brief 限制在用户要求的范围里

相关文档：`docs/design/smart-auto-routing.md`（打分式 Auto 与余额）、`docs/design/system-one.md`、`docs/design/system-one-laya.md`、`docs/design/system-one-research.md`、`docs/design/system-one-steps.md`。

## 1. 结论

System One 第一版是 nanopi 内部的**本地规则路由器**，不训练小模型，也不调用小模型。每次派发按以下顺序处理：

1. **入池基线**：只有能当 nanopi worker 的模型才进候选池（必须能调用工具、账户可用、在 profile/project pool 里）。
2. **任务相关硬门槛**：根据这个任务的实际需求（图片、上下文、输出长度、难度、余额、用户限定）筛掉不合格的候选。
3. **偏好标签**：任务标签由 orchestrator 在派发时给出，模型偏好标签由用户在 `/account` 面板里配置。在合格候选里标记哪些模型的偏好标签与任务标签匹配。匹配只影响优先级，不排除候选。
4. **近期数值排序**：只在合格候选之间按近期数据排序。只剩一个合格候选时直接选它，不再排序。

另外，orchestrator 从用户请求和安全边界推出**任务意图与副作用上限**，写进 brief，用来控制任务范围。它们不是硬门槛，也不能替代硬门槛。

## 2. 目标与非目标

目标：

- 选择结果可复现、可解释：每次路由都能说清楚“为什么排除了谁、为什么选了它”。
- 可靠性接近时选更快、更便宜的；可靠性差距明显时选更可靠的。
- 网关或账户的问题（限流、超时、余额）不算作模型能力弱。
- brief 只覆盖用户实际要求的事，副作用有明确上限。

非目标：

- **不在同一任务中途换模型。** 模型在派发时确定，之后由这次任务一直使用。现有的 provider 故障回退（`fallbacks`）仍按原机制处理，属于可用性回退，不是重新路由。
- **不单独调用一个模型来选模型**，也不训练路由模型。laya 读取器、LLM judge 等不在第一版的路由路径上。
- 不改变 orchestrator 不选模型的约定。dispatch 的 `model` 参数是用户或 orchestrator 的显式固定，仍然有效，见 §4。
- 第一版不新增单价表和金额估算；费用沿用目录里的相对分 `cost`（1–5）。

## 3. 现状依据（只列已核对的位置）

| 内容 | 位置 | 说明 |
|---|---|---|
| 模型静态元数据 | `src/models.rs:61` `ModelTags { tier, cost, speed, vision, tools, reasoning, max_output, tags }` | 都是 `Option`；`cost`/`speed` 是相对分，不是价格 |
| 难度上限 | `/account` Models 展开 Difficulty，空格或回车循环 Hard/Medium/Easy；默认 Hard。只接收不高于上限的任务，评分前过滤 | 旧 `[workers.max_difficulty]` 是额外上限，取两者较低值，不会放宽账号设置 |
| profile/project pool | `src/worker_routing.rs:605` `allows()` | `policy.allows_model` 与附加 `WorkersSection` 同时满足 |
| 工具与视觉检查 | `src/tool/agent/routing.rs:246` `BriefNeeds`，`:261` `check()` | 现在 `tools == Some(false)` 就拒绝，`None` 放行；视觉只在 brief 里有内联图片时检查 |
| 上下文 | `src/tool/agent/routing.rs:277` `context_warning()` | 估算 token 超过窗口 60% 时**只告警** |
| 账户阻断与余额耗尽 | `src/tool/agent/routing.rs` `worker_block()`（禁用模型、account gate、熔断、health 冷却、budget、`:315` 余额耗尽）；`src/provider/balance.rs:615` `exhausted_for_routing` | 已是硬排除 |
| 低余额压力 | `src/provider/balance.rs:628` `low_pressure()`，取值 [0,1] | 现为打分惩罚项 |
| 打分输入 | `src/worker_routing.rs:694` `CandidateInput { tier_prior, w_succ, w_fail, n, cost_score, mean_tokens, mean_ms, load, low_balance }` | |
| 打分 | `src/worker_routing.rs:768` `score_candidates`：`utility = p − λc·cost − λt·time − penalty`；Auto 用 Thompson 抽样加 `explore` | |
| 结果记录 | `src/stats/outcome.rs:70` `OutcomeRow { difficulty, state, checks_failed, stop_by, provider_fault, superseded_by, score, turns, tokens, duration_ms, … }`；`OutcomeAgg` 按 `(account, model, difficulty)` 做衰减加权 | 键里只有难度，没有任务标签 |
| 延迟 | `src/provider/latency.rs:36` `mean_complete_ms`、`:45` `mean_visible_ms` | 只有累计平均值，没有时间窗口 |

### 3.1 旧字段 `needs_tools` / `need_tools`

`system-one.md:197` 把 `needs_tools: true` 放进 systemone 选模型请求的 `scenario`；`system-one-laya.md:58`、`:262` 把 `needs_tools` 作为 laya 的分类轴，`policy.py` 会读它来定档。

本设计中：**工具调用不是每个任务单独配置的条件，而是 nanopi worker 的入池基线。**所有 nanopi worker 都要调用工具，所以 `needs_tools` 对 worker 路由永远为真，没有区分作用。`needs_tools` 和 `need_tools` **都不作为单独的路由输入，也不作为任务门槛**。如果外部接口（例如 laya 的问题轴）还带着这个字段，nanopi 路由器读到后直接忽略，不参与筛选和排序。

## 4. 入池基线

满足以下全部条件的模型才进入 worker 候选池。这一层和具体任务无关，可以在每次派发前计算一次并缓存。

| 条件 | 规则 | 依据 / 改动 |
|---|---|---|
| 工具调用 | `tools == Some(true)` 才入池。`Some(false)` 排除；**`None`（未知）也不入池** | 现有 `BriefNeeds::check` 在派发时才检查且 `None` 放行；改为入池时检查且未知不放行 |
| 可用账户 | 账户已配置、未禁用；`worker_block` 中与任务无关的部分（禁用模型、account gate、熔断、health 冷却）不阻断 | `routing.rs` `worker_block` |
| profile/project pool | `allows()` 为真 | `worker_routing.rs:605` |
| 用户固定模型 | 用户显式固定（dispatch 的 `model`、`/model` 选定、profile 的唯一 worker）时，候选池只有它 | 见下 |

**用户固定是唯一例外**：用户明确指定的模型即使元数据未知（例如 `tools == None`）也直接使用，只在理由里写明“能力未知，按用户固定使用”。如果元数据明确不支持（`Some(false)`），仍然报错，不静默改选别的模型。

元数据缺失的处理：在 `~/.nanopi/models.json` 或 profile 里补 `tools = true` 即可让模型入池。路由器不会因为“大概支持”就默认通过。

## 5. 任务相关硬门槛

对入池候选，按当前任务逐项检查。任一项不满足就排除，并记录排除原因。**必需能力未知时不假设通过**（用户显式固定除外，规则同 §4）。

| 门槛 | 触发条件 | 规则 |
|---|---|---|
| 视觉 | 任务带图片输入（内联图片、data URI、附件） | `vision == Some(true)` 才合格；`false` 或未知都排除 |
| 上下文与输出余量 | 总是检查 | 估算输入 token + 预留输出 ≤ 上下文窗口的 60%（与现有 `context_warning` 的比例一致）。现在只告警，改为硬门槛；窗口未知时，估算输入超过 32k 就排除（阈值待定，§13） |
| 最大输出 | brief 写明需要一次产出长文本（大文件、整篇文档）时 | `max_output ≥ 需要的输出`；需要长输出而 `max_output` 未知时排除 |
| 难度上限 | 总是检查 | `max_difficulty ≥ difficulty`；固定模型和回退也受限 |

空闲偏好：根据同一账号和模型最近一次有 token 用量的 worker 完成记录计算，跨难度，24 小时线性增加至最多 +0.25；正在运行或排队视为刚使用。缺失或不可读的统计库不加分，库可读但没有该模型历史则给最高分。时间是完成时间代理，零 token 的真实尝试无法与合成失败区分，故不计入。新 Routing 归档显示空闲时间及独立加分；旧归档仍可读。此分数不改变可靠性门槛或探索概率。
| 余额耗尽 | 总是检查 | `exhausted_for_routing` 为真时排除（已有）。低余额**不是**硬门槛，只进 §7 的数值 |
| 用户限定的供应商或账户 | 用户说“只用某账户/某供应商” | 不在限定范围里的候选排除 |
| 预算 | 已配置 `budget` | 剩余为 0 时排除（已有） |

筛选后如果没有合格候选，就报错并列出每个候选被排除的原因，不降级放行。

## 6. 偏好标签

设计文档**不预设标签列表**。标签分两侧：任务标签由 orchestrator 在派发时给出；模型偏好标签由用户在 `/account` 面板里配置。两侧共用同一份标签候选项。

### 6.1 任务标签（来自 orchestrator）

- 派发 agent 时，每个 goal 带一个短 `tag`，例如 `coding`、`sms-test`。
- orchestrator 的 prompt 里列出已有标签及使用次数；orchestrator **优先复用**已有标签，没有合适的才新建。
- nanopi 只做简单规整：转小写、去首尾空格、空格改为连字符。不做同义词归并。
- 标签写进 brief，并写进 `dispatch_outcomes`，用于按标签统计模型表现（§7.1、§11）。
- **一个 agent 有多个 goal 且标签不同时**，以第一个 goal 的标签为主；其余标签只在平局时参考。如果几个 goal 的标签差别大，应该拆成多个 agent 分别派发。

### 6.2 标签候选项

- nanopi 汇总出现过的标签，每个标签显示使用次数、最近使用时间和示例任务。这份列表同时用于 orchestrator 的 prompt（§6.1）和 `/account` 面板（§6.3）。
- 两个标签意思相同（例如 `docs` 与 `documentation`）时，nanopi **只提示**，由用户决定是否合并；不自动合并。

### 6.3 模型偏好标签（在 `/account` 面板配置）

- 用户在 `/account` 面板的模型详情里，从标签候选项中选择或添加标签，例如给 `office/anthropic/claude-opus-5-5` 加 `coding`。
- 由面板保存，用户一般不需要手改配置文件。底层存在模型元数据的 `ModelTags.tags` 里（写入 `~/.nanopi/models.json` 中对应 `账户/模型` 的条目）。

### 6.4 路由中的用法

- 标签**只影响优先级，不排除候选**。不匹配的候选仍然合格。
- 在 §5 硬门槛之后，偏好标签与任务标签匹配的模型排在前面。
- 例外：如果匹配的模型在同类任务（同标签）上近期**明显更差**（频繁超时或验收失败），就让给更可靠的候选，并在理由里写明（§10）。
- 没有任何合格候选带该标签时，照常按 §7 的数值排序。
- `low_latency` 之类描述任务需求的词**不当作模型标签**。用户在等结果这类需求作为 brief 里的任务需求处理，在 §7.2 中提高时间权重。

## 7. 近期数值排序

### 7.1 输入

| 数值 | 来源 | 现状 |
|---|---|---|
| 同类任务验收率与样本数 | `dispatch_outcomes` 的 `score` 衰减加权 → `OutcomeAgg { w_succ, w_fail, n }` | 已有，按 `(account, model, difficulty)`；任务标签（§6.1）写进 `dispatch_outcomes` 后，“同类”按标签统计（§11、§13） |
| 派发到验收时间 | `OutcomeRow.duration_ms`、`OutcomeAgg.avg_duration_ms` | 已有 |
| 首字节等待 | `latency.rs` `mean_visible_ms` | 已有，累计平均，没有时间窗口 |
| 输出速度 | 输出 token ÷（完成时间 − 首字节时间） | **没有**，需要新增，见 §11 |
| 超时与重试率 | `OutcomeRow.provider_fault`、`stop_by = watchdog`；路由的 `attempt` | 部分已有；单独的比率需新增 |
| 预计费用 | `cost_score × mean_tokens`（`score_candidates` 现有做法） | 已有，相对值，不是金额 |
| 返工 | `OutcomeRow.superseded_by`、`checks_failed` | 已有（`superseded_by` 的结果已乘 0.3） |
| 负载 | `CandidateInput.load` | 已有 |
| 低余额 | `low_pressure()` → `CandidateInput.low_balance` | 已有 |

### 7.2 排序规则

1. 计算每个候选的可靠性 `mean`（`score_candidates` 里的平滑后验均值）。
2. 取最高的 `mean`，记为 `best`。`mean ≥ best − 0.05` 的候选是“可靠性接近”的一组（阈值待定）。更低的候选排在这一组之后。
3. 偏好标签匹配的候选（§6.4）排在前面，即使它不在接近组里；只有它在同标签任务上近期明显更差（频繁超时或验收失败）时，才排到更可靠的候选之后，并在理由里写明。没有候选匹配标签时跳过这一步。
4. 在其余候选里，按“时间 + 费用 + 负载 + 低余额”的组合排：一般任务费用和时间同权重；任务需求是用户在等结果（brief 里的需求，不是模型标签）时提高时间权重；High Quality 偏好下这一步只用来打破平局。
5. 只剩一个合格候选时直接选它，不计算排序。

这实际上是对 `score_candidates` 的一次改写：先按可靠性分组，再在组内比较速度和费用，而不是把所有项线性相加。这样能避免一个明显更不可靠的模型因为便宜而胜出。用户配置的偏好标签是用户的显式意愿，所以优先于可靠性分组，但受“近期明显更差”这条例外约束。

### 7.3 网关问题不等于模型弱

- `provider_fault = true` 的结果不计入验收率（沿用 `smart-auto-routing.md` §5 的约定）；只计入超时/重试率，并按 `账户/模型` 记录。
- 同一模型在不同账户/网关上分开统计。一个网关慢，不会降低同一模型在其他账户上的评分。
- 用户主动停止（`stop_by = user`）不算失败。

### 7.4 分层回退

近期数据不足时，按以下顺序回退，每一层要求样本数达到 `n ≥ 5`（阈值待定）：

1. `(账户, 模型, 难度, 标签)`（`dispatch_outcomes` 记录任务标签后）
2. `(账户, 模型, 难度)`
3. `(模型, 难度)`，跨账户合并，只用于验收率，不用于延迟
4. `(账户, 模型)`，不分难度
5. 档位先验 `tier_prior` 与目录里的 `cost`/`speed` 分

理由里写明用了哪一层。

## 8. 任务意图与副作用上限

orchestrator 从用户请求和安全边界推出以下字段，写进 brief，用来**控制任务范围**。它们不参与 §5 的硬门槛，也不能替代硬门槛；路由器最多只用 `intent` 作为偏好标签的参考。

| 字段 | 取值 | 含义 |
|---|---|---|
| `intent` | `quick_test`、`find_examples`、`investigate`、`implement` | 用户要的是什么 |
| `side_effects` | `none`、`real_send`、`purchase`、`deploy` | 允许的最大外部影响；未写时按 `none` |
| `max_actions` | 整数 | 外部动作（真实发送、调用付费接口等）的最多次数 |
| `report` | `minimal`、`evidence`、`full` | 报告详细程度 |

### 8.1 来自远端 session `01a2461e` 的经验

那次用户只是要做一次快速测试，但 brief 里合进了额外的数据库查询、日志调查、覆盖统计和全面诊断。结果是任务时间变长、动作变多，用户要的那个测试结果反而不突出。

规则：

- `intent = quick_test` 时，brief 只保留：**测试本身**、**安全上限**、**必要的输出**。
- 不要合并额外的数据库/日志调查、覆盖统计或全面诊断，除非用户明确要求。如果 orchestrator 认为需要，就在汇报里建议，作为单独的后续任务，由用户决定。
- 安全约束可以写得详细（例如“只发一次”“只发到用户给的测试目标”“不重试真实发送”“失败就停止并报告”）；**目标不能因此膨胀**。
- `report = minimal` 时，汇报给出结果、退出码和一条关键证据即可。

### 8.2 副作用的约束

- `real_send`、`purchase`、`deploy` 必须来自用户的明确请求，orchestrator 不能自行升级。
- 超过 `max_actions` 时 worker 停止并报告，不自动重试。
- 副作用越大，**不放宽**任何硬门槛，也不因此换成更便宜的模型。

## 9. 决策流程与例子

```
候选 = 已发现的模型
  → 入池基线（§4）：tools==true、账户可用、pool 允许；用户固定则只留固定项
  → 任务硬门槛（§5）：视觉、上下文/输出余量、最大输出、难度、余额耗尽、用户限定、预算
  → 无合格：报错并列出排除原因
  → 只剩 1 个：直接选
  → 偏好标签标记（§6）：任务标签（orchestrator 给出）与模型偏好标签（/account 配置）匹配
  → 近期数值排序（§7）：标签匹配者在前（同标签近期明显更差时让出）→ 按可靠性分组 → 组内比较时间、费用、负载、低余额
  → 选第一个，写出理由
```

例子（数字为示意）：任务难度 medium，orchestrator 给的任务标签 `docs`，没有图片，预计输入 20k token。用户在 `/account` 里给模型 A 配了偏好标签 `docs`。

- 模型 X：`tools` 未知 → 入池基线排除。
- 模型 Y：上下文 32k，20k + 预留输出超过 60% → 硬门槛排除。
- 模型 A：验收率 0.90（n=12），匹配 `docs`，完成中位 4 分钟，费用 3。
- 模型 B：验收率 0.92（n=30），无匹配标签，完成中位 9 分钟，费用 5。

A 匹配标签，排在前面，选 A。即使 B 的验收率是 0.98，只要 A 在 `docs` 任务上近期没有频繁超时或验收失败，仍选 A。如果 A 最近的 `docs` 任务多次超时或验收失败，A 让给 B，理由里写明“A 匹配 docs，但近期同类任务明显更差”。如果没有模型带 `docs`，按可靠性分组和组内速度、费用照常排序。

## 10. 可解释的理由

每次路由写一行理由（存进 `route_reason`，并在 dispatch 卡片里显示），格式类似：

```
Rules: A — medium 验收 0.90 (n=12, 层=账户/模型/难度) · 匹配 docs · 中位 4m · cost 3
  vs B 0.92 (n=30, 接近; 更慢更贵) · 排除: X 工具能力未知, Y 上下文不足
```

要求：列出被排除的候选和原因、所选候选使用的数据层、与第二名的比较。用户固定时写 “pinned by user”。

## 11. 数据来源与需要补的数据

- 已有：`dispatch_outcomes`（`src/stats/outcome.rs`）、`model-latency.json`（`src/provider/latency.rs`）、`balance.json`（`src/provider/balance.rs`）、`ModelTags`/profile 元数据。
- 需补：
  - `dispatch_outcomes` 加 `tag`（orchestrator 给出的任务标签，§6.1）和 `intent` 列，才能按同类任务统计；标签候选项（§6.2）从这一列汇总次数、最近使用时间和示例任务。
  - 模型偏好标签由 `/account` 面板写入 `ModelTags.tags`（§6.3）。
  - 记录输出 token 和生成时间，才能算输出速度。
  - 延迟加时间窗口（例如最近 7 天中位数），替换现在的累计平均值。
  - 超时/重试率：按 `账户/模型` 统计 `attempt > 1` 与 `provider_fault` 的比例。

## 12. 验证

### 12.1 离线回放

- 用已有的 `dispatch_outcomes` 回放：对每条历史派发，用当时可得的数据重新跑规则，比较“规则会选的模型”和“实际选的模型”。
- 检查项：硬门槛有没有排除过后来成功的派发（误排除）；规则选择与实际选择不同时，实际结果的验收率；理由能否复现。
- 因为只有被选中模型的结果，回放只能做一致性和误排除的检查，不能直接证明规则选得更好。

### 12.2 实际上线验证

- 第一阶段：规则路由器以影子模式运行，只记录它会选什么和理由，不影响实际派发。
- 第二阶段：作为一个可选偏好（例如 `preference = "rules"`）给用户使用；对比同类任务的验收率、派发到验收时间、返工率和预计费用。
- 判断标准：验收率不低于现有 Auto；时间或费用至少一项改善；没有因为硬门槛导致的无候选报错（排除用户限定造成的情况）。

### 12.3 分期

1. 入池基线（工具未知不入池）+ 硬门槛（上下文改为硬性、视觉未知不放行）+ 理由。
2. 可靠性分组排序，替换线性打分；分层回退。
3. dispatch 的 goal 加 `tag`，orchestrator prompt 列出已有标签及次数；结果记录加标签和意图；标签候选项汇总；`/account` 面板支持给模型选择或添加偏好标签。
4. brief 模板加 `intent`/`side_effects`/`max_actions`/`report`，orchestrator 提示词加 §8.1 的范围规则。

## 13. 风险与待定项

- **工具元数据缺失**：很多发现的模型 `tools` 为 `None`，按本设计不会入池。上线前要补齐 `models.json`，或提供 profile 里一键声明的方式；否则候选池可能明显变小。
- **阈值**：可靠性接近的阈值（0.05）、回退层的最小样本数（5）、窗口未知时的上下文上限（32k）、输出预留量，都要靠回放确定。
- **标签漂移**：orchestrator 可能为同一类任务新建不同标签，使统计分散。缓解办法是在 prompt 里列出已有标签及次数并要求优先复用；意思相同的标签只提示，由用户决定合并（§6.2）。
- **偏好标签优先的代价**：标签匹配的模型优先于可靠性分组，用户配错标签时会选到较弱的模型；只有近期明显更差才让出。“明显更差”的判定（超时次数、验收失败率的阈值）要靠回放确定。
- **与 laya / systemone 的关系**：`system-one.md:197` 计划把 systemone 作为路由的输入信号。本设计第一版不调用它；如果之后接入，`needs_tools` 等字段仍按 §3.1 忽略。
- **同类任务样本少**：加了标签维度后每格样本更少，回退层会更常用到；需要观察。
- **意图字段的约束力**：`side_effects`/`max_actions` 目前只是 brief 中的文字约束，worker 是否遵守取决于模型；是否需要在工具层强制执行，待定。
