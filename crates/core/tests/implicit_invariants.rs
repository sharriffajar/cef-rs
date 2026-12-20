#![cfg(target_os = "linux")]
//! Implicit invariant tests for `cef-rs-core` (audit I-01, I-02, I-08, I-17..I-22, I-41, I-42).
//!
//! All property tests use `proptest` with a fixed seed and disabled failure persistence.
//! Confirmed suspected counterexamples (S-06, S-09) are kept as `#[ignore]` tests and documented
//! in `docs/invariant-proofs.md`; production code is deliberately not modified here.

use cef_rs_core::chunker::FrameDispatcher;
use cef_rs_core::{
    expand_preview_paths, EncodingConfig, ErrorCode, PreviewJob, RenderBackend, RenderJob,
    SecurityPolicy, StructuredError, WorkerCommand, WorkerMessage,
};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use std::collections::HashSet;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tempfile::tempdir;
use url::Url;

fn text_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>().prop_filter("no NUL", |c| *c != '\0'), 0..=48)
        .prop_map(|chars| chars.into_iter().collect())
}

fn single_line(wire: &str) -> bool {
    !wire.contains('\n') && !wire.contains('\r')
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xC0_0000_0001),
        .. ProptestConfig::default()
    })]

    /// I-01/I-02: every `WorkerMessage` variant serializes to a single NDJSON object and
    /// round-trips losslessly; structured error payloads are valid data fields.
    #[test]
    fn prop_i01_i02_worker_message_ndjson_single_line_lossless_roundtrip(
        kind in 0usize..7,
        a in any::<usize>(),
        b in any::<u32>(),
        c in any::<usize>(),
        s in text_strategy(),
        t in text_strategy(),
        flag in any::<bool>(),
    ) {
        let error = StructuredError::new(ErrorCode::EncoderFailed, s.clone(), t.clone(), flag)
            .with_failed_frame(Some(b))
            .with_js_console_errors(vec![s.clone(), t.clone()]);
        let msg = match kind {
            0 => WorkerMessage::WorkerReady {
                tabs: a,
                protocol_version: b,
                caps: Default::default(),
            },
            1 => WorkerMessage::TabReady { tab_id: a },
            2 => WorkerMessage::FrameReady {
                tab_id: a,
                frame: b,
                slot_id: c,
            },
            3 => WorkerMessage::PreviewWritten {
                tab_id: a,
                frame: b,
                path: PathBuf::from(format!("{s}/{t}.png")),
            },
            4 => WorkerMessage::TabError {
                tab_id: a,
                error,
            },
            5 => WorkerMessage::Completed {
                total_frames: b,
                elapsed_ms: a as u64,
            },
            _ => WorkerMessage::Error(error),
        };

        let wire = serde_json::to_string(&msg).unwrap();
        prop_assert!(single_line(&wire), "wire contains raw newline: {wire:?}");
        prop_assert_eq!(wire.lines().count(), 1);
        let parsed: WorkerMessage = serde_json::from_str(&wire).unwrap();
        prop_assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            serde_json::to_value(&msg).unwrap()
        );
    }

    /// I-01/I-02/I-41 (wire side): `WorkerCommand` rejects arbitrary malformed payloads, and
    /// every well-formed command is single-line and round-trips.
    #[test]
    fn prop_i01_i02_worker_command_ndjson_and_malformed_rejected(
        tab_id in any::<usize>(),
        frame in any::<u32>(),
        slot_id in any::<usize>(),
        junk in text_strategy(),
    ) {
        for cmd in [
            WorkerCommand::AssignFrame {
                tab_id,
                frame,
                slot_id,
            },
            WorkerCommand::Shutdown,
        ] {
            let wire = serde_json::to_string(&cmd).unwrap();
            prop_assert!(single_line(&wire));
            prop_assert_eq!(wire.lines().count(), 1);
            let parsed: WorkerCommand = serde_json::from_str(&wire).unwrap();
            prop_assert_eq!(parsed, cmd);
        }

        let malformed = [
            r#"{"type":"assign_frame"}"#.to_string(),
            format!(
                r#"{{"type":"assign_frame","tab_id":"{junk}","frame":{frame},"slot_id":{slot_id}}}"#
            ),
            format!(r#"{{"type":"unknown_{junk}"}}"#),
            format!(r#"{{"type":"assign_frame","tab_id":{tab_id},"frame":-1,"slot_id":{slot_id}}}"#),
            "not-json".to_string(),
        ];
        for payload in malformed {
            prop_assert!(
                serde_json::from_str::<WorkerCommand>(&payload).is_err(),
                "malformed command accepted: {payload}"
            );
        }
    }

    /// I-08: `FrameDispatcher` assigns each frame at most once, never exceeds the window,
    /// advances `next_encode` monotonically capped at `total_frames`, and reports completion
    /// iff all frames were encoded.
    #[test]
    fn prop_i08_frame_dispatcher_window_and_monotonicity(
        total_frames in 0u32..200,
        workers in 0usize..=16,
        ops in prop::collection::vec(prop_oneof![Just(0u8), Just(1u8)], 0..=240),
    ) {
        let mut d = FrameDispatcher::new(total_frames, workers);
        let expected_window = workers.max(1).saturating_mul(2);
        prop_assert_eq!(d.window_size, expected_window.max(1));
        let mut model_assign = 0u32;
        let mut model_encode = 0u32;

        for op in ops {
            if op == 0 {
                let limit = (model_encode as u64).saturating_add(d.window_size as u64);
                let expected = (model_assign < total_frames
                    && (model_assign as u64) < limit)
                    .then_some(model_assign);
                let got = d.next_frame_if_allowed();
                prop_assert_eq!(got, expected);
                if expected.is_some() {
                    model_assign += 1;
                }
            } else {
                d.mark_encoded();
                if model_encode < total_frames {
                    model_encode += 1;
                }
            }
            prop_assert_eq!(d.next_assign, model_assign);
            prop_assert_eq!(d.next_encode, model_encode);
            prop_assert!(d.next_assign <= total_frames);
            prop_assert_eq!(d.in_flight(), model_assign.saturating_sub(model_encode));
            prop_assert!(d.in_flight() as usize <= d.window_size);
            prop_assert_eq!(d.is_complete(), model_encode >= total_frames);
        }

        // Explicit window floor: with_window(_, 0) is clamped to 1.
        let mut one = FrameDispatcher::with_window(2, 0);
        prop_assert_eq!(one.window_size, 1);
        prop_assert_eq!(one.next_frame_if_allowed(), Some(0));
        prop_assert_eq!(one.next_frame_if_allowed(), None);
    }

    /// I-18/I-19: metadata/link-local hosts are denied unconditionally even when their exact URL
    /// string is allowlisted; loopback is allowed only with an exact normalized origin entry.
    #[test]
    fn prop_i18_i19_metadata_denied_and_loopback_requires_explicit_origin(
        c in any::<u8>(),
        d in any::<u8>(),
        port in 1u16..=65535,
        use_https in any::<bool>(),
        include_allowlist in any::<bool>(),
    ) {
        let scheme = if use_https { "https" } else { "http" };
        let blocked_urls = [
            format!("{scheme}://169.254.{c}.{d}/latest/meta-data/"),
            format!("{scheme}://[::ffff:169.254.{c}.{d}]/"),
            format!("{scheme}://[::169.254.{c}.{d}]/"),
            format!("{scheme}://[fe80::{c:x}:{d:x}]/"),
            format!("{scheme}://METADATA.GOOGLE.INTERNAL./x"),
            format!("{scheme}://metadata.goog./x"),
        ];
        for url in blocked_urls {
            let allow_origins = if include_allowlist {
                vec![url.clone()]
            } else {
                Vec::new()
            };
            let policy = SecurityPolicy {
                allow_origins,
                ..SecurityPolicy::default()
            };
            let err = policy
                .validate_url(&url)
                .expect_err(&format!("blocked metadata host allowed: {url}"));
            prop_assert_eq!(err.code, ErrorCode::SecurityPolicyDenied, "url={}", url);
        }

        for (url, origin) in [
            (
                format!("{scheme}://127.0.0.1:{port}/scene"),
                format!("{scheme}://127.0.0.1:{port}"),
            ),
            (
                format!("{scheme}://localhost.:{port}/"),
                format!("{scheme}://localhost:{port}"),
            ),
            (
                format!("{scheme}://[::1]:{port}/"),
                format!("{scheme}://[::1]:{port}"),
            ),
        ] {
            let default_err = SecurityPolicy::default().validate_url(&url).unwrap_err();
            prop_assert_eq!(default_err.code, ErrorCode::SecurityPolicyDenied);

            let allowed = SecurityPolicy {
                allow_origins: vec![origin],
                ..SecurityPolicy::default()
            };
            prop_assert!(allowed.validate_url(&url).is_ok(), "url={url}");
        }
    }

    /// I-19: a host with explicit userinfo still matches its normalized origin, and default
    /// ports are canonicalized out of the origin.
    #[test]
    fn prop_i19_origin_normalizes_default_ports_and_userinfo(
        host in "[a-z][a-z0-9-]{0,8}\\.example",
        port in 1u16..=65535,
    ) {
        let policy = SecurityPolicy {
            allow_origins: vec![format!("http://{host}")],
            ..SecurityPolicy::default()
        };
        let urls = [
            format!("http://{host}/x"),
            format!("http://{host}:80/x"),
            format!("http://user:pw@{host}/x"),
        ];
        for url in urls {
            prop_assert!(policy.validate_url(&url).is_ok(), "url={}", url);
        }
        let other_port = format!("http://{host}:{port}/x");
        let err = policy.validate_url(&other_port).unwrap_err();
        prop_assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
    }

    /// I-42: preview frame count, uniqueness, total_frames bounds, and path expansion are
    /// validated deterministically.
    #[test]
    fn prop_i42_preview_job_validation_frames_and_duplicates(
        frames in prop::collection::vec(0u32..120, 0..=66),
        total_choice in 0usize..5,
    ) {
        let root = tempdir().unwrap();
        let total_frames = match total_choice {
            0 => None,
            1 => Some(0),
            2 => Some(1),
            3 => Some(60),
            _ => Some(1_000_001),
        };
        let job = PreviewJob {
            url: "http://127.0.0.1:3000/scene".into(),
            frames: frames.clone(),
            width: 16,
            height: 16,
            fps: 30,
            total_frames,
            backend: RenderBackend::CpuSwiftShader,
            output_path: root.path().join("frame_{frame}.png"),
            frame_timeout_ms: 5_000,
            overwrite: true,
            no_bridge: true,
        };
        let policy = SecurityPolicy {
            allow_origins: vec!["http://127.0.0.1:3000".into()],
            ..SecurityPolicy::default()
        };
        let unique = frames.iter().collect::<HashSet<_>>().len() == frames.len();
        let frames_ok = !frames.is_empty() && frames.len() <= 64 && unique;
        let total_ok = match total_frames {
            None => true,
            Some(total) => {
                (1..=1_000_000).contains(&total) && frames.iter().all(|&f| f < total)
            }
        };
        let expected_ok = frames_ok && total_ok;
        let result = job.validate(&policy);
        let detail = format!("frames={frames:?} total={total_frames:?} result={result:?}");
        prop_assert_eq!(result.is_ok(), expected_ok, "{}", detail);
        if let Err(err) = result {
            prop_assert_eq!(err.code, ErrorCode::InvalidArguments);
        } else if expected_ok {
            let verified = job.validate(&policy).unwrap();
            let expanded = expand_preview_paths(&job.output_path, &frames);
            prop_assert_eq!(verified.len(), expanded.len());
            for (a, b) in verified.iter().zip(expanded.iter()) {
                prop_assert_eq!(a.file_name(), b.file_name());
                prop_assert!(a.to_string_lossy().ends_with(
                    Path::new(&b.file_name().unwrap()).to_string_lossy().as_ref()
                ));
            }
        }
    }

    /// I-42: render job numeric bounds (dimensions even in 16..=7680, fps 1..=240, timeout
    /// 1000..=300000, total_frames 1..=1_000_000, workers 1..=64, crf 0..=51).
    #[test]
    fn prop_i42_render_job_validation_bounds(
        width in any::<u32>(),
        height in any::<u32>(),
        fps in any::<u32>(),
        frame_timeout_ms in any::<u64>(),
        total_frames in any::<u32>(),
        workers in any::<usize>(),
        crf in any::<u8>(),
    ) {
        let root = tempdir().unwrap();
        let job = RenderJob {
            url: "http://127.0.0.1:3000/scene".into(),
            width,
            height,
            fps,
            total_frames,
            backend: RenderBackend::CpuSwiftShader,
            output_path: root.path().join("out.mp4"),
            audio_path: None,
            workers,
            encoding: EncodingConfig {
                crf,
                ..EncodingConfig::default()
            },
            frame_timeout_ms,
            overwrite: true,
        };
        let policy = SecurityPolicy {
            allow_origins: vec!["http://127.0.0.1:3000".into()],
            ..SecurityPolicy::default()
        };
        let expected_ok = (16..=7680).contains(&width)
            && width.is_multiple_of(2)
            && (16..=7680).contains(&height)
            && height.is_multiple_of(2)
            && (1..=240).contains(&fps)
            && (1_000..=300_000).contains(&frame_timeout_ms)
            && (1..=1_000_000).contains(&total_frames)
            && (1..=64).contains(&workers)
            && crf <= 51;
        let result = job.validate(&policy);
        let detail = format!(
            "width={width} height={height} fps={fps} timeout={frame_timeout_ms} total={total_frames} workers={workers} crf={crf}: {result:?}"
        );
        prop_assert_eq!(result.is_ok(), expected_ok, "{}", detail);
        match result {
            Ok(resolved) => {
                prop_assert_eq!(
                    resolved,
                    std::fs::canonicalize(root.path()).unwrap().join("out.mp4")
                );
            }
            Err(err) => prop_assert_eq!(err.code, ErrorCode::InvalidArguments),
        }
    }
}

#[test]
fn i02_i41_error_codes_have_deterministic_documented_exit_codes() {
    let expected = [
        (ErrorCode::InternalError, 1),
        (ErrorCode::CefNotFound, 10),
        (ErrorCode::FfmpegNotFound, 10),
        (ErrorCode::MissingSharedLibs, 10),
        (ErrorCode::PageLoadFailed, 11),
        (ErrorCode::BridgeNotReady, 11),
        (ErrorCode::JsRuntimeError, 11),
        (ErrorCode::FrameTimeout, 11),
        (ErrorCode::EncoderFailed, 12),
        (ErrorCode::ConcatFailed, 12),
        (ErrorCode::InvalidArguments, 13),
        (ErrorCode::SecurityPolicyDenied, 13),
        (ErrorCode::JobCapacityExceeded, 13),
        (ErrorCode::JobNotFound, 13),
        (ErrorCode::JobCancelled, 14),
    ];
    for (code, exit) in expected {
        assert_eq!(code.exit_code(), exit, "code={code:?}");
        let err = StructuredError::new(code, "msg", "hint", false);
        assert_eq!(err.exit_code, exit);
        let wire = serde_json::to_string(&err).unwrap();
        let decoded: StructuredError = serde_json::from_str(&wire).unwrap();
        assert_eq!(decoded, err);
    }
}

#[test]
fn i17_url_scheme_allowlist_and_default_policy() {
    let policy = SecurityPolicy::default();
    for inert in [
        "data:text/html,<h1>ok</h1>",
        "blob:https://example.com/id",
        "about:blank",
    ] {
        assert!(policy.validate_url(inert).is_ok(), "inert denied: {inert}");
    }
    for denied in [
        "ftp://example.com/x",
        "ws://example.com/x",
        "wss://example.com/x",
        "gopher://example.com/x",
        "javascript:alert(1)",
        "chrome://settings",
        "file:///etc/passwd",
    ] {
        let err = policy.validate_url(denied).unwrap_err();
        assert_eq!(err.code, ErrorCode::SecurityPolicyDenied, "url={denied}");
    }
    for invalid in ["not a url", "http://", "://x"] {
        let err = policy.validate_url(invalid).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArguments, "url={invalid}");
    }
    // Scheme matching is case-insensitive after URL parsing.
    let allow = SecurityPolicy {
        allow_origins: vec!["http://example.com".into()],
        ..SecurityPolicy::default()
    };
    assert!(allow.validate_url("HTTP://EXAMPLE.COM/x").is_ok());
}

