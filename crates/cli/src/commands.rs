use cef_rs_core::{
    default_workers_for_backend, EncoderPreset, EncodingConfig, ErrorCode, PreviewJob,
    ProgressEvent, RenderBackend, RenderJob, SecurityPolicy, StructuredError,
};
use cef_rs_mcp::{run_mcp_stdio_server, McpServerConfig};
use cef_rs_runtime::{
    resolve_capture_config, run_doctor, run_preview_job_with_capture, run_render_job_with_capture,
    AlphaCodec, AlphaMode, BeginFrameMode, CancellationHandle, CaptureConfig, CaptureMode,
    ProgressCallback, RuntimeContext,
};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;
use std::cell::RefCell;
use std::fmt::Write as _;
use std::io::Write as _;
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
pub struct CaptureFlags {
    /// Capture backend selection (`auto` prefers OS GPU capture with CpuOnPaint fallback; `gpu` fails fast; `cpu` forces CpuOnPaint).
    #[arg(long, default_value = "auto", value_parser = ["auto", "gpu", "cpu"])]
    pub capture_mode: String,
    /// Begin-frame scheduling mode.
    #[arg(long, default_value = "auto", value_parser = ["auto", "external", "raf"])]
    pub begin_frame_mode: String,
    /// Preserve alpha end-to-end (rejects .mp4/H.264).
    #[arg(long, default_value_t = false)]
    pub transparent: bool,
    /// Alpha encoder/codec for transparent output (inferred from extension when auto).
    #[arg(long, default_value = "auto", value_parser = ["auto", "vp9", "prores4444", "ffv1", "raw-rgba", "png"])]
    pub alpha_codec: String,
    /// Alpha representation delivered to the encoder.
    #[arg(long, default_value = "straight", value_parser = ["straight", "premultiplied"])]
    pub alpha_mode: String,
}

impl CaptureFlags {
    pub fn defaults() -> Self {
        Self {
            capture_mode: "auto".to_string(),
            begin_frame_mode: "auto".to_string(),
            transparent: false,
            alpha_codec: "auto".to_string(),
            alpha_mode: "straight".to_string(),
        }
    }

    pub fn resolve(
        &self,
        output_path: &std::path::Path,
    ) -> cef_rs_core::RenderResult<CaptureConfig> {
        let parse_err = |msg: String| {
            StructuredError::new(
                ErrorCode::InvalidArguments,
                msg,
                "Check --help for valid values.",
                false,
            )
        };
        let capture_mode: CaptureMode = self.capture_mode.parse().map_err(parse_err)?;
        let begin_frame_mode: BeginFrameMode = self.begin_frame_mode.parse().map_err(parse_err)?;
        let alpha_codec: AlphaCodec = self.alpha_codec.parse().map_err(parse_err)?;
        let alpha_mode: AlphaMode = self.alpha_mode.parse().map_err(parse_err)?;
        resolve_capture_config(
            capture_mode,
            begin_frame_mode,
            self.transparent,
            alpha_codec,
            alpha_mode,
            output_path,
        )
    }
}

