#!/usr/bin/env bash
set -euo pipefail

# Automated non-proprietary CEF binary setup via pinned export-cef-dir (tauri-apps/cef-rs).
CEF_CRATE_VERSION="158.1.1"
TARGET_DIR="${1:-.cef/linux64}"

echo "Installing export-cef-dir == ${CEF_CRATE_VERSION}..." >&2
if ! command -v export-cef-dir >/dev/null 2>&1; then
  cargo install export-cef-dir --version "=${CEF_CRATE_VERSION}" --locked
fi

mkdir -p "$(dirname "${TARGET_DIR}")"
echo "Exporting CEF binaries into ${TARGET_DIR}..." >&2
export-cef-dir --force "${TARGET_DIR}"

ABS_CEF_DIR="$(cd "${TARGET_DIR}" && pwd)"
echo "CEF ready at: ${ABS_CEF_DIR}" >&2
echo "Run the following in your shell before building cef-rs-worker:" >&2
echo "  export CEF_PATH=\"${ABS_CEF_DIR}\"" >&2
echo "  cargo build -p cef-rs-worker" >&2
