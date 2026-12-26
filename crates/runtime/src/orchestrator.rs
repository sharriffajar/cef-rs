use crate::doctor::{locate_worker_binary, resolve_cef_dir};
use crate::platform;
use crate::platform::shm::ShmAttachment;
use crate::shm_pool::{ShmPool, ShmRegion};
use crate::worker_ipc::{
    ipc_line_too_long_error, is_clean_teardown_ipc_error, parse_worker_message_bytes,
    read_bounded_ipc_line, spawn_worker, worker_ipc_read_error, BoundedLine, WorkerProcess,
    WorkerSpawnSpec, MAX_IPC_LINE_BYTES,
};
use cef_rs_core::{
    ActiveCaptureCaps, CaptureConfig, CaptureMode, ErrorCode, FrameDispatcher, PreviewJob,
    ProgressEvent, ProgressEventKind, RenderJob, RenderResult, SecurityPolicy, StructuredError,
    WorkerCommand, WorkerMessage, WORKER_PROTOCOL_VERSION,
};
use cef_rs_encoder::{FfmpegPipe, FfmpegPipeConfig, FfmpegSpawnOptions};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub type ProgressCallback = Arc<dyn Fn(ProgressEvent) + Send + Sync>;

fn ensure_child_subreaper() {
    platform::process::ensure_child_subreaper();
}

fn reap_process_group_nonblocking(pgid: i32) {
    platform::process::reap_process_group_nonblocking(pgid);
}

