# Claude 提示词缓存（office 网关）调研与设计

状态：**调研结论 + 提案（未实现）**。行号对应写作时的代码，实现时以实际代码为准。

## 0. 一句话结论

LiteLLM（1.110.0，即 office 网关报告的版本）在源码层面**会**把 OpenAI 格式里的
`cache_control` 透传到 Anthropic 请求，并把缓存用量映射回 `prompt_tokens_details`；
**但 office 网关实测不可行**：一次 7994 token、system 带 `cache_control` 的冷请求返回
`cache_creation_input_tokens = 0`（按全价计费），说明断点在 LiteLLM 之后的上游中转层被丢弃。
nanopi 侧仍应先补上断点和用量解析（对直连 Anthropic / 正常 LiteLLM 部署立即生效），
office 需要先在网关侧修上游（见 §6）。

## 1. LiteLLM 源码证据

阅读版本：`litellm-1.113.2`（PyPI 最新 sdist）。由于网关头 `x-litellm-version: 1.110.0`，
又下载了 `litellm-1.110.0` 进行核对，下述逻辑在 1.110.0 中相同（括号内为 1.110.0 行号）。
路径相对于 `litellm/`。

### 1.1 `cache_control` 可以放在哪里

| 位置 | 是否透传 | 证据（1.113.2） |
|---|---|---|
| system，content 为字符串，`cache_control` 在 message 级 | 是 | `llms/anthropic/chat/transformation.py:AnthropicConfig.translate_system_message:2551-2552`（1.110.0: 2255） |
| system，content 为 parts 数组，`cache_control` 在 part 上 | 是，逐 part 保留 | 同函数 `:2571-2572`（1.110.0: 2275） |
| user/assistant 的 text/image/document/file part | 是 | `litellm_core_utils/prompt_templates/factory.py:add_cache_control_to_content:2637-2650`（1.110.0: 2271），由 `anthropic_messages_pt:3613,3627,3895` 调用 |
| user 消息 content 为纯字符串 + message 级 `cache_control` | 是（加到生成的 text block 上） | `factory.py:anthropic_messages_pt:3665-3671`（1.110.0: 3162） |
| assistant 消息纯字符串 + message 级 | 是 | `factory.py:anthropic_messages_pt:3805-3810, 3915-3921`（1.110.0: 3290, 3401） |
| tool 消息 message 级 `cache_control` | 是，加在 `tool_result` 上 | `factory.py:convert_to_anthropic_tool_result:2163,2189-2190`（1.110.0: 1963） |
| content 为 list 时的 **message 级** `cache_control`（tool/function 角色除外） | **否**，不计入也不下发 | `integrations/anthropic_cache_control_hook.py:_message_mark_reaches_provider:175-181`（1.110.0: 164） |
| tools：`tool.cache_control` 或 `tool.function.cache_control` | 是 | `transformation.py:_map_tool_helper:1535-1548`（1.110.0: 1243） |
| 顶层 `cache_control`（自动缓存） | 是 | `transformation.py:map_openai_params:2466-2468`（1.110.0: 2170），支持参数列表 `:1198` |
| 断点上限 | 4 个；`drop_params` 时保留最新的 | `anthropic_cache_control_hook.py:77 MAX_CACHE_CONTROL_BLOCKS`、`transformation.py:transform_request:2742-2797` |

问题 2（纯字符串能否带断点）：**能**。system、user、assistant、tool 四种角色的字符串
content 都接受 message 级 `cache_control`。只有 list content 的 message 级标记会被忽略，
所以 list content 必须把标记放在 part 上。

### 1.2 非 Anthropic 直连后端

- Bedrock Invoke：`llms/bedrock/chat/invoke_transformations/anthropic_claude_transformation.py:86`
  继承 `AnthropicConfig`，`:391` 直接调用 `AnthropicConfig.transform_request`，规则同上。
- Vertex：`llms/vertex_ai/vertex_ai_partner_models/anthropic/transformation.py:83`
  `VertexAIAnthropicConfig(AnthropicConfig)`，规则同上。
- Bedrock Converse：`llms/bedrock/chat/converse_transformation.py:_transform_system_message:2101-2135`
  与 `get_cache_point_block:1796-1816` 把 `cache_control` 转成 `cachePoint` 块。

### 1.3 用量映射（问题 4）

`transformation.py:AnthropicConfig.calculate_usage:3334-3433`（1.110.0: 2988-3058）：

