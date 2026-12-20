# Jev 客户端迁移手册：接入自建 systemone 服务

> 读者：负责改造 Jev 客户端代码的 AI 编程助手。
> 目标：把现有 TypeSafe Jev 客户端从 Jev 云服务切到自建的 systemone 服务，并可选接入"自动选模型"功能。
> 原则：最小改动。协议与 Jev 一致，普通调用只需改 baseUrl 和 token。

## 0. 连接信息

| 项 | 值 |
|---|---|
| Base URL | `http://<主机IP>:8765`（向用户确认主机 IP） |
| 鉴权 | `Authorization: Bearer <SYSTEMONE_TOKEN>` |
| Content-Type | `application/json` |
| 健康检查 | `GET /health`（无需 token） |

- token 必须从环境变量或配置读取（例如 `SYSTEMONE_TOKEN`），**禁止硬编码进源码或提交到 git**。
- 除 `/health` 外，所有接口不带 token 或 token 错误都返回 `401 {"detail":"missing or wrong bearer token"}`。

## 1. 第一阶段：直接替换（必做，改动最小）

### 1.1 要改的地方
1. Jev 的 baseUrl 换成 `http://<主机IP>:8765`。
2. Jev 的 API key 换成 SYSTEMONE_TOKEN，仍然放在 `Authorization: Bearer` 请求头里。
3. 请求体、路径和响应解析代码**都不用改**。

### 1.2 接口：`POST /v1/systemone`
请求体（与 Jev 相同）：
```json
{
  "state": "字符串、对象或数组均可",
  "questions": {
    "<问题id>": {"type": "choice", "instructions": "...", "criteria": {"选项A": "描述", "选项B": "描述"}},
    "<问题id>": {"type": "score",  "instructions": "...", "criteria": ["等级0描述", "等级1描述", "等级2描述"]},
    "<问题id>": {"type": "noul",   "instructions": "是/否问题"}
  }
}
```
可选控制参数（放在请求体顶层）：`lang`、`max_len`、`head_max_len`、`min_confidence`。`task`、`lang_guess` 会被忽略。
如果传 `model` 字段，它只能等于服务所用的读取器 id，否则返回 422。**建议不传。**

实测响应（顶层恰好 3 个字段：`model`、`answers`、`usage`）：
```json
{
  "model": "nandakishorm/vega-U",
  "answers": {
    "urgency": {"type": "score", "score": 2, "confidence": 0.6921,
                "probabilities": {"0": 0.000338, "1": 0.104664, "2": 0.894998},
                "legend": {"0": "not urgent", "1": "soon", "2": "blocking"},
                "x_jev_confidence": 0.84199},
    "churn":   {"type": "noul", "noul": 0.223088}
  },
  "usage": {"input_tokens": 146, "output_tokens": 0}
}
```
choice 类答案的字段：`type`、`choice`、`confidence`、`probabilities`，可能还有 `x_jev_confidence`。

### 1.3 批量：`POST /v1/systemone/batch`
```json
{"states": ["状态1", {"body": "状态2"}], "questions": {...}}
```
→ `{"results": [每个 state 一个响应], "total_usage": {...}}`

- 最多 64 条，按顺序处理。
- **全部成功或全部失败**：任何一条不合法，整批返回 422，错误信息以 `states[i]: ` 开头，指出是第几条。

### 1.4 与 Jev 的已知差异（改造时必须处理）
1. **`confidence` 的算法不同**：这里是 1 减去归一化熵，不是 Jev 的公式。在 Jev 上调好的置信度阈值**不能直接沿用**。如果需要 Jev 风格的数值，读 `x_jev_confidence`（只在 choice 和 score 答案上有）。最好在自己的数据上重新标定阈值。
2. **score 的每个等级都必须有描述**，不能为 null，否则返回 422。
3. **选项数量**：每个问题最多 100 个选项，超过返回 413。选项多（大约 20 个以上）时，每个选项的描述会被截短。
4. **多条记录要分开判断时，用 batch**：一次请求只有一个 state，所有问题都基于整个 state 回答。
5. **`usage.output_tokens` 恒为 0**（非生成式引擎），不要用它做计费逻辑。
6. 客户端解析器**必须忽略未知的 `x_` 前缀字段**，大多数 JSON 解析器默认就会忽略。

## 2. 第二阶段：自动选模型（可选，按需接入）

用途：在调用 LLM 之前，先问 systemone 这次请求该用哪个模型。

### 2.1 请求约定
- `state` 必须是对象，包含以下键：
  - `body`：发给 LLM 的请求文本（或其摘要）
  - `candidates`：可选模型列表（**保留键**）
  - `scenario`：可选，客户端已知的事实（**保留键**）
- `questions` 里加一个 id 固定为 `model` 的 choice 问题，`criteria` 的键必须是候选模型的名字。
- 同一个请求里可以同时问其他普通问题。保留键会在送进引擎前被剥离，不会影响其他问题的答案。

```json
{
  "state": {
    "body": "写一首关于秋天的短诗",
    "candidates": [
      {"name": "deepseek-chat", "frontier": false, "context": 128000, "image": false, "avg_latency_ms": 900},
      {"name": "claude-opus",   "frontier": true,  "context": 200000, "image": true,  "avg_latency_ms": 2500}
    ],
    "scenario": {"language": "zh"}
  },
  "questions": {
    "model": {"type": "choice", "instructions": "Which model should handle this request?",
              "criteria": {"deepseek-chat": "fast, cheap", "claude-opus": "frontier"}}
  }
}
```

