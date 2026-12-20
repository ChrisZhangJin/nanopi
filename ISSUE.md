# 0.19.3 问题记录

已完成的 0.19.1/0.19.2 记录（#1–#15）已从本文件移除，历史见 git 历史（commit `fbd5923`）与 [docs/releases/v0.19.2.md](docs/releases/v0.19.2.md)。

**状态索引：** #1 待处理，#2 待处理。

## 1. 无价格模型的 Economy 成本估算严重失真

状态：待处理

### 现象

agent 面板的路由候选表中，`tencent/hy4-flash` 与 `tencent/deepseek-v4.1-flash-1214` 显示 `Est. cost $24.365`、成本惩罚 3.00（Score -3.000），而 `mimo-v2.6-flash` 只显示 $1.308。这些都是便宜模型，估算明显失真。

### 已核实代码事实

- `src/models.rs:748`（`deepseek-v4.1-flash`）与 `src/models.rs:1708`（`hy4-flash`）均为 `metadata: TOOLS`：既无 `price_in`/`price_out`，也无 `cost` 分数。
- `src/worker_routing.rs:568`：没有 `cost` 时 `cost_score` 默认 `3.0`。
- `score_candidates`（`src/worker_routing.rs:1009` 起，raw cost 折算在 1022–1037，成本惩罚在 1047–1052）：只要有任一候选有价，无价候选按 `cost_score_usd(3)=$3/Mtok` 折算（`cost_score_usd` 在 `src/worker_routing.rs:978`）；而 `mimo-v2.6-flash` 内置价 $0.14 入 / $0.28 出（`src/models.rs:1076-1082`），混合约 $0.16/Mtok，相差约 19 倍。
- 成本惩罚取 `raw/base − 1` 后 clamp 到 `COST_PENALTY_CAP = 3.0`（`src/worker_routing.rs:960`、1049），所以 17.6 被截成 3。
- token 估算：难度 medium 时，没有自身 outcome 行的候选，取其他模型 medium 行的平均，约 8.12M；其中缓存命中的输入也按全价计费。
- mimo 唯一一条 medium outcome 行 `tokens=0`、耗时 10.8M ms（3 小时），使它拿到最高时间惩罚 1.50（`0.5 × (SPEED_MULTIPLE_CAP − 1)`，`src/worker_routing.rs:964/967`）。
- hy4 的 7 天延迟 1232ms 有展示，但不参与时间惩罚计算。

### 方案

- 既无价格又无 `cost` 分数时，不计成本惩罚，表中 `Est. cost` 显示 `unknown`（与缺失延迟的显示方式一致）。
- 可选：为这些模型补内置价格，但只使用用户提供的真实价格。
- 平均 token/耗时时忽略损坏的 outcome 行（`tokens=0` 或耗时离谱）。
- 缓存命中的输入按缓存价计费。
- 修复前的临时办法：在 `/account` 模型设置中填写真实价格。

### 预期验收

- 无价模型在表中成本惩罚为 0、`Est. cost` 显示 `unknown`。
- 有回归测试复现 $24.365 vs $1.308 这一案例。
- 损坏的 outcome 行不再决定时间惩罚。

## 2. 每个 worker agent 只允许一个目标（当前为 1–2 个）

状态：待处理

### 现象

一个 worker 同时拿到两个互不相关的目标（`docs: write release notes` 与 `release: push/tag/delete the branch`）。路由只跟随第一个目标的 tag；两套结果与验收标准混在一份报告里，任一目标失败即整个 agent 失败，还会扭曲模型的成功率统计。

### 已核实代码事实

- `src/tool/agent.rs:470`：`goals` 的 `"maxItems": 2`；`src/tool/agent.rs:482`：步骤 `goal` 字段 `"maximum": 2`；`src/tool/agent.rs:459` 描述写「1-2 goals … More than 2 goals: split」；`src/tool/agent.rs:381`（契约 doc）与 `src/tool/agent.rs:516`（工具描述）同样是 1–2 goals。
- `src/agent/brief.rs:199`：契约文档写 1–2 goals；`src/agent/brief.rs:244`：`GOALS_MAX = 2`；`src/agent/brief.rs:567`：归档加载用 `(1..=GOALS_MAX)` 校验。
- `src/agent/system_prompt.rs:248`：「Every agent gets 1-2 goals」。
- 断言这些的测试：`src/agent/brief/tests.rs:990`（用 `GOALS_MAX` 构造上限 goals 的归档测试）、`src/agent/system_prompt/tests.rs:430`（断言 `1-2 goals` 文案）、`src/tool/tests.rs:737`（基线 spec 含 `maxItems: 2`）。

### 方案

- 上限改为恰好 1 个目标；步骤的 `goal` 字段改为可选或固定为 1。
- 指导文案：两个互不相关的目标，有依赖时改成链式（chain），无依赖时拆成并行 agent。
- 删除「多于一个目标必须用 full 报告」的规则。
- 旧的 2 目标归档必须仍能在 agent 面板和报告中渲染。

### 预期验收

- 提交 2 个目标的 dispatch 被拒绝，并提示拆分。
- schema、工具描述与系统提示一致地写 1 个目标。
- 路由 tag 取唯一目标的 tag。
- 旧的 2 目标归档仍能渲染。
