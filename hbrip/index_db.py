"""Normalized SQLite storage for the layered L0/L1/L2 asset index (02 §5).

Design principles:
* Single-writer discipline with WAL mode, bounded checkpointing, foreign keys
  enabled, and short atomic transactions.
* Integer IDs for bundles, versions, serialized files, and types; numeric Unity
  ClassIDs; 32-byte BLOB identities; ``WITHOUT ROWID`` for high-cardinality
  object/external_ref/dependency tables; no redundant empty path column on
  non-container objects.
* Signed 64-bit Unity ``path_id`` values preserved losslessly in SQLite and
  formatted as decimal strings in JSON/RPC dicts to prevent JS precision loss.
* Keyset pagination for address/bundle/object queries (no default full-load API).
* Crash recovery: any bundle left in ``indexing`` state is reset to ``pending``
  on open.
* Cross-version L1 reuse: ``bundle`` rows are keyed by content ``identity`` BLOB
  and shared across ``version`` snapshots via ``version_bundle``.
"""
from __future__ import annotations

import dataclasses
import datetime as _dt
import fnmatch
import hashlib
import json
import pathlib
import sqlite3
import zlib
from typing import Iterable, Sequence

from .catalog import Catalog, _bundle_file, _is_bundle_location
from .sources import (
    AVAILABILITY_LOAD_FAILED,
    AVAILABILITY_MISSING,
    AVAILABILITY_REMOTE_ONLY,
    BundleResolutionReport,
    EffectiveCatalogSelection,
)

SCHEMA_VERSION = 2
L0_PARSER_REVISION = 1
L1_PARSER_REVISION = 1
L2_PARSER_REVISION = 1

BUNDLE_STATUS_PENDING = "pending"
BUNDLE_STATUS_INDEXING = "indexing"
BUNDLE_STATUS_INDEXED = "indexed"
BUNDLE_STATUS_FAILED = "failed"
BUNDLE_STATUS_UNAVAILABLE = "unavailable"
BUNDLE_STATUS_STALE = "stale"

# Common Unity ClassID <-> canonical name dictionary (extended dynamically as seen).
STANDARD_UNITY_CLASS_NAMES: dict[int, str] = {
    1: "GameObject",
    2: "Component",
    4: "Transform",
    20: "Camera",
    21: "Material",
    23: "MeshRenderer",
    28: "Texture2D",
    33: "MeshFilter",
    43: "Mesh",
    48: "Shader",
    49: "TextAsset",
    74: "AnimationClip",
    82: "AudioSource",
    83: "AudioClip",
    90: "Avatar",
    91: "AnimatorController",
    95: "Animator",
    108: "Light",
    114: "MonoBehaviour",
    115: "MonoScript",
    128: "Font",
    137: "SkinnedMeshRenderer",
    142: "AssetBundle",
    150: "PreloadData",
    198: "ParticleSystem",
    199: "ParticleSystemRenderer",
    212: "SpriteRenderer",
    213: "Sprite",
    222: "CanvasRenderer",
    223: "Canvas",
    224: "RectTransform",
    225: "CanvasGroup",
    328: "VideoPlayer",
    329: "VideoClip",
    687078895: "SpriteAtlas",
}
STANDARD_UNITY_CLASS_IDS: dict[str, int] = {v: k for k, v in STANDARD_UNITY_CLASS_NAMES.items()}

SCHEMA_SQL = """
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS type_dict (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT UNIQUE NOT NULL,
    class_id INTEGER
);

CREATE TABLE IF NOT EXISTS version (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source TEXT NOT NULL,
    asset_hash TEXT,
    asset_version TEXT,
    catalog_source TEXT NOT NULL,
    catalog_digest TEXT NOT NULL,
    build_id TEXT,
    possibly_stale INTEGER NOT NULL DEFAULT 0,
    stale_reason TEXT,
    locator_id TEXT,
    build_result_hash TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS bundle (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    identity BLOB UNIQUE NOT NULL,
    bundle_name TEXT,
    content_hash TEXT,
    size INTEGER NOT NULL DEFAULT 0,
    crc INTEGER NOT NULL DEFAULT 0,
    parser_revision INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK(status IN ('pending','indexing','indexed','failed','unavailable','stale')),
    updated_at TEXT
);

CREATE TABLE IF NOT EXISTS version_bundle (
    version_id INTEGER NOT NULL REFERENCES version(id) ON DELETE CASCADE,
    bundle_id INTEGER NOT NULL REFERENCES bundle(id),
    logical_name TEXT NOT NULL,
    bundle_file TEXT NOT NULL,
    internal_id TEXT,
    availability TEXT NOT NULL
        CHECK(availability IN ('installed','cached','fetched','remote_only','load_failed','missing')),
    listed_local INTEGER,
    PRIMARY KEY (version_id, bundle_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS local_file (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    installation_id TEXT NOT NULL,
    bundle_id INTEGER NOT NULL REFERENCES bundle(id),
    source TEXT NOT NULL CHECK(source IN ('install','cache','fetched')),
    relative_path TEXT NOT NULL,
    abs_path TEXT NOT NULL,
    size INTEGER,
    mtime_ns INTEGER,
    verified_digest BLOB,
    UNIQUE (installation_id, bundle_id, source)
);

CREATE TABLE IF NOT EXISTS serialized_file (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bundle_id INTEGER NOT NULL REFERENCES bundle(id) ON DELETE CASCADE,
    internal_name TEXT NOT NULL,
    format_version INTEGER,
    unity_version TEXT,
    target_platform INTEGER,
    UNIQUE (bundle_id, internal_name)
);

CREATE TABLE IF NOT EXISTS object (
    file_id INTEGER NOT NULL REFERENCES serialized_file(id) ON DELETE CASCADE,
    path_id INTEGER NOT NULL,
    class_id INTEGER NOT NULL,
    byte_offset INTEGER NOT NULL DEFAULT 0,
    byte_size INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (file_id, path_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS external_ref (
    file_id INTEGER NOT NULL REFERENCES serialized_file(id) ON DELETE CASCADE,
    ref_index INTEGER NOT NULL,
    cab TEXT,
    path TEXT,
    guid TEXT,
    PRIMARY KEY (file_id, ref_index)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS asset_address (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    version_id INTEGER NOT NULL REFERENCES version(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    internal_id TEXT,
    type_id INTEGER REFERENCES type_dict(id),
    owner_bundle_id INTEGER REFERENCES bundle(id),
    location_ordinal INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS container_mapping (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES serialized_file(id) ON DELETE CASCADE,
    container_path TEXT NOT NULL,
    target_file_ref INTEGER NOT NULL DEFAULT 0,
    target_path_id INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS dependency (
    version_id INTEGER NOT NULL REFERENCES version(id) ON DELETE CASCADE,
    owner_bundle_id INTEGER NOT NULL REFERENCES bundle(id),
    dep_bundle_id INTEGER NOT NULL REFERENCES bundle(id),
    PRIMARY KEY (version_id, owner_bundle_id, dep_bundle_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS index_error (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bundle_id INTEGER NOT NULL REFERENCES bundle(id) ON DELETE CASCADE,
    stage TEXT NOT NULL,
    revision INTEGER NOT NULL,
    error_code TEXT NOT NULL,
    message TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 1,
    last_error_at TEXT NOT NULL,
    UNIQUE (bundle_id, stage, revision)
);

CREATE TABLE IF NOT EXISTS derived_cache (
    cache_key TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    revision INTEGER NOT NULL,
    dep_fingerprint TEXT,
    location TEXT,
    size INTEGER NOT NULL DEFAULT 0,
    last_access TEXT NOT NULL,
    metadata_json TEXT
);

CREATE TABLE IF NOT EXISTS media_file (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    installation_id TEXT NOT NULL,
    source TEXT NOT NULL,
    relative_path TEXT NOT NULL,
    abs_path TEXT NOT NULL,
    magic TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    bank_name TEXT,
    cue_names_json TEXT,
    linked_awb_path TEXT,
    catalog_address TEXT,
    content_md5 TEXT,
    UNIQUE (installation_id, source, relative_path)
);

CREATE TABLE IF NOT EXISTS catalog_snapshot (
    version_id INTEGER PRIMARY KEY REFERENCES version(id) ON DELETE CASCADE,
    catalog_digest TEXT NOT NULL,
    compression TEXT NOT NULL DEFAULT 'zlib',
    raw_size INTEGER,
    raw_blob BLOB NOT NULL,
    created_at TEXT NOT NULL
);
"""

