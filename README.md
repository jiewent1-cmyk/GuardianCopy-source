# GuardianCopy

GuardianCopy is an industrial-grade secure memory card copy tool (Rust + Slint) focused on:

- **Absolute data integrity** (Write-Verify closed loop)
- **High-throughput concurrent transfer**
- **Strong robustness under unstable hardware conditions**

---

## 1. Technical Advantages

- **End-to-end integrity loop**: read hash -> write -> read-back hash verification, preventing silent corruption after write.
- **High-speed hashing**: uses `BLAKE3`, which is parallel-friendly and significantly faster than legacy hash algorithms.
- **Concurrent pipeline architecture**: Reader/Writer decoupling reduces I/O stalls and improves device utilization.
- **Resilience and fault tolerance**: retries failed jobs, skips damaged files without stopping the full batch, and exports auditable reports.
- **Independent per-target verification**: in one-to-many backup, each destination is processed and verified independently.
- **Native GUI + live dashboard**: real-time speed, ETA, hash status, error count, and CLI-style progress view.
- **Safe cancellation**: supports graceful interruption during execution to avoid inconsistent task state.

---

## 2. Implemented Features

- Write-Verify workflow (BLAKE3)
- Multi-thread producer-consumer pipeline
- Retry + failed-file skip mechanism (default: 3 retries)
- One-to-many parallel copy (independent target verification)
- Basic metadata sync (access time / modified time)
- Real-time GUI dashboard (speed, ETA, hash status, error count)
- CLI-style live progress bar display
- Cancel button (safe cancellation)
- Automatic audit report export (Markdown/TXT)

---

## 3. Project Structure

```text
src/
  main.rs                 # GUI event binding, task orchestration, live status updates
  core/
    stream_engine.rs      # Chunked read + incremental BLAKE3 hashing
    pipeline.rs           # Producer-consumer pipeline (cancelable)
    resilient.rs          # Retry/skip/parallel target execution strategy
    metadata.rs           # Basic file metadata sync (atime/mtime)
    report.rs             # Audit report generator (.md / .txt)
ui/
  main_window.slint       # Advanced GUI layout + dashboard
scripts/
  build-mac-dmg.sh        # macOS .app/.dmg packaging script (with hdiutil fallback)
```

---

## 4. Environment Setup

## 4.1 macOS (Recommended for development)

### Step 1: Install Rust toolchain

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
rustc --version
cargo --version
```

### Step 2: Install system build tools

```bash
xcode-select --install
```

### Step 3: Clone and prepare project

```bash
git clone <your-repo-url>
cd GuardianCopy
cargo check
```

### Step 4: Run GUI app

```bash
cargo run
```

---

## 4.2 Windows (Run and development)

### Step 1: Install Rust

- Install [Rustup](https://rustup.rs/)
- Use **MSVC toolchain** (default)

### Step 2: Install C++ build environment

- Install Visual Studio Build Tools with C++ workload

### Step 3: Clone and run

```powershell
git clone <your-repo-url>
cd GuardianCopy
cargo check
cargo run
```

---

## 5. GUI Usage

1. Select a **source path** (directory)
2. Add one or multiple **destination paths**
3. Click **Start Copy**
4. Monitor the live dashboard:
   - Status / speed / ETA
   - Hash match and failure counters
   - CLI-style progress line
5. Click **Cancel Copy** to stop safely

---

## 6. Audit Report Output

After each task, reports are automatically generated at:

`<source-directory>/.guardiancopy-reports/`

Generated files:

- `audit_report_<timestamp>.md`
- `audit_report_<timestamp>.txt`

Reports include task summary, per-target outcomes, failure reasons, elapsed time, and throughput.

---

## 7. Verification and Quality Checks

```bash
cargo check
cargo test
```

---

## 8. macOS Packaging (DMG)

Built-in script:

```bash
./scripts/build-mac-dmg.sh
```

Outputs:

- `.app`: `target/release/bundle/osx/GuardianCopy.app`
- `.dmg`: `dist/GuardianCopy-mac.dmg`

Notes:

- If `create-dmg` is installed, the script generates a styled installer disk.
- Otherwise, it automatically falls back to `hdiutil` to generate a standard DMG.

---

## 9. Tech Stack

- Core language: Rust
- GUI: Slint
- Hashing: BLAKE3
- Metadata handling: filetime
- Concurrency model: multi-thread + bounded-channel producer-consumer pipeline

