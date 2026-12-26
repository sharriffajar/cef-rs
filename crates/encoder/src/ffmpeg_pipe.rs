use cef_rs_core::{
    AlphaCodec, EncoderPreset, EncodingConfig, ErrorCode, FrameSink, PixelFormat, RenderResult,
    StructuredError,
};
use std::collections::VecDeque;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const STDERR_RING_LIMIT_BYTES: usize = 16 * 1024;
/// Small stdin buffer: full BGRA frames are larger than this, so `BufWriter` bypasses the
/// buffer and writes them straight to the pipe instead of copying each frame twice.
const STDIN_BUF_CAP_BYTES: usize = 64 * 1024;
static HW_ENCODER_CACHE: OnceLock<Option<HwEncoder>> = OnceLock::new();
static NEXT_TEMP_NONCE: AtomicU64 = AtomicU64::new(1);
const HW_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_FFMPEG_FINISH_TIMEOUT: Duration = Duration::from_secs(60);

fn enc_err(
    code: ErrorCode,
    msg: impl Into<String>,
    hint: impl Into<String>,
    retryable: bool,
    frame: Option<u32>,
) -> StructuredError {
    StructuredError::new(code, msg, hint, retryable).with_failed_frame(frame)
}

/// Hardware H.264 encoders auto-probed in platform priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwEncoder {
    Nvenc,
    Vaapi,
    Amf,
    Qsv,
    VideoToolbox,
}

impl HwEncoder {
    pub const ALL: [HwEncoder; 5] = [
        Self::Nvenc,
        Self::Vaapi,
        Self::Amf,
        Self::Qsv,
        Self::VideoToolbox,
    ];

    pub const fn short_name(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Vaapi => "vaapi",
            Self::Amf => "amf",
            Self::Qsv => "qsv",
            Self::VideoToolbox => "videotoolbox",
        }
    }

    pub const fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Vaapi => "h264_vaapi",
            Self::Amf => "h264_amf",
            Self::Qsv => "h264_qsv",
            Self::VideoToolbox => "h264_videotoolbox",
        }
    }

    pub fn from_override(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "nvenc" | "h264_nvenc" => Some(Self::Nvenc),
            "vaapi" | "h264_vaapi" => Some(Self::Vaapi),
            "amf" | "h264_amf" => Some(Self::Amf),
            "qsv" | "h264_qsv" => Some(Self::Qsv),
            "videotoolbox" | "h264_videotoolbox" => Some(Self::VideoToolbox),
            _ => None,
        }
    }
}

/// Parsed `CEF_RS_HW_ENCODER` override. Unknown values fall back to `Auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwEncoderPreference {
    Auto,
    Off,
    Explicit(HwEncoder),
}

pub fn parse_hw_encoder_override(value: Option<&str>) -> HwEncoderPreference {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return HwEncoderPreference::Auto;
    };
    match raw.to_ascii_lowercase().as_str() {
        "auto" => HwEncoderPreference::Auto,
        "off" | "none" | "disabled" => HwEncoderPreference::Off,
        other => HwEncoder::from_override(other)
            .map(HwEncoderPreference::Explicit)
            .unwrap_or(HwEncoderPreference::Auto),
    }
}

pub fn configured_hw_encoder_preference() -> HwEncoderPreference {
    parse_hw_encoder_override(std::env::var("CEF_RS_HW_ENCODER").ok().as_deref())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderOs {
    Linux,
    Windows,
    MacOs,
    Other,
}

/// Platform-specific hardware encoder priority. The final fallback is always `libx264`.
pub fn encoder_priority_for_os(os: EncoderOs) -> &'static [HwEncoder] {
    match os {
        EncoderOs::Linux => &[HwEncoder::Nvenc, HwEncoder::Vaapi, HwEncoder::Qsv],
        EncoderOs::Windows => &[HwEncoder::Nvenc, HwEncoder::Amf, HwEncoder::Qsv],
        EncoderOs::MacOs => &[HwEncoder::VideoToolbox],
        EncoderOs::Other => &[],
    }
}

fn current_encoder_os() -> EncoderOs {
    if cfg!(target_os = "linux") {
        EncoderOs::Linux
    } else if cfg!(target_os = "windows") {
        EncoderOs::Windows
    } else if cfg!(target_os = "macos") {
        EncoderOs::MacOs
    } else {
        EncoderOs::Other
    }
}

/// Reorders the platform encoder candidates so encoders matching the detected GPU vendor are
/// probed first. Vendor strings are matched case-insensitively (`AMD`/`Radeon`, `NVIDIA`, `Intel`).
pub fn prioritized_hw_encoders_for_os_and_gpus(
    os: EncoderOs,
    gpu_strings: &[String],
) -> Vec<HwEncoder> {
    let defaults = encoder_priority_for_os(os);
    let contains = |needles: &[&str]| {
        gpu_strings.iter().any(|gpu| {
            let upper = gpu.to_ascii_uppercase();
            needles.iter().any(|needle| upper.contains(needle))
        })
    };
    let has_nvidia = contains(&["NVIDIA"]);
    let has_amd = contains(&["AMD", "RADEON"]);
    let has_intel = contains(&["INTEL"]);

    let mut preferred: Vec<HwEncoder> = Vec::with_capacity(defaults.len());
    let mut push_if_supported = |encoder: HwEncoder, supported: bool| {
        if supported && defaults.contains(&encoder) && !preferred.contains(&encoder) {
            preferred.push(encoder);
        }
    };
    match os {
        EncoderOs::Windows => {
            push_if_supported(HwEncoder::Nvenc, has_nvidia);
            push_if_supported(HwEncoder::Amf, has_amd);
            push_if_supported(HwEncoder::Qsv, has_intel);
        }
        EncoderOs::Linux => {
            push_if_supported(HwEncoder::Nvenc, has_nvidia);
            push_if_supported(HwEncoder::Vaapi, has_amd);
            push_if_supported(HwEncoder::Qsv, has_intel);
        }
        EncoderOs::MacOs | EncoderOs::Other => {}
    }
    for encoder in defaults {
        if !preferred.contains(encoder) {
            preferred.push(*encoder);
        }
    }
    preferred
}

pub fn candidate_hw_encoders_for_gpu_strings(
    os: EncoderOs,
    preference: HwEncoderPreference,
    gpu_strings: &[String],
) -> Vec<HwEncoder> {
    match preference {
        HwEncoderPreference::Auto => prioritized_hw_encoders_for_os_and_gpus(os, gpu_strings),
        HwEncoderPreference::Off => Vec::new(),
        HwEncoderPreference::Explicit(encoder) => vec![encoder],
    }
}

pub fn candidate_hw_encoders(preference: HwEncoderPreference) -> Vec<HwEncoder> {
    candidate_hw_encoders_for_gpu_strings(current_encoder_os(), preference, &[])
}

/// Filters DXGI adapter descriptions, dropping software renderers (such as Microsoft Basic
/// Render Driver) and deduplicating names while preserving DXGI primary-adapter order.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn filter_dxgi_adapter_names(entries: &[(String, bool)]) -> Vec<String> {
    let mut out = Vec::new();
    for (name, is_software) in entries {
        if *is_software {
            continue;
        }
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn detect_gpu_vendor_strings_uncached() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
        };
        let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
            return Vec::new();
        };
        let mut raw = Vec::new();
        let mut idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            idx = idx.saturating_add(1);
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                let end = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..end]);
                let is_software = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
                raw.push((name, is_software));
            }
        }
        filter_dxgi_adapter_names(&raw)
    }
    #[cfg(target_os = "macos")]
    {
        vec!["Apple Silicon GPU (Metal)".to_string()]
    }
    #[cfg(target_os = "linux")]
    {
        let mut strings: Vec<String> = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
            for entry in entries.flatten() {
                let path = entry.path().join("device/vendor");
                let Ok(vendor) = std::fs::read_to_string(path) else {
                    continue;
                };
                let vendor = vendor.trim().to_ascii_lowercase();
                let label = match vendor.as_str() {
                    "0x1002" => "AMD Radeon",
                    "0x10de" => "NVIDIA",
                    "0x8086" => "Intel",
                    _ => continue,
                };
                if !strings.iter().any(|existing| existing == label) {
                    strings.push(label.to_string());
                }
            }
        }
        if Path::new("/dev/nvidia0").exists() && !strings.iter().any(|s| s == "NVIDIA") {
            strings.push("NVIDIA".to_string());
        }
        strings
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// Detected GPU vendor/name strings for this host, cached once per process. On Windows this
/// enumerates hardware DXGI adapters natively via `IDXGIFactory1::EnumAdapters1` (excluding
/// software renderers), on macOS it reports the Apple Silicon Metal GPU, and on Linux it maps
/// DRM PCI vendor IDs plus `/dev/nvidia0`.
pub fn detect_gpu_vendor_strings() -> &'static [String] {
    static GPU_VENDOR_STRINGS: OnceLock<Vec<String>> = OnceLock::new();
    GPU_VENDOR_STRINGS.get_or_init(detect_gpu_vendor_strings_uncached)
}

fn select_hw_encoder_with_candidates<F>(
    candidates: Vec<HwEncoder>,
    mut probe: F,
) -> Option<HwEncoder>
where
    F: FnMut(HwEncoder) -> bool,
{
    candidates.into_iter().find(|&encoder| probe(encoder))
}

#[cfg(test)]
fn select_hw_encoder_with<F>(preference: HwEncoderPreference, probe: F) -> Option<HwEncoder>
where
    F: FnMut(HwEncoder) -> bool,
{
    select_hw_encoder_with_candidates(candidate_hw_encoders(preference), probe)
}

/// Returns true when any Linux/WSL2 GPU device node exists under `dev_root`:
/// `/dev/nvidia*`, `/dev/nvidiactl`, `/dev/dri/renderD*`, or `/dev/dxg`.
fn gpu_device_nodes_present_in(dev_root: &Path) -> bool {
    if (0..16).any(|idx| dev_root.join(format!("nvidia{idx}")).exists()) {
        return true;
    }
    if dev_root.join("nvidiactl").exists() || dev_root.join("dxg").exists() {
        return true;
    }
    std::fs::read_dir(dev_root.join("dri"))
        .ok()
        .is_some_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
        })
}

