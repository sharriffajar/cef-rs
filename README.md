# cef-rs-renderer

Deterministic, AI-first headless video renderer for Three.js, WebGL2, and Remotion scenes built in Rust on top of Chromium Embedded Framework (CEF) Off-Screen Rendering (OSR).

## Architecture Overview

`cef-rs-renderer` separates orchestration, browser rendering, and video encoding into **3 independent entities** with clean process and license boundaries:

- **`cef-rs-renderer`** (`crates/cli`, `crates/mcp`, `crates/runtime`, `crates/encoder`, `crates/core`): Pure-Rust CLI, `doctor`, bounded round-robin `FrameDispatcher`, `memfd` shared-memory ring buffer manager, and `stdio` Model Context Protocol (MCP) server (**zero `libcef` or `libav*` linkage**).
- **`cef-rs-worker`** (`crates/cef-worker`): Single shared multi-tab CEF OSR process (`--tabs N`) executing `cef::execute_process` on entry, deterministic host-driven frame stepping (`external_begin_frame_enabled = 1`), and zero-disk `OnPaint` BGRA writes directly into parent-owned `memfd` slots.
- **External `ffmpeg`**: Single central external subprocess receiving in-order BGRA frames over `stdin` and muxing optional audio in one pass (no disk chunking or concat).

## Scope

- **Phase 1 (Default — CPU-Only via ANGLE SwiftShader):** Linux `x86_64` headless (`Ubuntu 24.04 LTS`, zero X11/Xvfb required). Supports vanilla Three.js / WebGL2 scenes via `window.__RENDER_BRIDGE__` and Remotion compositions via `js-bridge/remotion-adapter.js` (`delayRender`/`continueRender` handle draining).
- **Phase 2 (GPU-Ready Architecture):** Hardware WebGL backends (`gpu-vulkan`, `gpu-egl`, `gpu-d3d11`, `gpu-metal`) with automatic NVENC fallback to `libx264` in `ffmpeg_pipe`.

## Quick Start (Download from GitHub Releases)

```bash
# 1. Install runtime libraries + system FFmpeg (Ubuntu 24.04 LTS)
sudo apt-get update && sudo apt-get install -y \
  libnss3 libnspr4 libdbus-1-3 libatk1.0-0 libatk-bridge2.0-0 libcups2 \
  libdrm2 libgbm1 libasound2t64 libxkbcommon0 libx11-6 libx11-xcb1 \
  libxcb1 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 \
  libpango-1.0-0 libcairo2 fontconfig fonts-liberation ffmpeg

# 2. Extract the GitHub Release archive
tar -xzf cef-rs-renderer-linux-x86_64.tar.gz
cd cef-rs-renderer

# 3. Download non-proprietary CEF binaries (once)
chmod +x scripts/download-cef.sh
./scripts/download-cef.sh .cef/linux64
export CEF_PATH="$(pwd)/.cef/linux64"

# 4. Verify environment
./cef-rs-renderer doctor --cef-dir "$CEF_PATH" --json
```

*(On Ubuntu 22.04 LTS, replace `libasound2t64` with `libasound2`.)*

## Build from Source

```bash
# 1. Test & build pure-Rust orchestrator
cargo test --release
cargo build --release

# 2. Download CEF & build cef-rs-worker
chmod +x scripts/download-cef.sh
./scripts/download-cef.sh .cef/linux64
export CEF_PATH="$(pwd)/.cef/linux64"
cargo build --release -p cef-rs-worker
cargo test --release -p cef-rs-worker

# 3. Verify environment
./target/release/cef-rs-renderer doctor --cef-dir "$CEF_PATH" --json
```

## Robustness Testing (Colab / Kaggle)

Heavy build and robustness testing is intended for hosted notebooks rather than small VPS disks. Open `notebooks/robustness_colab.ipynb` in Colab or Kaggle; it installs dependencies, downloads CEF, builds release binaries, and runs `scripts/robustness-suite.py` (preview determinism, multi-worker MP4 matrices, 1080p, Remotion fixture, audio mux, SSRF/loopback/JS/timeout failures, and MCP cancellation cleanup). Reports are written as `robustness-report.json` and `robustness-report.md` under the notebook work directory.

## Container, Proxy, and Disk Notes

- **CEF download behind an HTTPS proxy / custom CA:** `scripts/download-cef.sh` first tries `export-cef-dir`, then falls back to `curl` using the system CA bundle and standard `HTTPS_PROXY`/`SSL_CERT_FILE` settings. The fallback downloads the pinned CEF `158.0.7` minimal archive, verifies its SHA-1, extracts it, writes `archive.json`, and validates `include/cef_api_versions.h` before use. Override both `CEF_ARCHIVE_URL` and `CEF_ARCHIVE_SHA1` together when using an internal mirror.
- **Disk usage:** the unstripped `libcef.so` from the minimal CEF archive is about **1.4 GB**; `.cef/linux64` plus the copy `cef-dll-sys` places under `target/` can require **4–5 GB free** during a source build. `scripts/download-cef.sh` runs `strip --strip-unneeded` on `libcef.so` by default (reduces it to roughly 270 MB here); set `CEF_SKIP_STRIP=1` only for debugging. GitHub Release archives do not bundle CEF, so end users download it once at install time.
- **D-Bus stderr noise in containers:** Chromium may emit `ERROR:dbus/...` lines when no D-Bus daemon is present. `cef-rs-renderer` filters those known D-Bus lines from worker stderr while forwarding all other worker diagnostics; stdout progress JSON remains clean.

