# 假死与输出内存修复（2026-12-06）

基于工作区 HEAD `2160237` 修复已复现的追加消息死锁、命令输出内存增长、文件读取预算失效及流式请求无限等待。原有未提交的 Markdown、压缩和会话工具改动保留；本次没有创建提交或更新已安装版本。

## 行为与边界

| 问题 | 修复后的行为 | 主要位置 |
|---|---|---|
| 模型响应中第 33 条积压消息堵住 TUI | 非阻塞投递；满队列或关闭时保留为后续消息，后来的消息继续排在其后；界面继续处理事件、Esc 和退出信号 | `src/mode/tui.rs` 的 `try_steer`、`steer_or_queue` |
| bash 执行期间缓存全部输出 | 每路输出仅保留有限预览；溢出边读边写，日志最多 64 MiB；正常结束、失败及超时统一执行预览限制 | `src/tool/bash.rs` |
| read 先读完整文件、首行绕过限制 | 异步按块扫描；最多保留 50 KiB 内容与有限行缓冲；首行也受上限约束；整文件指纹按块计算 | `src/tool/read.rs`、`src/tool/file_state.rs` |
| 响应头后不再来数据，或结束后连接不关闭 | 两种 provider 默认连续 120 秒无数据时失败；完成标志之后最多等待两秒；Anthropic 收到 `message_stop` 即结束 | `src/provider/{sse,openai,anthropic}.rs` |

- `NANOPI_STREAM_IDLE_TIMEOUT_SECS` 可设置空闲秒数，`0` 关闭空闲超时；格式错误使用 120 秒默认值。心跳和分段数据重置空闲计时，不限制正常响应的总时长。完成后的两秒收尾上限独立生效。
- bash 继续排空超出磁盘预算的输出，避免子进程因管道满而堵住。截断、日志写入失败、超时和读取失败都有明确提示；取消会清理尚未交付路径的临时日志。
- 小文件、分页行号、完整行统计、图片返回和写入前的文件变化检测保持原契约。图片先探测格式并检查大小，读取过程中也执行大小上限。FIFO/设备不作为普通文件读取。
- 超长首行返回 UTF-8 完整前缀并说明该行被截断，不把下一行的 offset 伪称为该行剩余内容的读取方式。
- 大文件仍需扫描全部字节来统计行数及维护完整指纹；内存有界，处理时间仍随文件大小增长。

## 验证

工具链使用已存在的 `/tmp/nanopi-toolchain`，Cargo 缓存为 `/tmp/nanopi-cargo`，没有引入新依赖。

```sh
PATH=/tmp/nanopi-toolchain/bin:$PATH CARGO_HOME=/tmp/nanopi-cargo \
  cargo test --locked --all-targets --no-default-features -- --test-threads=1
PATH=/tmp/nanopi-toolchain/bin:$PATH CARGO_HOME=/tmp/nanopi-cargo \
  cargo check --locked --all-targets --features wasm
PATH=/tmp/nanopi-toolchain/bin:$PATH CARGO_HOME=/tmp/nanopi-cargo \
  cargo build --locked --bin nanopi
python3 tests/hang_pty.py target/debug/nanopi
python3 tests/markdown_pty.py target/debug/nanopi
```

- 默认功能全部测试：15 个目标，1835 通过、0 失败、1 忽略，退出 0；包含两种 provider 的真实 CLI/本地 HTTP 超时、完成后持续心跳及正常长响应测试。日志 `/tmp/nanopi-hang-fix-final-tests.log`。
- 可选 WASM 只做全目标编译检查，不代表执行了 WASM 运行时测试。日志 `/tmp/nanopi-hang-fix-final-wasm.log`。
- 默认可执行文件已重新构建；日志 `/tmp/nanopi-hang-fix-final-build.log`。
- `tests/hang_pty.py`：同一回合中压满 32 条 steer，再提交第 33 条；验证后续队列回显、输入响应、256 个恢复数据帧的消费、Esc 取消和 SIGTERM 退出。退出 0。
- 原有 `tests/markdown_pty.py`：流式 Markdown、缩放、历史、未提交输入及本地预览验证通过，退出 0；证据 `/tmp/nanopi-markdown-pty-zwcvgv5m`。
- 格式检查覆盖新改的工具源文件和 Rust 集成测试；`git diff --check` 通过。未全量格式化原有未提交的 TUI/Markdown 改动。

使用同规模受控输入的内存测量如下。单位为 nanopi 单进程的峰值 RSS，不包含模型测试服务、tmux 或工具子进程；数值有采样波动，回归测试不依赖固定的 RSS 阈值。

| 输入 | 修复前峰值 | 修复后峰值 | 修复后送往下一次模型请求的工具内容 |
|---|---:|---:|---:|
| bash 输出 32 MiB | 约 124 MiB | 约 29 MiB | 约 30 KB，另给出日志路径 |
| read 读取单行 8 MiB、limit=1 | 约 81 MiB | 约 26 MiB | 约 50 KiB，附截断提示 |
| read 读取 64 MiB 短行文件、limit=1 | 约 90 MiB | 约 26 MiB | 1024 字节 |

内存及终端原始证据：`/tmp/nanopi-hang-fixed-n8jzv688/results.json`。修复前记录在 `/tmp/nanopi-hang-audit-20261206/`。本轮独立差异（以原有工作区为基线）在 `/tmp/nanopi-hang-fix-task-only.patch`。

本次验证针对上述四项问题，不将其外推为所有空闲卡顿的统一根因。没有访问真实模型服务，没有替换系统安装版本，也没有执行线上部署。
