# Determinism Investigation: 24f w4 ORBITAL BLOOM Anomaly

**Repository:** `/root/.t3/projects/cef-rs`  
**Epic / cell:** `cell--me9yi-mxtfvpeup8h` / `cell--me9yi-mxtky4atu5x`  
**Agent:** `determinism-investigator`  
**Date:** 2026-12-18  
**Scope:** Investigation only. Only this file (`docs/determinism-investigation.md`) was created/modified in
the repository. No production source, `Cargo.toml`, tests, `artifacts/`, `target/`, `.cef/`, or
`js-bridge/` files were modified. All temporary outputs are under `/tmp/opencode/`.

---

## 1. Executive Summary / Verdict

**Verdict: REPRODUCED — confirmed real cef-rs determinism bug (stale frame capture / duplicate frames),
not an environmental or benchmark-artifact one-off.**

- 3 of 20 fresh sequential 24f `--workers 4` renders produced a different MP4 (sizes 252907 / 246460 /
  249082 B vs the deterministic reference 240439 B), all with return code 0 and clean stderr.
- A 3/3 reproduction was observed with `--workers 8`; `--workers 1` and `--workers 2` were clean in
  6/6 runs each (lower contention, not proof of immunity).
- Every anomalous MP4 remains a valid 1280x720, 24-frame H.264 stream, but decoded-frame cross-correlation
  against the reference shows **some output frames contain the pixel content of an earlier frame from the
  same tab**; the corresponding intended frame content is missing. Each such tab is persistently **one
  frame behind** for the rest of the run: its first frame is correct, every subsequent captured frame
  carries the previous frame's content, and its last frame is never captured.
- The preserved original anomaly (`/tmp/opencode/perf-final/scaling/scaling-24f-w4.mp4`, 256928 B) shows
  the exact same signature: two tabs permanently one frame behind.
- The encoder is deterministic given identical input (`ffmpeg`/x264 SEI options identical, including
  `threads=12 lookahead_threads=2`; 17/20 runs are byte-identical to the reference). The small per-pixel
  differences on otherwise-correct frames (and the +5% to +9% size change) are consistent with x264's
  lookahead/mbtree/CRF rate-control being perturbed globally by the stale duplicate frames, not with x264
  RNG non-determinism.
- Temp-path collision (S-08) was ruled out as the cause of this anomaly: stress runs used unique output
  paths in a clean directory, and run 1 was the first run. A separate direct S-08 probe (two concurrent
  jobs writing the exact same output path) produced a **distinct** failure signature (one job rc=12
  `EncoderFailed` with ffmpeg "Unable to re-open ... output file for shifting data", and a corrupt
  non-decodable final MP4), not a valid 24-frame stale-content MP4.
- Likely source (by inspection; exact scheduler event not instrumented because no production edits were
  allowed): `FrameStepper::on_paint` in `crates/cef-worker/src/stepper.rs` accepts the first `OnPaint`
  received while in `AwaitingPaint` without tying it to the requested seek/commit generation.
  `js-bridge/render-bridge.js::seekFrame` emits `__CEF_FRAME_READY__` at the start of the second
  requestAnimationFrame, not after the paint of that frame is confirmed, and `FrameStepper::tick` emits
  additional `CommitBeginFrame` / `FallbackInvalidate` external begin frames while seeking/awaiting paint.
  A delayed paint from the previous frame can therefore be captured as the new frame; the real new paint
  then lands in the next frame's `AwaitingPaint` window, sustaining a one-frame lag.

---

## 2. Environment / Artifacts

| Item | Value |
|---|---|
| Host | Linux 6.8.0-155-generic x86_64, 8 vCPU Xeon E5-2630 v4 @ 2.20 GHz, 15.62 GiB RAM |
| Renderer binary | `target/release/cef-rs-renderer` (7331232 bytes, built 2026-12-18 21:43; default workers=1, `--workers 4` passed explicitly) |
| CEF | 158.0.7, `.cef/linux64`, backend `cpu-swiftshader` |
| FFmpeg | 6.1.1-3ubuntu5, libx264 core 164 r3108 |
| Scene | `artifacts/creative-06ee857/index.html` (ORBITAL BLOOM; deterministic shader uses only `frame / fps`, no wall-clock) |
| Reference output | `240439` bytes, SHA-256 `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec`, framemd5 SHA-256 `cf4e6b7bedeaa038a1cc41adc7f0562cc4e2bf8228dabf86801abf9887c89955` |
| Preserved original anomaly | `/tmp/opencode/perf-final/scaling/scaling-24f-w4.mp4`, `256928` bytes, SHA-256 `f8befb387790fbb2b2e66491369b93037c74bdc9dadc5a21a4a2016ce6a5893b`, framemd5 SHA-256 `71e9eacfdc641ca2326674e495f57f3a03b3bbb7ad8c273a1ccf68b4fc21521a` |
| Temp workspace | `/tmp/opencode/det-stress/` (stress outputs, decoded RGB, scripts, logs) |

