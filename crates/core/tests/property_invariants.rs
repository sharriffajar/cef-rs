#![cfg(target_os = "linux")]
use cef_rs_core::error::{MAX_JS_CONSOLE_BYTES, MAX_JS_CONSOLE_ENTRIES};
use cef_rs_core::{
    expand_preview_paths, EncodingConfig, ErrorCode, FrameDispatcher, JsConsoleBuffer, PreviewJob,
    RenderBackend, RenderJob, SecurityPolicy, StructuredError, WorkerCommand, WorkerMessage,
};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use tempfile::tempdir;

/// Deterministic xorshift64* PRNG for reproducible property tests without external dependencies.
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
    fn range(&mut self, lo: u64, hi_excl: u64) -> u64 {
        lo + (self.next_u64() % (hi_excl - lo))
    }
}

/// Proof 1: `FrameDispatcher` + `BTreeMap` reorder buffer under adversarial slow-tab skew:
///   - Every frame in `0..total_frames` is assigned once and encoded in exact ascending order.
///   - Reorder buffer occupancy NEVER exceeds `window_size` even when tab 0 is arbitrarily slow.
///   - Slot count `window_size + 2` NEVER starves.
#[test]
fn prop_frame_dispatcher_slow_tab_skew_and_window_saturation() {
    let mut rng = Rng(0xC0DE_5EED_1234_5678);

    for trial in 0..200 {
        let workers = rng.range(1, 10) as usize;
        let total_frames = rng.range(1, 180) as u32;
        let mut disp = FrameDispatcher::new(total_frames, workers);
        let window_size = disp.window_size;
        let slot_count = window_size + 2;

        let mut free_slots: VecDeque<usize> = (0..slot_count).collect();
        let mut idle_tabs: VecDeque<usize> = (0..workers).collect();
        // Map tab_id -> (frame, slot_id, remaining_ticks)
        let mut running: BTreeMap<usize, (u32, usize, u32)> = BTreeMap::new();
        let mut reorder: BTreeMap<u32, usize> = BTreeMap::new();
        let mut encoded: Vec<u32> = Vec::with_capacity(total_frames as usize);

        let slow_tab = trial % workers;

        while !disp.is_complete() {
            // Dispatch up to window & idle capacity.
            while let Some(tab_id) = idle_tabs.front().copied() {
                if let Some(frame) = disp.next_frame_if_allowed() {
                    idle_tabs.pop_front();
                    let slot_id = free_slots.pop_front().expect("slot pool must never starve");
                    // Slow tab takes 12-25 ticks; fast tabs take 1-2 ticks.
                    let ticks = if tab_id == slow_tab {
                        rng.range(12, 26) as u32
                    } else {
                        rng.range(1, 3) as u32
                    };
                    running.insert(tab_id, (frame, slot_id, ticks));
                } else {
                    break;
                }
            }

            assert!(disp.in_flight() as usize <= window_size);
            assert!(reorder.len() <= window_size, "reorder exceeded window_size");

            // Advance one tick for all running tabs.
            let mut finished_tabs = Vec::new();
            for (&tab_id, entry) in &mut running {
                entry.2 -= 1;
                if entry.2 == 0 {
                    finished_tabs.push(tab_id);
                }
            }
            for tab_id in finished_tabs {
                let (frame, slot_id, _) = running.remove(&tab_id).unwrap();
                assert!(
                    reorder.insert(frame, slot_id).is_none(),
                    "duplicate frame {frame}"
                );
                idle_tabs.push_back(tab_id);
            }

            assert!(
                reorder.len() <= window_size,
                "reorder exceeded window_size after completion"
            );

            // Drain contiguous ordered frames from reorder buffer.
            while let Some(slot_id) = reorder.remove(&disp.next_encode) {
                encoded.push(disp.next_encode);
                free_slots.push_back(slot_id);
                disp.mark_encoded();
            }
        }

        assert_eq!(encoded, (0..total_frames).collect::<Vec<u32>>());
        assert!(reorder.is_empty());
        assert!(running.is_empty());
        assert_eq!(free_slots.len(), slot_count);
    }
}

