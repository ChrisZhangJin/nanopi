---
doc_type: change
kind: feature
slug: 2026-12-06-runtime-diagnostics
status: accepted
mode: standard
summary: 可用于卡顿定位与优化基线的本机受限诊断与汇总
risk:
  level: high
  reasons: [跨模块观测, 本地持久化与隐私边界]
contract:
  include: [build.rs, src/diagnostics/**, src/lib.rs, src/main.rs, src/agent/loop_.rs, src/mode/tui.rs, src/provider/openai.rs, src/provider/anthropic.rs, src/provider/sse.rs, src/render/raw_tty.rs, src/tool/bash.rs, src/tool/read.rs, tests/diagnostics_e2e.rs, tests/stream_idle_e2e.rs, tests/hang_pty.py, docs/diagnostics.md, README.md, README_zh.md, .gitignore, .codestable/**]
  exclude: []
  preexisting_changes: [.codestable/architecture/ARCHITECTURE.md, .codestable/attention.md, .codestable/changes/.gitkeep, .codestable/compound/2026-12-06-explore-observability.md, .codestable/requirements/.gitkeep, .codestable/roadmap/.gitkeep, docs/hang-fixes.md, src/mode/markdown_preview.rs, src/render/layout.rs, src/tool/session_recall.rs, tests/hang_pty.py, tests/markdown_pty.py, tests/stream_idle_e2e.rs, .gitignore, Cargo.lock, Cargo.toml, README.md, README_zh.md, src/agent/build.rs, src/agent/compact.rs, src/agent/loop_.rs, src/command.rs, src/event.rs, src/mode/agent_panel.rs, src/mode/compact_bar.rs, src/mode/mod.rs, src/mode/tui.rs, src/provider/anthropic.rs, src/provider/openai.rs, src/provider/sse.rs, src/render/markdown.rs, src/render/mod.rs, src/render/stdout.rs, src/session.rs, src/tool/bash.rs, src/tool/file_state.rs, src/tool/mod.rs, src/tool/read.rs]
  architecture_impact: update
  architecture_reason: 新增诊断模块，生产路径只向其投递计量记录，离线汇总读取相同版本事件
  architecture_refs: [ARCHITECTURE.md]
  requirement_impact: unchanged
  requirement_reason: 无既有归档需求需改动，目标来自本次用户授权
  requirement_refs: []
  context_refs:
    design: [src/main.rs, src/render/raw_tty.rs, .codestable/compound/2026-12-06-explore-observability.md]
    impl: [src/main.rs, src/render/raw_tty.rs]
    accept: [docs/diagnostics.md, tests/diagnostics_e2e.rs]
  artifacts: []
  evidence_ledger: false
  baseline:
    git_head: 21602371f6a7da80637dad132053082c9d944977
    dirty_hashes:
      .codestable/architecture/ARCHITECTURE.md: 32284429e91c40d290870d9a32b733af80bb0a03be66afc5e29d566a6c326783
      .codestable/attention.md: cde616fdff1a6dc1ddf94be7e1efb137ea6bc7913dd63237b1e21cde6cb5e544
      .codestable/changes/.gitkeep: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
      .codestable/compound/2026-12-06-explore-observability.md: 468fc91565183767cfdfb76f194f4ed83a2e5c75f8966bed7a2aee680dd5c065
      .codestable/requirements/.gitkeep: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
      .codestable/roadmap/.gitkeep: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
      .gitignore: 0ea683e000377d7a1b259c207a0d1198f040b33a6237b2068c8c289aebc1d9a4
      Cargo.lock: 8de43a9382075f7a85c3e754fbc87443b02273cdf6fced91855f565728dce43a
      Cargo.toml: 49bce971b6e85b3a9bf68635354fbb7e8e2eb343d42a2f6fa58013cb4aee7609
      README.md: 2c276fdfa391e9f75f63e893e527e114066687524df0b3d20d848761f623c953
      README_zh.md: 3a85f77e68ca3bc0baf6d1cf5cdc3c509079f4a41a0f7588ee5d396876a115da
      docs/hang-fixes.md: 715cff5a8ec781f4414e9e61665f536d6a10c350763808282f3cfc0f0ef9f94a
      src/agent/build.rs: 49932357c5840be0e6bae30fd5dae55ce113278db492b3f398bf8000b86448d7
      src/agent/compact.rs: 106221f02518d764e97dd874c17631aa5b744a2d3737ac289ea98308235e29f8
      src/agent/loop_.rs: 1ed66b8767d3fccd7839f000340995d266f1a67183a0f70807c100721d85e591
      src/command.rs: 517bc3f86c7c9e4a0beb90f2ac335b0d7a578c94bace3b43df71a0358f2af792
      src/event.rs: d8347d03223ee294cc27fd790a56b18b05703cabf13e8afd8214d6a928f2ef17
      src/mode/agent_panel.rs: e63507be68d628ee65e289c8a64426437b09470f53df4ad39913d0e6c93e5bf1
      src/mode/compact_bar.rs: a001b68a97a6bd2c70ec760982e8efd58d2d5ebb6ef893ed05c8dd5e6ce3907c
      src/mode/markdown_preview.rs: 3631f14bd14cfe3950222e74086e1f6d759c1bd7c3cfba676bbc30ff4c7f8ca0
      src/mode/mod.rs: c1c4bece75bacafa244eeb203edeef659e4758e8e04a4d52db43523bf81e72b2
      src/mode/tui.rs: 7489d947693c2cba0ff1f0deb66757a606cdc88d3c8ad79b8fd13d13af578e8a
      src/provider/anthropic.rs: 053b7a891494f3ad5e29afc748d52a6f772eab19d969e6cf1233ba33f3d61132
      src/provider/openai.rs: e62978c1a2395351fe03f13ba5618a7b52efab6123dbaf6223bb5e4f709a714c
      src/provider/sse.rs: 38a4fceaba4299e98eaaee94e8655d5fdd791d1ff961346c47943c093dfc4c07
      src/render/layout.rs: c2fc1fa9497d0cd0ecf6b49fcf3de127b877c9fdc1803d5ec9d9f759533eff2e
      src/render/markdown.rs: 3f5770d7000d70d1355ff1f9c80d7e4f164d0030dfad921fd7bf011ee8f76505
      src/render/mod.rs: a5ef0bae1a65d2aadd95583bfc219f6d36f35742830912c5baaeacd6d77b78f9
      src/render/stdout.rs: 527016908704083246fb61a2b67c3a1dbd6995ce18c9e118151b55ea68e5f399
      src/session.rs: 3de6389181527e80752f7bebde6ad8e2955710295bf7983cb97c0e9d7cff7bf7
      src/tool/bash.rs: 415d4fe78c19a31360dd742d0f781548c8e28ca2bce1e710e92377d3f641a6de
      src/tool/file_state.rs: f66bd14ba68ae66eb1aa1447949b025f298c91ab843233571d0d7383c9d6fada
      src/tool/mod.rs: 46fb63fedf369a2bce66cd246b0ae6d47ecf962c0595defbe579498075c74e0b
      src/tool/read.rs: 09da9b9380d6348f3b9e251017bba2e3c43100c0b689529da442c2e85a35098f
      src/tool/session_recall.rs: 04895423eaacbf6c4a0c03e6c5e9a4ac0b3b013d25399397bd0dc7756c2c9855
      tests/hang_pty.py: 4378d819fb240ce79007a261c58e9a784fffd7b993b95d5e9959bfe0c3844463
      tests/markdown_pty.py: cc3ba878e6709d1c163528671ba824b7a3d5b36a4b83e4efd3a772b3cabb3aa3
      tests/stream_idle_e2e.rs: 2f77ba404bf6b727e692041fd6399fe2155e3859d5dbe79a822f34393dabda57
---

## 目标与边界

用户已同意本地、默认关闭、容量受限且不记录内容的诊断方案，并补充要求对后续优化有用；随后确认 Standard 初始化并继续。沿已批准方向实现，无新增用户取舍。使用现有 serde_json、chrono、UUID 与标准库，不引入外部遥测依赖，不上传数据，不改变模型/工具业务结果。

## 行为增量

- ADDED：`--diagnostics DIR` 或 `NANOPI_DIAGNOSTICS_DIR` 启用；每个进程一个独立 run 目录，固定 3 个各 2 MiB 的轮转文件，最多保留 8 个已结束 run；活跃 run 不删除。
- ADDED：`--diagnostics-summary DIR` 离线输出 JSON 汇总，包含 build 分组、样本数、平均值/p50/p95/max、错误/取消、截断/丢弃量、峰值 RSS 和 UI 停顿。支持单 run 或父目录，轮转/丢失时标明不完整；不给不同工作负载自动下优化结论。
- ADDED：网络总请求/响应头/首字节/首正文/重试退避与字节量；工具总流程/实际执行耗时、返回字节和 bash/read 数量；TUI turn、redraw、tick gap 与队列容量/深度。
- ADDED：独立 OS 线程低频采样 Linux RSS、读取 TUI 原子心跳；超过 2 秒写 stalled/recovered，无按键或无网络进展本身不算 UI 卡住。
- ADDED：版本化 JSONL 固定字段与脱敏分类；不接收自由文本消息、工具参数、URL、路径、原始错误或用户内容。外部工具名称归 external；构建标识与运行 ID 可关联。
- ADDED：记录失败不影响业务；有界 try_send，队列满只累计 dropped；日志文件 owner-only，拒绝符号链接，记录初始化失败时只给出错误类别。默认关闭不建目录或线程。

## 设计与契约

### 术语与归属

`run_id` 为随机诊断运行 ID；`span_id` 为本进程递增操作 ID；`event` 与 `operation` 为固定枚举名称，数值单位由字段后缀表达（ms/bytes/KiB）。transcript 保持现有语义，诊断模块不复制其内容。

`src/diagnostics/` 统一负责有界投递、单写线程、轮转、采样、统计。CLI 管理生命周期 guard，所有返回路径在 guard Drop 结束记录，线程 shutdown 有界。TUI 设置/更新 heartbeat 与 queue 计量，不用其 tick 驱动 watchdog。provider 与工具在已有执行边界投递数字，异步 future Drop 记录 incomplete，正常结束明确 ok/error，不能把未完成当成功。

### 生命周期、容量与失败

启动 opt-in → 私有 run 目录及 active 标志 → 有界 writer channel → 主路径只 try_send → 独立 writer 定时 drain/采样 → 停止时写 run_end、移除 active 并清理已完成历史。并发运行互不覆盖；异常中止保留 active 标志，汇总标未完成。每 run 上限 6 MiB，父目录只清理确认已结束 run，不能声称任意数量活跃进程下父目录仍有全局硬上限。

summary 流式读取有限行，有限分组/有限样本；保留 total/count，分位数为有限 reservoir 的近似，明确标注。跳过损坏尾行、保留 parse_error 数；不同 build 和 operation 分组。默认关闭只有分支判断，详细 redraw 可记录频繁但写入始终非阻塞且内存有界。

### 验收场景

A1：默认关闭无文件；开启后事件包含时间/build/run/schema，哨兵密钥/提示词/输出/路径均不出现。
A2：小容量压测轮转和 producer 满队列，文件/内存有界、业务不阻塞，丢弃量可见。
A3：本地 SSE 成功/失败/延迟/心跳、工具执行、取消与队列满场景产生正确耗时/计数/未完成标记。
A4：暂停 TUI 主循环仍可由独立 watchdog 记录 stalled，恢复记录 recovered；正常空闲不误报。
A5：汇总已知 fixture 正确区分 build 与 operation，样本不足/轮转/损坏标注，不加载无限数据。
A6：默认测试全绿、原 PTY 渲染与挂起修复回归全绿、WASM 编译通过、日志初始化失败不影响主操作。

## 执行计划

1. storage：先验证默认关闭/隐私字段/轮转/summary fixture 的失败信号，再实现受限 sink 与汇总。
2. instrumentation：验证 CLI/SSE/工具的真实事件，再挂接已存在的执行边界和 TUI 心跳。
3. acceptance：验证独立心跳/队列丢弃/并发/取消，运行全测试、PTY 与 WASM 编译，补文档和架构回写。

## 执行证据

- storage：`PATH=/tmp/nanopi-toolchain/bin:$PATH CARGO_HOME=/tmp/nanopi-cargo cargo test --lib diagnostics:: -- --test-threads=1` → 0；12 个诊断单元测试通过（包含轮转、队列满、权限、符号链接、独立 watchdog、汇总丢失/损坏和重试父级关联）。
- CLI/storage：`cargo test --test diagnostics_e2e -- --test-threads=1` → 0；6 个测试通过（默认关闭、flag/env opt-in、离线汇总、并发 run、权限失败不影响主命令、源码指纹）。
- provider：`cargo test --test stream_idle_e2e -- --test-threads=1` → 0；5 个测试通过（OpenAI/Anthropic 成功、心跳、完成后尾部上限、空闲超时、429 重试与退避）。
- 全量：`cargo test -- --test-threads=1` → 0；1747 passed、1 ignored；`cargo build --features wasm` → 0。
- 终端：`python3 tests/hang_pty.py target/debug/nanopi` → 0（追加队列、输入/Esc/SIGTERM、bash/read 内存上限与诊断脱敏）；`python3 tests/markdown_pty.py target/debug/nanopi` → 0（Markdown、缩放、预览回归）。
- 门禁：`git diff --check`、impl/accept compliance checker → 0；诊断线程失败不阻塞主命令由 `insecure_diagnostics_directory_does_not_fail_the_primary_command` 证明。

## 验收结果

结论：实现满足已批准契约，A1–A6 均有自动或终端证据；未发现设计外行为。`summary.json` 保留全量运行计数，轮转明细不足时以 `detail_history_incomplete` 标记，避免把部分日志误当完整样本。架构已回写到 `ARCHITECTURE.md`，用户文档已补到 `docs/diagnostics.md` 与 README 中。

留痕判定：

- 命中项：改行为、跨模块契约、本机持久化、隐私边界和测试策略。
- 留痕位置：本 Change Package、`.codestable/architecture/ARCHITECTURE.md`、`docs/diagnostics.md`。
- 结论：非纯机械，已留痕。

验收场景：

- A1 通过：默认关闭、flag/env opt-in、字段脱敏和 owner-only 权限由 `diagnostics_e2e` 与 `stream_idle_e2e` 覆盖。
- A2 通过：轮转上限、队列满非阻塞和丢弃计数由诊断单元测试覆盖。
- A3 通过：OpenAI/Anthropic 成功、空闲超时、心跳、完成尾部、429 重试、工具和取消由流式与 PTY 测试覆盖。
- A4 通过：独立 watchdog 的 stalled/recovered 和正常心跳不误报由诊断单元测试覆盖。
- A5 通过：源码指纹分组、有限 reservoir、损坏尾行、轮转明细不完整和全量 summary 计数由 summary 测试覆盖。
- A6 通过：全量 Rust 测试、Markdown/hang PTY 回归、WASM 构建和初始化失败隔离均已执行并通过。
