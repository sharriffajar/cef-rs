//! Multi-process work-stealing chunked rendering orchestrator for CPU backends.
//!
//! Spawns `P` independent `cef-rs-worker` processes (each hosting `T` tabs, typically 1-2 tabs per
//! process so Blink JS/layout overlaps with Viz software compositing without L3 cache thrashing).
//! Each tab owns one persistent Annex-B H.264 encoder configured with a fixed closed-GOP keyframe
//! interval (`open-gop=0:stitchable=1:scenecut=0:repeat-headers=1`) and dynamically pulls fixed-size
//! frame chunks from a shared work-stealing queue. Once all workers finish, a single lossless
//! stream-copy pass (`-c:v copy`) reorders every closed GOP into chronological order and muxes the
//! final faststart MP4 with optional AAC audio and atomic rename.

use crate::orchestrator::{
    append_capture_flags, append_security_flags, emit_terminal, push_opt, resolve_worker_and_cef,
    CancellationHandle, ProgressCallback, RenderSummary, RuntimeContext,
};
use crate::platform;
use crate::platform::shm::ShmAttachment;
use crate::shm_pool::{ShmPool, ShmRegion};
use crate::worker_ipc::{
    ipc_line_too_long_error, is_clean_teardown_ipc_error, parse_worker_message_bytes,
    read_bounded_ipc_line, spawn_worker, worker_ipc_read_error, BoundedLine, WorkerProcess,
    WorkerSpawnSpec, MAX_IPC_LINE_BYTES,
};
use cef_rs_core::{
    CaptureConfig, CaptureMode, EncoderPreset, EncodingConfig, ErrorCode, PixelFormat,
    ProgressEvent, ProgressEventKind, RenderBackend, RenderJob, RenderResult, StructuredError,
    WorkerCommand, WorkerMessage, WORKER_PROTOCOL_VERSION,
};
use cef_rs_encoder::{
    detected_hw_encoder, mux_h264_gop_buffers_to_mp4, mux_h264_worker_streams_to_mp4,
    FastH264Encoder, FfmpegPipe, FfmpegPipeConfig, FfmpegSpawnOptions,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Number of SHM slots per tab (3 slots = 100% overlap between Chromium paint and FFmpeg write).
const SLOTS_PER_TAB: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkSpec {
    pub chunk_idx: usize,
    pub start_frame: u32,
    pub frame_count: u32,
}

/// Computes deterministic ordered frame chunks covering `0..total_frames` together with the max
/// closed-GOP size `gop_frames`.
///
/// When `allow_variable_chunks` is false (fixed-`-g` FFmpeg stream), all non-final chunks share
/// `gop_frames`. When true (in-process `FastH264Encoder`, which resets GOP per chunk), chunk sizes
/// taper smoothly from larger body chunks (fewer I-frames, tighter compression) down to small tail
/// chunks so all parallel workers finish together with minimal tail drain.
pub fn plan_chunks(total_frames: u32, fps: u32, workers: usize) -> (Vec<ChunkSpec>, u32) {
    plan_chunks_with_tapering(total_frames, fps, workers, false)
}

/// Returns true when at least one Linux DRM render node (`/dev/dri/renderD128..135`) exists.
/// On headless cloud/container NVIDIA hosts without `/dev/dri`, Linux DMA-BUF capture is
/// deterministically unavailable and `CaptureMode::Auto` resolves directly to `CaptureMode::Cpu`
/// (GPU-accelerated rendering + `CpuOnPaint` YUV420p readback + NVENC) without wasting a restart.
#[cfg(target_os = "linux")]
pub fn linux_dri_render_nodes_present() -> bool {
    (128..136).any(|n| Path::new(&format!("/dev/dri/renderD{n}")).exists())
}

#[cfg(not(target_os = "linux"))]
pub fn linux_dri_render_nodes_present() -> bool {
    true
}

/// Resolves `CaptureMode::Auto` upfront when accelerated shared-texture capture is statically
/// unavailable on the current host (for example, Linux containers without `/dev/dri`), avoiding a
/// redundant worker probe/restart cycle.
pub fn resolve_effective_capture(
    backend: RenderBackend,
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))] mut capture: CaptureConfig,
) -> CaptureConfig {
    #[cfg(target_os = "linux")]
    if backend.is_gpu()
        && capture.capture_mode == CaptureMode::Auto
        && !linux_dri_render_nodes_present()
    {
        capture.capture_mode = CaptureMode::Cpu;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = backend;
    capture
}

pub fn plan_chunks_with_tapering(
    total_frames: u32,
    fps: u32,
    workers: usize,
    allow_variable_chunks: bool,
) -> (Vec<ChunkSpec>, u32) {
    plan_chunks_for_backend(total_frames, fps, workers, allow_variable_chunks, false)
}

pub fn plan_chunks_for_backend(
    total_frames: u32,
    fps: u32,
    workers: usize,
    allow_variable_chunks: bool,
    is_gpu: bool,
) -> (Vec<ChunkSpec>, u32) {
    if total_frames == 0 {
        return (Vec::new(), 1);
    }
    let workers = workers.max(1) as u32;
    let configured_override = std::env::var("CEF_RS_CHUNK_FRAMES")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&n| n >= 1);

    if !allow_variable_chunks || configured_override.is_some() {
        let default_chunk = if is_gpu {
            fps.clamp(30, 60)
        } else {
            (fps / 2).clamp(15, 30)
        };
        let configured = configured_override.unwrap_or(default_chunk);
        // For short jobs where total_frames < workers * configured, shrink chunks so all workers help.
        let chunk_frames = if total_frames < workers.saturating_mul(configured) {
            total_frames.div_ceil(workers).max(1)
        } else {
            configured
        };

        let mut chunks = Vec::new();
        let mut start = 0u32;
        let mut idx = 0usize;
        while start < total_frames {
            let count = chunk_frames.min(total_frames - start);
            chunks.push(ChunkSpec {
                chunk_idx: idx,
                start_frame: start,
                frame_count: count,
            });
            start += count;
            idx += 1;
        }
        return (chunks, chunk_frames);
    }

    // Guided self-scheduling taper for per-chunk closed-GOP encoders (`FastH264Encoder`):
    // - First ~75%: body_chunk (e.g. 45 frames at 60fps -> fewer I-frames & smaller output)
    // - Next ~15%:  mid_chunk  (e.g. 15 frames at 60fps)
    // - Final ~10%: tail_chunk (e.g. 6 frames -> near-zero worker tail drain!)
    let body_chunk = ((fps * 3) / 4).clamp(24, 45);
    let mid_chunk = (fps / 4).clamp(10, 16);
    let tail_chunk = 6u32;
    if total_frames <= workers.saturating_mul(body_chunk) {
        let uniform = total_frames.div_ceil(workers).max(1);
        let mut chunks = Vec::new();
        let mut start = 0u32;
        let mut idx = 0usize;
        while start < total_frames {
            let count = uniform.min(total_frames - start);
            chunks.push(ChunkSpec {
                chunk_idx: idx,
                start_frame: start,
                frame_count: count,
            });
            start += count;
            idx += 1;
        }
        return (chunks, uniform);
    }

    let body_end = (total_frames as u64 * 75 / 100) as u32;
    let mid_end = (total_frames as u64 * 90 / 100) as u32;
    let mut chunks = Vec::new();
    let mut start = 0u32;
    let mut idx = 0usize;
    let mut max_gop = 1u32;
    while start < total_frames {
        let target = if start < body_end {
            body_chunk
        } else if start < mid_end {
            mid_chunk
        } else {
            tail_chunk
        };
        let count = target.min(total_frames - start);
        max_gop = max_gop.max(count);
        chunks.push(ChunkSpec {
            chunk_idx: idx,
            start_frame: start,
            frame_count: count,
        });
        start += count;
        idx += 1;
    }
    (chunks, max_gop)
}

