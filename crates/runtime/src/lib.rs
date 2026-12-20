//! Pure-Rust environment diagnostics, worker process supervision, cross-platform ShmPool, and multi-tab orchestration.
//! This crate has ZERO `libcef` linkage.

pub mod doctor;
pub mod orchestrator;
pub mod platform;
pub mod shm_pool;
pub mod worker_ipc;

pub use doctor::{resolve_cef_dir, run_doctor, DoctorReport};
pub use orchestrator::{
    run_preview_job, run_render_job, CancellationHandle, PreviewResult, ProgressCallback,
    RenderSummary, RuntimeContext,
};
pub use shm_pool::{checked_pool_layout, ShmPool, ShmRegion};
pub use worker_ipc::{spawn_worker, WorkerProcess, WorkerSpawnSpec};
