//! Capture configuration resolution and validation shared by CLI, orchestrator, and workers.

use cef_rs_core::{ErrorCode, RenderResult, StructuredError};
use std::path::Path;

pub use cef_rs_core::{
    cef_amd_guard_fallback_caps, cef_amd_shared_texture_guard_reason, is_amd_gpu_vendor,
    nv12_capture_dimensions_supported, planned_pixel_format, planned_pixel_format_for_job,
    planned_pixel_format_with_context, ActiveCaptureCaps, AlphaCodec, AlphaMode, BeginFrameMode,
    CaptureConfig, CaptureMode, PixelFormat, CEF_AMD_SHARED_TEXTURE_FALLBACK_REASON,
    PINNED_CEF_MAJOR_FOR_CAPTURE,
};

fn invalid(message: impl Into<String>, hint: impl Into<String>) -> StructuredError {
    StructuredError::new(ErrorCode::InvalidArguments, message, hint, false)
}

pub fn validate_capture_mode(capture_mode: CaptureMode) -> RenderResult<()> {
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    if capture_mode == CaptureMode::Gpu {
        return Err(invalid(
            "--capture-mode gpu is not supported on this platform (GPU capture backends exist for Linux and Windows only).",
            "Use --capture-mode auto (resolves to CpuOnPaint with fallback_reason) or --capture-mode cpu.",
        ));
    }
    let _ = capture_mode;
    Ok(())
}

/// Resolves CLI capture flags into a validated `CaptureConfig`.
///
/// When `--transparent` is requested, `.mp4` and H.264 encoders are rejected immediately so alpha
/// is never silently stripped. With `--alpha-codec auto`, the codec is inferred from the output
/// extension (`.webm` -> vp9, `.mov` -> prores4444, `.mkv` -> ffv1).
pub fn resolve_capture_config(
    capture_mode: CaptureMode,
    begin_frame_mode: BeginFrameMode,
    transparent: bool,
    alpha_codec: AlphaCodec,
    alpha_mode: AlphaMode,
    output_path: &Path,
) -> RenderResult<CaptureConfig> {
    validate_capture_mode(capture_mode)?;

    if !transparent {
        return Ok(CaptureConfig {
            capture_mode,
            begin_frame_mode,
            transparent: false,
            alpha_codec: AlphaCodec::Auto,
            alpha_mode,
        });
    }

    let extension = output_path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(extension.as_str(), "mp4" | "m4v" | "h264" | "264") {
        return Err(invalid(
            "--transparent cannot be used with .mp4/H.264 output because MP4/H.264 strips alpha.",
            "Choose an alpha-capable output: .webm (vp9), .mov (prores4444), or .mkv (ffv1), or pass --alpha-codec raw-rgba / png.",
        ));
    }

    let resolved_codec = match alpha_codec {
        AlphaCodec::Auto => match extension.as_str() {
            "webm" => AlphaCodec::Vp9,
            "mov" => AlphaCodec::Prores4444,
            "mkv" => AlphaCodec::Ffv1,
            "png" => AlphaCodec::Png,
            "raw" | "rgba" => AlphaCodec::RawRgba,
            _ => {
                return Err(invalid(
                    format!(
                        "--transparent with output extension '.{extension}' needs an explicit alpha codec.",
                        extension = if extension.is_empty() { "<none>" } else { extension.as_str() }
                    ),
                    "Use .webm (vp9), .mov (prores4444), .mkv (ffv1), .png, .rgba, or pass --alpha-codec <vp9|prores4444|ffv1|raw-rgba|png>.",
                ));
            }
        },
        explicit => explicit,
    };

    Ok(CaptureConfig {
        capture_mode,
        begin_frame_mode,
        transparent: true,
        alpha_codec: resolved_codec,
        alpha_mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn transparent_auto_codec_infers_from_extension() {
        let cases = [
            ("out.webm", AlphaCodec::Vp9),
            ("out.mov", AlphaCodec::Prores4444),
            ("out.mkv", AlphaCodec::Ffv1),
            ("out.png", AlphaCodec::Png),
            ("out.rgba", AlphaCodec::RawRgba),
        ];
        for (file, expected) in cases {
            let cfg = resolve_capture_config(
                CaptureMode::Auto,
                BeginFrameMode::Auto,
                true,
                AlphaCodec::Auto,
                AlphaMode::Straight,
                &PathBuf::from(file),
            )
            .unwrap();
            assert_eq!(cfg.alpha_codec, expected, "{file}");
            assert_eq!(cfg.capture_mode, CaptureMode::Auto);
            assert!(cfg.fallback_reason().is_some());
        }
    }

    #[test]
    fn transparent_rejects_mp4_immediately_even_with_explicit_codec() {
        for codec in [
            AlphaCodec::Auto,
            AlphaCodec::Vp9,
            AlphaCodec::Prores4444,
            AlphaCodec::Ffv1,
            AlphaCodec::RawRgba,
            AlphaCodec::Png,
        ] {
            let err = resolve_capture_config(
                CaptureMode::Auto,
                BeginFrameMode::Auto,
                true,
                codec,
                AlphaMode::Straight,
                &PathBuf::from("out.MP4"),
            )
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArguments);
            assert!(err.message.contains(".mp4/H.264"), "{}", err.message);
        }
    }

    #[test]
    fn capture_mode_gpu_fails_fast_while_auto_resolves_to_cpu_fallback() {
        let gpu_result = resolve_capture_config(
            CaptureMode::Gpu,
            BeginFrameMode::Auto,
            false,
            AlphaCodec::Auto,
            AlphaMode::Straight,
            &PathBuf::from("out.mp4"),
        );
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            let gpu_err = gpu_result.unwrap_err();
            assert_eq!(gpu_err.code, ErrorCode::InvalidArguments);
            assert!(gpu_err.message.contains("gpu"));
        }
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            assert_eq!(gpu_result.unwrap().capture_mode, CaptureMode::Gpu);
        }

        let auto = resolve_capture_config(
            CaptureMode::Auto,
            BeginFrameMode::Auto,
            false,
            AlphaCodec::Auto,
            AlphaMode::Straight,
            &PathBuf::from("out.mp4"),
        )
        .unwrap();
        assert_eq!(auto.effective_backend_name(), "cpu-onpaint");
        assert!(auto.fallback_reason().is_some());
        assert!(!auto.transparent);
        assert_eq!(auto.alpha_mode, AlphaMode::Straight);
    }

    #[test]
    fn opaque_defaults_remain_backward_compatible() {
        let cfg = resolve_capture_config(
            CaptureMode::Auto,
            BeginFrameMode::Auto,
            false,
            AlphaCodec::Auto,
            AlphaMode::Straight,
            &PathBuf::from("out.mp4"),
        )
        .unwrap();
        assert_eq!(cfg, CaptureConfig::default());
    }
    #[test]
    fn active_capture_caps_roundtrip_serializes_nv12_and_fallback_reason() {
        let caps = ActiveCaptureCaps {
            backend: "cpu-onpaint".to_string(),
            pix_fmt: PixelFormat::Nv12,
            frame_bytes: 1920 * 1080 * 3 / 2,
            begin_frame_active: true,
            fallback_reason: Some("gpu unavailable".to_string()),
        };
        let json = serde_json::to_string(&caps).unwrap();
        assert!(json.contains("\"pix_fmt\":\"nv12\""), "{json}");
        assert!(json.contains("\"frame_bytes\":3110400"), "{json}");
        let decoded: ActiveCaptureCaps = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, caps);
    }
}
