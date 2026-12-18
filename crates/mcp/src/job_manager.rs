use cef_rs_core::{
    ErrorCode, JobState, JobStatus, PreviewJob, ProgressEvent, RenderJob, RenderResult,
    StructuredError,
};
use cef_rs_runtime::{
    run_preview_job, run_render_job, CancellationHandle, PreviewResult, RuntimeContext,
};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use uuid::Uuid;

const MAX_RETAINED_TERMINAL_JOBS: usize = 50;
const DEFAULT_POLL_AFTER_MS: u64 = 1_000;

struct TrackedJob {
    status: JobStatus,
    cancel: Arc<CancellationHandle>,
    handle: Option<JoinHandle<()>>,
}

struct ManagerInner {
    max_concurrent_jobs: usize,
    active_slots: usize,
    jobs: HashMap<String, TrackedJob>,
    terminal_fifo: VecDeque<String>,
    active_preview_cancels: Vec<Arc<CancellationHandle>>,
}

impl ManagerInner {
    fn acquire_slot(&mut self, hint: &str) -> RenderResult<()> {
        if self.active_slots >= self.max_concurrent_jobs {
            return Err(StructuredError::new(
                ErrorCode::JobCapacityExceeded,
                format!(
                    "Active render capacity ({}) is full.",
                    self.max_concurrent_jobs
                ),
                hint,
                true,
            ));
        }
        self.active_slots += 1;
        Ok(())
    }

    fn retain_terminal(&mut self, job_id: &str) {
        if !self.terminal_fifo.iter().any(|id| id == job_id) {
            self.terminal_fifo.push_back(job_id.to_string());
        }
        while self.terminal_fifo.len() > MAX_RETAINED_TERMINAL_JOBS {
            if let Some(oldest) = self.terminal_fifo.pop_front() {
                self.jobs.remove(&oldest);
            }
        }
    }
}

#[derive(Clone)]
pub struct JobManager {
    ctx: RuntimeContext,
    inner: Arc<Mutex<ManagerInner>>,
}

impl JobManager {
    pub fn new(ctx: RuntimeContext, max_concurrent_jobs: usize) -> Self {
        Self {
            ctx,
            inner: Arc::new(Mutex::new(ManagerInner {
                max_concurrent_jobs: max_concurrent_jobs.max(1),
                active_slots: 0,
                jobs: HashMap::new(),
                terminal_fifo: VecDeque::new(),
                active_preview_cancels: Vec::new(),
            })),
        }
    }

    pub fn runtime_context(&self) -> &RuntimeContext {
        &self.ctx
    }

    pub async fn run_preview(&self, job: PreviewJob) -> RenderResult<PreviewResult> {
        job.validate(&self.ctx.policy)?;
        let cancel = CancellationHandle::new();
        {
            let mut g = self.inner.lock().await;
            g.acquire_slot("Wait for the running job to finish, call cancel_render_job, or increase --max-concurrent-jobs.")?;
            g.active_preview_cancels.push(Arc::clone(&cancel));
        }

        let ctx = self.ctx.clone();
        let bound_ms = job
            .frame_timeout_ms
            .saturating_mul(job.frames.len() as u64)
            .saturating_add(15_000);
        let cancel_for_task = Arc::clone(&cancel);
        let task =
            tokio::task::spawn_blocking(move || run_preview_job(&ctx, &job, cancel_for_task));
        let outcome = match tokio::time::timeout(Duration::from_millis(bound_ms), task).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(StructuredError::new(
                ErrorCode::InternalError,
                "Preview worker task panicked.",
                "Inspect stderr logs and retry.",
                true,
            )),
            Err(_) => {
                cancel.cancel();
                Err(StructuredError::new(
                    ErrorCode::FrameTimeout,
                    format!("render_frame exceeded hard tool timeout of {bound_ms}ms."),
                    "Reduce frame count or increase frame_timeout_ms.",
                    true,
                ))
            }
        };

