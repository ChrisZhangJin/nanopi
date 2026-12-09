---
doc_type: explore
type: question
date: 2026-12-09
slug: sudo-temporary-authorization
topic: sudo 审批是否支持限时授权
scope: src/sudo.rs、src/tool/bash.rs、src/mode/tui.rs 及启动配置
keywords: [sudo, permission, temporary-authorization]
status: active
confidence: high
---

## 问题与范围

确认 nanopi 的 sudo 确认是否能在用户批准后维持一定时间，到期恢复逐条询问。本次仅检索代码，未修改运行逻辑、配置或系统权限。

## 速答

当前没有限时授权。默认 `ask` 对每次包含 sudo 的 bash 工具调用单独询问，`auto` 跳过确认，`never` 拒绝；`auto` 不会自动过期。系统 sudo 的认证状态与 nanopi 的交互审批是独立的两层检查。

## 关键证据

- `src/sudo.rs:54`：`SudoConfig` 只有 `mode` 和 `agents`，没有授权时长字段。
- `src/sudo.rs:117`、`src/sudo.rs:124`、`src/sudo.rs:128`：运行策略没有到期时间，保存在只初始化一次的 `OnceLock<Policy>` 中。
- `src/tool/bash.rs:117`：bash 工具在创建 shell 子进程前调用 `sudo::check(&cmd)`。
- `src/sudo.rs:254`：`Role::Tui` 加 `SudoMode::Ask` 每次调用 `ask(cmd).await`，没有查找既有临时授权的分支。
- `src/sudo.rs:219`、`src/sudo.rs:243`、`src/mode/tui.rs:3561`：请求只携带命令和一次性布尔回复通道，TUI 回复当前请求后清除待确认状态，没有保存批准期限。
- `src/sudo.rs:151`、`src/sudo.rs:278`：启动时使用 `sudo -n true` 探测可用性；需要密码、不可用、`never` 及子代理禁用规则会先行拒绝。
- `src/sudo.rs:66`：项目配置只能收紧用户配置，不能将默认 `ask` 放宽为 `auto`。

## 细节展开

当前 TUI 仅提供允许本次请求或拒绝，提示为 `allow? y = run it n / Esc / Enter = refuse`（`src/mode/tui.rs:3521`）。一次 bash 调用可以含有多条 shell 命令，因此这里的审批粒度是整个 bash 调用字符串，并非对字符串里的每个 sudo 分别确认。

配置选择在启动时转为固定策略（`src/main.rs:763` 至策略设置处 `src/main.rs:777`）。将用户配置设为 `auto` 可以取消后续进程的交互确认，但这不是一个会到期的授权，也不能代替操作系统授予的 sudo 能力。

## 未决问题

- 尚未定义限时授权是否只覆盖当前 TUI 进程，或需要跨会话、跨子代理生效。
- 未验证本机 sudo 凭证缓存及时间戳作用域；没有执行 sudo 或任何提权命令。
- 本次为静态代码探索，没有运行测试。

## 后续建议

若希望授权一段时间后恢复询问，可在现有 `ask` 流程增加仅存内存、带到期时间且可撤销的授权状态；这是新增能力，尚未实现或批准具体设计。

## 相关文档

- `README.md:603`：sudo 的配置、运行角色与限制说明。
- `config.toml.example:485`：sudo 配置示例。