/// Chooses `(process_count, tabs_per_process)` for `requested_workers` logical workers on CPU.
pub fn plan_worker_topology(requested_workers: usize, chunk_count: usize) -> (usize, usize) {
    plan_worker_topology_for_backend(
        RenderBackend::CpuSwiftShader,
        requested_workers,
        chunk_count,
    )
}

/// Chooses `(process_count, tabs_per_process)` for the given backend.
///
/// - CPU backends default to 1 tab per Chromium process so each worker owns a dedicated
///   `VizCompositorThread` without sibling tabs serializing on software compositing.
/// - GPU backends pack up to 4 tabs per Chromium GPU process and cap default process count at 4
///   so each process owns a single hardware encoder session (safe for consumer NVENC session
///   limits and VRAM) while scaling across multiple Chromium GPU/UI threads.
pub fn plan_worker_topology_for_backend(
    backend: RenderBackend,
    requested_workers: usize,
    chunk_count: usize,
) -> (usize, usize) {
    let target_tabs = requested_workers.clamp(1, 64);
    let configured_tabs = std::env::var("CEF_RS_TABS_PER_PROC")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| (1..=8).contains(&n));
    if backend.is_gpu() {
        let max_tabs_per_proc = configured_tabs.unwrap_or(4).min(target_tabs);
        let max_procs = if configured_tabs.is_some() { 16 } else { 4 };
        let process_count = target_tabs
            .div_ceil(max_tabs_per_proc)
            .clamp(1, max_procs)
            .min(chunk_count.max(1));
        let effective_tabs = target_tabs
            .div_ceil(process_count)
            .clamp(1, max_tabs_per_proc);
        (process_count, effective_tabs)
    } else {
        let target_tabs = target_tabs.min(chunk_count.max(1));
        let tabs_per_proc = configured_tabs.unwrap_or(1);
        let process_count = target_tabs.div_ceil(tabs_per_proc).max(1);
        let effective_tabs = tabs_per_proc.min(target_tabs);
        (process_count, effective_tabs)
    }
}

/// Returns true when the in-process AVX2 `FastH264Encoder` should be used instead of spawning
/// per-worker `ffmpeg` subprocesses (`--preset ultrafast` on opaque `Yuv420p` CPU jobs,
/// overridable via `CEF_RS_FAST_H264=on|off`). GPU jobs with an active hardware encoder (such as
/// NVENC) keep hardware encoding.
pub fn should_use_fast_h264_encoder(encoding: &EncodingConfig, pix_fmt: PixelFormat) -> bool {
    should_use_fast_h264_for_backend(encoding, pix_fmt, RenderBackend::CpuSwiftShader)
}

pub fn should_use_fast_h264_for_backend(
    encoding: &EncodingConfig,
    pix_fmt: PixelFormat,
    backend: RenderBackend,
) -> bool {
    if pix_fmt != PixelFormat::Yuv420p {
        return false;
    }
    if backend.is_gpu() && detected_hw_encoder().is_some() {
        return false;
    }
    match std::env::var("CEF_RS_FAST_H264")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("0" | "off" | "false") => false,
        Some("1" | "on" | "true") => true,
        _ => encoding.preset == EncoderPreset::Ultrafast,
    }
}

/// Returns true when the job should use multi-process work-stealing chunked rendering instead of
/// single-process multi-tab orchestration.
pub fn should_use_chunked_render(job: &RenderJob, capture: &CaptureConfig) -> bool {
    if std::env::var("CEF_RS_CHUNK_MODE").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false"
        )
    }) {
        return false;
    }
    if capture.transparent || job.workers <= 1 || job.total_frames < 4 {
        return false;
    }
    let is_mp4 = job
        .output_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
    if !is_mp4 {
        return false;
    }
    if job.backend.is_gpu() {
        // Multi-process GPU chunked rendering activates when we have enough workers for >=2 GPU
        // processes (workers >= 5, e.g. 2p x 3t .. 4p x 4t) and capture resolves to CpuOnPaint
        // (avoiding interference with zero-copy shared-texture FirstFrameGuard probes).
        return capture.capture_mode == CaptureMode::Cpu
            && job.workers >= 5
            && job.total_frames >= 60;
    }
    true
}

