use cef_rs_core::{ErrorCode, FrameSink, RenderResult, StructuredError};
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

/// Pure-Rust PNG frame sink with zero-realloc BGRA->RGBA swizzling and atomic temp-file rename.
pub struct PngSink {
    target_paths: Vec<PathBuf>,
    written_files: Vec<PathBuf>,
    rgba_scratch: Vec<u8>,
}

impl PngSink {
    pub fn new(target_paths: Vec<PathBuf>) -> Self {
        Self {
            target_paths,
            written_files: Vec::new(),
            rgba_scratch: Vec::new(),
        }
    }
}

fn png_err(code: ErrorCode, msg: impl Into<String>, hint: &str, frame: u32) -> StructuredError {
    StructuredError::new(code, msg, hint, false).with_failed_frame(Some(frame))
}

impl FrameSink for PngSink {
    fn write_frame(
        &mut self,
        frame_index: u32,
        data: &[u8],
        width: u32,
        height: u32,
    ) -> RenderResult<()> {
        let target = self
            .target_paths
            .get(self.written_files.len())
            .cloned()
            .ok_or_else(|| {
                png_err(
                    ErrorCode::InternalError,
                    format!(
                        "PngSink received more frames ({}) than planned target paths ({}).",
                        self.written_files.len() + 1,
                        self.target_paths.len()
                    ),
                    "Ensure PreviewJob frames match expanded output paths.",
                    frame_index,
                )
            })?;

        let expected_len = (width as usize) * (height as usize) * 4;
        if data.len() != expected_len {
            return Err(png_err(
                ErrorCode::EncoderFailed,
                format!("PNG buffer size mismatch for frame {frame_index}: got {} bytes, expected {expected_len}.", data.len()),
                "Check viewport resolution settings.",
                frame_index,
            ));
        }

        // Reuse scratch buffer across frames and swizzle BGRA -> RGBA in place.
        self.rgba_scratch.resize(expected_len, 0);
        for (src, dst) in data
            .as_chunks::<4>()
            .0
            .iter()
            .zip(self.rgba_scratch.as_chunks_mut::<4>().0.iter_mut())
        {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }

        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("preview.png");
        let tmp_path = parent.join(format!(".{file_name}.{}.tmp.png", std::process::id()));

        let write_res = (|| -> std::io::Result<()> {
            let file = File::create(&tmp_path)?;
            let mut enc = png::Encoder::new(BufWriter::new(file), width, height);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().map_err(std::io::Error::other)?;
            w.write_image_data(&self.rgba_scratch)
                .map_err(std::io::Error::other)
        })();

        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(png_err(
                ErrorCode::EncoderFailed,
                format!("Failed to write PNG preview '{}': {err}", target.display()),
                "Check output directory permissions and available disk space.",
                frame_index,
            ));
        }

        if let Err(err) = std::fs::rename(&tmp_path, &target) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(png_err(
                ErrorCode::EncoderFailed,
                format!(
                    "Failed to atomically rename PNG preview '{}': {err}",
                    target.display()
                ),
                "Ensure output directory supports atomic rename.",
                frame_index,
            ));
        }

        self.written_files.push(target);
        Ok(())
    }

    fn finish(self: Box<Self>) -> RenderResult<()> {
        if self.written_files.len() != self.target_paths.len() {
            return Err(StructuredError::new(
                ErrorCode::EncoderFailed,
                format!(
                    "PngSink finished with {} of {} planned target paths written.",
                    self.written_files.len(),
                    self.target_paths.len()
                ),
                "Ensure every requested preview frame is written before finishing.",
                false,
            ));
        }
        Ok(())
    }

    fn abort(self: Box<Self>) {
        for path in self.written_files {
            let _ = std::fs::remove_file(path);
        }
    }
}
