use crate::flags::{BridgeMode, WorkerMode};
use crate::platform::capture::{
    cpu_fallback::CpuOnPaintBackend, unpremultiply_bgra_to_bgra, AcceleratedCaptureBackend,
};
use crate::shm::WorkerShm;
use cef_rs_core::{
    AlphaMode, CaptureConfig, CaptureMode, ErrorCode, FrameSink, JsConsoleBuffer, StructuredError,
    WorkerMessage,
};
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const BUFFER_POOL_SLOTS: usize = 3;
/// SwiftShader at 1080p can take 550-800 ms per frame; give the bridge handshake time to finish
/// before sending any retry `BeginFrame` (avoids piling extra paints into the pipeline).
pub const FIRST_RETRY_DELAY: Duration = Duration::from_millis(1500);
pub const REPEAT_RETRY_INTERVAL: Duration = Duration::from_millis(1000);
/// Max immediate TriggerPaint actions emitted for stale OnPaint drops within one AwaitingPaint
/// state; after that the normal tick/fallback backoff takes over.
pub const MAX_STALE_PAINT_FAST_RETRIES: u32 = 3;
pub const FRAME_TOKEN_MASK: u32 = 0x00FF_FFFF;

/// 24-bit non-zero token painted into the 1x1 sentinel pixel at `(0, height)` for `frame`.
/// `frame + 1` keeps frame 0 distinguishable from an unpainted/black sentinel row.
pub fn frame_sentinel_token(frame: u32) -> u32 {
    let token = frame.wrapping_add(1) & FRAME_TOKEN_MASK;
    if token == 0 {
        1
    } else {
        token
    }
}

/// Decodes the 24-bit sentinel token from one BGRA pixel (B, G, R, A byte order).
#[allow(dead_code)]
pub fn sentinel_token_from_bgra(pixel: &[u8]) -> Option<u32> {
    if pixel.len() < 4 {
        return None;
    }
    Some(((pixel[0] as u32) << 16) | ((pixel[1] as u32) << 8) | (pixel[2] as u32))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepperState {
    Loading,
    Idle,
    WaitingForBuffer(u32),
    Seeking { frame: u32, slot_id: usize },
    AwaitingPaint { frame: u32, slot_id: usize },
    Closing,
}

#[derive(Debug)]
pub struct PumpState {
    pub next_work_at: Option<Instant>,
    pub shutdown_requested: bool,
}

impl Default for PumpState {
    fn default() -> Self {
        Self {
            next_work_at: Some(Instant::now()),
            shutdown_requested: false,
        }
    }
}

pub struct PumpSignal {
    pub state: Mutex<PumpState>,
    pub condvar: Condvar,
}

impl PumpSignal {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(PumpState::default()),
            condvar: Condvar::new(),
        })
    }

    pub fn schedule_work(&self, delay_ms: i64) {
        let clamped_ms = delay_ms.clamp(0, 4) as u64;
        let target = Instant::now() + Duration::from_millis(clamped_ms);
        let mut guard = self.state.lock().unwrap();
        guard.next_work_at = match guard.next_work_at {
            Some(existing) if existing < target => Some(existing),
            _ => Some(target),
        };
        self.condvar.notify_one();
    }

    pub fn notify_buffer_freed(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.next_work_at = Some(Instant::now());
        self.condvar.notify_one();
    }

    pub fn request_shutdown(&self) {
        self.state.lock().unwrap().shutdown_requested = true;
        self.condvar.notify_one();
    }
}

pub struct ProgressWriter {
    writer: Option<Box<dyn Write + Send>>,
    shutdown: Option<Box<dyn FnOnce() + Send>>,
    line_buf: Vec<u8>,
}

impl ProgressWriter {
    #[cfg(test)]
    pub fn from_writer(writer: Option<Box<dyn Write + Send>>) -> Self {
        Self::from_writer_with_shutdown(writer, None)
    }

    pub fn from_writer_with_shutdown(
        writer: Option<Box<dyn Write + Send>>,
        shutdown: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        Self {
            writer,
            shutdown,
            line_buf: Vec::with_capacity(256),
        }
    }

    pub fn send(&mut self, msg: &WorkerMessage) {
        if let Some(writer) = &mut self.writer {
            self.line_buf.clear();
            if serde_json::to_writer(&mut self.line_buf, msg).is_ok() {
                self.line_buf.push(b'\n');
                let _ = writer.write_all(&self.line_buf);
                let _ = writer.flush();
            }
        }
    }

    /// Flushes and closes the IPC transport cleanly. On Windows TCP IPC the shutdown hook calls
    /// `TcpStream::shutdown(Shutdown::Both)` so Winsock sends FIN instead of RST on process exit.
    pub fn shutdown(&mut self) {
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.flush();
            drop(writer);
        }
        if let Some(shutdown) = self.shutdown.take() {
            shutdown();
        }
    }
}

impl Drop for ProgressWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum EncoderCommand {
    Frame {
        frame_index: u32,
        path: PathBuf,
        buffer: Vec<u8>,
        width: u32,
        height: u32,
    },
    Finish,
    Abort,
}

/// Asynchronous PNG writer pool used exclusively by single-tab `--mode preview`.
pub struct BackgroundEncoder {
    tx: Option<mpsc::Sender<EncoderCommand>>,
    recycle_rx: mpsc::Receiver<Vec<u8>>,
    completed_rx: mpsc::Receiver<(u32, PathBuf)>,
    error_slot: Arc<Mutex<Option<(u32, StructuredError)>>>,
    handle: Option<JoinHandle<Result<(), StructuredError>>>,
}

