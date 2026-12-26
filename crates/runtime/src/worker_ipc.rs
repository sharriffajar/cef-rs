use crate::platform;
use cef_rs_core::{ErrorCode, RenderResult, StructuredError, WorkerCommand, WorkerMessage};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[cfg(unix)]
pub use crate::platform::ipc::{
    plan_child_fd_ops_multi, MultiFdOp, CMD_TARGET_FD, MIN_TEMP_FD, PROGRESS_TARGET_FD,
    SHM_TARGET_FD,
};

#[derive(Debug, Clone)]
pub struct WorkerSpawnSpec {
    pub worker_binary: PathBuf,
    pub cef_dir: PathBuf,
    pub args: Vec<String>,
    pub extra_env: Vec<(String, String)>,
    pub enable_cmd_pipe: bool,
    pub shm_fd: Option<i32>,
    pub shm_name: Option<String>,
    pub slot_count: Option<usize>,
}

pub struct WorkerProcess {
    child: Child,
    pgid: i32,
    job: platform::process::JobObject,
    reader: Option<BufReader<platform::ipc::IpcReader>>,
    cmd_writer: Option<platform::ipc::IpcWriter>,
    cmd_buffer: Vec<u8>,
    _cache_dir: TempDir,
    reaped: bool,
}

impl WorkerProcess {
    pub fn pgid(&self) -> i32 {
        self.pgid
    }

    /// Takes ownership of the progress NDJSON reader so a dedicated background reader thread can
    /// stream `WorkerMessage`s into the orchestrator event channel without blocking `send_command`.
    pub fn take_progress_reader(&mut self) -> Option<BufReader<platform::ipc::IpcReader>> {
        self.reader.take()
    }

    pub fn send_command(&mut self, cmd: &WorkerCommand) -> RenderResult<()> {
        let Some(writer) = self.cmd_writer.as_mut() else {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                "Worker command channel is not open.",
                "Retry the render.",
                true,
            ));
        };
        let buffer = &mut self.cmd_buffer;
        buffer.clear();
        serde_json::to_writer(&mut *buffer, cmd).map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed serializing WorkerCommand: {err}"),
                "Internal protocol serialization error.",
                false,
            )
        })?;
        buffer.push(b'\n');
        writer.write_all(buffer).map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed writing command to worker IPC channel: {err}"),
                "Worker exited prematurely; inspect stderr logs.",
                true,
            )
        })?;
        writer.flush().map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed flushing command to worker IPC channel: {err}"),
                "Worker exited prematurely; inspect stderr logs.",
                true,
            )
        })
    }

    pub fn close_cmd_pipe(&mut self) {
        drop(self.cmd_writer.take());
    }

    pub fn read_messages<F>(&mut self, on_message: F) -> RenderResult<()>
    where
        F: FnMut(WorkerMessage),
    {
        let reader = self.reader.as_mut().ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InternalError,
                "Worker progress reader was already taken.",
                "Internal IPC state error.",
                false,
            )
        })?;
        read_message_stream(reader, on_message, || false)
    }

    /// Reads progress messages like `read_messages`, but once `allow_clean_termination()`
    /// becomes true (for example after all requested preview frames were delivered), a Windows
    /// loopback TCP reset/EOF during worker teardown is treated as a clean end-of-stream.
    pub fn read_messages_until_teardown<F, P>(
        &mut self,
        on_message: F,
        allow_clean_termination: P,
    ) -> RenderResult<()>
    where
        F: FnMut(WorkerMessage),
        P: FnMut() -> bool,
    {
        let reader = self.reader.as_mut().ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InternalError,
                "Worker progress reader was already taken.",
                "Internal IPC state error.",
                false,
            )
        })?;
        read_message_stream(reader, on_message, allow_clean_termination)
    }

    pub fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(status)
    }

    pub fn wait_or_terminate(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let deadline = Instant::now() + timeout;
        let mut poll_interval = Duration::from_millis(1);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                self.reaped = true;
                return Ok(Some(status));
            }
            std::thread::sleep(poll_interval);
            poll_interval = (poll_interval * 2).min(Duration::from_millis(20));
        }
        self.terminate_and_reap();
        Ok(None)
    }

    pub fn terminate_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        self.close_cmd_pipe();
        platform::process::signal_process_group(self.pgid, false);
        // Win32 Job Object: killing the job also terminates Chromium GPU/renderer descendants.
        self.job.terminate();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                self.reaped = true;
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        platform::process::signal_process_group(self.pgid, true);
        self.job.terminate();
        let _ = self.child.wait();
        self.reaped = true;
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        if !self.reaped {
            self.terminate_and_reap();
        }
    }
}

