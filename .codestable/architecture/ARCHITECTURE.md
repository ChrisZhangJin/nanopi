---
doc_type: architecture
title: nanopi 架构总入口
status: draft
---

# nanopi 架构总入口

2026-12-06 接入骨架，仅记录本次涉及的事实；完整历史文档保留在 docs/ 和 .planning/。

## 项目简介

Rust CLI 编程 Agent，默认无 WASM 运行时，支持 TUI 与 print 模式。

## 核心概念

Agent 负责模型与工具迭代；Provider 处理流式协议；TUI 消费 AgentEvent。

## 模块索引

- CLI 与模式入口：src/main.rs、src/mode/。
- Agent 与工具：src/agent/、src/tool/。
- HTTP/SSE：src/provider/、src/net.rs。
- 终端呈现与通知：src/render/。
- 本机诊断与离线汇总：src/diagnostics/；由 CLI opt-in，独立 writer/watchdog 线程写入有界 JSONL，summary 读取同一版本事件。

## 已知边界

用户会话 transcript 承载内容与恢复语义；运行诊断不得把用户内容复制到性能日志。
诊断目录使用 owner-only 权限，生产路径只做非阻塞投递；详细记录轮转后必须通过 summary 的完整性字段区分“可比较的总量”和“保留的明细”。

`src/command.rs` 区分受保护内置命令和 fallback 命令；`src/mode/tui.rs` 的 palette 是统一解析入口。
唯一用户插件注册 `/preview` 时替换内置入口，插件卸载/冲突后恢复内置；插件执行失败仍走原错误通道。

`src/config.rs` 的 `[experimental] nightly_dream` 默认 false，项目配置不能授权后台模型调用。
`src/memory/schedule.rs` 从用户磁盘 profile 读取开关，启动询问与安装使用当前 profile，worker 使用调度固定的 profile；
关闭后 worker 在请求模型前暂停，手动 `/dream` 与管理命令不受影响。
