# 账户级端点自定义（`request` 段）设计

状态：**提案（未实现）**。本文描述一个尚未落地的功能：让每个账户可以声明
额外的请求头、URL 查询参数和"方言"（dialect），以便对接非标准 OpenAI 兼容
网关，而不需要修改 nanopi 代码。文中代码位置按今天的结构书写
（`src/account.rs`、`src/provider/openai.rs`、`src/provider/probe.rs`），
实现时应以当时的实际代码为准。

## 1. 现状与背景

### 1.1 问题：天翼 MaaS 网关 401

中国电信天翼 AI MaaS 网关（`https://api-maas.teleai.com.cn/v1/chat/completions`）
以 OpenAI Chat Completions 兼容协议提供星辰 Xing4.1-Preview。实测确认：

| 能力 | 实测结果 |
|---|---|
| 普通对话 | 正常 |
| SSE 流式 | 标准 `data:` 帧，无 `event:` 帧 |
| 工具调用 | `tool_calls` 正常 |
| 深度思考 | 输出在 `reasoning_content`；`chat_template_kwargs.enable_thinking` 可开关；OpenAI 风格 `reasoning_effort` 字段被接受但被忽略 |
| usage | 含 prompt/completion token 明细 |

鉴权却不是纯 OpenAI 的：网关要求 **两个** 头——

- `APPID: <id>`（应用 ID，需用户在电信控制台申请）；
- `Authorization: Bearer sk-...`（API key）。

（网关也接受 `x-api-key` 等价形式，但两者不可同时出现。）

nanopi 的账户（`src/account.rs` 的 `Account`，`deny_unknown_fields`）只支持
通过 `key_file` / `key_env` / `keychain` / 明文 `key`（仅限 localhost）配置
单个凭据，请求时发送单个 `Authorization: Bearer`（anthropic 协议为
`x-api-key`）。**没有**为单个账户添加额外请求头的机制，因此该网关返回
401（"协议入口 API Key 无效"）——APPID 头缺失。

### 1.2 请求组装点（现状，仅两处）

- `src/provider/openai.rs`：`stream_turn` 构造
  `POST {base_url}/chat/completions`，`.bearer_auth(&self.api_key)` 之后
  `.json(&body)`；vendor hook `write_thinking`（`src/vendor/mod.rs`）可向
  body 注入 thinking 参数（如 OpenAI 的 `reasoning_effort`）。
- `src/provider/probe.rs`：`/account`（`/model` 开关）探测，按协议发送
  bearer 或 `x-api-key` 头（anthropic 另加 `anthropic-version`）。

端点数据的载体是 `ResolvedEndpoint`（`src/account.rs`）：携带
`account_id` / `model` / `base_url` / `api_key` / `api_kind` / `provider` /
`inline_think_tags` / `legacy_inline_key`，流向 worker 和探测。worker /
子进程通过同一 endpoint 继承。

## 2. 设计总览

新增可选的账户级 `[accounts.<name>.request]` 段，把"端点自定义"变成
**数据驱动**：将来对接新的非标准网关，多数情况只需要写配置（请求头、
查询参数），不需要改代码；请求/响应 body 的差异则通过一个小的、受控的
方言枚举表达。

```toml
[accounts.<name>.request]
dialect = "…"            # 可选；已知枚举值，见 §4

[[accounts.<name>.request.headers]]
name = "…"               # RFC 7230 token 字符
value_env = "…"          # 与 value_file 二选一；禁止明文 value

[[accounts.<name>.request.query]]
name = "…"               # RFC 7230 token 字符
value = "…"              # 允许明文；URL 参数本来就会进日志，必须非敏感
```

| 字段 | 所在表 | 必填 | 约束 |
|---|---|---|---|
| `headers[].name` | `request.headers` | 是 | RFC 7230 token 字符 |
| `headers[].value_env` / `value_file` | `request.headers` | 二选一 | 禁止明文 `value`；两者互斥 |
| `query[].name` | `request.query` | 是 | RFC 7230 token 字符 |
| `query[].value` | `request.query` | 是 | 允许明文；非空、长度有界、必须非敏感 |
| `dialect` | `request` | 否 | 必须是已知枚举值 |

- 没有该段 → 行为与今天**逐字节一致**（回归测试锁定，见 §7）。
- 该段是可选的；存在时 `headers` / `query` / `dialect` 均可各自为空。
- 同名 header / query 重复出现是配置错误（加载时拒绝）。
- 所有校验在加载时做（`Account::validate()`，fail fast，见 §5）。

Schema 与兼容性：

- `request` 结构同样 `#[serde(deny_unknown_fields)]`，拼错的键
  （如 `value` 写成 `values`）在加载时报错，而不是被静默丢弃。
- 该字段是**纯增量**：不含 `request` 段的既有 accounts.toml 加载结果与
  升级前完全一致；序列化回写（向导保存）时，`request` 为空则不写出
  （`skip_serializing_if`），避免无谓改动用户文件。

### 非目标