impl BackgroundEncoder {
    pub fn spawn(
        mut sink: Box<dyn FrameSink>,
        width: u32,
        height: u32,
        pump_signal: Arc<PumpSignal>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let (recycle_tx, recycle_rx) = mpsc::channel();
        let (completed_tx, completed_rx) = mpsc::channel();
        let error_slot = Arc::new(Mutex::new(None));
        let err_clone = Arc::clone(&error_slot);

        let frame_bytes = (width as usize) * (height as usize) * 4;
        for _ in 0..BUFFER_POOL_SLOTS {
            let _ = recycle_tx.send(vec![0u8; frame_bytes]);
        }

        let handle = std::thread::spawn(move || -> Result<(), StructuredError> {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    EncoderCommand::Frame {
                        frame_index,
                        path,
                        buffer,
                        width,
                        height,
                    } => {
                        if let Err(err) = sink.write_frame(frame_index, &buffer, width, height) {
                            *err_clone.lock().unwrap() = Some((frame_index, err.clone()));
                            pump_signal.schedule_work(0);
                            sink.abort();
                            return Err(err);
                        }
                        let _ = completed_tx.send((frame_index, path));
                        let _ = recycle_tx.send(buffer);
                        pump_signal.notify_buffer_freed();
                    }
                    EncoderCommand::Finish => return sink.finish(),
                    EncoderCommand::Abort => {
                        sink.abort();
                        return Ok(());
                    }
                }
            }
            sink.abort();
            Ok(())
        });

        Self {
            tx: Some(tx),
            recycle_rx,
            completed_rx,
            error_slot,
            handle: Some(handle),
        }
    }

    pub fn try_acquire_buffer(&self) -> Option<Vec<u8>> {
        self.recycle_rx.try_recv().ok()
    }

    pub fn submit_frame(
        &self,
        frame_index: u32,
        path: PathBuf,
        buffer: Vec<u8>,
        width: u32,
        height: u32,
    ) -> bool {
        self.tx.as_ref().is_some_and(|tx| {
            tx.send(EncoderCommand::Frame {
                frame_index,
                path,
                buffer,
                width,
                height,
            })
            .is_ok()
        })
    }

    pub fn take_completed(&self) -> Vec<(u32, PathBuf)> {
        let mut completed = Vec::new();
        while let Ok(item) = self.completed_rx.try_recv() {
            completed.push(item);
        }
        completed
    }

    pub fn take_error(&self) -> Option<(u32, StructuredError)> {
        self.error_slot.lock().unwrap().take()
    }

    pub fn finish(mut self) -> Result<Vec<(u32, PathBuf)>, StructuredError> {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(EncoderCommand::Finish);
        }
        let joined = self.handle.take().map(JoinHandle::join);
        let result = match joined {
            Some(Ok(Ok(()))) => Ok(()),
            Some(Ok(Err(err))) => Err(err),
            Some(Err(_)) => Err(StructuredError::new(
                ErrorCode::EncoderFailed,
                "Background preview encoder thread panicked.",
                "Verify destination directory permissions and disk space.",
                false,
            )),
            None => Ok(()),
        };
        result.map(|()| self.take_completed())
    }

    pub fn abort(mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(EncoderCommand::Abort);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StepperAction {
    None,
    SeekFrame {
        frame: u32,
        fps: u32,
        total_frames: Option<u32>,
    },
    CommitBeginFrame,
    TriggerPaint,
    FallbackInvalidate,
    FinishAndClose,
    AbortAll,
}

pub struct FrameStepper {
    pub tab_id: usize,
    pub mode: WorkerMode,
    pub bridge_mode: BridgeMode,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub total_frames: Option<u32>,
    pub frame_timeout: Duration,
    pub preview_paths: Vec<PathBuf>,
    pub state: StepperState,
    pub preview_queue: VecDeque<u32>,
    pub frame_counter: usize,
    pub load_ended: bool,
    pub bridge_ready: bool,
    pub reserved_buffer: Option<Vec<u8>>,
    pub retry_count: u32,
    pub stale_paint_drops: u64,
    pub stale_paint_fast_retries: u32,
    pub pending_accelerated_retry: bool,
    pub last_retry_at: Instant,
    pub state_entered_at: Instant,
    pub started_at: Instant,
    pub console_errors: JsConsoleBuffer,
    pub fatal_error: Option<StructuredError>,
    pub pump_signal: Arc<PumpSignal>,
    pub progress: Arc<Mutex<ProgressWriter>>,
    pub shm: Option<Arc<WorkerShm>>,
    pub encoder: Option<BackgroundEncoder>,
    pub capture_config: CaptureConfig,
    pub capture_backend: Box<dyn AcceleratedCaptureBackend>,
}

impl FrameStepper {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tab_id: usize,
        mode: WorkerMode,
        bridge_mode: BridgeMode,
        width: u32,
        height: u32,
        fps: u32,
        total_frames: Option<u32>,
        frame_timeout_ms: u64,
        preview_frames: Vec<u32>,
        preview_paths: Vec<PathBuf>,
        pump_signal: Arc<PumpSignal>,
        progress: Arc<Mutex<ProgressWriter>>,
        shm: Option<Arc<WorkerShm>>,
        encoder: Option<BackgroundEncoder>,
    ) -> Self {
        let now = Instant::now();
        Self {
            tab_id,
            mode,
            bridge_mode,
            width,
            height,
            fps,
            total_frames,
            frame_timeout: Duration::from_millis(frame_timeout_ms),
            preview_paths,
            state: StepperState::Loading,
            preview_queue: VecDeque::from(preview_frames),
            frame_counter: 0,
            load_ended: false,
            bridge_ready: false,
            reserved_buffer: None,
            retry_count: 0,
            stale_paint_drops: 0,
            stale_paint_fast_retries: 0,
            pending_accelerated_retry: false,
            last_retry_at: now,
            state_entered_at: now,
            started_at: now,
            console_errors: JsConsoleBuffer::new(),
            fatal_error: None,
            pump_signal,
            progress,
            shm,
            encoder,
            capture_config: CaptureConfig::default(),
            capture_backend: Box::new(CpuOnPaintBackend::new()),
        }
    }

    pub fn set_capture_config(&mut self, capture_config: CaptureConfig) {
        self.capture_config = capture_config;
    }

    /// Returns `(tab_id, frame, shm_slot)` while awaiting an OnAcceleratedPaint frame.
    #[cfg_attr(
        not(any(target_os = "windows", target_os = "linux", target_os = "macos")),
        allow(dead_code)
    )]
    pub fn pending_accelerated_paint(&self) -> Option<(usize, u32, usize)> {
        match self.state {
            StepperState::AwaitingPaint { frame, slot_id } => Some((self.tab_id, frame, slot_id)),
            _ => None,
        }
    }

    #[cfg_attr(
        not(any(target_os = "windows", target_os = "linux", target_os = "macos")),
        allow(dead_code)
    )]
    pub fn notify_accelerated_sentinel_verified(&self) {
        self.pump_signal.schedule_work(0);
    }

    #[cfg_attr(
        not(any(target_os = "windows", target_os = "linux", target_os = "macos")),
        allow(dead_code)
    )]
    pub fn complete_accelerated_frame(&mut self, frame: u32, slot_id: usize) {
        if self.state != (StepperState::AwaitingPaint { frame, slot_id }) {
            return;
        }
        self.frame_counter += 1;
        self.transition(StepperState::Idle);
        self.emit(&WorkerMessage::FrameReady {
            tab_id: self.tab_id,
            frame,
            slot_id,
        });
    }

    #[cfg_attr(
        not(any(target_os = "windows", target_os = "linux", target_os = "macos")),
        allow(dead_code)
    )]
    pub fn on_accelerated_stale(&mut self, frame: u32) {
        self.stale_paint_drops += 1;
        if matches!(self.state, StepperState::AwaitingPaint { frame: cur, .. } if cur == frame)
            && self.stale_paint_fast_retries < MAX_STALE_PAINT_FAST_RETRIES
        {
            self.stale_paint_fast_retries += 1;
            self.pending_accelerated_retry = true;
        }
        self.pump_signal.schedule_work(0);
    }

    /// Handles a synchronous `submit_accelerated_paint` error on `TID_UI`.
    ///
    /// Always logs the failure to stderr (never silent). In strict `--capture-mode gpu`, or if
    /// accelerated capture already succeeded on an earlier frame (`frame_counter > 0`), fails
    /// fast with a structured error. In `--capture-mode auto` before the first frame succeeds,
    /// leaves the state awaiting so `FirstFrameGuard` can cleanly fall back to `CpuOnPaint`.
    #[cfg_attr(
        not(any(target_os = "windows", target_os = "linux", target_os = "macos")),
        allow(dead_code)
    )]
    pub fn on_accelerated_submit_error(
        &mut self,
        frame: u32,
        err: StructuredError,
    ) -> StepperAction {
        eprintln!(
            "[cef-rs-worker] accelerated capture error tab={} frame={}: {}",
            self.tab_id, frame, err.message
        );
        if self.capture_config.capture_mode == CaptureMode::Gpu || self.frame_counter > 0 {
            self.fail(err.with_failed_frame(Some(frame)))
        } else {
            StepperAction::None
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self.state, StepperState::Closing)
    }

    pub fn is_active_frame(&self) -> bool {
        matches!(
            self.state,
            StepperState::Seeking { .. } | StepperState::AwaitingPaint { .. }
        )
    }

    /// Extra OSR rows reserved for the frame-token sentinel. `H + 2` keeps CEF's viewport even for
    /// every valid even output height so Chromium FrameSinkVideoCapturer/DXGI texture pools are
    /// always allocated at even dimensions. `BridgeMode::None` (`--no-bridge`) uses logical height.
    pub fn sentinel_rows(&self) -> u32 {
        match self.bridge_mode {
            BridgeMode::Required => 2,
            BridgeMode::None => 0,
        }
    }

    /// Viewport height CEF should paint (logical height plus the optional sentinel rows).
    pub fn paint_height(&self) -> u32 {
        self.height.saturating_add(self.sentinel_rows())
    }

    fn emit(&self, msg: &WorkerMessage) {
        self.progress.lock().unwrap().send(msg);
    }

    fn emit_preview_written(&mut self, completed: Vec<(u32, PathBuf)>) {
        for (frame, path) in completed {
            self.emit(&WorkerMessage::PreviewWritten {
                tab_id: self.tab_id,
                frame,
                path,
            });
        }
    }

    fn drain_preview_completions(&mut self) {
        let Some(encoder) = self.encoder.as_ref() else {
            return;
        };
        let completed = encoder.take_completed();
        self.emit_preview_written(completed);
    }

    fn transition(&mut self, next: StepperState) {
        let now = Instant::now();
        self.state = next;
        self.state_entered_at = now;
        self.last_retry_at = now;
        self.retry_count = 0;
        self.stale_paint_fast_retries = 0;
        self.pending_accelerated_retry = false;
        self.pump_signal.schedule_work(0);
    }

    pub fn on_load_end(&mut self) -> StepperAction {
        if self.state != StepperState::Loading {
            return StepperAction::None;
        }
        self.load_ended = true;
        self.state_entered_at = Instant::now();
        self.maybe_leave_loading()
    }

    pub fn on_load_error(&mut self, error_text: &str) -> StepperAction {
        if self.is_terminal() {
            return StepperAction::None;
        }
        let err = StructuredError::new(
            ErrorCode::PageLoadFailed,
            format!(
                "Main frame failed to load on tab {}: {error_text}",
                self.tab_id
            ),
            "Verify the scene URL is reachable and allowed by --allow-origin / --allow-file-root.",
            true,
        )
        .with_js_console_errors(self.console_errors.to_vec());
        self.fail(err)
    }

    pub fn on_console_message(&mut self, is_error: bool, message: &str) -> (bool, StepperAction) {
        if self.is_terminal() {
            return (message.starts_with("__CEF_"), StepperAction::None);
        }
        if message == "__CEF_BRIDGE_READY__" {
            self.bridge_ready = true;
            return (true, self.maybe_leave_loading());
        }
        if let Some(rest) = message
            .strip_prefix("__CEF_FRAME_SEEKED__:")
            .or_else(|| message.strip_prefix("__CEF_FRAME_COMMIT__:"))
        {
            let action = rest
                .trim()
                .parse::<u32>()
                .ok()
                .filter(
                    |&f| matches!(self.state, StepperState::Seeking { frame, .. } if frame == f),
                )
                .map_or(StepperAction::None, |_| StepperAction::CommitBeginFrame);
            return (true, action);
        }
        if let Some(rest) = message.strip_prefix("__CEF_FRAME_READY__:") {
            if let Ok(frame) = rest.trim().parse::<u32>() {
                if let StepperState::Seeking {
                    frame: cur,
                    slot_id,
                } = self.state
                {
                    if cur == frame {
                        self.transition(StepperState::AwaitingPaint { frame, slot_id });
                        return (true, StepperAction::TriggerPaint);
                    }
                }
            }
            return (true, StepperAction::None);
        }
        if let Some(rest) = message.strip_prefix("__CEF_BRIDGE_ERROR__:") {
            self.console_errors.push(rest.to_string());
            let (failed_frame, detail) = parse_bridge_error_payload(rest);
            let err = StructuredError::new(
                ErrorCode::JsRuntimeError,
                format!("Scene JavaScript error: {detail}"),
                "Inspect js_console_errors and fix the uncaught exception in your scene script.",
                false,
            )
            .with_failed_frame(failed_frame)
            .with_js_console_errors(self.console_errors.to_vec());
            return (true, self.fail(err));
        }
        if is_error {
            self.console_errors.push(message.to_string());
        }
        (false, StepperAction::None)
    }

    fn maybe_leave_loading(&mut self) -> StepperAction {
        if self.state != StepperState::Loading {
            return StepperAction::None;
        }
        let ready = match self.bridge_mode {
            BridgeMode::None => self.load_ended,
            BridgeMode::Required => self.load_ended && self.bridge_ready,
        };
        if !ready {
            return StepperAction::None;
        }

        match self.mode {
            WorkerMode::Render => {
                self.transition(StepperState::Idle);
                self.emit(&WorkerMessage::TabReady {
                    tab_id: self.tab_id,
                });
                StepperAction::None
            }
            WorkerMode::Preview => self.advance_preview_queue(),
            WorkerMode::Probe => StepperAction::None,
        }
    }

    /// Assigns a frame and shared-memory slot from the parent orchestrator (`WorkerCommand::AssignFrame`).
    pub fn assign_frame(&mut self, frame: u32, slot_id: usize) -> StepperAction {
        if self.is_terminal() || self.mode != WorkerMode::Render {
            return StepperAction::None;
        }
        if self.state != StepperState::Idle {
            return self.fail(
                StructuredError::new(
                    ErrorCode::InternalError,
                    format!(
                        "Tab {} received AssignFrame({frame}, slot={slot_id}) while in state {:?}.",
                        self.tab_id, self.state
                    ),
                    "Orchestrator must only assign frames to idle tabs.",
                    false,
                )
                .with_failed_frame(Some(frame)),
            );
        }
        self.start_frame(frame, slot_id)
    }

    fn start_frame(&mut self, frame: u32, slot_id: usize) -> StepperAction {
        match self.bridge_mode {
            BridgeMode::None => {
                self.transition(StepperState::AwaitingPaint { frame, slot_id });
                StepperAction::TriggerPaint
            }
            BridgeMode::Required => {
                self.transition(StepperState::Seeking { frame, slot_id });
                StepperAction::SeekFrame {
                    frame,
                    fps: self.fps,
                    total_frames: self.total_frames,
                }
            }
        }
    }

    fn advance_preview_queue(&mut self) -> StepperAction {
        if let Some(next_frame) = self.preview_queue.pop_front() {
            self.transition(StepperState::WaitingForBuffer(next_frame));
            self.try_dispatch_waiting_frame()
        } else {
            self.transition(StepperState::Closing);
            StepperAction::FinishAndClose
        }
    }

    pub fn try_dispatch_waiting_frame(&mut self) -> StepperAction {
        let StepperState::WaitingForBuffer(frame) = self.state else {
            return StepperAction::None;
        };
        if let Some(enc) = &self.encoder {
            if self.reserved_buffer.is_none() {
                match enc.try_acquire_buffer() {
                    Some(buf) => self.reserved_buffer = Some(buf),
                    None => return StepperAction::None,
                }
            }
        }
        self.start_frame(frame, 0)
    }

    pub fn on_paint(
        &mut self,
        paint_width: u32,
        paint_height: u32,
        buffer: &[u8],
    ) -> StepperAction {
        let StepperState::AwaitingPaint { frame, slot_id } = self.state else {
            return StepperAction::None;
        };
        let expected_height = self.paint_height();
        let expected = (self.width as usize) * (expected_height as usize) * 4;
        if paint_width != self.width || paint_height != expected_height || buffer.len() != expected
        {
            return self.fail(
                StructuredError::new(
                    ErrorCode::InternalError,
                    format!(
                        "Unexpected OnPaint geometry on tab {}: got {paint_width}x{paint_height} ({} bytes), expected {}x{} ({expected} bytes).",
                        self.tab_id,
                        buffer.len(),
                        self.width,
                        expected_height
                    ),
                    "Ensure browser viewport matches requested width and height.",
                    true,
                )
                .with_failed_frame(Some(frame)),
            );
        }

        let logical_len = (self.width as usize) * (self.height as usize) * 4;
        let frame_data = if self.bridge_mode == BridgeMode::Required {
            // The 1x1 sentinel pixel at (0, height) must carry this frame's token. A stale OnPaint
            // from an earlier BeginFrame/retry carries the previous token and is dropped without
            // touching state, SHM, or the preview encoder.
            let got_token = self
                .capture_backend
                .read_sentinel(buffer, self.width, self.height)
                .unwrap_or(0);
            let expected_token = frame_sentinel_token(frame);
            if got_token != expected_token {
                self.stale_paint_drops += 1;
                eprintln!(
                    "[cef-rs-worker] stale OnPaint dropped tab={} frame={} got_token={} expected_token={}",
                    self.tab_id, frame, got_token, expected_token
                );
                // Pump the next BeginFrame immediately so the valid paint for this frame does not
                // wait for the 1500 ms watchdog delay. Bound consecutive fast retries per frame so
                // a broken/stuck compositor cannot tight-loop; the normal tick backoff resumes after.
                if self.stale_paint_fast_retries < MAX_STALE_PAINT_FAST_RETRIES {
                    self.stale_paint_fast_retries += 1;
                    return StepperAction::TriggerPaint;
                }
                return StepperAction::None;
            }
            &buffer[..logical_len]
        } else {
            &buffer[..logical_len]
        };
        let needs_unpremultiply = self.capture_config.transparent
            && self.capture_config.alpha_mode == AlphaMode::Straight;
        let straight_scratch = if needs_unpremultiply {
            let mut dst = vec![0u8; logical_len];
            unpremultiply_bgra_to_bgra(frame_data, &mut dst);
            Some(dst)
        } else {
            None
        };
        let frame_data = straight_scratch.as_deref().unwrap_or(frame_data);

        match self.mode {
            WorkerMode::Render => {
                let raw_logical = &buffer[..logical_len];
                if let Err(err) = self.capture_backend.submit_paint(raw_logical) {
                    return self.fail(err.with_failed_frame(Some(frame)));
                }
                if let Some(shm) = &self.shm {
                    if let Err(err) = self.capture_backend.copy_verified_to_shm(
                        raw_logical,
                        shm,
                        slot_id,
                        &self.capture_config,
                    ) {
                        return self.fail(err.with_failed_frame(Some(frame)));
                    }
                }
                self.capture_backend.release_slot(slot_id);
                self.frame_counter += 1;
                self.transition(StepperState::Idle);
                self.emit(&WorkerMessage::FrameReady {
                    tab_id: self.tab_id,
                    frame,
                    slot_id,
                });
                StepperAction::None
            }
            WorkerMode::Preview => {
                if let Err(err) = self.capture_backend.submit_paint(frame_data) {
                    return self.fail(err.with_failed_frame(Some(frame)));
                }
                let Some(path) = self.preview_paths.get(self.frame_counter).cloned() else {
                    return self.fail(
                        StructuredError::new(
                            ErrorCode::InternalError,
                            format!(
                                "Preview output path missing for frame {frame} (index {} of {}).",
                                self.frame_counter,
                                self.preview_paths.len()
                            ),
                            "Ensure preview_paths matches requested frames.",
                            false,
                        )
                        .with_failed_frame(Some(frame)),
                    );
                };
                let Some(mut slot) = self.reserved_buffer.take() else {
                    return self.fail(
                        StructuredError::new(
                            ErrorCode::InternalError,
                            format!(
                                "Preview frame {frame} painted without an acquired encoder buffer."
                            ),
                            "Internal preview buffer pool invariant violation.",
                            false,
                        )
                        .with_failed_frame(Some(frame)),
                    );
                };
                let Some(enc) = &self.encoder else {
                    return self.fail(
                        StructuredError::new(
                            ErrorCode::InternalError,
                            format!("Preview encoder missing while handling frame {frame}."),
                            "Internal preview encoder initialization error.",
                            false,
                        )
                        .with_failed_frame(Some(frame)),
                    );
                };
                slot.copy_from_slice(frame_data);
                if !enc.submit_frame(frame, path, slot, self.width, self.height) {
                    return self.fail(
                        StructuredError::new(
                            ErrorCode::EncoderFailed,
                            "Preview encoder channel closed unexpectedly while submitting frame.",
                            "Verify output directory permissions and disk space.",
                            false,
                        )
                        .with_failed_frame(Some(frame)),
                    );
                }
                self.frame_counter += 1;
                self.advance_preview_queue()
            }
            WorkerMode::Probe => StepperAction::None,
        }
    }

    /// Periodic watchdog & retry tick (runs on TID_UI).
    ///
    /// Preserves the periodic retry cadence (1500ms initial, then every 1000ms):
    ///   - `Seeking { .. }` -> `CommitBeginFrame`
    ///   - `AwaitingPaint { .. }` -> `FallbackInvalidate`
    ///
    /// And emits per-state `FRAME_TIMEOUT` messages (`waiting_for_buffer`, `seeking`, `awaiting_paint`).
    pub fn tick(&mut self) -> StepperAction {
        self.drain_preview_completions();
        if self.is_terminal() || self.state == StepperState::Idle {
            return StepperAction::None;
        }
        if let Some((failed_frame, err)) = self
            .encoder
            .as_ref()
            .and_then(BackgroundEncoder::take_error)
        {
            return self.fail(
                err.with_failed_frame(Some(failed_frame))
                    .with_js_console_errors(self.console_errors.to_vec()),
            );
        }
        // Check per-state frame timeout BEFORE retrying or dispatching a buffered frame.
        let now = Instant::now();
        if now.saturating_duration_since(self.state_entered_at) >= self.frame_timeout {
            let ms = self.frame_timeout.as_millis();
            let err = match self.state {
                StepperState::Loading if !self.load_ended => StructuredError::new(
                    ErrorCode::PageLoadFailed,
                    format!("Timed out after {ms}ms waiting for main frame to load on tab {}.", self.tab_id),
                    "Check scene server latency or increase --frame-timeout-ms.",
                    true,
                ),
                StepperState::Loading => StructuredError::new(
                    ErrorCode::BridgeNotReady,
                    format!("Page loaded on tab {} but window.__RENDER_BRIDGE__.register() was not called within {ms}ms.", self.tab_id),
                    "Ensure your scene calls window.__RENDER_BRIDGE__.register({ onSeekFrame }), or pass --no-bridge.",
                    false,
                ),
                StepperState::WaitingForBuffer(f) => StructuredError::new(
                    ErrorCode::FrameTimeout,
                    format!("Timed out after {ms}ms while waiting_for_buffer for frame {f}."),
                    "Verify output storage throughput and encoder health.",
                    true,
                )
                .with_failed_frame(Some(f)),
                StepperState::Seeking { frame: f, .. } => StructuredError::new(
                    ErrorCode::FrameTimeout,
                    format!("Timed out after {ms}ms while seeking frame {f}."),
                    "Verify onSeekFrame resolves promptly and all Remotion delayRender handles call continueRender.",
                    true,
                )
                .with_failed_frame(Some(f)),
                StepperState::AwaitingPaint { frame: f, .. } => StructuredError::new(
                    ErrorCode::FrameTimeout,
                    format!("Timed out after {ms}ms while awaiting_paint for frame {f}."),
                    "Verify WebGL/GPU compositor is not stalled and scene renders visible pixels.",
                    true,
                )
                .with_failed_frame(Some(f)),
                StepperState::Idle | StepperState::Closing => return StepperAction::None,
            }
            .with_js_console_errors(self.console_errors.to_vec());
            return self.fail(err);
        }

        if matches!(self.state, StepperState::WaitingForBuffer(_)) {
            let action = self.try_dispatch_waiting_frame();
            if action != StepperAction::None {
                return action;
            }
        }

        if self.pending_accelerated_retry
            && matches!(self.state, StepperState::AwaitingPaint { .. })
        {
            self.pending_accelerated_retry = false;
            return StepperAction::TriggerPaint;
        }

        let retry_delay = if self.retry_count == 0 {
            FIRST_RETRY_DELAY
        } else {
            REPEAT_RETRY_INTERVAL
        };

        if now.saturating_duration_since(self.last_retry_at) >= retry_delay {
            match self.state {
                StepperState::Seeking { .. } => {
                    self.last_retry_at = now;
                    self.retry_count += 1;
                    return StepperAction::CommitBeginFrame;
                }
                StepperState::AwaitingPaint { .. } => {
                    self.last_retry_at = now;
                    self.retry_count += 1;
                    return StepperAction::FallbackInvalidate;
                }
                _ => {}
            }
        }

        StepperAction::None
    }

    pub fn mark_closing(&mut self) {
        if !self.is_terminal() {
            self.transition(StepperState::Closing);
        }
    }

    pub fn fail(&mut self, err: StructuredError) -> StepperAction {
        if self.is_terminal() {
            return StepperAction::None;
        }
        if self.fatal_error.is_none() {
            self.fatal_error = Some(err.clone());
            match self.mode {
                WorkerMode::Render => self.emit(&WorkerMessage::TabError {
                    tab_id: self.tab_id,
                    error: err,
                }),
                WorkerMode::Preview | WorkerMode::Probe => {
                    self.emit(&WorkerMessage::Error(err));
                }
            }
        }
        self.transition(StepperState::Closing);
        StepperAction::AbortAll
    }

    pub fn finalize_preview_encoder(&mut self) -> Result<(), StructuredError> {
        if let Some(err) = self.fatal_error.clone() {
            if let Some(enc) = self.encoder.take() {
                enc.abort();
            }
            return Err(err);
        }
        if let Some(enc) = self.encoder.take() {
            match enc.finish() {
                Ok(completed) => self.emit_preview_written(completed),
                Err(err) => {
                    self.fatal_error = Some(err.clone());
                    self.emit(&WorkerMessage::Error(err.clone()));
                    return Err(err);
                }
            }
        }
        if self.mode == WorkerMode::Preview {
            self.emit(&WorkerMessage::Completed {
                total_frames: self.frame_counter as u32,
                elapsed_ms: self.started_at.elapsed().as_millis() as u64,
            });
        }
        Ok(())
    }
}

