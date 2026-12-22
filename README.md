# instalive (Rust CLI)

Rust implementation of `instalive.py` for downloading and recovering Instagram Live MPEG-DASH streams, designed for Windows and Linux CLI usage.

## Features

- Full feature and CLI parity with `instalive.py` (`all`, `live`, `video`, `audio`, `merge`, `check`, `manual`, `info`, `import`, plus legacy `--action import:PATH`).
- Pure-Rust TLS (`rustls`), so no OpenSSL DLLs/shared libraries are required.
- Crash-safe `download-state.json` compatible with `instalive.py` (supports resuming downloads across Python and Rust versions).
- Windows-friendly atomic file replacement with retry handling for transient antivirus/indexer locks.
- Multi-threaded bounded downloading, `FBPredictedMedia` Number backfill with `$Time$` fallback, live edge monitoring, continuity checks, and `ffmpeg`/`ffprobe` merge & validation.

## Prebuilt Binaries (GitHub Actions)

GitHub Actions automatically builds binaries for:

| Platform | Rust Target | Artifact |
| --- | --- | --- |
| Windows x86-64 | `x86_64-pc-windows-msvc` | `instalive-windows-x86_64.zip` |
| Linux x86-64 | `x86_64-unknown-linux-gnu` | `instalive-linux-x86_64.tar.gz` |
| Linux ARMv8 / ARM64 (e.g. Oracle ARM) | `aarch64-unknown-linux-gnu` | `instalive-linux-armv8.tar.gz` |
| Linux x86 (32-bit) | `i686-unknown-linux-gnu` | `instalive-linux-x86.tar.gz` |

- Download artifacts from any **Actions** run, or from **Releases** when a `v*` tag is pushed.
- You can also trigger a manual build for a single platform or all platforms via **Actions -> Build & Release -> Run workflow**.

## Prerequisites

- `ffmpeg` and `ffprobe` available in `PATH` (for `--action merge` and `--action all`).

## Build from Source

```bash
# Native build (Windows / Linux)
cargo build --release

# Cross-compile for Linux ARMv8 (on Ubuntu/Debian)
rustup target add aarch64-unknown-linux-gnu
sudo apt-get install -y gcc-aarch64-linux-gnu
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
cargo build --release --target aarch64-unknown-linux-gnu

# Cross-compile for Linux x86 32-bit (on Ubuntu/Debian)
rustup target add i686-unknown-linux-gnu
sudo apt-get install -y gcc-multilib
CARGO_TARGET_I686_UNKNOWN_LINUX_GNU_LINKER=gcc \
cargo build --release --target i686-unknown-linux-gnu
```

## Usage Examples

```powershell
# Inspect MPD info and available formats
.\instalive.exe "<MPD_URL>" --action info
.\instalive.exe "<MPD_URL>" --list-formats

# Full download (live monitor if dynamic -> history backfill -> check -> merge)
.\instalive.exe "<MPD_URL>"

# Specify quality, threads, output directory, and cleanup fragments after verified merge
.\instalive.exe "<MPD_URL>" -q 720p -t 8 -d downloads --cleanup

# Resume or merge an existing job directory offline
.\instalive.exe "<MPD_URL>" -a check -d downloads\261222_120000_live --exact-dir --offline
.\instalive.exe "<MPD_URL>" -a merge -d downloads\261222_120000_live --exact-dir --offline
```
