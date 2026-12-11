"""Resource-aware scheduling for indexing, extraction, and media tasks (02 §7).

Supports three explicit modes:
* ``background``: conservative desktop footprint (25% available RAM, at most
  ``max(1, cpu // 4)`` workers, yields cleanly to interactive work).
* ``balanced``: default for interactive/index tasks (50% available RAM, at most
  ``max(1, cpu // 2)`` workers).
* ``performance``: batch CLI mode (up to 80% available RAM, all cores).

Also preserves ``plan_workers``, ``plan_max_bundles``, ``resolve_budget``, and
``run`` for existing extraction pipelines while adding RSS-aware concurrency
scaling and bounded priority execution for the layered index engine.
"""
from __future__ import annotations

import concurrent.futures as cf
import dataclasses
import heapq
import os
import threading
import time
import warnings
from typing import Callable, Iterable

import psutil

DEFAULT_PER_WORKER = 512 * 2**20  # 512 MiB; measured per-bundle peak is well under this
RUST_META_PER_WORKER = 64 * 2**20  # 64 MiB; bounded block-cache Rust reader

# Rough resident size of one loaded dependency bundle (UnityFS + typetrees) held
# in a closure. Used to scale the dependency-closure cap by available RAM.
_AVG_BUNDLE_RESIDENT = 8 * 2**20  # 8 MiB

MODE_BACKGROUND = "background"
MODE_BALANCED = "balanced"
MODE_PERFORMANCE = "performance"

PRIORITY_USER_BROWSE = 0
PRIORITY_EXPLICIT_TASK = 10
PRIORITY_BACKGROUND_PRESCAN = 20

_MODE_PROFILES = {
    MODE_BACKGROUND: {"ram_fraction": 0.25, "cpu_fraction": 0.25, "max_queue_factor": 2},
    MODE_BALANCED: {"ram_fraction": 0.50, "cpu_fraction": 0.50, "max_queue_factor": 4},
    MODE_PERFORMANCE: {"ram_fraction": 0.80, "cpu_fraction": 1.00, "max_queue_factor": 8},
}


@dataclasses.dataclass
class IndexProgress:
    """Structured progress report; ``total`` is None when unknown (never fakes %)."""

    stage: str
    scanned: int = 0
    pending: int = 0
    failed: int = 0
    skipped: int = 0
    bytes_read: int = 0
    total: int | None = None
    elapsed_sec: float = 0.0
    paused: bool = False
    version_changed: bool = False

    @property
    def bytes_per_sec(self) -> float:
        return self.bytes_read / self.elapsed_sec if self.elapsed_sec > 0 else 0.0

    def as_dict(self) -> dict:
        return {
            "stage": self.stage,
            "scanned": self.scanned,
            "pending": self.pending,
            "failed": self.failed,
            "skipped": self.skipped,
            "bytes_read": self.bytes_read,
            "bytes_per_sec": round(self.bytes_per_sec, 1),
            "total": self.total,
            "elapsed_sec": round(self.elapsed_sec, 3),
            "paused": self.paused,
            "version_changed": self.version_changed,
        }


def current_rss_bytes(include_children: bool = True) -> int:
    """Measure current process (plus optional direct children) RSS in bytes."""
    try:
        proc = psutil.Process()
        rss = proc.memory_info().rss
        if include_children:
            for child in proc.children(recursive=True):
                try:
                    rss += child.memory_info().rss
                except psutil.Error:
                    pass
        return int(rss)
    except Exception:  # noqa: BLE001
        return 0


def is_game_running() -> bool:
    """Return True if ``HeavenBurnsRed.exe`` is currently running (02 §7)."""
    override = os.environ.get("HBRIP_ASSUME_GAME_RUNNING")
    if override is not None:
        t = override.strip().lower()
        if t in ("1", "true", "yes"):
            return True
        if t in ("0", "false", "no"):
            return False
    try:
        for proc in psutil.process_iter(["name"]):
            name = (proc.info.get("name") or "").lower()
            if name == "heavenburnsred.exe":
                return True
    except Exception:  # noqa: BLE001
        pass
    return False


