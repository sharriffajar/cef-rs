//! Frame sinks: central single-pass FFmpeg H.264 multi-vendor hardware-encoder pipe (safe libx264 fallback) with optional AAC audio mux and atomic PNG writer.

pub mod ffmpeg_pipe;
pub mod png_sink;

pub use ffmpeg_pipe::{
    build_encoder_plan, candidate_hw_encoders, configured_hw_encoder_preference,
    detect_vaapi_device, detected_hw_encoder, detected_hw_encoder_name, encoder_priority_for_os,
    parse_hw_encoder_override, temp_output_path_for, EncoderOs, EncoderPlan, FfmpegPipe,
    FfmpegPipeConfig, HwEncoder, HwEncoderPreference,
};
pub use png_sink::PngSink;
