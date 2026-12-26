use crate::job_manager::JobManager;
use crate::tools::{
    handle_cancel_render_job, handle_doctor, handle_get_render_status, handle_list_render_jobs,
    handle_render_frame, handle_start_render_job, DoctorParams, JobIdParams, RenderFrameParams,
    StartRenderJobParams,
};
use cef_rs_core::SecurityPolicy;
use cef_rs_runtime::RuntimeContext;
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
    transport::stdio,
    ServerHandler, ServiceExt,
};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub policy: SecurityPolicy,
    pub cef_dir: Option<PathBuf>,
    pub max_concurrent_jobs: usize,
}

#[derive(Clone)]
pub struct CefRendererMcpServer {
    job_manager: JobManager,
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl CefRendererMcpServer {
    pub fn new(job_manager: JobManager) -> Self {
        Self {
            job_manager,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "Verify CEF, cef-rs-worker, shared libraries, FFmpeg, libx264, and available rendering backends."
    )]
    async fn doctor(&self, Parameters(params): Parameters<DoctorParams>) -> CallToolResult {
        handle_doctor(&self.job_manager, params).await
    }

    #[tool(
        description = "Deterministically render 1 to 64 PNG preview frames from an HTML, CSS, SVG, Canvas, or WebGL2 scene."
    )]
    async fn render_frame(
        &self,
        Parameters(params): Parameters<RenderFrameParams>,
    ) -> CallToolResult {
        handle_render_frame(&self.job_manager, params).await
    }

    #[tool(
        description = "Start an asynchronous parallel multi-worker video render job (MP4 or transparent WebM/MOV/MKV) and return a job handle immediately."
    )]
    async fn start_render_job(
        &self,
        Parameters(params): Parameters<StartRenderJobParams>,
    ) -> CallToolResult {
        handle_start_render_job(&self.job_manager, params).await
    }

    #[tool(
        description = "Poll the current status, progress, FPS, ETA, and any structured error for an asynchronous render job."
    )]
    async fn get_render_status(
        &self,
        Parameters(params): Parameters<JobIdParams>,
    ) -> CallToolResult {
        handle_get_render_status(&self.job_manager, params).await
    }

    #[tool(
        description = "Cancel an active render job and terminate its worker process groups cleanly (idempotent on terminal jobs)."
    )]
    async fn cancel_render_job(
        &self,
        Parameters(params): Parameters<JobIdParams>,
    ) -> CallToolResult {
        handle_cancel_render_job(&self.job_manager, params).await
    }

    #[tool(
        description = "List all active render jobs and up to the last 50 terminal jobs retained in session memory."
    )]
    async fn list_render_jobs(&self) -> CallToolResult {
        handle_list_render_jobs(&self.job_manager).await
    }
}

#[tool_handler]
impl ServerHandler for CefRendererMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "cef-rs-renderer",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Deterministic headless HTML/CSS/SVG/Canvas/WebGL2 renderer. Use doctor to verify environment readiness, render_frame for quick previews, and start_render_job + get_render_status for full MP4 renders.",
            )
    }
}

/// Runs the JSON-RPC 2.0 MCP server over `stdio`, ensuring zero non-RPC bytes on `stdout`
/// and full worker teardown upon `stdin` EOF.
pub async fn run_mcp_stdio_server(config: McpServerConfig) -> Result<(), String> {
    let ctx = RuntimeContext {
        policy: config.policy,
        cef_dir: config.cef_dir,
    };
    let job_manager = JobManager::new(ctx, config.max_concurrent_jobs);
    let server = CefRendererMcpServer::new(job_manager.clone());

    let running = server
        .serve(stdio())
        .await
        .map_err(|err| format!("Failed to initialize MCP stdio transport: {err}"))?;

    let _ = running.waiting().await;

    // Mandatory EOF teardown: terminate all worker process groups and active ffmpeg encoder processes.
    job_manager.shutdown_all().await;
    Ok(())
}