fn linux_gpu_device_nodes_present() -> bool {
    if let Some(override_path) = std::env::var_os("CEF_RS_VAAPI_DEVICE") {
        let path = PathBuf::from(override_path);
        if !path.as_os_str().is_empty() && path.exists() {
            return true;
        }
    }
    gpu_device_nodes_present_in(Path::new("/dev"))
}

/// First usable DRM render node for VAAPI, or `CEF_RS_VAAPI_DEVICE` when set.
pub fn detect_vaapi_device() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os("CEF_RS_VAAPI_DEVICE") {
        let path = PathBuf::from(override_path);
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    (128..136)
        .map(|idx| PathBuf::from(format!("/dev/dri/renderD{idx}")))
        .find(|path| path.exists())
}

fn ffmpeg_encoder_listing() -> String {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default()
}

fn encoder_is_listed(listing: &str, encoder: HwEncoder) -> bool {
    listing.lines().any(|line| {
        line.split_whitespace()
            .any(|token| token == encoder.ffmpeg_name())
    })
}

fn run_probe_with_timeout(cmd: &mut Command, timeout: Duration) -> bool {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Frame size for active probe. 64x64 is below NVENC's minimum supported dimension; 256x256
/// satisfies every supported hardware encoder's minimum size.
pub const HW_PROBE_FRAME_SIZE: &str = "256x256";

/// Pure argument builder for the active 1-frame encode probe (lavfi -> null), kept separate from
/// process execution so every vendor branch can be unit-tested on any host.
fn probe_command_args(encoder: HwEncoder, vaapi_device: Option<&Path>) -> Option<Vec<String>> {
    let mut args = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if encoder == HwEncoder::Vaapi {
        let device = vaapi_device?;
        args.push("-vaapi_device".into());
        args.push(device.to_string_lossy().into_owned());
    }
    args.extend([
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("color=c=black:s={HW_PROBE_FRAME_SIZE}:r=30"),
        "-frames:v".into(),
        "1".into(),
    ]);
    match encoder {
        HwEncoder::Nvenc => args.extend([
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-c:v".into(),
            "h264_nvenc".into(),
            "-f".into(),
            "null".into(),
            "-".into(),
        ]),
        HwEncoder::Vaapi => args.extend([
            "-vf".into(),
            "format=nv12,hwupload".into(),
            "-c:v".into(),
            "h264_vaapi".into(),
            "-f".into(),
            "null".into(),
            "-".into(),
        ]),
        HwEncoder::Amf => args.extend([
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-c:v".into(),
            "h264_amf".into(),
            "-f".into(),
            "null".into(),
            "-".into(),
        ]),
        HwEncoder::Qsv => args.extend([
            "-vf".into(),
            "format=nv12".into(),
            "-c:v".into(),
            "h264_qsv".into(),
            "-f".into(),
            "null".into(),
            "-".into(),
        ]),
        HwEncoder::VideoToolbox => args.extend([
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-c:v".into(),
            "h264_videotoolbox".into(),
            "-f".into(),
            "null".into(),
            "-".into(),
        ]),
    }
    Some(args)
}

/// Active 1-frame encode probe (lavfi -> null) so a stale `-encoders` listing or broken driver
/// cannot be mistaken for a usable hardware encoder.
fn probe_encoder_actively(encoder: HwEncoder, vaapi_device: Option<&Path>) -> bool {
    let Some(args) = probe_command_args(encoder, vaapi_device) else {
        return false;
    };
    let mut cmd = Command::new("ffmpeg");
    cmd.args(args);
    run_probe_with_timeout(&mut cmd, HW_PROBE_TIMEOUT)
}

fn detect_hw_encoder_uncached() -> Option<HwEncoder> {
    let preference = configured_hw_encoder_preference();
    let candidates = candidate_hw_encoders_for_gpu_strings(
        current_encoder_os(),
        preference,
        detect_gpu_vendor_strings(),
    );
    if candidates.is_empty() {
        return None;
    }
    // On a GPU-less Linux host/container there is nothing for an active encode probe to bind to;
    // skip spawning ffmpeg probes so `doctor --json` stays fast without CEF_RS_HW_ENCODER=off.
    if cfg!(target_os = "linux") && !linux_gpu_device_nodes_present() {
        return None;
    }
    let listing = ffmpeg_encoder_listing();
    if listing.is_empty() {
        return None;
    }
    let vaapi_device = detect_vaapi_device();
    select_hw_encoder_with_candidates(candidates, |encoder| {
        encoder_is_listed(&listing, encoder)
            && probe_encoder_actively(encoder, vaapi_device.as_deref())
    })
}

/// Independently verifies one hardware encoder via FFmpeg's encoder listing plus the active
/// 256x256 encode probe, without touching the cached process-wide auto-detection result.
pub fn probe_hw_encoder(encoder: HwEncoder) -> bool {
    let listing = ffmpeg_encoder_listing();
    if listing.is_empty() || !encoder_is_listed(&listing, encoder) {
        return false;
    }
    let vaapi_device = if encoder == HwEncoder::Vaapi {
        detect_vaapi_device()
    } else {
        None
    };
    probe_encoder_actively(encoder, vaapi_device.as_deref())
}

/// Active-probed hardware encoder for this process (cached in a `OnceLock`), or `None` for
/// `libx264` fallback. Honors `CEF_RS_HW_ENCODER=auto|off|nvenc|vaapi|amf|qsv|videotoolbox`.
pub fn detected_hw_encoder() -> Option<HwEncoder> {
    *HW_ENCODER_CACHE.get_or_init(detect_hw_encoder_uncached)
}

pub fn detected_hw_encoder_name() -> Option<&'static str> {
    detected_hw_encoder().map(HwEncoder::ffmpeg_name)
}

fn nvenc_preset(preset: EncoderPreset) -> &'static str {
    match preset {
        EncoderPreset::Ultrafast => "p1",
        EncoderPreset::Superfast | EncoderPreset::Veryfast => "p2",
        EncoderPreset::Faster => "p3",
        EncoderPreset::Fast => "p4",
        EncoderPreset::Medium => "p5",
        EncoderPreset::Slow => "p6",
    }
}

fn qsv_preset(preset: EncoderPreset) -> &'static str {
    match preset {
        EncoderPreset::Ultrafast | EncoderPreset::Superfast | EncoderPreset::Veryfast => "veryfast",
        EncoderPreset::Faster => "faster",
        EncoderPreset::Fast => "fast",
        EncoderPreset::Medium => "medium",
        EncoderPreset::Slow => "slow",
    }
}

fn amf_quality(preset: EncoderPreset) -> &'static str {
    match preset {
        EncoderPreset::Ultrafast
        | EncoderPreset::Superfast
        | EncoderPreset::Veryfast
        | EncoderPreset::Faster => "speed",
        EncoderPreset::Fast | EncoderPreset::Medium => "balanced",
        EncoderPreset::Slow => "quality",
    }
}

fn videotoolbox_quality(crf: u8) -> String {
    // VideoToolbox uses 0..=100 quality (higher is better); map x264 CRF 0..=51 to it.
    let quality = 100u32.saturating_sub((crf as u32 * 100) / 51);
    quality.clamp(1, 100).to_string()
}

const BASE_SCALE_FILTER: &str =
    "scale=in_range=full:out_range=tv:out_color_matrix=bt709:flags=fast_bilinear";

/// FFmpeg arguments derived for one selected encoder (hardware or libx264 fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderPlan {
    pub pre_input_args: Vec<String>,
    pub video_filter: String,
    pub encoder_args: Vec<String>,
    pub output_pix_fmt: Option<&'static str>,
}

/// Builds the FFmpeg arguments for `encoder` (`None` = `libx264` fallback) assuming full-range
/// RGB/BGRA input. Pure and platform-neutral so every vendor branch can be unit-tested on any host.
pub fn build_encoder_plan(
    encoder: Option<HwEncoder>,
    encoding: &EncodingConfig,
    vaapi_device: Option<&Path>,
) -> EncoderPlan {
    build_encoder_plan_for_pixel_format(encoder, encoding, vaapi_device, PixelFormat::Bgra8)
}

/// Builds the FFmpeg arguments for `encoder` and the negotiated raw input pixel format.
///
/// Full-range `Bgra8`/`Rgba8` inputs pass through `BASE_SCALE_FILTER` (`in_range=full -> out_range=tv`,
/// BT.709). `Nv12` and `Yuv420p` inputs are already BT.709 TV-range (`16..235`) and MUST skip
/// `scale=in_range=full:out_range=tv` to avoid double color-range compression and redundant
/// CPU `swscale` conversions.
pub fn build_encoder_plan_for_pixel_format(
    encoder: Option<HwEncoder>,
    encoding: &EncodingConfig,
    vaapi_device: Option<&Path>,
    input_pix_fmt: PixelFormat,
) -> EncoderPlan {
    let crf = encoding.crf.to_string();
    let is_nv12 = input_pix_fmt == PixelFormat::Nv12;
    let is_tv_yuv = matches!(input_pix_fmt, PixelFormat::Nv12 | PixelFormat::Yuv420p);
    match encoder {
        None => EncoderPlan {
            pre_input_args: Vec::new(),
            video_filter: if is_tv_yuv {
                String::new()
            } else {
                BASE_SCALE_FILTER.to_string()
            },
            encoder_args: vec![
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                encoding.preset.as_str().into(),
                "-crf".into(),
                crf,
                "-x264-params".into(),
                "open-gop=0:stitchable=1:scenecut=0".into(),
            ],
            output_pix_fmt: if is_tv_yuv { None } else { Some("yuv420p") },
        },
        Some(HwEncoder::Nvenc) => EncoderPlan {
            pre_input_args: Vec::new(),
            video_filter: if is_tv_yuv {
                String::new()
            } else {
                BASE_SCALE_FILTER.to_string()
            },
            encoder_args: vec![
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                nvenc_preset(encoding.preset).into(),
                "-rc".into(),
                "constqp".into(),
                "-qp".into(),
                crf,
                "-bf".into(),
                "0".into(),
                "-no-scenecut".into(),
                "1".into(),
                "-forced-idr".into(),
                "1".into(),
            ],
            output_pix_fmt: Some(if is_nv12 { "nv12" } else { "yuv420p" }),
        },
        Some(HwEncoder::Vaapi) => EncoderPlan {
            pre_input_args: vec![
                "-vaapi_device".into(),
                vaapi_device
                    .unwrap_or_else(|| Path::new("/dev/dri/renderD128"))
                    .to_string_lossy()
                    .into_owned(),
            ],
            video_filter: if is_tv_yuv {
                "format=nv12,hwupload".to_string()
            } else {
                format!("{BASE_SCALE_FILTER},format=nv12,hwupload")
            },
            encoder_args: vec![
                "-c:v".into(),
                "h264_vaapi".into(),
                "-rc_mode".into(),
                "CQP".into(),
                "-qp".into(),
                crf,
            ],
            output_pix_fmt: None,
        },
        Some(HwEncoder::Amf) => EncoderPlan {
            pre_input_args: Vec::new(),
            video_filter: if is_tv_yuv {
                String::new()
            } else {
                BASE_SCALE_FILTER.to_string()
            },
            encoder_args: vec![
                "-c:v".into(),
                "h264_amf".into(),
                "-quality".into(),
                amf_quality(encoding.preset).into(),
                "-rc".into(),
                "cqp".into(),
                "-qp_i".into(),
                crf.clone(),
                "-qp_p".into(),
                crf.clone(),
                "-qp_b".into(),
                crf,
            ],
            output_pix_fmt: Some(if is_nv12 { "nv12" } else { "yuv420p" }),
        },
        Some(HwEncoder::Qsv) => EncoderPlan {
            pre_input_args: Vec::new(),
            video_filter: if is_nv12 {
                String::new()
            } else if input_pix_fmt == PixelFormat::Yuv420p {
                "format=nv12".to_string()
            } else {
                format!("{BASE_SCALE_FILTER},format=nv12")
            },
            encoder_args: vec![
                "-c:v".into(),
                "h264_qsv".into(),
                "-preset".into(),
                qsv_preset(encoding.preset).into(),
                "-global_quality".into(),
                crf,
                "-look_ahead".into(),
                "0".into(),
            ],
            output_pix_fmt: Some("nv12"),
        },
        Some(HwEncoder::VideoToolbox) => EncoderPlan {
            pre_input_args: Vec::new(),
            video_filter: if is_tv_yuv {
                String::new()
            } else {
                BASE_SCALE_FILTER.to_string()
            },
            encoder_args: vec![
                "-c:v".into(),
                "h264_videotoolbox".into(),
                "-q:v".into(),
                videotoolbox_quality(encoding.crf),
            ],
            output_pix_fmt: Some(if is_nv12 { "nv12" } else { "yuv420p" }),
        },
    }
}