- `prompt_tokens = input_tokens + cache_creation_input_tokens + cache_read_input_tokens`（3373-3378）
- `prompt_tokens_details.cached_tokens = cache_read_input_tokens`（3405）
- `prompt_tokens_details.cache_creation_tokens = cache_creation_input_tokens`（3406），
  它与 `cache_write_tokens` 双向同步（`types/utils.py:PromptTokensDetailsWrapper.__setattr__:1985-1990`）
- 顶层同时保留 `cache_creation_input_tokens`、`cache_read_input_tokens`
  （3424-3425；`types/utils.py:Usage.__init__:2149-2161, 2189-2193`）
- Bedrock Converse 产出同样的字段：`converse_transformation.py:transform_usage:3100-3137`。

### 1.4 代理端 `cache_control_injection_points`

`integrations/anthropic_cache_control_hook.py:AnthropicCacheControlHook.get_chat_completion_prompt:835-870`
（1.110.0: 825）：在模型/路由配置里声明后，由网关自动注入断点。可用的 `location` 有
`message`（可选 `role`/`index`）和 `tool_config`
（`types/integrations/anthropic_cache_control_hook.py:13-28`）。
字符串 content 打 message 级标记，list content 打在最后一个可标记的 part 上
（`_safe_insert_cache_control_in_message:1220-1245`）。这是不改客户端的备选方案。

## 2. office 网关实测（2 次，用户已授权）

请求：`anthropic/claude-sonnet-5-5`，`max_tokens=16`。system 为 parts 形式，
内容是一段固定段落重复 90 次（约 4230 个英文词，计费 7994 token），末尾 part 带
`cache_control: {"type":"ephemeral"}`；user 为一句短话。两次发送同一个请求体文件
（sha256 `3fc5f16c…`），间隔 5 秒。

| | HTTP | 版本头 | usage（原样，未删减字段） |
|---|---|---|---|
| 第 1 次 | 200 | `x-litellm-version: 1.110.0` | `{"completion_tokens":4,"prompt_tokens":7994,"total_tokens":7998,"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":4},"prompt_tokens_details":{"cached_tokens":0,"text_tokens":7994,"cache_write_tokens":0,"cache_creation_tokens":0,"cache_creation_token_details":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0}},"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"inference_geo":"global","speed":"standard","service_tier":"standard"}` |
| 第 2 次 | 200 | `x-litellm-version: 1.110.0` | 与第 1 次逐字相同 |

解读：

1. **第 2 次没有到达 Claude**。它与第 1 次的响应 `id` 相同，`x-litellm-response-cost: 0.0`，
   耗时 113 ms，响应头多出 `x-litellm-cache-key`，且全部 `llm_provider-*` 上游头都消失了。
   这说明 office 网关开启了 LiteLLM **响应缓存**（同一请求体直接返回旧响应），
   因此第 2 次无法用来观察 Claude 的 cache_read。
2. **第 1 次是决定性证据**：这是冷请求，7994 token 超过最低可缓存长度，带有合法断点，
   响应却是 `cache_creation_input_tokens=0`、`ephemeral_5m_input_tokens=0`，
   `x-litellm-response-cost-input=0.015988`（= 7994 × $2/M，全价、无写缓存溢价）。
   Anthropic 在断点合法时一定会报告 cache_creation，所以断点没有到达 Claude，或被上游忽略。
3. 上游特征：响应头里有 cloudflare、Express/helmet 风格的安全头，以及
   `anthropic-ratelimit-unified-5h-*`（订阅制统一额度）。由此推断 LiteLLM 部署的 api_base 是第三方
   Claude 中转（订阅账号转 API），不是 api.anthropic.com。usage 中出现 `inference_geo` / `speed`
   字段，说明响应经过了 LiteLLM 的 Anthropic 转换路径（§1.3），断点在 LiteLLM 内部也应已透传（§1.1）。
   因此丢弃最可能发生在上游中转层。这是推断，没有直接看到发给上游的请求体。

## 3. nanopi 现状

### 3.1 请求构造（`src/provider/openai.rs`）

