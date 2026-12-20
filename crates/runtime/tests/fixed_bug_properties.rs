#![cfg(target_os = "linux")]
//! Property tests for fixed bugs F-01..F-13 (see `docs/audit-fixed-bugs-invariants.md`).
//!
//! Coverage owned by this crate:
//!   - F-02 (runtime gate): legacy/mismatched `WorkerReady` fails fast during parsing (preview)
//!     and is rejected by the render orchestrator with `InternalError` plus clean teardown.
//!   - F-03: malformed/truncated/unknown/legacy NDJSON progress lines produce structured
//!     `InternalError` with accurate line number, bounded payload preview, and stop the reader.
//!   - F-05: a preview `read_messages` error immediately terminates/reaps the worker and returns
//!     the original error quickly (a sleeping worker does not block cleanup).
//!   - F-06: preview success requires exactly the validated number of worker-confirmed writes;
//!     zero/short/extra writes fail with `InternalError`; returned `output_paths` are exactly the
//!     worker-confirmed list in order (never a synthesized fallback).
//!   - F-08 (orchestrator side): invalid/stale/mismatched/duplicate `FrameReady` claims are
//!     rejected with protocol-violation `InternalError` and teardown. The private `InFlightSlots`
//!     model is exercised through `run_render_job` with a fake worker.
//!   - F-10 (doctor side): `run_doctor` reads a valid worker probe JSON version and rejects
//!     malformed/nonzero/missing-key probe output. The worker-side compiled CEF constant output
//!     lives in `crates/cef-worker`, outside this worker's allowed edit/test paths.
//!
//! F-04 (`spawn_cmd_reader`), F-07 (`FrameStepper` async `PreviewWritten`), F-12 and F-13
//! (`cef-worker` compile/clippy gates) target `crates/cef-worker`, which is outside the allowed
//! test-file list for this task; F-07's observable completion accounting is covered by F-06 here
//! and by PNG write/abort tests in `cef-rs-encoder`.
//!
//! All process-based properties use fake `cef-rs-worker` scripts and lock process-wide PATH
//! mutation via `ENV_LOCK`. Proptest runs with a fixed seed and failure-persistence disabled.

use cef_rs_core::{
    EncodingConfig, ErrorCode, PreviewJob, RenderBackend, RenderJob, SecurityPolicy, WorkerCommand,
    WorkerMessage, WORKER_PROTOCOL_VERSION,
};
use cef_rs_runtime::doctor::locate_worker_binary;
use cef_rs_runtime::{
    run_doctor, run_preview_job, run_render_job, spawn_worker, CancellationHandle, RuntimeContext,
    WorkerSpawnSpec,
};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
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