#[test]
fn i20_file_url_requires_root_and_rejects_symlink_escape() {
    let root = tempdir().unwrap();
    let allowed = root.path().join("allowed");
    let outside = root.path().join("outside");
    let sibling = root.path().join("allowed2");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    let inside_file = allowed.join("scene.html");
    let outside_file = outside.join("secret.html");
    let sibling_file = sibling.join("scene.html");
    std::fs::write(&inside_file, b"ok").unwrap();
    std::fs::write(&outside_file, b"no").unwrap();
    std::fs::write(&sibling_file, b"no").unwrap();
    let escape_link = allowed.join("escape.html");
    symlink(&outside_file, &escape_link).unwrap();
    let dir_escape = allowed.join("escape_dir");
    symlink(&outside, &dir_escape).unwrap();

    let file_url = |p: &Path| Url::from_file_path(p).unwrap().to_string();
    let policy = SecurityPolicy {
        allow_file_root: Some(allowed.clone()),
        ..SecurityPolicy::default()
    };

    assert!(policy.validate_url(&file_url(&inside_file)).is_ok());
    for escaped in [
        &outside_file,
        &sibling_file,
        &escape_link,
        &dir_escape.join("secret.html"),
    ] {
        let err = policy
            .validate_url(&file_url(escaped))
            .expect_err(&format!("file escape allowed: {}", escaped.display()));
        assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
    }

    // A traversal spelling resolves through the filesystem and is rejected.
    let traversal = format!("file://{}/../outside/secret.html", allowed.display());
    let err = policy.validate_url(&traversal).unwrap_err();
    assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);

    // Missing target and missing --allow-file-root are denied.
    let missing = allowed.join("does-not-exist.html");
    assert_eq!(
        policy.validate_url(&file_url(&missing)).unwrap_err().code,
        ErrorCode::SecurityPolicyDenied
    );
    let no_root = SecurityPolicy::default();
    assert_eq!(
        no_root
            .validate_url(&file_url(&inside_file))
            .unwrap_err()
            .code,
        ErrorCode::SecurityPolicyDenied
    );
}

