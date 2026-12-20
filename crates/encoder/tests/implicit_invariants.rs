#![cfg(target_os = "linux")]
//! Implicit invariant tests for `cef-rs-encoder` (audit I-29..I-32).
//!
//! Passing tests assert temp-path geometry, failure cleanup, audio mux argument construction,
//! and PNG sink ordering/overflow invariants. Confirmed suspected counterexamples S-08, S-12,
//! and S-14 are kept as `#[ignore]` deterministic reproducers and documented in
//! `docs/invariant-proofs.md`.

use cef_rs_core::{EncodingConfig, ErrorCode, FrameSink};
use cef_rs_encoder::{temp_output_path_for, FfmpegPipe, FfmpegPipeConfig, PngSink};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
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

fn wait_until<F: Fn() -> bool>(timeout: Duration, condition: F, label: &str) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for {label}");
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xE0_0000_0001),
        .. ProptestConfig::default()
    })]

    /// I-29: temp output is always a hidden same-directory sibling `.{name}.tmp.mp4`, never
    /// equal to the output path, and safely falls back for paths without a file name.
    #[test]
    fn prop_i29_temp_output_is_hidden_same_directory_sibling(
        dir in prop_oneof![Just(""), Just("renders"), Just("a/b"), Just(".hidden")],
        stem in "[A-Za-z0-9_.-]{1,24}",
    ) {
        let output = if dir.is_empty() {
            PathBuf::from(format!("{stem}.mp4"))
        } else {
            PathBuf::from(dir).join(format!("{stem}.mp4"))
        };
        let tmp = temp_output_path_for(&output);
        prop_assert_ne!(&tmp, &output);
        let name = tmp.file_name().unwrap().to_string_lossy().into_owned();
        let expected_name = format!(".{stem}.mp4.tmp.mp4");
        prop_assert_eq!(&name, &expected_name);
        prop_assert!(name.starts_with('.'));
        if dir.is_empty() {
            prop_assert_eq!(&tmp, &PathBuf::from(format!(".{stem}.mp4.tmp.mp4")));
        } else {
            prop_assert_eq!(tmp.parent(), output.parent());
        }
    }

    /// I-32: PngSink writes planned targets in exact order, rejects frames beyond the plan with
    /// `InternalError`/`failed_frame`, and `abort` removes every written target.
    #[test]
    fn prop_i32_png_sink_order_extra_frame_error_and_abort(
        width in 2u32..=6,
        height in 2u32..=6,
        target_count in 0usize..=3,
        write_count in 0usize..=3,
    ) {
        let root = tempdir().unwrap();
        let targets: Vec<PathBuf> = (0..target_count)
            .map(|i| root.path().join(format!("p{i}.png")))
            .collect();
        let mut sink = Box::new(PngSink::new(targets.clone()));
        let frame_bytes = (width as usize) * (height as usize) * 4;

        let written = write_count.min(target_count);
        for i in 0..written {
            let mut data = vec![0u8; frame_bytes];
            // Marker byte in the blue channel (source index 0) becomes red in RGBA.
            data[0] = (i as u8).wrapping_add(1);
            sink.write_frame(i as u32, &data, width, height).unwrap();
            prop_assert!(targets[i].exists(), "target {i} not published");
            for later in &targets[i + 1..] {
                prop_assert!(!later.exists());
            }
        }

        if write_count >= target_count {
            let extra = vec![0u8; frame_bytes];
            let err = sink
                .write_frame(target_count as u32, &extra, width, height)
                .unwrap_err();
            prop_assert_eq!(err.code, ErrorCode::InternalError);
            prop_assert_eq!(err.failed_frame, Some(target_count as u32));
        }

        // Abort must remove exactly the written targets, leaving no temp files.
        sink.abort();
        for target in &targets {
            prop_assert!(!target.exists(), "abort left {}", target.display());
        }
        for entry in fs::read_dir(root.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            prop_assert!(!name.ends_with(".tmp.png"), "temp png left behind: {name}");
        }
    }
}