/// FFmpeg argument plan for alpha-preserving transparent output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransparentEncoderPlan {
    pub video_filter: Option<String>,
    pub encoder_args: Vec<String>,
    pub output_pix_fmt: Option<&'static str>,
    pub output_format: Option<&'static str>,
    pub movflags: bool,
    pub color_tags: bool,
    pub update_single_image: bool,
}

/// Builds the alpha-preserving encoder arguments for each supported `--transparent` codec.
pub fn build_transparent_encoder_plan(codec: AlphaCodec) -> Option<TransparentEncoderPlan> {
    match codec {
        AlphaCodec::Auto => None,
        AlphaCodec::Vp9 => Some(TransparentEncoderPlan {
            video_filter: None,
            encoder_args: vec![
                "-c:v".into(),
                "libvpx-vp9".into(),
                "-auto-alt-ref".into(),
                "0".into(),
                "-row-mt".into(),
                "1".into(),
            ],
            output_pix_fmt: Some("yuva420p"),
            output_format: None,
            movflags: false,
            color_tags: true,
            update_single_image: false,
        }),
        AlphaCodec::Prores4444 => Some(TransparentEncoderPlan {
            video_filter: None,
            encoder_args: vec![
                "-c:v".into(),
                "prores_ks".into(),
                "-profile:v".into(),
                "4444".into(),
                "-alpha_bits".into(),
                "16".into(),
                "-vendor".into(),
                "apl0".into(),
            ],
            output_pix_fmt: Some("yuva444p10le"),
            output_format: None,
            movflags: true,
            color_tags: true,
            update_single_image: false,
        }),
        AlphaCodec::Ffv1 => Some(TransparentEncoderPlan {
            video_filter: None,
            encoder_args: vec!["-c:v".into(), "ffv1".into(), "-level".into(), "3".into()],
            output_pix_fmt: Some("bgra"),
            output_format: None,
            movflags: false,
            color_tags: false,
            update_single_image: false,
        }),
        AlphaCodec::RawRgba => Some(TransparentEncoderPlan {
            video_filter: Some("format=rgba".into()),
            encoder_args: vec!["-c:v".into(), "rawvideo".into()],
            output_pix_fmt: Some("rgba"),
            output_format: Some("rawvideo"),
            movflags: false,
            color_tags: false,
            update_single_image: false,
        }),
        AlphaCodec::Png => Some(TransparentEncoderPlan {
            video_filter: Some("format=rgba".into()),
            encoder_args: vec!["-c:v".into(), "png".into()],
            output_pix_fmt: Some("rgba"),
            output_format: Some("image2"),
            movflags: false,
            color_tags: false,
            update_single_image: true,
        }),
    }
}

