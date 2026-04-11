# GuardianCopy 技术方案 (Plan)

## 1. 架构设计
- **Core Engine:** 独立于 UI 的计算引擎，使用 Rust 的 `std::sync::mpsc` 或 `crossbeam-channel` 进行线程间通信。
- **Pipeline 模型:**
  - `Reader`: 将文件分块（Block Size: 8MB-16MB）读入 Buffer。
  - `Hasher/Writer`: 在写入目标盘的同时计算 BLAKE3 哈希。
  - `Verifier`: 写入完成后，触发独立的读取任务进行二次哈希对比。

## 2. 关键库选型
- **GUI:** `slint` (高性能原生 UI 框架)。
- **Hashing:** `blake3` (官方库，支持 SIMD)。
- **File I/O:** `tokio` (处理异步任务) 或 `std::fs` (配合线程池)。
- **Progress:** `indicatif` (控制台进度逻辑，供 UI 调研)。
- **Metadata:** `filetime` (跨平台时间戳操作)。

## 3. 数据流设计

- **Buffer Pool:** 维护一个有界的内存池，防止大文件拷贝时内存溢出。
- **State Store:** 使用 SQLite 或简单的 JSON 文件记录已完成的 File-Hash 映射，用于断点续传。

## 4. 性能优化
- 利用 `O_DIRECT` (Linux) 或 `FILE_FLAG_NO_BUFFERING` (Windows) 绕过操作系统缓存，实现真实的磁盘性能测试和回读。