`temp_output_path_for` (`crates/encoder/src/ffmpeg_pipe.rs:53`) derives the temp path solely as
`<same-dir>/.<output-file-name>.tmp.mp4`. The benchmark script (`scripts/perf-benchmark.py`) writes
unique output names (`baseline-{total_frames}f-w{workers}.mp4`, `scaling/scaling-{scaling_frames}f-w{w}.mp4`)
sequentially and `run_render` unlinks only the final output (not a `.tmp` sibling), so sequential scaling
runs do not share a temp path. This was confirmed empirically in section 5.

---

## 3. Methodology

1. **Preserved-anomaly analysis without re-running:** compared the preserved 24f w4 anomaly against the
   clean reference using `ffprobe`, x264 SEI string extraction (`strings`), `ffmpeg -f framemd5`, and
   decoded-frame cross-correlation. Decoded both to `rgb24` raw and computed full-resolution / 4x-downsampled
   mean-absolute-difference (MAD) matrix of every anomaly frame against every reference frame.
2. **Repeated stress:** 20 sequential fresh renders with the exact requested command, unique output path
   per run, recording wall elapsed, reported `elapsed_ms`, return code, file size, SHA-256, framemd5 hash,
   frames decoded, and full stderr. Command per run:
   ```bash
   ./target/release/cef-rs-renderer render \
     --allow-file-root "$PWD/artifacts/creative-06ee857" \
     --url "file://$PWD/artifacts/creative-06ee857/index.html" \
     --width 1280 --height 720 --fps 24 --total-frames 24 --workers 4 \
     --output /tmp/opencode/det-stress/run_N.mp4 \
     --cef-dir "$PWD/.cef/linux64" --progress-format none --overwrite --json
   ```
3. **Worker-count sweep:** 6 runs `--workers 1`, 6 runs `--workers 2`, 3 runs `--workers 8` (same command
   otherwise) to check whether the race is multi-tab/contention-specific.
4. **Concurrent probes (S-08):** pairs of concurrent 24f w4 renders:
   - same basename `out.mp4` in different directories (`conc/A/out.mp4` || `conc/B/out.mp4`);
   - different basenames in the same directory (`conc/C/a.mp4` || `conc/C/b.mp4`);
   - exact same output path (`conc/D/out.mp4` || `conc/D/out.mp4`).
5. **Source inspection:** `crates/encoder/src/ffmpeg_pipe.rs::temp_output_path_for`, `scripts/perf-benchmark.py`
   output/temp handling, `crates/runtime/src/orchestrator.rs` dispatch/reorder/shm path,
   `crates/cef-worker/src/client.rs` render handler, `crates/cef-worker/src/stepper.rs`,
   `js-bridge/render-bridge.js` seek/commit barrier.

Each anomalous MP4 was decoded to RGB and every output frame was matched against all 24 clean reference
frames by MAD. A match to a different reference index with a MAD comparable to the encoding-noise floor
(~0.5–0.9) while the same-index MAD is much larger (1.6–6.6) identifies the carried content frame.

---

## 4. Raw Stress Run Table (20 × 24f, w4)

Reference row (clean): `240439 B`, SHA-256 `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec`.
All runs returned rc=0, `ok:true`, `workers_used:4`, and had identical stderr content (3 standard CEF
OOM/DBus warnings; no non-standard lines). Full logs are in `/tmp/opencode/det-stress/run_NN.{stdout,stderr}`.