/// Builds a same-directory temporary path for atomic rename on completion. MP4 keeps the
/// historical `.{name}.tmp.mp4` shape; other containers preserve their extension so FFmpeg's
/// muxer inference (webm/mov/mkv/png/raw) works correctly.
pub fn temp_output_path_for(output_path: &Path) -> PathBuf {
    let file_name = output_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output.mp4".to_string());
    let extension = output_path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("mp4")
        .to_ascii_lowercase();
    let tmp_name = if extension == "mp4" {
        format!(".{file_name}.tmp.mp4")
    } else {
        let stem = output_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("output");
        format!(".{stem}.tmp.{extension}")
    };
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Builds a process- and invocation-unique hidden sibling temp path for atomic rename so
/// concurrent `FfmpegPipe` instances targeting the same output path never collide (S-08).
fn unique_temp_output_path_for(output_path: &Path) -> PathBuf {
    let pid = std::process::id();
    let nonce = NEXT_TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let file_name = output_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output.mp4".to_string());
    let extension = output_path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("mp4")
        .to_ascii_lowercase();
    let tmp_name = if extension == "mp4" {
        format!(".{file_name}.{pid}.{nonce}.tmp.mp4")
    } else {
        let stem = output_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("output");
        format!(".{stem}.{pid}.{nonce}.tmp.{extension}")
    };
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

fn configured_ffmpeg_finish_timeout() -> Duration {
    std::env::var("CEF_RS_FFMPEG_FINISH_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(|ms| Duration::from_millis(ms.max(50)))
        .unwrap_or(DEFAULT_FFMPEG_FINISH_TIMEOUT)
}

/// Capture-specific FFmpeg ingest/output options (opaque H.264 remains the default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FfmpegSpawnOptions {
    pub pixel_format: PixelFormat,
    pub transparent: bool,
    pub alpha_codec: AlphaCodec,
    /// Optional explicit encoder thread cap (used by parallel multi-process chunk encoding).
    pub encoder_threads: Option<u32>,
    /// Emit raw Annex-B H.264 bitstream (`-f h264`) for lossless chunk concatenation.
    pub raw_h264_output: bool,
    /// Fixed closed-GOP keyframe interval with repeated SPS/PPS headers (`repeat-headers=1`)
    /// so a persistent worker encoder can emit independently splittable chunks.
    pub fixed_gop_frames: Option<u32>,
}

impl Default for FfmpegSpawnOptions {
    fn default() -> Self {
        Self {
            pixel_format: PixelFormat::Bgra8,
            transparent: false,
            alpha_codec: AlphaCodec::Auto,
            encoder_threads: None,
            raw_h264_output: false,
            fixed_gop_frames: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FfmpegPipeConfig<'a> {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoding: &'a EncodingConfig,
    pub output_path: &'a Path,
    pub audio_path: Option<&'a Path>,
    pub duration_sec: Option<f64>,
    pub prefer_nvenc: bool,
}

/// Streams ordered uncompressed BGRA frames into a single external FFmpeg subprocess
/// (H.264 hardware auto-probe with safe libx264 fallback + optional AAC audio mux + atomic rename).
pub struct FfmpegPipe {
    width: u32,
    height: u32,
    frame_bytes: usize,
    expected_next_frame: u32,
    output_path: PathBuf,
    tmp_output_path: PathBuf,
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stderr_thread: Option<JoinHandle<String>>,
}

impl FfmpegPipe {
    pub fn spawn(cfg: &FfmpegPipeConfig<'_>) -> RenderResult<Self> {
        Self::spawn_with_options(cfg, &FfmpegSpawnOptions::default())
    }

    pub fn spawn_with_options(
        cfg: &FfmpegPipeConfig<'_>,
        options: &FfmpegSpawnOptions,
    ) -> RenderResult<Self> {
        if cfg.fps == 0 {
            return Err(enc_err(
                ErrorCode::InvalidArguments,
                "FFmpeg encoder requires fps > 0.",
                "Specify a positive --fps value.",
                false,
                None,
            ));
        }
        if let Some(dur) = cfg.duration_sec {
            if !dur.is_finite() || dur <= 0.0 {
                return Err(enc_err(
                    ErrorCode::InvalidArguments,
                    format!("Invalid audio mux duration: {dur}"),
                    "Ensure total_frames and fps are positive.",
                    false,
                    None,
                ));
            }
        }
        if options.transparent
            && cfg
                .output_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
        {
            return Err(enc_err(
                ErrorCode::InvalidArguments,
                "--transparent cannot target .mp4/H.264; alpha would be stripped.",
                "Use .webm (vp9), .mov (prores4444), .mkv (ffv1), .png, or .rgba.",
                false,
                None,
            ));
        }
        if options.transparent && cfg.audio_path.is_some() {
            return Err(enc_err(
                ErrorCode::InvalidArguments,
                "--transparent does not support audio muxing in this release.",
                "Render silent alpha video, or mux audio separately.",
                false,
                None,
            ));
        }
        let transparent_plan = if options.transparent {
            Some(build_transparent_encoder_plan(options.alpha_codec).ok_or_else(|| {
                enc_err(
                    ErrorCode::InvalidArguments,
                    "Transparent output requires a resolved alpha codec (vp9, prores4444, ffv1, raw-rgba, or png).",
                    "Use .webm, .mov, .mkv, .png, .rgba, or pass --alpha-codec explicitly.",
                    false,
                    None,
                )
            })?)
        } else {
            None
        };
        let frame_bytes = options
            .pixel_format
            .frame_bytes(cfg.width, cfg.height)
            .ok_or_else(|| {
                enc_err(
                    ErrorCode::InvalidArguments,
                    format!(
                        "Invalid dimensions {}x{} for capture frame sizing.",
                        cfg.width, cfg.height
                    ),
                    "Use positive even dimensions.",
                    false,
                    None,
                )
            })?;
        let tmp_output_path = unique_temp_output_path_for(cfg.output_path);
        let video_size = format!("{}x{}", cfg.width, cfg.height);
        let fps_str = cfg.fps.to_string();
        let timescale = ((cfg.fps as u64) * 1000).to_string();
        let preference = configured_hw_encoder_preference();
        let use_hw_encoder = match preference {
            HwEncoderPreference::Off => false,
            // Explicit env selection is useful for benchmarking even with a CPU render backend;
            // failed active probes still fall back silently to libx264.
            HwEncoderPreference::Explicit(_) => true,
            HwEncoderPreference::Auto => cfg.prefer_nvenc,
        };
        let selected_hw = if use_hw_encoder {
            detected_hw_encoder()
        } else {
            None
        };
        let vaapi_device = if selected_hw == Some(HwEncoder::Vaapi) {
            detect_vaapi_device()
        } else {
            None
        };
        let plan = build_encoder_plan_for_pixel_format(
            selected_hw,
            cfg.encoding,
            vaapi_device.as_deref(),
            options.pixel_format,
        );

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-y",
            "-nostats",
            "-hide_banner",
            "-loglevel",
            "warning",
            "-filter_threads",
            "2",
        ]);
        if !plan.pre_input_args.is_empty() {
            cmd.args(&plan.pre_input_args);
        }
        cmd.args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            options.pixel_format.ffmpeg_name(),
            "-video_size",
            &video_size,
            "-framerate",
            &fps_str,
        ]);
        if matches!(
            options.pixel_format,
            PixelFormat::Nv12 | PixelFormat::Yuv420p
        ) {
            cmd.args([
                "-color_range",
                "tv",
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
            ]);
        }
        cmd.args(["-i", "pipe:0"]);

        if let Some(audio) = cfg.audio_path {
            if let Some(dur) = cfg.duration_sec {
                cmd.args(["-t", &format!("{dur:.6}")]);
            }
            cmd.arg("-i").arg(audio);
        }

        if let Some(tp) = &transparent_plan {
            if let Some(filter) = &tp.video_filter {
                cmd.args(["-vf", filter]);
            }
            cmd.args(&tp.encoder_args);
            if let Some(pix_fmt) = tp.output_pix_fmt {
                cmd.args(["-pix_fmt", pix_fmt]);
            }
            if let Some(format) = tp.output_format {
                cmd.args(["-f", format]);
            }
            if tp.update_single_image {
                cmd.args(["-update", "1"]);
            }
            if tp.color_tags {
                cmd.args([
                    "-color_range",
                    "tv",
                    "-colorspace",
                    "bt709",
                    "-color_primaries",
                    "bt709",
                    "-color_trc",
                    "bt709",
                ]);
            }
            if tp.movflags {
                cmd.args([
                    "-video_track_timescale",
                    &timescale,
                    "-movflags",
                    "+faststart",
                ]);
            }
        } else {
            if !plan.video_filter.is_empty() {
                cmd.args(["-vf", &plan.video_filter]);
            }
            if let Some(gop) = options.fixed_gop_frames.filter(|&g| g >= 1) {
                let mut enc_args = plan.encoder_args.clone();
                if let Some(pos) = enc_args.iter().position(|a| a == "-x264-params") {
                    if let Some(val) = enc_args.get_mut(pos + 1) {
                        if !val.contains("repeat-headers=1") {
                            val.push_str(":repeat-headers=1");
                        }
                        if !val.contains("bframes=0") {
                            val.push_str(":bframes=0");
                        }
                    }
                }
                cmd.args(&enc_args);
                let gop_str = gop.to_string();
                cmd.args(["-bf", "0", "-g", &gop_str, "-keyint_min", &gop_str]);
            } else {
                cmd.args(&plan.encoder_args);
            }
            if let Some(threads) = options.encoder_threads {
                cmd.args(["-threads", &threads.max(1).to_string()]);
            }
            if let Some(pix_fmt) = plan.output_pix_fmt {
                cmd.args(["-pix_fmt", pix_fmt]);
            }
            cmd.args([
                "-color_range",
                "tv",
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
            ]);
            if options.raw_h264_output {
                cmd.args(["-f", "h264"]);
            } else {
                cmd.args([
                    "-video_track_timescale",
                    &timescale,
                    "-movflags",
                    "+faststart",
                ]);
            }
        }

        if cfg.audio_path.is_some() {
            cmd.args([
                "-map", "0:v:0", "-map", "1:a:0", "-c:a", "aac", "-b:a", "192k",
            ]);
        } else {
            cmd.arg("-an");
        }

        cmd.arg(&tmp_output_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|err| {
            let code = if err.kind() == std::io::ErrorKind::NotFound {
                ErrorCode::FfmpegNotFound
            } else {
                ErrorCode::EncoderFailed
            };
            enc_err(
                code,
                format!("Failed to spawn ffmpeg encoder: {err}"),
                "Ensure ffmpeg with libx264 support (and optional GPU drivers for hardware encoding) is installed in PATH.",
                false,
                None,
            )
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            enc_err(
                ErrorCode::EncoderFailed,
                "Failed to acquire stdin pipe for ffmpeg encoder.",
                "Inspect OS fd limits.",
                true,
                None,
            )
        })?;
        let stderr = child.stderr.take();
        let stderr_thread = std::thread::spawn(move || drain_bounded_stderr(stderr));

        Ok(Self {
            width: cfg.width,
            height: cfg.height,
            frame_bytes,
            expected_next_frame: 0,
            output_path: cfg.output_path.to_path_buf(),
            tmp_output_path,
            child,
            stdin: Some(BufWriter::with_capacity(STDIN_BUF_CAP_BYTES, stdin)),
            stderr_thread: Some(stderr_thread),
        })
    }

    pub fn child_id(&self) -> u32 {
        self.child.id()
    }

    pub fn write_bgra_frame(&mut self, frame_index: u32, data: &[u8]) -> RenderResult<()> {
        self.write_frame(frame_index, data, self.width, self.height)
    }

    pub fn finish_pipe(self) -> RenderResult<()> {
        self.finish_pipe_with_timeout(configured_ffmpeg_finish_timeout())
    }

    pub fn finish_pipe_with_timeout(mut self, timeout: Duration) -> RenderResult<()> {
        let mut flush_error = None;
        if let Some(mut writer) = self.stdin.take() {
            if let Err(err) = writer.flush() {
                flush_error = Some(err);
            }
            drop(writer);
        }
        let deadline = Instant::now() + timeout;
        let mut poll = Duration::from_millis(2);
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        let stderr_log = self
                            .stderr_thread
                            .take()
                            .and_then(|h| h.join().ok())
                            .unwrap_or_default();
                        let _ = std::fs::remove_file(&self.tmp_output_path);
                        return Err(enc_err(
                            ErrorCode::EncoderFailed,
                            format!(
                                "FFmpeg encoder did not exit within {}ms after closing stdin: {}",
                                timeout.as_millis(),
                                stderr_log.trim()
                            ),
                            "Inspect FFmpeg stderr logs, disk space, and hardware encoder health.",
                            true,
                            None,
                        ));
                    }
                    std::thread::sleep(poll);
                    poll = (poll * 2).min(Duration::from_millis(25));
                }
                Err(err) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    let _ = self.stderr_thread.take().and_then(|h| h.join().ok());
                    let _ = std::fs::remove_file(&self.tmp_output_path);
                    return Err(enc_err(
                        ErrorCode::EncoderFailed,
                        format!("Failed waiting on ffmpeg encoder process: {err}"),
                        "Retry the render.",
                        true,
                        None,
                    ));
                }
            }
        };
        let stderr_log = self
            .stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if !status.success() {
            let _ = std::fs::remove_file(&self.tmp_output_path);
            return Err(enc_err(
                ErrorCode::EncoderFailed,
                format!("FFmpeg exited with status {status}: {}", stderr_log.trim()),
                "Verify ffmpeg has libx264 or a working hardware H.264 encoder, AAC, and sufficient disk space.",
                false,
                None,
            ));
        }
        if let Some(err) = flush_error {
            let _ = std::fs::remove_file(&self.tmp_output_path);
            return Err(enc_err(
                ErrorCode::EncoderFailed,
                format!("Failed flushing buffered frames to ffmpeg stdin: {err}: {}", stderr_log.trim()),
                "FFmpeg stopped accepting frames before the stream ended; verify encoder health and disk space.",
                true,
                None,
            ));
        }
        std::fs::rename(&self.tmp_output_path, &self.output_path).map_err(|err| {
            let _ = std::fs::remove_file(&self.tmp_output_path);
            enc_err(
                ErrorCode::EncoderFailed,
                format!(
                    "Failed atomically moving encoded MP4 '{}' -> '{}': {err}",
                    self.tmp_output_path.display(),
                    self.output_path.display()
                ),
                "Verify output directory permissions and free disk space.",
                false,
                None,
            )
        })?;
        Ok(())
    }

    pub fn abort_pipe(mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.tmp_output_path);
    }
}

/// Finds byte offsets of every SPS NAL unit (`nal_unit_type == 7`) start code in an Annex-B
/// H.264 elementary stream produced with `repeat-headers=1`, partitioning the stream into
/// independent closed-GOP byte ranges `(start, end)`.
pub fn split_annexb_sps_gops(data: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let len = data.len();
    let mut i = 0usize;
    while i + 3 < len {
        // Match 4-byte start code `00 00 00 01` or 3-byte start code `00 00 01`.
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 0 && i + 4 < len && data[i + 3] == 1 {
                let nal_type = data[i + 4] & 0x1F;
                if nal_type == 7 {
                    starts.push(i);
                }
                i += 4;
                continue;
            } else if data[i + 2] == 1 {
                let nal_type = data[i + 3] & 0x1F;
                if nal_type == 7 {
                    starts.push(i);
                }
                i += 3;
                continue;
            }
        }
        i += 1;
    }
    let mut ranges = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let start = starts[idx];
        let end = starts.get(idx + 1).copied().unwrap_or(len);
        ranges.push((start, end));
    }
    ranges
}

