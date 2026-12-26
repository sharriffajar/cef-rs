//! Unix worker platform primitives.

pub mod shm {
    use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
    #[cfg(target_os = "macos")]
    use std::ffi::CString;
    use std::ptr::NonNull;

    /// Worker-side read/write mapping of the parent-owned shared-memory BGRA frame pool.
    pub struct WorkerShm {
        #[cfg(target_os = "linux")]
        fd: i32,
        #[cfg(target_os = "macos")]
        fd: i32,
        ptr: NonNull<u8>,
        slot_count: usize,
        slot_bytes: usize,
        total_bytes: usize,
        width: u32,
        height: u32,
    }

    unsafe impl Send for WorkerShm {}
    unsafe impl Sync for WorkerShm {}

    fn checked_sizes(
        slot_count: usize,
        width: u32,
        height: u32,
        pix_fmt: cef_rs_core::PixelFormat,
    ) -> RenderResult<(usize, usize)> {
        if slot_count == 0 || width == 0 || height == 0 {
            return Err(StructuredError::new(
                ErrorCode::InvalidArguments,
                format!("Invalid worker shm args: slot_count={slot_count}, {width}x{height}."),
                "Launch cef-rs-worker via cef-rs-renderer.",
                false,
            ));
        }
        let slot_bytes = pix_fmt.frame_bytes(width, height).ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                format!("Capture frame size overflow for {width}x{height} ({pix_fmt:?})."),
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
        Ok((slot_bytes, total_bytes))
    }

    #[cfg(target_os = "linux")]
    fn map_validated(
        fd: i32,
        slot_count: usize,
        width: u32,
        height: u32,
        pix_fmt: cef_rs_core::PixelFormat,
    ) -> RenderResult<WorkerShm> {
        if fd < 0 {
            return Err(StructuredError::new(
                ErrorCode::InvalidArguments,
                "Invalid worker shm args: fd is negative.",
                "Launch cef-rs-worker via cef-rs-renderer.",
                false,
            ));
        }
        let (slot_bytes, total_bytes) = checked_sizes(slot_count, width, height, pix_fmt)?;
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
        Ok(WorkerShm {
            fd,
            ptr,
            slot_count,
            slot_bytes,
            total_bytes,
            width,
            height,
        })
    }

