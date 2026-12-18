#!/usr/bin/env python3
"""Repeatable performance baseline for every cef-rs-renderer render path.

Stdlib-only. Measures doctor startup, PNG preview (cold/warm, single frame),
MP4 render with progress timestamps and process-spawn inference, worker startup
directly through the worker CLI/progress protocol, and multi-worker scaling.

All outputs are written under --output-dir (default /tmp/opencode/perf-bench).
Production source, Cargo.toml, tests, artifacts/, target/, .cef/ and
BUILD_INFO.txt are never modified.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any, Optional


REPO_DEFAULT = Path(__file__).resolve().parent.parent


def ms_since(t0: float) -> float:
    return (time.perf_counter() - t0) * 1000.0


def fresh_dir(path: Path) -> Path:
    """Create the directory and remove only this benchmark's known stale files."""
    path.mkdir(parents=True, exist_ok=True)
    return path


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


def extract_progress_events(text: str, t0: float, line_times: list[tuple[float, str]]) -> list[dict[str, Any]]:
    """Extract ProgressEvent JSON objects even when CEF stderr interleaves lines."""
    decoder = json.JSONDecoder()
    events: list[dict[str, Any]] = []
    needle = '{"event":'
    for line_ms, line in line_times:
        idx = 0
        while True:
            pos = line.find(needle, idx)
            if pos < 0:
                break
            try:
                obj, end = decoder.raw_decode(line[pos:])
            except json.JSONDecodeError:
                idx = pos + len(needle)
                continue
            idx = pos + end
            if isinstance(obj, dict) and "event" in obj:
                events.append({"t_ms": line_ms, **obj})
    if not events and text:
        # Fallback: scan full text for concatenated objects.
        idx = 0
        while True:
            pos = text.find(needle, idx)
            if pos < 0:
                break
            try:
                obj, end = decoder.raw_decode(text[pos:])
            except json.JSONDecodeError:
                idx = pos + len(needle)
                continue
            idx = pos + end
            if isinstance(obj, dict) and "event" in obj:
                events.append({"t_ms": ms_since(t0), **obj})
    return events


def kill_process_group(proc: subprocess.Popen[Any]) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        try:
            proc.kill()
        except ProcessLookupError:
            pass
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass


def descendant_processes(root_pid: int) -> dict[int, tuple[int, str]]:
    """Return {pid: (ppid, comm)} for all descendants of root_pid via /proc."""
    ppid_map: dict[int, int] = {}
    comm_map: dict[int, str] = {}
    try:
        entries = os.listdir("/proc")
    except OSError:
        return {}
    for name in entries:
        if not name.isdigit():
            continue
        pid = int(name)
        try:
            with open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="replace") as f:
                stat = f.read()
        except OSError:
            continue
        rparen = stat.rfind(")")
        if rparen < 0:
            continue
        comm = stat[stat.find("(") + 1 : rparen]
        rest = stat[rparen + 2 :].split()
        if len(rest) < 2:
            continue
        try:
            ppid = int(rest[1])
        except ValueError:
            continue
        ppid_map[pid] = ppid
        comm_map[pid] = comm
    result: dict[int, tuple[int, str]] = {}
    frontier = [root_pid]
    seen = {root_pid}
    while frontier:
        parent = frontier.pop()
        for pid, ppid in ppid_map.items():
            if ppid == parent and pid not in seen:
                seen.add(pid)
                result[pid] = (ppid, comm_map.get(pid, ""))
                frontier.append(pid)
    return result


def read_machine_info(repo: Path, cef_dir: Path, doctor_report: Optional[dict[str, Any]]) -> dict[str, Any]:
    info: dict[str, Any] = {
        "cpu_count": os.cpu_count(),
        "platform": platform.platform(),
        "python": platform.python_version(),
        "loadavg_start": list(os.getloadavg()),
    }
    try:
        with open("/proc/cpuinfo", "r", encoding="utf-8", errors="replace") as f:
            for line in f:
                if line.lower().startswith("model name"):
                    info["cpu_model"] = line.split(":", 1)[1].strip()
                    break
    except OSError:
        pass
    try:
        with open("/proc/meminfo", "r", encoding="utf-8") as f:
            for line in f:
                if line.startswith("MemTotal:"):
                    kb = int(line.split()[1])
                    info["ram_gib"] = round(kb / 1024 / 1024, 2)
                    break
    except (OSError, ValueError):
        pass
    libc_name, libc_version = platform.libc_ver()
    info["libc"] = f"{libc_name} {libc_version}".strip()
    if doctor_report:
        data = doctor_report.get("data") if isinstance(doctor_report.get("data"), dict) else doctor_report
        info["cef_version"] = data.get("cef_version")
        info["health_backends"] = data.get("backends")
        info["has_libx264"] = data.get("has_libx264")
        info["has_nvenc_binary"] = data.get("has_nvenc")
        info["health_cpu_cores"] = data.get("cpu_cores")
    devices = [p for p in ("/dev/dri/renderD128", "/dev/nvidia0", "/dev/nvidiactl") if Path(p).exists()]
    info["gpu_devices"] = devices
    info["render_backend"] = "cpu-swiftshader"
    info["cef_dir"] = str(cef_dir)
    return info


