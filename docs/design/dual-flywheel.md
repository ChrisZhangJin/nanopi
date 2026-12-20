# dual-flywheel：执行与验证双飞轮设计

**状态：设计稿（已按只读评审修订，未试点）。** 日期：2026-12-17。相关：[system-one.md](system-one.md)（快慢双系统，上下文筛选）、[../agents.md](../agents.md)（print JSON 子 agent 与 worktree）。

目录：1. 背景与边界　2. 方案比较与取舍　3. 架构、角色与隔离域　4. 交接协议与提交点　5. 状态机与失败分支　6. 可信执行与证据　7. 轮次示例　8. 分阶段实现与门槛　9. 评估设计与停止条件　10. 风险与未决问题

## 1. 背景与边界

1. 参考材料：Talkbot 的 `rsa-talkbot-flywheels.md`（执行飞轮 + 验证飞轮的分工），以及 arXiv:2611.18856 的 CRSI/SIM 思路——**改 harness 而非改权重**，并把**失败尝试也写进记忆**供后续轮次检索。
2. 论文报告的提升属于他们的任务和 harness，**不等于 nanopi 的收益**；本文的任何收益结论只能来自 §9 的正式评估，P0 试点不产出收益结论。
3. 本次聚焦「执行侧做出候选、验证侧独立判定」这一闭环。**非目标**：模型路由优化（见 smart-auto-routing.md）、权重训练或微调、跨机器调度、自动合并与发布。
4. 现有可用部件：`nanopi -p --output json` 子 agent、worktree、jobs、dispatch 的 `plan.json`/step 账本。`src/mcp/ipc.rs` 是父子进程间的 Unix socket MCP 代理，语义是「子请求父代调 MCP」，与对等飞轮间的交接不同，**不直接复用**。

## 2. 方案比较与取舍

| 维度 | A：单个 nanopi，内含两个协调角色 | B：两个独立 nanopi（推荐） |
|------|------|------|
| 独立性 | 同一进程、同一上下文/预算，验证易被执行侧叙述污染 | 各自 orchestrator、`NANOPI_HOME`、记忆、预算，验证侧只看产物与证据 |
| 故障域 | 一处崩溃两侧同停 | 一侧崩溃另一侧按权威记录恢复 |
| 实现量 | 小，复用现有 orchestrator | 需交接目录、schema 与提交点（§4），但无网络协议 |
| 可迁移 | 角色绑死在进程内 | 契约（目录 + schema）可换承载：将来换队列/服务时不改语义 |
| 风险 | 「自己出题自己判卷」 | 双倍启动与 token 开销；隔离若只靠约定则独立性是假的（§3.2） |

结论：选 **B**，**本机双实例、按需启动**（无常驻守护进程），用**本地结构化交接目录**通信，不设计网络协议。统一 UI 只读两侧状态，**不等于合并进单进程**。A 保留为退路：若 §9 的正式评估显示 B 的协调开销吞掉收益，再回到 A。

## 3. 架构、角色与隔离域

### 3.1 角色

- **验证飞轮（V）**：**进化提案的入口在验证侧，提案先于候选**。V 澄清需求、独立编写并**冻结验收**（夹具、基线、判定规则、留出用例），再委托可信 runner（§6）在冻结验收上对比候选与基线，给出 verdict。
- **执行飞轮（E）**：只接收已冻结验收的公开部分，派 agent 在自己的工作区实现，产出**带哈希的候选**，写入失败尝试记忆。
- **可信 runner**：不属于任一飞轮的 agent，不被候选进程控制；捕获真实退出码并产出可核验证据摘要（§6）。
- **人**：产品取舍、P0 中逐步推进（§8）、复核 pass、通过独立入口做**人工采纳**。默认不合并、不发布。
- 反馈（verdict、失败原因）只进入**下一轮**的提案与记忆，**不改当轮已冻结的验收**。

### 3.2 隔离域

