# GuardianCopy

GuardianCopy (卫士拷贝) copies camera cards to several disks at once on a Mac, checks every copy, and tells you whether the card may be formatted. Written in Rust with a Slint interface in Chinese.

Download: <https://jiewent1-cmyk.github.io/GuardianCopy/>

## What it does

**Copying**

- Reads the card once and writes to all targets at the same time.
- Reads every copy back from the disk, bypassing the memory cache, and compares BLAKE3 hashes. A file only gets its final name after it matched.
- Never overwrites: a different file with the same name is kept, and the new one gets a number.
- Waits when a disk or the card is unplugged and goes on when it is back. A different card in the same slot is refused. The last files on a disk that was away are read again.
- Looks for every copy once more at the end, and never follows links on a target.
- Refuses to start when a target is too small, and keeps the Mac awake during a task.
- Takes several cards in a queue: click another card while one is being copied.

**The answer after each card**

- Green, *may be formatted*: the whole card is verified on at least two different physical disks. A disk image counts as the disk its file is on, all network shares together count as one, and what cannot be told does not count.
- Yellow: there is only one backup, or only a folder of the card was copied.
- Red: something failed, could not be read, or changed during the copy.

**Arranging**

- Folder templates such as `{日期}/{项目}/{相机}_{卡号}`. The camera is read from the photos and cards are numbered automatically.
- Renaming of photos. RAW, JPEG and sidecar files of one shot keep the same name. Videos are never renamed.
- Presets for rules and targets.

**Checking later**

- Every target gets a folder `GuardianCopy 报告` with a PDF, a text file and a JSON list of all hashes.
- *复查备份* reads an old backup again and finds damaged and missing files. It is only green when every file in the folder is on a list.
- Optional [ASC MHL](https://github.com/ascmitc/mhl) with XXH128, for film workflows.

## Requirements

macOS 11 or later. Built and tested on Apple silicon only. The code uses macOS system calls, so it does not build for Windows or Linux.

## Building

```bash
xcode-select --install
cargo test --release
cargo run --release
./scripts/build-mac-dmg.sh
```

The script needs `cargo install cargo-bundle` and writes to `dist/`.

`cargo test --release -- --ignored` runs the slow tests, which mount disk images and unplug them in the middle of a copy. They need about 2 GB of free space. `GUARDIANCOPY_TEST_FS=HFS+` uses another file system than exFAT.

`cargo run --release --features devtools -- --source DIR --target DIR --start` drives the window from the command line. Set `GUARDIANCOPY_HISTORY` to a file elsewhere to keep such runs out of your own history.

## Source layout

```text
src/main.rs             window, queue, settings
src/session.rs          one task: copying, waiting for drives, conclusion, re-checking
src/core/
  source.rs             scanning a card and comparing file lists
  pipeline.rs           one reader, one writer and verifier per target
  placement.rs          free names, temporary files, final rename
  safe_path.rs          links, pipes and oversized lists on foreign drives
  resilient.rs          retries, telling a bad file from an unplugged drive
  volumes.rs            volumes, physical disks, free space
  layout.rs, camera.rs  folder and file name templates
  verdict.rs            may the card be formatted?
  manifest.rs           hash lists on the targets
  report.rs, pdf.rs     reports
  mhl.rs                ASC MHL
  history.rs, settings.rs
ui/                     Slint interface
```

History and settings are kept in `~/Library/Application Support/GuardianCopy/`.
