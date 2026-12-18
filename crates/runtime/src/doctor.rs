use cef_rs_core::{ErrorCode, StructuredError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub cef_version: Option<String>,
    pub cef_worker_path: Option<PathBuf>,
    pub ffmpeg_version: Option<String>,
    pub has_libx264: bool,
    pub has_nvenc: bool,
    pub cpu_cores: usize,
    pub missing_shared_libs: Vec<String>,
    pub backends: Vec<String>,
}

pub fn prepend_ld_library_path(cef_dir: &Path) -> String {
    let mut ld = cef_dir.to_string_lossy().into_owned();
    if let Ok(existing) = std::env::var("LD_LIBRARY_PATH") {
        if !existing.is_empty() {
            ld.push(':');
            ld.push_str(&existing);
        }
    }
    ld
}

pub fn count_nvidia_gpus() -> usize {
    (0..16)
        .take_while(|i| Path::new(&format!("/dev/nvidia{i}")).exists())
        .count()
}

pub fn resolve_cef_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = explicit {
        return Some(dir.to_path_buf());
    }
    if let Ok(env_path) = std::env::var("CEF_PATH") {
        if !env_path.trim().is_empty() {
            return Some(PathBuf::from(env_path));
        }
    }
    let default_local = PathBuf::from(".cef/linux64");
    default_local.is_dir().then_some(default_local)
}

pub fn locate_worker_binary() -> Option<PathBuf> {
    if let Some(candidate) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("cef-rs-worker")))
        .filter(|p| p.is_file())
    {
        return Some(candidate);
    }
    std::env::var_os("PATH").and_then(|path_var| {
        std::env::split_paths(&path_var)
            .map(|dir| dir.join("cef-rs-worker"))
            .find(|p| p.is_file())
    })
}

pub fn run_doctor(explicit_cef_dir: Option<&Path>) -> (DoctorReport, Option<StructuredError>) {
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let cef_worker_path = locate_worker_binary();
    let cef_dir = resolve_cef_dir(explicit_cef_dir);

    let ((ffmpeg_version, has_libx264, has_nvenc), (missing_shared_libs, cef_version), backends) =
        thread::scope(|scope| {
            let ffmpeg = scope.spawn(probe_ffmpeg);
            let cef = scope.spawn(|| probe_cef(cef_worker_path.as_deref(), cef_dir.as_deref()));
            let backends = scope.spawn(detect_backends);
            (
                ffmpeg.join().unwrap_or((None, false, false)),
                cef.join().unwrap_or((Vec::new(), None)),
                backends
                    .join()
                    .unwrap_or_else(|_| vec!["cpu-swiftshader".to_string()]),
            )
        });

    let report = DoctorReport {
        cef_version: cef_version.clone(),
        cef_worker_path: cef_worker_path.clone(),
        ffmpeg_version: ffmpeg_version.clone(),
        has_libx264,
        has_nvenc,
        cpu_cores,
        missing_shared_libs: missing_shared_libs.clone(),
        backends,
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
        .is_some_and(|d| d.join("libcef.so").is_file());
    if cef_worker_path.is_none() || !libcef_present || cef_version.is_none() {
        return (report, Some(StructuredError::new(
            ErrorCode::CefNotFound,
            "CEF binaries or cef-rs-worker binary could not be verified.",
            "Run `./scripts/download-cef.sh .cef/linux64`, export CEF_PATH, build `cargo build -p cef-rs-worker`, and pass `--cef-dir`.",
            false,
        )));
    }
    (report, None)
}

fn probe_ffmpeg() -> (Option<String>, bool, bool) {
    let (version, encoders) = thread::scope(|scope| {
        let version = scope.spawn(|| {
            Command::new("ffmpeg")
                .arg("-version")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .next()
                        .map(|l| l.trim().to_string())
                })
        });
        let encoders = scope.spawn(|| {
            Command::new("ffmpeg")
                .args(["-hide_banner", "-encoders"])
                .output()
                .ok()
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

/// Probes worker/CEF readiness. A successful `--mode probe` already proves the dynamic loader
/// resolved `libcef.so` and its transitive dependencies, so `ldd` is only needed on failure.
fn probe_cef(worker: Option<&Path>, cef_dir: Option<&Path>) -> (Vec<String>, Option<String>) {
    let (Some(worker), Some(dir)) = (worker, cef_dir) else {
        return (Vec::new(), None);
    };
    let libcef = dir.join("libcef.so");
    let libcef_present = libcef.is_file();
    if libcef_present {
        if let Some(version) = probe_worker_cef_version(worker, dir) {
            return (Vec::new(), Some(version));
        }
    }
    let mut missing_set = BTreeSet::new();
    if libcef_present {
        let (worker_missing, libcef_missing) = thread::scope(|scope| {
            let worker = scope.spawn(|| probe_ldd(worker, dir));
            let libcef = scope.spawn(|| probe_ldd(&libcef, dir));
            (
                worker.join().unwrap_or_default(),
                libcef.join().unwrap_or_default(),
            )
        });
        missing_set.extend(worker_missing);
        missing_set.extend(libcef_missing);
    } else {
        missing_set.extend(probe_ldd(worker, dir));
    }
    (missing_set.into_iter().collect(), None)
}

fn detect_backends() -> Vec<String> {
    let mut backends = vec!["cpu-swiftshader".to_string()];
    if Path::new("/dev/dri/renderD128").exists()
        || count_nvidia_gpus() > 0
        || Path::new("/dev/nvidiactl").exists()
    {
        backends.push("gpu-vulkan".to_string());
        backends.push("gpu-egl".to_string());
    }
    backends
}

fn probe_ldd(target: &Path, cef_dir: &Path) -> Vec<String> {
    let Ok(output) = Command::new("ldd")
        .arg(target)
        .env("LD_LIBRARY_PATH", prepend_ld_library_path(cef_dir))
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|l| l.contains("=> not found"))
        .filter_map(|l| l.split("=>").next().map(|lib| lib.trim().to_string()))
        .collect()
}

fn probe_worker_cef_version(worker: &Path, cef_dir: &Path) -> Option<String> {
    let output = Command::new(worker)
        .args(["--mode", "probe", "--cef-dir"])
        .arg(cef_dir)
        .env("LD_LIBRARY_PATH", prepend_ld_library_path(cef_dir))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    val.get("cef_version")?.as_str().map(str::to_string)
}
