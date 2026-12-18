//! Frame sinks: central single-pass FFmpeg H.264/NVENC pipe with optional AAC audio mux and atomic PNG writer.

pub mod ffmpeg_pipe;
pub mod png_sink;

pub use ffmpeg_pipe::{temp_output_path_for, FfmpegPipe, FfmpegPipeConfig};
pub use png_sink::PngSink;
