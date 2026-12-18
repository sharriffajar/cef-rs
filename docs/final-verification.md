# Final Integration Verification and Benchmark Report

**Repository:** `/root/.t3/projects/cef-rs` (HEAD `06ee857079c0650e772a0add04b1550daf26b623` + approved working-tree changes)  
**Epic / cell:** `cell--me9yi-mxtfvpeup8h` / `cell--me9yi-mxtlu9atvk2`  
**Agent:** `re-verifier` (post-lint re-verification; original report by `verifier`)  
**Date:** 2026-12-18

Only this file (`docs/final-verification.md`) was modified by this re-verification. Temporary outputs
were written under `/tmp/opencode/` only. No source, `Cargo.toml`, `artifacts/`, `target/`,
`.cef/`, `js-bridge/`, tests, or git history were changed by this worker.

This update re-runs the verification gates after follow-up work: `lint-fixer` fixed 9 clippy lints in
three new test files (`crates/core/tests/fixed_bug_properties.rs`,
`crates/core/tests/implicit_invariants.rs`, `crates/runtime/tests/implicit_invariants.rs`), and
`determinism-investigator` wrote `docs/determinism-investigation.md`, which confirms the 24f w4
anomaly is a real stale-frame bug. Benchmark tables in section 6 are preserved from the previous
`verifier` run (not re-run by this worker).

---

## 1. Environment / Host

| Item | Value |
|---|---|
| OS / kernel | Linux 6.8.0-155-generic, x86_64, glibc 2.39 |
| CPU | Intel Xeon E5-2630 v4 @ 2.20 GHz, 8 vCPU (KVM virtualized) |
| RAM | 15.62 GiB (about 12 GiB available) |
| Rust / Cargo | rustc 1.100.0 (0ef1bc386 2026-11-09), cargo 1.100.0 (3acc79c0b 2026-11-05) |
| CEF | 158.0.7 (`$PWD/.cef/linux64`), worker probe version `158.0.7` |
| Render backend | `cpu-swiftshader` only; `gpu_devices` empty in baseline machine info |
| FFmpeg | 6.1.1-3ubuntu5, `has_libx264=true`, `has_nvenc=true` (binary capability only; no GPU) |
| Python | 3.12.3 (benchmark script is stdlib-only) |
| Load average during final benchmark | 1.92 start → 6.75 end (baseline: 0.94 → 6.95) |

`git status --short` (re-checked by re-verifier) shows 18 modified tracked files (`Cargo.lock`, 5
Cargo.toml, 12 Rust source files) and untracked `.hive/`, `BUILD_INFO.txt`, `artifacts/`, test
directories, `docs/`, and `scripts/perf-benchmark.py`. `git diff --stat` on tracked files:
`18 files changed, 825 insertions(+), 157 deletions(-)`. The re-verifier did not alter these; only
`docs/final-verification.md` was edited.

---

## 2. Formatting, Lint, Build

| Check | Command | Result |
|---|---|---|
| Format | `cargo fmt --all -- --check` | **PASS** (re-verifier: exit 0, no diff) |
| Workspace clippy (exact gate) | `CEF_PATH="$PWD/.cef/linux64" cargo clippy --workspace --all-targets --locked -- -D warnings` | **PASS** (re-verifier: exit 0, no warnings) |
| Workspace clippy (libs/bins only) | `CEF_PATH="$PWD/.cef/linux64" cargo clippy --workspace --locked -- -D warnings` | **PASS** (prior `verifier`, not re-run; exit 0) |
| Worker clippy | `CEF_PATH="$PWD/.cef/linux64" cargo clippy -p cef-rs-worker --all-targets --locked -- -D warnings` | **PASS** (prior `verifier`, not re-run; exit 0) |
| Release build (default members) | `cargo build --release --locked` | **PASS** (prior `verifier`, not re-run; exit 0; `Finished release profile ... in 0.42s`, binaries current) |
| Release build (worker) | `CEF_PATH="$PWD/.cef/linux64" cargo build --release --locked -p cef-rs-worker` | **PASS** (prior `verifier`, not re-run; exit 0; `Finished release profile ... in 0.31s`) |

### 2.1 Clippy gate status (fixed by lint-fixer)

