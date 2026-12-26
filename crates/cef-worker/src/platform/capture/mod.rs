//! Cross-platform capture backend abstraction for the CEF worker.
//!
//! Ships `CpuOnPaintBackend` alongside OS-specific GPU accelerated capture backends
//! (`WinD3D11CaptureBackend`, `LinuxDmaBufCaptureBackend`, `MacOsIoSurfaceCaptureBackend`).

use crate::shm::WorkerShm;
pub use cef_rs_core::CaptureConfig;
use cef_rs_core::{PixelFormat, RenderResult};

pub mod cpu_fallback;
#[cfg(target_os = "linux")]
pub mod linux_dmabuf;
#[cfg(target_os = "macos")]
pub mod macos_iosurface;
#[cfg(target_os = "windows")]
pub mod win_d3d11;
pub mod yuv420p;

/// Descriptor of a frame whose paint is ready to be verified and copied into SHM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingGpuFrame {
    pub tab_id: usize,
    pub frame: u32,
    pub slot_id: usize,
    pub width: u32,
    pub height: u32,
}

#[allow(dead_code)]
impl PendingGpuFrame {
    pub fn new(tab_id: usize, frame: u32, slot_id: usize, width: u32, height: u32) -> Self {
        Self {
            tab_id,
            frame,
            slot_id,
            width,
            height,
        }
    }
}

/// Normalized GPU adapter candidate metadata used for deterministic multi-GPU selection across
/// Windows DXGI and Linux Vulkan/DRM capture backends.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct GpuAdapterCandidate {
    pub name: String,
    pub vendor_id: u32,
    pub is_discrete: bool,
    pub is_software: bool,
    pub luid: Option<(i32, u32)>,
    pub drm_node: Option<String>,
}

/// Formats a Windows `LUID` into Chromium's `--use-adapter-luid=<HighPart>,<LowPart>` value.
#[allow(dead_code)]
pub fn format_adapter_luid_switch(high: i32, low: u32) -> String {
    format!("{high},{low}")
}

/// Parses an environment flag such as `CEF_RS_VK_VALIDATION` or `CEF_RS_D3D11_DEBUG`.
#[allow(dead_code)]
pub fn parse_env_truthy(raw: Option<&str>) -> bool {
    raw.map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on" | "strict"
        )
    })
    .unwrap_or(false)
}

#[allow(dead_code)]
pub fn parse_env_strict(raw: Option<&str>) -> bool {
    raw.map(|v| v.trim().eq_ignore_ascii_case("strict"))
        .unwrap_or(false)
}

fn matches_adapter_selector(idx: usize, candidate: &GpuAdapterCandidate, selector: &str) -> bool {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(wanted_idx) = trimmed.parse::<usize>() {
        if wanted_idx == idx {
            return true;
        }
    }
    if let Some((high, low)) = candidate.luid {
        let comma = format!("{high},{low}");
        let colon = format!("{high}:{low}");
        if trimmed == comma || trimmed == colon {
            return true;
        }
        let combined = ((high as u64) << 32) | (low as u64);
        if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            if u64::from_str_radix(hex, 16).ok() == Some(combined) {
                return true;
            }
        }
    }
    if let Some(node) = &candidate.drm_node {
        if node == trimmed || node.ends_with(&format!("/{trimmed}")) {
            return true;
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    if candidate.name.to_ascii_lowercase().contains(&lower) {
        return true;
    }
    match lower.as_str() {
        "nvidia" => candidate.vendor_id == 0x10de,
        "amd" | "radeon" => candidate.vendor_id == 0x1002,
        "intel" => candidate.vendor_id == 0x8086,
        _ => false,
    }
}

/// Selects the best GPU adapter index from `candidates`, honoring an explicit `selector`
/// (`CEF_RS_GPU_ADAPTER` or `CEF_RS_DRM_NODE`: index, `<high>,<low>` LUID, `/dev/dri/renderD*`,
/// or vendor/name substring). Software adapters are skipped unless explicitly selected.
/// When `prefer_discrete` is true (Linux Vulkan), discrete GPUs rank ahead of integrated GPUs;
/// when false (Windows DXGI), DXGI's OS primary-adapter order is preserved by default.
#[allow(dead_code)]
pub fn select_gpu_adapter_index(
    candidates: &[GpuAdapterCandidate],
    selector: Option<&str>,
    prefer_discrete: bool,
) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }
    if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        // Prefer hardware matches first; fall back to software only if explicitly named.
        if let Some(idx) = candidates
            .iter()
            .enumerate()
            .find(|(idx, c)| !c.is_software && matches_adapter_selector(*idx, c, sel))
            .map(|(idx, _)| idx)
        {
            return Some(idx);
        }
        return candidates
            .iter()
            .enumerate()
            .find(|(idx, c)| matches_adapter_selector(*idx, c, sel))
            .map(|(idx, _)| idx);
    }
    if prefer_discrete {
        if let Some(idx) = candidates
            .iter()
            .enumerate()
            .find(|(_, c)| !c.is_software && c.is_discrete)
            .map(|(idx, _)| idx)
        {
            return Some(idx);
        }
    }
    candidates
        .iter()
        .enumerate()
        .find(|(_, c)| !c.is_software)
        .map(|(idx, _)| idx)
}