1. **两侧各用独立 `NANOPI_HOME` 与独立工作区**（E 的 repo worktree、V 的验收工作区各自一个，互不嵌套）。会话、记忆、`attempts.jsonl`、agent 日志都落在各自 home 内。
2. **子 agent 必须实际验证同样隔离**，不能假设。当前 `child_env` 保留 `NANOPI_*` 变量，子 agent 预期继承父进程的 `NANOPI_HOME`；P0 每侧首次派子 agent 时，人核对子 agent 的会话与记忆文件确实落在本侧 home、且对方 home 下无新增文件，结果记入试点笔记。核对失败即按弱隔离处理。
3. **共享交接目录只放公开契约**：提案、验收的公开部分（公开夹具与命令）、**留出用例的摘要**（数量、`holdout_sha256`，不含内容）、候选、verdict 与证据摘要、权威转换记录。留出用例原文只存在 V 侧与 runner 可读的位置。
4. **访问限制由执行边界保证**：E 不能读 V 的 home、留出用例、V 的会话与记忆，必须由 OS 层边界实现（不同 UID、只读/不挂载的容器或 bwrap 命名空间）。同 UID 下的路径约定、目录名或提示词里的「不要读」都**不算隔离**。
5. **弱隔离**：凡两侧同 UID 且无命名空间/容器边界，`round.json` 的视图与权威转换中都标 `isolation: weak`。弱隔离轮次**只验证流程，不计入任何成效统计**，且不运行不可信候选（§6.4）。

所有权表（谁写、谁只读；「写」均指经 §4.3 提交点）：

| 产物 | 写者 | 读者 | 备注 |
|------|------|------|------|
| `proposal.json` | 人 / V | V、E | 提案原文与澄清记录 |
| `acceptance/public/` | V | E、runner、人 | 冻结后计入 `acceptance_sha256` |
| 留出用例（V 侧私有） | V | runner、人 | 共享目录只有 `holdout_summary.json` |
| `candidates/<h>/` | E | V、runner、人 | 内容寻址，`h = candidate_sha256` |
| `evidence/<h>/` | runner | V、人 | 候选进程与 E 均不可写 |
| `verdicts/<h>.json` | V（基于 runner 摘要） | E、人 | 绑定基线/候选/验收/证据（§6.3） |
| 采纳决定 | 人，经独立入口 | E、V | agent 写的 `decision.json` 一律不认（§6.5） |
| `memory/attempts.jsonl` | E、V 各写本侧 home | 本侧下一轮 | 含失败尝试与证据哈希 |

## 4. 交接协议与提交点

### 4.1 目录布局（拟议）

```
<handoff_root>/<round_id>/          # 两侧都可读的共享目录，仅公开契约
  transitions/<seq>.json            # 权威记录：不可变转换，独占创建
  round.json                        # 派生视图，可随时重建
  events.jsonl                      # 派生视图，可随时重建
  proposal.json
  acceptance/public/manifest.json, fixtures/..., baseline.json
  acceptance/holdout_summary.json   # 只有数量与哈希
  candidates/<candidate_sha256>/manifest.json, patch.diff
  evidence/<candidate_sha256>/summary.json, ...   # runner 写，候选不可写
  verdicts/<candidate_sha256>.json
<human_decision_root>/<round_id>.json   # 人工采纳记录，agent 执行边界外（§6.5）
```

### 4.2 关键字段

- `transitions/<seq>.json`：`seq`、`prev_seq`、`from`、`to`、`actor`（E/V/runner/human）、`artifact`（如候选哈希、verdict 哈希）、`kind`（`advance` / `rerun`，rerun 须带 `reason`）、`isolation`、`at`。
- 验收 `manifest.json`：`fixtures[]`（路径 + sha256）、`baseline_commit`、`commands[]`（每条带 `timeout_secs`、期望退出码）、`build_scripts[]`（被冻结的构建/测试脚本及哈希）、`pass_rule`、`holdout_sha256`、`frozen_at`。
- 候选 `manifest.json`：`candidate_sha256`（patch 内容哈希）、`base_commit`、`acceptance_sha256`、`attempt`、`agent_ids[]`、`claims`（自述，仅供参考）。
- `verdicts/<h>.json`：`verdict`（pass / fail / inconclusive）、`reasons[]`、`baseline_commit`、`candidate_sha256`、`acceptance_sha256`、`evidence_sha256`（runner 摘要哈希）、`runner_version`、`human_review`（P0 的 pass 必填）。

### 4.3 唯一提交点