The earlier exact-gate failure (9 lint violations in newly added test files: 4 ×
`doc_overindented_list_items` in `crates/core/tests/fixed_bug_properties.rs`; `needless_borrow`,
`bool_assert_comparison`, `len_zero` in `crates/core/tests/implicit_invariants.rs`;
`manual_starts_with`, `useless_format` in `crates/runtime/tests/implicit_invariants.rs`) was fixed by
`lint-fixer`. Re-running the exact gate
`CEF_PATH="$PWD/.cef/linux64" cargo clippy --workspace --all-targets --locked -- -D warnings` now
exits 0 with `Finished dev profile ... in 0.45s` and no warnings or errors. The `--all-targets`
lint gate is **PASS**.

---

## 3. Tests

### 3.1 Default workspace crates

Command:

```bash
cargo test -p cef-rs-core -p cef-rs-runtime -p cef-rs-encoder -p cef-rs-mcp -p cef-rs-cli --locked
```

Result: **exit 0** (0 failures). Re-run by `re-verifier`; per-crate counts below are unchanged from
the previous verification (`cargo test` output checked crate by crate).

| Crate | Unit | fixed_bug_properties | implicit_invariants | property_invariants / other | Passed | Ignored | Failed |
|---|---:|---:|---:|---:|---:|---:|---:|
| `cef-rs-core` | 4 | 5 | 12 | 7 (`property_invariants`) | **28** | 2 | 0 |
| `cef-rs-runtime` | 2 | 10 | 5 | 2 (`property_invariants`) | **19** | 7 | 0 |
| `cef-rs-encoder` | 1 | 2 | 5 | 2 (`property_invariants`) | **10** | 4 | 0 |
| `cef-rs-mcp` | 2 | 2 | 3 | 1 (`mcp_stdio`) | **8** | 1 | 0 |
| `cef-rs-cli` | 2 | 4 | 4 | 0 | **10** | 0 | 0 |
| **Total** | **11** | **23** | **29** | **12** | **75** | **14** | **0** |

Doc-tests: 0 tests in each crate (`passed 0, failed 0`).

Ignored tests are expected deterministic counterexample reproducers, not normal passing suite;
they are documented in `docs/invariant-proofs.md` (core 2: S-06,S-09; runtime 6 implicit:
S-01,S-03,S-04,S-05,S-10,S-13 plus 1 residual UTF-8 gap in fixed_bug_properties; encoder 4:
S-08,S-12,S-14 ×2; mcp 1: S-02). CLI has no ignored tests.

### 3.2 Worker crate

Command:

```bash
CEF_PATH="$PWD/.cef/linux64" cargo test -p cef-rs-worker --locked
```

Result: **exit 0**, `6 passed; 0 failed; 0 ignored` (all 6 worker unit tests passed; re-verified
after lint fixes).

---

## 4. E2E Smoke Test

Command:

```bash
scripts/ci-smoke.sh target/release/cef-rs-renderer "$PWD/.cef/linux64"
```

Result: **PASS** (exit 0; re-run by `re-verifier`), final output:

```text
==> Rendering preview frames twice for deterministic PNG hashes
==> Rendering 16-frame MP4 twice with 2 workers
==> Verifying decoded pixels are non-blank
E2E smoke OK: deterministic previews and decoded frames, 16-frame MP4 x2, non-blank pixels
```

This verified: repeated preview PNG byte equality for frames 0,15,45,59; static-hold equality
45 vs 59; two 16-frame MP4s each decode to exactly 16 frames; identical `framemd5` between runs;
decoded preview and video frames are non-blank. CEF emitted expected OOM-score/DBus Permission
denied/ServiceUnknown warnings on stderr only; exit code stayed 0.

---

## 5. Doctor / Release Check

Command:

```bash
./target/release/cef-rs-renderer doctor --cef-dir "$PWD/.cef/linux64" --json
```

Result: **exit 0**, `ok: true` (re-run by `re-verifier`, identical output):

```json
{"data":{"backends":["cpu-swiftshader"],"cef_version":"158.0.7","cef_worker_path":"/root/.t3/projects/cef-rs/target/release/cef-rs-worker","cpu_cores":8,"ffmpeg_version":"ffmpeg version 6.1.1-3ubuntu5 Copyright (c) 2000-2023 the FFmpeg developers","has_libx264":true,"has_nvenc":true,"missing_shared_libs":[]},"ok":true}
```

---

## 6. Final Benchmark vs Baseline

> Note: The benchmark tables in this section are preserved from the previous `verifier` run. The
> `re-verifier` did not re-run the full benchmark; the follow-up `determinism-investigation.md`
> supersedes the 24f w4 anomaly explanation in section 6.4.

### 6.1 Exact benchmark commands

