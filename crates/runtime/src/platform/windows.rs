//! Windows platform primitives for the runtime.

pub mod shm {
    use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
    };

    static NEXT_SHM_ID: AtomicU64 = AtomicU64::new(1);

    #[derive(Debug, Clone)]
    pub enum ShmAttachment {
        Fd(i32),
        Name(String),
    }

    pub struct Mapping {
        handle: *mut c_void,
        ptr: *mut u8,
        len: usize,
        name: String,
    }

    unsafe impl Send for Mapping {}
    unsafe impl Sync for Mapping {}

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    impl Mapping {
        pub fn create(len: usize) -> RenderResult<Self> {
            if len == 0 {
                return Err(StructuredError::new(
                    ErrorCode::InvalidArguments,
                    "Shared memory mapping length must be greater than zero.",
                    "Verify slot count, width, and height.",
                    false,
                ));
            }
            let id = NEXT_SHM_ID.fetch_add(1, Ordering::Relaxed);
            let name = format!("Local\\cefrs_{}_{}", std::process::id(), id);
            let wname = wide(&name);
            let hi = (len >> 32) as u32;
            let lo = (len & 0xFFFF_FFFF) as u32;
            let handle = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    std::ptr::null(),
                    PAGE_READWRITE,
                    hi,
                    lo,
                    wname.as_ptr(),
                )
            };
            if handle.is_null() {
                return Err(StructuredError::new(
                    ErrorCode::InternalError,
                    format!(
                        "CreateFileMappingW({name}, {len}) failed: {}",
                        std::io::Error::last_os_error()
                    ),
                    "Verify Windows shared-memory limits and permissions.",
                    true,
                ));
            }
            let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, len) };
            if view.Value.is_null() {
                let err = std::io::Error::last_os_error();
                unsafe { CloseHandle(handle) };
                return Err(StructuredError::new(
                    ErrorCode::InternalError,
                    format!("MapViewOfFile({name}, {len}) failed: {err}"),
                    "Verify virtual address space and memory limits.",
                    true,
                ));
            }
            Ok(Self {
                handle,
                ptr: view.Value.cast::<u8>(),
                len,
                name,
            })
        }

        pub fn as_ptr(&self) -> *mut u8 {
            self.ptr
        }

        pub fn raw_fd(&self) -> i32 {
            -1
        }

        pub fn attachment(&self) -> ShmAttachment {
            ShmAttachment::Name(self.name.clone())
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            unsafe {
                if !self.ptr.is_null() {
                    let view = MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.ptr.cast::<c_void>(),
                    };
                    UnmapViewOfFile(view);
                }
                if !self.handle.is_null() {
                    CloseHandle(self.handle);
                }
            }
        }
    }
}

pub mod ipc {
    use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::io::{BufRead, BufReader};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::process::Command;
    use std::time::{Duration, Instant};

    pub type IpcReader = TcpStream;
    pub type IpcWriter = TcpStream;

    fn random_token() -> String {
        let mut out = String::with_capacity(32);
        for salt in [1u64, 2u64] {
            let mut h = RandomState::new().build_hasher();
            h.write_u64(salt);
            h.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            );
            h.write_u32(std::process::id());
            h.write_usize(&out as *const _ as usize);
            out.push_str(&format!("{:016x}", h.finish()));
        }
        out
    }

    pub struct PreparedIpc {
        addr: SocketAddr,
        token: String,
        listener: TcpListener,
        enable_cmd_pipe: bool,
    }

    impl PreparedIpc {
        pub fn prepare(
            enable_cmd_pipe: bool,
            _shm_fd: Option<i32>,
            _shm_name: Option<&str>,
        ) -> RenderResult<Self> {
            let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|err| {
                StructuredError::new(
                    ErrorCode::InternalError,
                    format!("Failed binding local worker IPC listener: {err}"),
                    "Verify loopback networking is available.",
                    true,
                )
            })?;
            let addr = listener.local_addr().map_err(|err| {
                StructuredError::new(
                    ErrorCode::InternalError,
                    format!("Failed reading worker IPC listener address: {err}"),
                    "Retry the render.",
                    true,
                )
            })?;
            Ok(Self {
                addr,
                token: random_token(),
                listener,
                enable_cmd_pipe,
            })
        }

        pub fn configure_command(
            &self,
            cmd: &mut Command,
            _enable_cmd_pipe: bool,
            shm_name: Option<&str>,
        ) {
            cmd.args(["--ipc-addr", &self.addr.to_string()]);
            cmd.args(["--ipc-token", &self.token]);
            if let Some(name) = shm_name {
                cmd.args(["--shm-name", name]);
            }
        }

        pub fn attach(self) -> RenderResult<(BufReader<IpcReader>, Option<IpcWriter>)> {
            self.listener.set_nonblocking(true).map_err(|err| {
                StructuredError::new(
                    ErrorCode::InternalError,
                    format!("Failed configuring worker IPC listener: {err}"),
                    "Retry the render.",
                    true,
                )
            })?;
            let deadline = Instant::now() + Duration::from_secs(30);
            let stream = loop {
                match self.listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err(StructuredError::new(
                                ErrorCode::InternalError,
                                "Timed out waiting for cef-rs-worker IPC connection.",
                                "Check that the worker starts and can reach loopback.",
                                true,
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => {
                        return Err(StructuredError::new(
                            ErrorCode::InternalError,
                            format!("Failed accepting worker IPC connection: {err}"),
                            "Retry the render.",
                            true,
                        ));
                    }
                }
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_nodelay(true);
            let mut reader = BufReader::new(stream);
            let mut handshake = String::new();
            reader.read_line(&mut handshake).map_err(|err| {
                StructuredError::new(
                    ErrorCode::InternalError,
                    format!("Failed reading worker IPC handshake: {err}"),
                    "Ensure cef-rs-worker is built from the same revision.",
                    true,
                )
            })?;
            if handshake.trim() != self.token {
                return Err(StructuredError::new(
                    ErrorCode::InternalError,
                    "Worker IPC handshake token mismatch.",
                    "Ensure no other local process connected to the worker IPC port.",
                    false,
                ));
            }
            if !self.enable_cmd_pipe {
                return Ok((reader, None));
            }
            let writer = reader.get_ref().try_clone().map_err(|err| {
                StructuredError::new(
                    ErrorCode::InternalError,
                    format!("Failed cloning worker IPC stream: {err}"),
                    "Retry the render.",
                    true,
                )
            })?;
            Ok((reader, Some(writer)))
        }
    }
}

