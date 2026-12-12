---
doc_type: change
kind: issue
slug: 2026-12-12-model-config-failfast
status: accepted
phase: analyzed
mode: standard
model_route:
  strategy: direct
  reason: 启动错误传播与模型预算需要联合验证
risk:
  level: medium
  reasons: [配置启动契约与压缩阈值]
contract:
  include: [src/model_catalogue.rs, src/models.rs, src/agent/compact.rs, src/agent/loop_.rs, src/render/status_line.rs, src/mode/print.rs, src/mode/tui.rs, src/main.rs, tests/model_catalogue_e2e.rs, README.md, README_zh.md, config.toml.example, .codestable/changes/2026-12-12-model-config-failfast/**]
  exclude: []
  preexisting_changes: [src/mode/tui.rs]
  architecture_impact: unchanged
  architecture_reason: 沿用模型目录加载与共享查表入口
  requirement_impact: unchanged
  requirement_reason: 修复配置错误静默忽略与未知窗口预算不一致
  context_refs:
    impl:
      - {path: src/model_catalogue.rs, symbols: [load, init]}
      - {path: src/models.rs, symbols: [install, context_window]}
      - {path: src/agent/compact.rs, symbols: [auto_compact_threshold]}
    accept: [.codestable/changes/2026-12-12-model-config-failfast/change.md]
  artifacts: []
  evidence_ledger: false
  baseline:
    git_head: aa653a7dd7862445121e9dbd5a939a4ae866c44c
    dirty_hashes:
      src/mode/tui.rs: 0dc8a44e343c97b56baa5c2ceb35c17aa546474a70cdc379863b80d93fab4823
---

# 模型配置严格加载与共享默认窗口

## 1. 目标与边界

用户明确要求 models.json 错误不得启动成功。修复自定义窗口失效、未知模型显示128k却在25k压缩的问题。
保留已有 TUI 输出恢复修改；本次只调整 TUI 的模型初始化错误传播与时序。

## 2. 行为增量

### MODIFIED

- 存在但不可读、非法 JSON、非法模型字段的配置立即报错退出，原文件不修改。
- 默认未知窗口128000 tokens；支持顶层 default_context_window 配置，状态栏和compact共用。
- custom覆盖内置数据，版本刷新保留custom与默认窗口；不存在的文件仍可使用默认值。

## 3. 设计与契约

根因：model_catalogue::load 对解析错误返回空目录并发非致命提示；init不返回Result。
compact对None使用25000 tokens，status_line对None独立使用128000。
修复：load/init返回Result，在main统一启动入口传播；语法/字段验证在刷新前完成。
models统一存储目录与默认窗口，compact和状态栏均读取它。未知窗口继续用?标明是假定值。
用户已明确授权修复；默认128k只适用于未知且未单独配置的模型，不修改已知小窗口。

## 4. 执行计划

- [x] 缺逗号、错误类型、零窗口与启动路径回归
- [x] 严格加载与共享预算实现
- [x] 串行测试、版本构建、压缩校验、提交推送、合规检查

## 5. 执行证据

- RED：`cargo test --locked --lib should_auto_compact_uses_shared_default_for_unknown_model -- --test-threads=1` → 101。旧的未知模型 25k 阈值导致 100001 chars 触发；新语义要求 128k 默认窗口扣除16k预留后才触发。
- 定向：`cargo test --locked --lib model_catalogue -- --test-threads=1` → 0，18项通过。覆盖损坏 JSON 保持原样并返回含路径/行号的错误、custom 窗口和配置默认窗口加载、零窗口拒绝、版本刷新保留数据。
- 定向：`cargo test --locked --lib compact -- --test-threads=1` → 0，46项通过，包含未知默认阈值与连续工具轮次。
- 启动 E2E：`cargo test --locked --test model_catalogue_e2e -- --test-threads=1` → 0，3项通过。-p 不发请求；真实伪终端中的 TUI 在终端初始化前失败；配置默认值、自定义模型窗口、状态栏显示和 compact 触发线一致；原文件字节不变。
- 全量：`cargo test --locked --all-targets -- --test-threads=1` → 0；1782 passed、1 ignored，所有集成测试通过。
- `git diff --check` → 0。`cargo fmt --all -- --check` → 1；仓库多个未修改模块已有格式差异，故没有对全仓执行格式化以免制造无关改动。
- 合规实现门 `check-compliance.py --phase impl --check` → 0。

## 6. 验收结果

坏配置在main的模式分流处、TUI或脚本会话建立之前返回非零并打印 models.json 路径与 JSON 行列错误；不会改写该文件或调用模型服务。未知模型状态栏与自动compact共用配置默认窗口（默认128000），已知/自定义模型继续使用其单独的 context_window。更新中英文指南和配置示例。


## 7. v0.17.5 打包与交付

- 用户授权打包、提交并推送，版本保持 `0.17.5`。
- 源码提交 `b578845`；main统一验证模型目录，两个模式不再重复初始化。
- 调整后 `cargo test --locked --all-targets -- --test-threads=1` → 0；1782个库测试通过、1忽略，全部集成测试通过，日志 `/tmp/nanopi-model-final-push-all.log`。
- 从干净隔离工作树 `/tmp/nanopi-release-0175-b578845` 构建，显式使用本机 Cargo 镜像配置与已有缓存：`cargo --config /home/aerostone/.cargo/config.toml build --frozen --release --target x86_64-unknown-linux-musl` → 0。
- 二进制报告 `nanopi 0.17.5 (b578845, built 2026-12-12)`；无 `INTERP` 或 `NEEDED` 动态依赖。
- `upx --best --lzma` → 0：7,341,576 → 2,493,972 字节；`upx -t`、`--version`、`--help` → 0。
- 压缩产物冒烟 `/tmp/nanopi-release-model-smoke.py` → 0：缺逗号在脚本/真实伪终端模式均返回非零、显示路径和行列、文件不变、零HTTP连接；合法的三个自定义模型配置可完成一次本地SSE请求。
- `dist/nanopi-v0.17.5-linux-x86_64-musl`、tar.gz及SHA-256文件与`dist/release-0.17.5/`副本已更新；两处校验通过，压缩包内容与二进制一致。
- 原有TUI输出恢复改动仍保留在主工作区，未纳入源码提交或本次干净构建。dist沿用忽略规则，不加入Git。