| run | elapsed_ms | size | sha256 | result |
|---:|---:|---:|---|---|
| 1 | 9864.3 | 252907 | `36857c5f6d5549a184923825fdc09ee0b6cc501bd1e2d3b751ba0a9d31ef8a1b` | **ANOMALY** |
| 2 | 8789.3 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 3 | 9502.7 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 4 | 9410.0 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 5 | 9571.1 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 6 | 12903.1 | 246460 | `9c40fc009c3bb72a985cffe986d0ebe4e0ea02c2ee792a28cd9467b8e4c328f6` | **ANOMALY** |
| 7 | 9598.4 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 8 | 9173.8 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 9 | 8995.8 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 10 | 8754.7 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 11 | 9197.8 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 12 | 9416.3 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 13 | 9534.8 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 14 | 8925.9 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 15 | 9479.2 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 16 | 9666.6 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 17 | 9016.3 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 18 | 9110.5 | 249082 | `2a471684ac05d378393effabd0e1f569ca117405a381d7e185cfe0a7f68a5e16` | **ANOMALY** |
| 19 | 8874.5 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |
| 20 | 9611.8 | 240439 | `03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec` | match |

Observed anomaly rate: **3/20 (15%)** at w4. Note run 1 was the first run in a fresh output directory
with start loadavg 0.25 and still produced an anomaly, so neither output/temp-path reuse nor high system
load is required (run 6, start loadavg 6.23, also elongated to 12903 ms; run 18, start loadavg 8.70, was
normal duration 9110 ms). Anomaly does not correlate reliably with elapsed time.

### 4.1 Worker-count sweep

| workers | runs | anomalies | sizes | notes |
|---:|---:|---:|---|---|
| 1 | 6 | 0/6 | all 240439 | exact reference SHA/framemd5 |
| 2 | 6 | 0/6 | all 240439 | exact reference SHA/framemd5 |
| 4 | 20 | 3/20 | 252907, 246460, 249082 | stale-frame chains (section 4.2) |
| 8 | 3 | 3/3 | 262122, 254570, 254844 | multi-chain stale frames |

The anomaly is strongly associated with multi-tab contention (w8 3/3), but the underlying stale-paint
handshake is a tab-state/race property and should not be assumed impossible at w1/w2 from a small sample.
No exact output was reused across these runs; each output path was unique.

---

## 5. Frame-Hash / Content Analysis

### 5.1 Decoded frame hashes

- Clean reference: 24 frames, framemd5 aggregate SHA-256 `cf4e6b7b...87c89955`.
- Original anomaly `scaling-24f-w4.mp4`: 24 frames, 1280x720 yuv420p H.264 High, duration 1.0 s,
  framemd5 aggregate SHA-256 `71e9eacf...fc21521a`; **all 24 decoded frame hashes differ** from reference.
- Reproduced anomalies 1/6/18 framemd5 aggregate hashes:
  `528de582...63b05a20`, `5ee9bc7c...a855b66`, `0d414925...44c00862d`.
- x264 SEI options are byte-for-byte identical between original anomaly and clean reference, including
  `threads=12 lookahead_threads=2 sliced_threads=0 ... stitchable=1 ... open_gop=0 ... crf=18.0`.
  Packet PTS order is normal 0..23; this is not a container/order metadata issue.
- Per-frame MAD (RGB24):
  - Clean run vs reference: **0.000** on every frame (byte-identical MP4).
  - Anomalous run vs reference on correctly matched content frames: MAD ~0.2–0.9 (max byte diff up to
    ~25–50); this reaches every frame including frame 0. Because x264 has `rc_lookahead=30` and `mbtree=1`,
    a stale/duplicate later frame changes global rate-control decisions and slightly changes the encoding
    of all frames. Frame 0's pixels therefore differ even though its content frame is correct.
  - Stale frames have same-index MAD 1.6–6.6 (and up to large max diffs) but match a different earlier
    reference frame at MAD ~0.5–0.9, proving the decoded **content itself** was stale/duplicated.

### 5.2 Content mapping (output frame → source content frame)

Original anomaly (`perf-final/scaling/scaling-24f-w4.mp4`):

```
mapping: [0, 1, 2, 3, 4, 5, 1, 2, 8, 9, 6, 10, 7, 12, 14, 15, 11, 16, 13, 18, 20, 21, 17, 22]
stale outputs: 6→1, 7→2, 10→6, 11→10, 12→7, 13→12, 16→11, 17→16, 18→13, 19→18, 22→17, 23→22
missing content frames: 19, 23; duplicated content: 1, 2
```

This decomposes into two persistent one-frame-lag tab chains:

- chain A outputs: 1 (content 1 correct), then 6←1, 10←6, 11←10, 16←11, 17←16, 22←17, 23←22;
  true content 23 never captured.
- chain B outputs: 2 (content 2 correct), then 7←2, 12←7, 13←12, 18←13, 19←18;
  true content 19 never captured.

