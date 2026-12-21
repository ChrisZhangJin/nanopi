# 0.19.3 问题记录

已完成的 0.19.1/0.19.2 记录（#1–#15）已从本文件移除，历史见 git 历史（commit `fbd5923`）与 [docs/releases/v0.19.2.md](docs/releases/v0.19.2.md)。

**状态索引：** #1 已完成，#2 已完成，#3 已完成，#4 已完成，#5 已完成，#6 已完成，#7 已完成，#8 已完成，#9 已完成，#10 已完成。

## 1. 无价格模型的 Economy 成本估算严重失真

状态：已完成（c44fa82 无价不计成本惩罚、`Est. cost` 显示 `unknown`；1f89ecb 补 hy4-flash 与 deepseek-v4.1-flash-1214 内置价；15e5616 统计忽略损坏的 outcome 行；3938f4e 缓存命中的输入按缓存价计费）。

### 现象

agent 面板的路由候选表中，`tencent/hy4-flash` 与 `tencent/deepseek-v4.1-flash-1214` 显示 `Est. cost $24.365`、成本惩罚 3.00（Score -3.000），而 `mimo-v2.6-flash` 只显示 $1.308。这些都是便宜模型，估算明显失真。

### 已核实代码事实

- `src/models.rs:748`（`deepseek-v4.1-flash`）与 `src/models.rs:1708`（`hy4-flash`）均为 `metadata: TOOLS`：既无 `price_in`/`price_out`，也无 `cost` 分数。
- `src/worker_routing.rs:568`：没有 `cost` 时 `cost_score` 默认 `3.0`。
- `score_candidates`（`src/worker_routing.rs:1009` 起，raw cost 折算在 1022–1037，成本惩罚在 1047–1052）：只要有任一候选有价，无价候选按 `cost_score_usd(3)=$3/Mtok` 折算（`cost_score_usd` 在 `src/worker_routing.rs:978`）；而 `mimo-v2.6-flash` 内置价 $0.14 入 / $0.28 出（`src/models.rs:1076-1082`），混合约 $0.16/Mtok，相差约 19 倍。
- 成本惩罚取 `raw/base − 1` 后 clamp 到 `COST_PENALTY_CAP = 3.0`（`src/worker_routing.rs:960`、1049），所以 17.6 被截成 3。
- token 估算：难度 medium 时，没有自身 outcome 行的候选，取其他模型 medium 行的平均，约 8.12M；其中缓存命中的输入也按全价计费。
- mimo 唯一一条 medium outcome 行 `tokens=0`、耗时 10.8M ms（3 小时），使它拿到最高时间惩罚 1.50（`0.5 × (SPEED_MULTIPLE_CAP − 1)`，`src/worker_routing.rs:964/967`）。
- hy4 的 7 天延迟 1232ms 有展示，但不参与时间惩罚计算。

### 方案

- 既无价格又无 `cost` 分数时，不计成本惩罚，表中 `Est. cost` 显示 `unknown`（与缺失延迟的显示方式一致）。
- 可选：为这些模型补内置价格，但只使用用户提供的真实价格。
- 平均 token/耗时时忽略损坏的 outcome 行（`tokens=0` 或耗时离谱）。
- 缓存命中的输入按缓存价计费。
- 修复前的临时办法：在 `/account` 模型设置中填写真实价格。

### 预期验收

- 无价模型在表中成本惩罚为 0、`Est. cost` 显示 `unknown`。
- 有回归测试复现 $24.365 vs $1.308 这一案例。
- 损坏的 outcome 行不再决定时间惩罚。

## 2. 每个 worker agent 只允许一个目标（当前为 1–2 个）

状态：已完成（e354f33）

### 现象

一个 worker 同时拿到两个互不相关的目标（`docs: write release notes` 与 `release: push/tag/delete the branch`）。路由只跟随第一个目标的 tag；两套结果与验收标准混在一份报告里，任一目标失败即整个 agent 失败，还会扭曲模型的成功率统计。

### 已核实代码事实

