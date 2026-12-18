use cef_rs_core::{
    EncoderPreset, EncodingConfig, ErrorCode, FrameSink, RenderResult, StructuredError,
};
use std::collections::VecDeque;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::OnceLock;
use std::thread::JoinHandle;

const STDERR_RING_LIMIT_BYTES: usize = 16 * 1024;
/// Small stdin buffer: full BGRA frames are larger than this, so `BufWriter` bypasses the
/// buffer and writes them straight to the pipe instead of copying each frame twice.
const STDIN_BUF_CAP_BYTES: usize = 64 * 1024;
static NVENC_USABLE: OnceLock<bool> = OnceLock::new();

fn enc_err(
    code: ErrorCode,
    msg: impl Into<String>,
    hint: impl Into<String>,
    retryable: bool,
    frame: Option<u32>,
) -> StructuredError {
    StructuredError::new(code, msg, hint, retryable).with_failed_frame(frame)
}

fn is_nvenc_usable() -> bool {
    *NVENC_USABLE.get_or_init(|| {
        if !Path::new("/dev/nvidia0").exists() && !Path::new("/dev/nvidiactl").exists() {
            return false;
        }
        Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("h264_nvenc"))
    })
}

fn nvenc_preset(preset: EncoderPreset) -> &'static str {
    match preset {
        EncoderPreset::Ultrafast => "p1",
        EncoderPreset::Superfast | EncoderPreset::Veryfast => "p2",
        EncoderPreset::Faster => "p3",
        EncoderPreset::Fast => "p4",
        EncoderPreset::Medium => "p5",
        EncoderPreset::Slow => "p6",
    }
}

/// Builds a same-directory temporary MP4 path `.{name}.tmp.mp4` for atomic rename on completion.
pub fn temp_output_path_for(output_path: &Path) -> PathBuf {
    let file_name = output_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output.mp4".to_string());
    let tmp_name = format!(".{file_name}.tmp.mp4");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

#[derive(Debug, Clone)]
pub struct FfmpegPipeConfig<'a> {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoding: &'a EncodingConfig,
    pub output_path: &'a Path,
    pub audio_path: Option<&'a Path>,
    pub duration_sec: Option<f64>,
    pub prefer_nvenc: bool,
}

/// Streams ordered uncompressed BGRA frames into a single external FFmpeg subprocess
/// (H.264 / auto-NVENC + optional AAC audio mux + atomic same-dir rename).
pub struct FfmpegPipe {
    width: u32,
    height: u32,
    output_path: PathBuf,
    tmp_output_path: PathBuf,
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stderr_thread: Option<JoinHandle<String>>,
}

