"""Run-summary aggregation and the ``_report.json`` writer.

Turns the per-worker ``counts`` (silently-unexported types, closure truncations)
plus a cheap directory scan of the output into a single visibility artifact.
"""
from __future__ import annotations

import json
import os
import pathlib


def merge_into(acc: dict, counts: dict | None, exported: int = 0) -> None:
    """Accumulate one worker's result into the run accumulator (in place)."""
    counts = counts or {}
    acc["exported_files"] = acc.get("exported_files", 0) + int(exported)
    acc["truncated_bundles"] = acc.get("truncated_bundles", 0) + int(counts.get("truncated", 0))
    st = acc.setdefault("skipped_types", {})
    for t, n in counts.get("skipped_type", {}).items():
        st[t] = st.get(t, 0) + n


def _dir_stats(root) -> tuple[int, int]:
    """(file_count, total_bytes) under ``root`` (iterative os.scandir walk)."""
    files = total = 0
    stack = [str(root)]
    while stack:
        d = stack.pop()
        try:
            with os.scandir(d) as it:
                for e in it:
                    if e.is_dir(follow_symlinks=False):
                        stack.append(e.path)
                    elif e.is_file(follow_symlinks=False):
                        files += 1
                        try:
                            total += e.stat().st_size
                        except OSError:
                            pass
        except OSError:
            pass
    return files, total


def _unnamed_counts(assets_dir) -> dict:
    """{type: file_count} under assets/_unnamed/<type>/."""
    out: dict = {}
    base = pathlib.Path(assets_dir) / "_unnamed"
    if not base.is_dir():
        return out
    for child in sorted(base.iterdir()):
        if child.is_dir():
            out[child.name] = _dir_stats(child)[0]
    return out


def write_report(out_dir, acc: dict, catalog_summary: dict | None = None) -> str:
    """Write ``out_dir/_report.json`` from the accumulator + a directory scan."""
    out = pathlib.Path(out_dir)
    report = {
        "exported_files": acc.get("exported_files", 0),
        "skipped_types": dict(sorted(acc.get("skipped_types", {}).items(),
                                     key=lambda kv: (-kv[1], kv[0]))),
        "truncated_bundles": acc.get("truncated_bundles", 0),
        "unnamed": _unnamed_counts(out / "assets"),
        "sizes": {},
        "catalog": catalog_summary or {},
    }
    for sub in ("assets", "media", "catalog"):
        d = out / sub
        if d.is_dir():
            n, b = _dir_stats(d)
            report["sizes"][sub] = {"files": n, "bytes": b}
    path = out / "_report.json"
    path.write_text(json.dumps(report, indent=1), encoding="utf-8")
    return str(path)