/// Abstract capture backend contract shared by CPU OnPaint and OS GPU capture backends.
pub trait AcceleratedCaptureBackend: Send {
    /// Backend name advertised in `ActiveCaptureCaps.backend`.
    fn name(&self) -> &'static str;

    /// Accepts/queues a paint buffer for processing.
    fn submit_paint(&mut self, paint: &[u8]) -> RenderResult<()>;

    /// Extracts the frame sentinel token from the extra bottom OSR row.
    fn read_sentinel(&self, paint: &[u8], width: u32, logical_height: u32) -> Option<u32>;

    /// Copies verified logical pixels into the parent-owned SHM slot, applying straight-alpha
    /// conversion when requested.
    fn copy_verified_to_shm(
        &mut self,
        paint: &[u8],
        shm: &WorkerShm,
        slot_id: usize,
        config: &CaptureConfig,
    ) -> RenderResult<()>;

    /// Releases a previously retained backend slot (no-op for CPU OnPaint).
    fn release_slot(&mut self, slot_id: usize);
}

/// Branchless integer/LUT premultiplied -> straight alpha conversion.
///
/// `UNPREMULTIPLY_LUT[alpha][channel]` rounds `channel * 255 / alpha` to nearest; alpha 0 maps
/// every channel to 0 and alpha 255 is the identity. Maximum error versus exact rounding is
/// bounded by 1 LSB for partial alpha.
#[allow(clippy::manual_checked_ops)]
const fn build_unpremultiply_lut() -> [[u8; 256]; 256] {
    let mut lut = [[0u8; 256]; 256];
    let mut alpha = 0usize;
    while alpha < 256 {
        let mut channel = 0usize;
        while channel < 256 {
            lut[alpha][channel] = if alpha == 0 {
                0
            } else {
                let value = (channel * 255 + alpha / 2) / alpha;
                if value > 255 {
                    255
                } else {
                    value as u8
                }
            };
            channel += 1;
        }
        alpha += 1;
    }
    lut
}

pub static UNPREMULTIPLY_LUT: [[u8; 256]; 256] = build_unpremultiply_lut();

/// Converts premultiplied BGRA bytes to straight BGRA in place via the LUT (branchless per pixel).
pub fn unpremultiply_bgra_to_bgra(src: &[u8], dst: &mut [u8]) {
    assert_eq!(src.len(), dst.len());
    assert_eq!(src.len() % 4, 0);
    for (s, d) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        let alpha = s[3] as usize;
        let row = &UNPREMULTIPLY_LUT[alpha];
        d[0] = row[s[0] as usize];
        d[1] = row[s[1] as usize];
        d[2] = row[s[2] as usize];
        d[3] = s[3];
    }
}