INDEX_SQL = """
CREATE INDEX IF NOT EXISTS idx_version_lookup
    ON version(source, catalog_digest, catalog_source);
CREATE INDEX IF NOT EXISTS idx_version_asset_hash
    ON version(asset_hash);
CREATE INDEX IF NOT EXISTS idx_bundle_status
    ON bundle(status, parser_revision);
CREATE INDEX IF NOT EXISTS idx_version_bundle_avail
    ON version_bundle(version_id, availability);
CREATE INDEX IF NOT EXISTS idx_version_bundle_file
    ON version_bundle(version_id, bundle_file);
CREATE INDEX IF NOT EXISTS idx_local_file_bundle
    ON local_file(bundle_id);
CREATE INDEX IF NOT EXISTS idx_local_file_abs
    ON local_file(abs_path);
CREATE INDEX IF NOT EXISTS idx_serialized_file_name
    ON serialized_file(internal_name);
CREATE INDEX IF NOT EXISTS idx_serialized_file_bundle
    ON serialized_file(bundle_id);
CREATE INDEX IF NOT EXISTS idx_object_class_file
    ON object(class_id, file_id);
CREATE INDEX IF NOT EXISTS idx_asset_address_ver_key
    ON asset_address(version_id, key, id);
CREATE INDEX IF NOT EXISTS idx_asset_address_ver_iid
    ON asset_address(version_id, internal_id);
CREATE INDEX IF NOT EXISTS idx_asset_address_ver_owner
    ON asset_address(version_id, owner_bundle_id);
CREATE INDEX IF NOT EXISTS idx_asset_address_ver_type
    ON asset_address(version_id, type_id, id);
CREATE INDEX IF NOT EXISTS idx_container_path
    ON container_mapping(container_path);
CREATE INDEX IF NOT EXISTS idx_container_file_target
    ON container_mapping(file_id, target_file_ref, target_path_id);
CREATE INDEX IF NOT EXISTS idx_dependency_owner
    ON dependency(version_id, owner_bundle_id);
CREATE INDEX IF NOT EXISTS idx_media_bank
    ON media_file(installation_id, bank_name);
CREATE INDEX IF NOT EXISTS idx_media_md5
    ON media_file(installation_id, content_md5);
CREATE INDEX IF NOT EXISTS idx_derived_kind_access
    ON derived_cache(kind, last_access);
"""


def utc_now_iso() -> str:
    return _dt.datetime.now(_dt.timezone.utc).replace(microsecond=0).isoformat()


def normalize_installation_path(path: str | pathlib.Path) -> str:
    """Normalize a filesystem path string identically across Python and Rust."""
    s = str(pathlib.Path(path).resolve()).replace("\\", "/")
    low = s.lower()
    if low.startswith("//?/unc/"):
        s = "//" + s[8:]
    elif low.startswith("//?/"):
        s = s[4:]
    if len(s) > 1 and not (len(s) == 3 and s[1:3] == ":/"):
        s = s.rstrip("/")
    return s.lower()


def stable_installation_id(path: str | pathlib.Path) -> str:
    """Derive a deterministic installation token from a normalized path string."""
    norm = normalize_installation_path(path)
    return hashlib.sha256(norm.encode("utf-8")).hexdigest()[:16]


@dataclasses.dataclass(frozen=True)
class SerializedFileScan:
    internal_name: str
    format_version: int | None
    unity_version: str | None
    target_platform: int | None
    objects: tuple[tuple[int, int, int, int], ...]  # (path_id, class_id, byte_offset, byte_size)
    external_refs: tuple[tuple[int, str | None, str | None, str | None], ...]  # (ref_index, cab, path, guid)
    containers: tuple[tuple[str, int, int], ...]  # (container_path, target_file_ref, target_path_id)
    type_names: dict[int, str] = dataclasses.field(default_factory=dict)


@dataclasses.dataclass(frozen=True)
class BundleL1Scan:
    serialized_files: tuple[SerializedFileScan, ...]
    backend: str = "unitypy"
    parser_revision: int = L1_PARSER_REVISION


@dataclasses.dataclass(frozen=True)
class PageResult:
    items: list[dict]
    next_cursor: int | None
    limit: int


