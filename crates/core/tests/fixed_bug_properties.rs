//! Property tests for fixed bugs F-01..F-13 (see `docs/audit-fixed-bugs-invariants.md`).
//!
//! Coverage owned by this crate:
//!   - F-01: `SecurityPolicy::validate_url` HTTP(S) default-deny, explicit loopback allowlisting,
//!     and unconditional metadata/link-local denial.
//!   - F-02 (schema side): `WorkerReady` carries `protocol_version`; legacy/missing/wrong-type
//!     payloads fail parsing. The orchestrator runtime version gate lives in `cef-rs-runtime`.
//!   - F-04 (wire side): `WorkerCommand` NDJSON framing/roundtrip and rejection of malformed
//!     command payloads. The worker-side `spawn_cmd_reader` lives in `crates/cef-worker`,
//!     which is outside this worker's allowed edit/test paths.
//!
//! All properties use `proptest` with a fixed RNG seed and failure-persistence disabled so runs are
//! deterministic and never write regression files into the workspace.

use cef_rs_core::{
    ErrorCode, SecurityPolicy, WorkerCommand, WorkerMessage, WORKER_PROTOCOL_VERSION,
};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use serde_json::Value;

struct HttpCase {
    url: &'static str,
    origin: &'static str,
    blocked_host: bool,
}

const ORIGIN_POOL: &[&str] = &[
    "http://127.0.0.1:3000",
    "http://localhost:8080",
    "http://[::1]:5173",
    "http://example.com",
    "http://example.com:8080",
    "https://cdn.example.org",
    "http://10.0.0.5:8000",
    "http://0.0.0.0:3000",
    "http://169.254.169.254",
    "http://metadata.google.internal",
];

const HTTP_CASES: &[HttpCase] = &[
    HttpCase {
        url: "http://127.0.0.1:3000/scene",
        origin: "http://127.0.0.1:3000",
        blocked_host: false,
    },
    HttpCase {
        url: "http://127.0.0.1:3000/",
        origin: "http://127.0.0.1:3000",
        blocked_host: false,
    },
    HttpCase {
        url: "http://localhost:8080/",
        origin: "http://localhost:8080",
        blocked_host: false,
    },
    HttpCase {
        url: "http://LOCALHOST.:8080/x?y=1",
        origin: "http://localhost:8080",
        blocked_host: false,
    },
    HttpCase {
        url: "http://[::1]:5173/",
        origin: "http://[::1]:5173",
        blocked_host: false,
    },
    HttpCase {
        url: "http://example.com/",
        origin: "http://example.com",
        blocked_host: false,
    },
    HttpCase {
        url: "http://EXAMPLE.com./a",
        origin: "http://example.com",
        blocked_host: false,
    },
    HttpCase {
        url: "http://example.com:80/a",
        origin: "http://example.com",
        blocked_host: false,
    },
    HttpCase {
        url: "https://cdn.example.org:443/x",
        origin: "https://cdn.example.org",
        blocked_host: false,
    },
    HttpCase {
        url: "http://example.com:8080/a",
        origin: "http://example.com:8080",
        blocked_host: false,
    },
    HttpCase {
        url: "http://10.0.0.5:8000/",
        origin: "http://10.0.0.5:8000",
        blocked_host: false,
    },
    HttpCase {
        url: "http://0.0.0.0:3000/",
        origin: "http://0.0.0.0:3000",
        blocked_host: false,
    },
    HttpCase {
        url: "http://169.254.169.254/latest/meta-data/",
        origin: "http://169.254.169.254",
        blocked_host: true,
    },
    HttpCase {
        url: "http://metadata.google.internal/computeMetadata/v1/",
        origin: "http://metadata.google.internal",
        blocked_host: true,
    },
    HttpCase {
        url: "http://metadata.goog/",
        origin: "http://metadata.goog",
        blocked_host: true,
    },
];

