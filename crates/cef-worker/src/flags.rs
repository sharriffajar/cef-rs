use cef_rs_core::{
    AlphaCodec, AlphaMode, BeginFrameMode, CaptureConfig, CaptureMode, ErrorCode, RenderBackend,
    RenderResult, SecurityPolicy, StructuredError,
};
use clap::{Parser, ValueEnum};
use std::path::PathBuf;

pub const NO_BRIDGE_CHILD_SWITCH: &str = "cef-rs-no-bridge";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WorkerMode {
    Render,
    Preview,
    Probe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BridgeMode {
    Required,
    None,
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "cef-rs-worker",
    about = "Internal CEF OSR multi-tab rendering worker"
)]
pub struct WorkerArgs {
    #[arg(long, value_enum)]
    pub mode: WorkerMode,
    #[arg(long)]
    pub cef_dir: PathBuf,
    #[arg(long)]
    pub url: Option<String>,
    #[arg(long, default_value_t = 1280)]
    pub width: u32,
    #[arg(long, default_value_t = 720)]
    pub height: u32,
    #[arg(long, default_value_t = 30)]
    pub fps: u32,
    #[arg(long, default_value_t = 1)]
    pub tabs: usize,
    #[arg(long, value_delimiter = ',')]
    pub frames: Vec<u32>,
    #[arg(long)]
    pub total_frames: Option<u32>,
    #[arg(long)]
    pub output: Option<PathBuf>,
    #[arg(long)]
    pub cache_dir: Option<PathBuf>,
    #[arg(long, default_value = "cpu-swiftshader")]
    pub backend: RenderBackend,
    #[arg(long, value_enum, default_value_t = BridgeMode::Required)]
    pub bridge_mode: BridgeMode,
    #[arg(long = "allow-origin")]
    pub allow_origins: Vec<String>,
    #[arg(long)]
    pub allow_file_root: Option<PathBuf>,
    #[arg(long, default_value_t = 30_000)]
    pub frame_timeout_ms: u64,
    #[arg(long, default_value = "auto", value_parser = ["auto", "gpu", "cpu"])]
    pub capture_mode: String,
    #[arg(long, default_value = "auto", value_parser = ["auto", "external", "raf"])]
    pub begin_frame_mode: String,
    #[arg(long, default_value_t = false)]
    pub transparent: bool,
    #[arg(long, default_value = "auto", value_parser = ["auto", "vp9", "prores4444", "ffv1", "raw-rgba", "png"])]
    pub alpha_codec: String,
    #[arg(long, default_value = "straight", value_parser = ["straight", "premultiplied"])]
    pub alpha_mode: String,
    #[arg(long)]
    pub progress_fd: Option<i32>,
    #[arg(long)]
    pub cmd_fd: Option<i32>,
    #[arg(long)]
    pub shm_fd: Option<i32>,
    #[arg(long)]
    pub shm_name: Option<String>,
    #[arg(long)]
    pub ipc_addr: Option<String>,
    #[arg(long)]
    pub ipc_token: Option<String>,
    #[arg(long)]
    pub slot_count: Option<usize>,
}

impl WorkerArgs {
    pub fn security_policy(&self) -> SecurityPolicy {
        SecurityPolicy {
            allow_origins: self.allow_origins.clone(),
            allow_file_root: self.allow_file_root.clone(),
            allowed_dir: None,
        }
    }

