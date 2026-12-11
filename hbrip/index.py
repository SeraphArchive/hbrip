"""Unified layered asset index entry points backed by :mod:`hbrip.index_db`."""
from __future__ import annotations

import pathlib

from . import config  # noqa: F401  (sets fallback Unity version)
from .index_db import (
    AssetIndexDB,
    BUNDLE_STATUS_INDEXED,
    stable_installation_id,
)
from .index_engine import (
    build_l0_index,
    ensure_l1_for_bundles,
    scan_bundle_unitypy,
    scan_l1_bundles,
)
from .scheduler import MODE_BALANCED


def build_index(
    bundles,
    db_path,
    workers=None,
    budget=None,
    catalog_hash=None,
    progress=None,
    *,
    mode: str = MODE_BALANCED,
    backend: str = "auto",
    rust_bin=None,
):
    """Incrementally index ``bundles`` into the normalized SQLite database at ``db_path``.

    Reuses already-indexed unchanged bundles across runs (no destructive
    wipe-and-rebuild when content hashes change). Errors are recorded in
    ``index_error`` instead of marking failed bundles as indexed.
    """
    bundle_paths = [pathlib.Path(b) for b in bundles]
    with AssetIndexDB(db_path) as db:
        if not bundle_paths:
            return
        inst_id = stable_installation_id(bundle_paths[0].parent)
        channel = f"standalone:{catalog_hash}" if catalog_hash else "standalone"
        to_scan_ids: list[int] = []
        skipped_done = 0
        for p in bundle_paths:
            if not p.is_file():
                continue
            src_kind = "cache" if p.name == "__data" else "install"
            bid, status = db.register_standalone_bundle(
                p,
                installation_id=inst_id,
                channel=channel,
                source_kind=src_kind,
            )
            if status == BUNDLE_STATUS_INDEXED:
                skipped_done += 1
            else:
                to_scan_ids.append(bid)
        if progress and skipped_done:
            progress(skipped_done)
        if not to_scan_ids:
            return

        prev_done = 0

        def _on_prog(p_info):
            nonlocal prev_done
            done_now = p_info.scanned + p_info.failed + p_info.skipped
            delta = done_now - prev_done
            if delta > 0 and progress:
                progress(delta)
                prev_done = done_now

        scan_l1_bundles(
            db,
            version_id=None,
            bundle_ids=to_scan_ids,
            backend=backend,
            mode=mode,
            workers=workers,
            budget=budget,
            on_progress=_on_prog,
            rust_bin=rust_bin,
        )


class Index:
    """Read-oriented handle over the normalized :class:`AssetIndexDB`."""

    def __init__(self, db_path, *, read_only: bool | None = None):
        p = pathlib.Path(db_path)
        eff_ro = (p.is_file() and p.stat().st_size > 0) if read_only is None else bool(read_only)
        self.db = AssetIndexDB(db_path, read_only=eff_ro, recover_inflight=not eff_ro)
        self.con = self.db.con

    def resolve_cab(self, cab: str) -> str | None:
        return self.db.resolve_cab(cab)

    def cab_for_bundle(self, bundle: str) -> str | None:
        cabs = self.cabs_for_bundle(bundle)
        return cabs[0] if cabs else None

    def cabs_for_bundle(self, bundle: str) -> list[str]:
        return self.db.cabs_for_bundle_path(str(bundle))

    def bundles_for(self, types=None, path_glob=None) -> list[str]:
        return self.db.bundles_for_filter(types=types, path_glob=path_glob)

    def bundles_for_paths(self, rules) -> tuple[set[str], list[str]]:
        return self.db.bundles_for_rules_l1(rules)

    def query_addresses(self, **kwargs):
        return self.db.query_addresses(**kwargs)

    def query_bundles(self, **kwargs):
        return self.db.query_bundles(**kwargs)

    def query_objects(self, **kwargs):
        return self.db.query_objects(**kwargs)

    def status(self, version_id=None) -> dict:
        return self.db.index_status(version_id=version_id)

    def close(self) -> None:
        self.db.close()

    def __enter__(self) -> "Index":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()


__all__ = [
    "AssetIndexDB",
    "Index",
    "build_index",
    "build_l0_index",
    "ensure_l1_for_bundles",
    "scan_bundle_unitypy",
    "scan_l1_bundles",
]
