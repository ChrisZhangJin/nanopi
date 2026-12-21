# 有依据的 Auto：智能选模型与账号余额（调研 + 设计）

状态：设计稿（未实现） · 范围：worker 模型路由（`[orchestrator] preference = "auto"`）与 profile 余额显示

---

## 1. 背景

profile 选 worker 模型时，偏好有三种（`src/config.rs:225` `enum WorkPreference { HighQuality, Fast, Auto }`）：

| 偏好 | 现在的行为 | 代码位置 |
| --- | --- | --- |
| High Quality | 按 `is_frontier` 排序，frontier 在前 | `src/worker_routing.rs` `rank_with_latency` 的 `HighQuality` 分支 |
| Fast | 按 `model-latency.json` 的平均完成耗时升序排；没有测量数据的排在最后 | 同上，`Fast` 分支 |
| Auto | 在能接这个难度的模型里**均匀随机**选一个 | `select()` 第 266 行 `ranked[(self.pick)(ranked.len())]`；实际派发走 `src/tool/agent.rs:2956` `select_profile_worker`，里面调用 `routing.shuffle(&mut candidates)` |

Auto 现在的问题：
1. 不看任何质量信号。一个经常被 stop 的模型和一个几乎每次都能完成的模型，被选中的概率一样。
2. 不看成本和余额。余额耗尽的账号只能等 `health.rs` 把它记成 Billing 冷却（600 s）后才被避开。
3. 说不清为什么。`preference_route()` 返回的理由是写死的字符串 `"Auto: random pick among eligible workers"`，写进 `brief.md` 的 `route_reason`。

用户的目标：Auto 根据静态指标、运行时指标和历史任务结果来选模型，并且能说明选它的理由；同时在 profile 里显示账号余额。

本地归档（`.nanopi/agents/*/a*/`）里的真实分布可以说明这个问题。共 36 次 worker 运行，下表按模型和难度统计 `report.md` 的 state：

| 模型 | 难度 | done | stopped | failed | limit_reached |
| --- | --- | --- | --- | --- | --- |
| claude-opus-5-5 | easy | 13 | 1 | 0 | 0 |
| claude-opus-5-5 | medium | 6 | 0 | 0 | 0（另有 1 次正在运行） |
| glm-5.3-flash | easy | 4 | 3 | 0 | 1 |
| mimo-v2.6-flash | easy | 4 | 0 | 0 | 0 |
| hy4-flash | easy | 1 | 0 | 1 | 0 |
| deepseek-v4.1-flash | easy | 0 | 0 | 1 | 0 |
| mimo-v2.6-pro | easy | 1 | 0 | 0 | 0 |

样本很少，但已经能看出差别（glm-5.3-flash 在 easy 档 8 次里有 4 次没完成）。可见需要贝叶斯平滑，也需要保留探索。

---

## 2. 调研

### 2.1 自动选模型的产品和开源项目

| 产品/项目 | 机制 | 可借鉴点 | 来源 |
| --- | --- | --- | --- |
| **OpenRouter Auto Router**（`openrouter/auto`） | 分 5 步：① 按 guardrail、能力、allowed/excluded 列表缩小模型池；② 一个快速决策模型一次调用给请求的 11 个方面打分（任务类型、难度、是否看重速度、是否需要视觉或代码库知识、是否值得用更大模型等）；③ 结合实时价格、缓存状态和 benchmark，在用户设定的 `cost_tier` 内同时选模型和 reasoning effort；④ 再走 provider 路由；⑤ 把会话里的信号（模型是否吃力、已缓存多少）带到下一轮。带 `X-OpenRouter-Metadata: enabled` 时会返回 `candidates`（含估算成本）和选择的 `reason`。支持 session 粘性。 | 先硬过滤再打分；用一个总档位（cost_tier）表达偏好；**输出候选列表和理由**；会话粘性，避免缓存失效 | https://openrouter.ai/docs/features/model-routing |
| **GitHub Copilot Auto** | 三档：Efficiency / Balance / Intelligence。"task optimization" 由两个系统组成：一个跟踪实时健康和可用性，一个评估任务复杂度。**只在缓存边界、或对话复杂度大幅漂移时才切换模型**，避免额外的缓存成本。用户策略和套餐会排除部分模型。 | 健康状态和复杂度分开处理；切换时考虑缓存；用一个档位表达偏好 | https://docs.github.com/en/copilot/concepts/auto-model-selection |
| **RouteLLM（LMSYS）** | 在强、弱两个模型之间二选一。路由器有 `mf`（矩阵分解，推荐）、`sw_ranking`（按与当前提示的相似度加权的 Elo）、`bert`、`causal_llm`，都用偏好数据训练。每个请求带一个 cost threshold，可以按「期望的强模型调用占比」校准阈值。 | **用目标占比校准阈值**：可以让用户说「最多 30% 的任务用 frontier」，而不是手调权重 | https://github.com/lm-sys/RouteLLM （README） |
| **LiteLLM Router** | `routing_strategy` 可选 simple-shuffle（默认、推荐，可加 weight/rpm/tpm 权重）、latency-based-routing（参数 `ttl` 是平均时间窗口，`lowest_latency_buffer` 让延迟在最优值一定比例内的部署都可被选，避免只压一个）、usage-based / least-busy、cost-based-routing。另有 Auto Routing（Beta）的 `complexity_router`，把 SIMPLE/MEDIUM/COMPLEX/REASONING 四档映射到不同模型，响应头带 `x-litellm-complexity-router-*`。 | **延迟 buffer** 的做法可以借来防止总选同一个模型；按难度分档映射和 nanopi 的 `max_difficulty` 思路一致 | https://docs.litellm.ai/docs/routing ， https://docs.litellm.ai/docs/proxy/auto_routing ， https://docs.litellm.ai/docs/proxy/response_headers |
| **Not Diamond** | 预训练路由器 + 用自己的评测数据训练自定义路由器（`/trainCustomRouter`）。tradeoff 可选 cost / latency / quality，用 Pareto 优化在质量相近时选更便宜或更快的。文档注明旧版 API 于 2026-12-16 停用。 | 「质量相近才比成本」的 Pareto 思路，对应下文的成本项对成功率做归一化 | https://docs.notdiamond.ai/docs/what-is-not-diamond ， https://docs.notdiamond.ai/llms.txt |
| **Claude Code** | 用模型别名（opus/sonnet/haiku）；`opusplan` 在 plan 阶段用 opus、执行阶段用 sonnet；子代理可以在定义里固定 `model`，否则继承主会话；fallback 链只在模型过载或不可用时切换，鉴权、计费、限流错误不触发切换。 | **按阶段选模型**（规划用强模型、执行用便宜模型），和 nanopi 的「orchestrator 用强模型、worker 由路由选」一致；fallback 只针对可用性问题 | https://code.claude.com/docs/en/model-config.md |
| **Aider architect/editor** | architect 模型提出方案，editor 模型把方案落实成具体的文件编辑；两次请求，更慢、更贵，但能让擅长推理、不擅长编辑的模型发挥长处。 | 按「能力维度」而不是按「好坏」区分模型，可以作为将来的 tag 匹配维度 | https://aider.chat/docs/usage/modes.html |
| **Windsurf → Devin Adaptive** | Windsurf 的模型文档现在跳转到 Devin。Adaptive 是 Cognition 的路由器：简单任务走快而便宜的模型，复杂任务走更强的模型，目的是省用量。 | 和 Copilot 类似，没有公开算法细节 | https://docs.devin.ai/desktop/adaptive |
| **Cursor Auto** | **未能核实**：文档地址跳转到其他站点，抓不到原文。 | — | — |
| **Martian** | **未能核实路由机制**：公开文档只有 Gateway 部分，路由细节需要登录查看。 | — | https://docs.withmartian.com/ |
| **Unify** | **未能核实**：官网已转型做「continual learning」，原来的路由文档已不存在。 | — | https://unify.ai |

