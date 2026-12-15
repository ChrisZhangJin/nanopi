# nanopi 拆分多 crate：依赖图、循环、分层方案与提速估算

状态：设计草案，只写了文档，没有改代码。数据对应 `feat/system-one` 上的 bb0e39a。
分析脚本和中间结果都在 `/tmp/crate-split/`，下文只写脚本名。复现方式：在该目录依次运行
`python3 depgraph.py && python3 scc.py && python3 finegraph.py && python3 layering.py && python3 churn.py && python3 agent_edits.py && python3 estimate.py`。
脚本只用 python3 标准库，不跑 cargo。

## 0. 结论先行

- **能拆，但 95% 的代码在同一个环里。** 顶层模块图里有一个 39 个模块组成的强连通分量，非测试代码 111,183 行，
  占全部 116,388 行的 95.5%。不在环里的只有 12 个小模块，合计 5,205 行。
- **断环要改的引用不多。** 按第 4 节的 7 个 crate 分层，必须断开的跨 crate 反向引用一共 23 条边、125 处。
  其中 provider→agent 一条就占 49 处（消息类型和 `Provider` trait），其余大多是 1～3 处的工具函数或常量。
- **提速有，但有限。** 按「改动 crate 加上它的所有下游都要重编」的模型，用 git 和 agent 日志里的改动频率加权估算：
  增量 `cargo check` 的中位数从 19s 降到约 15s（省 16–25%），p90 从 45s 降到约 34s。
  最明显的收益在定向测试：`cargo test -p <crate>` 只需重编一个 crate 的测试，
  `cargo test --lib x::` 从约 58s 降到约 27s。全量测试 351s、链接、切换配置造成的缓存失效、并行构建争用资源，
  这些基本没有改善（第 5 节）。
- **只改使用习惯的收益更大，而且不用等。** cargo 日志里能省的时间主要靠「先 check 后 test」「全量测试只跑一次」
  「一种配置用一个 target 目录」「限制并行」这几条规则，拆 crate 是它们之后的第二步（5.4 节）。
- 建议分 5 期做，第 1 期只拆叶子模块（`nanopi-base`）。第 1 期本身几乎不提速，目的是把 workspace、CI 和发布流程先跑通（第 6 节）。

## 1. 方法

### 1.1 解析范围（depgraph.py）

- 从 `src/lib.rs` 和 `src/main.rs` 出发，沿 `mod x;` 声明遍历整棵模块树，包括 `#[path = "..."]`，
  即 `src/wizard.rs` 和 `src/agent/loop_.rs` 里的两处。共 436 个文件，没有孤儿文件。
- 模块单位是顶层模块：`src/xxx.rs` 和 `src/xxx/` 合并算一个模块。另外把 `src/main.rs`（bin crate）记为 `main`，
  把 `lib.rs` 根上的项（只有 `build_id`）记为 `lib`。
- 识别的引用形式：
  - `crate::a::b` 的路径；
  - `use crate::{a, b::c}` 这种 use 树，按顶层逗号拆开，每个分支单独计一次；
  - 宏调用：`crate::note!` 和 `$crate::...`。`#[macro_export]` 的宏只有一个，即 `note!`，定义在
    `src/render/raw_tty.rs:183`，所以 `crate::note!` 算作对 `render` 的引用；
  - `super::`：先按文件在模块树里的位置和内联 `mod` 的嵌套深度求出父模块。结果是 **没有任何一处 `super::` 跨出顶层模块**，
    所以它只影响二级模块图（1.3 节）。
- 解析前先把注释、字符串、字符字面量和 raw string 抹成空白，避免 doc 注释里的 `crate::x` 被误算。
- bin 里的 `nanopi::x` 引用记为 `main → x`。

### 1.2 排除测试代码

- 文件级：凡是在 `#[cfg(test)]`（或 `cfg(all(test, ..))`）下声明的 `mod x;`，它对应的文件及其子树全部算测试代码。
  按文件名再核对一遍（`tests.rs`、`*_tests.rs`、`*/tests/*`），名字规则之外只多出两个文件：
  `src/mcp/manager/testing.rs` 和 `src/models/picker_integration.rs`。二者都挂在 `cfg(test)` 下，已经排除，
  反方向没有漏掉的文件。测试文件共 169 个。
- 文件内：`#[cfg(test)]` 修饰的内联项，包括 `mod tests { }`、函数、impl、static，按括号匹配排除。
  `lib.rs` 里的 `TEST_LOCK`、`test_lock()`、`ScratchPath`、`TempNanopiHome`、`ScopedEnvHome` 也在其中。
- 结论：测试代码确实已经基本迁到独立文件里了。全仓库 203,615 行，其中非测试 117,939 行，测试 85,676 行（42%）。
  下文的「行数」默认指非测试行数。

### 1.3 二级模块（mode / agent / tool）

用 `crate::mode::x::…`、`super::x`（父模块是顶层模块时）以及跨顶层模块的引用，构造一张混合粒度的图：
mode、agent、tool 拆到二级，其他模块仍按顶层算。结果在 `sub_{mode,agent,tool}.tsv`、`fine.json` 和 `fine_out.txt` 里。

### 1.4 输出文件

| 文件 | 内容 |
|---|---|
| `edges.tsv` | 边表：from、to、引用次数、最多 3 个示例位置（`file:line`） |
| `modules.tsv` | 每个模块的总行数、非测试行数、测试行数、出度、入度、依赖列表 |
| `xrefs.json` | 每一处跨模块引用：源（带二级模块）、目标符号（前三段）、位置、源码行 |
| `graph.json` | 以上内容汇总，另有各模块用到的外部 crate、`pub(crate)`、`static`、`cfg(unix)` 等计数 |
| `scc_out.txt` / `order.json` | Tarjan SCC 结果，ELS 线性序和反向边 |
| `layering_out.txt` / `layering.json` | 分层方案、违反分层的边及其符号、各 crate 的外部依赖 |
| `estimate_out.txt` | 提速估算 |
| `interface_out.txt` | 各候选 crate 被其他 crate 引用的路径（事实上的对外接口） |

## 2. 模块级依赖图

### 2.1 模块表

非测试行数、出度（依赖多少个其他模块）、入度（被多少个其他模块依赖）。按非测试行数降序排列。

| 模块 | 非测试行 | 测试行 | 出度 | 入度 |
|---|---:|---:|---:|---:|
| mode | 31,133 | 19,743 | 45 | 6 |
| agent | 14,150 | 13,105 | 25 | 22 |
| tool | 13,487 | 11,746 | 26 | 15 |
| mcp | 8,204 | 8,792 | 9 | 4 |
| provider | 6,020 | 5,014 | 17 | 17 |
| backup | 4,594 | 2,094 | 9 | 2 |
| memory | 3,640 | 955 | 11 | 6 |
| wasm | 3,306 | 2,487 | 13 | 2 |
| render | 3,050 | 2,325 | 5 | 17 |
| watchdog | 2,716 | 3,454 | 9 | 2 |
| wizard | 1,984 | 962 | 12 | 2 |
| stats | 1,908 | 1,215 | 7 | 9 |
| agent_registry | 1,623 | 693 | 9 | 6 |
| models | 1,487 | 511 | 1 | 11 |
| diagnostics | 1,452 | 516 | 3 | 6 |
| goal | 1,395 | 841 | 5 | 3 |
| main（bin） | 1,389 | 97 | 24 | 0 |
| config | 1,346 | 1,124 | 9 | 18 |
| account | 1,180 | 417 | 8 | 14 |
| session | 1,092 | 875 | 3 | 6 |
| worker_routing | 1,033 | 706 | 10 | 7 |
| background | 937 | 220 | 7 | 4 |
| archive | 712 | 702 | 3 | 5 |
| worktree | 707 | 544 | 0 | 2 |
| profile | 683 | 692 | 5 | 11 |
| discovery | 607 | 54 | 7 | 8 |
| resources | 599 | 378 | 0 | 4 |
| session_gc | 512 | 387 | 4 | 1 |
| util | 503 | 449 | 0 | 24 |
| loops | 485 | 227 | 3 | 2 |
| vendor | 483 | 341 | 4 | 6 |
| model_catalogue | 382 | 449 | 3 | 2 |
| migration | 379 | 0 | 5 | 10 |
| base | 358 | 207 | 3 | 3 |
| schedule | 356 | 173 | 3 | 3 |
| sudo | 356 | 155 | 0 | 5 |
| event | 325 | 151 | 1 | 10 |
| paths | 321 | 206 | 2 | 27 |
| plugin_send | 301 | 287 | 1 | 2 |
| keys | 296 | 243 | 0 | 2 |
| account_ui | 289 | 0 | 6 | 2 |
| net | 284 | 259 | 2 | 5 |
| settings | 276 | 281 | 3 | 2 |
| command | 270 | 136 | 1 | 3 |
| plugin_tools | 264 | 364 | 5 | 2 |
| settings_toml | 204 | 176 | 4 | 1 |
| plugin_context | 185 | 262 | 0 | 2 |
| subscriber | 166 | 166 | 2 | 3 |
| lib（根） | 162 | 210 | 0 | 3 |
| steer_ledger | 126 | 142 | 0 | 2 |
| account_gate | 121 | 120 | 4 | 3 |
| trust | 51 | 0 | 1 | 2 |
| plugin_grants | 50 | 23 | 0 | 3 |

