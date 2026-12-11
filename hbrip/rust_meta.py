"""Python bridge to the ``hbr-unity-meta`` Rust metadata reader (02 §6).

Communicates over persistent NDJSON stdin/stdout worker process(es) so scanning
hundreds of bundles avoids per-file process spawn overhead. Never raises raw
protocol errors into callers: returns structured :class:`RustScanResult` values
with ``status`` in ``{"ok", "unsupported", "error"}`` so the index engine can
fall back cleanly to UnityPy on ``unsupported``.
"""
from __future__ import annotations

import collections
import concurrent.futures as cf
import dataclasses
import json
import os
import pathlib
import shutil
import subprocess
import sys
import threading

from .index_db import BundleL1Scan, L1_PARSER_REVISION, SerializedFileScan

TRANSIENT_WORKER_ERROR_CODES = frozenset({
    "transient_worker_eof",
    "transient_worker_io_error",
    "worker_eof",
    "worker_io_error",
    "process_failed",
})


@dataclasses.dataclass(frozen=True)
class RustScanResult:
    status: str  # "ok" | "unsupported" | "error"
    path: str
    scan: BundleL1Scan | None = None
    error_code: str | None = None
    message: str | None = None
    transient: bool = False


def find_meta_binary(explicit: str | pathlib.Path | None = None) -> pathlib.Path | None:
    """Locate the compiled ``hbr-unity-meta`` executable."""
    if explicit is not None:
        p = pathlib.Path(explicit)
        return p if p.is_file() else None
    env_bin = os.environ.get("HBRIP_META_BIN")
    if env_bin:
        p = pathlib.Path(env_bin)
        if p.is_file():
            return p
    exe_name = "hbr-unity-meta.exe" if sys.platform == "win32" else "hbr-unity-meta"
    repo_root = pathlib.Path(__file__).resolve().parent.parent
    cands = [
        repo_root / "rust" / "target" / "release" / exe_name,
        repo_root / "rust" / "target" / "debug" / exe_name,
        repo_root / "tools" / exe_name,
    ]
    if getattr(sys, "frozen", False):
        exe_dir = pathlib.Path(sys.executable).resolve().parent
        cands.insert(0, exe_dir / exe_name)
    for c in cands:
        if c.is_file():
            return c
    w = shutil.which(exe_name) or shutil.which("hbr-unity-meta")
    return pathlib.Path(w) if w else None


def _parse_response(line: str, fallback_path: str) -> RustScanResult:
    try:
        doc = json.loads(line)
    except Exception as exc:  # noqa: BLE001
        return RustScanResult(
            status="error",
            path=fallback_path,
            error_code="protocol_json_error",
            message=f"invalid JSON from hbr-unity-meta: {exc}",
        )
    status = doc.get("status", "error")
    path = doc.get("path") or fallback_path
    if status != "ok":
        return RustScanResult(
            status=status if status in ("unsupported", "error") else "error",
            path=path,
            error_code=doc.get("error_code"),
            message=doc.get("message"),
        )
    res = doc.get("result") or {}
    sfs = []
    for sf in res.get("serialized_files") or []:
        objects = tuple(
            (int(o["path_id"]), int(o["class_id"]), int(o["byte_offset"]), int(o["byte_size"]))
            for o in sf.get("objects") or []
        )
        exts = tuple(
            (int(e["ref_index"]), e.get("cab"), e.get("path"), e.get("guid"))
            for e in sf.get("external_refs") or []
        )
        containers = tuple(
            (str(c["container_path"]), int(c["target_file_ref"]), int(c["target_path_id"]))
            for c in sf.get("containers") or []
        )
        sfs.append(
            SerializedFileScan(
                internal_name=str(sf["internal_name"]),
                format_version=sf.get("format_version"),
                unity_version=sf.get("unity_version"),
                target_platform=sf.get("target_platform"),
                objects=objects,
                external_refs=exts,
                containers=containers,
                type_names={},
            )
        )
    return RustScanResult(
        status="ok",
        path=path,
        scan=BundleL1Scan(
            serialized_files=tuple(sfs),
            backend="rust",
            parser_revision=L1_PARSER_REVISION,
        ),
    )


def _drain_stderr(
    stream,
    ring: collections.deque[str],
    lock: threading.Lock,
    max_line_chars: int = 512,
) -> None:
    """Continuously drain worker stderr into a bounded ring buffer to prevent pipe deadlocks."""
    try:
        for raw_line in stream:
            cleaned = raw_line.rstrip("\r\n")
            if len(cleaned) > max_line_chars:
                cleaned = cleaned[:max_line_chars] + "..."
            with lock:
                ring.append(cleaned)
    except Exception:  # noqa: BLE001
        pass
    finally:
        try:
            stream.close()
        except Exception:  # noqa: BLE001
            pass


