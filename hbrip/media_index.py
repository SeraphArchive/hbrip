"""CRIWARE ``Sound/`` directory media indexer (02 §3.1, §5, §10 step 6).

Indexes ``StreamingAssets/Sound/`` and ``persistentDataPath/Sound/`` into the
``media_file`` table of :class:`hbrip.index_db.AssetIndexDB`:
* Identifies format by 4-byte magic (``@UTF`` / ``AFS2`` / ``CRID``).
* Parses ACB ``@UTF`` tables for bank name, cue names (``CueNameTable``), and
  ``StreamAwbHash`` -> pairs ACB banks with AWB files by content MD5 (caching
  AWB MD5s by ``(size, mtime_ns)`` so unchanged banks are never re-hashed!).
* Cross-references catalog addresses via ``MD5(address).upper()`` to recover
  the logical address (e.g. ``Sound/SV0055.acb`` or
  ``Assets/Contents/Movie/...usm.bytes``) for every Sound/Movie file.
"""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
from typing import Iterable

from .index_db import AssetIndexDB, stable_installation_id
from .local_assets import sound_file_hash_name
from .utf import UTF

KNOWN_MAGICS = {
    b"@UTF": "@UTF",
    b"AFS2": "AFS2",
    b"CRID": "CRID",
}


def _read_magic4(path: pathlib.Path) -> str | None:
    try:
        with open(path, "rb") as fh:
            head = fh.read(4)
        return KNOWN_MAGICS.get(head)
    except OSError:
        return None


def _file_md5(path: pathlib.Path) -> str:
    h = hashlib.md5()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_acb_metadata(acb_bytes: bytes) -> tuple[str | None, list[str], str | None]:
    """Extract ``(bank_name, cue_names, stream_awb_md5_hex)`` from an ACB ``@UTF`` file."""
    try:
        root = UTF(acb_bytes)
    except Exception:  # noqa: BLE001
        return None, [], None

    bank_name: str | None = None
    stream_md5: str | None = None
    cue_names: list[str] = []

    try:
        name_val = root.get_cell(0, "Name")
        if isinstance(name_val, str) and name_val:
            bank_name = name_val
    except Exception:  # noqa: BLE001
        pass

    try:
        blob = root.get_cell(0, "StreamAwbHash")
        if isinstance(blob, (bytes, bytearray)):
            if len(blob) >= 4 and blob[:4] == b"@UTF":
                saw = UTF(bytes(blob))
                try:
                    sname = saw.get_cell(0, "Name")
                    if isinstance(sname, str) and sname:
                        bank_name = sname
                except Exception:  # noqa: BLE001
                    pass
                shash = saw.get_cell(0, "Hash")
                if isinstance(shash, (bytes, bytearray)) and len(shash) == 16:
                    stream_md5 = bytes(shash).hex()
            elif len(blob) == 16:
                stream_md5 = bytes(blob).hex()
    except Exception:  # noqa: BLE001
        pass

    try:
        cn_blob = root.get_cell(0, "CueNameTable")
        if isinstance(cn_blob, (bytes, bytearray)) and len(cn_blob) >= 4:
            cnt = UTF(bytes(cn_blob))
            for i in range(cnt.row_count):
                cn = cnt.get_cell(i, "CueName")
                if isinstance(cn, str) and cn:
                    cue_names.append(cn)
    except Exception:  # noqa: BLE001
        pass

    return bank_name, cue_names, stream_md5


def _catalog_sound_address_map(db: AssetIndexDB, version_id: int | None) -> dict[str, str]:
    """Build ``MD5(key).upper() -> key`` for catalog addresses matching Sound/Movie files."""
    vid = version_id if version_id is not None else db.latest_version_id()
    if vid is None:
        return {}
    out: dict[str, str] = {}
    rows = db.con.execute(
        """
        SELECT DISTINCT key FROM asset_address
        WHERE version_id = ?
          AND (key LIKE 'Sound/%' OR key LIKE 'Assets/Contents/Movie/%')
        """,
        (vid,),
    ).fetchall()
    for r in rows:
        k = r["key"]
        out[sound_file_hash_name(k)] = k
    return out


