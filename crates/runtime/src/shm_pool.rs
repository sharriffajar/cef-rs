use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::Arc;

/// Computes `(slot_bytes, total_bytes)` with overflow checks and `off_t` bounds validation.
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
            format!("Shared memory pool size {total_bytes} exceeds OS off_t limit."),
            "Reduce --workers or output resolution.",
            false,
        ));
    }
    Ok((slot_bytes, total_bytes))
}

/// Owns the underlying Linux `memfd_create` descriptor and `MAP_SHARED` mapping.
///
/// Safety invariant for `Send + Sync`: slot ownership is strictly exclusive by protocol
/// (worker writes a slot only between `AssignFrame` and `FrameReady`; FFmpeg writer thread
/// reads a slot only between `WriteSlot` and `EncodeWritten`), so no two threads/processes
/// access the same slot concurrently.
pub struct ShmRegion {
    fd: i32,
    ptr: *mut u8,
    slot_count: usize,
    slot_bytes: usize,
    total_bytes: usize,
}

unsafe impl Send for ShmRegion {}
unsafe impl Sync for ShmRegion {}

impl ShmRegion {
    pub fn raw_fd(&self) -> i32 {
        self.fd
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
        unsafe { std::slice::from_raw_parts(self.ptr.add(offset), self.slot_bytes) }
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
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(offset), self.slot_bytes);
        }
    }
}

impl Drop for ShmRegion {
    fn drop(&mut self) {
        unsafe {
            if !self.ptr.is_null() {
                libc::munmap(self.ptr.cast::<libc::c_void>(), self.total_bytes);
            }
            if self.fd >= 0 {
                libc::close(self.fd);
            }
        }
    }
}

/// Parent-owned shared-memory BGRA frame ring buffer backed by Linux `memfd_create`.
pub struct ShmPool {
    region: Arc<ShmRegion>,
    free_slots: VecDeque<usize>,
    in_use: Vec<bool>,
}

impl ShmPool {
    pub fn new(slot_count: usize, width: u32, height: u32) -> RenderResult<Self> {
        let (slot_bytes, total_bytes) = checked_pool_layout(slot_count, width, height)?;

        let name = CString::new("cef-rs-frames").expect("static memfd name has no NUL");
        #[cfg(target_os = "linux")]
        let fd = unsafe {
            libc::syscall(
                libc::SYS_memfd_create,
                name.as_ptr(),
                libc::MFD_CLOEXEC as libc::c_uint,
            ) as i32
        };
        #[cfg(not(target_os = "linux"))]
        let fd: i32 = {
            let _ = name;
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                "memfd_create shared memory pool is only supported on Linux.",
                "Run cef-rs-renderer on Linux.",
                false,
            ));
        };

        if fd < 0 {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!("memfd_create failed: {}", std::io::Error::last_os_error()),
                "Verify kernel supports memfd_create (Linux >= 3.17).",
                true,
            ));
        }

        if unsafe { libc::ftruncate(fd, total_bytes as libc::off_t) } != 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::close(fd);
            }
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!("ftruncate({total_bytes}) on memfd failed: {err}"),
                "Verify sufficient system RAM / /dev/shm headroom for the configured resolution and --workers.",
                true,
            ));
        }

        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total_bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::close(fd);
            }
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!("mmap({total_bytes}) on memfd failed: {err}"),
                "Verify virtual address space and memory limits.",
                true,
            ));
        }

        let region = Arc::new(ShmRegion {
            fd,
            ptr: mapped.cast::<u8>(),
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