- `struct WireMessage`（304-317）：`content: Value`，没有 `cache_control` 字段。
- `build_request`（348-498）：
  - system：`content: json!(sys)`，即**纯字符串**（352-358）；
  - user：拼接文本后得到纯字符串（361-378）；assistant：纯字符串 + `tool_calls`（379-410）；
  - tool：纯字符串（424-430）；只有工具图片的跟随 user 消息是 parts 数组（432-469）；
  - tools：`WireTool{type:"function", function:{name, description, parameters}}`（476-487，结构体 333-345），
    顺序直接沿用 `ctx.tools`。
- 发送前请求体会被转成 `serde_json::Value`，供 vendor 改写（openai.rs:509-516），这里也是统一插入断点的合适位置。

### 3.2 用量解析

- `WireUsage`/`PromptTokensDetails`（openai.rs:107-123）只声明了 `cached_tokens`。
- `WireUsage::normalized`（125-135）中 `cache_write_tokens: 0` 被写死（130）。LiteLLM 返回的
  `prompt_tokens_details.cache_write_tokens` / `cache_creation_tokens` 和顶层
  `cache_creation_input_tokens` / `cache_read_input_tokens` 都没有读取。
- 原生接口 `anthropic.rs:WireUsage`（335-366）已正确读取 read/write。

## 4. 推荐方案

### 4.1 断点位置（≤4，实际用 3）

1. **tools 最后一个**：`tools[last].cache_control`（LiteLLM 接受顶层写法，§1.1）。Claude 的缓存前缀
   顺序是 tools → system → messages，它覆盖工具定义。
2. **system 末尾**：把 system 改成 `[{type:"text", text, cache_control}]`；也可以保持字符串并加
   message 级 `cache_control`，两者都会透传。推荐 parts 形式，和 Anthropic 原生路径保持一致。
3. **最后一条消息**（滚动断点）：给 `messages[last]` 打标记。字符串 content 用 message 级写法；
   list content 打在最后一个 text part 上（list 的 message 级标记会被丢弃，§1.1）。下一轮请求
   时，上一轮的最后一条就成了前缀内部，Claude 会在 20 个 block 的回看窗口内命中上一轮写入的缓存。
   如果单轮新增的 block 超过约 20 个（大批量工具结果），可以再给倒数第 N 条加第 4 个断点。

### 4.2 何时启用

- 只对 Claude 系模型启用：复用 `agent::thinking::normalize_model_id`（thinking.rs:96），
  判断最后一段以 `claude-` 开头，这样 `anthropic/…`、`office/anthropic/…` 都能识别。
  国内模型不加，它们有自动前缀缓存，未知字段也可能触发 400。
- 按账户覆盖：`Account` 带 `#[serde(deny_unknown_fields)]`（account.rs:110），新增
  `prompt_cache: Option<bool>`（默认 auto = 按模型判断）时必须同步更新 schema 和编辑器。
  可以并入 `docs/design/account-request-customization.md` 的 `request` 段。
- 原生 `anthropic.rs:build_request`（112-）同样没有断点，应按相同规则补上：
  system 改成 block 数组（261-263），tools 最后一项和最后一条消息加标记。

### 4.3 需要改的函数与行号

| 文件:位置 | 改动 |
|---|---|
| `src/provider/openai.rs:304-317 WireMessage` | 增加 `#[serde(skip_serializing_if="Option::is_none")] cache_control: Option<Value>`（字符串 content 的 message 级写法） |
| `src/provider/openai.rs:333-345 WireTool` | 增加 `cache_control: Option<Value>` |
| `src/provider/openai.rs:348 build_request` | 增加参数 `cache: bool`；system 在 352-358；末尾 tools 在 476-487；返回前给最后一条消息打标记 |
| `src/provider/openai.rs:509 stream_turn` | 按模型/账户计算 `cache` 并传入 |
| `src/provider/anthropic.rs:112 build_request`、`:261-266` | 原生路径同样加 3 个断点 |
| 测试 `openai.rs:1179-1242` | 新增：Claude 时恰好 ≤4 个 `cache_control`，非 Claude 时为 0；system 为 parts |

### 4.4 用量解析改动（openai.rs:107-135）

- `PromptTokensDetails` 增加 `cache_write_tokens: Option<u32>` 和 `cache_creation_tokens: Option<u32>`；
  `WireUsage` 增加顶层 `cache_read_input_tokens` / `cache_creation_input_tokens`。
- `cache_read = details.cached_tokens ∨ cached_tokens ∨ cache_read_input_tokens`；
  `cache_write = details.cache_write_tokens ∨ details.cache_creation_tokens ∨ cache_creation_input_tokens`。
