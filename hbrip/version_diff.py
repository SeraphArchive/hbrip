"""Historical version snapshots and L0/L1 version comparison (02 §8).

* Restores saved ``catalog_snapshot`` bytes on demand even after the game's
  ``DeleteRemoteCatalogCacheFolder`` clears disk caches.
* Compares two recorded ``version`` snapshots at L0 (addresses, bundles,
  dependency edges) and, when L1 metadata exists for both versions of a changed
  bundle, compares container paths and class distributions while explicitly
  marking un-keyed objects as ``unknown`` rather than guessing matches by
  unstable PathIDs.
"""
from __future__ import annotations

import zlib
from collections import Counter

from .index_db import AssetIndexDB


def load_catalog_snapshot(db: AssetIndexDB, version_id: int) -> bytes | None:
    """Return raw ``catalog.bin`` bytes stored for ``version_id``, or None."""
    row = db.con.execute(
        "SELECT compression, raw_blob FROM catalog_snapshot WHERE version_id = ?",
        (version_id,),
    ).fetchone()
    if row is None:
        return None
    blob = bytes(row["raw_blob"])
    comp = row["compression"]
    if comp == "zlib":
        return zlib.decompress(blob)
    if comp == "none":
        return blob
    raise ValueError(f"unsupported catalog snapshot compression {comp!r}")


def diff_versions(
    db: AssetIndexDB,
    from_version_id: int,
    to_version_id: int,
    *,
    include_l1: bool = True,
    max_items: int = 5000,
) -> dict:
    """Compute a structured L0 (+ optional L1) diff between two indexed versions."""
    v_from = db.get_version(from_version_id)
    v_to = db.get_version(to_version_id)
    if v_from is None:
        raise ValueError(f"version {from_version_id} not found")
    if v_to is None:
        raise ValueError(f"version {to_version_id} not found")

    def _load_bundles(vid: int) -> dict[str, dict]:
        rows = db.con.execute(
            """
            SELECT vb.bundle_id, vb.logical_name, vb.bundle_file, vb.availability,
                   b.identity, b.content_hash, b.size, b.crc, b.status
            FROM version_bundle vb
            JOIN bundle b ON b.id = vb.bundle_id
            WHERE vb.version_id = ?
            """,
            (vid,),
        ).fetchall()
        # Match across versions by logical_name (ABRO bundle_name stays stable across hash updates!)
        out: dict[str, dict] = {}
        for r in rows:
            d = dict(r)
            d["identity_hex"] = bytes(d["identity"]).hex()
            out[d["logical_name"]] = d
        return out

    b_from = _load_bundles(from_version_id)
    b_to = _load_bundles(to_version_id)
    keys_from = set(b_from)
    keys_to = set(b_to)

    added_bundles = sorted(keys_to - keys_from)
    removed_bundles = sorted(keys_from - keys_to)
    changed_bundles: list[dict] = []
    unchanged_bundle_count = 0

    for lname in sorted(keys_from & keys_to):
        bf, bt = b_from[lname], b_to[lname]
        if bf["identity_hex"] != bt["identity_hex"]:
            entry: dict = {
                "logical_name": lname,
                "from_bundle_file": bf["bundle_file"],
                "to_bundle_file": bt["bundle_file"],
                "from_hash": bf["content_hash"],
                "to_hash": bt["content_hash"],
                "from_size": bf["size"],
                "to_size": bt["size"],
                "from_availability": bf["availability"],
                "to_availability": bt["availability"],
            }
            if include_l1:
                entry["l1_diff"] = _diff_bundle_l1(db, int(bf["bundle_id"]), int(bt["bundle_id"]), bf["status"], bt["status"])
            changed_bundles.append(entry)
        else:
            unchanged_bundle_count += 1

    # Address diff (key -> set of (internal_id, type_name, logical_name))
    def _load_addresses(vid: int) -> dict[str, list[tuple]]:
        rows = db.con.execute(
            """
            SELECT aa.key, aa.internal_id, td.name AS type_name, vb.logical_name
            FROM asset_address aa
            LEFT JOIN type_dict td ON td.id = aa.type_id
            LEFT JOIN version_bundle vb
                ON vb.version_id = aa.version_id AND vb.bundle_id = aa.owner_bundle_id
            WHERE aa.version_id = ?
            ORDER BY aa.key, aa.location_ordinal
            """,
            (vid,),
        ).fetchall()
        out: dict[str, list[tuple]] = {}
        for r in rows:
            out.setdefault(r["key"], []).append((r["internal_id"], r["type_name"], r["logical_name"]))
        return out

    a_from = _load_addresses(from_version_id)
    a_to = _load_addresses(to_version_id)
    ak_from = set(a_from)
    ak_to = set(a_to)

    added_addrs = sorted(ak_to - ak_from)
    removed_addrs = sorted(ak_from - ak_to)
    changed_addrs: list[dict] = []
    for k in sorted(ak_from & ak_to):
        if a_from[k] != a_to[k]:
            changed_addrs.append({
                "key": k,
                "from": a_from[k],
                "to": a_to[k],
            })
        else:
            # Also mark address as container-changed if its owner bundle's content changed
            owners = {t[2] for t in a_to[k] if t[2]}
            if any(o in b_from and o in b_to and b_from[o]["identity_hex"] != b_to[o]["identity_hex"] for o in owners):
                changed_addrs.append({
                    "key": k,
                    "reason": "owner_bundle_changed",
                    "owners": sorted(owners),
                })

    # Dependency edge diff by logical_name
    def _load_deps(vid: int) -> set[tuple[str, str]]:
        rows = db.con.execute(
            """
            SELECT vo.logical_name AS owner, vd.logical_name AS dep
            FROM dependency d
            JOIN version_bundle vo ON vo.version_id = d.version_id AND vo.bundle_id = d.owner_bundle_id
            JOIN version_bundle vd ON vd.version_id = d.version_id AND vd.bundle_id = d.dep_bundle_id
            WHERE d.version_id = ?
            """,
            (vid,),
        ).fetchall()
        return {(r["owner"], r["dep"]) for r in rows}

    d_from = _load_deps(from_version_id)
    d_to = _load_deps(to_version_id)

    return {
        "from_version": v_from,
        "to_version": v_to,
        "summary": {
            "bundles_added": len(added_bundles),
            "bundles_removed": len(removed_bundles),
            "bundles_changed": len(changed_bundles),
            "bundles_unchanged": unchanged_bundle_count,
            "addresses_added": len(added_addrs),
            "addresses_removed": len(removed_addrs),
            "addresses_changed": len(changed_addrs),
            "dependencies_added": len(d_to - d_from),
            "dependencies_removed": len(d_from - d_to),
        },
        "bundles": {
            "added": added_bundles[:max_items],
            "removed": removed_bundles[:max_items],
            "changed": changed_bundles[:max_items],
        },
        "addresses": {
            "added": added_addrs[:max_items],
            "removed": removed_addrs[:max_items],
            "changed": changed_addrs[:max_items],
        },
        "dependencies": {
            "added": sorted(d_to - d_from)[:max_items],
            "removed": sorted(d_from - d_to)[:max_items],
        },
    }


