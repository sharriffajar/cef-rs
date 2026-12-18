#!/usr/bin/env python3
"""Robustness and determinism suite for cef-rs-renderer.

Intended to run on Kaggle/Colab after a release build of `cef-rs-renderer` and
`cef-rs-worker` plus CEF binaries are available. It exercises previews, multi-worker
renders, Remotion fixture stepping, audio muxing, failure paths, and MCP cancellation,
then writes JSON and Markdown reports under `--work-dir`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import queue
import shutil
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any, Callable, Optional

try:
    import psutil
except ImportError:  # pragma: no cover - handled in main
    psutil = None


STALL_FIXTURE = """<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <title>cef-rs-renderer Stall Fixture</title>
  </head>
  <body>
    <script>
      if (window.__RENDER_BRIDGE__) {
        window.__RENDER_BRIDGE__.register({
          onSeekFrame() {
            return new Promise(() => {});
          },
        });
      }
    </script>
  </body>
</html>
"""


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def tree_rss_bytes(pid: int) -> int:
    if psutil is None:
        return 0
    try:
        root = psutil.Process(pid)
        procs = [root] + root.children(recursive=True)
    except psutil.Error:
        return 0
    total = 0
    for proc in procs:
        try:
            total += proc.memory_info().rss
        except psutil.Error:
            pass
    return total


def kill_process_tree(pid: int) -> None:
    if psutil is not None:
        try:
            root = psutil.Process(pid)
            procs = root.children(recursive=True) + [root]
            for proc in procs:
                try:
                    proc.kill()
                except psutil.Error:
                    pass
            psutil.wait_procs(procs, timeout=5)
        except psutil.Error:
            pass
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def last_json_object(text: str) -> Optional[dict[str, Any]]:
    for line in reversed(text.splitlines()):
        line = line.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(obj, dict) and "ok" in obj:
            return obj
    return None


def run_process(
    cmd: list[str],
    cwd: Path,
    stdout_path: Path,
    stderr_path: Path,
    timeout_sec: float,
    env: Optional[dict[str, str]] = None,
) -> dict[str, Any]:
    stdout_path.parent.mkdir(parents=True, exist_ok=True)
    stderr_path.parent.mkdir(parents=True, exist_ok=True)
    start = time.monotonic()
    peak_rss = 0
    timed_out = False
    with stdout_path.open("wb") as out_f, stderr_path.open("wb") as err_f:
        proc = subprocess.Popen(
            cmd,
            cwd=str(cwd),
            env=env,
            stdout=out_f,
            stderr=err_f,
            start_new_session=True,
        )
        while proc.poll() is None:
            peak_rss = max(peak_rss, tree_rss_bytes(proc.pid))
            if time.monotonic() - start > timeout_sec:
                timed_out = True
                kill_process_tree(proc.pid)
                break
            time.sleep(0.1)
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            kill_process_tree(proc.pid)
            proc.wait(timeout=10)
    elapsed = time.monotonic() - start
    return {
        "cmd": cmd,
        "exit_code": proc.returncode,
        "timed_out": timed_out,
        "elapsed_sec": round(elapsed, 3),
        "peak_rss_mb": round(peak_rss / (1024 * 1024), 2),
        "stdout_path": str(stdout_path),
        "stderr_path": str(stderr_path),
        "stdout": stdout_path.read_text(errors="replace"),
        "stderr": stderr_path.read_text(errors="replace"),
    }


def tail(text: str, limit: int = 1200) -> str:
    text = text.strip()
    return text if len(text) <= limit else text[-limit:]


def require_ok(res: dict[str, Any], label: str) -> dict[str, Any]:
    if res["timed_out"]:
        raise AssertionError(
            f"{label} timed out; stderr tail: {tail(res['stderr'])}"
        )
    if res["exit_code"] != 0:
        raise AssertionError(
            f"{label} exited with {res['exit_code']}; stderr tail: {tail(res['stderr'])}"
        )
    data = last_json_object(res["stdout"])
    if not data or data.get("ok") is not True:
        raise AssertionError(
            f"{label} did not return ok=true JSON; stdout tail: {tail(res['stdout'])}"
        )
    return data


def ffmpeg_first_frame_rgb(path: Path) -> bytes:
    proc = subprocess.run(
        [
            "ffmpeg",
            "-v",
            "error",
            "-i",
            str(path),
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        raise AssertionError(
            f"ffmpeg failed decoding first frame of {path}: {tail(proc.stderr.decode(errors='replace'))}"
        )
    return proc.stdout


def assert_nonblank_frame(path: Path) -> None:
    raw = ffmpeg_first_frame_rgb(path)
    if len(raw) < 3 or max(raw) - min(raw) < 20:
        raise AssertionError(f"decoded frame from {path} is blank or empty")


def decode_video(path: Path) -> None:
    proc = subprocess.run(
        ["ffmpeg", "-v", "error", "-i", str(path), "-f", "null", "-"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        raise AssertionError(
            f"ffmpeg decode check failed for {path}: {tail(proc.stderr.decode(errors='replace'))}"
        )


def probe_video(path: Path) -> dict[str, Any]:
    proc = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height,nb_read_frames",
            "-of",
            "json",
            str(path),
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        raise AssertionError(
            f"ffprobe failed for {path}: {tail(proc.stderr.decode(errors='replace'))}"
        )
    streams = json.loads(proc.stdout).get("streams", [])
    if not streams:
        raise AssertionError(f"no video stream found in {path}")
    return streams[0]


def probe_image_size(path: Path) -> tuple[int, int]:
    proc = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
            str(path),
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        raise AssertionError(
            f"ffprobe failed for {path}: {tail(proc.stderr.decode(errors='replace'))}"
        )
    parts = proc.stdout.decode().strip().split(",")
    if len(parts) != 2:
        raise AssertionError(f"unexpected image dimensions for {path}: {parts!r}")
    return int(parts[0]), int(parts[1])


def video_frame_md5_digest(path: Path) -> tuple[str, int]:
    proc = subprocess.run(
        [
            "ffmpeg",
            "-v",
            "error",
            "-i",
            str(path),
            "-map",
            "0:v:0",
            "-f",
            "framemd5",
            "-",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        raise AssertionError(
            f"framemd5 failed for {path}: {tail(proc.stderr.decode(errors='replace'))}"
        )
    lines = [
        line
        for line in proc.stdout.decode().splitlines()
        if line and not line.startswith("#")
    ]
    digest = hashlib.sha256("\n".join(lines).encode()).hexdigest()
    return digest, len(lines)


def probe_audio_stream(path: Path) -> Optional[dict[str, Any]]:
    proc = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,channels,sample_rate",
            "-of",
            "json",
            str(path),
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        return None
    streams = json.loads(proc.stdout).get("streams", [])
    return streams[0] if streams else None


class Suite:
    def __init__(
        self,
        renderer: Path,
        cef_dir: Path,
        scene_dir: Path,
        work_dir: Path,
        profile: str,
    ) -> None:
        self.renderer = renderer.resolve()
        self.cef_dir = cef_dir.resolve()
        self.scene_source = scene_dir.resolve()
        self.work = work_dir.resolve()
        self.work.mkdir(parents=True, exist_ok=True)
        self.profile = profile
        self.scene = self.work / "scene-fixtures"
        self.logs = self.work / "logs"
        self.previews = self.work / "previews"
        self.videos = self.work / "videos"
        self.fail_dir = self.work / "failures"
        self.cancel_dir = self.work / "cancel"
        for directory in (
            self.scene,
            self.logs,
            self.previews,
            self.videos,
            self.fail_dir,
            self.cancel_dir,
        ):
            directory.mkdir(parents=True, exist_ok=True)
        shutil.copytree(self.scene_source, self.scene, dirs_exist_ok=True)
        (self.scene / "stall-fixture.html").write_text(STALL_FIXTURE)
        self.results: list[dict[str, Any]] = []

    def url(self, name: str, query: str = "") -> str:
        uri = (self.scene / name).as_uri()
        return f"{uri}{query}"

    def log_paths(self, name: str) -> tuple[Path, Path]:
        safe = "".join(c if c.isalnum() or c in "._-" else "_" for c in name)
        return self.logs / f"{safe}.stdout.log", self.logs / f"{safe}.stderr.log"

    def run_cli(
        self,
        name: str,
        args: list[str],
        timeout_sec: float = 900,
        cwd: Optional[Path] = None,
        env: Optional[dict[str, str]] = None,
    ) -> dict[str, Any]:
        stdout_path, stderr_path = self.log_paths(name)
        return run_process(
            [str(self.renderer), *args],
            cwd=cwd or self.work,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
            timeout_sec=timeout_sec,
            env=env,
        )

    def run_case(
        self,
        name: str,
        fn: Callable[[], dict[str, Any]],
    ) -> tuple[bool, Optional[dict[str, Any]]]:
        print(f"[ RUN ] {name}", flush=True)
        try:
            metrics = fn() or {}
            self.results.append(
                {"name": name, "status": "PASS", "metrics": metrics}
            )
            print(
                f"[ PASS] {name} elapsed={metrics.get('elapsed_sec', '?')}s "
                f"peak_rss={metrics.get('peak_rss_mb', '?')}MB",
                flush=True,
            )
            return True, metrics
        except Exception as exc:  # noqa: BLE001 - report every failure and continue
            message = f"{type(exc).__name__}: {exc}"
            self.results.append(
                {"name": name, "status": "FAIL", "error": message}
            )
            print(f"[ FAIL] {name}: {message}", flush=True)
            return False, None

    def skip_case(self, name: str, reason: str) -> None:
        self.results.append(
            {"name": name, "status": "SKIP", "metrics": {"reason": reason}}
        )
        print(f"[ SKIP] {name}: {reason}", flush=True)

    def preview_args(
        self,
        url: str,
        frames: list[int],
        width: int,
        height: int,
        fps: int,
        output_template: Path,
        extra: Optional[list[str]] = None,
    ) -> list[str]:
        args = [
            "render-frame",
            "--cef-dir",
            str(self.cef_dir),
            "--allow-file-root",
            str(self.scene),
            "--url",
            url,
            "--width",
            str(width),
            "--height",
            str(height),
            "--fps",
            str(fps),
            "--output",
            str(output_template),
            "--overwrite",
            "--json",
        ]
        for frame in frames:
            args.extend(["--frame", str(frame)])
        if extra:
            args.extend(extra)
        return args

    def render_args(
        self,
        url: str,
        width: int,
        height: int,
        fps: int,
        total_frames: int,
        workers: int,
        output: Path,
        audio: Optional[Path] = None,
        extra: Optional[list[str]] = None,
    ) -> list[str]:
        args = [
            "render",
            "--cef-dir",
            str(self.cef_dir),
            "--allow-file-root",
            str(self.scene),
            "--url",
            url,
            "--width",
            str(width),
            "--height",
            str(height),
            "--fps",
            str(fps),
            "--total-frames",
            str(total_frames),
            "--workers",
            str(workers),
            "--output",
            str(output),
            "--progress-format",
            "none",
            "--overwrite",
            "--json",
        ]
        if audio is not None:
            args.extend(["--audio", str(audio)])
        if extra:
            args.extend(extra)
        return args

    def run_render_case(
        self,
        name: str,
        url: str,
        width: int,
        height: int,
        fps: int,
        total_frames: int,
        workers: int,
        output: Path,
        audio: Optional[Path] = None,
        extra: Optional[list[str]] = None,
        timeout_sec: float = 1800,
    ) -> dict[str, Any]:
        res = self.run_cli(
            name,
            self.render_args(
                url,
                width,
                height,
                fps,
                total_frames,
                workers,
                output,
                audio=audio,
                extra=extra,
            ),
            timeout_sec=timeout_sec,
        )
        require_ok(res, name)
        if not output.is_file():
            raise AssertionError(f"expected output MP4 was not created: {output}")
        decode_video(output)
        info = probe_video(output)
        frame_count = int(info.get("nb_read_frames", "0"))
        if frame_count != total_frames:
            raise AssertionError(
                f"expected {total_frames} decoded frames, got {frame_count}"
            )
        if int(info.get("width", "0")) != width or int(info.get("height", "0")) != height:
            raise AssertionError(
                f"unexpected video dimensions {info.get('width')}x{info.get('height')}, expected {width}x{height}"
            )
        assert_nonblank_frame(output)
        digest, digest_lines = video_frame_md5_digest(output)
        if digest_lines != total_frames:
            raise AssertionError(
                f"framemd5 returned {digest_lines} frames, expected {total_frames}"
            )
        return {
            "elapsed_sec": res["elapsed_sec"],
            "peak_rss_mb": res["peak_rss_mb"],
            "frame_count": frame_count,
            "fps": round(total_frames / max(res["elapsed_sec"], 1e-6), 2),
            "size_mb": round(output.stat().st_size / (1024 * 1024), 2),
            "video_sha256": sha256_file(output),
            "frame_md5_digest": digest,
            "codec": info.get("codec_name"),
        }

    def run_preview_case(
        self,
        name: str,
        args: list[str],
        output_paths: list[Path],
        expected_size: tuple[int, int],
        timeout_sec: float = 600,
        expect_nonblank: bool = True,
    ) -> dict[str, Any]:
        res = self.run_cli(name, args, timeout_sec=timeout_sec)
        data = require_ok(res, name)
        reported = data.get("data", {}).get("output_paths", [])
        if len(reported) != len(output_paths):
            raise AssertionError(
                f"expected {len(output_paths)} output paths, worker reported {len(reported)}"
            )
        for path in output_paths:
            if not path.is_file():
                raise AssertionError(f"expected preview file missing: {path}")
            size = probe_image_size(path)
            if size != expected_size:
                raise AssertionError(
                    f"unexpected PNG dimensions for {path}: {size}, expected {expected_size}"
                )
            if expect_nonblank:
                assert_nonblank_frame(path)
        return {
            "elapsed_sec": res["elapsed_sec"],
            "peak_rss_mb": res["peak_rss_mb"],
            "outputs": len(output_paths),
            "png_sha256": [sha256_file(path) for path in output_paths],
        }

    def write_reports(self) -> None:
        report_json = self.work / "robustness-report.json"
        report_md = self.work / "robustness-report.md"
        metadata = {
            "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "profile": self.profile,
            "renderer": str(self.renderer),
            "cef_dir": str(self.cef_dir),
            "scene_dir": str(self.scene),
            "work_dir": str(self.work),
            "python": sys.version,
            "platform": platform.platform(),
            "cpu_count": os.cpu_count(),
        }
        try:
            metadata["memory_total_gb"] = round(
                psutil.virtual_memory().total / (1024**3), 2
            )
        except Exception:  # noqa: BLE001
            pass
        passed = sum(1 for r in self.results if r["status"] == "PASS")
        failed = sum(1 for r in self.results if r["status"] == "FAIL")
        skipped = sum(1 for r in self.results if r["status"] == "SKIP")
        payload = {
            "metadata": metadata,
            "summary": {
                "passed": passed,
                "failed": failed,
                "skipped": skipped,
                "total": len(self.results),
            },
            "results": self.results,
        }
        report_json.write_text(json.dumps(payload, indent=2) + "\n")

        lines = [
            "# cef-rs-renderer robustness report",
            "",
            f"- Profile: `{self.profile}`",
            f"- Renderer: `{self.renderer}`",
            f"- CPU count: `{metadata.get('cpu_count')}` | Memory: `{metadata.get('memory_total_gb', '?')} GB`",
            f"- Platform: `{metadata.get('platform')}`",
            f"- Result: **{passed} passed, {failed} failed, {skipped} skipped**",
            "",
            "| Test | Status | Elapsed (s) | Peak RSS (MB) | Notes |",
            "| :--- | :--- | ---: | ---: | :--- |",
        ]
        for result in self.results:
            metrics = result.get("metrics", {})
            elapsed = metrics.get("elapsed_sec", "")
            rss = metrics.get("peak_rss_mb", "")
            if result["status"] == "FAIL":
                notes = result.get("error", "")
            elif result["status"] == "SKIP":
                notes = metrics.get("reason", "")
            else:
                bits = []
                if "frame_count" in metrics:
                    bits.append(f"frames={metrics['frame_count']}")
                if "fps" in metrics:
                    bits.append(f"fps={metrics['fps']}")
                if "size_mb" in metrics:
                    bits.append(f"size={metrics['size_mb']}MB")
                if "outputs" in metrics:
                    bits.append(f"outputs={metrics['outputs']}")
                notes = ", ".join(bits)
            notes = notes.replace("|", "\\|").replace("\n", " ")
            lines.append(
                f"| `{result['name']}` | {result['status']} | {elapsed} | {rss} | {notes} |"
            )
        lines.extend(
            [
                "",
                f"Full metrics: `{report_json}`",
                f"Command logs: `{self.logs}`",
                "",
            ]
        )
        report_md.write_text("\n".join(lines))
        print(f"\nReport JSON: {report_json}")
        print(f"Report Markdown: {report_md}")


class McpClient:
    def __init__(self, cmd: list[str], cwd: Path, stderr_path: Path) -> None:
        stderr_path.parent.mkdir(parents=True, exist_ok=True)
        self._stderr_f = stderr_path.open("wb")
        self.proc = subprocess.Popen(
            cmd,
            cwd=str(cwd),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self._stderr_f,
            text=True,
            bufsize=1,
        )
        self._queue: "queue.Queue[str]" = queue.Queue()
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()
        self._next_id = 1

    def _read_loop(self) -> None:
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            self._queue.put(line)

    def send(self, payload: dict[str, Any]) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(payload) + "\n")
        self.proc.stdin.flush()

    def notify(self, method: str, params: Optional[dict[str, Any]] = None) -> None:
        payload: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            payload["params"] = params
        self.send(payload)

    def request(
        self,
        method: str,
        params: Optional[dict[str, Any]],
        timeout_sec: float = 30,
    ) -> dict[str, Any]:
        request_id = self._next_id
        self._next_id += 1
        payload: dict[str, Any] = {
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
        }
        if params is not None:
            payload["params"] = params
        self.send(payload)
        deadline = time.monotonic() + timeout_sec
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(
                    f"MCP request {method} timed out after {timeout_sec}s"
                )
            try:
                line = self._queue.get(timeout=remaining)
            except queue.Empty as exc:
                raise TimeoutError(
                    f"MCP request {method} timed out after {timeout_sec}s"
                ) from exc
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                continue
            if msg.get("id") == request_id:
                return msg

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any],
        timeout_sec: float = 60,
    ) -> tuple[bool, list[str], dict[str, Any]]:
        response = self.request(
            "tools/call",
            {"name": name, "arguments": arguments},
            timeout_sec=timeout_sec,
        )
        if "error" in response:
            raise AssertionError(f"MCP {name} returned JSON-RPC error: {response['error']}")
        result = response.get("result", {})
        texts = [
            block.get("text", "")
            for block in result.get("content", [])
            if block.get("type") == "text"
        ]
        return bool(result.get("isError", False)), texts, result

    def close(self) -> None:
        try:
            if self.proc.stdin is not None:
                self.proc.stdin.close()
        except Exception:  # noqa: BLE001
            pass
        try:
            self.proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            kill_process_tree(self.proc.pid)
            self.proc.wait(timeout=10)
        try:
            self._stderr_f.close()
        except Exception:  # noqa: BLE001
            pass


def setup_scene(suite: Suite) -> tuple[str, str, str]:
    return (
        suite.url("test-scene.html"),
        suite.url("test-scene.html", "?inject_error=1"),
        suite.url("remotion-fixture.html"),
    )


def run_suite(suite: Suite) -> int:
    full = suite.profile == "full"
    test_url, inject_error_url, remotion_url = setup_scene(suite)

    # ------------------------------------------------------------------ previews
    def preview_determinism() -> dict[str, Any]:
        frames = [0, 15, 45, 59]
        templates = [
            suite.previews / "three_run1_{frame}.png",
            suite.previews / "three_run2_{frame}.png",
        ]
        results = []
        for idx, template in enumerate(templates, 1):
            args = suite.preview_args(
                test_url, frames, 640, 360, 30, template
            )
            paths = [
                suite.previews / f"three_run{idx}_{frame:06d}.png"
                for frame in frames
            ]
            results.append(
                suite.run_preview_case(
                    f"preview_three_run{idx}",
                    args,
                    paths,
                    (640, 360),
                )
            )
        hashes1 = results[0]["png_sha256"]
        hashes2 = results[1]["png_sha256"]
        if hashes1 != hashes2:
            raise AssertionError(
                f"preview PNG hashes differ between runs: {hashes1} != {hashes2}"
            )
        # Frames 45..59 are an intentional static hold in test-scene.html.
        if hashes1[2] != hashes1[3]:
            raise AssertionError("static hold frames 45 and 59 produced different PNG hashes")
        return {
            "elapsed_sec": round(results[0]["elapsed_sec"] + results[1]["elapsed_sec"], 3),
            "peak_rss_mb": max(results[0]["peak_rss_mb"], results[1]["peak_rss_mb"]),
            "outputs": 8,
            "static_hold_equal": True,
            "run1_sha256": hashes1,
            "run2_sha256": hashes2,
        }

    suite.run_case("preview_three_determinism", preview_determinism)

    def preview_1080p() -> dict[str, Any]:
        frames = [0, 30]
        template = suite.previews / "three_hd_{frame}.png"
        paths = [suite.previews / f"three_hd_{frame:06d}.png" for frame in frames]
        return suite.run_preview_case(
            "preview_three_1080p",
            suite.preview_args(
                test_url,
                frames,
                1920,
                1080,
                30,
                template,
                extra=["--frame-timeout-ms", "60000"],
            ),
            paths,
            (1920, 1080),
        )

    if full:
        suite.run_case("preview_three_1080p", preview_1080p)
    else:
        suite.skip_case("preview_three_1080p", "skipped in quick profile")

    def preview_remotion() -> dict[str, Any]:
        frames = [0, 5, 11]
        template = suite.previews / "remotion_{frame}.png"
        paths = [suite.previews / f"remotion_{frame:06d}.png" for frame in frames]
        metrics = suite.run_preview_case(
            "preview_remotion",
            suite.preview_args(
                remotion_url,
                frames,
                640,
                360,
                30,
                template,
                extra=["--total-frames", "60"],
            ),
            paths,
            (640, 360),
        )
        if len(set(metrics["png_sha256"])) != len(frames):
            raise AssertionError("Remotion fixture preview frames should be distinct")
        return metrics

    suite.run_case("preview_remotion_adapter", preview_remotion)

    # ------------------------------------------------------------------ renders
    worker_counts = [1, 2, 4] if full else [1, 2]
    base_frames = 30
    worker_digests: dict[int, str] = {}

    def make_worker_case(workers: int) -> Callable[[], dict[str, Any]]:
        def case() -> dict[str, Any]:
            output = suite.videos / f"workers_{workers}.mp4"
            metrics = suite.run_render_case(
                f"render_workers_{workers}",
                test_url,
                640,
                360,
                30,
                base_frames,
                workers,
                output,
            )
            worker_digests[workers] = metrics["frame_md5_digest"]
            return metrics

        return case

    worker_ok: dict[int, bool] = {}
    for workers in worker_counts:
        ok, _ = suite.run_case(f"render_workers_{workers}", make_worker_case(workers))
        worker_ok[workers] = ok

    def worker_determinism() -> dict[str, Any]:
        if not all(worker_ok.values()):
            raise AssertionError(
                f"worker runs failed: {[w for w, ok in worker_ok.items() if not ok]}"
            )
        unique = set(worker_digests.values())
        if len(unique) != 1:
            raise AssertionError(
                f"decoded frames differ across worker counts: {worker_digests}"
            )
        return {
            "workers": worker_counts,
            "outputs": len(worker_counts),
            "frame_md5_digest": next(iter(unique)),
        }

    suite.run_case("render_worker_count_determinism", worker_determinism)

    def sustained_render() -> dict[str, Any]:
        frames = 120 if full else 60
        return suite.run_render_case(
            "render_sustained",
            test_url,
            640,
            360,
            30,
            frames,
            2,
            suite.videos / "sustained_2workers.mp4",
            timeout_sec=2400,
        )

    suite.run_case("render_sustained_2workers", sustained_render)

    def hd_render() -> dict[str, Any]:
        width, height, frames = (1920, 1080, 30) if full else (1280, 720, 16)
        return suite.run_render_case(
            "render_hd_2workers",
            test_url,
            width,
            height,
            30,
            frames,
            2,
            suite.videos / "hd_2workers.mp4",
            extra=["--frame-timeout-ms", "60000"],
            timeout_sec=3000,
        )

    suite.run_case("render_hd_2workers", hd_render)

    def remotion_render() -> dict[str, Any]:
        frames = 12 if full else 8
        return suite.run_render_case(
            "render_remotion",
            remotion_url,
            640,
            360,
            30,
            frames,
            2,
            suite.videos / "remotion_2workers.mp4",
            timeout_sec=1800,
        )

    suite.run_case("render_remotion_adapter", remotion_render)

    def audio_mux_render() -> dict[str, Any]:
        wav = suite.videos / "sine_1s.wav"
        gen = subprocess.run(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-ar",
                "48000",
                "-ac",
                "2",
                str(wav),
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            check=False,
        )
        if gen.returncode != 0:
            raise AssertionError(
                f"failed to generate test audio: {tail(gen.stderr.decode(errors='replace'))}"
            )
        output = suite.videos / "with_audio.mp4"
        metrics = suite.run_render_case(
            "render_with_audio",
            test_url,
            640,
            360,
            30,
            30,
            2,
            output,
            audio=wav,
            timeout_sec=1200,
        )
        audio = probe_audio_stream(output)
        if not audio:
            raise AssertionError("expected AAC audio stream in muxed MP4")
        metrics["audio_codec"] = audio.get("codec_name")
        return metrics

    suite.run_case("render_audio_mux", audio_mux_render)

    # ---------------------------------------------------------------- failures
    def expect_cli_failure(
        name: str,
        args: list[str],
        expected_exit: int,
        expected_code: str,
        output_path: Optional[Path] = None,
        timeout_sec: float = 120,
    ) -> dict[str, Any]:
        res = suite.run_cli(name, args, timeout_sec=timeout_sec)
        if res["timed_out"]:
            raise AssertionError(f"{name} unexpectedly timed out")
        if res["exit_code"] != expected_exit:
            raise AssertionError(
                f"{name} exit code {res['exit_code']}, expected {expected_exit}; "
                f"stderr tail: {tail(res['stderr'])}"
            )
        data = last_json_object(res["stdout"])
        if not data or data.get("ok") is not False:
            raise AssertionError(
                f"{name} did not return structured ok=false JSON; stdout tail: {tail(res['stdout'])}"
            )
        err = data.get("error", {})
        if err.get("code") != expected_code:
            raise AssertionError(
                f"{name} error code {err.get('code')!r}, expected {expected_code!r}: {err}"
            )
        if output_path is not None and output_path.exists():
            raise AssertionError(f"{name} created output file despite failure: {output_path}")
        return {
            "elapsed_sec": res["elapsed_sec"],
            "peak_rss_mb": res["peak_rss_mb"],
            "exit_code": res["exit_code"],
            "error_code": err.get("code"),
        }

    def fail_loopback() -> dict[str, Any]:
        output = suite.fail_dir / "loopback.png"
        args = suite.preview_args(
            "http://127.0.0.1:3000/scene", [0], 320, 180, 30, output
        )
        return expect_cli_failure(
            "fail_loopback_requires_allow_origin",
            args,
            13,
            "SECURITY_POLICY_DENIED",
            output,
        )

    suite.run_case("fail_loopback_requires_allow_origin", fail_loopback)

    def fail_metadata() -> dict[str, Any]:
        output = suite.fail_dir / "metadata.png"
        args = [
            "render-frame",
            "--cef-dir",
            str(suite.cef_dir),
            "--allow-origin",
            "http://169.254.169.254",
            "--url",
            "http://169.254.169.254/latest/meta-data/",
            "--frame",
            "0",
            "--width",
            "320",
            "--height",
            "180",
            "--fps",
            "30",
            "--output",
            str(output),
            "--overwrite",
            "--json",
        ]
        return expect_cli_failure(
            "fail_metadata_denied_even_if_allowlisted",
            args,
            13,
            "SECURITY_POLICY_DENIED",
            output,
        )

    suite.run_case("fail_metadata_denied_even_if_allowlisted", fail_metadata)

    def fail_invalid_args() -> dict[str, Any]:
        output = suite.fail_dir / "invalid.png"
        args = suite.preview_args(test_url, [0], 641, 360, 30, output)
        return expect_cli_failure(
            "fail_invalid_odd_dimensions",
            args,
            13,
            "INVALID_ARGUMENTS",
            output,
        )

    suite.run_case("fail_invalid_odd_dimensions", fail_invalid_args)

    def fail_js_error() -> dict[str, Any]:
        output = suite.fail_dir / "js_error.png"
        args = suite.preview_args(
            inject_error_url,
            [1],
            640,
            360,
            30,
            output,
            extra=["--total-frames", "10", "--frame-timeout-ms", "15000"],
        )
        return expect_cli_failure(
            "fail_js_runtime_error",
            args,
            11,
            "JS_RUNTIME_ERROR",
            output,
            timeout_sec=180,
        )

    suite.run_case("fail_js_runtime_error", fail_js_error)

    def fail_frame_timeout() -> dict[str, Any]:
        output = suite.fail_dir / "timeout.png"
        args = suite.preview_args(
            suite.url("stall-fixture.html"),
            [0],
            640,
            360,
            30,
            output,
            extra=["--frame-timeout-ms", "1500"],
        )
        metrics = expect_cli_failure(
            "fail_frame_timeout",
            args,
            11,
            "FRAME_TIMEOUT",
            output,
            timeout_sec=120,
        )
        if metrics["elapsed_sec"] > 30:
            raise AssertionError(
                f"frame timeout took too long: {metrics['elapsed_sec']}s"
            )
        return metrics

    suite.run_case("fail_frame_timeout", fail_frame_timeout)

    def mcp_cancel() -> dict[str, Any]:
        _, stderr_path = suite.log_paths("mcp_cancel")
        cmd = [
            str(suite.renderer),
            "mcp",
            "--cef-dir",
            str(suite.cef_dir),
            "--allow-file-root",
            str(suite.scene),
            "--allowed-dir",
            str(suite.work),
            "--max-concurrent-jobs",
            "1",
        ]
        client = McpClient(cmd, suite.work, stderr_path)
        started = time.monotonic()
        try:
            init = client.request(
                "initialize",
                {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {
                        "name": "cef-rs-robustness-suite",
                        "version": "1.0.0",
                    },
                },
                timeout_sec=30,
            )
            if "error" in init:
                raise AssertionError(f"MCP initialize failed: {init['error']}")
            client.notify("notifications/initialized")

            output = suite.cancel_dir / "cancelled.mp4"
            if output.exists():
                output.unlink()
            is_error, texts, _ = client.call_tool(
                "start_render_job",
                {
                    "url": test_url,
                    "width": 640,
                    "height": 360,
                    "fps": 30,
                    "total_frames": 900,
                    "output_path": str(output),
                    "workers": 2,
                    "frame_timeout_ms": 30000,
                    "overwrite": True,
                },
                timeout_sec=30,
            )
            if is_error or not texts:
                raise AssertionError(f"MCP start_render_job failed: {texts}")
            job = json.loads(texts[0])
            job_id = job["job_id"]
            time.sleep(1.5)
            is_error, texts, _ = client.call_tool(
                "cancel_render_job",
                {"job_id": job_id},
                timeout_sec=20,
            )
            if is_error or not texts:
                raise AssertionError(f"MCP cancel_render_job failed: {texts}")

            deadline = time.monotonic() + 20
            status: Optional[dict[str, Any]] = None
            while time.monotonic() < deadline:
                is_error, texts, _ = client.call_tool(
                    "get_render_status",
                    {"job_id": job_id},
                    timeout_sec=15,
                )
                if is_error or not texts:
                    raise AssertionError(f"MCP get_render_status failed: {texts}")
                status = json.loads(texts[0])
                if status.get("status") in ("completed", "failed", "cancelled"):
                    break
                time.sleep(0.25)
            if not status or status.get("status") != "cancelled":
                raise AssertionError(
                    f"expected cancelled job status, got: {status}"
                )
            time.sleep(0.5)
            leftovers: list[str] = []
            try:
                for child in psutil.Process(client.proc.pid).children(recursive=True):
                    try:
                        leftovers.append(" ".join(child.cmdline()))
                    except psutil.Error:
                        leftovers.append(f"pid={child.pid}")
            except psutil.Error:
                pass
            if leftovers:
                raise AssertionError(
                    f"MCP server still has child processes after cancel: {leftovers}"
                )
            if output.exists():
                raise AssertionError(
                    f"cancelled render left output file behind: {output}"
                )
            return {
                "elapsed_sec": round(time.monotonic() - started, 3),
                "peak_rss_mb": round(
                    tree_rss_bytes(client.proc.pid) / (1024 * 1024), 2
                ),
                "job_status": status.get("status"),
                "leftover_children": 0,
            }
        finally:
            client.close()
            _ = stderr_path

    suite.run_case("mcp_cancel_job_cleanup", mcp_cancel)

    suite.write_reports()
    failed = any(result["status"] == "FAIL" for result in suite.results)
    passed = sum(1 for r in suite.results if r["status"] == "PASS")
    total = sum(1 for r in suite.results if r["status"] != "SKIP")
    print(f"\nSUMMARY: {passed}/{total} passed, failures={int(failed)}")
    return 1 if failed else 0


def main() -> int:
    if psutil is None:
        print(
            "psutil is required; install it with: python3 -m pip install psutil",
            file=sys.stderr,
        )
        return 2

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--renderer",
        default="./target/release/cef-rs-renderer",
        help="Path to cef-rs-renderer binary.",
    )
    parser.add_argument(
        "--cef-dir",
        default=os.environ.get("CEF_PATH", ".cef/linux64"),
        help="Path to CEF binaries directory.",
    )
    parser.add_argument(
        "--scene-dir",
        default="js-bridge",
        help="Directory containing js-bridge fixtures.",
    )
    parser.add_argument(
        "--work-dir",
        required=True,
        help="Directory for outputs, logs, and reports.",
    )
    parser.add_argument(
        "--profile",
        choices=["quick", "full"],
        default="full",
        help="Matrix size (default: full).",
    )
    args = parser.parse_args()

    renderer = Path(args.renderer)
    if not renderer.is_file():
        print(f"renderer binary not found: {renderer}", file=sys.stderr)
        return 2
    cef_dir = Path(args.cef_dir)
    if not (cef_dir / "libcef.so").is_file():
        print(f"CEF directory missing libcef.so: {cef_dir}", file=sys.stderr)
        return 2
    scene_dir = Path(args.scene_dir)
    if not (scene_dir / "test-scene.html").is_file():
        print(f"scene directory missing test-scene.html: {scene_dir}", file=sys.stderr)
        return 2

    for tool in ("ffmpeg", "ffprobe"):
        if shutil.which(tool) is None:
            print(f"required tool not found in PATH: {tool}", file=sys.stderr)
            return 2

    suite = Suite(
        renderer=renderer,
        cef_dir=cef_dir,
        scene_dir=scene_dir,
        work_dir=Path(args.work_dir),
        profile=args.profile,
    )
    return run_suite(suite)


if __name__ == "__main__":
    sys.exit(main())