#[derive(Debug, Clone)]
pub struct RuntimeContext {
    pub policy: SecurityPolicy,
    pub cef_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewResult {
    pub frames: Vec<u32>,
    pub output_paths: Vec<PathBuf>,
    pub render_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderSummary {
    pub output_path: PathBuf,
    pub total_frames: u32,
    pub elapsed_ms: u64,
    pub workers_used: usize,
}

#[derive(Debug, Default)]
pub struct CancellationHandle {
    cancelled: Arc<AtomicBool>,
    active_pgids: Mutex<Vec<i32>>,
    active_ffmpeg_pids: Arc<Mutex<Vec<u32>>>,
}

impl CancellationHandle {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn register_pgid(&self, pgid: i32) {
        self.active_pgids.lock().unwrap().push(pgid);
    }

    pub fn unregister_pgid(&self, pgid: i32) {
        self.active_pgids.lock().unwrap().retain(|&p| p != pgid);
    }

    pub fn register_ffmpeg_pid(&self, pid: u32) {
        self.active_ffmpeg_pids.lock().unwrap().push(pid);
    }

    pub fn unregister_ffmpeg_pid(&self, pid: u32) {
        self.active_ffmpeg_pids
            .lock()
            .unwrap()
            .retain(|&p| p != pid);
    }

    pub fn set_ffmpeg_pid(&self, pid: Option<u32>) {
        let mut guard = self.active_ffmpeg_pids.lock().unwrap();
        guard.clear();
        if let Some(p) = pid {
            guard.push(p);
        }
    }

    fn signal_all(&self, force: bool) {
        for pgid in self.active_pgids.lock().unwrap().clone() {
            platform::process::signal_process_group(pgid, force);
        }
        for pid in self.active_ffmpeg_pids.lock().unwrap().clone() {
            platform::process::signal_pid(pid, force);
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.signal_all(false);
    }

    pub fn escalate_sigkill(&self) {
        self.signal_all(true);
    }
}

/// Fast probe window for an accelerated capture backend to deliver its first frame before
/// `--capture-mode auto` falls back to `CpuOnPaint` (or explicit `gpu` fails fast).
pub const ACCELERATED_FIRST_FRAME_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

fn is_accelerated_capture_backend(name: &str) -> bool {
    matches!(name, "win-d3d11" | "linux-dmabuf" | "mac-iosurface")
}

/// Returns true when `--capture-mode auto` planned an accelerated pixel format (such as `Nv12`),
/// the worker's GPU probe fell back cleanly to `cpu-onpaint` (`Bgra8`), and the orchestrator
/// should restart the worker + SHM + FFmpeg in `CaptureMode::Cpu` rather than failing with a
/// protocol violation.
fn should_auto_fallback_on_caps_mismatch(
    mode: CaptureMode,
    expected_pix_fmt: cef_rs_core::PixelFormat,
    expected_slot_bytes: usize,
    caps: &ActiveCaptureCaps,
) -> bool {
    if mode != CaptureMode::Auto || caps.frame_bytes == 0 {
        return false;
    }
    if caps.backend != "cpu-onpaint"
        || !matches!(
            caps.pix_fmt,
            cef_rs_core::PixelFormat::Bgra8 | cef_rs_core::PixelFormat::Yuv420p
        )
    {
        return false;
    }
    caps.pix_fmt != expected_pix_fmt
        || (caps.frame_bytes != 0 && caps.frame_bytes != expected_slot_bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirstFrameAction {
    Wait,
    FallbackToCpu,
    FailStrict,
}

struct FirstFrameGuard {
    mode: CaptureMode,
    timeout: Duration,
    armed: bool,
    dispatched_first_frame: bool,
    deadline: Option<Instant>,
    backend: Option<String>,
}

impl FirstFrameGuard {
    fn new(mode: CaptureMode, timeout: Duration) -> Self {
        Self {
            mode,
            timeout,
            armed: false,
            dispatched_first_frame: false,
            deadline: None,
            backend: None,
        }
    }

    fn on_worker_ready(&mut self, caps: &ActiveCaptureCaps) {
        if self.mode != CaptureMode::Cpu && is_accelerated_capture_backend(&caps.backend) {
            self.backend = Some(caps.backend.clone());
            self.armed = true;
        }
    }

    /// Arms the accelerated first-frame deadline once frame 0 is actually dispatched to a ready
    /// tab, so slow page loads, asset fetches, or WebGL shader compilation never trigger a
    /// premature fallback before any frame was requested.
    fn on_first_frame_assigned(&mut self) {
        if self.armed && !self.dispatched_first_frame {
            self.dispatched_first_frame = true;
            self.deadline = Some(Instant::now() + self.timeout);
        }
    }

    fn on_frame_ready(&mut self) {
        self.armed = false;
        self.deadline = None;
    }

    fn backend_name(&self) -> &str {
        self.backend.as_deref().unwrap_or("accelerated")
    }

    fn poll(&mut self, now: Instant) -> FirstFrameAction {
        let Some(deadline) = self.deadline else {
            return FirstFrameAction::Wait;
        };
        if now < deadline {
            return FirstFrameAction::Wait;
        }
        self.deadline = None;
        self.armed = false;
        match self.mode {
            CaptureMode::Auto => FirstFrameAction::FallbackToCpu,
            CaptureMode::Gpu => FirstFrameAction::FailStrict,
            CaptureMode::Cpu => FirstFrameAction::Wait,
        }
    }
}

pub(crate) fn resolve_worker_and_cef(ctx: &RuntimeContext) -> RenderResult<(PathBuf, PathBuf)> {
    let worker = locate_worker_binary().ok_or_else(|| {
        StructuredError::new(
            ErrorCode::CefNotFound,
            "Could not locate cef-rs-worker binary adjacent to cef-rs-renderer or in PATH.",
            "Build `cargo build -p cef-rs-worker` and verify with `cef-rs-renderer doctor`.",
            false,
        )
    })?;
    let cef_dir = resolve_cef_dir(ctx.cef_dir.as_deref()).ok_or_else(|| {
        StructuredError::new(
            ErrorCode::CefNotFound,
            "CEF binary directory was not found.",
            "Pass --cef-dir <path>, export CEF_PATH, or place the CEF runtime in ./cef-runtime (or next to cef-rs-renderer).",
            false,
        )
    })?;
    if !platform::cef_env::cef_library_present(&cef_dir) {
        return Err(StructuredError::new(
            ErrorCode::CefNotFound,
            format!(
                "CEF runtime library was not found inside '{}'.",
                cef_dir.display()
            ),
            "Run the platform CEF download script and pass `--cef-dir` pointing at its output.",
            false,
        ));
    }
    Ok((worker, cef_dir))
}

pub(crate) fn push_opt(args: &mut Vec<String>, flag: &str, val: impl ToString) {
    args.push(flag.to_string());
    args.push(val.to_string());
}

pub(crate) fn append_security_flags(args: &mut Vec<String>, policy: &SecurityPolicy) {
    for origin in &policy.allow_origins {
        push_opt(args, "--allow-origin", origin);
    }
    if let Some(root) = &policy.allow_file_root {
        push_opt(args, "--allow-file-root", root.to_string_lossy());
    }
}

pub(crate) fn append_capture_flags(args: &mut Vec<String>, capture: &CaptureConfig) {
    push_opt(args, "--capture-mode", capture.capture_mode.as_str());
    push_opt(
        args,
        "--begin-frame-mode",
        capture.begin_frame_mode.as_str(),
    );
    if capture.transparent {
        args.push("--transparent".to_string());
    }
    push_opt(args, "--alpha-codec", capture.alpha_codec.as_str());
    push_opt(args, "--alpha-mode", capture.alpha_mode.as_str());
}

pub fn run_preview_job(
    ctx: &RuntimeContext,
    job: &PreviewJob,
    cancel: Arc<CancellationHandle>,
) -> RenderResult<PreviewResult> {
    run_preview_job_with_capture(ctx, job, CaptureConfig::default(), cancel)
}

pub fn run_preview_job_with_capture(
    ctx: &RuntimeContext,
    job: &PreviewJob,
    capture: CaptureConfig,
    cancel: Arc<CancellationHandle>,
) -> RenderResult<PreviewResult> {
    ensure_child_subreaper();
    let validated_paths = job.validate(&ctx.policy)?;
    let (worker_binary, cef_dir) = resolve_worker_and_cef(ctx)?;

    let frames_csv = job
        .frames
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut args = Vec::with_capacity(26);
    push_opt(&mut args, "--mode", "preview");
    push_opt(&mut args, "--tabs", 1);
    push_opt(&mut args, "--url", &job.url);
    push_opt(&mut args, "--frames", frames_csv);
    push_opt(&mut args, "--width", job.width);
    push_opt(&mut args, "--height", job.height);
    push_opt(&mut args, "--fps", job.fps);
    push_opt(&mut args, "--output", job.output_path.to_string_lossy());
    push_opt(&mut args, "--backend", job.backend.wire_name());
    push_opt(
        &mut args,
        "--bridge-mode",
        if job.no_bridge { "none" } else { "required" },
    );
    push_opt(&mut args, "--frame-timeout-ms", job.frame_timeout_ms);
    if let Some(total) = job.total_frames {
        push_opt(&mut args, "--total-frames", total);
    }
    append_security_flags(&mut args, &ctx.policy);
    append_capture_flags(&mut args, &capture);

    let extra_env = if !job.backend.is_gpu() {
        crate::chunked_render::cpu_worker_extra_env(false)
    } else {
        Vec::new()
    };
    let started = Instant::now();
    let mut worker = spawn_worker(&WorkerSpawnSpec {
        worker_binary,
        cef_dir,
        args,
        extra_env,
        enable_cmd_pipe: false,
        shm_fd: None,
        shm_name: None,
        slot_count: None,
    })?;
    let pgid = worker.pgid();
    cancel.register_pgid(pgid);

    let (event_tx, event_rx) = mpsc::channel::<OrchEvent>();
    let progress_reader = worker
        .take_progress_reader()
        .expect("freshly spawned worker always owns progress reader");
    let reader_handle = spawn_progress_reader_thread(progress_reader, event_tx);

    let preview_bound_ms = job
        .frame_timeout_ms
        .saturating_mul(job.frames.len() as u64)
        .saturating_add(15_000);
    let preview_deadline = started + Duration::from_millis(preview_bound_ms);

    let mut written_paths = Vec::with_capacity(validated_paths.len());
    let mut worker_error: Option<StructuredError> = None;
    let mut read_err: Option<StructuredError> = None;
    let mut render_ms: Option<u64> = None;
    let mut timed_out = false;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let now = Instant::now();
        if now >= preview_deadline {
            timed_out = true;
            break;
        }
        let wait_step = preview_deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(50));
        match event_rx.recv_timeout(wait_step) {
            Ok(OrchEvent::WorkerMsg(msg)) => match msg {
                WorkerMessage::PreviewWritten { path, .. } => {
                    written_paths.push(path);
                }
                WorkerMessage::Completed { elapsed_ms, .. } => {
                    render_ms = Some(elapsed_ms);
                    break;
                }
                WorkerMessage::TabError { error, .. } | WorkerMessage::Error(error) => {
                    if worker_error.is_none() {
                        worker_error = Some(error);
                    }
                    break;
                }
                _ => {}
            },
            Ok(OrchEvent::WorkerReadErr {
                err,
                clean_teardown_io,
            }) => {
                // Windows loopback TCP workers may close with WSAECONNRESET (os error 10054) while
                // exiting; once every requested preview frame has arrived (or a structured worker
                // error was already received), treat that teardown reset/EOF as clean end-of-stream.
                let allow_clean =
                    written_paths.len() >= validated_paths.len() || worker_error.is_some();
                if clean_teardown_io && allow_clean {
                    break;
                }
                read_err = Some(err);
                break;
            }
            Ok(OrchEvent::WorkerEof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                break;
            }
            Ok(OrchEvent::EncodeWritten { .. }) | Ok(OrchEvent::EncodeFailed(_)) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }

    if cancel.is_cancelled() || timed_out || read_err.is_some() {
        worker.terminate_and_reap();
        let _ = reader_handle.join();
        cancel.unregister_pgid(pgid);
        reap_process_group_nonblocking(pgid);
        if let Some(err) = read_err {
            return Err(err);
        }
        if timed_out && !cancel.is_cancelled() {
            return Err(StructuredError::new(
                ErrorCode::FrameTimeout,
                format!("Preview render exceeded hard timeout of {preview_bound_ms}ms."),
                "Reduce frame count or increase --frame-timeout-ms.",
                true,
            ));
        }
        return Err(StructuredError::new(
            ErrorCode::JobCancelled,
            "Preview render job was cancelled.",
            "Re-run render_frame when ready.",
            false,
        ));
    }

    if let Some(err) = worker_error {
        let _ = worker.wait_or_terminate(Duration::from_millis(200));
        let _ = reader_handle.join();
        cancel.unregister_pgid(pgid);
        reap_process_group_nonblocking(pgid);
        return Err(err);
    }

    // Bound exit wait after `Completed` / EOF so a worker keeping the progress pipe open cannot
    // hang the caller indefinitely.
    let exit_status = worker.wait_or_terminate(Duration::from_millis(200));
    let _ = reader_handle.join();
    cancel.unregister_pgid(pgid);
    reap_process_group_nonblocking(pgid);

    if cancel.is_cancelled() {
        return Err(StructuredError::new(
            ErrorCode::JobCancelled,
            "Preview render job was cancelled.",
            "Re-run render_frame when ready.",
            false,
        ));
    }
    if written_paths.len() != validated_paths.len() {
        return Err(StructuredError::new(
            ErrorCode::InternalError,
            format!(
                "Worker confirmed {} preview writes for {} requested frames.",
                written_paths.len(),
                validated_paths.len()
            ),
            "Ensure cef-rs-worker is built from the same revision as cef-rs-renderer, then retry.",
            true,
        ));
    }

    // Revalidate every worker-reported preview path against the parent's SecurityPolicy and
    // expected validated output set so a compromised/buggy worker cannot redirect callers
    // (including MCP `return_base64`) to an arbitrary file outside `allowed_dir`.
    let mut expected_remaining: HashSet<PathBuf> = validated_paths.iter().cloned().collect();
    let mut verified_paths = Vec::with_capacity(written_paths.len());
    for reported in &written_paths {
        let resolved = ctx.policy.validate_output_path(reported)?;
        if !expected_remaining.remove(&resolved) {
            return Err(protocol_violation(format!(
                "Worker reported unexpected or duplicate preview output path '{}' (not in validated target paths).",
                reported.display()
            )));
        }
        verified_paths.push(resolved);
    }

    let status = match exit_status.map_err(|err| {
        StructuredError::new(
            ErrorCode::InternalError,
            format!("Failed waiting for cef-rs-worker: {err}"),
            "Retry.",
            true,
        )
    })? {
        Some(status) => status,
        None => {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                "cef-rs-worker did not exit cleanly after preview completion and was terminated.",
                "Check stderr logs and run `cef-rs-renderer doctor`.",
                true,
            ));
        }
    };
    if !status.success() {
        return Err(StructuredError::new(
            ErrorCode::InternalError,
            format!("cef-rs-worker exited abnormally with status {status}."),
            "Check stderr logs and run `cef-rs-renderer doctor`.",
            true,
        ));
    }

    Ok(PreviewResult {
        frames: job.frames.clone(),
        output_paths: verified_paths,
        render_ms: render_ms.unwrap_or_else(|| started.elapsed().as_millis() as u64),
    })
}

enum EncodeCmd {
    WriteSlot { frame: u32, slot_id: usize },
    Finish,
    Abort,
}

fn protocol_violation(message: impl Into<String>) -> StructuredError {
    StructuredError::new(
        ErrorCode::InternalError,
        message,
        "Ensure cef-rs-renderer and cef-rs-worker are built from the same revision, then retry.",
        false,
    )
}

/// Tracks which shared-memory slot is currently assigned to which tab/frame so `FrameReady`
/// messages cannot claim stale, duplicate, or mismatched slots.
#[derive(Default)]
struct InFlightSlots {
    by_slot: HashMap<usize, (usize, u32)>,
}

impl InFlightSlots {
    fn record_assignment(&mut self, slot_id: usize, tab_id: usize, frame: u32) -> RenderResult<()> {
        if let Some(previous) = self.by_slot.insert(slot_id, (tab_id, frame)) {
            return Err(protocol_violation(format!(
                "Slot {slot_id} was already assigned to tab {} for frame {} before reassignment to tab {tab_id} for frame {frame}.",
                previous.0, previous.1
            )));
        }
        Ok(())
    }

    fn accept_ready(&mut self, slot_id: usize, tab_id: usize, frame: u32) -> RenderResult<()> {
        let Some(assigned) = self.by_slot.remove(&slot_id) else {
            return Err(protocol_violation(format!(
                "FrameReady referenced slot {slot_id} for frame {frame} on tab {tab_id}, but that slot is not in flight."
            )));
        };
        if assigned != (tab_id, frame) {
            return Err(protocol_violation(format!(
                "FrameReady claimed slot {slot_id} for tab {tab_id} frame {frame}, but it was assigned to tab {} frame {}.",
                assigned.0, assigned.1
            )));
        }
        Ok(())
    }
}

enum OrchEvent {
    WorkerMsg(WorkerMessage),
    WorkerReadErr {
        err: StructuredError,
        clean_teardown_io: bool,
    },
    WorkerEof,
    EncodeWritten {
        slot_id: usize,
    },
    EncodeFailed(StructuredError),
}

fn spawn_ffmpeg_writer_thread(
    mut ffmpeg: FfmpegPipe,
    region: Arc<ShmRegion>,
    event_tx: mpsc::Sender<OrchEvent>,
) -> (
    mpsc::Sender<EncodeCmd>,
    std::thread::JoinHandle<RenderResult<()>>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<EncodeCmd>();
    let handle = std::thread::spawn(move || -> RenderResult<()> {
        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                EncodeCmd::WriteSlot { frame, slot_id } => {
                    let slice = region.slot_slice(slot_id);
                    if let Err(err) = ffmpeg.write_bgra_frame(frame, slice) {
                        let _ = event_tx.send(OrchEvent::EncodeFailed(err.clone()));
                        ffmpeg.abort_pipe();
                        return Err(err);
                    }
                    let _ = event_tx.send(OrchEvent::EncodeWritten { slot_id });
                }
                EncodeCmd::Finish => return ffmpeg.finish_pipe(),
                EncodeCmd::Abort => {
                    ffmpeg.abort_pipe();
                    return Ok(());
                }
            }
        }
        ffmpeg.abort_pipe();
        Ok(())
    });
    (cmd_tx, handle)
}