Baseline report used: `/tmp/opencode/perf-bench/perf-report.json` (machine/loadavg recorded there);
baseline renderer was built at HEAD `06ee857` before the approved working-tree optimization changes.
Final report was generated by:

```bash
rm -rf /tmp/opencode/perf-final && mkdir -p /tmp/opencode/perf-final
python3 -B scripts/perf-benchmark.py \
  --repo "$PWD" --output-dir /tmp/opencode/perf-final --workers 4 \
  --preview-runs 2 --doctor-runs 5 --scaling-frames 24 \
  --scaling-workers 1,2,4,8 --worker-probe-tabs 1 --worker-probe-runs 3
```

Exit 0, report at `/tmp/opencode/perf-final/perf-report.json`. Scene:
`artifacts/creative-06ee857/index.html` (1280×720 @ 24 fps), CEF `.cef/linux64`.

Additional manual default-worker and explicit `w1` 120-frame runs (script always passes
`--workers` explicitly, so CLI default was measured separately):

```bash
SCENE="$PWD/artifacts/creative-06ee857"
./target/release/cef-rs-renderer render \
  --allow-file-root "$SCENE" --url "file://$SCENE/index.html" \
  --width 1280 --height 720 --fps 24 --total-frames 120 \
  --output /tmp/opencode/perf-final/final-120f-default-1.mp4 \
  --cef-dir "$PWD/.cef/linux64" --overwrite --json --progress-format none
# repeated once as final-120f-default-2.mp4, and explicit --workers 1 as final-120f-w1.mp4
```

All default runs reported `workers_used: 1` (CPU SwiftShader default is now 1 on this 8-core host).

### 6.2 Baseline vs final table

Times are wall milliseconds unless noted; lower is better. “Gap to 100×” is
`100 / speedup` (remaining speedup factor still needed; >100 means slower than baseline).
Baseline/final load average was comparable (~0.9–7.0 both runs); run-to-run noise on short
multi-worker runs is large.

| Path / measurement | Baseline | Final | Speedup | Gap to 100× |
|---|---:|---:|---:|---:|
| `doctor --json` median of 5 | 302.84 ms | 105.00 ms | **2.88×** | 34.7× |
| Preview 3 frames (0,60,119) cold wall | 2389.61 ms | 2036.41 ms | **1.17×** | 85.2× |
| Preview 3 frames warm median (2 runs) | 2306.33 ms | 2174.57 ms | 1.06× | 94.3× |
| Preview single frame 0 wall | 1616.65 ms | 1360.30 ms | 1.19× | 84.1× |
| Worker launch → `WorkerReady` median | 177.45 ms | 164.76 ms | 1.08× | 92.8× |
| Worker `WorkerReady` → `TabReady` median | 192.43 ms | 192.66 ms | 1.00× | 100.1× |
| Worker `frame_render_to_ready` median | 871.47 ms | 804.14 ms | 1.08× | 92.3× |
| Worker launch → `FrameReady(frame0)` median | 1229.16 ms | 1161.35 ms | 1.06× | 94.5× |
| Render 120f **w4** wall (script) | 36283.4 ms | 35606.6 ms | **1.02×** | 98.1× |
| Render 120f **default (1 worker)** median (manual 34.0s / 32.4s) | 36283.4 ms (w4) | 33206.5 ms | 1.09× vs base w4 | 91.5× |
| Render 120f explicit w1 wall (manual) | — | 38541 ms (elapsed 38516) | — | — |
| Render 24f w1 wall (scaling) | 8605.73 ms | 9053.62 ms | **0.95× (slower)** | 105.2× |
| Render 24f w2 wall (scaling) | 8359.10 ms | 9043.17 ms | 0.92× | 108.2× |
| Render 24f w4 wall (scaling script) | 12028.94 ms | 9573.72 ms | 1.26× (noisy) | 79.6× |
| Render 24f w8 wall (scaling) | 11989.74 ms | 16727.97 ms | 0.72× | 139.5× |

Additional final metrics:

- Doctor mean/min/max: 104.43 / 98.21 / 110.13 ms (baseline 307.85 / 284.81 / 330.61 ms). Doctor
  improvement comes from parallel ffmpeg/CEF/backend probes and avoiding `ldd` when worker probe
  succeeds; it is startup-only, not render throughput.
- Preview 3f final: first PNG 1203.3 ms, last PNG 1872.1 ms, tail 164.3 ms, worker
  `render_ms=1816`; warm 1/2 walls 2189.0/2160.1 ms; single frame 0 1360.3 ms.
