#![cfg(target_os = "linux")]
//! Implicit invariant tests for `cef-rs-runtime` (audit I-03, I-05, I-10..I-12, I-15, I-23..I-28).
//!
//! Contains passing property/behavior tests and `#[ignore]` deterministic reproducers for
//! suspected counterexamples S-01, S-03, S-04, S-05, S-10 and S-13. See
//! `docs/invariant-proofs.md` for status and evidence of every audit invariant.

use cef_rs_core::{
    EncodingConfig, ErrorCode, PreviewJob, RenderBackend, RenderJob, SecurityPolicy, WorkerMessage,
};
use cef_rs_runtime::shm_pool::checked_pool_layout;
use cef_rs_runtime::worker_ipc::{plan_child_fd_ops_multi, MultiFdOp, PROGRESS_TARGET_FD};
use cef_rs_runtime::{
    run_preview_job, run_render_job, spawn_worker, CancellationHandle, RuntimeContext, ShmPool,
    WorkerSpawnSpec,
};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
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

fn make_cef_dir(root: &Path) -> PathBuf {
    let dir = root.join("cef");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("libcef.so"), b"").unwrap();
    dir
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn loopback_policy() -> SecurityPolicy {
    SecurityPolicy {
        allow_origins: vec!["http://127.0.0.1:3000".into()],
        ..SecurityPolicy::default()
    }
}

fn preview_job(path: PathBuf, frames: Vec<u32>) -> PreviewJob {
    PreviewJob {
        url: "http://127.0.0.1:3000/scene".into(),
        frames,
        width: 16,
        height: 16,
        fps: 30,
        total_frames: None,
        backend: RenderBackend::CpuSwiftShader,
        output_path: path,
        frame_timeout_ms: 5_000,
        overwrite: true,
        no_bridge: true,
    }
}

fn render_job(path: PathBuf, total_frames: u32, workers: usize) -> RenderJob {
    RenderJob {
        url: "http://127.0.0.1:3000/scene".into(),
        width: 16,
        height: 16,
        fps: 30,
        total_frames,
        backend: RenderBackend::CpuSwiftShader,
        output_path: path,
        audio_path: None,
        workers,
        encoding: EncodingConfig::default(),
        frame_timeout_ms: 5_000,
        overwrite: true,
    }
}

