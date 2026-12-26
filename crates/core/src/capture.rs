//! Cross-platform capture-mode configuration and worker capability handshake types.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMode {
    #[default]
    Auto,
    Gpu,
    Cpu,
}

impl CaptureMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
        }
    }
}

impl fmt::Display for CaptureMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CaptureMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "gpu" => Ok(Self::Gpu),
            "cpu" => Ok(Self::Cpu),
            other => Err(format!(
                "Invalid capture mode '{other}'. Expected one of: auto, gpu, cpu."
            )),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BeginFrameMode {
    #[default]
    Auto,
    External,
    Raf,
}

impl BeginFrameMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::External => "external",
            Self::Raf => "raf",
        }
    }
}

impl fmt::Display for BeginFrameMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BeginFrameMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "external" => Ok(Self::External),
            "raf" => Ok(Self::Raf),
            other => Err(format!(
                "Invalid begin-frame mode '{other}'. Expected one of: auto, external, raf."
            )),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlphaMode {
    #[default]
    Straight,
    Premultiplied,
}

impl AlphaMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Straight => "straight",
            Self::Premultiplied => "premultiplied",
        }
    }
}

impl fmt::Display for AlphaMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AlphaMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "straight" => Ok(Self::Straight),
            "premultiplied" => Ok(Self::Premultiplied),
            other => Err(format!(
                "Invalid alpha mode '{other}'. Expected one of: straight, premultiplied."
            )),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AlphaCodec {
    #[default]
    Auto,
    Vp9,
    Prores4444,
    Ffv1,
    RawRgba,
    Png,
}

impl AlphaCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vp9 => "vp9",
            Self::Prores4444 => "prores4444",
            Self::Ffv1 => "ffv1",
            Self::RawRgba => "raw-rgba",
            Self::Png => "png",
        }
    }
}

impl fmt::Display for AlphaCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AlphaCodec {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "vp9" => Ok(Self::Vp9),
            "prores4444" => Ok(Self::Prores4444),
            "ffv1" => Ok(Self::Ffv1),
            "raw-rgba" => Ok(Self::RawRgba),
            "png" => Ok(Self::Png),
            other => Err(format!(
                "Invalid alpha codec '{other}'. Expected one of: auto, vp9, prores4444, ffv1, raw-rgba, png."
            )),
        }
    }
}

/// Raw frame pixel formats that can be negotiated between worker and parent SHM.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PixelFormat {
    Nv12,
    Yuv420p,
    #[default]
    Bgra8,
    Rgba8,
}

impl PixelFormat {
    pub const fn bytes_per_pixel_numerator(self) -> usize {
        match self {
            Self::Nv12 | Self::Yuv420p => 3,
            Self::Bgra8 | Self::Rgba8 => 8,
        }
    }

    pub const fn bytes_per_pixel_denominator(self) -> usize {
        match self {
            Self::Nv12 | Self::Yuv420p => 2,
            Self::Bgra8 | Self::Rgba8 => 2,
        }
    }

    /// Byte size of one frame slot for this format (`W*H*3/2` for NV12/YUV420p, `W*H*4` for BGRA/RGBA).
    pub fn frame_bytes(self, width: u32, height: u32) -> Option<usize> {
        let pixels = (width as usize).checked_mul(height as usize)?;
        match self {
            Self::Nv12 | Self::Yuv420p => pixels.checked_mul(3).map(|bytes| bytes / 2),
            Self::Bgra8 | Self::Rgba8 => pixels.checked_mul(4),
        }
    }

    pub const fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::Yuv420p => "yuv420p",
            Self::Bgra8 => "bgra",
            Self::Rgba8 => "rgba",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::Yuv420p => "yuv420p",
            Self::Bgra8 => "bgra8",
            Self::Rgba8 => "rgba8",
        }
    }
}

/// Capability capsule advertised by `WorkerReady` after capture negotiation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveCaptureCaps {
    /// Active capture backend (for example `cpu-onpaint`).
    pub backend: String,
    pub pix_fmt: PixelFormat,
    pub frame_bytes: usize,
    pub begin_frame_active: bool,
    pub fallback_reason: Option<String>,
}