def run_simple(cmd: list[str], timeout_sec: float = 120.0) -> dict[str, Any]:
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        stdout, stderr = proc.communicate(timeout=timeout_sec)
    except subprocess.TimeoutExpired:
        kill_process_group(proc)
        stdout, stderr = proc.communicate()
        return {
            "elapsed_ms": ms_since(t0),
            "returncode": proc.returncode,
            "timed_out": True,
            "stdout": stdout,
            "stderr": stderr,
            "json": last_json_object(stdout),
        }
    return {
        "elapsed_ms": ms_since(t0),
        "returncode": proc.returncode,
        "timed_out": False,
        "stdout": stdout,
        "stderr": stderr,
        "json": last_json_object(stdout),
    }


def measure_doctor(renderer: Path, cef_dir: Path, runs: int, timeout_sec: float) -> tuple[list[float], Optional[dict[str, Any]], list[int]]:
    cmd = [str(renderer), "doctor", "--cef-dir", str(cef_dir), "--json"]
    times: list[float] = []
    returncodes: list[int] = []
    last_json: Optional[dict[str, Any]] = None
    for _ in range(runs):
        res = run_simple(cmd, timeout_sec)
        times.append(res["elapsed_ms"])
        returncodes.append(res["returncode"])
        if res["json"] is not None:
            last_json = res["json"]
    return times, last_json, returncodes


def preview_expected_paths(output_template: str, frames: list[int]) -> list[Path]:
    if "{frame}" in output_template:
        return [Path(output_template.replace("{frame}", f"{f:06d}")) for f in frames]
    if len(frames) <= 1:
        return [Path(output_template)]
    base = Path(output_template)
    parent = base.parent
    stem = base.stem
    return [parent / f"{stem}_{f:06d}.png" for f in frames]


def run_preview(
    renderer: Path,
    cef_dir: Path,
    scene_root: Path,
    scene_url: str,
    width: int,
    height: int,
    fps: int,
    total_frames: int,
    frames: list[int],
    output_template: str,
    timeout_sec: float,
) -> dict[str, Any]:
    expected = preview_expected_paths(output_template, frames)
    for path in expected:
        path.unlink(missing_ok=True)
    cmd = [
        str(renderer),
        "render-frame",
        "--allow-file-root",
        str(scene_root),
        "--url",
        scene_url,
        "--width",
        str(width),
        "--height",
        str(height),
        "--fps",
        str(fps),
        "--total-frames",
        str(total_frames),
        "--output",
        output_template,
        "--cef-dir",
        str(cef_dir),
        "--overwrite",
        "--json",
    ]
    for frame in frames:
        cmd.extend(["--frame", str(frame)])

    t0 = time.perf_counter()
    loadavg_start = list(os.getloadavg())
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    out_holder: dict[str, str] = {}
    err_holder: dict[str, str] = {}

    def drain(stream: Any, holder: dict[str, str], key: str) -> None:
        try:
            holder[key] = stream.read()
        except Exception:
            holder[key] = ""

    out_thread = threading.Thread(target=drain, args=(proc.stdout, out_holder, "text"), daemon=True)
    err_thread = threading.Thread(target=drain, args=(proc.stderr, err_holder, "text"), daemon=True)
    out_thread.start()
    err_thread.start()

    seen_ms: dict[str, Optional[float]] = {str(p): None for p in expected}
    timed_out = False
    deadline = t0 + timeout_sec
    while True:
        now = time.perf_counter()
        for path in expected:
            key = str(path)
            if seen_ms[key] is None and path.exists():
                seen_ms[key] = (now - t0) * 1000.0
        if all(v is not None for v in seen_ms.values()):
            break
        if proc.poll() is not None:
            # Final pass after exit.
            now = time.perf_counter()
            for path in expected:
                key = str(path)
                if seen_ms[key] is None and path.exists():
                    seen_ms[key] = (now - t0) * 1000.0
            break
        if now >= deadline:
            timed_out = True
            kill_process_group(proc)
            break
        time.sleep(0.005)

    try:
        rc = proc.wait(timeout=max(1.0, deadline - time.perf_counter()))
    except subprocess.TimeoutExpired:
        timed_out = True
        kill_process_group(proc)
        rc = proc.returncode
    out_thread.join(timeout=2)
    err_thread.join(timeout=2)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    stdout = out_holder.get("text", "")
    stderr = err_holder.get("text", "")
    result_json = last_json_object(stdout)
    data = result_json.get("data", {}) if isinstance(result_json, dict) else {}
    seen_values = [v for v in seen_ms.values() if v is not None]
    last_file_ms = max(seen_values) if seen_values else None
    file_sizes = {str(p): p.stat().st_size for p in expected if p.exists()}
    return {
        "cmd": cmd,
        "wall_ms": elapsed_ms,
        "loadavg_start": loadavg_start,
        "loadavg_end": list(os.getloadavg()),
        "returncode": rc,
        "timed_out": timed_out,
        "time_to_first_file_ms": min(seen_values) if seen_values else None,
        "time_to_last_file_ms": last_file_ms,
        "post_last_file_ms": (elapsed_ms - last_file_ms) if last_file_ms is not None else None,
        "file_seen_ms": seen_ms,
        "file_sizes_bytes": file_sizes,
        "reported_render_ms": data.get("render_ms") if isinstance(data, dict) else None,
        "output_paths": data.get("output_paths") if isinstance(data, dict) else None,
        "json": result_json,
        "stderr_tail": stderr[-500:],
    }