/// I-29: a nonzero FFmpeg exit removes the temp output and never renames it into place.
#[test]
fn i29_ffmpeg_nonzero_exit_removes_temp_and_does_not_publish() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    write_script(
        &bin,
        "ffmpeg",
        "#!/bin/sh\nfor last; do :; done\nprintf 'partial' > \"$last\"\nexit 7\n",
    );
    let _guard = install_fake_path(&bin);
    let output = root.path().join("out.mp4");
    let tmp = temp_output_path_for(&output);
    let encoding = EncodingConfig::default();
    let pipe = FfmpegPipe::spawn(&FfmpegPipeConfig {
        width: 16,
        height: 16,
        fps: 30,
        encoding: &encoding,
        output_path: &output,
        audio_path: None,
        duration_sec: None,
        prefer_nvenc: false,
    })
    .unwrap();
    let err = pipe.finish_pipe().unwrap_err();
    assert_eq!(err.code, ErrorCode::EncoderFailed);
    assert!(!output.exists(), "nonzero exit published output");
    assert!(!tmp.exists(), "temp output left behind: {}", tmp.display());
}

/// I-30: direct sink writes validate geometry and byte length and report `failed_frame`.
#[test]
fn i30_ffmpeg_write_frame_rejects_geometry_and_size_mismatch() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    write_script(
        &bin,
        "ffmpeg",
        "#!/bin/sh\nfor last; do :; done\ncat >/dev/null\nprintf x > \"$last\"\nexit 0\n",
    );
    let _guard = install_fake_path(&bin);
    let output = root.path().join("out.mp4");
    let encoding = EncodingConfig::default();
    let mut pipe = FfmpegPipe::spawn(&FfmpegPipeConfig {
        width: 16,
        height: 16,
        fps: 30,
        encoding: &encoding,
        output_path: &output,
        audio_path: None,
        duration_sec: None,
        prefer_nvenc: false,
    })
    .unwrap();
    let good = vec![0u8; 16 * 16 * 4];
    let err = pipe.write_frame(3, &good, 18, 16).unwrap_err();
    assert_eq!(err.code, ErrorCode::EncoderFailed);
    assert_eq!(err.failed_frame, Some(3));
    assert!(err.message.contains("geometry mismatch"), "{}", err.message);

    let err = pipe
        .write_frame(4, &good[..good.len() - 4], 16, 16)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::EncoderFailed);
    assert_eq!(err.failed_frame, Some(4));

    // Sink is still usable for a valid frame after a rejected write.
    pipe.write_frame(0, &good, 16, 16).unwrap();
    pipe.finish_pipe().unwrap();
    assert!(output.exists());
}

