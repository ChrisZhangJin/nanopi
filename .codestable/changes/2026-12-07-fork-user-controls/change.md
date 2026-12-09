---
doc_type: change
kind: feature
slug: 2026-12-07-fork-user-controls
status: accepted
mode: standard
summary: 用户插件优先预览、Nightly Dream 实验开关与 fork 提交整理
risk:
  level: high
  reasons: [命令解析契约, 后台模型调用开关, 汇集既有工作区]
contract:
  include: [".gitignore", "Cargo.lock", "Cargo.toml", "README.md", "README_zh.md", "build.rs", "src/agent/build.rs", "src/agent/compact.rs", "src/agent/loop_.rs", "src/command.rs", "src/event.rs", "src/lib.rs", "src/main.rs", "src/mode/agent_panel.rs", "src/mode/compact_bar.rs", "src/mode/mod.rs", "src/mode/tui.rs", "src/provider/anthropic.rs", "src/provider/openai.rs", "src/provider/sse.rs", "src/render/markdown.rs", "src/render/mod.rs", "src/render/raw_tty.rs", "src/render/stdout.rs", "src/session.rs", "src/tool/bash.rs", "src/tool/file_state.rs", "src/tool/mod.rs", "src/tool/read.rs", "docs/diagnostics.md", "docs/hang-fixes.md", "src/diagnostics/mod.rs", "src/diagnostics/summary.rs", "src/mode/markdown_preview.rs", "src/render/layout.rs", "src/tool/session_recall.rs", "tests/diagnostics_e2e.rs", "tests/hang_pty.py", "tests/markdown_pty.py", "tests/stream_idle_e2e.rs", "src/config.rs", "src/memory/schedule.rs", "tests/dream_schedule_test.rs", "config.toml.example", "docs/memory-design.md", "docs/fork-workflow.md", "docs/pull-request.md", ".codestable/**"]
  exclude: []
  preexisting_changes: [.codestable/architecture/ARCHITECTURE.md, .codestable/attention.md, .codestable/changes/.gitkeep, .codestable/changes/2026-12-06-runtime-diagnostics/change.md, .codestable/compound/2026-12-06-explore-observability.md, .codestable/requirements/.gitkeep, .codestable/roadmap/.gitkeep, docs/diagnostics.md, docs/hang-fixes.md, src/diagnostics/mod.rs, src/diagnostics/summary.rs, src/mode/markdown_preview.rs, src/render/layout.rs, src/tool/session_recall.rs, tests/diagnostics_e2e.rs, tests/hang_pty.py, tests/markdown_pty.py, tests/stream_idle_e2e.rs, .gitignore, Cargo.lock, Cargo.toml, README.md, README_zh.md, build.rs, src/agent/build.rs, src/agent/compact.rs, src/agent/loop_.rs, src/command.rs, src/event.rs, src/lib.rs, src/main.rs, src/mode/agent_panel.rs, src/mode/compact_bar.rs, src/mode/mod.rs, src/mode/tui.rs, src/provider/anthropic.rs, src/provider/openai.rs, src/provider/sse.rs, src/render/markdown.rs, src/render/mod.rs, src/render/raw_tty.rs, src/render/stdout.rs, src/session.rs, src/tool/bash.rs, src/tool/file_state.rs, src/tool/mod.rs, src/tool/read.rs]
  architecture_impact: update
  architecture_reason: 记录预览 fallback 与自动记忆维护的本机 profile 边界
  architecture_refs: [ARCHITECTURE.md]
  requirement_impact: unchanged
  requirement_reason: 使用本次用户明确授权，不改变既有归档需求
  requirement_refs: []
  context_refs:
    design: [src/command.rs, src/memory/schedule.rs]
    impl: [src/command.rs, src/memory/schedule.rs]
    accept: [docs/fork-workflow.md, tests/dream_schedule_test.rs]
  artifacts: []
  evidence_ledger: false
  baseline:
    git_head: 21602371f6a7da80637dad132053082c9d944977
    dirty_hashes:
      .codestable/architecture/ARCHITECTURE.md: 33bca02c0e52cd5c294ff0ecd8afd1169d85a55a9e8d7869041675cd739054ec
      .codestable/attention.md: cde616fdff1a6dc1ddf94be7e1efb137ea6bc7913dd63237b1e21cde6cb5e544
      .codestable/changes/.gitkeep: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
      .codestable/changes/2026-12-06-runtime-diagnostics/change.md: bf1a44f76230ff07d91df46ce976b363f1b19caabf5c01f322e6e5fea3f57691
      .codestable/compound/2026-12-06-explore-observability.md: 468fc91565183767cfdfb76f194f4ed83a2e5c75f8966bed7a2aee680dd5c065
      .codestable/requirements/.gitkeep: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
      .codestable/roadmap/.gitkeep: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
      .gitignore: 0ea683e000377d7a1b259c207a0d1198f040b33a6237b2068c8c289aebc1d9a4
      Cargo.lock: 8de43a9382075f7a85c3e754fbc87443b02273cdf6fced91855f565728dce43a
      Cargo.toml: 49bce971b6e85b3a9bf68635354fbb7e8e2eb343d42a2f6fa58013cb4aee7609
      README.md: 628499ab8e80db365378318e229f4e3769296b293c247691ab361c69a5343307
      README_zh.md: 114ed6d7cdca7d0b4b2580eff5361f4a85bfcbab9699de13dcc81350a766de84
      build.rs: 022c9e1bb0aafb52a87d853eab8805b1b11b21805737d8053c6041b42a9c739f
      docs/diagnostics.md: f18d85042913aa83624dabc5318e994b55b9db3f5e482a3cd7c2cdd943857a8f
      docs/hang-fixes.md: 715cff5a8ec781f4414e9e61665f536d6a10c350763808282f3cfc0f0ef9f94a
      src/agent/build.rs: 49932357c5840be0e6bae30fd5dae55ce113278db492b3f398bf8000b86448d7
      src/agent/compact.rs: 106221f02518d764e97dd874c17631aa5b744a2d3737ac289ea98308235e29f8
      src/agent/loop_.rs: 05588a1bc557163333cb1ccca63f5a021d65ba4a6e4767b973c550bf5d6da1ec
      src/command.rs: 517bc3f86c7c9e4a0beb90f2ac335b0d7a578c94bace3b43df71a0358f2af792
      src/diagnostics/mod.rs: 8a151c8840c5c8f4b4337eb1ff757c615312d6ea68cfdcde99c895885b9cc3c9
      src/diagnostics/summary.rs: ab235967ec6e03ffb7cd656165320052ff151541afd580b6cfe6bfcdea68dfe3
      src/event.rs: d8347d03223ee294cc27fd790a56b18b05703cabf13e8afd8214d6a928f2ef17
      src/lib.rs: 4a6c98b6bf28f37b088c4c4dff7a7922595f8d15d7bef519de648442b11ec77e
      src/main.rs: 8acad98c4084ad553fa8448696b551c4d5b16fdfa04fbc70449a494b972bf723
      src/mode/agent_panel.rs: e63507be68d628ee65e289c8a64426437b09470f53df4ad39913d0e6c93e5bf1
      src/mode/compact_bar.rs: a001b68a97a6bd2c70ec760982e8efd58d2d5ebb6ef893ed05c8dd5e6ce3907c
      src/mode/markdown_preview.rs: 3631f14bd14cfe3950222e74086e1f6d759c1bd7c3cfba676bbc30ff4c7f8ca0
      src/mode/mod.rs: c1c4bece75bacafa244eeb203edeef659e4758e8e04a4d52db43523bf81e72b2
      src/mode/tui.rs: d897fb01d414987e41042a18a0542560afe8fe64a5a3cf3cec8d2b382d0623ca
      src/provider/anthropic.rs: 8d048a7d7eee217293ff090edfc0694fcbcafb8ff4d22a7855e78edcfa335e5e
      src/provider/openai.rs: 127b9a1e511f81370d94f992da0363842d711136fe0e68fb6df514ffe7ada118
      src/provider/sse.rs: 5423ef2b0c916c59a653786f11203db041cb66b25f8cd20090e9deb58c089dc2
      src/render/layout.rs: c2fc1fa9497d0cd0ecf6b49fcf3de127b877c9fdc1803d5ec9d9f759533eff2e
      src/render/markdown.rs: 3f5770d7000d70d1355ff1f9c80d7e4f164d0030dfad921fd7bf011ee8f76505
      src/render/mod.rs: a5ef0bae1a65d2aadd95583bfc219f6d36f35742830912c5baaeacd6d77b78f9
      src/render/raw_tty.rs: 974668acf597add0a842a80cc40bd161103058fd22a886d91a215d817f996138
      src/render/stdout.rs: 527016908704083246fb61a2b67c3a1dbd6995ce18c9e118151b55ea68e5f399
      src/session.rs: 3de6389181527e80752f7bebde6ad8e2955710295bf7983cb97c0e9d7cff7bf7
      src/tool/bash.rs: 7d8e23464c60fb56ca90bd9c087f17f64cb7ff98a48341b7c7fc31c62ddd1608
      src/tool/file_state.rs: f66bd14ba68ae66eb1aa1447949b025f298c91ab843233571d0d7383c9d6fada
      src/tool/mod.rs: 46fb63fedf369a2bce66cd246b0ae6d47ecf962c0595defbe579498075c74e0b
      src/tool/read.rs: 98a746d3162f21631af9c923e31ba17e572f0b5de761d08e618d9a71e65ee0fe
      src/tool/session_recall.rs: 04895423eaacbf6c4a0c03e6c5e9a4ac0b3b013d25399397bd0dc7756c2c9855
      tests/diagnostics_e2e.rs: d7b192a0e92151a19e3295fb94ca91ecb7f940eb395a376bb69173c33207c0d0
      tests/hang_pty.py: 76a6d7520140708602566df619b2578c7f69bceadab24d55ebb96eca7beb5735
      tests/markdown_pty.py: cc3ba878e6709d1c163528671ba824b7a3d5b36a4b83e4efd3a772b3cabb3aa3
      tests/stream_idle_e2e.rs: 17c886d35eeb292f83d016c62876ba538adf1652bee609eaf485a60de59ae277