/// Builds extra environment variables for Linux CPU workers so Mesa `llvmpipe` (when available)
/// stays strictly pinned to software rendering with bounded per-process thread counts.
pub fn cpu_worker_extra_env(_multi_process: bool) -> Vec<(String, String)> {
    #[cfg(target_os = "linux")]
    {
        let forced_swiftshader =
            std::env::var("CEF_RS_CPU_GL").is_ok_and(|v| v.eq_ignore_ascii_case("swiftshader"));
        if forced_swiftshader || !linux_mesa_llvmpipe_available() {
            return Vec::new();
        }
        let mut env = vec![
            ("LIBGL_ALWAYS_SOFTWARE".to_string(), "1".to_string()),
            ("GALLIUM_DRIVER".to_string(), "llvmpipe".to_string()),
        ];
        if std::env::var_os("LP_NUM_THREADS").is_none() {
            env.push(("LP_NUM_THREADS".to_string(), "2".to_string()));
        }
        env
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
pub fn linux_mesa_llvmpipe_available() -> bool {
    const DRI_PATHS: &[&str] = &[
        "/usr/lib/x86_64-linux-gnu/dri/swrast_dri.so",
        "/usr/lib/aarch64-linux-gnu/dri/swrast_dri.so",
        "/usr/lib64/dri/swrast_dri.so",
        "/usr/lib/dri/swrast_dri.so",
    ];
    const EGL_PATHS: &[&str] = &[
        "/usr/lib/x86_64-linux-gnu/libEGL_mesa.so.0",
        "/lib/x86_64-linux-gnu/libEGL_mesa.so.0",
        "/usr/lib/aarch64-linux-gnu/libEGL_mesa.so.0",
        "/lib/aarch64-linux-gnu/libEGL_mesa.so.0",
        "/usr/lib64/libEGL_mesa.so.0",
        "/usr/lib/libEGL_mesa.so.0",
    ];
    DRI_PATHS.iter().any(|p| Path::new(p).exists())
        && EGL_PATHS.iter().any(|p| Path::new(p).exists())
}

enum PersistentEncCmd {
    StartChunk { chunk_idx: usize },
    WriteSlot { stream_frame: u32, slot_id: usize },
    Finish,
    Abort,
}

enum PersistentEncEvt {
    SlotReleased { slot_id: usize },
    Failed(StructuredError),
}

type EncodedGopChunks = Vec<(usize, Vec<u8>)>;

enum CompletedTabStream {
    FileStream(PathBuf, Vec<usize>),
    MemoryGops(EncodedGopChunks),
}

struct TabEncoderHandle {
    stream_path: PathBuf,
    recorded_chunks: Vec<usize>,
    next_stream_frame: u32,
    use_fast_h264: bool,
    tx: Option<mpsc::Sender<PersistentEncCmd>>,
    handle: Option<std::thread::JoinHandle<RenderResult<Option<EncodedGopChunks>>>>,
}

impl TabEncoderHandle {
    fn new(stream_path: PathBuf, use_fast_h264: bool) -> Self {
        Self {
            stream_path,
            recorded_chunks: Vec::new(),
            next_stream_frame: 0,
            use_fast_h264,
            tx: None,
            handle: None,
        }
    }

    fn ensure_started(
        &mut self,
        region: &Arc<ShmRegion>,
        job: &RenderJob,
        pix_fmt: PixelFormat,
        gop_frames: u32,
        cancel: &Arc<CancellationHandle>,
        evt_tx: &mpsc::Sender<PersistentEncEvt>,
    ) -> RenderResult<()> {
        if self.tx.is_some() {
            return Ok(());
        }
        let (cmd_tx, cmd_rx) = mpsc::channel::<PersistentEncCmd>();
        let region = Arc::clone(region);
        let evt_tx = evt_tx.clone();

        if self.use_fast_h264 {
            let mut fast_enc =
                FastH264Encoder::new(job.width, job.height, job.fps, job.encoding.crf, gop_frames)?;
            let handle = std::thread::spawn(move || -> RenderResult<Option<EncodedGopChunks>> {
                let mut completed: Vec<(usize, Vec<u8>)> = Vec::new();
                let mut current: Option<(usize, Vec<u8>)> = None;
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        PersistentEncCmd::StartChunk { chunk_idx } => {
                            if let Some(prev) = current.take() {
                                completed.push(prev);
                            }
                            fast_enc.reset_gop();
                            current = Some((chunk_idx, Vec::with_capacity(256 * 1024)));
                        }
                        PersistentEncCmd::WriteSlot { slot_id, .. } => {
                            if let Some((_, ref mut buf)) = current {
                                let slice = region.slot_slice(slot_id);
                                fast_enc.encode_frame(slice, buf);
                            }
                            let _ = evt_tx.send(PersistentEncEvt::SlotReleased { slot_id });
                        }
                        PersistentEncCmd::Finish => {
                            if let Some(prev) = current.take() {
                                completed.push(prev);
                            }
                            return Ok(Some(completed));
                        }
                        PersistentEncCmd::Abort => {
                            return Ok(Some(Vec::new()));
                        }
                    }
                }
                Ok(Some(Vec::new()))
            });
            self.tx = Some(cmd_tx);
            self.handle = Some(handle);
            return Ok(());
        }

        let pipe = FfmpegPipe::spawn_with_options(
            &FfmpegPipeConfig {
                width: job.width,
                height: job.height,
                fps: job.fps,
                encoding: &job.encoding,
                output_path: &self.stream_path,
                audio_path: None,
                duration_sec: None,
                prefer_nvenc: job.backend.is_gpu(),
            },
            &FfmpegSpawnOptions {
                pixel_format: pix_fmt,
                transparent: false,
                alpha_codec: cef_rs_core::AlphaCodec::Auto,
                encoder_threads: if job.backend.is_gpu() { None } else { Some(1) },
                raw_h264_output: true,
                fixed_gop_frames: Some(gop_frames),
            },
        )?;
        let pid = pipe.child_id();
        cancel.register_ffmpeg_pid(pid);

        let cancel_clone = Arc::clone(cancel);
        let handle = std::thread::spawn(move || -> RenderResult<Option<EncodedGopChunks>> {
            let mut pipe = pipe;
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    PersistentEncCmd::StartChunk { .. } => {}
                    PersistentEncCmd::WriteSlot {
                        stream_frame,
                        slot_id,
                    } => {
                        let slice = region.slot_slice(slot_id);
                        if let Err(err) = pipe.write_bgra_frame(stream_frame, slice) {
                            pipe.abort_pipe();
                            cancel_clone.unregister_ffmpeg_pid(pid);
                            let _ = evt_tx.send(PersistentEncEvt::Failed(err.clone()));
                            return Err(err);
                        }
                        let _ = evt_tx.send(PersistentEncEvt::SlotReleased { slot_id });
                    }
                    PersistentEncCmd::Finish => {
                        let res = pipe.finish_pipe();
                        cancel_clone.unregister_ffmpeg_pid(pid);
                        if let Err(err) = &res {
                            let _ = evt_tx.send(PersistentEncEvt::Failed(err.clone()));
                        }
                        return res.map(|()| None);
                    }
                    PersistentEncCmd::Abort => {
                        pipe.abort_pipe();
                        cancel_clone.unregister_ffmpeg_pid(pid);
                        return Ok(None);
                    }
                }
            }
            pipe.abort_pipe();
            cancel_clone.unregister_ffmpeg_pid(pid);
            Ok(None)
        });

        self.tx = Some(cmd_tx);
        self.handle = Some(handle);
        Ok(())
    }

    fn begin_chunk(&mut self, chunk_idx: usize) -> RenderResult<()> {
        self.recorded_chunks.push(chunk_idx);
        if self.use_fast_h264 {
            let tx = self.tx.as_ref().ok_or_else(|| {
                StructuredError::new(
                    ErrorCode::EncoderFailed,
                    "Tab encoder was not started before chunk begin.",
                    "Internal encoder lifecycle error.",
                    false,
                )
            })?;
            tx.send(PersistentEncCmd::StartChunk { chunk_idx })
                .map_err(|_| {
                    StructuredError::new(
                        ErrorCode::EncoderFailed,
                        "In-process chunk encoder thread disconnected.",
                        "Retry the render.",
                        true,
                    )
                })?;
        }
        Ok(())
    }

    fn write_slot(&mut self, slot_id: usize) -> RenderResult<()> {
        let frame_idx = self.next_stream_frame;
        self.next_stream_frame = self.next_stream_frame.saturating_add(1);
        let tx = self.tx.as_ref().ok_or_else(|| {
            StructuredError::new(
                ErrorCode::EncoderFailed,
                "Tab encoder was not started before frame write.",
                "Internal encoder lifecycle error.",
                false,
            )
        })?;
        tx.send(PersistentEncCmd::WriteSlot {
            stream_frame: frame_idx,
            slot_id,
        })
        .map_err(|_| {
            StructuredError::new(
                ErrorCode::EncoderFailed,
                "Persistent chunk encoder thread disconnected.",
                "Inspect FFmpeg stderr logs.",
                true,
            )
        })
    }

    fn finish_or_abort(mut self, abort: bool) -> RenderResult<Option<CompletedTabStream>> {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(if abort {
                PersistentEncCmd::Abort
            } else {
                PersistentEncCmd::Finish
            });
        }
        let mem_gops = if let Some(handle) = self.handle.take() {
            match handle.join() {
                Ok(Ok(gops)) => gops,
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    return Err(StructuredError::new(
                        ErrorCode::EncoderFailed,
                        "Persistent chunk encoder thread panicked.",
                        "Inspect FFmpeg stderr logs and disk space.",
                        false,
                    ));
                }
            }
        } else {
            None
        };
        if self.recorded_chunks.is_empty() {
            return Ok(None);
        }
        if let Some(gops) = mem_gops {
            Ok(Some(CompletedTabStream::MemoryGops(gops)))
        } else {
            Ok(Some(CompletedTabStream::FileStream(
                self.stream_path,
                self.recorded_chunks,
            )))
        }
    }
}