fn install_fake_path(bin_dir: &Path) -> PathGuard {
    let old = std::env::var_os("PATH");
    let new_path = match &old {
        Some(old) => {
            let mut paths = vec![bin_dir.to_path_buf()];
            paths.extend(std::env::split_paths(old));
            std::env::join_paths(paths).unwrap()
        }
        None => OsString::from(bin_dir.as_os_str()),
    };
    std::env::set_var("PATH", new_path);
    PathGuard { old }
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn preview_job(dir: &Path, frames: Vec<u32>) -> PreviewJob {
    PreviewJob {
        url: "http://127.0.0.1:3000/scene".into(),
        frames,
        width: 16,
        height: 16,
        fps: 30,
        total_frames: None,
        backend: RenderBackend::CpuSwiftShader,
        output_path: dir.join("frame_{frame}.png"),
        frame_timeout_ms: 5_000,
        overwrite: true,
        no_bridge: true,
    }
}

fn render_job(dir: &Path, total_frames: u32) -> RenderJob {
    RenderJob {
        url: "http://127.0.0.1:3000/scene".into(),
        width: 16,
        height: 16,
        fps: 30,
        total_frames,
        backend: RenderBackend::CpuSwiftShader,
        output_path: dir.join("out.mp4"),
        audio_path: None,
        workers: 1,
        encoding: EncodingConfig::default(),
        frame_timeout_ms: 5_000,
        overwrite: true,
    }
}

fn preview_ctx(cef_dir: PathBuf) -> RuntimeContext {
    RuntimeContext {
        policy: SecurityPolicy {
            allow_origins: vec!["http://127.0.0.1:3000".into()],
            ..SecurityPolicy::default()
        },
        cef_dir: Some(cef_dir),
    }
}

fn python_render_worker(mutation: u32) -> String {
    const TEMPLATE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
def arg(name, default):
    if name in sys.argv:
        return sys.argv[sys.argv.index(name) + 1]
    return default
progress_fd = int(arg('--progress-fd', '3'))
cmd_fd = int(arg('--cmd-fd', '4'))
tabs = int(arg('--tabs', '1'))
def send(obj):
    os.write(progress_fd, (json.dumps(obj, separators=(',', ':')) + '\n').encode())
send({"type": "worker_ready", "tabs": tabs, "protocol_version": 1})
for t in range(tabs):
    send({"type": "tab_ready", "tab_id": t})
line = b''
while not line.endswith(b'\n'):
    chunk = os.read(cmd_fd, 1)
    if not chunk:
        sys.exit(0)
    line += chunk
cmd = json.loads(line)
tab, frame, slot = cmd['tab_id'], cmd['frame'], cmd['slot_id']
mutation = __MUTATION__
if mutation == 0:
    send({"type": "frame_ready", "tab_id": tab, "frame": frame, "slot_id": slot + 1000})
elif mutation == 1:
    send({"type": "frame_ready", "tab_id": tab + 1, "frame": frame, "slot_id": slot})
elif mutation == 2:
    send({"type": "frame_ready", "tab_id": tab, "frame": frame + 1, "slot_id": slot})
else:
    send({"type": "frame_ready", "tab_id": tab, "frame": frame, "slot_id": slot})
    send({"type": "frame_ready", "tab_id": tab, "frame": frame, "slot_id": slot})
time.sleep(5)
"#;
    TEMPLATE.replace("__MUTATION__", &mutation.to_string())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 8,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xF0_0000_0002),
        .. ProptestConfig::default()
    })]

    /// F-02 (preview parse side): a legacy `WorkerReady` without `protocol_version` fails fast
    /// with the exact line number (blank lines are skipped but still counted).
    #[test]
    fn prop_f02_legacy_worker_ready_fails_fast_with_line_number(
        blank_lines in 0usize..4,
        tabs in 0usize..100,
    ) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let mut script = String::from("#!/bin/sh\n");
        for _ in 0..blank_lines {
            script.push_str("printf '\\n' >&3\n");
        }
        let legacy = format!(r#"{{"type":"worker_ready","tabs":{tabs}}}"#);
        script.push_str(&format!(
            "printf '%s\\n' {} >&3\n",
            sh_quote(&legacy)
        ));
        let worker = write_script(&bin, "cef-rs-worker", &script);
        let cef_dir = make_cef_dir(root.path());
        let _guard = install_fake_path(&bin);
        let located = locate_worker_binary();
        prop_assert_eq!(located.as_deref(), Some(worker.as_path()));

        let ctx = preview_ctx(cef_dir);
        let job = preview_job(root.path(), vec![0]);
        let err = run_preview_job(&ctx, &job, CancellationHandle::new()).unwrap_err();
        prop_assert_eq!(err.code, ErrorCode::InternalError);
        let expected_line = blank_lines + 1;
        prop_assert!(
            err.message.contains(&format!("line {expected_line}")),
            "message={}",
            err.message
        );
        prop_assert!(err.message.contains("worker_ready"), "message={}", err.message);
    }

    /// F-02/F-05 (render gate): render orchestrator rejects a mismatched protocol version with
    /// `InternalError` and tears down worker/FFmpeg without publishing output.
    #[test]
    fn prop_f02_render_rejects_protocol_version_mismatch(
        version in prop_oneof![Just(0u32), Just(2u32), Just(3u32), Just(u32::MAX)],
        tabs in 1usize..=4,
    ) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let ready = format!(
            r#"{{"type":"worker_ready","tabs":{tabs},"protocol_version":{version}}}"#
        );
        let script = format!("#!/bin/sh\nprintf '%s\\n' {} >&3\n", sh_quote(&ready));
        let worker = write_script(&bin, "cef-rs-worker", &script);
        let cef_dir = make_cef_dir(root.path());
        let _guard = install_fake_path(&bin);
        let located = locate_worker_binary();
        prop_assert_eq!(located.as_deref(), Some(worker.as_path()));

        let ctx = preview_ctx(cef_dir);
        let job = render_job(root.path(), 1);
        let started = Instant::now();
        let err = run_render_job(&ctx, &job, CancellationHandle::new(), None).unwrap_err();
        prop_assert_eq!(err.code, ErrorCode::InternalError);
        prop_assert!(
            err.message.contains("protocol version mismatch")
                && err.message.contains(&format!("v{version}"))
                && err
                    .message
                    .contains(&format!("requires v{WORKER_PROTOCOL_VERSION}")),
            "message={}",
            err.message
        );
        prop_assert!(started.elapsed() < Duration::from_secs(5));
        prop_assert!(!job.output_path.exists());
        let tmp = cef_rs_encoder::temp_output_path_for(&job.output_path);
        prop_assert!(!tmp.exists(), "temporary output left behind: {}", tmp.display());
    }

    /// F-05: a preview IPC read error terminates/reaps a sleeping worker promptly and returns the
    /// original structured error (no wait on the live worker).
    #[test]
    fn prop_f05_preview_read_error_terminates_and_reaps_worker(
        bad_kind in 0usize..3,
        attempt in any::<u8>(),
    ) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let pid_file = root.path().join(format!("worker-{attempt}.pid"));
        let bad_line = match bad_kind {
            0 => "not-json".to_string(),
            1 => {
                let full = serde_json::to_string(&WorkerMessage::FrameReady {
                    tab_id: 0,
                    frame: 0,
                    slot_id: 0,
                })
                .unwrap();
                full[..full.len() / 2].to_string()
            }
            _ => r#"{"type":"worker_ready","tabs":1}"#.to_string(),
        };
        let script = format!(
            "#!/bin/sh\necho $$ > {}\nprintf '%s\\n' {} >&3\nexec sleep 30\n",
            sh_quote(&pid_file.to_string_lossy()),
            sh_quote(&bad_line)
        );
        let worker = write_script(&bin, "cef-rs-worker", &script);
        let cef_dir = make_cef_dir(root.path());
        let _guard = install_fake_path(&bin);
        let located = locate_worker_binary();
        prop_assert_eq!(located.as_deref(), Some(worker.as_path()));

        let ctx = preview_ctx(cef_dir);
        let job = preview_job(root.path(), vec![0]);
        let started = Instant::now();
        let err = run_preview_job(&ctx, &job, CancellationHandle::new()).unwrap_err();
        let elapsed = started.elapsed();
        prop_assert_eq!(err.code, ErrorCode::InternalError);
        prop_assert!(err.message.contains("line 1"), "message={}", err.message);
        prop_assert!(
            elapsed < Duration::from_secs(2),
            "read error cleanup waited on sleeping worker: {:?}",
            elapsed
        );

        let pid_text = fs::read_to_string(&pid_file).unwrap();
        let pid: i32 = pid_text.trim().parse().unwrap();
        let alive = unsafe { libc::kill(pid, 0) };
        if alive != -1 {
            prop_assert!(false, "worker pid {pid} still alive after read error");
        }
        let errno = std::io::Error::last_os_error().raw_os_error();
        prop_assert_eq!(errno, Some(libc::ESRCH));
    }

    /// F-06: preview succeeds iff worker confirms exactly N `PreviewWritten` events; returned
    /// `output_paths` are the exact worker-confirmed list (order preserved, no fallback).
    #[test]
    fn prop_f06_preview_requires_exact_confirmed_write_count(
        frame_count in 1usize..=4,
        written_count in 0usize..=6,
        base_frame in 0u32..10_000,
        reverse_paths in any::<bool>(),
    ) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cef_dir = make_cef_dir(root.path());

        let frames: Vec<u32> = (0..frame_count)
            .map(|i| base_frame + i as u32)
            .collect();
        let validated_paths: Vec<PathBuf> = frames
            .iter()
            .map(|f| root.path().join(format!("frame_{f:06}.png")))
            .collect();
        let mut confirmed_paths: Vec<PathBuf> = validated_paths
            .iter()
            .take(written_count)
            .cloned()
            .collect();
        for extra in validated_paths.len()..written_count {
            confirmed_paths.push(root.path().join(format!("frame_extra_{extra:06}.png")));
        }
        if reverse_paths {
            confirmed_paths.reverse();
        }

        let mut script = String::from("#!/bin/sh\n");
        for (idx, path) in confirmed_paths.iter().enumerate() {
            let frame = frames.get(idx).copied().unwrap_or(idx as u32);
            let msg = WorkerMessage::PreviewWritten {
                tab_id: 0,
                frame,
                path: path.clone(),
            };
            let wire = serde_json::to_string(&msg).unwrap();
            script.push_str(&format!("printf '%s\\n' {} >&3\n", sh_quote(&wire)));
        }
        let completed = serde_json::to_string(&WorkerMessage::Completed {
            total_frames: frame_count as u32,
            elapsed_ms: 12,
        })
        .unwrap();
        script.push_str(&format!("printf '%s\\n' {} >&3\n", sh_quote(&completed)));

        let worker = write_script(&bin, "cef-rs-worker", &script);
        let _guard = install_fake_path(&bin);
        let located = locate_worker_binary();
        prop_assert_eq!(located.as_deref(), Some(worker.as_path()));

        let ctx = preview_ctx(cef_dir);
        let job = preview_job(root.path(), frames.clone());
        let result = run_preview_job(&ctx, &job, CancellationHandle::new());
        if written_count == frame_count {
            let res = result.expect("exact write count must succeed");
            prop_assert_eq!(res.frames, frames);
            prop_assert_eq!(res.output_paths, confirmed_paths);
        } else {
            let err = result.expect_err("mismatched write count must fail");
            prop_assert_eq!(err.code, ErrorCode::InternalError);
            prop_assert!(
                err.message.contains(&format!(
                    "Worker confirmed {written_count} preview writes for {frame_count} requested frames"
                )),
                "message={}",
                err.message
            );
        }
    }

    /// F-08: `run_render_job` rejects stale/out-of-range-slot, wrong-tab, wrong-frame, and
    /// duplicate `FrameReady` claims with protocol-violation `InternalError` and cleans up.
    #[test]
    fn prop_f08_render_rejects_invalid_frame_ready_claims(mutation in 0usize..4) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let script = python_render_worker(mutation as u32);
        let worker = write_script(&bin, "cef-rs-worker", &script);
        let cef_dir = make_cef_dir(root.path());
        let _guard = install_fake_path(&bin);
        let located = locate_worker_binary();
        prop_assert_eq!(located.as_deref(), Some(worker.as_path()));

        let ctx = preview_ctx(cef_dir);
        // total_frames=2 avoids a race where frame 0's EncodeWritten could complete the job
        // before the duplicate FrameReady event is processed.
        let job = render_job(root.path(), 2);
        let started = Instant::now();
        let err = run_render_job(&ctx, &job, CancellationHandle::new(), None).unwrap_err();
        prop_assert_eq!(err.code, ErrorCode::InternalError);
        let expected_fragment = match mutation {
            0 => "not currently owned by the shared-memory pool",
            1 | 2 => "was assigned to tab",
            _ => "not in flight",
        };
        prop_assert!(
            err.message.contains(expected_fragment),
            "mutation={mutation} message={}",
            err.message
        );
        prop_assert!(started.elapsed() < Duration::from_secs(5));
        prop_assert!(!job.output_path.exists());
        let tmp = cef_rs_encoder::temp_output_path_for(&job.output_path);
        prop_assert!(!tmp.exists(), "temporary output left behind: {}", tmp.display());
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xF0_0000_0003),
        .. ProptestConfig::default()
    })]

    /// F-03: every valid line is delivered in order; the first malformed/truncated/unknown/legacy
    /// line yields `InternalError` naming the correct line number and a bounded payload preview.
    #[test]
    fn prop_f03_malformed_progress_lines_are_structured_errors(
        blank_lines in 0usize..3,
        valid_count in 0usize..3,
        bad_kind in 0usize..6,
        tab_base in 0usize..1_000,
        pad_len in 0usize..400,
    ) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cef_dir = make_cef_dir(root.path());
        let payload_path = root.path().join("progress.txt");

        let mut payload = String::new();
        let mut expected_tabs = Vec::new();
        for i in 0..blank_lines {
            payload.push_str(if i % 2 == 0 { "\n" } else { "   \n" });
        }
        for i in 0..valid_count {
            let tab_id = tab_base + i;
            expected_tabs.push(tab_id);
            let wire = serde_json::to_string(&WorkerMessage::TabReady { tab_id }).unwrap();
            payload.push_str(&wire);
            payload.push('\n');
        }
        let truncated_source = serde_json::to_string(&WorkerMessage::FrameReady {
            tab_id: 1,
            frame: 77,
            slot_id: 3,
        })
        .unwrap();
        let bad_line = match bad_kind {
            0 => "not-json".to_string(),
            1 => truncated_source[..truncated_source.len() / 2].to_string(),
            2 => r#"{"type":"worker_ready","tabs":2}"#.to_string(),
            3 => r#"{"type":"unknown_message","x":1}"#.to_string(),
            4 => r#"{"type":"tab_ready","tab_id":"oops"}"#.to_string(),
            _ => format!(
                "not-json {}TAIL_MARKER{}",
                "x".repeat(pad_len.max(200)),
                "y".repeat(40)
            ),
        };
        payload.push_str(&bad_line);
        payload.push('\n');
        fs::write(&payload_path, payload).unwrap();

        let worker = write_script(
            &bin,
            "cef-rs-worker",
            "#!/bin/sh\ncat \"$PROGRESS_PAYLOAD\" >&3\n",
        );
        let _guard = install_fake_path(&bin);
        let located = locate_worker_binary();
        prop_assert_eq!(located.as_deref(), Some(worker.as_path()));

        let spec = WorkerSpawnSpec {
            worker_binary: worker,
            cef_dir,
            args: Vec::new(),
            extra_env: vec![(
                "PROGRESS_PAYLOAD".into(),
                payload_path.to_string_lossy().into_owned(),
            )],
            enable_cmd_pipe: false,
            shm_fd: None,
            shm_name: None,
            slot_count: None,
        };
        let mut proc = spawn_worker(&spec).unwrap();
        let mut seen_tabs = Vec::new();
        let result = proc.read_messages(|msg| match msg {
            WorkerMessage::TabReady { tab_id } => seen_tabs.push(tab_id),
            other => panic!("unexpected worker message: {other:?}"),
        });
        let expected_line = (blank_lines + valid_count + 1) as u64;
        let err = result.expect_err("malformed line must produce an error");
        prop_assert_eq!(err.code, ErrorCode::InternalError);
        prop_assert!(
            err.message.contains(&format!("line {expected_line}")),
            "expected line {expected_line}, message={}",
            err.message
        );
        prop_assert_eq!(seen_tabs, expected_tabs);

        let trimmed = bad_line.trim();
        let preview: String = trimmed.chars().take(160).collect();
        prop_assert!(
            err.message.contains(&format!("payload: {preview}")),
            "preview missing/truncated wrong: message={} preview={}",
            err.message,
            preview
        );
        if bad_kind == 5 {
            prop_assert!(!err.message.contains("TAIL_MARKER"), "preview exceeded 160 chars: {}", err.message);
        }
    }

    /// F-03: truncating any valid progress message at every byte before the end yields a
    /// structured `InternalError` on line 1.
    #[test]
    fn prop_f03_truncated_worker_messages_are_rejected(
        kind in 0usize..4,
        tab_id in any::<usize>(),
        frame in any::<u32>(),
        slot_id in any::<usize>(),
        cut_raw in 0usize..1_000,
    ) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cef_dir = make_cef_dir(root.path());
        let payload_path = root.path().join("truncated.txt");

        let msg = match kind {
            0 => WorkerMessage::TabReady { tab_id },
            1 => WorkerMessage::FrameReady {
                tab_id,
                frame,
                slot_id,
            },
            2 => WorkerMessage::PreviewWritten {
                tab_id,
                frame,
                path: PathBuf::from(format!("/tmp/frame_{frame}.png")),
            },
            _ => WorkerMessage::Completed {
                total_frames: frame,
                elapsed_ms: frame as u64,
            },
        };
        let wire = serde_json::to_string(&msg).unwrap();
        let cut = 1 + (cut_raw % (wire.len() - 1));
        fs::write(&payload_path, format!("{}\n", &wire[..cut])).unwrap();

        let worker = write_script(
            &bin,
            "cef-rs-worker",
            "#!/bin/sh\ncat \"$PROGRESS_PAYLOAD\" >&3\n",
        );
        let _guard = install_fake_path(&bin);
        let spec = WorkerSpawnSpec {
            worker_binary: worker,
            cef_dir,
            args: Vec::new(),
            extra_env: vec![(
                "PROGRESS_PAYLOAD".into(),
                payload_path.to_string_lossy().into_owned(),
            )],
            enable_cmd_pipe: false,
            shm_fd: None,
            shm_name: None,
            slot_count: None,
        };
        let mut proc = spawn_worker(&spec).unwrap();
        let result = proc.read_messages(|_msg| panic!("truncated payload must not parse"));
        let err = result.expect_err("truncated JSON must fail");
        prop_assert_eq!(err.code, ErrorCode::InternalError);
        prop_assert!(err.message.contains("line 1"), "message={}", err.message);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 8,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xF0_0000_0009),
        .. ProptestConfig::default()
    })]

    /// F-04 (parent/command-pipe side): each `send_command` emits exactly one NDJSON line and
    /// closing the pipe ends the worker; sending after close returns `InternalError`.
    #[test]
    fn prop_f04_send_command_writes_one_ndjson_line_per_command(
        tab_id in any::<usize>(),
        frame in any::<u32>(),
        slot_id in any::<usize>(),
    ) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cef_dir = make_cef_dir(root.path());
        let commands_out = root.path().join("commands.ndjson");
        let worker = write_script(
            &bin,
            "cef-rs-worker",
            "#!/bin/sh\ncat <&4 > \"$CMD_OUT\"\n",
        );
        let _guard = install_fake_path(&bin);
        let spec = WorkerSpawnSpec {
            worker_binary: worker,
            cef_dir,
            args: Vec::new(),
            extra_env: vec![(
                "CMD_OUT".into(),
                commands_out.to_string_lossy().into_owned(),
            )],
            enable_cmd_pipe: true,
            shm_fd: None,
            shm_name: None,
            slot_count: None,
        };
        let mut proc = spawn_worker(&spec).unwrap();
        let assign = WorkerCommand::AssignFrame {
            tab_id,
            frame,
            slot_id,
        };
        let shutdown = WorkerCommand::Shutdown;
        proc.send_command(&assign).unwrap();
        proc.send_command(&shutdown).unwrap();
        proc.close_cmd_pipe();
        let status = proc.wait().unwrap();
        prop_assert!(status.success());

        let text = fs::read_to_string(&commands_out).unwrap();
        prop_assert!(text.ends_with('\n'), "command stream not newline terminated: {text:?}");
        let lines: Vec<&str> = text.lines().collect();
        prop_assert_eq!(lines.len(), 2);
        let expected = format!(
            "{}\n{}\n",
            serde_json::to_string(&assign).unwrap(),
            serde_json::to_string(&shutdown).unwrap()
        );
        prop_assert_eq!(text.as_str(), expected.as_str());
        prop_assert_eq!(
            serde_json::from_str::<WorkerCommand>(lines[0]).unwrap(),
            assign.clone()
        );
        prop_assert_eq!(
            serde_json::from_str::<WorkerCommand>(lines[1]).unwrap(),
            shutdown.clone()
        );

        let closed_err = proc.send_command(&assign).unwrap_err();
        prop_assert_eq!(closed_err.code, ErrorCode::InternalError);
        prop_assert!(closed_err.message.contains("not open"), "message={}", closed_err.message);
    }
}

