use crate::platform;
use cef_rs_core::{ErrorCode, StructuredError};
use cef_rs_encoder::{detected_hw_encoder_name, probe_hw_encoder, HwEncoder};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const DOCTOR_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Spawns a diagnostic subprocess with a hard wall-clock deadline, draining stdout/stderr
/// concurrently to avoid pipe-buffer deadlocks and killing + reaping the child on expiry.
pub(crate) fn run_command_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut reader) = stdout_pipe {
            let _ = reader.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut reader) = stderr_pipe {
            let _ = reader.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let mut poll = Duration::from_millis(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(poll);
                poll = (poll * 2).min(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    status.map(|status| Output {
        status,
        stdout,
        stderr,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub cef_version: Option<String>,
    pub cef_worker_path: Option<PathBuf>,
    pub ffmpeg_version: Option<String>,
    pub has_libx264: bool,
    /// True only when FFmpeg lists `h264_nvenc` and NVENC is actually verified: either
    /// `detected_hw_encoder == "h264_nvenc"`, or an NVIDIA device is present and the active
    /// 256x256 probe passes. FFmpeg's compile-time encoder listing alone is not sufficient.
    pub has_nvenc: bool,
    pub cpu_cores: usize,
    pub missing_shared_libs: Vec<String>,
    pub backends: Vec<String>,
    /// Hardware H.264 encoder that passed the active encode probe (`h264_nvenc`, `h264_vaapi`,
    /// `h264_amf`, `h264_qsv`, `h264_videotoolbox`), or `null` when falling back to `libx264`.
    #[serde(default)]
    pub detected_hw_encoder: Option<String>,
    /// GPU device nodes detected (for example `/dev/nvidia0`, `/dev/dri/renderD128`, `/dev/dxg`).
    #[serde(default)]
    pub gpu_devices: Vec<String>,
    /// Suggested CEF/Chromium rendering backend for this environment.
    #[serde(default)]
    pub recommended_backend: String,
}

// `doctor --json` and render orchestration share this exact resolution helper.
pub use crate::platform::cef_env::resolve_cef_dir;

pub fn locate_worker_binary() -> Option<PathBuf> {
    let binary = platform::cef_env::worker_binary_name();
    if let Some(candidate) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(&binary)))
        .filter(|p| p.is_file())
    {
        return Some(candidate);
    }
    std::env::var_os("PATH").and_then(|path_var| {
        std::env::split_paths(&path_var)
            .map(|dir| dir.join(&binary))
            .find(|p| p.is_file())
    })
}

pub fn run_doctor(explicit_cef_dir: Option<&Path>) -> (DoctorReport, Option<StructuredError>) {
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let cef_worker_path = locate_worker_binary();
    let cef_dir = resolve_cef_dir(explicit_cef_dir);

    let (
        (ffmpeg_version, has_libx264, ffmpeg_lists_nvenc),
        (missing_shared_libs, cef_version),
        (gpu_devices, backends, recommended_backend),
        detected_hw_encoder,
    ) = thread::scope(|scope| {
        let ffmpeg = scope.spawn(probe_ffmpeg);
        let cef = scope.spawn(|| probe_cef(cef_worker_path.as_deref(), cef_dir.as_deref()));
        let gpu = scope.spawn(platform::cef_env::gpu_environment);
        let hw = scope.spawn(|| detected_hw_encoder_name().map(str::to_string));
        (
            ffmpeg.join().unwrap_or((None, false, false)),
            cef.join().unwrap_or((Vec::new(), None)),
            gpu.join().unwrap_or_else(|_| {
                (
                    Vec::new(),
                    vec!["cpu-swiftshader".to_string()],
                    "cpu-swiftshader".to_string(),
                )
            }),
            hw.join().unwrap_or(None),
        )
    });

    let has_nvenc = compute_has_nvenc(
        ffmpeg_lists_nvenc,
        detected_hw_encoder.as_deref(),
        has_nvidia_gpu(&gpu_devices),
        || probe_hw_encoder(HwEncoder::Nvenc),
    );

    let report = DoctorReport {
        cef_version: cef_version.clone(),
        cef_worker_path: cef_worker_path.clone(),
        ffmpeg_version: ffmpeg_version.clone(),
        has_libx264,
        has_nvenc,
        cpu_cores,
        missing_shared_libs: missing_shared_libs.clone(),
        backends,
        detected_hw_encoder,
        gpu_devices,
        recommended_backend,
    };

    if ffmpeg_version.is_none() || !has_libx264 {
        return (report, Some(StructuredError::new(
            ErrorCode::FfmpegNotFound,
            "FFmpeg with libx264 encoder support was not found in PATH.",
            "Install ffmpeg (for example: sudo apt-get install -y ffmpeg) and ensure libx264 is enabled.",
            false,
        )));
    }
    if !missing_shared_libs.is_empty() {
        return (
            report,
            Some(StructuredError::new(
                ErrorCode::MissingSharedLibs,
                format!(
                    "Missing required shared libraries for CEF: {}",
                    missing_shared_libs.join(", ")
                ),
                "Install the Ubuntu/Debian headless Chromium system libraries listed in README.md.",
                false,
            )),
        );
    }
    let libcef_present = cef_dir
        .as_ref()
        .is_some_and(|d| platform::cef_env::cef_library_present(d));
    if cef_worker_path.is_none() || !libcef_present || cef_version.is_none() {
        return (report, Some(StructuredError::new(
            ErrorCode::CefNotFound,
            "CEF binaries or cef-rs-worker binary could not be verified.",
            "Run the platform CEF download script (creates `cef-runtime` or `.cef/<platform>`), or pass `--cef-dir` / set `CEF_PATH`.",
            false,
        )));
    }
    (report, None)
}

/// True when GPU device names (Windows `Win32_VideoController` names) or Linux device nodes
/// (`/dev/nvidia0`, `/dev/nvidiactl`) verify an NVIDIA GPU is present on this host.
fn has_nvidia_gpu(gpu_devices: &[String]) -> bool {
    gpu_devices.iter().any(|device| {
        let lower = device.to_ascii_lowercase();
        lower.contains("nvidia")
    })
}

/// `has_nvenc` reports real NVENC availability, never just FFmpeg's compile-time encoder listing:
/// FFmpeg must list `h264_nvenc`, and either auto-detection already selected `h264_nvenc`, or a
/// verified NVIDIA device is present and the active 256x256 probe passes.
fn compute_has_nvenc<F>(
    ffmpeg_lists_nvenc: bool,
    detected_hw_encoder: Option<&str>,
    nvidia_gpu_present: bool,
    active_nvenc_probe: F,
) -> bool
where
    F: FnOnce() -> bool,
{
    if !ffmpeg_lists_nvenc {
        return false;
    }
    if detected_hw_encoder == Some("h264_nvenc") {
        return true;
    }
    nvidia_gpu_present && active_nvenc_probe()
}

fn probe_ffmpeg() -> (Option<String>, bool, bool) {
    let (version, encoders) = thread::scope(|scope| {
        let version = scope.spawn(|| {
            let mut cmd = Command::new("ffmpeg");
            cmd.arg("-version");
            run_command_with_timeout(&mut cmd, DOCTOR_PROBE_TIMEOUT)
                .filter(|o| o.status.success())
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .next()
                        .map(|l| l.trim().to_string())
                })
        });
        let encoders = scope.spawn(|| {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-hide_banner", "-encoders"]);
            run_command_with_timeout(&mut cmd, DOCTOR_PROBE_TIMEOUT)
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        });
        (
            version.join().unwrap_or(None),
            encoders.join().unwrap_or_default(),
        )
    });
    if version.is_none() {
        return (None, false, false);
    }
    (
        version,
        encoders.contains("libx264"),
        encoders.contains("h264_nvenc"),
    )
}

