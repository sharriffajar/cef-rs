//! Core domain contracts, validation, security policies, frame sinks, and IPC types.

pub mod capture;
pub mod chunker;
pub mod config;
pub mod error;
pub mod ipc;
pub mod security;
pub mod sink;

pub use capture::{
    cef_amd_guard_fallback_caps, cef_amd_shared_texture_guard_reason, is_amd_gpu_vendor,
    nv12_capture_dimensions_supported, planned_pixel_format, planned_pixel_format_for_job,
    planned_pixel_format_with_context, ActiveCaptureCaps, AlphaCodec, AlphaMode, BeginFrameMode,
    CaptureConfig, CaptureMode, PixelFormat, CEF_AMD_SHARED_TEXTURE_FALLBACK_REASON,
    PINNED_CEF_MAJOR_FOR_CAPTURE,
};
pub use chunker::FrameDispatcher;
pub use config::{
    default_workers, default_workers_for_backend, expand_preview_paths, EncoderPreset,
    EncodingConfig, PreviewJob, RenderBackend, RenderJob,
};
pub use error::{ErrorCode, JsConsoleBuffer, RenderResult, StructuredError};
pub use ipc::{
    JobState, JobStatus, ProgressEvent, ProgressEventKind, WorkerCommand, WorkerMessage,
    WORKER_PROTOCOL_VERSION,
};
pub use security::SecurityPolicy;
pub use sink::FrameSink;