---

## 目标与边界

用户已确认完成两个行为边界后，包含全部现有工作区改动一起提交。沿用 Standard 与测试先行流程；提交本地 fork 分支，main 保留上游历史。GitHub fork URL 尚在等待，不猜用户名、不向上游推送。

## 行为增量

- MODIFIED：唯一用户插件的 `/preview` 优先，内置 Markdown 预览只作 fallback；重复插件仍拒绝，其他内置命令保留保护；命令参数、调色板、流式期间和 reload 后解析一致。插件执行失败显示错误，不隐式改走内置。
- ADDED：profile 的 `[experimental] nightly_dream = true` 才允许启动询问、创建 nightly 调度和执行已安装定时任务；缺省/false/无效 profile 均关闭；仓库配置不能启用或扩大 profile 授权。
- MODIFIED：关闭开关不删除记忆或调度；现有 worker 在任何 provider 请求前拒绝并暂停。status、pause、remove 和手动 `/dream` 保持可用。
- ADDED：fork 分支、upstream/origin 角色、提交与合并请求说明；现有 Markdown/压缩/卡顿修复/诊断一起纳入提交，构建产物和运行时文件继续排除。

## 设计与契约

预览复用现有插件注册与 TUI palette，只有 `preview` 允许替换内置。调色板仅保留一个有效入口，插件不存在/卸载后回到内置；同名插件冲突仍由 resolve_commands 处理。

