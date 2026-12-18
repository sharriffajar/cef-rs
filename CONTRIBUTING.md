# Contributing to cef-rs-renderer

Thank you for contributing to `cef-rs-renderer`!

## Code & Language Standards

1. **100% English Codebase:** All source code, comments, CLI help text, error messages, MCP tool descriptions, scripts, and documentation must be written in clear, idiomatic English.
2. **MIT License Compatibility:** All Rust dependencies must satisfy the allowlist enforced in `deny.toml`. Never vendor CEF or FFmpeg binaries into git, and never statically link FFmpeg.
3. **2-Binary Isolation:** Never add `cef` or `libcef` dependencies to `crates/core`, `crates/encoder`, `crates/runtime`, `crates/mcp`, or `crates/cli`. All CEF APIs belong exclusively in `crates/cef-worker`.
4. **Clean `stdout` Discipline:** In `--json` CLI mode and MCP `stdio` mode, `stdout` must contain only structured JSON / JSON-RPC 2.0 payloads. Route all diagnostics and progress events to `stderr`.

## Local Verification Checklist

Before opening a pull request, run:

```bash
cargo fmt --all -- --check
cargo deny check licenses
cargo clippy --workspace --exclude cef-rs-worker --all-targets -- -D warnings
cargo test
```

When modifying `crates/cef-worker`, also verify with `CEF_PATH` configured:

```bash
cargo build -p cef-rs-worker
cargo clippy -p cef-rs-worker --all-targets -- -D warnings
```
