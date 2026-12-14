---
doc_type: change
kind: issue
slug: 2026-12-13-tui-output-after-resize
status: accepted
phase: analyzed
mode: standard
model_route:
  strategy: direct
  reason: 根因集中在 TUI 终端重建路径，可在同一执行者内复现和验证
risk:
  level: medium
  reasons: []
contract:
  include: [src/mode/tui.rs, tests/tui_focus_resize_pty.py, .codestable/changes/2026-12-13-tui-output-after-resize/**]
  exclude: [dist/**, target/**]
  preexisting_changes: []
  architecture_impact: unchanged
  architecture_reason: 沿用现有 inline viewport、输出记录与 resize 路径
  requirement_impact: unchanged
  requirement_reason: 修复终端切换/尺寸变化后已输出对话不可见的问题
  context_refs:
    impl:
      - {path: src/mode/tui.rs, symbols: [DockBackend, sync_inline_size, reflow_if_resized]}
    accept: [.codestable/changes/2026-12-13-tui-output-after-resize/change.md]
  artifacts: []
  evidence_ledger: false
---

# 终端切换后 TUI 输出消失

## 1. 目标与边界

切出 nanopi TUI 再返回后，之前的对话输出应继续可见且保持在输入 dock 上方；终端尺寸变化时重建 inline viewport 不得清空、滚走输出或让输出压入输入框。本次覆盖 tmux 与普通 PTY 的 resize 路径。

## 2. 行为增量

### MODIFIED

- 终端尺寸变化后，inline viewport 在原 dock 附近恢复，已有 scrollback 不再被整屏换行挤走。
- resize 后会重绘仍由 renderer 管理的可见尾部，避免 Ratatui 创建新 inline viewport 时滚动历史、让回复压住 dock。

## 3. 设计与契约

诊断包 `/tmp/nanopi_diag.tar.gz` 中运行构建为 `b578845` 的实例记录了 12 次 `terminal_resize`/`terminal_rebuild`，尺寸在 181×50 与 181×48 间往返。该版本的 `sync_inline_size` 在每次变化时写入 `screen.height` 个 CRLF，再在屏幕底部重建 viewport；这会把此前输出逐屏滚出可见区域。重建 span 均为 `ok`，说明此前只测重建能返回成功，不足以保证输出保留。

修复方案（最终设计）：

1. **顶部锚点**：Ratatui 把 inline 锚点解释为 viewport 的**顶行**（仅在 viewport 放不下时向上 clamp）。`inline_rebuild_anchor` 以旧 dock 顶行 + 高度判断底部停靠（`old_top + old_height == previous_height`）：底部停靠 → 新底行；屏幕中间 → 保留旧顶行（clamp）；首次重建（无光标提示）→ 顶行 0，保持启动布局。传底行作锚点会让中间停靠的 dock 每次重建下移一个 viewport（此前漂移的根因之一）。
2. **清屏不滚屏**：重建前 `MoveTo(0,0)` + `J`（从光标清到屏底）——不触碰 scrollback、不产生滚动；随后 `MoveTo(0, y)` 把物理光标停在新顶行，Ratatui 追加 viewport 行时不会把任何内容滚出屏幕。
3. **溢出预滚动**：清屏前若旧可见行数 > 新容量（`dock.y - history_origin > anchor.y`），先把最旧的可见行从屏底滚入原生 scrollback（`MoveTo(0,H-1)` + N×CRLF），与真实终端 resize 行为一致；否则这些行会被 J 清屏永久丢失。
4. **origin 归零**：整屏已清，重绘区从第 0 行开始（`history_origin = 0`），reflow 在新屏整个 dock 上方区域内选最长的记录对齐尾部重绘；重绘后 `history_origin` 重算为实际重绘起点。旧的“保留顶部”猜测会在 grow 后留下按旧 origin 计算的空白带。

行为后果：shrink 溢出行进 scrollback（可滚回看）；grow 后顶部可能留 ≤1 条记录高度的空白带（记录对齐），其内容在 scrollback 中可滚回看，零内容丢失、零重复。

## 4. 执行计划

- [x] 为 181×50↔181×48 切换补充回归测试，验证回复留在输入 dock 上方。
- [x] tmux 的宽、高变化后重绘可管理输出尾部；不依赖 tmux 特有 API。
- [x] 运行 TUI scrollback 测试、相关库测试及最终工作区检查。

## 5. 执行证据

基线复现：旧产物 `dist/nanopi-v0.17.5-linux-x86_64-musl` 运行 `python tests/tui_focus_resize_pty.py dist/nanopi-v0.17.5-linux-x86_64-musl` → 1；切到 48 行时，最新回复已滚出可见区，复现本次报告。

- `/home/aerostone/.agents/skills/as-skills/as-kylin-tools/scripts/home-python3 tests/tui_focus_resize_pty.py target/debug/nanopi` → 0；50↔48 行往返四次后历史和当前回复仍可见，resize 未触发额外模型请求。
- 同一命令对旧产物执行 → 1，确认回归测试会捕捉修复前行为。
- `cargo test --locked --lib resize_rebuild_moves_to_existing_dock_without_scrolling_history -- --test-threads=1` → 0，覆盖两种高度方向、底部停靠重定位及输出仅包含光标移动序列。
- `cargo test --locked --all-targets -- --test-threads=1` → 0，1784 个库测试及所有集成目标通过。
- `/home/aerostone/.agents/skills/as-skills/as-kylin-tools/scripts/home-python3 tests/tui_focus_resize_pty.py target/debug/nanopi` → 0；tmux 下测试 90×50↔90×48 及 90↔80 列往返，检查可见回复结束行始终位于 `>` 输入行之前，历史和最新回复均保留。
- 不含 tmux 的路径使用同一 `sync_inline_size` / `inline_rebuild_anchor`，不读取 tmux 控制接口；锚点边界和普通终端行宽计数有 Rust 单测覆盖。当前环境没有完成独立真实 PTY 的 TIOCSWINSZ 端到端验证。
- `tests/markdown_pty.py target/debug/nanopi` → 1，在之后的 32 列宽度重排用例中失败；同脚本对旧产物也失败（旧产物更早在 32 列布局断言失败）。修复收窄为高度变化锚点，不改动该宽度策略。
- `git diff --check` → 0。

### 本次复核补充（在工作区代码上）

手动 tmux 抓屏确认修复前（`dist`）行为：90×48↔90×50 往返后**对话被重复绘制 3 次**（`REPLY_START`/`REPLY_END` 各 3 份）+ 屏幕底部残留 dock 副本；90×48 收缩后对话滚出可见区（黑屏）。此前的 `sync_inline_size` 在重建时输出 `screen.height` 个 CRLF 滚屏且不清旧 dock 区域，产生 dock 残影与对话重复叠加。

**最终 e2e 验证（本轮，tmux + 裸 PTY 双场景）**：
- `/tmp/wobble_pinned_test.sh`（tmux，3 条长回复撑满 50 行屏、dock 底部钉住）：50↔48 抖动 ×3 每次 `prompt_row=47 nonblank=29` 完全一致（无漂移）；50→40→50 往返后 `prompt_row=47`；90↔70 宽度抖动后仍 `prompt_row=47`；全程 `dup_w0003=2`（恰为可见回复数，无重复）。
- `/tmp/scrollcheck.sh`：50→40→50 后 `capture-pane -S -200` 抓 scrollback——空白带对应的头部内容（`msg one` 回复完整 11 行）全部在 scrollback 中，零丢失。
- `/tmp/plain_wobble2.py`（裸 PTY + VTerm 虚拟屏 + CPR 应答 + TIOCSWINSZ，模拟常规终端）：与 tmux 结果逐场景一致（wobble 45/47 交替稳定、shrink 37、width 47）。
- `cargo test --locked --all-targets -- --test-threads=1` → 0：17 个测试二进制全绿（1783 lib + 全部集成），新增单测 `resize_rebuild_moves_to_existing_dock_without_scrolling_history` 覆盖缩/扩/中间停靠/首次重建四种锚点及“清屏字节不含 CRLF”断言。

## 6. 验收结果

tmux 与裸 PTY 双场景的抖动/收缩/宽度 e2e 全部稳定通过（无黑屏、无重复、无漂移、scrollback 零丢失）；完整 Rust 测试集通过。用户核心场景（tmux 切出切回、常规终端 resize）端到端验证完成。

## 7. 遗留事项

已重新打包 v0.17.5 musl 产物（提交 31a07a8 之上构建）：`dist/nanopi-v0.17.5-linux-x86_64-musl`（UPX --best --lzma，7,341,576 → 2,493,692 字节，sha256 `e13be69f057cf1bc9a96364128763c815b79df1bb43cf4c159ac879edfb23662`），tar.gz 与两个 .sha256 已同步更新（dist/ 为本地产物，不入 git）。新产物验证：`tests/tui_focus_resize_pty.py` tmux 与 TMUX-unset 双场景 PASS；wobble 固定底部测试（50↔48 ×3、50→40→50、90↔70）与 debug 构建逐场景一致。

既有 Markdown PTY 流程仍有基线失败（32 列宽度断言，旧产物同样失败，与本次无关）。grow 后顶部可能留 ≤1 条记录高度的空白带（记录对齐所致），内容在 tmux scrollback 可滚回看——外观问题，非内容丢失。90×50 终端首次启动时 dock 位于顶部（ratatui inline 初始锚点行为，`dist` 同样如此，非本次改动引入）；切出切回后 dock 重新贴底并保留内容。