fn spawn_progress_reader_thread(
    mut reader: std::io::BufReader<platform::ipc::IpcReader>,
    event_tx: mpsc::Sender<OrchEvent>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut line = Vec::with_capacity(256);
        let mut line_no: u64 = 0;
        loop {
            match read_bounded_ipc_line(&mut reader, &mut line, MAX_IPC_LINE_BYTES) {
                Ok(BoundedLine::Eof) => {
                    let _ = event_tx.send(OrchEvent::WorkerEof);
                    break;
                }
                Ok(BoundedLine::ExceededLimit) => {
                    line_no += 1;
                    let err = ipc_line_too_long_error(&line, line_no, MAX_IPC_LINE_BYTES);
                    let _ = event_tx.send(OrchEvent::WorkerReadErr {
                        err,
                        clean_teardown_io: false,
                    });
                    break;
                }
                Ok(BoundedLine::Line) => {
                    line_no += 1;
                    match parse_worker_message_bytes(&line, line_no) {
                        Ok(Some(msg)) => {
                            if event_tx.send(OrchEvent::WorkerMsg(msg)).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let _ = event_tx.send(OrchEvent::WorkerReadErr {
                                err,
                                clean_teardown_io: false,
                            });
                            break;
                        }
                    }
                }
                Err(err) => {
                    let clean_teardown_io = is_clean_teardown_ipc_error(&err);
                    let _ = event_tx.send(OrchEvent::WorkerReadErr {
                        err: worker_ipc_read_error(err),
                        clean_teardown_io,
                    });
                    break;
                }
            }
        }
    })
}