/// Losslessly reorders and muxes in-memory closed-GOP Annex-B H.264 buffers into one chronological
/// faststart MP4 (`-c:v copy`, optional AAC audio, atomic rename).
pub fn mux_h264_gop_buffers_to_mp4(
    gop_chunks: &[(usize, Vec<u8>)],
    total_chunks: usize,
    fps: u32,
    output_path: &Path,
    audio_path: Option<&Path>,
    duration_sec: Option<f64>,
) -> RenderResult<()> {
    if total_chunks == 0 {
        return Err(enc_err(
            ErrorCode::InvalidArguments,
            "Cannot mux zero H.264 chunks.",
            "Ensure total_frames >= 1.",
            false,
            None,
        ));
    }
    let mut ordered: Vec<Option<&[u8]>> = vec![None; total_chunks];
    for (chunk_idx, bytes) in gop_chunks {
        if *chunk_idx >= total_chunks || ordered[*chunk_idx].is_some() {
            return Err(enc_err(
                ErrorCode::InternalError,
                format!("Duplicate or out-of-range chunk index {chunk_idx} during muxing."),
                "Internal chunk scheduler invariant violation.",
                false,
                None,
            ));
        }
        ordered[*chunk_idx] = Some(bytes.as_slice());
    }
    let mut slices: Vec<&[u8]> = Vec::with_capacity(total_chunks);
    for (idx, entry) in ordered.into_iter().enumerate() {
        let Some(slice) = entry else {
            return Err(enc_err(
                ErrorCode::InternalError,
                format!("Missing encoded chunk {idx}/{total_chunks} before MP4 muxing."),
                "Retry the render.",
                true,
                None,
            ));
        };
        slices.push(slice);
    }
    mux_h264_slices_to_mp4(&slices, fps, output_path, audio_path, duration_sec)
}

/// Losslessly reorders and muxes closed-GOP H.264 streams emitted by persistent parallel worker
/// encoders into one chronological faststart MP4 (`-c:v copy`, optional AAC audio, atomic rename).
///
/// Each entry in `worker_streams` pairs a worker's Annex-B `.h264` file with the ordered list of
/// logical `chunk_idx` values written into that stream.
pub fn mux_h264_worker_streams_to_mp4(
    worker_streams: &[(PathBuf, Vec<usize>)],
    total_chunks: usize,
    fps: u32,
    output_path: &Path,
    audio_path: Option<&Path>,
    duration_sec: Option<f64>,
) -> RenderResult<()> {
    if total_chunks == 0 {
        return Err(enc_err(
            ErrorCode::InvalidArguments,
            "Cannot mux zero H.264 chunks.",
            "Ensure total_frames >= 1.",
            false,
            None,
        ));
    }

    let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(worker_streams.len());
    let mut ordered: Vec<Option<(usize, usize, usize)>> = vec![None; total_chunks];

    for (stream_path, chunk_ids) in worker_streams {
        if chunk_ids.is_empty() {
            continue;
        }
        let bytes = std::fs::read(stream_path).map_err(|err| {
            enc_err(
                ErrorCode::EncoderFailed,
                format!(
                    "Failed reading encoded H.264 stream '{}': {err}",
                    stream_path.display()
                ),
                "Verify disk space and encoder health.",
                true,
                None,
            )
        })?;
        let gops = split_annexb_sps_gops(&bytes);
        if gops.len() != chunk_ids.len() {
            return Err(enc_err(
                ErrorCode::EncoderFailed,
                format!(
                    "Encoded H.264 stream '{}' contained {} GOP(s), expected {} for chunks {:?}.",
                    stream_path.display(),
                    gops.len(),
                    chunk_ids.len(),
                    chunk_ids
                ),
                "Ensure fixed closed-GOP keyframe interval matches chunk size.",
                false,
                None,
            ));
        }
        let buf_idx = buffers.len();
        buffers.push(bytes);
        for (&chunk_idx, &(start, end)) in chunk_ids.iter().zip(gops.iter()) {
            if chunk_idx >= total_chunks || ordered[chunk_idx].is_some() {
                return Err(enc_err(
                    ErrorCode::InternalError,
                    format!("Duplicate or out-of-range chunk index {chunk_idx} during muxing."),
                    "Internal chunk scheduler invariant violation.",
                    false,
                    None,
                ));
            }
            ordered[chunk_idx] = Some((buf_idx, start, end));
        }
    }

    let mut slices: Vec<&[u8]> = Vec::with_capacity(total_chunks);
    for (idx, entry) in ordered.into_iter().enumerate() {
        let Some((buf_idx, start, end)) = entry else {
            return Err(enc_err(
                ErrorCode::InternalError,
                format!("Missing encoded chunk {idx}/{total_chunks} before MP4 muxing."),
                "Retry the render.",
                true,
                None,
            ));
        };
        slices.push(&buffers[buf_idx][start..end]);
    }
    mux_h264_slices_to_mp4(&slices, fps, output_path, audio_path, duration_sec)
}

fn mux_h264_slices_to_mp4(
    slices: &[&[u8]],
    fps: u32,
    output_path: &Path,
    audio_path: Option<&Path>,
    duration_sec: Option<f64>,
) -> RenderResult<()> {
    if slices.is_empty() {
        return Err(enc_err(
            ErrorCode::InvalidArguments,
            "Cannot mux zero H.264 chunks.",
            "Ensure total_frames >= 1.",
            false,
            None,
        ));
    }
    if fps == 0 {
        return Err(enc_err(
            ErrorCode::InvalidArguments,
            "FFmpeg muxer requires fps > 0.",
            "Specify a positive --fps value.",
            false,
            None,
        ));
    }

    let tmp_output_path = unique_temp_output_path_for(output_path);
    let fps_str = fps.to_string();
    let timescale = ((fps as u64) * 1000).to_string();

    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-nostats",
        "-hide_banner",
        "-loglevel",
        "warning",
        "-r",
        &fps_str,
        "-f",
        "h264",
        "-i",
        "pipe:0",
    ]);
    if let Some(audio) = audio_path {
        if let Some(dur) = duration_sec {
            cmd.args(["-t", &format!("{dur:.6}")]);
        }
        cmd.arg("-i").arg(audio);
    }
    cmd.args([
        "-c:v",
        "copy",
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-video_track_timescale",
        &timescale,
        "-movflags",
        "+faststart",
    ]);
    if audio_path.is_some() {
        cmd.args([
            "-map", "0:v:0", "-map", "1:a:0", "-c:a", "aac", "-b:a", "192k",
        ]);
    } else {
        cmd.arg("-an");
    }
    cmd.arg(&tmp_output_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| {
        let code = if err.kind() == std::io::ErrorKind::NotFound {
            ErrorCode::FfmpegNotFound
        } else {
            ErrorCode::EncoderFailed
        };
        enc_err(
            code,
            format!("Failed to spawn ffmpeg muxer: {err}"),
            "Ensure ffmpeg is installed in PATH.",
            false,
            None,
        )
    })?;
    let stdin = child.stdin.take().ok_or_else(|| {
        enc_err(
            ErrorCode::EncoderFailed,
            "Failed to acquire stdin pipe for ffmpeg muxer.",
            "Inspect OS fd limits.",
            true,
            None,
        )
    })?;
    let stderr = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || drain_bounded_stderr(stderr));

    let mut write_err: Option<String> = None;
    {
        let mut writer = BufWriter::with_capacity(256 * 1024, stdin);
        for slice in slices {
            if let Err(err) = writer.write_all(slice) {
                write_err = Some(format!(
                    "Failed streaming reordered H.264 GOP into ffmpeg muxer: {err}"
                ));
                break;
            }
        }
        if write_err.is_none() {
            if let Err(err) = writer.flush() {
                write_err = Some(format!("Failed flushing concatenated H.264 stream: {err}"));
            }
        }
    }

    let timeout = configured_ffmpeg_finish_timeout();
    let deadline = Instant::now() + timeout;
    let mut poll = Duration::from_millis(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let stderr_log = stderr_thread.join().unwrap_or_default();
                    let _ = std::fs::remove_file(&tmp_output_path);
                    return Err(enc_err(
                        ErrorCode::EncoderFailed,
                        format!(
                            "FFmpeg muxer did not exit within {}ms: {}",
                            timeout.as_millis(),
                            stderr_log.trim()
                        ),
                        "Verify disk space and FFmpeg health.",
                        true,
                        None,
                    ));
                }
                std::thread::sleep(poll);
                poll = (poll * 2).min(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stderr_thread.join();
                let _ = std::fs::remove_file(&tmp_output_path);
                return Err(enc_err(
                    ErrorCode::EncoderFailed,
                    format!("Failed waiting on ffmpeg muxer: {err}"),
                    "Retry the render.",
                    true,
                    None,
                ));
            }
        }
    };
    let stderr_log = stderr_thread.join().unwrap_or_default();
    if let Some(msg) = write_err {
        let _ = std::fs::remove_file(&tmp_output_path);
        return Err(enc_err(
            ErrorCode::EncoderFailed,
            format!("{msg}: {}", stderr_log.trim()),
            "Verify disk space and FFmpeg health.",
            true,
            None,
        ));
    }
    if !status.success() {
        let _ = std::fs::remove_file(&tmp_output_path);
        return Err(enc_err(
            ErrorCode::EncoderFailed,
            format!(
                "FFmpeg muxer exited with status {status}: {}",
                stderr_log.trim()
            ),
            "Verify FFmpeg supports H.264 stream copy and MP4 muxing.",
            false,
            None,
        ));
    }
    std::fs::rename(&tmp_output_path, output_path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp_output_path);
        enc_err(
            ErrorCode::EncoderFailed,
            format!(
                "Failed atomically moving muxed MP4 '{}' -> '{}': {err}",
                tmp_output_path.display(),
                output_path.display()
            ),
            "Verify output directory permissions and free disk space.",
            false,
            None,
        )
    })?;
    Ok(())
}

