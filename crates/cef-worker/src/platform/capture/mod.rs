//! Cross-platform capture backend abstraction for the CEF worker.
//!
//! PR 1 ships the existing CPU `OnPaint` path behind `AcceleratedCaptureBackend`; PR 2-4 add
//! OS-specific GPU capture backends implementing the same trait.

use crate::shm::WorkerShm;
pub use cef_rs_core::CaptureConfig;
use cef_rs_core::RenderResult;

pub mod cpu_fallback;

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

/// Abstract capture backend contract shared by CPU OnPaint and future GPU capture backends.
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