fn contains_subsequence(haystack: &[&str], needle: &[&str]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// I-31: audio mux argument construction places `-t <clamped duration>` before the audio input,
/// maps video+audio, encodes AAC 192k, and uses `-an`/no audio input when audio is absent.
#[test]
fn i31_audio_mux_ffmpeg_arguments_are_constructed_correctly() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let log = root.path().join("ffmpeg-invocations.log");
    let log_str = log.to_string_lossy().into_owned();
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {}\necho '---' >> {}\nfor last; do :; done\ncat >/dev/null\nprintf 'mp4' > \"$last\"\nexit 0\n",
        sh_quote(&log_str),
        sh_quote(&log_str)
    );
    write_script(&bin, "ffmpeg", &script);
    let _guard = install_fake_path(&bin);
    let encoding = EncodingConfig::default();
    let audio = root.path().join("voice.wav");
    fs::write(&audio, b"RIFF").unwrap();

    let output_audio = root.path().join("with_audio.mp4");
    let pipe = FfmpegPipe::spawn(&FfmpegPipeConfig {
        width: 16,
        height: 16,
        fps: 30,
        encoding: &encoding,
        output_path: &output_audio,
        audio_path: Some(&audio),
        duration_sec: Some(2.5),
        prefer_nvenc: false,
    })
    .unwrap();
    pipe.finish_pipe().unwrap();

    let output_silent = root.path().join("silent.mp4");
    let pipe = FfmpegPipe::spawn(&FfmpegPipeConfig {
        width: 16,
        height: 16,
        fps: 30,
        encoding: &encoding,
        output_path: &output_silent,
        audio_path: None,
        duration_sec: None,
        prefer_nvenc: false,
    })
    .unwrap();
    pipe.finish_pipe().unwrap();

    let text = fs::read_to_string(&log).unwrap();
    let invocations: Vec<Vec<&str>> = text
        .split("---\n")
        .map(|chunk| chunk.lines().collect::<Vec<_>>())
        .filter(|lines| !lines.is_empty())
        .collect();
    assert_eq!(invocations.len(), 2, "log={text:?}");
    let audio_args = &invocations[0];
    let audio_str = audio.to_string_lossy().into_owned();
    let t_pos = audio_args
        .iter()
        .position(|&a| a == "-t")
        .expect("-t missing");
    assert_eq!(audio_args[t_pos + 1], "2.500000");
    let audio_input_pos = audio_args
        .iter()
        .position(|&a| a == audio_str.as_str())
        .expect("audio input missing");
    assert!(
        t_pos < audio_input_pos,
        "-t must precede audio input: {audio_args:?}"
    );
    assert!(contains_subsequence(
        audio_args,
        &["-map", "0:v:0", "-map", "1:a:0", "-c:a", "aac", "-b:a", "192k"]
    ));
    assert!(!audio_args.contains(&"-an"));

    let silent_args = &invocations[1];
    assert!(silent_args.contains(&"-an"));
    assert!(!silent_args.contains(&"-t"));
    assert!(!silent_args.contains(&"-map"));
    assert!(!silent_args.contains(&audio_str.as_str()));
    assert!(!silent_args
        .windows(2)
        .any(|w| w[0] == "-i" && w[1] != "pipe:0"));
}

/// S-08 confirmed counterexample: `temp_output_path_for` uses a deterministic shared name with
/// no pid/nonce, so two concurrent pipes for the same output path share one temp file. Aborting
/// the first deletes the second's temp, and the second finish fails to rename.
#[test]
#[ignore = "known counterexample S-08: deterministic temp path collides across concurrent pipelines"]
fn known_counterexample_s08_concurrent_same_output_temp_collision() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let marker_dir = root.path().join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let gate = root.path().join("gate");
    let script = format!(
        "#!/bin/sh\nfor last; do :; done\nprintf 'partial' > \"$last\"\ntouch {}/$$\nwhile [ ! -e {} ]; do sleep 0.02; done\nexit 0\n",
        sh_quote(&marker_dir.to_string_lossy()),
        sh_quote(&gate.to_string_lossy())
    );
    write_script(&bin, "ffmpeg", &script);
    let _guard = install_fake_path(&bin);
    let output = root.path().join("shared.mp4");
    let encoding = EncodingConfig::default();
    let cfg1 = FfmpegPipeConfig {
        width: 16,
        height: 16,
        fps: 30,
        encoding: &encoding,
        output_path: &output,
        audio_path: None,
        duration_sec: None,
        prefer_nvenc: false,
    };
    let pipe1 = FfmpegPipe::spawn(&cfg1).unwrap();
    let pipe2 = FfmpegPipe::spawn(&cfg1).unwrap();

    wait_until(
        Duration::from_secs(3),
        || {
            fs::read_dir(&marker_dir)
                .map(|mut it| it.next().is_some() && it.next().is_some())
                .unwrap_or(false)
        },
        "both fake ffmpeg markers",
    );
    // First pipeline aborts, removing the shared temp path.
    pipe1.abort_pipe();
    // Let the second fake ffmpeg exit successfully; its finish should still succeed if temp
    // paths were isolated, but the shared temp was deleted by abort.
    fs::write(&gate, b"go").unwrap();
    let res = pipe2.finish_pipe();
    assert!(
        res.is_ok() && output.exists(),
        "second pipeline failed after concurrent abort deleted shared temp: {res:?}"
    );
}