class _RustWorker:
    """Single persistent ``hbr-unity-meta scan-stdin`` subprocess."""

    _STDERR_RING_LINES = 32

    def __init__(self, exe: pathlib.Path):
        self.exe = exe
        self._lock = threading.Lock()
        self._proc: subprocess.Popen | None = None
        self._stderr_ring: collections.deque[str] = collections.deque(maxlen=self._STDERR_RING_LINES)
        self._stderr_lock = threading.Lock()
        self._stderr_thread: threading.Thread | None = None
        self._requests_served = 0

    def _ensure_started(self) -> subprocess.Popen:
        if self._proc is not None and self._proc.poll() is None:
            return self._proc
        if self._proc is not None:
            self.close()
        with self._stderr_lock:
            self._stderr_ring.clear()
        proc = subprocess.Popen(
            [str(self.exe), "scan-stdin"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
        )
        self._proc = proc
        self._requests_served = 0
        if proc.stderr is not None:
            t = threading.Thread(
                target=_drain_stderr,
                args=(proc.stderr, self._stderr_ring, self._stderr_lock),
                name="hbr-unity-meta-stderr",
                daemon=True,
            )
            t.start()
            self._stderr_thread = t
        return proc

    def _stderr_tail(self, max_lines: int = 8) -> str:
        with self._stderr_lock:
            if not self._stderr_ring:
                return ""
            lines = [ln for ln in list(self._stderr_ring)[-max_lines:] if ln]
        return " | ".join(lines)

    def _scan_once_locked(self, path: str) -> tuple[RustScanResult, bool]:
        """Run one scan request. Returns ``(result, should_retry)``."""
        was_reused = (
            self._proc is not None
            and self._proc.poll() is None
            and self._requests_served > 0
        )
        try:
            proc = self._ensure_started()
            assert proc.stdin is not None and proc.stdout is not None
            proc.stdin.write(json.dumps({"path": path}, ensure_ascii=False) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            if not line:
                rc = proc.poll()
                self.close()
                tail = self._stderr_tail()
                suffix = f"; stderr: {tail}" if tail else ""
                return (
                    RustScanResult(
                        status="unsupported",
                        path=path,
                        error_code="transient_worker_eof",
                        message=f"transient worker failure: hbr-unity-meta exited unexpectedly (rc={rc}){suffix}",
                        transient=True,
                    ),
                    was_reused,
                )
            self._requests_served += 1
            return _parse_response(line, path), False
        except Exception as exc:  # noqa: BLE001
            self.close()
            tail = self._stderr_tail()
            suffix = f"; stderr: {tail}" if tail else ""
            return (
                RustScanResult(
                    status="unsupported",
                    path=path,
                    error_code="transient_worker_io_error",
                    message=f"transient worker IO failure: {type(exc).__name__}: {exc}{suffix}",
                    transient=True,
                ),
                was_reused,
            )

    def scan_one(self, path: str) -> RustScanResult:
        with self._lock:
            res, should_retry = self._scan_once_locked(path)
            if should_retry:
                res, _ = self._scan_once_locked(path)
            return res

    def close(self) -> None:
        proc = self._proc
        self._proc = None
        t = self._stderr_thread
        self._stderr_thread = None
        self._requests_served = 0
        if proc is None:
            return
        try:
            if proc.stdin:
                proc.stdin.close()
        except OSError:
            pass
        try:
            proc.wait(timeout=2.0)
        except Exception:
            try:
                proc.kill()
            except OSError:
                pass
            try:
                proc.wait(timeout=1.0)
            except Exception:
                pass
        try:
            if proc.stdout:
                proc.stdout.close()
        except OSError:
            pass
        if t is not None and t.is_alive():
            t.join(timeout=0.5)


class RustMetaPool:
    """Bounded pool of persistent ``hbr-unity-meta`` worker processes."""

    def __init__(self, exe: str | pathlib.Path, *, workers: int = 4):
        self.exe = pathlib.Path(exe)
        self.workers = max(1, int(workers))
        self._pool_workers: list[_RustWorker] = []
        self._executor: cf.ThreadPoolExecutor | None = None

    def __enter__(self) -> "RustMetaPool":
        self._pool_workers = [_RustWorker(self.exe) for _ in range(self.workers)]
        if self.workers > 1:
            self._executor = cf.ThreadPoolExecutor(max_workers=self.workers)
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()

    def close(self) -> None:
        if self._executor is not None:
            self._executor.shutdown(wait=True)
            self._executor = None
        for w in self._pool_workers:
            w.close()
        self._pool_workers = []

    def scan_batch(self, paths: list[str]) -> list[RustScanResult]:
        if not paths:
            return []
        if not self._pool_workers:
            raise RuntimeError("RustMetaPool must be entered as a context manager")
        if self.workers == 1 or len(paths) == 1:
            w = self._pool_workers[0]
            return [w.scan_one(p) for p in paths]
        assert self._executor is not None
        futures = []
        for idx, p in enumerate(paths):
            w = self._pool_workers[idx % len(self._pool_workers)]
            futures.append(self._executor.submit(w.scan_one, p))
        return [f.result() for f in futures]


def scan_bundle_rust(
    path: str | pathlib.Path,
    *,
    exe: str | pathlib.Path | None = None,
) -> RustScanResult:
    """Convenience one-shot scan for a single bundle."""
    binary = find_meta_binary(exe)
    if binary is None:
        return RustScanResult(
            status="unsupported",
            path=str(path),
            error_code="binary_missing",
            message="hbr-unity-meta binary not found",
        )
    proc = subprocess.run(
        [str(binary), "scan-bundle", str(path)],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if proc.returncode != 0 or not proc.stdout.strip():
        return RustScanResult(
            status="unsupported",
            path=str(path),
            error_code="process_failed",
            message=(proc.stderr or "").strip() or f"exit code {proc.returncode}",
            transient=True,
        )
    return _parse_response(proc.stdout.splitlines()[0], str(path))