1. **权威记录只有 `transitions/`**。一次状态转换在且仅在 `transitions/<seq>.json` 被**独占创建**（写 tmp、fsync，再用 `link`/`O_EXCL` 落到最终名；已存在即失败）时生效。转换文件一经创建不再修改。
2. 推进前在 `<round_id>/.lock`（`flock`）下做 compare-and-commit：读最大 `seq`，确认 `to` 的前置状态与所有权合法，再创建 `seq+1`。拿不到锁或 `seq` 已被占用，则放弃本次写入并重读。锁只防并发，正确性由独占创建保证。
3. 产物（候选目录、证据、verdict）**先于**引用它的转换落盘：先写 `.tmp-<随机>` 目录、fsync、`rename` 成最终名，再提交转换。没有转换引用的产物不算交付。
4. **`round.json` 与 `events.jsonl` 是派生视图**：按 `seq` 顺序重放 `transitions/` 生成，tmp+rename 覆盖。视图与转换不一致时以转换为准并重建视图；任何一方不得依据视图做提交判定。

### 4.4 崩溃恢复、重复与重跑

保证每次转换**至少尝试一次**、提交**至多一次**（独占创建）；**绝不承诺 exactly-once**：agent 已执行的外部副作用（shell 命令、构建）可能重复，因此候选只在隔离环境里产生副作用（§6）。

| 中断点 | 恢复动作 |
|--------|----------|
| 写 `.tmp-*` 中途 | 删除遗留 tmp，从当前转换状态继续 |
| 候选目录已 rename、转换未提交 | **先接续已落盘候选**：校验 manifest 与 patch 哈希一致后为它提交 `candidate_ready`，不重新构建；校验不符则移入 `quarantine/` 并记失败尝试 |
| 转换已提交、视图未更新 | 重放 `transitions/` 重建 `round.json`/`events.jsonl` |
| runner 跑到一半 | 证据目录未完成视为不存在；由 V 提交 `kind: rerun`（reason: runner_crash）后重跑，不算候选 fail |
| verdict 已落盘、转换未提交 | 校验 verdict 绑定字段（§4.2）后提交 `verdict_ready` |

- **重复通知**：同一产物哈希已被某转换引用，再次到达时直接确认、不新增转换、**不重复计入 `max_candidates`**。
- **重跑**：只有显式 `kind: rerun` 转换才会再次执行；它针对同一候选哈希，不消耗候选预算，但计入 E+V 的 token 与墙钟预算。
- 候选预算按**被转换引用的不同 `candidate_sha256`** 计数，与崩溃次数、通知次数无关。

## 5. 状态机与失败分支

```
proposed → clarifying → (needs_human ↔ clarifying) → acceptance_frozen
  → building → candidate_ready → verifying → verdict_ready
  → (P0: human_review) → awaiting_decision → adopted | rejected | deferred
```

| 状态 | 所有者 | 正常出口 | 失败分支 |
|------|--------|----------|----------|
| clarifying | V | acceptance_frozen | 产品取舍 → needs_human；写不出可判定验收 → abandoned |
| building | E | candidate_ready | 预算耗尽 → budget_exhausted；超时 → 记失败尝试后再试，直到 `max_candidates` |
| verifying | V + runner | verdict_ready | 命令超时 → 该项 fail；缺证据或证据摘要校验不过 → 只能 inconclusive |
| verdict_ready（fail） | E | building（下一候选） | 次数用尽 → awaiting_decision（附全部 verdict） |
| human_review（P0 的 pass） | 人 | awaiting_decision | 人复核不认可 → 记为误通过，回到 building 或 abandoned |
| awaiting_decision | 人 | adopted / rejected / deferred | 无决定即保持 deferred |

规则：**缺证据不等于通过**；runner 崩溃算 inconclusive 并重跑，不算候选 fail。预算两侧分开执行、合并报告：E 超预算停止出新候选；V 超预算停止验证并标 inconclusive。

## 6. 可信执行与证据