/// Proof 2 (Bug #2 + Counterexample #4): `{frame}` path expansion injectivity and duplicate rejection.
#[test]
fn prop_preview_path_expansion_injective_and_rejects_duplicates() {
    let mut rng = Rng(0xF8A3_9999_AAAA_BBBB);
    let templates = [
        Path::new("/tmp/frame_{frame}.png"),
        Path::new("/tmp/nested/shot_{frame}_preview.png"),
        Path::new("/tmp/preview.png"),
        Path::new("/tmp/out_dir"),
    ];

    for _ in 0..500 {
        let count = rng.range(1, 32) as usize;
        let mut seen = HashSet::new();
        let mut frames = Vec::with_capacity(count);
        while frames.len() < count {
            let f = rng.range(0, 50_000) as u32;
            if seen.insert(f) {
                frames.push(f);
            }
        }
        for tpl in templates {
            let paths = expand_preview_paths(tpl, &frames);
            assert_eq!(paths.len(), frames.len());
            let unique: HashSet<&PathBuf> = paths.iter().collect();
            assert_eq!(
                unique.len(),
                frames.len(),
                "collision for template {tpl:?} frames={frames:?}"
            );
            for p in &paths {
                assert!(
                    !p.to_string_lossy().contains("{frame}"),
                    "unexpanded placeholder in {p:?}"
                );
            }
        }
    }

    // Counterexample #4 regression: duplicate frame indices must be rejected by PreviewJob::validate.
    let dir = tempdir().unwrap();
    let policy = SecurityPolicy {
        allow_origins: vec!["http://127.0.0.1:3000".into()],
        ..Default::default()
    };
    let dup_job = PreviewJob {
        url: "http://127.0.0.1:3000".into(),
        frames: vec![5, 5],
        width: 640,
        height: 360,
        fps: 30,
        total_frames: Some(60),
        backend: RenderBackend::CpuSwiftShader,
        output_path: dir.path().join("frame_{frame}.png"),
        frame_timeout_ms: 5_000,
        overwrite: true,
        no_bridge: false,
    };
    assert_eq!(
        dup_job.validate(&policy).unwrap_err().code,
        ErrorCode::InvalidArguments
    );
}

/// Proof 3 (Bug #6 + Counterexample #1): Unconditional cloud metadata & SSRF denial across
/// trailing-dot FQDNs, link-local IPv4/IPv6, IPv4-mapped/IPv4-compatible IPv6, and hex/int IPs.
#[test]
fn prop_security_policy_unconditionally_blocks_metadata_and_ssrf() {
    let mut rng = Rng(0x5546_CAFE_BABE_0001);

    let mut adversarial_urls = vec![
        "http://169.254.169.254/latest/meta-data/".to_string(),
        "http://0xa9fea9fe/latest/meta-data/".to_string(),
        "http://2852039166/latest/meta-data/".to_string(),
        "http://[::ffff:169.254.169.254]/latest/meta-data/".to_string(),
        "http://[::169.254.169.254]/latest/meta-data/".to_string(),
        "http://[fe80::1]/".to_string(),
        "http://[fe9f::abcd]/".to_string(),
        "http://metadata.google.internal/computeMetadata/v1/".to_string(),
        "http://metadata.google.internal./computeMetadata/v1/".to_string(),
        "https://METADATA.GOOGLE.INTERNAL./".to_string(),
        "http://metadata.goog./".to_string(),
        "http://metadata.goog/".to_string(),
    ];

    for _ in 0..100 {
        let c = rng.range(0, 256);
        let d = rng.range(0, 256);
        adversarial_urls.push(format!("http://169.254.{c}.{d}/"));
        adversarial_urls.push(format!("http://[::ffff:169.254.{c}.{d}]/"));
        adversarial_urls.push(format!("http://[::169.254.{c}.{d}]/"));
        let seg0 = 0xfe80 | (rng.range(0, 64) as u16);
        let seg7 = rng.range(1, 65535) as u16;
        adversarial_urls.push(format!("http://[{seg0:x}::{seg7:x}]/"));
    }

    let permissive_policy = SecurityPolicy {
        allow_origins: adversarial_urls.clone(),
        allow_file_root: None,
        allowed_dir: None,
    };
    for url in &adversarial_urls {
        let err = permissive_policy
            .validate_url(url)
            .expect_err(&format!("metadata URL bypassed policy: {url}"));
        assert_eq!(err.code, ErrorCode::SecurityPolicyDenied, "url={url}");
    }

    let default_policy = SecurityPolicy::default();
    assert!(default_policy
        .validate_url("data:text/html,<h1>ok</h1>")
        .is_ok());
    for denied_url in [
        "http://127.0.0.1:3000/scene",
        "http://localhost:8080/",
        "http://localhost.:8080/",
        "http://[::1]:5173/",
        "http://0.0.0.0:3000/",
        "http://10.0.0.1/",
        "http://192.168.1.10/",
        "https://example.com/",
        "ftp://127.0.0.1/file",
        "file:///etc/passwd",
    ] {
        assert_eq!(
            default_policy.validate_url(denied_url).unwrap_err().code,
            ErrorCode::SecurityPolicyDenied,
            "expected denied: {denied_url}"
        );
    }

    let loopback_policy = SecurityPolicy {
        allow_origins: vec![
            "http://127.0.0.1:3000".into(),
            "http://localhost:8080".into(),
            "http://[::1]:5173".into(),
        ],
        ..Default::default()
    };
    for ok_url in [
        "http://127.0.0.1:3000/scene",
        "http://localhost:8080/",
        "http://localhost.:8080/",
        "http://[::1]:5173/",
        "data:text/html,<h1>ok</h1>",
    ] {
        assert!(
            loopback_policy.validate_url(ok_url).is_ok(),
            "expected allowed: {ok_url}"
        );
    }

    let origin_policy = SecurityPolicy {
        allow_origins: vec![
            "http://example.com".into(),
            "https://cdn.example.org".into(),
        ],
        ..Default::default()
    };
    assert!(origin_policy
        .validate_url("http://example.com:80/a")
        .is_ok());
    assert!(origin_policy
        .validate_url("https://cdn.example.org:443/b")
        .is_ok());
    assert!(origin_policy
        .validate_url("http://example.com:8080/a")
        .is_err());
}

