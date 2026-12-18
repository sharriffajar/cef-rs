use cef_rs_core::{
    default_workers, EncoderPreset, EncodingConfig, ErrorCode, PreviewJob, ProgressEvent,
    RenderBackend, RenderJob, SecurityPolicy, StructuredError,
};
use cef_rs_mcp::{run_mcp_stdio_server, McpServerConfig};
use cef_rs_runtime::{
    run_doctor, run_preview_job, run_render_job, CancellationHandle, ProgressCallback,
    RuntimeContext,
};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Parser)]
#[command(
    name = "cef-rs-renderer",
    version,
    about = "AI-first deterministic headless Three.js, WebGL, and Remotion renderer (Rust + CEF OSR)"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProgressFormat {
    Text,
    Json,
    None,
}

#[derive(Debug, Clone, Args)]
pub struct SecurityFlags {
    /// Explicitly allow an HTTP(S) origin (repeatable; loopback also requires this).
    #[arg(long = "allow-origin")]
    pub allow_origins: Vec<String>,
    /// Allow file:// scene URLs whose canonical paths stay inside this directory.
    #[arg(long)]
    pub allow_file_root: Option<PathBuf>,
    /// Confine output and audio input paths to this directory (recommended for MCP).
    #[arg(long)]
    pub allowed_dir: Option<PathBuf>,
    #[arg(long)]
    pub cef_dir: Option<PathBuf>,
}

