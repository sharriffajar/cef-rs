//! OS-specific primitives (shared memory, worker IPC, process supervision, CEF environment).

pub mod cef_env;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{ipc, process, shm};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{ipc, process, shm};