fn dispatch_available(
    idle_tabs: &mut VecDeque<usize>,
    shm_pool: &mut ShmPool,
    dispatcher: &mut FrameDispatcher,
    worker: &mut WorkerProcess,
    in_flight: &mut InFlightSlots,
    first_frame_guard: &mut FirstFrameGuard,
) -> RenderResult<()> {
    while !idle_tabs.is_empty() && shm_pool.free_count() > 0 {
        let Some(frame) = dispatcher.next_frame_if_allowed() else {
            break;
        };
        let Some(slot_id) = shm_pool.acquire() else {
            break;
        };
        let tab_id = idle_tabs.pop_front().unwrap();
        if let Err(err) = worker.send_command(&WorkerCommand::AssignFrame {
            tab_id,
            frame,
            slot_id,
        }) {
            shm_pool.release(slot_id);
            idle_tabs.push_front(tab_id);
            return Err(err);
        }
        if let Err(err) = in_flight.record_assignment(slot_id, tab_id, frame) {
            shm_pool.release(slot_id);
            return Err(err);
        }
        first_frame_guard.on_first_frame_assigned();
    }
    Ok(())
}

pub fn run_render_job(
    ctx: &RuntimeContext,
    job: &RenderJob,
    cancel: Arc<CancellationHandle>,
    on_progress: Option<ProgressCallback>,
) -> RenderResult<RenderSummary> {
    run_render_job_with_capture(ctx, job, CaptureConfig::default(), cancel, on_progress)
}