/// Immediate CpuOnPaint capability capsule used by the AMD + CEF 156-159 auto guard.
/// Preserves external begin-frame pumping (`begin_frame_active = true`).
pub fn cef_amd_guard_fallback_caps(
    width: u32,
    height: u32,
    cef_major: u32,
    gpu_strings: &[String],
) -> Option<ActiveCaptureCaps> {
    let reason = cef_amd_shared_texture_guard_reason(CaptureMode::Auto, cef_major, gpu_strings)?;
    Some(ActiveCaptureCaps {
        backend: "cpu-onpaint".to_string(),
        pix_fmt: PixelFormat::Bgra8,
        frame_bytes: (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4),
        begin_frame_active: true,
        fallback_reason: Some(reason.to_string()),
    })
}

impl Default for ActiveCaptureCaps {
    fn default() -> Self {
        Self {
            backend: "cpu-onpaint".to_string(),
            pix_fmt: PixelFormat::Bgra8,
            frame_bytes: 0,
            begin_frame_active: true,
            fallback_reason: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureConfig {
    pub capture_mode: CaptureMode,
    pub begin_frame_mode: BeginFrameMode,
    pub transparent: bool,
    pub alpha_codec: AlphaCodec,
    pub alpha_mode: AlphaMode,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            capture_mode: CaptureMode::Auto,
            begin_frame_mode: BeginFrameMode::Auto,
            transparent: false,
            alpha_codec: AlphaCodec::Auto,
            alpha_mode: AlphaMode::Straight,
        }
    }
}

impl CaptureConfig {
    /// Default fallback capture backend name advertised when no OS GPU capture backend is active.
    pub fn effective_backend_name(&self) -> &'static str {
        "cpu-onpaint"
    }

    pub fn fallback_reason(&self) -> Option<String> {
        match self.capture_mode {
            CaptureMode::Auto => Some(
                "Auto resolved to CpuOnPaint (no active OS GPU capture backend for this configuration)."
                    .to_string(),
            ),
            CaptureMode::Cpu => None,
            CaptureMode::Gpu => Some("GPU capture requested but not available".to_string()),
        }
    }

    /// Default CPU OnPaint pixel format advertised in the capability handshake.
    pub fn expected_pixel_format(&self) -> PixelFormat {
        PixelFormat::Bgra8
    }
}

/// Exact fallback reason emitted when the zero-delay AMD + CEF 156-159 guard trips.
pub const CEF_AMD_SHARED_TEXTURE_FALLBACK_REASON: &str =
    "CEF 156-159 shared-texture OSR allocation bug on AMD GPU (upstream CEF #4354); using CpuOnPaint";

/// Pinned CEF major version used by the parent/runtime for capture planning. Worker uses the
/// compile-time `cef::sys::CEF_VERSION_MAJOR` value, which must match this release pin.
pub const PINNED_CEF_MAJOR_FOR_CAPTURE: u32 = 158;

pub fn is_amd_gpu_vendor(gpu_strings: &[String]) -> bool {
    gpu_strings.iter().any(|gpu| {
        let upper = gpu.to_ascii_uppercase();
        upper.contains("AMD") || upper.contains("RADEON")
    })
}

/// Zero-delay `--capture-mode auto` guard for upstream CEF #4354: CEF 156-159 shared-texture OSR
/// frame allocation is broken on AMD/Radeon GPUs. Explicit `gpu` mode bypasses this guard so the
/// accelerated path can still be tested directly.
pub fn cef_amd_shared_texture_guard_reason(
    capture_mode: CaptureMode,
    cef_major: u32,
    gpu_strings: &[String],
) -> Option<&'static str> {
    if capture_mode == CaptureMode::Auto
        && (156..=159).contains(&cef_major)
        && is_amd_gpu_vendor(gpu_strings)
    {
        Some(CEF_AMD_SHARED_TEXTURE_FALLBACK_REASON)
    } else {
        None
    }
}

