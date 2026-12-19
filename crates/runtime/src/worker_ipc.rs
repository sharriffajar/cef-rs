use crate::doctor::prepend_ld_library_path;
use cef_rs_core::{ErrorCode, RenderResult, StructuredError, WorkerCommand, WorkerMessage};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

pub const PROGRESS_TARGET_FD: i32 = 3;
pub const CMD_TARGET_FD: i32 = 4;
pub const SHM_TARGET_FD: i32 = 5;
pub const MIN_TEMP_FD: i32 = 6;

/// Async-signal-safe POSIX file descriptor operation executed inside `pre_exec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiFdOp {
    /// Duplicate `from` to a temporary fd `>= min_fd` via `fcntl(from, F_DUPFD, min_fd)` and store in `temp[slot]`.
    StageToTemp { slot: usize, from: i32, min_fd: i32 },
    /// Duplicate `from` directly onto `to`.
    Dup2 { from: i32, to: i32 },
    /// Duplicate `temp[slot]` onto `to`.
    Dup2FromTemp { slot: usize, to: i32 },
    /// Clear `FD_CLOEXEC` on `fd` so it survives `execve`.
    ClearCloexec(i32),
    /// Close `temp[slot]`.
    CloseTemp(usize),
    /// Close a concrete descriptor.
    Close(i32),
}

/// Computes an async-signal-safe, collision-free POSIX fd remap plan for an arbitrary list of
/// `(src_fd, target_fd)` mappings plus parent-side `close_fds`.
///
/// Guarantees:
/// 1. Any `src_fd` colliding with `{STDOUT_FILENO} U {target_fds}` (when `src_fd != target_fd`)
///    is staged via `F_DUPFD >= min_fd` BEFORE any `dup2` overwrites target descriptors.
/// 2. Every `target_fd` ends up pointing to its exact `src_fd` with `FD_CLOEXEC` cleared.
/// 3. `STDOUT_FILENO` (fd 1) is always redirected to `STDERR_FILENO` (fd 2).
/// 4. No source fd (other than targets) and no `close_fd` leaks into the child.
pub fn plan_child_fd_ops_multi(mappings: &[(i32, i32)], close_fds: &[i32]) -> Vec<MultiFdOp> {
    let min_fd = mappings
        .iter()
        .map(|&(_, t)| t.saturating_add(1))
        .max()
        .unwrap_or(MIN_TEMP_FD)
        .max(MIN_TEMP_FD);

    let mut protected: Vec<i32> = Vec::with_capacity(mappings.len() + 2);
    protected.push(libc::STDOUT_FILENO);
    protected.push(libc::STDERR_FILENO);
    for &(_, target) in mappings {
        protected.push(target);
    }

    let mut staged = vec![false; mappings.len()];
    let mut ops = Vec::with_capacity(mappings.len() * 4 + close_fds.len() + 2);

    // Phase 1: Stage any source fd that collides with STDOUT or another mapping's target.
    for (slot, &(src, target)) in mappings.iter().enumerate() {
        let collides = src != target
            && (src == libc::STDOUT_FILENO || mappings.iter().any(|&(_, t)| t == src));
        if collides {
            ops.push(MultiFdOp::StageToTemp {
                slot,
                from: src,
                min_fd,
            });
            staged[slot] = true;
        }
    }

    // Phase 2: Install every mapping onto its target_fd and clear FD_CLOEXEC.
    for (slot, &(src, target)) in mappings.iter().enumerate() {
        if staged[slot] {
            ops.push(MultiFdOp::Dup2FromTemp { slot, to: target });
            ops.push(MultiFdOp::ClearCloexec(target));
            ops.push(MultiFdOp::CloseTemp(slot));
        } else if src != target {
            ops.push(MultiFdOp::Dup2 {
                from: src,
                to: target,
            });
            ops.push(MultiFdOp::ClearCloexec(target));
        } else {
            ops.push(MultiFdOp::ClearCloexec(target));
        }
    }

    // Phase 3: Redirect worker stdout (fd 1) to stderr (fd 2).
    ops.push(MultiFdOp::Dup2 {
        from: libc::STDERR_FILENO,
        to: libc::STDOUT_FILENO,
    });

    // Phase 4: Close all original source fds and parent-side fds not in protected set (deduplicated).
    let mut closed: Vec<i32> = Vec::with_capacity(mappings.len() + close_fds.len());
    for &(src, _) in mappings {
        if !protected.contains(&src) && !closed.contains(&src) {
            ops.push(MultiFdOp::Close(src));
            closed.push(src);
        }
    }
    for &fd in close_fds {
        if !protected.contains(&fd) && !closed.contains(&fd) {
            ops.push(MultiFdOp::Close(fd));
            closed.push(fd);
        }
    }

    ops
}

#[derive(Debug, Clone)]
pub struct WorkerSpawnSpec {
    pub worker_binary: PathBuf,
    pub cef_dir: PathBuf,
    pub args: Vec<String>,
    pub extra_env: Vec<(String, String)>,
    pub enable_cmd_pipe: bool,
    pub shm_fd: Option<i32>,
    pub slot_count: Option<usize>,
}

pub struct WorkerProcess {
    child: Child,
    pgid: i32,
    reader: Option<BufReader<File>>,
    cmd_writer: Option<File>,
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
    pub fn take_progress_reader(&mut self) -> Option<BufReader<File>> {
        self.reader.take()
    }