- Worker probe final: `worker_init_ms` median 164.8 ms, `tab_load_and_bridge_ms` 192.7 ms,
  `tab_ready_ms` 357.2 ms, `frame_render_to_ready_ms` 804.1 ms, `frame_ready_ms` 1161.4 ms,
  returncodes `[0,0,0]`, no errors.
- 24f w4 rechecks after the benchmark (3 runs, `--workers 4`): reported elapsed
  10094 / 12466 / 10784 ms (wall about 10.1–12.5 s), all 240439 bytes.

### 6.3 100× assessment (not achieved)

**100× is not achieved on any path, and is not achievable on this host with the current CPU
SwiftShader renderer.** The dominant cost is the WebGL2 fragment shader: a 96-step raymarch per
pixel at 1280×720 (plus halo accumulation and lighting), executed entirely in CPU SwiftShader.
`doctor` reports `backends: ["cpu-swiftshader"]` and no GPU devices; `--workers` beyond 1–2 only
adds tab/shm/CPU contention (measured: 24f w1 ~9.1 s, w8 ~16.7 s). A 100× target for 120f w4
would require ~0.36 s for 120 frames (~0.003 s/frame), versus ~0.28–0.30 s/frame measured at
best, so the render path is compute-bound by roughly the same 95% raymarch work in baseline and
final. The optimizations in this change set reduce startup/teardown and orchestration overhead
(doctor 2.88×, preview cold ~1.17×, worker launch→ready ~1.08×, 120f w4 ~1.02×), not shader math.
Note also the default-workers change is honest to state: baseline benchmark used explicit `w4`;
final default on CPU SwiftShader is now `w1` (auto max 2 on ≥16 cores). Final default (1 worker)
120f was 33.2 s median versus baseline w4 36.3 s (1.09×), and final explicit w4 was 35.6 s
(1.02×); 24f w1/w2 were slightly slower than baseline within noise. No cherry-picking of workers
changes the conclusion: 100× is not met.

### 6.4 Determinism hashes

- Preview PNGs: final cold/single/warm1/warm2 frames 0,60,119 all have identical SHA-256 hashes,
  and match baseline hashes exactly:
  - frame 0 `7a780365...237f9e8`
  - frame 60 `4cec791d...10dec33`
  - frame 119 `3a6a86a4...0ef500f`
  (file sizes 1400800 / 1418717 / 1416736 bytes, matching baseline).
- MP4 `framemd5` (excluding comment lines):
  - 120f final w4 (`/tmp/opencode/perf-final/baseline-120f-w4.mp4`) vs baseline w4
    (`/tmp/opencode/perf-bench/baseline-120f-w4.mp4`): identical, SHA-256
    `23df5bdf12a97630da5230ddf2afe9c5be4eca2fa005fad03d563419b6114bd2`, 851477 bytes both.
  - 120f final default run 1 vs run 2: identical; explicit w1 vs default: identical.
  - 24f final w1/w2/w8 and baseline w1/w2/w4/w8: identical
    `cf4e6b7bedeaa038a1cc41adc7f0562cc4e2bf8228dabf86801abf9887c89955` (these benchmark runs were
    clean; the later repeated stress sweep in `docs/determinism-investigation.md` found 3/3 w8 and
    3/20 w4 anomalies, showing the bug is probabilistic and not limited to the single w4 run).
  - **CONFIRMED BUG (not a one-off):** the single 24f w4 run inside the full final benchmark
    (`/tmp/opencode/perf-final/scaling/scaling-24f-w4.mp4`) produced a different file
    (256928 bytes vs 240439) and all 24 frame hashes differed (not a frame permutation). Follow-up
    investigation in `docs/determinism-investigation.md` reproduced the anomaly under repeated
    fresh renders: **3/20 w4 anomalies** (sizes 252907 / 246460 / 249082 B vs reference 240439 B),
    **3/3 w8 anomalies**, **0/6 w1**, **0/6 w2**. Signature: decoded-frame cross-correlation shows
    affected tabs are persistently **one frame behind** — each lagging tab's first captured frame is
    correct, subsequent captures contain the previous frame's pixel content, and the tab's final
    frame content is never captured. The preserved benchmark anomaly shows the exact same signature
    (two lagging tab chains). x264/ffmpeg is deterministic given identical input, and S-08 temp-path
    collision was ruled out as the cause (direct same-output S-08 collision gives a distinct
    `EncoderFailed` rc=12 / corrupt-MP4 signature). Probable code path by inspection:
    `FrameStepper::on_paint` accepts an untagged stale `OnPaint` as the requested frame and
    `js-bridge/render-bridge.js::seekFrame` signals ready at rAF start rather than confirmed paint.
    The bug remains present in the current binary; fix belongs in the worker paint-to-frame
    handshake (`stepper.rs`, `client.rs`, `js-bridge/render-bridge.js`). See
    `docs/determinism-investigation.md` for the full evidence, reproducer, and proposed fix.

