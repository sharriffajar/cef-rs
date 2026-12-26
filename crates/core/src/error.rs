use serde::{Deserialize, Deserializer, Serialize};
use std::collections::VecDeque;
use std::fmt;

pub const MAX_JS_CONSOLE_ENTRIES: usize = 50;
pub const MAX_JS_CONSOLE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InternalError,        // 1
    CefNotFound,          // 10
    FfmpegNotFound,       // 10
    MissingSharedLibs,    // 10
    PageLoadFailed,       // 11
    BridgeNotReady,       // 11
    JsRuntimeError,       // 11
    FrameTimeout,         // 11
    EncoderFailed,        // 12
    ConcatFailed,         // 12
    InvalidArguments,     // 13
    SecurityPolicyDenied, // 13
    JobCapacityExceeded,  // 13
    JobNotFound,          // 13
    JobCancelled,         // 14
}

impl ErrorCode {
    pub fn exit_code(self) -> u8 {
        match self {
            Self::InternalError => 1,
            Self::CefNotFound | Self::FfmpegNotFound | Self::MissingSharedLibs => 10,
            Self::PageLoadFailed
            | Self::BridgeNotReady
            | Self::JsRuntimeError
            | Self::FrameTimeout => 11,
            Self::EncoderFailed | Self::ConcatFailed => 12,
            Self::InvalidArguments
            | Self::SecurityPolicyDenied
            | Self::JobCapacityExceeded
            | Self::JobNotFound => 13,
            Self::JobCancelled => 14,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StructuredError {
    pub code: ErrorCode,
    pub exit_code: u8,
    pub message: String,
    pub hint: String,
    pub retryable: bool,
    pub failed_frame: Option<u32>,
    pub js_console_errors: Vec<String>,
}

impl<'de> Deserialize<'de> for StructuredError {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawStructuredError {
            code: ErrorCode,
            #[serde(default)]
            #[allow(dead_code)]
            exit_code: Option<u8>,
            message: String,
            hint: String,
            retryable: bool,
            #[serde(default)]
            failed_frame: Option<u32>,
            #[serde(default)]
            js_console_errors: Vec<String>,
        }
        let raw = RawStructuredError::deserialize(deserializer)?;
        Ok(Self {
            exit_code: raw.code.exit_code(),
            code: raw.code,
            message: raw.message,
            hint: raw.hint,
            retryable: raw.retryable,
            failed_frame: raw.failed_frame,
            js_console_errors: raw.js_console_errors,
        })
    }
}

impl StructuredError {
    pub fn new(
        code: ErrorCode,
        message: impl Into<String>,
        hint: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            code,
            exit_code: code.exit_code(),
            message: message.into(),
            hint: hint.into(),
            retryable,
            failed_frame: None,
            js_console_errors: Vec::new(),
        }
    }

    pub fn with_failed_frame(mut self, frame: Option<u32>) -> Self {
        self.failed_frame = frame;
        self
    }

    pub fn with_js_console_errors(mut self, errors: Vec<String>) -> Self {
        self.js_console_errors = errors;
        self
    }
}

impl fmt::Display for StructuredError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{:?} (exit {})] {} (hint: {})",
            self.code, self.exit_code, self.message, self.hint
        )
    }
}

impl std::error::Error for StructuredError {}

pub type RenderResult<T> = Result<T, StructuredError>;

/// Bounded ring buffer for JavaScript console error messages (max 50 entries, max 16 KiB).
#[derive(Debug, Default, Clone)]
pub struct JsConsoleBuffer {
    entries: VecDeque<String>,
    total_bytes: usize,
}

impl JsConsoleBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, mut message: String) {
        if message.len() > MAX_JS_CONSOLE_BYTES {
            let mut cutoff = MAX_JS_CONSOLE_BYTES;
            while !message.is_char_boundary(cutoff) {
                cutoff -= 1;
            }
            message.truncate(cutoff);
        }
        let msg_len = message.len();
        while self.entries.len() >= MAX_JS_CONSOLE_ENTRIES
            || self.total_bytes + msg_len > MAX_JS_CONSOLE_BYTES
        {
            match self.entries.pop_front() {
                Some(oldest) => self.total_bytes = self.total_bytes.saturating_sub(oldest.len()),
                None => break,
            }
        }
        self.total_bytes += msg_len;
        self.entries.push_back(message);
    }

    pub fn to_vec(&self) -> Vec<String> {
        self.entries.iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