共性结论：
- 所有产品都是**先硬过滤**（权限、能力、健康状态、预算），**再打分或预测**。
- 偏好用**一个档位**表达（cost_tier、Efficiency/Balance/Intelligence），不让用户直接调权重。
- 好的产品会**输出理由和候选列表**（OpenRouter metadata、LiteLLM 响应头）。
- 都要防止总选同一个模型（LiteLLM 的 buffer、shuffle 加权重）。

nanopi 和这些产品的区别：nanopi 有**任务级的结果数据**（report 状态、steps、验证、合并），这些产品只能看到单次请求。所以可以用真实成功率来学习，而不必依赖外部 benchmark。

### 2.2 余额/用量 API

见 §7.1 的表格。

---

## 3. 现有数据盘点

| 数据 | 位置 | 结构 / 符号 | 能支撑的指标 | 缺口 |
| --- | --- | --- | --- | --- |
| 静态元数据 | `src/models.rs` `ModelTags { tier, cost, speed, vision, tools, reasoning, max_output }`、`is_frontier()`、`tier_label()`；`src/model_catalogue.rs` `merge()`/`load()` 合并到 `~/.nanopi/models.json` | cost/speed 都是 1–5 的相对分（注释：*Relative scores are not prices*） | tier、cost、speed、context、tags | **没有单价**，无法估算金额 |
| 路由名单 | `src/worker_routing.rs` `WorkerModel { id, account, model, tags, context, max_difficulty }`；`/account` 每模型难度上限（默认 Hard，`effective_ceiling()`）；`[workers.tiers]`/`[workers.max_difficulty]`（只能收窄）由 `apply_profile_metadata` 应用 | — | 候选集、难度上限 | — |
| 难度 | `src/agent/difficulty.rs` `Difficulty::from_steps`：1–4 步 easy，5–8 步 medium，9 步及以上 hard | `DispatchPlan::difficulty()`（`src/agent/brief.rs:86`） | 按难度分档 | 只看步数，不看内容 |
| 完成延迟 | `src/provider/latency.rs` `Stats { complete_count, complete_total_ms, visible_count, visible_total_ms }`，`snapshot()` 合并大小写不同的同名 key，存在 `~/.nanopi/model-latency.json` | 键为 `账号/模型` | 平均完成耗时、平均可见首字耗时 | 只有累计值，**没有时间窗口和分位数**，旧数据永远不衰减 |
| 单次请求明细 | `src/stats/model_response.rs` 表 `model_responses(at, model, ok, total_ms, headers_ms, body_ms, retries, retry_wait_ms)`，存在 `~/.nanopi/stats.db`；保留 `RETENTION_DAYS=30` 天、`MAX_ROWS=50_000` 行 | `summarize()` → `ModelSummary` | 请求错误率、p50/p95、重试率，可按时间窗口计算 | 没有 token 数 |
| 健康冷却 | `src/provider/health.rs` `Snapshot { accounts, models }`，`Hold { reason, since, until, diag }`；`Reason` 有 Billing（600 s，账号级）、Auth、Connect、Network、ModelUnavailable、RateLimit、Server，存在 `~/.nanopi/model-health.json` | `block()` | 当前可用性（硬过滤） | 只有当前状态，没有历史计数 |
| 预算 | `src/config.rs:323` `BudgetSection { max_tokens_per_run, max_frontier_parallel, per_model_tokens }`；`src/agent_registry.rs:786` `record_worker_usage` 写入 `WorkerLedger.usage[(account,model)] = WorkerTokens { input, output, cache_read, cache_write }` | `remaining_tokens()` 在 `worker_block()`（`src/tool/agent.rs:2651`）里作为硬过滤 | 本次运行的 token 用量 | **只在内存中、只记本次运行**，没有跨运行的持久记录 |
| worker 归档 | `<项目>/.nanopi/agents/<run>/<aN>/brief.md` 的 front matter 有 `model, account, label, difficulty, route_source, route_reason, route_policy, route_eligible, route_completion_ms, worktree_outcome`（见 `RouteDiagnostics::insert`，`src/agent/brief.rs:482`）；`report.md` 的 front matter 有 `state, ended, turns, tokens`，正文有 `Completed x/y`；`steps/NN.md` 有 Summary/Files/Checks；`plan.json` 有 goals/steps；`worker-timings.json` 有 `{queue_ms, execution_ms}`；`timeline-summary.json` 有 wall/counts（requests、retries、failed_tries）；`events.jsonl` 有 attempt_start/retry_wait/provider_failure/auto_continue/resume；`cache-sample.json` 有 `{hits, input}` | `archive.rs:16` `TERMINAL_STATES = done/failed/stopped/limit_reached/interrupted` | 任务结果、turns、tokens、耗时、缓存命中、重试 | 分散在各项目目录里，**没有汇总索引**；没有记录是否被重派 |
| worktree 结果 | `src/worktree.rs:27` `WorktreeOutcome { Removed, Merged, Conflict, Pending, VerifyFailed, Error }`，由 `record_worktree_outcome` 写进 brief 的 `worktree_outcome` | — | 验证失败、合并冲突 | 只有开启 worktree 时才有 |
| watchdog | `src/watchdog/rules.rs` `Rule::{StreamSilence, HeadersSlow, ToolOverrun, RetryStorm, NoProgress, StepStalled, StepOverdue, StepsUnreported, …}`；`notifier.rs` `claim_marker` 在 run 目录写 `.watchdog-<rule>-<hash>-<kind>` 标记文件 | 标记里的 hash 是 dispatch 加 scope 的哈希，不能直接对应到 agent id | 卡住、超时信号 | 需要在结果记录里直接写入当时触发了哪些规则 |
| orchestrator 的模型表 | `src/agent/system_prompt.rs:347` `worker_roster()` 输出 `model | tier | cost score | speed score | context | tags`，并写明 "You do not choose worker models" | — | — | — |
| profile 编辑器 | `src/mode/profile_editor.rs` `PREFERENCES`（第 68 行）、`metrics()`（第 842 行，调用 `picker_metrics`）、`Row::Header { account, count }` | — | UI 展示的挂接点 | — |
| 账号 | `~/.nanopi/accounts.toml`（6 个账号：api_kind 有 4 个 openai、2 个 anthropic；厂商类型为自建 LiteLLM 网关、DeepSeek、智谱、小米 MiMo、腾讯 MaaS，另有 1 个未识别）；`src/account.rs:111` `Account` | — | 余额查询的目标 | 没有余额相关字段 |