- **不做任意 JSON 模板注入**（见 §4 的理由）。
- **不允许把 key 本身放进 query**（见 §8 第 3 条）。
- **不做 CLI / 单次请求级的临时覆盖**：端点自定义只随账户配置走，
  与 `--api-key` / `--base-url` 这类启动覆盖分属两层，不混用。

## 3. 传递路径（plumbing）

`Account` → `ResolvedEndpoint` 新增一个字段：

```rust
custom: EndpointCustom {
    headers: Vec<HeaderEntry>,   // name + 值来源（value_env | value_file）
    query: Vec<(String, String)>, // name + 明文值
    dialect: Option<Dialect>,
}
```

`ResolvedEndpoint` 的 `Debug` 手工实现已经隐藏敏感字段
（`finish_non_exhaustive`）；`EndpointCustom` 的 `Debug` 同样隐藏**值**——
只显示 header / query 名与来源类型，不显示解析后的值。

组装点只有两处（与 §1.2 一致）：

- `src/provider/openai.rs`：请求循环里，`.bearer_auth(...)` 之后追加
  `headers`；对 URL 应用 `query` 参数（`base_url` 本身不允许带 query，
  `Account::validate` 已保证）。
- `src/provider/probe.rs`：探测请求同样追加 headers / query，
  dialect 影响其 body 构造（`xing` 方言的探测 body 也写
  `chat_template_kwargs.enable_thinking = true`，保证探测与真实会话一致）。

展示面（`/account` 状态、`/agents show`、日志、worker 路由标签）只显示
**名字**，不显示值。worker / 子进程通过同一 endpoint 继承 `custom`（与
今天 `api_key` 随 endpoint 流动的方式一致）。

## 4. dialect（方言）

请求/响应 body 中 header 与 query 表达不了的差异，用一个小型、受控的枚举表
表达。**不做任意 JSON 模板注入**（安全 + 维护成本：模板等价于把请求体
构造交给配置文件，注入点难审计）；新增方言是一次受控的代码改动，而
header/query 已覆盖大多数未来网关的差异。

首个方言：`xing` —— 思考开关写成 `chat_template_kwargs.enable_thinking`。
Xing4.1-Preview 默认开启思考；映射：

| nanopi thinking 档位 | 请求 body |
|---|---|
| `auto` | `"chat_template_kwargs": {"enable_thinking": true}`（显式开） |
| 其余档位（`off` 等） | `"chat_template_kwargs": {"enable_thinking": false}` |

响应侧无需新逻辑：思考内容在 `reasoning_content`，nanopi 的 OpenAI
provider 已经把该字段当作私有思考解析（`src/provider/openai.rs` 的
`reasoning_content` 处理与现有测试，见 `wire_chunk_parses_reasoning_content`
等用例）。dialect 应用点与 `write_thinking` 相邻（`stream_turn` 里
`serde_json::to_value` 之后的 body 修改区），但走独立分支：账户有
`dialect` 时由 dialect 决定 thinking 写法，vendor hook 不再重复写入
（两者同时生效会产生冲突字段；实现时以 dialect 优先，并在测试中锁定）。

实现注意：dialect 的 thinking 映射发生在**每个请求构造时**（与
`write_thinking` 相同的时机），探测与会话共用同一映射函数，避免两处
漂移。

| dialect | 请求 body 差异 | 响应处理 |
|---|---|---|
| `xing` | thinking 开关写 `chat_template_kwargs.enable_thinking`（见上表） | 无；`reasoning_content` 已被解析 |

（对照：内置 vendor 的 thinking 写法仍走 `write_thinking` hook
（`src/vendor/mod.rs`）；dialect 是这一 hook 的数据驱动补充，不是替代。）

## 5. 校验与安全

校验全部在加载时做（`Account::validate()`；`AccountStore::parse_file`
逐账户调用它）——**fail fast，不是运行时静默忽略**：配置错误在启动时
直接报出，绝不带着错误配置运行。

| 检查 | 失败示例 |
|---|---|
| header 名必须为 RFC 7230 token 字符 | `"a b"`、`"a;b"` |
| 保留头不可覆盖：`authorization`、`content-type`，以及按协议的 `x-api-key`（anthropic） | `headers` 里出现 `authorization` → 拒绝 |
| header 值只能来自 `value_env` / `value_file`，明文拒绝 | `value = "sk-..."` → 拒绝 |
| `value_env` 与 `value_file` 每条目互斥 | 两者同设 → 拒绝 |
| query 值非空、长度有界 | `value = ""` → 拒绝 |
| `dialect` 必须是已知枚举值 | `dialect = "nope"` → 拒绝 |
| 同名 header / query 重复 | 两个 `APPID` 条目 → 拒绝 |

安全原则：

- **鉴权只走 nanopi 的 key 机制**。`authorization` / `content-type` /
  `x-api-key`（按协议）不可通过 `headers` 覆盖，保证凭据处理保持单一
  路径（`resolve_key` 的 0600 检查、`redact_diagnostic` 按 key 脱敏等都
  只覆盖这条路径）。保留头的比较**大小写不敏感**（HTTP 头名本就
  case-insensitive）。