/// Losslessly concatenates ordered Annex-B raw H.264 chunk files into a single faststart MP4
/// (with optional AAC audio mux and atomic rename). Zero re-encoding occurs (`-c:v copy`).
pub fn mux_h264_chunks_to_mp4(
    chunk_paths: &[PathBuf],
    fps: u32,
    output_path: &Path,
    audio_path: Option<&Path>,
    duration_sec: Option<f64>,
) -> RenderResult<()> {
    if chunk_paths.is_empty() {
        return Err(enc_err(
            ErrorCode::InvalidArguments,
            "Cannot mux zero H.264 chunk files.",
            "Ensure total_frames >= 1.",
            false,
            None,
        ));
    }
    if fps == 0 {
        return Err(enc_err(
            ErrorCode::InvalidArguments,
            "FFmpeg muxer requires fps > 0.",
            "Specify a positive --fps value.",
            false,
            None,
        ));
    }
    let tmp_output_path = unique_temp_output_path_for(output_path);
    let fps_str = fps.to_string();
    let timescale = ((fps as u64) * 1000).to_string();

    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-nostats",
        "-hide_banner",
        "-loglevel",
        "warning",
        "-r",
        &fps_str,
        "-f",
        "h264",
        "-i",
        "pipe:0",
    ]);
    if let Some(audio) = audio_path {
        if let Some(dur) = duration_sec {
            cmd.args(["-t", &format!("{dur:.6}")]);
        }
        cmd.arg("-i").arg(audio);
    }
    cmd.args([
        "-c:v",
        "copy",
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-video_track_timescale",
        &timescale,
        "-movflags",
        "+faststart",
    ]);
    if audio_path.is_some() {
        cmd.args([
            "-map", "0:v:0", "-map", "1:a:0", "-c:a", "aac", "-b:a", "192k",
        ]);
    } else {
        cmd.arg("-an");
    }
    cmd.arg(&tmp_output_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| {
        let code = if err.kind() == std::io::ErrorKind::NotFound {
            ErrorCode::FfmpegNotFound
        } else {
            ErrorCode::EncoderFailed
        };
        enc_err(
            code,
            format!("Failed to spawn ffmpeg muxer: {err}"),
            "Ensure ffmpeg is installed in PATH.",
            false,
            None,
        )
    })?;
    let stdin = child.stdin.take().ok_or_else(|| {
        enc_err(
            ErrorCode::EncoderFailed,
            "Failed to acquire stdin pipe for ffmpeg muxer.",
            "Inspect OS fd limits.",
            true,
            None,
        )
    })?;
    let stderr = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || drain_bounded_stderr(stderr));

    let mut write_err: Option<String> = None;
    {
        let mut writer = BufWriter::with_capacity(256 * 1024, stdin);
        for chunk in chunk_paths {
            match std::fs::File::open(chunk) {
                Ok(mut file) => {
                    if let Err(err) = std::io::copy(&mut file, &mut writer) {
                        write_err = Some(format!(
                            "Failed streaming chunk '{}' into ffmpeg muxer: {err}",
                            chunk.display()
                        ));
                        break;
                    }
                }
                Err(err) => {
                    write_err = Some(format!(
                        "Failed opening encoded chunk '{}' for muxing: {err}",
                        chunk.display()
                    ));
                    break;
                }
            }
        }
        if write_err.is_none() {
            if let Err(err) = writer.flush() {
                write_err = Some(format!("Failed flushing concatenated H.264 stream: {err}"));
            }
        }
    }

    let timeout = configured_ffmpeg_finish_timeout();
    let deadline = Instant::now() + timeout;
    let mut poll = Duration::from_millis(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let stderr_log = stderr_thread.join().unwrap_or_default();
                    let _ = std::fs::remove_file(&tmp_output_path);
                    return Err(enc_err(
                        ErrorCode::EncoderFailed,
                        format!(
                            "FFmpeg muxer did not exit within {}ms: {}",
                            timeout.as_millis(),
                            stderr_log.trim()
                        ),
                        "Verify disk space and FFmpeg health.",
                        true,
                        None,
                    ));
                }
                std::thread::sleep(poll);
                poll = (poll * 2).min(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stderr_thread.join();
                let _ = std::fs::remove_file(&tmp_output_path);
                return Err(enc_err(
                    ErrorCode::EncoderFailed,
                    format!("Failed waiting on ffmpeg muxer: {err}"),
                    "Retry the render.",
                    true,
                    None,
                ));
            }
        }
    };
    let stderr_log = stderr_thread.join().unwrap_or_default();
    if let Some(msg) = write_err {
        let _ = std::fs::remove_file(&tmp_output_path);
        return Err(enc_err(
            ErrorCode::EncoderFailed,
            format!("{msg}: {}", stderr_log.trim()),
            "Verify disk space and FFmpeg health.",
            true,
            None,
        ));
    }
    if !status.success() {
        let _ = std::fs::remove_file(&tmp_output_path);
        return Err(enc_err(
            ErrorCode::EncoderFailed,
            format!(
                "FFmpeg muxer exited with status {status}: {}",
                stderr_log.trim()
            ),
            "Verify FFmpeg supports H.264 stream copy and MP4 muxing.",
            false,
            None,
        ));
    }
    std::fs::rename(&tmp_output_path, output_path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp_output_path);
        enc_err(
            ErrorCode::EncoderFailed,
            format!(
                "Failed atomically moving muxed MP4 '{}' -> '{}': {err}",
                tmp_output_path.display(),
                output_path.display()
            ),
            "Verify output directory permissions and free disk space.",
            false,
            None,
        )
    })?;
    Ok(())
}

impl FrameSink for FfmpegPipe {
    fn write_frame(
        &mut self,
        frame_index: u32,
        data: &[u8],
        width: u32,
        height: u32,
    ) -> RenderResult<()> {
        let expected = self.frame_bytes;
        if width != self.width || height != self.height || data.len() != expected {
            return Err(enc_err(
                ErrorCode::EncoderFailed,
                format!(
                    "Frame {frame_index} geometry mismatch: got {width}x{height} ({} bytes), expected {}x{} ({expected} bytes).",
                    data.len(),
                    self.width,
                    self.height
                ),
                "Verify CEF viewport dimensions match the configured job resolution.",
                false,
                Some(frame_index),
            ));
        }
        if frame_index != self.expected_next_frame {
            return Err(enc_err(
                ErrorCode::EncoderFailed,
                format!(
                    "Out-of-order or duplicate frame {frame_index} written to FFmpeg sink (expected {}).",
                    self.expected_next_frame
                ),
                "Frames must be written in strictly ascending order starting at 0.",
                false,
                Some(frame_index),
            ));
        }
        let writer = self.stdin.as_mut().ok_or_else(|| {
            enc_err(
                ErrorCode::EncoderFailed,
                "FFmpeg stdin pipe is already closed.",
                "Do not write frames after finish() or abort().",
                false,
                Some(frame_index),
            )
        })?;
        writer.write_all(data).map_err(|err| {
            enc_err(
                ErrorCode::EncoderFailed,
                format!("Failed to write frame {frame_index} to ffmpeg stdin: {err}"),
                "FFmpeg exited prematurely; verify encoder availability and disk space.",
                true,
                Some(frame_index),
            )
        })?;
        self.expected_next_frame = self.expected_next_frame.saturating_add(1);
        Ok(())
    }

    fn finish(self: Box<Self>) -> RenderResult<()> {
        (*self).finish_pipe()
    }

    fn abort(self: Box<Self>) {
        (*self).abort_pipe()
    }
}

fn drain_bounded_stderr(stderr: Option<std::process::ChildStderr>) -> String {
    let Some(reader) = stderr else {
        return String::new();
    };
    drain_bounded_reader(reader)
}