impl FfmpegPipe {
    pub fn spawn(cfg: &FfmpegPipeConfig<'_>) -> RenderResult<Self> {
        if cfg.fps == 0 {
            return Err(enc_err(
                ErrorCode::InvalidArguments,
                "FFmpeg encoder requires fps > 0.",
                "Specify a positive --fps value.",
                false,
                None,
            ));
        }
        if let Some(dur) = cfg.duration_sec {
            if !dur.is_finite() || dur <= 0.0 {
                return Err(enc_err(
                    ErrorCode::InvalidArguments,
                    format!("Invalid audio mux duration: {dur}"),
                    "Ensure total_frames and fps are positive.",
                    false,
                    None,
                ));
            }
        }

        let tmp_output_path = temp_output_path_for(cfg.output_path);
        let video_size = format!("{}x{}", cfg.width, cfg.height);
        let fps_str = cfg.fps.to_string();
        let crf_str = cfg.encoding.crf.to_string();
        let timescale = ((cfg.fps as u64) * 1000).to_string();
        let use_nvenc = cfg.prefer_nvenc && is_nvenc_usable();

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-y",
            "-nostats",
            "-hide_banner",
            "-loglevel",
            "warning",
            "-filter_threads",
            "2",
            "-f",
            "rawvideo",
            "-pixel_format",
            "bgra",
            "-video_size",
            &video_size,
            "-framerate",
            &fps_str,
            "-i",
            "pipe:0",
        ]);

        if let Some(audio) = cfg.audio_path {
            if let Some(dur) = cfg.duration_sec {
                cmd.args(["-t", &format!("{dur:.6}")]);
            }
            cmd.arg("-i").arg(audio);
        }

        cmd.args([
            "-vf",
            "scale=in_range=full:out_range=tv:out_color_matrix=bt709:flags=fast_bilinear",
        ]);

        if use_nvenc {
            cmd.args([
                "-c:v",
                "h264_nvenc",
                "-preset",
                nvenc_preset(cfg.encoding.preset),
                "-rc",
                "constqp",
                "-qp",
                &crf_str,
                "-bf",
                "0",
                "-no-scenecut",
                "1",
                "-forced-idr",
                "1",
            ]);
        } else {
            cmd.args([
                "-c:v",
                "libx264",
                "-preset",
                cfg.encoding.preset.as_str(),
                "-crf",
                &crf_str,
                "-x264-params",
                "open-gop=0:stitchable=1:scenecut=0",
            ]);
        }

        cmd.args([
            "-pix_fmt",
            "yuv420p",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-video_track_timescale",
            &timescale,
            "-movflags",
            "+faststart",
        ]);

        if cfg.audio_path.is_some() {
            cmd.args([
                "-map", "0:v:0", "-map", "1:a:0", "-c:a", "aac", "-b:a", "192k",
            ]);
        } else {
            cmd.arg("-an");
        }

        cmd.arg(&tmp_output_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|err| {
            let code = if err.kind() == std::io::ErrorKind::NotFound {
                ErrorCode::FfmpegNotFound
            } else {
                ErrorCode::EncoderFailed
            };
            enc_err(
                code,
                format!("Failed to spawn ffmpeg encoder: {err}"),
                "Ensure ffmpeg with libx264 support is installed and available in PATH.",
                false,
                None,
            )
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            enc_err(
                ErrorCode::EncoderFailed,
                "Failed to acquire stdin pipe for ffmpeg encoder.",
                "Inspect OS fd limits.",
                true,
                None,
            )
        })?;
        let stderr = child.stderr.take();
        let stderr_thread = std::thread::spawn(move || drain_bounded_stderr(stderr));

        Ok(Self {
            width: cfg.width,
            height: cfg.height,
            output_path: cfg.output_path.to_path_buf(),
            tmp_output_path,
            child,
            stdin: Some(BufWriter::with_capacity(STDIN_BUF_CAP_BYTES, stdin)),
            stderr_thread: Some(stderr_thread),
        })
    }

    pub fn child_id(&self) -> u32 {
        self.child.id()
    }

    pub fn write_bgra_frame(&mut self, frame_index: u32, data: &[u8]) -> RenderResult<()> {
        self.write_frame(frame_index, data, self.width, self.height)
    }

    pub fn finish_pipe(mut self) -> RenderResult<()> {
        let mut flush_error = None;
        if let Some(mut writer) = self.stdin.take() {
            if let Err(err) = writer.flush() {
                flush_error = Some(err);
            }
            drop(writer);
        }
        let status = self.child.wait().map_err(|err| {
            let _ = std::fs::remove_file(&self.tmp_output_path);
            enc_err(
                ErrorCode::EncoderFailed,
                format!("Failed waiting on ffmpeg encoder process: {err}"),
                "Retry the render.",
                true,
                None,
            )
        })?;
        let stderr_log = self
            .stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if !status.success() {
            let _ = std::fs::remove_file(&self.tmp_output_path);
            return Err(enc_err(
                ErrorCode::EncoderFailed,
                format!("FFmpeg exited with status {status}: {}", stderr_log.trim()),
                "Verify ffmpeg has libx264/h264_nvenc and AAC enabled and sufficient disk space.",
                false,
                None,
            ));
        }
        if let Some(err) = flush_error {
            let _ = std::fs::remove_file(&self.tmp_output_path);
            return Err(enc_err(
                ErrorCode::EncoderFailed,
                format!("Failed flushing buffered frames to ffmpeg stdin: {err}: {}", stderr_log.trim()),
                "FFmpeg stopped accepting frames before the stream ended; verify encoder health and disk space.",
                true,
                None,
            ));
        }
        std::fs::rename(&self.tmp_output_path, &self.output_path).map_err(|err| {
            let _ = std::fs::remove_file(&self.tmp_output_path);
            enc_err(
                ErrorCode::EncoderFailed,
                format!(
                    "Failed atomically moving encoded MP4 '{}' -> '{}': {err}",
                    self.tmp_output_path.display(),
                    self.output_path.display()
                ),
                "Verify output directory permissions and free disk space.",
                false,
                None,
            )
        })?;
        Ok(())
    }

    pub fn abort_pipe(mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.tmp_output_path);
    }
}