impl SecurityFlags {
    pub fn into_runtime_context(self) -> RuntimeContext {
        RuntimeContext {
            policy: SecurityPolicy {
                allow_origins: self.allow_origins,
                allow_file_root: self.allow_file_root,
                allowed_dir: self.allowed_dir,
            },
            cef_dir: self.cef_dir,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Check CEF, cef-rs-worker, shared libraries, FFmpeg, libx264, and backend readiness.
    Doctor {
        #[arg(long)]
        cef_dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Deterministically capture 1 to 64 PNG preview frames.
    RenderFrame {
        #[arg(long)]
        url: String,
        #[arg(long = "frame", value_delimiter = ',', required = true)]
        frames: Vec<u32>,
        #[arg(long)]
        width: u32,
        #[arg(long)]
        height: u32,
        #[arg(long)]
        fps: u32,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        total_frames: Option<u32>,
        #[arg(long, default_value = "cpu-swiftshader")]
        backend: RenderBackend,
        #[arg(long, default_value_t = 30_000)]
        frame_timeout_ms: u64,
        #[arg(long, default_value_t = false)]
        overwrite: bool,
        #[arg(long, default_value_t = false)]
        no_bridge: bool,
        #[command(flatten)]
        security: SecurityFlags,
        #[arg(long)]
        json: bool,
    },
    /// Render a full deterministic MP4 video using shared-CEF multi-tab workers and a central FFmpeg encoder.
    Render {
        #[arg(long)]
        url: String,
        #[arg(long)]
        width: u32,
        #[arg(long)]
        height: u32,
        #[arg(long)]
        fps: u32,
        #[arg(long)]
        total_frames: u32,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        audio: Option<PathBuf>,
        #[arg(long)]
        workers: Option<usize>,
        #[arg(long, default_value = "cpu-swiftshader")]
        backend: RenderBackend,
        #[arg(long, default_value_t = 18)]
        crf: u8,
        #[arg(long, default_value = "fast")]
        preset: EncoderPreset,
        #[arg(long, default_value_t = 30_000)]
        frame_timeout_ms: u64,
        #[arg(long, value_enum, default_value_t = ProgressFormat::Text)]
        progress_format: ProgressFormat,
        #[arg(long, default_value_t = false)]
        overwrite: bool,
        #[command(flatten)]
        security: SecurityFlags,
        #[arg(long)]
        json: bool,
    },
    /// Start the non-interactive Model Context Protocol (MCP) JSON-RPC 2.0 stdio server.
    Mcp {
        #[command(flatten)]
        security: SecurityFlags,
        #[arg(long, default_value_t = 1)]
        max_concurrent_jobs: usize,
    },
}

fn emit_ok<T: Serialize>(as_json: bool, data: &T, summary: &str) -> u8 {
    if as_json {
        println!("{}", json!({ "ok": true, "data": data }));
    } else {
        println!("{summary}");
    }
    0
}

fn emit_err(as_json: bool, err: &StructuredError) -> u8 {
    if as_json {
        println!("{}", json!({ "ok": false, "error": err }));
    } else {
        eprintln!(
            "Error [{:?}]: {}\nHint: {}",
            err.code, err.message, err.hint
        );
    }
    err.exit_code
}

pub fn dispatch(cli: Cli) -> u8 {
    match cli.command {
        Commands::Doctor {
            cef_dir,
            json: as_json,
        } => {
            let (report, maybe_err) = run_doctor(cef_dir.as_deref());
            match maybe_err {
                None => emit_ok(
                    as_json,
                    &report,
                    &format!(
                        "Environment ready: CEF {} | FFmpeg libx264={} nvenc={} | CPU cores={} | Backends={}",
                        report.cef_version.as_deref().unwrap_or("unknown"),
                        report.has_libx264,
                        report.has_nvenc,
                        report.cpu_cores,
                        report.backends.join(",")
                    ),
                ),
                Some(err) => {
                    if as_json {
                        println!("{}", json!({ "ok": false, "data": report, "error": err }));
                    } else {
                        eprintln!("Doctor failed [{:?}]: {}\nHint: {}", err.code, err.message, err.hint);
                    }
                    err.exit_code
                }
            }
        }
        Commands::RenderFrame {
            url,
            frames,
            width,
            height,
            fps,
            output,
            total_frames,
            backend,
            frame_timeout_ms,
            overwrite,
            no_bridge,
            security,
            json: as_json,
        } => {
            let ctx = security.into_runtime_context();
            let job = PreviewJob {
                url,
                frames,
                width,
                height,
                fps,
                total_frames,
                backend,
                output_path: output,
                frame_timeout_ms,
                overwrite,
                no_bridge,
            };
            match run_preview_job(&ctx, &job, CancellationHandle::new()) {
                Ok(res) => emit_ok(
                    as_json,
                    &res,
                    &format!(
                        "Rendered {} preview frame(s) in {}ms -> {}",
                        res.frames.len(),
                        res.render_ms,
                        res.output_paths
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ),
                Err(err) => emit_err(as_json, &err),
            }
        }
        Commands::Render {
            url,
            width,
            height,
            fps,
            total_frames,
            output,
            audio,
            workers,
            backend,
            crf,
            preset,
            frame_timeout_ms,
            progress_format,
            overwrite,
            security,
            json: as_json,
        } => {
            let ctx = security.into_runtime_context();
            let job = RenderJob {
                url,
                width,
                height,
                fps,
                total_frames,
                backend,
                output_path: output,
                audio_path: audio,
                workers: workers.unwrap_or_else(default_workers),
                encoding: EncodingConfig { crf, preset },
                frame_timeout_ms,
                overwrite,
            };
            let progress_cb: Option<ProgressCallback> = match progress_format {
                ProgressFormat::None => None,
                ProgressFormat::Json => Some(Arc::new(|ev: ProgressEvent| {
                    if let Ok(line) = serde_json::to_string(&ev) {
                        eprintln!("{line}");
                    }
                })),
                ProgressFormat::Text => Some(Arc::new(|ev: ProgressEvent| {
                    let fps_s = ev
                        .fps
                        .map_or_else(|| "-- fps".to_string(), |f| format!("{f:.1} fps"));
                    let eta_s = ev
                        .eta_sec
                        .map_or_else(|| "ETA --".to_string(), |e| format!("ETA {e:.1}s"));
                    eprintln!(
                        "[{:?}] {}/{} frames | workers={} | {} | {}",
                        ev.event,
                        ev.completed_frames,
                        ev.total_frames,
                        ev.active_workers,
                        fps_s,
                        eta_s
                    );
                })),
            };
            match run_render_job(&ctx, &job, CancellationHandle::new(), progress_cb) {
                Ok(s) => emit_ok(
                    as_json,
                    &s,
                    &format!(
                        "Rendered {} frames in {}ms using {} worker(s) -> {}",
                        s.total_frames,
                        s.elapsed_ms,
                        s.workers_used,
                        s.output_path.display()
                    ),
                ),
                Err(err) => emit_err(as_json, &err),
            }
        }
        Commands::Mcp {
            security,
            max_concurrent_jobs,
        } => {
            let ctx = security.into_runtime_context();
            let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            else {
                eprintln!("Failed to initialize async runtime for MCP server");
                return ErrorCode::InternalError.exit_code();
            };
            let config = McpServerConfig {
                policy: ctx.policy,
                cef_dir: ctx.cef_dir,
                max_concurrent_jobs: max_concurrent_jobs.max(1),
            };
            match rt.block_on(run_mcp_stdio_server(config)) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("MCP server exited with error: {err}");
                    ErrorCode::InternalError.exit_code()
                }
            }
        }
    }
}