/// Proof 4: `SecurityPolicy` blocks `..` traversal and symlink escapes outside `--allowed-dir` and `--allow-file-root`.
#[test]
fn prop_security_policy_blocks_traversal_and_symlink_escapes() {
    let outside = tempdir().unwrap();
    let workspace = tempdir().unwrap();
    let secret = outside.path().join("secret.html");
    std::fs::write(&secret, "secret").unwrap();

    #[cfg(unix)]
    {
        let link = workspace.path().join("escape_link.html");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let policy = SecurityPolicy {
            allow_origins: vec![],
            allow_file_root: Some(workspace.path().to_path_buf()),
            allowed_dir: Some(workspace.path().to_path_buf()),
        };
        let url = format!("file://{}", link.display());
        assert_eq!(
            policy.validate_url(&url).unwrap_err().code,
            ErrorCode::SecurityPolicyDenied
        );
        assert_eq!(
            policy.validate_existing_input_path(&link).unwrap_err().code,
            ErrorCode::SecurityPolicyDenied
        );
        assert_eq!(
            policy
                .validate_output_path(&workspace.path().join("../escape.mp4"))
                .unwrap_err()
                .code,
            ErrorCode::SecurityPolicyDenied
        );
    }
}

/// Proof 5 (Bug #3): `WorkerMessage` & `WorkerCommand` NDJSON framing (zero embedded newlines) & lossless round-trip.
#[test]
fn prop_worker_ipc_ndjson_single_line_lossless_roundtrip() {
    let mut rng = Rng(0xABCD_EF01_2345_6789);
    let codes = [
        ErrorCode::InternalError,
        ErrorCode::CefNotFound,
        ErrorCode::FfmpegNotFound,
        ErrorCode::MissingSharedLibs,
        ErrorCode::PageLoadFailed,
        ErrorCode::BridgeNotReady,
        ErrorCode::JsRuntimeError,
        ErrorCode::FrameTimeout,
        ErrorCode::EncoderFailed,
        ErrorCode::ConcatFailed,
        ErrorCode::InvalidArguments,
        ErrorCode::SecurityPolicyDenied,
        ErrorCode::JobCapacityExceeded,
        ErrorCode::JobNotFound,
        ErrorCode::JobCancelled,
    ];

    for i in 0..350usize {
        let msg = match i % 7 {
            0 => WorkerMessage::WorkerReady {
                tabs: rng.range(1, 16) as usize,
                protocol_version: cef_rs_core::WORKER_PROTOCOL_VERSION,
                caps: Default::default(),
            },
            1 => WorkerMessage::TabReady {
                tab_id: rng.range(0, 16) as usize,
            },
            2 => WorkerMessage::FrameReady {
                tab_id: rng.range(0, 16) as usize,
                frame: rng.range(0, 1_000_000) as u32,
                slot_id: rng.range(0, 34) as usize,
            },
            3 => WorkerMessage::PreviewWritten {
                tab_id: 0,
                frame: rng.range(0, 10_000) as u32,
                path: PathBuf::from(format!("/tmp/dir \"quote\"/frame_{i:06}.png")),
            },
            4 => {
                let code = codes[(rng.next_u64() as usize) % codes.len()];
                WorkerMessage::TabError {
                    tab_id: rng.range(0, 16) as usize,
                    error: StructuredError::new(code, format!("tab err\n#{i}"), "hint", false)
                        .with_failed_frame(Some(i as u32)),
                }
            }
            5 => WorkerMessage::Completed {
                total_frames: rng.range(1, 100_000) as u32,
                elapsed_ms: rng.range(0, 10_000_000),
            },
            _ => {
                let code = codes[(rng.next_u64() as usize) % codes.len()];
                WorkerMessage::Error(
                    StructuredError::new(
                        code,
                        format!("line1\nline2\r\"quoted\" \u{1F680} #{i}"),
                        "hint\nwith\nnewlines",
                        i.is_multiple_of(2),
                    )
                    .with_failed_frame(Some(i as u32))
                    .with_js_console_errors(vec!["err\nwith\nnewline".into()]),
                )
            }
        };

        let wire = serde_json::to_string(&msg).unwrap();
        assert!(
            !wire.contains('\n') && !wire.contains('\r'),
            "NDJSON violation: {wire}"
        );
        let decoded: WorkerMessage = serde_json::from_str(&wire).unwrap();
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&msg).unwrap()
        );
        if let WorkerMessage::Error(err) | WorkerMessage::TabError { error: err, .. } = decoded {
            assert_eq!(err.exit_code, err.code.exit_code());
        }

        let cmd = if i.is_multiple_of(2) {
            WorkerCommand::AssignFrame {
                tab_id: rng.range(0, 16) as usize,
                frame: rng.range(0, 1_000_000) as u32,
                slot_id: rng.range(0, 34) as usize,
            }
        } else {
            WorkerCommand::Shutdown
        };
        let cmd_wire = serde_json::to_string(&cmd).unwrap();
        assert!(!cmd_wire.contains('\n') && !cmd_wire.contains('\r'));
        assert_eq!(
            serde_json::from_str::<WorkerCommand>(&cmd_wire).unwrap(),
            cmd
        );
    }
}