/// S-12 confirmed gap: `PngSink::finish` returns `Ok(())` without checking that every planned
/// target path was written.
#[test]
#[ignore = "known gap S-12: PngSink::finish succeeds with unwritten target paths"]
fn known_gap_s12_png_sink_finish_without_all_targets_succeeds() {
    let root = tempdir().unwrap();
    let targets = vec![
        root.path().join("p0.png"),
        root.path().join("p1.png"),
        root.path().join("p2.png"),
    ];
    let mut sink = Box::new(PngSink::new(targets));
    sink.write_frame(0, &[0u8; 2 * 2 * 4], 2, 2).unwrap();
    let result = sink.finish();
    assert!(
        result.is_err(),
        "finish must reject completion with 1 of 3 planned PNG targets written"
    );
}

/// S-14 confirmed gap: `FfmpegPipe` does not track expected frame count/sequence, so direct
/// callers can write duplicate/out-of-order frames and `finish_pipe` still reports success.
#[test]
#[ignore = "known gap S-14: FfmpegPipe does not validate frame sequence/count"]
fn known_gap_s14_ffmpeg_pipe_accepts_duplicate_or_out_of_order_frames() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    write_script(
        &bin,
        "ffmpeg",
        "#!/bin/sh\nfor last; do :; done\ncat >/dev/null\nprintf 'mp4' > \"$last\"\nexit 0\n",
    );
    let _guard = install_fake_path(&bin);
    let output = root.path().join("out.mp4");
    let encoding = EncodingConfig::default();
    let mut pipe = FfmpegPipe::spawn(&FfmpegPipeConfig {
        width: 16,
        height: 16,
        fps: 30,
        encoding: &encoding,
        output_path: &output,
        audio_path: None,
        duration_sec: None,
        prefer_nvenc: false,
    })
    .unwrap();
    let frame = vec![0u8; 16 * 16 * 4];
    // Duplicate and out-of-order frame indices are not rejected.
    pipe.write_bgra_frame(5, &frame).unwrap();
    pipe.write_bgra_frame(5, &frame).unwrap();
    pipe.write_bgra_frame(1, &frame).unwrap();
    let res = pipe.finish_pipe();
    assert!(
        res.is_err(),
        "FfmpegPipe must reject duplicate/out-of-order frame writes"
    );
}

/// S-14 confirmed gap: `finish_pipe` has no timeout waiting on the FFmpeg child; a hung child
/// blocks finalization indefinitely. The test detects the hang, kills the child for cleanup,
/// and then asserts the bounded-finish invariant (which fails).
#[test]
#[ignore = "known gap S-14: finish_pipe blocks forever waiting on a hung ffmpeg child"]
fn known_gap_s14_finish_pipe_has_no_child_wait_timeout() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    write_script(
        &bin,
        "ffmpeg",
        "#!/bin/sh\ntrap '' TERM\nwhile true; do sleep 1; done\n",
    );
    let _guard = install_fake_path(&bin);
    let output = root.path().join("out.mp4");
    let encoding = EncodingConfig::default();
    let pipe = FfmpegPipe::spawn(&FfmpegPipeConfig {
        width: 16,
        height: 16,
        fps: 30,
        encoding: &encoding,
        output_path: &output,
        audio_path: None,
        duration_sec: None,
        prefer_nvenc: false,
    })
    .unwrap();
    let pid = pipe.child_id();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(pipe.finish_pipe());
    });
    let finished = rx.recv_timeout(Duration::from_millis(300)).is_ok();
    // Cleanup: kill the hung process group/process so the thread can finish.
    let _ = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("kill -KILL {pid}"))
        .status();
    let _ = handle.join();
    assert!(
        finished,
        "finish_pipe did not return within 300ms for a hung ffmpeg child"
    );
}
