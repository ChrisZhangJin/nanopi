---
doc_type: explore
type: spike
date: 2026-12-07
slug: binary-size
topic: 上游和 fork 是否仍能达到约 4 MB 的程序体积
scope: x86-64 默认功能的 GNU/musl 发布文件与同工具链构建
keywords: [binary-size, release, upx, musl, gnu]
status: active
confidence: high
---

## 问题与范围

用户提供 `https://github.com/aerostone/nanopi.git` 并授权提交，同时询问上游是否也已无法达到过去约 4 MB 的水平。本次核查发布文件大小、UPX 压缩口径，以及同一工具链下上游与 fork 的差额；不修改运行时代码，不进行体积优化。

## 速答

上游官方 v0.17.3 的 x86-64 musl 文件未压缩时为 6.37 MB，已经超过历史约 4 MB；发布文件经过 UPX 后只有 2.28 MB。fork 当前 GNU 文件未经 UPX 为 7.18 MB，使用同一打包参数后为 2.41 MB。不能把 fork 未压缩的 GNU 文件与上游压缩后的 musl 发布文件直接比较。

同一 Rust 工具链、GNU 目标及 release 配置下，上游当前 main 与 fork 的未压缩差额为 501,584 字节（7.52%）；UPX 后差额为 119,212 字节（5.21%）。

## 关键证据

1. `README.md:40` 仍标注约 4 MB 静态文件、1.6 MB UPX 下载，是历史口径；`README.md:988` 也说明历史版本表混有压缩与未压缩数据。
2. `.github/workflows/release.yml:268` 对启用打包的目标执行 `upx --best --lzma`；失败允许上传未压缩文件，不能仅从文件名推断是否压缩。
3. `Cargo.toml:155` 的 release 配置已经启用 `opt-level = "z"`、LTO、单 codegen unit、`panic = "abort"` 和 strip。本次对比没有开启 WASM，也没有关闭现有功能。
4. GitHub 的 [最新发布 API](https://api.github.com/repos/ChrisZhangJin/nanopi/releases/latest) 在本次查询返回 [v0.17.3](https://github.com/ChrisZhangJin/nanopi/releases/tag/v0.17.3)，发布时间为 2026-11-30。GNU/musl 两个官方文件均完整下载，核对 API 提供的 SHA-256 后使用 UPX 列表和解压测量。
5. [上游 main API](https://api.github.com/repos/ChrisZhangJin/nanopi/commits/main) 本次返回 `2160237`。将本地该提交的归档放到临时目录，按锁文件、同一 rustc、GNU 目标构建，对比 fork 代码提交 `4846f9c` 的现有发布包。

## 细节展开

所有 MB 均指十进制 1,000,000 字节，表格保留精确字节；默认功能、不含 WASM。

| 来源 | 目标 | 未压缩字节 | UPX 后字节 |
| --- | --- | ---: | ---: |
| 官方 v0.17.3 发布文件 | x86-64 GNU | 6,243,424 | 2,211,872 |
| 官方 v0.17.3 发布文件 | x86-64 musl | 6,370,888 | 2,277,248 |
| 上游 main `2160237`，本机重建 | x86-64 GNU | 6,673,704 | 2,287,772 |
| fork `4846f9c`，本机重建 | x86-64 GNU | 7,175,288 | 2,406,984 |

本机可比构建使用 `rustc 1.91.1 (ed61e7d7e 2025-11-07)`，执行：

```sh
cargo build --locked --offline --release --target x86_64-unknown-linux-gnu
upx --best --lzma path/to/copied-binary
upx --test path/to/copied-binary
upx --list path/to/official-release
upx --decompress -o path/to/unpacked-copy path/to/official-release
```

本机重打包使用 UPX 5.3.1，其下载归档按 GitHub API 的 SHA-256 验证；官方发布使用的 UPX 版本未另行归因。上游 main 的临时归档没有 Git 元数据，构建版本标签为 unknown；该差异不足以解释约 0.50 MB 的 fork 增量，但本次不尝试按模块分摊这部分增量。

构建产物分别保存在 `dist/nanopi-v0.17.3-linux-x86_64-gnu` 和 `dist/nanopi-v0.17.3-linux-x86_64-gnu-upx`。压缩版保留代码版本 `4846f9c`，原未压缩包没有被替换。测量及 SHA-256 记录在被忽略的 `dist/size-comparison.json` 与对应 `.sha256` 文件中。

压缩版通过 `upx --test`、`--version`、`tests/hang_pty.py` 和 `tests/markdown_pty.py`。测试覆盖队列满时输入响应、流式恢复、Esc/SIGTERM、工具输出有界，以及 Markdown 流式显示、窗口缩放、会话恢复和本地预览。临时证据日志为 `/tmp/nanopi-upx-release-hang.log` 与 `/tmp/nanopi-upx-release-markdown.log`。上游对比完成后已重新构建本仓的 GNU target，避免临时上游构建留在常用 target 路径。

## 未决问题

- 本机缺少 musl C 编译器与 Rust musl target，没有重建 fork 的静态 musl 文件，不能把 GNU 测量结果称为静态产物。
- 官方 v0.17.3 与当前 main 并非同一提交，且发布工具链不同；两者体积差不能全部归因于功能代码。
- UPX 缩小磁盘上的可执行文件，不表示运行时内存也按同一比例下降。本次未进行可比的启动时间或内存基准测试。
- HTTPS 推送首次返回 403，已有 SSH 默认密钥返回 publickey 拒绝；远程已配置为用户提供的 fork，完成远程提交还需要有效的仓库写入认证。

## 后续建议

后续报告体积时同时标明目标、功能开关、精确字节数及是否经过 UPX，避免继续使用无条件的约 4 MB 描述。

## 相关文档

- `docs/fork-workflow.md`：fork 远程与构建流程。
- `dist/size-comparison.json`：本次测量结果、源码提交和产物摘要（本机构建文件，不提交 Git）。
