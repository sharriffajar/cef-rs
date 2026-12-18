use cef_rs_core::{EncodingConfig, ErrorCode, FrameSink};
use cef_rs_encoder::{temp_output_path_for, FfmpegPipe, FfmpegPipeConfig, PngSink};
use std::fs::File;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
}

/// Proof 8: `FfmpegPipe` writes to a same-directory `.tmp.mp4` sibling (for atomic rename)
/// and rejects invalid zero-fps or non-positive/NaN audio mux durations before spawning FFmpeg.
#[test]
fn prop_ffmpeg_pipe_temp_path_and_timing_validation() {
    let p = Path::new("/var/renders/final_cut.mp4");
    let tmp = temp_output_path_for(p);
    assert_eq!(tmp.parent(), p.parent());
    assert_eq!(tmp.file_name().unwrap(), ".final_cut.mp4.tmp.mp4");

    let bare = Path::new("movie.mp4");
    assert_eq!(
        temp_output_path_for(bare),
        PathBuf::from(".movie.mp4.tmp.mp4")
    );

    let dir = tempdir().unwrap();
    let enc = EncodingConfig::default();
    let out = dir.path().join("out.mp4");

    let zero_fps = FfmpegPipe::spawn(&FfmpegPipeConfig {
        width: 320,
        height: 180,
        fps: 0,
        encoding: &enc,
        output_path: &out,
        audio_path: None,
        duration_sec: None,
        prefer_nvenc: false,
    });
    assert_eq!(zero_fps.err().unwrap().code, ErrorCode::InvalidArguments);

    for bad_dur in [0.0, -1.5, f64::NAN, f64::INFINITY] {
        let res = FfmpegPipe::spawn(&FfmpegPipeConfig {
            width: 320,
            height: 180,
            fps: 30,
            encoding: &enc,
            output_path: &out,
            audio_path: None,
            duration_sec: Some(bad_dur),
            prefer_nvenc: false,
        });
        assert_eq!(res.err().unwrap().code, ErrorCode::InvalidArguments);
    }
}

/// Proof 9: `PngSink` BGRA -> RGBA swizzle is exact across randomized dimensions & pixel buffers,
/// and `abort()` removes all previously written preview PNGs cleanly.
#[test]
fn prop_png_sink_bgra_to_rgba_roundtrip_and_abort_cleanup() {
    let dir = tempdir().unwrap();
    let mut rng = Rng(0x7777_8888_9999_AAAA);

    let dims = [(2u32, 2u32), (4, 6), (16, 8), (10, 12)];
    let paths: Vec<PathBuf> = (0..dims.len())
        .map(|i| dir.path().join(format!("p_{i}.png")))
        .collect();
    let mut expected_rgba_frames = Vec::new();

    {
        let mut sink = Box::new(PngSink::new(paths.clone()));
        for (i, &(w, h)) in dims.iter().enumerate() {
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            for b in &mut bgra {
                *b = (rng.next_u64() & 0xff) as u8;
            }
            let mut expected_rgba = vec![0u8; bgra.len()];
            for (src, dst) in bgra
                .as_chunks::<4>()
                .0
                .iter()
                .zip(expected_rgba.as_chunks_mut::<4>().0.iter_mut())
            {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = src[3];
            }
            sink.write_frame(i as u32, &bgra, w, h).unwrap();
            expected_rgba_frames.push((w, h, expected_rgba));
        }
        sink.finish().unwrap();
    }

    for (path, (w, h, expected)) in paths.iter().zip(expected_rgba_frames) {
        let decoder = png::Decoder::new(File::open(path).unwrap());
        let mut reader = decoder.read_info().unwrap();
        let mut decoded = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut decoded).unwrap();
        assert_eq!((info.width, info.height), (w, h));
        assert_eq!(&decoded[..expected.len()], &expected[..]);
    }

    // Verify abort() cleans up partial previews.
    let abort_path = dir.path().join("aborted.png");
    let mut abort_sink = Box::new(PngSink::new(vec![abort_path.clone()]));
    abort_sink.write_frame(0, &[128u8; 16], 2, 2).unwrap();
    assert!(abort_path.exists());
    abort_sink.abort();
    assert!(!abort_path.exists());
}
