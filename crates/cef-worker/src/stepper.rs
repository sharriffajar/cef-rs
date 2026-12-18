use crate::flags::{BridgeMode, WorkerMode};
use crate::shm::WorkerShm;
use cef_rs_core::{ErrorCode, FrameSink, JsConsoleBuffer, StructuredError, WorkerMessage};
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const BUFFER_POOL_SLOTS: usize = 3;
pub const FIRST_RETRY_DELAY: Duration = Duration::from_millis(80);
pub const REPEAT_RETRY_INTERVAL: Duration = Duration::from_millis(150);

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
    file: Option<File>,
    line_buf: Vec<u8>,
}

impl ProgressWriter {
    pub fn from_raw_fd(fd: Option<i32>) -> Self {
        Self {
            file: fd.map(|raw| unsafe { File::from_raw_fd(raw) }),
            line_buf: Vec::with_capacity(256),
        }
    }

    pub fn send(&mut self, msg: &WorkerMessage) {
        if let Some(file) = &mut self.file {
            self.line_buf.clear();
            if serde_json::to_writer(&mut self.line_buf, msg).is_ok() {
                self.line_buf.push(b'\n');
                let _ = file.write_all(&self.line_buf);
                let _ = file.flush();
            }
        }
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
    pub last_retry_at: Instant,
    pub state_entered_at: Instant,
    pub started_at: Instant,
    pub console_errors: JsConsoleBuffer,
    pub fatal_error: Option<StructuredError>,
    pub pump_signal: Arc<PumpSignal>,
    pub progress: Arc<Mutex<ProgressWriter>>,
    pub shm: Option<Arc<WorkerShm>>,
    pub encoder: Option<BackgroundEncoder>,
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
            last_retry_at: now,
            state_entered_at: now,
            started_at: now,
            console_errors: JsConsoleBuffer::new(),
            fatal_error: None,
            pump_signal,
            progress,
            shm,
            encoder,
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
        let expected = (self.width as usize) * (self.height as usize) * 4;
        if paint_width != self.width || paint_height != self.height || buffer.len() != expected {
            return self.fail(
                StructuredError::new(
                    ErrorCode::InternalError,
                    format!(
                        "Unexpected OnPaint geometry on tab {}: got {paint_width}x{paint_height} ({} bytes), expected {}x{} ({expected} bytes).",
                        self.tab_id,
                        buffer.len(),
                        self.width,
                        self.height
                    ),
                    "Ensure browser viewport matches requested width and height.",
                    true,
                )
                .with_failed_frame(Some(frame)),
            );
        }

        match self.mode {
            WorkerMode::Render => {
                if let Some(shm) = &self.shm {
                    if let Err(err) = shm.write_slot(slot_id, buffer) {
                        return self.fail(err.with_failed_frame(Some(frame)));
                    }
                }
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
                let path = self
                    .preview_paths
                    .get(self.frame_counter)
                    .cloned()
                    .unwrap_or_else(|| PathBuf::from(format!("frame_{frame:06}.png")));
                if let Some(mut slot) = self.reserved_buffer.take() {
                    slot.copy_from_slice(buffer);
                    if let Some(enc) = &self.encoder {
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
                    }
                }
                self.frame_counter += 1;
                self.advance_preview_queue()
            }
            WorkerMode::Probe => StepperAction::None,
        }
    }

    /// Periodic watchdog & retry tick (runs on TID_UI).
    ///
    /// Preserves the verified periodic retry cadence (80ms initial, then every 150ms):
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
            Arc::new(Mutex::new(ProgressWriter::from_raw_fd(None))),
            None,
            None,
        )
    }

    /// Property Test: Multi-tab `Idle -> Seeking -> AwaitingPaint -> Idle` rejects ALL stray paints
    /// and out-of-order frame tokens across 200 randomized runs.
    #[test]
    fn prop_render_stepper_rejects_stray_paints_and_returns_to_idle() {
        let mut rng = Rng(0x57E9_9E20_0001_0002);
        let valid_buf = vec![0u8; 4 * 4 * 4];

        for run in 0..200usize {
            let len = rng.range(1, 20) as usize;
            let frames: Vec<u32> = (0..len)
                .map(|i| (i as u32) * 3 + (run as u32 % 5))
                .collect();
            let use_two_phase = run.is_multiple_of(2);
            let mut s = make_render_stepper(run % 4, BridgeMode::Required, 5_000);

            assert_eq!(s.on_paint(4, 4, &valid_buf), StepperAction::None);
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
                assert_eq!(s.on_paint(4, 4, &valid_buf), StepperAction::None);

                if use_two_phase {
                    assert_eq!(
                        s.on_console_message(false, &format!("__CEF_FRAME_SEEKED__:{f}"))
                            .1,
                        StepperAction::CommitBeginFrame
                    );
                    assert_eq!(s.on_paint(4, 4, &valid_buf), StepperAction::None);
                    assert_eq!(
                        s.on_console_message(false, &format!("__CEF_FRAME_COMMIT__:{f}"))
                            .1,
                        StepperAction::CommitBeginFrame
                    );
                    assert_eq!(s.on_paint(4, 4, &valid_buf), StepperAction::None);
                }

                assert_eq!(
                    s.on_console_message(false, &format!("__CEF_FRAME_READY__:{f}"))
                        .1,
                    StepperAction::TriggerPaint
                );
                assert_eq!(s.state, StepperState::AwaitingPaint { frame: f, slot_id });

                assert_eq!(s.on_paint(4, 4, &valid_buf), StepperAction::None);
                assert_eq!(s.state, StepperState::Idle);
                assert_eq!(s.frame_counter, idx + 1);
            }
        }
    }

    /// Regression Test (Instruction #3): Preserves exact 80ms initial + 150ms periodic retry cadence
    /// for BOTH `Seeking` (`CommitBeginFrame`) and `AwaitingPaint` (`FallbackInvalidate`).
    #[test]
    fn prop_periodic_retry_80ms_then_150ms_for_seeking_and_awaiting_paint() {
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

        // Before 80ms -> no retry.
        s.last_retry_at = Instant::now() - Duration::from_millis(40);
        assert_eq!(s.tick(), StepperAction::None);

        // At >= 80ms -> first CommitBeginFrame retry.
        s.last_retry_at = Instant::now() - Duration::from_millis(85);
        assert_eq!(s.tick(), StepperAction::CommitBeginFrame);
        assert_eq!(s.retry_count, 1);

        // Next retry requires 150ms (100ms is NOT enough).
        s.last_retry_at = Instant::now() - Duration::from_millis(100);
        assert_eq!(s.tick(), StepperAction::None);
        s.last_retry_at = Instant::now() - Duration::from_millis(155);
        assert_eq!(s.tick(), StepperAction::CommitBeginFrame);
        assert_eq!(s.retry_count, 2);

        // Transition to AwaitingPaint resets retry_count to 0 -> 80ms then 150ms FallbackInvalidate.
        assert_eq!(
            s.on_console_message(false, "__CEF_FRAME_READY__:15").1,
            StepperAction::TriggerPaint
        );
        assert_eq!(s.retry_count, 0);

        s.last_retry_at = Instant::now() - Duration::from_millis(85);
        assert_eq!(s.tick(), StepperAction::FallbackInvalidate);
        assert_eq!(s.retry_count, 1);

        s.last_retry_at = Instant::now() - Duration::from_millis(100);
        assert_eq!(s.tick(), StepperAction::None);
        s.last_retry_at = Instant::now() - Duration::from_millis(155);
        assert_eq!(s.tick(), StepperAction::FallbackInvalidate);
        assert_eq!(s.retry_count, 2);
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
}