1. **worktree、临时 HOME、独立 `CARGO_TARGET_DIR`、patch 路径检查都不是安全边界**。它们减少误碰，但候选代码（含 `build.rs`、测试、脚本）以同 UID 运行时仍可读写用户目录、改证据、访问网络。
2. **候选进程无权写冻结验收与证据**，包括验收引用的构建/测试脚本：runner 从 `acceptance/` 的冻结副本取命令与脚本，在候选环境里只读挂载这些副本，证据目录根本不挂载进候选环境。patch 触及验收路径时 V 判 fail，但这只是早期提示，安全性来自挂载边界。
3. **runner 在候选环境之外**启动候选环境中的命令，从外部捕获真实退出码、耗时和输出哈希，写 `evidence/<h>/summary.json`（含各文件 sha256 与 runner 版本）。V 只依据该摘要写 verdict，verdict 绑定 `baseline_commit`、`candidate_sha256`、`acceptance_sha256`、`evidence_sha256`；任何一项对不上即 inconclusive。
4. **弱隔离不运行不可信候选**：没有容器/命名空间/独立 UID 边界时，runner 只运行人已逐行审阅并认可可执行的 patch，此时该轮只验证流程（§3.2），verdict 不计成效。
5. **人工采纳走独立入口**：采纳记录写在 agent 执行边界之外的 `<human_decision_root>`（候选与两侧 agent 均无写权限），P0 由人在自己的终端手写，P1 由需要交互确认的独立命令写入。共享目录里出现的任何 `decision.json` 视为 agent 产物，**不被信任**。没有有效采纳记录时默认 deferred；即使 adopted，**也不自动合并、不自动发布**，合并由人在流程外单独完成。
6. **秘密最小权限**：候选环境不注入网关 key、SSH key 等；需要凭据的验收项由 runner 在候选环境之外执行。

## 7. 轮次示例（P0，人工串行，弱隔离标注）

提案（人提给 V）：「上游命令非零退出被 `| tail` 掩盖，agent 报成功。」本机两侧同 UID、无容器，因此全轮标 `isolation: weak`，只验证流程。

1. **clarifying**：V 确认范围是 harness 拼接的截取管道丢失退出码；「是否全局启用 pipefail」交给人，人选「仅对 harness 自己拼的截取管道生效」。人提交 `acceptance_frozen` 转换前检查 V 的子 agent 会话落在 V 的 home。
2. **acceptance_frozen**：公开夹具 `sh -c 'false | tail -n 1'`、`sh -c 'printf x; exit 3' | tail -n 1`，期望报告 1/3；留出用例（成功管道仍报 0）只存 V 侧，共享目录只有 `holdout_summary.json`（1 条及其哈希）。runner 在基线上运行，记录基线两条非零用例都误报为 0。
3. **候选 1**：E 只在报告文本里加提示。人审阅 patch 后允许 runner 运行；证据摘要显示退出码仍为 0 → **fail**，失败原因与证据哈希写入两侧各自的 `attempts.jsonl`。
4. **崩溃与重启**：E 在候选 2 目录 rename 之后、提交 `candidate_ready` 之前被杀。重启后重放 `transitions/`，状态仍是 building；发现已落盘的候选 2 且哈希校验通过，**直接为它提交转换**，不重新构建；候选计数为 2。随后 V 收到两次通知，第二次因哈希已被引用而只确认、不重复计数。
5. **候选 2**：人审阅后 runner 运行；公开与留出用例全部符合，证据摘要显示真实退出码 1/3/0 → V 写 **pass**，绑定基线、候选、验收与证据哈希。
6. **human_review → awaiting_decision**：人核对证据摘要与 diff，确认 pass；在 `<human_decision_root>` 手写 adopted。合并由人在流程外另行完成，flywheel 不合并、不发布。本轮因弱隔离不计入任何成效统计。

## 8. 分阶段实现与门槛

**P0：手动串行试点（2–3 轮，不写新代码，只证明流程）。** 人逐步推进：一次只让 E 或 V 其中一侧工作，由人提交每个转换（按 §4.3 手工 tmp + `link`），从不并发推进。2–3 轮合计至少覆盖：一次候选 fail、一次进程被杀后的重启恢复（含接续已落盘候选）、一次重复通知、一次子 agent home 隔离核对。产出：每轮 `round_id` 目录 + 试点笔记（卡点、缺失字段、人工耗时）。P0 **不比较有/无记忆，也不比较单/双 orchestrator**。