说明：
- 协调者统计的 mode 50,876 行包含测试代码（31,133 + 19,743）。
- 跨顶层模块的非测试引用共 2,247 处，构成 339 条边。协调者统计的 4,311 处 `crate::` 包含测试代码和模块内部引用。
- 出度为 0 的叶子模块有 util、worktree、resources、sudo、keys、plugin_context、steer_ledger、plugin_grants。
  被依赖最多的是 paths（27）、util（24）、agent（22）、config（18）、provider 和 render（各 17）。

### 2.2 主要的边（引用数前 30，完整列表见 `edges.tsv`）

| 边 | 引用数 | 示例位置 |
|---|---:|---|
| tool → agent | 124 | `src/tool/agent.rs:38` |
| mode → agent | 112 | `src/mode/agent_detail.rs:26` |
| mode → agent_registry | 70 | `src/mode/agent_detail.rs:27` |
| mode → goal | 65 | `src/mode/print.rs:505` |
| mode → provider | 49 | `src/mode/account_panel.rs:391` |
| provider → agent | 49 | `src/provider/anthropic.rs:22` |
| mode → tool | 44 | `src/mode/ask_user.rs:31` |
| tool → worktree | 43 | `src/tool/agent.rs:116` |
| mode → loops | 38 | `src/mode/tui.rs:1515` |
| mode → profile | 38 | `src/mode/tui.rs:1213` |
| mode → paths | 36 | `src/mode/print.rs:213` |
| mode → account | 35 | `src/mode/account_panel.rs:17` |
| watchdog → agent | 34 | `src/watchdog/baseline.rs:245` |
| mode → diagnostics | 33 | `src/mode/tui/commands/dispatch.rs:128` |
| provider → diagnostics | 32 | `src/provider/anthropic.rs:463` |
| mode → render | 31 | `src/mode/agent_panel.rs:926` |
| agent → diagnostics | 30 | `src/agent/loop_/iterate.rs:211` |
| mode → config | 30 | `src/mode/print.rs:204` |
| agent → tool | 25 | `src/agent/build.rs:26` |
| mode → wizard | 24 | `src/mode/profile_editor.rs:41` |
| mode → background | 23 | `src/mode/print.rs:78` |
| wasm → render | 23 | `src/wasm/loader.rs:273` |
| mode → event | 22 | `src/mode/agent_panel.rs:270` |
| mode → mcp | 20 | `src/mode/print.rs:274` |
| mode → memory | 20 | `src/mode/compact_bar.rs:387` |
| agent → config | 19 | `src/agent/build.rs:97` |
| agent → render | 18 | `src/agent/brief.rs:701` |
| wizard → account | 18 | `src/wizard.rs:143` |
| background → goal | 17 | `src/background.rs:34` |
| mode → keys | 17 | `src/mode/tips.rs:12` |

### 2.3 主干图（只画 crate 分层的骨架，节点是第 4 节的候选 crate）

```mermaid
graph BT
  base["nanopi-base<br/>util models event keys sudo resources command plugin_* worktree steer_ledger<br/>5.2k"]
  core["nanopi-core<br/>paths base profile account config settings diagnostics render session stats vendor discovery …<br/>14.2k"]
  prov["nanopi-provider<br/>provider account_gate<br/>6.1k"]
  eng["nanopi-engine<br/>agent tool mcp memory goal agent_registry background watchdog wasm …<br/>53.0k"]
  bak["nanopi-backup<br/>4.6k"]
  tui["nanopi-tui<br/>mode wizard account_ui<br/>33.4k"]
  bin["nanopi (bin)<br/>main.rs 1.4k"]
  core --> base
  prov --> core
  eng --> prov
  bak --> eng
  tui --> bak
  tui --> eng
  bin --> tui
  prov -. "52（provider→agent 49 等）" .-> eng
  prov -. "2" .-> tui
  core -. "38（settings/vendor/config/session/stats→agent,tool…）" .-> eng
  core -. "16（vendor/diagnostics/account…→provider）" .-> prov
  core -. "3（stats→mode）" .-> tui
  eng -. "14（watchdog/tool/agent→mode）" .-> tui
```

实线是分层后允许的方向（只画了相邻层，跨层依赖也允许）。虚线是**当前代码里存在、拆分前必须断开**的反向引用，
数字是引用处数，完整清单见 3.4 节。

## 3. 循环依赖

### 3.1 强连通分量（scc.py → `scc_out.txt`）

Tarjan 算法跑在 51 个顶层模块上（不含 `main` 和 `lib` 根），结果：

- 一共 13 个 SCC，其中规模大于 1 的**只有一个**：39 个模块，非测试代码 111,183 行。
- 环内成员：account、account_gate、account_ui、agent、agent_registry、archive、background、backup、base、config、
  diagnostics、discovery、goal、loops、mcp、memory、migration、mode、model_catalogue、net、paths、plugin_tools、
  profile、provider、render、schedule、session、session_gc、settings、settings_toml、stats、subscriber、tool、
  trust、vendor、wasm、watchdog、wizard、worker_routing。
- 环外（无环，可以直接成为叶子 crate）：command、event、keys、models、plugin_context、plugin_grants、plugin_send、
  resources、steer_ledger、sudo、util、worktree，合计 5,205 行。

**二级模块粒度**（finegraph.py → `fine_out.txt`）：把 mode、agent、tool 拆到二级以后，最大 SCC 降到 57 个节点、75,053 行。
以下部分已经不在环里：
- `mode::tui`（18,263 行）、`mode::profile_editor`、`account_panel`、`agent_panel`、`backup_import`、`ask_user`、`model_calls`、`tips`；
- `backup`、`wizard`；
- `tool::apply_patch`、`grep`、`read`、`file_state`、`find`、`edit`、`ls`、`write`、`step_done`；
- `agent::thinking`、`names`、`difficulty`、`permission`、`context_files`。

仍在环里的 mode 部分只有 `mode::agents_strip`、`agent_detail`、`print`、`worker_pause`、`compact_bar`、`brief_watch`，
原因是下层模块反过来调用了它们的展示 helper。这说明 **mode 可以横向切开**：tui 和各个 panel 放在顶层 crate，
被下层引用的几个文件先搬下去。agent、tool 内部切不开，核心的 `agent::loop_`、`context`、`worker_timeline`、`brief`、
`tool::(root)`、`tool::agent`、`job`、`bash` 都在同一个环里，适合整体放进一个 crate。

### 3.2 双向直接依赖（最短的环，长度为 2）

最大 SCC 里有 43 对模块互相直接引用。下表列出有代表性的几对，两侧各给一个示例位置。全部清单可以用 `graph.json` 复算。

