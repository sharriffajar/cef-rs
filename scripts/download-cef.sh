#!/usr/bin/env bash
set -euo pipefail

# Cross-platform CEF binary setup via pinned export-cef-dir, with a curl fallback for HTTPS
# proxies that use a custom CA bundle. Supported platforms: linux64, linuxarm64, macosarm64.
CEF_CRATE_VERSION="158.1.1"
CEF_VERSION="158.0.7+g8900448+chromium-158.0.8127.108"

detect_platform() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Linux:x86_64 | Linux:amd64) echo "linux64" ;;
    Linux:aarch64 | Linux:arm64) echo "linuxarm64" ;;
    Darwin:arm64) echo "macosarm64" ;;
    *)
      echo "ERROR: unsupported platform ${os}/${arch}. Supported: Linux x86_64, Linux arm64, macOS arm64." >&2
      exit 1
      ;;
  esac
}

CEF_PLATFORM="${CEF_PLATFORM:-$(detect_platform)}"
case "${CEF_PLATFORM}" in
  linux64)
    DEFAULT_ARCHIVE_NAME="cef_binary_${CEF_VERSION}_linux64_minimal.tar.bz2"
    DEFAULT_ARCHIVE_SHA1="8254a68ce46a6eff19c76ad964dcab5f5d50b02d"
    ;;
  linuxarm64)
    DEFAULT_ARCHIVE_NAME="cef_binary_${CEF_VERSION}_linuxarm64_minimal.tar.bz2"
    DEFAULT_ARCHIVE_SHA1="3631929f252895b585ed044fa4c3ee26d1d6727d"
    ;;
  macosarm64)
    DEFAULT_ARCHIVE_NAME="cef_binary_${CEF_VERSION}_macosarm64_minimal.tar.bz2"
    DEFAULT_ARCHIVE_SHA1="065a3f6ef3b792f634a000043e66904435a40b9f"
    ;;
  *)
    echo "ERROR: unsupported CEF_PLATFORM='${CEF_PLATFORM}' (expected linux64, linuxarm64, or macosarm64)." >&2
    exit 1
    ;;
esac

CEF_ARCHIVE_NAME="${CEF_ARCHIVE_NAME:-${DEFAULT_ARCHIVE_NAME}}"
CEF_ARCHIVE_SHA1="${CEF_ARCHIVE_SHA1:-${DEFAULT_ARCHIVE_SHA1}}"
CEF_ARCHIVE_URL="${CEF_ARCHIVE_URL:-https://cef-builds.spotifycdn.com/${CEF_ARCHIVE_NAME}}"
TARGET_DIR="${1:-.cef/${CEF_PLATFORM}}"
FALLBACK_TMPDIR=""

case "${TARGET_DIR%/}" in
  "" | "." | "..")
    echo "Refusing to use unsafe CEF target directory: '${TARGET_DIR}'" >&2
    exit 1
    ;;
esac

write_archive_json() {
  local dir="$1"
  cat > "${dir}/archive.json" <<EOF
{
  "type": "minimal",
  "name": "${CEF_ARCHIVE_NAME}",
  "sha1": "${CEF_ARCHIVE_SHA1}"
}
EOF
}

sha1_of() {
  local file="$1"
  if command -v sha1sum >/dev/null 2>&1; then
    sha1sum "${file}" | cut -d' ' -f1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 1 "${file}" | cut -d' ' -f1
  else
    echo "ERROR: curl fallback requires sha1sum or shasum in PATH" >&2
    return 1
  fi
}

strip_libcef() {
  local dir="$1"
  if [ "${CEF_PLATFORM}" != "linux64" ] && [ "${CEF_PLATFORM}" != "linuxarm64" ]; then
    return 0
  fi
  if [ "${CEF_SKIP_STRIP:-0}" = "1" ]; then
    echo "CEF_SKIP_STRIP=1; keeping unstripped libcef.so" >&2
    return 0
  fi
  if command -v strip >/dev/null 2>&1; then
    echo "Stripping libcef.so (--strip-unneeded) to reduce disk usage..." >&2
    if ! strip --strip-unneeded "${dir}/libcef.so"; then
      echo "WARN: strip --strip-unneeded failed; keeping original libcef.so" >&2
    fi
  else
    echo "WARN: strip not found; keeping unstripped libcef.so" >&2
  fi
}

validate_cef_dir() {
  local dir="$1" required
  if [ "${CEF_PLATFORM}" = "linux64" ] || [ "${CEF_PLATFORM}" = "linuxarm64" ]; then
    for required in libcef.so include/cef_api_versions.h; do
      if [ ! -f "${dir}/${required}" ]; then
        echo "ERROR: extracted CEF archive is missing ${required}" >&2
        return 1
      fi
    done
  else
    if [ ! -d "${dir}/Chromium Embedded Framework.framework" ] && [ ! -d "${dir}/Release/Chromium Embedded Framework.framework" ]; then
      echo "ERROR: extracted CEF archive is missing Chromium Embedded Framework.framework" >&2
      return 1
    fi
    if [ ! -f "${dir}/include/cef_api_versions.h" ]; then
      echo "ERROR: extracted CEF archive is missing include/cef_api_versions.h" >&2
      return 1
    fi
  fi
  if ! grep -q '#define CEF_API_VERSION_LAST ' "${dir}/include/cef_api_versions.h"; then
    echo "ERROR: include/cef_api_versions.h has no CEF_API_VERSION_LAST; cef-dll-sys cannot link" >&2
    return 1
  fi
}