def run_render(
    renderer: Path,
    cef_dir: Path,
    scene_root: Path,
    scene_url: str,
    width: int,
    height: int,
    fps: int,
    total_frames: int,
    workers: int,
    output_path: Path,
    timeout_sec: float,
    progress_json: bool = True,
    monitor_children: bool = True,
) -> dict[str, Any]:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.unlink(missing_ok=True)
    cmd = [
        str(renderer),
        "render",
        "--allow-file-root",
        str(scene_root),
        "--url",
        scene_url,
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
        str(output_path),
        "--cef-dir",
        str(cef_dir),
        "--overwrite",
        "--json",
        "--progress-format",
        "json" if progress_json else "none",
    ]
    t0 = time.perf_counter()
    loadavg_start = list(os.getloadavg())
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
        start_new_session=True,
    )
    stdout_holder: dict[str, str] = {}
    stderr_lines: list[tuple[float, str]] = []
    spawn_first_ms: dict[str, Optional[float]] = {
        "cef-rs-worker": None,
        "ffmpeg": None,
        "chrome": None,
    }
    stop_monitor = threading.Event()
    monitor_lock = threading.Lock()

    def read_stdout() -> None:
        try:
            stdout_holder["text"] = proc.stdout.read() if proc.stdout else ""
        except Exception:
            stdout_holder["text"] = ""

    def read_stderr() -> None:
        if proc.stderr is None:
            return
        for line in proc.stderr:
            stderr_lines.append((ms_since(t0), line.rstrip("\n")))

    def monitor_proc() -> None:
        while not stop_monitor.is_set() and proc.poll() is None:
            try:
                desc = descendant_processes(proc.pid)
            except Exception:
                desc = {}
            now_ms = ms_since(t0)
            with monitor_lock:
                for _pid, (_ppid, comm) in desc.items():
                    if comm == "cef-rs-worker":
                        if spawn_first_ms["cef-rs-worker"] is None:
                            spawn_first_ms["cef-rs-worker"] = now_ms
                    elif comm == "ffmpeg":
                        if spawn_first_ms["ffmpeg"] is None:
                            spawn_first_ms["ffmpeg"] = now_ms
                    elif "chrome" in comm.lower() or "cef-rs-worker" in comm:
                        if spawn_first_ms["chrome"] is None and comm != "cef-rs-worker":
                            spawn_first_ms["chrome"] = now_ms
            time.sleep(0.02)

    out_thread = threading.Thread(target=read_stdout, daemon=True)
    err_thread = threading.Thread(target=read_stderr, daemon=True)
    mon_thread = None
    out_thread.start()
    err_thread.start()
    if monitor_children:
        mon_thread = threading.Thread(target=monitor_proc, daemon=True)
        mon_thread.start()

    timed_out = False
    try:
        proc.wait(timeout=timeout_sec)
    except subprocess.TimeoutExpired:
        timed_out = True
        kill_process_group(proc)
    stop_monitor.set()
    if mon_thread is not None:
        mon_thread.join(timeout=2)
    out_thread.join(timeout=5)
    err_thread.join(timeout=5)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    stdout = stdout_holder.get("text", "")
    stderr_text = "\n".join(line for _, line in stderr_lines)
    result_json = last_json_object(stdout)
    data = result_json.get("data", {}) if isinstance(result_json, dict) else {}
    events = extract_progress_events(stderr_text, t0, stderr_lines) if progress_json else []
    progress_events = [e for e in events if e.get("event") == "progress"]
    completed_events = [e for e in events if e.get("event") in ("completed", "failed", "cancelled")]
    first_progress = progress_events[0] if progress_events else None
    last_progress = progress_events[-1] if progress_events else None
    completed_event = completed_events[-1] if completed_events else None
    return {
        "cmd": cmd,
        "workers": workers,
        "total_frames": total_frames,
        "wall_ms": elapsed_ms,
        "loadavg_start": loadavg_start,
        "loadavg_end": list(os.getloadavg()),
        "returncode": proc.returncode,
        "timed_out": timed_out,
        "reported_elapsed_ms": data.get("elapsed_ms") if isinstance(data, dict) else None,
        "reported_workers_used": data.get("workers_used") if isinstance(data, dict) else None,
        "output_path": str(output_path),
        "output_bytes": output_path.stat().st_size if output_path.exists() else None,
        "spawn_first_ms": dict(spawn_first_ms),
        "progress_event_count": len(progress_events),
        "first_progress_ms": first_progress.get("t_ms") if first_progress else None,
        "first_progress_frame": first_progress.get("completed_frames") if first_progress else None,
        "last_progress_ms": last_progress.get("t_ms") if last_progress else None,
        "last_progress_frame": last_progress.get("completed_frames") if last_progress else None,
        "completed_event_ms": completed_event.get("t_ms") if completed_event else None,
        "events": events,
        "json": result_json,
        "stderr_tail": stderr_text[-500:],
    }


