//! Frame sinks: central single-pass FFmpeg H.264 multi-vendor hardware-encoder pipe (safe libx264 fallback) with optional AAC audio mux and atomic PNG writer.

pub mod ffmpeg_pipe;
pub mod png_sink;

pub use ffmpeg_pipe::{
    build_encoder_plan, build_encoder_plan_for_pixel_format, build_transparent_encoder_plan,
    candidate_hw_encoders, candidate_hw_encoders_for_gpu_strings, configured_hw_encoder_preference,
    detect_gpu_vendor_strings, detect_vaapi_device, detected_hw_encoder, detected_hw_encoder_name,
    encoder_priority_for_os, parse_hw_encoder_override, prioritized_hw_encoders_for_os_and_gpus,
    probe_hw_encoder, temp_output_path_for, EncoderOs, EncoderPlan, FfmpegPipe, FfmpegPipeConfig,
    FfmpegSpawnOptions, HwEncoder, HwEncoderPreference, TransparentEncoderPlan,
};
pub use png_sink::PngSink;