fn wait_for_zombie(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(close) = stat.rfind(')') {
                if stat[close + 1..].trim_start().starts_with('Z') {
                    return true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xD0_0000_0001),
        .. ProptestConfig::default()
    })]

    /// I-10: `ShmPool` free/in-use state stays coherent across arbitrary acquire/release/double-
    /// release/out-of-bounds-release sequences; no duplicate free slots or stale in-use flags.
    #[test]
    fn prop_i10_shm_pool_acquire_release_state_model(
        slot_count in 1usize..=6,
        ops in prop::collection::vec(0usize..=3, 0..=80),
        release_raw in prop::collection::vec(any::<usize>(), 0..=80),
    ) {
        #[cfg(target_os = "linux")]
        {
            let mut pool = ShmPool::new(slot_count, 16, 16).unwrap();
            let mut model_free: VecDeque<usize> = (0..slot_count).collect();
            let mut model_in_use = vec![false; slot_count];
            let mut acquired = Vec::new();

            for (idx, op) in ops.into_iter().enumerate() {
                let slot_arg = release_raw.get(idx).copied().unwrap_or(usize::MAX);
                match op {
                    0 => {
                        let got = pool.acquire();
                        let expected = model_free.pop_front();
                        prop_assert_eq!(got, expected);
                        if let Some(s) = got {
                            model_in_use[s] = true;
                            acquired.push(s);
                        }
                    }
                    1 => {
                        // Release a slot recorded as acquired (or nothing).
                        if let Some(s) = acquired.pop() {
                            pool.release(s);
                            if model_in_use[s] {
                                model_in_use[s] = false;
                                model_free.push_back(s);
                            }
                        }
                    }
                    2 => {
                        // Arbitrary in-range or out-of-range release (idempotent if free/OOB).
                        let s = slot_arg % slot_count;
                        pool.release(s);
                        if model_in_use[s] {
                            model_in_use[s] = false;
                            model_free.push_back(s);
                        }
                    }
                    _ => {
                        // Double release of a free/released slot must be a no-op, and an
                        // out-of-bounds release must never mutate state or panic.
                        let s = slot_arg % slot_count;
                        pool.release(s);
                        pool.release(s);
                        if model_in_use[s] {
                            model_in_use[s] = false;
                            model_free.push_back(s);
                        }
                        let oob = slot_count + (slot_arg % 3) + 1;
                        pool.release(oob);
                        prop_assert!(!pool.is_in_use(oob));
                    }
                }

                prop_assert_eq!(pool.free_count(), model_free.len());
                let in_use_count = model_in_use.iter().filter(|&&b| b).count();
                prop_assert_eq!(pool.free_count() + in_use_count, slot_count);
                for (s, &expected) in model_in_use.iter().enumerate() {
                    prop_assert_eq!(pool.is_in_use(s), expected, "slot={}", s);
                }
                prop_assert!(!pool.is_in_use(slot_count + 5));
            }

            // Drain remaining free slots: they must be exactly the model free set, no duplicates.
            let mut drained = Vec::new();
            while let Some(s) = pool.acquire() {
                prop_assert!(s < slot_count);
                drained.push(s);
            }
            let mut expected_free: Vec<usize> = model_free.into_iter().collect();
            drained.sort();
            expected_free.sort();
            prop_assert_eq!(drained, expected_free);
            prop_assert_eq!(pool.free_count(), 0);
            prop_assert_eq!(pool.acquire(), None);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (slot_count, ops, release_raw);
        }
    }

    /// I-12: `checked_pool_layout` succeeds iff positive dimensions fit `usize` checked math and
    /// the OS `off_t` limit; errors always use `InvalidArguments`.
    #[test]
    fn prop_i12_checked_pool_layout_matches_checked_arithmetic(
        slot_count in prop_oneof![Just(0usize), Just(1usize), Just(2usize), Just(6usize), Just(usize::MAX)],
        width in prop_oneof![Just(0u32), Just(1u32), Just(16u32), Just(7680u32), Just(u32::MAX)],
        height in prop_oneof![Just(0u32), Just(1u32), Just(16u32), Just(4320u32), Just(u32::MAX)],
    ) {
        let oracle = if slot_count == 0 || width == 0 || height == 0 {
            None
        } else {
            (width as usize)
                .checked_mul(height as usize)
                .and_then(|px| px.checked_mul(4))
                .and_then(|slot_bytes| {
                    slot_count
                        .checked_mul(slot_bytes)
                        .filter(|&total| total <= i64::MAX as usize)
                        .map(|total| (slot_bytes, total))
                })
        };
        let got = checked_pool_layout(slot_count, width, height);
        match (got, oracle) {
            (Ok(layout), Some(expected)) => prop_assert_eq!(layout, expected),
            (Err(err), None) => prop_assert_eq!(err.code, ErrorCode::InvalidArguments),
            (other, expected) => prop_assert!(
                false,
                "mismatch for slots={slot_count} {width}x{height}: got {:?}, expected {:?}",
                other, expected
            ),
        }
    }
}

