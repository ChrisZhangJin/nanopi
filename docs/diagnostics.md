# 本机诊断

nanopi 默认不写诊断文件，也不会上传运行数据。需要定位卡顿或比较优化前后的性能时，可在本机显式开启：

```bash
nanopi --diagnostics ~/.nanopi/diagnostics
```

也可以设置 `NANOPI_DIAGNOSTICS_DIR`。每次进程写入独立的 `run-*` 目录；事件为版本化 JSONL，最多保留三个各 2 MiB 的轮转文件，写入队列有界，磁盘慢或队列满不会阻塞模型、工具或 TUI。目录和文件使用 owner-only 权限。

诊断只包含固定的操作类别、provider/tool 分类、耗时、字节数、队列深度、RSS 和心跳状态。不会写入 API key、提示词、模型输出、工具参数、URL、路径或原始错误文本。初始化失败会关闭诊断并继续执行主操作。

离线汇总不需要模型配置：

```bash
nanopi --diagnostics-summary ~/.nanopi/diagnostics > diagnostics-summary.json
```

汇总按构建标识、源码指纹、操作和分类分组，输出样本数、平均值、p50/p95、最大耗时、错误/取消/未完成数量、工具字节量、峰值 RSS、UI 停顿和丢弃数。详细日志轮转、损坏或历史不完整时，会在 `detail_history_incomplete`、`input_limited` 或 `parse_errors` 中明确标注；`incomplete` 表示不能把整个运行当作完整样本。

诊断运行最多自动保留八个已结束 run；活跃 run 不会被清理。异常终止留下 `active` 标记，下一次启动会把它作为未完成运行处理。
