# GuardianCopy（卫士拷贝）

工业级内存卡安全拷贝工具原型，核心目标是高完整性、高鲁棒性和高性能。

## 环境要求

- Rust stable（建议使用较新版本）
- macOS / Linux / Windows

## 快速运行

```bash
cargo run
```

启动后：

1. 选择源路径（目录）
2. 添加一个或多个目标路径
3. 点击“开始拷贝”

## 当前能力

- 写入后校验（Write-Verify，BLAKE3）
- 多线程生产者-消费者流水线
- 重试与失败跳过
- 一源多目标并行写入（目标独立校验）
- 基础元数据同步（访问/修改时间）
- 实时状态看板（速度、ETA、哈希状态、错误计数）
- 自动导出审计报告（Markdown/TXT）

## 报告输出

任务完成后会在源目录下生成：

`<源目录>/.guardiancopy-reports/`

其中包含：

- `audit_report_<timestamp>.md`
- `audit_report_<timestamp>.txt`