fn drain_bounded_reader<R: Read>(mut reader: R) -> String {
    let mut ring = VecDeque::with_capacity(STDERR_RING_LIMIT_BYTES);
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                if chunk.len() >= STDERR_RING_LIMIT_BYTES {
                    ring.clear();
                    ring.extend(&chunk[chunk.len() - STDERR_RING_LIMIT_BYTES..]);
                } else {
                    let drop_count =
                        (ring.len() + chunk.len()).saturating_sub(STDERR_RING_LIMIT_BYTES);
                    for _ in 0..drop_count {
                        ring.pop_front();
                    }
                    ring.extend(chunk);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let ring = ring.make_contiguous();
    String::from_utf8_lossy(ring).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn proof_bounded_stderr_ring_keeps_exact_tail_and_is_utf8_safe() {
        let data: Vec<u8> = (0..(STDERR_RING_LIMIT_BYTES * 3 + 17))
            .map(|i| (i % 251) as u8)
            .collect();
        let expected =
            String::from_utf8_lossy(&data[data.len() - STDERR_RING_LIMIT_BYTES..]).into_owned();
        assert_eq!(drain_bounded_reader(Cursor::new(data)), expected);

        // A ring cut that splits a multi-byte UTF-8 sequence must still be lossy-UTF-8 safe
        // and match exactly the last `STDERR_RING_LIMIT_BYTES` bytes of the stream.
        let mut utf8 = vec![0xE2, 0x82, 0xAC]; // "€" repeated, cut mid-sequence at the ring edge
        utf8.resize(STDERR_RING_LIMIT_BYTES + 1, 0x61);
        let expected = String::from_utf8_lossy(&utf8[1..]).into_owned();
        assert_eq!(drain_bounded_reader(Cursor::new(utf8)), expected);
        assert!(drain_bounded_reader(Cursor::new(vec![b'x'; 10])).len() == 10);
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_hw_encoder_override_accepts_auto_off_and_vendor_aliases() {
        assert_eq!(parse_hw_encoder_override(None), HwEncoderPreference::Auto);
        assert_eq!(
            parse_hw_encoder_override(Some("")),
            HwEncoderPreference::Auto
        );
        assert_eq!(
            parse_hw_encoder_override(Some(" AUTO ")),
            HwEncoderPreference::Auto
        );
        assert_eq!(
            parse_hw_encoder_override(Some("off")),
            HwEncoderPreference::Off
        );
        assert_eq!(
            parse_hw_encoder_override(Some("disabled")),
            HwEncoderPreference::Off
        );
        for (raw, expected) in [
            ("nvenc", HwEncoder::Nvenc),
            ("h264_nvenc", HwEncoder::Nvenc),
            ("VAAPI", HwEncoder::Vaapi),
            ("h264_vaapi", HwEncoder::Vaapi),
            ("amf", HwEncoder::Amf),
            ("h264_amf", HwEncoder::Amf),
            ("qsv", HwEncoder::Qsv),
            ("h264_qsv", HwEncoder::Qsv),
            ("videotoolbox", HwEncoder::VideoToolbox),
            ("h264_videotoolbox", HwEncoder::VideoToolbox),
        ] {
            assert_eq!(
                parse_hw_encoder_override(Some(raw)),
                HwEncoderPreference::Explicit(expected),
                "override {raw}"
            );
        }
        assert_eq!(
            parse_hw_encoder_override(Some("unknown-vendor")),
            HwEncoderPreference::Auto
        );
    }

    #[test]
    fn encoder_priority_order_matches_platform_policy() {
        assert_eq!(
            encoder_priority_for_os(EncoderOs::Linux),
            &[HwEncoder::Nvenc, HwEncoder::Vaapi, HwEncoder::Qsv]
        );
        assert_eq!(
            encoder_priority_for_os(EncoderOs::Windows),
            &[HwEncoder::Nvenc, HwEncoder::Amf, HwEncoder::Qsv]
        );
        assert_eq!(
            encoder_priority_for_os(EncoderOs::MacOs),
            &[HwEncoder::VideoToolbox]
        );
        assert!(encoder_priority_for_os(EncoderOs::Other).is_empty());
    }

    #[test]
    fn encoder_selection_probes_in_order_and_falls_back_safely() {
        let order = encoder_priority_for_os(current_encoder_os());
        let mut probed = Vec::new();
        let none = select_hw_encoder_with(HwEncoderPreference::Auto, |encoder| {
            probed.push(encoder);
            false
        });
        assert_eq!(none, None);
        assert_eq!(probed, order);

        if let Some(&target) = order.last() {
            let mut probed = Vec::new();
            let picked = select_hw_encoder_with(HwEncoderPreference::Auto, |encoder| {
                probed.push(encoder);
                encoder == target
            });
            assert_eq!(picked, Some(target));
            assert_eq!(probed, order);
        }

        let mut probed = Vec::new();
        let explicit =
            select_hw_encoder_with(HwEncoderPreference::Explicit(HwEncoder::Amf), |encoder| {
                probed.push(encoder);
                false
            });
        assert_eq!(explicit, None);
        assert_eq!(probed, vec![HwEncoder::Amf]);

        let mut probed = Vec::new();
        let off = select_hw_encoder_with(HwEncoderPreference::Off, |encoder| {
            probed.push(encoder);
            true
        });
        assert_eq!(off, None);
        assert!(probed.is_empty(), "off must not probe any encoder");
    }

    #[test]
    fn filter_dxgi_adapter_names_drops_software_and_deduplicates_preserving_order() {
        let entries = vec![
            ("NVIDIA GeForce RTX 4060".to_string(), false),
            ("Microsoft Basic Render Driver".to_string(), true),
            ("  AMD Radeon(TM) Graphics  ".to_string(), false),
            ("NVIDIA GeForce RTX 4060".to_string(), false),
            ("   ".to_string(), false),
        ];
        assert_eq!(
            filter_dxgi_adapter_names(&entries),
            vec![
                "NVIDIA GeForce RTX 4060".to_string(),
                "AMD Radeon(TM) Graphics".to_string(),
            ]
        );
    }

    #[test]
    fn vendor_prioritized_encoder_order_puts_matching_vendor_first() {
        let amd = vec![
            "AMD Radeon(TM) Graphics".to_string(),
            "AMD Radeon 610M".to_string(),
        ];
        let nvidia = vec!["NVIDIA GeForce RTX 4060 Laptop GPU".to_string()];
        let intel = vec!["Intel(R) UHD Graphics".to_string()];
        let basic = vec!["Microsoft Basic Render Driver".to_string()];

        assert_eq!(
            prioritized_hw_encoders_for_os_and_gpus(EncoderOs::Windows, &amd),
            vec![HwEncoder::Amf, HwEncoder::Nvenc, HwEncoder::Qsv]
        );
        assert_eq!(
            prioritized_hw_encoders_for_os_and_gpus(EncoderOs::Windows, &nvidia),
            vec![HwEncoder::Nvenc, HwEncoder::Amf, HwEncoder::Qsv]
        );
        assert_eq!(
            prioritized_hw_encoders_for_os_and_gpus(EncoderOs::Windows, &intel),
            vec![HwEncoder::Qsv, HwEncoder::Nvenc, HwEncoder::Amf]
        );
        assert_eq!(
            prioritized_hw_encoders_for_os_and_gpus(EncoderOs::Windows, &basic),
            vec![HwEncoder::Nvenc, HwEncoder::Amf, HwEncoder::Qsv]
        );
        assert_eq!(
            prioritized_hw_encoders_for_os_and_gpus(EncoderOs::MacOs, &[]),
            vec![HwEncoder::VideoToolbox]
        );
        assert_eq!(
            prioritized_hw_encoders_for_os_and_gpus(EncoderOs::MacOs, &["Apple M2".to_string()]),
            vec![HwEncoder::VideoToolbox]
        );
        assert_eq!(
            prioritized_hw_encoders_for_os_and_gpus(EncoderOs::Linux, &amd),
            vec![HwEncoder::Vaapi, HwEncoder::Nvenc, HwEncoder::Qsv]
        );
        assert_eq!(
            prioritized_hw_encoders_for_os_and_gpus(EncoderOs::Linux, &intel),
            vec![HwEncoder::Qsv, HwEncoder::Nvenc, HwEncoder::Vaapi]
        );
    }

    #[test]
    fn vendor_priority_respects_explicit_override_and_off() {
        let amd = vec!["AMD Radeon 610M".to_string()];
        assert_eq!(
            candidate_hw_encoders_for_gpu_strings(
                EncoderOs::Windows,
                HwEncoderPreference::Auto,
                &amd
            ),
            vec![HwEncoder::Amf, HwEncoder::Nvenc, HwEncoder::Qsv]
        );
        assert_eq!(
            candidate_hw_encoders_for_gpu_strings(
                EncoderOs::Windows,
                HwEncoderPreference::Explicit(HwEncoder::Qsv),
                &amd
            ),
            vec![HwEncoder::Qsv]
        );
        assert!(candidate_hw_encoders_for_gpu_strings(
            EncoderOs::Windows,
            HwEncoderPreference::Off,
            &amd
        )
        .is_empty());
    }

    #[test]
    fn vendor_probe_order_stops_at_first_passing_encoder() {
        let amd = vec!["AMD Radeon 610M".to_string()];
        let candidates = candidate_hw_encoders_for_gpu_strings(
            EncoderOs::Windows,
            HwEncoderPreference::Auto,
            &amd,
        );
        let mut probed = Vec::new();
        let picked = select_hw_encoder_with_candidates(candidates, |encoder| {
            probed.push(encoder);
            encoder == HwEncoder::Amf
        });
        assert_eq!(picked, Some(HwEncoder::Amf));
        assert_eq!(
            probed,
            vec![HwEncoder::Amf],
            "AMD host must probe AMF first and stop immediately after success"
        );

        let candidates = candidate_hw_encoders_for_gpu_strings(
            EncoderOs::Windows,
            HwEncoderPreference::Auto,
            &amd,
        );
        let mut probed = Vec::new();
        let picked = select_hw_encoder_with_candidates(candidates, |encoder| {
            probed.push(encoder);
            encoder == HwEncoder::Nvenc
        });
        assert_eq!(picked, Some(HwEncoder::Nvenc));
        assert_eq!(probed, vec![HwEncoder::Amf, HwEncoder::Nvenc]);
    }

    #[test]
    fn transparent_encoder_plans_match_required_codec_matrix() {
        let vp9 = build_transparent_encoder_plan(AlphaCodec::Vp9).unwrap();
        let vp9_args = vp9.encoder_args.join(" ");
        assert!(vp9_args.contains("libvpx-vp9"));
        assert!(vp9_args.contains("-auto-alt-ref 0"));
        assert!(vp9_args.contains("-row-mt 1"));
        assert_eq!(vp9.output_pix_fmt, Some("yuva420p"));

        let prores = build_transparent_encoder_plan(AlphaCodec::Prores4444).unwrap();
        let prores_args = prores.encoder_args.join(" ");
        assert!(prores_args.contains("prores_ks"));
        assert!(prores_args.contains("-profile:v 4444"));
        assert!(prores_args.contains("-alpha_bits 16"));
        assert!(prores_args.contains("-vendor apl0"));
        assert_eq!(prores.output_pix_fmt, Some("yuva444p10le"));

        let ffv1 = build_transparent_encoder_plan(AlphaCodec::Ffv1).unwrap();
        assert!(ffv1.encoder_args.join(" ").contains("-c:v ffv1 -level 3"));
        assert_eq!(ffv1.output_pix_fmt, Some("bgra"));
        assert!(build_transparent_encoder_plan(AlphaCodec::Auto).is_none());
    }

    #[test]
    fn temp_output_path_preserves_non_mp4_container_extension() {
        assert_eq!(
            temp_output_path_for(Path::new("/tmp/showreel.webm")),
            PathBuf::from("/tmp/.showreel.tmp.webm")
        );
        assert_eq!(
            temp_output_path_for(Path::new("/tmp/showreel.mkv")),
            PathBuf::from("/tmp/.showreel.tmp.mkv")
        );
        assert_eq!(
            temp_output_path_for(Path::new("/tmp/showreel.mp4")),
            PathBuf::from("/tmp/.showreel.mp4.tmp.mp4")
        );
    }

    #[test]
    fn build_encoder_plan_covers_all_vendors_and_libx264_fallback() {
        let encoding = EncodingConfig {
            crf: 18,
            preset: EncoderPreset::Fast,
        };

        let libx264 = build_encoder_plan(None, &encoding, None);
        assert!(libx264.pre_input_args.is_empty());
        assert_eq!(libx264.output_pix_fmt, Some("yuv420p"));
        assert_eq!(libx264.video_filter, BASE_SCALE_FILTER);
        assert_eq!(
            libx264.encoder_args,
            strings(&[
                "-c:v",
                "libx264",
                "-preset",
                "fast",
                "-crf",
                "18",
                "-x264-params",
                "open-gop=0:stitchable=1:scenecut=0"
            ])
        );

        let nvenc = build_encoder_plan(Some(HwEncoder::Nvenc), &encoding, None);
        assert!(nvenc.pre_input_args.is_empty());
        assert_eq!(nvenc.output_pix_fmt, Some("yuv420p"));
        assert_eq!(
            nvenc.encoder_args,
            strings(&[
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-rc",
                "constqp",
                "-qp",
                "18",
                "-bf",
                "0",
                "-no-scenecut",
                "1",
                "-forced-idr",
                "1"
            ])
        );

        let vaapi = build_encoder_plan(
            Some(HwEncoder::Vaapi),
            &encoding,
            Some(Path::new("/dev/dri/renderD128")),
        );
        assert_eq!(
            vaapi.pre_input_args,
            strings(&["-vaapi_device", "/dev/dri/renderD128"])
        );
        assert_eq!(
            vaapi.video_filter,
            "scale=in_range=full:out_range=tv:out_color_matrix=bt709:flags=fast_bilinear,format=nv12,hwupload"
        );
        assert_eq!(
            vaapi.encoder_args,
            strings(&["-c:v", "h264_vaapi", "-rc_mode", "CQP", "-qp", "18"])
        );
        assert_eq!(vaapi.output_pix_fmt, None);

        let amf = build_encoder_plan(Some(HwEncoder::Amf), &encoding, None);
        assert!(amf.pre_input_args.is_empty());
        assert_eq!(amf.output_pix_fmt, Some("yuv420p"));
        assert_eq!(
            amf.encoder_args,
            strings(&[
                "-c:v", "h264_amf", "-quality", "balanced", "-rc", "cqp", "-qp_i", "18", "-qp_p",
                "18", "-qp_b", "18"
            ])
        );

        let qsv = build_encoder_plan(Some(HwEncoder::Qsv), &encoding, None);
        assert!(qsv.pre_input_args.is_empty());
        assert_eq!(qsv.output_pix_fmt, Some("nv12"));
        assert_eq!(
            qsv.video_filter,
            "scale=in_range=full:out_range=tv:out_color_matrix=bt709:flags=fast_bilinear,format=nv12"
        );
        assert_eq!(
            qsv.encoder_args,
            strings(&[
                "-c:v",
                "h264_qsv",
                "-preset",
                "fast",
                "-global_quality",
                "18",
                "-look_ahead",
                "0"
            ])
        );

        let vt = build_encoder_plan(Some(HwEncoder::VideoToolbox), &encoding, None);
        assert!(vt.pre_input_args.is_empty());
        assert_eq!(vt.output_pix_fmt, Some("yuv420p"));
        assert_eq!(
            vt.encoder_args,
            strings(&["-c:v", "h264_videotoolbox", "-q:v", "65"])
        );
    }

    #[test]
    fn gpu_device_node_detection_supports_nvidia_dri_and_wsl_dxg() {
        let root = tempfile::tempdir().unwrap();
        assert!(!gpu_device_nodes_present_in(root.path()));
        std::fs::create_dir_all(root.path().join("dri")).unwrap();
        assert!(!gpu_device_nodes_present_in(root.path()));

        std::fs::write(root.path().join("dri/renderD128"), b"").unwrap();
        assert!(gpu_device_nodes_present_in(root.path()));

        let nvidia = tempfile::tempdir().unwrap();
        std::fs::write(nvidia.path().join("nvidia0"), b"").unwrap();
        assert!(gpu_device_nodes_present_in(nvidia.path()));

        let wsl = tempfile::tempdir().unwrap();
        std::fs::write(wsl.path().join("dxg"), b"").unwrap();
        assert!(gpu_device_nodes_present_in(wsl.path()));
    }

    #[test]
    fn active_probe_uses_256x256_and_vendor_specific_args() {
        assert_eq!(HW_PROBE_FRAME_SIZE, "256x256");
        let size_arg = format!("color=c=black:s={HW_PROBE_FRAME_SIZE}:r=30");
        for encoder in HwEncoder::ALL {
            let device = Path::new("/dev/dri/renderD128");
            let args = probe_command_args(encoder, Some(device)).expect("probe args");
            assert!(
                args.iter().any(|arg| arg == &size_arg),
                "{encoder:?} probe missing {size_arg}: {args:?}"
            );
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-c:v" && pair[1] == encoder.ffmpeg_name()),
                "{encoder:?} probe missing -c:v {}: {args:?}",
                encoder.ffmpeg_name()
            );
            if encoder == HwEncoder::Vaapi {
                assert!(args
                    .windows(2)
                    .any(|pair| pair[0] == "-vaapi_device" && pair[1] == "/dev/dri/renderD128"));
                assert!(args.iter().any(|arg| arg == "format=nv12,hwupload"));
            }
        }
        assert!(probe_command_args(HwEncoder::Vaapi, None).is_none());
        let nvenc_args = probe_command_args(HwEncoder::Nvenc, None).unwrap();
        assert!(nvenc_args
            .windows(2)
            .any(|pair| pair[0] == "-c:v" && pair[1] == "h264_nvenc"));
        assert!(!nvenc_args.iter().any(|arg| arg == "-vaapi_device"));
    }

    #[test]
    fn nv12_encoder_plan_skips_full_to_tv_scale_and_keeps_nv12_for_hw_encoders() {
        let encoding = EncodingConfig {
            crf: 18,
            preset: EncoderPreset::Fast,
        };
        let cases: [(Option<HwEncoder>, &str, Option<&str>); 6] = [
            (None, "", None),
            (Some(HwEncoder::Nvenc), "", Some("nv12")),
            (Some(HwEncoder::Vaapi), "format=nv12,hwupload", None),
            (Some(HwEncoder::Amf), "", Some("nv12")),
            (Some(HwEncoder::Qsv), "", Some("nv12")),
            (Some(HwEncoder::VideoToolbox), "", Some("nv12")),
        ];
        for (encoder, expected_vf, expected_pix_fmt) in cases {
            let plan = build_encoder_plan_for_pixel_format(
                encoder,
                &encoding,
                Some(Path::new("/dev/dri/renderD128")),
                PixelFormat::Nv12,
            );
            assert_eq!(plan.video_filter, expected_vf, "encoder={encoder:?}");
            assert!(
                !plan.video_filter.contains("in_range=full"),
                "NV12 input must never be rescaled full->tv for {encoder:?}: {}",
                plan.video_filter
            );
            assert_eq!(plan.output_pix_fmt, expected_pix_fmt, "encoder={encoder:?}");
        }
    }

    #[test]
    fn ffmpeg_pipe_nv12_preserves_tv_range_luma_without_double_compression() {
        let ffmpeg_ok = Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ffmpeg_ok {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("nv12_range.mp4");
        let w = 16u32;
        let h = 16u32;
        let encoding = EncodingConfig {
            crf: 0,
            preset: EncoderPreset::Fast,
        };
        let mut pipe = FfmpegPipe::spawn_with_options(
            &FfmpegPipeConfig {
                width: w,
                height: h,
                fps: 30,
                encoding: &encoding,
                output_path: &output,
                audio_path: None,
                duration_sec: None,
                prefer_nvenc: false,
            },
            &FfmpegSpawnOptions {
                pixel_format: PixelFormat::Nv12,
                transparent: false,
                alpha_codec: AlphaCodec::Auto,
                ..FfmpegSpawnOptions::default()
            },
        )
        .unwrap();

        let mut nv12 = vec![0u8; (w * h * 3 / 2) as usize];
        for row in 0..h as usize {
            for col in 0..w as usize {
                nv12[row * w as usize + col] = if col < (w / 2) as usize { 16 } else { 235 };
            }
        }
        for b in &mut nv12[(w * h) as usize..] {
            *b = 128;
        }
        pipe.write_bgra_frame(0, &nv12).unwrap();
        pipe.finish_pipe().unwrap();

        let decoded = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&output)
            .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        assert_eq!(
            decoded.stdout[0], 16,
            "black TV-range luma must stay 16 (not crushed to ~30)"
        );
        assert_eq!(
            decoded.stdout[w as usize - 1],
            235,
            "white TV-range luma must stay 235 (not crushed to ~218)"
        );
    }

    #[test]
    fn split_annexb_sps_gops_partitions_3_and_4_byte_start_codes() {
        let mut stream = Vec::new();
        // GOP 0: 4-byte start code SPS (0x67) + PPS (0x68) + IDR (0x65)
        stream.extend_from_slice(&[
            0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x68, 0xBB, 0, 0, 0, 1, 0x65, 0xCC,
        ]);
        let gop1_start = stream.len();
        // GOP 1: 3-byte start code SPS (0x27 -> nal_type 7) + IDR
        stream.extend_from_slice(&[0, 0, 1, 0x27, 0xDD, 0, 0, 1, 0x65, 0xEE]);
        let gops = split_annexb_sps_gops(&stream);
        assert_eq!(gops, vec![(0, gop1_start), (gop1_start, stream.len())]);
    }

    #[test]
    fn mux_h264_gop_buffers_reorders_out_of_order_chunks_cleanly() {
        let ffmpeg_ok = Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ffmpeg_ok {
            return;
        }
        let w = 64u32;
        let h = 48u32;
        let y_len = (w * h) as usize;
        let uv_len = ((w / 2) * (h / 2)) as usize;
        let make_chunk = |luma: u8| -> Vec<u8> {
            let mut enc = crate::FastH264Encoder::new(w, h, 30, 20, 2).unwrap();
            let mut yuv = vec![128u8; y_len + 2 * uv_len];
            yuv[..y_len].fill(luma);
            let mut buf = Vec::new();
            enc.encode_frame(&yuv, &mut buf);
            enc.encode_frame(&yuv, &mut buf);
            buf
        };
        // Supply chunks out of order (chunk 1 before chunk 0) and verify chronological muxing.
        let chunk0 = make_chunk(40);
        let chunk1 = make_chunk(200);
        let dir = tempfile::tempdir().unwrap();
        let out_mp4 = dir.path().join("reordered.mp4");
        mux_h264_gop_buffers_to_mp4(&[(1, chunk1), (0, chunk0)], 2, 30, &out_mp4, None, None)
            .unwrap();

        let decoded = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&out_mp4)
            .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        assert!(
            decoded.stderr.is_empty(),
            "stderr: {}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        let frame_bytes = y_len + 2 * uv_len;
        assert_eq!(decoded.stdout.len(), frame_bytes * 4);
        // Frames 0..2 come from chunk 0 (dark ~40); frames 2..4 come from chunk 1 (bright ~200).
        assert!(decoded.stdout[0] < 60);
        assert!(decoded.stdout[frame_bytes * 2] > 180);
    }
}