/// I-23: preview worker receives the parent security policy flags plus render parameters.
#[test]
fn i23_preview_propagates_security_flags_and_worker_args() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let args_out = root.path().join("worker-args.txt");
    let args_out_str = args_out.to_string_lossy().into_owned();
    let worker = write_script(
        &bin,
        "cef-rs-worker",
        &format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > {}\nexit 0\n",
            sh_quote(&args_out_str)
        ),
    );
    let guard = install_fake_path(&bin);
    let root_str = root.path().to_string_lossy().into_owned();
    let output = root.path().join("frame_0.png");
    let policy = SecurityPolicy {
        allow_origins: vec!["http://127.0.0.1:3000".into(), "https://ok.example".into()],
        allow_file_root: Some(root.path().to_path_buf()),
        allowed_dir: Some(root.path().to_path_buf()),
    };
    let ctx = RuntimeContext {
        policy,
        cef_dir: Some(cef_dir),
    };
    let job = preview_job(output, vec![0]);
    // The script exits without PreviewWritten, so the job must fail, but after spawn args ran.
    let err = run_preview_job(&ctx, &job, CancellationHandle::new()).unwrap_err();
    assert_eq!(err.code, ErrorCode::InternalError);
    drop(guard);

    let text = fs::read_to_string(&args_out).unwrap();
    let args: Vec<&str> = text.lines().collect();
    let pair = |flag: &str| -> Option<String> {
        args.iter()
            .position(|&a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(|s| (*s).to_string())
    };
    assert_eq!(pair("--mode").as_deref(), Some("preview"));
    assert_eq!(pair("--tabs").as_deref(), Some("1"));
    assert_eq!(
        pair("--url").as_deref(),
        Some("http://127.0.0.1:3000/scene")
    );
    assert_eq!(pair("--frames").as_deref(), Some("0"));
    assert_eq!(pair("--width").as_deref(), Some("16"));
    assert_eq!(pair("--height").as_deref(), Some("16"));
    assert_eq!(pair("--backend").as_deref(), Some("cpu-swiftshader"));
    assert_eq!(pair("--bridge-mode").as_deref(), Some("none"));
    assert_eq!(pair("--frame-timeout-ms").as_deref(), Some("5000"));
    let allow_origins: Vec<String> = args
        .windows(2)
        .filter(|w| w[0] == "--allow-origin")
        .map(|w| w[1].to_string())
        .collect();
    assert_eq!(
        allow_origins,
        vec![
            "http://127.0.0.1:3000".to_string(),
            "https://ok.example".to_string()
        ]
    );
    assert_eq!(
        pair("--allow-file-root").as_deref(),
        Some(root_str.as_str())
    );
    // The worker binary path used is our fake one; locate_worker_binary picks PATH.
    assert!(worker.is_file());
}

/// I-26: `WorkerProcess::terminate_and_reap` escalates SIGTERM to SIGKILL for a worker that
/// traps SIGTERM and still reaps the process group within bounded time.
#[test]
fn i26_worker_terminate_escalates_sigterm_to_sigkill() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let pid_file = root.path().join("worker.pid");
    let worker = write_script(
        &bin,
        "cef-rs-worker",
        &format!(
            "#!/bin/sh\necho $$ > {}\ntrap '' TERM\nwhile true; do sleep 1; done\n",
            sh_quote(&pid_file.to_string_lossy())
        ),
    );
    let spec = WorkerSpawnSpec {
        worker_binary: worker,
        cef_dir,
        args: Vec::new(),
        extra_env: Vec::new(),
        enable_cmd_pipe: false,
        shm_fd: None,
        shm_name: None,
        slot_count: None,
    };
    let mut proc = spawn_worker(&spec).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !pid_file.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let started = Instant::now();
    proc.terminate_and_reap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(2_500),
        "terminate should have waited ~3s before SIGKILL, elapsed={elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "terminate took too long: {elapsed:?}"
    );
    let alive = unsafe { libc::kill(pid, 0) };
    if alive != -1 {
        panic!("worker pid {pid} still alive after terminate_and_reap");
    }
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

/// I-09/I-11/I-15/I-30 (public integration): two tabs return frames out of order; the
/// orchestrator reorders them and a fake FFmpeg observes frame markers in exact ascending order
/// 0,1,2, with slots released only after each encoded write.
#[test]
fn i09_i15_orchestrator_reorders_and_encodes_frames_ascending() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let order_log = root.path().join("frame-order.txt");
    let order_json = serde_json::to_string(&order_log.to_string_lossy()).unwrap();

    let worker_script = r#"#!/usr/bin/env python3