/// Converts premultiplied BGRA bytes to straight RGBA for RGBA-oriented consumers.
#[allow(dead_code)]
pub fn unpremultiply_bgra_to_rgba(src: &[u8], dst: &mut [u8]) {
    assert_eq!(src.len(), dst.len());
    assert_eq!(src.len() % 4, 0);
    for (s, d) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        let alpha = s[3] as usize;
        let row = &UNPREMULTIPLY_LUT[alpha];
        d[0] = row[s[2] as usize];
        d[1] = row[s[1] as usize];
        d[2] = row[s[0] as usize];
        d[3] = s[3];
    }
}

/// Returns true when the extra sentinel pixel is present and opaque (`alpha = 255`).
pub fn sentinel_pixel_is_opaque(paint: &[u8], width: u32, logical_height: u32) -> bool {
    let logical = (width as usize)
        .saturating_mul(logical_height as usize)
        .saturating_mul(4);
    paint
        .get(logical..logical + 4)
        .is_some_and(|pixel| pixel[3] == 255)
}

/// Frame sentinel token used by the worker/JS bridge (`frame + 1` padded to 24 bits, non-zero).
#[allow(dead_code)]
pub fn frame_sentinel_token_for(frame: u32) -> u32 {
    let token = frame.wrapping_add(1) & 0x00FF_FFFF;
    if token == 0 {
        1
    } else {
        token
    }
}

/// Lockstep 3-slot async staging ring shared by GPU capture backends.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub const CAPTURE_RING_DEPTH: usize = 3;

#[derive(Debug, Clone)]
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub struct CaptureRing {
    busy: [bool; CAPTURE_RING_DEPTH],
    next: usize,
    pub stale_discards: u64,
}

impl Default for CaptureRing {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl CaptureRing {
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub fn new() -> Self {
        Self {
            busy: [false; CAPTURE_RING_DEPTH],
            next: 0,
            stale_discards: 0,
        }
    }