/// Returns true for transport close errors that are expected when a worker exits/tears down:
/// Windows loopback TCP can surface `WSAECONNRESET` (`os error 10054`, `ConnectionReset`)
/// instead of a clean Unix-pipe EOF, alongside `BrokenPipe` and `UnexpectedEof`.
pub(crate) fn is_clean_teardown_ipc_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::UnexpectedEof
    )
}

pub(crate) fn worker_ipc_read_error(err: io::Error) -> StructuredError {
    StructuredError::new(
        ErrorCode::InternalError,
        format!("Failed reading worker IPC stream: {err}"),
        "Retry the render; worker IPC channel closed unexpectedly.",
        true,
    )
}

/// Hard upper bound for one worker NDJSON IPC line so a malformed or hostile stream without
/// newlines cannot exhaust host memory.
pub(crate) const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;

pub(crate) enum BoundedLine {
    Eof,
    Line,
    ExceededLimit,
}

/// Reads a single newline-delimited byte slice up to `max_bytes`, retrying `EINTR`.
pub(crate) fn read_bounded_ipc_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<BoundedLine> {
    buf.clear();
    let limit = max_bytes.saturating_add(1);
    loop {
        let remaining = limit.saturating_sub(buf.len());
        if remaining == 0 {
            return Ok(BoundedLine::ExceededLimit);
        }
        match reader
            .by_ref()
            .take(remaining as u64)
            .read_until(b'\n', buf)
        {
            Ok(0) => {
                return Ok(if buf.is_empty() {
                    BoundedLine::Eof
                } else {
                    BoundedLine::Line
                });
            }
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    return Ok(if buf.len() > max_bytes {
                        BoundedLine::ExceededLimit
                    } else {
                        BoundedLine::Line
                    });
                }
                if buf.len() > max_bytes {
                    return Ok(BoundedLine::ExceededLimit);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

pub(crate) fn ipc_line_too_long_error(
    raw: &[u8],
    line_no: u64,
    max_bytes: usize,
) -> StructuredError {
    let preview: String = String::from_utf8_lossy(&raw[..raw.len().min(640)])
        .trim()
        .chars()
        .take(160)
        .collect();
    StructuredError::new(
        ErrorCode::InternalError,
        format!(
            "Worker IPC message on line {line_no} exceeded maximum length of {max_bytes} bytes (payload: {preview})"
        ),
        "Rebuild and reinstall cef-rs-worker from the same revision as cef-rs-renderer.",
        false,
    )
}

/// Validates UTF-8 and parses one NDJSON progress line from raw bytes. Returns `Ok(None)` for
/// blank lines and reports line number + bounded <=160-char preview on invalid UTF-8 or JSON.
pub(crate) fn parse_worker_message_bytes(
    raw: &[u8],
    line_no: u64,
) -> RenderResult<Option<WorkerMessage>> {
    match std::str::from_utf8(raw) {
        Ok(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                parse_worker_message_line(trimmed, line_no).map(Some)
            }
        }
        Err(utf8_err) => {
            let lossy = String::from_utf8_lossy(raw);
            let preview: String = lossy.trim().chars().take(160).collect();
            Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "Malformed worker IPC message on line {line_no}: invalid UTF-8 ({utf8_err}) (payload: {preview})"
                ),
                "Rebuild and reinstall cef-rs-worker from the same revision as cef-rs-renderer.",
                false,
            ))
        }
    }
}

fn read_message_stream<R, F, P>(
    reader: &mut R,
    mut on_message: F,
    mut allow_clean_termination: P,
) -> RenderResult<()>
where
    R: BufRead,
    F: FnMut(WorkerMessage),
    P: FnMut() -> bool,
{
    let mut line = Vec::with_capacity(256);
    let mut line_no: u64 = 0;
    loop {
        match read_bounded_ipc_line(reader, &mut line, MAX_IPC_LINE_BYTES) {
            Ok(BoundedLine::Eof) => return Ok(()),
            Ok(BoundedLine::ExceededLimit) => {
                line_no += 1;
                return Err(ipc_line_too_long_error(&line, line_no, MAX_IPC_LINE_BYTES));
            }
            Ok(BoundedLine::Line) => {
                line_no += 1;
                if let Some(msg) = parse_worker_message_bytes(&line, line_no)? {
                    on_message(msg);
                }
            }
            Err(err) => {
                if is_clean_teardown_ipc_error(&err) && allow_clean_termination() {
                    return Ok(());
                }
                return Err(worker_ipc_read_error(err));
            }
        }
    }
}