| 环 | A→B 引用数 / 示例 | B→A 引用数 / 示例 |
|---|---|---|
| agent ↔ tool | 25 `src/agent/build.rs:26` | 124 `src/tool/agent.rs:38` |
| agent ↔ provider | 5 `src/agent/loop_.rs:21` | 49 `src/provider/anthropic.rs:22` |
| agent ↔ mode | 1 `src/agent/loop_.rs:20` | 112 `src/mode/agent_detail.rs:26` |
| agent ↔ memory | 1 `src/agent/build.rs:837` | 10 `src/memory/dream.rs:20` |
| agent ↔ config | 19 `src/agent/build.rs:97` | 2 `src/config.rs:308` |
| agent ↔ wasm | 4 `src/agent/build.rs:132` | 4 `src/wasm/host.rs:12` |
| agent ↔ stats | 2 `src/agent/loop_/iterate.rs:317` | 2 `src/stats/outcome_archive.rs:7` |
| mode ↔ provider | 49 `src/mode/account_panel.rs:391` | 2 `src/provider/health.rs:141` |
| mode ↔ tool | 44 `src/mode/ask_user.rs:31` | 3 `src/tool/agent.rs:49` |
| mode ↔ watchdog | 9 `src/mode/agents_strip.rs:405` | 10 `src/watchdog/evidence.rs:26` |
| mode ↔ stats | 13 `src/mode/account_panel.rs:131` | 3 `src/stats/model_response.rs:310` |
| diagnostics ↔ provider | 4 `src/diagnostics/mod.rs:268` | 32 `src/provider/anthropic.rs:463` |
| provider ↔ vendor | 8 `src/provider/anthropic.rs:46` | 9 `src/vendor/anthropic.rs:5` |
| mcp ↔ tool | 3 `src/mcp/manager.rs:36` | 12 `src/tool/agent/child_env.rs:84` |
| session ↔ tool | 3 `src/session.rs:100` | 6 `src/tool/agent/continue_.rs:404` |
| config ↔ tool | 2 `src/config.rs:154` | 16 `src/tool/agent.rs:91` |
| account ↔ config | 1 `src/account.rs:11` | 5 `src/config.rs:19` |
| account ↔ profile | 3 `src/account.rs:19` | 3 `src/profile.rs:650` |
| paths ↔ profile | 1 `src/paths.rs:139` | 3 `src/profile.rs:471` |
| base ↔ paths | 3 `src/base.rs:73` | 1 `src/paths.rs:26` |
| stats ↔ watchdog | 2 `src/stats.rs:22` | 13 `src/watchdog/baseline.rs:221` |

### 3.3 「反向」引用最少的线性序

用带权的 Eades–Lin–Smyth 启发式求反馈边集，得到环内 39 个模块的一个自底向上排序：

`diagnostics goal schedule paths session render net vendor discovery base migration account settings config profile loops background stats account_gate worker_routing subscriber plugin_tools mcp agent memory wasm archive agent_registry watchdog provider trust tool account_ui wizard settings_toml session_gc model_catalogue backup mode`

在这个序下，反向边（下层引用上层）共 58 条、179 处，正向引用 1,681 处。58 条反向边里有 27 条只有 1 处引用，
被引用最多的反向边是 agent→tool（25）、settings→agent（14）、wasm→tool（12）、watchdog→mode（10）。
这只是一个纯数学上的最小化结果：例如它把 goal、schedule 排在很低的位置，并不符合语义。
实际分层（第 4 节）按语义把模块归成 7 组，组内的环不用断，所以只剩 23 条、125 处跨组反向引用（3.4 节）。

### 3.4 建议先断开的边（按第 4 节分层，共 23 条、125 处）

位置只列第一处，完整列表见 `layering_out.txt` 和 `xrefs.json`。「办法」一栏的含义：
**下沉**指把类型或函数移到下层 crate（原位置保留 `pub use` 重导出，调用方不用改）；**注入**指改成 trait 或回调，由上层注册；
**上移**指把函数移到调用方所在的层。

| # | 边（层） | 处 | 引用的符号 / 位置 | 办法 |
|---|---|---:|---|---|
| 1 | provider→agent（provider→engine） | 49 | `agent::context::{Context, ContextMessage, ContentBlock, AssistantBlock}` `src/provider/anthropic.rs:22`；`agent::loop_::Provider` trait `src/provider/anthropic.rs:437`；`agent::worker_timeline::{SpanGuard, Outcome, Fields}`、`loop_::timeline_turn` `src/provider/sse.rs:268`；`agent::thinking::{supports_vision, uses_effort}` `src/provider/anthropic.rs:184` | 下沉：`agent/context.rs`（236 行）和 `Provider` trait 移到 `nanopi-core::llm`（或独立的 `nanopi-types`）；`agent/thinking.rs`（376 行，只依赖 models）整体下沉；worker_timeline 的写入口改成注入（core 里放一个 `trait TimelineSink` 和全局注册表，engine 启动时注册） |
| 2 | provider→memory（provider→engine） | 2 | `memory::DisclosureGuard` `src/provider/mod.rs:511`（`provider::build` 给每个 provider 都包一层） | 上移：把包装这一步移到调用方（engine 里的 `build_provider`），或把 guard 注入成 `fn(Box<dyn Provider>) -> Box<dyn Provider>` 钩子 |
| 3 | provider→mode（provider→tui） | 2 | `mode::agents_strip::{sanitize, redact}` `src/provider/health.rs:141`、`src/provider/mod.rs:371` | 下沉：`mode/agents_strip/text.rs`（138 行）和 `redact.rs`（213 行）是纯字符串处理，移到 `util::text` |
| 4 | provider→tool | 1 | `tool::normalize_tool_name` `src/provider/openai.rs:241` | 下沉到 util 或 core::llm |
| 5 | settings→agent（core→engine） | 14 | `agent::hook::{validate_hooks, retired_hook_key_error}`、`agent::loop_::HooksConfig` `src/settings.rs:18,228` | 下沉：hook 的配置类型和校验（`HookConfig`、`HookEvent`、`validate_hooks`）拆到 `core::hook_config`，执行逻辑留在 agent |
| 6 | vendor→agent（core→engine） | 8 | `agent::thinking::{ThinkingLevel, supports_thinking, write_anthropic}` `src/vendor/anthropic.rs:4` | 与 #1 一起，thinking 下沉以后自然消失 |
| 7 | vendor→provider（core→provider） | 9 | `provider::ApiKind` `src/vendor/anthropic.rs:5` | 下沉：`ApiKind`（`src/provider/mod.rs:390`）移到 core；或者把 vendor 整体移到 nanopi-provider（vendor 被 core 里的 discovery、memory 引用，需要一起看） |
| 8 | diagnostics→provider | 4 | `provider::scrub_error_text` `src/diagnostics/mod.rs:268`（`pub(crate)`，`src/provider/mod.rs:353`） | 下沉到 util 或 diagnostics |
| 9 | account→provider、discovery→provider | 2 | `provider::{ApiKind, effective_kind}` `src/account.rs:12`、`src/discovery.rs:16` | 与 #7 一起，`ApiKind` 和 `effective_kind` 下沉 |
| 10 | config→provider | 1 | `provider::HEADER_TIMEOUT` `src/config.rs:621` | 常量下沉到 config |
| 11 | config→tool | 2 | `tool::ExecutionMode` `src/config.rs:154`；`tool::ToolRegistry::standard` `src/config.rs:1156` | `ExecutionMode` 下沉；`standard()` 只是用来取内置工具名，改成在 base 里放一张常量表 |
| 12 | config→agent | 2 | `agent::difficulty::Difficulty` `src/config.rs:308`；`agent::hook::retired_hook_key_error` `src/config.rs:1223` | `agent/difficulty.rs`（56 行，无依赖）下沉；后者同 #5 |
| 13 | config→worker_routing | 1 | `worker_routing::DEFAULT_AUTO_EXPLORE` `src/config.rs:965` | 常量下沉 |
| 14 | settings_toml→agent | 2 | `agent::permission::TrustLevel`、`agent::thinking::ThinkingLevel` `src/settings_toml.rs:14` | `permission.rs`（59 行）和 thinking 下沉 |
| 15 | session→tool（core→engine） | 3 | `tool::ImageAttachment` `src/session.rs:100`；`tool::file_state::atomic_write` `src/session.rs:814` | `atomic_write` 本来就是 `util::fsx` 的重导出，直接改成用 util；`ImageAttachment`（`src/tool/mod.rs:288`）下沉到 core |
| 16 | base→background | 2 | `background::{list_in, is_running}` `src/base.rs:213` | 注入：base 只需要一个「后台任务是否在跑」的回调；或者把这个函数上移到 background |
| 17 | stats→mode | 3 | `mode::agents_strip::display_safe` `src/stats/model_response.rs:310` | 与 #3 一起下沉到 `util::text` |
| 18 | stats→agent | 2 | `agent::brief::{front_matter_get, read_cache_sample}` `src/stats/outcome_archive.rs:7` | `front_matter_get`（`src/agent/brief.rs:762`）是纯文本解析，非测试代码里被 agent_registry、tool、mode、stats、watchdog 共 23 处引用，下沉到 util；`read_cache_sample` 跟着下沉，或把 outcome_archive 上移到 engine |
| 19 | stats→watchdog | 2 | `watchdog::{repo_name, format_hms}` `src/stats.rs:22` | 两个纯函数下沉到 util |
| 20 | watchdog→mode（engine→tui） | 10 | `mode::agents_strip::{ProviderState, display_safe, read_tail_lines, truncate_to_width, worker_cwd}`、`mode::agent_detail::{collect_rows, panel_lines, LineKind}` `src/watchdog/evidence.rs:26,274` | watchdog 实际在用 agent_detail 的数据收集：把 `agent_detail` 的「收集行」部分和 `agents_strip` 的数据结构下沉到 engine（例如 `engine::view_model`），tui 只保留渲染 |
| 21 | tool→mode | 3 | `mode::print::JsonEnvelope` `src/tool/agent.rs:49`；`agents_strip::{sanitize, redact}` `src/tool/job.rs:434` | `JsonEnvelope` 是 print 模式的输出协议，worker 子进程靠它通信，下沉到 engine 或 core；其余同 #3 |
| 22 | agent→mode | 1 | `mode::worker_pause::{resume_prompt, WorkerPause}` `src/agent/loop_.rs:20`（`mode/worker_pause.rs`，122 行） | 整个文件下沉到 engine（它不画任何 UI） |
| 23 | （分层之外的组内环） | — | engine 内部的 agent↔tool、agent↔mcp、agent↔memory、agent↔wasm 等不用断 | 放在同一个 crate 里 |

