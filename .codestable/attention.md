---
workflow_mode: standard
baseline_mode: "off"
standards:
  required_files: []
  forbidden_paths: []
  required_terms: []
  forbidden_terms: []
  required_commands: {}
  path_rules: {}
---

# Attention

2026-12-06 用户确认按 Standard 接入。原有 `.planning/`、`docs/` 与 compound 保留原位。

- 所有答复使用简体中文；代码导航优先 Astrolabe。当前工具集无 initial_instructions，且未安装 rust-analyzer，使用索引与项目工具回退。
- 工作区已有未提交修改，必须保留；未经用户授权不提交。
- 可用 Rust 工具链：`PATH=/tmp/nanopi-toolchain/bin:$PATH CARGO_HOME=/tmp/nanopi-cargo`。
- 测试显式传 `-- --test-threads=1`；若并行执行，环境变量相关测试会冲突。
- 诊断默认关闭、只写本机、有容量上限；不得记录凭证、提示词、回复、工具参数或文件内容。
