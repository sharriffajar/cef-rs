#[cfg(target_os = "windows")]
use crate::platform::capture::win_d3d11::WinD3D11CaptureBackend;
#[cfg(target_os = "windows")]
use crate::platform::capture::CaptureConfig;
#[cfg(target_os = "windows")]
use crate::shm::WorkerShm;
use crate::stepper::{FrameStepper, PumpSignal, StepperAction};
use cef::{
    rc::Rc, wrap_client, wrap_display_handler, wrap_life_span_handler, wrap_load_handler,
    wrap_render_handler, wrap_request_handler, wrap_resource_request_handler, Browser, CefString,
    Client, DisplayHandler, Errorcode, Frame, ImplBrowser, ImplBrowserHost, ImplClient,
    ImplDisplayHandler, ImplFrame, ImplLifeSpanHandler, ImplLoadHandler, ImplRenderHandler,
    ImplRequest, ImplRequestHandler, ImplResourceRequestHandler, LifeSpanHandler, LoadHandler,
    LogSeverity, PaintElementType, Rect, RenderHandler, Request, RequestHandler,
    ResourceRequestHandler, ReturnValue, ScreenInfo, WrapClient, WrapDisplayHandler,
    WrapLifeSpanHandler, WrapLoadHandler, WrapRenderHandler, WrapRequestHandler,
    WrapResourceRequestHandler,
};
use cef_rs_core::SecurityPolicy;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "windows")]
pub struct WinCaptureContext {
    pub backend: Arc<Mutex<WinD3D11CaptureBackend>>,
    pub shm: Option<Arc<WorkerShm>>,
    pub config: CaptureConfig,
}

#[cfg(target_os = "windows")]
static WIN_CAPTURE_CONTEXT: std::sync::OnceLock<Arc<WinCaptureContext>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
pub fn install_win_capture_context(ctx: Arc<WinCaptureContext>) {
    let _ = WIN_CAPTURE_CONTEXT.set(ctx);
}

#[cfg(target_os = "windows")]
fn win_capture_context() -> Option<&'static Arc<WinCaptureContext>> {
    WIN_CAPTURE_CONTEXT.get()
}

#[cfg(target_os = "linux")]
use crate::platform::capture::linux_dmabuf::LinuxDmaBufCaptureBackend;
#[cfg(target_os = "linux")]
use crate::platform::capture::CaptureConfig as LinuxCaptureConfig;
#[cfg(target_os = "linux")]
use crate::shm::WorkerShm as LinuxWorkerShm;

#[cfg(target_os = "linux")]
pub struct LinuxCaptureContext {
    pub backend: Arc<Mutex<LinuxDmaBufCaptureBackend>>,
    pub shm: Option<Arc<LinuxWorkerShm>>,
    pub config: LinuxCaptureConfig,
}

#[cfg(target_os = "linux")]
static LINUX_CAPTURE_CONTEXT: std::sync::OnceLock<Arc<LinuxCaptureContext>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
pub fn install_linux_capture_context(ctx: Arc<LinuxCaptureContext>) {
    let _ = LINUX_CAPTURE_CONTEXT.set(ctx);
}

#[cfg(target_os = "linux")]
fn linux_capture_context() -> Option<&'static Arc<LinuxCaptureContext>> {
    LINUX_CAPTURE_CONTEXT.get()
}

#[cfg(target_os = "macos")]
use crate::platform::capture::macos_iosurface::MacOsIoSurfaceCaptureBackend;
#[cfg(target_os = "macos")]
use crate::platform::capture::CaptureConfig as MacCaptureConfig;
#[cfg(target_os = "macos")]
use crate::shm::WorkerShm as MacWorkerShm;

#[cfg(target_os = "macos")]
pub struct MacCaptureContext {
    pub backend: Arc<Mutex<MacOsIoSurfaceCaptureBackend>>,
    pub shm: Option<Arc<MacWorkerShm>>,
    pub config: MacCaptureConfig,
}

#[cfg(target_os = "macos")]
static MAC_CAPTURE_CONTEXT: std::sync::OnceLock<Arc<MacCaptureContext>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
pub fn install_mac_capture_context(ctx: Arc<MacCaptureContext>) {
    let _ = MAC_CAPTURE_CONTEXT.set(ctx);
}