要做的事情可以归纳为五类：
- 把 `agent::context`、`Provider` trait、`thinking`、`difficulty`、`permission` 和 `ApiKind` 下沉成一个「LLM 公共类型」模块；
- 把 sanitize、redact、display_safe、front_matter_get、repo_name、format_hms 这些纯文本函数下沉到 util；
- hook 的配置和校验下沉；
- worker_timeline、DisclosureGuard、background 三处改成注入；
- watchdog 用到的 view model 从 mode 下沉。

这些都是机械性的移动，代码逻辑基本不用改，但会碰到 70 个左右的 `use` 行。

## 4. 分层拆分方案（layering.py → `layering_out.txt`）

### 4.1 布局

协调者的草案是 util → core → render/mcp/provider → agent/tool → tui → bin。对照数据后做了三处修正：

- **render 不能单独成 crate，要并进 core。** render 依赖 diagnostics、models、event、session、util，
  它自己又被 17 个模块依赖。`note!` 宏也定义在 render，非测试代码里有 84 处使用，分布在 17 个模块里。
  如果把 render 单独放到 core 上面一层，stats、diagnostics、vendor 这些 core 成员就得反过来引用它。
- **mcp 不能和 provider 同层，要和 agent、tool 放在一起。** mcp 和 tool 双向依赖（3 处 / 12 处），
  mcp 和 agent 也双向依赖（2 / 2），mcp 还用到 `agent_registry::ChildGuard`。要把它放到 provider 那一层，
  就得先断开 `tool::agent::child_env` 对 `mcp::ipc` 的依赖，而 child_env 本来就是 worker 和 mcp 的交界处，硬拆收益不大。
- **agent 和 tool 不拆开。** 两者互相引用 25 / 124 处。`tool::agent`（5,800 行，负责 worker 调度）实际上就是 agent 的一部分，
  在二级模块图里它们也在同一个环里。

| crate | 成员模块 | 非测试行 / 含测试 | 依赖的 crate（引用数） | 先断开的引用（3.4 节编号） |
|---|---|---|---|---|
| `nanopi-base` | util、models、event、steer_ledger、keys、sudo、resources、command、plugin_context、plugin_grants、plugin_send、worktree | 5,205 / 8,486 | 无 | 无（本来就不在环里） |
| `nanopi-core` | paths、base、trust、net、diagnostics、profile、account、migration、config、settings、settings_toml、discovery、vendor、model_catalogue、session、render、stats；另加从上层下沉来的 llm 类型、thinking、hook 配置、`util::text` | 14,218 / 23,565（下沉后约 15.5k） | base(33) | #5–#19 |
| `nanopi-provider` | provider、account_gate | 6,141 / 11,275 | core(76)、base(9) | #1–#4 |
| `nanopi-engine` | agent、tool、mcp、memory、goal、schedule、loops、background、archive、agent_registry、session_gc、subscriber、plugin_tools、worker_routing、watchdog、wasm（feature） | 52,986 / 98,004 | provider(40)、core(262)、base(156) | #20–#22 |
| `nanopi-backup` | backup | 4,594 / 6,688 | engine(14，来自 memory、mcp)、core(17)、base(4) | 无 |
| `nanopi-tui` | mode、wizard、account_ui | 33,406 / 54,111 | engine(451)、core(319)、base(104)、provider(61)、backup(7) | 无 |
| `nanopi`（bin + lib 门面） | `main.rs`、`build.rs`、`build_id()`；`lib.rs` 只负责 `pub use` 重导出 | 1,389 + 162 | 全部 | 无 |

**对外接口**（interface.py → `interface_out.txt`）：统计其他 crate 对本 crate 的引用，按路径计数，结果就是每个 crate 事实上要导出的 `pub` 接口。

| crate | 被其他 crate 引用的处数 / 不同的路径数 | 最常用的接口 |
|---|---|---|
| nanopi-base | 306 / 88 | `event::{Usage, CacheSample}`、`util::{uuid, time, text, fsx}`、`models::{fmt_tokens, is_frontier}`、`worktree::{Worktree, WorktreeOutcome}`、`keys::ActionId`、`command::{CommandAction, PluginCommand}`、`plugin_grants::PluginGrants` |
| nanopi-core | 673 / 138 | `note!`(72)、`paths::nanopi_home`(36)、`diagnostics::{Label, Metric}`、`stats::{outcome, tool_durations}`、`profile::current`、`render::notice`、`account::{AccountStore, ResolvedEndpoint}`、`session::SessionEntry`、`config::Config`、`vendor::Vendor`、`migration::publish` |
| nanopi-provider | 117 / 23 | `ApiKind`(29，下沉到 core 后就不再出现在这里)、`health`、`latency`、`balance`、`build`/`build_pinned`、`Diagnostic`、`ErrorKind`、`Cause`、`effective_kind`、`account_gate::disabled_reason` |
| nanopi-engine | 555 / 154 | `agent_registry::global`(38)、`agent::{worker_timeline, brief, loop_, build, hook}`、`tool::{agent, ask_user, ToolSource}`、`mcp::manager`、`loops::take_wakeup`；`agent::thinking`、`context` 下沉以后会转到 core |
| nanopi-backup | 7 / 3 | `backup::cli`、`NO_SECRETS_NOTE` |
| nanopi-tui | 19 / 4（全部是要断开的反向引用） | 拆分后对内只剩 `mode::{tui, print}` 的入口，供 bin 调用 |

备选方案：engine 有 53k 行，还是偏大。第 4 期之后可以再考虑两种拆法：
- 把 tool 里的「叶子工具」拆成 `nanopi-tools-fs`，包括 apply_patch、grep、read、find、edit、ls、write、file_state，合计约 2.4k 行，在二级图里已经不在环内；
- 或者把 mcp（8.2k 行）单独拆出去。前提是先断开 `tool::agent → mcp::ipc` 和 `mcp → tool::{Tool, ToolRegistry}` 两处，其中 `Tool` trait 可以和 #1 一起下沉。

这件事留给用户定（第 7 节）。

### 4.2 外部依赖的归属

统计方法：看每个模块里是否出现 `xxx::` 或 `use xxx`，结果在 `graph.json` 的 `ext` 字段。

| 外部 crate | 用到它的模块 | 归属 crate |
|---|---|---|
| ratatui | render、mode、provider（只有 `src/provider/balance.rs:676` 用了 `Color`） | core、tui；provider 那一处建议改成返回自定义的颜色枚举，这样 provider 就不用依赖 ratatui |
| crossterm | keys、render、backup、mode、wizard | base、core、backup、tui |
| rusqlite（bundled，C 代码编译最慢） | stats | core。它是外部依赖，改 core 的代码不会让它重编 |
| reqwest、hickory-resolver | net、discovery、provider、mcp、wasm、wizard | core、provider、engine、tui |
| wasmtime（可选） | wasm | engine。feature `wasm` 放在 engine，tui 和 bin 用 `wasm = ["nanopi-engine/wasm"]` 往下传 |
| ring、zeroize、miniz_oxide | agent、memory、watchdog、backup、mode | engine、backup、tui |
| toml_edit | account、migration、profile、settings_toml、memory、backup、wizard | core、engine、backup、tui |
| clap | main | 只有 bin |
| async-trait | provider、agent、tool、mcp、memory、loops、schedule、wasm | provider、engine；`Provider` trait 下沉以后 core 也要依赖它 |
| libc（`cfg(unix)`） | 13 个模块 | 每个 crate 各自写 `[target.'cfg(unix)'.dependencies]` |

