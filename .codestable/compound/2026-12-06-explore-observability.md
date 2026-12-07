---
doc_type: explore
type: question
date: 2026-12-06
slug: nanopi-runtime-observability
topic: 卡顿复现后是否需要补强运行时可观测性
scope: TUI 运行状态、诊断消息、provider 流和工具结果
keywords: [observability, hang, diagnostics, tui]
status: active
confidence: high
---

## 问题与范围

用户询问上一轮修复后是否还应加强 nanopi 可观测性。本次只读检查 CLI/TUI 的状态展示、运行时诊断与会话工具记录，不修改产品代码，不设计外部遥测服务。

仓库缺少 `.codestable/attention.md`；本探索记录只保存本次可复用的证据，不据此初始化其他流程文件。

## 速答

应该加强。nanopi 已有 TUI elapsed 状态、重试 notice、工具卡片和会话 transcript，足以发现部分正常失败；缺口是缺少可供事后分析的、带阶段与时间的本地诊断记录，也没有报告诊断队列丢弃量。上轮用临时 PTY/HTTP harness 找到问题，但真实运行机器无法导出同等证据。优先实现默认关闭、用户启用后写入权限受限且有轮转上限的本地结构化诊断日志，并记录独立事件循环心跳。

## 关键证据

1. TUI 将模型整段等待统一展示为 `thinking (X.Xs)`；状态是从 turn 开始时间计算，不区分响应头等待、流式事件等待或重试退避：`src/mode/tui.rs:1387-1392`、`:6017-6018`、`:10130-10139`。
2. TUI 的 tick 每 120ms 驱动状态更新，但它与主事件循环处于同一执行路径；若该路径卡住，elapsed 画面也停止刷新：`src/mode/tui.rs:3608-3613`、`:3630-3636`。
3. provider 在超时/重试时会产生 `note!`，TUI 打开时排入滚动区队列；队列满 512 行后静默丢掉最旧记录，调用者看不到丢弃计数，也不生成运行记录文件：`src/render/raw_tty.rs:118-152`。
4. 会话保存工具调用和结果的墙钟时间，但 ToolResult schema 不保存 `elapsed_ms`；运行时事件有耗时，可显示在当次卡片，之后无法从 transcript 获得精确耗时：`src/session.rs:82-100`、`src/mode/tui.rs:8156-8178`、`src/agent/loop_.rs:2424-2435`。
5. 前一轮的 32/33 条 steer 与大文件输入复现记录在 `/tmp/nanopi-hang-fixed-*/` 和测试 harness，而非可由实际用户运行收集的诊断接口。repo 有 MCP transport 专项诊断，但无通用 `--debug`、`--verbose`、`--diagnostics` 文件导出选项。

## 细节展开

建议区分三类“卡住”，否则一个通用 spinner 继续给出含糊信息：

- **事件循环仍在运行、等待外部进度**：以结构化状态记录 `provider_headers_wait`、`provider_stream_wait`、`retry_backoff`、`tool_running`、`shutdown`，含阶段开始时间、最后一次输入/输出事件时间、重试次数及退出原因。
- **事件循环未前进**：TUI task 自己无法报告自己的阻塞。独立于该 task 的 watchdog 应读取原子 heartbeat，并在超阈值时写一条 `event_loop_stalled` 记录，含最近可见阶段及进程运行时间；心跳正常但 provider 阶段过久则是另一类情况。
- **资源增长或压力**：提供进程当前/峰值 RSS（Linux `/proc` 可用时）、内存采样时间和阈值事件。默认低频采样或仅在诊断启用时采样，避免给低资源目标增加持续负担。

建议采用简洁、无新运行时依赖的 JSONL 本地 sink。默认关闭，由显式 `--diagnostics` 或环境变量打开；路径、最大文件数和单文件上限固定、权限为用户私有。每条记录带 UTC 时间、单调时钟相对耗时、build id、session id、phase/event、duration、错误分类和队列计数。绝不记录 API key、请求头、完整 prompt、模型回复、bash 原始输出或用户文件内容；路径和工具参数只在用户额外选择显式高细节模式后才考虑记录。对已有 `raw_tty` 队列增加 dropped-count，诊断停用时避免无界缓存。

先做本地、可控、可导出的诊断，不接入 OpenTelemetry、云端日志或常驻追踪依赖。这样能保住 nanopi 的小体积与无运行时依赖目标，也让用户能选择何时收集日志。

## 未决问题

- 默认关闭和用户显式 opt-in 是否符合用户对“遇到问题后能拿到日志”的期望。
- 需要 TUI 内命令显示/导出日志，还是仅提供一个稳定的 `NANOPI_DIAGNOSTICS_PATH` 运行方式。
- watchdog 阈值应采用固定值还是诊断配置；需覆盖慢终端、SSH/tmux、低端 ARM 的基准测试。
- Windows 是否纳入首轮 RSS 采样；其他事件日志可以先跨平台。
- 本仓暂无 `.codestable/attention.md`，需在执行设计前确认项目自己的文档/诊断策略。

## 后续建议

把阶段事件、独立 TUI 心跳、丢弃计数和本地受限日志整理成一份最小 feature 设计，再明确 opt-in 与敏感字段边界。

## 相关文档

- `docs/hang-fixes.md`：卡顿与内存问题的修复和本机复现记录。
- `/tmp/nanopi-hang-fixed-n8jzv688/results.json`：本轮验证中的内存与终端证据。
