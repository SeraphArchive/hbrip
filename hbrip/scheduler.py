from __future__ import annotations

import concurrent.futures as cf
import os
import warnings

import psutil

DEFAULT_PER_WORKER = 512 * 2**20  # 512 MB; measured per-bundle peak is well under this

# Rough resident size of one loaded dependency bundle (UnityFS + typetrees) held
# in a closure. Used to scale the dependency-closure cap by available RAM.
_AVG_BUNDLE_RESIDENT = 8 * 2**20  # 8 MiB


def plan_max_bundles(free_bytes=None, override=None, floor=128, ceiling=4096):
    """Cap for the dependency-closure size, scaled to free RAM and clamped to
    ``[floor, ceiling]``. ``override`` (a CLI ``--workers``-style value) wins.
    Replaces the old fixed ``max_bundles=128`` so well-provisioned machines load
    deeper closures (fewer truncations -> fewer ``_unnamed`` nodes)."""
    if override:
        return max(1, int(override))
    if free_bytes is None:
        free_bytes = resolve_budget(None)
    n = int(free_bytes // _AVG_BUNDLE_RESIDENT)
    return max(floor, min(ceiling, n))


def plan_workers(free_bytes=None, cpu=None, per_worker=DEFAULT_PER_WORKER, override=None):
    if override:
        return max(1, int(override))
    free_bytes = free_bytes if free_bytes is not None else psutil.virtual_memory().available
    cpu = cpu or os.cpu_count() or 1
    by_mem = max(1, int(free_bytes // per_worker))
    return max(1, min(cpu, by_mem))


def resolve_budget(budget=None):
    """Resolve a memory budget, capping to the run machine's physical RAM.

    None -> 90% of currently-available RAM. A budget that exceeds total
    physical RAM is capped to 90% of total (with a warning) since it could
    never be honored anyway.
    """
    total = psutil.virtual_memory().total
    if budget is None:
        return int(psutil.virtual_memory().available * 0.9)
    if budget > total:
        warnings.warn(f"memory budget {budget} exceeds physical RAM {total}; capping")
        return int(total * 0.9)
    return budget


def run(targets, work_fn, workers=None, per_worker=DEFAULT_PER_WORKER, budget=None, progress=None, on_result=None):
    free = resolve_budget(budget)
    n = plan_workers(free_bytes=free, per_worker=per_worker, override=workers)
    if n == 1:
        for t in targets:
            r = work_fn(t)
            if on_result:
                on_result(r)
            if progress:
                progress(1)
        return
    with cf.ProcessPoolExecutor(max_workers=n) as ex:
        for r in ex.map(work_fn, targets):
            if on_result:
                on_result(r)
            if progress:
                progress(1)