---

## 4. 指标设计

所有指标的键都是 `账号/模型`，也就是 `WorkerModel::id`。有「×难度」标记的指标按 `(id, difficulty)` 分档。

### 4.1 指标表

| 类 | 指标 | 来源 | 计算 | 存储 | 过期/衰减 |
| --- | --- | --- | --- | --- | --- |
| 静态 | tier / is_frontier | `models::is_frontier`、`tags.tier`、`[workers.tiers]` | 直接取 | 目录 | 随目录更新 |
| 静态 | cost_score（1–5） | `tags.cost` | 缺省为 3 | 目录 | 同上 |
| 静态 | speed_score（1–5） | `tags.speed` | 只在没有实测时作为先验 | 目录 | 同上 |
| 静态 | context、tools/vision/reasoning | `WorkerModel.context`、tags | 硬过滤（`BriefNeeds::check`） | 目录 | 同上 |
| 静态 | max_difficulty | `/account` 难度上限（默认 Hard）与 `[workers.max_difficulty]` 取较低值 | 硬过滤 | 配置 | — |
| **新增**静态 | 单价 `price_in / price_out / price_cache_read`（每百万 token，带币种） | `models.json` 的新字段 `price`；或 LiteLLM 的 `model_prices_and_context_window.json`（`input_cost_per_token` 等）；或网关 `/model/info` | — | `~/.nanopi/models.json` | 手动或目录更新 |
| 运行时 | 完成延迟 `lat_ms` | `model_responses.total_ms`（新建视图：最近 7 天的 p50）；没有数据时回退到 `latency::Stats::mean_complete_ms` | p50 | stats.db | 7 天窗口 |
| 运行时 | 请求错误率 `err_rate` | `model_responses.ok` | 最近 24 h 的 `1 − ok/total`，至少 5 个样本才生效 | stats.db | 24 h 窗口 |
| 运行时 | 当前可用 | `health::Snapshot::block`、`registry.account_down`、`disabled_model` | 硬过滤（已经在 `worker_block` 里） | model-health.json | Hold.until |
| 运行时 | 缓存命中率 | `cache-sample.json` 的 `{hits,input}` | `hits/input`，按模型累计 | 新表 `dispatch_outcomes.cache_hits/cache_input` | 30 天半衰期 |
| 运行时 | 同一 run 内的负载 | `AgentRegistry` 里该模型正在运行的 worker 数，以及账号的 `max_concurrency` | — | 内存 | 实时 |
| 历史×难度 | **成功率** `p̂` | §5 | Beta 后验 | 新表 `dispatch_outcomes` | 30 天半衰期 |
| 历史×难度 | 平均 turns / tokens | `report.md` 的 `turns`、`tokens`，或 ledger | 衰减均值 | 同上 | 同上 |
| 历史×难度 | 任务耗时 `task_ms` | `worker-timings.json` 的 `execution_ms` | 衰减中位数 | 同上 | 同上 |
| 历史×难度 | **单任务成本** `task_cost` | tokens（区分 input/output/cache_read）× 单价；没有单价时用 tokens × cost_score 代替 | 衰减均值 | 同上 | 同上 |
| 历史×难度 | stop/超时比例 | state ∈ {stopped, limit_reached}，或触发过 watchdog 的 `StepOverdue/NoProgress/StepStalled` | 计数比例 | 同上 | 同上 |
| 余额 | `balance`、`balance_ratio`、`stale` | §7 | — | `~/.nanopi/balance.json` | API 结果 TTL 10 min，超过 1 h 标记为陈旧 |

### 4.2 归一化

在当前候选集内对每个数值做 min-max 归一化到 [0,1]，避免量纲不同：

- `c = norm(task_cost)`：没有单价时用 `norm(tokens_median × cost_score)`，再没有就用 `(cost_score−1)/4`。
- `t = norm(log(task_ms))`：没有历史时用 `norm(log(lat_ms))`，再没有就用 `(5−speed_score)/4`。

如果候选只有一个，归一化值取 0.5。

---

## 5. 成功率的定义和采集

### 5.1 单次 dispatch 的结果分数 r ∈ [0,1]

