//! Windows worker platform primitives.

pub mod shm {
    use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::NonNull;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Memory::{
        MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
        MEMORY_MAPPED_VIEW_ADDRESS,
    };

    pub struct WorkerShm {
        handle: *mut c_void,
        ptr: NonNull<u8>,
        slot_count: usize,
        slot_bytes: usize,
        width: u32,
        height: u32,
    }

    unsafe impl Send for WorkerShm {}
    unsafe impl Sync for WorkerShm {}

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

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
        _shm_fd: Option<i32>,
        shm_name: Option<&str>,
        slot_count: usize,
        width: u32,
        height: u32,
        pix_fmt: cef_rs_core::PixelFormat,
    ) -> RenderResult<WorkerShm> {
        let name = shm_name.ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                "Missing required --shm-name flag for cef-rs-worker.",
                "Launch cef-rs-worker via cef-rs-renderer.",
                false,
            )
        })?;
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
        let wname = wide(name);
        let handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wname.as_ptr()) };
        if handle.is_null() {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "OpenFileMappingW({name}) failed: {}",
                    std::io::Error::last_os_error()
                ),
                "Verify the parent is still alive and created --shm-name.",
                true,
            ));
        }
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, total_bytes) };
        if view.Value.is_null() {
            let err = std::io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!("MapViewOfFile({name}, {total_bytes}) failed: {err}"),
                "Verify virtual address space and memory limits.",
                true,
            ));
        }
        let ptr = NonNull::new(view.Value.cast::<u8>()).ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InternalError,
                "MapViewOfFile returned null pointer for shm.",
                "Retry the render.",
                true,
            )
        })?;
        Ok(WorkerShm {
            handle,
            ptr,
            slot_count,
            slot_bytes,
            width,
            height,
        })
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
                let view = MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr.as_ptr().cast::<c_void>(),
                };
                UnmapViewOfFile(view);
                if !self.handle.is_null() {
                    CloseHandle(self.handle);
                }
            }
        }
    }
}

pub mod ipc {
    use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Shutdown, TcpStream};
    use std::time::Duration;

    pub struct WorkerChannels {
        pub progress_writer: Box<dyn Write + Send>,
        pub cmd_reader: Option<Box<dyn BufRead + Send>>,
        /// Flushes and shuts down the loopback TCP socket cleanly (FIN instead of RST) on exit.
        pub shutdown: Option<Box<dyn FnOnce() + Send>>,
    }

    pub fn set_cloexec_fd(_fd: Option<i32>) {}

    pub fn open_worker_channels(
        _progress_fd: Option<i32>,
        _cmd_fd: Option<i32>,
        ipc_addr: Option<&str>,
        ipc_token: Option<&str>,
        need_cmd: bool,
    ) -> RenderResult<WorkerChannels> {
        let addr = ipc_addr.ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                "Missing required --ipc-addr flag for cef-rs-worker.",
                "Launch cef-rs-worker via cef-rs-renderer.",
                false,
            )
        })?;
        let token = ipc_token.ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                "Missing required --ipc-token flag for cef-rs-worker.",
                "Launch cef-rs-worker via cef-rs-renderer.",
                false,
            )
        })?;
        let mut stream = TcpStream::connect(addr).map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed connecting to parent IPC at {addr}: {err}"),
                "Verify loopback networking and that cef-rs-renderer is still running.",
                true,
            )
        })?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        stream
            .write_all(format!("{token}\n").as_bytes())
            .map_err(|err| {
                StructuredError::new(
                    ErrorCode::InternalError,
                    format!("Failed writing parent IPC handshake: {err}"),
                    "Retry the render.",
                    true,
                )
            })?;
        stream.flush().map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed flushing parent IPC handshake: {err}"),
                "Retry the render.",
                true,
            )
        })?;
        let writer = stream.try_clone().map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed cloning parent IPC stream: {err}"),
                "Retry the render.",
                true,
            )
        })?;
        let shutdown_stream = stream.try_clone().map_err(|err| {
            StructuredError::new(
                ErrorCode::InternalError,
                format!("Failed cloning parent IPC shutdown handle: {err}"),
                "Retry the render.",
                true,
            )
        })?;
        let _ = writer.set_read_timeout(None);
        let _ = shutdown_stream.set_read_timeout(None);
        let progress_writer: Box<dyn Write + Send> = Box::new(writer);
        let _ = stream.set_read_timeout(None);
        let cmd_reader: Option<Box<dyn BufRead + Send>> = if need_cmd {
            Some(Box::new(BufReader::new(stream)))
        } else {
            None
        };
        let shutdown: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(move || {
            let _ = shutdown_stream.shutdown(Shutdown::Both);
        }));
        Ok(WorkerChannels {
            progress_writer,
            cmd_reader,
            shutdown,
        })
    }
}