def run_worker_probe(
    worker: Path,
    cef_dir: Path,
    scene_root: Path,
    scene_url: str,
    width: int,
    height: int,
    fps: int,
    total_frames: int,
    tabs: int,
    output_dir: Path,
    timeout_sec: float,
) -> dict[str, Any]:
    """Launch cef-rs-worker directly and time WorkerReady/TabReady/FrameReady."""
    if not hasattr(os, "memfd_create"):
        return {"skipped": True, "reason": "os.memfd_create unavailable on this platform"}
    slot_count = max(1, tabs) * 2 + 2
    slot_bytes = width * height * 4
    total_bytes = slot_count * slot_bytes
    shm_fd = os.memfd_create("cef-rs-perf-shm", 0)
    cmd_r = -1
    cmd_w = -1
    proc: Optional[subprocess.Popen[Any]] = None
    stderr_fd_path: Optional[Path] = None
    cache_tmp: Optional[tempfile.TemporaryDirectory[str]] = None
    try:
        os.ftruncate(shm_fd, total_bytes)
        cmd_r, cmd_w = os.pipe()
        cache_tmp = tempfile.TemporaryDirectory(prefix="cef-w-", dir=str(output_dir))
        cache_dir = cache_tmp.name
        env = os.environ.copy()
        existing_ld = env.get("LD_LIBRARY_PATH", "")
        env["LD_LIBRARY_PATH"] = str(cef_dir) + (":" + existing_ld if existing_ld else "")
        cmd = [
            str(worker),
            "--mode",
            "render",
            "--tabs",
            str(tabs),
            "--url",
            scene_url,
            "--width",
            str(width),
            "--height",
            str(height),
            "--fps",
            str(fps),
            "--total-frames",
            str(total_frames),
            "--backend",
            "cpu-swiftshader",
            "--bridge-mode",
            "required",
            "--frame-timeout-ms",
            "30000",
            "--allow-file-root",
            str(scene_root),
            "--cef-dir",
            str(cef_dir),
            "--cache-dir",
            cache_dir,
            "--progress-fd",
            "1",
            "--cmd-fd",
            str(cmd_r),
            "--shm-fd",
            str(shm_fd),
            "--slot-count",
            str(slot_count),
        ]
        t0 = time.perf_counter()
        loadavg_start = list(os.getloadavg())
        stderr_path = output_dir / "worker-probe.stderr"
        stderr_fd_path = stderr_path
        with open(stderr_path, "wb") as stderr_f:
            proc = subprocess.Popen(
                cmd,
                stdout=subprocess.PIPE,
                stderr=stderr_f,
                stdin=subprocess.DEVNULL,
                env=env,
                pass_fds=(shm_fd, cmd_r),
                start_new_session=True,
            )
        # Parent no longer needs read end of cmd pipe or shm fd.
        os.close(cmd_r)
        cmd_r = -1
        os.close(shm_fd)
        shm_fd = -1

        import queue

        q: "queue.Queue[tuple[float, str] | None]" = queue.Queue()

        def reader() -> None:
            assert proc is not None and proc.stdout is not None
            for raw_line in proc.stdout:
                q.put((ms_since(t0), raw_line.decode("utf-8", errors="replace").rstrip("\n")))
            q.put(None)

        reader_thread = threading.Thread(target=reader, daemon=True)
        reader_thread.start()

        timings: dict[str, Optional[float]] = {
            "worker_ready_ms": None,
            "tab_ready_ms": None,
            "frame_ready_ms": None,
        }
        messages: list[dict[str, Any]] = []
        error_message: Optional[str] = None
        assigned_tab: Optional[int] = None
        shutdown_sent = False
        tab_ready_times: list[tuple[int, float]] = []
        deadline = t0 + timeout_sec
        while True:
            remaining = deadline - time.perf_counter()
            if remaining <= 0:
                error_message = "worker probe timeout"
                break
            try:
                item = q.get(timeout=min(0.25, remaining))
            except queue.Empty:
                if proc.poll() is not None:
                    break
                continue
            if item is None:
                break
            t_ms, line = item
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(msg, dict):
                continue
            messages.append({"t_ms": t_ms, **msg})
            mtype = msg.get("type")
            if mtype == "worker_ready":
                timings["worker_ready_ms"] = t_ms
            elif mtype == "tab_ready":
                tab_id = int(msg.get("tab_id", 0))
                tab_ready_times.append((tab_id, t_ms))
                if timings["tab_ready_ms"] is None:
                    timings["tab_ready_ms"] = t_ms
                if assigned_tab is None:
                    cmd_line = json.dumps({"type": "assign_frame", "tab_id": tab_id, "frame": 0, "slot_id": 0}) + "\n"
                    os.write(cmd_w, cmd_line.encode("utf-8"))
                    assigned_tab = tab_id
            elif mtype == "frame_ready":
                if int(msg.get("frame", -1)) != 0:
                    continue
                timings["frame_ready_ms"] = t_ms
                if not shutdown_sent:
                    os.write(cmd_w, (json.dumps({"type": "shutdown"}) + "\n").encode("utf-8"))
                    shutdown_sent = True
                break
            elif mtype in ("error", "tab_error"):
                error_message = json.dumps(msg.get("error", msg))
                break
        total_ms = ms_since(t0)
        try:
            if proc.poll() is None:
                if not shutdown_sent:
                    try:
                        os.write(cmd_w, (json.dumps({"type": "shutdown"}) + "\n").encode("utf-8"))
                    except OSError:
                        pass
                proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            kill_process_group(proc)
        finally:
            try:
                os.close(cmd_w)
            except OSError:
                pass
            cmd_w = -1
        reader_thread.join(timeout=2)
        return {
            "cmd": cmd,
            "tabs": tabs,
            "returncode": proc.returncode,
            "total_ms": total_ms,
            "loadavg_start": loadavg_start,
            "loadavg_end": list(os.getloadavg()),
            "worker_ready_ms": timings["worker_ready_ms"],
            "tab_ready_ms": timings["tab_ready_ms"],
            "frame_ready_ms": timings["frame_ready_ms"],
            "worker_init_ms": (
                timings["worker_ready_ms"] if timings["worker_ready_ms"] is not None else None
            ),
            "tab_load_and_bridge_ms": (
                (timings["tab_ready_ms"] - timings["worker_ready_ms"])
                if timings["tab_ready_ms"] is not None and timings["worker_ready_ms"] is not None
                else None
            ),
            "frame_render_to_ready_ms": (
                (timings["frame_ready_ms"] - timings["tab_ready_ms"])
                if timings["frame_ready_ms"] is not None and timings["tab_ready_ms"] is not None
                else None
            ),
            "probe_tab_id": assigned_tab,
            "tab_ready_times": tab_ready_times,
            "error": error_message,
            "stderr_tail": (
                stderr_fd_path.read_text(encoding="utf-8", errors="replace")[-500:]
                if stderr_fd_path and stderr_fd_path.exists()
                else ""
            ),
        }
    finally:
        if proc is not None and proc.poll() is None:
            kill_process_group(proc)
        for fd in (shm_fd, cmd_r, cmd_w):
            if fd >= 0:
                try:
                    os.close(fd)
                except OSError:
                    pass
        if cache_tmp is not None:
            try:
                cache_tmp.cleanup()
            except OSError:
                pass