        let mut g = self.inner.lock().await;
        g.active_slots = g.active_slots.saturating_sub(1);
        g.active_preview_cancels
            .retain(|c| !Arc::ptr_eq(c, &cancel));
        outcome
    }

    pub async fn start_render_job(&self, job: RenderJob) -> RenderResult<JobStatus> {
        let resolved_output = job.validate(&self.ctx.policy)?;
        let job_id = Uuid::new_v4().to_string();
        let cancel = CancellationHandle::new();
        let initial_status = JobStatus {
            job_id: job_id.clone(),
            status: JobState::Running,
            completed_frames: 0,
            total_frames: job.total_frames,
            fps: None,
            eta_sec: None,
            poll_after_ms: DEFAULT_POLL_AFTER_MS,
            output_path: resolved_output,
            js_console_errors: Vec::new(),
            error: None,
        };

        {
            let mut g = self.inner.lock().await;
            g.acquire_slot("Poll get_render_status, cancel via cancel_render_job, or raise --max-concurrent-jobs.")?;
            g.jobs.insert(
                job_id.clone(),
                TrackedJob {
                    status: initial_status.clone(),
                    cancel: Arc::clone(&cancel),
                    handle: None,
                },
            );
        }

        let (inner_ref, ctx, id_bg, cancel_bg) = (
            Arc::clone(&self.inner),
            self.ctx.clone(),
            job_id.clone(),
            Arc::clone(&cancel),
        );
        let (progress_tx, mut progress_rx) =
            tokio::sync::watch::channel::<Option<ProgressEvent>>(None);
        let progress_inner = Arc::clone(&self.inner);
        let progress_id = job_id.clone();
        let _progress_task = tokio::spawn(async move {
            while progress_rx.changed().await.is_ok() {
                let snapshot = {
                    let event = progress_rx.borrow_and_update();
                    event
                        .as_ref()
                        .map(|ev| (ev.completed_frames, ev.fps, ev.eta_sec))
                };
                if let Some((completed_frames, fps, eta_sec)) = snapshot {
                    let mut g = progress_inner.lock().await;
                    if let Some(tracked) = g.jobs.get_mut(&progress_id) {
                        if tracked.status.status == JobState::Running {
                            tracked.status.completed_frames = completed_frames;
                            tracked.status.fps = fps;
                            tracked.status.eta_sec = eta_sec;
                        }
                    }
                }
            }
        });

        let progress_cb = Arc::new(move |ev: ProgressEvent| {
            let _ = progress_tx.send(Some(ev));
        });

        let handle = tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                run_render_job(&ctx, &job, cancel_bg, Some(progress_cb))
            })
            .await;
            let mut g = inner_ref.lock().await;
            g.active_slots = g.active_slots.saturating_sub(1);
            if let Some(tracked) = g.jobs.get_mut(&id_bg) {
                match result {
                    Ok(Ok(summary)) => {
                        tracked.status.status = JobState::Completed;
                        tracked.status.completed_frames = summary.total_frames;
                        tracked.status.eta_sec = Some(0.0);
                    }
                    Ok(Err(err)) => {
                        tracked.status.js_console_errors = err.js_console_errors.clone();
                        tracked.status.status = if err.code == ErrorCode::JobCancelled {
                            JobState::Cancelled
                        } else {
                            JobState::Failed
                        };
                        tracked.status.error = Some(err);
                    }
                    Err(_) => {
                        tracked.status.status = JobState::Failed;
                        tracked.status.error = Some(StructuredError::new(
                            ErrorCode::InternalError,
                            "Background render task panicked.",
                            "Retry.",
                            true,
                        ));
                    }
                }
                tracked.status.poll_after_ms = 0;
                tracked.handle = None;
            }
            g.retain_terminal(&id_bg);
        });

        if let Some(tracked) = self.inner.lock().await.jobs.get_mut(&job_id) {
            // The job may have completed before the handle was registered; in that case
            // the terminal status is already final and the finished handle can be dropped.
            if !tracked.status.status.is_terminal() {
                tracked.handle = Some(handle);
            }
        }
        Ok(initial_status)
    }

    pub async fn get_status(&self, job_id: &str) -> RenderResult<JobStatus> {
        self.inner
            .lock()
            .await
            .jobs
            .get(job_id)
            .map(|t| t.status.clone())
            .ok_or_else(|| {
                StructuredError::new(
                    ErrorCode::JobNotFound,
                    format!("Render job '{job_id}' was not found."),
                    "Call list_render_jobs.",
                    false,
                )
            })
    }

    pub async fn cancel_job(&self, job_id: &str) -> RenderResult<JobStatus> {
        let (status, cancel) = {
            let mut g = self.inner.lock().await;
            let tracked = g.jobs.get_mut(job_id).ok_or_else(|| {
                StructuredError::new(
                    ErrorCode::JobNotFound,
                    format!("Render job '{job_id}' was not found."),
                    "Call list_render_jobs.",
                    false,
                )
            })?;
            if tracked.status.status.is_terminal() {
                return Ok(tracked.status.clone());
            }
            tracked.status.status = JobState::Cancelling;
            (tracked.status.clone(), Arc::clone(&tracked.cancel))
        };

        cancel.cancel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            cancel.escalate_sigkill();
        });
        Ok(status)
    }

    pub async fn list_jobs(&self) -> Vec<JobStatus> {
        self.inner
            .lock()
            .await
            .jobs
            .values()
            .map(|t| t.status.clone())
            .collect()
    }

    pub async fn shutdown_all(&self) {
        let (cancels, handles) = {
            let mut g = self.inner.lock().await;
            let mut cancels = g.active_preview_cancels.clone();
            let mut handles = Vec::new();
            for tracked in g.jobs.values_mut() {
                if !tracked.status.status.is_terminal() {
                    tracked.status.status = JobState::Cancelling;
                    cancels.push(Arc::clone(&tracked.cancel));
                }
                if let Some(h) = tracked.handle.take() {
                    handles.push(h);
                }
            }
            (cancels, handles)
        };

        for c in &cancels {
            c.cancel();
        }
        let wait_all = async {
            for h in handles {
                let _ = h.await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(3), wait_all)
            .await
            .is_err()
        {
            for c in &cancels {
                c.escalate_sigkill();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}