/// Capture-plan pixel format including the AMD + CEF 156-159 auto guard (forces Bgra8/CpuOnPaint
/// planning before SHM allocation so parent and worker agree without a 5-second probe).
pub fn planned_pixel_format_with_context(
    capture: &CaptureConfig,
    backend_is_gpu: bool,
    cef_major: u32,
    gpu_strings: &[String],
) -> PixelFormat {
    if cef_amd_shared_texture_guard_reason(capture.capture_mode, cef_major, gpu_strings).is_some() {
        return PixelFormat::Bgra8;
    }
    planned_pixel_format(capture, backend_is_gpu)
}

/// Returns true when the current OS GPU NV12 conversion path supports `width x height`.
/// Linux Vulkan and macOS Metal compute shaders pack 4x2 texel tiles (`width % 4 == 0`),
/// while Windows D3D11 VideoProcessor supports any even dimensions.
pub fn nv12_capture_dimensions_supported(width: u32, height: u32) -> bool {
    if width == 0 || height == 0 || !height.is_multiple_of(2) {
        return false;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        width.is_multiple_of(4)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        width.is_multiple_of(2)
    }
}

/// Dimension-aware capture pixel-format plan shared by parent orchestrator and worker.
///
/// - GPU capture uses `Nv12` when aligned for the platform's GPU conversion path.
/// - Opaque even-dimension CPU capture uses `Yuv420p` (converted via SIMD directly into SHM
///   inside the worker) to cut IPC/pipe bandwidth 2.67x and bypass FFmpeg `swscale`.
/// - Transparent or odd-dimension captures keep `Bgra8`.
pub fn planned_pixel_format_for_job(
    capture: &CaptureConfig,
    backend_is_gpu: bool,
    width: u32,
    height: u32,
    cef_major: u32,
    gpu_strings: &[String],
) -> PixelFormat {
    let planned =
        planned_pixel_format_with_context(capture, backend_is_gpu, cef_major, gpu_strings);
    let resolved =
        if planned == PixelFormat::Nv12 && !nv12_capture_dimensions_supported(width, height) {
            PixelFormat::Bgra8
        } else {
            planned
        };
    if resolved == PixelFormat::Bgra8
        && !capture.transparent
        && width > 0
        && height > 0
        && width.is_multiple_of(2)
        && height.is_multiple_of(2)
    {
        PixelFormat::Yuv420p
    } else {
        resolved
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureBackendKind {
    CpuOnPaint,
    WinD3D11,
    LinuxDmaBuf,
    MacIoSurface,
}

impl CaptureBackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CpuOnPaint => "cpu-onpaint",
            Self::WinD3D11 => "win-d3d11",
            Self::LinuxDmaBuf => "linux-dmabuf",
            Self::MacIoSurface => "mac-iosurface",
        }
    }
}

/// Selects the planned capture backend for the current OS and backend family before probing.
pub fn selected_capture_backend_kind(
    capture: &CaptureConfig,
    backend_is_gpu: bool,
) -> CaptureBackendKind {
    if capture.capture_mode == CaptureMode::Cpu || !backend_is_gpu {
        return CaptureBackendKind::CpuOnPaint;
    }
    #[cfg(target_os = "windows")]
    {
        CaptureBackendKind::WinD3D11
    }
    #[cfg(target_os = "linux")]
    {
        CaptureBackendKind::LinuxDmaBuf
    }
    #[cfg(target_os = "macos")]
    {
        CaptureBackendKind::MacIoSurface
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        CaptureBackendKind::CpuOnPaint
    }
}

/// Resolves the effective backend after probe result. In `gpu` mode an unavailable GPU backend is
/// a fail-fast signal (`Err`), while `auto` falls back to CpuOnPaint with a fallback reason.
pub fn resolve_capture_backend_after_probe(
    capture: &CaptureConfig,
    backend_is_gpu: bool,
    gpu_available: bool,
) -> Result<(CaptureBackendKind, Option<String>), String> {
    let planned = selected_capture_backend_kind(capture, backend_is_gpu);
    if planned == CaptureBackendKind::CpuOnPaint {
        return Ok((CaptureBackendKind::CpuOnPaint, capture.fallback_reason()));
    }
    if gpu_available {
        Ok((planned, None))
    } else if capture.capture_mode == CaptureMode::Gpu {
        Err(format!(
            "{} capture backend is unavailable on this host.",
            planned.as_str()
        ))
    } else {
        Ok((
            CaptureBackendKind::CpuOnPaint,
            Some(format!(
                "{} unavailable; Auto resolved to CpuOnPaint.",
                planned.as_str()
            )),
        ))
    }
}