#[test]
fn i21_i22_output_and_audio_input_confinement() {
    let root = tempdir().unwrap();
    let allowed = root.path().join("allowed");
    let outside = root.path().join("outside");
    let sibling = root.path().join("allowed_evil");
    let nested = allowed.join("nested");
    for dir in [&allowed, &outside, &sibling, &nested] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let canonical_allowed = std::fs::canonicalize(&allowed).unwrap();

    let policy = SecurityPolicy {
        allowed_dir: Some(allowed.clone()),
        ..SecurityPolicy::default()
    };

    // Clean output inside allowed dir resolves canonically.
    let resolved = policy
        .validate_output_path(&nested.join("out.png"))
        .unwrap();
    assert_eq!(resolved, canonical_allowed.join("nested").join("out.png"));

    // Traversal is rejected outright.
    let err = policy
        .validate_output_path(Path::new("allowed/../outside/out.png"))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
    let err = policy
        .validate_output_path(&allowed.join("..").join("outside").join("out.png"))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);

    // Sibling prefix lookalike, symlinked parent escape, and missing file name are rejected.
    let err = policy
        .validate_output_path(&sibling.join("out.png"))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
    let link_dir = allowed.join("escape_dir");
    symlink(&outside, &link_dir).unwrap();
    let err = policy
        .validate_output_path(&link_dir.join("out.png"))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
    let err = policy.validate_output_path(Path::new("/")).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArguments);

    // Audio input confinement: inside allowed, outside denied, symlink escape denied, missing
    // rejected.
    let audio_inside = allowed.join("voice.wav");
    let audio_outside = outside.join("voice.wav");
    std::fs::write(&audio_inside, b"RIFF").unwrap();
    std::fs::write(&audio_outside, b"RIFF").unwrap();
    assert_eq!(
        policy.validate_existing_input_path(&audio_inside).unwrap(),
        std::fs::canonicalize(&audio_inside).unwrap()
    );
    assert_eq!(
        policy
            .validate_existing_input_path(&audio_outside)
            .unwrap_err()
            .code,
        ErrorCode::SecurityPolicyDenied
    );
    let audio_link = allowed.join("voice-link.wav");
    symlink(&audio_outside, &audio_link).unwrap();
    assert_eq!(
        policy
            .validate_existing_input_path(&audio_link)
            .unwrap_err()
            .code,
        ErrorCode::SecurityPolicyDenied
    );
    assert_eq!(
        policy
            .validate_existing_input_path(&allowed.join("missing.wav"))
            .unwrap_err()
            .code,
        ErrorCode::InvalidArguments
    );

    // With no allowed_dir configured an existing outside file is permitted (documented caveat).
    let open_policy = SecurityPolicy::default();
    assert!(open_policy
        .validate_existing_input_path(&audio_outside)
        .is_ok());
}

