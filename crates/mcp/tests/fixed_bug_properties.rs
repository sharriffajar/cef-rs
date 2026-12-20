#![cfg(target_os = "linux")]
//! Property tests for fixed bugs F-01..F-13 (see `docs/audit-fixed-bugs-invariants.md`).
//!
//! Coverage owned by this crate:
//!   - F-11: `JobManager::start_render_job` progress updates only mutate status while `Running`;
//!     terminal snapshots are immutable, completion sets `completed_frames == total_frames` and
//!     `poll_after_ms == 0`, and `cancel_job` on a terminal job returns the terminal status
//!     unchanged. Tested through the public async `JobManager` API using a fake
//!     `cef-rs-worker` and fake `ffmpeg` so the render job completes deterministically.
//!
//! The single watch consumer coalescing detail and the internal `tracked.status.status == Running`
//! guard cannot be observed directly without production test hooks; this test asserts the
//! externally visible terminal-immutability contract and notes the limitation.
//!
//! Proptest runs with a fixed seed and failure-persistence disabled. Process-wide PATH mutation is
//! serialized with `ENV_LOCK`.

use cef_rs_core::{EncodingConfig, ErrorCode, RenderBackend, RenderJob, SecurityPolicy};
use cef_rs_mcp::JobManager;
use cef_rs_runtime::doctor::locate_worker_binary;
use cef_rs_runtime::RuntimeContext;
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

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

const FAKE_WORKER: &str = r#"#!/usr/bin/env python3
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
send({"type": "worker_ready", "tabs": tabs, "protocol_version": 1})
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
"#;

const FAKE_FFMPEG: &str = r#"#!/bin/sh
for last; do :; done
cat >/dev/null
printf 'fake-mp4' > "$last"
exit 0
"#;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 4,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xF0_0000_0006),
        .. ProptestConfig::default()
    })]

    /// F-11: terminal render status is immutable and fully populated; late/cancelled lookups do
    /// not alter it.
    #[test]
    fn prop_f11_render_job_terminal_status_is_immutable(total_frames in 1u32..=4) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cef_dir = root.path().join("cef");
        fs::create_dir_all(&cef_dir).unwrap();
        fs::write(cef_dir.join("libcef.so"), b"").unwrap();
        let worker = write_script(&bin, "cef-rs-worker", FAKE_WORKER);
        write_script(&bin, "ffmpeg", FAKE_FFMPEG);
        let _guard = install_fake_path(&bin);
        let located = locate_worker_binary();
        prop_assert_eq!(located.as_deref(), Some(worker.as_path()));

        let ctx = RuntimeContext {
            policy: SecurityPolicy {
                allow_origins: vec!["http://127.0.0.1:3000".into()],
                ..SecurityPolicy::default()
            },
            cef_dir: Some(cef_dir),
        };
        let job = RenderJob {
            url: "http://127.0.0.1:3000/scene".into(),
            width: 16,
            height: 16,
            fps: 30,
            total_frames,
            backend: RenderBackend::CpuSwiftShader,
            output_path: root.path().join("out.mp4"),
            audio_path: None,
            workers: 1,
            encoding: EncodingConfig::default(),
            frame_timeout_ms: 5_000,
            overwrite: true,
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (initial, terminal, snap1, snap2, cancelled, jobs, output_path) =
            rt.block_on(async move {
                let manager = JobManager::new(ctx, 1);
                let initial = manager.start_render_job(job).await.unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut terminal = manager.get_status(&initial.job_id).await.unwrap();
                while !terminal.status.is_terminal() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    terminal = manager.get_status(&initial.job_id).await.unwrap();
                }
                let snap1 = manager.get_status(&initial.job_id).await.unwrap();
                // Give any stray late progress/terminal tasks time to run and attempt updates.
                tokio::time::sleep(Duration::from_millis(80)).await;
                let snap2 = manager.get_status(&initial.job_id).await.unwrap();
                let cancelled = manager.cancel_job(&initial.job_id).await.unwrap();
                let jobs = manager.list_jobs().await;
                let output_path = terminal.output_path.clone();
                manager.shutdown_all().await;
                (initial, terminal, snap1, snap2, cancelled, jobs, output_path)
            });

        prop_assert_eq!(initial.status, cef_rs_core::JobState::Running);
        prop_assert_eq!(initial.completed_frames, 0);
        prop_assert_eq!(initial.total_frames, total_frames);
        prop_assert!(initial.poll_after_ms > 0);
        prop_assert_eq!(terminal.status, cef_rs_core::JobState::Completed);
        prop_assert_eq!(terminal.completed_frames, total_frames);
        prop_assert_eq!(terminal.total_frames, total_frames);
        prop_assert_eq!(terminal.poll_after_ms, 0);
        prop_assert_eq!(terminal.eta_sec, Some(0.0));
        prop_assert!(terminal.error.is_none());

        let snap1_json = serde_json::to_value(&snap1).unwrap();
        let snap2_json = serde_json::to_value(&snap2).unwrap();
        prop_assert_eq!(&snap1_json, &snap2_json, "terminal snapshot mutated after completion");
        prop_assert_eq!(
            &serde_json::to_value(&cancelled).unwrap(),
            &snap1_json,
            "cancel_job on terminal job must return terminal status unchanged"
        );
        prop_assert_eq!(jobs.len(), 1);
        prop_assert_eq!(
            &serde_json::to_value(&jobs[0]).unwrap(),
            &snap1_json
        );

        // Fake ffmpeg completed and renamed its output on the success path.
        prop_assert_eq!(
            fs::read_to_string(&output_path).unwrap(),
            "fake-mp4".to_string()
        );
    }

    /// F-11 negative/pre-flight side: invalid render jobs never create tracked status and do not
    /// consume capacity; unknown job errors keep their documented code.
    #[test]
    fn prop_f11_invalid_render_job_does_not_mutate_job_list(width in 0u32..100) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let ctx = RuntimeContext {
            policy: SecurityPolicy::default(),
            cef_dir: None,
        };
        let job = RenderJob {
            url: "http://127.0.0.1:3000/scene".into(),
            width,
            height: 16,
            fps: 30,
            total_frames: 1,
            backend: RenderBackend::CpuSwiftShader,
            output_path: root.path().join("out.mp4"),
            audio_path: None,
            workers: 1,
            encoding: EncodingConfig::default(),
            frame_timeout_ms: 5_000,
            overwrite: true,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (result, jobs, missing) = rt.block_on(async move {
            let manager = JobManager::new(ctx, 1);
            let result = manager.start_render_job(job).await.map(|s| s.status);
            let jobs = manager.list_jobs().await;
            let missing = manager.get_status("missing-job").await.unwrap_err();
            manager.shutdown_all().await;
            (result, jobs, missing)
        });
        // Default policy denies the loopback URL, so every generated job fails pre-flight and no
        // job status/capacity is retained.
        let err = result.expect_err("invalid/denied render job must fail pre-flight");
        prop_assert!(matches!(
            err.code,
            ErrorCode::InvalidArguments | ErrorCode::SecurityPolicyDenied
        ));
        prop_assert!(jobs.is_empty(), "invalid job was tracked: {:?}", jobs);
        prop_assert_eq!(missing.code, ErrorCode::JobNotFound);
    }
}
