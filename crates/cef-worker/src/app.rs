use crate::flags::{chromium_switches_for_backend, BridgeMode, NO_BRIDGE_CHILD_SWITCH};
use crate::stepper::PumpSignal;
use cef::{
    rc::Rc, wrap_app, wrap_browser_process_handler, wrap_render_process_handler, App, Browser,
    BrowserProcessHandler, CefString, CommandLine, Frame, ImplApp, ImplBrowserProcessHandler,
    ImplCommandLine, ImplFrame, ImplRenderProcessHandler, RenderProcessHandler, V8Context, WrapApp,
    WrapBrowserProcessHandler, WrapRenderProcessHandler,
};
use cef_rs_core::RenderBackend;
use std::sync::Arc;

pub const RENDER_BRIDGE_JS: &str = include_str!("../../../js-bridge/render-bridge.js");

wrap_app! {
    pub struct WorkerApp {
        backend: RenderBackend,
        bridge_mode: BridgeMode,
        pump_signal: Arc<PumpSignal>,
        extra_switches: Vec<(&'static str, String)>,
    }

    impl App {
        fn on_before_command_line_processing(&self, _process_type: Option<&CefString>, command_line: Option<&mut CommandLine>) {
            let Some(cmd) = command_line else { return };
            for (name, value) in chromium_switches_for_backend(self.backend) {
                let key = CefString::from(name);
                match value {
                    Some(val) => {
                        let val_str = CefString::from(val);
                        cmd.append_switch_with_value(Some(&key), Some(&val_str));
                    }
                    None => cmd.append_switch(Some(&key)),
                }
            }
            for (name, value) in &self.extra_switches {
                let key = CefString::from(*name);
                let val_str = CefString::from(value.as_str());
                cmd.append_switch_with_value(Some(&key), Some(&val_str));
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(WorkerBrowserProcessHandler::new(self.bridge_mode, Arc::clone(&self.pump_signal)))
        }

        fn render_process_handler(&self) -> Option<RenderProcessHandler> {
            Some(WorkerRenderProcessHandler::new())
        }
    }
}

wrap_browser_process_handler! {
    pub struct WorkerBrowserProcessHandler {
        bridge_mode: BridgeMode,
        pump_signal: Arc<PumpSignal>,
    }

    impl BrowserProcessHandler {
        fn on_schedule_message_pump_work(&self, delay_ms: i64) {
            self.pump_signal.schedule_work(delay_ms);
        }

        fn on_before_child_process_launch(&self, command_line: Option<&mut CommandLine>) {
            if self.bridge_mode == BridgeMode::None {
                if let Some(cmd) = command_line {
                    let switch = CefString::from(NO_BRIDGE_CHILD_SWITCH);
                    cmd.append_switch(Some(&switch));
                }
            }
        }
    }
}

wrap_render_process_handler! {
    pub struct WorkerRenderProcessHandler {}

    impl RenderProcessHandler {
        fn on_context_created(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, _context: Option<&mut V8Context>) {
            if std::env::args().any(|arg| arg.contains(NO_BRIDGE_CHILD_SWITCH)) {
                return;
            }
            if let Some(main_frame) = frame.filter(|f| f.is_main() != 0) {
                let code = CefString::from(RENDER_BRIDGE_JS);
                let url = CefString::from("cef-rs://render-bridge.js");
                main_frame.execute_java_script(Some(&code), Some(&url), 0);
            }
        }
    }
}