    #[cfg(target_os = "macos")]
    fn map_validated(
        name: &str,
        slot_count: usize,
        width: u32,
        height: u32,
        pix_fmt: cef_rs_core::PixelFormat,
    ) -> RenderResult<WorkerShm> {
        let (slot_bytes, total_bytes) = checked_sizes(slot_count, width, height, pix_fmt)?;
        let cname = CString::new(name).map_err(|_| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                "Shared-memory name contains a NUL byte.",
                "Launch cef-rs-worker via cef-rs-renderer.",
                false,
            )
        })?;
        let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDWR, 0o600) };
        if fd < 0 {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "shm_open({name}) failed: {}",
                    std::io::Error::last_os_error()
                ),
                "Verify the parent is still alive and created --shm-name.",
                true,
            ));
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!("fstat(shm {name}) failed: {err}"),
                "Verify the parent shared-memory mapping is healthy.",
                true,
            ));
        }
        if st.st_size < 0 || (st.st_size as u64) < (total_bytes as u64) {
            unsafe { libc::close(fd) };
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "Shared memory {name} is undersized: got {} bytes, need at least {total_bytes} bytes.",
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
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!("mmap({total_bytes}) on shm {name} failed: {err}"),
                "Verify virtual address space and memory limits.",
                true,
            ));
        }
        let ptr = NonNull::new(mapped.cast::<u8>()).ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InternalError,
                "mmap returned null pointer for shm.",
                "Retry the render.",
                true,
            )
        })?;
        Ok(WorkerShm {
            fd,
            ptr,
            slot_count,
            slot_bytes,
            total_bytes,
            width,
            height,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn map_validated(
        _name: &str,
        _slot_count: usize,
        _width: u32,
        _height: u32,
        pix_fmt: cef_rs_core::PixelFormat,
    ) -> RenderResult<WorkerShm> {
        Err(StructuredError::new(
            ErrorCode::InternalError,
            "Shared memory is only supported on Unix in this build.",
            "Use a supported platform.",
            false,
        ))
    }

    /// Opens the parent-created shared memory: Linux uses `--shm-fd`, macOS uses `--shm-name`.
    #[allow(dead_code)]
    pub fn open_for_worker(
        shm_fd: Option<i32>,
        shm_name: Option<&str>,
        slot_count: usize,
        width: u32,
        height: u32,
    ) -> RenderResult<WorkerShm> {
        open_for_worker_with_format(
            shm_fd,
            shm_name,
            slot_count,
            width,
            height,
            cef_rs_core::PixelFormat::Bgra8,
        )
    }

    pub fn open_for_worker_with_format(
        shm_fd: Option<i32>,
        shm_name: Option<&str>,
        slot_count: usize,
        width: u32,
        height: u32,
        pix_fmt: cef_rs_core::PixelFormat,
    ) -> RenderResult<WorkerShm> {
        #[cfg(target_os = "linux")]
        {
            let _ = shm_name;
            let fd = shm_fd.ok_or_else(|| {
                StructuredError::new(
                    ErrorCode::InvalidArguments,
                    "Missing required --shm-fd flag for cef-rs-worker.",
                    "Launch cef-rs-worker via cef-rs-renderer.",
                    false,
                )
            })?;
            map_validated(fd, slot_count, width, height, pix_fmt)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = shm_fd;
            let name = shm_name.ok_or_else(|| {
                StructuredError::new(
                    ErrorCode::InvalidArguments,
                    "Missing required --shm-name flag for cef-rs-worker.",
                    "Launch cef-rs-worker via cef-rs-renderer.",
                    false,
                )
            })?;
            map_validated(name, slot_count, width, height, pix_fmt)
        }
    }

    impl WorkerShm {
        pub fn width(&self) -> u32 {
            self.width
        }

        pub fn height(&self) -> u32 {
            self.height
        }

        pub fn slot_bytes(&self) -> usize {
            self.slot_bytes
        }

        pub fn with_slot_mut<F>(&self, slot_id: usize, f: F) -> RenderResult<()>
        where
            F: FnOnce(&mut [u8]),
        {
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
            let offset = slot_id * self.slot_bytes;
            let dst = unsafe {
                std::slice::from_raw_parts_mut(self.ptr.as_ptr().add(offset), self.slot_bytes)
            };
            f(dst);
            Ok(())
        }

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

    #[cfg(all(test, target_os = "linux"))]
    mod tests {
        use super::*;
        use std::ffi::CString;

        #[test]
        fn worker_shm_fstat_rejects_undersized_memfd_and_writes_valid_slots() {
            let _fd_guard = crate::platform::FD_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let name = CString::new("cef-rs-test-shm").unwrap();
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_memfd_create,
                    name.as_ptr(),
                    libc::MFD_CLOEXEC as libc::c_uint,
                ) as i32
            };
            assert!(fd >= 0);
            assert_eq!(unsafe { libc::ftruncate(fd, 16) }, 0);
            let err = open_for_worker(Some(fd), None, 2, 4, 4).err().unwrap();
            assert_eq!(err.code, ErrorCode::InternalError);
            assert!(err.message.contains("undersized"));
            assert_eq!(unsafe { libc::ftruncate(fd, 128) }, 0);
            let shm = open_for_worker(Some(fd), None, 2, 4, 4).unwrap();
            let payload = vec![0xABu8; 64];
            shm.write_slot(1, &payload).unwrap();
            assert!(shm.write_slot(2, &payload).is_err());
        }
    }
}

pub mod ipc {
    use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
    use std::fs::File;
    use std::io::{BufRead, BufReader, Write};
    use std::os::fd::FromRawFd;

    pub struct WorkerChannels {
        pub progress_writer: Box<dyn Write + Send>,
        pub cmd_reader: Option<Box<dyn BufRead + Send>>,
        pub shutdown: Option<Box<dyn FnOnce() + Send>>,
    }

    pub fn set_cloexec_fd(fd: Option<i32>) {
        if let Some(raw) = fd {
            if raw >= 0 {
                unsafe {
                    libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
        }
    }

    pub fn open_worker_channels(
        progress_fd: Option<i32>,
        cmd_fd: Option<i32>,
        _ipc_addr: Option<&str>,
        _ipc_token: Option<&str>,
        need_cmd: bool,
    ) -> RenderResult<WorkerChannels> {
        let progress_writer: Box<dyn Write + Send> = match progress_fd {
            Some(fd) if fd >= 0 => Box::new(unsafe { File::from_raw_fd(fd) }),
            _ => Box::new(std::io::sink()),
        };
        let cmd_reader: Option<Box<dyn BufRead + Send>> = if need_cmd {
            let fd = cmd_fd.ok_or_else(|| {
                StructuredError::new(
                    ErrorCode::InvalidArguments,
                    "Missing required --cmd-fd flag for cef-rs-worker render mode.",
                    "Launch cef-rs-worker via cef-rs-renderer.",
                    false,
                )
            })?;
            Some(Box::new(BufReader::new(unsafe { File::from_raw_fd(fd) })))
        } else {
            None
        };
        Ok(WorkerChannels {
            progress_writer,
            cmd_reader,
            shutdown: None,
        })
    }
}