Reproduced w4 anomalies show the same structure on one tab each:

- run 1: `mapping [0,1,2,3,4,5,6,2,8,9,10,7,11,13,14,15,12,16,18,19,20,17,21,23]`
  — stale outputs 7←2, 11←7, 12←11, 16←12, 17←16, 21←17, 22←21; missing content 22; duplicate 2.
- run 6: `mapping [0,1,2,3,4,5,2,7,8,9,6,10,12,13,14,11,15,17,18,19,16,20,22,23]`
  — stale outputs 6←2, 10←6, 11←10, 15←11, 16←15, 20←16, 21←20; missing content 21; duplicate 2.
- run 18: `mapping [0,1,2,3,4,5,2,7,8,6,10,9,12,13,11,14,16,17,18,15,19,21,22,23]`
  — stale outputs 6←2, 9←6, 11←9, 14←11, 15←14, 19←15, 20←19; missing content 20; duplicate 2.

w8 anomalies show one to two lagging chains per run (e.g., run 1 has chains starting at content 6 and 4;
run 3 has chains starting at content 3 and 2), confirming this is a per-tab phase-lag race rather than a
specific frame-index bug.

In every chain, the lagging tab's first captured frame is correct; the second and all subsequent frames
capture the previous frame's content, and the final frame's real content is lost. This is the classic
signature of accepting a queued/previous-frame `OnPaint` as the requested frame and then permanently
remaining one compositor paint behind.

---

## 6. Concurrent / S-08 Probes

| scenario | outputs | rc | size | result |
|---|---|---:|---:|---|
| same basename `out.mp4`, different dirs | `conc/A/out.mp4`, `conc/B/out.mp4` | 0, 0 | 240439, 240439 | both clean reference SHA/framemd5 |
| different basenames, same dir | `conc/C/a.mp4`, `conc/C/b.mp4` | 0, 0 | 255503, 240439 | `b` clean; `a` **stale-frame anomaly** (chain 7←1, 11←7, 12←11, 16←12, 17←16, 21←17, 22←21; missing 22) |
| exact same output path | `conc/D/out.mp4` written by both | 12, 0 | final file 255214 (corrupt) | ffmpeg `Unable to re-open .out.mp4.tmp.mp4 output file for shifting data` / `Error writing trailer: No such file or directory`; final MP4 has `nb_streams=0` (invalid `mvhd` time scale), 0 decodable frames |

- Same basename in different dirs is safe for temp paths (each dir has its own `.out.mp4.tmp.mp4`).
- Same dir + different basenames has distinct temp paths; this pair still produced one stale-frame anomaly
  under concurrent CPU load, further separating the stale-paint bug from temp-path collision.
- Same output path does reproduce S-08's shared temp collision, but its behavior (encoder failure rc=12,
  ffmpeg reopen/trailer error, corrupt non-decodable MP4) is completely different from the observed
  deterministic 24-frame stale-content anomaly.
- Conclusion: **S-08 is a separate confirmed encoder bug and is not the cause of the 24f w4 determinism
  anomaly.** Output-path/temp-path reuse is ruled out for the benchmark anomaly (unique paths, first run
  in a clean dir also reproduced it).

---

## 7. Confirmed vs Suspected Cause

### Confirmed behaviorally

1. The renderer/worker occasionally writes a frame into the encoder sequence whose content belongs to an
   earlier frame of the same tab, dropping the intended frame and leaving exactly one frame per anomaly
   chain missing. Affected tabs are persistently one frame behind.
2. This happens at rc=0 with no error/protocol violation and produces a valid MP4, so frame-content
   correctness is not validated anywhere in the pipeline (`FfmpegPipe` only checks geometry/length;
   orchestrator checks slot ownership/order of frame indices, not paint content).
3. Encoder, container, and CEF/SwiftShader shader math are deterministic given identical frame content:
   17/20 w4 runs and all 12 w1/w2 sweep runs are byte-identical to the reference; x264 SEI options match.
4. Anomaly frequency rises sharply with tab concurrency (3/20 w4, 3/3 w8, 1 anomaly in a concurrent pair),
   consistent with a timing/paint-pipeline race.

### Probable code path by inspection (exact triggering paint event not directly traced)