class AssetIndexDB:
    """Single-writer SQLite interface for the L0/L1/L2 asset index."""

    def __init__(
        self,
        db_path: str | pathlib.Path,
        *,
        read_only: bool = False,
        wal: bool = True,
        recover_inflight: bool = True,
    ):
        self.db_path = pathlib.Path(db_path)
        self.read_only = read_only
        if not read_only:
            self.db_path.parent.mkdir(parents=True, exist_ok=True)
            self.con = sqlite3.connect(str(self.db_path), timeout=30.0)
        else:
            uri = self.db_path.resolve().as_uri() + "?mode=ro"
            self.con = sqlite3.connect(uri, uri=True, timeout=30.0)
        self.con.row_factory = sqlite3.Row
        self.con.execute("PRAGMA foreign_keys = ON")
        self.con.execute("PRAGMA busy_timeout = 5000")
        if not read_only:
            if wal:
                try:
                    self.con.execute("PRAGMA journal_mode = WAL")
                    self.con.execute("PRAGMA wal_autocheckpoint = 1000")
                except sqlite3.OperationalError:
                    pass
            self.con.execute("PRAGMA synchronous = NORMAL")
            self.con.execute("PRAGMA temp_store = MEMORY")
            self._init_schema()
            if recover_inflight:
                self.recover_interrupted_indexing()

    def close(self) -> None:
        self.con.close()

    def __enter__(self) -> "AssetIndexDB":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()

    def _init_schema(self) -> None:
        with self.con:
            self.con.executescript(SCHEMA_SQL)
            self._migrate_catalog_snapshot_columns()
            self.con.executescript(INDEX_SQL)
            self.con.execute(
                "INSERT OR IGNORE INTO meta(key, value) VALUES('schema_version', ?)",
                (str(SCHEMA_VERSION),),
            )
            self.con.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES('l0_parser_revision', ?)",
                (str(L0_PARSER_REVISION),),
            )
            self.con.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES('l1_parser_revision', ?)",
                (str(L1_PARSER_REVISION),),
            )
            self.con.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES('l2_parser_revision', ?)",
                (str(L2_PARSER_REVISION),),
            )
            # Seed standard Unity ClassID -> name mappings
            self.con.executemany(
                "INSERT OR IGNORE INTO type_dict(name, class_id) VALUES(?, ?)",
                [(name, cid) for cid, name in STANDARD_UNITY_CLASS_NAMES.items()],
            )

    def _migrate_catalog_snapshot_columns(self) -> None:
        cols = {
            r["name"]
            for r in self.con.execute("PRAGMA table_info(catalog_snapshot)").fetchall()
        }
        if not cols:
            return
        if "compressed_bytes" in cols and "raw_blob" not in cols:
            self.con.executescript(
                """
                ALTER TABLE catalog_snapshot RENAME TO catalog_snapshot_legacy;
                CREATE TABLE catalog_snapshot (
                    version_id INTEGER PRIMARY KEY REFERENCES version(id) ON DELETE CASCADE,
                    catalog_digest TEXT NOT NULL,
                    compression TEXT NOT NULL DEFAULT 'zlib',
                    raw_size INTEGER,
                    raw_blob BLOB NOT NULL,
                    created_at TEXT NOT NULL
                );
                INSERT INTO catalog_snapshot(version_id, catalog_digest, compression, raw_size, raw_blob, created_at)
                SELECT version_id, catalog_digest, 'zlib', raw_size, compressed_bytes, created_at
                FROM catalog_snapshot_legacy;
                DROP TABLE catalog_snapshot_legacy;
                """
            )
        elif "raw_size" not in cols:
            self.con.execute("ALTER TABLE catalog_snapshot ADD COLUMN raw_size INTEGER")

    def recover_interrupted_indexing(self) -> int:
        """Reset bundles left in ``indexing`` state back to ``pending`` after a crash."""
        with self.con:
            cur = self.con.execute(
                "UPDATE bundle SET status = ?, updated_at = ? WHERE status = ?",
                (BUNDLE_STATUS_PENDING, utc_now_iso(), BUNDLE_STATUS_INDEXING),
            )
            return cur.rowcount

    def ensure_type(self, name: str, class_id: int | None = None) -> int:
        row = self.con.execute("SELECT id, class_id FROM type_dict WHERE name = ?", (name,)).fetchone()
        if row is not None:
            if class_id is not None and row["class_id"] is None:
                self.con.execute("UPDATE type_dict SET class_id = ? WHERE id = ?", (class_id, row["id"]))
            return int(row["id"])
        cur = self.con.execute(
            "INSERT INTO type_dict(name, class_id) VALUES(?, ?)",
            (name, class_id),
        )
        return int(cur.lastrowid)

    def class_name_map(self) -> dict[int, str]:
        out = dict(STANDARD_UNITY_CLASS_NAMES)
        for row in self.con.execute("SELECT class_id, name FROM type_dict WHERE class_id IS NOT NULL"):
            out[int(row["class_id"])] = row["name"]
        return out

    # ------------------------------------------------------------------
    # L0 ingestion (Catalog + sources + snapshot)
    # ------------------------------------------------------------------

    def ingest_l0(
        self,
        cat: Catalog,
        selection: EffectiveCatalogSelection,
        resolution: BundleResolutionReport,
        *,
        installation_id: str,
        save_snapshot: bool = True,
        raw_catalog_bytes: bytes | None = None,
    ) -> dict:
        """Atomically commit a catalog version, bundle rows, local files, addresses, and deps.

        Reuses existing ``bundle`` rows whose ``identity`` BLOB already exists
        (preserving their ``indexed`` L1 status when ``parser_revision`` is
        compatible). Existing versions with identical ``(source, catalog_digest,
        catalog_source, asset_hash)`` update availability/local_file mappings
        without duplicating version rows.
        """
        now = utc_now_iso()
        existing_ver = self.con.execute(
            """
            SELECT id FROM version
            WHERE source = ? AND catalog_digest = ? AND catalog_source = ?
              AND COALESCE(asset_hash, '') = COALESCE(?, '')
            ORDER BY id DESC LIMIT 1
            """,
            (selection.channel, selection.catalog_digest, selection.catalog_source, selection.asset_hash),
        ).fetchone()

        reused_bundles = 0
        new_bundles = 0
        stale_bundles = 0

        with self.con:
            if existing_ver is not None:
                version_id = int(existing_ver["id"])
                self.con.execute(
                    """
                    UPDATE version
                    SET asset_version = COALESCE(?, asset_version),
                        build_id = COALESCE(?, build_id),
                        possibly_stale = ?,
                        stale_reason = ?
                    WHERE id = ?
                    """,
                    (
                        selection.asset_version,
                        selection.build_id,
                        1 if selection.possibly_stale else 0,
                        selection.stale_reason,
                        version_id,
                    ),
                )
            else:
                cur = self.con.execute(
                    """
                    INSERT INTO version(
                        source, asset_hash, asset_version, catalog_source,
                        catalog_digest, build_id, possibly_stale, stale_reason,
                        locator_id, build_result_hash, created_at
                    ) VALUES(?,?,?,?,?,?,?,?,?,?,?)
                    """,
                    (
                        selection.channel,
                        selection.asset_hash,
                        selection.asset_version,
                        selection.catalog_source,
                        selection.catalog_digest,
                        selection.build_id,
                        1 if selection.possibly_stale else 0,
                        selection.stale_reason,
                        cat.locator_id,
                        cat.build_result_hash,
                        now,
                    ),
                )
                version_id = int(cur.lastrowid)

            # Upsert bundles keyed by identity BLOB and reuse compatible L1 state
            existing_map: dict[bytes, tuple[int, str, int]] = {
                bytes(r["identity"]): (int(r["id"]), r["status"], int(r["parser_revision"]))
                for r in self.con.execute("SELECT id, identity, status, parser_revision FROM bundle")
            }
            bundle_id_by_file: dict[str, int] = {}
            vb_rows: list[tuple] = []
            lf_rows: list[tuple] = []

            for bfile, rec in resolution.bundles.items():
                is_local = rec.local_path is not None
                hit = existing_map.get(rec.identity)
                if hit is not None:
                    bid, status, prev_rev = hit
                    if status == BUNDLE_STATUS_INDEXED and prev_rev == L1_PARSER_REVISION:
                        reused_bundles += 1
                    elif status == BUNDLE_STATUS_INDEXED and prev_rev != L1_PARSER_REVISION:
                        self.con.execute(
                            "UPDATE bundle SET status = ?, updated_at = ? WHERE id = ?",
                            (BUNDLE_STATUS_STALE, now, bid),
                        )
                        stale_bundles += 1
                    elif status == BUNDLE_STATUS_UNAVAILABLE and is_local:
                        self.con.execute(
                            "UPDATE bundle SET status = ?, updated_at = ? WHERE id = ?",
                            (BUNDLE_STATUS_PENDING, now, bid),
                        )
                else:
                    init_status = BUNDLE_STATUS_PENDING if is_local else BUNDLE_STATUS_UNAVAILABLE
                    cur = self.con.execute(
                        """
                        INSERT INTO bundle(identity, bundle_name, content_hash, size, crc, parser_revision, status, updated_at)
                        VALUES(?,?,?,?,?,?,?,?)
                        """,
                        (
                            rec.identity,
                            rec.logical_name,
                            rec.catalog_hash,
                            rec.catalog_size,
                            rec.catalog_crc,
                            0,
                            init_status,
                            now,
                        ),
                    )
                    bid = int(cur.lastrowid)
                    existing_map[rec.identity] = (bid, init_status, 0)
                    new_bundles += 1

                bundle_id_by_file[bfile] = bid
                listed_int = None if rec.listed_local is None else (1 if rec.listed_local else 0)
                vb_rows.append((
                    version_id,
                    bid,
                    rec.logical_name,
                    bfile,
                    rec.internal_id,
                    rec.availability,
                    listed_int,
                ))
                if rec.local_path is not None and rec.source_kind is not None:
                    lf_rows.append((
                        installation_id,
                        bid,
                        rec.source_kind,
                        rec.relative_path or rec.local_path.name,
                        str(rec.local_path),
                        rec.file_size,
                        rec.mtime_ns,
                    ))

            self.con.executemany(
                """
                INSERT INTO version_bundle(
                    version_id, bundle_id, logical_name, bundle_file, internal_id, availability, listed_local
                ) VALUES(?,?,?,?,?,?,?)
                ON CONFLICT(version_id, bundle_id) DO UPDATE SET
                    logical_name = excluded.logical_name,
                    bundle_file = excluded.bundle_file,
                    internal_id = excluded.internal_id,
                    availability = CASE
                        WHEN version_bundle.availability = 'load_failed' AND excluded.availability IN ('installed','cached','fetched')
                        THEN 'load_failed'
                        ELSE excluded.availability
                    END,
                    listed_local = excluded.listed_local
                """,
                vb_rows,
            )
            if lf_rows:
                self.con.executemany(
                    """
                    INSERT INTO local_file(
                        installation_id, bundle_id, source, relative_path, abs_path, size, mtime_ns
                    ) VALUES(?,?,?,?,?,?,?)
                    ON CONFLICT(installation_id, bundle_id, source) DO UPDATE SET
                        relative_path = excluded.relative_path,
                        abs_path = excluded.abs_path,
                        size = excluded.size,
                        mtime_ns = excluded.mtime_ns
                    """,
                    lf_rows,
                )

            # Populate asset_address & dependency only for a newly inserted version
            if existing_ver is None:
                type_cache: dict[str, int] = {
                    r["name"]: int(r["id"])
                    for r in self.con.execute("SELECT id, name FROM type_dict")
                }

                def _tid(tname: str | None) -> int | None:
                    if not tname:
                        return None
                    tid = type_cache.get(tname)
                    if tid is None:
                        short = tname.rsplit(".", 1)[-1] if "." in tname else tname
                        cid = STANDARD_UNITY_CLASS_IDS.get(short)
                        cur_t = self.con.execute(
                            "INSERT INTO type_dict(name, class_id) VALUES(?, ?)",
                            (tname, cid),
                        )
                        tid = int(cur_t.lastrowid)
                        type_cache[tname] = tid
                    return tid

                addr_rows: list[tuple] = []
                dep_pairs: set[tuple[int, int, int]] = set()
                for key, locs in cat.resources.items():
                    key_str = key if isinstance(key, str) else json.dumps(key)
                    for ordinal, loc in enumerate(locs):
                        db_files = [
                            f
                            for f in (_bundle_file(d) for d in loc.dependencies if _is_bundle_location(d))
                            if f
                        ]
                        owner_f = db_files[0] if db_files else (_bundle_file(loc) if _is_bundle_location(loc) else None)
                        owner_bid = bundle_id_by_file.get(owner_f) if owner_f else None
                        addr_rows.append((
                            version_id,
                            key_str,
                            loc.internal_id,
                            _tid(loc.type_name),
                            owner_bid,
                            ordinal,
                        ))
                        if owner_bid is not None and len(db_files) > 1:
                            for dep_f in db_files[1:]:
                                dep_bid = bundle_id_by_file.get(dep_f)
                                if dep_bid is not None and dep_bid != owner_bid:
                                    dep_pairs.add((version_id, owner_bid, dep_bid))

                if addr_rows:
                    self.con.executemany(
                        """
                        INSERT INTO asset_address(
                            version_id, key, internal_id, type_id, owner_bundle_id, location_ordinal
                        ) VALUES(?,?,?,?,?,?)
                        """,
                        addr_rows,
                    )
                if dep_pairs:
                    self.con.executemany(
                        "INSERT OR IGNORE INTO dependency(version_id, owner_bundle_id, dep_bundle_id) VALUES(?,?,?)",
                        list(dep_pairs),
                    )

                if save_snapshot:
                    raw_bytes = raw_catalog_bytes
                    if raw_bytes is None and selection.catalog_path.is_file():
                        raw_bytes = selection.catalog_path.read_bytes()
                    if raw_bytes is not None:
                        compressed = zlib.compress(raw_bytes, level=6)
                        self.con.execute(
                            """
                            INSERT OR REPLACE INTO catalog_snapshot(
                                version_id, catalog_digest, compression, raw_size, raw_blob, created_at
                            ) VALUES(?,?,?,?,?,?)
                            """,
                            (version_id, selection.catalog_digest, "zlib", len(raw_bytes), compressed, now),
                        )

        return {
            "version_id": version_id,
            "existing_version": existing_ver is not None,
            "total_bundles": len(resolution.bundles),
            "new_bundles": new_bundles,
            "reused_indexed_bundles": reused_bundles,
            "stale_bundles": stale_bundles,
            "counts_by_availability": dict(resolution.counts_by_availability),
            "possibly_stale": selection.possibly_stale,
            "catalog_source": selection.catalog_source,
            "asset_hash": selection.asset_hash,
        }

    # ------------------------------------------------------------------
    # Standalone / ad-hoc bundle registration (for directory-only indexing)
    # ------------------------------------------------------------------

    def register_standalone_bundle(
        self,
        bundle_path: str | pathlib.Path,
        *,
        installation_id: str,
        channel: str = "standalone",
        version_id: int | None = None,
        source_kind: str = "install",
    ) -> tuple[int, str]:
        """Register an on-disk bundle without a catalog (e.g. ``hbrip index --bundles``).

        Computes identity from ``(channel, bundle_id, size, mtime_ns)`` (or file
        hash when needed) so incremental re-runs skip unchanged files.
        Returns ``(bundle_id, current_status)``.
        """
        from .discovery import bundle_id as _bid_name

        p = pathlib.Path(bundle_path)
        st = p.stat()
        bname = _bid_name(p)
        ident = hashlib.sha256(
            f"hbrip:standalone:v1\0{channel}\0{bname}\0{st.st_size}\0{st.st_mtime_ns}".encode("utf-8")
        ).digest()
        now = utc_now_iso()
        with self.con:
            row = self.con.execute(
                "SELECT id, status, parser_revision FROM bundle WHERE identity = ?",
                (ident,),
            ).fetchone()
            if row is not None:
                bid = int(row["id"])
                status = row["status"]
                if status == BUNDLE_STATUS_INDEXED and int(row["parser_revision"]) != L1_PARSER_REVISION:
                    status = BUNDLE_STATUS_STALE
                    self.con.execute(
                        "UPDATE bundle SET status = ?, updated_at = ? WHERE id = ?",
                        (status, now, bid),
                    )
            else:
                cur = self.con.execute(
                    """
                    INSERT INTO bundle(identity, bundle_name, content_hash, size, crc, parser_revision, status, updated_at)
                    VALUES(?,?,?,?,?,?,?,?)
                    """,
                    (ident, bname, None, st.st_size, 0, 0, BUNDLE_STATUS_PENDING, now),
                )
                bid = int(cur.lastrowid)
                status = BUNDLE_STATUS_PENDING
            self.con.execute(
                """
                INSERT INTO local_file(
                    installation_id, bundle_id, source, relative_path, abs_path, size, mtime_ns
                ) VALUES(?,?,?,?,?,?,?)
                ON CONFLICT(installation_id, bundle_id, source) DO UPDATE SET
                    relative_path = excluded.relative_path,
                    abs_path = excluded.abs_path,
                    size = excluded.size,
                    mtime_ns = excluded.mtime_ns
                """,
                (installation_id, bid, source_kind, bname, str(p), st.st_size, st.st_mtime_ns),
            )
            if version_id is not None:
                avail = "cached" if source_kind == "cache" else "installed"
                self.con.execute(
                    """
                    INSERT OR IGNORE INTO version_bundle(
                        version_id, bundle_id, logical_name, bundle_file, internal_id, availability, listed_local
                    ) VALUES(?,?,?,?,?,?,NULL)
                    """,
                    (version_id, bid, bname, bname, None, avail),
                )
        return bid, status

    # ------------------------------------------------------------------
    # L1 transaction writers (atomic objects + status, error recording)
    # ------------------------------------------------------------------

    def mark_bundle_indexing(self, bundle_id: int) -> None:
        with self.con:
            self.con.execute(
                "UPDATE bundle SET status = ?, updated_at = ? WHERE id = ?",
                (BUNDLE_STATUS_INDEXING, utc_now_iso(), bundle_id),
            )

    def commit_l1_scan(
        self,
        bundle_id: int,
        scan: BundleL1Scan,
        *,
        verified_digest: bytes | None = None,
        local_file_id: int | None = None,
    ) -> int:
        """Atomically write all L1 rows for one bundle and mark it ``indexed``."""
        now = utc_now_iso()
        total_objects = 0
        with self.con:
            # Clear prior L1 rows for this bundle (if re-indexing after parser bump)
            self.con.execute("DELETE FROM serialized_file WHERE bundle_id = ?", (bundle_id,))

            # Register any newly discovered type_id -> class_id names
            for sf in scan.serialized_files:
                for cid, tname in sf.type_names.items():
                    self.con.execute(
                        "INSERT OR IGNORE INTO type_dict(name, class_id) VALUES(?, ?)",
                        (tname, cid),
                    )
                cur = self.con.execute(
                    """
                    INSERT INTO serialized_file(
                        bundle_id, internal_name, format_version, unity_version, target_platform
                    ) VALUES(?,?,?,?,?)
                    """,
                    (
                        bundle_id,
                        sf.internal_name,
                        sf.format_version,
                        sf.unity_version,
                        sf.target_platform,
                    ),
                )
                file_id = int(cur.lastrowid)
                if sf.objects:
                    total_objects += len(sf.objects)
                    self.con.executemany(
                        """
                        INSERT OR REPLACE INTO object(
                            file_id, path_id, class_id, byte_offset, byte_size
                        ) VALUES(?,?,?,?,?)
                        """,
                        [(file_id, pid, cid, off, sz) for pid, cid, off, sz in sf.objects],
                    )
                if sf.external_refs:
                    self.con.executemany(
                        """
                        INSERT OR REPLACE INTO external_ref(
                            file_id, ref_index, cab, path, guid
                        ) VALUES(?,?,?,?,?)
                        """,
                        [(file_id, ridx, cab, p, guid) for ridx, cab, p, guid in sf.external_refs],
                    )
                if sf.containers:
                    self.con.executemany(
                        """
                        INSERT INTO container_mapping(
                            file_id, container_path, target_file_ref, target_path_id
                        ) VALUES(?,?,?,?)
                        """,
                        [(file_id, cpath, fref, pid) for cpath, fref, pid in sf.containers],
                    )

            self.con.execute(
                """
                UPDATE bundle
                SET status = ?, parser_revision = ?, updated_at = ?
                WHERE id = ?
                """,
                (BUNDLE_STATUS_INDEXED, scan.parser_revision, now, bundle_id),
            )
            if verified_digest is not None and local_file_id is not None:
                self.con.execute(
                    "UPDATE local_file SET verified_digest = ? WHERE id = ?",
                    (verified_digest, local_file_id),
                )
            # Clear prior L1 errors for this revision once succeeded
            self.con.execute(
                "DELETE FROM index_error WHERE bundle_id = ? AND stage = 'L1'",
                (bundle_id,),
            )
        return total_objects

    def record_bundle_failure(
        self,
        bundle_id: int,
        *,
        stage: str,
        error_code: str,
        message: str,
        revision: int = L1_PARSER_REVISION,
        mark_load_failed: bool = True,
        version_id: int | None = None,
    ) -> None:
        """Atomically record failure in ``index_error`` and set bundle status ``failed``."""
        now = utc_now_iso()
        with self.con:
            self.con.execute(
                """
                INSERT INTO index_error(bundle_id, stage, revision, error_code, message, attempts, last_error_at)
                VALUES(?,?,?,?,?,1,?)
                ON CONFLICT(bundle_id, stage, revision) DO UPDATE SET
                    error_code = excluded.error_code,
                    message = excluded.message,
                    attempts = index_error.attempts + 1,
                    last_error_at = excluded.last_error_at
                """,
                (bundle_id, stage, revision, error_code, message[:2000], now),
            )
            self.con.execute(
                "UPDATE bundle SET status = ?, updated_at = ? WHERE id = ?",
                (BUNDLE_STATUS_FAILED, now, bundle_id),
            )
            if mark_load_failed:
                if version_id is not None:
                    self.con.execute(
                        "UPDATE version_bundle SET availability = ? WHERE version_id = ? AND bundle_id = ?",
                        (AVAILABILITY_LOAD_FAILED, version_id, bundle_id),
                    )
                else:
                    self.con.execute(
                        "UPDATE version_bundle SET availability = ? WHERE bundle_id = ?",
                        (AVAILABILITY_LOAD_FAILED, bundle_id),
                    )

    # ------------------------------------------------------------------
    # Queries (keyset-paginated, never full-load by default)
    # ------------------------------------------------------------------

    def latest_version_id(self, source: str | None = None) -> int | None:
        if source is not None:
            r = self.con.execute(
                "SELECT id FROM version WHERE source = ? ORDER BY id DESC LIMIT 1",
                (source,),
            ).fetchone()
        else:
            r = self.con.execute("SELECT id FROM version ORDER BY id DESC LIMIT 1").fetchone()
        return int(r["id"]) if r else None

    def list_versions(self) -> list[dict]:
        rows = self.con.execute("SELECT * FROM version ORDER BY id DESC").fetchall()
        return [dict(r) for r in rows]

    def get_version(self, version_id: int) -> dict | None:
        r = self.con.execute("SELECT * FROM version WHERE id = ?", (version_id,)).fetchone()
        return dict(r) if r else None

    def index_status(self, version_id: int | None = None) -> dict:
        """Report coverage, bundle statuses, availability counts, and error totals."""
        vid = version_id if version_id is not None else self.latest_version_id()
        by_status = {
            r["status"]: int(r["cnt"])
            for r in self.con.execute("SELECT status, COUNT(*) AS cnt FROM bundle GROUP BY status")
        }
        err_count = int(self.con.execute("SELECT COUNT(*) FROM index_error").fetchone()[0])
        sf_count = int(self.con.execute("SELECT COUNT(*) FROM serialized_file").fetchone()[0])
        obj_count = int(self.con.execute("SELECT COUNT(*) FROM object").fetchone()[0])
        media_count = int(self.con.execute("SELECT COUNT(*) FROM media_file").fetchone()[0])
        out: dict = {
            "version_id": vid,
            "version": self.get_version(vid) if vid is not None else None,
            "bundles_by_status": by_status,
            "error_count": err_count,
            "serialized_file_count": sf_count,
            "object_count": obj_count,
            "media_file_count": media_count,
        }
        if vid is not None:
            by_avail = {
                r["availability"]: int(r["cnt"])
                for r in self.con.execute(
                    "SELECT availability, COUNT(*) AS cnt FROM version_bundle WHERE version_id = ? GROUP BY availability",
                    (vid,),
                )
            }
            by_vstatus = {
                r["status"]: int(r["cnt"])
                for r in self.con.execute(
                    """
                    SELECT b.status, COUNT(*) AS cnt
                    FROM version_bundle vb JOIN bundle b ON b.id = vb.bundle_id
                    WHERE vb.version_id = ?
                    GROUP BY b.status
                    """,
                    (vid,),
                )
            }
            addr_count = int(
                self.con.execute("SELECT COUNT(*) FROM asset_address WHERE version_id = ?", (vid,)).fetchone()[0]
            )
            out["version_bundles_by_availability"] = by_avail
            out["version_bundles_by_status"] = by_vstatus
            out["address_count"] = addr_count
        return out

    def query_addresses(
        self,
        version_id: int | None = None,
        *,
        prefix: str | None = None,
        glob: str | None = None,
        type_name: str | None = None,
        availability: str | None = None,
        after_id: int = 0,
        limit: int = 100,
    ) -> PageResult:
        """Keyset-paginated L0 address browser."""
        vid = version_id if version_id is not None else self.latest_version_id()
        if vid is None:
            return PageResult(items=[], next_cursor=None, limit=limit)
        limit = max(1, min(int(limit), 1000))
        clauses = ["aa.version_id = ?", "aa.id > ?"]
        params: list = [vid, int(after_id)]
        if prefix:
            clauses.append("aa.key >= ? AND aa.key < ?")
            params.extend([prefix, prefix[:-1] + chr(ord(prefix[-1]) + 1)])
        if glob:
            clauses.append("aa.key GLOB ?")
            params.append(glob)
        if type_name:
            clauses.append("td.name LIKE ?")
            params.append(f"%{type_name}%")
        if availability:
            clauses.append("vb.availability = ?")
            params.append(availability)
        sql = f"""
            SELECT aa.id, aa.key, aa.internal_id, td.name AS type_name,
                   aa.owner_bundle_id, vb.bundle_file, vb.availability, b.status AS l1_status
            FROM asset_address aa
            LEFT JOIN type_dict td ON td.id = aa.type_id
            LEFT JOIN version_bundle vb
                ON vb.version_id = aa.version_id AND vb.bundle_id = aa.owner_bundle_id
            LEFT JOIN bundle b ON b.id = aa.owner_bundle_id
            WHERE {' AND '.join(clauses)}
            ORDER BY aa.id ASC
            LIMIT ?
        """
        params.append(limit + 1)
        rows = self.con.execute(sql, params).fetchall()
        has_more = len(rows) > limit
        page_rows = rows[:limit]
        items = [dict(r) for r in page_rows]
        next_cursor = int(page_rows[-1]["id"]) if has_more and page_rows else None
        return PageResult(items=items, next_cursor=next_cursor, limit=limit)

    def query_bundles(
        self,
        version_id: int | None = None,
        *,
        availability: str | None = None,
        status: str | None = None,
        name_glob: str | None = None,
        after_bundle_id: int = 0,
        limit: int = 100,
    ) -> PageResult:
        """Keyset-paginated bundle list for a version."""
        vid = version_id if version_id is not None else self.latest_version_id()
        if vid is None:
            return PageResult(items=[], next_cursor=None, limit=limit)
        limit = max(1, min(int(limit), 1000))
        clauses = ["vb.version_id = ?", "vb.bundle_id > ?"]
        params: list = [vid, int(after_bundle_id)]
        if availability:
            clauses.append("vb.availability = ?")
            params.append(availability)
        if status:
            clauses.append("b.status = ?")
            params.append(status)
        if name_glob:
            clauses.append("(vb.bundle_file GLOB ? OR vb.logical_name GLOB ?)")
            params.extend([name_glob, name_glob])
        sql = f"""
            SELECT vb.bundle_id, vb.bundle_file, vb.logical_name, vb.availability,
                   vb.listed_local, b.content_hash, b.size, b.crc, b.status, b.parser_revision
            FROM version_bundle vb
            JOIN bundle b ON b.id = vb.bundle_id
            WHERE {' AND '.join(clauses)}
            ORDER BY vb.bundle_id ASC
            LIMIT ?
        """
        params.append(limit + 1)
        rows = self.con.execute(sql, params).fetchall()
        has_more = len(rows) > limit
        page_rows = rows[:limit]
        items = [dict(r) for r in page_rows]
        next_cursor = int(page_rows[-1]["bundle_id"]) if has_more and page_rows else None
        return PageResult(items=items, next_cursor=next_cursor, limit=limit)

    def query_objects(
        self,
        *,
        bundle_id: int | None = None,
        class_id: int | None = None,
        class_name: str | None = None,
        container_glob: str | None = None,
        after_file_id: int = 0,
        after_path_id: int | None = None,
        limit: int = 100,
    ) -> PageResult:
        """Keyset-paginated L1 object browser.

        Emits ``path_id`` as a decimal string in each returned dict to preserve
        signed 64-bit Unity PathIDs across JSON/JS boundaries (02 §5).
        """
        limit = max(1, min(int(limit), 1000))
        cname_map = self.class_name_map()
        if class_name and class_id is None:
            row = self.con.execute(
                "SELECT class_id FROM type_dict WHERE name = ? AND class_id IS NOT NULL",
                (class_name,),
            ).fetchone()
            if row is None:
                return PageResult(items=[], next_cursor=None, limit=limit)
            class_id = int(row["class_id"])

        clauses = []
        params: list = []
        if bundle_id is not None:
            clauses.append("sf.bundle_id = ?")
            params.append(int(bundle_id))
        if class_id is not None:
            clauses.append("o.class_id = ?")
            params.append(int(class_id))
        if container_glob:
            clauses.append(
                "EXISTS (SELECT 1 FROM container_mapping cm "
                "WHERE cm.file_id = o.file_id AND cm.target_file_ref = 0 "
                "AND cm.target_path_id = o.path_id AND cm.container_path GLOB ?)"
            )
            params.append(container_glob)
        if after_path_id is not None:
            clauses.append("(o.file_id > ? OR (o.file_id = ? AND o.path_id > ?))")
            params.extend([int(after_file_id), int(after_file_id), int(after_path_id)])
        elif after_file_id > 0:
            clauses.append("o.file_id > ?")
            params.append(int(after_file_id))

        where = f"WHERE {' AND '.join(clauses)}" if clauses else ""
        sql = f"""
            SELECT o.file_id, sf.bundle_id, sf.internal_name AS cab,
                   o.path_id, o.class_id, o.byte_offset, o.byte_size,
                   (SELECT cm.container_path FROM container_mapping cm
                    WHERE cm.file_id = o.file_id AND cm.target_file_ref = 0
                      AND cm.target_path_id = o.path_id LIMIT 1) AS container_path
            FROM object o
            JOIN serialized_file sf ON sf.id = o.file_id
            {where}
            ORDER BY o.file_id ASC, o.path_id ASC
            LIMIT ?
        """
        params.append(limit + 1)
        rows = self.con.execute(sql, params).fetchall()
        has_more = len(rows) > limit
        page_rows = rows[:limit]
        items = []
        for r in page_rows:
            cid = int(r["class_id"])
            items.append({
                "file_id": int(r["file_id"]),
                "bundle_id": int(r["bundle_id"]),
                "cab": r["cab"],
                "path_id": str(r["path_id"]),  # decimal string per 02 §5
                "class_id": cid,
                "type_name": cname_map.get(cid, f"ClassID_{cid}"),
                "byte_offset": int(r["byte_offset"]),
                "byte_size": int(r["byte_size"]),
                "container_path": r["container_path"] or "",
            })
        next_cursor = None
        if has_more and page_rows:
            last = page_rows[-1]
            next_cursor = {"file_id": int(last["file_id"]), "path_id": str(last["path_id"])}
        return PageResult(items=items, next_cursor=next_cursor, limit=limit)

    def resolve_cab(self, cab: str) -> str | None:
        """Resolve a CAB / SerializedFile internal_name to a local on-disk bundle path."""
        row = self.con.execute(
            """
            SELECT lf.abs_path
            FROM serialized_file sf
            JOIN local_file lf ON lf.bundle_id = sf.bundle_id
            WHERE sf.internal_name = ?
            ORDER BY CASE lf.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
            LIMIT 1
            """,
            (cab,),
        ).fetchone()
        return row["abs_path"] if row else None

    def cabs_for_bundle_path(self, abs_path: str) -> list[str]:
        rows = self.con.execute(
            """
            SELECT DISTINCT sf.internal_name
            FROM local_file lf
            JOIN serialized_file sf ON sf.bundle_id = lf.bundle_id
            WHERE lf.abs_path = ?
            ORDER BY sf.internal_name
            """,
            (str(abs_path),),
        ).fetchall()
        return [r["internal_name"] for r in rows]

    def local_path_for_bundle(self, bundle_id: int) -> str | None:
        row = self.con.execute(
            """
            SELECT abs_path FROM local_file
            WHERE bundle_id = ?
            ORDER BY CASE source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
            LIMIT 1
            """,
            (bundle_id,),
        ).fetchone()
        return row["abs_path"] if row else None

    def pending_local_bundles(
        self,
        *,
        version_id: int | None = None,
        bundle_ids: Sequence[int] | None = None,
        include_failed: bool = False,
        limit: int | None = None,
    ) -> list[dict]:
        """Return local bundles needing L1 indexing (``pending`` / ``stale`` and optionally ``failed``)."""
        statuses = [BUNDLE_STATUS_PENDING, BUNDLE_STATUS_STALE]
        if include_failed:
            statuses.append(BUNDLE_STATUS_FAILED)
        qs = ",".join("?" * len(statuses))
        params: list = list(statuses)
        join_vb = ""
        clauses = [f"b.status IN ({qs})"]
        if version_id is not None:
            join_vb = "JOIN version_bundle vb ON vb.bundle_id = b.id AND vb.version_id = ?"
            params = [version_id] + params
        if bundle_ids:
            bqs = ",".join("?" * len(bundle_ids))
            clauses.append(f"b.id IN ({bqs})")
            params.extend(int(x) for x in bundle_ids)
        lim = f"LIMIT {int(limit)}" if limit is not None else ""
        sql = f"""
            SELECT b.id AS bundle_id, b.identity, b.bundle_name, b.size AS catalog_size,
                   lf.id AS local_file_id, lf.abs_path, lf.size AS file_size, lf.mtime_ns, lf.source
            FROM bundle b
            {join_vb}
            JOIN local_file lf ON lf.id = (
                SELECT lf2.id FROM local_file lf2
                WHERE lf2.bundle_id = b.id
                ORDER BY CASE lf2.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                LIMIT 1
            )
            WHERE {' AND '.join(clauses)}
            ORDER BY b.id ASC
            {lim}
        """
        return [dict(r) for r in self.con.execute(sql, params).fetchall()]

    def bundles_for_filter(
        self,
        *,
        types: Sequence[str] | None = None,
        path_glob: str | None = None,
    ) -> list[str]:
        """Resolve local bundle paths containing matching L1 types or container globs."""
        clauses = []
        params: list = []
        if types:
            cids = []
            for t in types:
                row = self.con.execute(
                    "SELECT class_id FROM type_dict WHERE name = ? AND class_id IS NOT NULL",
                    (t,),
                ).fetchone()
                if row is not None:
                    cids.append(int(row["class_id"]))
                elif t in STANDARD_UNITY_CLASS_IDS:
                    cids.append(STANDARD_UNITY_CLASS_IDS[t])
            if not cids:
                return []
            qs = ",".join("?" * len(cids))
            clauses.append(f"o.class_id IN ({qs})")
            params.extend(cids)
        if path_glob:
            clauses.append(
                "EXISTS (SELECT 1 FROM container_mapping cm "
                "WHERE cm.file_id = o.file_id AND cm.target_file_ref = 0 "
                "AND cm.target_path_id = o.path_id AND cm.container_path GLOB ?)"
            )
            params.append(path_glob)
        where = f"WHERE {' AND '.join(clauses)}" if clauses else ""
        sql = f"""
            SELECT DISTINCT lf.abs_path
            FROM object o
            JOIN serialized_file sf ON sf.id = o.file_id
            JOIN local_file lf ON lf.id = (
                SELECT lf2.id FROM local_file lf2
                WHERE lf2.bundle_id = sf.bundle_id
                ORDER BY CASE lf2.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                LIMIT 1
            )
            {where}
            ORDER BY lf.abs_path
        """
        return [r["abs_path"] for r in self.con.execute(sql, params).fetchall()]

    def bundles_for_rules_l1(self, rules) -> tuple[set[str], list[str]]:
        """Match preset ``(include_glob, exclude_globs)`` rules against ``container_mapping``."""
        targets: set[str] = set()
        bundles: set[str] = set()
        sql = """
            SELECT DISTINCT cm.container_path, lf.abs_path
            FROM container_mapping cm
            JOIN serialized_file sf ON sf.id = cm.file_id
            JOIN local_file lf ON lf.id = (
                SELECT lf2.id FROM local_file lf2
                WHERE lf2.bundle_id = sf.bundle_id
                ORDER BY CASE lf2.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                LIMIT 1
            )
        """
        for cpath, abs_path in self.con.execute(sql):
            if not cpath:
                continue
            low = cpath.replace("\\", "/").lower()
            if any(
                fnmatch.fnmatch(low, inc.lower())
                and not any(fnmatch.fnmatch(low, ex.lower()) for ex in exc)
                for inc, exc in rules
            ):
                targets.add(cpath)
                bundles.add(abs_path)
        return targets, sorted(bundles)

    def bundles_for_addresses(
        self,
        *,
        version_id: int | None = None,
        keys: Sequence[str] | None = None,
        glob: str | None = None,
    ) -> list[str]:
        """Resolve addressable keys/glob to local on-disk paths (owner + flattened dep closure)."""
        vid = version_id if version_id is not None else self.latest_version_id()
        if vid is None:
            return []
        owner_ids: set[int] = set()
        if keys:
            qs = ",".join("?" * len(keys))
            rows = self.con.execute(
                f"SELECT DISTINCT owner_bundle_id FROM asset_address WHERE version_id = ? AND key IN ({qs}) AND owner_bundle_id IS NOT NULL",
                [vid, *keys],
            ).fetchall()
            owner_ids.update(int(r["owner_bundle_id"]) for r in rows)
        if glob:
            rows = self.con.execute(
                "SELECT DISTINCT owner_bundle_id FROM asset_address WHERE version_id = ? AND key GLOB ? AND owner_bundle_id IS NOT NULL",
                (vid, glob),
            ).fetchall()
            owner_ids.update(int(r["owner_bundle_id"]) for r in rows)
        if not owner_ids:
            return []
        want_ids = set(owner_ids)
        qs = ",".join("?" * len(owner_ids))
        dep_rows = self.con.execute(
            f"SELECT DISTINCT dep_bundle_id FROM dependency WHERE version_id = ? AND owner_bundle_id IN ({qs})",
            [vid, *sorted(owner_ids)],
        ).fetchall()
        want_ids.update(int(r["dep_bundle_id"]) for r in dep_rows)
        wqs = ",".join("?" * len(want_ids))
        path_rows = self.con.execute(
            f"""
            SELECT DISTINCT (
                SELECT lf.abs_path FROM local_file lf
                WHERE lf.bundle_id = b.id
                ORDER BY CASE lf.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                LIMIT 1
            ) AS abs_path
            FROM bundle b
            WHERE b.id IN ({wqs})
            """,
            sorted(want_ids),
        ).fetchall()
        return sorted(r["abs_path"] for r in path_rows if r["abs_path"] and pathlib.Path(r["abs_path"]).exists())

    def query_media(
        self,
        *,
        magic: str | None = None,
        bank_glob: str | None = None,
        after_id: int = 0,
        limit: int = 100,
    ) -> PageResult:
        """Keyset-paginated ``media_file`` browser."""
        limit = max(1, min(int(limit), 1000))
        clauses = ["id > ?"]
        params: list = [int(after_id)]
        if magic:
            clauses.append("magic = ?")
            params.append(magic)
        if bank_glob:
            clauses.append("(bank_name GLOB ? OR catalog_address GLOB ?)")
            params.extend([bank_glob, bank_glob])
        sql = f"""
            SELECT id, source, relative_path, abs_path, magic, size,
                   bank_name, cue_names_json, linked_awb_path, catalog_address
            FROM media_file
            WHERE {' AND '.join(clauses)}
            ORDER BY id ASC
            LIMIT ?
        """
        params.append(limit + 1)
        rows = self.con.execute(sql, params).fetchall()
        has_more = len(rows) > limit
        page_rows = rows[:limit]
        items = []
        for r in page_rows:
            d = dict(r)
            d["cue_names"] = json.loads(d.pop("cue_names_json")) if d.get("cue_names_json") else []
            items.append(d)
        next_cursor = int(page_rows[-1]["id"]) if has_more and page_rows else None
        return PageResult(items=items, next_cursor=next_cursor, limit=limit)

    def dep_closure_for_bundle_file(
        self,
        bundle_file: str,
        *,
        version_id: int | None = None,
    ) -> list[dict]:
        """Return dependency closure bundles (with availability and local path) for ``bundle_file``."""
        vid = version_id if version_id is not None else self.latest_version_id()
        if vid is None:
            return []
        rows = self.con.execute(
            """
            SELECT vb_dep.bundle_id, vb_dep.bundle_file, vb_dep.logical_name, vb_dep.availability,
                   (SELECT lf.abs_path FROM local_file lf
                    WHERE lf.bundle_id = vb_dep.bundle_id
                    ORDER BY CASE lf.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                    LIMIT 1) AS abs_path
            FROM version_bundle vb_own
            JOIN dependency d
                ON d.version_id = vb_own.version_id AND d.owner_bundle_id = vb_own.bundle_id
            JOIN version_bundle vb_dep
                ON vb_dep.version_id = d.version_id AND vb_dep.bundle_id = d.dep_bundle_id
            WHERE vb_own.version_id = ? AND vb_own.bundle_file = ?
            ORDER BY vb_dep.bundle_file
            """,
            (vid, bundle_file),
        ).fetchall()
        return [dict(r) for r in rows]

    def check_closure_availability(
        self,
        bundle_file: str,
        *,
        version_id: int | None = None,
    ) -> dict:
        """Check whether ``bundle_file`` and its full dependency closure are locally readable."""
        vid = version_id if version_id is not None else self.latest_version_id()
        if vid is None:
            return {"available": False, "missing": [], "paths": []}
        own = self.con.execute(
            """
            SELECT vb.bundle_id, vb.bundle_file, vb.availability,
                   (SELECT lf.abs_path FROM local_file lf
                    WHERE lf.bundle_id = vb.bundle_id
                    ORDER BY CASE lf.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                    LIMIT 1) AS abs_path
            FROM version_bundle vb
            WHERE vb.version_id = ? AND vb.bundle_file = ?
            LIMIT 1
            """,
            (vid, bundle_file),
        ).fetchone()
        if own is None:
            return {"available": False, "missing": [{"bundle_file": bundle_file, "availability": AVAILABILITY_MISSING}], "paths": []}
        deps = self.dep_closure_for_bundle_file(bundle_file, version_id=vid)
        all_items = [dict(own)] + deps
        missing = [
            {"bundle_file": x["bundle_file"], "availability": x["availability"]}
            for x in all_items
            if x["availability"] in (AVAILABILITY_REMOTE_ONLY, AVAILABILITY_LOAD_FAILED, AVAILABILITY_MISSING)
            or not x.get("abs_path")
        ]
        paths = [x["abs_path"] for x in all_items if x.get("abs_path")]
        return {"available": len(missing) == 0, "missing": missing, "paths": paths}

    # ------------------------------------------------------------------
    # Maintenance: reference-checked GC & space diagnostics
    # ------------------------------------------------------------------

    def gc_unreachable_bundles(self) -> int:
        """Delete ``bundle`` rows not referenced by any ``version_bundle`` or ``local_file``."""
        with self.con:
            cur = self.con.execute(
                """
                DELETE FROM bundle
                WHERE id NOT IN (SELECT DISTINCT bundle_id FROM version_bundle)
                  AND id NOT IN (SELECT DISTINCT bundle_id FROM local_file)
                """
            )
            return cur.rowcount

    def space_stats(self) -> dict:
        page_size = int(self.con.execute("PRAGMA page_size").fetchone()[0])
        page_count = int(self.con.execute("PRAGMA page_count").fetchone()[0])
        freelist_count = int(self.con.execute("PRAGMA freelist_count").fetchone()[0])
        return {
            "page_size": page_size,
            "page_count": page_count,
            "freelist_count": freelist_count,
            "total_bytes": page_size * page_count,
            "free_bytes": page_size * freelist_count,
        }