/// Parses `<frame|init>:<detail>` payloads while preserving unprefixed error messages containing `:`.
pub fn parse_bridge_error_payload(rest: &str) -> (Option<u32>, String) {
    if let Some((prefix, msg)) = rest.split_once(':') {
        let p = prefix.trim();
        if let Ok(frame) = p.parse::<u32>() {
            return (Some(frame), msg.trim().to_string());
        }
        if p == "init" {
            return (None, msg.trim().to_string());
        }
    }
    (None, rest.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545F4914F6CDD1D)
        }
        fn range(&mut self, lo: u64, hi_excl: u64) -> u64 {
            lo + (self.next_u64() % (hi_excl - lo))
        }
    }

    fn make_render_stepper(
        tab_id: usize,
        bridge_mode: BridgeMode,
        timeout_ms: u64,
    ) -> FrameStepper {
        FrameStepper::new(
            tab_id,
            WorkerMode::Render,
            bridge_mode,
            4,
            4,
            30,
            Some(100),
            timeout_ms,
            Vec::new(),
            Vec::new(),
            PumpSignal::new(),
            Arc::new(Mutex::new(ProgressWriter::from_writer(None))),
            None,
            None,
        )
    }

    fn sentinel_pixel_bgra(token: u32) -> [u8; 4] {
        [
            ((token >> 16) & 0xFF) as u8,
            ((token >> 8) & 0xFF) as u8,
            (token & 0xFF) as u8,
            255,
        ]
    }

    fn render_paint_buffer(
        width: u32,
        height: u32,
        frame: u32,
        token_override: Option<u32>,
    ) -> Vec<u8> {
        let logical = (width as usize) * (height as usize) * 4;
        let mut buffer = vec![0u8; logical + 2 * (width as usize) * 4];
        let token = token_override.unwrap_or_else(|| frame_sentinel_token(frame));
        buffer[logical..logical + 4].copy_from_slice(&sentinel_pixel_bgra(token));
        buffer
    }

    /// Property Test: Multi-tab `Idle -> Seeking -> AwaitingPaint -> Idle` rejects ALL stray paints
    /// and out-of-order frame tokens across 200 randomized runs.
    #[test]
    fn prop_render_stepper_rejects_stray_paints_and_returns_to_idle() {
        let mut rng = Rng(0x57E9_9E20_0001_0002);
        let stray_paint = render_paint_buffer(4, 4, 0, None);

        for run in 0..200usize {
            let len = rng.range(1, 20) as usize;
            let frames: Vec<u32> = (0..len)
                .map(|i| (i as u32) * 3 + (run as u32 % 5))
                .collect();
            let use_two_phase = run.is_multiple_of(2);
            let mut s = make_render_stepper(run % 4, BridgeMode::Required, 5_000);

            assert_eq!(s.on_paint(4, 6, &stray_paint), StepperAction::None);
            assert_eq!(s.frame_counter, 0);

            if run % 4 < 2 {
                assert_eq!(s.on_load_end(), StepperAction::None);
                assert_eq!(
                    s.on_console_message(false, "__CEF_BRIDGE_READY__").1,
                    StepperAction::None
                );
            } else {
                assert_eq!(
                    s.on_console_message(false, "__CEF_BRIDGE_READY__").1,
                    StepperAction::None
                );
                assert_eq!(s.on_load_end(), StepperAction::None);
            }
            assert_eq!(s.state, StepperState::Idle);
            // Idle tab must NEVER time out when backpressured.
            s.state_entered_at = Instant::now() - Duration::from_secs(60);
            assert_eq!(s.tick(), StepperAction::None);

            for (idx, &f) in frames.iter().enumerate() {
                let slot_id = idx % 6;
                assert_eq!(
                    s.assign_frame(f, slot_id),
                    StepperAction::SeekFrame {
                        frame: f,
                        fps: 30,
                        total_frames: Some(100)
                    }
                );
                assert_eq!(s.state, StepperState::Seeking { frame: f, slot_id });

                let wrong = f.wrapping_add(999);
                assert_eq!(
                    s.on_console_message(false, &format!("__CEF_FRAME_SEEKED__:{wrong}"))
                        .1,
                    StepperAction::None
                );
                assert_eq!(
                    s.on_console_message(false, &format!("__CEF_FRAME_READY__:{wrong}"))
                        .1,
                    StepperAction::None
                );
                assert_eq!(s.on_paint(4, 6, &stray_paint), StepperAction::None);

                if use_two_phase {
                    assert_eq!(
                        s.on_console_message(false, &format!("__CEF_FRAME_SEEKED__:{f}"))
                            .1,
                        StepperAction::CommitBeginFrame
                    );
                    assert_eq!(s.on_paint(4, 6, &stray_paint), StepperAction::None);
                    assert_eq!(
                        s.on_console_message(false, &format!("__CEF_FRAME_COMMIT__:{f}"))
                            .1,
                        StepperAction::CommitBeginFrame
                    );
                    assert_eq!(s.on_paint(4, 6, &stray_paint), StepperAction::None);
                }

                assert_eq!(
                    s.on_console_message(false, &format!("__CEF_FRAME_READY__:{f}"))
                        .1,
                    StepperAction::TriggerPaint
                );
                assert_eq!(s.state, StepperState::AwaitingPaint { frame: f, slot_id });

                // A paint carrying an earlier frame's sentinel token must be dropped, leaving
                // the stepper in AwaitingPaint until the matching token arrives.
                let stale_frame = if f == 0 { 1 } else { f.wrapping_sub(1) };
                let stale_token_buf = render_paint_buffer(4, 4, stale_frame, None);
                assert_eq!(
                    s.on_paint(4, 6, &stale_token_buf),
                    StepperAction::TriggerPaint
                );
                assert_eq!(s.state, StepperState::AwaitingPaint { frame: f, slot_id });
                assert_eq!(s.frame_counter, idx);
                assert_eq!(s.stale_paint_drops, idx as u64 + 1);
                assert_eq!(s.stale_paint_fast_retries, 1);

                let matching_paint = render_paint_buffer(4, 4, f, None);
                assert_eq!(s.on_paint(4, 6, &matching_paint), StepperAction::None);
                assert_eq!(s.state, StepperState::Idle);
                assert_eq!(s.frame_counter, idx + 1);
                assert_eq!(s.stale_paint_drops, idx as u64 + 1);
                assert_eq!(s.stale_paint_fast_retries, 0);
            }
        }
    }

    /// Regression Test: 1500ms initial + 1000ms periodic retry cadence for BOTH `Seeking`
    /// (`CommitBeginFrame`) and `AwaitingPaint` (`FallbackInvalidate`).
    #[test]
    fn prop_periodic_retry_1500ms_then_1000ms_for_seeking_and_awaiting_paint() {
        let mut s = make_render_stepper(0, BridgeMode::Required, 30_000);
        s.on_load_end();
        s.on_console_message(false, "__CEF_BRIDGE_READY__");
        s.assign_frame(15, 2);
        assert_eq!(
            s.state,
            StepperState::Seeking {
                frame: 15,
                slot_id: 2
            }
        );

        // Before 1500ms -> no retry.
        s.last_retry_at = Instant::now() - Duration::from_millis(1000);
        assert_eq!(s.tick(), StepperAction::None);

        // At >= 1500ms -> first CommitBeginFrame retry.
        s.last_retry_at = Instant::now() - Duration::from_millis(1510);
        assert_eq!(s.tick(), StepperAction::CommitBeginFrame);
        assert_eq!(s.retry_count, 1);

        // Next retry requires 1000ms (500ms is NOT enough).
        s.last_retry_at = Instant::now() - Duration::from_millis(500);
        assert_eq!(s.tick(), StepperAction::None);
        s.last_retry_at = Instant::now() - Duration::from_millis(1010);
        assert_eq!(s.tick(), StepperAction::CommitBeginFrame);
        assert_eq!(s.retry_count, 2);

        // Transition to AwaitingPaint resets retry_count to 0 -> 1500ms then 1000ms FallbackInvalidate.
        assert_eq!(
            s.on_console_message(false, "__CEF_FRAME_READY__:15").1,
            StepperAction::TriggerPaint
        );
        assert_eq!(s.retry_count, 0);

        s.last_retry_at = Instant::now() - Duration::from_millis(1510);
        assert_eq!(s.tick(), StepperAction::FallbackInvalidate);
        assert_eq!(s.retry_count, 1);

        s.last_retry_at = Instant::now() - Duration::from_millis(500);
        assert_eq!(s.tick(), StepperAction::None);
        s.last_retry_at = Instant::now() - Duration::from_millis(1010);
        assert_eq!(s.tick(), StepperAction::FallbackInvalidate);
        assert_eq!(s.retry_count, 2);
    }

    /// Stale OnPaint with an old frame token is dropped until the matching token arrives.
    #[test]
    fn stale_on_paint_with_old_token_is_dropped_until_matching_token_arrives() {
        let mut s = make_render_stepper(0, BridgeMode::Required, 5_000);
        s.on_load_end();
        s.on_console_message(false, "__CEF_BRIDGE_READY__");
        s.assign_frame(7, 3);
        assert_eq!(
            s.on_console_message(false, "__CEF_FRAME_READY__:7").1,
            StepperAction::TriggerPaint
        );
        assert_eq!(
            s.state,
            StepperState::AwaitingPaint {
                frame: 7,
                slot_id: 3
            }
        );

        // Stale paint from the previous frame (token for frame 6 instead of frame 7): dropped,
        // but immediately re-triggers one BeginFrame without waiting for the 1500 ms watchdog.
        let stale = render_paint_buffer(4, 4, 6, None);
        assert_eq!(s.on_paint(4, 6, &stale), StepperAction::TriggerPaint);
        assert_eq!(
            s.state,
            StepperState::AwaitingPaint {
                frame: 7,
                slot_id: 3
            }
        );
        assert_eq!(s.frame_counter, 0);
        assert_eq!(s.stale_paint_drops, 1);
        assert_eq!(s.stale_paint_fast_retries, 1);

        // Unpainted/black sentinel pixel decodes to token 0 and must also be dropped.
        let black = render_paint_buffer(4, 4, 7, Some(0));
        assert_eq!(s.on_paint(4, 6, &black), StepperAction::TriggerPaint);
        assert_eq!(
            s.state,
            StepperState::AwaitingPaint {
                frame: 7,
                slot_id: 3
            }
        );
        assert_eq!(s.frame_counter, 0);
        assert_eq!(s.stale_paint_drops, 2);
        assert_eq!(s.stale_paint_fast_retries, 2);

        // Third stale drop still uses the fast path; the fourth is rate-limited back to tick.
        assert_eq!(s.on_paint(4, 6, &stale), StepperAction::TriggerPaint);
        assert_eq!(s.stale_paint_fast_retries, 3);
        assert_eq!(s.on_paint(4, 6, &black), StepperAction::None);
        assert_eq!(
            s.state,
            StepperState::AwaitingPaint {
                frame: 7,
                slot_id: 3
            }
        );
        assert_eq!(s.frame_counter, 0);
        assert_eq!(s.stale_paint_drops, 4);
        assert_eq!(s.stale_paint_fast_retries, 3);

        // Matching token is accepted and only the logical first width*height pixels are used.
        let mut matching = render_paint_buffer(4, 4, 7, None);
        matching[0] = 0xAB; // first logical pixel byte
        matching[(4 * 4 * 4) - 1] = 0xCD; // last logical pixel byte (alpha)
        assert_eq!(s.on_paint(4, 6, &matching), StepperAction::None);
        assert_eq!(s.state, StepperState::Idle);
        assert_eq!(s.frame_counter, 1);
        assert_eq!(s.stale_paint_drops, 4);
        assert_eq!(s.stale_paint_fast_retries, 0);
    }

    /// Fast-path stale retry budget is reset for each new frame's AwaitingPaint state.
    #[test]
    fn stale_paint_fast_retry_budget_resets_per_frame() {
        let mut s = make_render_stepper(0, BridgeMode::Required, 5_000);
        s.on_load_end();
        s.on_console_message(false, "__CEF_BRIDGE_READY__");
        for frame in 0..2u32 {
            s.assign_frame(frame, frame as usize);
            assert_eq!(
                s.on_console_message(false, &format!("__CEF_FRAME_READY__:{frame}"))
                    .1,
                StepperAction::TriggerPaint
            );
            let stale = render_paint_buffer(4, 4, frame.wrapping_add(100), None);
            assert_eq!(s.on_paint(4, 6, &stale), StepperAction::TriggerPaint);
            assert_eq!(s.stale_paint_fast_retries, 1);
            let matching = render_paint_buffer(4, 4, frame, None);
            assert_eq!(s.on_paint(4, 6, &matching), StepperAction::None);
            assert_eq!(s.state, StepperState::Idle);
            assert_eq!(s.stale_paint_fast_retries, 0);
        }
        assert_eq!(s.frame_counter, 2);
        assert_eq!(s.stale_paint_drops, 2);
    }

    #[test]
    fn sentinel_viewport_height_is_always_even_h_plus_2() {
        for h in [360u32, 720, 1080, 1440] {
            let stepper = FrameStepper::new(
                0,
                WorkerMode::Render,
                BridgeMode::Required,
                1920,
                h,
                30,
                None,
                30_000,
                Vec::new(),
                Vec::new(),
                PumpSignal::new(),
                Arc::new(Mutex::new(ProgressWriter::from_writer(None))),
                None,
                None,
            );
            assert_eq!(stepper.sentinel_rows(), 2);
            assert_eq!(stepper.paint_height(), h + 2);
            assert_eq!(stepper.paint_height() % 2, 0);
            // Sentinel pixel lives at row H (0..4, H) with alpha=255; row H+1 is unused padding.
            let mut paint = vec![0u8; 1920 * (h as usize + 2) * 4];
            let token = frame_sentinel_token(11);
            let logical = 1920usize * h as usize * 4;
            paint[logical..logical + 4].copy_from_slice(&sentinel_pixel_bgra(token));
            assert_eq!(
                sentinel_token_from_bgra(&paint[logical..logical + 4]),
                Some(token)
            );
        }
    }

    /// `--no-bridge` keeps the plain height and accepts unmarked paints without token checks.
    #[test]
    fn bridge_mode_none_uses_plain_height_and_accepts_unmarked_paint() {
        let mut s = make_render_stepper(0, BridgeMode::None, 5_000);
        assert_eq!(s.sentinel_rows(), 0);
        assert_eq!(s.paint_height(), 4);
        s.on_load_end();
        assert_eq!(s.state, StepperState::Idle);
        assert_eq!(s.assign_frame(2, 1), StepperAction::TriggerPaint);
        assert_eq!(
            s.state,
            StepperState::AwaitingPaint {
                frame: 2,
                slot_id: 1
            }
        );
        let unmarked = vec![0u8; 4 * 4 * 4];
        assert_eq!(s.on_paint(4, 4, &unmarked), StepperAction::None);
        assert_eq!(s.state, StepperState::Idle);
        assert_eq!(s.frame_counter, 1);
        assert_eq!(s.stale_paint_drops, 0);

        // Wrong geometry (the H+2 sentinel layout) must fail in no-bridge mode.
        let painted_6_rows = vec![0u8; 4 * 6 * 4];
        let mut bad = make_render_stepper(0, BridgeMode::None, 5_000);
        bad.on_load_end();
        bad.assign_frame(3, 0);
        assert_eq!(bad.on_paint(4, 6, &painted_6_rows), StepperAction::AbortAll);
    }

    #[test]
    fn frame_sentinel_token_is_nonzero_24bit_and_decodes_bgra() {
        assert_eq!(frame_sentinel_token(0), 1);
        assert_eq!(frame_sentinel_token(0xFFFFFE), 0xFFFFFF);
        assert_eq!(frame_sentinel_token(0xFFFFFF), 1);
        for frame in [0u32, 1, 2, 15, 0x1234, 0xFFFFFD] {
            let token = frame_sentinel_token(frame);
            assert!((1..=FRAME_TOKEN_MASK).contains(&token));
            let pixel = sentinel_pixel_bgra(token);
            assert_eq!(sentinel_token_from_bgra(&pixel), Some(token));
        }
        assert_eq!(sentinel_token_from_bgra(&[1, 2, 3]), None);
    }

    /// Regression Test (Instruction #3): Per-state `FRAME_TIMEOUT` messages distinguish
    /// `waiting_for_buffer`, `seeking`, and `awaiting_paint`.
    #[test]
    fn proof_per_state_frame_timeout_messages() {
        // 1. waiting_for_buffer
        let mut s_buf = make_render_stepper(0, BridgeMode::Required, 50);
        s_buf.state = StepperState::WaitingForBuffer(3);
        s_buf.state_entered_at = Instant::now() - Duration::from_millis(100);
        assert_eq!(s_buf.tick(), StepperAction::AbortAll);
        assert!(s_buf
            .fatal_error
            .as_ref()
            .unwrap()
            .message
            .contains("waiting_for_buffer"));

        // 2. seeking
        let mut s_seek = make_render_stepper(0, BridgeMode::Required, 50);
        s_seek.state = StepperState::Seeking {
            frame: 7,
            slot_id: 0,
        };
        s_seek.state_entered_at = Instant::now() - Duration::from_millis(100);
        assert_eq!(s_seek.tick(), StepperAction::AbortAll);
        assert!(s_seek
            .fatal_error
            .as_ref()
            .unwrap()
            .message
            .contains("seeking"));

        // 3. awaiting_paint
        let mut s_paint = make_render_stepper(0, BridgeMode::Required, 50);
        s_paint.state = StepperState::AwaitingPaint {
            frame: 9,
            slot_id: 1,
        };
        s_paint.state_entered_at = Instant::now() - Duration::from_millis(100);
        assert_eq!(s_paint.tick(), StepperAction::AbortAll);
        assert!(s_paint
            .fatal_error
            .as_ref()
            .unwrap()
            .message
            .contains("awaiting_paint"));
    }

    /// Proof: Terminal state monotonicity and lossless `parse_bridge_error_payload`.
    #[test]
    fn proof_terminal_monotonicity_and_bridge_error_parsing() {
        let mut s = make_render_stepper(1, BridgeMode::Required, 5_000);
        let (_, act1) = s.on_console_message(true, "__CEF_BRIDGE_ERROR__:0:TypeError: x is null");
        assert_eq!(act1, StepperAction::AbortAll);
        assert_eq!(s.state, StepperState::Closing);
        assert_eq!(s.fatal_error.as_ref().unwrap().failed_frame, Some(0));

        assert_eq!(
            s.on_console_message(true, "__CEF_BRIDGE_ERROR__:1:late error")
                .1,
            StepperAction::None
        );
        assert_eq!(s.on_load_error("late load err"), StepperAction::None);
        assert_eq!(s.on_paint(4, 4, &[0u8; 64]), StepperAction::None);
        assert_eq!(s.tick(), StepperAction::None);
        assert_eq!(s.state, StepperState::Closing);

        assert_eq!(
            parse_bridge_error_payload("42:RangeError: bad"),
            (Some(42), "RangeError: bad".into())
        );
        assert_eq!(
            parse_bridge_error_payload("init:missing module"),
            (None, "missing module".into())
        );
        assert_eq!(
            parse_bridge_error_payload("Uncaught Error: boom"),
            (None, "Uncaught Error: boom".into())
        );
    }

    #[test]
    fn accelerated_submit_error_fails_fast_in_gpu_mode_and_after_first_frame_but_allows_auto_fallback_on_frame_0(
    ) {
        let make_err = || {
            StructuredError::new(
                ErrorCode::InternalError,
                "simulated accelerated paint failure",
                "retry",
                false,
            )
        };

        // 1. Auto mode before frame 0 completes: log & keep awaiting so FirstFrameGuard can fall back.
        let mut auto_f0 = make_render_stepper(2, BridgeMode::Required, 5_000);
        auto_f0.set_capture_config(CaptureConfig {
            capture_mode: CaptureMode::Auto,
            ..CaptureConfig::default()
        });
        auto_f0.on_load_end();
        auto_f0.on_console_message(false, "__CEF_BRIDGE_READY__");
        auto_f0.assign_frame(0, 1);
        auto_f0.on_console_message(false, "__CEF_FRAME_READY__:0");
        assert_eq!(auto_f0.pending_accelerated_paint(), Some((2, 0, 1)));
        assert_eq!(
            auto_f0.on_accelerated_submit_error(0, make_err()),
            StepperAction::None
        );
        assert!(auto_f0.fatal_error.is_none());

        // 2. Auto mode AFTER frame 0 succeeded: fail fast immediately (never hang 30s).
        auto_f0.complete_accelerated_frame(0, 1);
        assert_eq!(auto_f0.frame_counter, 1);
        auto_f0.assign_frame(1, 2);
        auto_f0.on_console_message(false, "__CEF_FRAME_READY__:1");
        assert_eq!(
            auto_f0.on_accelerated_submit_error(1, make_err()),
            StepperAction::AbortAll
        );
        assert_eq!(auto_f0.fatal_error.as_ref().unwrap().failed_frame, Some(1));

        // 3. Strict GPU mode: fails fast immediately even on frame 0.
        let mut gpu_f0 = make_render_stepper(3, BridgeMode::Required, 5_000);
        gpu_f0.set_capture_config(CaptureConfig {
            capture_mode: CaptureMode::Gpu,
            ..CaptureConfig::default()
        });
        gpu_f0.on_load_end();
        gpu_f0.on_console_message(false, "__CEF_BRIDGE_READY__");
        gpu_f0.assign_frame(0, 0);
        gpu_f0.on_console_message(false, "__CEF_FRAME_READY__:0");
        assert_eq!(gpu_f0.pending_accelerated_paint(), Some((3, 0, 0)));
        assert_eq!(
            gpu_f0.on_accelerated_submit_error(0, make_err()),
            StepperAction::AbortAll
        );
        assert_eq!(gpu_f0.fatal_error.as_ref().unwrap().failed_frame, Some(0));
    }

    #[test]
    fn accelerated_stale_triggers_fast_retry_on_next_tick_bounded_by_retry_limit() {
        let mut s = make_render_stepper(4, BridgeMode::Required, 30_000);
        s.on_load_end();
        s.on_console_message(false, "__CEF_BRIDGE_READY__");
        s.assign_frame(5, 2);
        s.on_console_message(false, "__CEF_FRAME_READY__:5");
        assert_eq!(s.pending_accelerated_paint(), Some((4, 5, 2)));

        for attempt in 1..=MAX_STALE_PAINT_FAST_RETRIES {
            s.on_accelerated_stale(5);
            assert_eq!(s.stale_paint_drops, attempt as u64);
            assert_eq!(s.tick(), StepperAction::TriggerPaint);
            // Consumed on tick; a second tick immediately returns None until next stale or timeout.
            assert_eq!(s.tick(), StepperAction::None);
        }
        // Exceeding MAX_STALE_PAINT_FAST_RETRIES falls back to normal periodic cadence.
        s.on_accelerated_stale(5);
        assert_eq!(
            s.stale_paint_drops,
            (MAX_STALE_PAINT_FAST_RETRIES + 1) as u64
        );
        assert_eq!(s.tick(), StepperAction::None);
    }
}