Nightly Dream 自动整理 daily notes 到 memory library，会调用模型；不遍历原始会话进行自动摘要。复用 ExperimentalConfig 字段，调度从固定 profile 的磁盘配置读取开关，保持当前连接/权限模型。开关关闭时启动不探测调度系统、不询问；enable 返回配置指引；worker 使用 schedule.profile 判定并在执行前暂停；手动 Dream 不受影响。

不引入依赖、遥测或新的命令处理通道。只在原模块增加规则，不扩张其他内置命令覆盖权限。源码通过后按标准 release 构建 x86_64 GNU 包，含默认关闭的诊断能力。

## 执行计划

1. preview：先验证旧注册/调色板测试，再补插件优先、内置 fallback、冲突与参数测试；实现并回归。
2. nightly：测试默认关闭、profile opt-in、项目不可启用、旧 worker 关闭后拒绝以及状态/移除/手动流程；实现并回归。
3. delivery：补文档、fork/PR 说明，运行全量测试、WASM 检查、PTY 和 release 诊断验证；核对全部暂存文件后提交。

## 验收契约

A1：一个 preview 插件可注册、调色板唯一且直接 Enter/Tab/参数/流式路由到插件；卸载和插件冲突恢复内置，错误不自动 fallback。
A2：无 nightly flag 启动不询问、不探测调度；enable/旧 worker 受开关限制；仅 profile 可以授权；手动 Dream 与管理操作可用。
A3：全量测试、默认/WASM 构建、PTY、release 诊断通过；全部改动提交在 fork 分支，main 不混入本地开发；未推送。