#[cfg(target_os = "macos")]
fn mac_capture_context() -> Option<&'static Arc<MacCaptureContext>> {
    MAC_CAPTURE_CONTEXT.get()
}

pub struct ShutdownCoordinator {
    pub shutdown_requested: AtomicBool,
    pub closed_tabs: AtomicUsize,
    pub external_begin_frame: AtomicBool,
    pub pump_signal: Arc<PumpSignal>,
}

impl ShutdownCoordinator {
    pub fn new(pump_signal: Arc<PumpSignal>) -> Arc<Self> {
        Arc::new(Self {
            shutdown_requested: AtomicBool::new(false),
            closed_tabs: AtomicUsize::new(0),
            external_begin_frame: AtomicBool::new(true),
            pump_signal,
        })
    }

    pub fn set_external_begin_frame(&self, enabled: bool) {
        self.external_begin_frame.store(enabled, Ordering::Release);
    }

    pub fn external_begin_frame(&self) -> bool {
        self.external_begin_frame.load(Ordering::Acquire)
    }

    pub fn request_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
        self.pump_signal.request_shutdown();
    }

    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::SeqCst)
    }

    pub fn on_tab_closed(&self) {
        self.closed_tabs.fetch_add(1, Ordering::SeqCst);
        self.pump_signal.schedule_work(0);
    }

    pub fn closed_count(&self) -> usize {
        self.closed_tabs.load(Ordering::SeqCst)
    }
}

/// Resolves `(invalidate_view, send_external_begin_frame)` for paint-related stepper actions
/// under either `BeginFrameMode::External`/`Auto` (`external_begin_frame == true`) or
/// `BeginFrameMode::Raf` (`external_begin_frame == false`).
pub fn resolve_paint_dispatch(action: &StepperAction, external_begin_frame: bool) -> (bool, bool) {
    match action {
        StepperAction::CommitBeginFrame => (false, external_begin_frame),
        StepperAction::TriggerPaint => (!external_begin_frame, external_begin_frame),
        StepperAction::FallbackInvalidate => (true, external_begin_frame),
        _ => (false, false),
    }
}

pub fn dispatch_action(
    browser: Option<&mut Browser>,
    action: StepperAction,
    coordinator: &ShutdownCoordinator,
) {
    match action {
        StepperAction::None => {}
        StepperAction::SeekFrame {
            frame,
            fps,
            total_frames,
        } => {
            if let Some(main_frame) = browser.and_then(|b| b.main_frame()) {
                let js = match total_frames {
                    Some(total) => format!(
                        "window.__RENDER_BRIDGE__ && window.__RENDER_BRIDGE__.seekFrame({frame}, {fps}, {total});"
                    ),
                    None => format!(
                        "window.__RENDER_BRIDGE__ && window.__RENDER_BRIDGE__.seekFrame({frame}, {fps}, null);"
                    ),
                };
                let code = CefString::from(js.as_str());
                let url = CefString::from("cef-rs://seek");
                main_frame.execute_java_script(Some(&code), Some(&url), 0);
            }
        }
        StepperAction::CommitBeginFrame
        | StepperAction::TriggerPaint
        | StepperAction::FallbackInvalidate => {
            if let Some(host) = browser.and_then(|b| b.host()) {
                let (invalidate_view, send_external) =
                    resolve_paint_dispatch(&action, coordinator.external_begin_frame());
                if invalidate_view {
                    host.invalidate(PaintElementType::VIEW);
                }
                if send_external {
                    host.send_external_begin_frame();
                }
            }
        }
        StepperAction::FinishAndClose | StepperAction::AbortAll => {
            coordinator.request_shutdown();
        }
    }
}

wrap_client! {
    pub struct WorkerClient {
        stepper: Arc<Mutex<FrameStepper>>,
        policy: Arc<SecurityPolicy>,
        coordinator: Arc<ShutdownCoordinator>,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(WorkerRenderHandler::new(Arc::clone(&self.stepper), Arc::clone(&self.coordinator)))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(WorkerLifeSpanHandler::new(Arc::clone(&self.coordinator)))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(WorkerLoadHandler::new(Arc::clone(&self.stepper), Arc::clone(&self.coordinator)))
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(WorkerDisplayHandler::new(Arc::clone(&self.stepper), Arc::clone(&self.coordinator)))
        }
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(WorkerRequestHandler::new(Arc::clone(&self.policy)))
        }
    }
}

