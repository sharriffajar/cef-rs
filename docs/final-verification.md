# Verification Report (`v0.3.0` + P0/P1/P2 Hardening)

Concise status snapshot superseding the pre-`v0.3.0` `06ee857` integration report.

## 1. Status Summary

| Gate | Status | Notes |
|---|---|---|
| `cargo fmt --all -- --check` | **PASS** | Zero formatting diffs |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | **PASS** | 0 warnings across all 6 crates (including `cef-rs-worker`) |
| Workspace + worker unit/property/invariant tests | **PASS** | **169 passed, 0 failed, 0 ignored** (all 14 formerly-`#[ignore]` counterexamples resolved) |
| `scripts/ci-smoke.sh` (E2E CEF OSR + FFmpeg) | **PASS** | Deterministic 2× preview PNGs, static-hold check, 2× 16-frame MP4 bit-exact `framemd5`, non-blank pixels |
| `cargo deny check` | **PASS** | `advisories ok, bans ok, licenses ok, sources ok` |
| Multi-worker determinism (`w1`/`w2`/`w4`/`w8`) | **RESOLVED** | Fixed via `H+2` OSR viewport + 24-bit sentinel token verification (`stepper.rs`, `render-bridge.js`) |
| Live GPU verification (Google Colab NVIDIA Tesla T4) | **PASS** | WebGL2 hardware render `17.54 FPS` (`7.3×` vs SwiftShader), bit-exact `framemd5`, NV12 `h264_nvenc` TV-range `Y=16..235`, transparent VP9 alpha |

## 2. Per-Crate Test Matrix

| Crate | Passed | Failed | Ignored |
|---|---:|---:|---:|
| `cef-rs-core` | 36 | 0 | 0 |
| `cef-rs-encoder` | 28 | 0 | 0 |
| `cef-rs-runtime` | 52 | 0 | 0 |
| `cef-rs-mcp` | 11 | 0 | 0 |
| `cef-rs-cli` | 12 | 0 | 0 |
| `cef-rs-worker` | 30 | 0 | 0 |
| **Total** | **169** | **0** | **0** |

## 3. Resolved P0 / P1 / P2 Changes Since `v0.3.0`

- **P0 (GPU capture & encoding):**
  - Linux DMA-BUF Vulkan fixes: `VkDescriptorSetLayout` lifetime, `VK_KHR_image_format_list` dependency, 4-byte-aligned SPIR-V words, multi-plane DRM modifier layouts (`size = 0` per VUID-02267, disjoint `fstat` detection + `bind_image_memory2`), VUID-compliant queue/layout barriers.
  - macOS IOSurface `Bgra8` even-width allowance; `pack_rgba_to_shm` channel-swap fix; real `tab_id` + fail-fast accelerated paint error handling; dimension-aware NV12 planning + clean `--capture-mode auto` CPU restart.
  - NV12 FFmpeg plan skips `scale=in_range=full:out_range=tv` (preserving `Y=16..235` on `libx264` and `h264_nvenc`); Linux `--backend gpu-egl` auto-configures `__EGL_VENDOR_LIBRARY_FILENAMES` when `libEGL_nvidia.so.0` lacks GLVND JSON.
- **P1 (Invariants & parity):**
  - Resolved all 14 formerly-`#[ignore]` tests (`F-03`, `S-01`..`S-14`): `StructuredError` exit-code normalization, expanded cloud metadata SSRF blocklist, unique `FfmpegPipe` temp paths, `PngSink::finish` completeness check, ascending frame sequence + bounded finish timeout + `EINTR` retry, bounded UTF-8-safe IPC line reader, process-group zombie reaping, `PreviewWritten` path revalidation, `TabReady` & `WorkerReady` protocol gates, bounded preview exit wait, `STDERR_FILENO` fd-collision staging, MCP preview timeout `SIGTERM -> SIGKILL` + `shutdown_all` tracking.
  - Exposed v0.3.0 capture/begin-frame/alpha parameters in MCP tools; armed `FirstFrameGuard` on first `AssignFrame`; released WinD3D11 mutex between `wait_fence` polls; wired `--begin-frame-mode raf|external|auto`.
- **P2 (Scalability & operations):**
  - Replaced Windows PowerShell GPU probe with native DXGI (`IDXGIFactory1::EnumAdapters1`) in `cef-rs-encoder`.
  - Multi-GPU adapter alignment: Windows D3D11 adapter LUID -> `--use-adapter-luid`, Linux Vulkan `VK_EXT_physical_device_drm` render node -> `--render-node-override`, plus optional `CEF_RS_GPU_ADAPTER` / `CEF_RS_DRM_NODE` / `CEF_RS_VK_VALIDATION` / `CEF_RS_D3D11_DEBUG`.
  - Bounded 5 s subprocess timeouts with kill+reap in `doctor` (`I-43`).
  - Expanded `.github/workflows/ci.yml` to run `cef-rs-worker` clippy and E2E smoke tests across Linux x86_64, Linux ARM64, macOS ARM64, and Windows x86_64 (`scripts/ci-smoke.ps1`), plus an on-demand self-hosted `gpu-smoke` workflow job.

## 4. Residual Platform Verification Boundaries

- Live `OnAcceleratedPaint` DMA-BUF import on Linux requires `/dev/dri/renderD*` with an active Vulkan ICD (unavailable inside Colab containers; validated statically + via unit tests and gated in the self-hosted `gpu-smoke` job with `CEF_RS_VK_VALIDATION=1`).
- Windows D3D11 and macOS Metal hardware paths are validated via cross-platform CI build/clippy/smoke and unit tests; real GPU hardware capture requires Windows/macOS GPU runners.