## 执行证据

- 基线：`cargo test --lib command::tests`、`cargo test --lib markdown_preview`、`cargo test --test dream_schedule_test` 均退出 0；命令 8 项、预览 4 项、调度 3 项通过（均串行）。
- RED：`cargo test --lib preview -- --test-threads=1` → 101，5 个新增插件优先/冲突/Tab/路由测试失败，日志 `/tmp/nanopi-preview-red.log`；nightly 的配置引导、默认不询问、关闭后暂停在旧代码失败，见 `/tmp/nanopi-nightly-red.log`。
- GREEN：preview 注册/调色板与命令保护通过；nightly 默认关闭、磁盘配置、project 隔离、跨 profile worker、关闭后管理操作通过。一般配置加载的回归先失败（`/tmp/nanopi-nightly-loading-red.log`），修正 project 边界后通过。
- 最终：`cargo test --locked --all-targets -- --test-threads=1` → 0，1862 passed、1 ignored，日志 `/tmp/nanopi-fork-accept-tests.log`。
- WASM：`cargo check --locked --all-targets --features wasm` → 0，最终日志 `/tmp/nanopi-fork-accept-wasm.log`；真实组件 `cargo test --locked --features wasm --test wasm_plugin_integration -- --test-threads=1` → 0，37 passed，日志 `/tmp/nanopi-fork-wasm-tests.log`。
- 构建：`cargo build --locked --release --target x86_64-unknown-linux-gnu` → 0；产物复制到 dist/。正式二进制的诊断初始化/汇总、nightly 默认拒绝 enable 均通过；release 下两项 PTY 退出 0，见 `/tmp/nanopi-fork-release-{hang,markdown}.log`。
- 格式：`git diff --check` → 0；新改动集中的 `src/command.rs`、`src/memory/schedule.rs`、`tests/dream_schedule_test.rs` 用已有 rustfmt 检查通过。`cargo fmt` 包装程序因 rustup 没有默认工具链无法运行；全文件直接检查还报告 TUI/config 的既有格式差异，未扩张为无关整文件格式化。
- 交付：工作树已备份 `/tmp/nanopi-before-fork-ejy9q1hn`；新分支 `fork/terminal-memory-controls`，原 origin 改名 upstream，main 跟踪 upstream/main；fork URL 待用户提供。用户明确授权全部改动一起提交，未推送。

## 验收结果

A1、A2 通过：唯一 preview 插件优先，重复插件仍拒绝，其他受保护命令不变，缓存移除恢复内置；插件错误沿既有错误处理返回，不自动切换。nightly 缺省/false/无效关闭，用户 profile 可启用，项目与其他 profile 不可代授权；手动 Dream 由既有 memory 测试覆盖。

A3 的代码、构建与终端验收通过；提交范围包括全部既有工作区和本次两个边界，二进制/凭证/工具缓存被忽略。GitHub 推送/远程 PR 不在本次本地提交范围，origin 等待 fork URL。

留痕判定：
- 命中项：命令解析、后台模型调用边界、跨模块行为和构建交付。
- 留痕位置：本包、`.codestable/architecture/ARCHITECTURE.md`、`docs/fork-workflow.md`。
- 结论：非纯机械，已保留可复核测试与决定。

## 遗留事项

GitHub fork URL 未提供；本地提交完成后可按 docs/fork-workflow.md 配置 origin 并推送。全仓 rustfmt 的历史差异作为非阻断检查结果保留。