def _diff_bundle_l1(
    db: AssetIndexDB,
    from_bid: int,
    to_bid: int,
    from_status: str,
    to_status: str,
) -> dict:
    """Compare L1 metadata for two versions of a changed bundle when both are indexed."""
    if from_status != "indexed" or to_status != "indexed":
        return {
            "status": "unavailable",
            "reason": f"from={from_status}, to={to_status}",
        }

    def _containers(bid: int) -> dict[str, set[int]]:
        rows = db.con.execute(
            """
            SELECT cm.container_path, o.class_id
            FROM container_mapping cm
            JOIN serialized_file sf ON sf.id = cm.file_id
            LEFT JOIN object o ON o.file_id = cm.file_id
                AND cm.target_file_ref = 0 AND o.path_id = cm.target_path_id
            WHERE sf.bundle_id = ?
            """,
            (bid,),
        ).fetchall()
        out: dict[str, set[int]] = {}
        for r in rows:
            out.setdefault(r["container_path"], set()).add(int(r["class_id"]) if r["class_id"] is not None else -1)
        return out

    def _class_counts(bid: int) -> Counter:
        rows = db.con.execute(
            """
            SELECT o.class_id, COUNT(*) AS cnt
            FROM object o JOIN serialized_file sf ON sf.id = o.file_id
            WHERE sf.bundle_id = ?
            GROUP BY o.class_id
            """,
            (bid,),
        ).fetchall()
        return Counter({int(r["class_id"]): int(r["cnt"]) for r in rows})

    c_from = _containers(from_bid)
    c_to = _containers(to_bid)
    cc_from = _class_counts(from_bid)
    cc_to = _class_counts(to_bid)
    cname = db.class_name_map()

    all_cids = sorted(set(cc_from) | set(cc_to))
    class_deltas = {}
    for cid in all_cids:
        delta = cc_to[cid] - cc_from[cid]
        if delta != 0:
            class_deltas[cname.get(cid, f"ClassID_{cid}")] = {
                "from": cc_from[cid],
                "to": cc_to[cid],
                "delta": delta,
            }

    def _mapped_object_count(bid: int) -> int:
        row = db.con.execute(
            """
            SELECT COUNT(*) FROM (
                SELECT DISTINCT cm.file_id, cm.target_path_id
                FROM container_mapping cm
                JOIN serialized_file sf ON sf.id = cm.file_id
                JOIN object o
                    ON o.file_id = cm.file_id AND o.path_id = cm.target_path_id
                WHERE sf.bundle_id = ? AND cm.target_file_ref = 0
            )
            """,
            (bid,),
        ).fetchone()
        return int(row[0]) if row else 0

    total_from = sum(cc_from.values())
    total_to = sum(cc_to.values())
    unmatched_from = max(0, total_from - _mapped_object_count(from_bid))
    unmatched_to = max(0, total_to - _mapped_object_count(to_bid))

    return {
        "status": "compared",
        "containers_added": sorted(set(c_to) - set(c_from)),
        "containers_removed": sorted(set(c_from) - set(c_to)),
        "containers_kept": len(set(c_from) & set(c_to)),
        "class_count_deltas": class_deltas,
        "unkeyed_objects_match_status": "unknown",
        "unkeyed_object_counts": {"from": unmatched_from, "to": unmatched_to},
    }
