#![cfg(target_os = "linux")]
//! Implicit invariant tests for `cef-rs-cli` (audit I-41, I-43).
//!
//! Verifies the CLI JSON error/success contracts, documented exit-code mapping, and doctor
//! structured error precedence using isolated fake PATH scripts per subprocess.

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

fn parse_error_json(stdout: &str, stderr: &str, args: &[String]) -> Value {
    let value: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!("invalid JSON stdout ({err}) args={args:?} stdout={stdout:?} stderr={stderr:?}")
    });
    assert_eq!(value["ok"].as_bool(), Some(false), "value={value}");
    let err = &value["error"];
    for field in [
        "code",
        "exit_code",
        "message",
        "hint",
        "retryable",
        "failed_frame",
        "js_console_errors",
    ] {
        assert!(
            err.get(field).is_some(),
            "StructuredError field {field} missing: {value}"
        );
    }
    assert!(err["code"].is_string());
    assert!(err["message"].is_string());
    assert!(err["hint"].is_string());
    assert!(err["retryable"].is_boolean());
    assert!(err["js_console_errors"].is_array());
    value
}

/// I-41: CLI validation/security errors emit `{"ok":false,"error":...}` with every
/// `StructuredError` field and exit with `error.exit_code` (13 for both InvalidArguments and
/// SecurityPolicyDenied).
#[test]
fn i41_cli_error_json_shape_and_exit_codes() {
    let root = tempdir().unwrap();
    let output = root.path().join("frame.png");
    let long_frames: Vec<String> = (0..65).map(|i| i.to_string()).collect();
    let long_frames_csv = long_frames.join(",");

    let cases: Vec<Vec<String>> = vec![
        render_frame_args("http://127.0.0.1:3000/scene", "0", &output),
        {
            let mut a = render_frame_args("http://127.0.0.1:3000/scene", "0,0", &output);
            // duplicate frames are invalid arguments (not policy).
            a.push("--allow-origin".into());
            a.push("http://127.0.0.1:3000".into());
            a
        },
        {
            let mut a = render_frame_args("http://127.0.0.1:3000/scene", &long_frames_csv, &output);
            a.push("--allow-origin".into());
            a.push("http://127.0.0.1:3000".into());
            a
        },
        {
            let mut a = render_frame_args("http://127.0.0.1:3000/scene", "0", &output);
            let i = a.iter().position(|x| x == "--width").unwrap();
            a[i + 1] = "17".into();
            a.push("--allow-origin".into());
            a.push("http://127.0.0.1:3000".into());
            a
        },
        {
            let mut a = render_frame_args("http://127.0.0.1:3000/scene", "0", &output);
            let i = a.iter().position(|x| x == "--fps").unwrap();
            a[i + 1] = "241".into();
            a.push("--allow-origin".into());
            a.push("http://127.0.0.1:3000".into());
            a
        },
        {
            let mut a = render_frame_args("http://127.0.0.1:3000/scene", "0", &output);
            a.push("--frame-timeout-ms".into());
            a.push("999".into());
            a.push("--allow-origin".into());
            a.push("http://127.0.0.1:3000".into());
            a
        },
        render_frame_args("http://169.254.169.254/latest/meta-data", "0", &output),
    ];

    for args in cases {
        let output = Command::new(CLI_BIN).args(&args).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let value = parse_error_json(&stdout, &stderr, &args);
        let exit = output.status.code();
        assert_eq!(
            exit,
            Some(13),
            "args={args:?} value={value} stderr={stderr}"
        );
        assert_eq!(value["error"]["exit_code"].as_u64(), Some(13));
        let code = value["error"]["code"].as_str().unwrap();
        assert!(
            code == "INVALID_ARGUMENTS" || code == "SECURITY_POLICY_DENIED",
            "unexpected code {code} args={args:?}"
        );
    }
}

/// I-41: text mode reports the error class and hint on stderr and returns the documented exit
/// code.
#[test]
fn i41_cli_text_mode_error_and_hint() {
    let root = tempdir().unwrap();
    let output = root.path().join("frame.png");
    let mut args = render_frame_args("http://127.0.0.1:3000/scene", "0", &output);
    args.retain(|a| a != "--json");
    let res = Command::new(CLI_BIN).args(&args).output().unwrap();
    assert_eq!(res.status.code(), Some(13));
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(stderr.contains("Error ["), "stderr={stderr}");
    assert!(stderr.contains("Hint:"), "stderr={stderr}");
    assert!(stderr.contains("SecurityPolicyDenied"), "stderr={stderr}");
    assert!(
        res.stdout.is_empty(),
        "text error should not print stdout: {:?}",
        String::from_utf8_lossy(&res.stdout)
    );
}