def fmt_ms(value: Optional[float], digits: int = 1) -> str:
    if value is None:
        return "-"
    return f"{value:.{digits}f}"


def print_table(headers: list[str], rows: list[list[str]]) -> None:
    widths = [len(h) for h in headers]
    for row in rows:
        for i, cell in enumerate(row):
            widths[i] = max(widths[i], len(cell))
    print("  ".join(h.ljust(widths[i]) for i, h in enumerate(headers)))
    print("  ".join("-" * widths[i] for i in range(len(headers))))
    for row in rows:
        print("  ".join(cell.ljust(widths[i]) for i, cell in enumerate(row)))


def parse_scene(scene_arg: str, repo: Path) -> tuple[Path, str]:
    scene_path = Path(scene_arg)
    if not scene_path.is_absolute():
        candidate = repo / scene_path
        if candidate.exists():
            scene_path = candidate
    scene_path = scene_path.resolve()
    if scene_path.is_dir():
        scene_root = scene_path
        url = f"file://{scene_path / 'index.html'}"
    else:
        scene_root = scene_path.parent
        url = f"file://{scene_path}"
    return scene_root, url


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--repo", default=str(REPO_DEFAULT), help="repository root (default: script parent)")
    parser.add_argument("--renderer", default=None, help="path to cef-rs-renderer (default: <repo>/target/release/cef-rs-renderer)")
    parser.add_argument("--worker", default=None, help="path to cef-rs-worker (default: sibling of renderer)")
    parser.add_argument("--cef-dir", default=None, help="CEF directory (default: <repo>/.cef/linux64)")
    parser.add_argument(
        "--scene",
        default="artifacts/creative-06ee857",
        help="scene directory or HTML file, relative to repo or absolute (default: artifacts/creative-06ee857)",
    )
    parser.add_argument("--output-dir", default="/tmp/opencode/perf-bench", help="directory for temporary benchmark outputs")
    parser.add_argument("--width", type=int, default=1280)
    parser.add_argument("--height", type=int, default=720)
    parser.add_argument("--fps", type=int, default=24)
    parser.add_argument("--total-frames", type=int, default=120)
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--doctor-runs", type=int, default=5)
    parser.add_argument("--preview-frames", default="0,60,119", help="comma-separated preview frame indices")
    parser.add_argument("--preview-runs", type=int, default=1, help="warm preview repetitions after cold run")
    parser.add_argument("--scaling-frames", type=int, default=24, help="frames for multi-worker scaling (0 skips)")
    parser.add_argument("--scaling-workers", default="1,2,4,8")
    parser.add_argument("--worker-probe-tabs", type=int, default=1)
    parser.add_argument("--worker-probe-runs", type=int, default=3, help="direct worker probe repetitions")
    parser.add_argument("--timeout-sec", type=float, default=900.0, help="timeout per render invocation")
    parser.add_argument("--skip-doctor", action="store_true")
    parser.add_argument("--skip-preview", action="store_true")
    parser.add_argument("--skip-render", action="store_true")
    parser.add_argument("--skip-worker-probe", action="store_true")
    parser.add_argument("--skip-scaling", action="store_true")
    parser.add_argument("--no-write-report", action="store_true", help="do not write report JSON under output-dir")
    return parser


