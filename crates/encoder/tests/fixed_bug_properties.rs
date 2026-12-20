#![cfg(target_os = "linux")]
//! Property tests for fixed bugs F-01..F-13 (see `docs/audit-fixed-bugs-invariants.md`).
//!
//! Coverage owned by this crate:
//!   - F-09: `FfmpegPipe::finish_pipe` must fail with `EncoderFailed` when flushing buffered
//!     frames to a closed/failed FFmpeg stdin fails; the temporary output is removed and the final
//!     output is never renamed into place. Uses a fake `ffmpeg` executable in a temporary PATH
//!     that publishes a partial temp file and exits 0, which would previously have been renamed
//!     as success when the flush error was discarded.
//!   - F-07 (sink side): a failing `PngSink::write_frame` returns `EncoderFailed` with
//!     `failed_frame`, never publishes the target path or leaves a temp file behind, and `abort()`
//!     removes previously written preview files. The worker `FrameStepper` async completion path
//!     lives in `crates/cef-worker`, outside this worker's allowed edit/test paths.
//!
//! Proptest runs with a fixed seed and failure-persistence disabled.

use cef_rs_core::{EncodingConfig, ErrorCode, FrameSink};
use cef_rs_encoder::{temp_output_path_for, FfmpegPipe, FfmpegPipeConfig, PngSink};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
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

fn write_script(dir: &Path, name: &str, body: &str) {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn wait_for_zombie(pid: u32, marker: &Path) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if marker.exists() {
            if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
                if let Some(close) = stat.rfind(')') {
                    let state = stat[close + 1..].trim_start().chars().next();
                    if state == Some('Z') {
                        return;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("fake ffmpeg pid {pid} did not become a zombie before timeout");
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 6,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xF0_0000_0005),
        .. ProptestConfig::default()
    })]

    /// F-09: flush failure after the fake ffmpeg exits early must remove temp and never rename.
    #[test]
    fn prop_f09_ffmpeg_flush_error_fails_without_renaming(
        output_stem in "[A-Za-z0-9_-]{1,20}",
        frame_count in 1usize..=4,
        dim_idx in 0usize..3,
    ) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let marker = root.path().join("marker");
        let pid_file = root.path().join("ffmpeg.pid");
        let script = format!(
            "#!/bin/sh\necho $$ > {}\nfor last; do :; done\nprintf 'partial-mp4' > \"$last\"\n: > {}\nexit 0\n",
            sh_quote(&pid_file.to_string_lossy()),
            sh_quote(&marker.to_string_lossy())
        );
        write_script(&bin, "ffmpeg", &script);
        let _guard = install_fake_path(&bin);

        let output = root.path().join(format!("{output_stem}.mp4"));
        let tmp = temp_output_path_for(&output);
        let dims = [(16u32, 16u32), (18, 16), (20, 18)];
        let (width, height) = dims[dim_idx];
        let encoding = EncodingConfig::default();
        let mut pipe = FfmpegPipe::spawn(&FfmpegPipeConfig {
            width,
            height,
            fps: 30,
            encoding: &encoding,
            output_path: &output,
            audio_path: None,
            duration_sec: None,
            prefer_nvenc: false,
        })
        .unwrap();
        let pid = pipe.child_id();
        let pid_text = {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Ok(text) = fs::read_to_string(&pid_file) {
                    if !text.trim().is_empty() {
                        break text;
                    }
                }
                prop_assert!(Instant::now() < deadline, "fake ffmpeg never wrote pid file");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // The pid file is written by the shell process; the Child id must match it.
        prop_assert_eq!(pid_text.trim().parse::<u32>().unwrap(), pid);
        wait_for_zombie(pid, &marker);

        // Frames are smaller than the BufWriter capacity, so write_bgra_frame only fills the
        // in-memory buffer; the failure is observed in finish_pipe's flush.
        let frame = vec![0u8; (width as usize) * (height as usize) * 4];
        for frame_index in 0..frame_count {
            pipe.write_bgra_frame(frame_index as u32, &frame).unwrap();
        }
        let err = pipe.finish_pipe().unwrap_err();
        prop_assert_eq!(err.code, ErrorCode::EncoderFailed);
        prop_assert!(
            err.message.contains("Failed flushing buffered frames"),
            "expected flush error, message={}",
            err.message
        );
        prop_assert!(!output.exists(), "failed flush renamed output into place");
        prop_assert!(!tmp.exists(), "temporary output left behind: {}", tmp.display());
        let mut leftovers = Vec::new();
        for entry in fs::read_dir(root.path()).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') && name.ends_with(".tmp.mp4") {
                leftovers.push(name);
            }
        }
        prop_assert!(leftovers.is_empty(), "temp files left behind: {:?}", leftovers);
    }

    /// F-07 sink side: failure on frame k never publishes frame k's target or a temp file, and
    /// abort removes already-written frames.
    #[test]
    fn prop_f07_png_sink_failed_write_never_publishes_and_abort_cleans_up(
        width in 2u32..=6,
        height in 2u32..=6,
        fail_frame in 0usize..=1,
        extra_bytes in 1usize..=8,
        too_short in any::<bool>(),
    ) {
        let root = tempdir().unwrap();
        let targets = vec![root.path().join("p0.png"), root.path().join("p1.png")];
        let good_len = (width as usize) * (height as usize) * 4;
        let mut sink = Box::new(PngSink::new(targets.clone()));

        for (index, target) in targets.iter().enumerate().take(fail_frame) {
            let frame = vec![index as u8; good_len];
            sink.write_frame(index as u32, &frame, width, height).unwrap();
            prop_assert!(target.exists());
        }

        let bad_len = if too_short {
            good_len - extra_bytes
        } else {
            good_len + extra_bytes
        };
        let bad = vec![0u8; bad_len];
        let err = sink
            .write_frame(fail_frame as u32, &bad, width, height)
            .unwrap_err();
        prop_assert_eq!(err.code, ErrorCode::EncoderFailed);
        prop_assert_eq!(err.failed_frame, Some(fail_frame as u32));
        prop_assert!(
            !targets[fail_frame].exists(),
            "failed frame published its target: {}",
            targets[fail_frame].display()
        );
        for entry in fs::read_dir(root.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            prop_assert!(
                !name.ends_with(".tmp.png") && !name.starts_with(".p"),
                "temporary png left behind: {name}"
            );
        }

        // Failure creating the parent/temp file also returns EncoderFailed without publishing.
        let missing = root.path().join("missing_dir").join("never.png");
        let mut sink_missing = Box::new(PngSink::new(vec![missing.clone()]));
        let err_missing = sink_missing
            .write_frame(0, &vec![0u8; good_len], width, height)
            .unwrap_err();
        prop_assert_eq!(err_missing.code, ErrorCode::EncoderFailed);
        prop_assert!(!missing.exists());

        // Abort removes every frame written before the failure.
        sink.abort();
        for target in targets.iter().take(fail_frame) {
            prop_assert!(!target.exists(), "abort left written target: {}", target.display());
        }
    }
}