impl Default for CaptureFlags {
    fn default() -> Self {
        Self::defaults()
    }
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
        capture: CaptureFlags,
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
        capture: CaptureFlags,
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

fn emit_ok<T: Serialize>(as_json: bool, data: &T, summary: impl FnOnce() -> String) -> u8 {
    if as_json {
        println!("{}", json!({ "ok": true, "data": data }));
    } else {
        println!("{}", summary());
    }
    0
}

thread_local! {
    static PROGRESS_JSON_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static PROGRESS_TEXT_BUF: RefCell<String> = const { RefCell::new(String::new()) };
}

fn format_progress_json(ev: &ProgressEvent, out: &mut Vec<u8>) -> bool {
    out.clear();
    if serde_json::to_writer(&mut *out, ev).is_ok() {
        out.push(b'\n');
        true
    } else {
        false
    }
}

fn format_progress_text(ev: &ProgressEvent, out: &mut String) {
    out.clear();
    let _ = write!(
        out,
        "[{:?}] {}/{} frames | workers={} | ",
        ev.event, ev.completed_frames, ev.total_frames, ev.active_workers
    );
    match ev.fps {
        Some(f) => {
            let _ = write!(out, "{f:.1} fps");
        }
        None => out.push_str("-- fps"),
    }
    out.push_str(" | ");
    match ev.eta_sec {
        Some(e) => {
            let _ = write!(out, "ETA {e:.1}s");
        }
        None => out.push_str("ETA --"),
    }
    out.push('\n');
}

fn write_progress_json(ev: ProgressEvent) {
    PROGRESS_JSON_BUF.with(|buf| {
        let mut buf = buf.borrow_mut();
        if format_progress_json(&ev, &mut buf) {
            let stderr = std::io::stderr();
            let _ = stderr.lock().write_all(&buf);
        }
    });
}

fn write_progress_text(ev: ProgressEvent) {
    PROGRESS_TEXT_BUF.with(|buf| {
        let mut buf = buf.borrow_mut();
        format_progress_text(&ev, &mut buf);
        let stderr = std::io::stderr();
        let _ = stderr.lock().write_all(buf.as_bytes());
    });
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
    err.code.exit_code()
}

pub fn dispatch(cli: Cli) -> u8 {
    match cli.command {
        Commands::Doctor {
            cef_dir,
            json: as_json,
        } => {
            let (report, maybe_err) = run_doctor(cef_dir.as_deref());
            match maybe_err {
                None => emit_ok(as_json, &report, || {
                    format!(
                        "Environment ready: CEF {} | FFmpeg libx264={} nvenc={} | CPU cores={} | Backends={}",
                        report.cef_version.as_deref().unwrap_or("unknown"),
                        report.has_libx264,
                        report.has_nvenc,
                        report.cpu_cores,
                        report.backends.join(",")
                    )
                }),
                Some(err) => {
                    if as_json {
                        println!("{}", json!({ "ok": false, "data": report, "error": err }));
                    } else {
                        eprintln!(
                            "Doctor failed [{:?}]: {}\nHint: {}",
                            err.code, err.message, err.hint
                        );
                    }
                    err.code.exit_code()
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
            capture,
            security,
            json: as_json,
        } => {
            let ctx = security.into_runtime_context();
            let capture = match capture.resolve(&output) {
                Ok(capture) => capture,
                Err(err) => return emit_err(as_json, &err),
            };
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
            match run_preview_job_with_capture(&ctx, &job, capture, CancellationHandle::new()) {
                Ok(res) => emit_ok(as_json, &res, || {
                    format!(
                        "Rendered {} preview frame(s) in {}ms -> {}",
                        res.frames.len(),
                        res.render_ms,
                        res.output_paths
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }),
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
            capture,
            security,
            json: as_json,
        } => {
            let ctx = security.into_runtime_context();
            let capture = match capture.resolve(&output) {
                Ok(capture) => capture,
                Err(err) => return emit_err(as_json, &err),
            };
            let job = RenderJob {
                url,
                width,
                height,
                fps,
                total_frames,
                backend,
                output_path: output,
                audio_path: audio,
                workers: workers.unwrap_or_else(|| default_workers_for_backend(backend)),
                encoding: EncodingConfig { crf, preset },
                frame_timeout_ms,
                overwrite,
            };
            let progress_cb: Option<ProgressCallback> = match progress_format {
                ProgressFormat::None => None,
                ProgressFormat::Json => Some(Arc::new(write_progress_json)),
                ProgressFormat::Text => Some(Arc::new(write_progress_text)),
            };
            match run_render_job_with_capture(
                &ctx,
                &job,
                capture,
                CancellationHandle::new(),
                progress_cb,
            ) {
                Ok(s) => emit_ok(as_json, &s, || {
                    format!(
                        "Rendered {} frames in {}ms using {} worker(s) -> {}",
                        s.total_frames,
                        s.elapsed_ms,
                        s.workers_used,
                        s.output_path.display()
                    )
                }),
                Err(err) => emit_err(as_json, &err),
            }
        }
        Commands::Mcp {
            security,
            max_concurrent_jobs,
        } => {
            let ctx = security.into_runtime_context();
            let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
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

#[cfg(test)]
mod tests {
    use super::*;
    use cef_rs_core::ProgressEventKind;

    fn sample(event: ProgressEventKind, fps: Option<f64>, eta_sec: Option<f64>) -> ProgressEvent {
        ProgressEvent {
            event,
            completed_frames: 7,
            total_frames: 24,
            active_workers: 4,
            fps,
            eta_sec,
        }
    }

    #[test]
    fn progress_json_is_exactly_the_serde_line() {
        let ev = sample(ProgressEventKind::Progress, Some(12.5), Some(3.25));
        let mut buf = Vec::new();
        assert!(format_progress_json(&ev, &mut buf));
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            format!("{}\n", serde_json::to_string(&ev).unwrap())
        );
    }

    #[test]
    fn progress_text_matches_legacy_format() {
        for (fps, eta) in [(Some(12.5), Some(3.25)), (None, None)] {
            let ev = sample(ProgressEventKind::Progress, fps, eta);
            let mut out = String::new();
            format_progress_text(&ev, &mut out);
            let fps_s = ev
                .fps
                .map_or_else(|| "-- fps".to_string(), |f| format!("{f:.1} fps"));
            let eta_s = ev
                .eta_sec
                .map_or_else(|| "ETA --".to_string(), |e| format!("ETA {e:.1}s"));
            let expected = format!(
                "[{:?}] {}/{} frames | workers={} | {} | {}\n",
                ev.event, ev.completed_frames, ev.total_frames, ev.active_workers, fps_s, eta_s
            );
            assert_eq!(out, expected);
        }
    }
}

#[cfg(test)]
mod capture_cli_tests {
    use super::*;
    use clap::Parser;

    fn base_render_args() -> Vec<&'static str> {
        vec![
            "cef-rs-renderer",
            "render",
            "--url",
            "file:///tmp/scene.html",
            "--width",
            "640",
            "--height",
            "360",
            "--fps",
            "30",
            "--total-frames",
            "2",
            "--output",
            "/tmp/out.mp4",
        ]
    }

    #[test]
    fn capture_flags_are_backward_compatible_and_parse_optional_values() {
        let cli = Cli::try_parse_from(base_render_args()).unwrap();
        match cli.command {
            Commands::Render { capture, .. } => {
                assert_eq!(capture.capture_mode, "auto");
                assert_eq!(capture.begin_frame_mode, "auto");
                assert!(!capture.transparent);
                assert_eq!(capture.alpha_codec, "auto");
                assert_eq!(capture.alpha_mode, "straight");
                assert_eq!(
                    capture
                        .resolve(std::path::Path::new("/tmp/out.mp4"))
                        .unwrap(),
                    CaptureConfig::default()
                );
            }
            _ => panic!("expected render"),
        }

        let mut args = base_render_args();
        args.extend([
            "--capture-mode",
            "cpu",
            "--begin-frame-mode",
            "external",
            "--transparent",
            "--alpha-codec",
            "vp9",
            "--alpha-mode",
            "premultiplied",
        ]);
        // Keep .mp4 output to prove explicit transparent+mp4 fails at resolution.
        let cli = Cli::try_parse_from(args).unwrap();
        match cli.command {
            Commands::Render { capture, .. } => {
                assert_eq!(capture.capture_mode, "cpu");
                assert_eq!(capture.begin_frame_mode, "external");
                assert!(capture.transparent);
                assert_eq!(capture.alpha_codec, "vp9");
                assert_eq!(capture.alpha_mode, "premultiplied");
                let err = capture
                    .resolve(std::path::Path::new("/tmp/out.mp4"))
                    .unwrap_err();
                assert_eq!(err.code, ErrorCode::InvalidArguments);
            }
            _ => panic!("expected render"),
        }
    }

    #[test]
    fn transparent_alpha_codec_inference_and_gpu_fail_fast_from_cli() {
        let mut args = base_render_args();
        let pos = args.iter().position(|a| *a == "--output").unwrap();
        args[pos + 1] = "/tmp/out.webm";
        args.push("--transparent");
        let cli = Cli::try_parse_from(args).unwrap();
        match cli.command {
            Commands::Render {
                capture, output, ..
            } => {
                let cfg = capture.resolve(&output).unwrap();
                assert!(cfg.transparent);
                assert_eq!(cfg.alpha_codec, AlphaCodec::Vp9);
            }
            _ => panic!("expected render"),
        }

        let mut args = base_render_args();
        args.extend(["--capture-mode", "gpu"]);
        let cli = Cli::try_parse_from(args).unwrap();
        match cli.command {
            Commands::Render {
                capture, output, ..
            } => {
                let res = capture.resolve(&output);
                #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
                {
                    let err = res.unwrap_err();
                    assert_eq!(err.code, ErrorCode::InvalidArguments);
                    assert!(err.message.contains("--capture-mode gpu"));
                }
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
                {
                    assert_eq!(res.unwrap().capture_mode, CaptureMode::Gpu);
                }
            }
            _ => panic!("expected render"),
        }
    }
}