- `src/tool/agent.rs:470`：`goals` 的 `"maxItems": 2`；`src/tool/agent.rs:482`：步骤 `goal` 字段 `"maximum": 2`；`src/tool/agent.rs:459` 描述写「1-2 goals … More than 2 goals: split」；`src/tool/agent.rs:381`（契约 doc）与 `src/tool/agent.rs:516`（工具描述）同样是 1–2 goals。
- `src/agent/brief.rs:199`：契约文档写 1–2 goals；`src/agent/brief.rs:244`：`GOALS_MAX = 2`；`src/agent/brief.rs:567`：归档加载用 `(1..=GOALS_MAX)` 校验。
- `src/agent/system_prompt.rs:248`：「Every agent gets 1-2 goals」。
- 断言这些的测试：`src/agent/brief/tests.rs:990`（用 `GOALS_MAX` 构造上限 goals 的归档测试）、`src/agent/system_prompt/tests.rs:430`（断言 `1-2 goals` 文案）、`src/tool/tests.rs:737`（基线 spec 含 `maxItems: 2`）。

### 方案

- 上限改为恰好 1 个目标；步骤的 `goal` 字段改为可选或固定为 1。
- 指导文案：两个互不相关的目标，有依赖时改成链式（chain），无依赖时拆成并行 agent。
- 删除「多于一个目标必须用 full 报告」的规则。
- 旧的 2 目标归档必须仍能在 agent 面板和报告中渲染。

### 预期验收

- 提交 2 个目标的 dispatch 被拒绝，并提示拆分。
- schema、工具描述与系统提示一致地写 1 个目标。
- 路由 tag 取唯一目标的 tag。
- 旧的 2 目标归档仍能渲染。

## 3. 实现 watch-sidecar（后台轮询、零 token 唤醒会话）

状态：已完成（80d8e93 核心模块/配置/轮询/去重/限额；0c5a324 TUI 投递；0a4ce16 `/watch` 命令、状态徽标、文档）。与本地 workbench 的端到端验证：未核实。

### 现象

长时间开着的会话需要发现新的 workbench 工作，但空闲时不能为此花模型 token；workbench 是 pull-only，服务器从不推送、不唤醒 agent。设计见 [docs/design/watch-sidecar.md](docs/design/watch-sidecar.md)（2026-12-20 已按 workbench 现状修订，含 §12 评审意见）。

### 已核实代码事实

- 注入点 `pick_follow_up_with_registry_held`（src/mode/tui/follow_up.rs:138），两个调用点：event_loop.rs:268（空闲 tick）、event_loop.rs:613（turn 结束）；返回值必须走到 `StartTurn`，不得加第三个调用点。
- 打字门 `hold_unsolicited`（follow_up.rs:79）：watch 通知须受门限制（与 agent report 不同）。
- `queues_empty`（event_loop.rs:300）必须把待投递的 watch 通知计入，否则空闲压缩会与通知抢时机。
- workbench 侧：`wb inbox --watch` 一行 `{"count":N,"keys":[...]}`（只读，wb:9-10）；watch token 唯一 scope `read_inbox_summary`（workbench.py:22、226）。

### 方案

- 按设计 §10 P1 拆成约 3 个顺序 agent：① watch 模块 + 配置 + 单测；② TUI 接线（event_loop/follow_up/`queues_empty`/reset）；③ `/watch` 命令 + 状态徽标 + 文档 + 本地 workbench 端到端。
- 同时落实设计 §12 评审建议（退出清理、ask_user 隐藏、renotify/状态行计数、滚动窗口、keys 截断文档）。

### 预期验收

- 设计 §10 的单测与 TUI 层测试全部通过。
- 退出清理已验证：quit 后无残留轮询进程（进程组已杀）。

## 4. v0.19.2 发布缺少 Windows 二进制

状态：已完成（95d02dc 门控 unix-only 的 `precreate_private`；5163e93 修复 `-D warnings` 下的 dead_code）。下一次 CI `check (windows)` 与 release windows job 的实际结果：未核实。

### 现象

release run #24 的 windows-x86_64 失败，exit 101；其余 10 个构建成功、9 个 asset 挂载。另外 ci.yml 的 `check (windows)` 作业（windows-latest 上 `cargo check` + `RUSTFLAGS=-D warnings`，ci.yml:74-77）在 f107728 推送时就已失败——破坏在 release tag 之前就可见，不只是 release run 的问题。

### 已核实代码事实

- `precreate_private` 使用 `std::os::unix` 且无 cfg 门，Windows 目标编译失败；`95d02dc` 加 `#[cfg(unix)]` 修复了编译错误。
- 但 main 上 `RUSTFLAGS='-D warnings' cargo check --target x86_64-pc-windows-gnu` 仍 exit 101：2 个 dead_code 警告——`checkpoint_marker_message`（src/agent/checkpoint.rs:327）与 `message_size`（src/agent/compact.rs:233），仅从 cfg(unix) 代码调用。

### 方案