    pub fn capture_config(&self) -> RenderResult<CaptureConfig> {
        let capture_mode: CaptureMode = self.capture_mode.parse().map_err(|msg: String| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                msg,
                "Use auto, gpu, or cpu.",
                false,
            )
        })?;
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        if capture_mode == CaptureMode::Gpu {
            return Err(StructuredError::new(
                ErrorCode::InvalidArguments,
                "--capture-mode gpu is not supported on this platform.",
                "Use --capture-mode auto (resolves to CpuOnPaint) or --capture-mode cpu.",
                false,
            ));
        }
        let begin_frame_mode: BeginFrameMode =
            self.begin_frame_mode.parse().map_err(|msg: String| {
                StructuredError::new(
                    ErrorCode::InvalidArguments,
                    msg,
                    "Use auto, external, or raf.",
                    false,
                )
            })?;
        let alpha_codec: AlphaCodec = self.alpha_codec.parse().map_err(|msg: String| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                msg,
                "Use auto, vp9, prores4444, ffv1, raw-rgba, or png.",
                false,
            )
        })?;
        let alpha_mode: AlphaMode = self.alpha_mode.parse().map_err(|msg: String| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                msg,
                "Use straight or premultiplied.",
                false,
            )
        })?;
        Ok(CaptureConfig {
            capture_mode,
            begin_frame_mode,
            transparent: self.transparent,
            alpha_codec,
            alpha_mode,
        })
    }

    pub fn effective_tabs(&self) -> usize {
        match self.mode {
            WorkerMode::Render => self.tabs.max(1),
            WorkerMode::Preview => 1,
            WorkerMode::Probe => 0,
        }
    }
}

/// Computes Chromium/CEF switches for the backend. Guardrail #1: NEVER emits `--disable-gpu`.
/// Includes safe headless memory-trimming switches to keep shared multi-tab PSS compact.
pub fn chromium_switches_for_backend(
    backend: RenderBackend,
) -> Vec<(&'static str, Option<&'static str>)> {
    let mut switches = vec![
        ("disable-dev-shm-usage", None),
        ("autoplay-policy", Some("no-user-gesture-required")),
        ("disable-background-timer-throttling", None),
        ("disable-renderer-backgrounding", None),
        ("disable-backgrounding-occluded-windows", None),
        ("mute-audio", None),
        ("disable-gpu-shader-disk-cache", None),
        ("disable-extensions", None),
        ("disable-component-update", None),
        ("disable-background-networking", None),
        ("use-gl", Some("angle")),
    ];

    let angle = match backend {
        RenderBackend::CpuSwiftShader => "swiftshader",
        RenderBackend::GpuVulkan => "vulkan",
        RenderBackend::GpuEgl => "gl-egl",
        RenderBackend::GpuD3d11 => "d3d11",
        RenderBackend::GpuMetal => "metal",
    };
    switches.push(("use-angle", Some(angle)));

    if backend.is_gpu() {
        if backend == RenderBackend::GpuVulkan {
            switches.push(("enable-features", Some("Vulkan")));
        }
        switches.push(("enable-gpu-rasterization", None));
        switches.push(("ignore-gpu-blocklist", None));
    } else {
        switches.push(("enable-unsafe-swiftshader", None));
    }

    #[cfg(target_os = "linux")]
    if matches!(
        backend,
        RenderBackend::CpuSwiftShader | RenderBackend::GpuVulkan | RenderBackend::GpuEgl
    ) {
        switches.push(("ozone-platform", Some("headless")));
    }

    switches
}

