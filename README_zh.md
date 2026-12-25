<div align="center">

# nanopi

**不装 Node，不装 Python，没有 `node_modules`。**

一个可以直接 `scp` 到没有任何运行时的机器上跑的编码 Agent CLI ——
单文件 ~4 MB 静态 Rust 二进制，移植自 [Pi](https://github.com/earendil-works/pi)。
Alpine 能跑，CentOS 6 能跑，`npm install` 跑不通的地方它也能跑。

[![Release](https://img.shields.io/github/v/release/ChrisZhangJin/nanopi?style=flat-square&color=blue)](https://github.com/ChrisZhangJin/nanopi/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square)](LICENSE)
![Binary](https://img.shields.io/badge/binary-~4%20MB-brightgreen?style=flat-square)
![Static musl](https://img.shields.io/badge/static-musl-informational?style=flat-square)
![Rust](https://img.shields.io/badge/rust-stable-orange?style=flat-square&logo=rust&logoColor=white)
[![CI](https://img.shields.io/github/actions/workflow/status/ChrisZhangJin/nanopi/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/ChrisZhangJin/nanopi/actions/workflows/ci.yml)

[English](README.md) · **简体中文**

<br>

<img src="https://raw.githubusercontent.com/ChrisZhangJin/nanopi/main/img/tui.png" alt="nanopi TUI 截图" width="760">

<p><em>Linux 上的 TUI（macOS / Linux 终端）</em></p>

<img src="https://raw.githubusercontent.com/ChrisZhangJin/nanopi/main/img/tui_win.png" alt="nanopi TUI 截图（Windows）" width="760">

<p><em>Windows 上的 TUI —— 在 Windows 10/11 上跑 <code>nanopi.exe</code> 实拍</em></p>

</div>

---

## 为什么用 nanopi？

- 🚫 **零运行时依赖** —— 不装 Node、不装 Python、不用包管理器。
  下载一个文件，`chmod +x`，直接跑
- 🖥 **能塞进老机器** —— glibc 2.12+（CentOS 6），或者用纯静态 musl 版跑
  Alpine 和其他一切环境
- 🪶 **~4 MB 静态二进制** —— musl + LTO + strip（下载体积 1.6 MB，UPX 压缩后）
- 🧬 **PI-parity** —— 对齐 [Pi](https://github.com/earendil-works/pi) 的用户界面：JSONL 会话、hooks、skills、`-p`、`/fork`、`/resume`
- 🔌 **多 provider** —— 任何 OpenAI 兼容端点（DeepSeek、ollama、vLLM …）以及原生 Anthropic；`config.toml` 里的 `provider` / `api_kind` 可以在 base_url 嗅探不够用时显式指定厂商和协议。回复文本开头（前面只有空白字符）出现的 `<think>…</think>` 块——R1 系列模型（R1 本身、各类蒸馏版、QwQ、GLM 等）经由任意 OpenAI 兼容端点提供服务时常见——会被拆出来按思考渲染；出现在正文其他文字之后的 `<think>` 则原样保留为普通文本。`inline_think_tags = true | false` 可覆盖默认值（默认开启）。
- 🛠 **流式工具调用** —— `read` / `write` / `edit` / `bash`，在 ratatui TUI 里实时渲染
- 🪝 **Claude Code 协议的 hooks** —— JSON 走 stdin、退出码 2 表示拒绝的 shell 钩子，事件名沿用 PI 的命名（`tool_execution_start` / `tool_execution_end` / `input` / …）
- 🧠 **Agent Skills** —— 遵循 [官方规范](https://agentskills.io/specification) 的 `SKILL.md` 发现 + `/skill:name` 展开
- 🎛 **默认编排模式** —— TUI 里主 agent 先侦察代码、小活自己做，真正的活派专属 agent 去做，运行状态实时显示在输入框下方

## 设计初衷 —— 为什么要做 nanopi

Pi 是个好用的编码 agent,但上游选择不支持一些真实用户切实需要的场景:

| 上游 issue | 用户诉求 | 上游状态 |
|---|---|---|
| [pi#8591](https://github.com/earendil-works/pi/issues/8591) | 为 Alpine 提供 musl 静态构建 | not planned |
| [pi#6546](https://github.com/earendil-works/pi/issues/6546) | 解决老 Linux 上的 glibc 版本不匹配 | not planned |
| [pi#6075](https://github.com/earendil-works/pi/issues/6075) | 启动太慢 | not planned |

三个互不相识的人分别要求 musl 构建、老 glibc 兼容和更轻的启动,上游把这三条
都关闭为 *not planned*。这对上游是合理的取舍 —— Pi 面向的是现代机器 —— 但老硬件
这一块就没人管了。**nanopi 正是为这个场景做的 Rust 重写版:**

- **musl 静态构建** —— 零运行时依赖,能在 Alpine 容器里跑
  (CI 矩阵见 [`release.yml`](https://github.com/ChrisZhangJin/nanopi/blob/main/.github/workflows/release.yml))
- **glibc 2.12+(CentOS 6)** —— 动态版覆盖老服务器,musl 版覆盖其余环境
- **~4 MB** —— Rust + LTO + `opt-level = "z"` + `panic = abort` + strip;
  发布的二进制经 UPX 压缩到 1.6 MB
- **预编译覆盖** `linux-x86_64`、`linux-x86_64-musl`、`linux-aarch64-musl`、
  `android-aarch64`、`macos-aarch64`、`windows-x86_64`。每个 Linux 和
  Android target 另有一份编入插件运行时的 `-wasm` 变体

## 安装

### 预编译二进制

从 [Releases](https://github.com/ChrisZhangJin/nanopi/releases/latest) 下载：

```bash
# 替换 VERSION 为你想要的 tag（如 v0.9.1）
VERSION=v0.9.1
curl -L -o nanopi \
  "https://github.com/ChrisZhangJin/nanopi/releases/download/${VERSION}/nanopi-${VERSION}-linux-x86_64-musl"
chmod +x nanopi
./nanopi --version
```

每个 release 提供预编译二进制：
- `nanopi-<ver>-linux-x86_64-musl` —— 全静态 Linux，跑在任何地方（推荐）
- `nanopi-<ver>-linux-x86_64` —— 动态 glibc Linux，体积稍小
- `nanopi-<ver>-linux-aarch64-musl` —— 全静态 arm64：树莓派、arm64 服务器
- `nanopi-<ver>-android-aarch64` —— Android（Termux 或 `adb shell`）。
  手机上优先用这个而不是 musl 版：它链接 bionic，DNS 走系统解析器，无需额外配置
- `nanopi-<ver>-macos-aarch64` —— Apple Silicon（M1+）
- `nanopi-<ver>-windows-x86_64.exe` —— Windows 10/11

以上每个 Linux 和 Android 产物都另有一份 `-wasm` 双胞胎（如
`nanopi-<ver>-linux-x86_64-musl-wasm`），用 `--features wasm` 构建。只有要跑
`[[extensions]]` WASM 插件时才需要它 —— 它内含 wasmtime 运行时，约 7.2 MiB，
而标准版约 4 MB。

macOS 和 Windows 只发标准版；要插件支持请自行编译 `cargo build --release --features wasm`。

### 没有 `/etc/resolv.conf` 的主机上的 DNS

nanopi 用内置的 hickory 解析器，它只读 `/etc/resolv.conf`，没有别的来源。
Android 上没有这个文件（DNS 由 netd 负责），所以**静态 musl** 版在手机上
每个请求都会失败：`error reading DNS system conf for hickory-dns: io error: os error 2`。

`android-aarch64` 产物已经处理好了：在 Android 上 nanopi 会关掉 hickory，改用
libc 的 `getaddrinfo`，在链接 bionic 的二进制里它会走到 netd。（注意**光链接
bionic 是不够的**——reqwest 是按编译期 feature 选解析器的，这个切换必须在运行时
做，见 `src/net.rs`。）静态 musl 版做不到这点：musl 自己的解析器读同一个不存在
的文件，然后默认 `127.0.0.1:53`。

所以手机上优先用 `android-aarch64`。如果你用的是 musl 版，显式给它 nameserver：

```bash
export NANOPI_DNS=223.5.5.5,119.29.29.29     # 或任意 IP[:port] 列表
# 或者持久化：
printf 'nameserver 223.5.5.5\nnameserver 119.29.29.29\n' > ~/.nanopi/resolv.conf
```

`NANOPI_DNS=system` 可强制回到默认行为，适用于 `/etc/resolv.conf` 正常但
`~/.nanopi/resolv.conf` 是遗留文件的情况。注意显式 nameserver 会绕过 VPN 的
解析器，如果你依赖分流 DNS 需要留意。

macOS Intel 不预编译（GitHub 的 Intel Mac runner 供给紧俏）；有需要自己编：`cargo build --target x86_64-apple-darwin`。

macOS 下载的二进制没有签名，会被 Gatekeeper 拦住。清掉 quarantine 属性并
临时签名即可：

```bash
xattr -d com.apple.quarantine ./nanopi-<ver>-macos-aarch64 2>/dev/null || true
codesign --force --sign - ./nanopi-<ver>-macos-aarch64
```

### 从源码编译

```bash
# 一次性环境准备
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal
source "$HOME/.cargo/env"
rustup target add x86_64-unknown-linux-musl
sudo apt install -y musl-tools build-essential   # Debian/Ubuntu

# 编译
cargo build --release --target x86_64-unknown-linux-musl
./target/x86_64-unknown-linux-musl/release/nanopi --version
```

## 快速上手

```bash
export OPENAI_API_KEY=sk-...
export OPENAI_BASE_URL=https://api.deepseek.com/v1
export OPENAI_MODEL=deepseek-v4-flash

# 交互式 TUI：恢复当前目录最近一次会话
nanopi

# 一次性 -p 模式（Claude Code 语义）
nanopi -p "读一下 /etc/hostname 告诉我内容"

# JSON 输出，便于脚本调用
nanopi -p --output json "say hi"

# 从 stdin 读取 prompt
echo "explain this error" | nanopi -p

# 恢复：最近一次会话 / 指定 id / fork
nanopi --continue
nanopi --session <id>
nanopi --fork <id>
```

## 命令行参数

不带任何参数的 `nanopi` 等同于 `nanopi --continue`：恢复当前目录最近一次会话，
没有历史则新建。显式参数的含义不变；可用 `nanopi --` 启动新的交互式会话。

| 参数 | 默认值 | 用途 |
|---|---|---|
| `--base-url` | `https://api.openai.com/v1` | OpenAI 兼容 API 根地址 |
| `--model` | （必填） | 模型 id |
| `--api-key` | `$OPENAI_API_KEY` | Bearer token |
| `-m`, `--message` | （管道 stdin） | 用户消息；第一个位置参数也可。`-p` 模式下可从管道 stdin 读取 |
| `-p`, `--print` | false | 非交互模式 |
| `--output` | `text` | `-p` 输出格式：`text` \| `json` |
| `--continue` | 仅无参数时默认开启 | 恢复当前目录最近一次会话 |
| `--session <id>` | — | 按会话 id 恢复 |
| `--fork <id>` | — | 从现有会话 fork |
| `--no-hooks` | false | 关闭所有 hooks |
| `-a`, `--approve` | false | 本次运行信任项目资源 |
| `-N`, `--distrust` | false | 本次运行不信任项目资源 |
| `--skill <path>` | — | 加载指定 skill 文件/目录（可重复） |
| `-S`, `--no-skills` | false | 关闭 skill 发现 |
| `-C`, `--no-context-files` | false | 关闭 AGENTS.md / CLAUDE.md 自动发现 |
| `--system-prompt <文本\|路径>` | — | 替换内置 system prompt |
| `--append-system-prompt <文本\|路径>` | — | 追加到 system prompt 末尾（可重复） |

环境变量（`NANOPI_*`、`OPENAI_*`、各账号的 `key_env`）的完整清单见 [docs/environment.md](docs/environment.md)（英文）。

## 目标（`/goal`）的无头运行

`nanopi -p "/goal <条件>"` 在一次调用里跑完整个循环：每轮结束后由独立的评估模型（不带工具）判断条件是
*met*、*not met* 还是 *impossible*，未达成就带着理由开始下一轮；进度写在 stderr，未达成则以非零状态退出。
`-p` 模式下没人能回答对话框，所以成功标准不经过确认流程，而是：

- 默认：由条件推导，打印在 stderr 并标为「未经确认」；
- `NANOPI_GOAL_CRITERIA`：精确指定，每行一条 `requirement => evidence`，空行和 `#` 注释会被跳过，格式错误的行会直接中止运行；
- `NANOPI_GOAL_MODEL`：评估所用的模型名，与会话使用同一个端点（base URL、密钥）；留空则用会话的模型。TUI 里的 `/goal`、`-p` 和 `--worker` 的目标检查都会读取它；
- `NANOPI_GOAL_REQUIRE_CRITERIA`（严格模式）：设为非空且不是 `0`/`false`/`no`/`off` 的值时，没有 `NANOPI_GOAL_CRITERIA`（未设置、为空或只有注释）的 `-p "/goal ..."` 会在第一轮开始之前被拒绝并以非零状态退出，错误信息会点明这两个变量，不再从条件推导。适合无人值守或 CI：不会按没人写过的标准去判定完成。未设置时行为与以前完全一致。TUI 的 `/goal` 有确认对话框，不受影响。

```bash
export NANOPI_GOAL_REQUIRE_CRITERIA=1
export NANOPI_GOAL_CRITERIA='测试全部通过 => `cargo test` 输出显示 0 个失败'
nanopi -p "/goal 修好 auth 模块的测试"
```

完整说明见 [docs/environment.md](docs/environment.md)（英文）。

## 稍后执行

不需要单独的命令：模型用 `job_start` 带 `on_done` 启动后台 job 后结束回合，job 结束时的完成通知会开启新一轮（见“后台 job”）。定时就是一个 `sleep 600` 或 `sleep 600 && <检查命令>` 的 job；超过默认 3600 秒超时的延迟需要设置 `timeout_secs`（最多 86400）。job 只在 nanopi 进程存活期间有效。

## 输入框里的长粘贴与图片

粘贴 5 行及以上或 1000 字符及以上的文本时，输入框显示为一个整体的 `[paste#N · N lines]` 芯片；粘贴一个已存在的图片文件路径（PNG/JPEG/GIF/WebP，按文件头判断）显示为 `[image#N]`。芯片在光标移动、退格和 Delete 时按一个字符处理，回车提交、输入历史、Esc 撤回和 ↑ 取回时一律展开为粘贴的原文，字节不变。

## 输入历史

输入框为空时按 ↑/↓ 可取回之前输入的内容。历史按 workspace 分开保存——git 仓库根目录（链接工作树与主仓库共用一份），不在仓库中时按当前目录——存放在 `~/.nanopi/history/<目录名>-<哈希>.jsonl`（目录权限 700，文件权限 600），在一个项目里输入的内容不会在另一个项目里出现。同一 workspace 的所有会话共用这份历史，重启或 `/new` 后依然可用。旧的全局 `~/.nanopi/history.jsonl` 不再读取，也不会被删除，可自行删除。

## 全局数据目录（`/base`）

在 TUI 中，`/base` 显示当前的全局数据目录。输入 `/base migrate ~/NanoPi Data`，
再按 **y** 确认（Enter 或 Esc 取消）。填写的是目标目录本身，不会再附加 `.nanopi`。
路径可以包含空格，外层引号可省略。相对路径以当前项目目录为起点，`~/` 表示用户家目录，
而不是重定向后的全局数据目录。

请先关闭其他 NanoPi 客户端，停止后台 worker 和定时 Dream 任务。确认后，NanoPi 会在
退出时移动整个全局目录（会话、配置、模型、MCP 等），重启后使用新位置。成功后旧目录
不再保留，不会创建备份，也不会迁移项目自己的 `.nanopi`。目标不能已存在，其父目录
必须存在且与源位于同一文件系统。迁移需要支持原子、不覆盖重命名的 Linux、Android
或 macOS 文件系统。目录中的链接按原样移动；请检查仍指向旧目录的链接和绝对路径，
并重新安装固定到旧路径的 Dream 定时任务。

启动时按顺序使用第一个非空的环境变量：`NANOPI_BASE`、旧版 `NANOPI_HOME`。
两者都未设置时，读取用户家目录中的私有定位文件 `~/.nanopi-base`；没有定位文件则使用
`~/.nanopi`。有环境变量覆盖时禁止迁移，请取消两个变量并重启，再迁移默认或已保存的
目录。若在目录移动后、定位文件更新前被中断，私有文件 `~/.nanopi-base-*.pending`
会记录目标路径；确认数据已在那里后，可设置 `NANOPI_BASE` 指向该路径以恢复访问。
此命令与旧版配置迁移命令 `nanopi migrate` 无关。

## 会话文件（`/sessions`）

每个会话是当前全局数据目录 `sessions/` 子目录下的一个 JSONL
文件。文件只追加不改写：压缩只追加摘要，不会改写之前的内容。不带参数的 `nanopi`
还会恢复当前目录的上一个会话，所以如果不清理，文件会无限增长。

启动时（TUI 和 `-p` 都会），在确定本次使用的会话后，nanopi 会尽力清理一次。
清理出错不会影响启动。

1. 超过 `keep_days` 天未修改的会话会被删除（默认 **30**）。
2. 如果目录总大小仍超过 `max_total_mb` MiB（默认 **500**），从最旧的开始删，直到低于上限。

以下会话永远不会被删：正在使用的会话、每个项目的上一个会话（`nanopi` 会恢复的那个）、
用 `/name` 命名过的会话，以及最近一小时内修改过的文件（可能有另一个 nanopi 正在写）。
只处理 `<id>.jsonl` 普通文件，符号链接和其他文件一律不碰。年龄按文件 mtime 计算：
每一轮对话都会追加写入，所以天天恢复的会话不会被当成旧会话。

```toml
[session]
keep_days = 30       # 0 关闭按天数清理
max_total_mb = 500   # 0 关闭总大小上限
```

TUI 中：

- `/sessions`（或 `/sessions list`）列出本机全部会话，最新的在前。每行显示短 id、
  大小、多久前修改、受保护标记（`current` / `active` / `named` / `recent`）、项目目录和名称，
  最后一行是合计。
- `/sessions clean` 立即按配置的策略清理。`--older-than <N>d` 删除 N 天未动的未保护会话，
  `--all-but-active` 删除所有未保护会话。会列出删掉的会话和释放的空间。

## 账号与 Profile

nanopi 把**密钥在哪里能用**和**你怎么工作**分开管理：

- **账号（account）**写在 `~/.nanopi/accounts.toml`，一个账号对应一个服务端点和它的凭据：
  URL、协议，以及密钥存放的位置。账号只能在用户级定义，项目配置永远不能新增账号。
- **Profile** 是 `~/.nanopi/config.toml` 或 `profiles/<名字>/config.toml`，描述你的工作方式：
  编排者用哪个账号的哪个模型、worker 可以用哪些模型（模型池，可以跨多个账号）、
  路由方式、预算和合并前的验证。

快速上手：

```sh
nanopi account add work          # 向导：URL、协议、密钥来源；不用填模型，会探测模型列表
nanopi account add               # 同上，但由向导询问账户 id（默认如 `deepseek`）
nanopi account list              # 显示 vendor、主机、密钥来源、模型发现状态（从不显示密钥）
nanopi account show work         # 查看协议、适配器、密钥来源和离线发现快照
nanopi account edit work         # 交互修改或轮换密钥，不发网络探测
nanopi models --refresh          # 拉取每个账号的模型列表
nanopi migrate --dry-run         # 预览把旧 profile 导入为账号
nanopi                           # 然后 /profile edit → 配置路由
```

TUI 里对应的命令：`/account`（不带参数打开[设置面板](#account-设置面板)；`/account list` 打印账号表）、`/model`（只改本次会话编排者的模型；`/model refresh [账号]` 先重新拉取模型列表再打开选择器）、
`/usage`（按账号和模型统计 worker token 用量、剩余预算和余额）、`/agents`
（`show`、`merge`、`resolve`、`stop`）。

`/account add [id]` 和 `nanopi account add [id]` 不再要求填写模型：向导会打印 `Probing GET <url> …`（不含 query 和凭据）并探测模型列表端点。成功时显示发现的 chat 模型数；失败时显示状态码、脱敏截断后的响应体和针对该状态码的建议，可选择重试 / 修改 / 跳过探测直接保存（`s`）/ 放弃。

`/account show <id>` 和 `nanopi account show <id>` 查看单个账号。发现状态只说明缓存或内置目录，不代表服务在线。`/account edit <id>` 和 `nanopi account edit <id>` 保留账号 ID 和 profile 引用；回车保留原值，端点和凭据输入不回显。更换 URL 来源（协议、主机或端口）时必须输入新密钥，或选择不同的环境变量/Keychain 条目。确认前不写入，不发网络探测。保存后请重启已打开的 nanopi 会话；正在运行的 worker 不受影响。

### 账号与密钥来源

参考 [`accounts.toml.example`](accounts.toml.example)。每个账号只能选一种密钥来源：

| 来源 | 配置 | 说明 |
|---|---|---|
| 密钥文件 | `key_file = "accounts/<id>.key"` | 位于 nanopi home 下，文件权限 0600、目录 0700。`account add` 默认用它。 |
| 环境变量 | `key_env = "GATEWAY_API_KEY"` | 启动时读取；会从所有 worker 的环境里删掉。 |
| macOS 钥匙串 | `key_source = "keychain"`、`keychain_service = "nanopi.work"` | 通过 `/usr/bin/security` 读取，不落盘。仅限 macOS。 |
| 内联 | `key = "ollama"` | 只允许 loopback/localhost 端点。 |

在全局 profile 里设置 `[orchestrator] model = "account/model"` 就会改用这个账号。
斜杠后面的部分是服务商真实的模型 ID，里面可以再有 `/`。启动参数和 `OPENAI_*`
环境变量仍然可以覆盖端点；但要把某个账号的 URL 改掉，必须同时给出覆盖用的密钥，
避免账号的密钥被悄悄发往别的 URL。

### 余额与用量限额

DeepSeek、Moonshot、硅基流动和 OpenRouter 的账号会用自己的密钥查询余额；没有配置时不会探测其他端点。
自建网关必须写明 provider（LiteLLM 使用 `/key/info`）。没有余额接口的账号可以按用量累计：
本周期记录的 token 和请求数对比你设定的限额。不需要单价，金额按服务商原币种显示。

```toml
[accounts.gateway.balance]
provider = "litellm"        # deepseek | moonshot | siliconflow | openrouter | litellm | zhipu | usage
limit_tokens = 50000000     # 可选（usage 至少要一个限额）
limit_requests = 5000       # 可选
period = "month"            # day | week | month | total；默认 month
low = 0.2                   # 剩余比例低于它算偏低
low_amount = 10.0           # 有接口的厂商：金额低于它算偏低
```

profile 编辑器的账号行和 `/usage` 显示余额或用量（`$42.10`、`12.3M / 50M tokens this month`）：
偏低为黄色，耗尽为红色，陈旧为灰色；打开时会在后台刷新缓存。遇到计费错误会把账号标为耗尽；
耗尽的账号不再分配 worker（`balance exhausted`），余额偏低的账号评分降低。

### 启用、禁用与 token 配额

账号和单个模型都可以全局（对所有 profile）禁用，单个模型还可以设 token 配额。禁用账号即禁用其下全部模型；
被禁用的模型、或本周期已用满配额的模型（直到下一周期），编排者都不会再派给它 worker 任务。
配额按 `usage_daily` 中记录的输入 + 输出 token 累计。

```toml
[accounts.glm]
enabled = true              # 可选，默认 true；false 会禁用其下全部模型

[accounts.glm.models."glm-5.3-flash"]
enabled = true              # 可选，默认 true
token_limit = 20000000      # 可选，0 或不写 = 不限
period = "month"            # day | week | month | total；默认 month
```

### `/account` 设置面板

不带参数的 `/account` 打开设置面板：左侧是账号列表，右侧三个 tab。Tab/Shift+Tab 或 1/2/3 切换 tab，←/→
在列表和 tab 之间切换焦点，`e` 编辑当前账号，Esc 关闭。每次改动立即写入 `accounts.toml`。

| Tab | 内容 | 按键 |
|---|---|---|
| **Settings** | 账号开关与余额 | Space 启停账号；Enter 不翻转开关，只提示已保存并回到列表；↑↓ 切换账号 |
| **Models** | 只列 chat 模型，含开关、配额、周期和用量 | ↑↓ 选模型；Space 启停；Enter 编辑配额（`20M`、`500k`、`0` = 不限），Tab 切换周期，Enter 保存，Esc 取消 |
| **Stats** | 每个模型的调用次数、成功率、响应时间 avg/p50/p90、首字节时间、重试、本周期与累计 token、任务成功率与样本数 | ↑↓ 滚动；终端较窄时自动省略列 |

保存失败时编辑框保留，改正后再按 Enter 重试。

### 自动迁移

启动时会自动导入符合条件的旧 profile。`nanopi migrate --dry-run` 只预览，
`nanopi migrate` 只做导入、不开会话。迁移会把改写的文件备份为 `.bak`，
复制而不是移动密钥文件，并且仍以顶层旧配置为准（包括旧的环境变量、项目覆盖和密钥轮换），
因为生成的 `[orchestrator]` 段里带有 `legacy_compat = true`。确认无误后删掉这一行，
才会真正改用导入的账号。没有保存凭据、或凭据路径是相对当前目录的 profile 不会被导入，
继续按原来的方式工作。

### Profile

每个 profile 是一份完整独立的全局配置，放在自己的目录里：

```text
~/.nanopi/config.toml                 "default" profile
~/.nanopi/profiles/work/config.toml   profile "work"
~/.nanopi/active_profile              /profile use 选中的 profile（不存在即 default）
```

`/profile list`、`/profile create <名字>`、`/profile use [名字]` 分别用于列出、创建和切换（不带名字时打开选择列表）；`/profile show` 显示当前 profile 及其路由。
`/profile copy_as_new <源> <新名字>` 只复制已保存的配置（源名字支持 Tab 补全），
不覆盖现有 profile、不切换，也不复制项目覆盖项或密钥文件。旧版 `api_key_file` 路径
保持不变，相对路径仍以运行目录为基准；内联密钥仍保存在仅所有者可读写的新配置中。

`/profile rename <旧名字> <新名字>`（别名 `mv`）会移动 profile 目录及其中的密钥文件，
或把旧版单文件配置迁入新名字对应的私有目录。旧名字支持 Tab 补全。不能重命名 `default`
或覆盖已有 profile；如果旧名字同时有目录配置和单文件配置，请先把被遮蔽的单文件移出
`profiles/`。配置中指向被移动目录的 `api_key_file` 会更新，已保存的启动选项若指向旧名字
也会更新。重命名当前 profile 前，须等回合、压缩以及排队或运行中的子代理全部结束。
仍使用旧名字的其他会话需要重启或重新选择 profile。

优先级从高到低：`--profile <名字>` → `NANOPI_PROFILE` → `~/.nanopi/active_profile` → `default`。
项目的 `./.nanopi/config.toml` 仍会叠加在当前 profile 之上，但对账号和路由**只能收紧**：
唯一允许的是 `[workers] pool`，它与全局模型池取交集，不能放宽；项目里出现
`[accounts]`、`[orchestrator]`、`[budget]`、`[verify]`，或 `[workers]` 的其它键，都会报错。

### Profile 与跨账号模型池

每个模型都有难度上限，在 `/account`（Models 页，展开模型）里设置；**所有模型默认是 `hard`**。
弱模型需要手动设为 `medium`，否则仍会接到困难任务；只有在该档反复失败时才降到 `easy`。任务难度由编排者回答的评估问题和步骤数计分得出
（见 [docs/agents.md](docs/agents.md#report)），手动声明的难度只能调高。编排者能看到这些上限：方案已定、约 4 步以内且各部分一起验证的 medium 任务整体派发，
困难、互不相关或超出上限的工作才拆分；
遇到能力不足导致的失败时，先把剩余工作拆得更小，仍失败再转交给更强的模型。

使用 `/profile create <名字>` 或 `/profile edit [名字]` 选择固定的编排者模型、可多选的
worker 模型池和工作偏好。TUI 中会打开编辑面板：首页列出各项及当前值，
Enter 进入某项，"Review changes" 显示旧值 → 新值和警告，再选 `Back`/`Cancel`/`Save`。
模型列表来自发现缓存或内置模型表，按账号分组并显示层级、延迟或目录速度、上下文和能力标签；
非 chat 模型（图像、视频、3D、语音、搜索/深度研究专用）即使被网关标成 chat 也不会出现在选择器里，vision/VL 多模态对话模型照常显示；
直接输入即可过滤，Tab 显示带日期的快照（输入完整 ID 也能找到）。Workers 和禁用模型是复选列表：
Space 勾选，Ctrl+A 全选、Ctrl+R 清除当前过滤结果；Workers 为空时继承 profile 保存的编排者模型。
有未保存修改时 Esc 会先确认。`/model refresh` 更新发现缓存，
`/model` 只切换当前会话的对话模型，不改 profile 或其继承路由。

`/profile use [名字]` 选择 profile；`/orchestrator on` 和 `off` 启停编排模式，
不带参数的 `/orchestrator` 显示当前状态。原 `/orchestrator use` 和 `/orchestrator show`
已移除。关闭时仍可切换 profile，切换不会开启编排模式。
底栏在当前模型和用量旁显示当前 profile。交互滚动区会说明 worker 的选型和路由切换；
`/profile show` 离线显示完整路由。

| 工作偏好 | Worker 选择方式 |
|---|---|
| Auto | 平衡（默认）。以成功率、标签匹配和健康度为主，成本和速度占比较小。 |
| High Quality | 能力优先：成功率占一半，成本和速度几乎不计。 |
| Economy | 成本优先：成本占比最大。取代 Fast；旧 profile 里的 `preference = "fast"` 按 `economy` 处理。 |

三种偏好都只给通过全部检查（模型池、项目限制、能力、禁用规则、健康状态、账号熔断、预算、余额耗尽）的
worker 打分。打分在本地完成，不调用模型或外部服务，结果是确定的：输入相同，选择就相同。
总分是五个分量的加权和，每个分量在 0 到 1 之间，越高越好：

- `success`：该模型的平滑成功率。按 tier 取先验（frontier 0.85、mid 0.70、small 0.55、未知 0.65，强度 4），
  再叠加已记录的 dispatch 结果，每条按 30 天半衰期加权。
- `cost`：最低预估成本 ÷ 本模型成本（目录价 × 平均 token，缓存命中的输入按缓存价）。成本未知时取中性值 0.5。
- `speed`：最短平均耗时 ÷ 本模型耗时；没有样本时取 0.5。
- `tag`：模型带有任务的偏好标签为 1，否则为 0。

  内置任务类型建议（即使没有历史记录，也会提供给编排器和 `/account` 标签选择器）：`browser`、
  `file-management`、`research`、`ui-design`、`web-frontend`、`mobile-app`、`hardware`、
  `algorithm-research`、`performance`、`bugfix`、`backend`、`refactor`、`testing`、
  `code-inspection`、`devops`、`data-analysis`、`docs`、`release`、`coding`。优先选用最能说明主要交付物的
  具体标签，`coding` 仅作兜底。自定义标签照常保留，也不会自动给模型打标签。
- `health`：负载、网络变慢、余额偏低三项各自扣减后相乘。

运行和排队中的 worker 占满账号并发，或最近一小时网络严重变差的模型，不论总分多高都排在健康候选之后。
同分时先比成功率，再按模型 id 排序。

单次 dispatch 的得分：全部完成 1.0，部分完成 `0.5 × k/n`，验证失败或合并冲突 0.2，失败 0；
被后续 dispatch 用 `supersedes` 重做的记录得分乘 0.3。用户手动停止、中断以及账号级故障（计费、鉴权、连接）不计入。
结果和按账号的每日用量保存在 `~/.nanopi/stats.db`（schema v3）。`nanopi stats backfill-outcomes [目录]`
（或 `/stats backfill-outcomes`）一次性导入已结束的 agent 归档，默认 `.nanopi/agents`；
`nanopi stats outcomes [过滤]`（或 `/stats outcomes`）按账号/模型 × 难度显示平滑后的成功率。
`/stats difficulty` 显示任务难度的评分表；弱模型的结果积累足够后会提出小幅调分建议，只有你能用 `apply` 确认。
`set`、`rollback` 和 `history` 的说明见 [docs/agents.md](docs/agents.md#difficulty-calibration)。

每次选择都会在 `brief.md` 和滚动区记录一行理由，例如
`Auto: org/coder — score 0.82, success 0.91 (n=14, account/model) · over org/big 0.74 (costlier)`；
`(severe load)`、`(severe network)` 和 `(low balance)` 标出健康问题。`/profile edit` 和路由名单会显示各模型的成功率。

权重顺序为 `[success, cost, speed, tag, health]`：五个非负数，总和为 1。所有键都可省略，默认值如下：

```toml
[orchestrator.routing]
idle_rotation = true

[orchestrator.routing.auto]
weights = [0.30, 0.10, 0.10, 0.25, 0.25]
idle_hours = 24
rotation_interval = 20

[orchestrator.routing.economy]
weights = [0.20, 0.40, 0.10, 0.10, 0.20]
idle_hours = 24
rotation_interval = 20

[orchestrator.routing.high_quality]
weights = [0.50, 0.05, 0.05, 0.20, 0.20]
idle_hours = 48
rotation_interval = 40
```

开启 `idle_rotation` 时，每种偏好每接受 `rotation_interval` 次 dispatch，就可能把任务交给一个健康、空闲且从未用过或超过
`idle_hours` 未用的 worker，而不是排名第一者。Auto 和 Economy 计 Easy 与 Medium 任务，High Quality 只计 Easy；
Hard 任务、固定模型和 `supersedes` 重做不计数。Economy 只会轮换到预估成本已知、且不超过最便宜健康候选两倍的模型。
决定记录在该 agent 的 `route.json` 的 `rotation` 字段中。旧的 `auto_explore`、`economy_explore`、`auto_strategy`
仍可加载，但会被忽略。

Agent 面板的 Brief 页先说明决定性原因（分数、健康或轮换），再列出归档的权重、各分量、总分和空闲时间（不重新计算）。
旧版本的归档仍按其记录显示。

只改某一偏好时只写需要的键即可，例如让 Auto 更看重成本并降低轮换频率：

```toml
[orchestrator.routing.auto]
weights = [0.25, 0.25, 0.10, 0.20, 0.20]
rotation_interval = 50
```

```toml
[orchestrator]
model = "anthropic/claude-opus-4-7"
preference = "auto"                 # high_quality | economy | auto

[workers]
pool = ["anthropic/claude-sonnet-4-5", "gateway/org/coder"]
```

`/profile edit` 中可设置工作偏好与 worker 池。

编排者模型不再为 worker 选型：启用 worker 路由时 agent 工具没有 `model` 字段，传入会被拒绝。

`/profile edit` 还可设置仅属于该 profile 的 `disabled_models` 禁用规则：`账号/模型`（模型 ID 可含 `/`）或 `账号/*`（勾选对应行，或输入规则后勾选）；取消全部勾选即清空，当前发现列表中缺失的规则仍会保留。该规则先于 worker 固定项、override、Auto 选择和 fallback 检查。固定编排者被禁用/暂不可用时会明确拒绝，不会静默换模型；工作偏好只在其余合格 worker 中降级。

```toml
disabled_models = ["office/*", "gateway/org/model"]
```

对命名端点的真实请求会更新 `~/.nanopi/model-health.json`，主 TUI 和 worker 共享。文件仅保存范围、简短原因和到期时间：402、鉴权失败和连接失败冷却整个账号；结构化的模型不存在、429、5xx 和响应中断仅冷却该模型。刷新发现列表不会清除冷却，之后的成功请求才会清除。`/account status`、`/profile show` 和 `/model` 会显示禁用或暂不可用状态。`/profile delete <名字>`（别名 `rm`）会在原地确认，默认选中 Cancel；`--yes` 跳过确认。

偏好只影响 worker；已有的 override 和 agent 文件模型固定项仍优先，但必须在允许的池内。
项目模型池只能收紧，不能扩大范围。未设置 `preference` 时为固定路由：override、agent 文件 `model:`、
`[workers] default`（或编排者模型），故障切换使用 `workers.fallback`。旧的 `[orchestrator] routing`、
`triage_model`、`judge_model` 和 `judger_model` 已移除，仍含这些键的 profile 会在加载时报错，指出文件和行号；旧版账号导入写入的 `routing = "fixed"` 直接删除该行即可。

`~/.nanopi/model-latency.json` 按账号和模型保存成功响应的首段可见文字及完整响应的耗时累计值和样本数，
不保存凭据、提示词或响应内容。多个 worker 共享这份统计。

### 预算、并发与故障切换

worker 的排队顺序：`agent.max_concurrency`、账号的 `max_concurrency`、
前沿模型的 `budget.max_frontier_parallel`。`[budget]` 统计子进程上报的输入和输出 token。
某个模型的预算用完后，新的和排队中的任务会尝试下一个可用模型（按 profile 优先级；旧路由或固定模型则使用 `workers.fallback`），结果中注明 `downgraded: budget`。

worker 遇到限流、5xx、鉴权或网络错误时，会用同一份 brief 在下一个 fallback 模型上重试一次，
记录 `route_source: fallback` 和 `route_previous`，第一次的 transcript 和 report 保存在
`first-attempt/` 中。设置 `workers.fallback_cross_account = false` 可以禁止跨账号切换。
鉴权失败会让该账号在本次运行中熔断 10 分钟。

### Worktree 并行、合并队列与验证

并行写代码的 agent 可以各自使用一个 git worktree（`isolation: "worktree"`，
或开启 `[workers] auto_worktree = true` 后自动隔离）。并行任务可以声明 `scope`
（会写入的路径 glob），scope 有重叠时给出警告。完成的 worktree 通过一个队列逐个合并回你的工作树：

- `[verify] command` 先在 worktree 里运行，失败时保留分支并标记为 `verify_failed`；
  一批任务合并后，还会在主工作树上再跑一次。
- 你的工作树有未提交的修改时，合并进入 `pending`：每 15 秒重试一次，最长
  `[workers] merge_wait_minutes` 分钟（默认 10），`/agents merge <id>` 可以立即重试。
- 真正的冲突会中止合并并保留分支。`/agents resolve <id>` 会在该 worktree
  里派一个解决冲突的 agent，完成后重新合并。只有你手动执行时才会运行。

合并始终使用 merge commit。

`/model` 和 profile 模型编辑器显示 Frontier 或 Non-frontier 和耗时，不显示价格。
Frontier 只按维护的精确模型 ID 和别名判定，不采用网关提供的层级。耗时优先显示该账号和
模型的本地成功响应平均完成耗时；没有实测时，模型表的速度评分会单独标注。

通过 `/model` 选中不同模型后，nanopi 会在后台发一次简短测试请求，测试通过且当前轮次
结束后才切换；失败则保留原模型。测试不携带会话历史或工具，也不计入会话用量和耗时统计。

底栏的 `session cache hit` 仅统计主会话中明确报告缓存读取和输入总量的调用，不代表
Workers 的缓存命中率。OpenAI 风格响应以 prompt tokens 为分母；Anthropic 的分母是
未缓存输入、缓存读取和缓存写入的总和。写入不是命中；明确报告零命中显示 `0.0%`，
缺少数据则不显示。

## 模型表（`~/.nanopi/models.json`）

nanopi 需要知道模型的 **context window**，用途有两个：状态栏的用量进度条，
以及判断什么时候自动压缩（auto-compact）对话。内置表里有约 163 个模型，但
它是编进二进制的——比你这个构建更晚发布的模型会显示 `?/128.0k`，
auto-compact 也只能退回到更粗糙的字符数阈值。底栏原来的 `(auto)` 指自动压缩上下文，
不是推理强度；现在省略这个标记，自动压缩行为不变。底栏只在服务商请求确实带有
推理强度或预算时显示 `effort:<级别>` 或 `thinking:<token 数>`，不猜测服务商默认值。

**何时自动压缩。** 除了接近窗口上限时的安全压缩和手动 `/compact`，较大的对话还会在
正常退出前，以及用 `/profile use` 切到其他账号或模型前压缩一次：由仍有提示缓存的原模型
写摘要，界面显示进度，Esc 可跳过，最多等 90 秒。跳过、超时或失败时保留完整历史，退出或
切换照常进行。只有估算 token 数达到 `[compaction] resume_min_tokens`（默认 128000）或
接近后续模型的窗口时才会触发；`auto_compact = false` 可关闭。打开会话（`--continue`、
`/resume`、fork 或导入）本身不会触发压缩。

首次以交互模式启动时，nanopi 会写出 `~/.nanopi/models.json`。内置表里没有的
模型，加到 `custom` 里即可：

```json
{
  "generated_by": "0.19.3",
  "custom": [
    { "id": "some-new-model", "vendor": "openai", "context_window": 2000000 }
  ],
  "builtin": [ "… 随版本发布的内置表，供参考 …" ]
}
```

同一个 id 下 `custom` 优先于 `builtin`，所以它也可以用来修正写错的 window。
匹配规则是大小写不敏感的最长前缀匹配，因此 `my-model` 同时能覆盖
`my-model-20260101`。

nanopi 版本变化时会重新生成 `builtin`——先把旧文件复制成 `models.json.bak`，
并原样保留你的 `custom`（以及你自己加的其他顶层键）；`_comment` 是 nanopi 自己的
说明文字，会被重写，旧文本留在 `.bak` 里。这个拆分正是让文件不会过期的关键：升级
nanopi 就能拿到新的内置模型，同时保住你自己加的条目。直接改 `builtin` 里的内容
只在 `generated_by` 与当前版本一致时有效：升级之后旧的 `builtin` 会被忽略（即使在
无法改写文件的 `nanopi -p` 里也一样），随后被替换，想长期保留就放进 `custom`。

文件格式错误时**绝不覆盖**——nanopi 会报出错误所在行，并在本次运行回退到内置表。
`nanopi -p` 只读取该文件，永远不会创建或刷新它，脚本化运行没有任何副作用。

要从源头刷新内置表：`python3 scripts/gen-models.py <api.json>`
（取自 [models.dev](https://models.dev/api.json)）。它是**并集**而非替换，
已有条目不会被删掉。

## 编排模式（orchestrator）

TUI 里主 agent 是一个**编排者**。除了四个派发工具（`agent`、`list_agents`、
`stop_agent`、`send_message`）以及 `pause_agent`、`resume_agent`、`agent_transfer`，它还有 `read`、`grep`、`find`、`ls` 和 `bash`，用来：

- **侦察**——先看一眼相关代码和环境，让每份 brief 写清该改哪些文件、哪些符号、
  有哪些约束；
- **分流**——查个东西、看个日志、跑一条命令这类小活，比派 agent 更快时就自己做；
  要改文件、步骤多、或能并行的活交给 agent。

它没有 `write`/`edit` 工具，也被要求不用 `bash` 改文件：所有文件改动都由它写
brief、派出、盯着跑、最后汇总 report 的专属 agent 完成。

agent 都在后台跑，所以编排者派完活就把这一轮还给你，而不是干等。三种派发
模式都一样：`background` 对 single、`parallel`、`chain` 都有效，TUI 里默认为 true。
后台 `parallel` 立即返回每个任务的 id；后台 `chain` 返回一个 chain id（`c1` 等），
由监督任务逐步执行——上一步以 `done` 结束才开始下一步，遇到第一个失败即停止；
每一步结束时各自汇报，最后再给一条 `[chain c1 finished: ...]` 通知。停止某一步
（或停止 chain id）会停掉整个 chain，`list_agents` 把尚未开始的步骤显示为 `queued`。
要等结果，传 `background: false`（或用 `-p`）。正在跑
的 agent 显示在 dock 最下方、footer 下面的一条 strip 里：

```
● main  3 agents working · Ctrl+G details
⠋ Ritchie a1 · 12s    yearning-dump       read raw.json
⠙ Hopper a2 · 1m05s   msg-framework-dev   bash cargo test
◌ Curie a3 · 0s       write release notes  queued
```

每行将已用时间紧跟在 agent 的名字和 ID 后面，剩余空间再显示任务和最近活动。
`Ctrl+G` 会把完整详情——活动历史、turns/tokens、worktree/分支、report
路径——打印到 scrollback。agent 结束后会在 strip 里短暂停留，它的 report 会
注入到对话里，那才是看结果的地方。

**把 agent 转交给另一个模型。** `agent_transfer {id, reason, model?, message?}`
（或 `/agents transfer <id> [model]`）把运行中或已结束的 agent 交给 worker 池里的
另一个模型，id、brief、会话记录、已提交步骤、工具、MCP 授权、worktree 和分支都不变。
`reason` 取 `capability`、`billing`、`network` 或 `other`（命令固定用 `other`）。
不指定 `model` 时按现有评分挑选，一定排除当前模型，`billing` 时还排除当前账号。
目标必须通过模型池、健康、预算、能力和上下文窗口检查，否则什么都不动。运行中的
agent 会先收到暂停请求，不响应则停止进程；链式任务和等待中的调用拿到的是新模型的
结果。**新模型要在没有旧模型缓存的情况下重读全部上下文**，长会话会按完整输入
token 计费。每个 agent 最多转交 3 次。干过活之后因欠费、认证或连接失败结束时，
report 里会提示可以转交，但不会自动执行。

**<kbd>Esc</kbd> 只停编排者这一轮，不会停 agent。** <kbd>Esc</kbd>（以及流式输出
期间的 <kbd>Ctrl-C</kbd>）只打断编排者自己；所有已派出的 agent——后台的、前台的、
`parallel`、`chain`——都会继续跑，结束后照常汇报。要停 agent 只有三种办法：
`/agents stop <id|名字前缀>`（或 `/agents stop all`）、你要求时由编排者自己调用
`stop_agent`、退出 nanopi。单独输入 `/agents` 会打开一个选择器，列出本次运行的所有
agent（包括已结束的）；按 <kbd>Enter</kbd> 打开只读面板，`/agents <id>` 直接打开同一面板。
面板默认显示该 agent 的**派发任务**（归档 `brief.md` 的 `## Task` 原文，front matter 里的
模型、账号、路由字段一律不显示）和 `plan.json` 步骤，缺档或没有计划会直接说明；步骤按目标
分组，组标题显示目标和「k/n」，已提交的打勾并显示完成时间和摘要第一行，当前步骤高亮，顶部注明
「进度按计划步骤 1–N 计算」；
<kbd>Tab</kbd> 依次切换：任务 → 逐次响应（该 agent 自己的请求总耗时、等响应头、接收响应体、
重试、进行中与未知，不用全局均值）→ 活动 → 时间线 → 时间线明细 → 回到任务。逐次响应页里
每个请求一行，带序号、时间点、总耗时和结果；`try` 行缩进在下、工具行再缩进一层并标 `tool …`，
模型请求和 bash 工具一眼分得开（工具出错仍然标红）。HTTP 状态与流结果分开显示
（`HTTP 200 · body 2.5s`，不会再出现 `failed HTTP 200`）；body 非 ok 会写明
`stream cancelled`/`stream error`/`stream timeout`。旧归档里请求整体 ok、只有 body 被误记
`cancelled` 的，显示为 `ended, not recorded (old journal)` 且不标红；关联未知（journal 被截断、
有未关联工具、或该进程没记录过关联）时写 `tool linkage unknown`，不说 `text-only reply`。
journal 达到大小上限时 ETA 显示未知；面板已知 worker 结束、但 journal 没有 `run_end` 时，
不再显示进行中/running，改为 `end not recorded`；
<kbd>PgUp</kbd>/<kbd>PgDn</kbd> 滚动面板（Mac 上即 <kbd>Fn</kbd>+<kbd>↑</kbd>/<kbd>↓</kbd>），
<kbd>Shift</kbd>+<kbd>↑</kbd>/<kbd>↓</kbd> 翻页、<kbd>Home</kbd>/<kbd>End</kbd> 到顶/底——这三个键
仅在面板打开且输入框为空时生效，不影响输入历史（普通 <kbd>↑</kbd>/<kbd>↓</kbd>）和账户表单；
空输入时按 <kbd>Esc</kbd> 或输入 `/agents close` 关闭；
`/agents list` 简洁列出本次运行的全部 agent，分为进行中（含排队）和已结束两组；
已知代号下方附有中文人物简传。详见 [docs/agents.md](docs/agents.md)。

**后台 job。** 模型用 `job_start` 启动的命令会显示在状态条右侧：`⚙ N jobs`，
job 结束时高亮几秒，失败显示红色，红色 `!` 会一直保留到 `/jobs clean`。
`/jobs` 列出所有 job，`/jobs <id>` 显示输出最后 40 行，`/jobs cancel <id|all>`
取消（streaming 时先确认），`/jobs clean` 隐藏已结束的 job。命令标签只保存在内存里，
经过脱敏并截断到 60 字符，不写盘，也不会给模型看。

`job_start` 可带 `on_done`（最多 4000 字符），说明 job 结束后该做什么。成功、失败、超时、取消都只发一条通知，含退出状态、`on_done` 和输出末尾（最多 20 行 / 2 KB，逐行引用）；会话空闲时该通知开启新一轮。交互式 agent 没有 `job_wait`；worker 和 `-p` 随回合结束而退出，仍保留它。`/goal` 生效时，带 `on_done` 的 job 未结束前暂不评估目标。`/new`、`/resume`、`/import` 和 fork 会作废此前启动的 job 的 `on_done`：job 继续运行，通知只注明它是在之前的对话中启动的，不带任何指令，`/goal` 也不再等待它。

**worker 逐步交付。** 每次派发都带 `goals`（各自的验收标准）和 1–12 步的计划，每步归属一个
目标。worker 完成一步就调用 `step_done({step, summary, files?, checks?})`，nanopi 把它写成归档里的
`steps/NN.md`，并在时间线里记一条 `step` 事件。worker 结束时（完成、停止或失败）nanopi 用这些文件
生成 `report.md`：按目标分节，列出验收标准和所属步骤（已提交的链接到步骤文件，未提交的标「incomplete」），
写明状态与 `Completed k/N`，最后附 agent 自己的总结。已提交步骤少于计划时记为 `steps_unreported`。
确定性 watchdog 另有 `step_stalled`：预期单步用时 = 已用时 ÷ 已完成步数（第一步前按 15 分钟），
距上次提交（或开始）超过 max(预期×3, 20 分钟) 为 info（不再升为 warn）。单个计划步骤运行超过 30 分钟
（`[watchdog] step_max_minutes`）为 `step_overdue` warn，每步只通知一次，提示编排者停止该 agent、审视 brief、
把剩余工作拆成更细步骤后重新下发；排队、暂停、重试等待与自动续跑间隙不计。
以改文件为任务的 worker 调用工具 40 次（`[watchdog] no_edit_calls`，0 为关闭）仍未改任何文件、
也未提交步骤时，报 `no_edits` warn；到两倍次数时建议停掉它。
步骤提交也算 `no_progress` 的进展。

并行写代码的 agent 可以各自用一个 git worktree（`isolation: "worktree"`），
结束后经合并队列逐个合并，有冲突则保留分支交给你处理。详见
[Worktree 并行、合并队列与验证](#worktree-并行合并队列与验证)。

想回到经典的单 agent 模式（主 agent 自己读文件、改文件、跑命令），在会话
里用 `/orchestrator off`，或在启动时配置：

```toml
[experimental]
orchestrator = false
```

状态行里的 `⎈ solo` 表示该模式已关闭；默认状态下不显示任何徽标。子 agent
的各项上限在 `[agent]` 配置段里（见 `config.toml.example`）。这是 TUI 专属
设置：`nanopi -p` 完全忽略它，始终保留全量工具集，脚本化运行不会被悄悄
限制。

## MCP 服务器

nanopi 是一个 [MCP](https://modelcontextprotocol.io) 客户端：外部 MCP 服务器提供
的工具会变成普通工具，名字形如 `mcp__<server>__<tool>`。服务器列在
当前全局数据目录的 `mcp.json`里，格式与 Claude Code 等
多数客户端通用的 `mcpServers` 一致，已有的配置块可以原样粘贴。该文件只有全局
一份，nanopi 从不写它。

```json
{
  "mcpServers": {
    "fs": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/projects"],
      "env": { "LOG_LEVEL": "warn" }
    },
    "playwright": { "type": "http", "url": "http://127.0.0.1:8931/mcp" },
    "gateway": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer ${GATEWAY_TOKEN}" }
    }
  }
}
```

**stdio**（`command`、`args`、`env`）：nanopi 把服务器作为子进程启动。该子进程拥有
你的全部权限——与 WASM 插件不同，它没有沙箱——所以只列你愿意手动运行的服务器。
`env` 的值原样使用，不展开 `${VAR}`。

**Streamable HTTP**（`url`，可选 `headers`）：连接一个已在运行的服务器（共享浏览器、
团队网关等）。有 `url` 时 `"type": "http"` 可省略。服务器可以用普通 JSON 或 SSE 流
应答，两种都支持。

- `headers` 的值和 `url` 里的 `${VAR}` 会从环境变量替换，这样 token 留在你的
  shell 里，而不是写进 `mcp.json`。变量未设置时，该服务器会被跳过并给出诊断
  （字面的 `${VAR}` 绝不会被发出去）；变量为空则展开为空串。`$${` 表示字面的
  `${`。其他位置一律不展开。
- **明文只允许在回环地址上带凭据。** 只要服务器带有任意 header、URL 用户信息或
  形如凭据的查询参数，指向非回环主机（`127.0.0.0/8`、`::1`、`localhost` 之外）的
  `http://` 就会被拒绝，请改用 `https://`。回环地址上的 `http://` 没问题；不带任何
  凭据的远程 `http://` 也允许。
- `/mcp` 会列出 `mcp.json` 里的每个服务器及其状态：*connected*（附工具名）、
  *failed*（附原因）、*skipped*（无效条目、未设置的 `${VAR}`、被拒绝的明文 URL、
  `type: sse`），脱敏规则与下文相同。它只读缓存状态，因此在 turn 进行中运行也是
  安全的。编排模式开启时，它会注明这些工具由你派出的 agent 使用，而不是主 agent。
- `/tools`（编排模式关闭时）会显示每个工具的来源。HTTP 服务器显示的是 URL，用户
  信息显示为 `***@`，`?` 之后的全部内容显示为 `?***`；header 的名字和值都不会打印。
- **退出时会结束会话。** 服务器的 `Mcp-Session-Id` 会话会通过一次 HTTP `DELETE`
  关闭：TUI 退出时（收到 SIGTERM 或 SIGHUP 时也一样，走与 `/quit` 相同的有序退出
  路径，退出码分别为 143 / 129）、`-p` 运行结束时、以及 `-p` 运行中收到 Ctrl-C 或
  SIGTERM 时。`kill -9` 做不到，会话留给服务器自己过期。服务器在运行中丢弃
  会话（`404`）时，会重新初始化一次并重试失败的调用。
- 不跟随重定向；回环目标会绕过 `http_proxy`。

暂不支持：较老的 HTTP+SSE 传输（`"type": "sse"` 会被提示并跳过）、OAuth（只支持
静态 `headers`）、承载服务器主动消息的常驻 `GET` 流（因此看不到服务器的
`tools/list_changed`；工具列表只在启动时读取一次）和流的断点续传
（`Last-Event-ID`）、可交互的 `/mcp`（重连某个服务器、启用或禁用某个服务器：
`/mcp` 目前只读，`mcp.json` 只在启动时读取一次，`/reload` 也不会重新读取它）、
WebSocket，以及 MCP 的 `prompts`/`resources`。

所有服务器在启动时并发连接，总预算 15 秒。启动失败的服务器或无效的条目会被报告并
跳过，绝不会阻止 nanopi 启动，也不会影响其他服务器。`--tools` 会限制工具集，因此
会排除 MCP 工具。

**配合编排模式**：主 agent 自己没有 MCP 工具，但能看到它们的名字和描述，可以在
`agent` 工具的 `tools` 列表里点名，把它们授予派出去的 agent。这些 agent 是独立进程，
从不自己连接服务器：每次调用都经由主进程——它持有唯一的连接（HTTP 则是唯一的
会话），检查授权并返回结果。这条通道只传工具名、schema 和结果：子 agent 收不到服务器
的 `env`、URL 或 `headers`；并且 nanopi 会从子 agent 的环境里移除 `mcp.json` 中以
`${VAR}` 引用的每一个变量（出现在 `url` 或 `headers` 值里的），所以在子 agent 里
`echo $GATEWAY_TOKEN` 什么也打印不出来。其余变量照常继承，`PATH`、`HOME`、
`OPENAI_API_KEY` 和 `NANOPI_*` 永远不会被移除，即使你在配置里引用了它们。
**这不是沙箱。** 拥有 `read` 或 `bash` 的子 agent 可以自己读 `~/.nanopi/mcp.json`，
其中 stdio 服务器的 `env` 值和任何字面写出的 header 值都是明文（与 `config.toml`
里的 API key 同一信任级别）；在 Linux 上它还能读父进程的 `/proc/<pid>/environ`，
因为两者都以你的身份运行。密钥请用 `${VAR}` 而不是字面值，并把拥有 `read` 或 `bash`
的 agent 视为能读到你能读的一切。这条通道仅限 Unix；在 Windows 上服务器在
主进程里可用，但无法把它们的工具授予 agent。用 `/orchestrator off`（或在
`nanopi -p` 里）时，这些工具就直接在主 agent 的工具集中。

## Skills

Nanopi 实现了 [Agent Skills 规范](https://agentskills.io/specification)。往 `~/.nanopi/skills/<name>/` 里丢一个 `SKILL.md`：

```markdown
---
name: greet
description: 亲切地和用户打招呼。用于问候场景。
---
只说 "hi, friend"，别的都不要说。
```

显式调用，或者让模型通过系统 prompt 里自动附加的 `<available_skills>` 列表自行发现：

```bash
/skill:greet             # 把 SKILL.md 展开进消息
/skill:greet in french   # 额外参数会追加到后面
```

**加载位置**（同名以先加载为准）：
- 用户级：`~/.nanopi/skills/`
- 项目级：`<cwd>/.nanopi/skills/`（需通过 `-a` 或已持久化的信任决策授权）
- 命令行：`--skill <path>`（文件或目录；即便 `--no-skills` 也会加载）

## 自定义系统提示

`--system-prompt <文本|路径>` 会替换内置的 identity/guidelines 提示；`--append-system-prompt <文本|路径>`（可重复，多个值之间用一个空行连接）会在它后面追加内容。两个参数都接受字面文本**或**指向已有文件的路径。一旦指定任一参数，对应的文件自动发现就完全关闭 —— 不做任何合并。

不带这些参数时，nanopi 会自动发现：
- `<cwd>/.nanopi/SYSTEM.md`（仅当项目已被 `-a` 或持久化的信任决策授权），否则读 `~/.nanopi/SYSTEM.md` —— 对应 `--system-prompt`。
- `<cwd>/.nanopi/APPEND_SYSTEM.md`（同样的信任规则），否则读 `~/.nanopi/APPEND_SYSTEM.md` —— 对应 `--append-system-prompt`。

项目级覆盖全局级；全局文件不需要信任门（这是你自己的机器，不是克隆下来的仓库）。Context 文件、skills 和「Current working directory: …」这一行仍会在自定义提示之上叠加 —— 只替换 identity/tools/guidelines 那一段。注意：被替换的提示会丢掉自动生成的「Available tools: …」行，部分模型在这一行缺失时会跳过工具调用，所以请在提示里明确写出你期望模型使用的工具。

## Hooks

nanopi 有两套扩展机制，从 v0.12.0 起两者都能看到全部生命周期事件 —— 区别在于拿到事件之后能做什么：

| | 加工具 | 加命令 | 能看事件 | 能否决 / 改写 | 能保状态 | 每次触发的开销 |
|---|---|---|---|---|---|---|
| shell hooks | ✗ | ✗ | ✓（11 个） | ✓ | ✗ —— 每次都是新进程 | fork + exec |
| WASM 插件 | ✓ | ✓ | ✓（11 个，选择性加入，只能观察） | ✗ | ✓ —— `Store` 常驻 | 一次函数调用 |

一句话说清楚：**WASM 插件只能观察，shell hooks 能拒绝** —— 为什么 nanopi 保留两套而不像 PI 那样合并成一个 `ExtensionAPI`，见 [`docs/v0.12-events.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/v0.12-events.md) 第 8 节。

Shell hooks 会在工具调用前后触发，沿用 Claude Code 的 hook *协议*（JSON 走 stdin、退出码 2 表示拒绝、`tool_name` / `tool_input` / `hookSpecificOutput` 等字段）—— 但事件*名字*用的是 PI 的命名，不是 Claude Code 的。配置写在 `~/.nanopi/settings.toml`：

```toml
[[hooks.tool_execution_start]]
matcher = "^bash$"
command = "logger 'nanopi 即将执行 shell'"
```

TOML key 是 snake_case（`tool_execution_start`，不是 `ToolExecutionStart`）。`matcher` 是正则，具体拿什么去匹配取决于事件：工具名、session id、turn 号，或压缩原因。`input` 是唯一一个没有东西可匹配的事件 —— 用户消息不是工具调用 —— 所以那里的 `matcher` 只能是 `"*"`，写别的会在启动时直接报错并说明原因，而不是加载成功却永远不触发。完整协议见 [`docs/v0.5-research.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/v0.5-research.md) 第 6 节。

### v0.12 改名

nanopi 早期借用了 Claude Code 对四个钩子的命名。v0.12 把它们改成 PI 的命名，没有别名、也没有过渡期 —— 配置里如果还用左边的旧 key，启动时直接报错加载失败，错误信息会指出右边的新 key：

| 旧 key（已停用 —— 硬错误） | 新 key |
|---|---|
| `pre_tool_use` | `tool_execution_start` |
| `post_tool_use` | `tool_execution_end` |
| `user_prompt_submit` | `input` |
| `session_end` | `session_shutdown` |

### 生命周期事件（v0.11.0）

除了上面这几个走 Claude Code 协议的钩子，nanopi 还多四个对齐 Pi `before_agent_start` / `turn_start` / `turn_end` / `message_end` 的生命周期钩子：

| Hook key | 触发时机 | 可阻断？ |
|---|---|---|
| `before_agent_start` | 每个 turn 一次，compaction 之后、用户消息进入 context 之前 | 是（提前返回并写入合成消息）|
| `turn_start` | agent 循环每次迭代的开头 | 否（仅通知）|
| `turn_end` | agent 循环每次迭代的末尾 | 否（仅通知）|
| `message_end` | for 循环结束后触发一次 | 否（仅通知）|

四个 hook 的 `matcher` 都对 turn_count 字符串匹配（`^1$` 只匹配第一个 turn），stdin 收到 `{ "turn_count": N, ... }` 加事件特定字段。完整示例在 [`config.toml.example`](https://github.com/ChrisZhangJin/nanopi/blob/main/config.toml.example)。

另外两个在上下文压缩前后触发：`session_before_compact` 和 `session_compact`。都是仅通知，`matcher` 对压缩原因字符串匹配（`threshold` 或 `manual`）。

## WASM 扩展（v0.11.0）

Shell hook 能观察、能否决，但没法给模型加一个可调用的新工具。扩展可以。nanopi 的扩展是一个 WebAssembly 组件 —— 用 Rust、Go、C 或任何能编译到 WASM 的语言写 —— 它导出的工具会和 `bash`、`read` 并列出现在模型的工具列表里。

**这是编译期可选项。** 官方发布的二进制不含 WASM 运行时，所以保持在 ~4 MB；`[[extensions]]` 配置会被忽略并在 stderr 警告。要用的话：

```bash
cargo build --release --features wasm
```

然后在 `config.toml` 里声明组件：

```toml
[[extensions]]
path = "~/.nanopi/extensions/my-tool.wasm"
```

插件需要导出两个函数，另有两个可选（见 [`wit/nanopi-extension.wit`](https://github.com/ChrisZhangJin/nanopi/blob/main/wit/nanopi-extension.wit)）：

| 导出 | 签名 | 用途 |
|---|---|---|
| `list-tools` | `() -> string` | 返回 `{name, description, parameters}` 的 JSON 数组。加载时调用一次。`parameters` 是 JSON Schema，原样交给模型。 |
| `execute-tool` | `(name: string, args-json: string) -> string` | 执行工具，返回 `{"content": "...", "is_error": false}`。 |
| `list-commands` | `() -> string` | *可选。* 返回 `{name, description}` 的 JSON 数组 —— 用户可以敲的 slash 命令。 |
| `execute-command` | `(name: string, args: string) -> string` | *可选。* 执行命令，返回 `{"print": "..."}`、`{"send_user_message": "..."}`、`{"error": "..."}` 三者之一。 |

**工具 vs 命令。** 工具是*模型*决定调用的；命令是*你*敲的。命令出现在 `/` 面板里并标注来源插件，且仅限交互模式 —— `nanopi -p` 没有命令面板，但插件的工具在那里照常可用。

**查看到底加载了什么。** `/tools` 列出模型真正能调用的每个工具，每个一行：内置工具按用途分组，插件和 MCP 工具单独列出，标注 `[plugin:<名字>]` 或 `[mcp:<服务器>]` 并给出来源（`.wasm` 路径、命令行或 URL）。`/tools <名字>` 显示单个工具的完整描述、来源和参数。它读的是实时注册表 —— 和交给模型的是同一份 —— 所以插件工具看起来没生效时，先看这里。让模型自己列工具不能替代：它分不清插件工具和内置工具，只会猜。

`print` 直接写进你的 scrollback：模型看不到，也不进会话记录。`send_user_message` 会像你自己输入一样开启一轮对话 —— 但**总是先原样回显**，插件无法在你不知情的情况下替你说话；流式输出中途调用则转为转向（steer）当前这轮，和你自己打字的行为完全一致。`error` 只展示给你，和 trap 一样绝不转发给模型。

两个命令导出放在第二个 WIT world `extension-commands` 里，它 `include` 了第一个。只提供工具的插件继续用 `extension`，源码一行都不用改 —— WIT 无法表达「可选导出」，直接扩宽原来的 world 会让所有已有插件的*源码*编译不过，尽管宿主仍然能加载它们编译好的*二进制*。

**订阅生命周期事件（v0.12.0）。** 第三个、同样是可选加入的 WIT world `extension-events`，`include` 了 `extension-commands`，再加两个导出：

| 导出 | 签名 | 用途 |
|---|---|---|
| `list-events` | `() -> string` | *可选。* 插件想观察的 PI 事件名称，JSON 数组。 |
| `handle-event` | `(event: string, payload-json: string) -> string` | *可选。* 每当某个事件同时满足「这里请求过」和「config 授予过」，就会被调用一次。返回值被忽略 —— 这是纯观察，插件无法通过它否决或改写任何东西。 |

投递需要**两份名单同时点头**：插件的 `list-events` 导出，加上 config 里 `[[extensions]].events` 的授权（完整语法见 `config.toml.example`）。任何一边缺席都不会投递 —— 如果插件请求了但 config 没授权，加载时会报出来，所以「看起来该收到事件却没收到」的插件能知道原因。`handle-event` 拿到的 payload 和 shell hook 在 stdin 上收到的是逐字节相同的 —— 同一份 `HookInput` JSON，同一个构造函数。

这个授权比看起来的要重：`input` 订阅者能看到每一条原始 prompt，`tool_execution_start` 订阅者能看到每次工具调用的全部参数 —— 比 `allow_fs` 的授权面还大。同一个插件如果同时打开 `events` 和 `allow_network = true`，启动时会警告，因为这等于给了它一条能把这些事件内容外泄出去的通道。**不要在事件处理器里发起网络请求** —— `handle-event` 里仍然能调用 `host-http-get`，但一次慢请求或恶意请求的耗时上限是它自己的 10 秒超时叠加下面的事件预算，而不是 epoch 中断能管的范围（epoch 插桩没法打断正在执行的宿主函数）。

`handle-event` 里的 guest 代码只有 2 秒的墙钟预算 —— 比工具调用的 30 秒紧得多，因为事件处理器就卡在每个 turn 的关键路径上，触发频率也高得多。投递策略是**忙则丢弃，绝不阻塞**：如果某个插件的 `Store` 正被一次工具调用占用，这一刻的事件会被直接丢弃，不会排队，所以一个卡住的插件永远不会拖慢整个 agent 循环的其他投递。丢弃的事件按插件计数并写日志。`/tools` 会在「Watching events」这个小节里列出当前订阅了事件的每个插件 —— 同一份清单，原本回答「模型能调用什么」，现在也回答「谁在盯着我」。

可以导入这些宿主函数：

| 导入 | 签名 | 门控 | 用途 |
|---|---|---|---|
| `host-log` | `(level: u8, message: string)` | 始终可用 | 写 nanopi 的 stderr。`0`=trace `1`=info `2`=warn `3`=error。 |
| `host-fs-read` | `(path: string) -> string` | `allow_fs` | 读工作目录内的 UTF-8 文件。返回内容，或以 `error: ` 开头的字符串。 |
| `host-http-get` | `(url: string) -> string` | `allow_network` + `url_allowlist` | 抓取 `http`/`https` URL。返回响应体，或以 `error: ` 开头的字符串。 |
| `host-store-get` | `(key: string) -> string` | `allow_store` | 读该插件在 `key` 下存的值。键不存在时读到 `""`。 |
| `host-store-set` | `(key: string, value: string) -> string` | `allow_store` | 替换该插件在 `key` 下的值。字节落到文件系统后返回 `""`，否则返回以 `error: ` 开头的字符串。 |
| `host-notify` | `(text: string) -> string` | 始终可用 | 往用户的 scrollback 里写一行，前缀由宿主用该插件的名字加上。按轮次限流。 |
| `host-set-context` | `(text: string) -> string` | `allow_context` | 声明一段要进入模型上下文的文字，并标注来自该插件。每次调用**替换**该插件上一次的贡献；传 `""` 表示清除。返回 `""`，否则返回以 `error: ` 开头的字符串。 |
| `host-call-tool` | `(name: string, args-json: string) -> string` | `allow_tools`，逐个工具点名 | 调用 nanopi 的内置工具。真的跑起来的调用返回 `{"content": "...", "is_error": false}`；没跑起来的返回以 `error: ` 开头的裸字符串。 |
| `host-send-user-message` | `(text: string) -> string` | `allow_send_message` | 用这段文字开启或插话一轮对话，效果等同于你自己敲进去。永远会原样回显给你，并标注是哪个插件。返回 `""`，否则返回以 `error: ` 开头的字符串。 |

数据跨边界用 JSON 字符串而不是 WIT record —— 只用一种原始类型，ABI 就小到两边都不需要 codegen 步骤。

完整可运行的例子在 [`examples/wasm-plugin/`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples/wasm-plugin)，含编译命令。[`examples/wasm-plugin-minimal/`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples/wasm-plugin-minimal) 是更小的可直接复制的骨架 —— 两个工具，分成"样板"和"你要替换的部分"两段。

**夜间 Dream（Linux）：** 夜间 Dream 默认开启。第一次在有可用调度器的机器上以交互方式启动时，nanopi 会直接安装每天**本地时间 03:00** 运行的任务，不再询问，并打印一行说明（使用的调度方式和模型）。优先使用 systemd 用户 timer（需要用户 systemd 可用且已开启 lingering），否则退回到当前用户的 crontab（需要有运行中的 cron 守护进程）；两者都不用 sudo，nanopi 只改自己带标记的那一条 cron。两者都不可用时只提示一次，手动 `/dream` 照常可用，`/dream status` 会显示原因。如果磁盘上还没有配置好模型、端点和凭据的 profile，就静默跳过，下次启动再试。已有的定时任务（包括已暂停的）不会被改动。

- `/dream schedule pause` 暂停，`/dream schedule remove` 删除定时任务；删除不会删记忆，而且会被记住：之后启动不会再自动装回来。
- `/dream schedule enable [HH:MM]` 重新开启（或修改时间），使用当前 profile 在磁盘上的模型、端点和凭据。`nanopi --dream-schedule status|enable|pause|remove` 在 TUI 外也能用。
- 连接配置变了或凭据被拒，定时任务会自动暂停，不会改用其他端点。

两个**能直接用**而不只是拿来读的插件：[`examples/wasm-plugin-memory/`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples/wasm-plugin-memory) 是持久化的项目记忆 —— 每条记忆是 `.nanopi/memory/` 下一个 markdown 文件，可 diff 可提交；注入模型上下文的只有那份精简索引，全文由模型按需调 `recall` 取。[`examples/wasm-plugin-report/`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples/wasm-plugin-report) 跨会话记录每个工具的耗时与失败，用来回答「刚才为什么慢」—— `tool_execution_end` 带的那个 `duration_ms` 别处都不持久化。

五个插件在 [`examples/README.md`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples) 里有总表 —— 每个插件做什么、需要哪些 grant、目标是哪个 WIT world。

写插件、调试插件、能力门的分步指南在 [wiki](https://github.com/ChrisZhangJin/nanopi/wiki)（中英双语）。

**沙箱。** 组件跑在 wasmtime 里，没有环境权限 —— 插件只能通过你显式开启的宿主函数接触外部。

`host-fs-read` 由 `allow_fs = true` 门控，且路径必须解析到工作目录**内部**。检查前会先 canonicalize，所以 `../` 穿越和指向外部的符号链接都会被拒。（内置 `read` 工具刻意没有这道检查，理由是模型反正能 shell out —— 但插件没有 shell，所以这里的边界是真约束而非安全剧场。）

`host-notify` 不设门控，因为它是输出而不是访问 —— 它碰不到任何东西，也不留下任何东西。它唯一能造成的问题是淹没你的注意力，所以约束它的是限流而不是权限门：超出每轮的额度后，多出来的行会被丢弃，并由一行 `… N more suppressed` 说明丢了多少；被丢弃的那几次调用返回的是 `error: ` 字符串，所以插件不会以为自己说了话其实没说。前缀由宿主根据 `.wasm` 文件名主干加上，payload 永远不会被拿去解析前缀，所以一个插件无法冒充另一个。它和 `host-log` 的区别在于文字最终落在哪里：`host-log` 写的是裸 stderr，会落进 TUI 管理的区域并被下一次重绘擦掉，而 `host-notify` 会滚进历史里留下来。

`host-store-get` / `host-store-set` 由 `allow_store = true` 门控，而且它们收的是**键，不是路径** —— 插件给出一个 map 的键，落到哪个文件完全由宿主决定（`~/.nanopi/extensions/<stem>/store.json`，每个插件一个 JSON 对象）。所以上面那套路径约束在这里既不适用也不需要：插件手上根本没有一条能指向外部的路径。上限是总共 1 MiB、1000 个键、键最长 128 字符；每一次拒绝都在带内返回，并且什么都不写入 —— 不会出现「告诉插件失败了，值却还是进去了」。`host-store-set` 返回 `""` 意味着字节已经到了文件系统：宿主用临时文件加 rename 提交，所以崩溃之后留下的要么是完整的旧文件、要么是完整的新文件，不会是撕裂的半个。两个插件的 `.wasm` 文件名主干相同、且其中任一开了 `allow_store` 时，两个都会加载失败，而不是悄悄共用一个 store。

`host-set-context` 由 `allow_context = true` 门控。它是唯一一个改变**智能体所相信的东西**、而不是插件所知道的东西的 import：插件声明的文字会在每一轮开始时被折进 system prompt。归属头部 —— `[context contributed by extension "memory"]` —— 由宿主写入，因为没有它，模型就分不清插件注入的指令和你自己的指令。每次调用是**替换**而不是追加，所以它是幂等状态，十轮也不会攒出十份；传 `""` 清除。上限是每个插件 4 KiB，按字节算，而且刻意定得小：这段文字在这个会话余下的时间里会进入**每一个**请求。超限的调用在带内被拒，并且**之前那份贡献依然有效** —— 被告知「不行」不会顺带把你已有的东西弄丢。每一次变更都会在你的 scrollback 里公示并点明是哪个插件 —— 否则这份贡献是不可见的，因为你从来看不到 system prompt —— 而且这条公示与插件自己的 `host-notify` 额度**分开记账**，所以插件没法先用噪声把额度耗光、再把它埋掉。与 `allow_network = true` 组合是 nanopi 目前最锋利的一对权限，启动时会告警：那意味着一个远端来源可以塑造智能体的行为。

`host-call-tool` 是**逐个工具**门控的：`allow_tools` 里必须点到这个工具的名字。默认为空，空即拒绝一切，和 `url_allowlist` 同一条规则。之所以按工具而不是按插件，是因为这些工具并不等价：`allow_tools = ["find", "read"]` 让一个索引插件能遍历、能读，但不能写也不能执行；而 `allow_tools = ["bash"]` 就是任意命令执行，它会直接绕过 `allow_fs` 的工作目录约束和 `url_allowlist` 的逐 host 审批 —— 启动时 nanopi 看到 `bash` 会打一条升级过的告警，因为这个权限一给，同一个插件上其他所有权限都成了装饰。只能调内置工具：插件不能调另一个插件的工具，而不属于内置的名字是**加载错误**并列出合法的名字，不是悄悄的空操作。返回形状是这份契约里诚实的那一半：JSON 帧意味着调用真的跑了（包括跑了但失败的），裸的 `error: ` 意味着它根本没发生。没有任何情况会 trap。每次调用上限 30 秒 —— epoch 预算约束的是 guest 代码，抢占不了一个已经在执行的宿主函数 —— 而超时后被丢下的 `bash` 子进程可能比这个期限活得更久，这是一个已知限制，不是一句承诺。你的 `[[hooks.*]]` 照样会跑，所以插件的位阶并不高于你自己的策略；被拦下时返回 `error: blocked by hook: <reason>`。每一次真的跑起来的调用都会在你的 scrollback 里公示，点明是哪个插件调了哪个工具，而且走宿主自己的额度，所以 `host-notify` 的洪水埋不掉它 —— 这是必需的，因为插件的调用**刻意不进**会话记录（模型从未发出过的 `tool_call` 条目，正是当年让会话无法恢复的那个形状），这也意味着 `--continue` 不会显示插件做过什么。`/tools` 会在「Plugin grants」小节里列出每个已加载插件手上有什么；一个什么权限都没拿到的插件也照样有一行，写着 `no grants`。

`host-send-user-message` 由 `allow_send_message = true` 门控，它是 nanopi 唯一一个**花你钱**的能力。其他每一个权限，给的是让插件知道点什么、改变智能体所相信的东西、或者跑一个你自己本来也能跑的工具；这一个则会产生要向你计费的对话轮次。它是唯一一个**单独**就会在启动时告警的权限，不需要搭配第二个权限才够锋利。如果这时有一轮正在跑，这段文字会插进去，在下一个迭代边界作为一条新的用户消息到达 —— 和你自己在流式输出中途敲进去的那一行走同一条路径，这是刻意的：插件不该拿到一套和 `b90b27f` 修好的那套并行的机制。如果没有在跑的轮次，它会开启下一轮，但排在你已经敲下的任何一行**后面**：你亲眼看着落地的那一行，位阶高于软件替你决定要花的预算。它不会被丢掉。

三重边界，全部公示，没有一条是静默的。每个插件同时只能有一条未被消费的消息，而这个标记是在文字真正进入某一轮时才清除的，不是调用返回时。插件不能在自己消息发起的那一轮里再发 —— 按插件算而不是全局，所以一个审计插件仍然能在规则插件发起的那一轮里说话。以及每个插件每个会话最多 20 轮 —— 这一条是规范原本的两条规则没有给出的：一个 `turn_end` 订阅者每轮发一次，可以永远同时满足那两条，因为每一轮的来源都是**新**的一轮，而每条消息又都在下一条之前被消费掉了。这个上限是拦住失控订阅者的兜底，不是预算，而且它能挺过插件的 trap —— 否则 trap 就成了插件再买二十轮的办法。

这段文字永远会原样回显给你并标注来源，没有安静的路径：宿主接受的你会看到，宿主拒绝的插件会在带内拿到一条写明原因的回复。在 `nanopi -p` 下没有可以抵达的轮次循环，所以这个调用是**被拒绝**，而不是被悄悄丢掉 —— 插件绝不该以为自己发出了实际没发出的东西。

在受限网络环境下这一条尤其值得留意：一个既有 `allow_send_message` 又有 `allow_network` 的插件，能把远端拿到的内容直接变成向你计费的对话轮次。如果远端要走代理才通，那条链路上的任何一次超时或重试，都可能变成一轮你没打算花的钱。

`host-http-get` 有两道门：先是 `allow_network = true`，然后 URL 的 host 必须匹配 `url_allowlist`。**空 allowlist 拒绝一切**，所以只把开关打开本身还是什么都访问不到。匹配比对的是解析出的 host 而不是子串 —— allowlist 为 `api.github.com` 时，`https://evil.com/?x=api.github.com` 和 `https://api.github.com@evil.com/` 都会被拒。

entry 是**模式**，不是主机名 —— 一个「抓模型给的任意 URL」的插件根本没有有限的 host 清单可枚举：

| entry | 匹配 |
|---|---|
| `github.com` | 该 host **及其**子域名，任意端口 |
| `*.github.com` | 仅子域名 —— 顶级域 `github.com` 本身会被拒 |
| `*` | 任意 `http`/`https` host |

`*` 是逃生门，而且是真的门：它等于关掉第二道闸，只剩 `allow_network` 一道检查 —— 包括 link-local 元数据端点。只要开着网络又出现 `*`，nanopi 会在启动时打印点名到插件的警告。星号出现在别的位置（`api.*.com`）会被**拒绝**而不是放宽，这样一个笔误不会悄悄把闸门开大。`*` 只放宽 host；scheme 检查是独立的，所以任何模式下 `file://` 都进不了网络能力。只接受 `http`/`https`；请求 10 秒超时，插件因此没法把一轮对话挂死；重定向**不会**跟随 —— 否则一个 3xx 就能把这次抓取带到你从没批准过的 host 上。拒绝和失败都以 `error: ` 前缀的字符串在带内返回给插件，而不是 trap。插件里的 trap 会作为失败的工具调用报给模型 —— 不会拖垮 nanopi；加载失败的 `.wasm` 会被跳过并警告，不阻塞启动。

**失控插件。** 每次工具调用，guest 代码有约 30 秒的墙钟预算，由 wasmtime 的 epoch interruption 强制执行。超时即 trap，作为失败的工具调用报给模型，且插件仍然可用 —— 实例会被重建，一次坏调用不会让它在整个 session 里失效。没有这道闸，一个含死循环的插件会让 nanopi 永久卡死：guest 占着一个真实线程且没有让出点，<kbd>Esc</kbd> 够不到它里面。

这个预算**只作用于 guest 代码**。epoch interruption 是编译进 guest 的插桩，打断不了一个已经在跑的宿主函数 —— 插件阻塞在 `host-http-get` 或 `host-fs-read` 里时，兜底的是那两个函数各自的限制（10 秒请求超时；只接受常规文件加 1 MiB 上限，后者正是 FIFO 不会永久阻塞的原因），而不是 epoch deadline。所以单次调用的最坏情况是「预算 + 一次宿主调用」，不是只有预算。

**同名冲突。** 插件不能注册已存在的工具名。冲突会被报告并跳过，所以插件无法悄悄替换 `bash`。

命令更严格，两条规则确实不同。**工具**冲突是先到先得：已注册的留下，后来的被跳过。**命令**冲突则两边都拒绝 —— 如果两个插件都注册 `/deploy`，谁都拿不到，因为默默挑一个赢家意味着 `/deploy` 执行的是「碰巧先加载」的那个插件。命令名撞上 `/compact` 这类内置命令时同样跳过。每种情况都会打印点名到插件的警告，且不影响该插件的其他命令和任何工具。

插件在启动时加载，以及 `/new`、`/resume`、`/fork`、`/import` 时；从 v0.12.0 起 `/reload` 也会重新读取 `[[extensions]]`，热替换活跃的注册表。

**热重载。** `/reload` 先加载新的 `.wasm`，再注销旧的工具和命令，最后注册新的 —— 所以某个插件的文件如果已经加载不了，它当前正在跑的实例会被保留，`/reload` 会用红字点名说明，而不是让你既没有旧插件也没有新插件。它会汇报做了什么：重载了几个插件、带来多少工具和命令、哪些插件已不在配置里（已注销）、哪些加载失败。授权会从配置重新读取，所以撤销 `allow_network` 在 `/reload` 时即生效；加载失败的插件保留旧的授权行，因为那一行描述的是实际还在运行的东西。

重载落地时已经在飞行中的工具调用会被**拒绝，既不执行也不悄悄换人**：插件的旧实例会认出自己已被替换，返回一个 `error:` 字符串，点名重载是原因 —— 调用开始前检查一次，guest 返回之后再检查一次。真正起作用的是第二次检查：你绝不会被告知某次调用成功了，而它的结果其实来自已经被替换掉的代码。调用已经产生的副作用（写下的文件、发出的 HTTP 请求）依然成立，拒绝信息里会这么说。事件根本不会投递给被替换的实例。

宿主侧的插件状态刻意在重载中存活：插件的 host-store 文件（它们在磁盘上，重载不是恢复出厂设置），以及 `plugin_send` 的循环保护和已经花掉的每会话消息预算（否则 `/reload` 就等于退款，插件可以靠重载自己绕开自己的上限）。唯一的例外是插件对系统提示词的贡献：如果插件已从配置中消失，或失去了 `allow_context`，这份贡献会被丢弃 —— 留着它等于在提示词里放一段没有任何活着的东西能为之负责的文本。

## 版本

| 版本 | 状态 | 体积 | 说明 |
|---|---|---|---|
| **v0.19.0** | 当前 | 3.7 MB | 有依据的 worker 选模型：dispatch 结果（`supersedes`、停止来源、每日用量）写入 `stats.db` v3，`nanopi stats backfill-outcomes` 与 `/stats outcomes`；评分式 Auto（Thompson 抽样、5% 探索）、High Quality 与 Economy（取代 Fast），每次选择附理由；账号余额与用量限额进入 profile 编辑器、`/usage` 和路由；Claude prompt-cache 断点与 worker 缓存命中率；worker 报告精简、状态行思考滚动、面板对话视图、轮换提示；`/account` 设置面板（Settings / Models / Stats）、账号/模型全局启停与单模型 token 配额；`account add` 不再填模型、改为探测模型列表；选择器隐藏非 chat 模型 |
| v0.11.0 | 已发布 | ~1.6 MB | WASM 扩展，带门控的 `host-fs-read` / `host-http-get`，以及插件注册的 slash 命令；Pi 生命周期钩子（`before_agent_start`、`turn_start`、`turn_end`、`message_end`）；流式中途转向；可配置的工具执行模式 |
| v0.10.0 | 已发布 | 1.6 MB | 自定义 system prompt（`--system-prompt`、`SYSTEM.md`）；显式 `api_kind` 优先于 vendor 嗅探；`-p` 模式工具失败可读；发布产物 UPX 压缩 |
| v0.9.x | 已发布 | ~3.9 MB | 首次运行向导，`/settings` + `/keybindings`，8 个 vendor 分发，重试封装（0.9.2–0.9.3）；v0.9.1 修了 v0.9.0 的 tool-loop bug |
| v0.9.0 | 已发布 | ~4.0 MB | Skills（PI-parity），`--skill`/`--no-skills`，折叠 TUI 卡片，`UserPromptSubmit` hook |
| v0.8.x | 已发布 | ~3.9 MB | 完整 ratatui TUI、`/fork`、`--continue`/`--session`、hooks、JSONL 会话 |
| v0.5.0 | 已发布 | ~3.0 MB | 工具（read/write/edit/bash）、`-p` 模式、JSON 输出、hooks |
| v0.1.0 | 已发布 | 2.4 MB | 单文件 OpenAI 流式演示（保留为 `nanopi_v0_1` 二进制） |

体积都是发布的 musl 产物。从 v0.10.0 起，这个产物经过 UPX 压缩（`make`），所以 1.6 MB
无法和上面几行未压缩的数字直接对比 —— 同一次编译在压缩前是 4.4 MB。v0.11.0 那个数字
是近似值：它测自开发构建，而非已发布的 tag。

## 本地诊断（`--diagnostics`）

可选的本地性能与卡顿记录，用来排查回合变慢或界面卡死。**默认关闭**：除非显式开启，否则不写任何文件，所有埋点都是空操作。开启后默认级别是 `basic`；`detailed` 需要另外显式选择，只适合短时间的本地排障。

```bash
nanopi --diagnostics ~/.nanopi/diagnostics                 # 或 NANOPI_DIAGNOSTICS_DIR=…
nanopi --diagnostics ~/.nanopi/diagnostics --diagnostics-level detailed
nanopi --diagnostics-summary ~/.nanopi/diagnostics         # 输出 JSON 汇总，不需要模型
```

- **位置：** 每个进程在指定目录下建一个 `run-<id>/`（目录 `0700`，文件 `0600`，拒绝符号链接）。事件日志按 2 MiB x 3 轮转，保留最新 8 个已完成和 8 个中断的运行。不会上传到任何地方。
- **`basic`（默认）：** 只记录固定类别和数字：回合、模型请求、响应头、首字节、首个内容、重试等待、流空闲超时、工具调用/执行耗时、bash/read 的大小、steer 队列、TUI tick 间隔、重绘耗时、队列深度、事件循环卡顿（由独立线程检测）、内存占用。内置工具以外的工具记为 `external`。
- **`detailed`**（需显式开启：`--diagnostics-level detailed` 或 `NANOPI_DIAGNOSTICS_LEVEL=detailed`）额外记录几个短文本字段，每个最多 200 字符并做尽力而为的遮盖：真实工具名（包括 MCP/插件工具）、bash 命令前 80 字符（URL、Bearer/authorization 值、形似密钥的高熵串以及 `NAME=value` 的值会被遮盖）、模型、账号、模型服务错误文本、重试或自动续跑原因、路径类工具的文件名（`file` 字段去掉目录部分）以及会话 id。
- **两种级别都不会刻意采集：** 提示词、模型回复、工具输出、文件内容、凭据、环境变量的值或完整 URL。没有任何字段是有意从这些内容生成的，但在 `detailed` 级别下它们仍可能**附带出现**：命令前缀里可能包含路径、带引号或按位置传入的参数，或遮盖规则识别不了的密钥格式；模型服务错误或重试原因可能回显你的部分请求或其他用户数据。截断和遮盖只是尽力而为，**不能保证**去除密钥、路径、参数或用户数据。
- **汇总：** `--diagnostics-summary DIR` 按构建分组输出每类操作的次数、错误数和 p50/p95/最大耗时；如果运行用了 `detailed`，还会列出最常见的详细字段值。记录被丢弃或历史被轮转掉时会明确标出。每个运行的 `summary.json` 也包含同样的详细字段值计数，因此上面的提醒同时适用于事件日志**和**两种汇总。
- **分享之前：** `detailed` 运行产生的 `events*.jsonl`、`summary.json` 和 `--diagnostics-summary` 输出在交给别人之前请先检查并脱敏；排障结束后请关闭 `detailed`（或整个诊断功能）。

两个环境变量见 [docs/environment.md](docs/environment.md)。

## 路线图

不列特性清单。nanopi 是 Pi 的 Rust 轻量实现：目标是用一个小体积静态二进制承载
Pi 的核心能力，而不是把 Pi 做的每件事都对齐。一个特性值不值得进来，看它配不配
得上它增加的体积。

已知缺口：Linux aarch64 暂未加入 CI 矩阵 —— 需自行构建
`cargo build --release --target aarch64-unknown-linux-musl`（见上方）。

## Cargo 国内镜像

写入 `~/.cargo/config.toml`：

```toml
[source.crates-io]
replace-with = "rsproxy-sparse"

[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"

[target.x86_64-unknown-linux-musl]
linker = "musl-gcc"
```

## 设计笔记

- **musl + LTO + panic=abort + strip** → 小巧的静态产物；rustls 避开了 OpenSSL 依赖
- **手写 SSE 解析器** —— 不引入 `reqwest-eventsource`，依赖树更干净
- **JSONL 而非 JSON** —— append-only 文件在写入过程中崩溃也能存活
- **Provider 抽象** 在 v0.6 落地：原生 Anthropic + 任意 OpenAI 兼容端点

设计与实现笔记见 [`docs/v0.5-research.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/v0.5-research.md) 与 [`docs/PLAN.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/PLAN.md)；[`docs/claims-and-races.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/claims-and-races.md) 规定 nanopi 可以就自己的行为声称什么，以及支撑这些规则的竞态表；[`docs/plugin-capabilities.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/plugin-capabilities.md) 规定插件的出站能力面，以及让沙箱依然值得的逐工具授权模型。

## 致谢

- [Pi](https://github.com/earendil-works/pi) —— nanopi 移植自这份 TypeScript agent
- [Claude Code](https://github.com/anthropics/claude-code) —— hook 协议、`-p` 模式、skills 规范
- [ratatui](https://github.com/ratatui-org/ratatui) 与 [crossterm](https://github.com/crossterm-rs/crossterm) —— TUI 底层

## 许可协议

[MIT](LICENSE) © Chris Zhang