「完成就算成功」不够。worker 自己写 `done`，可能验证没过、合并冲突，或者被 orchestrator 打回重派。定义：

| 情况 | 判定依据 | r |
| --- | --- | --- |
| 完全成功 | `state=done` **且** 所有计划步骤都已提交（`Completed n/n`）**且** `worktree_outcome ∉ {verify_failed, conflict, error}` **且** 最后一步的 Checks 里没有非 0 退出码 **且** 24 h 内没有被重派（见 5.3） | 1.0 |
| 部分完成 | `done` 但步骤没全部提交；或 `limit_reached` 但已提交 k/n 步 | `0.5 × k/n` |
| 验证失败 / 冲突 | `worktree_outcome = verify_failed` 或 `conflict` | 0.2 |
| 失败 | `failed` 或 `limit_reached` 且 k=0；watchdog 记录了 `StepOverdue` 而且最后由 orchestrator 调用 `stop_agent` 停掉 | 0 |
| 被重派 | 后续 dispatch 声明了 `supersedes: aN`（见 5.3） | 原记录的 r 按上面的规则计算后再乘 0.3 |
| **不计入**样本 | 用户手动 stop（来自 `/agents stop` 或 Esc，而不是 orchestrator）；`interrupted`（父进程退出）；失败原因是账号级 provider 故障（`events.jsonl` 里 `provider_failure`，且 health Reason ∈ {Billing, Auth, Connect}） | — |

理由：账号级故障属于可用性问题，已经由 health 和余额处理，不应该算成模型能力差。用户主动停止和模型质量没有关系。

### 5.2 采集点（只追加，不扫描归档）

在 `src/tool/agent.rs` 里 `ensure_report(&dir, &id, state, …)` 之后、worktree 结束之后（大约第 3665–3690 行，这时 `state`、`worktree_outcome`、`timings` 都已经确定）调用新函数 `crate::stats::outcome::record(home, Outcome { … })`，写入 `~/.nanopi/stats.db` 的新表：

```sql
CREATE TABLE IF NOT EXISTS dispatch_outcomes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at INTEGER NOT NULL,              -- 结束时间 ms
  run TEXT NOT NULL, agent TEXT NOT NULL,   -- <run>/<aN>，用于 supersede 回写
  repo TEXT NOT NULL,               -- watchdog::baseline::repo_name(cwd)
  model TEXT NOT NULL,              -- 账号/模型
  difficulty TEXT NOT NULL, steps INTEGER NOT NULL, steps_done INTEGER NOT NULL,
  state TEXT NOT NULL, worktree TEXT, checks_failed INTEGER NOT NULL DEFAULT 0,
  stop_by TEXT,                     -- user | orchestrator | watchdog | NULL
  provider_fault INTEGER NOT NULL DEFAULT 0,
  watchdog TEXT,                    -- 逗号分隔的 Rule::label
  turns INTEGER, tokens_in INTEGER, tokens_out INTEGER, tokens_cache INTEGER,
  cache_hits INTEGER, cache_input INTEGER,
  exec_ms INTEGER, cost REAL,       -- 估算金额，没有单价时为 NULL
  route_source TEXT, route_reason TEXT,
  superseded_by TEXT,               -- 被重派时回写
  score REAL NOT NULL               -- 5.1 的 r；NULL 表示不计入
);
CREATE INDEX dispatch_outcomes_model ON dispatch_outcomes(model, difficulty, at);
```

保留策略和 `model_responses` 一样：180 天、最多 20 000 行（任务级数据量远小于请求级）。表结构和迁移写法参照 `src/stats/tool_durations.rs` 的 `Store::open` / `TOOL_DURATIONS_V1`。

`stop_by` 的来源：`src/tool/agent_ctl.rs` 的 stop 工具（orchestrator 调用）和 TUI 的 `/agents stop`（用户调用）分别写入不同的标记；watchdog 的规则名从 `AgentStatus` 和 `Finding` 里取，不依赖 `.watchdog-*` 标记文件，因为那些文件的 hash 无法对应回 agent。

**回填一次历史**：新增 `nanopi stats backfill-outcomes`（只读扫描 `<项目>/.nanopi/agents/*/a*/{brief,report}.md`、`steps/`、`worker-timings.json`、`cache-sample.json`），生成初始数据。分辨不出 `stop_by` 的 stopped 记录一律标为 NULL，也就是不计入样本。

### 5.3 打回 / 重派信号

现在 orchestrator 重派时没有结构化的关联。设计如下：
- 在 dispatch 的 `agent` 工具参数里加可选字段 `supersedes: ["aN", …]`，同时在系统提示 `src/agent/system_prompt.rs` 里写明「重做或修补之前 worker 的工作时填写 supersedes」。
- 收到后执行 `UPDATE dispatch_outcomes SET superseded_by=?, score=score*0.3 WHERE run=? AND agent=?`。
- 兜底的启发式（只在第二期之后考虑）：同一个 run 里，新 brief 的 label 和之前失败的 dispatch 相同或高度相似。这种推断误判风险高，默认关闭。

### 5.4 平滑：Beta 先验 + 时间衰减

对每个 `(model, difficulty)`：

```
S = Σ w_i · r_i,    F = Σ w_i · (1 − r_i),    w_i = 0.5^(age_i / 30d)
α0 = n0 · μ0,  β0 = n0 · (1 − μ0)          # n0 = 4
μ0 = 先验均值：frontier 0.85 / mid 0.70 / small 0.60 / 未知 0.65
     若该模型在「更难」的档已有数据，μ0 取 max(μ0, 更难档的后验均值)
     若在「更容易」的档已有数据，μ0 取 min(μ0, 更容易档的后验均值)
后验  Beta(α0 + S, β0 + F)，均值 p̂ = (α0+S)/(n0+S+F)
```

样本只有 2–3 个时，p̂ 主要由 tier 先验决定。样本到 20 个左右，基本由数据决定。半衰期 30 天，让模型版本更新、网关换后端之后的旧表现逐渐淡出。

---

## 6. 决策算法

### 6.1 四种方式对比

