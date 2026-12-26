<p align="left">
  <img src="assets/icon.svg" alt="cef-rs icon" width="96" />
</p>

# cef-rs-renderer

Deterministic, AI-first headless video renderer for Three.js, WebGL2, and Remotion scenes built in Rust on top of Chromium Embedded Framework (CEF) Off-Screen Rendering (OSR).

## Showreel: *Dari Kode Jadi Gerak*

[![Dari Kode Jadi Gerak — cef-rs v0.2.1 showreel poster](assets/showreel-poster.png)](https://github.com/sharriffajar/cef-rs/releases/download/v0.2.1/dari-kode-jadi-gerak-1080p.mp4)

*Dari Kode Jadi Gerak* ("From Code to Motion") is the official `cef-rs` showreel: a **100% self-contained single-file HTML + WebGL2** scene ([`examples/dari-kode-jadi-gerak.html`](examples/dari-kode-jadi-gerak.html)) with **zero external libraries**, a **4-pass FBO bloom** chain, **1,600 GPU assembly particles**, and **synchronized DOM typography**, rendered at **1920×1080 @ 30 fps (450 frames / 15.0 s)**.

[▶ Watch / download the 1080p MP4 — `v0.2.1` release asset](https://github.com/sharriffajar/cef-rs/releases/download/v0.2.1/dari-kode-jadi-gerak-1080p.mp4)

From the repository root (with a CEF runtime installed per the setup guide below), reproduce the fastest official render:

```bash
mkdir -p out
./cef-rs-renderer render \
  --allow-file-root "$PWD/examples" \
  --url "file://$PWD/examples/dari-kode-jadi-gerak.html" \
  --width 1920 --height 1080 --fps 30 --total-frames 450 \
  --workers 1 --backend gpu-egl \
  --output out/dari-kode-jadi-gerak-1080p.mp4 \
  --progress-format none --overwrite --json
```

### Showreel Benchmark Table (1920×1080, 30 fps, 450 frames)

**Kaggle NVIDIA Tesla T4** — 4 vCPU, 2× Tesla T4, driver `580.178.04`, `v0.3.0` prebuilt; one verified run per configuration, **450/450 frames decoded by `ffprobe`**, wall time includes process startup/teardown:

| Configuration | Encoder | Wall time | Eff. FPS | ms/frame | Peak VRAM | Frames | Stale drops | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `gpu-egl w=2` (`v0.3.0`) | `h264_nvenc` | **76.59 s** | **5.88** | **170.2** | 158 MB | 450/450 | 1 | **+11.3% faster than `v0.2.1`'s 86.31 s; 64.6% faster than CPU (2.83× FPS)** |
| `gpu-egl w=1` (`v0.3.0`) | `h264_nvenc` | 77.10 s | 5.84 | 171.3 | 158 MB | 450/450 | 1 | +10.7% faster than `v0.2.1`'s 86.31 s |
| `gpu-vulkan w=1` (`v0.3.0`) | `h264_nvenc` | 83.83 s | 5.37 | 186.3 | 158 MB | 450/450 | 1 | 14.4% faster than `v0.2.1`'s 97.96 s |
| `gpu-vulkan w=2` (`v0.3.0`) | `h264_nvenc` | 93.79 s | 4.80 | 208.4 | 158 MB | 450/450 | 4 | GPU stall due to `ReadPixels`; slower than `gpu-egl w=2` |
| `gpu-egl w=1` (`v0.2.1` baseline) | `h264_nvenc` | 86.31 s | 5.21 | 191.8 | 158 MB | 450/450 | 1 | Previous fastest |
| `cpu-swiftshader w=1` (`v0.2.1` baseline) | `libx264` | 216.53 s | 2.08 | 481.2 | 0 MB | 450/450 | 4 | CPU baseline |

**Windows 11 consumer laptop** — AMD Ryzen 3 7320U, Radeon 610M iGPU, 8 GB RAM, `gpu-d3d11` + `h264_amf`:

| Configuration | Wall time | Eff. FPS | ms/frame | Frames | Notes |
|---|---:|---:|---:|---:|---|
| `gpu-d3d11` (`h264_amf`) — verified Windows 11 run | 94.5 s | 4.76 | 210 | 450/450 | verified |

**Windows Radeon 610M `v0.3.0` speedup (720p, 60 frames):** on the same AMD Ryzen 3 7320U / Radeon 610M laptop, the `v0.3.0` showreel rendered in **6.92 s** versus **16.88 s** in `v0.2.1` (**~2.4× faster**); the zero-delay AMD + CEF 156–159 guard skips the shared-texture OSR probe under `--capture-mode auto`.

Poster frame 345 (`Frame presisi. Gerak hidup.`) was rendered via `render-frame` (`gpu-egl`, 1920×1080); 2/2 runs produced the identical PNG SHA-256 (`c084a584…`). The lightweight preview committed at `assets/showreel-poster.png` is an optimized 1280×720 PNG (496,714 bytes).

## Architecture Overview

`cef-rs-renderer` separates orchestration, browser rendering, and video encoding into **3 independent entities** with clean process and license boundaries:

- **`cef-rs-renderer`** (`crates/cli`, `crates/mcp`, `crates/runtime`, `crates/encoder`, `crates/core`): Pure-Rust CLI, `doctor`, bounded round-robin `FrameDispatcher`, `memfd` shared-memory ring buffer manager, and `stdio` Model Context Protocol (MCP) server (**zero `libcef` or `libav*` linkage**).
- **`cef-rs-worker`** (`crates/cef-worker`): Single shared multi-tab CEF OSR process (`--tabs N`) executing `cef::execute_process` on entry, deterministic host-driven frame stepping (`external_begin_frame_enabled = 1`), and zero-disk `OnPaint` BGRA writes directly into parent-owned `memfd` slots.
- **External `ffmpeg`**: Single central external subprocess receiving in-order BGRA frames over `stdin`. It encodes with an active-probed hardware H.264 encoder when available (`h264_nvenc`, `h264_vaapi`, `h264_amf`, `h264_qsv`, `h264_videotoolbox`), falls back safely to `libx264`, and optionally muxes AAC audio in one pass (no disk chunking or concat).

## Scope

- **CPU default (ANGLE SwiftShader):** deterministic headless rendering on Linux `x86_64`, Linux `ARM64`, Windows `x86_64`, and macOS Apple Silicon (`arm64`). Supports vanilla Three.js / WebGL2 scenes via `window.__RENDER_BRIDGE__` and Remotion compositions via `js-bridge/remotion-adapter.js` (`delayRender`/`continueRender` handle draining).
- **GPU-ready architecture:** Hardware WebGL backends (`gpu-vulkan`, `gpu-egl`, `gpu-d3d11`, `gpu-metal`) with multi-vendor hardware H.264 auto-probe and safe `libx264` fallback in `ffmpeg_pipe`.

## v0.3.0 Highlights

- **Transparent alpha output end-to-end (`--transparent`):** WebM VP9 (`yuva420p`), ProRes 4444 (`yuva444p10le`), FFV1 (`bgra`), raw RGBA (`raw-rgba`), and PNG sequences, with a branchless straight-alpha un-premultiply LUT (`--alpha-mode straight`, default) and fail-fast rejection of `.mp4`/`.m4v`/H.264 output before rendering.
- **GPU accelerated capture & lockstep stepping (`--capture-mode auto|gpu|cpu`, `--begin-frame-mode auto|external|raf`):** Windows D3D11 (`OpenSharedResource1` + `ID3D11VideoProcessor` NV12), Linux Vulkan DMA-BUF (`dup(fd)` + SPIR-V NV12), and macOS IOSurface + Metal NV12 backends with `SendExternalBeginFrame` stepping, a 5 s `FirstFrameGuard` auto-fallback, and a zero-delay AMD + CEF 156–159 guard (`CEF #4354`) that selects `CpuOnPaint` immediately while `gpu` remains strictly opt-in.
- **Windows OSR reliability:** even `H+2` CEF sentinel viewport with the 4×1 opaque sentinel at row `H`, audited D3D11 GPU flags (`windowless_frame_rate = 60`, no conflicting GPU/compositing flags), and verbose capability diagnostics.

### Transparent Alpha Output (`--transparent`)

```bash
# WebM VP9 (yuva420p); straight alpha uses the un-premultiply LUT by default
./cef-rs-renderer render \
  --allow-file-root "$PWD/js-bridge" \
  --url "file://$PWD/js-bridge/test-scene.html" \
  --width 1280 --height 720 --fps 30 --total-frames 60 --workers 1 \
  --transparent --alpha-codec vp9 --alpha-mode straight \
  --output out/alpha.webm --overwrite --json

# ProRes 4444 (yuva444p10le): --output out/alpha.mov (auto-infers prores4444)
# FFV1 (bgra):                --output out/alpha.mkv (auto-infers ffv1)
# Raw RGBA:                   --alpha-codec raw-rgba --output out/alpha.rgba
# PNG sequence:               --alpha-codec png --output out/alpha.png
# Fail-fast: --transparent with .mp4/.m4v/H.264 output is rejected before render.
```

The scene canvas must use transparency; `--alpha-mode premultiplied` skips the straight-alpha LUT for consumers that expect premultiplied channels.

### GPU Accelerated Capture & Lockstep Stepping

```bash
# Auto-select GPU capture with external lockstep begin-frame stepping
# (Windows D3D11 / Linux Vulkan DMA-BUF / macOS IOSurface+Metal)
./cef-rs-renderer render \
  --allow-file-root "$PWD/js-bridge" \
  --url "file://$PWD/js-bridge/test-scene.html" \
  --width 1280 --height 720 --fps 30 --total-frames 60 --workers 1 \
  --backend gpu-vulkan --capture-mode auto --begin-frame-mode external \
  --output out/gpu.mp4 --overwrite --json

# Strict accelerated capture (no auto fallback; fails fast when unavailable)
#   --backend gpu-d3d11 --capture-mode gpu --begin-frame-mode external
# CPU OnPaint capture
#   --capture-mode cpu --begin-frame-mode raf
```

`--capture-mode auto` falls back to `CpuOnPaint` after a 5 s accelerated first-frame probe timeout, and immediately on AMD/Radeon GPUs with CEF 156–159 (`CEF #4354`) to avoid Chromium `OOM?` stderr; CEF ≥ 160 and non-AMD GPUs keep `OnAcceleratedPaint` enabled, while `--capture-mode gpu` bypasses the AMD auto-guard and remains strict.

## v0.2.1 Highlights

- **Zero-config `cef-runtime` auto-detection:** when neither `--cef-dir` nor `CEF_PATH` is set, both `doctor --json` and render automatically find `<exe_dir>/cef-runtime` or `./cef-runtime` before falling back to `<exe_dir>` and `.cef/<platform>`.
- **Vendor-prioritized FFmpeg hardware encoder probing:** active `256x256` probes try the detected GPU vendor first — AMD/Radeon → `h264_amf`, NVIDIA → `h264_nvenc`, Intel → `h264_qsv`, macOS → `h264_videotoolbox` — and stop at the first passing encoder.
- **Accurate `doctor --json` on non-NVIDIA hosts:** `has_nvenc` is now `true` only when NVENC is actually verified, eliminating the false positive some AMD/Intel hosts saw with `ffmpeg-essentials`.
- **Fixed Windows `render-frame` teardown:** loopback TCP IPC now flushes and shuts down cleanly, and post-frame `WSAECONNRESET` (`os error 10054`) is treated as clean worker termination instead of `INTERNAL_ERROR`.
- **Resilient CEF downloads and updated examples:** `scripts/download-cef.ps1` and `scripts/download-cef.sh` resume and retry downloads (`curl -C - --retry 5 --retry-delay 2` + PowerShell fallback loop), and the Quick Start render examples use `--workers 1` (recommended for single-iGPU laptops).

## Installation (Prebuilt Release v0.3.0)

All archives are attached to the [`v0.3.0` GitHub Release](https://github.com/sharriffajar/cef-rs/releases/tag/v0.3.0). Each archive contains `cef-rs-renderer`, `cef-rs-worker`, `js-bridge/`, `scripts/`, `assets/icon.svg`, `README.md`, and `LICENSE`.

### Linux x86_64

```bash
# 1. Install runtime libraries + system FFmpeg (Ubuntu 24.04 LTS)
sudo apt-get update && sudo apt-get install -y \
  libnss3 libnspr4 libdbus-1-3 libatk1.0-0 libatk-bridge2.0-0 libcups2 \
  libdrm2 libgbm1 libasound2t64 libxkbcommon0 libx11-6 libx11-xcb1 \
  libxcb1 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 \
  libpango-1.0-0 libcairo2 fontconfig fonts-liberation ffmpeg

# 2. Download and extract the v0.3.0 prebuilt release
curl -fLO https://github.com/sharriffajar/cef-rs/releases/download/v0.3.0/cef-rs-linux-x86_64.tar.gz
tar -xzf cef-rs-linux-x86_64.tar.gz
cd cef-rs-renderer

# 3. Download the pinned CEF runtime into .cef/linux64 (auto-detected)
./scripts/download-cef.sh

# 4. Verify the environment
./cef-rs-renderer doctor --json
```

On Ubuntu 22.04 LTS, replace `libasound2t64` with `libasound2`.

### Linux ARM64

```bash
# 1. Install runtime libraries + system FFmpeg (Ubuntu 24.04 ARM64)
sudo apt-get update && sudo apt-get install -y \
  libnss3 libnspr4 libdbus-1-3 libatk1.0-0 libatk-bridge2.0-0 libcups2 \
  libdrm2 libgbm1 libasound2t64 libxkbcommon0 libx11-6 libx11-xcb1 \
  libxcb1 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 \
  libpango-1.0-0 libcairo2 fontconfig fonts-liberation ffmpeg

# 2. Download and extract the v0.3.0 prebuilt release
curl -fLO https://github.com/sharriffajar/cef-rs/releases/download/v0.3.0/cef-rs-linux-arm64.tar.gz
tar -xzf cef-rs-linux-arm64.tar.gz
cd cef-rs-renderer

# 3. Download the pinned CEF runtime into .cef/linuxarm64 (auto-detected)
./scripts/download-cef.sh

# 4. Verify the environment
./cef-rs-renderer doctor --json
```

### Windows x86_64

Run these commands in PowerShell:

```powershell
# 1. Ensure ffmpeg.exe is available in PATH (then open a new terminal)
winget install --id Gyan.FFmpeg -e
ffmpeg -version

# 2. Download and extract the v0.3.0 prebuilt release
Invoke-WebRequest -Uri "https://github.com/sharriffajar/cef-rs/releases/download/v0.3.0/cef-rs-windows-x86_64.zip" -OutFile "cef-rs-windows-x86_64.zip"
Expand-Archive -Path "cef-rs-windows-x86_64.zip" -DestinationPath "cef-rs-v0.3.0" -Force
cd cef-rs-v0.3.0

# 3. Download CEF (windows64) into .\cef-runtime (auto-detected; no CEF_PATH required)
.\scripts\download-cef.ps1

# 4. Verify the environment
.\cef-rs-renderer.exe doctor --json
```

Notes:
- `cef-rs-renderer` auto-detects `<exe_dir>\cef-runtime` and `.\cef-runtime` before falling back to `<exe_dir>`, `.cef\windows64`, `--cef-dir`, or `CEF_PATH`. If you keep the CEF runtime somewhere else, set `$env:CEF_PATH` (for example `$env:CEF_PATH = (Resolve-Path ".\cef-runtime").Path`), add that directory to `PATH`, or place `libcef.dll` and the CEF resources next to `cef-rs-worker.exe`.
- `doctor --json` runs vendor-prioritized 256x256 active hardware probes (AMD/Radeon → `h264_amf` first, NVIDIA → `h264_nvenc` first, Intel → `h264_qsv` first) and reports `has_nvenc: true` only when NVENC is actually verified, otherwise falls back cleanly to `libx264`. Rendering supports ANGLE D3D11 (`gpu-d3d11`), Vulkan (`gpu-vulkan`), and SwiftShader (`cpu-swiftshader`).

### macOS (Apple Silicon / ARM64)

```bash
# 1. Install FFmpeg
brew install ffmpeg

# 2. Download and extract the v0.3.0 prebuilt release
curl -fLO https://github.com/sharriffajar/cef-rs/releases/download/v0.3.0/cef-rs-macos-arm64.tar.gz
tar -xzf cef-rs-macos-arm64.tar.gz
cd cef-rs-renderer

# 3. Download the pinned CEF runtime into .cef/macosarm64 (auto-detected)
./scripts/download-cef.sh

# 4. Verify the environment
./cef-rs-renderer doctor --json
```

`doctor --json` verifies the `Chromium Embedded Framework.framework`, probes `h264_videotoolbox` with a 256x256 active encode, and reports Metal (`gpu-metal`) / SwiftShader (`cpu-swiftshader`) backend readiness on Apple Silicon.

### Quick Start: Render `test-scene.html`

Run from the extracted `cef-rs-renderer` directory (the archive root on Windows) after completing the setup above.

Linux / macOS:

```bash
mkdir -p out
./cef-rs-renderer render \
  --allow-file-root "$PWD/js-bridge" \
  --url "file://$PWD/js-bridge/test-scene.html" \
  --width 1280 --height 720 --fps 30 --total-frames 60 \
  --workers 1 --output out/test-scene.mp4 \
  --progress-format none --overwrite --json
```

Windows (PowerShell):

```powershell
New-Item -ItemType Directory -Force out | Out-Null
.\cef-rs-renderer.exe render `
  --allow-file-root "$PWD\js-bridge" `
  --url "file:///$($PWD.Path.Replace('\','/'))/js-bridge/test-scene.html" `
  --width 1280 --height 720 --fps 30 --total-frames 60 `
  --workers 1 --output "out\test-scene.mp4" `
  --progress-format none --overwrite --json
```

Use `--workers 1` on single-iGPU laptops (for example AMD Radeon integrated graphics) to avoid GPU/VRAM contention; increase `--workers` only on multi-core CPU SwiftShader hosts or multi-GPU machines.

## Build from Source

```bash
# 1. Test and build the pure-Rust orchestrator
cargo test --release
cargo build --release

# 2. Download CEF and build cef-rs-worker
chmod +x scripts/download-cef.sh
./scripts/download-cef.sh .cef/linux64
export CEF_PATH="$(pwd)/.cef/linux64"
cargo build --release -p cef-rs-worker
cargo test --release -p cef-rs-worker

# 3. Verify environment
./target/release/cef-rs-renderer doctor --cef-dir "$CEF_PATH" --json
```

## Cross-Platform Support & Setup

`v0.3.0` supports four release targets through one platform abstraction layer (`platform::shm`, `platform::ipc`, `platform::process`, `platform::cef_env`):

| Target | CI runner | Release archive | CEF download | CEF runtime & render backends |
|---|---|---|---|---|
| Linux x86_64 (`x86_64-unknown-linux-gnu`) | `ubuntu-latest` | `cef-rs-linux-x86_64.tar.gz` | `./scripts/download-cef.sh` (auto-detects `.cef/linux64`) | `libcef.so`; `cpu-swiftshader`, `gpu-vulkan`, `gpu-egl` |
| Linux ARM64 (`aarch64-unknown-linux-gnu`) | `ubuntu-24.04-arm` | `cef-rs-linux-arm64.tar.gz` | `./scripts/download-cef.sh` (auto-detects `.cef/linuxarm64`) | `libcef.so`; `cpu-swiftshader`, `gpu-vulkan`, `gpu-egl` |
| Windows x86_64 (`x86_64-pc-windows-msvc`) | `windows-latest` | `cef-rs-windows-x86_64.zip` | `.\scripts\download-cef.ps1` (defaults to `.\cef-runtime`) | `libcef.dll`; `gpu-d3d11` (ANGLE D3D11), `gpu-vulkan`, `cpu-swiftshader` |
| macOS Apple Silicon (`aarch64-apple-darwin`) | `macos-latest` | `cef-rs-macos-arm64.tar.gz` | `./scripts/download-cef.sh` (auto-detects `.cef/macosarm64`) | `Chromium Embedded Framework.framework`; `gpu-metal` (ANGLE Metal), `cpu-swiftshader` |

- `scripts/download-cef.sh` auto-detects Linux x86_64, Linux ARM64, and macOS arm64, downloads the pinned Spotify CEF build, and flattens `Release/` + `Resources/` into the target directory. On Windows, `scripts/download-cef.ps1` downloads the pinned `windows64` build, flattens it into `cef-runtime/` (or `-TargetDir`), and prints the exact `CEF_PATH` / `PATH` setup.
- **Zero-config CEF discovery:** when neither `--cef-dir` nor `CEF_PATH` is set, both `doctor --json` and `render` use one shared resolver that checks `<exe_dir>/cef-runtime`, `./cef-runtime`, `<exe_dir>` itself, `./.cef/<platform>`, and `<exe_dir>/.cef/<platform>` before returning `CEF_NOT_FOUND`.
- The Windows release zip contains `cef-rs-renderer.exe`, `cef-rs-worker.exe`, `js-bridge/`, `scripts/download-cef.ps1`, `assets/icon.svg`, `README.md`, and `LICENSE`.
- Platform wiring: Linux keeps `memfd_create` + `--shm-fd` and `PR_SET_CHILD_SUBREAPER` / `PR_SET_PDEATHSIG=SIGKILL`; macOS uses POSIX `shm_open` + `--shm-name`, process groups, and clean IPC-EOF worker exit; Windows uses Win32 file mappings (`Local\cefrs_<pid>_<id>` + `--shm-name`), loopback TCP worker IPC with a per-worker hex handshake token (`--ipc-addr` + `--ipc-token`), and Win32 Job Objects with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` to tear down the worker and Chromium child tree.
- Worker resolution uses `std::env::consts::EXE_SUFFIX` (`cef-rs-worker.exe` on Windows, `cef-rs-worker` on Unix). Hardware H.264 probes remain 256x256 active encodes: `h264_nvenc`/`h264_vaapi`/`h264_qsv` on Linux, `h264_amf`/`h264_nvenc`/`h264_qsv` on Windows, and `h264_videotoolbox` on macOS.
- Android/Termux is intentionally out of scope for `cef-rs`; `rustren` handles Android/Termux natively.

## Usage Examples

```bash
# Deterministic PNG preview (offline WebGL2 cube)
./cef-rs-renderer render-frame \
  --allow-file-root "$PWD/js-bridge" \
  --url "file://$PWD/js-bridge/test-scene.html" \
  --frame 0 --frame 15 --frame 30 \
  --width 640 --height 360 --fps 30 \
  --output /tmp/preview.png \
  --cef-dir "$CEF_PATH" \
  --overwrite --json

# Multi-tab 1080p MP4 render
./cef-rs-renderer render \
  --allow-file-root "$PWD/js-bridge" \
  --url "file://$PWD/js-bridge/test-scene.html" \
  --width 1920 --height 1080 --fps 30 --total-frames 120 \
  --workers 4 --output /tmp/output.mp4 \
  --cef-dir "$CEF_PATH" \
  --progress-format json --overwrite --json

# Run the MCP server (stdio)
./cef-rs-renderer mcp \
  --allow-file-root "$PWD/js-bridge" \
  --allowed-dir /tmp \
  --cef-dir "$CEF_PATH" \
  --max-concurrent-jobs 1
```

Exposed MCP tools: `doctor`, `render_frame`, `start_render_job`, `get_render_status`, `cancel_render_job`, `list_render_jobs`.

## GPU Backends & WSL2 (AMD / Intel / NVIDIA)

`cef-rs-renderer --backend gpu-vulkan` is the recommended default for GPU hosts; `--backend gpu-egl` is a supported alternative (and was fastest on the T4 `test-scene` benchmark below). When a GPU backend is selected, or `CEF_RS_HW_ENCODER` explicitly names an encoder, the encoder runs a one-frame `lavfi -> -f null -` active probe once per process and silently falls back to `libx264` if no driver or encoder works.

**Encoder priority by OS:**

- **Linux:** `h264_nvenc` → `h264_vaapi` (AMD/Intel via `/dev/dri/renderD128`, with `-vaapi_device` and `format=nv12,hwupload`) → `h264_qsv` → `libx264`
- **Windows:** `h264_nvenc` → `h264_amf` → `h264_qsv` → `libx264`
- **macOS:** `h264_videotoolbox` → `libx264`

**Encoder controls and diagnostics:**

- Override for benchmarks or debugging: `CEF_RS_HW_ENCODER=auto|off|nvenc|vaapi|amf|qsv|videotoolbox`. Aliases such as `h264_nvenc` are accepted; unknown values behave like `auto`.
- `CEF_RS_VAAPI_DEVICE` selects a specific DRM render node.
- `doctor --json` reports `detected_hw_encoder`, `gpu_devices`, `recommended_backend`, and legacy `has_nvenc`.
- On Linux with no GPU device nodes (`/dev/nvidia*`, `/dev/dri/renderD*`, `/dev/dxg`), the active probe is skipped immediately so `doctor` stays fast without setting `CEF_RS_HW_ENCODER=off`.

### Native Linux (Ubuntu 24.04)

```bash
# Mesa Vulkan + VA-API runtime/tools (AMD/Intel iGPU/dGPU)
sudo apt-get install -y mesa-vulkan-drivers vulkan-tools vainfo libva2 libva-drm2
# AMD VA-API: mesa-va-drivers (usually installed with Mesa); Intel: intel-media-va-driver
sudo apt-get install -y mesa-va-drivers intel-media-va-driver || true
# Ensure ffmpeg was built with the needed encoders (nvenc/vaapi/qsv); libx264 is the fallback
ffmpeg -hide_banner -encoders | grep -E 'h264_(nvenc|vaapi|qsv)|libx264'

vainfo                         # VA-API driver check
vulkaninfo --summary           # Vulkan device check
./cef-rs-renderer doctor --cef-dir "$CEF_PATH" --json

./cef-rs-renderer render --url "file://$PWD/js-bridge/test-scene.html" \
  --allow-file-root "$PWD/js-bridge" --width 1920 --height 1080 --fps 30 --total-frames 120 \
  --backend gpu-vulkan --workers 1 --output /tmp/gpu.mp4 --cef-dir "$CEF_PATH" --overwrite --json
```

If `doctor --json` lists `/dev/dri/renderD*` or `/dev/nvidia*` in `gpu_devices`, start with `--backend gpu-vulkan`. NVIDIA containers and hosts need the NVIDIA driver and `nvidia-container-toolkit` (or host driver exposure) so `/dev/nvidia*` is visible.

### Google Colab & Headless NVIDIA Containers

- Use `--backend gpu-egl` when `/usr/lib64-nvidia/libEGL_nvidia.so.0` is present without `/dev/dri` or an NVIDIA Vulkan ICD (default on Google Colab T4).
- `cef-rs-renderer` automatically sets `__EGL_VENDOR_LIBRARY_FILENAMES` for `--backend gpu-egl` when `libEGL_nvidia.so.0` exists and `/usr/share/glvnd/egl_vendor.d/` has no NVIDIA JSON, preventing silent fallback to Mesa `llvmpipe`. Set `__EGL_VENDOR_LIBRARY_FILENAMES` explicitly to override.
- Without `/dev/dri`, `--capture-mode auto` runs GPU WebGL + `cpu-onpaint` + `h264_nvenc` (strict `--capture-mode gpu` fails fast).

### WSL2 (Windows 11 + WSLg / GPU Paravirtualization)

1. Install the current **Windows** GPU driver on the host (NVIDIA/AMD/Intel WSL-enabled driver), reboot, then confirm the device is exposed inside WSL:
   ```bash
   ls -l /dev/dxg /dev/dri/renderD* 2>/dev/null
   ```
   `/dev/dxg` is the WSL2 D3D12 paravirtualization node (recommended backend: **`gpu-vulkan`** via Mesa Dozen/dzn). Many setups also expose `/dev/dri/renderD128` for Mesa/EGL/VA-API.
2. Inside WSL Ubuntu, install the userspace Mesa/VA-API/Vulkan packages and tools:
   ```bash
   sudo apt-get update
   sudo apt-get install -y mesa-vulkan-drivers mesa-va-drivers vainfo vulkan-tools \
     libva2 libva-drm2 ffmpeg
   ```
3. Verify and select:
   ```bash
   vainfo
   vulkaninfo --summary
   ./cef-rs-renderer doctor --cef-dir "$CEF_PATH" --json
   # If gpu_devices contains /dev/dxg, --backend gpu-vulkan is recommended.
   # If /dev/dri/renderD128 is present, --backend gpu-egl is also available.
   ./cef-rs-renderer render \
     --allow-file-root "$PWD/js-bridge" \
     --url "file://$PWD/js-bridge/test-scene.html" \
     --width 1920 --height 1080 --fps 30 --total-frames 120 \
     --workers 1 --backend gpu-vulkan \
     --output /tmp/gpu.mp4 --cef-dir "$CEF_PATH" \
     --overwrite --json
   ```
4. Hardware H.264 in WSL follows the vendor-prioritized Linux order (NVIDIA → `h264_nvenc` first, AMD/Radeon → `h264_vaapi` first, Intel → `h264_qsv` first, then remaining encoders and `libx264`). Ensure the WSL `ffmpeg` build includes the relevant encoder; if the active probe fails, rendering continues automatically with `libx264`.

### Native Windows / macOS

Native Windows x86_64 and macOS Apple Silicon are supported in `v0.3.0` with platform-native shared memory, IPC, process supervision, and CEF loading (see [Cross-Platform Support & Setup](#cross-platform-support--setup)). On Windows, `doctor --json` auto-detects `h264_amf`/`h264_nvenc`/`h264_qsv` (vendor-prioritized by detected GPU strings) and rendering supports `--backend gpu-d3d11`, `--backend gpu-vulkan`, and SwiftShader. On macOS, `doctor --json` probes `h264_videotoolbox` and rendering supports `--backend gpu-metal` or SwiftShader.

## Benchmarks

**CPU SwiftShader** — 8 vCPU VPS, 15 GiB RAM, `cpu-swiftshader`, `ORBITAL BLOOM` WebGL2 raymarch 60f @ 30fps (Peak Tree RAM measured from cgroup `memory.peak`):

| Configuration | Wall time | Eff. FPS | Peak Tree RAM | Notes |
|---|---:|---:|---:|---|
| 720p, `w=1` | 17.78 s | 3.37 | 461 MB | |
| 720p, `w=2` | 17.73 s | 3.39 | 518 MB | tied with `w=1`; higher RAM |
| 1080p, `w=1` | 38.29 s | 1.57 | 787 MB | **CPU sweet spot**; ~6 cores / ~618% CPU |
| 1080p, `w=4` | 40.30 s | 1.49 | 1,082 MB | slower and higher RAM |
| Sentinel-token determinism (`w=4` 10/10, `w=8` 5/5) | bit-exact SHA-256 match | — | — | 0 stale anomalies |

**NVIDIA Tesla T4 + `h264_nvenc`** — Kaggle, 4 vCPU, 2× Tesla T4, driver `580.178.04`, `v0.2.1` prebuilt, 1080p @ 30fps, 2-run medians unless noted otherwise:

| Scene / configuration | Wall time | Eff. FPS | Peak VRAM | Notes |
|---|---:|---:|---:|---|
| `test-scene.html` (60f), `cpu-swiftshader w=1` | 8.29 s | 7.30 | 0 MB | CPU baseline |
| `test-scene.html` (60f), `gpu-vulkan w=1` + `h264_nvenc` | **8.17 s** | **7.39** | 158 MB | **fastest T4 config** |
| `test-scene.html` (60f), `gpu-egl w=1` + `h264_nvenc` | 9.09 s | 6.73 | 158 MB | no `ReadPixels` stderr warning |
| `gpu-bench-scene.html` (400 lit WebGL2 cubes, 60f), `cpu-swiftshader w=1` | 13.23 s | 4.54 | 0 MB | CPU baseline |
| `gpu-bench-scene.html` (60f), `gpu-vulkan w=1` + `h264_nvenc` | **8.94 s** | **6.71** | 158 MB | **32.4% faster than CPU** |
| `gpu-bench-scene.html` (60f), `gpu-egl w=1` + `h264_nvenc` | 9.94 s | 6.07 | 158 MB | |
| `test-scene.html` (120f), `gpu-vulkan w=1`, `CEF_RS_HW_ENCODER=auto` (`h264_nvenc`) | **12.02 s** | **9.99** | 158 MB | 588,610 B; **16.6% faster with NVENC** |
| `test-scene.html` (120f), `gpu-vulkan w=1`, `CEF_RS_HW_ENCODER=off` (`libx264`) | 14.41 s | 8.41 | — | 340,376 B |
| GPU determinism (`gpu-egl`, `w=2` and `w=4`, 60f) | — | — | 158 MB | **4/4 bit-exact SHA-256 match** (`1fb607a1…`), 0 stale drops |

**Windows 11 consumer laptop — AMD Ryzen 3 7320U / Radeon 610M iGPU** — 8 GB RAM, `v0.2.1` prebuilt, `gpu-d3d11` + `h264_amf`, procedural WebGL2 scene *Neon Orbit*, 240 frames @ 30fps:

| Configuration | Per-frame time | Eff. FPS | Notes |
|---|---:|---:|---|
| `720p w=1` | 69.9 ms/f | 14.3 | |
| `720p w=2` | **54–57 ms/f** | **17.6–18.4** | **+23% vs w=1** — 8 s clip in 13.5 s |
| `1080p w=1` | 122 ms/f | 8.2 | |
| `1080p w=2` | **99.8 ms/f** | **10.0** | |
| `720p w=2`, `CEF_RS_HW_ENCODER=off` (`libx264`) | 75.7 ms/f | — | ~8% slower than `h264_amf` |

**Worker Tuning:** Use `--workers 1` as the default for short clips and single-GPU Linux hosts; on longer (200+ frame) shader-heavy clips on 4C/8T+ hosts, `--workers 2` can gain ~20% throughput, while `--workers 3+` typically degrades speed due to GPU contention.

## Container, Proxy, and Disk Notes

- **CEF download behind an HTTPS proxy / custom CA:** `scripts/download-cef.sh` first tries `export-cef-dir`, then falls back to `curl` using the system CA bundle and standard `HTTPS_PROXY`/`SSL_CERT_FILE` settings. The fallback downloads the pinned CEF `158.0.7` minimal archive, verifies its SHA-1, extracts it, flattens `Release/*` and `Resources/*` into the CEF root, writes `archive.json`, and validates `include/cef_api_versions.h` before use. Override both `CEF_ARCHIVE_URL` and `CEF_ARCHIVE_SHA1` together when using an internal mirror.
- **Disk usage:** the unstripped `libcef.so` from the minimal CEF archive is about **1.4 GB**; `.cef/linux64` plus the copy `cef-dll-sys` places under `target/` can require **4–5 GB free** during a source build. `scripts/download-cef.sh` runs `strip --strip-unneeded` on `libcef.so` by default (reduces it to roughly 270 MB here); set `CEF_SKIP_STRIP=1` only for debugging. GitHub Release archives do not bundle CEF, so end users download it once at install time.
- **D-Bus stderr noise in containers:** Chromium may emit `ERROR:dbus/...` lines when no D-Bus daemon is present. `cef-rs-renderer` filters those known D-Bus lines from worker stderr while forwarding all other worker diagnostics; stdout progress JSON remains clean.

## Testing & Robustness

- **E2E smoke test:** `scripts/ci-smoke.sh <renderer-bin> <cef-dir> <scene-dir>` checks repeated preview hashes, decodes two multi-worker MP4 renders, asserts the decoded frame count, and verifies non-blank pixels. CI runs it for every push.
- **Hosted robustness suite:** heavy build and robustness testing is intended for hosted notebooks rather than small VPS disks. Open `notebooks/robustness_colab.ipynb` in Colab or Kaggle; it installs dependencies, downloads CEF, builds release binaries, and runs `scripts/robustness-suite.py` (preview determinism, multi-worker MP4 matrices, 1080p, Remotion fixture, audio mux, SSRF/loopback/JS/timeout failures, and MCP cancellation cleanup). Reports are written as `robustness-report.json` and `robustness-report.md` under the notebook work directory.

## Security & Deployment Notes

- **Origin allowlist:** HTTP(S) origins are denied by default, including loopback (`127.0.0.1`, `localhost`, `::1`). Pass `--allow-origin <origin>` for each scene origin, for example `--allow-origin http://127.0.0.1:3000`. Cloud metadata and link-local hosts are always denied even if listed. `file://` scenes require `--allow-file-root <directory>`. URL checks run before navigation and on resource requests, but DNS answers are not pinned; render untrusted scenes only in a network-isolated container.
- **MCP output confinement:** always pass `--allowed-dir <directory>` when launching `cef-rs-renderer mcp`. Without it, output and audio paths anywhere writable by the server user are accepted.
- **CEF sandbox:** `cef-rs-worker` runs Chromium with `no_sandbox = 1` because headless OSR containers typically lack the required sandbox namespaces. Treat scenes as trusted content and run the renderer as a dedicated unprivileged user/container when processing untrusted input.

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
