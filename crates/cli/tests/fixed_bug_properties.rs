#![cfg(target_os = "linux")]
//! Property tests for fixed bugs F-01..F-13 (see `docs/audit-fixed-bugs-invariants.md`).
//!
//! Coverage owned by this crate:
//!   - F-01: CLI `render-frame --json` enforces HTTP(S) default-deny (loopback denied without
//!     `--allow-origin`) and unconditional metadata/link-local denial (denied even when its origin
//!     is explicitly allowlisted), returning exit code 13 with `SECURITY_POLICY_DENIED` JSON.
//!   - F-06: CLI `render-frame` success/error contract mirrors runtime preview accounting: success
//!     only when worker-confirmed writes equal requested frames; output paths are exactly the
//!     worker-confirmed list; zero/short/extra writes return `INTERNAL_ERROR`/exit 1.
//!   - F-10 (CLI/doctor boundary): `doctor --json` reports the worker probe `cef_version` in the
//!     structured success payload. The worker-side compiled CEF version constant lives in
//!     `crates/cef-worker`, outside this worker's allowed edit/test paths.
//!
//! The CLI binary is copied into a per-test temp directory so `locate_worker_binary` finds the
//! adjacent fake worker deterministically even if a real debug `cef-rs-worker` exists elsewhere.
//! Proptest runs with a fixed seed and failure-persistence disabled.

use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

const CLI_BIN: &str = env!("CARGO_BIN_EXE_cef-rs-renderer");

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

fn copy_cli(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let dest = dir.join("cef-rs-renderer");
    fs::copy(CLI_BIN, &dest).unwrap();
    let mut perms = fs::metadata(&dest).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&dest, perms).unwrap();
    dest
}

