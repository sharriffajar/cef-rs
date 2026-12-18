mod app;
mod client;
mod flags;
mod shm;
mod stepper;

use app::WorkerApp;
use cef::{
    args::Args, browser_host_create_browser_sync, do_message_loop_work, execute_process,
    initialize, shutdown, Browser, BrowserSettings, CefString, ImplBrowser, ImplBrowserHost,
    LogSeverity, Settings, WindowInfo,
};
use cef_rs_core::{
    expand_preview_paths, ErrorCode, FrameSink, StructuredError, WorkerCommand, WorkerMessage,
    WORKER_PROTOCOL_VERSION,
};
use cef_rs_encoder::PngSink;
use clap::Parser;
use client::{dispatch_action, ShutdownCoordinator, WorkerClient};
use flags::{WorkerArgs, WorkerMode};
use shm::WorkerShm;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::fd::FromRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use stepper::{BackgroundEncoder, FrameStepper, ProgressWriter, PumpSignal};

const TEARDOWN_FALLBACK_TIMEOUT: Duration = Duration::from_secs(5);

fn fail_and_exit(progress: &Arc<Mutex<ProgressWriter>>, err: StructuredError) -> ! {
    let code = err.exit_code as i32;
    progress.lock().unwrap().send(&WorkerMessage::Error(err));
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

fn set_cloexec(fd: Option<i32>) {
    if let Some(raw) = fd {
        if raw >= 0 {
            unsafe {
                libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
    }
}

/// Spawns a dedicated reader thread on `--cmd-fd` that ONLY parses `WorkerCommand` NDJSON lines,
/// pushes them into `cmd_queue`, and wakes `TID_UI` via `pump_signal.schedule_work(0)`.
/// CEF APIs are NEVER invoked from this thread.
fn spawn_cmd_reader(
    cmd_fd: i32,
    cmd_queue: Arc<Mutex<VecDeque<WorkerCommand>>>,
    pump_signal: Arc<PumpSignal>,
    progress: Arc<Mutex<ProgressWriter>>,
) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(unsafe { File::from_raw_fd(cmd_fd) });
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    cmd_queue.lock().unwrap().push_back(WorkerCommand::Shutdown);
                    pump_signal.schedule_work(0);
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim();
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
                Err(_) => {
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

    // Guardrail #3: Set FD_CLOEXEC on progress_fd, cmd_fd, and shm_fd BEFORE cef::initialize()
    // so Chromium renderer/GPU subprocesses never inherit parent IPC or memfd descriptors.
    set_cloexec(args.progress_fd);
    set_cloexec(args.cmd_fd);
    set_cloexec(args.shm_fd);

    let progress = Arc::new(Mutex::new(ProgressWriter::from_raw_fd(args.progress_fd)));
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
    let tab_count = args.effective_tabs();

    // Map parent-owned memfd in multi-tab Render mode (fstat validated before mmap).
    let shm: Option<Arc<WorkerShm>> = if args.mode == WorkerMode::Render {
        let shm_fd = require_arg(
            args.shm_fd,
            "--shm-fd",
            "Launch via cef-rs-renderer.",
            &progress,
        );
        let slot_count = require_arg(
            args.slot_count,
            "--slot-count",
            "Launch via cef-rs-renderer.",
            &progress,
        );
        match WorkerShm::from_raw_fd(shm_fd, slot_count, args.width, args.height) {
            Ok(mapped) => Some(Arc::new(mapped)),
            Err(err) => fail_and_exit(&progress, err),
        }
    } else {
        None
    };

    // Spawn non-CEF cmd-fd reader thread in Render mode (commands dispatched strictly on TID_UI).
    let cmd_queue: Arc<Mutex<VecDeque<WorkerCommand>>> = Arc::new(Mutex::new(VecDeque::new()));
    if args.mode == WorkerMode::Render {
        let cmd_fd = require_arg(
            args.cmd_fd,
            "--cmd-fd",
            "Launch via cef-rs-renderer.",
            &progress,
        );
        spawn_cmd_reader(
            cmd_fd,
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

    let mut cef_app = WorkerApp::new(args.backend, args.bridge_mode, Arc::clone(&pump_signal));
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

    let window_info = WindowInfo {
        windowless_rendering_enabled: 1,
        external_begin_frame_enabled: 1,
        shared_texture_enabled: 0,
        ..Default::default()
    };
    let browser_settings = BrowserSettings {
        windowless_frame_rate: 240,
        ..Default::default()
    };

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
        progress.lock().unwrap().send(&WorkerMessage::WorkerReady {
            tabs: tab_count,
            protocol_version: WORKER_PROTOCOL_VERSION,
        });
    }

    // Event-driven low-latency multi-tab TID_UI message pump loop.
    while coordinator.closed_count() < expected_closes {
        if let Some(started) = shutdown_started_at {
            if started.elapsed() >= TEARDOWN_FALLBACK_TIMEOUT {
                break;
            }
        }

        let any_active = steppers
            .values()
            .any(|s| s.lock().unwrap().is_active_frame());
        let max_sleep = if any_active || close_initiated {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(8)
        };

        {
            let mut guard = pump_signal.state.lock().unwrap();
            if !guard.shutdown_requested && cmd_queue.lock().unwrap().is_empty() {
                let now = Instant::now();
                let next_wake = guard.next_work_at.unwrap_or(now + max_sleep);
                if next_wake > now {
                    let wait_for = next_wake.saturating_duration_since(now).min(max_sleep);
                    let (g, _) = pump_signal.condvar.wait_timeout(guard, wait_for).unwrap();
                    guard = g;
                }
                guard.next_work_at = None;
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

        // Tick all tabs for periodic retries and per-state timeouts.
        if !close_initiated {
            for (&tab_id, stepper) in &steppers {
                let action = stepper.lock().unwrap().tick();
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
                if args.mode == WorkerMode::Preview {
                    let _ = guard.finalize_preview_encoder();
                }
            }
            for browser in browsers.values_mut() {
                if let Some(host) = browser.host() {
                    host.close_browser(1);
                }
            }
        }
    }

    // Guardrail #5: Drop all Browser/Client handles strictly BEFORE cef::shutdown().
    drop(browsers);
    drop(clients);
    shutdown();

    let exit_code = init_failed
        .as_ref()
        .map(|e| e.exit_code as i32)
        .or_else(|| {
            steppers.values().find_map(|s| {
                s.lock()
                    .unwrap()
                    .fatal_error
                    .as_ref()
                    .map(|e| e.exit_code as i32)
            })
        })
        .unwrap_or(0);
    std::process::exit(exit_code);
}
