#![cfg(target_os = "linux")]
use cef_rs_core::{ErrorCode, PreviewJob, RenderBackend, SecurityPolicy};
use cef_rs_mcp::JobManager;
use cef_rs_runtime::RuntimeContext;
use std::path::PathBuf;

#[tokio::test]
async fn job_manager_rejects_security_policy_and_unknown_jobs() {
    let ctx = RuntimeContext {
        policy: SecurityPolicy::default(),
        cef_dir: None,
    };
    let manager = JobManager::new(ctx, 1);

    // Unknown job lookup returns JOB_NOT_FOUND (Exit Code 13)
    let missing = manager.get_status("does-not-exist").await.unwrap_err();
    assert_eq!(missing.code, ErrorCode::JobNotFound);
    assert_eq!(missing.exit_code, 13);

    // Metadata endpoint is rejected pre-flight with SECURITY_POLICY_DENIED
    let blocked = PreviewJob {
        url: "http://169.254.169.254/latest/meta-data".to_string(),
        frames: vec![0],
        width: 640,
        height: 360,
        fps: 30,
        total_frames: None,
        backend: RenderBackend::CpuSwiftShader,
        output_path: PathBuf::from("/tmp/blocked.png"),
        frame_timeout_ms: 30_000,
        overwrite: true,
        no_bridge: true,
    };
    let err = manager.run_preview(blocked).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
    assert_eq!(err.exit_code, 13);

    // Empty session job list
    assert!(manager.list_jobs().await.is_empty());

    // Shutdown cleanly with zero active workers
    manager.shutdown_all().await;
}