wrap_render_handler! {
    pub struct WorkerRenderHandler {
        stepper: Arc<Mutex<FrameStepper>>,
        coordinator: Arc<ShutdownCoordinator>,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(r) = rect {
                let s = self.stepper.lock().unwrap();
                *r = Rect {
                    x: 0,
                    y: 0,
                    width: s.width as i32,
                    height: s.paint_height() as i32,
                };
            }
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, screen_info: Option<&mut ScreenInfo>) -> i32 {
            let Some(info) = screen_info else { return 0 };
            let s = self.stepper.lock().unwrap();
            let bounds = Rect {
                x: 0,
                y: 0,
                width: s.width as i32,
                height: s.paint_height() as i32,
            };
            info.device_scale_factor = 1.0;
            info.rect = bounds.clone();
            info.available_rect = bounds;
            1
        }

        fn on_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: i32,
            height: i32,
        ) {
            if type_ != PaintElementType::VIEW || buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let slice = unsafe { std::slice::from_raw_parts(buffer, (width as usize) * (height as usize) * 4) };
            let action = self.stepper.lock().unwrap().on_paint(width as u32, height as u32, slice);
            dispatch_action(browser, action, &self.coordinator);
        }

        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        fn on_accelerated_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            info: Option<&cef::AcceleratedPaintInfo>,
        ) {
            if type_ != PaintElementType::VIEW {
                return;
            }
            let Some(info) = info else { return; };
            let pending = self.stepper.lock().unwrap().pending_accelerated_paint();
            let Some((tab_id, frame, shm_slot)) = pending else {
                return;
            };
            let token = crate::platform::capture::frame_sentinel_token_for(frame);
            let stepper = Arc::clone(&self.stepper);
            let ready_stepper = Arc::clone(&self.stepper);
            let on_ready = Arc::new(move |p: crate::platform::capture::PendingGpuFrame| {
                ready_stepper
                    .lock()
                    .unwrap()
                    .complete_accelerated_frame(p.frame, p.slot_id);
            });
            let on_stale = Arc::new(move |p: crate::platform::capture::PendingGpuFrame| {
                stepper.lock().unwrap().on_accelerated_stale(p.frame);
            });
            let submit_result: Option<cef_rs_core::RenderResult<_>> = {
                #[cfg(target_os = "windows")]
                {
                    win_capture_context().map(|ctx| {
                        let mut backend = ctx.backend.lock().unwrap();
                        backend.begin_accelerated_frame(
                            tab_id,
                            frame,
                            shm_slot,
                            token,
                            ctx.shm.clone(),
                            ctx.config.clone(),
                            Some(on_ready),
                            Some(on_stale),
                        );
                        backend.submit_accelerated_paint(info)
                    })
                }
                #[cfg(target_os = "linux")]
                {
                    linux_capture_context().map(|ctx| {
                        let mut backend = ctx.backend.lock().unwrap();
                        backend.begin_accelerated_frame(
                            tab_id,
                            frame,
                            shm_slot,
                            token,
                            ctx.shm.clone(),
                            ctx.config.clone(),
                            Some(on_ready),
                            Some(on_stale),
                        );
                        backend.submit_accelerated_paint(info)
                    })
                }
                #[cfg(target_os = "macos")]
                {
                    mac_capture_context().map(|ctx| {
                        let mut backend = ctx.backend.lock().unwrap();
                        backend.begin_accelerated_frame(
                            tab_id,
                            frame,
                            shm_slot,
                            token,
                            ctx.shm.clone(),
                            ctx.config.clone(),
                            Some(on_ready),
                            Some(on_stale),
                        );
                        backend.submit_accelerated_paint(info)
                    })
                }
            };
            match submit_result {
                Some(Ok(_)) => {
                    self.stepper
                        .lock()
                        .unwrap()
                        .notify_accelerated_sentinel_verified();
                }
                Some(Err(err)) => {
                    let action = self
                        .stepper
                        .lock()
                        .unwrap()
                        .on_accelerated_submit_error(frame, err);
                    dispatch_action(browser, action, &self.coordinator);
                }
                None => {}
            }
        }
    }
}