#[test]
fn i42_overwrite_false_rejects_existing_output() {
    let root = tempdir().unwrap();
    let existing = root.path().join("frame_0.png");
    std::fs::write(&existing, b"existing").unwrap();
    let policy = SecurityPolicy {
        allow_origins: vec!["http://127.0.0.1:3000".into()],
        ..SecurityPolicy::default()
    };
    let mut job = PreviewJob {
        url: "http://127.0.0.1:3000/scene".into(),
        frames: vec![0],
        width: 16,
        height: 16,
        fps: 30,
        total_frames: None,
        backend: RenderBackend::CpuSwiftShader,
        output_path: existing.clone(),
        frame_timeout_ms: 5_000,
        overwrite: false,
        no_bridge: true,
    };
    assert_eq!(
        job.validate(&policy).unwrap_err().code,
        ErrorCode::InvalidArguments
    );
    job.overwrite = true;
    assert!(job.validate(&policy).is_ok());

    let render = RenderJob {
        url: "http://127.0.0.1:3000/scene".into(),
        width: 16,
        height: 16,
        fps: 30,
        total_frames: 1,
        backend: RenderBackend::CpuSwiftShader,
        output_path: existing.clone(),
        audio_path: None,
        workers: 1,
        encoding: EncodingConfig::default(),
        frame_timeout_ms: 5_000,
        overwrite: false,
    };
    assert_eq!(
        render.validate(&policy).unwrap_err().code,
        ErrorCode::InvalidArguments
    );
    assert!(RenderJob {
        overwrite: true,
        ..render
    }
    .validate(&policy)
    .is_ok());
    assert!(!RenderBackend::from_str("bogus").unwrap_err().is_empty());
}

