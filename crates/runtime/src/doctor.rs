use cef_rs_core::{ErrorCode, StructuredError};
use cef_rs_encoder::detected_hw_encoder_name;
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

    let (
        (ffmpeg_version, has_libx264, has_nvenc),
        (missing_shared_libs, cef_version),
        (gpu_devices, backends, recommended_backend),
        detected_hw_encoder,
    ) = thread::scope(|scope| {
        let ffmpeg = scope.spawn(probe_ffmpeg);
        let cef = scope.spawn(|| probe_cef(cef_worker_path.as_deref(), cef_dir.as_deref()));
        let gpu = scope.spawn(detect_gpu_environment);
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

fn gpu_device_file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
}

/// Classifies detected GPU nodes into available CEF backends and a recommended backend.
/// WSL2 `/dev/dxg` exposes D3D12 paravirtualization and is therefore recommended with Vulkan
/// (Mesa Dozen/dzn) rather than EGL.
fn classify_gpu_devices(devices: &[String]) -> (Vec<String>, String) {
    let has_dri_render = devices
        .iter()
        .any(|path| gpu_device_file_name(path).starts_with("renderD"));
    let has_nvidia = devices
        .iter()
        .any(|path| gpu_device_file_name(path).starts_with("nvidia"));
    let has_dxg = devices
        .iter()
        .any(|path| gpu_device_file_name(path) == "dxg");
    let has_gpu = has_dri_render || has_nvidia || has_dxg;

    let mut backends = vec!["cpu-swiftshader".to_string()];
    if has_gpu {
        backends.push("gpu-vulkan".to_string());
    }
    if has_dri_render || has_nvidia {
        backends.push("gpu-egl".to_string());
    }
    let recommended = if has_gpu {
        "gpu-vulkan".to_string()
    } else {
        "cpu-swiftshader".to_string()
    };
    (backends, recommended)
}

/// Scans `<dev_root>` for GPU device nodes; separated from `/dev` for deterministic unit tests.
fn detect_gpu_devices_from(dev_root: &Path) -> Vec<String> {
    let mut devices = BTreeSet::new();
    for idx in 0..16 {
        let path = dev_root.join(format!("nvidia{idx}"));
        if path.exists() {
            devices.insert(path.to_string_lossy().into_owned());
        }
    }
    let nvidiactl = dev_root.join("nvidiactl");
    if nvidiactl.exists() {
        devices.insert(nvidiactl.to_string_lossy().into_owned());
    }
    let dri_dir = dev_root.join("dri");
    if let Ok(entries) = std::fs::read_dir(&dri_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("renderD") {
                devices.insert(entry.path().to_string_lossy().into_owned());
            }
        }
    }
    let dxg = dev_root.join("dxg");
    if dxg.exists() {
        devices.insert(dxg.to_string_lossy().into_owned());
    }
    devices.into_iter().collect()
}

fn detect_gpu_environment() -> (Vec<String>, Vec<String>, String) {
    let devices = detect_gpu_devices_from(Path::new("/dev"));
    let (backends, recommended) = classify_gpu_devices(&devices);
    (devices, backends, recommended)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_node_detection_and_backend_recommendation_cover_linux_and_wsl2() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("dri")).unwrap();
        for name in ["nvidia0", "dri/renderD128", "dri/renderD129", "dxg"] {
            std::fs::write(root.path().join(name), b"").unwrap();
        }
        let devices = detect_gpu_devices_from(root.path());
        let names: Vec<String> = devices
            .iter()
            .map(|p| gpu_device_file_name(p).to_string())
            .collect();
        assert_eq!(
            names,
            vec!["renderD128", "renderD129", "dxg", "nvidia0"],
            "devices={devices:?}"
        );
        let (backends, recommended) = classify_gpu_devices(&devices);
        assert_eq!(backends, vec!["cpu-swiftshader", "gpu-vulkan", "gpu-egl"]);
        assert_eq!(recommended, "gpu-vulkan");

        // WSL2 paravirtualized GPU only exposes /dev/dxg: recommend Vulkan, no EGL claim.
        let (wsl_backends, wsl_recommended) = classify_gpu_devices(&["/dev/dxg".to_string()]);
        assert_eq!(wsl_backends, vec!["cpu-swiftshader", "gpu-vulkan"]);
        assert_eq!(wsl_recommended, "gpu-vulkan");

        // AMD/Intel iGPU native Linux via DRM render node.
        let (igpu_backends, igpu_recommended) =
            classify_gpu_devices(&["/dev/dri/renderD128".to_string()]);
        assert_eq!(
            igpu_backends,
            vec!["cpu-swiftshader", "gpu-vulkan", "gpu-egl"]
        );
        assert_eq!(igpu_recommended, "gpu-vulkan");

        // No GPU: CPU SwiftShader only.
        let (cpu_backends, cpu_recommended) = classify_gpu_devices(&[]);
        assert_eq!(cpu_backends, vec!["cpu-swiftshader"]);
        assert_eq!(cpu_recommended, "cpu-swiftshader");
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