/// Builds optional Chromium multi-GPU adapter pinning switches (`--use-adapter-luid` on Windows,
/// `--render-node-override` on Linux) from the active capture backend selection or explicit env
/// overrides so Chromium's GPU process and capture backend stay aligned on the same GPU.
pub fn gpu_adapter_switches_for_backend(
    backend: RenderBackend,
    adapter_luid: Option<&str>,
    drm_render_node: Option<&str>,
) -> Vec<(&'static str, String)> {
    if !backend.is_gpu() {
        return Vec::new();
    }
    let mut switches = Vec::new();
    if let Some(luid) = adapter_luid.map(str::trim).filter(|s| !s.is_empty()) {
        switches.push(("use-adapter-luid", luid.to_string()));
    }
    if let Some(node) = drm_render_node.map(str::trim).filter(|s| !s.is_empty()) {
        switches.push(("render-node-override", node.to_string()));
    }
    switches
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exhaustive proof (Bug #5 / Guardrail #1) over ALL 5 RenderBackend variants + headless memory switches.
    #[test]
    fn proof_all_backends_satisfy_guardrail_1_and_memory_trim_contracts() {
        let all = [
            RenderBackend::CpuSwiftShader,
            RenderBackend::GpuVulkan,
            RenderBackend::GpuEgl,
            RenderBackend::GpuD3d11,
            RenderBackend::GpuMetal,
        ];
        for backend in all {
            let sw = chromium_switches_for_backend(backend);
            assert!(
                !sw.iter().any(|(k, _)| *k == "disable-gpu"),
                "{backend:?} emitted forbidden --disable-gpu"
            );
            assert!(
                sw.iter()
                    .any(|(k, v)| *k == "use-gl" && *v == Some("angle")),
                "{backend:?} missing --use-gl=angle"
            );
            assert!(
                sw.iter().any(|(k, v)| *k == "use-angle" && v.is_some()),
                "{backend:?} missing --use-angle"
            );
            for trim in [
                "disable-gpu-shader-disk-cache",
                "disable-extensions",
                "disable-component-update",
                "disable-background-networking",
            ] {
                assert!(
                    sw.iter().any(|(k, _)| *k == trim),
                    "{backend:?} missing --{trim}"
                );
            }
            if backend.is_gpu() {
                assert!(sw.iter().any(|(k, _)| *k == "ignore-gpu-blocklist"));
                assert!(sw.iter().any(|(k, _)| *k == "enable-gpu-rasterization"));
                assert!(!sw.iter().any(|(k, _)| *k == "enable-unsafe-swiftshader"));
            } else {
                assert!(sw.iter().any(|(k, _)| *k == "enable-unsafe-swiftshader"));
                assert!(!sw.iter().any(|(k, _)| *k == "ignore-gpu-blocklist"));
            }
            if backend == RenderBackend::GpuVulkan {
                assert!(sw
                    .iter()
                    .any(|(k, v)| *k == "enable-features" && *v == Some("Vulkan")));
            }
        }
    }
}

#[cfg(test)]
mod gpu_flag_audit_tests {
    use super::*;

    #[test]
    fn windows_d3d11_gpu_flags_do_not_block_shared_texture_capture() {
        let forbidden = [
            "disable-gpu",
            "disable-gpu-compositing",
            "in-process-gpu",
            "disable-direct-composition",
            "disable-d3d11",
        ];
        for backend in [
            RenderBackend::CpuSwiftShader,
            RenderBackend::GpuVulkan,
            RenderBackend::GpuEgl,
            RenderBackend::GpuD3d11,
            RenderBackend::GpuMetal,
        ] {
            let switches = chromium_switches_for_backend(backend);
            for flag in forbidden {
                assert!(
                    !switches.iter().any(|(name, _)| *name == flag),
                    "{backend:?} emitted forbidden flag --{flag}"
                );
            }
        }
        let d3d11 = chromium_switches_for_backend(RenderBackend::GpuD3d11);
        assert!(d3d11
            .iter()
            .any(|(k, v)| *k == "use-gl" && *v == Some("angle")));
        assert!(d3d11
            .iter()
            .any(|(k, v)| *k == "use-angle" && *v == Some("d3d11")));
        assert!(d3d11.iter().any(|(k, _)| *k == "ignore-gpu-blocklist"));
        assert!(d3d11.iter().any(|(k, _)| *k == "enable-gpu-rasterization"));

        // Adapter alignment switches are emitted for GPU backends only.
        assert_eq!(
            gpu_adapter_switches_for_backend(RenderBackend::GpuD3d11, Some("0,55839"), None),
            vec![("use-adapter-luid", "0,55839".to_string())]
        );
        assert_eq!(
            gpu_adapter_switches_for_backend(
                RenderBackend::GpuVulkan,
                None,
                Some("/dev/dri/renderD129")
            ),
            vec![("render-node-override", "/dev/dri/renderD129".to_string())]
        );
        assert!(gpu_adapter_switches_for_backend(
            RenderBackend::CpuSwiftShader,
            Some("0,55839"),
            Some("/dev/dri/renderD129")
        )
        .is_empty());
    }
}