- **header 值在使用时解析**（每次构造请求时读 env / 读文件），与 key 的
  处理一致——env 变化无需重载即生效。解析失败 → 标记该账户不可用，走
  现有的账户熔断器，不影响其他账户。`value_file` 语义对齐 `resolve_key`
  的文件读取（trim 尾部空白、大小有界）；相对路径与 `key_file` 一样锚定
  nanopi home。
- **query 值必须非敏感**：URL（含 query）本来就出现在日志、代理与探测
  记录里，不是存放秘密的地方。
- **值只进请求，不进日志**：`redact_diagnostic` 的脱敏集合需纳入解析出的
  header 值；`EndpointCustom` 的 `Debug` 隐藏值；展示面只显示名字。

## 5.1 实现拆解（供排期参考）

按依赖顺序，均为独立可测的小步：

1. `src/account.rs`：`EndpointCustom` / `Dialect` 类型 + `Account.request`
   字段 + `validate()` 扩展 + 单测（§7 第 1 组）。
2. `ResolvedEndpoint.custom` 传递（`resolve_named` /
   `resolve_legacy` / 启动覆盖路径），Debug 隐藏值。
3. `src/provider/openai.rs`：请求循环应用 headers / query / dialect；
   mock 服务器测试（§7 第 2、3 组）。
4. `src/provider/probe.rs`：探测应用同一 endpoint；APPID 断言测试
   （§7 第 4 组）。
5. `src/models.rs`：`Xing4.1-Preview` 模型表条目。
6. `accounts.toml.example`：加注释示例段。

## 6. 星辰（Xing）接入 = 纯配置

加上 `APPID` 头与 `xing` 方言后，接入 Xing4.1-Preview 不需要任何 nanopi
代码改动（唯一例外：模型表加一行，见下）：

```toml
[accounts.teleai]
base_url = "https://api-maas.teleai.com.cn/v1"
api_kind = "openai"
key_env = "TELEAI_API_KEY"

[accounts.teleai.request]
dialect = "xing"

[[accounts.teleai.request.headers]]
name = "APPID"
value_env = "TELEAI_APPID"
```

（`TELEAI_API_KEY` / `TELEAI_APPID` 为环境变量名占位，值由用户自行设置；
本文不含任何真实凭据。）

模型表（`src/models.rs`，`ModelInfo { id, vendor, context_window, metadata }`）
新增 `Xing4.1-Preview` 一行：non-frontier、chat。**context_window 待定**：
供应商文档未给出数值；实现时实证（试探性发长上下文请求）或以其他方式
标记未知。

## 7. 测试计划

1. **校验用例**（`Account::validate` / `AccountStore::parse_file`，仿照
   现有 `validates_accounts_and_does_not_echo_inline_keys` 的表驱动风格）：
   - 非法 header 名（非 RFC 7230 token）→ 拒绝；
   - 保留头冲突（`authorization`、`content-type`、`x-api-key`）→ 拒绝；
   - header 明文值 → 拒绝；
   - 未知 dialect → 拒绝；
   - `value_env` + `value_file` 同设 → 拒绝。
2. **mock 服务器组装测试**（仿照 `src/provider/probe.rs` 内嵌 TCP 服务器的
   现有测试）：headers + query 确实到达（断言原始请求里的头与 URL）；
   **无 `request` 段 → 请求逐字节一致**（回归保护）。
3. **dialect body 快照测试**：thinking on / off 两份 body 快照
   （`chat_template_kwargs.enable_thinking` 的两种取值）。
4. **探测携带 APPID**：`probe.rs` 的 TCP 测试断言 `APPID` 头到达
   （值来自 env fixture）。
5. **端到端（真实网关，手工一次性）**：流式 + 工具调用，与 §1.1 实测
   结果一致。

## 8. 未决问题

1. **`/account` add 向导**是否加一个可选的"额外请求头"步骤？向导目前只处理
   base_url + 凭据；`request` 段属高级配置，可以先只支持手编 accounts.toml，
   按需求再进向导。
2. **dialect 命名：按厂商还是按行为？** `xing` 是按厂商命名。按行为的替代
   设计是子选项风格（如 `thinking_toggle_style = "chat_template_kwargs"`），
   不为每个厂商造一个枚举值。本文按"小而受控的命名枚举"书写；若未来出现
   第二个同行为网关，再评估是否切换为按行为的子选项。
3. **query 参数鉴权网关**（如 Azure 式 api-key 放在 query）：本设计**不允许**
   把 key 本身放进 query——key 只走 nanopi 的 key 机制。若未来有真实需求，
   可考虑 `key_in = "query"` 之类的选项（需配套专门的脱敏与日志策略）。
4. **Xing4.1-Preview 的 context window**：供应商文档未给出；实现时实证或
   保持未知（见 §6）。