import json, mmap, os, sys
def arg(name, default):
    if name in sys.argv:
        return sys.argv[sys.argv.index(name) + 1]
    return default
progress_fd = int(arg('--progress-fd', '3'))
cmd_fd = int(arg('--cmd-fd', '4'))
shm_fd = int(arg('--shm-fd', '5'))
tabs = int(arg('--tabs', '1'))
slot_count = int(arg('--slot-count', '6'))
width = int(arg('--width', '16'))
height = int(arg('--height', '16'))
slot_bytes = width * height * 4
mm = mmap.mmap(shm_fd, slot_count * slot_bytes, flags=mmap.MAP_SHARED, prot=mmap.PROT_READ | mmap.PROT_WRITE)
def send(obj):
    os.write(progress_fd, (json.dumps(obj, separators=(',', ':')) + '\n').encode())
send({"type": "worker_ready", "tabs": tabs, "protocol_version": 1})
for t in range(tabs):
    send({"type": "tab_ready", "tab_id": t})
pending = []
flushed_initial = False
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
        frame, slot = cmd['frame'], cmd['slot_id']
        mm[slot * slot_bytes:slot * slot_bytes + 1] = bytes([frame + 1])
        if not flushed_initial:
            pending.append(cmd)
            if len(pending) == 2:
                for c in reversed(pending):
                    send({"type": "frame_ready", "tab_id": c['tab_id'], "frame": c['frame'], "slot_id": c['slot_id']})
                pending = []
                flushed_initial = True
        else:
            send({"type": "frame_ready", "tab_id": cmd['tab_id'], "frame": frame, "slot_id": slot})
"#;
    write_script(&bin, "cef-rs-worker", worker_script);
    let ffmpeg_script = format!(
        r#"#!/usr/bin/env python3
import sys
out = sys.argv[-1]
frame_bytes = 16 * 16 * 4
markers = []
while True:
    chunk = sys.stdin.buffer.read(frame_bytes)
    if not chunk:
        break
    if len(chunk) < frame_bytes:
        rest = sys.stdin.buffer.read(frame_bytes - len(chunk))
        chunk = chunk + rest
    markers.append(chunk[0])
with open({order_json}, 'w') as f:
    f.write(','.join(str(m) for m in markers))
with open(out, 'wb') as f:
    f.write(b'fake-mp4')
"#
    );
    write_script(&bin, "ffmpeg", &ffmpeg_script);
    let guard = install_fake_path(&bin);
    let ctx = RuntimeContext {
        policy: loopback_policy(),
        cef_dir: Some(cef_dir),
    };
    let output = root.path().join("out.mp4");
    let job = render_job(output.clone(), 3, 2);
    let summary = run_render_job(&ctx, &job, CancellationHandle::new(), None).unwrap();
    drop(guard);
    assert_eq!(summary.total_frames, 3);
    assert_eq!(summary.workers_used, 2);
    let order_text = fs::read_to_string(&order_log).unwrap();
    assert_eq!(order_text, "1,2,3");
    assert_eq!(fs::read(&output).unwrap(), b"fake-mp4");
}

