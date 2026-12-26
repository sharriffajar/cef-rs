use crate::error::{ErrorCode, RenderResult, StructuredError};
use crate::security::SecurityPolicy;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

fn invalid_arg(message: impl Into<String>, hint: impl Into<String>) -> StructuredError {
    StructuredError::new(ErrorCode::InvalidArguments, message, hint, false)
}

/// Multi-process chunked CPU rendering scales cleanly across physical cores up to the L3 cache
/// working-set knee (~8-9 concurrent Chromium workers).
const CPU_SWIFTSHADER_MIN_WORKERS: usize = 1;
const CPU_SWIFTSHADER_MAX_AUTO_WORKERS: usize = 9;

/// Default worker count for the default backend (`cpu-swiftshader`).
pub fn default_workers() -> usize {
    default_workers_for_backend(RenderBackend::CpuSwiftShader)
}

/// Backend-aware default worker count: CPU rendering scales to ~75% of logical cores (capped at 9
/// to stay below L3 cache thrashing), while GPU backends scale up to 12 logical workers across
/// multi-process GPU pools.
pub fn default_workers_for_backend(backend: RenderBackend) -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    if backend.is_gpu() {
        cores.clamp(1, 12)
    } else {
        ((cores * 3) / 4).clamp(
            CPU_SWIFTSHADER_MIN_WORKERS,
            CPU_SWIFTSHADER_MAX_AUTO_WORKERS,
        )
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenderBackend {
    #[default]
    #[serde(rename = "cpu-swiftshader")]
    CpuSwiftShader,
    #[serde(rename = "gpu-vulkan")]
    GpuVulkan,
    #[serde(rename = "gpu-egl")]
    GpuEgl,
    #[serde(rename = "gpu-d3d11")]
    GpuD3d11,
    #[serde(rename = "gpu-metal")]
    GpuMetal,
}

impl RenderBackend {
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::CpuSwiftShader => "cpu-swiftshader",
            Self::GpuVulkan => "gpu-vulkan",
            Self::GpuEgl => "gpu-egl",
            Self::GpuD3d11 => "gpu-d3d11",
            Self::GpuMetal => "gpu-metal",
        }
    }

    pub fn is_gpu(self) -> bool {
        !matches!(self, Self::CpuSwiftShader)
    }
}

impl fmt::Display for RenderBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire_name())
    }
}

impl FromStr for RenderBackend {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "cpu-swiftshader" => Ok(Self::CpuSwiftShader),
            "gpu-vulkan" => Ok(Self::GpuVulkan),
            "gpu-egl" => Ok(Self::GpuEgl),
            "gpu-d3d11" => Ok(Self::GpuD3d11),
            "gpu-metal" => Ok(Self::GpuMetal),
            other => Err(format!(
                "Invalid backend '{other}'. Expected one of: cpu-swiftshader, gpu-vulkan, gpu-egl, gpu-d3d11, gpu-metal."
            )),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderPreset {
    Ultrafast,
    Superfast,
    Veryfast,
    Faster,
    #[default]
    Fast,
    Medium,
    Slow,
}

impl EncoderPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ultrafast => "ultrafast",
            Self::Superfast => "superfast",
            Self::Veryfast => "veryfast",
            Self::Faster => "faster",
            Self::Fast => "fast",
            Self::Medium => "medium",
            Self::Slow => "slow",
        }
    }
}