- LiteLLM 的 `prompt_tokens` **已经包含** read 和 write（§1.3），所以 `input_tokens` 直接用 `prompt_tokens`，
  不能再加一次（这一点与 anthropic.rs:358 的处理不同）。
- `cache_sample` 仍用 `hits/prompt_tokens`。

## 5. 前缀不稳定问题清单

| # | 来源 | 证据 | 影响 / 建议 |
|---|---|---|---|
| 1 | 工具列表顺序 | `src/tool/mod.rs:626-628 all_specs()` 遍历 `HashMap` 且不排序；`ctx.tools` 由它赋值（agent/build.rs:381,477；tui.rs:4503,9973 等） | 进程间顺序随机，不同 worker / 重启之间 tools 前缀不一致，缓存无法共享。**改为按 name 排序**（`entries()` 641 已有排序先例） |
| 2 | orchestrator 系统提示词里的随机名字表 | `agent/names.rs:157-207`（按时钟 + RandomState 打乱一次）、`system_prompt.rs:180` | 进程内稳定，跨进程不同；只影响 orchestrator，worker 无此问题 |
| 3 | memory 库为空时隐藏 `memory_search` | `memory/mod.rs:1317-1331`（`hide_search_when_empty`，每次请求在 :188 调用） | 第一条记忆写入后，tools 和 system 同时改变，前缀失效一次，可接受 |
| 4 | 插件上下文块 | `agent/loop_.rs:1180` 每轮调用 `refresh_system_prompt`；`plugin_context.rs:85` 用 `BTreeMap` | 顺序稳定；内容由插件决定，插件改内容就会破坏 system 缓存 |
| 5 | 运行中重建 roster / system | `mode/tui.rs:9968-9975 reload_worker_roster`（/model、/reload、改名触发） | 用户操作触发的一次性失效，可接受 |
| 6 | 压缩（compaction） | `agent/compact.rs:447-454`：清空并在 messages[0] 写入 summary | messages 段整体失效，tools+system 断点仍会命中；压缩后的第一轮重新写缓存 |
| 7 | 时间、日期、uuid | `system_prompt.rs:build 29-115`、`agent/build.rs:compose_system_prompt_mode 804-871`：**未发现** | — |
| 8 | cwd 之外的动态值 | sudo 提示（`sudo.rs:323-343`）只取决于策略；MCP 目录已排序（`mcp/ipc.rs:365`） | **未发现**每轮变化 |
| 9 | Skills 顺序 | `resources.rs:110` `read_dir` 顺序，进程内稳定 | 未发现每轮变化；跨机器可能不同，影响很小 |
| 10 | 记忆脱敏 `scrub_context` | `memory/mod.rs:147-167`：按内容确定性替换 | 未发现不稳定 |

## 6. 风险与备选方案

- **office 当前不会生效（主要风险）**：上游中转丢弃了断点。需要用户在网关侧处理：(a) 换成真正透传
  `cache_control` 的上游（api.anthropic.com、Bedrock、Vertex）；(b) 或联系中转方开启缓存。
  改为让 nanopi 对 office 走原生 `/v1/messages`（`api_kind="anthropic"`）**大概率同样无效**，
  因为请求仍会经过同一个上游中转。建议先在网关上对原生 `/v1/messages` 单独做一次冷请求，
  确认 `cache_creation_input_tokens>0` 后再切换。
- **验证干扰**：office 开启了 LiteLLM 响应缓存，重复的相同请求会被直接返回，读不到 cache_read。
  以后验证时，第二次请求应改变末尾 user 消息（前缀不变），或带上
  `cache: {"no-cache": true}` 之类绕过响应缓存的参数。
- **网关侧注入（不改客户端）**：在 LiteLLM 模型配置中加入
  `cache_control_injection_points: [{location: message, role: system}]`（§1.4），对所有客户端生效。
  它同样依赖上游透传。
- **断点超过 4 个**：上游会返回 400。LiteLLM 只在 `drop_params` 时裁剪。nanopi 应自己保证 ≤4。
- **写缓存溢价**：5 分钟 TTL 的写入按 1.25× 计价。短对话（1–2 轮）可能略亏，长 agent 循环（读 0.1×）会大幅省钱。
- **非 Claude 模型收到 `cache_control`**：部分网关或模型会 400，所以必须按模型门控。
