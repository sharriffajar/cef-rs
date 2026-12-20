use crate::platform::shm::{Mapping, ShmAttachment};
use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
use std::collections::VecDeque;
use std::sync::Arc;

/// Computes `(slot_bytes, total_bytes)` with overflow checks and OS mapping-size bounds validation.
pub fn checked_pool_layout(
    slot_count: usize,
    width: u32,
    height: u32,
) -> RenderResult<(usize, usize)> {
    if slot_count == 0 || width == 0 || height == 0 {
        return Err(StructuredError::new(
            ErrorCode::InvalidArguments,
            format!("Invalid ShmPool dimensions: slot_count={slot_count}, width={width}, height={height}."),
            "Ensure width, height, and slot_count are positive.",
            false,
        ));
    }
    let slot_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                format!("BGRA frame size overflow for {width}x{height}."),
                "Use standard video resolutions up to 7680x4320.",
                false,
            )
        })?;
    let total_bytes = slot_count.checked_mul(slot_bytes).ok_or_else(|| {
        StructuredError::new(
            ErrorCode::InvalidArguments,
            format!(
                "Shared memory pool size overflow for {slot_count} slots of {slot_bytes} bytes."
            ),
            "Reduce --workers or output resolution.",
            false,
        )
    })?;
    if total_bytes > i64::MAX as usize {
        return Err(StructuredError::new(
            ErrorCode::InvalidArguments,
            format!("Shared memory pool size {total_bytes} exceeds OS mapping-size limit."),
            "Reduce --workers or output resolution.",
            false,
        ));
    }
    Ok((slot_bytes, total_bytes))
}

/// Owns the underlying platform shared-memory mapping (`memfd` on Linux, POSIX `shm_open`
/// on macOS, Win32 file mapping on Windows).
///
/// Safety invariant for `Send + Sync`: slot ownership is strictly exclusive by protocol
/// (worker writes a slot only between `AssignFrame` and `FrameReady`; FFmpeg writer thread
/// reads a slot only between `WriteSlot` and `EncodeWritten`), so no two threads/processes
/// access the same slot concurrently.
pub struct ShmRegion {
    mapping: Mapping,
    slot_count: usize,
    slot_bytes: usize,
    total_bytes: usize,
}

unsafe impl Send for ShmRegion {}
unsafe impl Sync for ShmRegion {}

impl ShmRegion {
    pub fn raw_fd(&self) -> i32 {
        self.mapping.raw_fd()
    }

    pub fn worker_attachment(&self) -> ShmAttachment {
        self.mapping.attachment()
    }

    pub fn slot_count(&self) -> usize {
        self.slot_count
    }

    pub fn slot_bytes(&self) -> usize {
        self.slot_bytes
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Returns a read-only byte slice covering `slot_id`.
    /// Panics if `slot_id >= self.slot_count`.
    pub fn slot_slice(&self, slot_id: usize) -> &[u8] {
        assert!(
            slot_id < self.slot_count,
            "slot_id {slot_id} out of bounds ({})",
            self.slot_count
        );
        let offset = slot_id * self.slot_bytes;
        unsafe { std::slice::from_raw_parts(self.mapping.as_ptr().add(offset), self.slot_bytes) }
    }

    /// Writes `data` into `slot_id` (used in tests and single-owner helpers).
    pub fn write_slot(&self, slot_id: usize, data: &[u8]) {
        assert!(
            slot_id < self.slot_count,
            "slot_id {slot_id} out of bounds ({})",
            self.slot_count
        );
        assert_eq!(
            data.len(),
            self.slot_bytes,
            "data length mismatch for slot {slot_id}"
        );
        let offset = slot_id * self.slot_bytes;
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.mapping.as_ptr().add(offset),
                self.slot_bytes,
            );
        }
    }
}

/// Parent-owned shared-memory BGRA frame ring buffer backed by the platform shared-memory layer.
pub struct ShmPool {
    region: Arc<ShmRegion>,
    free_slots: VecDeque<usize>,
    in_use: Vec<bool>,
}

impl ShmPool {
    pub fn new(slot_count: usize, width: u32, height: u32) -> RenderResult<Self> {
        let (slot_bytes, total_bytes) = checked_pool_layout(slot_count, width, height)?;
        let mapping = Mapping::create(total_bytes)?;
        let region = Arc::new(ShmRegion {
            mapping,
            slot_count,
            slot_bytes,
            total_bytes,
        });
        Ok(Self {
            region,
            free_slots: (0..slot_count).collect(),
            in_use: vec![false; slot_count],
        })
    }

    pub fn raw_fd(&self) -> i32 {
        self.region.raw_fd()
    }

    pub fn worker_attachment(&self) -> ShmAttachment {
        self.region.worker_attachment()
    }

    pub fn region(&self) -> Arc<ShmRegion> {
        Arc::clone(&self.region)
    }

    pub fn slot_count(&self) -> usize {
        self.region.slot_count()
    }

    pub fn slot_bytes(&self) -> usize {
        self.region.slot_bytes()
    }

    pub fn acquire(&mut self) -> Option<usize> {
        let slot_id = self.free_slots.pop_front()?;
        self.in_use[slot_id] = true;
        Some(slot_id)
    }

    pub fn release(&mut self, slot_id: usize) {
        if let Some(flag) = self.in_use.get_mut(slot_id) {
            if *flag {
                *flag = false;
                self.free_slots.push_back(slot_id);
            }
        }
    }

    pub fn is_in_use(&self, slot_id: usize) -> bool {
        self.in_use.get(slot_id).copied().unwrap_or(false)
    }

    pub fn slot_slice(&self, slot_id: usize) -> &[u8] {
        self.region.slot_slice(slot_id)
    }

    pub fn free_count(&self) -> usize {
        self.free_slots.len()
    }
}
