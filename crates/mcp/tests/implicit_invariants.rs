#![cfg(target_os = "linux")]
//! Implicit invariant tests for `cef-rs-mcp` (audit I-38..I-40).
//!
//! Passing tests cover capacity acquisition/release, terminal job retention bound, cancel
//! idempotence, and unknown-job errors through the public async `JobManager` API with fake
//! worker/FFmpeg scripts. S-02 (preview timeout cleanup/capacity leak) is kept as an `#[ignore]`
//! deterministic reproducer and documented in `docs/invariant-proofs.md`.

use cef_rs_core::{
    EncodingConfig, ErrorCode, JobState, PreviewJob, RenderBackend, RenderJob, SecurityPolicy,
};
use cef_rs_mcp::JobManager;
use cef_rs_runtime::RuntimeContext;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct PathGuard {
    old: Option<OsString>,
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(old) => std::env::set_var("PATH", old),
            None => std::env::remove_var("PATH"),
        }
    }
}

fn install_fake_path(bin_dir: &Path) -> PathGuard {
    let old = std::env::var_os("PATH");
    let new_path = match &old {
        Some(old) => {
            let mut paths = vec![bin_dir.to_path_buf()];
            paths.extend(std::env::split_paths(old));
            std::env::join_paths(paths).unwrap()
        }
        None => bin_dir.as_os_str().to_os_string(),
    };
    std::env::set_var("PATH", new_path);
    PathGuard { old }
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

const WORKER_TEMPLATE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
def arg(name, default):
    if name in sys.argv:
        return sys.argv[sys.argv.index(name) + 1]
    return default
progress_fd = int(arg('--progress-fd', '3'))
cmd_fd = int(arg('--cmd-fd', '4'))
tabs = int(arg('--tabs', '1'))
MARKER = __MARKER__
GATE = __GATE__
def send(obj):
    os.write(progress_fd, (json.dumps(obj, separators=(',', ':')) + '\n').encode())
send({"type": "worker_ready", "tabs": tabs, "protocol_version": 1})
if MARKER is not None:
    with open(MARKER, 'w') as f:
        f.write(str(os.getpid()))
for t in range(tabs):
    send({"type": "tab_ready", "tab_id": t})
while True:
    line = b''
    while not line.endswith(b'\n'):
        chunk = os.read(cmd_fd, 1)
        if not chunk:
            sys.exit(0)
        line += chunk
    cmd = json.loads(line)
    if cmd.get('type') == 'shutdown':
        sys.exit(0)
    if cmd.get('type') == 'assign_frame':
        if GATE is not None:
            while not os.path.exists(GATE):
                time.sleep(0.01)
        send({"type": "frame_ready", "tab_id": cmd['tab_id'], "frame": cmd['frame'], "slot_id": cmd['slot_id']})
"#;

const FAKE_FFMPEG: &str = r#"#!/bin/sh
for last; do :; done
cat >/dev/null
printf 'fake-mp4' > "$last"
exit 0
"#;

fn py_literal(path: Option<&Path>) -> String {
    match path {
        Some(p) => serde_json::to_string(&p.to_string_lossy()).unwrap(),
        None => "None".to_string(),
    }
}

fn worker_script(marker: Option<&Path>, gate: Option<&Path>) -> String {
    WORKER_TEMPLATE
        .replace("__MARKER__", &py_literal(marker))
        .replace("__GATE__", &py_literal(gate))
}

fn make_cef_dir(root: &Path) -> PathBuf {
    let cef_dir = root.join("cef");
    fs::create_dir_all(&cef_dir).unwrap();
    fs::write(cef_dir.join("libcef.so"), b"").unwrap();
    cef_dir
}

fn runtime_ctx(cef_dir: PathBuf) -> RuntimeContext {
    RuntimeContext {
        policy: SecurityPolicy {
            allow_origins: vec!["http://127.0.0.1:3000".into()],
            ..SecurityPolicy::default()
        },
        cef_dir: Some(cef_dir),
    }
}

fn render_job(output: PathBuf, total_frames: u32) -> RenderJob {
    RenderJob {
        url: "http://127.0.0.1:3000/scene".into(),
        width: 16,
        height: 16,
        fps: 30,
        total_frames,
        backend: RenderBackend::CpuSwiftShader,
        output_path: output,
        audio_path: None,
        workers: 1,
        encoding: EncodingConfig::default(),
        frame_timeout_ms: 5_000,
        overwrite: true,
    }
}

fn preview_job(output: PathBuf, frame_timeout_ms: u64) -> PreviewJob {
    PreviewJob {
        url: "http://127.0.0.1:3000/scene".into(),
        frames: vec![0],
        width: 16,
        height: 16,
        fps: 30,
        total_frames: None,
        backend: RenderBackend::CpuSwiftShader,
        output_path: output,
        frame_timeout_ms,
        overwrite: true,
        no_bridge: true,
    }
}

async fn wait_terminal(
    manager: &JobManager,
    job_id: &str,
    timeout: Duration,
) -> cef_rs_core::JobStatus {
    let deadline = Instant::now() + timeout;
    loop {
        let status = manager.get_status(job_id).await.unwrap();
        if status.status.is_terminal() {
            return status;
        }
        if Instant::now() >= deadline {
            panic!("job {job_id} did not reach terminal status before timeout");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn new_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn pid_alive(pid: u32) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("kill -0 {pid}"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn kill_group(pid: u32) {
    let _ = Command::new("kill")
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .status();
    let _ = Command::new("kill")
        .args(["-s", "KILL", &pid.to_string()])
        .status();
}

/// I-38: capacity is acquired before work, a full manager rejects a second valid job with
/// `JobCapacityExceeded`/exit 13 without tracking it, and the slot is released exactly once on
/// completion so a later job succeeds.
#[test]
fn i38_capacity_enforced_and_released_on_completion() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let gate = root.path().join("gate");
    write_script(&bin, "cef-rs-worker", &worker_script(None, Some(&gate)));
    write_script(&bin, "ffmpeg", FAKE_FFMPEG);
    let _guard = install_fake_path(&bin);
    let rt = new_runtime();
    rt.block_on(async {
        let manager = JobManager::new(runtime_ctx(cef_dir), 1);
        let first = manager
            .start_render_job(render_job(root.path().join("out1.mp4"), 1))
            .await
            .unwrap();
        assert_eq!(first.status, JobState::Running);

        let err = manager
            .start_render_job(render_job(root.path().join("out2.mp4"), 1))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::JobCapacityExceeded);
        assert_eq!(err.exit_code, 13);
        assert_eq!(
            manager.list_jobs().await.len(),
            1,
            "rejected job must not be tracked"
        );

        fs::write(&gate, b"go").unwrap();
        let terminal = wait_terminal(&manager, &first.job_id, Duration::from_secs(10)).await;
        assert_eq!(terminal.status, JobState::Completed);
        assert_eq!(terminal.completed_frames, 1);
        assert_eq!(terminal.poll_after_ms, 0);

        let third = manager
            .start_render_job(render_job(root.path().join("out3.mp4"), 1))
            .await
            .unwrap();
        let third_terminal = wait_terminal(&manager, &third.job_id, Duration::from_secs(10)).await;
        assert_eq!(third_terminal.status, JobState::Completed);
        manager.shutdown_all().await;
    });
}

/// I-38: cancel_job on a non-terminal job returns Cancelling; repeated cancel calls are
/// idempotent; once terminal, cancel_job returns the terminal status byte-for-byte unchanged.
#[test]
fn i38_cancel_job_is_idempotent_and_terminal_status_is_sticky() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let gate = root.path().join("never-released");
    let marker = root.path().join("worker-started");
    write_script(
        &bin,
        "cef-rs-worker",
        &worker_script(Some(&marker), Some(&gate)),
    );
    write_script(&bin, "ffmpeg", FAKE_FFMPEG);
    let _guard = install_fake_path(&bin);
    let rt = new_runtime();
    rt.block_on(async {
        let manager = JobManager::new(runtime_ctx(cef_dir), 1);
        let initial = manager
            .start_render_job(render_job(root.path().join("out.mp4"), 1))
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(marker.exists(), "fake worker did not start");

        let first = manager.cancel_job(&initial.job_id).await.unwrap();
        assert_eq!(first.status, JobState::Cancelling);
        let second = manager.cancel_job(&initial.job_id).await.unwrap();
        assert_eq!(second.status, JobState::Cancelling);

        let terminal = wait_terminal(&manager, &initial.job_id, Duration::from_secs(8)).await;
        assert!(terminal.status.is_terminal());
        let snap1 = serde_json::to_value(&terminal).unwrap();
        let after = manager.cancel_job(&initial.job_id).await.unwrap();
        let snap2 = serde_json::to_value(&after).unwrap();
        assert_eq!(snap1, snap2, "terminal cancel_job mutated terminal status");
        manager.shutdown_all().await;
    });
}

/// I-38: at most 50 terminal jobs are retained FIFO; the oldest terminal job is evicted and its
/// lookup returns JobNotFound while the newest remains queryable.
#[test]
fn i38_terminal_job_retention_is_bounded_fifo() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    write_script(&bin, "cef-rs-worker", &worker_script(None, None));
    write_script(&bin, "ffmpeg", FAKE_FFMPEG);
    let _guard = install_fake_path(&bin);
    let rt = new_runtime();
    rt.block_on(async {
        let manager = JobManager::new(runtime_ctx(cef_dir), 1);
        let mut ids = Vec::new();
        for i in 0..51u32 {
            let initial = manager
                .start_render_job(render_job(root.path().join(format!("out_{i}.mp4")), 1))
                .await
                .unwrap();
            let terminal = wait_terminal(&manager, &initial.job_id, Duration::from_secs(10)).await;
            assert_eq!(terminal.status, JobState::Completed, "job {i}");
            ids.push(initial.job_id);
        }
        let jobs = manager.list_jobs().await;
        assert!(
            jobs.len() <= 50,
            "retained {} terminal jobs (>50)",
            jobs.len()
        );
        assert_eq!(jobs.len(), 50);
        let missing = manager.get_status(&ids[0]).await.unwrap_err();
        assert_eq!(missing.code, ErrorCode::JobNotFound);
        let latest = manager.get_status(ids.last().unwrap()).await.unwrap();
        assert_eq!(latest.status, JobState::Completed);
        manager.shutdown_all().await;
    });
}

/// S-02 regression test: a timed-out `run_preview` cancels the worker, escalates SIGTERM to
/// SIGKILL, and awaits full cleanup before releasing its capacity slot and returning
/// `FrameTimeout`.
#[test]
fn known_counterexample_s02_preview_timeout_leaks_worker_and_capacity() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let pid_file = root.path().join("worker.pid");
    write_script(
        &bin,
        "cef-rs-worker",
        &format!(
            "#!/bin/sh\necho $$ > '{}'\ntrap '' TERM\nwhile true; do sleep 1; done\n",
            pid_file.display()
        ),
    );
    let _guard = install_fake_path(&bin);
    let rt = new_runtime();
    rt.block_on(async {
        let manager = JobManager::new(runtime_ctx(cef_dir), 1);
        // frame_timeout_ms min is 1000; 1 frame => bound = 16_000ms (S-02 reproducer).
        let job = preview_job(root.path().join("frame_0.png"), 1_000);
        let err = manager.run_preview(job).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::FrameTimeout);

        let pid: u32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let alive = pid_alive(pid);
        // Clean up the leaked process group so this ignored reproducer can exit.
        kill_group(pid);
        std::thread::sleep(Duration::from_millis(200));
        manager.shutdown_all().await;
        assert!(
            !alive,
            "timed-out preview worker pid {pid} is still alive after FrameTimeout returned"
        );
    });
}

/// I-38/I-40: `shutdown_all` cancels active preview workers and waits for cleanup before returning.
#[test]
fn i38_shutdown_all_cancels_and_reaps_active_preview() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let pid_file = root.path().join("preview-shutdown.pid");
    write_script(
        &bin,
        "cef-rs-worker",
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
            pid_file.display()
        ),
    );
    let _guard = install_fake_path(&bin);
    let rt = new_runtime();
    rt.block_on(async {
        let manager = JobManager::new(runtime_ctx(cef_dir), 1);
        let mgr_task = manager.clone();
        let output = root.path().join("frame_0.png");
        let preview_handle =
            tokio::spawn(async move { mgr_task.run_preview(preview_job(output, 10_000)).await });
        let deadline = Instant::now() + Duration::from_secs(3);
        while !pid_file.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pid: u32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        manager.shutdown_all().await;
        assert!(
            !pid_alive(pid),
            "preview worker pid {pid} survived shutdown_all"
        );
        let err = preview_handle.await.unwrap().unwrap_err();
        assert_eq!(err.code, ErrorCode::JobCancelled);
    });
}