| 方式 | 优点 | 缺点 |
| --- | --- | --- |
| A. 加权打分（规则） | 完全可解释、确定性强、容易测试 | 没有探索：一个模型早期运气不好被压低后，再也得不到样本；权重需要手调 |
| B. 多臂老虎机（Thompson sampling） | 自动平衡探索和利用；冷启动时有先验支撑 | 单独使用时理由不直观（「抽样抽到的」）；目标只有成功率，不考虑成本 |
| C. 由 orchestrator 在 brief 里自己选 | 能看懂任务内容（比如「需要视觉」「只是改文案」）；不用写代码 | 不可复现；同一模型容易自己偏好自己；它看不到余额和实时健康状态；`worker_roster()` 现在明确说 "You do not choose worker models"，改这条会让提示更复杂；每次多花推理 token |
| **D. 混合（推荐）** | 硬过滤 + Thompson 抽样估计成功率 + 加权效用 + 理由模板；orchestrator 只能提示，不能决定 | 实现量比 A 大一些 |

### 6.2 推荐方案 D：流程

在 `select_profile_worker`（`src/tool/agent.rs:2956`）里，用 `routing.score_auto(...)` 代替 Auto 分支的 `routing.shuffle(&mut candidates)`：

```
1. 硬过滤（已有）：allows、max_difficulty ≥ d、BriefNeeds::check、worker_block（disabled、熔断、health、预算）
   + 新增：余额耗尽（§7.4）也在这里排除
2. 对每个候选 m：
   p̃_m ~ Beta(α_m, β_m)                      # Thompson 抽样；ε=5% 的概率改为用均匀分布 U(0,1) 抽，兜底探索
   c_m = norm(期望单任务成本)                  # §4.2
   t_m = norm(期望耗时)
   pen_m = 0.15·err_rate_24h + 0.10·load_m + 0.20·low_balance_m
   U_m = p̃_m − λc · c_m − λt · t_m − pen_m
3. 选 argmax U；剩下的按 U 降序作为 fallbacks（保持 select_profile_worker 现在返回 remaining 的语义）
4. 生成理由（§6.5），写入 RouteRecord.reason 和 RouteDiagnostics
```

`λc` 和 `λt` 由一个总档位 `auto_bias` 决定（借鉴 Copilot 和 OpenRouter 的做法），不让用户直接配权重：

| auto_bias | λc | λt | 含义 |
| --- | --- | --- | --- |
| `quality` | 0.05 | 0.05 | 几乎只看成功率 |
| `balanced`（默认） | 0.20 | 0.10 | 成功率相近时选更便宜、更快的 |
| `economy` | 0.40 | 0.10 | 成功率差距不到 0.4 就会选便宜的 |

成本项也可以写成 Not Diamond 的 Pareto 形式「每次成功的期望成本」`cost/p̃`。但 `p̃` 很小时这个值会爆炸，所以第一版用线性项，`cost/p̃` 只在理由里展示。

### 6.3 冷启动、探索、避免扎堆

- **冷启动**：没有样本时 p̂ 由 tier 先验决定，Thompson 抽样自然会把一部分流量分给未知模型。另外有 ε=5% 的均匀探索兜底。`/profile` 可以设 `auto_explore = 0` 关闭。
- **避免总选同一个**：`load_m` = 该模型在本 run 中正在运行的 worker 数 ÷ 账号 `max_concurrency`（没设时除以 4）；并行派发时每选中一个就更新一次。效果类似 LiteLLM 的 `lowest_latency_buffer`：差距不大时，负载会把流量分散开。
- **会话粘性**：重派、续跑（`resume`）时沿用原模型，这已经是现有行为，保持不变，借鉴 Copilot「只在缓存边界切换」的做法。
- **防止被单次失败锁死**：时间衰减加上 Thompson 抽样的方差，保证被压低的模型仍有机会被重新尝试。

### 6.4 预算和余额约束

- 硬约束：`worker_block` 已有的 `budget`；新增余额 ≤ 0，或余额 < `该模型的 task_cost × 2`（明显不够跑完一个任务）时排除。
- 软约束：余额低于 `low` 阈值时，`low_balance_m = 1 − balance/low`（取值范围 [0,1]），通过 pen 降权。
- `max_frontier_parallel` 保持现有逻辑（`src/tool/agent.rs:3351`）。

### 6.5 可解释性

`RouteRecord.reason` 从固定字符串改为一行由模板生成的文本（最长 200 个字符，`brief.rs` 已经有截断逻辑）。例如：

```
Auto(balanced): mimo-v2.6-flash — easy 成功 0.86 (n=9) · 约 ¥0.04/任务 · p50 6.1s · 胜过 glm-5.3-flash(0.58, n=8)、opus-5-5(0.93 但 ¥1.9)
```

- `RouteDiagnostics`（`src/agent/brief.rs:482`）新增 `route_success`、`route_samples`、`route_cost`、`route_explore`（这次是否属于 ε 探索）、`route_runner_up`，写进 brief 的 front matter，和现有的 `route_completion_ms` 一致。
- dispatch 结果的 metadata 里加 `route: {chosen, reason, candidates:[{id,p,cost,t,U}]}`，借鉴 OpenRouter 的 candidates，前 4 个候选。
- `src/mode/agent_panel.rs` 的 worker 行在模型名后面显示简短理由（比如 `· 0.86/¥0.04`）；展开后显示完整理由。
- `worker_roster()` 的 Auto 说明改为 "Auto picks by measured success rate per difficulty, cost and speed (shown per model below)"，表格多一列 `success e/m/h`，让 orchestrator 知道各模型的能力，从而更好地拆分任务。

### 6.6 orchestrator 的提示（不是决定权）

dispatch 参数里已有的 `model` 是一个**硬 pin**，保持现状。新增可选的 `model_hint: "quality" | "cheap"`：只在单次 dispatch 内把 `auto_bias` 临时调高或调低一档。它仍然受硬过滤约束，并且会写进理由。这样 orchestrator 能表达「这个任务要细心」，但不会绕过成功率、余额和健康状态的判断。

---

## 7. 余额

### 7.1 各供应商的官方 API