enum WorkerReadEvt {
    Msg(WorkerMessage),
    ReadErr {
        err: StructuredError,
        clean_teardown_io: bool,
    },
    Eof,
}

fn spawn_worker_reader(
    mut reader: std::io::BufReader<platform::ipc::IpcReader>,
    tx: mpsc::Sender<WorkerReadEvt>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut line = Vec::with_capacity(256);
        let mut line_no: u64 = 0;
        loop {
            match read_bounded_ipc_line(&mut reader, &mut line, MAX_IPC_LINE_BYTES) {
                Ok(BoundedLine::Eof) => {
                    let _ = tx.send(WorkerReadEvt::Eof);
                    break;
                }
                Ok(BoundedLine::ExceededLimit) => {
                    line_no += 1;
                    let err = ipc_line_too_long_error(&line, line_no, MAX_IPC_LINE_BYTES);
                    let _ = tx.send(WorkerReadEvt::ReadErr {
                        err,
                        clean_teardown_io: false,
                    });
                    break;
                }
                Ok(BoundedLine::Line) => {
                    line_no += 1;
                    match parse_worker_message_bytes(&line, line_no) {
                        Ok(Some(msg)) => {
                            if tx.send(WorkerReadEvt::Msg(msg)).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let _ = tx.send(WorkerReadEvt::ReadErr {
                                err,
                                clean_teardown_io: false,
                            });
                            break;
                        }
                    }
                }
                Err(err) => {
                    let clean_teardown_io = is_clean_teardown_ipc_error(&err);
                    let _ = tx.send(WorkerReadEvt::ReadErr {
                        err: worker_ipc_read_error(err),
                        clean_teardown_io,
                    });
                    break;
                }
            }
        }
    })
}

struct SharedRunState {
    queue: Mutex<VecDeque<ChunkSpec>>,
    completed_frames: AtomicU32,
    active_workers: AtomicUsize,
    aborted: AtomicBool,
    first_error: Mutex<Option<StructuredError>>,
    chunk_dir: PathBuf,
    started: Instant,
    total_frames: u32,
    on_progress: Option<ProgressCallback>,
}

impl SharedRunState {
    fn record_error(&self, err: StructuredError, cancel: &CancellationHandle) {
        let mut guard = self.first_error.lock().unwrap();
        if guard.is_none() {
            *guard = Some(err);
        }
        self.aborted.store(true, Ordering::Release);
        cancel.cancel();
    }

    fn is_stopped(&self, cancel: &CancellationHandle) -> bool {
        self.aborted.load(Ordering::Acquire) || cancel.is_cancelled()
    }

    fn on_frame_encoded(&self) {
        let done = self.completed_frames.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(cb) = &self.on_progress {
            let elapsed = self.started.elapsed().as_secs_f64();
            let fps = (elapsed > 0.05).then(|| (done as f64 / elapsed * 10.0).round() / 10.0);
            let eta_sec = fps.filter(|&r| r > 0.0).map(|rate| {
                ((self.total_frames.saturating_sub(done) as f64 / rate) * 10.0).round() / 10.0
            });
            cb(ProgressEvent {
                event: ProgressEventKind::Progress,
                completed_frames: done,
                total_frames: self.total_frames,
                active_workers: self.active_workers.load(Ordering::Acquire),
                fps,
                eta_sec,
            });
        }
    }
}