版本和 feature 统一写在 `[workspace.dependencies]` 里，各 crate 用 `xxx.workspace = true` 引用。
Cargo 会把各 crate 打开的 feature 取并集，所以最终链接进二进制的依赖集合不变。

### 4.3 限制拆分的细节

- **`pub(crate)` 可见性。** 非测试代码里 `pub(crate)` 约 640 处：engine 292、tui 149、provider 98、backup 44、core 43、base 11。
  被其他 crate 引用的那部分要改成 `pub`，例如 `provider::scrub_error_text`、`mode::agents_strip::{sanitize, redact, display_safe}`、
  `memory::DisclosureGuard`、`pub(crate) mod worker_pause`；只在本 crate 内使用的保持不变。
  这些都可以靠编译器报错逐个修，但数量不少。`pub(super)` 约 800 处，都在模块内部，不受影响。
- **`crate::` 路径。** 移进新 crate 的模块里，引用其他 crate 的 `crate::x` 要改成 `nanopi_core::x`。
  省事的做法是在每个 crate 的根上 `pub(crate) use nanopi_core::{paths, config, …};`，这样原来的 `crate::paths::…` 不用改，
  每期的 diff 主要集中在 `lib.rs` 和 `Cargo.toml`；以后再逐步改成显式路径。
- **宏 `note!`。** 它展开成 `$crate::render::raw_tty::note(...)`，`$crate` 会解析到定义宏的 crate（core），
  所以在下游使用没有问题。原来写 `crate::note!` 的地方，在各 crate 根上加 `pub(crate) use nanopi_core::note;` 就能继续用。
- **全局 static。** 非测试代码里约 80 个 static，例如 `agent_registry::GLOBAL`（`src/agent_registry.rs:1578`，
  在 mode 的 15 个文件、tool 的 6 个文件、background、main 里使用）、`mcp::ipc::GLOBAL`（`src/mcp/ipc.rs:873`）、
  `worker_timeline::writer::GLOBAL`（`src/agent/worker_timeline/writer.rs:125`）。
  一个 static 只存在于定义它的 crate，拆分后不会出现两份，只要别在两个 crate 里各定义一次就行。
  但 #1 把 worker_timeline 改成注入以后，「谁负责注册」就成了运行时的约定，必须在 bin 的启动路径里显式初始化，否则数据会悄悄丢失。
- **`#[cfg(unix)]`。** 约 150 处，大部分在 engine（82）和 tui（29）。每个 crate 各自处理即可，不妨碍拆分。
  Windows 交叉检查要改成 `--workspace`。
- **feature `wasm`。** 代码里带 `cfg(feature = "wasm")` 的只有 lib.rs、agent/build.rs、mode/tui.rs、mode/tui/event_loop.rs、
  mode/tui/actions/handle.rs 这几处，所以 engine 和 tui 都要声明这个 feature，bin 再往下传。
  plugin_*、command、subscriber 这些接缝模块本来就是按「不带 cfg」设计的，放进 base 正合适。
- **build.rs 和 `build_id()`。** build.rs 生成 `NANOPI_COMMIT` 和 `NANOPI_BUILD_DATE`，在 `lib.rs:371` 的 `build_id()` 里读取，
  调用方是 `diagnostics/mod.rs:381` 和 `mode/tui.rs:1356`。
  **不能把 build.rs 放进 core**：commit 号每次提交都会变，core 的指纹也就跟着变，所有下游都得重编，提速就全没了。
  正确做法是 build.rs 和 `build_id()` 都留在 bin，diagnostics 和 tui 改成读取一个由 bin 在启动时写入的 `OnceLock<&'static str>`。
  另外，`env!("CARGO_PKG_VERSION")` 有 4 处（mcp/client.rs、mode/tui.rs、model_catalogue.rs、backup），
  所有 crate 统一用 `version.workspace = true` 就能保证值不变。
  还有两处按相对路径引用文件，移动后要改路径：`include_str!("../VERSION")`（main.rs）和 `include_bytes!("../../assets/nanopi-logo.png")`（`mode/inline_image.rs:16`）。
- **测试辅助。** `lib.rs` 里 `#[cfg(test)]` 的 `TEST_LOCK`、`test_lock()`、`ScratchPath`、`TempNanopiHome`、`ScopedEnvHome`
  被 42 个文件用到，这些文件分布在 22 个模块里。`cfg(test)` 只在本 crate 自己的测试编译里生效，跨 crate 拿不到。
  需要新建一个 `nanopi-testutil`，作为各 crate 的 dev-dependency；或者在 base 里加一个 `test-support` feature。
  拆分后每个 crate 的测试是独立进程，`TEST_LOCK` 本来只在单个进程里起作用，所以每个 crate 各有一把锁就行。
  但要注意，修改 `NANOPI_HOME` 这类进程级环境变量的测试，仍然只能在同一个进程内互斥。
- **集成测试。** `tests/*.rs` 共 15 个，其中 8 个用到了 `nanopi::` 公开 API，用得最多的是 agent（19 处）、tool（12）、plugin_send（8），
  其余是 util、wasm、provider、config、account 等。`nanopi` lib 要保留为门面，
  用 `pub use nanopi_engine::{agent, tool, …}` 把原来的模块路径全部重导出，集成测试就不用改。
  另外 7 个是启动二进制的端到端测试，不受影响。

## 5. 提速估算（estimate.py → `estimate_out.txt`）

### 5.1 模型

- **重编范围。** 改了 crate C 里的某个文件之后，C 本身和 C 的所有下游都要重新跑 rustc，check 和 test 构建都是这样；
  C 的上游直接复用缓存。单 crate 的时候，范围永远是 100%。
  按非测试行数计算「重编占比」= (C + C 的所有下游) / 全部非测试行；test 构建用含测试的行数算。
- **权重。** 用两个独立来源估计各模块被改动的频率（`churn_out.txt`、`agent_edits_out.txt`）：
  - `git log -300 --name-only`（churn.py）：197 个提交改了 `src/*.rs`。按「提交 × 被改的非测试顶层模块」计数，
    mode 117、tool 80、agent 70、provider 38、mcp 36、config 29、agent_registry 26、lib 26、main 22、worker_routing 21……
    改得最多的文件是 `mode/tui.rs`（97 次）、`tool/agent.rs`（51）、`mode/agents_strip.rs`（33）、`tool/mod.rs`（32）、`agent/loop_.rs`（30）。
  - agent 日志（agent_edits.py，扫描 `.nanopi/agents/*/a*/transcript.jsonl` 里 edit、write、apply_patch 的调用）：
    有 153 次修改了非测试源码，按模块分是 mode 37、tool 22、agent 21、agent_registry 14、stats 11。
- **时间。** t = a + b × 占比，其中 a 是与代码量无关的固定开销（cargo 启动、指纹检查、依赖解析、写 rmeta），取 4–8 s；
  b 用现在单 crate 下的实测值（占比 100%）标定。

| crate | 自身占比 | 改它时的重编占比（check） | 下游 |
|---|---:|---:|---|
| nanopi-base | 4.4% | 100% | 全部 |
| nanopi-core | 12.1% | 95.6% | 除 base 外全部 |
| nanopi-provider | 5.2% | 83.5% | engine、backup、tui、bin |
| nanopi-engine | 44.9% | 78.3% | backup、tui、bin |
| nanopi-backup | 3.9% | 33.4% | tui、bin |
| nanopi-tui | 28.3% | 29.5% | bin |
| bin | 1.2% | 1.2% | — |

按改动频率加权后，每次修改平均需要重编：git 口径 **72.6%**，agent 口径 **68.4%**。改动最多的 engine 和 core 恰好处在中下层，
所以下游的量仍然很大。

### 5.2 结果

