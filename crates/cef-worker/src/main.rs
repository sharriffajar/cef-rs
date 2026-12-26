mod app;
mod client;
mod flags;
mod platform;
mod shm;
mod stepper;

#[cfg(target_os = "linux")]
use crate::platform::capture::linux_dmabuf::LinuxDmaBufCaptureBackend;
#[cfg(target_os = "macos")]
use crate::platform::capture::macos_iosurface::MacOsIoSurfaceCaptureBackend;
#[cfg(target_os = "windows")]
use crate::platform::capture::win_d3d11::WinD3D11CaptureBackend;
use app::WorkerApp;
use cef::{
    args::Args, browser_host_create_browser_sync, do_message_loop_work, execute_process,
    initialize, shutdown, Browser, BrowserSettings, CefString, ImplBrowser, ImplBrowserHost,
    LogSeverity, Settings, WindowInfo,
};
use cef_rs_core::{
    cef_amd_guard_fallback_caps, cef_amd_shared_texture_guard_reason, expand_preview_paths,
    planned_pixel_format_for_job, ActiveCaptureCaps, BeginFrameMode, ErrorCode, FrameSink,
    StructuredError, WorkerCommand, WorkerMessage, WORKER_PROTOCOL_VERSION,
};
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use cef_rs_core::{CaptureMode, PixelFormat};
use cef_rs_encoder::PngSink;
use clap::Parser;
use client::{dispatch_action, ShutdownCoordinator, WorkerClient};
#[cfg(target_os = "linux")]
use client::{install_linux_capture_context, LinuxCaptureContext};
#[cfg(target_os = "macos")]
use client::{install_mac_capture_context, MacCaptureContext};
#[cfg(target_os = "windows")]
use client::{install_win_capture_context, WinCaptureContext};
use flags::{WorkerArgs, WorkerMode};
use shm::WorkerShm;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, ErrorKind, Read};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use stepper::{BackgroundEncoder, FrameStepper, ProgressWriter, PumpSignal};

const TEARDOWN_FALLBACK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CMD_LINE_BYTES: usize = 1024 * 1024;
/// Upper bound for one wait on a CEF-scheduled message pump deadline. `PumpSignal::schedule_work`
/// already clamps CEF delays to 4ms; this guard keeps the pump responsive if that ever changes.
const PUMP_SCHEDULED_MAX_WAIT: Duration = Duration::from_millis(4);

fn fail_and_exit(progress: &Arc<Mutex<ProgressWriter>>, err: StructuredError) -> ! {
    let code = err.exit_code as i32;
    let mut guard = progress.lock().unwrap();
    guard.send(&WorkerMessage::Error(err));
    guard.shutdown();
    drop(guard);
    std::process::exit(code);
}

fn require_arg<T>(
    opt: Option<T>,
    flag: &str,
    hint: &str,
    progress: &Arc<Mutex<ProgressWriter>>,
) -> T {
    opt.unwrap_or_else(|| {
        fail_and_exit(
            progress,
            StructuredError::new(
                ErrorCode::InvalidArguments,
                format!("Missing required {flag} flag for cef-rs-worker."),
                hint,
                false,
            ),
        )
    })
}