/// S-01 confirmed counterexample: `reap_zombies_nonblocking` uses global `waitpid(-1, WNOHANG)`.
/// A preview job completion in this test process steals the exit status of an unrelated direct
/// child that has already exited, so the unrelated child's `wait()` fails with `ECHILD`.
#[test]
#[ignore = "known counterexample S-01: global waitpid(-1) reaps an unrelated child's exit status"]
fn known_counterexample_s01_reap_zombies_steals_unrelated_child_status() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let output = root.path().join("frame_0.png");
    let written = serde_json::to_string(&WorkerMessage::PreviewWritten {
        tab_id: 0,
        frame: 0,
        path: output.clone(),
    })
    .unwrap();
    let completed = serde_json::to_string(&WorkerMessage::Completed {
        total_frames: 1,
        elapsed_ms: 1,
    })
    .unwrap();
    write_script(
        &bin,
        "cef-rs-worker",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' {} >&3\nprintf '%s\\n' {} >&3\nexit 0\n",
            sh_quote(&written),
            sh_quote(&completed)
        ),
    );
    let _guard = install_fake_path(&bin);
    let ctx = RuntimeContext {
        policy: loopback_policy(),
        cef_dir: Some(cef_dir),
    };
    let job = preview_job(output, vec![0]);

    let mut unrelated = std::process::Command::new("sh")
        .arg("-c")
        .arg("exit 7")
        .spawn()
        .unwrap();
    assert!(
        wait_for_zombie(unrelated.id()),
        "unrelated child never became a zombie"
    );
    let res = run_preview_job(&ctx, &job, CancellationHandle::new());
    assert!(res.is_ok(), "preview job should succeed: {res:?}");
    let status = unrelated.wait();
    assert!(
        status.is_ok(),
        "unrelated child exit status was stolen by waitpid(-1): {status:?}"
    );
    assert_eq!(status.unwrap().code(), Some(7));
}

/// S-03 confirmed counterexample: `run_preview_job` trusts the `path` field of `PreviewWritten`
/// and only checks its count. A worker reporting an arbitrary path outside `allowed_dir` with
/// the right count makes the job succeed and returns the untrusted path.
#[test]
#[ignore = "known counterexample S-03: PreviewWritten path is not revalidated against allowed_dir"]
fn known_counterexample_s03_preview_written_path_not_revalidated() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let allowed = root.path().join("allowed");
    fs::create_dir_all(&allowed).unwrap();
    let escaped = root.path().join("escaped.png");
    fs::write(&escaped, b"secret").unwrap();
    let validated = allowed.join("frame_0.png");
    let written = serde_json::to_string(&WorkerMessage::PreviewWritten {
        tab_id: 0,
        frame: 0,
        path: escaped.clone(),
    })
    .unwrap();
    let completed = serde_json::to_string(&WorkerMessage::Completed {
        total_frames: 1,
        elapsed_ms: 1,
    })
    .unwrap();
    write_script(
        &bin,
        "cef-rs-worker",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' {} >&3\nprintf '%s\\n' {} >&3\nexit 0\n",
            sh_quote(&written),
            sh_quote(&completed)
        ),
    );
    let _guard = install_fake_path(&bin);
    let ctx = RuntimeContext {
        policy: SecurityPolicy {
            allow_origins: vec!["http://127.0.0.1:3000".into()],
            allowed_dir: Some(allowed.clone()),
            ..SecurityPolicy::default()
        },
        cef_dir: Some(cef_dir),
    };
    let job = preview_job(validated.clone(), vec![0]);
    let res = run_preview_job(&ctx, &job, CancellationHandle::new());
    match res {
        Ok(result) => {
            let canonical_allowed = fs::canonicalize(&allowed).unwrap();
            assert!(
                result.output_paths.iter().all(|p| fs::canonicalize(p)
                    .map(|c| c.starts_with(&canonical_allowed))
                    .unwrap_or(false)),
                "worker-reported path escaped allowed_dir: {:?}",
                result.output_paths
            );
            assert_eq!(result.output_paths, vec![validated]);
        }
        Err(err) => panic!("worker-reported escape was not rejected as an error: {err:?}"),
    }
}

