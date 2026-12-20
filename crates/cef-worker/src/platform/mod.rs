//! OS-specific worker primitives (shared memory + parent IPC channel + capture backends).

pub mod capture;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{ipc, shm};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{ipc, shm};
