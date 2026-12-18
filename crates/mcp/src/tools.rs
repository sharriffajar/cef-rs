use crate::job_manager::JobManager;
use base64::Engine;
use cef_rs_core::{
    default_workers, EncoderPreset, EncodingConfig, ErrorCode, PreviewJob, RenderBackend,
    RenderJob, StructuredError,
};
use cef_rs_runtime::run_doctor;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DoctorParams {
    pub cef_dir: Option<PathBuf>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RenderFrameParams {
    pub url: String,
    pub frames: Vec<u32>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub output_path: PathBuf,
    pub total_frames: Option<u32>,
    pub backend: Option<String>,
    pub frame_timeout_ms: Option<u64>,
    pub overwrite: Option<bool>,
    pub no_bridge: Option<bool>,
    pub return_base64: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StartRenderJobParams {
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub total_frames: u32,
    pub output_path: PathBuf,
    pub audio_path: Option<PathBuf>,
    pub workers: Option<usize>,
    pub backend: Option<String>,
    pub crf: Option<u8>,
    pub preset: Option<String>,
    pub frame_timeout_ms: Option<u64>,
    pub overwrite: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JobIdParams {
    pub job_id: String,
}

#[derive(Debug, Serialize)]
pub struct StartJobResponse {
    pub job_id: String,
    pub status: cef_rs_core::JobState,
    pub poll_after_ms: u64,
}

pub fn error_tool_result(err: &StructuredError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(
        serde_json::to_string(err).unwrap_or_else(|_| err.message.clone()),
    )])
}

pub fn json_tool_result<T: Serialize>(value: &T) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(
        serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string()),
    )])
}

fn parse_opt<T: FromStr<Err = String> + Default>(
    raw: Option<&str>,
    hint: &str,
) -> Result<T, CallToolResult> {
    match raw {
        Some(s) => s.parse::<T>().map_err(|msg| {
            error_tool_result(&StructuredError::new(
                ErrorCode::InvalidArguments,
                msg,
                hint,
                false,
            ))
        }),
        None => Ok(T::default()),
    }
}

pub async fn handle_doctor(manager: &JobManager, params: DoctorParams) -> CallToolResult {
    let explicit = params
        .cef_dir
        .or_else(|| manager.runtime_context().cef_dir.clone());
    let task = tokio::task::spawn_blocking(move || run_doctor(explicit.as_deref()));
    match tokio::time::timeout(Duration::from_secs(10), task).await {
        Ok(Ok((report, None))) => json_tool_result(&report),
        Ok(Ok((report, Some(err)))) => CallToolResult::error(vec![ContentBlock::text(
            json!({ "error": err, "data": report }).to_string(),
        )]),
        Ok(Err(_)) => error_tool_result(&StructuredError::new(
            ErrorCode::InternalError,
            "Doctor probe task panicked.",
            "Retry doctor.",
            true,
        )),
        Err(_) => error_tool_result(&StructuredError::new(
            ErrorCode::InternalError,
            "Doctor probe exceeded 10s timeout.",
            "Check system I/O and retry.",
            true,
        )),
    }
}

pub async fn handle_render_frame(
    manager: &JobManager,
    params: RenderFrameParams,
) -> CallToolResult {
    let return_base64 = params.return_base64.unwrap_or(false);
    if return_base64 && params.frames.len() > 1 {
        return error_tool_result(&StructuredError::new(
            ErrorCode::InvalidArguments,
            "return_base64: true is only supported when rendering a single frame (frames.len() == 1).",
            "Request exactly one frame when return_base64 is true, or set return_base64 to false.",
            false,
        ));
    }
    let backend = match parse_opt::<RenderBackend>(
        params.backend.as_deref(),
        "Use cpu-swiftshader, gpu-vulkan, gpu-egl, gpu-d3d11, or gpu-metal.",
    ) {
        Ok(b) => b,
        Err(res) => return res,
    };

    let job = PreviewJob {
        url: params.url,
        frames: params.frames,
        width: params.width,
        height: params.height,
        fps: params.fps,
        total_frames: params.total_frames,
        backend,
        output_path: params.output_path,
        frame_timeout_ms: params.frame_timeout_ms.unwrap_or(30_000),
        overwrite: params.overwrite.unwrap_or(false),
        no_bridge: params.no_bridge.unwrap_or(false),
    };

    match manager.run_preview(job).await {
        Ok(result) => {
            let mut contents = vec![ContentBlock::text(
                serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_string()),
            )];
            if return_base64 {
                if let Some(bytes) = result
                    .output_paths
                    .first()
                    .and_then(|p| std::fs::read(p).ok())
                {
                    contents.push(ContentBlock::image(
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                        "image/png",
                    ));
                }
            }
            CallToolResult::success(contents)
        }
        Err(err) => error_tool_result(&err),
    }
}

pub async fn handle_start_render_job(
    manager: &JobManager,
    params: StartRenderJobParams,
) -> CallToolResult {
    let backend = match parse_opt::<RenderBackend>(
        params.backend.as_deref(),
        "Use cpu-swiftshader, gpu-vulkan, gpu-egl, gpu-d3d11, or gpu-metal.",
    ) {
        Ok(b) => b,
        Err(res) => return res,
    };
    let preset = match parse_opt::<EncoderPreset>(
        params.preset.as_deref(),
        "Use ultrafast, superfast, veryfast, faster, fast, medium, or slow.",
    ) {
        Ok(p) => p,
        Err(res) => return res,
    };

    let job = RenderJob {
        url: params.url,
        width: params.width,
        height: params.height,
        fps: params.fps,
        total_frames: params.total_frames,
        backend,
        output_path: params.output_path,
        audio_path: params.audio_path,
        workers: params.workers.unwrap_or_else(default_workers),
        encoding: EncodingConfig {
            crf: params.crf.unwrap_or(18),
            preset,
        },
        frame_timeout_ms: params.frame_timeout_ms.unwrap_or(30_000),
        overwrite: params.overwrite.unwrap_or(false),
    };

    match manager.start_render_job(job).await {
        Ok(s) => json_tool_result(&StartJobResponse {
            job_id: s.job_id,
            status: s.status,
            poll_after_ms: s.poll_after_ms,
        }),
        Err(err) => error_tool_result(&err),
    }
}

pub async fn handle_get_render_status(manager: &JobManager, params: JobIdParams) -> CallToolResult {
    match manager.get_status(&params.job_id).await {
        Ok(status) => json_tool_result(&status),
        Err(err) => error_tool_result(&err),
    }
}

pub async fn handle_cancel_render_job(manager: &JobManager, params: JobIdParams) -> CallToolResult {
    match manager.cancel_job(&params.job_id).await {
        Ok(status) => json_tool_result(&status),
        Err(err) => error_tool_result(&err),
    }
}

pub async fn handle_list_render_jobs(manager: &JobManager) -> CallToolResult {
    json_tool_result(&json!({ "jobs": manager.list_jobs().await }))
}