wrap_life_span_handler! {
    pub struct WorkerLifeSpanHandler {
        coordinator: Arc<ShutdownCoordinator>,
    }

    impl LifeSpanHandler {
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            self.coordinator.on_tab_closed();
        }
    }
}

wrap_load_handler! {
    pub struct WorkerLoadHandler {
        stepper: Arc<Mutex<FrameStepper>>,
        coordinator: Arc<ShutdownCoordinator>,
    }

    impl LoadHandler {
        fn on_load_end(&self, browser: Option<&mut Browser>, frame: Option<&mut Frame>, _status: i32) {
            if frame.is_some_and(|f| f.is_main() != 0) {
                let action = self.stepper.lock().unwrap().on_load_end();
                dispatch_action(browser, action, &self.coordinator);
            }
        }

        fn on_load_error(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            _failed_url: Option<&CefString>,
        ) {
            if frame.is_some_and(|f| f.is_main() != 0) && error_code != Errorcode::ABORTED {
                let text = error_text.map_or_else(|| format!("{error_code:?}"), |s| s.to_string());
                let action = self.stepper.lock().unwrap().on_load_error(&text);
                dispatch_action(browser, action, &self.coordinator);
            }
        }
    }
}

wrap_display_handler! {
    pub struct WorkerDisplayHandler {
        stepper: Arc<Mutex<FrameStepper>>,
        coordinator: Arc<ShutdownCoordinator>,
    }

    impl DisplayHandler {
        fn on_console_message(
            &self,
            browser: Option<&mut Browser>,
            level: LogSeverity,
            message: Option<&CefString>,
            _source: Option<&CefString>,
            _line: i32,
        ) -> i32 {
            let text = message.map(|m| m.to_string()).unwrap_or_default();
            let is_error = matches!(level, LogSeverity::ERROR | LogSeverity::FATAL);
            let (intercepted, action) = self.stepper.lock().unwrap().on_console_message(is_error, &text);
            dispatch_action(browser, action, &self.coordinator);
            i32::from(intercepted)
        }
    }
}

wrap_request_handler! {
    pub struct WorkerRequestHandler {
        policy: Arc<SecurityPolicy>,
    }

    impl RequestHandler {
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _user_gesture: i32,
            _is_redirect: i32,
        ) -> i32 {
            if let Some(req) = request {
                if self.policy.validate_url(&CefString::from(&req.url()).to_string()).is_err() {
                    return 1;
                }
            }
            0
        }

        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _is_navigation: i32,
            _is_download: i32,
            _request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut i32>,
        ) -> Option<ResourceRequestHandler> {
            Some(WorkerResourceRequestHandler::new(Arc::clone(&self.policy)))
        }
    }
}

wrap_resource_request_handler! {
    pub struct WorkerResourceRequestHandler {
        policy: Arc<SecurityPolicy>,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut cef::Callback>,
        ) -> ReturnValue {
            if let Some(req) = request {
                if self.policy.validate_url(&CefString::from(&req.url()).to_string()).is_err() {
                    return ReturnValue::CANCEL;
                }
            }
            ReturnValue::CONTINUE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_frame_mode_dispatch_respects_external_and_raf_modes() {
        // External / Auto mode: drives Chromium via SendExternalBeginFrame (and invalidates first
        // on FallbackInvalidate).
        assert_eq!(
            resolve_paint_dispatch(&StepperAction::CommitBeginFrame, true),
            (false, true)
        );
        assert_eq!(
            resolve_paint_dispatch(&StepperAction::TriggerPaint, true),
            (false, true)
        );
        assert_eq!(
            resolve_paint_dispatch(&StepperAction::FallbackInvalidate, true),
            (true, true)
        );

        // Raf mode (`external_begin_frame_enabled = 0`): never calls send_external_begin_frame,
        // relying on Chromium's internal scheduler + view invalidation to trigger OnPaint.
        assert_eq!(
            resolve_paint_dispatch(&StepperAction::CommitBeginFrame, false),
            (false, false)
        );
        assert_eq!(
            resolve_paint_dispatch(&StepperAction::TriggerPaint, false),
            (true, false)
        );
        assert_eq!(
            resolve_paint_dispatch(&StepperAction::FallbackInvalidate, false),
            (true, false)
        );
        assert_eq!(
            resolve_paint_dispatch(&StepperAction::None, false),
            (false, false)
        );
    }
}