| 供应商 | 端点 | 鉴权 | 返回字段 | 结论 | 来源 |
| --- | --- | --- | --- | --- | --- |
| DeepSeek | `GET /user/balance`（与推理 API 同一个 base） | 推理用的 API key（Bearer） | `is_available`、`balance_infos[]{currency(CNY/USD), total_balance, granted_balance, topped_up_balance}`（字符串格式的金额） | **有，能直接用** | https://api-docs.deepseek.com/api/get-user-balance |
| Moonshot（Kimi） | `GET /v1/users/me/balance` | 推理 key（Bearer） | `data.available_balance`、`voucher_balance`、`cash_balance`（单位：元；cash 为负表示欠费） | **有** | https://platform.moonshot.cn/docs/api/balance |
| 硅基流动 | `GET /v1/user/info` | 推理 key（Bearer） | `data.balance`、`chargeBalance`、`totalBalance`（字符串），以及 `status` | **有** | https://docs.siliconflow.com/en/api-reference/userinfo/get-user-info |
| OpenRouter | `GET /api/v1/key`；`GET /api/v1/credits` | 前者用普通 key；后者需要 **management key**（普通 key 返回 403） | key：`limit`、`limit_remaining`、`limit_reset`、`usage`、`usage_daily/weekly/monthly`、`budgets[]{limit_usd,spend_usd,remaining_usd,reset_interval}`；credits：`total_credits`、`total_usage`（余额 = 两者之差） | **有** | https://openrouter.ai/docs/api-reference/limits ， https://openrouter.ai/docs/api-reference/get-credits |
| LiteLLM 网关（用户在用 1.110.0） | `GET /key/info`（不带参数时查 Authorization 里的 key）；`GET /user/info` | 虚拟 key 本身（查自己）；查别人需要 master key | `info.spend`（设了 budget_duration 时只算当前窗口）、`max_budget`、`budget_duration`、`budget_reset_at`、`model_max_budget`、`model_max_budget_usage`、`budget_limits_usage`、`soft_budget`；响应头 `x-litellm-response-cost`、`x-litellm-key-spend` | **有**；余额 = `max_budget − spend`。`max_budget` 为 null 时只能显示已花费。**注意**：这是网关虚拟 key 的预算，不是上游 Anthropic 账号的余额 | https://docs.litellm.ai/docs/proxy/virtual_keys ；源码 `litellm/proxy/management_endpoints/key_management_endpoints.py` `info_key_fn`；https://docs.litellm.ai/docs/proxy/response_headers |
| 腾讯云 | `POST https://billing.tencentcloudapi.com`，`X-TC-Action: DescribeAccountBalance`，Version 2018-07-09 | **TC3-HMAC-SHA256 签名，需要 SecretId/SecretKey**（云账号的 CAM 凭证，不是 MaaS 推理 key） | `RealBalance`、`CashAccountBalance`、`PresentAccountBalance`、`FreezeAmount`、`OweAmount`、`CreditBalance`（**单位：分**） | 有，但要额外配置云 API 凭证，而且查的是整个云账号的余额 | https://cloud.tencent.com/document/api/555/20253 |
| 腾讯混元 / MaaS 推理 key | — | — | — | **未找到**用推理 key 查余额的公开接口（未能核实） | — |
| 智谱 BigModel | — | — | — | **未找到**公开的余额 API（已查文档索引 https://docs.bigmodel.cn/llms.txt ，只有控制台「财务」页面）；未能核实 | https://docs.bigmodel.cn/cn/api/introduction |
| 小米 MiMo | — | — | — | 开放平台文档是单页应用，抓不到内容；常见路径如 `/v1/user/balance` 返回 404；**未能核实**，按「没有」处理 | https://platform.xiaomimimo.com/docs |
| OpenAI | `GET /v1/organization/costs`（还有 `/organization/usage/completions`） | **Admin API key** | `amount{value,currency}`、`line_item`、`project_id`，按天分桶 | 只有**花费**，没有余额 | openai-openapi `openapi.yaml`（https://github.com/openai/openai-openapi ） |
| Anthropic | `GET /v1/organizations/analytics/cost_report`、`usage_report`（SDK 标为 beta） | **Admin key** | 按时间分桶的花费 | 只有**花费**，没有余额；官方文档页在当前网络下因地区限制打不开，字段细节未能核实 | anthropic-sdk-python `api.md` |

### 7.2 配置

在 `accounts.toml` 的每个账号下加可选子表（`src/account.rs` `Account` 新增 `balance: Option<BalanceConfig>`）：

```toml
[accounts.<id>.balance]
provider = "deepseek"   # deepseek | moonshot | siliconflow | openrouter | litellm | tencentcloud | manual | none
# provider 未写时按 base_url 的域名推断：deepseek / moonshot / siliconflow / openrouter；
# 自建网关要显式写 litellm（不做探测，避免对未知主机发管理请求）
currency = "CNY"
low = 20                # 低于这个值时降权、标黄
initial = 200           # manual：充值时填一次
monthly_budget = 500    # manual 或 litellm 没有 max_budget 时用；每月 1 日重置
# tencentcloud 专用：secret_id_env = "TENCENTCLOUD_SECRET_ID", secret_key_env = "..."（只写环境变量名，不写明文）
```

### 7.3 获取和缓存

新模块 `src/provider/balance.rs`：

- `trait BalanceSource { fn fetch(&self, ep:&ResolvedEndpoint) -> Result<Balance> }`，每个 provider 一个实现。HTTP 复用现有的 reqwest 客户端，超时 3 s，**只用账号已有的 key**（tencentcloud 除外，见上）。
- `Balance { amount: Option<f64>, spent: Option<f64>, limit: Option<f64>, currency, source: Api|Estimate|Manual, at, reset_at }`。
- 缓存在 `~/.nanopi/balance.json`，按账号存，写法参照 `latency.rs`（sidecar 锁 + 原子替换）。TTL 10 分钟；超过 1 小时显示为「陈旧」，并且**不再参与硬排除**，只降权。
- 刷新时机：打开 profile 编辑器时；dispatch 前缓存已过期时异步刷新（这次 dispatch 先用旧值，不阻塞）；`/profile balance refresh` 手动刷新。
- 被动信号：`health.rs` 收到 `Reason::Billing` 时直接把该账号余额置为 0（来源标为 provider error）。LiteLLM 响应头 `x-litellm-key-spend` 由 provider 适配器顺手记录（免费，不用额外请求）。