/// F-03 residual gap counterexample (isolated): invalid UTF-8 bytes trigger `read_line`'s
/// `InvalidData` error, which `read_messages` maps to `InternalError` WITHOUT the line number or
/// ≤160-char payload preview required by the F-03 invariant for nonblank lines. Kept ignored and
/// reported explicitly rather than weakening the assertion.
#[test]
#[ignore = "known residual gap: invalid UTF-8 read_line error lacks line number/preview"]
fn known_gap_f03_invalid_utf8_line_reports_line_number_and_preview() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    let payload_path = root.path().join("invalid-utf8.bin");
    fs::write(&payload_path, b"valid?\xff\xfe\n").unwrap();
    let worker = write_script(
        &bin,
        "cef-rs-worker",
        "#!/bin/sh\ncat \"$PROGRESS_PAYLOAD\" >&3\n",
    );
    let _guard = install_fake_path(&bin);
    let spec = WorkerSpawnSpec {
        worker_binary: worker,
        cef_dir,
        args: Vec::new(),
        extra_env: vec![(
            "PROGRESS_PAYLOAD".into(),
            payload_path.to_string_lossy().into_owned(),
        )],
        enable_cmd_pipe: false,
        shm_fd: None,
        shm_name: None,
        slot_count: None,
    };
    let mut proc = spawn_worker(&spec).unwrap();
    let err = proc
        .read_messages(|_msg| panic!("invalid UTF-8 must not produce a message"))
        .expect_err("invalid UTF-8 must fail");
    assert_eq!(err.code, ErrorCode::InternalError);
    assert!(err.message.contains("line 1"), "message={}", err.message);
    assert!(err.message.contains("payload:"), "message={}", err.message);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 4,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xF0_0000_0004),
        .. ProptestConfig::default()
    })]

    /// F-10 (doctor side): a fake worker emitting valid probe JSON yields that `cef_version` in
    /// the doctor report with no error.
    #[test]
    fn prop_f10_doctor_reads_valid_probe_version(
        major in 0u32..200,
        minor in 0u32..200,
        patch in 0u32..200,
    ) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cef_dir = make_cef_dir(root.path());
        let version = format!("{major}.{minor}.{patch}");
        let probe_json = format!(r#"{{"cef_version":"{version}"}}"#);
        let script = format!(
            "#!/bin/sh\ncase \" $* \" in\n  *\" --mode probe \"*) printf '%s\\n' {}; exit 0;;\nesac\nexit 1\n",
            sh_quote(&probe_json)
        );
        let worker = write_script(&bin, "cef-rs-worker", &script);
        // Deterministic fake ldd (no missing libraries) and fake ffmpeg with libx264.
        write_script(&bin, "ldd", "#!/bin/sh\nexit 0\n");
        write_script(
            &bin,
            "ffmpeg",
            "#!/bin/sh\ncase \"$*\" in\n  *-encoders*) echo 'libx264'; exit 0;;\n  *-version*) echo 'ffmpeg fake 1.0'; exit 0;;\nesac\nexit 0\n",
        );
        let _guard = install_fake_path(&bin);

        let (report, err) = run_doctor(Some(&cef_dir));
        prop_assert!(err.is_none(), "doctor error: {:?}", err);
        prop_assert_eq!(report.cef_version.as_deref(), Some(version.as_str()));
        prop_assert_eq!(report.cef_worker_path.as_deref(), Some(worker.as_path()));
    }

    /// F-10 (doctor side): malformed, nonzero-exit, missing-key, or non-string probe output is
    /// rejected (`cef_version` = None and `CefNotFound`).
    #[test]
    fn prop_f10_doctor_rejects_malformed_probe_output(mode in 0usize..4) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cef_dir = make_cef_dir(root.path());
        let body = match mode {
            0 => "#!/bin/sh\nprintf '%s\\n' 'not-json'\nexit 0\n".to_string(),
            1 => "#!/bin/sh\nprintf '%s\\n' '{\"cef_version\":\"1.2.3\"}'\nexit 1\n".to_string(),
            2 => "#!/bin/sh\nprintf '%s\\n' '{}'\nexit 0\n".to_string(),
            _ => "#!/bin/sh\nprintf '%s\\n' '{\"cef_version\":123}'\nexit 0\n".to_string(),
        };
        write_script(&bin, "cef-rs-worker", &body);
        write_script(&bin, "ldd", "#!/bin/sh\nexit 0\n");
        write_script(
            &bin,
            "ffmpeg",
            "#!/bin/sh\ncase \"$*\" in\n  *-encoders*) echo 'libx264'; exit 0;;\n  *-version*) echo 'ffmpeg fake 1.0'; exit 0;;\nesac\nexit 0\n",
        );
        let _guard = install_fake_path(&bin);

        let (report, err) = run_doctor(Some(&cef_dir));
        prop_assert_eq!(report.cef_version, None);
        let err = err.expect("malformed probe must produce an error");
        prop_assert_eq!(err.code, ErrorCode::CefNotFound);
    }
}