impl fmt::Display for EncoderPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EncoderPreset {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ultrafast" => Ok(Self::Ultrafast),
            "superfast" => Ok(Self::Superfast),
            "veryfast" => Ok(Self::Veryfast),
            "faster" => Ok(Self::Faster),
            "fast" => Ok(Self::Fast),
            "medium" => Ok(Self::Medium),
            "slow" => Ok(Self::Slow),
            other => Err(format!(
                "Invalid preset '{other}'. Expected one of: ultrafast, superfast, veryfast, faster, fast, medium, slow."
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodingConfig {
    pub crf: u8,
    pub preset: EncoderPreset,
}

impl Default for EncodingConfig {
    fn default() -> Self {
        Self {
            crf: 18,
            preset: EncoderPreset::Fast,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewJob {
    pub url: String,
    pub frames: Vec<u32>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub total_frames: Option<u32>,
    pub backend: RenderBackend,
    pub output_path: PathBuf,
    pub frame_timeout_ms: u64,
    pub overwrite: bool,
    pub no_bridge: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderJob {
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub total_frames: u32,
    pub backend: RenderBackend,
    pub output_path: PathBuf,
    pub audio_path: Option<PathBuf>,
    pub workers: usize,
    pub encoding: EncodingConfig,
    pub frame_timeout_ms: u64,
    pub overwrite: bool,
}

pub fn expand_preview_paths(output_path: &Path, frames: &[u32]) -> Vec<PathBuf> {
    let raw = output_path.to_string_lossy();
    if raw.contains("{frame}") {
        return frames
            .iter()
            .map(|f| PathBuf::from(raw.replace("{frame}", &format!("{f:06}"))))
            .collect();
    }
    if frames.len() <= 1 {
        return frames.iter().map(|_| output_path.to_path_buf()).collect();
    }
    let is_png = output_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if is_png {
        let parent = output_path.parent().unwrap_or_else(|| Path::new(""));
        let stem = output_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("frame");
        frames
            .iter()
            .map(|f| parent.join(format!("{stem}_{f:06}.png")))
            .collect()
    } else {
        frames
            .iter()
            .map(|f| output_path.join(format!("frame_{f:06}.png")))
            .collect()
    }
}

fn validate_common(width: u32, height: u32, fps: u32, frame_timeout_ms: u64) -> RenderResult<()> {
    if !(16..=7680).contains(&width) || !(16..=7680).contains(&height) {
        return Err(invalid_arg(
            format!("Invalid dimensions {width}x{height}; both width and height must be within 16..=7680."),
            "Pass even dimensions between 16 and 7680 (for example, 1920x1080).",
        ));
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(invalid_arg(
            format!("Dimensions {width}x{height} must be even for yuv420p compatibility."),
            "Adjust --width and --height so both values are divisible by 2.",
        ));
    }
    if !(1..=240).contains(&fps) {
        return Err(invalid_arg(
            format!("Invalid fps {fps}; must be within 1..=240."),
            "Pass an integer frame rate between 1 and 240 (for example, 30 or 60).",
        ));
    }
    if !(1_000..=300_000).contains(&frame_timeout_ms) {
        return Err(invalid_arg(
            format!("Invalid frame_timeout_ms {frame_timeout_ms}; must be within 1000..=300000."),
            "Set --frame-timeout-ms between 1000 and 300000 milliseconds.",
        ));
    }
    Ok(())
}

impl PreviewJob {
    pub fn validate(&self, policy: &SecurityPolicy) -> RenderResult<Vec<PathBuf>> {
        validate_common(self.width, self.height, self.fps, self.frame_timeout_ms)?;
        if self.frames.is_empty() || self.frames.len() > 64 {
            return Err(invalid_arg(
                format!(
                    "Preview frames count {} is invalid; must contain 1..=64 frame indices.",
                    self.frames.len()
                ),
                "Provide between 1 and 64 --frame indices.",
            ));
        }
        if let Some(total) = self.total_frames {
            if !(1..=1_000_000).contains(&total) {
                return Err(invalid_arg(
                    format!("Invalid total_frames {total}; must be within 1..=1000000."),
                    "Pass a valid --total-frames value.",
                ));
            }
            if let Some(&frame) = self.frames.iter().find(|&&f| f >= total) {
                return Err(invalid_arg(
                    format!("Requested frame {frame} is out of bounds for total_frames {total}."),
                    "Ensure every requested frame satisfies 0 <= frame < total_frames.",
                ));
            }
        }
        policy.validate_url(&self.url)?;

        let expanded = expand_preview_paths(&self.output_path, &self.frames);
        let mut seen = HashSet::with_capacity(expanded.len());
        let mut validated = Vec::with_capacity(expanded.len());
        for path in expanded {
            let resolved = policy.validate_output_path(&path)?;
            if !seen.insert(resolved.clone()) {
                return Err(invalid_arg(
                    format!(
                        "Duplicate preview output path '{}' (duplicate frame indices).",
                        resolved.display()
                    ),
                    "Pass unique --frame indices so preview files do not overwrite each other.",
                ));
            }
            if !self.overwrite && resolved.exists() {
                return Err(invalid_arg(
                    format!("Output file '{}' already exists.", resolved.display()),
                    "Pass --overwrite (or overwrite: true) to replace existing output files.",
                ));
            }
            validated.push(resolved);
        }
        Ok(validated)
    }
}

impl RenderJob {
    pub fn validate(&self, policy: &SecurityPolicy) -> RenderResult<PathBuf> {
        validate_common(self.width, self.height, self.fps, self.frame_timeout_ms)?;
        if !(1..=1_000_000).contains(&self.total_frames) {
            return Err(invalid_arg(
                format!(
                    "Invalid total_frames {}; must be within 1..=1000000.",
                    self.total_frames
                ),
                "Pass --total-frames between 1 and 1000000.",
            ));
        }
        if !(1..=64).contains(&self.workers) {
            return Err(invalid_arg(
                format!("Invalid workers {}; must be within 1..=64.", self.workers),
                "Pass --workers between 1 and 64.",
            ));
        }
        if self.encoding.crf > 51 {
            return Err(invalid_arg(
                format!("Invalid CRF {}; must be within 0..=51.", self.encoding.crf),
                "Pass --crf between 0 (lossless) and 51 (lowest quality). Default is 18.",
            ));
        }
        policy.validate_url(&self.url)?;
        if let Some(audio) = &self.audio_path {
            policy.validate_existing_input_path(audio)?;
        }
        let resolved = policy.validate_output_path(&self.output_path)?;
        if !self.overwrite && resolved.exists() {
            return Err(invalid_arg(
                format!("Output file '{}' already exists.", resolved.display()),
                "Pass --overwrite (or overwrite: true) to replace existing output files.",
            ));
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_workers_is_backend_aware() {
        assert_eq!(
            default_workers(),
            default_workers_for_backend(RenderBackend::CpuSwiftShader)
        );
        let cpu = default_workers_for_backend(RenderBackend::CpuSwiftShader);
        assert!((CPU_SWIFTSHADER_MIN_WORKERS..=CPU_SWIFTSHADER_MAX_AUTO_WORKERS).contains(&cpu));
        for backend in [
            RenderBackend::GpuVulkan,
            RenderBackend::GpuEgl,
            RenderBackend::GpuD3d11,
            RenderBackend::GpuMetal,
        ] {
            assert!(default_workers_for_backend(backend) >= 1);
        }
    }
}