---

## 7. Fixed-Bug Property Tests

`docs/audit-fixed-bugs-invariants.md` defines F-01..F-11. The new `fixed_bug_properties.rs` suites
cover them and pass in the normal suite:

| Area | Passing tests | Count |
|---|---|---:|
| core | F-01 security default-deny/loopback/metadata (3 tests), F-02 worker protocol version, F-04 malformed commands | 5 |
| runtime | F-02 legacy/mismatch version, F-03 malformed/truncated progress, F-04 NDJSON command write, F-05 preview read-error cleanup, F-06 exact preview write count, F-08 invalid FrameReady claims, F-10 probe version/malformed output | 10 passed, 1 ignored |
| encoder | F-07 failed PNG publish/abort, F-09 ffmpeg flush error no rename | 2 |
| mcp | F-11 invalid job no mutation, terminal status immutable | 2 |
| cli | F-01 CLI metadata/loopback denial, F-06 preview exact write count, F-10 doctor probe version | 4 |
| **Total** | | **23 passed + 1 ignored** |

The one ignored real gap is
`crates/runtime/tests/fixed_bug_properties.rs::known_gap_f03_invalid_utf8_line_reports_line_number_and_preview`:
`read_line` returns `InvalidData` for invalid UTF-8 before parsing, so the `InternalError` lacks
the line number and ≤160-char payload preview promised for other malformed lines. This is a real
UTF-8 gap, kept ignored/documented rather than silently claimed fixed.

Worker baseline/regression tests also pass: 6 passed (flags guardrail, shm fstat/slot writes,
stepper stray-paint model, 80/150 ms retry cadence, per-state timeout messages, terminal
monotonicity/bridge parsing).

---

## 8. Invariant Summary and S-01..S-14 Status

From `docs/invariant-proofs.md`: **44 invariants** (I-01..I-44), **29 passing invariant tests**
(new files: core 12, runtime 5, encoder 5, mcp 3, cli 4), **13 ignored counterexample reproducers**
(core 2, runtime 6, encoder 4, mcp 1), **12 confirmed S-xx** counterexamples, plus 2 unresolved
inspection gaps. Overall invariant status: 17 proved-and-tested, 9 proved-by-inspection,
12 counterexample-confirmed, 6 gap-unresolved.

| ID | Status | Note |
|---|---|---|
| S-01 | confirmed | Global `waitpid(-1)` reaps unrelated child status (`runtime/implicit` ignored repro) |
| S-02 | confirmed | MCP preview timeout leaks SIGTERM-ignoring worker/capacity |
| S-03 | confirmed | `PreviewWritten` path not revalidated against allowed_dir; MCP may return/read escaped path |
| S-04 | confirmed | Unknown `TabReady` accepted; job hangs until cancel |
| S-05 | confirmed | Render accepts worker omitting `WorkerReady`; preview has no handshake |
| S-06 | confirmed | `StructuredError` wire `exit_code` can contradict `code` (exit-code bypass) |
| S-07 | gap-unresolved (inspection) | Unbounded IPC lines/channels (no destructive repro committed) |
| S-08 | confirmed | Concurrent same-output `FfmpegPipe` temp path collision |
| S-09 | confirmed scope gap | Additional cloud metadata endpoints (e.g. `100.100.100.200`) not blocked |
| S-10 | confirmed | Preview blocks on open progress pipe after `Completed` (no read deadline) |
| S-11 | gap-unresolved (inspection) | HashMap iteration chooses arbitrary fatal exit status with multiple tabs |
| S-12 | confirmed (sink) / gap (worker) | `PngSink::finish` accepts incomplete target set; worker preview fallback inspection |
| S-13 | confirmed | fd 2 not staged as collision source; stdout redirected to progress IPC source |
| S-14 | confirmed (ordering/wait) / gap (EINTR) | `FfmpegPipe` accepts duplicate/out-of-order frames; finish has no child wait timeout; stderr drain lacks EINTR retry |

