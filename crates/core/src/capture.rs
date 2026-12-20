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
    let _ = backend_is_gpu;
    capture.expected_pixel_format()
}