/// S-04 confirmed counterexample: `TabReady` is accepted without checking that `tab_id` is in
/// `0..tabs` or not duplicated. A render job with `TabReady { tab_id: 99 }` does not fail with a
/// protocol error; it hangs until an external cancellation.
#[test]
#[ignore = "known counterexample S-04: unknown TabReady is accepted and hangs until cancellation"]
fn known_counterexample_s04_unknown_tab_ready_hangs_until_cancel() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    write_script(
        &bin,
        "cef-rs-worker",
        "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"worker_ready\",\"tabs\":1,\"protocol_version\":1}' >&3\nprintf '%s\\n' '{\"type\":\"tab_ready\",\"tab_id\":99}' >&3\ntrap '' TERM\nexec sleep 30\n",
    );
    write_script(
        &bin,
        "ffmpeg",
        "#!/bin/sh\nfor last; do :; done\ncat >/dev/null\nprintf x > \"$last\"\nexit 0\n",
    );
    let _guard = install_fake_path(&bin);
    let ctx = RuntimeContext {
        policy: loopback_policy(),
        cef_dir: Some(cef_dir),
    };
    let job = render_job(root.path().join("out.mp4"), 1, 1);
    let cancel = CancellationHandle::new();
    let cancel_thread = {
        let c = std::sync::Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            c.cancel();
        })
    };
    let started = Instant::now();
    let res = run_render_job(&ctx, &job, cancel, None);
    cancel_thread.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let err = res.expect_err("unknown TabReady must be rejected");
    assert_eq!(
        err.code,
        ErrorCode::InternalError,
        "expected protocol violation, got {err:?}"
    );
    assert!(
        err.message.to_lowercase().contains("tab"),
        "expected tab protocol error, message={}",
        err.message
    );
}

/// S-05 confirmed gap: the render version gate only runs when a `WorkerReady` message arrives;
/// a worker that omits `WorkerReady` and directly emits `TabReady` bypasses the handshake.
#[test]
#[ignore = "known gap S-05: render accepts a worker that never sends WorkerReady"]
fn known_gap_s05_render_worker_may_omit_worker_ready() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    write_script(
        &bin,
        "cef-rs-worker",
        r#"#!/usr/bin/env python3
import json, os, sys
def arg(name, default):
    if name in sys.argv:
        return sys.argv[sys.argv.index(name) + 1]
    return default
progress_fd = int(arg('--progress-fd', '3'))
cmd_fd = int(arg('--cmd-fd', '4'))
tabs = int(arg('--tabs', '1'))
def send(obj):
    os.write(progress_fd, (json.dumps(obj, separators=(',', ':')) + '\n').encode())
# Deliberately omit worker_ready / protocol_version.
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
        send({"type": "frame_ready", "tab_id": cmd['tab_id'], "frame": cmd['frame'], "slot_id": cmd['slot_id']})
"#,
    );
    write_script(
        &bin,
        "ffmpeg",
        "#!/bin/sh\nfor last; do :; done\ncat >/dev/null\nprintf x > \"$last\"\nexit 0\n",
    );
    let _guard = install_fake_path(&bin);
    let ctx = RuntimeContext {
        policy: loopback_policy(),
        cef_dir: Some(cef_dir),
    };
    let job = render_job(root.path().join("out.mp4"), 1, 1);
    let res = run_render_job(&ctx, &job, CancellationHandle::new(), None);
    assert!(
        res.is_err(),
        "render accepted a worker without WorkerReady: {res:?}"
    );
}

