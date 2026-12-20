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
    #[default]
    Bgra8,
    Rgba8,
}

impl PixelFormat {
    pub const fn bytes_per_pixel_numerator(self) -> usize {
        match self {
            Self::Nv12 => 3,
            Self::Bgra8 | Self::Rgba8 => 8,
        }
    }

    pub const fn bytes_per_pixel_denominator(self) -> usize {
        match self {
            Self::Nv12 => 2,
            Self::Bgra8 | Self::Rgba8 => 2,
        }
    }

    /// Byte size of one frame slot for this format (`W*H*3/2` for NV12, `W*H*4` for BGRA/RGBA).
    pub fn frame_bytes(self, width: u32, height: u32) -> Option<usize> {
        let pixels = (width as usize).checked_mul(height as usize)?;
        match self {
            Self::Nv12 => pixels.checked_mul(3).map(|bytes| bytes / 2),
            Self::Bgra8 | Self::Rgba8 => pixels.checked_mul(4),
        }
    }

    pub const fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::Bgra8 => "bgra",
            Self::Rgba8 => "rgba",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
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
    /// PR 1 resolves Auto to the existing CPU OnPaint backend until OS GPU capture lands.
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

    /// Pixel format the PR 1 CPU OnPaint worker advertises in its capability handshake.
    pub fn expected_pixel_format(&self) -> PixelFormat {
        PixelFormat::Bgra8
    }
}

/// Planned capture pixel format for a render backend on the current OS. PR 2 Windows GPU capture
/// uses NV12 for opaque output and BGRA8 for transparent output; other paths remain BGRA8.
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