- `js-bridge/render-bridge.js::seekFrame` draws/renderFrame, calls `glContext.finish()`, then logs
  `__CEF_FRAME_SEEKED__:<frame>` and awaits two native `requestAnimationFrame` callbacks; the first rAF
  callback logs `__CEF_FRAME_COMMIT__:<frame>` and the second resolves. Those callbacks mark the *start*
  of compositor frames, not confirmed delivery of the paint carrying this frame's pixels. `__CEF_FRAME_READY__`
  can therefore race with an earlier still-queued `OnPaint` from the previous frame.
- `crates/cef-worker/src/stepper.rs::FrameStepper::on_paint` accepts the first `OnPaint` delivered while
  state is `AwaitingPaint { frame, slot_id }` and immediately writes that buffer to the assigned shm slot
  and emits `FrameReady`. There is no paint generation/token tying the `OnPaint` to the requested frame;
  a delayed paint of the previous frame is indistinguishable from the requested frame's paint.
- `FrameStepper::tick` (`crates/cef-worker/src/stepper.rs`) sends extra `CommitBeginFrame` while `Seeking`
  after the 80/150 ms retry cadence and `FallbackInvalidate` (`send_external_begin_frame`) while
  `AwaitingPaint`. Under multi-tab CPU contention these speculative external begin frames increase the
  number of in-flight compositor frames/paints, making a stale `OnPaint` landing in the next frame's
  `AwaitingPaint` window more likely. Once that happens, the tab stays one paint behind, so each subsequent
  capture is the previous frame's content.
- `crates/cef-worker/src/client.rs::WorkerRenderHandler::on_paint` simply forwards every paint buffer to
  `FrameStepper::on_paint`; there is no timestamp/sequence check before capture.

### Ruled out

- **x264 / ffmpeg thread nondeterminism:** normal repeated runs are byte-identical; x264 SEI options are
  identical across anomaly and reference; frame-content mapping (not just hash jitter) proves input frames
  differ. Global pixel drift on correct frames is explained by x264 lookahead/mbtree reacting to the stale
  frames.
- **Temp-path/output-path reuse / S-08:** unique outputs, first run in fresh directory reproduced it;
  direct S-08 collision gives a different failure signature.
- **Benchmark script artifact:** the script's output names are unique and sequential; its `.tmp` leftovers
  are not shared; the preserved scaling output came from a single sequential invocation. (Note: script
  does not clean stale `.tmp` siblings, but that cannot cause this stale-frame signature.)
- **High system load alone:** run 1 started at loadavg 0.25 and still anomalized; load/concurrency affects
  probability, not the defect class.
- **Shader/scene nondeterminism:** scene uses only `frame / fps`; clean w1/w2 and 17/20 w4 runs are
  byte-identical; the scene bridge/scene preview PNG hashes are stable.

---

## 8. Minimal Reproducer

Run repeated fresh 24f w4 renders to unique outputs and compare against the reference hash
(`03d3a85f...` / 240439 B); on this host 3/20 failed at w4, and 3/3 at w8:

```bash
SCENE="$PWD/artifacts/creative-06ee857"
for i in $(seq 1 20); do
  ./target/release/cef-rs-renderer render \
    --allow-file-root "$SCENE" --url "file://$SCENE/index.html" \
    --width 1280 --height 720 --fps 24 --total-frames 24 --workers 4 \
    --output "/tmp/opencode/det-stress/repro_$i.mp4" \
    --cef-dir "$PWD/.cef/linux64" --progress-format none --overwrite --json \
    >/tmp/opencode/det-stress/repro_$i.out 2>/tmp/opencode/det-stress/repro_$i.err
  s=$(stat -c %s "/tmp/opencode/det-stress/repro_$i.mp4")
  h=$(sha256sum "/tmp/opencode/det-stress/repro_$i.mp4" | cut -d' ' -f1)
  echo "$i size=$s sha256=$h $([ "$h" = 03d3a85f2dde18686aef576a0878d0a94178b64b264f98df3c7debb43fa665ec ] && echo clean || echo ANOMALY)"
done
```

To classify an anomaly: decode both MP4s to `rgb24` (`ffmpeg -i file.mp4 -f rawvideo -pix_fmt rgb24 out.rgb`)
and for each output frame `i` compute MAD against all 24 reference frames; a stale frame matches a
different index `j != i` at MAD ~0.5–0.9 while same-index MAD is ~1.6–6.6. Or simply `--workers 8` makes
the reproduction near-deterministic (3/3 in this investigation).

The full scripts used are at `/tmp/opencode/det-stress/stress.py`, `sweep.py`, and `concurrent.py`.