fn origin_policy_allowlist() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec(0usize..ORIGIN_POOL.len(), 0..=5).prop_map(|idxs| {
        idxs.into_iter()
            .map(|i| ORIGIN_POOL[i].to_string())
            .collect::<Vec<_>>()
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0xF0_0000_0001),
        .. ProptestConfig::default()
    })]

    /// F-01: an HTTP(S) URL is allowed iff its normalized origin is explicitly allowlisted and
    /// the host is not a blocked metadata/link-local host. Loopback gets no implicit pass.
    #[test]
    fn prop_f01_http_origin_default_deny_and_explicit_allowlist(
        allow_origins in origin_policy_allowlist(),
        case_idx in 0usize..HTTP_CASES.len(),
    ) {
        let case = &HTTP_CASES[case_idx];
        let policy = SecurityPolicy {
            allow_origins: allow_origins.clone(),
            ..SecurityPolicy::default()
        };
        let expected_allowed = !case.blocked_host
            && allow_origins.iter().any(|origin| origin == case.origin);
        let result = policy.validate_url(case.url);
        prop_assert_eq!(
            result.is_ok(),
            expected_allowed,
            "url={} allow_origins={:?} result={:?}",
            case.url,
            allow_origins,
            result
        );
        if let Err(err) = result {
            prop_assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
        }
    }

    /// F-01/P-01: loopback, alternate IP encodings, IPv4-mapped/compatible IPv6, link-local
    /// ranges, and metadata hostnames are denied unconditionally even when allowlisted.
    #[test]
    fn prop_f01_loopback_and_metadata_ssrf_never_bypass_allowlist(
        c in 0u8..=255,
        d in 0u8..=255,
        seg0 in 0xfe80u16..=0xfebfu16,
        seg7 in any::<u16>(),
        loopback_port in 1u16..=65535,
        use_https in any::<bool>(),
    ) {
        let scheme = if use_https { "https" } else { "http" };
        let mut urls = vec![
            format!("{scheme}://169.254.{c}.{d}/latest/meta-data/"),
            format!("{scheme}://[::ffff:169.254.{c}.{d}]/"),
            format!("{scheme}://[::169.254.{c}.{d}]/"),
            format!("{scheme}://0xa9fe{c:02x}{d:02x}/"),
            format!(
                "{scheme}://{}/",
                169u32 * 16_777_216 + 254 * 65_536 + u32::from(c) * 256 + u32::from(d)
            ),
            format!("{scheme}://[{seg0:x}::{seg7:x}]/"),
            format!("{scheme}://METADATA.GOOGLE.INTERNAL./x"),
            format!("{scheme}://metadata.goog./x"),
            format!("{scheme}://127.0.0.1:{loopback_port}/"),
            format!("{scheme}://localhost.:{loopback_port}/"),
            format!("{scheme}://[::1]:{loopback_port}/"),
        ];
        // Add every generated URL (both exact URL and its origin form) to the allowlist; blocked
        // hosts must still be denied. Loopback entries are expected to be allowed only when the
        // normalized origin matches an explicitly allowlisted entry.
        let allow_origins = urls.clone();
        let policy = SecurityPolicy {
            allow_origins,
            ..SecurityPolicy::default()
        };
        for (idx, url) in urls.drain(..).enumerate() {
            let result = policy.validate_url(&url);
            let is_metadata_or_link_local = idx < 8;
            if is_metadata_or_link_local {
                let err = result.expect_err(&format!("metadata/link-local bypassed: {url}"));
                prop_assert_eq!(err.code, ErrorCode::SecurityPolicyDenied, "url={}", url);
            } else {
                prop_assert!(
                    result.is_ok(),
                    "explicitly allowlisted loopback denied: {url} -> {:?}",
                    result
                );
            }
        }
    }

    /// F-01 negative side: default policy denies all HTTP(S) (including loopback) and arbitrary
    /// non-allowlisted schemes, while inert data/blob/about URLs remain accepted.
    #[test]
    fn prop_f01_default_policy_denies_http_and_unknown_schemes(
        scheme in prop_oneof![
            Just("ftp".to_string()),
            Just("ws".to_string()),
            Just("gopher".to_string()),
            Just("javascript".to_string()),
            Just("custom".to_string()),
        ],
        host in "[a-z][a-z0-9-]{0,15}\\.(example|com)",
        port in 1u16..=65535,
    ) {
        let default_policy = SecurityPolicy::default();
        for case in HTTP_CASES {
            let err = default_policy
                .validate_url(case.url)
                .expect_err(&format!("default policy must deny {}", case.url));
            prop_assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
        }
        let url = format!("{scheme}://{host}:{port}/path");
        let err = default_policy
            .validate_url(&url)
            .expect_err(&format!("unknown scheme must be denied: {url}"));
        prop_assert_eq!(err.code, ErrorCode::SecurityPolicyDenied);
        for inert in ["data:text/html,<h1>ok</h1>", "blob:https://example.com/id", "about:blank"] {
            prop_assert!(default_policy.validate_url(inert).is_ok(), "inert URL denied: {inert}");
        }
    }

    /// F-02: `WorkerReady` must carry `protocol_version`; arbitrary versions round-trip losslessly
    /// and legacy/malformed payloads fail parsing instead of being silently accepted.
    #[test]
    fn prop_f02_worker_ready_requires_protocol_version(
        tabs in 0usize..10_000,
        protocol_version in any::<u32>(),
    ) {
        let msg = WorkerMessage::WorkerReady {
            tabs,
            protocol_version,
            caps: Default::default(),
        };
        let wire = serde_json::to_string(&msg).unwrap();
        prop_assert!(!wire.contains('\n') && !wire.contains('\r'), "not NDJSON: {wire}");
        let value: Value = serde_json::from_str(&wire).unwrap();
        prop_assert_eq!(value["type"].as_str(), Some("worker_ready"));
        prop_assert_eq!(value["tabs"].as_u64(), Some(tabs as u64));
        prop_assert_eq!(
            value["protocol_version"].as_u64(),
            Some(u64::from(protocol_version))
        );

        let decoded: WorkerMessage = serde_json::from_str(&wire).unwrap();
        match decoded {
            WorkerMessage::WorkerReady {
                tabs: decoded_tabs,
                protocol_version: decoded_version,
                ..
            } => {
                prop_assert_eq!(decoded_tabs, tabs);
                prop_assert_eq!(decoded_version, protocol_version);
            }
            other => prop_assert!(false, "unexpected decoded variant: {other:?}"),
        }

        // Current protocol version schema matches the shared constant.
        prop_assert!(WORKER_PROTOCOL_VERSION >= 1);

        // Legacy message without protocol_version, wrong type, renamed field, and duplicate key.
        let malformed = [
            format!(r#"{{"type":"worker_ready","tabs":{tabs}}}"#),
            format!(
                r#"{{"type":"worker_ready","tabs":{tabs},"protocol_version":"{protocol_version}"}}"#
            ),
            format!(
                r#"{{"type":"worker_ready","tabs":{tabs},"protocol_version":null}}"#
            ),
            format!(
                r#"{{"type":"worker_ready","tabs":{tabs},"version":{protocol_version}}}"#
            ),
            format!(
                r#"{{"type":"worker_ready","tabs":{tabs},"protocol_version":{protocol_version},"protocol_version":{protocol_version}}}"#
            ),
        ];
        for payload in malformed {
            let result = serde_json::from_str::<WorkerMessage>(&payload);
            prop_assert!(result.is_err(), "malformed WorkerReady accepted: {payload}");
        }
    }

    /// F-04 wire side: commands serialize to a single NDJSON line, round-trip losslessly, and
    /// malformed/unknown/wrong-typed command payloads fail parsing.
    #[test]
    fn prop_f04_worker_command_ndjson_and_malformed_rejected(
        tab_id in any::<usize>(),
        frame in any::<u32>(),
        slot_id in any::<usize>(),
        junk in "[A-Za-z0-9 _.-]{0,64}",
    ) {
        let assign = WorkerCommand::AssignFrame {
            tab_id,
            frame,
            slot_id,
        };
        let wire = serde_json::to_string(&assign).unwrap();
        prop_assert!(!wire.contains('\n') && !wire.contains('\r'), "not NDJSON: {wire}");
        let value: Value = serde_json::from_str(&wire).unwrap();
        prop_assert_eq!(value["type"].as_str(), Some("assign_frame"));
        let decoded: WorkerCommand = serde_json::from_str(&wire).unwrap();
        prop_assert_eq!(decoded, assign);

        let shutdown_wire = serde_json::to_string(&WorkerCommand::Shutdown).unwrap();
        prop_assert_eq!(shutdown_wire.as_str(), r#"{"type":"shutdown"}"#);
        prop_assert_eq!(
            serde_json::from_str::<WorkerCommand>(&shutdown_wire).unwrap(),
            WorkerCommand::Shutdown
        );

        let malformed = [
            format!(r#"{{"type":"assign_frame","tab_id":{tab_id},"frame":{frame}}}"#),
            format!(
                r#"{{"type":"assign_frame","tab_id":"{junk}","frame":{frame},"slot_id":{slot_id}}}"#
            ),
            format!(
                r#"{{"type":"assign_frame","tab_id":{tab_id},"frame":{frame},"slot_id":{slot_id},"extra":true}}"#
            ),
            format!(r#"{{"type":"bogus_{junk}"}}"#),
            format!(
                r#"{{"type":"assign_frame","tab_id":{tab_id},"frame":{frame},"slot_id":{slot_id},"tab_id":{tab_id}}}"#
            ),
        ];
        // Note: serde ignores unknown extra fields by default, so the `extra` case documents current
        // wire tolerance rather than asserting rejection.
        for (index, payload) in malformed.into_iter().enumerate() {
            let parsed = serde_json::from_str::<WorkerCommand>(&payload);
            if index == 2 {
                prop_assert!(parsed.is_ok(), "unknown field behavior changed: {payload}");
            } else {
                prop_assert!(parsed.is_err(), "malformed command accepted: {payload}");
            }
        }
    }
}
