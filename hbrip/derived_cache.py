"""L2 derived cache manager with dependency-aware keys and LRU eviction (02 §3, §4, §5).

Dependency-sensitive caches (e.g., previews, decoded text/masterdata summaries,
thumbnails) embed:
* ``kind`` (artifact category: ``thumbnail``, ``media_meta``, ``text_summary``,
  ``masterdata_summary``, ``object_digest``, ...)
* ``content_identity`` (bundle identity + object key)
* ``dep_fingerprint`` (hash of the dependency bundle identities so a dependency
  change invalidates derived outputs while leaving bundle-local L1 intact!)
* ``decoder_config`` (normalized JSON of decode options)
* ``revision`` (``L2_PARSER_REVISION``)
"""
from __future__ import annotations

import hashlib
import json
import pathlib
from typing import Any, Sequence

from .index_db import AssetIndexDB, L2_PARSER_REVISION, utc_now_iso


def compute_dep_fingerprint(dep_identities: Sequence[bytes]) -> str:
    """Stable digest of a bundle's dependency identities (order-independent)."""
    h = hashlib.sha256()
    for ident in sorted(dep_identities):
        h.update(ident)
    return h.hexdigest()


def make_cache_key(
    *,
    kind: str,
    content_identity: str,
    dep_fingerprint: str = "",
    decoder_config: dict[str, Any] | None = None,
    revision: int = L2_PARSER_REVISION,
) -> str:
    """Build a collision-free L2 cache key incorporating dependencies & config."""
    cfg_json = json.dumps(decoder_config or {}, sort_keys=True, separators=(",", ":"))
    raw = f"{kind}\0{revision}\0{content_identity}\0{dep_fingerprint}\0{cfg_json}".encode("utf-8")
    return hashlib.sha256(raw).hexdigest()