pub fn planned_pixel_format(capture: &CaptureConfig, backend_is_gpu: bool) -> PixelFormat {
    #[cfg(target_os = "windows")]
    if backend_is_gpu && capture.capture_mode != CaptureMode::Cpu && !capture.transparent {
        return PixelFormat::Nv12;
    }
    #[cfg(target_os = "linux")]
    if backend_is_gpu
        && capture.capture_mode != CaptureMode::Cpu
        && !capture.transparent
        && std::path::Path::new("/dev/dri").is_dir()
    {
        return PixelFormat::Nv12;
    }
    #[cfg(target_os = "macos")]
    if backend_is_gpu && capture.capture_mode != CaptureMode::Cpu && !capture.transparent {
        return PixelFormat::Nv12;
    }
    let _ = backend_is_gpu;
    capture.expected_pixel_format()
}

#[cfg(test)]
mod capture_selection_tests {
    use super::*;

    #[test]
    fn planned_pixel_format_selection_and_backend_kind_fallback_logic() {
        let cfg = CaptureConfig {
            transparent: false,
            ..Default::default()
        };
        let kind = selected_capture_backend_kind(&cfg, true);
        #[cfg(target_os = "macos")]
        assert_eq!(kind, CaptureBackendKind::MacIoSurface);
        #[cfg(target_os = "linux")]
        assert_eq!(kind, CaptureBackendKind::LinuxDmaBuf);
        #[cfg(target_os = "windows")]
        assert_eq!(kind, CaptureBackendKind::WinD3D11);

        #[cfg(target_os = "macos")]
        assert_eq!(planned_pixel_format(&cfg, true), PixelFormat::Nv12);
        let mut transparent = cfg.clone();
        transparent.transparent = true;
        assert_eq!(planned_pixel_format(&transparent, true), PixelFormat::Bgra8);
        let mut cpu = cfg.clone();
        cpu.capture_mode = CaptureMode::Cpu;
        assert_eq!(planned_pixel_format(&cpu, true), PixelFormat::Bgra8);
        assert_eq!(
            selected_capture_backend_kind(&cpu, true),
            CaptureBackendKind::CpuOnPaint
        );

        // Auto probes gracefully; gpu mode fails fast when probe reports unavailable.
        let (auto_kind, auto_reason) =
            resolve_capture_backend_after_probe(&cfg, true, false).unwrap();
        assert_eq!(auto_kind, CaptureBackendKind::CpuOnPaint);
        assert!(auto_reason.unwrap().contains("Auto resolved"));
        let mut gpu = cfg.clone();
        gpu.capture_mode = CaptureMode::Gpu;
        let err = resolve_capture_backend_after_probe(&gpu, true, false).unwrap_err();
        assert!(err.contains("unavailable"));
        let (ok_kind, reason) = resolve_capture_backend_after_probe(&gpu, true, true).unwrap();
        assert_eq!(ok_kind, kind);
        assert!(reason.is_none());
    }
}

#[cfg(test)]
mod amd_cef_guard_tests {
    use super::*;

