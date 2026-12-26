//! Pure-Rust environment diagnostics, worker process supervision, cross-platform ShmPool, and multi-tab orchestration.
//! This crate has ZERO `libcef` linkage.

pub mod capture;
pub mod chunked_render;
pub mod doctor;
pub mod orchestrator;
pub mod platform;
pub mod shm_pool;
pub mod worker_ipc;

pub use capture::{
    resolve_capture_config, validate_capture_mode, ActiveCaptureCaps, AlphaCodec, AlphaMode,
    BeginFrameMode, CaptureConfig, CaptureMode, PixelFormat,
    CEF_AMD_SHARED_TEXTURE_FALLBACK_REASON, PINNED_CEF_MAJOR_FOR_CAPTURE,
};
pub use doctor::{resolve_cef_dir, run_doctor, DoctorReport};
pub use orchestrator::{
    run_preview_job, run_preview_job_with_capture, run_render_job, run_render_job_with_capture,
    CancellationHandle, PreviewResult, ProgressCallback, RenderSummary, RuntimeContext,
};
pub use shm_pool::{checked_pool_layout, ShmPool, ShmRegion};
pub use worker_ipc::{spawn_worker, WorkerProcess, WorkerSpawnSpec};
