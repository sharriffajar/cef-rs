use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
use std::ptr::NonNull;

/// Worker-side read/write mapping of the parent-owned Linux `memfd` BGRA frame pool.
pub struct WorkerShm {
    fd: i32,
    ptr: NonNull<u8>,
    slot_count: usize,
    slot_bytes: usize,
    total_bytes: usize,
}

unsafe impl Send for WorkerShm {}
unsafe impl Sync for WorkerShm {}

impl WorkerShm {
    /// Validates `fstat(fd).st_size >= slot_count * slot_bytes` BEFORE calling `mmap` to
    /// prevent `SIGBUS` on truncated or invalid shared-memory descriptors.
    pub fn from_raw_fd(fd: i32, slot_count: usize, width: u32, height: u32) -> RenderResult<Self> {
        if fd < 0 || slot_count == 0 || width == 0 || height == 0 {
            return Err(StructuredError::new(
                ErrorCode::InvalidArguments,
                format!(
                    "Invalid worker shm args: fd={fd}, slot_count={slot_count}, {width}x{height}."
                ),
                "Launch cef-rs-worker via cef-rs-renderer.",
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
                format!("Worker shm total byte size overflow for {slot_count} slots."),
                "Reduce --workers or resolution.",
                false,
            )
        })?;

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "fstat(shm_fd={fd}) failed: {}",
                    std::io::Error::last_os_error()
                ),
                "Verify parent mapped --shm-fd cleanly with FD_CLOEXEC cleared.",
                true,
            ));
        }
        if st.st_size < 0 || (st.st_size as u64) < (total_bytes as u64) {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "Shared memory fd {fd} is undersized: got {} bytes, need at least {total_bytes} bytes.",
                    st.st_size
                ),
                "Ensure --slot-count and dimensions match the parent ShmPool.",
                false,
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
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "mmap({total_bytes}) on shm_fd={fd} failed: {}",
                    std::io::Error::last_os_error()
                ),
                "Verify virtual address space and memory limits.",
                true,
            ));
        }
        let ptr = NonNull::new(mapped.cast::<u8>()).ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InternalError,
                "mmap returned null pointer for shm_fd.",
                "Retry the render.",
                true,
            )
        })?;

        Ok(Self {
            fd,
            ptr,
            slot_count,
            slot_bytes,
            total_bytes,
        })
    }

    /// Copies a BGRA frame slice directly into `slot_id` inside the mapped `memfd`.
    pub fn write_slot(&self, slot_id: usize, data: &[u8]) -> RenderResult<()> {
        if slot_id >= self.slot_count {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "Assigned slot_id {slot_id} out of range (slot_count={}).",
                    self.slot_count
                ),
                "Internal IPC slot index mismatch.",
                false,
            ));
        }
        if data.len() != self.slot_bytes {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "BGRA buffer length {} does not match shm slot size {}.",
                    data.len(),
                    self.slot_bytes
                ),
                "Verify browser viewport matches requested width and height.",
                false,
            ));
        }
        let offset = slot_id * self.slot_bytes;
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.ptr.as_ptr().add(offset),
                self.slot_bytes,
            );
        }
        Ok(())
    }
}

impl Drop for WorkerShm {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast::<libc::c_void>(), self.total_bytes);
            if self.fd >= 0 {
                libc::close(self.fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_shm_fstat_rejects_undersized_memfd_and_writes_valid_slots() {
        let name = CString::new("cef-rs-test-shm").unwrap();
        let fd = unsafe {
            libc::syscall(
                libc::SYS_memfd_create,
                name.as_ptr(),
                libc::MFD_CLOEXEC as libc::c_uint,
            ) as i32
        };
        assert!(fd >= 0);

        // Truncate to 16 bytes when 2 slots of 4x4 BGRA need 128 bytes -> must reject before mmap!
        assert_eq!(unsafe { libc::ftruncate(fd, 16) }, 0);
        let err = WorkerShm::from_raw_fd(fd, 2, 4, 4).err().unwrap();
        assert_eq!(err.code, ErrorCode::InternalError);
        assert!(err.message.contains("undersized"));

        // Resize to full 128 bytes -> must succeed and write cleanly.
        assert_eq!(unsafe { libc::ftruncate(fd, 128) }, 0);
        let shm = WorkerShm::from_raw_fd(fd, 2, 4, 4).unwrap();
        let payload = vec![0xABu8; 64];
        shm.write_slot(1, &payload).unwrap();
        assert!(shm.write_slot(2, &payload).is_err());
    }
}
