---
doc_type: change
kind: issue
slug: 2026-12-12-compact-retrigger
status: accepted
phase: analyzed
mode: standard
model_route:
  strategy: direct
  reason: 压缩预算与连续工具循环需要在同一执行者内验证
risk:
  level: medium
  reasons: [上下文保真与自动压缩触发]
contract:
  include: [src/agent/compact.rs, src/agent/loop_.rs, src/tool/session_recall.rs, .codestable/changes/2026-12-12-compact-retrigger/**]
  exclude: []
  preexisting_changes: [src/agent/compact.rs, src/agent/loop_.rs, src/mode/tui.rs, src/tool/session_recall.rs]
  architecture_impact: unchanged
  architecture_reason: 沿用现有阈值检查、摘要、事件与 JSONL 历史入口
  requirement_impact: unchanged
  requirement_reason: 修复用户报告的自动压缩反复触发，保持语言与原意约束
  context_refs:
    impl:
      - {path: src/agent/compact.rs, symbols: [should_auto_compact, compact, find_compact_boundary, collect_brief]}
      - {path: src/agent/loop_.rs, symbols: [compact_now, maybe_compact]}
    accept: [.codestable/changes/2026-12-12-compact-retrigger/change.md]
  artifacts: []
  evidence_ledger: false
  baseline:
    git_head: 10e5e2d716a19f25d9e586c2812a6089b187c7ac
    dirty_hashes:
      src/agent/compact.rs: 0b9101e3e626420eb4f34892d6c815aa8bcfddef0e597e4d22feee9598ba2eac
      src/agent/loop_.rs: b7acee7df8b5f782c6095de12de78e9a93809f7e9772c1dbfd863ed4a0d490fc
      src/mode/tui.rs: 0dc8a44e343c97b56baa5c2ceb35c17aa546474a70cdc379863b80d93fab4823
      src/tool/session_recall.rs: 72905a4dcfabdf35242b0fee1188739004beda38e9e9fca909c30dbf47bb88ce
---

# 自动 compact 频繁重复触发

## 1. 目标与边界

用户报告每次只替换 5 条消息，37.3k → 36.9k（约 1%），工具执行后立即再次 compact。
本任务修复自动压缩预算与重新触发条件；不处理 TUI 焦点恢复，也不改写既有未提交改动。
用户在本轮明确要求修复，方案已于上一轮说明并获授权。

## 2. 行为增量

### MODIFIED

- 自动压缩根据模型窗口、系统提示和工具定义占用，保留可用的近期尾部并为后续工具轮次留出空间。
- 小窗口的输出预留不会超过窗口的四分之一；未知模型保留保守阈值。
- 少量新增消息不会反复重写已有摘要；完整用户请求与错误信息继续保留，原始 JSONL 可检索。
- 触发与保留尾部采用一致的文本 token 估算，覆盖中文。

## 3. 设计与契约

根因：run_turn 在轮次开始、每次模型请求前、轮次结束检查阈值；压缩固定保留 20k tokens，
没有扣除系统提示和摘要占用，也没有为下一次请求留出空间。未知模型阈值约 25k tokens，
较小窗口还可能被固定 16,384 tokens 输出预留耗尽。已有摘要加少量消息被反复压缩。

修法：沿用每次请求前检查和无模型工具输出清理；自动压缩使用扣除固定输入后的预算，
规划时计算完整本地 brief 和实际保留消息的总占用，目标降到输入阈值的 75%。
只替换完整消息，不截断用户原文。若不可压缩输入主导而无法达到目标，避免重写相同摘要。
手动 /compact 保留原有尾部语义。模型摘要仍有本地 fallback。

## 4. 执行计划

- [x] 添加会失败的连续工具轮次、小窗口与中文回归测试。
- [x] 实现自动压缩预算、共享规划与重复触发保护。
- [x] 运行 compact、agent loop 及默认全部目标测试，记录退出码。

## 5. 执行证据

基线：上轮 `cargo test compact -- --test-threads=1` → 0，39 项通过；没有覆盖阈值重新触发。

- RED：`cargo test --locked --lib maybe_compact_leaves_headroom -- --test-threads=1` → 101。
  未知模型压缩后仍有 145,328 字节，超过 100,000 字节触发线，新增断言失败。
- GREEN：`cargo test --locked --lib compact -- --test-threads=1` → 0，46 项通过。
  连续 5 轮小工具输出、未知模型/32k 模型、中文与工具定义计入预算、大结果保留完整调用对均通过。
  实际 run_turn 执行 5 次成功的 ls 调用、6 次模型请求，只触发一次完整压缩。
  摘要 provider 不可用走本地 brief；模型输出过长时保留本地 brief 并记录已发生的 usage。
  日志：`/tmp/nanopi-compact-green.log`。
- 全量：`cargo test --locked --all-targets -- --test-threads=1` → 0，1885 passed、1 ignored。
  日志：`/tmp/nanopi-compact-all-targets.log`。
- 最终强化低收益测试：`cargo test --locked --lib auto_compact_avoids_low_yield -- --test-threads=1` → 0。
  固定提示过大且确有可压缩边界时，收益不足仍不触发重写，全部消息保持不变。
  此次全量后仅改测试与注释，生产逻辑未变；日志 `/tmp/nanopi-compact-low-yield.log`。
- `git diff --check` → 0。新增代码片段用 rustfmt 格式化，未格式化整个既有文件。
- `python3 .codestable/tools/check-compliance.py --root . --change .codestable/changes/2026-12-12-compact-retrigger --phase accept --converge --agent` → 0，合规检查通过。
- 重新打包：`cargo build --locked --release --target x86_64-unknown-linux-musl` → 0；二进制报告
  `nanopi 0.17.5 (10e5e2d-dirty, built 2026-12-12)`，无 ELF interpreter / `NEEDED` 动态依赖。
  UPX 未安装，产物保持未压缩，符合当前 v0.17.5 musl 产物形态；文件为 7,337,480 字节。
- 打包 smoke：`--help`、离线 diagnostics summary、本地模拟 OpenAI SSE 的 5 轮 `ls` 工具循环 → 0；
  6 次普通模型请求、1 次摘要请求、1 次完整压缩，用户中文原文保留。
- 分发：更新 `dist/nanopi-v0.17.5-linux-x86_64-musl`、tar.gz、SHA-256 和 `dist/release-0.17.5/` 副本；
  首轮未压缩构建已通过 3 次 SHA-256 校验。随后安装系统 `upx-ucl` 3.95，使用 `upx --best --lzma` 重打包，
  从 7,337,480 降至 2,492,672 字节（压缩率 33.97%）；压缩完整性测试通过，help / diagnostics /
  本地模拟 5 轮工具调用（1 次 compact、用户原文保留）均通过。最终 tar.gz 和两份二进制校验再次通过。

留痕判定：命中行为与测试策略变更；本 Change Package 记录预算规则和失败复现。
可复用结论：压缩的成功标准应检查总输入是否留下空间，不能只检查 chars_after < chars_before。
结论已留在本包，无另建知识文档。

## 6. 验收结果

自动压缩预算、连续工具循环、模型摘要 fallback、语言/否定约束原文与调用对完整性通过自动验证。
触发与规划共用 Unicode-aware token 估算；日志仍显示原有 chars/4 近似 token 值，不作为阈值事实源。
单条不可分消息或固定输入本身过大时，无法承诺总输入低于阈值；此时保护原文并抑制低收益重复压缩，
不以简单截断换取预算达标。没有新增配置、依赖或远程请求路径。
打包版本沿用 `0.17.5`；build ID 带 `-dirty`，因为相关源代码尚未提交。

## 7. 遗留事项

切出终端再切回输出消失是独立问题，仍待修复。本轮已重新生成 `0.17.5` 本地 musl 安装产物，未提交代码。