struct ProcessChunk {
    spec: ChunkSpec,
    next_dispatch: u32,
    next_encode: u32,
    started_encoding: bool,
    ready_slots: BTreeMap<u32, usize>,
}

#[allow(clippy::too_many_arguments)]
fn run_chunk_worker_loop(
    worker_idx: usize,
    tabs: usize,
    gop_frames: u32,
    use_fast_h264: bool,
    worker_binary: PathBuf,
    cef_dir: PathBuf,
    ctx: RuntimeContext,
    job: RenderJob,
    capture: CaptureConfig,
    pix_fmt: PixelFormat,
    extra_env: Vec<(String, String)>,
    cancel: Arc<CancellationHandle>,
    shared: Arc<SharedRunState>,
    result_tx: mpsc::Sender<RenderResult<Vec<CompletedTabStream>>>,
) {
    // Allocate enough SHM slots for all parallel tabs + in-process reorder + lookahead pipelining.
    let slot_count = tabs * SLOTS_PER_TAB + if tabs > 1 { tabs } else { 0 };
    let mut shm_pool =
        match ShmPool::new_for_pixel_format(slot_count, job.width, job.height, pix_fmt) {
            Ok(pool) => pool,
            Err(err) => {
                shared.record_error(err.clone(), &cancel);
                let _ = result_tx.send(Err(err));
                return;
            }
        };
    let region = shm_pool.region();

    let mut args = Vec::with_capacity(28);
    push_opt(&mut args, "--mode", "render");
    push_opt(&mut args, "--tabs", tabs);
    push_opt(&mut args, "--url", &job.url);
    push_opt(&mut args, "--width", job.width);
    push_opt(&mut args, "--height", job.height);
    push_opt(&mut args, "--fps", job.fps);
    push_opt(&mut args, "--total-frames", job.total_frames);
    push_opt(&mut args, "--backend", job.backend.wire_name());
    push_opt(&mut args, "--bridge-mode", "required");
    push_opt(&mut args, "--frame-timeout-ms", job.frame_timeout_ms);
    append_security_flags(&mut args, &ctx.policy);
    append_capture_flags(&mut args, &capture);

    let (shm_fd, shm_name) = match shm_pool.worker_attachment() {
        ShmAttachment::Fd(fd) => (Some(fd), None),
        ShmAttachment::Name(name) => (None, Some(name)),
    };
    let mut worker: WorkerProcess = match spawn_worker(&WorkerSpawnSpec {
        worker_binary,
        cef_dir,
        args,
        extra_env,
        enable_cmd_pipe: true,
        shm_fd,
        shm_name,
        slot_count: Some(slot_count),
    }) {
        Ok(w) => w,
        Err(err) => {
            shared.record_error(err.clone(), &cancel);
            let _ = result_tx.send(Err(err));
            return;
        }
    };
    let pgid = worker.pgid();
    cancel.register_pgid(pgid);

    let (read_tx, read_rx) = mpsc::channel::<WorkerReadEvt>();
    let progress_reader = worker
        .take_progress_reader()
        .expect("freshly spawned worker always owns progress reader");
    let reader_handle = spawn_worker_reader(progress_reader, read_tx);

    let (enc_evt_tx, enc_evt_rx) = mpsc::channel::<PersistentEncEvt>();
    // One persistent encoder per worker process (keeps hardware NVENC sessions bounded to <= 4
    // even when hosting 4 tabs per GPU worker process!).
    let mut proc_encoder = TabEncoderHandle::new(
        shared
            .chunk_dir
            .join(format!("worker_{worker_idx:02}.h264")),
        use_fast_h264,
    );

    let mut run_result = (|| -> RenderResult<()> {
        let mut worker_ready = false;
        let mut seen_ready_tabs = vec![false; tabs];
        let mut idle_tabs: VecDeque<usize> = VecDeque::with_capacity(tabs);
        // Up to 2 chunks in flight: `front` streams chronologically into `proc_encoder`, while
        // `back` (lookahead) keeps sibling tabs busy while `front`'s last 1..T frames finish.
        let mut chunk_pipeline: VecDeque<ProcessChunk> = VecDeque::with_capacity(2);
        let mut queue_exhausted = false;
        // tab_id -> (chunk_idx, local_idx, expected_frame, slot_id)
        let mut in_flight: HashMap<usize, (usize, u32, u32, usize)> = HashMap::with_capacity(tabs);

        let drain_encoder_events = |shm: &mut ShmPool| -> RenderResult<()> {
            while let Ok(ev) = enc_evt_rx.try_recv() {
                match ev {
                    PersistentEncEvt::SlotReleased { slot_id } => {
                        shm.release(slot_id);
                        shared.on_frame_encoded();
                    }
                    PersistentEncEvt::Failed(err) => return Err(err),
                }
            }
            Ok(())
        };

        let flush_ready_chunks = |chunk_pipeline: &mut VecDeque<ProcessChunk>,
                                  proc_encoder: &mut TabEncoderHandle|
         -> RenderResult<()> {
            while let Some(front) = chunk_pipeline.front_mut() {
                if !front.started_encoding {
                    proc_encoder.ensure_started(
                        &region,
                        &job,
                        pix_fmt,
                        gop_frames,
                        &cancel,
                        &enc_evt_tx,
                    )?;
                    proc_encoder.begin_chunk(front.spec.chunk_idx)?;
                    front.started_encoding = true;
                }
                while let Some(slot_id) = front.ready_slots.remove(&front.next_encode) {
                    proc_encoder.write_slot(slot_id)?;
                    front.next_encode += 1;
                }
                if front.next_encode >= front.spec.frame_count {
                    chunk_pipeline.pop_front();
                } else {
                    break;
                }
            }
            Ok(())
        };

        let dispatch_idle_tabs = |idle_tabs: &mut VecDeque<usize>,
                                  chunk_pipeline: &mut VecDeque<ProcessChunk>,
                                  queue_exhausted: &mut bool,
                                  shm: &mut ShmPool,
                                  worker: &mut WorkerProcess,
                                  in_flight: &mut HashMap<usize, (usize, u32, u32, usize)>|
         -> RenderResult<()> {
            let mut deferred: Vec<usize> = Vec::new();
            while let Some(tab_id) = idle_tabs.pop_front() {
                // Ensure the back chunk in `chunk_pipeline` has undispatched work (pulling at
                // most one lookahead chunk once the current front chunk has dispatched all frames).
                let need_chunk = match chunk_pipeline.back() {
                    None => true,
                    Some(back) => {
                        back.next_dispatch >= back.spec.frame_count && chunk_pipeline.len() < 2
                    }
                };
                if need_chunk && !*queue_exhausted {
                    if let Some(spec) = shared.queue.lock().unwrap().pop_front() {
                        chunk_pipeline.push_back(ProcessChunk {
                            spec,
                            next_dispatch: 0,
                            next_encode: 0,
                            started_encoding: false,
                            ready_slots: BTreeMap::new(),
                        });
                    } else {
                        *queue_exhausted = true;
                    }
                }

                // Bound lookahead chunk dispatch to at most `tabs` frames until `front` drains so
                // SHM slots can never fill with lookahead frames.
                let can_dispatch_back = match chunk_pipeline.back() {
                    None => false,
                    Some(back) => {
                        back.next_dispatch < back.spec.frame_count
                            && (chunk_pipeline.len() == 1 || back.next_dispatch < tabs as u32)
                    }
                };
                if !can_dispatch_back {
                    if !*queue_exhausted || !chunk_pipeline.is_empty() {
                        deferred.push(tab_id);
                    }
                    continue;
                }

                let Some(slot_id) = shm.acquire() else {
                    deferred.push(tab_id);
                    continue;
                };
                let back = chunk_pipeline.back_mut().unwrap();
                let local_idx = back.next_dispatch;
                let frame = back.spec.start_frame + local_idx;
                let chunk_idx = back.spec.chunk_idx;
                back.next_dispatch += 1;
                if let Err(err) = worker.send_command(&WorkerCommand::AssignFrame {
                    tab_id,
                    frame,
                    slot_id,
                }) {
                    shm.release(slot_id);
                    return Err(err);
                }
                in_flight.insert(tab_id, (chunk_idx, local_idx, frame, slot_id));
            }
            for tab_id in deferred {
                idle_tabs.push_back(tab_id);
            }
            Ok(())
        };

        // Main event loop: exits once all ready tabs have finished every assigned chunk and the
        // pipeline has flushed every frame into the encoder.
        loop {
            drain_encoder_events(&mut shm_pool)?;
            if shared.is_stopped(&cancel) {
                return Ok(());
            }
            flush_ready_chunks(&mut chunk_pipeline, &mut proc_encoder)?;
            dispatch_idle_tabs(
                &mut idle_tabs,
                &mut chunk_pipeline,
                &mut queue_exhausted,
                &mut shm_pool,
                &mut worker,
                &mut in_flight,
            )?;

            let all_tabs_done = worker_ready
                && seen_ready_tabs.iter().all(|&r| r)
                && queue_exhausted
                && chunk_pipeline.is_empty()
                && in_flight.is_empty();
            if all_tabs_done {
                break;
            }

            // If idle tabs are waiting solely on an encoder slot release, wait briefly on encoder.
            if !idle_tabs.is_empty() && shm_pool.free_count() == 0 {
                match enc_evt_rx.recv_timeout(Duration::from_millis(2)) {
                    Ok(PersistentEncEvt::SlotReleased { slot_id }) => {
                        shm_pool.release(slot_id);
                        shared.on_frame_encoded();
                        continue;
                    }
                    Ok(PersistentEncEvt::Failed(err)) => return Err(err),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {}
                }
            }

            match read_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(WorkerReadEvt::Msg(msg)) => match msg {
                    WorkerMessage::WorkerReady {
                        protocol_version,
                        caps,
                        ..
                    } => {
                        if protocol_version != WORKER_PROTOCOL_VERSION {
                            return Err(StructuredError::new(
                                ErrorCode::InternalError,
                                format!(
                                    "Worker {worker_idx} protocol version mismatch: v{protocol_version} vs v{WORKER_PROTOCOL_VERSION}."
                                ),
                                "Rebuild cef-rs-worker and cef-rs-renderer from the same revision.",
                                false,
                            ));
                        }
                        if caps.frame_bytes != 0 && caps.pix_fmt != pix_fmt {
                            return Err(StructuredError::new(
                                ErrorCode::InternalError,
                                format!(
                                    "Worker {worker_idx} negotiated {:?}, expected {:?}.",
                                    caps.pix_fmt, pix_fmt
                                ),
                                "Rebuild cef-rs-worker and cef-rs-renderer from the same revision.",
                                false,
                            ));
                        }
                        worker_ready = true;
                    }
                    WorkerMessage::TabReady { tab_id } => {
                        if !worker_ready || tab_id >= tabs || seen_ready_tabs[tab_id] {
                            return Err(StructuredError::new(
                                ErrorCode::InternalError,
                                format!("Worker {worker_idx} emitted invalid TabReady({tab_id})."),
                                "Rebuild cef-rs-worker.",
                                false,
                            ));
                        }
                        seen_ready_tabs[tab_id] = true;
                        idle_tabs.push_back(tab_id);
                    }
                    WorkerMessage::FrameReady {
                        tab_id,
                        frame,
                        slot_id,
                    } => {
                        let Some((chunk_idx, local_idx, expected_frame, expected_slot)) =
                            in_flight.remove(&tab_id)
                        else {
                            return Err(StructuredError::new(
                                ErrorCode::InternalError,
                                format!(
                                    "Worker {worker_idx} tab {tab_id} emitted unexpected FrameReady({frame}, slot={slot_id})."
                                ),
                                "Rebuild cef-rs-worker.",
                                false,
                            ));
                        };
                        if expected_frame != frame || expected_slot != slot_id {
                            return Err(StructuredError::new(
                                ErrorCode::InternalError,
                                format!(
                                    "Worker {worker_idx} tab {tab_id} FrameReady mismatch: got frame={frame} slot={slot_id}, expected frame={expected_frame} slot={expected_slot}."
                                ),
                                "Rebuild cef-rs-worker.",
                                false,
                            ));
                        }
                        if let Some(chunk) = chunk_pipeline
                            .iter_mut()
                            .find(|c| c.spec.chunk_idx == chunk_idx)
                        {
                            chunk.ready_slots.insert(local_idx, slot_id);
                        } else {
                            return Err(StructuredError::new(
                                ErrorCode::InternalError,
                                format!(
                                    "Worker {worker_idx} received FrameReady for inactive chunk {chunk_idx}."
                                ),
                                "Internal chunk pipeline invariant violation.",
                                false,
                            ));
                        }
                        flush_ready_chunks(&mut chunk_pipeline, &mut proc_encoder)?;
                        idle_tabs.push_back(tab_id);
                    }
                    WorkerMessage::TabError { error, .. } | WorkerMessage::Error(error) => {
                        return Err(error);
                    }
                    _ => {}
                },
                Ok(WorkerReadEvt::ReadErr {
                    err,
                    clean_teardown_io,
                }) => {
                    if clean_teardown_io && shared.is_stopped(&cancel) {
                        return Ok(());
                    }
                    return Err(err);
                }
                Ok(WorkerReadEvt::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(StructuredError::new(
                        ErrorCode::InternalError,
                        format!("Worker {worker_idx} exited before finishing assigned chunks."),
                        "Inspect stderr logs and run `cef-rs-renderer doctor`.",
                        true,
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }

        Ok(())
    })();

    // Ask Chromium to shut down immediately so browser teardown overlaps with encoder flush & mux.
    let _ = worker.send_command(&WorkerCommand::Shutdown);
    worker.close_cmd_pipe();

    let abort_encoders = run_result.is_err() || shared.is_stopped(&cancel);
    let mut completed_streams = Vec::with_capacity(1);
    match proc_encoder.finish_or_abort(abort_encoders) {
        Ok(Some(entry)) => completed_streams.push(entry),
        Ok(None) => {}
        Err(err) => {
            if run_result.is_ok() {
                run_result = Err(err);
            }
        }
    }

    // Drain any final slot-release progress notifications emitted while encoders flushed.
    while let Ok(ev) = enc_evt_rx.try_recv() {
        if let PersistentEncEvt::SlotReleased { .. } = ev {
            shared.on_frame_encoded();
        }
    }

    // Deliver encoded streams to the orchestrator BEFORE waiting for Chromium shutdown so MP4
    // muxing overlaps concurrently with browser teardown.
    match run_result {
        Ok(()) => {
            let _ = result_tx.send(Ok(completed_streams));
        }
        Err(err) => {
            shared.record_error(err.clone(), &cancel);
            let _ = result_tx.send(Err(err));
        }
    }
    drop(result_tx);

    if abort_encoders {
        worker.terminate_and_reap();
    } else {
        let _ = worker.wait_or_terminate(Duration::from_millis(350));
    }
    let _ = reader_handle.join();
    cancel.unregister_pgid(pgid);
    platform::process::reap_process_group_nonblocking(pgid);
    shared.active_workers.fetch_sub(tabs, Ordering::AcqRel);
}

/// Runs a deterministic multi-process chunked CPU render and losslessly muxes the resulting
/// closed-GOP H.264 streams into `job.output_path`.
pub fn run_chunked_render_job(
    ctx: &RuntimeContext,
    job: &RenderJob,
    capture: CaptureConfig,
    cancel: Arc<CancellationHandle>,
    on_progress: Option<ProgressCallback>,
) -> RenderResult<RenderSummary> {
    platform::process::ensure_child_subreaper();
    let resolved_output = job.validate(&ctx.policy)?;
    let (worker_binary, cef_dir) = resolve_worker_and_cef(ctx)?;

    let pix_fmt = cef_rs_core::planned_pixel_format_for_job(
        &capture,
        job.backend.is_gpu(),
        job.width,
        job.height,
        cef_rs_core::PINNED_CEF_MAJOR_FOR_CAPTURE,
        cef_rs_encoder::detect_gpu_vendor_strings(),
    );
    let use_fast_h264 = should_use_fast_h264_for_backend(&job.encoding, pix_fmt, job.backend);
    let (chunks, gop_frames) = plan_chunks_for_backend(
        job.total_frames,
        job.fps,
        job.workers,
        use_fast_h264,
        job.backend.is_gpu(),
    );
    let total_chunks = chunks.len();
    let (process_count, tabs_per_proc) =
        plan_worker_topology_for_backend(job.backend, job.workers, total_chunks);

    let chunk_temp_dir = tempfile::Builder::new()
        .prefix("cef-rs-chunks-")
        .tempdir()
        .map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed creating temporary chunk directory: {err}"),
                "Verify free disk space and temporary directory permissions.",
                false,
            )
        })?;
    let chunk_dir_path = chunk_temp_dir.path().to_path_buf();

    let started = Instant::now();
    let shared = Arc::new(SharedRunState {
        queue: Mutex::new(VecDeque::from(chunks)),
        completed_frames: AtomicU32::new(0),
        active_workers: AtomicUsize::new(process_count * tabs_per_proc),
        aborted: AtomicBool::new(false),
        first_error: Mutex::new(None),
        chunk_dir: chunk_dir_path,
        started,
        total_frames: job.total_frames,
        on_progress: on_progress.clone(),
    });

    let mut extra_env = if job.backend.is_gpu() {
        Vec::new()
    } else {
        cpu_worker_extra_env(true)
    };
    if !job.backend.is_gpu() && std::env::var_os("CEF_RS_RASTER_THREADS").is_none() {
        let raster_threads = if process_count <= 6 { "2" } else { "1" };
        extra_env.push((
            "CEF_RS_RASTER_THREADS".to_string(),
            raster_threads.to_string(),
        ));
    }

    let (result_tx, result_rx) = mpsc::channel::<RenderResult<Vec<CompletedTabStream>>>();

    let mut handles = Vec::with_capacity(process_count);
    for worker_idx in 0..process_count {
        let worker_binary = worker_binary.clone();
        let cef_dir = cef_dir.clone();
        let ctx = ctx.clone();
        let job = job.clone();
        let capture = capture.clone();
        let extra_env = extra_env.clone();
        let cancel = Arc::clone(&cancel);
        let shared = Arc::clone(&shared);
        let tx = result_tx.clone();
        handles.push(std::thread::spawn(move || {
            run_chunk_worker_loop(
                worker_idx,
                tabs_per_proc,
                gop_frames,
                use_fast_h264,
                worker_binary,
                cef_dir,
                ctx,
                job,
                capture,
                pix_fmt,
                extra_env,
                cancel,
                shared,
                tx,
            );
        }));
    }
    drop(result_tx);

    // Collect encoded streams as soon as all workers finish encoding (overlapping MP4 muxing with
    // Chromium worker teardown).
    let mut collected_files: Vec<(PathBuf, Vec<usize>)> = Vec::new();
    let mut collected_gops: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut received_workers = 0usize;
    while let Ok(res) = result_rx.recv() {
        received_workers += 1;
        match res {
            Ok(streams) => {
                for s in streams {
                    match s {
                        CompletedTabStream::FileStream(path, chunks) => {
                            collected_files.push((path, chunks));
                        }
                        CompletedTabStream::MemoryGops(gops) => {
                            collected_gops.extend(gops);
                        }
                    }
                }
            }
            Err(err) => {
                shared.record_error(err, &cancel);
            }
        }
    }
    if received_workers < process_count && shared.first_error.lock().unwrap().is_none() {
        shared.record_error(
            StructuredError::new(
                ErrorCode::InternalError,
                "Chunk worker coordinator thread exited unexpectedly.",
                "Retry the render.",
                false,
            ),
            &cancel,
        );
    }

    let first_err = shared.first_error.lock().unwrap().take();
    if let Some(err) = first_err {
        for h in handles {
            let _ = h.join();
        }
        emit_terminal(
            &on_progress,
            ProgressEventKind::Failed,
            shared.completed_frames.load(Ordering::Acquire),
            job.total_frames,
        );
        return Err(err);
    }
    if cancel.is_cancelled() {
        for h in handles {
            let _ = h.join();
        }
        emit_terminal(
            &on_progress,
            ProgressEventKind::Cancelled,
            shared.completed_frames.load(Ordering::Acquire),
            job.total_frames,
        );
        return Err(StructuredError::new(
            ErrorCode::JobCancelled,
            "Render job was cancelled by caller.",
            "Start a new render job when ready.",
            false,
        ));
    }

    let duration_sec = job
        .audio_path
        .as_ref()
        .map(|_| job.total_frames as f64 / job.fps as f64);
    let mux_res = if use_fast_h264 {
        mux_h264_gop_buffers_to_mp4(
            &collected_gops,
            total_chunks,
            job.fps,
            &resolved_output,
            job.audio_path.as_deref(),
            duration_sec,
        )
    } else {
        mux_h264_worker_streams_to_mp4(
            &collected_files,
            total_chunks,
            job.fps,
            &resolved_output,
            job.audio_path.as_deref(),
            duration_sec,
        )
    };

    // Always finish reaping all worker process groups before returning so zero orphans remain.
    for h in handles {
        let _ = h.join();
    }

    if let Err(err) = mux_res {
        emit_terminal(
            &on_progress,
            ProgressEventKind::Failed,
            shared.completed_frames.load(Ordering::Acquire),
            job.total_frames,
        );
        return Err(err);
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    emit_terminal(
        &on_progress,
        ProgressEventKind::Completed,
        job.total_frames,
        job.total_frames,
    );
    Ok(RenderSummary {
        output_path: resolved_output,
        total_frames: job.total_frames,
        elapsed_ms,
        workers_used: process_count * tabs_per_proc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_chunks_covers_all_frames_contiguously_and_scales_for_short_jobs() {
        let (chunks, gop) = plan_chunks(3600, 60, 12);
        assert_eq!(gop, 30);
        assert_eq!(chunks.len(), 120);
        assert_eq!(
            chunks[0],
            ChunkSpec {
                chunk_idx: 0,
                start_frame: 0,
                frame_count: 30
            }
        );
        assert_eq!(
            chunks[119],
            ChunkSpec {
                chunk_idx: 119,
                start_frame: 3570,
                frame_count: 30
            }
        );
        let total: u32 = chunks.iter().map(|c| c.frame_count).sum();
        assert_eq!(total, 3600);

        let (short, short_gop) = plan_chunks(10, 60, 4);
        assert_eq!(short_gop, 3);
        let short_total: u32 = short.iter().map(|c| c.frame_count).sum();
        assert_eq!(short_total, 10);
        assert_eq!(short.len(), 4);
        assert_eq!(short[0].start_frame, 0);
        for w in short.windows(2) {
            assert_eq!(w[0].start_frame + w[0].frame_count, w[1].start_frame);
        }
    }

    #[test]
    fn plan_worker_topology_defaults_to_one_tab_per_process() {
        assert_eq!(plan_worker_topology(12, 120), (12, 1));
        assert_eq!(plan_worker_topology(8, 120), (8, 1));
        assert_eq!(plan_worker_topology(6, 120), (6, 1));
        assert_eq!(plan_worker_topology(12, 2), (2, 1));
    }

    #[test]
    fn plan_worker_topology_gpu_packs_tabs_and_caps_nvenc_sessions() {
        assert_eq!(
            plan_worker_topology_for_backend(RenderBackend::GpuEgl, 8, 60),
            (2, 4)
        );
        assert_eq!(
            plan_worker_topology_for_backend(RenderBackend::GpuEgl, 12, 60),
            (3, 4)
        );
        assert_eq!(
            plan_worker_topology_for_backend(RenderBackend::GpuEgl, 16, 60),
            (4, 4)
        );
        assert_eq!(
            plan_worker_topology_for_backend(RenderBackend::GpuEgl, 24, 60),
            (4, 4)
        );
        assert_eq!(
            plan_worker_topology_for_backend(RenderBackend::GpuEgl, 6, 60),
            (2, 3)
        );
    }

    #[test]
    fn plan_chunks_with_tapering_covers_all_frames_and_tapers_tail() {
        let (chunks, max_gop) = plan_chunks_with_tapering(3600, 60, 9, true);
        assert_eq!(max_gop, 45);
        assert_eq!(chunks.first().unwrap().frame_count, 45);
        assert!(chunks.last().unwrap().frame_count <= 6);
        let total: u32 = chunks.iter().map(|c| c.frame_count).sum();
        assert_eq!(total, 3600);
        assert_eq!(chunks[0].start_frame, 0);
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c.chunk_idx, i);
        }
        for w in chunks.windows(2) {
            assert_eq!(w[0].start_frame + w[0].frame_count, w[1].start_frame);
        }
    }

    #[test]
    fn should_use_fast_h264_only_for_ultrafast_yuv420p() {
        let uf = EncodingConfig {
            crf: 28,
            preset: EncoderPreset::Ultrafast,
        };
        let fast = EncodingConfig {
            crf: 18,
            preset: EncoderPreset::Faster,
        };
        assert!(should_use_fast_h264_encoder(&uf, PixelFormat::Yuv420p));
        assert!(!should_use_fast_h264_encoder(&uf, PixelFormat::Bgra8));
        assert!(!should_use_fast_h264_encoder(&fast, PixelFormat::Yuv420p));
    }
}
