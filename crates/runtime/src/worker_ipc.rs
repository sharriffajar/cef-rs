use crate::platform;
use cef_rs_core::{ErrorCode, RenderResult, StructuredError, WorkerCommand, WorkerMessage};
use std::io::{BufRead, BufReader, Write};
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

    pub fn read_messages<F>(&mut self, mut on_message: F) -> RenderResult<()>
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
        let mut line = String::new();
        let mut line_no: u64 = 0;
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => return Ok(()),
                Ok(_) => {
                    line_no += 1;
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        let msg = parse_worker_message_line(trimmed, line_no)?;
                        on_message(msg);
                    }
                }
                Err(err) => {
                    return Err(StructuredError::new(
                        ErrorCode::InternalError,
                        format!("Failed reading worker IPC stream: {err}"),
                        "Retry the render; worker IPC channel closed unexpectedly.",
                        true,
                    ));
                }
            }
        }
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
        })
        .unwrap();
        match parse_worker_message_line(&ready, 1).unwrap() {
            WorkerMessage::WorkerReady {
                tabs,
                protocol_version,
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
}