/// Parses one NDJSON progress line from the worker, returning a structured error instead of
/// silently dropping malformed or protocol-mismatched messages.
pub(crate) fn parse_worker_message_line(
    trimmed: &str,
    line_no: u64,
) -> RenderResult<WorkerMessage> {
    serde_json::from_str::<WorkerMessage>(trimmed).map_err(|err| {
        let preview: String = trimmed.chars().take(160).collect();
        StructuredError::new(
            ErrorCode::InternalError,
            format!("Malformed worker IPC message on line {line_no}: {err} (payload: {preview})"),
            "Rebuild and reinstall cef-rs-worker from the same revision as cef-rs-renderer.",
            false,
        )
    })
}

const FILTERED_WORKER_STDERR_MARKERS: &[&str] =
    &["ERROR:dbus/", "dbus/bus.cc", "dbus/object_proxy.cc"];

/// Returns false for expected Chromium D-Bus noise emitted in containers without a D-Bus daemon.
pub(crate) fn should_forward_worker_stderr_line(line: &str) -> bool {
    !FILTERED_WORKER_STDERR_MARKERS
        .iter()
        .any(|marker| line.contains(marker))
}

fn filter_worker_stderr<R: BufRead, W: Write>(mut reader: R, mut writer: W) {
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&line);
                if should_forward_worker_stderr_line(&text) {
                    if writer.write_all(&line).is_err() {
                        break;
                    }
                    let _ = writer.flush();
                }
            }
        }
    }
}