def plan_max_bundles(free_bytes=None, override=None, floor=128, ceiling=4096):
    """Cap for the dependency-closure size, scaled to free RAM and clamped to
    ``[floor, ceiling]``."""
    if override:
        return max(1, int(override))
    if free_bytes is None:
        free_bytes = resolve_budget(None)
    n = int(free_bytes // _AVG_BUNDLE_RESIDENT)
    return max(floor, min(ceiling, n))


def resolve_budget(budget=None, *, mode: str | None = None, fraction: float | None = None):
    """Resolve a memory budget, capping to physical RAM.

    Defaults to safe ``MODE_BALANCED`` (50% available RAM) per Design 02 §7
    when both ``mode`` and ``fraction`` are omitted; explicit ``mode``
    (``background``/``balanced``/``performance``) or explicit ``fraction``
    override the default ratio.
    """
    vm = psutil.virtual_memory()
    total = vm.total
    if budget is None:
        if fraction is not None:
            return int(vm.available * float(fraction))
        eff_mode = mode if mode is not None else MODE_BALANCED
        prof = _MODE_PROFILES.get(eff_mode)
        if prof is None:
            raise ValueError(f"unknown scheduler mode {eff_mode!r}")
        return int(vm.available * prof["ram_fraction"])
    if budget > total:
        warnings.warn(f"memory budget {budget} exceeds physical RAM {total}; capping")
        return int(total * 0.9)
    return int(budget)


def plan_workers(
    free_bytes=None,
    cpu=None,
    per_worker=DEFAULT_PER_WORKER,
    override=None,
    *,
    mode: str | None = None,
    current_rss: int | None = None,
):
    """Plan worker count from CPU, memory budget, mode profile, and optional RSS."""
    if override:
        return max(1, int(override))
    free_bytes = free_bytes if free_bytes is not None else resolve_budget(None, mode=mode)
    if current_rss is not None and current_rss > 0:
        # Subtract already-consumed RSS above a baseline 128 MiB so concurrency
        # backs off smoothly under real memory pressure.
        excess = max(0, current_rss - 128 * 2**20)
        free_bytes = max(per_worker, free_bytes - excess)
    cpu = cpu or os.cpu_count() or 1
    cpu_cap = cpu
    if mode is not None:
        prof = _MODE_PROFILES.get(mode)
        if prof is None:
            raise ValueError(f"unknown scheduler mode {mode!r}")
        cpu_cap = max(1, int(cpu * prof["cpu_fraction"]))
    by_mem = max(1, int(free_bytes // per_worker))
    return max(1, min(cpu_cap, by_mem))


def run(targets, work_fn, workers=None, per_worker=DEFAULT_PER_WORKER, budget=None,
        progress=None, on_result=None, *, mode: str | None = None,
        cancel_event: threading.Event | None = None):
    """Run ``work_fn`` across ``targets`` with bounded in-flight futures and
    as-completed result collection (so a single SQLite writer receives results
    as soon as each task finishes rather than blocking on head-of-line items)."""
    free = resolve_budget(budget, mode=mode)
    n = plan_workers(free_bytes=free, per_worker=per_worker, override=workers, mode=mode)
    if n == 1:
        for t in targets:
            if cancel_event is not None and cancel_event.is_set():
                break
            r = work_fn(t)
            if on_result:
                on_result(r)
            if progress:
                progress(1)
        return

    queue_factor = _MODE_PROFILES.get(mode or MODE_BALANCED, _MODE_PROFILES[MODE_BALANCED])["max_queue_factor"]
    max_inflight = max(n, n * queue_factor)
    it = iter(targets)
    with cf.ProcessPoolExecutor(max_workers=n) as ex:
        inflight: set[cf.Future] = set()
        exhausted = False

        def _refill() -> None:
            nonlocal exhausted
            while not exhausted and len(inflight) < max_inflight:
                if cancel_event is not None and cancel_event.is_set():
                    exhausted = True
                    break
                try:
                    item = next(it)
                except StopIteration:
                    exhausted = True
                    break
                inflight.add(ex.submit(work_fn, item))

        _refill()
        while inflight:
            done, inflight = cf.wait(inflight, return_when=cf.FIRST_COMPLETED)
            for fut in done:
                r = fut.result()
                if on_result:
                    on_result(r)
                if progress:
                    progress(1)
            if cancel_event is None or not cancel_event.is_set():
                _refill()


class PriorityWorkQueue:
    """Thread-safe bounded priority queue (user_browse > explicit > background)."""

    def __init__(self, maxsize: int = 256):
        self._maxsize = max(0, int(maxsize))
        self._heap: list[tuple[int, int, object]] = []
        self._seq = 0
        self._lock = threading.Lock()

    @property
    def maxsize(self) -> int:
        return self._maxsize

    def push(self, item: object, priority: int = PRIORITY_EXPLICIT_TASK) -> bool:
        with self._lock:
            if self._maxsize and len(self._heap) >= self._maxsize:
                return False
            self._seq += 1
            heapq.heappush(self._heap, (int(priority), self._seq, item))
            return True

    def pop(self) -> object | None:
        with self._lock:
            if not self._heap:
                return None
            return heapq.heappop(self._heap)[2]

    def __len__(self) -> int:
        with self._lock:
            return len(self._heap)


def run_prioritized(
    tasks: Iterable[tuple[int, object]],
    work_fn: Callable[[object], object],
    *,
    on_result: Callable[[object], None] | None = None,
    cancel_event: threading.Event | None = None,
    pause_event: threading.Event | None = None,
    maxsize: int = 256,
) -> int:
    """Execute ``(priority, payload)`` items in priority order using a bounded queue,
    checking pause/cancel at item boundaries."""
    q = PriorityWorkQueue(maxsize=maxsize)
    it = iter(tasks)
    exhausted = False

    def _refill() -> None:
        nonlocal exhausted
        while not exhausted and (q.maxsize == 0 or len(q) < q.maxsize):
            try:
                prio, item = next(it)
            except StopIteration:
                exhausted = True
                break
            q.push(item, prio)

    _refill()
    completed = 0
    while True:
        if cancel_event is not None and cancel_event.is_set():
            break
        if pause_event is not None and pause_event.is_set():
            break
        item = q.pop()
        if item is None:
            break
        res = work_fn(item)
        if on_result is not None:
            on_result(res)
        completed += 1
        _refill()
    return completed
