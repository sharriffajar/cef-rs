#!/usr/bin/env bash
set -euo pipefail

RENDERER="${1:?usage: ci-smoke.sh <renderer-bin> [cef-dir] [scene-dir]}"
CEF_DIR="${2:-${CEF_PATH:?CEF_PATH is not set}}"
SCENE_DIR="${3:-$(pwd)/js-bridge}"
SCENE_DIR="$(cd "$SCENE_DIR" && pwd)"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

run_preview() {
  local prefix="$1"
  "$RENDERER" render-frame \
    --cef-dir "$CEF_DIR" \
    --allow-file-root "$SCENE_DIR" \
    --url "file://$SCENE_DIR/test-scene.html" \
    --frame 0 --frame 15 --frame 45 --frame 59 \
    --width 640 --height 360 --fps 30 \
    --output "$WORK_DIR/${prefix}_{frame}.png" \
    --overwrite --json >/dev/null
}

run_render() {
  local name="$1"
  "$RENDERER" render \
    --cef-dir "$CEF_DIR" \
    --allow-file-root "$SCENE_DIR" \
    --url "file://$SCENE_DIR/test-scene.html" \
    --width 640 --height 360 --fps 30 --total-frames 16 \
    --workers 2 \
    --output "$WORK_DIR/${name}.mp4" \
    --progress-format none --overwrite --json >/dev/null
}

echo "==> Rendering preview frames twice for deterministic PNG hashes"
run_preview run1
run_preview run2
for suffix in 000000 000015 000045 000059; do
  cmp "$WORK_DIR/run1_$suffix.png" "$WORK_DIR/run2_$suffix.png"
done
# Frames 45..59 are an intentional static hold in test-scene.html.
cmp "$WORK_DIR/run1_000045.png" "$WORK_DIR/run1_000059.png"

echo "==> Rendering 16-frame MP4 twice with 2 workers"
run_render run1
run_render run2

for name in run1 run2; do
  mp4="$WORK_DIR/$name.mp4"
  ffmpeg -v error -i "$mp4" -f null -
  frame_count="$(ffprobe -v error -count_frames -select_streams v:0 \
    -show_entries stream=nb_read_frames -of default=nokey=1:noprint_wrappers=1 "$mp4")"
  if [ "$frame_count" != "16" ]; then
    echo "Expected 16 decoded video frames in $mp4, got '$frame_count'" >&2
    exit 1
  fi
  ffmpeg -v error -i "$mp4" -map 0:v:0 -f framemd5 - | grep -v '^#' > "$WORK_DIR/$name.framemd5"
done
cmp "$WORK_DIR/run1.framemd5" "$WORK_DIR/run2.framemd5"

echo "==> Verifying decoded pixels are non-blank"
python3 - "$WORK_DIR/run1_000015.png" "$WORK_DIR/run1.mp4" <<'PY'
import subprocess
import sys

for path in sys.argv[1:]:
    raw = subprocess.check_output(
        [
            "ffmpeg", "-v", "error", "-i", path,
            "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-",
        ]
    )
    if len(raw) < 3 or max(raw) - min(raw) < 20:
        raise SystemExit(f"blank or invalid decoded frame from {path}")

print("E2E smoke OK: deterministic previews and decoded frames, 16-frame MP4 x2, non-blank pixels")
PY