flatten_cef_layout() {
  local dir="$1"
  if [ -d "${dir}/Release" ] || [ -d "${dir}/Resources" ]; then
    echo "Flattening CEF Release/ and Resources/ assets into ${dir}..." >&2
    if [ -d "${dir}/Release" ]; then
      cp -a "${dir}/Release/." "${dir}/"
    fi
    if [ -d "${dir}/Resources" ]; then
      cp -a "${dir}/Resources/." "${dir}/"
    fi
    rm -rf "${dir}/Release" "${dir}/Resources"
  fi
}

download_via_curl() {
  local missing=0 cmd
  for cmd in curl tar bzip2; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
      echo "ERROR: curl fallback requires '${cmd}' in PATH" >&2
      missing=1
    fi
  done
  if ! command -v sha1sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
    echo "ERROR: curl fallback requires sha1sum or shasum in PATH" >&2
    missing=1
  fi
  if [ "$missing" -ne 0 ]; then
    return 1
  fi

  local archive extract_root extracted actual_sha1
  FALLBACK_TMPDIR="$(mktemp -d "${TMPDIR:-/tmp}/cef-download.XXXXXX")"
  trap 'rm -rf "${FALLBACK_TMPDIR:-}"' EXIT

  archive="${FALLBACK_TMPDIR}/${CEF_ARCHIVE_NAME}"
  echo "Downloading pinned CEF archive via curl (uses system CA and HTTPS_PROXY):" >&2
  echo "  ${CEF_ARCHIVE_URL}" >&2
  if ! curl -fL -C - --retry 5 --retry-delay 2 --connect-timeout 30 --proto '=https' --tlsv1.2 \
    -o "${archive}" "${CEF_ARCHIVE_URL}"; then
    echo "ERROR: curl failed to download CEF archive" >&2
    return 1
  fi

  actual_sha1="$(sha1_of "${archive}")"
  if [ "${actual_sha1}" != "${CEF_ARCHIVE_SHA1}" ]; then
    echo "ERROR: CEF archive SHA1 mismatch: got ${actual_sha1}, expected ${CEF_ARCHIVE_SHA1}" >&2
    return 1
  fi

  extract_root="${FALLBACK_TMPDIR}/extract"
  mkdir -p "${extract_root}"
  echo "Extracting CEF archive..." >&2
  tar -xjf "${archive}" -C "${extract_root}"

  extracted="$(find "${extract_root}" -mindepth 1 -maxdepth 1 -type d -name 'cef_binary_*' | head -n 1)"
  if [ -z "${extracted}" ] && { [ -f "${extract_root}/libcef.so" ] || [ -f "${extract_root}/libcef.dll" ]; }; then
    extracted="${extract_root}"
  fi
  if [ -z "${extracted}" ]; then
    echo "ERROR: extracted CEF archive did not contain a cef_binary_* directory" >&2
    return 1
  fi

  flatten_cef_layout "${extracted}"
  validate_cef_dir "${extracted}" || return 1

  rm -rf "${TARGET_DIR}"
  mkdir -p "$(dirname "${TARGET_DIR}")"
  mv "${extracted}" "${TARGET_DIR}"
  write_archive_json "${TARGET_DIR}"
  strip_libcef "${TARGET_DIR}"

  rm -rf "${FALLBACK_TMPDIR}"
  FALLBACK_TMPDIR=""
  trap - EXIT
  return 0
}

exported=0
if command -v export-cef-dir >/dev/null 2>&1; then
  exported=1
else
  echo "Installing export-cef-dir == ${CEF_CRATE_VERSION}..." >&2
  if cargo install export-cef-dir --version "=${CEF_CRATE_VERSION}" --locked; then
    exported=1
  else
    echo "WARN: export-cef-dir unavailable; trying curl fallback" >&2
  fi
fi

mkdir -p "$(dirname "${TARGET_DIR}")"
if [ "${exported}" -eq 1 ] && export-cef-dir --force "${TARGET_DIR}"; then
  flatten_cef_layout "${TARGET_DIR}"
  validate_cef_dir "${TARGET_DIR}"
  write_archive_json "${TARGET_DIR}"
  strip_libcef "${TARGET_DIR}"
else
  echo "WARN: export-cef-dir failed (custom HTTPS proxy/CA?); falling back to curl" >&2
  if ! download_via_curl; then
    echo "ERROR: CEF download failed via both export-cef-dir and curl fallback" >&2
    exit 1
  fi
fi

ABS_CEF_DIR="$(cd "${TARGET_DIR}" && pwd)"
echo "CEF (${CEF_PLATFORM}) ready at: ${ABS_CEF_DIR}" >&2
echo "Run the following in your shell before building cef-rs-worker:" >&2
echo "  export CEF_PATH=\"${ABS_CEF_DIR}\"" >&2
echo "  cargo build -p cef-rs-worker" >&2
