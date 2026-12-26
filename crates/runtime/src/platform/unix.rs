//! Unix (Linux + macOS) platform primitives for the runtime.

pub mod shm {
    use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
    use std::ffi::CString;
    #[cfg(target_os = "macos")]
    use std::sync::atomic::AtomicU64;

    #[cfg(target_os = "macos")]
    static NEXT_SHM_ID: AtomicU64 = AtomicU64::new(1);

    /// How the worker should attach to the parent's shared-memory region.
    #[derive(Debug, Clone)]
    pub enum ShmAttachment {
        Fd(i32),
        Name(String),
    }

    /// Parent-owned shared-memory mapping (Linux `memfd_create`, macOS POSIX `shm_open`).
    pub struct Mapping {
        ptr: *mut u8,
        len: usize,
        fd: i32,
        name: Option<String>,
        unlink_name: Option<CString>,
    }

    unsafe impl Send for Mapping {}
    unsafe impl Sync for Mapping {}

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
            create_mapping(len)
        }

        pub fn as_ptr(&self) -> *mut u8 {
            self.ptr
        }

        pub fn raw_fd(&self) -> i32 {
            self.fd
        }

        pub fn attachment(&self) -> ShmAttachment {
            if let Some(name) = &self.name {
                ShmAttachment::Name(name.clone())
            } else {
                ShmAttachment::Fd(self.fd)
            }
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            unsafe {
                if !self.ptr.is_null() {
                    libc::munmap(self.ptr.cast::<libc::c_void>(), self.len);
                }
                if self.fd >= 0 {
                    libc::close(self.fd);
                }
                if let Some(name) = &self.unlink_name {
                    libc::shm_unlink(name.as_ptr());
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn create_mapping(len: usize) -> RenderResult<Mapping> {
        let name = CString::new("cef-rs-frames").expect("static memfd name has no NUL");
        let fd = unsafe {
            libc::syscall(
                libc::SYS_memfd_create,
                name.as_ptr(),
                libc::MFD_CLOEXEC as libc::c_uint,
            ) as i32
        };
        if fd < 0 {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!("memfd_create failed: {}", std::io::Error::last_os_error()),
                "Verify kernel supports memfd_create (Linux >= 3.17).",
                true,
            ));
        }
        finish_mapping(fd, len, None, None)
    }

    #[cfg(target_os = "macos")]
    fn create_mapping(len: usize) -> RenderResult<Mapping> {
        use std::sync::atomic::Ordering;
        let pid = std::process::id();
        for _ in 0..32 {
            let id = NEXT_SHM_ID.fetch_add(1, Ordering::Relaxed);
            let name = format!("cefrs_{pid}_{id}");
            let cname = CString::new(name.as_str()).expect("shm name has no NUL");
            let fd = unsafe {
                libc::shm_open(
                    cname.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                    0o600,
                )
            };
            if fd >= 0 {
                return finish_mapping(fd, len, Some(name), Some(cname));
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(StructuredError::new(
                    ErrorCode::InternalError,
                    format!("shm_open({name}) failed: {err}"),
                    "Verify /dev/shm or POSIX shared-memory limits and permissions.",
                    true,
                ));
            }
        }
        Err(StructuredError::new(
            ErrorCode::InternalError,
            "Could not allocate a unique POSIX shared-memory name.",
            "Retry the render.",
            true,
        ))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn create_mapping(_len: usize) -> RenderResult<Mapping> {
        Err(StructuredError::new(
            ErrorCode::InternalError,
            "Shared memory is only supported on Linux and macOS in this build.",
            "Use a supported platform.",
            false,
        ))
    }

    fn finish_mapping(
        fd: i32,
        len: usize,
        name: Option<String>,
        unlink_name: Option<CString>,
    ) -> RenderResult<Mapping> {
        let cleanup = |unlink_name: &Option<CString>| unsafe {
            libc::close(fd);
            if let Some(name) = unlink_name {
                libc::shm_unlink(name.as_ptr());
            }
        };
        if unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
            let err = std::io::Error::last_os_error();
            cleanup(&unlink_name);
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!("ftruncate({len}) on shared memory failed: {err}"),
                "Verify sufficient system RAM / /dev/shm headroom for the configured resolution and --workers.",
                true,
            ));
        }
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            cleanup(&unlink_name);
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!("mmap({len}) on shared memory failed: {err}"),
                "Verify virtual address space and memory limits.",
                true,
            ));
        }
        Ok(Mapping {
            ptr: mapped.cast::<u8>(),
            len,
            fd,
            name,
            unlink_name,
        })
    }
}