    fn gpu(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn amd_cef_158_auto_immediately_falls_back_to_cpu_onpaint() {
        let amd = gpu(&["AMD Radeon(TM) Graphics", "AMD Radeon 610M"]);
        let reason = cef_amd_shared_texture_guard_reason(CaptureMode::Auto, 158, &amd);
        assert_eq!(
            reason,
            Some("CEF 156-159 shared-texture OSR allocation bug on AMD GPU (upstream CEF #4354); using CpuOnPaint")
        );
        let caps = cef_amd_guard_fallback_caps(1280, 720, 158, &amd).expect("guard caps");
        assert_eq!(caps.backend, "cpu-onpaint");
        assert_eq!(caps.pix_fmt, PixelFormat::Bgra8);
        assert_eq!(caps.frame_bytes, 1280 * 720 * 4);
        assert!(caps.begin_frame_active);
        assert_eq!(caps.fallback_reason.as_deref(), reason);
        assert!(caps
            .fallback_reason
            .as_deref()
            .unwrap()
            .contains("CEF #4354"));
        assert!(cef_amd_guard_fallback_caps(1280, 720, 160, &amd).is_none());
        let cfg = CaptureConfig::default();
        assert_eq!(
            planned_pixel_format_with_context(&cfg, true, 158, &amd),
            PixelFormat::Bgra8
        );
        // Every CEF major in the affected range trips; 155 and 160 do not.
        for major in 156..=159 {
            assert!(cef_amd_shared_texture_guard_reason(CaptureMode::Auto, major, &amd).is_some());
        }
        assert!(cef_amd_shared_texture_guard_reason(CaptureMode::Auto, 155, &amd).is_none());
        assert!(cef_amd_shared_texture_guard_reason(CaptureMode::Auto, 160, &amd).is_none());
    }

    #[test]
    fn amd_cef_160_auto_allows_accelerated_capture() {
        let amd = gpu(&["AMD Radeon 610M"]);
        assert_eq!(
            cef_amd_shared_texture_guard_reason(CaptureMode::Auto, 160, &amd),
            None
        );
        // No forced Bgra8 override: falls through to normal planned format for this host.
        assert_eq!(
            planned_pixel_format_with_context(&CaptureConfig::default(), true, 160, &amd),
            planned_pixel_format(&CaptureConfig::default(), true)
        );
    }

    #[test]
    fn nvidia_and_intel_cef_158_auto_allow_accelerated_capture() {
        for vendor in [
            gpu(&["NVIDIA GeForce RTX 4060 Laptop GPU"]),
            gpu(&["Intel(R) UHD Graphics"]),
        ] {
            assert_eq!(
                cef_amd_shared_texture_guard_reason(CaptureMode::Auto, 158, &vendor),
                None
            );
        }
    }

    #[test]
    fn amd_cef_158_gpu_mode_stays_strict_and_attempts_accelerated_capture() {
        let amd = gpu(&["AMD Radeon 610M"]);
        assert_eq!(
            cef_amd_shared_texture_guard_reason(CaptureMode::Gpu, 158, &amd),
            None
        );
        let cfg = CaptureConfig {
            capture_mode: CaptureMode::Gpu,
            ..CaptureConfig::default()
        };
        assert_eq!(
            planned_pixel_format_with_context(&cfg, true, 158, &amd),
            planned_pixel_format(&cfg, true)
        );
    }

    #[test]
    fn planned_pixel_format_for_job_checks_nv12_dimension_alignment() {
        let nvidia = gpu(&["NVIDIA GeForce RTX 4060"]);
        let cfg = CaptureConfig::default();

        assert!(nv12_capture_dimensions_supported(1280, 720));
        assert!(nv12_capture_dimensions_supported(1920, 1080));
        assert!(!nv12_capture_dimensions_supported(0, 720));
        assert!(!nv12_capture_dimensions_supported(1280, 721));

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            // 854x480 is even, but 854 % 4 != 0 so 4x2 tile NV12 compute shaders cannot run;
            // opaque CPU capture upgrades to planar Yuv420p.
            assert!(!nv12_capture_dimensions_supported(854, 480));
            assert_eq!(
                planned_pixel_format_for_job(&cfg, true, 854, 480, 158, &nvidia),
                PixelFormat::Yuv420p
            );
            let transparent = CaptureConfig {
                transparent: true,
                ..cfg.clone()
            };
            assert_eq!(
                planned_pixel_format_for_job(&transparent, true, 854, 480, 158, &nvidia),
                PixelFormat::Bgra8
            );
        }
        #[cfg(target_os = "windows")]
        {
            assert!(nv12_capture_dimensions_supported(854, 480));
            assert_eq!(
                planned_pixel_format_for_job(&cfg, true, 854, 480, 158, &nvidia),
                PixelFormat::Nv12
            );
        }
        let expected_1280 = match planned_pixel_format_with_context(&cfg, true, 158, &nvidia) {
            PixelFormat::Bgra8 => PixelFormat::Yuv420p,
            other => other,
        };
        assert_eq!(
            planned_pixel_format_for_job(&cfg, true, 1280, 720, 158, &nvidia),
            expected_1280
        );
    }
}