pub mod process {
    use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    pub fn ensure_child_subreaper() {}
    pub fn reap_zombies_nonblocking() {}

    pub unsafe fn configure_child_pre_exec(_parent_pid: u32) {}

    fn terminate_pid(pid: u32) {
        if pid == 0 {
            return;
        }
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if !handle.is_null() {
            unsafe {
                TerminateProcess(handle, 1);
                CloseHandle(handle);
            }
        }
    }

    pub fn signal_process_group(pgid: i32, _force: bool) {
        if pgid > 0 {
            terminate_pid(pgid as u32);
        }
    }

    pub fn signal_pid(pid: u32, _force: bool) {
        terminate_pid(pid);
    }

    pub struct JobObject {
        handle: HANDLE,
    }

    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        pub fn attach(pid: u32) -> RenderResult<Self> {
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return Err(StructuredError::new(
                    ErrorCode::InternalError,
                    format!(
                        "CreateJobObjectW failed: {}",
                        std::io::Error::last_os_error()
                    ),
                    "Verify Windows process/job permissions.",
                    true,
                ));
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set_ok = unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if set_ok == 0 {
                let err = std::io::Error::last_os_error();
                unsafe { CloseHandle(job) };
                return Err(StructuredError::new(
                    ErrorCode::InternalError,
                    format!("SetInformationJobObject failed: {err}"),
                    "Verify Windows job-object support.",
                    true,
                ));
            }
            let proc_handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
            if proc_handle.is_null() {
                let err = std::io::Error::last_os_error();
                unsafe { CloseHandle(job) };
                return Err(StructuredError::new(
                    ErrorCode::InternalError,
                    format!("OpenProcess({pid}) failed: {err}"),
                    "Verify permissions to manage the worker process.",
                    true,
                ));
            }
            let assigned = unsafe { AssignProcessToJobObject(job, proc_handle) };
            let err = std::io::Error::last_os_error();
            unsafe { CloseHandle(proc_handle) };
            if assigned == 0 {
                unsafe { CloseHandle(job) };
                return Err(StructuredError::new(
                    ErrorCode::InternalError,
                    format!("AssignProcessToJobObject failed: {err}"),
                    "Verify the runner allows nested Windows Job Objects.",
                    true,
                ));
            }
            Ok(Self { handle: job })
        }

        pub fn terminate(&self) {
            if !self.handle.is_null() {
                unsafe {
                    TerminateJobObject(self.handle, 1);
                }
            }
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    CloseHandle(self.handle);
                }
            }
        }
    }
}

pub mod cef_env {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub fn default_cef_subdir() -> &'static str {
        "windows64"
    }

    pub fn configure_cef_env(cmd: &mut Command, cef_dir: &Path) {
        let mut paths = vec![cef_dir.to_path_buf()];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
    }

    pub fn cef_library_present(cef_dir: &Path) -> bool {
        cef_dir.join("libcef.dll").is_file()
    }

    pub fn missing_shared_libs(_target: &Path, _cef_dir: &Path) -> Vec<String> {
        Vec::new()
    }

    pub fn worker_binary_name() -> String {
        format!("cef-rs-worker{}", std::env::consts::EXE_SUFFIX)
    }

    pub fn gpu_environment() -> (Vec<String>, Vec<String>, String) {
        let mut devices = Vec::new();
        if let Ok(output) = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-CimInstance Win32_VideoController).Name",
            ])
            .output()
        {
            if output.status.success() {
                devices = String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect();
            }
        }
        let has_gpu = !devices.is_empty();
        let mut backends = vec!["cpu-swiftshader".to_string()];
        if has_gpu {
            backends.push("gpu-d3d11".to_string());
            backends.push("gpu-vulkan".to_string());
        }
        let recommended = if has_gpu {
            "gpu-d3d11".to_string()
        } else {
            "cpu-swiftshader".to_string()
        };
        (devices, backends, recommended)
    }

    pub fn default_cef_dir() -> PathBuf {
        PathBuf::from(".cef").join(default_cef_subdir())
    }
}