/// Proof 6: `RenderJob::validate` dimension bounds imply even yuv420p dimensions AND zero BGRA u32 overflow.
#[test]
fn prop_validated_dimensions_are_even_and_never_overflow_bgra_u32() {
    let dir = tempdir().unwrap();
    let policy = SecurityPolicy {
        allow_origins: vec!["http://127.0.0.1:3000".into()],
        ..Default::default()
    };
    let mut rng = Rng(0x1357_2468_9ACE_BDF0);

    for i in 0..400 {
        let w = rng.range(0, 10_000) as u32;
        let h = rng.range(0, 10_000) as u32;
        let job = RenderJob {
            url: "http://127.0.0.1:3000".into(),
            width: w,
            height: h,
            fps: 30,
            total_frames: 10,
            backend: RenderBackend::CpuSwiftShader,
            output_path: dir.path().join(format!("out_{i}.mp4")),
            audio_path: None,
            workers: 1,
            encoding: EncodingConfig::default(),
            frame_timeout_ms: 5_000,
            overwrite: true,
        };
        if job.validate(&policy).is_ok() {
            assert!(
                w.is_multiple_of(2) && h.is_multiple_of(2),
                "accepted odd dimension {w}x{h}"
            );
            assert!((16..=7680).contains(&w) && (16..=7680).contains(&h));
            assert!(w.checked_mul(h).and_then(|px| px.checked_mul(4)).is_some());
        }
    }
}

/// Proof 7: `JsConsoleBuffer` strictly enforces entry & byte caps without UTF-8 boundary panics.
#[test]
fn prop_js_console_buffer_bounded_and_utf8_safe() {
    let mut rng = Rng(0x9988_7766_5544_3322);
    let mut buf = JsConsoleBuffer::new();
    let alphabet = ["a", "é", "日", "🚀"];

    for _ in 0..500 {
        let repeats = rng.range(1, 6000) as usize;
        let ch = alphabet[(rng.next_u64() as usize) % alphabet.len()];
        let s = ch.repeat(repeats);
        buf.push(s);

        let entries = buf.to_vec();
        let total_bytes: usize = entries.iter().map(String::len).sum();
        assert!(entries.len() <= MAX_JS_CONSOLE_ENTRIES);
        assert!(total_bytes <= MAX_JS_CONSOLE_BYTES);
    }
}