---

## 9. Proposed Fix (no source edits made here)

Primary fix must make paint capture frame-generation-aware; do not rely on timing alone.

1. **`crates/cef-worker/src/stepper.rs::FrameStepper::on_paint` + `crates/cef-worker/src/client.rs::WorkerRenderHandler::on_paint`**
   - Introduce a per-tab paint/seek epoch that is advanced on every `assign_frame`/`start_frame`.
   - Only accept an `OnPaint` that is provably associated with the current frame's request (e.g., require
     a paint after the current frame's commit acknowledgment / a frame-token sentinel rendered into the
     captured buffer or a CEF frame-id callback). Ignore/drop paints with a stale generation instead of
     writing them to the shm slot and emitting `FrameReady`.
   - Consider rejecting a captured paint that matches the previous frame's token when the frame request
     is known to require a new commit (while allowing legitimate static-hold frames).
2. **`js-bridge/render-bridge.js::seekFrame`**
   - Strengthen the commit barrier: `__CEF_FRAME_READY__:<frame>` must be emitted only after the
     compositor has actually committed/painted the frame's new content, not merely after two rAF starts.
     Include the monotonically increasing seek/frame token in `SEEKED`/`COMMIT`/`READY` logs and make the
     stepper reject ready/commit messages with a token that does not match the in-flight frame.
   - Ensure `glContext.finish()` and DOM/font synchronization happen before that token is emitted.
3. **`crates/cef-worker/src/stepper.rs::FrameStepper::tick`**
   - Stop speculative `CommitBeginFrame` while in `Seeking` before the bridge reports `SEEKED` for the
     current frame, and bound/remove `FallbackInvalidate` extra external begin frames while `AwaitingPaint`
     (or drain stale paints after a fallback) so queued pre-seek compositor frames cannot produce an
     `OnPaint` that gets attributed to the newly assigned frame.
4. **Regression coverage (test worker can own; this worker did not touch tests):**
   - Add a worker/stepper model or integration test that injects a stale `OnPaint`/commit ordering and
     asserts no `FrameReady` is emitted for mismatched content/epoch.
   - Add a repeat-stress determinism check (e.g., N≥20 repeated 24f w4 renders or at least repeated
     multi-tab static/moving scene renders) comparing decoded frame content, not only MP4 size/hash, so
     stale-frame duplication is caught. `scripts/perf-benchmark.py` already records per-run output; it
     could optionally flag non-reference `framemd5`/content duplicates.

`FfmpegPipe` sequence validation (I-30/S-14) would help detect duplicate/out-of-order frame indices at the
encoder boundary, but it cannot detect content duplication while indices 0..23 are ascending; the worker
paint handshake fix is required for correctness.

---

## 10. Residual Risk

- The exact scheduler event that first flips a tab into one-frame lag was not traced with instrumentation
  because production source instrumentation and edits were out of scope. The stale-content behavior,
  per-tab persistent lag chains, and encoder determinism are directly demonstrated by decoded-frame
  evidence; the code-path explanation above is inspection-based.
- w1 and w2 were clean in 6 runs each, but the defect is a tab-level paint race and may occur rarely at
  lower worker counts; do not treat w1/w2 as guaranteed safe based on small samples.
- The benchmark run in `docs/final-verification.md` was one of the anomalous runs; the earlier "one-off
  under high load" explanation is superseded: the rate is ~15% at w4 and near-certain at w8 on this host.
- S-08 (shared temp file collision for concurrent same-output jobs) remains a separate confirmed issue
  that can corrupt/fail outputs; it is not fixed here.
- No production code was changed, so the bug remains present in the current binary until the paint
  handshake fix and regression stress test are implemented.

---

## 11. Final Verdict

**REPRODUCED (real bug, not environmental/benchmark artifact).** The 24f w4 determinism anomaly is caused
by cef-rs-worker occasionally attributing a stale/previous-frame `OnPaint` to the next frame (per-tab
persistent one-frame lag), producing valid MP4s with duplicated/missing frame content and consequently
different x264 output sizes/hashes. It reproduces at ~15% for w4 and 3/3 for w8, while x264/ffmpeg,
SwiftShader shader math, and temp-path handling are deterministic/not the cause. The fix belongs in the
worker paint-to-frame handshake (`stepper.rs`, `client.rs`, `js-bridge/render-bridge.js`) with a
frame-generation check and reduced speculative begin-frame traffic.