**P0→P1 门槛（全部满足）**：至少 2 轮从提案走到 awaiting_decision；上述失败、重启、重复通知场景都按 §4.4 恢复且候选计数正确；每个人工卡点（产品取舍、patch 审阅、pass 复核、采纳）都有明确的输入、输出与记录位置；未发现候选写证据或读到秘密。门槛只说明流程可行，**不代表有收益**。

**P1：最小交接实现。** 拟议落点（以实现时代码结构为准）：

- `src/flywheel/`：`schema.rs`（§4.2 结构与 `schema_version` 校验）、`store.rs`（产物 tmp+rename、`flock` 下 compare-and-commit、`transitions/` 独占创建、视图重建、`.tmp-*` 清理与候选接续）、`state.rs`（§5 转换表，非法转换报错）。
- CLI（拟议）：`nanopi flywheel new|status|resume <round_id>`、`--role exec|verify`；人工采纳由独立交互命令写 `<human_decision_root>`，agent 工具不可调用。
- 验收：每个合法/非法转换有单测；§4.4 表中每个中断点注入崩溃后恢复到同一最终状态、候选计数不变；两个进程并发提交同一 `seq` 只有一个成功；缺证据或绑定不符只能 inconclusive；agent 写的 `decision.json` 被忽略。

**P2：按正式成效推广。** 只有 §9 的正式评估达到预先登记的阈值后，才做只读状态展示（control-center 读 round 视图）等推广工作。**跨机器、常驻服务、网络协议延后**；届时替换承载但保留 §4 契约。

## 9. 评估设计与停止条件

**两类验收不互相替代**：P0 验收看流程是否跑通（§8 门槛）；P1 验收看代码行为（§8 P1 验收）；成效只由本节的正式评估给出，且只在 P1 完成、具备非弱隔离环境后进行。

正式评估规则：

1. **一次只变一个变量，分开对照**：实验一比较有/无历史记忆（orchestrator 形态固定为双飞轮）；实验二比较单 nanopi 与双 orchestrator（记忆设置固定）。不在同一组对比里同时改两者。
2. **预算对齐**：双飞轮一侧按 **E+V 合计**的 token、美元与墙钟计，与单 nanopi 的同一上限对比；人工耗时（取舍、审阅、复核、采纳）单独计时并报告。
3. **先登记后运行**：开跑前写下指标阈值、任务样本数、每任务重复次数、留出集（从未进入任何组记忆或调试的任务），登记后不改。
4. **小样本不宣称优劣**：未达到登记的样本量与重复数，结果只记为「未定」。弱隔离轮次一律排除。

指标：

| 指标 | 定义 |
|------|------|
| 误通过率 | verdict 为 pass、但人工复核或留出用例失败的候选比例 |
| 定位时间 | 从验收冻结到首个正确 pass 候选的墙钟时间 |
| 成本 | 每个被采纳候选的 token 与美元（E+V 合计） |
| 人工耗时 | 各人工卡点的次数与分钟数 |

停止条件：

1. **P0 阶段**：3 轮内仍无法走通到 awaiting_decision，或人工卡点无法定义清楚 → 停止，回到方案 A 重新评估；发现候选写证据、读到留出用例或秘密 → 立即停下修隔离。
2. **正式评估**：达到登记样本后，双飞轮在误通过率上不优于单 nanopi，且合计成本超过登记阈值 → 不推广；记忆组未达到登记阈值 → 不默认开启记忆；人工耗时随轮次不降反升 → 暂停推广并复盘卡点。

拟议命令（尚不存在，P1 后才可用）：`nanopi flywheel status <round_id>`；P0 期间用 `ls`/`jq` 直接查看目录。

## 10. 风险与未决问题

- 验收冻结后发现自身错误：本轮只能判 inconclusive 并进下一轮重写，不得轮中修改——代价是一轮浪费，换来标准不被候选牵着走。
- 失败尝试记忆可能把错误结论带入下一轮；记忆记录 verdict 与证据哈希，而非 agent 的自我解释。
- 本机非弱隔离依赖 bwrap/容器或第二个 UID；若都不可用，只能停在流程验证，无法进入正式评估。
- 子 agent 继承 `NANOPI_HOME` 的行为属于当前实现细节，升级后需重新核对（§3.2 第 2 条）。
- `<human_decision_root>` 的具体权限方案（独立 UID 或只读挂载）待 P1 前确定。