/// S-06 confirmed counterexample: `StructuredError` derives `Deserialize` with a public
/// `exit_code` field independent of `code`, and `WorkerMessage::Error` inlines it. A wire error
/// can therefore report `exit_code: 0` for `ENCODER_FAILED` (documented exit code 12).
#[test]
#[ignore = "known counterexample S-06: StructuredError deserialization accepts mismatched exit_code"]
fn known_counterexample_s06_structured_error_deserialization_exit_code_bypass() {
    let bare = r#"{"code":"ENCODER_FAILED","exit_code":0,"message":"x","hint":"y","retryable":false,"failed_frame":null,"js_console_errors":[]}"#;
    let decoded: StructuredError = serde_json::from_str(bare).unwrap();
    assert_eq!(decoded.exit_code, decoded.code.exit_code());

    let wire = r#"{"type":"error","code":"ENCODER_FAILED","exit_code":0,"message":"x","hint":"y","retryable":false,"failed_frame":null,"js_console_errors":[]}"#;
    let msg: WorkerMessage = serde_json::from_str(wire).unwrap();
    match msg {
        WorkerMessage::Error(err) => assert_eq!(err.exit_code, err.code.exit_code()),
        other => panic!("unexpected variant: {other:?}"),
    }
}

/// S-09 confirmed gap: metadata/link-local blocklist covers 169.254.0.0/16, fe80::/10, and the
/// two Google hostnames, but not other cloud metadata endpoints (Alibaba 100.100.100.200 and AWS
/// IPv6 ULA fd00:ec2::254). With an explicit allowlist entry they are accepted.
#[test]
#[ignore = "known gap S-09: cloud metadata endpoints outside link-local blocklist are accepted when allowlisted"]
fn known_counterexample_s09_additional_cloud_metadata_endpoints_not_blocked() {
    for url in [
        "http://100.100.100.200/latest/meta-data/",
        "http://[fd00:ec2::254]/latest/meta-data/",
    ] {
        let policy = SecurityPolicy {
            allow_origins: vec![url.to_string()],
            ..SecurityPolicy::default()
        };
        let err = policy
            .validate_url(url)
            .expect_err(&format!("expected metadata deny: {url}"));
        assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
    }
}