    pub fn send_command(&mut self, cmd: &WorkerCommand) -> RenderResult<()> {
        let Some(writer) = self.cmd_writer.as_mut() else {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                "Worker command pipe is not open.",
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
                format!("Failed writing command to worker cmd-fd: {err}"),
                "Worker exited prematurely; inspect stderr logs.",
                true,
            )
        })?;
        writer.flush().map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed flushing command to worker cmd-fd: {err}"),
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
                        "Retry the render; worker IPC pipe closed unexpectedly.",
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
        signal_process_group(self.pgid, libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                self.reaped = true;
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        signal_process_group(self.pgid, libc::SIGKILL);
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

pub fn signal_process_group(pgid: i32, sig: i32) {
    if pgid > 0 {
        unsafe {
            libc::kill(-pgid, sig);
        }
    }
}

fn create_pipe() -> RenderResult<(i32, i32)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(StructuredError::new(
            ErrorCode::InternalError,
            format!(
                "Failed creating POSIX IPC pipe: {}",
                std::io::Error::last_os_error()
            ),
            "Inspect OS file descriptor limits (ulimit -n).",
            true,
        ));
    }
    Ok((fds[0], fds[1]))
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

    let (prog_read, prog_write) = create_pipe()?;
    unsafe {
        libc::fcntl(prog_read, libc::F_SETFD, libc::FD_CLOEXEC);
    }

    let cmd_pipe = if spec.enable_cmd_pipe {
        match create_pipe() {
            Ok((r, w)) => {
                unsafe {
                    libc::fcntl(w, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                Some((r, w))
            }
            Err(err) => {
                unsafe {
                    libc::close(prog_read);
                    libc::close(prog_write);
                }
                return Err(err);
            }
        }
    } else {
        None
    };

    let mut mappings = vec![(prog_write, PROGRESS_TARGET_FD)];
    let mut close_fds = vec![prog_read];

    if let Some((cmd_read, cmd_write)) = cmd_pipe {
        mappings.push((cmd_read, CMD_TARGET_FD));
        close_fds.push(cmd_write);
    }
    if let Some(shm_fd) = spec.shm_fd {
        mappings.push((shm_fd, SHM_TARGET_FD));
    }

    let fd_ops = plan_child_fd_ops_multi(&mappings, &close_fds);
    let parent_pid = unsafe { libc::getpid() };

    let mut cmd = Command::new(&spec.worker_binary);
    cmd.args(&spec.args).args([
        "--cef-dir",
        &spec.cef_dir.to_string_lossy(),
        "--cache-dir",
        &cache_dir.path().to_string_lossy(),
        "--progress-fd",
        &PROGRESS_TARGET_FD.to_string(),
    ]);

    if cmd_pipe.is_some() {
        cmd.args(["--cmd-fd", &CMD_TARGET_FD.to_string()]);
    }
    if spec.shm_fd.is_some() {
        cmd.args(["--shm-fd", &SHM_TARGET_FD.to_string()]);
    }
    if let Some(slots) = spec.slot_count {
        cmd.args(["--slot-count", &slots.to_string()]);
    }

    cmd.env("LD_LIBRARY_PATH", prepend_ld_library_path(&spec.cef_dir))
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    for (k, v) in &spec.extra_env {
        cmd.env(k, v);
    }

    unsafe {
        cmd.pre_exec(move || {
            libc::setpgid(0, 0);
            #[cfg(target_os = "linux")]
            {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                if libc::getppid() != parent_pid {
                    libc::_exit(1);
                }
            }
            let mut temps = [-1i32; 8];
            for &op in &fd_ops {
                match op {
                    MultiFdOp::StageToTemp { slot, from, min_fd } => {
                        let duped = libc::fcntl(from, libc::F_DUPFD, min_fd);
                        if duped < 0 || slot >= temps.len() {
                            libc::_exit(1);
                        }
                        temps[slot] = duped;
                    }
                    MultiFdOp::Dup2 { from, to } => {
                        if libc::dup2(from, to) < 0 {
                            libc::_exit(1);
                        }
                    }
                    MultiFdOp::Dup2FromTemp { slot, to } => {
                        if slot >= temps.len() || temps[slot] < 0 || libc::dup2(temps[slot], to) < 0
                        {
                            libc::_exit(1);
                        }
                    }
                    MultiFdOp::ClearCloexec(fd) => {
                        if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                            libc::_exit(1);
                        }
                    }
                    MultiFdOp::CloseTemp(slot) => {
                        if slot < temps.len() && temps[slot] >= 0 {
                            libc::close(temps[slot]);
                            temps[slot] = -1;
                        }
                    }
                    MultiFdOp::Close(fd) => {
                        libc::close(fd);
                    }
                }
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|err| {
        unsafe {
            libc::close(prog_read);
            libc::close(prog_write);
            if let Some((r, w)) = cmd_pipe {
                libc::close(r);
                libc::close(w);
            }
        }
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

    unsafe {
        libc::close(prog_write);
        if let Some((cmd_read, _)) = cmd_pipe {
            libc::close(cmd_read);
        }
    }

    // Keep worker stderr forwarded to the parent, but drop noisy Chromium D-Bus errors that are
    // expected in containers without a D-Bus daemon. stdout/progress IPC is a separate pipe.
    if let Some(stderr) = child.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("cef-worker-stderr".to_string())
            .spawn(move || {
                filter_worker_stderr(BufReader::new(stderr), std::io::stderr());
            });
    }

    let pgid = child.id() as i32;
    let reader = Some(BufReader::new(unsafe { File::from_raw_fd(prog_read) }));
    let cmd_writer = cmd_pipe.map(|(_, w)| unsafe { File::from_raw_fd(w) });

    Ok(WorkerProcess {
        child,
        pgid,
        reader,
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
