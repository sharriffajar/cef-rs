use super::{sentinel_pixel_is_opaque, unpremultiply_bgra_to_bgra, AcceleratedCaptureBackend};
use crate::shm::WorkerShm;
use cef_rs_core::{AlphaMode, CaptureConfig, ErrorCode, RenderResult, StructuredError};

/// PR 1 CPU capture backend wrapping the existing `OnPaint` BGRA buffer flow.
#[derive(Debug, Default)]
pub struct CpuOnPaintBackend;

impl CpuOnPaintBackend {
    pub fn new() -> Self {
        Self
    }
}

impl AcceleratedCaptureBackend for CpuOnPaintBackend {
    fn name(&self) -> &'static str {
        "cpu-onpaint"
    }

    fn submit_paint(&mut self, _paint: &[u8]) -> RenderResult<()> {
        Ok(())
    }

    fn read_sentinel(&self, paint: &[u8], width: u32, logical_height: u32) -> Option<u32> {
        if !sentinel_pixel_is_opaque(paint, width, logical_height) {
            return None;
        }
        let logical = (width as usize)
            .checked_mul(logical_height as usize)?
            .checked_mul(4)?;
        let pixel = paint.get(logical..logical + 4)?;
        Some(((pixel[0] as u32) << 16) | ((pixel[1] as u32) << 8) | (pixel[2] as u32))
    }

    fn copy_verified_to_shm(
        &mut self,
        paint: &[u8],
        shm: &WorkerShm,
        slot_id: usize,
        config: &CaptureConfig,
    ) -> RenderResult<()> {
        let logical_len = shm
            .width()
            .checked_mul(shm.height())
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| {
                StructuredError::new(
                    ErrorCode::InternalError,
                    "Worker SHM dimensions overflow BGRA frame size.",
                    "Reduce resolution.",
                    false,
                )
            })? as usize;
        let frame = paint.get(..logical_len).ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InternalError,
                "OnPaint buffer is smaller than logical frame size.",
                "Verify viewport geometry.",
                false,
            )
        })?;
        if config.transparent && config.alpha_mode == AlphaMode::Straight {
            let mut straight = vec![0u8; logical_len];
            unpremultiply_bgra_to_bgra(frame, &mut straight);
            shm.write_slot(slot_id, &straight)
        } else {
            shm.write_slot(slot_id, frame)
        }
    }

    fn release_slot(&mut self, _slot_id: usize) {}
}