    /// Acquires the next free ring slot, wrapping through all 3 slots.
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub fn acquire(&mut self) -> Option<usize> {
        for offset in 0..CAPTURE_RING_DEPTH {
            let idx = (self.next + offset) % CAPTURE_RING_DEPTH;
            if !self.busy[idx] {
                self.busy[idx] = true;
                self.next = (idx + 1) % CAPTURE_RING_DEPTH;
                return Some(idx);
            }
        }
        None
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub fn release(&mut self, slot: usize) {
        if let Some(busy) = self.busy.get_mut(slot) {
            *busy = false;
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_busy(&self, slot: usize) -> bool {
        self.busy.get(slot).copied().unwrap_or(false)
    }
}

/// Fenced sentinel verification helper: stale mismatch releases the slot and never invokes copy.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub fn finalize_capture_slot<F>(
    ring: &mut CaptureRing,
    slot: usize,
    sentinel_token: Option<u32>,
    expected_token: u32,
    mut copy_verified: F,
) -> bool
where
    F: FnMut() -> RenderResult<()>,
{
    if sentinel_token != Some(expected_token) {
        ring.stale_discards += 1;
        ring.release(slot);
        return false;
    }
    let _ = copy_verified();
    ring.release(slot);
    true
}

/// Decodes a DXGI BGRA 4-byte sentinel readback: bytes are (B, G, R, A) and alpha must be 255.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub fn decode_dxgi_sentinel_bgra(pixel: [u8; 4]) -> Option<u32> {
    if pixel[3] != 255 {
        return None;
    }
    Some(((pixel[0] as u32) << 16) | ((pixel[1] as u32) << 8) | (pixel[2] as u32))
}

/// Packs pitched BGRA staging rows into tightly packed BGRA (optionally straight-alpha via LUT).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn pack_bgra_to_shm(
    src: &[u8],
    width: u32,
    height: u32,
    row_pitch: usize,
    dst: &mut [u8],
    unpremultiply: bool,
) -> RenderResult<()> {
    let row_bytes = width as usize * 4;
    let required = row_bytes * height as usize;
    if row_pitch < row_bytes || src.len() < row_pitch.saturating_mul(height as usize) {
        return Err(cef_rs_core::StructuredError::new(
            cef_rs_core::ErrorCode::InternalError,
            format!(
                "Invalid pitched BGRA staging layout: src={} bytes, row_pitch={row_pitch}, need {row_bytes}x{height}.",
                src.len()
            ),
            "Verify D3D11 mapped subresource RowPitch and dimensions.",
            false,
        ));
    }
    if dst.len() != required {
        return Err(cef_rs_core::StructuredError::new(
            cef_rs_core::ErrorCode::InternalError,
            format!(
                "BGRA destination size mismatch: got {}, expected {required}.",
                dst.len()
            ),
            "Verify negotiated frame_bytes and dimensions.",
            false,
        ));
    }
    for y in 0..height as usize {
        let src_row = &src[y * row_pitch..y * row_pitch + row_bytes];
        let dst_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
        if unpremultiply {
            unpremultiply_bgra_to_bgra(src_row, dst_row);
        } else {
            dst_row.copy_from_slice(src_row);
        }
    }
    Ok(())
}

/// Packs pitched NV12 Y/UV planes into tightly packed NV12 (`Y: H*W`, `UV: H/2*W`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn pack_nv12_to_shm(
    y_src: &[u8],
    uv_src: &[u8],
    width: u32,
    height: u32,
    row_pitch: usize,
    dst: &mut [u8],
) -> RenderResult<()> {
    let w = width as usize;
    let h = height as usize;
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(cef_rs_core::StructuredError::new(
            cef_rs_core::ErrorCode::InvalidArguments,
            format!("NV12 requires even dimensions, got {width}x{height}."),
            "Use even width and height.",
            false,
        ));
    }
    let required = w * h * 3 / 2;
    if row_pitch < w
        || y_src.len() < row_pitch.saturating_mul(h)
        || uv_src.len() < row_pitch.saturating_mul(h / 2)
    {
        return Err(cef_rs_core::StructuredError::new(
            cef_rs_core::ErrorCode::InternalError,
            format!(
                "Invalid pitched NV12 staging layout: row_pitch={row_pitch}, Y={} bytes, UV={} bytes, need {w}x{h}.",
                y_src.len(),
                uv_src.len()
            ),
            "Verify D3D11 mapped NV12 RowPitch and dimensions.",
            false,
        ));
    }
    if dst.len() != required {
        return Err(cef_rs_core::StructuredError::new(
            cef_rs_core::ErrorCode::InternalError,
            format!(
                "NV12 destination size mismatch: got {}, expected {required}.",
                dst.len()
            ),
            "Verify negotiated frame_bytes and dimensions.",
            false,
        ));
    }
    for y in 0..h {
        dst[y * w..(y + 1) * w].copy_from_slice(&y_src[y * row_pitch..y * row_pitch + w]);
    }
    let uv_base = w * h;
    for y in 0..h / 2 {
        let d = uv_base + y * w;
        dst[d..d + w].copy_from_slice(&uv_src[y * row_pitch..y * row_pitch + w]);
    }
    Ok(())
}

/// Decodes a 4-byte sentinel in BGRA_8888 or RGBA_8888 byte order, requiring alpha == 255.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn decode_sentinel_pixel(pixel: [u8; 4], pix_fmt: PixelFormat) -> Option<u32> {
    if pixel[3] != 255 {
        return None;
    }
    match pix_fmt {
        PixelFormat::Rgba8 => {
            Some(((pixel[2] as u32) << 16) | ((pixel[1] as u32) << 8) | pixel[0] as u32)
        }
        _ => Some(((pixel[0] as u32) << 16) | ((pixel[1] as u32) << 8) | pixel[2] as u32),
    }
}