/// Spawns a dedicated reader thread on `--cmd-fd` that ONLY parses `WorkerCommand` NDJSON lines,
/// pushes them into `cmd_queue`, and wakes `TID_UI` via `pump_signal.schedule_work(0)`.
/// CEF APIs are NEVER invoked from this thread.
fn spawn_cmd_reader(
    mut reader: Box<dyn BufRead + Send>,
    cmd_queue: Arc<Mutex<VecDeque<WorkerCommand>>>,
    pump_signal: Arc<PumpSignal>,
    progress: Arc<Mutex<ProgressWriter>>,
) {
    std::thread::spawn(move || {
        let mut line = Vec::with_capacity(256);
        let limit = MAX_CMD_LINE_BYTES + 1;
        loop {
            line.clear();
            let exceeded = loop {
                let remaining = limit.saturating_sub(line.len());
                if remaining == 0 {
                    break true;
                }
                match reader
                    .by_ref()
                    .take(remaining as u64)
                    .read_until(b'\n', &mut line)
                {
                    Ok(0) => break false,
                    Ok(_) => {
                        if line.ends_with(b"\n") {
                            break line.len() > MAX_CMD_LINE_BYTES;
                        }
                        if line.len() > MAX_CMD_LINE_BYTES {
                            break true;
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        cmd_queue.lock().unwrap().push_back(WorkerCommand::Shutdown);
                        pump_signal.schedule_work(0);
                        return;
                    }
                }
            };
            if exceeded {
                let preview: String = String::from_utf8_lossy(&line[..line.len().min(640)])
                    .trim()
                    .chars()
                    .take(160)
                    .collect();
                progress
                    .lock()
                    .unwrap()
                    .send(&WorkerMessage::Error(StructuredError::new(
                        ErrorCode::InternalError,
                        format!(
                            "Worker command exceeded maximum length of {MAX_CMD_LINE_BYTES} bytes (payload: {preview})"
                        ),
                        "Ensure cef-rs-renderer and cef-rs-worker are built from the same revision.",
                        false,
                    )));
                cmd_queue.lock().unwrap().push_back(WorkerCommand::Shutdown);
                pump_signal.schedule_work(0);
                break;
            }
            if line.is_empty() {
                cmd_queue.lock().unwrap().push_back(WorkerCommand::Shutdown);
                pump_signal.schedule_work(0);
                break;
            }
            match std::str::from_utf8(&line) {
                Ok(text) => {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        match serde_json::from_str::<WorkerCommand>(trimmed) {
                            Ok(cmd) => {
                                let is_shutdown = cmd == WorkerCommand::Shutdown;
                                cmd_queue.lock().unwrap().push_back(cmd);
                                pump_signal.schedule_work(0);
                                if is_shutdown {
                                    break;
                                }
                            }
                            Err(err) => {
                                let preview: String = trimmed.chars().take(160).collect();
                                progress.lock().unwrap().send(&WorkerMessage::Error(
                                    StructuredError::new(
                                        ErrorCode::InternalError,
                                        format!("Malformed worker command: {err} (payload: {preview})"),
                                        "Ensure cef-rs-renderer and cef-rs-worker are built from the same revision.",
                                        false,
                                    ),
                                ));
                                cmd_queue.lock().unwrap().push_back(WorkerCommand::Shutdown);
                                pump_signal.schedule_work(0);
                                break;
                            }
                        }
                    }
                }
                Err(err) => {
                    let preview: String = String::from_utf8_lossy(&line)
                        .trim()
                        .chars()
                        .take(160)
                        .collect();
                    progress.lock().unwrap().send(&WorkerMessage::Error(
                        StructuredError::new(
                            ErrorCode::InternalError,
                            format!("Malformed worker command: invalid UTF-8 ({err}) (payload: {preview})"),
                            "Ensure cef-rs-renderer and cef-rs-worker are built from the same revision.",
                            false,
                        ),
                    ));
                    cmd_queue.lock().unwrap().push_back(WorkerCommand::Shutdown);
                    pump_signal.schedule_work(0);
                    break;
                }
            }
        }
    });
}

