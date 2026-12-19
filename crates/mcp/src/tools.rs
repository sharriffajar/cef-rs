use crate::job_manager::JobManager;
use base64::Engine;
use cef_rs_core::{
    default_workers, EncoderPreset, EncodingConfig, ErrorCode, JobStatus, PreviewJob,
    RenderBackend, RenderJob, StructuredError,
};
use cef_rs_runtime::{run_doctor, DoctorReport};
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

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

#[derive(Debug, Serialize)]
struct ListJobsResponse {
    jobs: Vec<JobStatus>,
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

const DOCTOR_CACHE_TTL: Duration = Duration::from_secs(30);
const DOCTOR_CACHE_MAX_ENTRIES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DoctorCacheKey {
    cef_dir: Option<PathBuf>,
    env_cef_path: Option<OsString>,
}

struct DoctorCacheEntry {
    fetched_at: Instant,
    report: DoctorReport,
}

#[derive(Default)]
struct DoctorCache {
    entries: HashMap<DoctorCacheKey, DoctorCacheEntry>,
}

impl DoctorCache {
    fn get(&mut self, key: &DoctorCacheKey, now: Instant) -> Option<DoctorReport> {
        let entry = self.entries.get(key)?;
        if now.saturating_duration_since(entry.fetched_at) < DOCTOR_CACHE_TTL {
            Some(entry.report.clone())
        } else {
            self.entries.remove(key);
            None
        }
    }

    fn insert(&mut self, key: DoctorCacheKey, report: DoctorReport, now: Instant) {
        if !self.entries.contains_key(&key) {
            self.entries.retain(|_, entry| {
                now.saturating_duration_since(entry.fetched_at) < DOCTOR_CACHE_TTL
            });
            if self.entries.len() >= DOCTOR_CACHE_MAX_ENTRIES {
                if let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.fetched_at)
                    .map(|(key, _)| key.clone())
                {
                    self.entries.remove(&oldest);
                }
            }
        }
        self.entries.insert(
            key,
            DoctorCacheEntry {
                fetched_at: now,
                report,
            },
        );
    }
}

fn doctor_cache() -> &'static Mutex<DoctorCache> {
    static CACHE: OnceLock<Mutex<DoctorCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(DoctorCache::default()))
}

fn doctor_cache_key(cef_dir: Option<PathBuf>) -> DoctorCacheKey {
    let env_cef_path = if cef_dir.is_none() {
        std::env::var_os("CEF_PATH")
    } else {
        None
    };
    DoctorCacheKey {
        cef_dir,
        env_cef_path,
    }
}

fn doctor_cache_get(key: &DoctorCacheKey) -> Option<DoctorReport> {
    let now = Instant::now();
    let mut cache = doctor_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.get(key, now)
}

fn doctor_cache_put(key: DoctorCacheKey, report: DoctorReport) {
    let now = Instant::now();
    let mut cache = doctor_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.insert(key, report, now);
}

pub async fn handle_doctor(manager: &JobManager, params: DoctorParams) -> CallToolResult {
    let explicit = params
        .cef_dir
        .or_else(|| manager.runtime_context().cef_dir.clone());
    let cache_key = doctor_cache_key(explicit.clone());
    if let Some(report) = doctor_cache_get(&cache_key) {
        return json_tool_result(&report);
    }
    let task = tokio::task::spawn_blocking(move || run_doctor(explicit.as_deref()));
    match tokio::time::timeout(Duration::from_secs(10), task).await {
        Ok(Ok((report, None))) => {
            let result = json_tool_result(&report);
            doctor_cache_put(cache_key, report);
            result
        }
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
            let mut contents = Vec::with_capacity(if return_base64 { 2 } else { 1 });
            contents.push(ContentBlock::text(
                serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_string()),
            ));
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
    json_tool_result(&ListJobsResponse {
        jobs: manager.list_jobs().await,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(tag: &str) -> DoctorReport {
        DoctorReport {
            cef_version: Some(tag.to_string()),
            cef_worker_path: None,
            ffmpeg_version: Some("ffmpeg".to_string()),
            has_libx264: true,
            has_nvenc: false,
            cpu_cores: 1,
            missing_shared_libs: Vec::new(),
            backends: vec!["cpu-swiftshader".to_string()],
            detected_hw_encoder: None,
            gpu_devices: Vec::new(),
            recommended_backend: "cpu-swiftshader".to_string(),
        }
    }

    #[test]
    fn doctor_cache_caches_success_bounded_by_ttl_and_key() {
        let mut cache = DoctorCache::default();
        let key_a = DoctorCacheKey {
            cef_dir: Some(PathBuf::from("/a")),
            env_cef_path: None,
        };
        let key_b = DoctorCacheKey {
            cef_dir: Some(PathBuf::from("/b")),
            env_cef_path: None,
        };
        let t0 = Instant::now();
        cache.insert(key_a.clone(), report("a"), t0);
        assert_eq!(
            cache
                .get(&key_a, t0 + Duration::from_secs(1))
                .unwrap()
                .cef_version
                .as_deref(),
            Some("a")
        );
        assert!(cache.get(&key_b, t0 + Duration::from_secs(1)).is_none());
        assert!(cache.get(&key_a, t0 + DOCTOR_CACHE_TTL).is_none());
        assert!(!cache.entries.contains_key(&key_a));

        for i in 0..(DOCTOR_CACHE_MAX_ENTRIES + 5) {
            let key = DoctorCacheKey {
                cef_dir: Some(PathBuf::from(format!("/d{i}"))),
                env_cef_path: None,
            };
            cache.insert(key, report(&i.to_string()), t0 + Duration::from_secs(1));
        }
        assert!(cache.entries.len() <= DOCTOR_CACHE_MAX_ENTRIES);
    }

    #[test]
    fn doctor_cache_key_varies_with_explicit_path() {
        let a = doctor_cache_key(Some(PathBuf::from("/x")));
        let b = doctor_cache_key(Some(PathBuf::from("/y")));
        assert_ne!(a, b);
    }
}