| 场景 | 现状（实测） | 拆分后（估算） | 依据 |
|---|---:|---:|---|
| 小改动后增量 check/build，中位数 | 19 s | 14–16 s（−16～−25%） | 加权占比 68–73% × (19−a) + a |
| 同上，p90 | 45 s | 32–35 s（−23～−29%） | 同上 |
| test 构建，中位数 | 35 s | 25–28 s（−21～−28%） | 同上，按含测试行数算 |
| 定向测试 `cargo test --lib x::` → `cargo test -p <crate>` | 58 s（纯调用中位数；其中编译约 44 s，取自 `test_norun`） | 约 26–27 s | `-p` 只重编被改 crate 的测试目标，测试行数占比 28–30%；14 s 的运行和链接不变 |
| 全量测试 `--test-threads=1` | 351 s | 基本不变（编译部分略降） | 主要是串行执行测试的时间，见 5.3 |

几点说明：
- 这是**上限**。单 crate 本来就开了增量编译（dev profile），rustc 的查询缓存已经能跳过很多没变的东西，
  只是类型检查、借用检查这些前端阶段做得比较粗，往往需要重跑整个 crate。所以真实的单 crate 耗时并不是完全按行数线性增长。
  拆分后能省的，是下游 crate 和上游 crate 之间的那部分重复工作，实际收益可能比上表的估计低。
  落地前建议在第 2 期结束后实际测一次（第 6 节），再决定要不要继续拆。
- 定向测试这一项最可靠。现在改 tui 里的一行，也要重编整个 lib 的测试目标（约 20 万行，含 8.5 万行测试）；
  拆分后只需要编 tui 一个 crate 的测试。cargo 日志里定向测试（test_lib_filter）一共 271 min，是耗时最多的一类，
  占全部 cargo 时间（732 min）的 37%。
- 第 1 期只拆 `nanopi-base`：改动落在 base 之外时，仍要重编 95.6% 的代码，可变部分最多省 4.4%，基本测不出来。
  第 1 期的价值在于把 workspace 结构、CI 和发布流程先跑通。

### 5.3 拆分帮不上的地方

- **链接。** 一个 bin 和 15 个集成测试二进制都要链接全部代码。crate 拆得越多，参与链接的 rlib 越多，链接时间不会降。
  `test_target`（`cargo test --test <name>`）的中位数 178 s，主要花在编译和链接集成测试二进制上，这部分基本不变。
  release 的 LTO 加 `codegen-units = 1` 依然是对整个程序做优化，构建时间不会变。
- **串行测试。** 全量测试 351 s 的大头是 `--test-threads=1` 下 1,500 多个测试一个接一个地跑，拆 crate 不改变这一点。
  如果每个 crate 的测试彼此独立（各自一个进程，各有一把 `TEST_LOCK`），理论上可以去掉全局的 `--test-threads=1`，
  但前提是先查清楚哪些测试改了进程级状态（`NANOPI_HOME`、cwd、环境变量）。这和拆分是两件事。
  `cargo-nextest` 会把每个测试放到单独的进程里并行跑，天然避开进程内的互斥问题，可能是收益最大的一项改动（本机没装，本次也没有安装）。
- **切换配置造成的缓存失效。** 231 次构建里有 96 次是在同一个 target 目录里切换了 features、target 或 RUSTFLAGS。
  拆分后的情况：`--features wasm` 只会改变 engine、tui、bin 的指纹，base、core、provider 不受影响，
  这部分可以少重编约 21% 的代码；改 RUSTFLAGS 仍然会让所有 crate 和外部依赖全部重编。所以这项帮助很小，根治办法还是按规则 4 分开 target 目录。
- **并行构建争用资源。** 多个 agent 同时编译时，check 的耗时会被拉长约 4 倍（中位数从 15 s 涨到 62 s）。这是 CPU 不够用造成的，拆分本身解决不了。
  拆分后 rustc 可以并行编译互不依赖的 crate，但这个分层几乎是一条链（base→core→provider→engine→{backup}→tui），
  能同时编的只有很少一部分，所以冷编译的并行度提升不大。
- **冷编译和 lockfile 变化。** 外部依赖的编译时间不变，rusqlite 的 C 代码、wasmtime、reqwest 和 rustls 都一样。

### 5.4 和「只改习惯」比较

数据来自 `/tmp/cargo-skill/summary_out.txt`：cargo 调用一共 732 min。`rust-cargo-speed` 这个 skill 的几条规则能直接省下的时间：

| 来源 | 现状 | 规则 | 可省 |
|---|---|---|---|
| 重复跑全量测试 | 3 个 agent 多跑了 4 次 | 规则 3：全量测试只跑一次 | 约 19 min |
| `cargo test -- --list` | 61 min | 规则 3：不要用 `--list` 来对比 | 大部分 |
| 并行构建争用 | check 中位数 15 s → 62 s，4 个任务超时一共损失 300 min | 规则 5：限制 `CARGO_BUILD_JOBS`、一个构建用一个目录 | 几十到几百 min |
| 中间步骤跑 test 而不是 check | 定向测试 58 s，check 11 s | 规则 1、2 | 每轮约 45 s |
| 切换配置 | 96/231 次构建发生了切换 | 规则 4 | 每次切换省一次重编 |

拆 crate 能省多少，可以这样估：增量 check 每次省 3–5 s；定向测试每次省约 30 s；test_lib_filter 总共 271 min，按 55% 算约省 150 min。
这只是在已经遵守上述规则的前提下的额外收益，而且要付出第 6 节的改造成本。
**结论：先落实习惯，它不用改代码，效果立刻就能看到，而且省得更多。拆 crate 是第二步，主要用来缩短定向测试和编辑-检查循环的耗时。**

## 6. 分期实施计划

所有阶段遵循同一套原则：
- **不改行为**，只移动代码和改可见性；
- 每期结束时外部 API（`nanopi::xxx` 路径）、二进制的行为和测试名都保持不变；
- 每期是一个独立的 PR，可以单独回退；
- 改动期间别的 agent 会继续改代码，所以每期都要先把冲突面最小化，并在 brief 里写明哪些目录被冻结。

验证用同一套命令（一个后台任务里跑完）：`cargo fmt --all -- --check && cargo check --workspace --all-targets && cargo check --workspace --all-targets --features wasm && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace --all-targets -- --test-threads=1`，
另外再跑一次 Windows 交叉检查和 `make` 的 musl 构建，对比二进制大小。

| 期 | 内容 | 改动量（估） | 验证 | 回退 |
|---|---|---|---|---|
| 1 | 建 workspace：根 `Cargo.toml` 改成 `[workspace]` 加 `[workspace.dependencies]`，原 crate 移到 `crates/nanopi`（或留在根目录作为 package）。拆出 `nanopi-base`（12 个无环模块，5.2k 行）和 `nanopi-testutil`。原 crate 根上 `pub use nanopi_base::{util, models, event, …};`，所有 `crate::util::…` 不用改 | 约 15 个文件：移动 12 个模块，改 `lib.rs`、两个 `Cargo.toml`，把 `pub(crate)` 改成 `pub` 约 11 处 | 上面那套命令；`cargo tree -e features` 对比 feature 并集；musl 二进制大小相差不超过 1% | revert 这个 PR（移动用 `git mv`，历史不会断） |
| 2 | 断开 #5–#19（core 层的反向引用）：把 llm 类型、thinking、difficulty、permission、ApiKind、hook 配置、`util::text`、front_matter_get 下沉；build_id 改为运行时注入。仍然是单 crate，只做模块内的移动 | 约 40 个文件，主要是改 `use` 行；每个下沉点在原位置保留 `pub use`，调用方不用改 | 同上，加上 depgraph.py 复算：core 那组模块不再引用 provider、engine、tui | 按符号逐个 revert |
| 3 | 拆出 `nanopi-core`，加上 #1–#4，拆出 `nanopi-provider`。这里有两处要改成注入：worker_timeline 和 DisclosureGuard | 约 60 个文件，`pub(crate)`→`pub` 约 140 处 | 同上；另外跑 `tests/provider_sse_wire.rs`、`print_mode_e2e.rs`，用真实网关做一次冒烟（可选） | revert PR；第 2 期的下沉保持不变 |
| 4 | 断开 #20–#22（watchdog、tool、agent 对 mode 的引用），拆出 `nanopi-engine`、`nanopi-backup`、`nanopi-tui`，原 crate 只剩门面和 bin | 约 80 个文件，`pub(crate)`→`pub` 约 400 处，这一期最大 | 同上；在 TUI 里手动走一遍：agents 面板、watchdog、`/reload`；跑 `tui_signal_e2e`、`agent_spawn`、`wasm_plugin_integration` | revert PR |
| 5（可选） | 测完第 4 期的实际收益后再决定：拆 `nanopi-tools-fs` 或 `nanopi-mcp`，引入 nextest，审计测试的进程级状态，看能否去掉 `--test-threads=1` | 视情况 | — | — |