fn main() {
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);

    // Guardrail #2: ALWAYS call cef::execute_process() first to prevent recursive fork bombs.
    let cef_args = Args::new();
    let main_args = cef_args.as_main_args();
    let mut subprocess_app = WorkerApp::new(
        cef_rs_core::RenderBackend::CpuSwiftShader,
        flags::BridgeMode::Required,
        PumpSignal::new(),
        Vec::new(),
    );
    let sub_exit = execute_process(
        Some(main_args),
        Some(&mut subprocess_app),
        std::ptr::null_mut(),
    );
    if sub_exit >= 0 {
        std::process::exit(sub_exit);
    }

    let args = WorkerArgs::parse();
    if args.mode == WorkerMode::Probe {
        let cef_version = format!(
            "{}.{}.{}",
            cef::sys::CEF_VERSION_MAJOR,
            cef::sys::CEF_VERSION_MINOR,
            cef::sys::CEF_VERSION_PATCH
        );
        println!("{}", serde_json::json!({ "cef_version": cef_version }));
        std::process::exit(0);
    }

    // Guardrail #3: Set FD_CLOEXEC on inherited Unix descriptors BEFORE cef::initialize()
    // so Chromium renderer/GPU subprocesses never inherit parent IPC or memfd descriptors.
    platform::ipc::set_cloexec_fd(args.progress_fd);
    platform::ipc::set_cloexec_fd(args.cmd_fd);
    platform::ipc::set_cloexec_fd(args.shm_fd);

    let channels = match platform::ipc::open_worker_channels(
        args.progress_fd,
        args.cmd_fd,
        args.ipc_addr.as_deref(),
        args.ipc_token.as_deref(),
        args.mode == WorkerMode::Render,
    ) {
        Ok(channels) => channels,
        Err(err) => {
            eprintln!("{}", err.message);
            std::process::exit(err.exit_code as i32);
        }
    };
    let platform::ipc::WorkerChannels {
        progress_writer,
        cmd_reader,
        shutdown: ipc_shutdown,
    } = channels;
    let progress = Arc::new(Mutex::new(ProgressWriter::from_writer_with_shutdown(
        Some(progress_writer),
        ipc_shutdown,
    )));
    let capture = match args.capture_config() {
        Ok(capture) => capture,
        Err(err) => fail_and_exit(&progress, err),
    };
    let cef_major = cef::sys::CEF_VERSION_MAJOR as u32;
    let amd_cef_guard_reason = cef_amd_shared_texture_guard_reason(
        capture.capture_mode,
        cef_major,
        cef_rs_encoder::detect_gpu_vendor_strings(),
    );
    let url = require_arg(
        args.url.clone(),
        "--url",
        "Launch via cef-rs-renderer.",
        &progress,
    );
    let cache_dir = require_arg(
        args.cache_dir.clone(),
        "--cache-dir",
        "Parent must pass unique TempDir.",
        &progress,
    );

    let policy = Arc::new(args.security_policy());
    if let Err(err) = policy.validate_url(&url) {
        fail_and_exit(&progress, err);
    }

    let pump_signal = PumpSignal::new();
    let coordinator = ShutdownCoordinator::new(Arc::clone(&pump_signal));
    let begin_frame_active = capture.begin_frame_mode != BeginFrameMode::Raf;
    coordinator.set_external_begin_frame(begin_frame_active);
    let tab_count = args.effective_tabs();

    let planned_pix_fmt = planned_pixel_format_for_job(
        &capture,
        args.backend.is_gpu(),
        args.width,
        args.height,
        cef_major,
        cef_rs_encoder::detect_gpu_vendor_strings(),
    );

    // Map parent-owned shared memory in multi-tab Render mode.
    let shm: Option<Arc<WorkerShm>> = if args.mode == WorkerMode::Render {
        let slot_count = require_arg(
            args.slot_count,
            "--slot-count",
            "Launch via cef-rs-renderer.",
            &progress,
        );
        match platform::shm::open_for_worker_with_format(
            args.shm_fd,
            args.shm_name.as_deref(),
            slot_count,
            args.width,
            args.height,
            planned_pix_fmt,
        ) {
            Ok(mapped) => Some(Arc::new(mapped)),
            Err(err) => fail_and_exit(&progress, err),
        }
    } else {
        None
    };

    // Spawn non-CEF command reader thread in Render mode (commands dispatched strictly on TID_UI).
    let cmd_queue: Arc<Mutex<VecDeque<WorkerCommand>>> = Arc::new(Mutex::new(VecDeque::new()));
    if args.mode == WorkerMode::Render {
        let reader = cmd_reader.unwrap_or_else(|| {
            fail_and_exit(
                &progress,
                StructuredError::new(
                    ErrorCode::InvalidArguments,
                    "Missing worker command channel for render mode.",
                    "Launch via cef-rs-renderer.",
                    false,
                ),
            )
        });
        spawn_cmd_reader(
            reader,
            Arc::clone(&cmd_queue),
            Arc::clone(&pump_signal),
            Arc::clone(&progress),
        );
    }

    let mut steppers: HashMap<usize, Arc<Mutex<FrameStepper>>> = HashMap::with_capacity(tab_count);
    match args.mode {
        WorkerMode::Render => {
            for tab_id in 0..tab_count {
                let stepper = Arc::new(Mutex::new(FrameStepper::new(
                    tab_id,
                    WorkerMode::Render,
                    args.bridge_mode,
                    args.width,
                    args.height,
                    args.fps,
                    args.total_frames,
                    args.frame_timeout_ms,
                    Vec::new(),
                    Vec::new(),
                    Arc::clone(&pump_signal),
                    Arc::clone(&progress),
                    shm.clone(),
                    None,
                )));
                steppers.insert(tab_id, stepper);
            }
        }
        WorkerMode::Preview => {
            let output = require_arg(
                args.output.clone(),
                "--output",
                "Launch via cef-rs-renderer.",
                &progress,
            );
            let preview_paths = expand_preview_paths(&output, &args.frames);
            let sink: Box<dyn FrameSink> = Box::new(PngSink::new(preview_paths.clone()));
            let encoder =
                BackgroundEncoder::spawn(sink, args.width, args.height, Arc::clone(&pump_signal));
            let stepper = Arc::new(Mutex::new(FrameStepper::new(
                0,
                WorkerMode::Preview,
                args.bridge_mode,
                args.width,
                args.height,
                args.fps,
                args.total_frames,
                args.frame_timeout_ms,
                args.frames.clone(),
                preview_paths,
                Arc::clone(&pump_signal),
                Arc::clone(&progress),
                None,
                Some(encoder),
            )));
            steppers.insert(0, stepper);
        }
        WorkerMode::Probe => unreachable!(),
    }
    for stepper in steppers.values() {
        stepper.lock().unwrap().set_capture_config(capture.clone());
    }

    #[allow(unused_mut)]
    let mut accelerated_context_present = false;
    #[allow(unused_mut)]
    let mut accelerated_caps: Option<ActiveCaptureCaps> = None;
    #[allow(unused_mut)]
    let mut selected_adapter_luid: Option<String> = std::env::var("CEF_RS_ADAPTER_LUID").ok();
    #[allow(unused_mut)]
    let mut selected_drm_node: Option<String> = std::env::var("CEF_RS_DRM_NODE").ok();
    #[cfg(target_os = "windows")]
    if args.mode == WorkerMode::Render
        && capture.capture_mode != CaptureMode::Cpu
        && args.backend.is_gpu()
        && amd_cef_guard_reason.is_none()
    {
        let pix_fmt = if capture.transparent {
            PixelFormat::Bgra8
        } else {
            PixelFormat::Nv12
        };
        match WinD3D11CaptureBackend::new(args.width, args.height, pix_fmt, args.fps) {
            Ok(backend) => {
                if let Some(luid) = backend.adapter_luid_switch() {
                    selected_adapter_luid = Some(luid);
                }
                let backend = Arc::new(Mutex::new(backend));
                let ctx = Arc::new(WinCaptureContext {
                    backend,
                    shm: shm.clone(),
                    config: capture.clone(),
                });
                install_win_capture_context(Arc::clone(&ctx));
                accelerated_context_present = true;
                let _ = ctx;
                accelerated_caps = Some(ActiveCaptureCaps {
                    backend: "win-d3d11".to_string(),
                    pix_fmt,
                    frame_bytes: pix_fmt.frame_bytes(args.width, args.height).unwrap_or(0),
                    begin_frame_active,
                    fallback_reason: None,
                });
            }
            Err(err) => {
                if capture.capture_mode == CaptureMode::Gpu {
                    fail_and_exit(&progress, err);
                } else {
                    accelerated_caps = Some(ActiveCaptureCaps {
                        backend: "cpu-onpaint".to_string(),
                        pix_fmt: PixelFormat::Bgra8,
                        frame_bytes: (args.width as usize)
                            .saturating_mul(args.height as usize)
                            .saturating_mul(4),
                        begin_frame_active,
                        fallback_reason: Some(err.message),
                    });
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    if args.mode == WorkerMode::Render
        && capture.capture_mode != CaptureMode::Cpu
        && args.backend.is_gpu()
        && amd_cef_guard_reason.is_none()
    {
        let pix_fmt = if capture.transparent {
            PixelFormat::Bgra8
        } else {
            PixelFormat::Nv12
        };
        match LinuxDmaBufCaptureBackend::new(args.width, args.height, pix_fmt, args.fps) {
            Ok(backend) => {
                if let Some(node) = backend.drm_render_node() {
                    selected_drm_node = Some(node.to_string());
                }
                let backend = Arc::new(Mutex::new(backend));
                let ctx = Arc::new(LinuxCaptureContext {
                    backend,
                    shm: shm.clone(),
                    config: capture.clone(),
                });
                install_linux_capture_context(Arc::clone(&ctx));
                accelerated_context_present = true;
                let _ = ctx;
                accelerated_caps = Some(ActiveCaptureCaps {
                    backend: "linux-dmabuf".to_string(),
                    pix_fmt,
                    frame_bytes: pix_fmt.frame_bytes(args.width, args.height).unwrap_or(0),
                    begin_frame_active,
                    fallback_reason: None,
                });
            }
            Err(err) => {
                if capture.capture_mode == CaptureMode::Gpu {
                    fail_and_exit(&progress, err);
                } else {
                    accelerated_caps = Some(ActiveCaptureCaps {
                        backend: "cpu-onpaint".to_string(),
                        pix_fmt: PixelFormat::Bgra8,
                        frame_bytes: (args.width as usize)
                            .saturating_mul(args.height as usize)
                            .saturating_mul(4),
                        begin_frame_active,
                        fallback_reason: Some(err.message),
                    });
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    if args.mode == WorkerMode::Render
        && capture.capture_mode != CaptureMode::Cpu
        && args.backend.is_gpu()
        && amd_cef_guard_reason.is_none()
    {
        let pix_fmt = if capture.transparent {
            PixelFormat::Bgra8
        } else {
            PixelFormat::Nv12
        };
        match MacOsIoSurfaceCaptureBackend::new(args.width, args.height, pix_fmt, args.fps) {
            Ok(backend) => {
                let backend = Arc::new(Mutex::new(backend));
                let ctx = Arc::new(MacCaptureContext {
                    backend,
                    shm: shm.clone(),
                    config: capture.clone(),
                });
                install_mac_capture_context(Arc::clone(&ctx));
                accelerated_context_present = true;
                let _ = ctx;
                accelerated_caps = Some(ActiveCaptureCaps {
                    backend: "mac-iosurface".to_string(),
                    pix_fmt,
                    frame_bytes: pix_fmt.frame_bytes(args.width, args.height).unwrap_or(0),
                    begin_frame_active,
                    fallback_reason: None,
                });
            }
            Err(err) => {
                if capture.capture_mode == CaptureMode::Gpu {
                    fail_and_exit(&progress, err);
                } else {
                    accelerated_caps = Some(ActiveCaptureCaps {
                        backend: "cpu-onpaint".to_string(),
                        pix_fmt: PixelFormat::Bgra8,
                        frame_bytes: (args.width as usize)
                            .saturating_mul(args.height as usize)
                            .saturating_mul(4),
                        begin_frame_active,
                        fallback_reason: Some(err.message),
                    });
                }
            }
        }
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    if args.mode == WorkerMode::Render && args.backend.is_gpu() && accelerated_caps.is_none() {
        if let Some(mut caps) = cef_amd_guard_fallback_caps(
            args.width,
            args.height,
            cef_major,
            cef_rs_encoder::detect_gpu_vendor_strings(),
        ) {
            caps.pix_fmt = planned_pix_fmt;
            caps.frame_bytes = planned_pix_fmt
                .frame_bytes(args.width, args.height)
                .unwrap_or(0);
            caps.begin_frame_active = begin_frame_active;
            if let Some(reason) = &caps.fallback_reason {
                eprintln!("[cef-rs] {reason}");
            }
            accelerated_caps = Some(caps);
        } else if let Some(reason) = amd_cef_guard_reason {
            eprintln!("[cef-rs] {reason}");
        }
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    if capture.capture_mode == CaptureMode::Gpu && !accelerated_context_present {
        let reason = accelerated_caps
            .as_ref()
            .and_then(|c| c.fallback_reason.clone())
            .unwrap_or_else(|| "no GPU capture backend probe succeeded on this host.".to_string());
        fail_and_exit(
            &progress,
            StructuredError::new(
                ErrorCode::InvalidArguments,
                format!("--capture-mode gpu requested, but GPU capture backend is unavailable: {reason}"),
                "Use --capture-mode auto or cpu, or run on a host with a supported GPU capture backend.",
                false,
            ),
        );
    }

    // In `--capture-mode auto`, if the pre-CEF GPU capture probe fell back to `cpu-onpaint`
    // (`Bgra8`) while parent/worker SHM was planned for `Nv12`, report `WorkerReady` immediately
    // and exit cleanly without paying `cef::initialize()` cost so the parent orchestrator can
    // restart in `CaptureMode::Cpu` with matching `Bgra8` SHM and FFmpeg pipes.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    if args.mode == WorkerMode::Render && capture.capture_mode == CaptureMode::Auto {
        if let Some(caps) = &accelerated_caps {
            if caps.pix_fmt != planned_pix_fmt {
                let mut guard = progress.lock().unwrap();
                guard.send(&WorkerMessage::WorkerReady {
                    tabs: tab_count,
                    protocol_version: WORKER_PROTOCOL_VERSION,
                    caps: caps.clone(),
                });
                guard.shutdown();
                drop(guard);
                std::process::exit(0);
            }
        }
    }

    let extra_switches = flags::gpu_adapter_switches_for_backend(
        args.backend,
        selected_adapter_luid.as_deref(),
        selected_drm_node.as_deref(),
    );
    let mut cef_app = WorkerApp::new(
        args.backend,
        args.bridge_mode,
        Arc::clone(&pump_signal),
        extra_switches,
    );
    let locales_dir = args.cef_dir.join("locales");
    let log_file = cache_dir.join("cef.log");

    let settings = Settings {
        windowless_rendering_enabled: 1,
        no_sandbox: 1,
        root_cache_path: CefString::from(cache_dir.to_string_lossy().as_ref()),
        resources_dir_path: CefString::from(args.cef_dir.to_string_lossy().as_ref()),
        locales_dir_path: CefString::from(locales_dir.to_string_lossy().as_ref()),
        log_severity: LogSeverity::WARNING,
        log_file: CefString::from(log_file.to_string_lossy().as_ref()),
        multi_threaded_message_loop: 0,
        // Guardrail #4: external_message_pump = 1 is mandatory for OnScheduleMessagePumpWork.
        external_message_pump: 1,
        ..Default::default()
    };

    if initialize(
        Some(main_args),
        Some(&settings),
        Some(&mut cef_app),
        std::ptr::null_mut(),
    ) == 0
    {
        fail_and_exit(
            &progress,
            StructuredError::new(
                ErrorCode::CefNotFound,
                "cef::initialize() returned 0; failed to initialize CEF.",
                "Run `cef-rs-renderer doctor --cef-dir <path>` to inspect missing shared libraries.",
                false,
            ),
        );
    }

    let shared_texture_enabled = accelerated_context_present as i32;
    let external_begin_frame_enabled = i32::from(begin_frame_active);
    let windowless_frame_rate: std::os::raw::c_int = 60;
    let viewport_height = args.height
        + match args.bridge_mode {
            flags::BridgeMode::Required => 2,
            flags::BridgeMode::None => 0,
        };
    let verbose_diag = std::env::var_os("RUST_LOG").is_some()
        || std::env::var("CEF_RS_VERBOSE")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "debug"
                )
            })
            .unwrap_or(false);
    if verbose_diag {
        let active_flags: Vec<String> = flags::chromium_switches_for_backend(args.backend)
            .into_iter()
            .map(|(name, value)| match value {
                Some(v) => format!("--{name}={v}"),
                None => format!("--{name}"),
            })
            .collect();
        eprintln!(
            "[cef-rs-worker] view_rect={}x{} (logical {}x{}, sentinel rows {}) shared_texture_enabled={} external_begin_frame_enabled={} windowless_frame_rate={} backend={} gpu_flags={}",
            args.width,
            viewport_height,
            args.width,
            args.height,
            viewport_height.saturating_sub(args.height),
            shared_texture_enabled,
            external_begin_frame_enabled,
            windowless_frame_rate,
            args.backend.wire_name(),
            active_flags.join(" ")
        );
    }
    let window_info = WindowInfo {
        windowless_rendering_enabled: 1,
        external_begin_frame_enabled,
        shared_texture_enabled,
        ..Default::default()
    };
    let mut browser_settings = BrowserSettings {
        windowless_frame_rate,
        ..Default::default()
    };
    if capture.transparent {
        browser_settings.background_color = 0x0000_0000;
    }

    let cef_url = CefString::from(url.as_str());
    let mut clients: Vec<cef::Client> = Vec::with_capacity(tab_count);
    let mut browsers: HashMap<usize, Browser> = HashMap::with_capacity(tab_count);
    let mut init_failed: Option<StructuredError> = None;

    for tab_id in 0..tab_count {
        let mut client = WorkerClient::new(
            Arc::clone(&steppers[&tab_id]),
            Arc::clone(&policy),
            Arc::clone(&coordinator),
        );
        if let Some(browser) = browser_host_create_browser_sync(
            Some(&window_info),
            Some(&mut client),
            Some(&cef_url),
            Some(&browser_settings),
            None,
            None,
        ) {
            if let Some(host) = browser.host() {
                host.was_resized();
            }
            browsers.insert(tab_id, browser);
            clients.push(client);
        } else {
            init_failed = Some(StructuredError::new(
                ErrorCode::InternalError,
                format!("browser_host_create_browser_sync returned None for tab {tab_id}."),
                "Reduce --workers or inspect CEF logs.",
                true,
            ));
            break;
        }
    }

    // Safeguard #3: Track OnBeforeClose ONLY for browsers that were actually created.
    let expected_closes = browsers.len();
    let mut close_initiated = false;
    let mut shutdown_started_at: Option<Instant> = None;

    if let Some(err) = &init_failed {
        progress
            .lock()
            .unwrap()
            .send(&WorkerMessage::Error(err.clone()));
        coordinator.request_shutdown();
    } else if args.mode == WorkerMode::Render {
        let backend_name = steppers
            .values()
            .next()
            .map(|stepper| stepper.lock().unwrap().capture_backend.name())
            .unwrap_or_else(|| capture.effective_backend_name());
        #[allow(unused_mut)]
        let mut caps = ActiveCaptureCaps {
            backend: backend_name.to_string(),
            pix_fmt: planned_pix_fmt,
            frame_bytes: planned_pix_fmt
                .frame_bytes(args.width, args.height)
                .unwrap_or(0),
            begin_frame_active,
            fallback_reason: capture.fallback_reason(),
        };
        if let Some(accel_caps) = accelerated_caps {
            caps = accel_caps;
        }
        progress.lock().unwrap().send(&WorkerMessage::WorkerReady {
            tabs: tab_count,
            protocol_version: WORKER_PROTOCOL_VERSION,
            caps,
        });
    }

    // Event-driven low-latency multi-tab TID_UI message pump loop.
    let mut any_active = false;
    while coordinator.closed_count() < expected_closes {
        if let Some(started) = shutdown_started_at {
            if started.elapsed() >= TEARDOWN_FALLBACK_TIMEOUT {
                break;
            }
        }

        let max_sleep = if any_active || close_initiated {
            Duration::from_millis(8)
        } else {
            Duration::from_millis(16)
        };

        {
            let mut guard = pump_signal.state.lock().unwrap();
            if !guard.shutdown_requested && cmd_queue.lock().unwrap().is_empty() {
                let now = Instant::now();
                let wait_for = match guard.next_work_at {
                    // Honor the CEF-scheduled deadline (bounded by schedule_work's clamp) so the
                    // pump does not poll every fallback tick while a later deadline is pending.
                    Some(next_wake) => next_wake
                        .saturating_duration_since(now)
                        .min(PUMP_SCHEDULED_MAX_WAIT),
                    None => max_sleep,
                };
                if wait_for > Duration::ZERO {
                    let (g, _) = pump_signal.condvar.wait_timeout(guard, wait_for).unwrap();
                    guard = g;
                }
                // Only consume the deadline once it is actually due; a spurious wakeup or an
                // early notification must not discard a still-pending scheduled wake.
                if guard.next_work_at.is_some_and(|t| t <= Instant::now()) {
                    guard.next_work_at = None;
                }
            }
        }

        do_message_loop_work();

        // Drain parent commands strictly on TID_UI.
        loop {
            let next_cmd = cmd_queue.lock().unwrap().pop_front();
            let Some(cmd) = next_cmd else { break };
            match cmd {
                WorkerCommand::AssignFrame {
                    tab_id,
                    frame,
                    slot_id,
                } => {
                    if !close_initiated {
                        if let Some(stepper) = steppers.get(&tab_id) {
                            let action = stepper.lock().unwrap().assign_frame(frame, slot_id);
                            dispatch_action(browsers.get_mut(&tab_id), action, &coordinator);
                        }
                    }
                }
                WorkerCommand::Shutdown => {
                    coordinator.request_shutdown();
                }
            }
        }

        // Tick all tabs for periodic retries and per-state timeouts, tracking active state
        // for the next wait budget without a second pass over the steppers.
        any_active = false;
        if !close_initiated {
            for (&tab_id, stepper) in &steppers {
                let (action, active) = {
                    let mut guard = stepper.lock().unwrap();
                    let action = guard.tick();
                    (action, guard.is_active_frame())
                };
                if active {
                    any_active = true;
                }
                dispatch_action(browsers.get_mut(&tab_id), action, &coordinator);
            }
        }

        // Initiate clean close of all created browsers once shutdown is requested.
        if coordinator.is_shutdown_requested() && !close_initiated {
            close_initiated = true;
            shutdown_started_at = Some(Instant::now());
            for stepper in steppers.values() {
                let mut guard = stepper.lock().unwrap();
                guard.mark_closing();
            }
            for browser in browsers.values_mut() {
                if let Some(host) = browser.host() {
                    host.close_browser(1);
                }
            }
        }
    }

    // Guardrail #5: Drop all Browser/Client handles strictly BEFORE cef::shutdown().
    // Background PNG encoding overlaps browser teardown and cef::shutdown(), and `Completed` is
    // emitted immediately before `std::process::exit` so the parent never waits on CEF shutdown
    // after receiving `Completed`.
    drop(browsers);
    drop(clients);
    shutdown();

    if args.mode == WorkerMode::Preview && close_initiated {
        for tab_id in 0..tab_count {
            if let Some(stepper) = steppers.get(&tab_id) {
                let _ = stepper.lock().unwrap().finalize_preview_encoder();
            }
        }
    }

    let exit_code = init_failed
        .as_ref()
        .map(|e| e.exit_code as i32)
        .or_else(|| {
            (0..tab_count)
                .filter_map(|tab_id| steppers.get(&tab_id))
                .find_map(|s| {
                    s.lock()
                        .unwrap()
                        .fatal_error
                        .as_ref()
                        .map(|e| e.code.exit_code() as i32)
                })
        })
        .unwrap_or(0);
    // Flush the progress/IPC writer and shut down the Windows TCP socket cleanly (FIN, not RST)
    // before std::process::exit skips normal destructors.
    progress.lock().unwrap().shutdown();
    std::process::exit(exit_code);
}