/// Packs pitched RGBA staging rows into tightly packed BGRA for SHM/FFmpeg.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn pack_rgba_to_shm(
    src: &[u8],
    width: u32,
    height: u32,
    row_pitch: usize,
    dst: &mut [u8],
    unpremultiply: bool,
) -> RenderResult<()> {
    let row_bytes = width as usize * 4;
    let required = row_bytes * height as usize;
    if row_pitch < row_bytes
        || src.len() < row_pitch.saturating_mul(height as usize)
        || dst.len() != required
    {
        return Err(cef_rs_core::StructuredError::new(
            cef_rs_core::ErrorCode::InternalError,
            "Invalid pitched RGBA staging layout.",
            "Verify mapped RowPitch and dimensions.",
            false,
        ));
    }
    for y in 0..height as usize {
        let src_row = &src[y * row_pitch..y * row_pitch + row_bytes];
        let dst_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
        if unpremultiply {
            // Channel-0 <-> Channel-2 swizzle is an involution, so `unpremultiply_bgra_to_rgba`
            // converts premultiplied RGBA directly into straight BGRA in one zero-alloc pass.
            unpremultiply_bgra_to_rgba(src_row, dst_row);
        } else {
            for (s, d) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_adapter_selection_honors_selector_luid_drm_node_and_skips_software() {
        let candidates = vec![
            GpuAdapterCandidate {
                name: "llvmpipe (LLVM 17)".to_string(),
                vendor_id: 0x10005,
                is_discrete: false,
                is_software: true,
                luid: None,
                drm_node: None,
            },
            GpuAdapterCandidate {
                name: "Intel(R) Iris(R) Xe Graphics".to_string(),
                vendor_id: 0x8086,
                is_discrete: false,
                is_software: false,
                luid: Some((0, 40123)),
                drm_node: Some("/dev/dri/renderD128".to_string()),
            },
            GpuAdapterCandidate {
                name: "NVIDIA GeForce RTX 4060".to_string(),
                vendor_id: 0x10de,
                is_discrete: true,
                is_software: false,
                luid: Some((0, 55839)),
                drm_node: Some("/dev/dri/renderD129".to_string()),
            },
        ];

        // Default with prefer_discrete=false preserves DXGI primary order while skipping software.
        assert_eq!(select_gpu_adapter_index(&candidates, None, false), Some(1));
        // Default with prefer_discrete=true picks the discrete GPU on multi-GPU Linux hosts.
        assert_eq!(select_gpu_adapter_index(&candidates, None, true), Some(2));
        // Explicit selectors: LUID, DRM render node, vendor keyword, index.
        assert_eq!(
            select_gpu_adapter_index(&candidates, Some("0,55839"), false),
            Some(2)
        );
        assert_eq!(
            select_gpu_adapter_index(&candidates, Some("/dev/dri/renderD128"), true),
            Some(1)
        );
        assert_eq!(
            select_gpu_adapter_index(&candidates, Some("renderD129"), false),
            Some(2)
        );
        assert_eq!(
            select_gpu_adapter_index(&candidates, Some("intel"), true),
            Some(1)
        );
        assert_eq!(
            select_gpu_adapter_index(&candidates, Some("nvidia"), false),
            Some(2)
        );
        assert_eq!(
            select_gpu_adapter_index(&candidates, Some("1"), true),
            Some(1)
        );
        // Unknown explicit selector returns None instead of silently picking the wrong GPU.
        assert_eq!(
            select_gpu_adapter_index(&candidates, Some("nonexistent-gpu"), true),
            None
        );
        assert_eq!(format_adapter_luid_switch(0, 55839), "0,55839");
    }

    #[test]
    fn straight_alpha_lut_accuracy_covers_all_256_alpha_levels() {
        for (alpha, row) in UNPREMULTIPLY_LUT.iter().enumerate() {
            for (channel, &got_u8) in row.iter().enumerate() {
                let got = got_u8 as i32;
                let expected = if alpha == 0 {
                    0
                } else {
                    ((channel as f64) * 255.0 / (alpha as f64)).round() as i32
                };
                let expected = expected.min(255);
                let diff = (got - expected).abs();
                if alpha == 0 || alpha == 255 {
                    assert_eq!(
                        diff, 0,
                        "exact match required at alpha={alpha} channel={channel}"
                    );
                } else {
                    assert!(
                        diff <= 1,
                        "alpha={alpha} channel={channel} got={got} expected={expected}"
                    );
                }
            }
        }
        assert_eq!(UNPREMULTIPLY_LUT[0][255], 0);
        for (c, &value) in UNPREMULTIPLY_LUT[255].iter().enumerate() {
            assert_eq!(value, c as u8);
        }
    }

    #[test]
    fn unpremultiply_bgra_produces_straight_color_without_dark_halo() {
        // Premultiplied 50% alpha: straight RGB should be ~255; BGRA source (B=128,G=128,R=128,A=128)
        let src = [128u8, 128, 128, 128, 255, 0, 0, 0, 0, 10, 20, 255];
        let mut dst = vec![0u8; src.len()];
        unpremultiply_bgra_to_bgra(&src, &mut dst);
        assert_eq!(&dst[0..3], &[255, 255, 255]);
        assert_eq!(dst[3], 128);
        assert_eq!(&dst[4..8], &[0, 0, 0, 0]);
        assert_eq!(&dst[8..12], &[0, 10, 20, 255]);
    }
    #[test]
    fn nv12_and_bgra_row_pitch_packing_handles_padding() {
        // NV12 4x4: Y row pitch 8 (4 padding), UV row pitch 8 (2 rows).
        let mut y = vec![0xEEu8; 8 * 4];
        for row in 0..4 {
            for col in 0..4 {
                y[row * 8 + col] = (row * 10 + col) as u8;
            }
        }
        let mut uv = vec![0xDDu8; 8 * 2];
        for row in 0..2 {
            for col in 0..4 {
                uv[row * 8 + col] = 0x80 + (row * 4 + col) as u8;
            }
        }
        let mut nv12 = vec![0u8; 4 * 4 * 3 / 2];
        pack_nv12_to_shm(&y, &uv, 4, 4, 8, &mut nv12).unwrap();
        assert_eq!(&nv12[0..4], &[0, 1, 2, 3]);
        assert_eq!(&nv12[16..20], &[0x80, 0x81, 0x82, 0x83]);
        assert_eq!(nv12.len(), 24);

        // BGRA 2x2 with pitch 12 (4 bytes padding); premultiplied alpha unpremultiplied.
        let mut src = vec![0xAAu8; 12 * 2];
        src[0..4].copy_from_slice(&[128, 128, 128, 128]);
        src[4..8].copy_from_slice(&[10, 20, 30, 255]);
        src[12..16].copy_from_slice(&[0, 0, 0, 0]);
        src[16..20].copy_from_slice(&[1, 2, 3, 255]);
        let mut bgra = vec![0u8; 2 * 2 * 4];
        pack_bgra_to_shm(&src, 2, 2, 12, &mut bgra, true).unwrap();
        assert_eq!(&bgra[0..4], &[255, 255, 255, 128]);
        assert_eq!(&bgra[4..8], &[10, 20, 30, 255]);
        assert_eq!(&bgra[8..12], &[0, 0, 0, 0]);
        assert_eq!(&bgra[12..16], &[1, 2, 3, 255]);
    }

    #[test]
    fn dxgi_bgra_sentinel_decoding_validates_alpha_and_token() {
        let token = frame_token_for_test(42);
        let pixel = [
            ((token >> 16) & 0xFF) as u8,
            ((token >> 8) & 0xFF) as u8,
            (token & 0xFF) as u8,
            255,
        ];
        assert_eq!(decode_dxgi_sentinel_bgra(pixel), Some(token));
        let mut translucent = pixel;
        translucent[3] = 254;
        assert_eq!(decode_dxgi_sentinel_bgra(translucent), None);
    }

    fn frame_token_for_test(frame: u32) -> u32 {
        let token = frame.wrapping_add(1) & 0x00FF_FFFF;
        if token == 0 {
            1
        } else {
            token
        }
    }

    #[test]
    fn three_slot_ring_wraps_and_stale_mismatch_never_copies() {
        let mut ring = CaptureRing::new();
        assert_eq!(ring.acquire(), Some(0));
        assert_eq!(ring.acquire(), Some(1));
        assert_eq!(ring.acquire(), Some(2));
        assert_eq!(ring.acquire(), None);
        assert!(ring.is_busy(1));
        ring.release(1);
        assert_eq!(ring.acquire(), Some(1));
        assert_eq!(ring.acquire(), None);

        let copied = std::cell::Cell::new(0);
        let stale = finalize_capture_slot(&mut ring, 0, Some(999), 42, || {
            copied.set(copied.get() + 1);
            Ok(())
        });
        assert!(!stale);
        assert_eq!(copied.get(), 0, "stale mismatch must never copy to SHM");
        assert!(!ring.is_busy(0));
        assert_eq!(ring.stale_discards, 1);

        let ok = finalize_capture_slot(&mut ring, 2, Some(42), 42, || {
            copied.set(copied.get() + 1);
            Ok(())
        });
        assert!(ok);
        assert_eq!(copied.get(), 1);
        assert!(!ring.is_busy(2));
        // Wrap back around to slot 0 after release.
        assert_eq!(ring.acquire(), Some(2));
    }
    #[test]
    fn bgra_and_rgba_sentinel_decoding_validates_alpha() {
        let token = 0x123456u32;
        let rgba = [
            (token & 0xFF) as u8,
            ((token >> 8) & 0xFF) as u8,
            ((token >> 16) & 0xFF) as u8,
            255,
        ];
        assert_eq!(decode_sentinel_pixel(rgba, PixelFormat::Rgba8), Some(token));
        assert_eq!(decode_dxgi_sentinel_bgra(rgba), Some(0x563412));
        let bgra = [
            ((token >> 16) & 0xFF) as u8,
            ((token >> 8) & 0xFF) as u8,
            (token & 0xFF) as u8,
            255,
        ];
        assert_eq!(decode_sentinel_pixel(bgra, PixelFormat::Bgra8), Some(token));
    }

    #[test]
    fn pack_rgba_to_shm_preserves_distinct_rgb_channels_with_and_without_unpremultiply() {
        // 2x2 RGBA with row_pitch=12 (4 padding bytes/row) and distinct R,G,B values so any
        // accidental double-swap of Red and Blue fails immediately.
        let mut src = vec![0xEEu8; 12 * 2];
        // Row 0: premultiplied RGBA (R=128, G=64, B=32, A=128) -> straight BGRA (B=64, G=128, R=255, A=128)
        src[0..4].copy_from_slice(&[128, 64, 32, 128]);
        // Row 0 col 1: opaque RGBA (R=10, G=20, B=30, A=255) -> BGRA (B=30, G=20, R=10, A=255)
        src[4..8].copy_from_slice(&[10, 20, 30, 255]);
        // Row 1 col 0: transparent RGBA (R=99, G=88, B=77, A=0) -> straight BGRA (0, 0, 0, 0)
        src[12..16].copy_from_slice(&[99, 88, 77, 0]);
        // Row 1 col 1: opaque RGBA (R=200, G=100, B=50, A=255) -> BGRA (B=50, G=100, R=200, A=255)
        src[16..20].copy_from_slice(&[200, 100, 50, 255]);

        let mut straight_bgra = vec![0u8; 2 * 2 * 4];
        pack_rgba_to_shm(&src, 2, 2, 12, &mut straight_bgra, true).unwrap();
        assert_eq!(&straight_bgra[0..4], &[64, 128, 255, 128]);
        assert_eq!(&straight_bgra[4..8], &[30, 20, 10, 255]);
        assert_eq!(&straight_bgra[8..12], &[0, 0, 0, 0]);
        assert_eq!(&straight_bgra[12..16], &[50, 100, 200, 255]);

        let mut premul_bgra = vec![0u8; 2 * 2 * 4];
        pack_rgba_to_shm(&src, 2, 2, 12, &mut premul_bgra, false).unwrap();
        assert_eq!(&premul_bgra[0..4], &[32, 64, 128, 128]);
        assert_eq!(&premul_bgra[4..8], &[30, 20, 10, 255]);
        assert_eq!(&premul_bgra[8..12], &[77, 88, 99, 0]);
        assert_eq!(&premul_bgra[12..16], &[50, 100, 200, 255]);
    }
}