def index_sound_directories(
    db: AssetIndexDB,
    sound_dirs: Iterable[tuple[str, str | pathlib.Path]],
    *,
    installation_id: str | None = None,
    version_id: int | None = None,
    hash_awbs: bool = True,
) -> dict:
    """Scan ``(source_label, directory)`` pairs into ``media_file`` incrementally.

    Skips re-parsing/re-hashing files whose ``(size, mtime_ns)`` match the
    existing DB row, then links ACB entries to their matching AWB paths via
    ``StreamAwbHash`` -> ``content_md5``.
    """
    dirs = [(src, pathlib.Path(d)) for src, d in sound_dirs if d and pathlib.Path(d).is_dir()]
    if not dirs:
        return {"scanned": 0, "reused": 0, "paired": 0, "pruned": 0, "total": 0}
    inst_id = installation_id or stable_installation_id(dirs[0][1])

    existing: dict[tuple[str, str], dict] = {
        (r["source"], r["relative_path"]): dict(r)
        for r in db.con.execute(
            "SELECT * FROM media_file WHERE installation_id = ?",
            (inst_id,),
        ).fetchall()
    }
    addr_by_hash = _catalog_sound_address_map(db, version_id)

    scanned_sources = {src for src, _ in dirs}
    seen_by_source: dict[str, set[str]] = {src: set() for src in scanned_sources}

    scanned = 0
    reused = 0
    rows_to_upsert: list[dict] = []
    awb_by_md5: dict[str, str] = {}
    acb_stream_md5: dict[tuple[str, str], str] = {}

    # Keep AWB MD5s from other (non-scanned) sources of this installation available for cross-root pairing.
    for (src, _rel), prev in existing.items():
        if src not in scanned_sources and prev.get("magic") == "AFS2" and prev.get("content_md5"):
            if prev.get("abs_path") and pathlib.Path(prev["abs_path"]).is_file():
                awb_by_md5[prev["content_md5"]] = prev["abs_path"]

    for source_label, root in dirs:
        try:
            with os.scandir(root) as it:
                entries = [e for e in it if e.is_file(follow_symlinks=False)]
        except OSError:
            continue
        for entry in entries:
            rel = entry.name
            abs_path = pathlib.Path(entry.path)
            try:
                st = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            fsize, mtime_ns = st.st_size, st.st_mtime_ns
            prev = existing.get((source_label, rel))
            cat_addr = addr_by_hash.get(rel.upper())

            if prev is not None and int(prev["size"]) == fsize and int(prev["mtime_ns"]) == mtime_ns:
                reused += 1
                seen_by_source[source_label].add(rel)
                row = dict(prev)
                row["abs_path"] = str(abs_path)
                row.setdefault("stream_awb_md5", None)
                if cat_addr and not row.get("catalog_address"):
                    row["catalog_address"] = cat_addr
                if row["magic"] == "AFS2" and row.get("content_md5"):
                    awb_by_md5[row["content_md5"]] = row["abs_path"]
                elif row["magic"] == "@UTF":
                    if not row.get("stream_awb_md5"):
                        # Backfill stream_awb_md5 for legacy v1-migrated unchanged ACB rows
                        try:
                            bname, cnames, smd5 = parse_acb_metadata(abs_path.read_bytes())
                            if smd5:
                                row["stream_awb_md5"] = smd5
                            if bname and not row.get("bank_name"):
                                row["bank_name"] = bname
                            if cnames and not row.get("cue_names_json"):
                                row["cue_names_json"] = json.dumps(cnames, ensure_ascii=False)
                        except OSError:
                            pass
                    if row.get("stream_awb_md5"):
                        acb_stream_md5[(source_label, rel)] = row["stream_awb_md5"]
                    # Clear stale linked_awb_path if the previously linked AWB vanished
                    if row.get("linked_awb_path") and not pathlib.Path(row["linked_awb_path"]).is_file():
                        row["linked_awb_path"] = None
                rows_to_upsert.append(row)
                continue

            magic = _read_magic4(abs_path)
            if magic is None:
                continue  # skip .gitkeep or unknown non-CRI files

            seen_by_source[source_label].add(rel)
            bank_name: str | None = None
            cue_names: list[str] = []
            content_md5: str | None = None
            stream_md5: str | None = None

            if magic == "@UTF":
                try:
                    bank_name, cue_names, stream_md5 = parse_acb_metadata(abs_path.read_bytes())
                    if stream_md5:
                        acb_stream_md5[(source_label, rel)] = stream_md5
                except OSError:
                    pass
            elif magic == "AFS2" and hash_awbs:
                try:
                    content_md5 = _file_md5(abs_path)
                    awb_by_md5[content_md5] = str(abs_path)
                except OSError:
                    pass

            scanned += 1
            rows_to_upsert.append({
                "installation_id": inst_id,
                "source": source_label,
                "relative_path": rel,
                "abs_path": str(abs_path),
                "magic": magic,
                "size": fsize,
                "mtime_ns": mtime_ns,
                "bank_name": bank_name,
                "cue_names_json": json.dumps(cue_names, ensure_ascii=False) if cue_names else None,
                "linked_awb_path": None,
                "catalog_address": cat_addr,
                "content_md5": content_md5,
                "stream_awb_md5": stream_md5,
            })

    paired = 0
    for row in rows_to_upsert:
        key = (row["source"], row["relative_path"])
        s_md5 = acb_stream_md5.get(key)
        if s_md5 and s_md5 in awb_by_md5:
            row["linked_awb_path"] = awb_by_md5[s_md5]
        elif s_md5 and row.get("linked_awb_path") and not pathlib.Path(row["linked_awb_path"]).is_file():
            row["linked_awb_path"] = None
        if row.get("linked_awb_path"):
            paired += 1

    to_prune: list[tuple[str, str, str]] = [
        (inst_id, src, rel)
        for (src, rel) in existing
        if src in seen_by_source and rel not in seen_by_source[src]
    ]

    with db.con:
        if rows_to_upsert:
            db.con.executemany(
                """
                INSERT INTO media_file(
                    installation_id, source, relative_path, abs_path, magic,
                    size, mtime_ns, bank_name, cue_names_json, linked_awb_path,
                    catalog_address, content_md5, stream_awb_md5
                ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)
                ON CONFLICT(installation_id, source, relative_path) DO UPDATE SET
                    abs_path = excluded.abs_path,
                    magic = excluded.magic,
                    size = excluded.size,
                    mtime_ns = excluded.mtime_ns,
                    bank_name = COALESCE(excluded.bank_name, media_file.bank_name),
                    cue_names_json = COALESCE(excluded.cue_names_json, media_file.cue_names_json),
                    linked_awb_path = excluded.linked_awb_path,
                    catalog_address = COALESCE(excluded.catalog_address, media_file.catalog_address),
                    content_md5 = COALESCE(excluded.content_md5, media_file.content_md5),
                    stream_awb_md5 = COALESCE(excluded.stream_awb_md5, media_file.stream_awb_md5)
                """,
                [
                    (
                        r["installation_id"],
                        r["source"],
                        r["relative_path"],
                        r["abs_path"],
                        r["magic"],
                        r["size"],
                        r["mtime_ns"],
                        r["bank_name"],
                        r["cue_names_json"],
                        r["linked_awb_path"],
                        r["catalog_address"],
                        r["content_md5"],
                        r.get("stream_awb_md5"),
                    )
                    for r in rows_to_upsert
                ],
            )
        if to_prune:
            db.con.executemany(
                "DELETE FROM media_file WHERE installation_id = ? AND source = ? AND relative_path = ?",
                to_prune,
            )

    return {
        "scanned": scanned,
        "reused": reused,
        "paired": paired,
        "pruned": len(to_prune),
        "total": len(rows_to_upsert),
    }