### 7.4 没有 API 时的估算

适用于智谱、MiMo、混元，以及没有设 `max_budget` 的 LiteLLM：

```
spent(period) = Σ_dispatch (tokens_in·price_in + tokens_out·price_out + tokens_cache·price_cache_read) / 1e6
balance ≈ initial − spent(自 initial 设置以来)     或    monthly_budget − spent(本月)
```

- token 来自 `dispatch_outcomes`（worker）加上 orchestrator 自己的用量。后者需要在主循环 usage 事件里补记到一个新表 `usage_daily(day, model, in, out, cache)`；**worker 的 ledger 现在只在内存里**（`WorkerLedger`），所以第一期就需要把它落盘。
- 单价按优先级取：`models.json` 的 `price` 字段（用户可以覆盖）→ LiteLLM 价格表（`model_prices_and_context_window.json`，其中有 `input_cost_per_token`、`output_cost_per_token`、`cache_read_input_token_cost`）→ 都没有时只显示 token 数，不显示金额。
- 估算值在界面上统一加 `≈`，并注明「估算，自 YYYY-MM-DD」。用户在控制台看到实际余额后，可以在 profile 里重新填写 `initial`，相当于校准一次。

### 7.5 在 profile 里展示

`src/mode/profile_editor.rs`：
- `Row::Header { account, count }` 的渲染（第 957 行附近）在账号名右侧加余额片段：
  `deepseek (3)   ¥104.20 · 10 分钟前` ／ `zhipu (2)   ≈¥61 剩余（估算）` ／ `gateway (5)   $12.40 / $50 本月` ／ `mimo (2)   余额未知 · 按 b 填写`。
  低于 `low` 显示黄色，≤0 显示红色，陈旧数据显示灰色。
- 首页 Summary 区新增一行「余额」，列出所有账号；按 `b` 打开一个小表单，可以编辑 `provider/initial/monthly_budget/low`，保存时写回 accounts.toml（走现有的备份和写入流程，就是生成 `.bak` 的那套）。
- `metrics()`（第 842 行）给每个模型行追加 `· 成功 0.86 (n=9)` 和 `· ¥0.04/任务`，让用户在挑选 pool 时看到和 Auto 相同的依据。
- `/model` 的 picker 和 `/stats model-response`（`StatsCmd::ModelResponse`）加同样的两列（`picker_metrics` 可以复用）。

---

## 8. UI / 配置

**改造现有 Auto，不新增模式。** 理由：用户对 Auto 的期望就是「替我选」，随机只是还没实现的占位；多一个模式会让 profile 选择更复杂。保留回退开关：

```toml
[orchestrator]
preference = "auto"
auto_strategy = "scored"   # scored（新的默认）| random（旧行为）
auto_bias = "balanced"     # quality | balanced | economy
auto_explore = 0.05        # 0 表示关闭 ε 探索（Thompson 抽样仍保留）
```

`src/config.rs` 的 `OrchestratorSection` 新增这三个字段，都是 `Option`，缺省值按上面。`config.rs` 里有一组被移除配置的 deserializer（`removed_routing` 等），说明配置有严格校验，新增字段要遵守同样的规则。

profile 编辑器：`PREFERENCES`（第 68 行）里 Auto 的说明改为 `"picks by measured success, cost and speed; explains each pick"`。在 Preference 区选中 Auto 后，下面多一行 `Bias: ◀ balanced ▶`，用左右键切换。High Quality 和 Fast 不变。另外 Fast 和 High Quality 也可以用新数据把成功率很低的模型（p̂ < 0.3 且 n ≥ 5）**排到最后**，但这一点属于待决问题（§11）。

---

## 9. 分期计划

| 期 | 交付内容（可单独上线） | 主要改动文件 | 新增持久化 |
| --- | --- | --- | --- |
| **P1 结果采集和查看** | 记录 `dispatch_outcomes`；`supersedes` 参数；`stop_by` 标记；`nanopi stats backfill-outcomes`；`/stats outcomes`（`src/stats/tool_durations.rs` `StatsCmd` 新增 `Outcomes` 变体）按模型和难度显示 p̂、n、turns、tokens、耗时；worker ledger 落盘。**路由不变** | `src/tool/agent.rs`（ensure_report 之后调用 record；解析 supersedes）、`src/tool/agent_ctl.rs`（stop_by）、新建 `src/stats/outcome.rs`、`src/stats/tool_durations.rs`（第 218 行起的建表事务中加入新表，以及 `StatsCmd::Outcomes`）、`src/agent_registry.rs`（`record_worker_usage` 同时写 usage_daily）、`src/agent/system_prompt.rs`（说明 supersedes）、`src/main.rs`（子命令） | stats.db 的表 `dispatch_outcomes`、`usage_daily` |
| **P2 有依据的 Auto** | `score_auto`（Beta 后验、Thompson 抽样、ε 探索、效用、负载惩罚）；理由模板；RouteDiagnostics 新字段；dispatch metadata 里的 candidates；agent 面板显示理由；`auto_strategy/auto_bias/auto_explore` 配置；`worker_roster` 加 success 列 | `src/worker_routing.rs`（新增 `score_auto`、改 `preference_route`/`select`，`pick` 测试钩子扩展成可注入的 RNG）、`src/tool/agent.rs` `select_profile_worker`、`src/agent/brief.rs` `RouteDiagnostics`、`src/agent/system_prompt.rs` `worker_roster`、`src/mode/agent_panel.rs`、`src/config.rs`、`src/mode/profile_editor.rs`（PREFERENCES、Bias） | 不新增（读 P1 的表）；可选：内存中缓存 60 s 的聚合结果 |
| **P3 余额** | `src/provider/balance.rs`（deepseek/moonshot/siliconflow/openrouter/litellm 五个实现 + manual 估算）；balance.json 缓存；Billing 错误时余额清零；profile 显示余额和编辑表单；接入 `worker_block` 硬排除和 pen 降权 | 新建 `src/provider/balance.rs`、`src/account.rs`（BalanceConfig）、`src/provider/health.rs`（Billing 钩子）、`src/mode/profile_editor.rs`、`src/tool/agent.rs` `worker_block`、`src/worker_routing.rs` | `~/.nanopi/balance.json`；accounts.toml 新增 `[accounts.X.balance]` |
| **P4 价格和成本** | `models.json` 加 `price` 字段；导入 LiteLLM 价格表（离线 JSON，用户手动更新）；LiteLLM 响应头记录 cost；`task_cost` 改用金额；理由中显示「¥/任务」 | `src/models.rs`（`ModelTags` 加 price 或单独的表）、`src/model_catalogue.rs`（merge 合并 price）、provider 的 openai/anthropic 适配器（读响应头） | models.json 新字段 |
| **P5（可选）** | 腾讯云 TC3 签名查余额；把成功率较低的模型排到最后这一规则推广到 Fast/HQ；按任务类型（标签：研究、编码、测试）细分成功率 | `src/provider/balance.rs`、`src/worker_routing.rs` | `dispatch_outcomes.kind` 列 |