class DerivedCacheStore:
    """SQLite-indexed L2 cache with optional on-disk blob storage and LRU pruning."""

    def __init__(
        self,
        db: AssetIndexDB,
        blob_root: str | pathlib.Path | None = None,
        *,
        max_bytes: int | None = None,
    ):
        self.db = db
        self.blob_root = pathlib.Path(blob_root) if blob_root is not None else None
        self.max_bytes = int(max_bytes) if max_bytes is not None else None
        if self.blob_root is not None:
            self.blob_root.mkdir(parents=True, exist_ok=True)

    def put(
        self,
        *,
        cache_key: str,
        kind: str,
        dep_fingerprint: str = "",
        payload_bytes: bytes | None = None,
        metadata: dict[str, Any] | None = None,
        revision: int = L2_PARSER_REVISION,
        max_bytes: int | None = None,
    ) -> dict:
        """Store an L2 entry (metadata JSON and/or on-disk blob) and update LRU timestamp.

        Enforces LRU eviction automatically when ``max_bytes`` is configured on
        either this call or the :class:`DerivedCacheStore` instance.
        """
        now = utc_now_iso()
        location: str | None = None
        size = 0
        if payload_bytes is not None:
            size = len(payload_bytes)
            if self.blob_root is not None:
                sub = self.blob_root / kind / cache_key[:2]
                sub.mkdir(parents=True, exist_ok=True)
                dst = sub / cache_key
                tmp = sub / f".{cache_key}.tmp"
                tmp.write_bytes(payload_bytes)
                tmp.replace(dst)
                location = str(dst)
        meta_json = json.dumps(metadata, ensure_ascii=False, sort_keys=True) if metadata is not None else None
        if payload_bytes is None and meta_json is not None:
            size = len(meta_json.encode("utf-8"))
        with self.db.con:
            self.db.con.execute(
                """
                INSERT INTO derived_cache(
                    cache_key, kind, revision, dep_fingerprint, location, size, last_access, metadata_json
                ) VALUES(?,?,?,?,?,?,?,?)
                ON CONFLICT(cache_key) DO UPDATE SET
                    kind = excluded.kind,
                    revision = excluded.revision,
                    dep_fingerprint = excluded.dep_fingerprint,
                    location = excluded.location,
                    size = excluded.size,
                    last_access = excluded.last_access,
                    metadata_json = excluded.metadata_json
                """,
                (cache_key, kind, revision, dep_fingerprint, location, size, now, meta_json),
            )
        eff_max = self.max_bytes if max_bytes is None else int(max_bytes)
        if eff_max is not None and eff_max >= 0:
            self.evict_lru(eff_max)
        return {
            "cache_key": cache_key,
            "kind": kind,
            "revision": revision,
            "location": location,
            "size": size,
            "last_access": now,
        }

    def get(self, cache_key: str, *, touch: bool = True) -> dict | None:
        """Fetch an L2 entry and refresh ``last_access`` if present and valid."""
        row = self.db.con.execute(
            "SELECT * FROM derived_cache WHERE cache_key = ?",
            (cache_key,),
        ).fetchone()
        if row is None:
            return None
        d = dict(row)
        if d.get("location") and not pathlib.Path(d["location"]).is_file():
            # Backing blob vanished -> evict stale metadata row (only in RW mode)
            if not self.db.read_only:
                with self.db.con:
                    self.db.con.execute("DELETE FROM derived_cache WHERE cache_key = ?", (cache_key,))
            return None
        if touch and not self.db.read_only:
            now = utc_now_iso()
            with self.db.con:
                self.db.con.execute(
                    "UPDATE derived_cache SET last_access = ? WHERE cache_key = ?",
                    (now, cache_key),
                )
            d["last_access"] = now
        if d.get("metadata_json"):
            d["metadata"] = json.loads(d["metadata_json"])
        else:
            d["metadata"] = None
        return d

    def read_blob(self, cache_key: str) -> bytes | None:
        entry = self.get(cache_key, touch=True)
        if entry is None or not entry.get("location"):
            return None
        return pathlib.Path(entry["location"]).read_bytes()

    def invalidate_by_dependency(self, dep_fingerprint: str) -> int:
        """Remove all L2 entries built against a superseded dependency fingerprint."""
        rows = self.db.con.execute(
            "SELECT cache_key, location FROM derived_cache WHERE dep_fingerprint = ?",
            (dep_fingerprint,),
        ).fetchall()
        for r in rows:
            if r["location"]:
                try:
                    pathlib.Path(r["location"]).unlink(missing_ok=True)
                except OSError:
                    pass
        with self.db.con:
            cur = self.db.con.execute(
                "DELETE FROM derived_cache WHERE dep_fingerprint = ?",
                (dep_fingerprint,),
            )
            return cur.rowcount

    def evict_lru(self, max_bytes: int, *, kind: str | None = None) -> dict:
        """Evict least-recently-accessed L2 entries until total size <= ``max_bytes``."""
        return self.prune_lru(max_bytes, kind=kind)

    def prune_lru(self, max_bytes: int, *, kind: str | None = None) -> dict:
        """Evict least-recently-accessed L2 entries until total size <= ``max_bytes``."""
        clauses = "WHERE kind = ?" if kind else ""
        params = [kind] if kind else []
        rows = self.db.con.execute(
            f"SELECT cache_key, location, size FROM derived_cache {clauses} ORDER BY last_access ASC, rowid ASC",
            params,
        ).fetchall()
        total = sum(int(r["size"]) for r in rows)
        evicted_keys: list[str] = []
        evicted_bytes = 0
        for r in rows:
            if total - evicted_bytes <= max_bytes:
                break
            evicted_keys.append(r["cache_key"])
            evicted_bytes += int(r["size"])
            if r["location"]:
                try:
                    pathlib.Path(r["location"]).unlink(missing_ok=True)
                except OSError:
                    pass
        if evicted_keys:
            with self.db.con:
                self.db.con.executemany(
                    "DELETE FROM derived_cache WHERE cache_key = ?",
                    [(k,) for k in evicted_keys],
                )
        return {
            "evicted_count": len(evicted_keys),
            "evicted_bytes": evicted_bytes,
            "remaining_bytes": max(0, total - evicted_bytes),
        }