fn make_cef_dir(root: &Path) -> PathBuf {
    let cef_dir = root.join("cef");
    fs::create_dir_all(&cef_dir).unwrap();
    fs::write(cef_dir.join("libcef.so"), b"").unwrap();
    cef_dir
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn run_json(args: &[String]) -> (Option<i32>, Value) {
    let output = Command::new(CLI_BIN).args(args).output().unwrap();
    let code = output.status.code();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!(
            "invalid JSON stdout ({err}) for args={args:?}: stdout={stdout:?} stderr={:?}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (code, value)
}

fn render_frame_args(url: &str, frames_csv: &str, output: &Path) -> Vec<String> {
    vec![
        "render-frame".to_string(),
        "--url".to_string(),
        url.to_string(),
        "--frame".to_string(),
        frames_csv.to_string(),
        "--width".to_string(),
        "16".to_string(),
        "--height".to_string(),
        "16".to_string(),
        "--fps".to_string(),
        "30".to_string(),
        "--output".to_string(),
        output.to_string_lossy().into_owned(),
        "--overwrite".to_string(),
        "--json".to_string(),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 10,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xF0_0000_0007),
        .. ProptestConfig::default()
    })]

    /// F-01: CLI denies loopback HTTP(S) by default (exit 13, structured JSON error).
    #[test]
    fn prop_f01_cli_denies_loopback_without_allow_origin(port in 1u16..=65535) {
        let root = tempdir().unwrap();
        let output = root.path().join("frame.png");
        for url in [
            format!("http://127.0.0.1:{port}/scene"),
            format!("http://localhost:{port}/"),
            format!("http://[::1]:{port}/"),
        ] {
            let args = render_frame_args(&url, "0", &output);
            let (code, value) = run_json(&args);
            prop_assert_eq!(code, Some(13), "url={}", url);
            prop_assert_eq!(value["ok"].as_bool(), Some(false));
            prop_assert_eq!(value["error"]["code"].as_str(), Some("SECURITY_POLICY_DENIED"));
            prop_assert_eq!(value["error"]["exit_code"].as_u64(), Some(13));
        }
    }

    /// F-01: CLI denies metadata/link-local URLs even when `--allow-origin` explicitly lists them.
    #[test]
    fn prop_f01_cli_denies_metadata_even_when_allowlisted(
        c in 0u8..=255,
        d in 0u8..=255,
        kind in 0usize..3,
        use_https in any::<bool>(),
    ) {
        let root = tempdir().unwrap();
        let output = root.path().join("frame.png");
        let scheme = if use_https { "https" } else { "http" };
        let url = match kind {
            0 => format!("{scheme}://169.254.{c}.{d}/latest/meta-data/"),
            1 => format!("{scheme}://metadata.google.internal./computeMetadata/v1/"),
            _ => format!("{scheme}://metadata.goog./latest"),
        };
        let mut args = render_frame_args(&url, "0", &output);
        args.push("--allow-origin".to_string());
        args.push(url.clone());
        let (code, value) = run_json(&args);
        prop_assert_eq!(code, Some(13), "url={}", url);
        prop_assert_eq!(value["ok"].as_bool(), Some(false));
        prop_assert_eq!(value["error"]["code"].as_str(), Some("SECURITY_POLICY_DENIED"));
        prop_assert_eq!(value["error"]["exit_code"].as_u64(), Some(13));
    }

    /// F-06: CLI preview succeeds iff fake worker confirms exactly N writes; JSON output paths are
    /// the exact worker-confirmed list; mismatches fail with INTERNAL_ERROR/exit 1.
    #[test]
    fn prop_f06_cli_preview_requires_exact_write_count(
        frame_count in 1usize..=3,
        written_count in 0usize..=5,
        base_frame in 0u32..10_000,
    ) {
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cli = copy_cli(&bin);
        let cef_dir = make_cef_dir(root.path());
        let frames: Vec<u32> = (0..frame_count)
            .map(|i| base_frame + i as u32)
            .collect();
        let frames_csv = frames
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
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
            confirmed_paths.push(root.path().join(format!("extra_{extra:06}.png")));
        }

        let mut script = String::from("#!/bin/sh\n");
        for (idx, path) in confirmed_paths.iter().enumerate() {
            let frame = frames.get(idx).copied().unwrap_or(idx as u32);
            let line = format!(
                r#"{{"type":"preview_written","tab_id":0,"frame":{frame},"path":{}}}"#,
                serde_json::to_string(&path.to_string_lossy()).unwrap()
            );
            script.push_str(&format!("printf '%s\\n' {} >&3\n", sh_quote(&line)));
        }
        let completed = format!(
            r#"{{"type":"completed","total_frames":{frame_count},"elapsed_ms":12}}"#
        );
        script.push_str(&format!("printf '%s\\n' {} >&3\n", sh_quote(&completed)));
        write_script(&bin, "cef-rs-worker", &script);

        let mut args = render_frame_args(
            "http://127.0.0.1:3000/scene",
            &frames_csv,
            &root.path().join("frame_{frame}.png"),
        );
        args.push("--allow-origin".to_string());
        args.push("http://127.0.0.1:3000".to_string());
        args.push("--cef-dir".to_string());
        args.push(cef_dir.to_string_lossy().into_owned());
        let output = Command::new(&cli).args(&args).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let value: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
            panic!(
                "invalid JSON stdout ({err}) for args={args:?}: stdout={stdout:?} stderr={:?}",
                String::from_utf8_lossy(&output.stderr)
            )
        });

        if written_count == frame_count {
            prop_assert_eq!(output.status.code(), Some(0));
            prop_assert_eq!(value["ok"].as_bool(), Some(true));
            let got_frames: Vec<u32> = value["data"]["frames"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap() as u32)
                .collect();
            prop_assert_eq!(got_frames, frames);
            let got_paths: Vec<String> = value["data"]["output_paths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect();
            let expected_paths: Vec<String> = confirmed_paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            prop_assert_eq!(got_paths, expected_paths);
        } else {
            prop_assert_eq!(output.status.code(), Some(1));
            prop_assert_eq!(value["ok"].as_bool(), Some(false));
            prop_assert_eq!(value["error"]["code"].as_str(), Some("INTERNAL_ERROR"));
            prop_assert_eq!(value["error"]["exit_code"].as_u64(), Some(1));
            let message = value["error"]["message"].as_str().unwrap_or("");
            prop_assert!(
                message.contains(&format!(
                    "Worker confirmed {written_count} preview writes for {frame_count} requested frames"
                )),
                "message={message}"
            );
        }
        let literal_template_path = root.path().join("frame_{frame}.png");
        prop_assert!(!literal_template_path.exists());
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 4,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xF0_0000_0008),
        .. ProptestConfig::default()
    })]

    /// F-10: `doctor --json` returns the exact fake worker probe version in the success payload.
    #[test]
    fn prop_f10_cli_doctor_reports_worker_probe_version(
        major in 0u32..200,
        minor in 0u32..200,
        patch in 0u32..200,
    ) {
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cli = copy_cli(&bin);
        let cef_dir = make_cef_dir(root.path());
        let version = format!("{major}.{minor}.{patch}");
        let probe_json = format!(r#"{{"cef_version":"{version}"}}"#);
        let script = format!(
            "#!/bin/sh\ncase \" $* \" in\n  *\" --mode probe \"*) printf '%s\\n' {}; exit 0;;\nesac\nexit 1\n",
            sh_quote(&probe_json)
        );
        write_script(&bin, "cef-rs-worker", &script);
        write_script(&bin, "ldd", "#!/bin/sh\nexit 0\n");
        write_script(
            &bin,
            "ffmpeg",
            "#!/bin/sh\ncase \"$*\" in\n  *-encoders*) echo 'libx264'; exit 0;;\n  *-version*) echo 'ffmpeg fake 1.0'; exit 0;;\nesac\nexit 0\n",
        );
        let old_path = std::env::var_os("PATH");
        let new_path = match &old_path {
            Some(old) => {
                let mut paths = vec![bin.clone()];
                paths.extend(std::env::split_paths(old));
                std::env::join_paths(paths).unwrap()
            }
            None => bin.clone().into_os_string(),
        };
        let output = Command::new(&cli)
            .args([
                "doctor",
                "--cef-dir",
                &cef_dir.to_string_lossy(),
                "--json",
            ])
            .env("PATH", new_path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let value: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
            panic!(
                "invalid doctor JSON ({err}): stdout={stdout:?} stderr={:?}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        prop_assert_eq!(output.status.code(), Some(0));
        prop_assert_eq!(value["ok"].as_bool(), Some(true));
        prop_assert_eq!(value["data"]["cef_version"].as_str(), Some(version.as_str()));
        let reported_worker = value["data"]["cef_worker_path"].as_str().unwrap_or("");
        prop_assert!(
            reported_worker.ends_with("cef-rs-worker"),
            "unexpected worker path: {reported_worker}"
        );
    }
}