### 2.2 candidates 字段（只有这 5 个）
| 字段 | 含义 | 默认值 |
|---|---|---|
| `name` | 客户端自己的模型 id，会原样返回 | **必填** |
| `frontier` | 是否为前沿级模型 | `false` |
| `context` | 上下文窗口大小（token） | `128000` |
| `image` | 是否支持图片输入 | `false` |
| `avg_latency_ms` | 平均响应时间（毫秒） | `1000` |

### 2.3 scenario 字段（全部可选；只填客户端**确定知道**的，填了就会覆盖服务端的判断）
`has_image`（bool）、`needs_tools`（bool）、`input_tokens`（int）、`sensitive`（bool）、`language`（如 `"zh"`、`"en"`）、`latency_budget_ms`（int）。

### 2.4 选择规则（帮助理解返回结果）
1. 先排除不满足条件的候选：需要图片但 `image=false` 的；`input_tokens` 超过 `context` 的；请求敏感时，非 frontier 的候选全部排除。
2. 然后决定档位：请求困难或敏感 → frontier；普通请求 → 非 frontier。
3. 同一档位内，`avg_latency_ms` 小的优先。

### 2.5 实测响应
```json
{
  "model": "nandakishorm/vega-U",
  "answers": {
    "model": {
      "type": "choice", "choice": "deepseek-chat", "confidence": 1.0,
      "probabilities": {"deepseek-chat": 1.0, "claude-opus": 0.0},
      "x_systemone": {
        "frontier": false, "tier": 2,
        "fallback_ladder": ["deepseek-chat", "claude-opus"],
        "rejected": [],
        "reasons": ["client scenario: language=zh", "difficulty 1.89 -> tier 2",
                    "fastest non-frontier candidate: deepseek-chat (avg 900 ms)"],
        "needs_review": false, "explore": false,
        "decision_id": "7482f64a83fb4221"
      }
    }
  },
  "usage": {"input_tokens": 1074, "output_tokens": 0}
}
```
- 用 `answers.model.choice` 作为要调用的模型。
- **保存 `x_systemone.decision_id`**，回报结果时要用。
- `fallback_ladder`：所选模型失败时，按这个顺序依次换下一个重试。
- `model` 问题的 `probabilities` 是路由器的判断，不是读取器的概率分布。**不要用 `confidence` 做阈值**，应该看 `needs_review`。
- `explore: true` 表示这次是有意先试更便宜的模型（约 5% 的非敏感请求），用来收集训练数据。按正常流程处理即可；失败就沿 `fallback_ladder` 升级。

### 2.6 回报结果（强烈建议实现，这是服务持续变准的唯一数据来源）
调用完 LLM 后，回报结果：
```
POST /v1/outcome
{"decision_id": "7482f64a83fb4221", "model_used": "deepseek-chat",
 "success": true, "signal": "user_feedback", "latency_ms": 850}
→ {"recorded": true, "decision_id": "7482f64a83fb4221"}
```
- `signal` 只能取：`user_feedback`、`tests_passed`、`retry`、`escalation`、`llm_judge`、`shadow`。
- `success`：`true`、`false`，或者 `null`（不确定）。
- 如果沿 `fallback_ladder` 升级了模型，失败和成功**各报一次**。升级后那次加上 `"escalated_from": "<上一个模型>"`。
- 回报要**异步、尽力而为**：失败时只记日志，**不要**阻塞或影响业务主流程。

## 3. 错误处理

| 状态码 | 含义 | 客户端处理 |
|---|---|---|
| 401 | token 缺失或错误 | 检查配置，不要重试 |
| 413 | 选项过多或输入过大 | 缩减后再发 |
| 422 | 请求不合法，`detail` 里有具体原因 | 修正请求，不要原样重试 |
| 5xx 或超时 | 服务故障 | 有限次数重试（带退避）；如果是选模型请求，降级为客户端自己配置的默认模型 |

常见 422：
- 问了 `model` 却没有 `state.candidates` → `"the model question needs state.candidates..."`
- state 里带了 candidates，却没有 `model` 问题
- 所有候选都被排除了 → `"no candidate survives the hard filters: [...]"`。处理：放宽 scenario，或者加一个 frontier 候选。

## 4. 性能
- 单次请求约 0.1–1 秒（GPU）。带 `model` 问题时，因为要额外分析请求，大约 0.8 秒。
- 输入很长时会变慢；超长文本建议在 `body` 里只放摘要或开头部分。
- 服务**单 GPU、按顺序处理**，客户端不要高并发压测。建议客户端超时设为 30 秒。

## 5. 改造检查清单（完成后逐项验证）
- [ ] baseUrl、token 改为从配置读取，源码里没有明文 token
- [ ] `GET /health` 返回 `"status":"ok"`
- [ ] 一个原有的 Jev 调用（不带 candidates）返回 200，解析结果与原来一致
- [ ] 解析器能容忍 `x_jev_confidence`、`x_systemone` 等未知字段
- [ ] 原来基于 confidence 的阈值已经重新评估（见 1.4 第 1 条）
- [ ] （可选）选模型：请求带上 candidates 和 `model` 问题；使用 `choice`；保存 `decision_id`；实现 fallback_ladder 升级
- [ ] （可选）调用 LLM 后异步回报 `/v1/outcome`，失败不影响主流程
- [ ] 401、422、5xx 都有对应处理，服务不可用时降级为默认模型