pub fn run_render_job_with_capture(
    ctx: &RuntimeContext,
    job: &RenderJob,
    capture: CaptureConfig,
    cancel: Arc<CancellationHandle>,
    on_progress: Option<ProgressCallback>,
) -> RenderResult<RenderSummary> {
    let capture = crate::chunked_render::resolve_effective_capture(job.backend, capture);
    if crate::chunked_render::should_use_chunked_render(job, &capture) {
        return crate::chunked_render::run_chunked_render_job(
            ctx,
            job,
            capture,
            cancel,
            on_progress,
        );
    }
    ensure_child_subreaper();
    let resolved_output = job.validate(&ctx.policy)?;
    let (worker_binary, cef_dir) = resolve_worker_and_cef(ctx)?;

    let tabs = job.workers.max(1).min(job.total_frames as usize);
    let mut dispatcher = FrameDispatcher::new(job.total_frames, tabs);
    let slot_count = dispatcher.window_size + 2;
    let expected_pix_fmt = cef_rs_core::planned_pixel_format_for_job(
        &capture,
        job.backend.is_gpu(),
        job.width,
        job.height,
        cef_rs_core::PINNED_CEF_MAJOR_FOR_CAPTURE,
        cef_rs_encoder::detect_gpu_vendor_strings(),
    );
    let mut shm_pool =
        ShmPool::new_for_pixel_format(slot_count, job.width, job.height, expected_pix_fmt)?;

    let duration_sec = job
        .audio_path
        .as_ref()
        .map(|_| job.total_frames as f64 / job.fps as f64);
    let ffmpeg = FfmpegPipe::spawn_with_options(
        &FfmpegPipeConfig {
            width: job.width,
            height: job.height,
            fps: job.fps,
            encoding: &job.encoding,
            output_path: &resolved_output,
            audio_path: job.audio_path.as_deref(),
            duration_sec,
            prefer_nvenc: job.backend.is_gpu(),
        },
        &FfmpegSpawnOptions {
            pixel_format: expected_pix_fmt,
            transparent: capture.transparent,
            alpha_codec: capture.alpha_codec,
            ..FfmpegSpawnOptions::default()
        },
    )?;
    cancel.set_ffmpeg_pid(Some(ffmpeg.child_id()));

    let mut args = Vec::with_capacity(26);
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
    let extra_env = if !job.backend.is_gpu() {
        crate::chunked_render::cpu_worker_extra_env(false)
    } else {
        Vec::new()
    };
    let started = Instant::now();
    let mut worker = match spawn_worker(&WorkerSpawnSpec {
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
            ffmpeg.abort_pipe();
            cancel.set_ffmpeg_pid(None);
            emit_terminal(&on_progress, ProgressEventKind::Failed, 0, job.total_frames);
            return Err(err);
        }
    };

    let pgid = worker.pgid();
    cancel.register_pgid(pgid);

    let (event_tx, event_rx) = mpsc::channel::<OrchEvent>();
    let (encode_tx, encode_handle) =
        spawn_ffmpeg_writer_thread(ffmpeg, shm_pool.region(), event_tx.clone());
    let progress_reader = worker
        .take_progress_reader()
        .expect("freshly spawned worker always owns progress reader");
    let reader_handle = spawn_progress_reader_thread(progress_reader, event_tx);

    let mut idle_tabs: VecDeque<usize> = VecDeque::with_capacity(tabs);
    let mut worker_ready_seen = false;
    let mut seen_ready_tabs = vec![false; tabs];
    let mut reorder: BTreeMap<u32, usize> = BTreeMap::new();
    let mut in_flight = InFlightSlots::default();
    let mut next_submit: u32 = 0;
    let mut fatal_error: Option<StructuredError> = None;
    let mut worker_eof = false;
    let first_frame_timeout =
        ACCELERATED_FIRST_FRAME_PROBE_TIMEOUT.min(Duration::from_millis(job.frame_timeout_ms));
    let mut first_frame_guard = FirstFrameGuard::new(capture.capture_mode, first_frame_timeout);
    let mut auto_fallback_reason: Option<String> = None;

    while !dispatcher.is_complete() {
        if cancel.is_cancelled() {
            break;
        }
        match event_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(OrchEvent::WorkerMsg(msg)) => match msg {
                WorkerMessage::WorkerReady {
                    protocol_version,
                    caps,
                    ..
                } => {
                    if worker_ready_seen {
                        fatal_error = Some(protocol_violation(
                            "Worker emitted duplicate WorkerReady handshake.",
                        ));
                        break;
                    }
                    if protocol_version != WORKER_PROTOCOL_VERSION {
                        fatal_error = Some(protocol_violation(format!(
                            "Worker protocol version mismatch: worker speaks v{protocol_version}, orchestrator requires v{WORKER_PROTOCOL_VERSION}."
                        )));
                        break;
                    }
                    if should_auto_fallback_on_caps_mismatch(
                        capture.capture_mode,
                        expected_pix_fmt,
                        shm_pool.slot_bytes(),
                        &caps,
                    ) {
                        let reason = caps.fallback_reason.clone().unwrap_or_else(|| {
                            format!(
                                "worker resolved to '{}' ({:?}) while parent planned {:?}",
                                caps.backend, caps.pix_fmt, expected_pix_fmt
                            )
                        });
                        auto_fallback_reason = Some(format!(
                            "accelerated capture probe fell back to cpu-onpaint ({reason}); restarting with cpu-onpaint"
                        ));
                        break;
                    }
                    if caps.frame_bytes != 0 && caps.frame_bytes != shm_pool.slot_bytes() {
                        fatal_error = Some(protocol_violation(format!(
                            "Worker negotiated capture frame_bytes={} ({:?}, backend {}), but parent SHM slot size is {} bytes.",
                            caps.frame_bytes, caps.pix_fmt, caps.backend, shm_pool.slot_bytes()
                        )));
                        break;
                    }
                    if caps.frame_bytes != 0 && caps.pix_fmt != expected_pix_fmt {
                        fatal_error = Some(protocol_violation(format!(
                            "Worker negotiated capture pixel format {:?}, but parent expects {:?}.",
                            caps.pix_fmt, expected_pix_fmt
                        )));
                        break;
                    }
                    if let Some(reason) = &caps.fallback_reason {
                        eprintln!(
                            "[cef-rs] capture backend '{}' ({:?}, {} bytes/frame): {}",
                            caps.backend, caps.pix_fmt, caps.frame_bytes, reason
                        );
                    }
                    worker_ready_seen = true;
                    first_frame_guard.on_worker_ready(&caps);
                }
                WorkerMessage::TabReady { tab_id } => {
                    if !worker_ready_seen {
                        fatal_error = Some(protocol_violation(format!(
                            "Worker emitted TabReady for tab {tab_id} before completing the WorkerReady handshake."
                        )));
                        break;
                    }
                    if tab_id >= tabs {
                        fatal_error = Some(protocol_violation(format!(
                            "Worker emitted TabReady for unknown tab {tab_id} (expected 0..{tabs})."
                        )));
                        break;
                    }
                    if seen_ready_tabs[tab_id] {
                        fatal_error = Some(protocol_violation(format!(
                            "Worker emitted duplicate TabReady for tab {tab_id}."
                        )));
                        break;
                    }
                    seen_ready_tabs[tab_id] = true;
                    idle_tabs.push_back(tab_id);
                    if let Err(err) = dispatch_available(
                        &mut idle_tabs,
                        &mut shm_pool,
                        &mut dispatcher,
                        &mut worker,
                        &mut in_flight,
                        &mut first_frame_guard,
                    ) {
                        fatal_error = Some(err);
                        break;
                    }
                }
                WorkerMessage::FrameReady {
                    tab_id,
                    frame,
                    slot_id,
                } => {
                    if !worker_ready_seen {
                        fatal_error = Some(protocol_violation(format!(
                            "Worker emitted FrameReady for frame {frame} on tab {tab_id} before completing the WorkerReady handshake."
                        )));
                        break;
                    }
                    first_frame_guard.on_frame_ready();
                    if !shm_pool.is_in_use(slot_id) {
                        fatal_error = Some(protocol_violation(format!(
                            "FrameReady referenced slot {slot_id}, which is not currently owned by the shared-memory pool."
                        )));
                        break;
                    }
                    if let Err(err) = in_flight.accept_ready(slot_id, tab_id, frame) {
                        fatal_error = Some(err);
                        break;
                    }
                    if frame >= job.total_frames || frame < next_submit {
                        fatal_error = Some(protocol_violation(format!(
                            "FrameReady contained invalid or duplicate frame {frame} on tab {tab_id} (next expected frame: {next_submit}, total: {}).",
                            job.total_frames
                        )));
                        break;
                    }
                    if reorder.insert(frame, slot_id).is_some() {
                        fatal_error = Some(protocol_violation(format!(
                            "FrameReady contained invalid or duplicate frame {frame} on tab {tab_id} (next expected frame: {next_submit}, total: {}).",
                            job.total_frames
                        )));
                        break;
                    }
                    idle_tabs.push_back(tab_id);

                    while let Some(ready_slot) = reorder.remove(&next_submit) {
                        if encode_tx
                            .send(EncodeCmd::WriteSlot {
                                frame: next_submit,
                                slot_id: ready_slot,
                            })
                            .is_err()
                        {
                            fatal_error = Some(StructuredError::new(
                                ErrorCode::EncoderFailed,
                                "FFmpeg writer thread terminated unexpectedly.",
                                "Inspect FFmpeg stderr logs and disk space.",
                                true,
                            ));
                            break;
                        }
                        next_submit += 1;
                    }
                    if fatal_error.is_some() {
                        break;
                    }
                    if let Err(err) = dispatch_available(
                        &mut idle_tabs,
                        &mut shm_pool,
                        &mut dispatcher,
                        &mut worker,
                        &mut in_flight,
                        &mut first_frame_guard,
                    ) {
                        fatal_error = Some(err);
                        break;
                    }
                }
                WorkerMessage::TabError { error, .. } | WorkerMessage::Error(error) => {
                    fatal_error = Some(error);
                    break;
                }
                WorkerMessage::PreviewWritten { .. } | WorkerMessage::Completed { .. } => {}
            },
            Ok(OrchEvent::EncodeWritten { slot_id }) => {
                shm_pool.release(slot_id);
                dispatcher.mark_encoded();

                if let Some(cb) = &on_progress {
                    let done = dispatcher.next_encode;
                    let elapsed = started.elapsed().as_secs_f64();
                    let fps =
                        (elapsed > 0.05).then(|| (done as f64 / elapsed * 10.0).round() / 10.0);
                    let eta_sec = fps.filter(|&r| r > 0.0).map(|rate| {
                        ((job.total_frames.saturating_sub(done) as f64 / rate) * 10.0).round()
                            / 10.0
                    });
                    cb(ProgressEvent {
                        event: ProgressEventKind::Progress,
                        completed_frames: done,
                        total_frames: job.total_frames,
                        active_workers: tabs,
                        fps,
                        eta_sec,
                    });
                }

                if !dispatcher.is_complete() {
                    if let Err(err) = dispatch_available(
                        &mut idle_tabs,
                        &mut shm_pool,
                        &mut dispatcher,
                        &mut worker,
                        &mut in_flight,
                        &mut first_frame_guard,
                    ) {
                        fatal_error = Some(err);
                        break;
                    }
                }
            }
            Ok(OrchEvent::EncodeFailed(err)) | Ok(OrchEvent::WorkerReadErr { err, .. }) => {
                fatal_error = Some(err);
                break;
            }
            Ok(OrchEvent::WorkerEof) => {
                worker_eof = true;
                if next_submit < job.total_frames {
                    fatal_error = Some(StructuredError::new(
                        ErrorCode::InternalError,
                        format!(
                            "cef-rs-worker closed IPC stream early after {next_submit}/{} frames.",
                            job.total_frames
                        ),
                        "Check stderr logs and run `cef-rs-renderer doctor`.",
                        true,
                    ));
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => match first_frame_guard.poll(Instant::now()) {
                FirstFrameAction::Wait => {}
                FirstFrameAction::FallbackToCpu => {
                    auto_fallback_reason = Some(
                        "accelerated capture received no first frame; falling back to cpu-onpaint"
                            .to_string(),
                    );
                    break;
                }
                FirstFrameAction::FailStrict => {
                    fatal_error = Some(StructuredError::new(
                            ErrorCode::InternalError,
                            format!(
                                "Accelerated capture backend '{}' produced no first frame within {}ms after frame dispatch; --capture-mode gpu is strict and will not fall back.",
                                first_frame_guard.backend_name(),
                                first_frame_timeout.as_millis()
                            ),
                            "Use --capture-mode auto for automatic CpuOnPaint fallback or inspect the GPU driver and worker logs.",
                            true,
                        ));
                    break;
                }
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !dispatcher.is_complete() {
                    fatal_error = Some(StructuredError::new(
                        ErrorCode::InternalError,
                        "Orchestrator event channel disconnected before render completion.",
                        "Retry the render.",
                        true,
                    ));
                }
                break;
            }
        }
    }

    if let Some(reason) = auto_fallback_reason {
        eprintln!("[cef-rs] {reason}");
        let _ = worker.send_command(&WorkerCommand::Shutdown);
        worker.close_cmd_pipe();
        let _ = encode_tx.send(EncodeCmd::Abort);
        worker.terminate_and_reap();
        let _ = encode_handle.join();
        let _ = reader_handle.join();
        cancel.unregister_pgid(pgid);
        cancel.set_ffmpeg_pid(None);
        reap_process_group_nonblocking(pgid);
        let fallback_capture = CaptureConfig {
            capture_mode: CaptureMode::Cpu,
            ..capture.clone()
        };
        return run_render_job_with_capture(ctx, job, fallback_capture, cancel, on_progress);
    }

    // Tear down worker and central FFmpeg cleanly.
    if fatal_error.is_some() || cancel.is_cancelled() {
        let _ = worker.send_command(&WorkerCommand::Shutdown);
        worker.close_cmd_pipe();
        let _ = encode_tx.send(EncodeCmd::Abort);
        cancel.cancel();
        worker.terminate_and_reap();
        let _ = encode_handle.join();
        let _ = reader_handle.join();
        cancel.unregister_pgid(pgid);
        cancel.set_ffmpeg_pid(None);
        reap_process_group_nonblocking(pgid);

        if let Some(err) = fatal_error {
            emit_terminal(
                &on_progress,
                ProgressEventKind::Failed,
                dispatcher.next_encode,
                job.total_frames,
            );
            return Err(err);
        }
        emit_terminal(
            &on_progress,
            ProgressEventKind::Cancelled,
            dispatcher.next_encode,
            job.total_frames,
        );
        return Err(StructuredError::new(
            ErrorCode::JobCancelled,
            "Render job was cancelled by caller.",
            "Start a new render job when ready.",
            false,
        ));
    }

    // Success path: ask worker to shut down, finalize central FFmpeg (atomic rename), reap worker.
    let _ = worker.send_command(&WorkerCommand::Shutdown);
    worker.close_cmd_pipe();
    let _ = encode_tx.send(EncodeCmd::Finish);

    let encode_result = match encode_handle.join() {
        Ok(res) => res,
        Err(_) => Err(StructuredError::new(
            ErrorCode::EncoderFailed,
            "FFmpeg writer thread panicked during finalization.",
            "Inspect FFmpeg stderr logs and disk space.",
            false,
        )),
    };

    if !worker_eof {
        let _ = worker.wait_or_terminate(Duration::from_secs(6));
    } else {
        let _ = worker.wait();
    }
    let _ = reader_handle.join();
    cancel.unregister_pgid(pgid);
    cancel.set_ffmpeg_pid(None);
    reap_process_group_nonblocking(pgid);

    if let Err(err) = encode_result {
        emit_terminal(
            &on_progress,
            ProgressEventKind::Failed,
            dispatcher.next_encode,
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
        workers_used: tabs,
    })
}

pub(crate) fn emit_terminal(
    cb: &Option<ProgressCallback>,
    kind: ProgressEventKind,
    completed_frames: u32,
    total_frames: u32,
) {
    if let Some(callback) = cb {
        callback(ProgressEvent {
            event: kind,
            completed_frames,
            total_frames,
            active_workers: 0,
            fps: None,
            eta_sec: Some(0.0),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_slots_accepts_exact_owner_and_rejects_stale_or_mismatched_ready() {
        let mut slots = InFlightSlots::default();
        slots.record_assignment(0, 1, 7).unwrap();
        slots.record_assignment(1, 2, 8).unwrap();

        // Duplicate assignment to an occupied slot is rejected.
        let dup = slots.record_assignment(0, 1, 7).unwrap_err();
        assert_eq!(dup.code, ErrorCode::InternalError);
        assert!(dup.message.contains("already assigned"));

        // Wrong tab/frame combination is rejected and consumes the in-flight entry.
        let mismatch = slots.accept_ready(0, 1, 8).unwrap_err();
        assert_eq!(mismatch.code, ErrorCode::InternalError);
        assert!(mismatch.message.contains("assigned to tab 1 frame 7"));

        // The remaining valid in-flight slot succeeds once, then a duplicate FrameReady is stale.
        slots.accept_ready(1, 2, 8).unwrap();
        let stale = slots.accept_ready(1, 2, 8).unwrap_err();
        assert_eq!(stale.code, ErrorCode::InternalError);
        assert!(stale.message.contains("not in flight"));
    }
    #[test]
    fn accelerated_first_frame_guard_falls_back_for_auto_and_fails_for_gpu() {
        let caps = ActiveCaptureCaps {
            backend: "win-d3d11".to_string(),
            pix_fmt: cef_rs_core::PixelFormat::Nv12,
            frame_bytes: 1920 * 1080 * 3 / 2,
            begin_frame_active: true,
            fallback_reason: None,
        };
        let mut auto_guard =
            FirstFrameGuard::new(CaptureMode::Auto, ACCELERATED_FIRST_FRAME_PROBE_TIMEOUT);
        auto_guard.on_worker_ready(&caps);
        // Must NOT expire while the page is still loading before frame 0 is dispatched.
        assert!(auto_guard.deadline.is_none());
        assert_eq!(
            auto_guard.poll(Instant::now() + Duration::from_secs(60)),
            FirstFrameAction::Wait
        );
        auto_guard.on_first_frame_assigned();
        let deadline = auto_guard
            .deadline
            .expect("accelerated auto guard arms deadline on first AssignFrame");
        // Subsequent assignments do not reset the armed deadline.
        auto_guard.on_first_frame_assigned();
        assert_eq!(auto_guard.deadline, Some(deadline));
        assert_eq!(
            auto_guard.poll(deadline - Duration::from_millis(1)),
            FirstFrameAction::Wait
        );
        assert_eq!(auto_guard.poll(deadline), FirstFrameAction::FallbackToCpu);

        let mut auto_with_frame =
            FirstFrameGuard::new(CaptureMode::Auto, ACCELERATED_FIRST_FRAME_PROBE_TIMEOUT);
        auto_with_frame.on_worker_ready(&caps);
        auto_with_frame.on_first_frame_assigned();
        auto_with_frame.on_frame_ready();
        assert_eq!(
            auto_with_frame.poll(Instant::now() + Duration::from_secs(60)),
            FirstFrameAction::Wait
        );

        let mut gpu_guard =
            FirstFrameGuard::new(CaptureMode::Gpu, ACCELERATED_FIRST_FRAME_PROBE_TIMEOUT);
        gpu_guard.on_worker_ready(&caps);
        assert!(gpu_guard.deadline.is_none());
        gpu_guard.on_first_frame_assigned();
        let deadline = gpu_guard
            .deadline
            .expect("strict gpu guard arms deadline on first AssignFrame");
        assert_eq!(gpu_guard.poll(deadline), FirstFrameAction::FailStrict);

        // CPU fallback caps never arm the accelerated first-frame guard.
        let mut cpu_guard =
            FirstFrameGuard::new(CaptureMode::Auto, ACCELERATED_FIRST_FRAME_PROBE_TIMEOUT);
        cpu_guard.on_worker_ready(&ActiveCaptureCaps {
            backend: "cpu-onpaint".to_string(),
            ..caps
        });
        cpu_guard.on_first_frame_assigned();
        assert_eq!(
            cpu_guard.poll(Instant::now() + Duration::from_secs(60)),
            FirstFrameAction::Wait
        );
    }

    #[test]
    fn should_auto_fallback_on_caps_mismatch_only_for_auto_cpu_onpaint_fallback() {
        let nv12_slot = 1920 * 1080 * 3 / 2;
        let bgra_slot = 1920 * 1080 * 4;
        let cpu_fallback_caps = ActiveCaptureCaps {
            backend: "cpu-onpaint".to_string(),
            pix_fmt: cef_rs_core::PixelFormat::Bgra8,
            frame_bytes: bgra_slot,
            begin_frame_active: true,
            fallback_reason: Some("probe failed".to_string()),
        };

        // Auto mode planned NV12, worker fell back to CpuOnPaint BGRA8 -> trigger clean CPU restart.
        assert!(should_auto_fallback_on_caps_mismatch(
            CaptureMode::Auto,
            cef_rs_core::PixelFormat::Nv12,
            nv12_slot,
            &cpu_fallback_caps
        ));

        // Strict GPU mode or already-CPU mode must NOT silently restart.
        assert!(!should_auto_fallback_on_caps_mismatch(
            CaptureMode::Gpu,
            cef_rs_core::PixelFormat::Nv12,
            nv12_slot,
            &cpu_fallback_caps
        ));
        assert!(!should_auto_fallback_on_caps_mismatch(
            CaptureMode::Cpu,
            cef_rs_core::PixelFormat::Nv12,
            nv12_slot,
            &cpu_fallback_caps
        ));

        // Matching Bgra8 slot needs no restart.
        assert!(!should_auto_fallback_on_caps_mismatch(
            CaptureMode::Auto,
            cef_rs_core::PixelFormat::Bgra8,
            bgra_slot,
            &cpu_fallback_caps
        ));

        // Non-cpu-onpaint backend with mismatched format remains a real protocol violation.
        let bad_accel_caps = ActiveCaptureCaps {
            backend: "linux-dmabuf".to_string(),
            ..cpu_fallback_caps
        };
        assert!(!should_auto_fallback_on_caps_mismatch(
            CaptureMode::Auto,
            cef_rs_core::PixelFormat::Nv12,
            nv12_slot,
            &bad_accel_caps
        ));
    }
}