All passing invariant tests pass in the normal suite; the 13 confirmed reproducers remain
`#[ignore]` and are expected to fail when run with `-- --ignored` (as documented in
`docs/invariant-proofs.md`). They are not part of the normal green suite.

---

## 9. Residual Gaps / Next Actions

1. **Clippy gate: resolved.** The 9 test-file lint violations were fixed by `lint-fixer`; the exact
   `cargo clippy --workspace --all-targets --locked -- -D warnings` gate now passes (exit 0).
2. **Determinism bug (CONFIRMED — fix required):** the 24f multi-worker anomaly is a real
   worker/JavaScript-bridge paint-handshake bug (per-tab persistent one-frame lag; 3/20 w4, 3/3 w8,
   0/6 w1, 0/6 w2; S-08 ruled out). See `docs/determinism-investigation.md` for evidence, minimal
   reproducer, and proposed fix: make paint capture frame-generation-aware in
   `crates/cef-worker/src/stepper.rs` / `client.rs`, strengthen the commit barrier in
   `js-bridge/render-bridge.js::seekFrame`, reduce speculative begin-frame traffic in
   `FrameStepper::tick`, and add repeat-stress content-comparison regression coverage.
3. **Confirmed S-01..S-14 gaps (12+ invariant counterexamples):** prioritize
   security/correctness items S-03 (MCP/path revalidation), S-06 (exit_code deserialization),
   S-08/S-12/S-14 (encoder temp/incomplete finish/frame sequence), S-01/S-02/S-10/S-13 (process
   reaping, timeout cleanup, fd staging), S-05/S-04 (handshake/tab validation), S-09/S-07/S-11.
   The 13 ignored reproducers (12 confirmed S-xx + 1 UTF-8 gap) remain expected-fail with
   `-- --ignored`.
4. **Real UTF-8 error-context gap:** `read_line` invalid UTF-8 lacks line number/preview
   (ignored repro in runtime fixed_bug_properties); add byte-oriented reader with UTF-8
   validation and bounded line length (also addresses S-07).
5. **100× performance:** not reachable on CPU SwiftShader (96-step raymarch dominates ~95%;
   no GPU devices available). To approach it requires GPU backend hardware/rendering path
   (Vulkan/EGL on real GPU) or a fundamentally different shader/raster approach; further CLI/worker
   micro-optimizations (doctor 2.88× already) cannot close a 35–100× gap.
6. **Worker/GPU environment:** `has_nvenc=true` is only a binary probe; actual NVENC path remains
   unverified without an NVIDIA GPU. GPU backends listed only when `/dev/dri/renderD128` or
   NVIDIA device nodes exist.

---

## 10. Final Verdict

- **Functional integration:** **PASS** — `cargo fmt --check`, exact clippy gate, all normal tests
  (`75 passed, 14 ignored, 0 failed` workspace + `6 passed` worker), E2E smoke (deterministic
  previews + 16-frame MP4 ×2), and doctor (`ok: true`) all pass. (Release builds were verified by
  the previous `verifier` and not re-run.)
- **Exact lint gate:** **PASS** — `CEF_PATH="$PWD/.cef/linux64" cargo clippy --workspace
  --all-targets --locked -- -D warnings` exits 0 with no warnings after `lint-fixer` fixed the 9
  test-file lints.
- **Performance:** **100× NOT ACHIEVED** — best path is doctor at ~2.88× (still 34.7× short of
  100×); 120f w4 render is ~1.02×, preview ~1.17×, worker probe ~1.06×. CPU SwiftShader raymarch
  (~95% of render) and absent GPU are the ceiling. (Benchmark tables preserved from previous
  verifier, not re-run.)
- **Determinism:** **CONFIRMED BUG** — normal single-worker runs and previews are byte-identical,
  but multi-worker renders have a real stale-frame capture bug (per-tab persistent one-frame lag):
  3/20 w4 anomalies, 3/3 w8, 0/6 w1, 0/6 w2; S-08 temp collision ruled out. See
  `docs/determinism-investigation.md`.
- **Overall:** **NOT FULLY GREEN** — functional tests, E2E smoke, doctor, fmt, and the exact lint
  gate pass, but the 100× performance target is unmet, the multi-worker determinism stale-frame bug
  is confirmed and unfixed, and 12+ invariant counterexamples (12 confirmed S-xx plus the real UTF-8
  gap, with additional inspection gaps S-07/S-11 and S-12/S-14 partial gaps) remain open.
