use crate::capture::ActiveCaptureCaps;
use crate::error::StructuredError;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Version of the parent/worker NDJSON IPC protocol. Bumped on breaking wire changes so
/// mismatched binaries fail fast instead of hanging until a frame timeout.
pub const WORKER_PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressEventKind {
    Progress,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub event: ProgressEventKind,
    pub completed_frames: u32,
    pub total_frames: u32,
    pub active_workers: usize,
    pub fps: Option<f64>,
    pub eta_sec: Option<f64>,
}

/// Tagged NDJSON wire protocol emitted by `cef-rs-worker` over `--progress-fd` to `crates/runtime`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerMessage {
    WorkerReady {
        tabs: usize,
        protocol_version: u32,
        #[serde(default)]
        caps: ActiveCaptureCaps,
    },
    TabReady {
        tab_id: usize,
    },
    FrameReady {
        tab_id: usize,
        frame: u32,
        slot_id: usize,
    },
    PreviewWritten {
        tab_id: usize,
        frame: u32,
        path: PathBuf,
    },
    TabError {
        tab_id: usize,
        error: StructuredError,
    },
    Completed {
        total_frames: u32,
        elapsed_ms: u64,
    },
    Error(StructuredError),
}

/// Tagged NDJSON commands sent by `crates/runtime` over `--cmd-fd` to `cef-rs-worker`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerCommand {
    AssignFrame {
        tab_id: usize,
        frame: u32,
        slot_id: usize,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
    pub job_id: String,
    pub status: JobState,
    pub completed_frames: u32,
    pub total_frames: u32,
    pub fps: Option<f64>,
    pub eta_sec: Option<f64>,
    pub poll_after_ms: u64,
    pub output_path: PathBuf,
    pub js_console_errors: Vec<String>,
    pub error: Option<StructuredError>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_message_and_command_serialize_with_snake_case_tags() {
        let msg = WorkerMessage::FrameReady {
            tab_id: 2,
            frame: 42,
            slot_id: 5,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            json,
            r#"{"type":"frame_ready","tab_id":2,"frame":42,"slot_id":5}"#
        );
        let parsed: WorkerMessage = serde_json::from_str(&json).unwrap();
        match parsed {
            WorkerMessage::FrameReady {
                tab_id,
                frame,
                slot_id,
            } => {
                assert_eq!((tab_id, frame, slot_id), (2, 42, 5));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let cmd = WorkerCommand::AssignFrame {
            tab_id: 1,
            frame: 7,
            slot_id: 3,
        };
        let cmd_json = serde_json::to_string(&cmd).unwrap();
        assert_eq!(
            cmd_json,
            r#"{"type":"assign_frame","tab_id":1,"frame":7,"slot_id":3}"#
        );
        assert_eq!(
            serde_json::from_str::<WorkerCommand>(&cmd_json).unwrap(),
            cmd
        );

        let shutdown_json = serde_json::to_string(&WorkerCommand::Shutdown).unwrap();
        assert_eq!(shutdown_json, r#"{"type":"shutdown"}"#);
        assert_eq!(
            serde_json::from_str::<WorkerCommand>(&shutdown_json).unwrap(),
            WorkerCommand::Shutdown
        );
    }
}