impl FrameSink for FfmpegPipe {
    fn write_frame(
        &mut self,
        frame_index: u32,
        data: &[u8],
        width: u32,
        height: u32,
    ) -> RenderResult<()> {
        let expected = (self.width as usize) * (self.height as usize) * 4;
        if width != self.width || height != self.height || data.len() != expected {
            return Err(enc_err(
                ErrorCode::EncoderFailed,
                format!(
                    "Frame {frame_index} geometry mismatch: got {width}x{height} ({} bytes), expected {}x{} ({expected} bytes).",
                    data.len(),
                    self.width,
                    self.height
                ),
                "Verify CEF viewport dimensions match the configured job resolution.",
                false,
                Some(frame_index),
            ));
        }
        let writer = self.stdin.as_mut().ok_or_else(|| {
            enc_err(
                ErrorCode::EncoderFailed,
                "FFmpeg stdin pipe is already closed.",
                "Do not write frames after finish() or abort().",
                false,
                Some(frame_index),
            )
        })?;
        writer.write_all(data).map_err(|err| {
            enc_err(
                ErrorCode::EncoderFailed,
                format!("Failed to write frame {frame_index} to ffmpeg stdin: {err}"),
                "FFmpeg exited prematurely; verify encoder availability and disk space.",
                true,
                Some(frame_index),
            )
        })
    }

    fn finish(self: Box<Self>) -> RenderResult<()> {
        (*self).finish_pipe()
    }

    fn abort(self: Box<Self>) {
        (*self).abort_pipe()
    }
}

fn drain_bounded_stderr(stderr: Option<std::process::ChildStderr>) -> String {
    let Some(reader) = stderr else {
        return String::new();
    };
    drain_bounded_reader(reader)
}

fn drain_bounded_reader<R: Read>(mut reader: R) -> String {
    let mut ring = VecDeque::with_capacity(STDERR_RING_LIMIT_BYTES);
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if chunk.len() >= STDERR_RING_LIMIT_BYTES {
            ring.clear();
            ring.extend(&chunk[chunk.len() - STDERR_RING_LIMIT_BYTES..]);
        } else {
            let drop_count = (ring.len() + chunk.len()).saturating_sub(STDERR_RING_LIMIT_BYTES);
            for _ in 0..drop_count {
                ring.pop_front();
            }
            ring.extend(chunk);
        }
    }
    let ring = ring.make_contiguous();
    String::from_utf8_lossy(ring).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn proof_bounded_stderr_ring_keeps_exact_tail_and_is_utf8_safe() {
        let data: Vec<u8> = (0..(STDERR_RING_LIMIT_BYTES * 3 + 17))
            .map(|i| (i % 251) as u8)
            .collect();
        let expected =
            String::from_utf8_lossy(&data[data.len() - STDERR_RING_LIMIT_BYTES..]).into_owned();
        assert_eq!(drain_bounded_reader(Cursor::new(data)), expected);

        // A ring cut that splits a multi-byte UTF-8 sequence must still be lossy-UTF-8 safe
        // and match exactly the last `STDERR_RING_LIMIT_BYTES` bytes of the stream.
        let mut utf8 = vec![0xE2, 0x82, 0xAC]; // "€" repeated, cut mid-sequence at the ring edge
        utf8.resize(STDERR_RING_LIMIT_BYTES + 1, 0x61);
        let expected = String::from_utf8_lossy(&utf8[1..]).into_owned();
        assert_eq!(drain_bounded_reader(Cursor::new(utf8)), expected);
        assert!(drain_bounded_reader(Cursor::new(vec![b'x'; 10])).len() == 10);
    }
}