**第 2 期结束、拆第 3 期之前的检查点**：在一个干净的 target 目录里，对 tui、engine、core 各改一行，测 `cargo check` 和 `cargo test -p` 的耗时，
和单 crate 下的同样操作对比。如果省下的时间明显低于 5.2 节的估计（例如增量 check 省不到 2 s），就停在这里，
第 2 期的「下沉」本身已经让代码更干净了，不算浪费。

### 6.1 风险

- **和并行开发冲突。** 第 3、4 期会动几百个文件的 `use` 行和可见性，与同时工作的 agent 冲突的概率很高。
  缓解办法：每期在 agent 空闲时一次性合入；靠 `crate::` 兼容重导出把 diff 尽量集中在 `lib.rs` 和 `Cargo.toml`；先合并第 2 期的纯移动改动。
- **注入导致的运行时回归。** worker_timeline、DisclosureGuard、background 改成注册制以后，漏注册不会在编译期报错，只会在运行时悄悄失效，
  比如 timeline 不再写入，或者 memory 的泄露检查不再生效。DisclosureGuard 是安全相关的，**必须加测试**：
  测 `provider::build` 返回的对象一定经过了 guard，或者干脆采用「上移到调用方」的方案，让类型系统来保证。
- **可见性扩大。** 把 `pub(crate)` 改成 `pub` 以后，这些内部 API 就从 `nanopi` 门面暴露出去了。
  如果在意 crates.io 上的公开 API，可以给它们加 `#[doc(hidden)]`，或者门面只重导出原来已经是 `pub` 的路径。
- **测试辅助拆分。** `TEST_LOCK` 原来在一个进程里串行化所有改 `NANOPI_HOME` 的测试。拆 crate 以后，每个 crate 的测试是单独的进程，
  在 `--test-threads=1` 下仍然是串行的；但如果以后去掉 `--test-threads=1`，或改用 nextest，就需要重新审计一遍。

### 6.2 对用户可见的影响

- **二进制大小。** release profile 用的是 `lto = true`、`codegen-units = 1`，链接期会对整个程序做跨 crate 优化，
  理论上和单 crate 的结果相同，预计相差不超过 1%。每期都要用 `make` 构建 musl + UPX 版本，并和上一个发布版本比较大小。
- **发布流程。** `Makefile` 里的 `BIN_SRC := target/$(TARGET)/release/nanopi` 不受影响，workspace 的 target 目录还在根目录下。
  `release.yml` 里的 `cargo build --release --target … ${{ matrix.features }}` 需要在根目录执行，并且要指定包：
  如果根目录是虚拟 manifest，就得加 `-p nanopi`；`--features wasm` 也要写成 `--features nanopi/wasm` 或放到 bin crate 上。
  `cargo ndk` 和 `cross` 同理。`ci.yml` 里的 `cargo check --all-targets` 要加 `--workspace`。
- **crates.io。** 现在的 `Cargo.toml` 带有 crates.io 的元数据和 `exclude` 列表。拆分后如果还要发布到 crates.io，
  就得把 6 个子 crate 按依赖顺序逐个发布，而且发布不可撤销；或者把子 crate 标成 `publish = false`，
  只在 GitHub Release 上发二进制（`cargo install nanopi` 这条路就断了）。这需要用户决定。
- **版本号。** 建议所有 crate 共用一个版本号，在 `[workspace.package]` 里写 `version = "0.19.0"`，各 crate 用 `version.workspace = true`。
  这样 `VERSION` 文件、`env!("CARGO_PKG_VERSION")` 的 4 处使用、发布 tag 都只需要维护一处。
- **build.rs 的 `-dirty` 判断。** `SOURCE` 列表里的 `src` 路径要改成 `crates/`，否则移动后提交号会一直判断为 dirty 或一直不是 dirty。

## 7. 需要用户拍板的事项

1. **要不要拆？** 先落实 `rust-cargo-speed` 的习惯规则，它不用改代码，省得也更多（5.4 节）。拆 crate 是第二步，收益估计是：增量 check 省 16–25%，定向测试省一半左右，全量测试不变。
2. **做到哪一期？** 建议先做第 1 期（只拆 base）和第 2 期（单 crate 内部下沉，代码更干净），在检查点实测之后，再决定要不要做第 3、4 期。
3. **crates.io 发布策略**：6 个子 crate 全部发布，还是标 `publish = false` 只发二进制，还是暂时不拆、维持单 crate 发布。
4. **目录布局**：子 crate 放 `crates/*`，根目录做虚拟 manifest（需要改 Makefile 和 release.yml 里的 `-p`）；还是根目录仍是 `nanopi` package，再加 `[workspace] members = ["crates/*"]`（发布流程改动最少）。
5. **engine 要不要继续拆**（53k 行）：拆 `nanopi-tools-fs` 或 `nanopi-mcp`，代价是多断开 2–3 条引用。
6. **DisclosureGuard 的断法**：用注入（改动小，但运行时才能发现漏注册），还是把包装上移到调用方（类型安全，但要改所有调用 `provider::build` 的地方）。
7. **改动窗口**：第 3、4 期会和正在进行的开发大面积冲突，需要选一个其他 agent 都停下来的时间窗口来合入。
8. **要不要单独立项引入 `cargo-nextest`，并审计测试里的进程级状态**：这和拆 crate 无关，但对全量测试 351 s 的帮助可能比拆分更大。

## 9. 实测（2026-12-15）

目的：在隔离副本上实测 `rust-cargo-speed` 的习惯，以及单 crate 内按模块的增量耗时，给「要不要拆 crate」提供依据。
数据在 `/tmp/cargo-bench/results.tsv`（每条命令的开始/结束时间、退出码、墙钟秒、最大 RSS、load、其他 rustc 数），
原始输出在 `/tmp/cargo-bench/logs/<标签>.log`，完整报告 `/tmp/cargo-bench/report.md`。下文的标签都出自 results.tsv。

### 9.1 环境和做法

- HEAD 86222f8 用 `git archive` 导出到副本，主工作区没有改动。8 核 16GB，rustc/cargo 1.99.1，测的时候只有一个 cargo 在跑（other_rustc 全程为 0）。
  load1 在 1.2–7.0，空闲时约 3，说明机器上还有别的非 rustc 负载，所以绝对值有噪声。
- 改动是在函数体第一行加 `let _ = N;`（不是改注释），每次换一个 N，测完还原并与 HEAD 逐字节核对。
- 全部在热缓存上测，冷构建 `cargo check --all-targets` 84.14 s（s1-cold-check-all）。
- target 目录：旧流程用 `t-shared`（Windows 用 `t-win`）；新流程用 `t-default`、`t-wasm`、`t-win`，各自预热。
- 本机没有 `/usr/bin/time`，也不允许安装，所以用 python3 的小脚本记录同样的墙钟时间和最大 RSS。

### 9.2 旧流程 vs 新流程

改动文件 `src/mode/tui/quit.rs`，各做 2 轮。旧流程一次完整验证 = check --all-targets → check --features wasm → Windows `-D warnings` check → fmt --check → 串行全量测试。
新流程每次改动只跑 `cargo check --lib` + `cargo test --lib mode::tui::`，最后做一次完整验证（分 target 目录，其余同旧流程）。

| 秒 | 旧 R1 | 旧 R2 | 新 R1 | 新 R2 |
|---|---:|---:|---:|---:|
| check --all-targets | 15.01 | 28.37 | 32.13 | 10.69 |
| check --features wasm | 15.10 | 30.20 | 23.60 | 14.54 |
| Windows check | 7.87 | 8.52 | 16.70 | 19.67 |
| fmt --check | 5.64 | 2.33 | 4.19 | 2.39 |
| 串行全量测试 | 561.74 | 595.98 | 772.10 | 877.19 |
| 一次完整验证合计 | 605.36 | 665.40 | 848.72 | 924.48 |
| 新流程 3 次改动的循环 | | | 159.62 | 99.41 |

（新流程的循环里单次 check --lib 是 5.96–33.97 s，定向测试 22.92–52.29 s；每轮第 1 次最慢，后面稳定在 check 6–8 s、测试 23–32 s。）

3 次改动的任务，合计耗时。算法：旧流程 = 3 × 一次完整验证（中间步骤各跑一次，brief 里就这样要求），**没有**把「旧习惯中途多跑一次全量」的情况算进去，所以对旧流程是保守的；
新流程 = 3 次循环 + 1 次最终验证。