## Usage Examples

```bash
# Deterministic PNG preview (offline WebGL2 cube)
./cef-rs-renderer render-frame \
  --allow-file-root "$(pwd)/js-bridge" \
  --url "file://$(pwd)/js-bridge/test-scene.html" \
  --frame 0 --frame 15 --frame 30 \
  --width 640 --height 360 --fps 30 \
  --output /tmp/preview.png \
  --cef-dir "$CEF_PATH" \
  --overwrite --json

# Multi-tab 1080p MP4 render
./cef-rs-renderer render \
  --allow-file-root "$(pwd)/js-bridge" \
  --url "file://$(pwd)/js-bridge/test-scene.html" \
  --width 1920 --height 1080 --fps 30 --total-frames 120 \
  --workers 4 --output /tmp/output.mp4 \
  --cef-dir "$CEF_PATH" \
  --progress-format json --overwrite --json

# Run the MCP Server (stdio)
./cef-rs-renderer mcp \
  --allow-file-root "$(pwd)/js-bridge" \
  --allowed-dir /tmp \
  --cef-dir "$CEF_PATH" \
  --max-concurrent-jobs 1
```

Exposed MCP tools: `doctor`, `render_frame`, `start_render_job`, `get_render_status`, `cancel_render_job`, `list_render_jobs`.

## Security & Deployment Notes

- **Origin allowlist:** HTTP(S) origins are denied by default, including loopback (`127.0.0.1`, `localhost`, `::1`). Pass `--allow-origin <origin>` for each scene origin, for example `--allow-origin http://127.0.0.1:3000`. Cloud metadata and link-local hosts are always denied even if listed. `file://` scenes require `--allow-file-root <directory>`. URL checks run before navigation and on resource requests, but DNS answers are not pinned; render untrusted scenes only in a network-isolated container.
- **MCP output confinement:** always pass `--allowed-dir <directory>` when launching `cef-rs-renderer mcp`. Without it, output and audio paths anywhere writable by the server user are accepted.
- **CEF sandbox:** `cef-rs-worker` runs Chromium with `no_sandbox = 1` because headless OSR containers typically lack the required sandbox namespaces. Treat scenes as trusted content and run the renderer as a dedicated unprivileged user/container when processing untrusted input.
- **E2E verification:** `scripts/ci-smoke.sh <renderer-bin> <cef-dir> <scene-dir>` checks repeated preview hashes, decodes two multi-worker MP4 renders, asserts the decoded frame count, and verifies non-blank pixels. CI runs it for every push.
- **Container stderr filtering:** expected Chromium D-Bus errors (`ERROR:dbus/...`) are dropped from worker stderr; all other worker diagnostics are forwarded unchanged, and progress JSON on the dedicated IPC pipe is never affected.

## Deterministic Exit Codes

| Exit Code | Meaning | Mapped `ErrorCode` Variants |
| :--- | :--- | :--- |
| `0` | Success | — |
| `1` | Unhandled internal or I/O error | `INTERNAL_ERROR` |
| `10` | Environment, CEF, or FFmpeg not ready | `CEF_NOT_FOUND`, `FFMPEG_NOT_FOUND`, `MISSING_SHARED_LIBS` |
| `11` | Page load, JS/WebGL error, or frame timeout | `PAGE_LOAD_FAILED`, `BRIDGE_NOT_READY`, `JS_RUNTIME_ERROR`, `FRAME_TIMEOUT` |
| `12` | FFmpeg encode failure | `ENCODER_FAILED` |
| `13` | Invalid arguments, security policy, or capacity error | `INVALID_ARGUMENTS`, `SECURITY_POLICY_DENIED`, `JOB_CAPACITY_EXCEEDED`, `JOB_NOT_FOUND` |
| `14` | Job cancelled | `JOB_CANCELLED` |

## License & Third-Party Notices

The `cef-rs-renderer` Rust and JavaScript source code in this repository is licensed under the **MIT License** (see [`LICENSE`](./LICENSE)).

- **FFmpeg** is invoked strictly as an external subprocess and is never statically or dynamically linked into any binary in this repository.
- **CEF Binaries** are downloaded separately via `scripts/download-cef.sh` using standard non-proprietary CEF builds (BSD-3-Clause) and are never bundled into GitHub Release archives.