P1 先做，原因：没有成功率数据，P2 只能依赖先验，和按 tier 排序差别不大。P1 上线后，数据会立即开始积累，回填历史后马上就有几十条样本可用。

---

## 10. 风险

| 风险 | 说明 | 缓解 |
| --- | --- | --- |
| 成功率有偏 | worker 自己写 `done`；easy 任务多，hard 任务少；frontier 模型常被分配更难的任务 | 按难度分档统计；纳入验证和合并结果、supersede 信号；先验跨档约束（§5.4）；把 `route_source=override/agent_file` 的样本单独标记（它们不是 Auto 选出来的，但仍然是有效样本） |
| 混杂因素 | 失败可能是任务本身太难或 brief 写得差，并不是模型的问题 | 时间衰减和 Thompson 方差能容忍一定噪声；`/stats outcomes` 可以下钻到具体的 run，供人工判断 |
| 样本太少 | 个人使用时每周只有几十个 dispatch | 先验强度 n0=4 比较保守；理由里显示 n，让用户知道判断依据有多少 |
| 反馈循环 | 被压低的模型拿不到样本 | Thompson 抽样 + ε 探索 + 30 天衰减 |
| 余额 API 变动或被限流 | 中国厂商的接口可能不稳定 | 3 s 超时，失败后沿用缓存；陈旧数据不参与硬排除 |
| 安全 | 余额查询会把 key 发到另一个端点；腾讯云需要额外的高权限凭证 | 只请求和推理相同的 host；tencentcloud 默认关闭，凭证只通过环境变量名引用；LiteLLM 不用 master key（只查自己的 `/key/info`） |
| 网关余额有误导 | LiteLLM 显示的是虚拟 key 的预算，不是上游 Anthropic 账号的余额 | UI 标注「网关预算」 |
| 价格过时 | 静态价格表会过期 | 标注价格来源和日期；理由中的金额加 `≈` |
| 不可复现 | Thompson 是随机的 | 抽样值、是否属于探索、候选分数都写进 brief 的 front matter；测试里注入固定的 RNG（沿用现有的 `pick` 钩子思路） |
| 迁移 | stats.db 新增表 | `CREATE TABLE IF NOT EXISTS`，失败时退回随机（fail open），和 `latency.rs`「坏文件不阻塞请求」的原则一致 |

---

## 11. 待用户决定的问题

1. **成功率口径**：验证失败、合并冲突记 0.2 分、被重派后乘 0.3，可以接受吗？是否需要「严格模式」，只把 done 且验证通过的记为 1，其他全部记 0？
2. **默认 bias**：默认用 `balanced` 还是 `quality`？用户现在的 profile 是 High Quality，切换到 Auto 时默认更看重质量还是成本？
3. **探索比例**：ε 设为 5% 可以吗？在付费模型上，探索意味着有时会故意选一个预期较差的模型。
4. **是否把成功率推广到 Fast 和 High Quality**：对 p̂ < 0.3 且 n ≥ 5 的模型自动排到最后，还是保持这两个模式的纯粹性？
5. **orchestrator 的提示权**：是否接受新增 `model_hint`（quality/cheap）？还是继续坚持「orchestrator 完全不参与选模型」？
6. **`supersedes`**：是否要求 orchestrator 在重派时必须填写？这会改动系统提示和 dispatch schema。
7. **余额的 provider 推断**：自建网关是否允许自动识别为 litellm（例如访问 `/key/info`）？还是必须显式配置？设计默认是必须显式配置。
8. **腾讯云**：是否值得为查余额额外配置一组云 API 凭证？还是对混元直接用「手填初始额度 + 估算」？
9. **智谱、MiMo**：确认是否真的没有余额接口（可以在控制台的网络请求里看看，但那属于非公开接口，设计上不打算用）。不用的话，就采用 manual 估算方案。
10. **币种**：不同账号分别是 CNY 和 USD，profile 里是各自显示原币种，还是按固定汇率折算成一种？
11. **回填**：历史里无法区分是谁 stop 的记录（本地有 4 条），按设计不计入；是否同意？

---

## 12. 已定决策（v0.19.0）

1. 偏好仍是三类：
   - **Auto**：即设计里的 balanced，按成功率、成本、速度综合打分；
   - **High Quality**：以模型性能和能力（tier、成功率）为主；
   - **Economy**：以经济实惠为主，取代 Fast。旧配置里的 `fast` 视为 `economy`。
   - 不再单独设 `auto_bias`，偏好本身就是档位。
2. 成功率采用 §5.1 的分数规则（不用严格模式）。Auto 保留 5% 探索，可配置关闭。orchestrator 重派时填写 `supersedes`。
3. 余额：
   - 有官方接口的厂商调接口：DeepSeek、Moonshot、硅基流动、OpenRouter，以及 LiteLLM 的 `/key/info`。
   - 没有接口的按**用量累计**：累加本周期的 token 和请求数，可配置限额和周期。不需要单价，不做金额估算。
   - 自建网关必须在配置里写明 provider；货币按原币种显示；腾讯云签名接口本版本不做。
4. 本版本号为 0.19.0，是下个大版本的基线。价格表（P4）和按任务类型细分（P5）不在本版本。