/// S-10 confirmed gap: a preview worker that writes all expected `PreviewWritten`/`Completed`
/// lines but keeps the progress pipe open blocks `run_preview_job` in `read_messages`/`read_line`
/// indefinitely; no wait/read timeout exists. The test detects the hang, then kills the worker so
/// the process can exit deterministically.
#[test]
#[ignore = "known gap S-10: preview blocks on open progress pipe after Completed"]
fn known_gap_s10_preview_blocks_on_open_progress_pipe() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let output = root.path().join("frame_0.png");
    let pid_file = root.path().join("worker.pid");
    let written = serde_json::to_string(&WorkerMessage::PreviewWritten {
        tab_id: 0,
        frame: 0,
        path: output.clone(),
    })
    .unwrap();
    let completed = serde_json::to_string(&WorkerMessage::Completed {
        total_frames: 1,
        elapsed_ms: 1,
    })
    .unwrap();
    write_script(
        &bin,
        "cef-rs-worker",
        &format!(
            "#!/bin/sh\necho $$ > {}\nprintf '%s\\n' {} >&3\nprintf '%s\\n' {} >&3\nexec sleep 30\n",
            sh_quote(&pid_file.to_string_lossy()),
            sh_quote(&written),
            sh_quote(&completed)
        ),
    );
    let _guard = install_fake_path(&bin);
    let ctx = RuntimeContext {
        policy: loopback_policy(),
        cef_dir: Some(cef_dir),
    };
    let job = preview_job(output, vec![0]);
    let (tx, rx) = mpsc::channel();
    let ctx_thread = ctx.clone();
    let job_thread = job.clone();
    let handle = std::thread::spawn(move || {
        let res = run_preview_job(&ctx_thread, &job_thread, CancellationHandle::new());
        let _ = tx.send(res);
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    while !pid_file.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let finished = rx.recv_timeout(Duration::from_millis(400)).is_ok();
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Clean up so the ignored reproducer can exit even when run manually.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = handle.join();
    assert!(
        finished,
        "run_preview_job did not finish after Completed while the progress pipe stayed open"
    );
}

/// S-13 confirmed edge gap: `plan_child_fd_ops_multi` protects/stages sources colliding with
/// STDOUT or mapping targets, but not a source equal to STDERR_FILENO. If a pipe source is fd 2,
/// phase 3 `dup2(2, 1)` redirects stdout to the IPC pipe source instead of stderr.
#[test]
#[ignore = "known counterexample S-13: source fd 2 not staged; stdout redirected to IPC source"]
fn known_counterexample_s13_fd2_source_not_staged() {
    // mappings: progress write source is fd 2 (stderr number reused after parent closed stderr).
    // close_fds: fd 7 is some parent fd that must be closed.
    let mappings = [(libc::STDERR_FILENO, PROGRESS_TARGET_FD)];
    let close_fds = [7i32];
    let ops = plan_child_fd_ops_multi(&mappings, &close_fds);

    // Minimal POSIX fd-table simulation.
    let mut table: HashMap<i32, (&'static str, bool)> = HashMap::new();
    table.insert(1, ("stdout", false));
    table.insert(2, ("progress_write", false));
    table.insert(3, ("other", true));
    table.insert(7, ("parent_extra", true));
    let mut temps = [-1i32; 8];
    for op in ops {
        match op {
            MultiFdOp::StageToTemp { slot, from, min_fd } => {
                let value = table[&from];
                let mut free = min_fd;
                while table.contains_key(&free) {
                    free += 1;
                }
                table.insert(free, value);
                temps[slot] = free;
            }
            MultiFdOp::Dup2 { from, to } => {
                let value = table[&from];
                table.insert(to, value);
            }
            MultiFdOp::Dup2FromTemp { slot, to } => {
                let value = table[&temps[slot]];
                table.insert(to, value);
            }
            MultiFdOp::ClearCloexec(fd) => {
                table.get_mut(&fd).unwrap().1 = false;
            }
            MultiFdOp::CloseTemp(slot) => {
                table.remove(&temps[slot]);
                temps[slot] = -1;
            }
            MultiFdOp::Close(fd) => {
                table.remove(&fd);
            }
        }
    }
    // Desired invariant: stdout must never point at the worker IPC progress pipe source.
    assert_ne!(
        table.get(&1).map(|v| v.0),
        Some("progress_write"),
        "stdout was redirected into the progress IPC pipe because fd 2 was not staged"
    );
    // Desired invariant: the progress_write alias should exist only at target fd 3.
    let count = table
        .values()
        .filter(|(name, _)| *name == "progress_write")
        .count();
    assert_eq!(
        count, 1,
        "progress_write source leaked to another fd: {table:?}"
    );
}
