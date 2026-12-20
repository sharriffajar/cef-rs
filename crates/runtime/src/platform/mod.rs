//! OS-specific primitives (shared memory, worker IPC, process supervision, CEF environment).

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{cef_env, ipc, process, shm};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{cef_env, ipc, process, shm};