def main(argv: Optional[list[str]] = None) -> int:
    args = build_parser().parse_args(argv)
    repo = Path(args.repo).resolve()
    renderer = Path(args.renderer).resolve() if args.renderer else repo / "target/release/cef-rs-renderer"
    worker = Path(args.worker).resolve() if args.worker else renderer.parent / "cef-rs-worker"
    cef_dir = Path(args.cef_dir).resolve() if args.cef_dir else repo / ".cef/linux64"
    output_dir = Path(args.output_dir).resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    scene_root, scene_url = parse_scene(args.scene, repo)
    if not renderer.is_file():
        print(f"error: renderer binary not found: {renderer}", file=sys.stderr)
        return 2
    if not cef_dir.is_dir():
        print(f"error: CEF directory not found: {cef_dir}", file=sys.stderr)
        return 2
    if not scene_root.is_dir() or not Path(scene_url[len("file://") :]).is_file():
        print(f"error: scene not found: {scene_root} (url {scene_url})", file=sys.stderr)
        return 2

    frames = [int(x) for x in args.preview_frames.split(",") if x.strip()]
    scaling_workers = [int(x) for x in args.scaling_workers.split(",") if x.strip()]

    report: dict[str, Any] = {
        "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "config": {
            "repo": str(repo),
            "renderer": str(renderer),
            "worker": str(worker),
            "cef_dir": str(cef_dir),
            "scene_root": str(scene_root),
            "scene_url": scene_url,
            "output_dir": str(output_dir),
            "width": args.width,
            "height": args.height,
            "fps": args.fps,
            "total_frames": args.total_frames,
            "workers": args.workers,
            "preview_frames": frames,
            "preview_runs": args.preview_runs,
            "worker_probe_tabs": args.worker_probe_tabs,
            "worker_probe_runs": args.worker_probe_runs,
            "scaling_frames": args.scaling_frames,
            "scaling_workers": scaling_workers,
        },
        "machine": {},
    }

    doctor_times: list[float] = []
    doctor_json: Optional[dict[str, Any]] = None
    if not args.skip_doctor:
        print(f"[perf] doctor x{args.doctor_runs} ...", flush=True)
        doctor_times, doctor_json, returncodes = measure_doctor(renderer, cef_dir, args.doctor_runs, args.timeout_sec)
        report["doctor"] = {
            "runs_ms": doctor_times,
            "returncodes": returncodes,
            "median_ms": statistics.median(doctor_times) if doctor_times else None,
            "min_ms": min(doctor_times) if doctor_times else None,
            "max_ms": max(doctor_times) if doctor_times else None,
            "mean_ms": statistics.mean(doctor_times) if doctor_times else None,
            "json": doctor_json,
        }
    report["machine"] = read_machine_info(repo, cef_dir, doctor_json)

    if not args.skip_preview:
        print(f"[perf] preview frames {frames} cold/warm/single ...", flush=True)
        preview_root = fresh_dir(output_dir / "preview")
        cold_dir = fresh_dir(preview_root / "cold")
        warm_dirs = [fresh_dir(preview_root / f"warm_{i + 1}") for i in range(max(1, args.preview_runs))]
        template = lambda d: str(d / "frame_{frame}.png")
        cold = run_preview(
            renderer, cef_dir, scene_root, scene_url,
            args.width, args.height, args.fps, args.total_frames,
            frames, template(cold_dir), args.timeout_sec,
        )
        warm_runs = [
            run_preview(
                renderer, cef_dir, scene_root, scene_url,
                args.width, args.height, args.fps, args.total_frames,
                frames, template(d), args.timeout_sec,
            )
            for d in warm_dirs
        ]
        single_dir = fresh_dir(preview_root / "single")
        single = run_preview(
            renderer, cef_dir, scene_root, scene_url,
            args.width, args.height, args.fps, args.total_frames,
            [0], template(single_dir), args.timeout_sec,
        )
        report["preview"] = {
            "cold": cold,
            "warm": warm_runs,
            "single_frame_0": single,
        }

    if not args.skip_worker_probe:
        print(f"[perf] worker direct probe tabs={args.worker_probe_tabs} x{args.worker_probe_runs} ...", flush=True)
        if not worker.is_file():
            report["worker_probe"] = {"skipped": True, "reason": f"worker binary not found: {worker}"}
        else:
            probe_runs = [
                run_worker_probe(
                    worker, cef_dir, scene_root, scene_url,
                    args.width, args.height, args.fps, args.total_frames,
                    args.worker_probe_tabs, output_dir, args.timeout_sec,
                )
                for _ in range(max(1, args.worker_probe_runs))
            ]
            aggregate: dict[str, Any] = {"runs": probe_runs, "tabs": args.worker_probe_tabs}
            if probe_runs and probe_runs[0].get("skipped"):
                aggregate["skipped"] = True
                aggregate["reason"] = probe_runs[0].get("reason")
            for key in (
                "worker_ready_ms",
                "tab_load_and_bridge_ms",
                "frame_render_to_ready_ms",
                "frame_ready_ms",
                "total_ms",
            ):
                vals = [r.get(key) for r in probe_runs if r.get(key) is not None]
                if vals:
                    aggregate[key] = statistics.median(vals)
                    aggregate[f"{key}_min"] = min(vals)
                    aggregate[f"{key}_max"] = max(vals)
            aggregate["returncodes"] = [r.get("returncode") for r in probe_runs]
            aggregate["errors"] = [r.get("error") for r in probe_runs if r.get("error")]
            report["worker_probe"] = aggregate

    if not args.skip_render:
        print(f"[perf] render {args.total_frames}f workers={args.workers} ...", flush=True)
        render_out = output_dir / f"baseline-{args.total_frames}f-w{args.workers}.mp4"
        report["render_baseline"] = run_render(
            renderer, cef_dir, scene_root, scene_url,
            args.width, args.height, args.fps, args.total_frames,
            args.workers, render_out, args.timeout_sec,
            progress_json=True, monitor_children=True,
        )

    if not args.skip_scaling and args.scaling_frames > 0:
        print(f"[perf] scaling {args.scaling_frames}f workers={scaling_workers} ...", flush=True)
        scaling_root = fresh_dir(output_dir / "scaling")
        scaling_runs: list[dict[str, Any]] = []
        for w in scaling_workers:
            out_path = scaling_root / f"scaling-{args.scaling_frames}f-w{w}.mp4"
            run = run_render(
                renderer, cef_dir, scene_root, scene_url,
                args.width, args.height, args.fps, args.scaling_frames,
                w, out_path, args.timeout_sec,
                progress_json=False, monitor_children=False,
            )
            scaling_runs.append(run)
        report["scaling"] = scaling_runs

    report["loadavg_end"] = list(os.getloadavg())
    report["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")

    machine = report["machine"]
    print("\n=== cef-rs perf baseline ===")
    print(
        "Machine: {} cores, {} RAM, {}, {}, CEF {}, backend cpu-swiftshader (CPU SwiftShader), libc {}"
        .format(
            machine.get("cpu_count", "?"),
            f"{machine.get('ram_gib', '?')} GiB",
            machine.get("cpu_model", "unknown CPU"),
            f"loadavg {report.get('loadavg_end', machine.get('loadavg_start'))}",
            machine.get("cef_version", "?"),
            machine.get("libc", "?"),
        )
    )
    print(f"Scene: {scene_url} ({args.width}x{args.height} @ {args.fps} fps); output-dir: {output_dir}")

    rows: list[list[str]] = []
    if "doctor" in report:
        d = report["doctor"]
        rows.append([
            "doctor --json",
            str(len(d["runs_ms"])),
            fmt_ms(d["median_ms"]),
            fmt_ms(d["min_ms"]),
            fmt_ms(d["max_ms"]),
            f"returncodes={d['returncodes']} CEF={machine.get('cef_version')}",
        ])
    if "preview" in report:
        p = report["preview"]
        def add_preview(label: str, r: dict[str, Any]) -> None:
            detail = []
            if r.get("time_to_first_file_ms") is not None:
                detail.append(f"first_png={fmt_ms(r['time_to_first_file_ms'])}ms")
            if r.get("time_to_last_file_ms") is not None:
                detail.append(f"last_png={fmt_ms(r['time_to_last_file_ms'])}ms")
            if r.get("post_last_file_ms") is not None:
                detail.append(f"tail={fmt_ms(r['post_last_file_ms'])}ms")
            if r.get("reported_render_ms") is not None:
                detail.append(f"worker_render_ms={r['reported_render_ms']}")
            detail.append(f"rc={r.get('returncode')}")
            rows.append([
                label,
                "1",
                fmt_ms(r.get("wall_ms")),
                fmt_ms(r.get("wall_ms")),
                fmt_ms(r.get("wall_ms")),
                " ".join(detail),
            ])
        add_preview(f"preview {len(frames)} frames (cold)", p["cold"])
        for i, r in enumerate(p["warm"]):
            add_preview(f"preview {len(frames)} frames (warm {i + 1})", r)
        add_preview("preview frame 0 single", p["single_frame_0"])
    if "worker_probe" in report:
        wp = report["worker_probe"]
        if wp.get("skipped"):
            rows.append(["worker probe", "0", "-", "-", "-", f"skipped: {wp.get('reason')}"])
        else:
            runs_count = len(wp.get("runs", [])) or 1
            for label, key in [
                ("worker launch->WorkerReady", "worker_ready_ms"),
                ("WorkerReady->TabReady", "tab_load_and_bridge_ms"),
                ("TabReady->FrameReady(frame0)", "frame_render_to_ready_ms"),
                ("worker launch->FrameReady", "frame_ready_ms"),
            ]:
                val = wp.get(key)
                rows.append([
                    label,
                    str(runs_count),
                    fmt_ms(val),
                    fmt_ms(wp.get(f"{key}_min")),
                    fmt_ms(wp.get(f"{key}_max")),
                    f"tabs={wp.get('tabs')} returncodes={wp.get('returncodes')} errors={wp.get('errors')}",
                ])
    if "render_baseline" in report:
        rb = report["render_baseline"]
        detail = f"frames={rb['total_frames']} workers={rb['workers']} rc={rb['returncode']} output={rb['output_bytes']}B"
        rows.append([f"render {rb['total_frames']}f workers={rb['workers']} wall", "1", fmt_ms(rb["wall_ms"]), fmt_ms(rb["wall_ms"]), fmt_ms(rb["wall_ms"]), detail])
        if rb.get("reported_elapsed_ms") is not None:
            rows.append(["render reported elapsed_ms", "1", fmt_ms(rb["reported_elapsed_ms"]), fmt_ms(rb["reported_elapsed_ms"]), fmt_ms(rb["reported_elapsed_ms"]), f"workers_used={rb.get('reported_workers_used')}"])
        if rb.get("first_progress_ms") is not None:
            rows.append(["render launch->frame1 progress", "1", fmt_ms(rb["first_progress_ms"]), fmt_ms(rb["first_progress_ms"]), fmt_ms(rb["first_progress_ms"]), f"frame={rb.get('first_progress_frame')}"])
        if rb.get("first_progress_ms") is not None and rb.get("last_progress_ms") is not None:
            span = rb["last_progress_ms"] - rb["first_progress_ms"]
            rows.append(["render frame1->last progress span", "1", fmt_ms(span), fmt_ms(span), fmt_ms(span), f"frame={rb.get('last_progress_frame')}"])
        if rb.get("completed_event_ms") is not None:
            rows.append(["render launch->completed event", "1", fmt_ms(rb["completed_event_ms"]), fmt_ms(rb["completed_event_ms"]), fmt_ms(rb["completed_event_ms"]), "progress json event"])
        if rb.get("last_progress_ms") is not None and rb.get("completed_event_ms") is not None:
            gap = rb["completed_event_ms"] - rb["last_progress_ms"]
            rows.append(["render last progress->completed", "1", fmt_ms(gap), fmt_ms(gap), fmt_ms(gap), "encoder drain + worker teardown"])
        spawn = rb.get("spawn_first_ms", {})
        rows.append(["render worker process first seen", "1", fmt_ms(spawn.get("cef-rs-worker")), fmt_ms(spawn.get("cef-rs-worker")), fmt_ms(spawn.get("cef-rs-worker")), "inferred via /proc polling"])
        rows.append(["render ffmpeg process first seen", "1", fmt_ms(spawn.get("ffmpeg")), fmt_ms(spawn.get("ffmpeg")), fmt_ms(spawn.get("ffmpeg")), "inferred via /proc polling"])
    if "scaling" in report:
        for run in report["scaling"]:
            wall = run.get("wall_ms")
            fps = (run["total_frames"] / (wall / 1000.0)) if wall else None
            detail = f"frames={run['total_frames']} elapsed_ms={run.get('reported_elapsed_ms')} eff_fps={fps:.3f}" if fps is not None else "no timing"
            rows.append([f"scaling {run['total_frames']}f workers={run['workers']} wall", "1", fmt_ms(wall), fmt_ms(wall), fmt_ms(wall), detail])
    print_table(["Scenario", "Runs", "Median ms", "Min ms", "Max ms", "Details"], rows)

    if "render_baseline" in report and report["render_baseline"].get("events"):
        print("\nRender progress timeline (first/last events):")
        ev = report["render_baseline"]["events"]
        for item in (ev[:3] + ev[-3:]):
            print(f"  {fmt_ms(item.get('t_ms'))} ms  {json.dumps({k: v for k, v in item.items() if k != 't_ms'}, sort_keys=True)}")

    if not args.no_write_report:
        report_path = output_dir / "perf-report.json"
        report_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        print(f"\nReport: {report_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