- 给上述两个函数加 `#[cfg(unix)]` 或 `#[cfg_attr(not(unix), allow(dead_code))]`，直到 CI windows-check 变绿。
- 本地发布前检查改为与 CI 同一条命令：`RUSTFLAGS='-D warnings' cargo check --target x86_64-pc-windows-gnu`。

### 预期验收

- 下一版本 CI 的 `check (windows)` 与 release windows job 均通过。
- 本地 pre-release 检查包含上述 windows-gnu `-D warnings` cargo check。

## 5. Economy 探索（economy_explore）

状态：已完成（8c77f07）

### 现象

Economy 总是挑得分最高的那一个模型，用户希望带一点随机性，避免永远只用同一个模型、新模型拿不到数据。

### 已核实代码事实

- `[orchestrator] economy_explore`，默认 `0.15`（`DEFAULT_ECONOMY_EXPLORE`，`src/worker_routing.rs`），`0` 关闭；配置校验在加载时（`src/config.rs` `economy_explore()`）。
- 探索只在得分与最优合格候选相差不超过 `ECONOMY_EXPLORE_MARGIN = 1.5` 的合格候选中抽取，不会跳到贵得多的模型。
- 样本数少于 `LAYER_MIN_SAMPLES` 的候选（冷启动）抽取权重 `ECONOMY_EXPLORE_COLD_WEIGHT = 2.0`，其余为 1.0。

### 预期验收

- `economy_explore = 0` 时行为与之前一致；默认下偶尔选到次优但相近的模型；冷启动模型被更常抽到。

## 6. 仓库根目录与 worktree 出现空的 `..lock` 文件

状态：已完成（11b9414 拒绝空会话路径；0cdae0f 取消跟踪已误入库的 `..lock`）

### 现象

今天 agent 运行期间，仓库根目录与 agent worktree 里出现 0 字节的未跟踪文件 `..lock`（根目录那个修改时间是 12-18 03:35）。

### 已核实代码事实

- `lock_session`（`src/session.rs:476`）把锁文件建在 `"." + file_name + ".lock"`；空路径 `file_name()` 为空，锁文件就是 `..lock`，建在当前工作目录。`append_entry` 在创建锁文件之后才打开 `""` 失败，所以锁文件会留下。
- 已复现来源：测试 `session_recall_reads_the_running_session_only`（`src/agent/loop_/tests.rs:1201`）以 `PathBuf::new()` 调 `run_one_tool(..., ToolCallOrigin::Model)`，Model 来源会记录会话（`records_session`），`append_entry("")` → `lock_session("")`。在空目录里单独跑该测试二进制，该目录里就多出一个 0 字节 `..lock`。所以凡是在仓库根或 worktree 里跑 `cargo test`，就会留下它。
- 生产路径未发现空路径调用者：`--session-file` 由 `child_env.rs:25` 固定传 `<dir>/transcript.jsonl`；TUI/print 的会话路径来自 `session` 模块。

### 方案

- `lock_session` 对空路径（或 `file_name()` 为 `None`）直接返回错误，不创建锁文件。
- 该测试改用临时目录里的路径，或显式不记录会话。

### 预期验收

- 跑完 `cargo test --lib` 后工作目录里没有 `..lock`。
- 有单测：`append_entry(Path::new(""), ..)` 返回 Err 且不建文件。

## 7. worker 的归档环境变量泄漏给子命令（误报 retry_storm）

状态：已完成（9038921）

### 现象

worker 里跑测试时，被测代码继承了 `NANOPI_WORKER_DIR` 等变量，往真实归档里写了假的重试事件，导致误报 `retry_storm`。

### 已核实代码事实

- 源码中只有 `NANOPI_WORKER_DIR`、`NANOPI_TIMELINE_PROC`、`NANOPI_TIMELINE_DISPATCH` 三个变量指向归档文件；`NANOPI_TIMELINE_*` 只有 PROC 与 DISPATCH 两个。
- 9038921 加 `util::shell::WORKER_ARCHIVE_ENV`，bash 工具、后台 job、watch 轮询、MCP stdio 子进程都会移除这三个变量；hooks 本来就 `env_clear()`。`NANOPI_AGENT_ID` 等保留。嵌套 worker 由 `src/tool/agent/run.rs` 显式设置，不受影响。
- 回归测试：bash 与 `job_start` 各一个，断言三个变量不存在且 `NANOPI_AGENT_ID` 仍在。

### 预期验收

- 在 worker 内跑 `cargo test` 不再往真实归档写事件；真实 worker 的端到端确认：未核实。