| 口径 | 旧流程 | 新流程 | 节省 |
|---|---:|---:|---:|
| 按实测均值（旧 635.4 s / 次；新循环 129.5 s + 最终 886.6 s） | 1906 s | 1016 s | 46.7% |
| 四次串行全量测试都用同一个值 701.8 s（去掉漂移） | 2275 s | 893 s | 60.7% |
| 去掉漂移，且最终验证用并行全量测试（约 180 s，见 9.5） | 2275 s | 371 s | 83.7% |

注意：串行全量测试的时间本身不稳定。日志里测试自身运行时间（`finished in` 之和）依次是 520、549、676、805 s，
负载相近，应当是机器状态漂移；所以「新流程最终验证比旧流程一次更慢」（886.6 vs 635.4 s）不是习惯造成的，
不能拿来比较，只能看第二、三行。省下的主要是少跑的 2 次全量测试（约 2 × 700 s）；除全量测试外，
旧流程每次约 56.5 s，新流程最终验证约 62.0 s，循环每次约 43 s，差别不大。

### 9.3 切换配置的代价（规则 4）

每步都有一次新改动，各跑 check --all-targets，默认→wasm→默认：

| 秒 | R1 | R2 |
|---|---|---|
| 同一目录 | 21.03 / 24.57 / 17.20（合计 62.80） | 14.48 / 11.97 / 11.95（合计 38.40） |
| 分目录 | 23.50 / 28.93 / 12.84（合计 65.27） | 9.94 / 8.50 / 13.11（合计 31.55） |

没有测出稳定的差别（R1 同目录更快，R2 分目录更快），切换的代价小于噪声。原因是 cargo 按 feature 集保存依赖的产物，切换只重新 check 本 crate，
这和一次改动后的 check 一样。这个实验里每一步都有新改动，没有单独隔离「只切换」的开销，所以结论只到「小于噪声」。
§5.3 里「切配置造成缓存失效」在 features 切换上影响不大；RUSTFLAGS 和 `--target` 仍需分目录（Windows check 在 t-win 里 8–20 s，而第一次预热要 61 s）。

### 9.4 按模块的增量耗时（`src/util`、`provider`、`agent`、`tool`、`mode/tui`）

热缓存，每处改一个函数体，各 2 次。定向测试拆成 `--no-run`（编译）和运行。

| 模块 | check --lib（秒） | 测试编译（秒） | 测试运行（秒） | 测试数 |
|---|---|---|---|---:|
| util | 13.85 / 6.44 | 20.93 / 28.09 | 18.30 / 17.76 | 43 |
| provider | 6.96 / 5.27 | 14.69 / 20.78 | 20.87 / 25.97 | 199 |
| agent（过滤器同时命中 tool::agent） | 5.95 / 5.44 | 24.19 / 13.84 | 36.83 / 40.13 | 505 |
| tool | 4.84 / 4.94 | 27.17 / 20.00 | 36.49 / 38.97 | 405 |
| mode::tui | 4.69 / 4.88 | 18.62 / 16.35 | 22.67 / 18.70 | 345 |

（util 第一次 check 13.85 s 是这一组的第一个用例，含预热噪声。）

- check --lib 在各模块都是 4.7–7.0 s，测试编译 13.8–28.1 s，**没有按模块排列的规律**：util 是最底层（按 §5 的模型，下游最多），并不比最上层的 tui 慢。
  测试运行时间只和测试数量有关。结论：单 crate 里改哪里的代价都差不多，没有按模块的增量收益。
  这与 §5 的前提「单 crate 永远重编 100%」一致，也说明拆分前后的差别要靠拆分之后「不重编的上游」来体现，单 crate 内部没有可用的捷径。
- 和 §5 估算比较。§5 给的「现状」是日志中位数（check 19 s，test 构建 35 s，定向测试 58 s，其中编译约 44 s）；
  本次热缓存、单人、无并发：check 约 5–7 s，测试编译约 14–28 s，定向测试合计约 23–52 s。
  实测比 §5 的现状低，因为 §5 的数据混有多 agent 并发（check 中位数 15 s → 62 s）和冷热缓存。
  §5 对拆分后的估算（check 14–16 s，定向测试约 26–27 s）已经**高于**本次单 crate 的热缓存实测。
  所以百分比不能直接套用：在这台机器的热缓存下，拆分最多省几秒的 check（按 §5 的 68–73% 加权占比，约 5–7 s × 27–32% ≈ 2 s），
  定向测试里 12–18 s 是运行时间，拆分改变不了。

### 9.5 串行与并行全量测试

| | 耗时 | 结果 |
|---|---:|---|
| 串行（`--test-threads=1`）旧 R1/R2 | 561.74 / 595.98 s | 17 个二进制，2806 通过，0 失败 |
| 串行新 R1/R2 | 772.10 / 877.19 s | 同上 |
| 并行（默认线程）第 1 次 | 170.29 s（编译 50.1 s，lib 单元测试 87.2 s） | 2806 通过，0 失败 |
| 并行第 2 次（多跑的重复） | 189.72 s | 2806 通过，0 失败 |

并行快 3.0–5.2 倍，两次完整并行运行都没有失败（用了 `--no-fail-fast`，让全部 17 个二进制都跑完）。
失败只出现在按模块过滤的 `cargo test --lib <mod>::`（默认线程）：

| 测试 | 次数 | 失败信息 | 归类 |
|---|---|---|---|
| `tool::agent::tests::o7_queue_execution_and_cancellation_are_distinct` | 2/2（agent 过滤器） | `assertion failed: timings.queue_ms.unwrap() >= 40` | 墙钟时间断言，对调度和负载敏感；与 NANOPI_HOME、cwd、环境变量、端口无关 |
| `mode::tui::tests::strip_render_deterministic_across_ticks` | 1/2（tui 过滤器） | 渲染 Buffer 在两个 tick 间不相等（`left == right`） | 看上去与时间有关，与环境变量无关；第 2 次通过 |

这两个都没有修（按要求只记录）。它们在两次完整并行和四次串行里都通过，但这个样本不大，
「完整并行 0 失败」只有两次，不能证明测试对共享进程状态是安全的。

### 9.6 结论

1. **习惯值得先做，收益主要来自「全量测试只跑一次」**：3 次改动的任务省 47%（直接）到 61%（去掉漂移）。
   check --lib 取代 test、分目录这些规则每次只省几十秒，在这台机器的热缓存下并不起眼，可以保留但不是重点。
2. **最大的一项是串行全量测试**（520–877 s，占一次完整验证的 90% 以上）。并行跑只要 170–190 s，两次都没有失败。
   改成并行（并先把上面两个时间敏感的测试修稳）比拆 crate 划算得多：对一个 3 次改动的任务，再省约 520 s。
3. **拆 crate 的收益在热缓存、单人情况下很小**：check 已经是 5–7 s，没有按模块的增量差别，定向测试编译 14–28 s、运行时间不变。
   §5 的「增量 check 省 16–25%」按现在的绝对值约 1–2 s，不足以单独支撑拆分。拆分仍有价值的方面是：并发多 agent 时的重编范围（CPU 争用）、
   定向测试只编被改 crate 的测试目标，但这些需要在并发场景下再测，本次没有测。
4. **建议顺序**：第一步落实习惯 + 并行全量测试（先修稳两个时间敏感测试）；第二步 §6 第 1 期只拆 `nanopi-base`（风险最低，但这次实测说明不会有可见的提速，只是为后面铺路）；
   第 2 期之后再按并发场景实测一次，再决定是否继续第 3、4 期。**现在不建议为了提速直接启动第 3、4 期。**
5. **nextest**：普通并行已经把全量测试压到 170–190 s，nextest 的价值是进程隔离，只有在并行出现稳定失败、或修不好共享进程状态时才值得单独立项；
   当前不必优先。§7 第 8 条的「nextest 可能收益更大」这次没有得到证据，更划算的是先直接用 `cargo test` 并行。

### 9.7 局限

- 每组只有 2 轮，机器负载有漂移（全量串行 520–805 s 的运行时间），小于 10 s 的差别不要当真。
- 只改了一个文件的一个函数体；没有测多个模块同时改，也没有测并发多 agent 下的重编和 CPU 争用，那恰恰是拆分最可能有收益的场景。
- `agent::` 过滤器把 `tool::agent::` 也包含进去了；Windows 与 wasm 的 check 只测了 check，没测链接。
