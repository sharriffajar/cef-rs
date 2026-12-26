use crate::error::{ErrorCode, RenderResult, StructuredError};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use url::Url;

fn denied(message: impl Into<String>, hint: impl Into<String>) -> StructuredError {
    StructuredError::new(ErrorCode::SecurityPolicyDenied, message, hint, false)
}

fn invalid_arg(message: impl Into<String>, hint: impl Into<String>) -> StructuredError {
    StructuredError::new(ErrorCode::InvalidArguments, message, hint, false)
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SecurityPolicy {
    pub allow_origins: Vec<String>,
    pub allow_file_root: Option<PathBuf>,
    pub allowed_dir: Option<PathBuf>,
}

impl SecurityPolicy {
    pub fn validate_url(&self, raw_url: &str) -> RenderResult<()> {
        let parsed = Url::parse(raw_url).map_err(|err| {
            invalid_arg(
                format!("Invalid URL '{raw_url}': {err}"),
                "Provide a valid http://, https://, or file:// URL.",
            )
        })?;

        match parsed.scheme() {
            "http" | "https" => self.validate_http_url(&parsed),
            "file" => self.validate_file_url(&parsed),
            "data" | "blob" | "about" => Ok(()),
            scheme => Err(denied(
                format!("URL scheme '{scheme}' is not permitted by security policy."),
                "Use http://, https://, or file:// (with --allow-file-root).",
            )),
        }
    }

    fn validate_http_url(&self, url: &Url) -> RenderResult<()> {
        let host = url.host_str().ok_or_else(|| {
            invalid_arg(
                format!("URL '{url}' is missing a host."),
                "Provide a complete URL such as http://127.0.0.1:3000.",
            )
        })?;

        if is_blocked_metadata_host(host) {
            return Err(denied(
                format!("Blocked SSRF access to cloud metadata/link-local host '{host}'."),
                "Cloud metadata and link-local hosts are unconditionally denied.",
            ));
        }

        let origin = normalize_origin(url);
        let allowed = self.allow_origins.iter().any(|entry| {
            Url::parse(entry)
                .map(|u| normalize_origin(&u) == origin)
                .unwrap_or_else(|_| entry.trim_end_matches('/') == origin)
        });
        if allowed {
            return Ok(());
        }

        if is_default_loopback_host(host) {
            return Err(denied(
                format!("Loopback origin '{origin}' is denied unless explicitly allowed."),
                format!("Pass --allow-origin {origin} to explicitly allow this loopback origin."),
            ));
        }

        Err(denied(
            format!("Origin '{origin}' is denied by default SSRF security policy."),
            "Pass --allow-origin <origin> (or allow_origins) to explicitly allow this origin.",
        ))
    }

    fn validate_file_url(&self, url: &Url) -> RenderResult<()> {
        let root = self.allow_file_root.as_ref().ok_or_else(|| {
            denied(
                format!("file:// URL '{url}' is denied because --allow-file-root is not configured."),
                "Pass --allow-file-root <directory> to allow local file:// scenes within that root.",
            )
        })?;
        let canonical_root = canonicalize_existing(root, "allow_file_root")?;
        let target_path = url.to_file_path().map_err(|_| {
            invalid_arg(
                format!("Invalid file:// URL path '{url}'."),
                "Provide an absolute file:///path/to/scene.html URL.",
            )
        })?;
        let canonical_target = std::fs::canonicalize(&target_path).map_err(|err| {
            denied(
                format!(
                    "file:// target '{}' cannot be resolved: {err}",
                    target_path.display()
                ),
                "Ensure the target file exists inside --allow-file-root.",
            )
        })?;
        if !canonical_target.starts_with(&canonical_root) {
            return Err(denied(
                format!(
                    "file:// target '{}' escapes --allow-file-root '{}'.",
                    canonical_target.display(),
                    canonical_root.display()
                ),
                "Serve the scene from inside --allow-file-root or adjust --allow-file-root.",
            ));
        }
        Ok(())
    }

    pub fn validate_output_path(&self, output_path: &Path) -> RenderResult<PathBuf> {
        if has_parent_dir_traversal(output_path) {
            return Err(denied(
                format!(
                    "Output path '{}' contains forbidden '..' traversal segments.",
                    output_path.display()
                ),
                "Provide a clean relative or absolute output path without '..' components.",
            ));
        }
        let parent = output_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = output_path.file_name().ok_or_else(|| {
            invalid_arg(
                format!(
                    "Output path '{}' must include a file name.",
                    output_path.display()
                ),
                "Provide a valid output file path.",
            )
        })?;
        let canonical_parent = std::fs::canonicalize(parent).map_err(|err| {
            invalid_arg(
                format!(
                    "Output parent directory '{}' does not exist or is inaccessible: {err}",
                    parent.display()
                ),
                "Create the output directory before rendering.",
            )
        })?;
        let resolved = canonical_parent.join(file_name);
        if let Some(allowed) = &self.allowed_dir {
            let canonical_allowed = canonicalize_existing(allowed, "allowed_dir")?;
            if !resolved.starts_with(&canonical_allowed) {
                return Err(denied(
                    format!(
                        "Output path '{}' escapes --allowed-dir '{}'.",
                        resolved.display(),
                        canonical_allowed.display()
                    ),
                    "Choose an output path inside --allowed-dir.",
                ));
            }
        }
        Ok(resolved)
    }

    pub fn validate_existing_input_path(&self, input_path: &Path) -> RenderResult<PathBuf> {
        let canonical = std::fs::canonicalize(input_path).map_err(|err| {
            invalid_arg(
                format!(
                    "Input file '{}' does not exist or cannot be read: {err}",
                    input_path.display()
                ),
                "Verify the input file path exists and is readable.",
            )
        })?;
        if let Some(allowed) = &self.allowed_dir {
            let canonical_allowed = canonicalize_existing(allowed, "allowed_dir")?;
            if !canonical.starts_with(&canonical_allowed) {
                return Err(denied(
                    format!(
                        "Input path '{}' escapes --allowed-dir '{}'.",
                        canonical.display(),
                        canonical_allowed.display()
                    ),
                    "Place input assets inside --allowed-dir.",
                ));
            }
        }
        Ok(canonical)
    }
}

fn canonicalize_existing(path: &Path, label: &str) -> RenderResult<PathBuf> {
    std::fs::canonicalize(path).map_err(|err| {
        denied(
            format!(
                "Configured --{} '{}' cannot be resolved: {err}",
                label.replace('_', "-"),
                path.display()
            ),
            format!(
                "Verify that --{} points to an existing directory.",
                label.replace('_', "-")
            ),
        )
    })
}

fn has_parent_dir_traversal(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn normalize_origin(url: &Url) -> String {
    let scheme = url.scheme().to_ascii_lowercase();
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    match url.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

fn is_default_loopback_host(host: &str) -> bool {
    let stripped = host
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.');
    if stripped.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match stripped.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4 == Ipv4Addr::LOCALHOST,
        Ok(IpAddr::V6(v6)) => v6 == Ipv6Addr::LOCALHOST,
        Err(_) => false,
    }
}

/// Unconditionally blocks cloud metadata endpoints and all IPv4/IPv6 link-local addresses
/// (including trailing-dot FQDNs, IPv4-mapped `::ffff:169.254.*`, IPv4-compatible `::169.254.*`,
/// Alibaba Cloud `100.100.100.200`, and AWS IMDSv2 IPv6 ULA `fd00:ec2::254`).
fn is_blocked_metadata_host(host: &str) -> bool {
    const ALIBABA_METADATA_V4: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);
    const AWS_IMDS_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

    let stripped = host
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if matches!(
        stripped.as_str(),
        "metadata.google.internal"
            | "metadata.goog"
            | "metadata.azure.com"
            | "instance-data"
            | "instance-data.ec2.internal"
    ) {
        return true;
    }
    let is_blocked_v4 = |v4: Ipv4Addr| v4.is_link_local() || v4 == ALIBABA_METADATA_V4;
    match stripped.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => is_blocked_v4(v4),
        Ok(IpAddr::V6(v6)) => {
            let is_v6_link_local = (v6.segments()[0] & 0xffc0) == 0xfe80;
            #[allow(deprecated)]
            let embedded_v4_blocked = v6
                .to_ipv4_mapped()
                .or_else(|| v6.to_ipv4())
                .is_some_and(is_blocked_v4);
            is_v6_link_local || v6 == AWS_IMDS_V6 || embedded_v4_blocked
        }
        Err(_) => false,
    }
}