pub fn spawn_worker(spec: &WorkerSpawnSpec) -> RenderResult<WorkerProcess> {
    let cache_dir = tempfile::Builder::new()
        .prefix("cef-w-")
        .tempdir()
        .map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed creating per-worker cache TempDir: {err}"),
                "Check temp directory permissions and disk space.",
                true,
            )
        })?;

    let ipc = platform::ipc::PreparedIpc::prepare(
        spec.enable_cmd_pipe,
        spec.shm_fd,
        spec.shm_name.as_deref(),
    )?;

    let mut cmd = Command::new(&spec.worker_binary);
    cmd.args(&spec.args).args([
        "--cef-dir",
        &spec.cef_dir.to_string_lossy(),
        "--cache-dir",
        &cache_dir.path().to_string_lossy(),
    ]);
    ipc.configure_command(&mut cmd, spec.enable_cmd_pipe, spec.shm_name.as_deref());
    if let Some(slots) = spec.slot_count {
        cmd.args(["--slot-count", &slots.to_string()]);
    }

    platform::cef_env::configure_cef_env(&mut cmd, &spec.cef_dir);
    platform::cef_env::maybe_configure_nvidia_egl_env(&mut cmd, cache_dir.path(), &spec.args);
    cmd.stdin(Stdio::null()).stderr(Stdio::piped());
    for (k, v) in &spec.extra_env {
        cmd.env(k, v);
    }

    let child = cmd.spawn().map_err(|err| {
        let code = if err.kind() == std::io::ErrorKind::NotFound {
            ErrorCode::CefNotFound
        } else {
            ErrorCode::InternalError
        };
        StructuredError::new(
            code,
            format!(
                "Failed spawning cef-rs-worker '{}': {err}",
                spec.worker_binary.display()
            ),
            "Build `cargo build -p cef-rs-worker` and run `cef-rs-renderer doctor`.",
            false,
        )
    })?;

    let (reader, cmd_writer) = match ipc.attach() {
        Ok(channels) => channels,
        Err(err) => {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    };

    let job = match platform::process::JobObject::attach(child.id()) {
        Ok(job) => job,
        Err(err) => {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    };

    let mut child = child;
    if let Some(stderr) = child.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("cef-worker-stderr".to_string())
            .spawn(move || {
                filter_worker_stderr(BufReader::new(stderr), std::io::stderr());
            });
    }

    let pgid = child.id() as i32;
    Ok(WorkerProcess {
        child,
        pgid,
        job,
        reader: Some(reader),
        cmd_writer,
        cmd_buffer: Vec::with_capacity(64),
        _cache_dir: cache_dir,
        reaped: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cef_rs_core::WORKER_PROTOCOL_VERSION;

    #[test]
    fn parse_worker_message_line_reports_malformed_and_versioned_payloads() {
        let ready = serde_json::to_string(&WorkerMessage::WorkerReady {
            tabs: 2,
            protocol_version: WORKER_PROTOCOL_VERSION,
            caps: Default::default(),
        })
        .unwrap();
        match parse_worker_message_line(&ready, 1).unwrap() {
            WorkerMessage::WorkerReady {
                tabs,
                protocol_version,
                ..
            } => {
                assert_eq!(tabs, 2);
                assert_eq!(protocol_version, WORKER_PROTOCOL_VERSION);
            }
            other => panic!("unexpected message: {other:?}"),
        }

        let legacy = r#"{"type":"worker_ready","tabs":2}"#;
        let err = parse_worker_message_line(legacy, 4).unwrap_err();
        assert_eq!(err.code, ErrorCode::InternalError);
        assert!(err.message.contains("line 4"));
        assert!(err.message.contains("worker_ready"));

        let garbage = parse_worker_message_line("not-json", 9).unwrap_err();
        assert_eq!(garbage.code, ErrorCode::InternalError);
        assert!(garbage.message.contains("line 9"));
    }

    struct ResetAfterReader {
        data: io::Cursor<Vec<u8>>,
        pending_reset: Option<io::Error>,
    }

    impl ResetAfterReader {
        fn new(data: impl Into<Vec<u8>>, pending_reset: io::Error) -> Self {
            Self {
                data: io::Cursor::new(data.into()),
                pending_reset: Some(pending_reset),
            }
        }
    }

    impl io::Read for ResetAfterReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.data.read(buf)?;
            if read > 0 {
                return Ok(read);
            }
            match self.pending_reset.take() {
                Some(err) => Err(err),
                None => Ok(0),
            }
        }
    }

    fn simulated_wsa_econnreset() -> io::Error {
        #[cfg(windows)]
        {
            // WSAECONNRESET (os error 10054) maps to ErrorKind::ConnectionReset on Windows.
            io::Error::from_raw_os_error(10054)
        }
        #[cfg(not(windows))]
        {
            io::Error::new(
                ErrorKind::ConnectionReset,
                "simulated WSAECONNRESET (os error 10054)",
            )
        }
    }

    fn preview_written_line(frame: u32) -> String {
        let msg = WorkerMessage::PreviewWritten {
            tab_id: 0,
            frame,
            path: PathBuf::from(format!("out/frame-{frame}.png")),
        };
        format!("{}\n", serde_json::to_string(&msg).unwrap())
    }

    #[test]
    fn clean_teardown_ipc_error_matches_reset_broken_pipe_and_unexpected_eof() {
        assert!(is_clean_teardown_ipc_error(&simulated_wsa_econnreset()));
        assert!(is_clean_teardown_ipc_error(&io::Error::new(
            ErrorKind::BrokenPipe,
            "broken pipe"
        )));
        assert!(is_clean_teardown_ipc_error(&io::Error::new(
            ErrorKind::UnexpectedEof,
            "eof"
        )));
        assert!(!is_clean_teardown_ipc_error(&io::Error::new(
            ErrorKind::PermissionDenied,
            "denied"
        )));
    }

    #[test]
    fn connection_reset_after_requested_preview_frame_is_clean_teardown() {
        use std::cell::Cell;

        let completed = format!(
            "{}\n",
            serde_json::to_string(&WorkerMessage::Completed {
                total_frames: 1,
                elapsed_ms: 25,
            })
            .unwrap()
        );
        for (payload, expect_completed) in [
            (preview_written_line(0), false),
            (format!("{}{completed}", preview_written_line(0)), true),
        ] {
            let mut reader = BufReader::new(ResetAfterReader::new(
                payload.into_bytes(),
                simulated_wsa_econnreset(),
            ));
            let written = Cell::new(0usize);
            let completed_seen = Cell::new(false);
            let res = read_message_stream(
                &mut reader,
                |msg| match msg {
                    WorkerMessage::PreviewWritten { .. } => written.set(written.get() + 1),
                    WorkerMessage::Completed { .. } => completed_seen.set(true),
                    _ => {}
                },
                || written.get() >= 1,
            );
            assert!(
                res.is_ok(),
                "post-frame reset must be clean teardown: {res:?}"
            );
            assert_eq!(written.get(), 1);
            assert_eq!(completed_seen.get(), expect_completed);
        }
    }

    #[test]
    fn connection_reset_before_requested_preview_frames_is_real_error() {
        use std::cell::Cell;

        // Reset before any requested frame arrived (1-frame render-frame job).
        let mut reader = BufReader::new(ResetAfterReader::new(
            Vec::new(),
            simulated_wsa_econnreset(),
        ));
        let written = Cell::new(0usize);
        let err = read_message_stream(
            &mut reader,
            |msg| {
                if matches!(msg, WorkerMessage::PreviewWritten { .. }) {
                    written.set(written.get() + 1);
                }
            },
            || written.get() >= 1,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InternalError);
        assert!(err.message.contains("Failed reading worker IPC stream"));
        assert!(err.retryable);

        // Reset after only 1 of 2 requested frames: must still be a real error.
        let first_only = preview_written_line(0);
        let mut reader = BufReader::new(ResetAfterReader::new(
            first_only.into_bytes(),
            simulated_wsa_econnreset(),
        ));
        let written = Cell::new(0usize);
        let err = read_message_stream(
            &mut reader,
            |msg| {
                if matches!(msg, WorkerMessage::PreviewWritten { .. }) {
                    written.set(written.get() + 1);
                }
            },
            || written.get() >= 2,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InternalError);
        assert!(err.message.contains("Failed reading worker IPC stream"));
    }

    #[test]
    fn bounded_ipc_line_reader_rejects_oversized_and_invalid_utf8_lines_with_preview() {
        let mut buf = Vec::new();
        let oversized = vec![b'a'; 128];
        let mut reader = BufReader::new(io::Cursor::new(oversized));
        assert!(matches!(
            read_bounded_ipc_line(&mut reader, &mut buf, 64).unwrap(),
            BoundedLine::ExceededLimit
        ));
        assert!(buf.len() <= 65);
        let err = ipc_line_too_long_error(&buf, 3, 64);
        assert_eq!(err.code, ErrorCode::InternalError);
        assert!(err.message.contains("line 3"));
        assert!(err.message.contains("payload:"));

        let bad_utf8 = b"prefix\xff\xfe\n";
        let utf8_err = parse_worker_message_bytes(bad_utf8, 2).unwrap_err();
        assert_eq!(utf8_err.code, ErrorCode::InternalError);
        assert!(utf8_err.message.contains("line 2"));
        assert!(utf8_err.message.contains("payload: prefix"));
    }

    #[test]
    fn worker_stderr_filter_drops_dbus_noise_and_preserves_other_bytes() {
        let input = b"normal worker line\nERROR:dbus/bus.cc:405] Failed to connect to the bus\nERROR:dbus/object_proxy.cc:572] Failed to call method\nwarning: keep me\n\xff\xfe binary\n";
        let mut out = Vec::new();
        filter_worker_stderr(std::io::Cursor::new(input), &mut out);
        assert_eq!(
            out,
            b"normal worker line\nwarning: keep me\n\xff\xfe binary\n"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nvidia_egl_glvnd_override_writes_json_only_when_unregistered_and_lib_exists() {
        let root = tempfile::tempdir().unwrap();
        let vendor_dir = root.path().join("egl_vendor.d");
        let lib_dir = root.path().join("lib64-nvidia");
        let cache_dir = root.path().join("cache");
        std::fs::create_dir_all(&vendor_dir).unwrap();
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(vendor_dir.join("50_mesa.json"), b"{}").unwrap();

        let lib_path = lib_dir.join("libEGL_nvidia.so.0");
        // Missing libEGL_nvidia.so.0 -> no override.
        assert!(platform::cef_env::resolve_nvidia_egl_vendor_override(
            &[vendor_dir.as_path()],
            &[lib_path.as_path()],
            &cache_dir
        )
        .is_none());

        // Present libEGL_nvidia.so.0 without NVIDIA vendor JSON -> writes per-worker ICD JSON.
        std::fs::write(&lib_path, b"elf").unwrap();
        let out = platform::cef_env::resolve_nvidia_egl_vendor_override(
            &[vendor_dir.as_path()],
            &[lib_path.as_path()],
            &cache_dir,
        )
        .expect("should generate NVIDIA EGL vendor JSON");
        assert_eq!(out, cache_dir.join("10_nvidia_egl.json"));
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(parsed["file_format_version"], "1.0.0");
        assert_eq!(
            parsed["ICD"]["library_path"],
            lib_path.to_string_lossy().as_ref()
        );

        // Once 10_nvidia.json is registered by the OS, do not override.
        std::fs::write(vendor_dir.join("10_nvidia.json"), b"{}").unwrap();
        assert!(platform::cef_env::resolve_nvidia_egl_vendor_override(
            &[vendor_dir.as_path()],
            &[lib_path.as_path()],
            &cache_dir
        )
        .is_none());
    }
}