/// Probes worker/CEF readiness. A successful `--mode probe` proves the platform CEF loader
/// resolved the runtime; platform-specific dependency checks only run on failure.
fn probe_cef(worker: Option<&Path>, cef_dir: Option<&Path>) -> (Vec<String>, Option<String>) {
    let (Some(worker), Some(dir)) = (worker, cef_dir) else {
        return (Vec::new(), None);
    };
    let libcef_present = platform::cef_env::cef_library_present(dir);
    if libcef_present {
        if let Some(version) = probe_worker_cef_version(worker, dir) {
            return (Vec::new(), Some(version));
        }
    }
    let missing = platform::cef_env::missing_shared_libs(worker, dir);
    (missing, None)
}

fn probe_worker_cef_version(worker: &Path, cef_dir: &Path) -> Option<String> {
    let mut cmd = Command::new(worker);
    cmd.args(["--mode", "probe", "--cef-dir"]).arg(cef_dir);
    platform::cef_env::configure_cef_env(&mut cmd, cef_dir);
    let output = run_command_with_timeout(&mut cmd, DOCTOR_PROBE_TIMEOUT)?;
    if !output.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    val.get("cef_version")?.as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn gpu_node_detection_and_backend_recommendation_cover_linux_and_wsl2() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("dri")).unwrap();
        for name in ["nvidia0", "dri/renderD128", "dri/renderD129", "dxg"] {
            std::fs::write(root.path().join(name), b"").unwrap();
        }
        let devices = platform::cef_env::detect_gpu_devices_from(root.path());
        let names: Vec<String> = devices
            .iter()
            .map(|p| {
                Path::new(p)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert_eq!(
            names,
            vec!["renderD128", "renderD129", "dxg", "nvidia0"],
            "devices={devices:?}"
        );
        let (backends, recommended) = platform::cef_env::classify_gpu_devices(&devices);
        assert_eq!(backends, vec!["cpu-swiftshader", "gpu-vulkan", "gpu-egl"]);
        assert_eq!(recommended, "gpu-vulkan");

        // WSL2 paravirtualized GPU only exposes /dev/dxg: recommend Vulkan, no EGL claim.
        let (wsl_backends, wsl_recommended) =
            platform::cef_env::classify_gpu_devices(&["/dev/dxg".to_string()]);
        assert_eq!(wsl_backends, vec!["cpu-swiftshader", "gpu-vulkan"]);
        assert_eq!(wsl_recommended, "gpu-vulkan");

        // AMD/Intel iGPU native Linux via DRM render node.
        let (igpu_backends, igpu_recommended) =
            platform::cef_env::classify_gpu_devices(&["/dev/dri/renderD128".to_string()]);
        assert_eq!(
            igpu_backends,
            vec!["cpu-swiftshader", "gpu-vulkan", "gpu-egl"]
        );
        assert_eq!(igpu_recommended, "gpu-vulkan");

        // Headless NVIDIA container without /dev/dri render nodes: recommend EGL.
        let (headless_nv_backends, headless_nv_recommended) =
            platform::cef_env::classify_gpu_devices(&[
                "/dev/nvidia0".to_string(),
                "/dev/nvidiactl".to_string(),
            ]);
        assert_eq!(
            headless_nv_backends,
            vec!["cpu-swiftshader", "gpu-vulkan", "gpu-egl"]
        );
        assert_eq!(headless_nv_recommended, "gpu-egl");

        // No GPU: CPU SwiftShader only.
        let (cpu_backends, cpu_recommended) = platform::cef_env::classify_gpu_devices(&[]);
        assert_eq!(cpu_backends, vec!["cpu-swiftshader"]);
        assert_eq!(cpu_recommended, "cpu-swiftshader");
    }

    #[test]
    fn has_nvenc_requires_verified_nvenc_not_just_ffmpeg_listing() {
        use std::cell::Cell;

        let calls = Cell::new(0);
        let probe = || {
            calls.set(calls.get() + 1);
            true
        };
        // FFmpeg not listing h264_nvenc always reports false.
        assert!(!compute_has_nvenc(false, Some("h264_nvenc"), true, probe));
        assert_eq!(calls.get(), 0);

        // Detected h264_nvenc is accepted without an extra active probe.
        assert!(compute_has_nvenc(true, Some("h264_nvenc"), false, probe));
        assert_eq!(calls.get(), 0);

        // AMD-only host (detected amf, no NVIDIA device) reports false without probing NVENC,
        // even though ffmpeg-essentials lists h264_nvenc at compile time.
        assert!(!compute_has_nvenc(true, Some("h264_amf"), false, probe));
        assert_eq!(calls.get(), 0);

        // Intel-only host likewise reports false.
        assert!(!compute_has_nvenc(true, Some("h264_qsv"), false, probe));
        assert_eq!(calls.get(), 0);

        // NVIDIA device present + passing active probe reports true even when an explicit override
        // selected another encoder.
        assert!(compute_has_nvenc(true, Some("h264_amf"), true, probe));
        assert_eq!(calls.get(), 1);

        // NVIDIA device present but failing active probe reports false.
        assert!(!compute_has_nvenc(true, None, true, || false));
    }

    #[test]
    fn has_nvidia_gpu_recognizes_windows_gpu_names_and_linux_device_nodes() {
        assert!(has_nvidia_gpu(&["NVIDIA GeForce RTX 4060".to_string()]));
        assert!(has_nvidia_gpu(&["/dev/nvidia0".to_string()]));
        assert!(!has_nvidia_gpu(&[
            "AMD Radeon(TM) Graphics".to_string(),
            "AMD Radeon 610M".to_string()
        ]));
        assert!(!has_nvidia_gpu(&["Intel(R) UHD Graphics".to_string()]));
        assert!(!has_nvidia_gpu(&[]));
    }

    #[cfg(unix)]
    #[test]
    fn run_command_with_timeout_kills_and_reaps_hung_probe() {
        let started = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]);
        let out = run_command_with_timeout(&mut cmd, Duration::from_millis(120));
        assert!(out.is_none(), "hung probe should time out");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "hung probe exceeded bounded timeout: {:?}",
            started.elapsed()
        );

        let mut ok_cmd = Command::new("sh");
        ok_cmd.args(["-c", "printf 'ok'"]);
        let out = run_command_with_timeout(&mut ok_cmd, Duration::from_secs(2))
            .expect("fast command should succeed");
        assert!(out.status.success());
        assert_eq!(out.stdout, b"ok");
    }

    #[test]
    fn doctor_report_serializes_gpu_and_hw_encoder_fields() {
        let report = DoctorReport {
            cef_version: Some("158.0.7".to_string()),
            cef_worker_path: None,
            ffmpeg_version: Some("ffmpeg 6.1.1".to_string()),
            has_libx264: true,
            has_nvenc: false,
            cpu_cores: 8,
            missing_shared_libs: Vec::new(),
            backends: vec!["cpu-swiftshader".to_string()],
            detected_hw_encoder: None,
            gpu_devices: vec!["/dev/dri/renderD128".to_string()],
            recommended_backend: "cpu-swiftshader".to_string(),
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["detected_hw_encoder"], serde_json::Value::Null);
        assert_eq!(value["gpu_devices"][0], "/dev/dri/renderD128");
        assert_eq!(value["recommended_backend"], "cpu-swiftshader");
        assert_eq!(value["has_nvenc"], false);
        assert_eq!(value["has_libx264"], true);
    }
}