## 8. 项目 `.nanopi/config.toml` 的 `[hooks.*]` 绕过项目信任门

状态：已完成（4358b14 项目 hooks 需要受信任的项目）

### 现象

设计文档 watch-sidecar §2.3 / Q8 怀疑：项目层 hooks 不受 `project_trusted` 限制。

### 已核实代码事实

- `settings::load_settings(&cwd)`（`src/settings.rs:106`）没有信任参数：它读 `config::load_config(cwd)`，其中 `./.nanopi/config.toml` 经 `merge()` 拼接 hooks（`src/config.rs` ~1566-1596，不看信任），再读 `./.nanopi/settings.toml`（`settings.rs` ~139 起）。调用点 `mode/print.rs:262`、`mode/tui.rs:1044` 也拿不到 `project_trusted`。
- `project_trusted` 在 `main.rs:1067` 算出，只传给 skills、prompt override 与 watch；project pool 与 `[[watch]]` 在 `load_config_layers` 里被单独摘出来不参与 merge，hooks 没有这样处理。
- `PermissionGate::from_cli` 忽略 `_approve`（`src/agent/permission.rs:43`）；唯一的开关是 `--no-hooks`。
- hook 的 `command` 是 shell 命令，所以打开一个不受信任的仓库会在 `session_start`/`input` 等事件执行仓库提供的命令。

### 方案

- 与 pool、watch 同一模式：项目层 hooks（config.toml 与 settings.toml）单独摘出，只在 `project_trusted` 时追加；`load_settings` 增加信任参数。
- 未受信任时打印一行提示项目 hooks 被忽略。

### 预期验收

- 未信任目录下项目 hooks 不触发，`-a` 或已信任后触发；有回归测试。

## 9. 偶发失败的测试 `auto_dispatch_records_a_scored_route_and_skips_unavailable_endpoints`

状态：已完成（783a8b1 测试改为确定性）

### 现象

`tool::agent::tests::auto_dispatch_records_a_scored_route_and_skips_unavailable_endpoints` 基线上约 25% 失败（30 次中 7 次）。

### 已核实代码事实

- Auto 的 Thompson 排序抽样用 `WorkerRouting.uniform` = `random_uniform`（`src/worker_routing.rs:285/1502`，按时间与计数器播种）；Auto 在排序结果里再用 `pick` = `random_index`（同样时间播种，`:284/337`）。两者在测试里都没有固定随机数，排序结果因时间而异。

### 方案

- 测试里把 `uniform` 与 `pick` 换成固定序列（字段已可替换），或为 `random_uniform`/`random_index` 增加可注入的种子。

### 预期验收

- 该测试连续运行 100 次全部通过。

## 10. 编号配置备份无限增长，已移除的 feedback/reviews 残留无人清理

状态：已完成（4f338fa 每个配置保留最新 5 个编号备份；启动时打印一次 legacy feedback/reviews 提示，不自动删除）

### 现象

- 真实 `~/.nanopi` 里累积了 222 个 `accounts.toml.<uuidv7>.bak`，每次保存都新建一个、从不清理。
- 已移除的 feedback 功能（commit 685c126）留下约 64M 的 `feedback/reviews`，无人提示也无人清理。

### 已核实代码事实

- `backup_preserving_existing`（`src/migration.rs`）在普通 `.bak` 已存在且内容不同时，改写 `<file>.toml.<uuidv7>.bak`，之后调用 `prune_numbered_backups(path, NUMBERED_BACKUPS_KEPT=5)`。
- `prune_numbered_backups` 只匹配 `<file name>.<36 位 uuid>.bak`（经 `crate::util::uuid::parse` 校验）的常规文件，按名称（uuid v7 即按时间）排序保留最新 5 个；普通 `<file>.bak`、无关文件与目录一律不动；任何删除错误都被忽略，绝不影响保存。
- `session_gc::legacy_feedback_hint(home)` 检查 `<home>/feedback/reviews` 是否为目录（有界遍历 20k 条目/深度 8 估大小），`report_legacy_feedback` 只向 stderr 打印一行提示，从不删除。

### 方案

- 保存成功后对编号备份做 best-effort 修剪，每个 `<stem>.toml` 只保留最新 5 个。
- print/tui 启动时各打印一次 legacy `feedback/reviews` 提示，由用户自行 `rm -rf`。

### 预期验收

- 连续保存 8 次后编号备份恰好 5 个，普通 `.bak` 与无关文件完好。
- 无 `feedback/reviews` 时不输出提示；存在时输出一行且文件不被删除。
