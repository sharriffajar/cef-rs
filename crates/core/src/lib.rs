//! Core domain contracts, validation, security policies, frame sinks, and IPC types.

pub mod capture;
pub mod chunker;
pub mod config;
pub mod error;
pub mod ipc;
pub mod security;
pub mod sink;

pub use capture::{
    planned_pixel_format, ActiveCaptureCaps, AlphaCodec, AlphaMode, BeginFrameMode, CaptureConfig,
    CaptureMode, PixelFormat,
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