fn write_doctor_fixtures(bin: &Path, ffmpeg: bool, ldd_missing: bool, worker_probe: bool) {
    if ffmpeg {
        write_script(
            bin,
            "ffmpeg",
            "#!/bin/sh\ncase \"$*\" in\n  *-encoders*) echo 'libx264'; exit 0;;\n  *-version*) echo 'ffmpeg fake 1.0'; exit 0;;\nesac\nexit 0\n",
        );
    }
    if ldd_missing {
        write_script(
            bin,
            "ldd",
            "#!/bin/sh\necho 'libmissing.so.1 => not found'\nexit 0\n",
        );
    } else {
        write_script(bin, "ldd", "#!/bin/sh\nexit 0\n");
    }
    if worker_probe {
        write_script(
            bin,
            "cef-rs-worker",
            "#!/bin/sh\ncase \" $* \" in\n  *\" --mode probe \"*) printf '%s\\n' '{\"cef_version\":\"1.2.3\"}'; exit 0;;\nesac\nexit 1\n",
        );
    } else {
        write_script(bin, "cef-rs-worker", "#!/bin/sh\nexit 1\n");
    }
}

fn run_doctor_cli(bin: &Path, cef_dir: &Path) -> (Option<i32>, Value, String) {
    let cli = copy_cli(bin);
    let output = Command::new(&cli)
        .args(["doctor", "--cef-dir", &cef_dir.to_string_lossy(), "--json"])
        .env("PATH", bin)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let value: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!("invalid doctor JSON ({err}): stdout={stdout:?} stderr={stderr:?}")
    });
    (output.status.code(), value, stderr.into_owned())
}

/// I-41/I-43: doctor success JSON has `{"ok":true,"data":...}` with all documented report fields
/// and exits 0.
#[test]
fn i41_i43_doctor_success_json_schema() {
    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    let cef_dir = make_cef_dir(root.path());
    write_doctor_fixtures(&bin, true, false, true);
    let (code, value, stderr) = run_doctor_cli(&bin, &cef_dir);
    assert_eq!(code, Some(0), "stderr={stderr} value={value}");
    assert_eq!(value["ok"].as_bool(), Some(true));
    let data = &value["data"];
    for field in [
        "cef_version",
        "cef_worker_path",
        "ffmpeg_version",
        "has_libx264",
        "has_nvenc",
        "cpu_cores",
        "missing_shared_libs",
        "backends",
        "detected_hw_encoder",
        "gpu_devices",
        "recommended_backend",
    ] {
        assert!(
            data.get(field).is_some(),
            "doctor report field {field} missing: {value}"
        );
    }
    assert_eq!(data["cef_version"].as_str(), Some("1.2.3"));
    assert_eq!(data["has_libx264"].as_bool(), Some(true));
    assert_eq!(data["ffmpeg_version"].as_str(), Some("ffmpeg fake 1.0"));
    let backends: Vec<&str> = data["backends"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(backends.contains(&"cpu-swiftshader"));
    assert!(data["detected_hw_encoder"].is_null());
    assert!(data["gpu_devices"].is_array());
    assert!(data["recommended_backend"].is_string());
    assert!(value.get("error").is_none());
}

/// I-41/I-43: doctor prerequisite failures map to documented structured error codes/exit 10:
/// missing FFmpeg -> FFmpegNotFound, missing shared libs -> MissingSharedLibs, missing
/// libcef/worker -> CefNotFound; JSON error shape includes `ok:false`, partial `data`, and error.
#[test]
fn i41_i43_doctor_failure_json_and_exit_code_contract() {
    let cases = [
        (
            "missing_ffmpeg",
            false,
            false,
            false,
            true,
            "FFMPEG_NOT_FOUND",
        ),
        (
            "missing_shared_libs",
            true,
            true,
            false,
            true,
            "MISSING_SHARED_LIBS",
        ),
        ("missing_cef", true, false, true, false, "CEF_NOT_FOUND"),
    ];
    for (label, ffmpeg, ldd_missing, worker_probe, with_libcef, expected_code) in cases {
        let root = tempdir().unwrap();
        let bin = root.path().join("bin");
        let cef_dir = if with_libcef {
            make_cef_dir(root.path())
        } else {
            let dir = root.path().join("cef-empty");
            fs::create_dir_all(&dir).unwrap();
            dir
        };
        write_doctor_fixtures(&bin, ffmpeg, ldd_missing, worker_probe);
        let (code, value, stderr) = run_doctor_cli(&bin, &cef_dir);
        assert_eq!(
            code,
            Some(10),
            "label={label} stderr={stderr} value={value}"
        );
        assert_eq!(value["ok"].as_bool(), Some(false), "label={label}");
        assert!(
            value.get("data").is_some(),
            "label={label} missing partial data: {value}"
        );
        let err = &value["error"];
        assert_eq!(
            err["code"].as_str(),
            Some(expected_code),
            "label={label} value={value}"
        );
        assert_eq!(err["exit_code"].as_u64(), Some(10), "label={label}");
        for field in [
            "code",
            "exit_code",
            "message",
            "hint",
            "retryable",
            "failed_frame",
            "js_console_errors",
        ] {
            assert!(
                err.get(field).is_some(),
                "label={label} missing {field}: {value}"
            );
        }
    }
}