pub mod ipc {
    use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
    use std::fs::File;
    use std::io::BufReader;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    pub const PROGRESS_TARGET_FD: i32 = 3;
    pub const CMD_TARGET_FD: i32 = 4;
    pub const SHM_TARGET_FD: i32 = 5;
    pub const MIN_TEMP_FD: i32 = 6;

    pub type IpcReader = File;
    pub type IpcWriter = File;

    /// Async-signal-safe POSIX file descriptor operation executed inside `pre_exec`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MultiFdOp {
        StageToTemp { slot: usize, from: i32, min_fd: i32 },
        Dup2 { from: i32, to: i32 },
        Dup2FromTemp { slot: usize, to: i32 },
        ClearCloexec(i32),
        CloseTemp(usize),
        Close(i32),
    }

    /// Computes an async-signal-safe, collision-free POSIX fd remap plan for an arbitrary list of
    /// `(src_fd, target_fd)` mappings plus parent-side `close_fds`.
    pub fn plan_child_fd_ops_multi(mappings: &[(i32, i32)], close_fds: &[i32]) -> Vec<MultiFdOp> {
        let min_fd = mappings
            .iter()
            .map(|&(_, t)| t.saturating_add(1))
            .max()
            .unwrap_or(MIN_TEMP_FD)
            .max(MIN_TEMP_FD);

        let stderr_is_target = mappings.iter().any(|&(_, t)| t == libc::STDERR_FILENO);
        let stderr_is_ipc_fd = mappings.iter().any(|&(src, _)| src == libc::STDERR_FILENO)
            || close_fds.contains(&libc::STDERR_FILENO);
        let stdout_is_target = mappings.iter().any(|&(_, t)| t == libc::STDOUT_FILENO);
        let stdout_is_ipc_fd = mappings.iter().any(|&(src, _)| src == libc::STDOUT_FILENO)
            || close_fds.contains(&libc::STDOUT_FILENO);

        let mut protected: Vec<i32> = Vec::with_capacity(mappings.len() + 2);
        if !stderr_is_ipc_fd || !stdout_is_ipc_fd || stdout_is_target {
            protected.push(libc::STDOUT_FILENO);
        }
        if !stderr_is_ipc_fd || stderr_is_target {
            protected.push(libc::STDERR_FILENO);
        }
        for &(_, target) in mappings {
            protected.push(target);
        }

        let mut staged = vec![false; mappings.len()];
        let mut ops = Vec::with_capacity(mappings.len() * 4 + close_fds.len() + 2);

        for (slot, &(src, _target)) in mappings.iter().enumerate() {
            let collides = src != _target
                && (src == libc::STDOUT_FILENO
                    || src == libc::STDERR_FILENO
                    || mappings.iter().any(|&(_, t)| t == src));
            if collides {
                ops.push(MultiFdOp::StageToTemp {
                    slot,
                    from: src,
                    min_fd,
                });
                staged[slot] = true;
            }
        }

        for (slot, &(src, target)) in mappings.iter().enumerate() {
            if staged[slot] {
                ops.push(MultiFdOp::Dup2FromTemp { slot, to: target });
                ops.push(MultiFdOp::ClearCloexec(target));
                ops.push(MultiFdOp::CloseTemp(slot));
            } else if src != target {
                ops.push(MultiFdOp::Dup2 {
                    from: src,
                    to: target,
                });
                ops.push(MultiFdOp::ClearCloexec(target));
            } else {
                ops.push(MultiFdOp::ClearCloexec(target));
            }
        }

        // Only redirect stdout to stderr when fd 2 is actually stderr, never when fd 2 was
        // handed out by the kernel as an IPC pipe/memfd source (e.g. parent closed stderr).
        if !stderr_is_ipc_fd {
            ops.push(MultiFdOp::Dup2 {
                from: libc::STDERR_FILENO,
                to: libc::STDOUT_FILENO,
            });
        }

        let mut closed: Vec<i32> = Vec::with_capacity(mappings.len() + close_fds.len());
        for &(src, _) in mappings {
            if !protected.contains(&src) && !closed.contains(&src) {
                ops.push(MultiFdOp::Close(src));
                closed.push(src);
            }
        }
        for &fd in close_fds {
            if !protected.contains(&fd) && !closed.contains(&fd) {
                ops.push(MultiFdOp::Close(fd));
                closed.push(fd);
            }
        }
        ops
    }

    fn create_pipe() -> RenderResult<(i32, i32)> {
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                format!(
                    "Failed creating POSIX IPC pipe: {}",
                    std::io::Error::last_os_error()
                ),
                "Inspect OS file descriptor limits (ulimit -n).",
                true,
            ));
        }
        Ok((fds[0], fds[1]))
    }

    /// Prepared Unix IPC pipes and fd remap plan for one worker spawn.
    pub struct PreparedIpc {
        prog_read: i32,
        prog_write: i32,
        cmd_pipe: Option<(i32, i32)>,
        fd_ops: Vec<MultiFdOp>,
        parent_pid: u32,
        #[cfg(target_os = "linux")]
        shm_target: bool,
    }

    impl PreparedIpc {
        pub fn prepare(
            enable_cmd_pipe: bool,
            shm_fd: Option<i32>,
            _shm_name: Option<&str>,
        ) -> RenderResult<Self> {
            #[cfg(not(target_os = "linux"))]
            let _ = shm_fd;
            let (prog_read, prog_write) = create_pipe()?;
            unsafe {
                libc::fcntl(prog_read, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            let cmd_pipe = if enable_cmd_pipe {
                match create_pipe() {
                    Ok((r, w)) => {
                        unsafe {
                            libc::fcntl(w, libc::F_SETFD, libc::FD_CLOEXEC);
                        }
                        Some((r, w))
                    }
                    Err(err) => {
                        unsafe {
                            libc::close(prog_read);
                            libc::close(prog_write);
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };

            let mut mappings = vec![(prog_write, PROGRESS_TARGET_FD)];
            let mut close_fds = vec![prog_read];
            if let Some((cmd_read, cmd_write)) = cmd_pipe {
                mappings.push((cmd_read, CMD_TARGET_FD));
                close_fds.push(cmd_write);
            }
            #[cfg(target_os = "linux")]
            if let Some(fd) = shm_fd {
                mappings.push((fd, SHM_TARGET_FD));
            }
            let fd_ops = plan_child_fd_ops_multi(&mappings, &close_fds);
            Ok(Self {
                prog_read,
                prog_write,
                cmd_pipe,
                fd_ops,
                parent_pid: std::process::id(),
                #[cfg(target_os = "linux")]
                shm_target: shm_fd.is_some(),
            })
        }

        pub fn configure_command(
            &self,
            cmd: &mut Command,
            enable_cmd_pipe: bool,
            shm_name: Option<&str>,
        ) {
            cmd.args(["--progress-fd", &PROGRESS_TARGET_FD.to_string()]);
            if enable_cmd_pipe {
                cmd.args(["--cmd-fd", &CMD_TARGET_FD.to_string()]);
            }
            #[cfg(target_os = "linux")]
            {
                let _ = shm_name;
                if self.shm_target {
                    cmd.args(["--shm-fd", &SHM_TARGET_FD.to_string()]);
                }
            }
            #[cfg(not(target_os = "linux"))]
            if let Some(name) = shm_name {
                cmd.args(["--shm-name", name]);
            }
            let ops = self.fd_ops.clone();
            let parent_pid = self.parent_pid;
            unsafe {
                cmd.pre_exec(move || {
                    super::process::configure_child_pre_exec(parent_pid);
                    apply_fd_ops(&ops);
                    Ok(())
                });
            }
        }

        pub fn attach(mut self) -> RenderResult<(BufReader<IpcReader>, Option<IpcWriter>)> {
            unsafe {
                libc::close(self.prog_write);
                if let Some((cmd_read, _)) = self.cmd_pipe {
                    libc::close(cmd_read);
                }
            }
            let reader = BufReader::new(unsafe { File::from_raw_fd(self.prog_read) });
            let writer = self.cmd_pipe.map(|(_, w)| unsafe { File::from_raw_fd(w) });
            self.prog_read = -1;
            self.prog_write = -1;
            self.cmd_pipe = None;
            Ok((reader, writer))
        }
    }

    impl Drop for PreparedIpc {
        fn drop(&mut self) {
            unsafe {
                if self.prog_read >= 0 {
                    libc::close(self.prog_read);
                }
                if self.prog_write >= 0 {
                    libc::close(self.prog_write);
                }
                if let Some((r, w)) = self.cmd_pipe {
                    libc::close(r);
                    libc::close(w);
                }
            }
        }
    }

    fn apply_fd_ops(ops: &[MultiFdOp]) {
        let mut temps = [-1i32; 8];
        for &op in ops {
            match op {
                MultiFdOp::StageToTemp { slot, from, min_fd } => {
                    let duped = unsafe { libc::fcntl(from, libc::F_DUPFD, min_fd) };
                    if duped < 0 || slot >= temps.len() {
                        unsafe { libc::_exit(1) };
                    }
                    temps[slot] = duped;
                }
                MultiFdOp::Dup2 { from, to } => {
                    if unsafe { libc::dup2(from, to) } < 0 {
                        unsafe { libc::_exit(1) };
                    }
                }
                MultiFdOp::Dup2FromTemp { slot, to } => {
                    if slot >= temps.len()
                        || temps[slot] < 0
                        || unsafe { libc::dup2(temps[slot], to) } < 0
                    {
                        unsafe { libc::_exit(1) };
                    }
                }
                MultiFdOp::ClearCloexec(fd) => {
                    if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } < 0 {
                        unsafe { libc::_exit(1) };
                    }
                }
                MultiFdOp::CloseTemp(slot) => {
                    if slot < temps.len() && temps[slot] >= 0 {
                        unsafe { libc::close(temps[slot]) };
                        temps[slot] = -1;
                    }
                }
                MultiFdOp::Close(fd) => unsafe {
                    libc::close(fd);
                },
            }
        }
    }
}

pub mod process {
    use cef_rs_core::RenderResult;
    use std::sync::Once;

    static SUBREAPER_ONCE: Once = Once::new();

    /// Linux installs `PR_SET_CHILD_SUBREAPER`; macOS relies on process groups + IPC EOF shutdown.
    pub fn ensure_child_subreaper() {
        SUBREAPER_ONCE.call_once(|| {
            #[cfg(target_os = "linux")]
            unsafe {
                libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
            }
        });
    }

    /// Drains exited descendants in a specific worker process group on Linux without blocking.
    /// Avoids global `waitpid(-1, WNOHANG)` so unrelated direct children keep their exit status.
    pub fn reap_process_group_nonblocking(pgid: i32) {
        #[cfg(target_os = "linux")]
        if pgid > 1 {
            unsafe {
                let mut status: libc::c_int = 0;
                while libc::waitpid(-pgid, &mut status, libc::WNOHANG) > 0 {}
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = pgid;
    }

    /// Called inside `pre_exec`: new process group, Linux parent-death signal, and parent-pid race check.
    ///
    /// # Safety
    /// Must only be called in the forked child between `fork` and `exec`; only async-signal-safe
    /// libc calls are made.
    pub unsafe fn configure_child_pre_exec(parent_pid: u32) {
        libc::setpgid(0, 0);
        #[cfg(target_os = "linux")]
        {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            if libc::getppid() as u32 != parent_pid {
                libc::_exit(1);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = parent_pid;
    }

    pub fn signal_process_group(pgid: i32, force: bool) {
        if pgid > 0 {
            let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
            unsafe {
                libc::kill(-pgid, sig);
            }
        }
    }

    pub fn signal_pid(pid: u32, force: bool) {
        if pid > 0 {
            let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
            unsafe {
                libc::kill(pid as i32, sig);
            }
        }
    }

    /// Unix keeps process-group supervision instead of Win32 Job Objects.
    pub struct JobObject;

    impl JobObject {
        pub fn attach(_pid: u32) -> RenderResult<Self> {
            Ok(Self)
        }

        pub fn terminate(&self) {}
    }
}

pub mod cef_platform {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub fn default_cef_subdir() -> &'static str {
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            "linuxarm64"
        }
        #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
        {
            "linux64"
        }
        #[cfg(target_os = "macos")]
        {
            "macosarm64"
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            "linux64"
        }
    }

    pub fn prepend_ld_library_path(cef_dir: &Path) -> String {
        let mut ld = cef_dir.to_string_lossy().into_owned();
        if let Ok(existing) = std::env::var("LD_LIBRARY_PATH") {
            if !existing.is_empty() {
                ld.push(':');
                ld.push_str(&existing);
            }
        }
        ld
    }

    pub fn configure_cef_env(cmd: &mut Command, cef_dir: &Path) {
        #[cfg(target_os = "linux")]
        {
            cmd.env("LD_LIBRARY_PATH", prepend_ld_library_path(cef_dir));
        }
        #[cfg(target_os = "macos")]
        {
            let path = cef_dir.to_string_lossy();
            cmd.env("DYLD_FRAMEWORK_PATH", path.as_ref())
                .env("DYLD_LIBRARY_PATH", path.as_ref());
            let _ = &path;
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = (cmd, cef_dir);
    }

    #[cfg(target_os = "linux")]
    fn args_use_gpu_egl(args: &[String]) -> bool {
        args.windows(2)
            .any(|pair| pair[0] == "--backend" && pair[1] == "gpu-egl")
            || args.iter().any(|arg| arg == "--backend=gpu-egl")
    }

    #[cfg(target_os = "linux")]
    pub fn resolve_nvidia_egl_vendor_override(
        vendor_dirs: &[&Path],
        lib_candidates: &[&Path],
        cache_dir: &Path,
    ) -> Option<PathBuf> {
        let has_registered_nvidia = vendor_dirs.iter().any(|dir| {
            std::fs::read_dir(dir).ok().is_some_and(|entries| {
                entries.flatten().any(|entry| {
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    name.ends_with(".json") && name.contains("nvidia")
                })
            })
        });
        if has_registered_nvidia {
            return None;
        }
        let lib_path = lib_candidates.iter().find(|path| path.is_file())?;
        let json_path = cache_dir.join("10_nvidia_egl.json");
        let payload = serde_json::json!({
            "file_format_version": "1.0.0",
            "ICD": {
                "library_path": lib_path.to_string_lossy(),
            }
        });
        std::fs::write(&json_path, payload.to_string()).ok()?;
        Some(json_path)
    }

    /// Configures `__EGL_VENDOR_LIBRARY_FILENAMES` for `--backend gpu-egl` on headless NVIDIA
    /// containers (such as Google Colab) where `libEGL_nvidia.so.0` is installed without a GLVND
    /// `10_nvidia.json` vendor file. Never overrides a user-provided value.
    pub fn maybe_configure_nvidia_egl_env(cmd: &mut Command, cache_dir: &Path, args: &[String]) {
        #[cfg(target_os = "linux")]
        {
            if !args_use_gpu_egl(args)
                || std::env::var_os("__EGL_VENDOR_LIBRARY_FILENAMES").is_some()
            {
                return;
            }
            let vendor_dirs = [
                Path::new("/usr/share/glvnd/egl_vendor.d"),
                Path::new("/etc/glvnd/egl_vendor.d"),
            ];
            let lib_candidates = [
                Path::new("/usr/lib64-nvidia/libEGL_nvidia.so.0"),
                Path::new("/usr/lib/x86_64-linux-gnu/libEGL_nvidia.so.0"),
                Path::new("/usr/lib/aarch64-linux-gnu/libEGL_nvidia.so.0"),
            ];
            if let Some(json_path) =
                resolve_nvidia_egl_vendor_override(&vendor_dirs, &lib_candidates, cache_dir)
            {
                cmd.env("__EGL_VENDOR_LIBRARY_FILENAMES", json_path);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (cmd, cache_dir, args);
    }

    pub fn cef_library_present(cef_dir: &Path) -> bool {
        #[cfg(target_os = "linux")]
        {
            cef_dir.join("libcef.so").is_file()
        }
        #[cfg(target_os = "macos")]
        {
            let framework = "Chromium Embedded Framework.framework";
            cef_dir.join(framework).is_dir() || cef_dir.join("Release").join(framework).is_dir()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = cef_dir;
            false
        }
    }

    pub fn missing_shared_libs(_target: &Path, _cef_dir: &Path) -> Vec<String> {
        #[cfg(target_os = "linux")]
        {
            let mut cmd = Command::new("ldd");
            cmd.arg(_target)
                .env("LD_LIBRARY_PATH", prepend_ld_library_path(_cef_dir));
            let Some(output) = crate::doctor::run_command_with_timeout(
                &mut cmd,
                crate::doctor::DOCTOR_PROBE_TIMEOUT,
            ) else {
                return Vec::new();
            };
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|l| l.contains("=> not found"))
                .filter_map(|l| l.split("=>").next().map(|lib| lib.trim().to_string()))
                .collect()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }

    pub fn worker_binary_name() -> String {
        format!("cef-rs-worker{}", std::env::consts::EXE_SUFFIX)
    }

    #[cfg(target_os = "linux")]
    pub fn detect_gpu_devices_from(dev_root: &Path) -> Vec<String> {
        use std::collections::BTreeSet;
        let mut devices = BTreeSet::new();
        for idx in 0..16 {
            let path = dev_root.join(format!("nvidia{idx}"));
            if path.exists() {
                devices.insert(path.to_string_lossy().into_owned());
            }
        }
        let nvidiactl = dev_root.join("nvidiactl");
        if nvidiactl.exists() {
            devices.insert(nvidiactl.to_string_lossy().into_owned());
        }
        if let Ok(entries) = std::fs::read_dir(dev_root.join("dri")) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with("renderD") {
                    devices.insert(entry.path().to_string_lossy().into_owned());
                }
            }
        }
        let dxg = dev_root.join("dxg");
        if dxg.exists() {
            devices.insert(dxg.to_string_lossy().into_owned());
        }
        devices.into_iter().collect()
    }

    #[cfg(target_os = "linux")]
    pub fn classify_gpu_devices(devices: &[String]) -> (Vec<String>, String) {
        fn file_name(path: &str) -> &str {
            Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
        }
        let has_dri = devices.iter().any(|p| file_name(p).starts_with("renderD"));
        let has_nvidia = devices.iter().any(|p| file_name(p).starts_with("nvidia"));
        let has_dxg = devices.iter().any(|p| file_name(p) == "dxg");
        let has_gpu = has_dri || has_nvidia || has_dxg;
        let mut backends = vec!["cpu-swiftshader".to_string()];
        if has_gpu {
            backends.push("gpu-vulkan".to_string());
        }
        if has_dri || has_nvidia {
            backends.push("gpu-egl".to_string());
        }
        let recommended = if has_nvidia && !has_dri && !has_dxg {
            // Headless NVIDIA containers expose /dev/nvidia* without /dev/dri
            // render nodes or Vulkan WSI extensions; EGL via GLVND works reliably.
            "gpu-egl".to_string()
        } else if has_gpu {
            "gpu-vulkan".to_string()
        } else {
            "cpu-swiftshader".to_string()
        };
        (backends, recommended)
    }

    pub fn gpu_environment() -> (Vec<String>, Vec<String>, String) {
        #[cfg(target_os = "linux")]
        {
            let devices = detect_gpu_devices_from(Path::new("/dev"));
            let (backends, recommended) = classify_gpu_devices(&devices);
            (devices, backends, recommended)
        }
        #[cfg(target_os = "macos")]
        {
            (
                vec!["Apple Silicon GPU (Metal)".to_string()],
                vec!["cpu-swiftshader".to_string(), "gpu-metal".to_string()],
                "gpu-metal".to_string(),
            )
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            (
                Vec::new(),
                vec!["cpu-swiftshader".to_string()],
                "cpu-swiftshader".to_string(),
            )
        }
    }

    pub fn default_cef_dir() -> PathBuf {
        PathBuf::from(".cef").join(default_cef_subdir())
    }
}
