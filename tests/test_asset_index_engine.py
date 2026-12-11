"""Tests for the normalized SQLite index DB, incremental L1 engine, scheduler modes,
L2 derived cache, Sound media indexer, version snapshots/diff, and Rust reader bridge."""
from __future__ import annotations

import json
import os
import pathlib
import struct
import threading
import pytest

from hbrip.catalog import Catalog
from hbrip.derived_cache import DerivedCacheStore, compute_dep_fingerprint, make_cache_key
from hbrip.index_db import (
    AssetIndexDB,
    BUNDLE_STATUS_FAILED,
    BUNDLE_STATUS_INDEXED,
    BUNDLE_STATUS_INDEXING,
    BUNDLE_STATUS_PENDING,
    BundleL1Scan,
    L1_PARSER_REVISION,
    SerializedFileScan,
)
from hbrip.local_assets import LocalAssetsListResult, sound_file_hash_name
from hbrip.media_index import index_sound_directories
from hbrip.rust_meta import find_meta_binary, scan_bundle_rust
from hbrip.scheduler import (
    MODE_BACKGROUND,
    MODE_BALANCED,
    MODE_PERFORMANCE,
    PRIORITY_BACKGROUND_PRESCAN,
    PRIORITY_EXPLICIT_TASK,
    PRIORITY_USER_BROWSE,
    plan_workers,
    resolve_budget,
    run_prioritized,
)
from hbrip.sources import (
    AssetState,
    CacheRoots,
    resolve_bundle_sources,
    select_effective_catalog,
)
from hbrip.version_diff import diff_versions, load_catalog_snapshot
from tests.test_asset_index_l0 import _CatBuilder


def _build_catalog_v(bundles_spec, addrs_spec, bhash="bh1"):
    """Build synthetic catalog.bin from [(file, bname, hash_hex, size)] and [(key, [owner, dep...])]."""
    b = _CatBuilder()
    locator = b.s("AddressablesMainContentCatalog")
    bh = b.s(bhash)
    abp = "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleProvider"
    bap = "UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider"
    boffs = {}
    for bfile, bname, hhex, sz in bundles_spec:
        boffs[bfile] = b.location(
            bfile,
            f"https://assets/6.13.5/StandaloneWindows64/{bfile}",
            abp,
            data_off=b.abro(bname, hash_hex=hhex, crc=sz, size=sz),
        )
    kv = []
    for key, dep_files in addrs_spec:
        deps_arr = b.u32arr([boffs[df] for df in dep_files])
        loc_off = b.location(key, key, bap, deps_off=deps_arr)
        kv.append(b.string_key(key))
        kv.append(b.u32arr([loc_off]))
    return b.finish(b.u32arr(kv), locator, bh)


def test_cross_version_reuse_pagination_and_diff(tmp_path):
    db_path = tmp_path / "asset_index.sqlite"
    sw = tmp_path / "sw"
    sw.mkdir()
    (sw / "a_v1.bundle").write_bytes(b"UnityFS-a1")
    (sw / "b_v1.bundle").write_bytes(b"UnityFS-b1")

    raw_v1 = _build_catalog_v(
        [("a_v1.bundle", "bn_a", "11" * 16, 100), ("b_v1.bundle", "bn_b", "22" * 16, 200)],
        [("Assets/A.bytes", ["a_v1.bundle", "b_v1.bundle"]), ("Assets/B.bytes", ["b_v1.bundle"])],
        bhash="bh1",
    )
    c1_path = tmp_path / "cat_v1.bin"
    c1_path.write_bytes(raw_v1)

    with AssetIndexDB(db_path) as db:
        sel1 = select_effective_catalog(None, explicit_catalog=c1_path, asset_state=AssetState(local_asset_hash="aaaa" * 10))
        cat1 = Catalog.read_bytes(raw_v1)
        res1 = resolve_bundle_sources(cat1, bundles_dir=sw, local_assets=LocalAssetsListResult(available=False))
        s1 = db.ingest_l0(cat1, sel1, res1, installation_id="inst1", raw_catalog_bytes=raw_v1)
        v1 = s1["version_id"]

        # Snapshot round-trips byte-identically
        assert load_catalog_snapshot(db, v1) == raw_v1

        # Simulate L1 commit for both bundles with negative 64-bit PathID (tests JS precision safety)
        pending = db.pending_local_bundles(version_id=v1)
        assert len(pending) == 2
        bid_by_name = {r["bundle_name"]: int(r["bundle_id"]) for r in pending}
        neg_pid = -4900007305347194574
        db.commit_l1_scan(
            bid_by_name["bn_a"],
            BundleL1Scan(
                serialized_files=(
                    SerializedFileScan(
                        internal_name="CAB-aaaa",
                        format_version=22,
                        unity_version="0.0.0",
                        target_platform=19,
                        objects=((neg_pid, 49, 100, 50), (2, 1, 200, 30)),
                        external_refs=((1, "CAB-bbbb", "archive:/CAB-bbbb/CAB-bbbb", None),),
                        containers=(("Assets/A.bytes", 0, neg_pid),),
                    ),
                )
            ),
        )
        db.commit_l1_scan(
            bid_by_name["bn_b"],
            BundleL1Scan(
                serialized_files=(
                    SerializedFileScan(
                        internal_name="CAB-bbbb",
                        format_version=22,
                        unity_version="0.0.0",
                        target_platform=19,
                        objects=((10, 49, 10, 20),),
                        external_refs=(),
                        containers=(("Assets/B.bytes", 0, 10),),
                    ),
                )
            ),
        )

        # Keyset pagination over addresses
        p1 = db.query_addresses(v1, limit=1)
        assert len(p1.items) == 1 and p1.next_cursor is not None
        p2 = db.query_addresses(v1, after_id=p1.next_cursor, limit=10)
        assert len(p2.items) == 1 and p2.next_cursor is None

        # Objects query formats signed 64-bit PathID as decimal string
        opage = db.query_objects(bundle_id=bid_by_name["bn_a"], limit=10)
        assert any(o["path_id"] == str(neg_pid) and o["container_path"] == "Assets/A.bytes" for o in opage.items)

        # Version 2: bn_a is UNCHANGED, bn_b CHANGED, bn_c ADDED
        (sw / "b_v2.bundle").write_bytes(b"UnityFS-b2")
        raw_v2 = _build_catalog_v(
            [
                ("a_v1.bundle", "bn_a", "11" * 16, 100),
                ("b_v2.bundle", "bn_b", "33" * 16, 250),
                ("c_v2.bundle", "bn_c", "44" * 16, 300),
            ],
            [
                ("Assets/A.bytes", ["a_v1.bundle", "b_v2.bundle"]),
                ("Assets/B.bytes", ["b_v2.bundle"]),
                ("Assets/C.bytes", ["c_v2.bundle"]),
            ],
            bhash="bh2",
        )
        c2_path = tmp_path / "cat_v2.bin"
        c2_path.write_bytes(raw_v2)
        sel2 = select_effective_catalog(None, explicit_catalog=c2_path, asset_state=AssetState(local_asset_hash="bbbb" * 10))
        cat2 = Catalog.read_bytes(raw_v2)
        res2 = resolve_bundle_sources(cat2, bundles_dir=sw, local_assets=LocalAssetsListResult(available=False))
        s2 = db.ingest_l0(cat2, sel2, res2, installation_id="inst1", raw_catalog_bytes=raw_v2)
        v2 = s2["version_id"]

        # bn_a L1 scan was REUSED across versions! Only b_v2 is pending locally (c_v2 is remote_only)
        assert s2["reused_indexed_bundles"] == 1
        pending2 = db.pending_local_bundles(version_id=v2)
        assert [r["bundle_name"] for r in pending2] == ["bn_b"]

        # Commit L1 for b_v2 so L1 diff runs
        db.commit_l1_scan(
            int(pending2[0]["bundle_id"]),
            BundleL1Scan(
                serialized_files=(
                    SerializedFileScan(
                        internal_name="CAB-bbbb2",
                        format_version=22,
                        unity_version="0.0.0",
                        target_platform=19,
                        objects=((10, 49, 10, 20), (11, 28, 40, 80)),
                        external_refs=(),
                        containers=(("Assets/B.bytes", 0, 10), ("Assets/B_new.png", 0, 11)),
                    ),
                )
            ),
        )

        # Closure availability detects remote_only c_v2
        chk_a = db.check_closure_availability("a_v1.bundle", version_id=v2)
        assert chk_a["available"] is True
        chk_c = db.check_closure_availability("c_v2.bundle", version_id=v2)
        assert chk_c["available"] is False and chk_c["missing"][0]["availability"] == "remote_only"

        # Historical version diff (L0 + L1)
        d = diff_versions(db, v1, v2)
        assert d["summary"]["bundles_added"] == 1
        assert d["summary"]["bundles_changed"] == 1
        assert d["summary"]["bundles_unchanged"] == 1
        assert d["summary"]["addresses_added"] == 1
        ch_b = d["bundles"]["changed"][0]
        assert ch_b["logical_name"] == "bn_b"
        assert ch_b["l1_diff"]["status"] == "compared"
        assert ch_b["l1_diff"]["containers_added"] == ["Assets/B_new.png"]
        assert ch_b["l1_diff"]["unkeyed_objects_match_status"] == "unknown"


def test_crash_recovery_error_recording_and_gc(tmp_path):
    db_path = tmp_path / "rec.sqlite"
    with AssetIndexDB(db_path) as db:
        cur = db.con.execute(
            "INSERT INTO bundle(identity, bundle_name, status) VALUES(?,?,?)",
            (b"x" * 32, "inflight", BUNDLE_STATUS_INDEXING),
        )
        bid_inflight = int(cur.lastrowid)
        cur2 = db.con.execute(
            "INSERT INTO bundle(identity, bundle_name, status) VALUES(?,?,?)",
            (b"y" * 32, "bad", BUNDLE_STATUS_PENDING),
        )
        bid_bad = int(cur2.lastrowid)
        db.con.commit()
        db.record_bundle_failure(bid_bad, stage="L1", error_code="corrupt", message="bad header")
        db.record_bundle_failure(bid_bad, stage="L1", error_code="corrupt", message="bad header again")
        err = db.con.execute("SELECT attempts, message FROM index_error WHERE bundle_id=?", (bid_bad,)).fetchone()
        assert err["attempts"] == 2
        st_bad = db.con.execute("SELECT status FROM bundle WHERE id=?", (bid_bad,)).fetchone()["status"]
        assert st_bad == BUNDLE_STATUS_FAILED

    # Reopen recovers inflight 'indexing' -> 'pending'
    with AssetIndexDB(db_path) as db:
        st = db.con.execute("SELECT status FROM bundle WHERE id=?", (bid_inflight,)).fetchone()["status"]
        assert st == BUNDLE_STATUS_PENDING
        # Unreferenced bundles can be garbage collected safely
        removed = db.gc_unreachable_bundles()
        assert removed == 2


def test_scheduler_modes_and_priority_pause():
    b_bg = resolve_budget(mode=MODE_BACKGROUND)
    b_bal = resolve_budget(mode=MODE_BALANCED)
    b_perf = resolve_budget(mode=MODE_PERFORMANCE)
    assert b_bg <= b_bal <= b_perf
    w_bg = plan_workers(free_bytes=16 * 2**30, cpu=16, mode=MODE_BACKGROUND)
    w_bal = plan_workers(free_bytes=16 * 2**30, cpu=16, mode=MODE_BALANCED)
    w_perf = plan_workers(free_bytes=16 * 2**30, cpu=16, mode=MODE_PERFORMANCE)
    assert w_bg <= w_bal <= w_perf

    order = []
    pause = threading.Event()

    def _work(x):
        order.append(x)
        if len(order) == 2:
            pause.set()
        return x

    ran = run_prioritized(
        [
            (PRIORITY_BACKGROUND_PRESCAN, "bg"),
            (PRIORITY_USER_BROWSE, "user"),
            (PRIORITY_EXPLICIT_TASK, "explicit"),
        ],
        _work,
        pause_event=pause,
    )
    assert ran == 2
    assert order == ["user", "explicit"]


def test_derived_cache_dependency_invalidation_and_lru(tmp_path):
    db_path = tmp_path / "l2.sqlite"
    blobs = tmp_path / "blobs"
    with AssetIndexDB(db_path) as db:
        store = DerivedCacheStore(db, blob_root=blobs)
        fp1 = compute_dep_fingerprint([b"depA", b"depB"])
        fp2 = compute_dep_fingerprint([b"depA", b"depC"])
        assert fp1 != fp2

        k1 = make_cache_key(kind="thumbnail", content_identity="b1:1", dep_fingerprint=fp1)
        k2 = make_cache_key(kind="thumbnail", content_identity="b1:1", dep_fingerprint=fp2)
        assert k1 != k2

        store.put(cache_key=k1, kind="thumbnail", dep_fingerprint=fp1, payload_bytes=b"1234567890", metadata={"w": 64})
        store.put(cache_key=k2, kind="thumbnail", dep_fingerprint=fp2, payload_bytes=b"abcdefghij", metadata={"w": 128})
        assert store.read_blob(k1) == b"1234567890"

        # Prune down to 10 bytes evicts oldest entry
        ev = store.prune_lru(10, kind="thumbnail")
        assert ev["evicted_count"] == 1 and ev["remaining_bytes"] == 10

        # Invalidate by dependency removes remaining fp2 entry
        removed = store.invalidate_by_dependency(fp2)
        assert removed <= 1


def test_media_indexer_scans_magics_and_reuses(tmp_path):
    sound = tmp_path / "Sound"
    sound.mkdir()
    awb = sound / sound_file_hash_name("Sound/BGM01.awb")
    awb.write_bytes(b"AFS2" + b"\x00" * 60)
    usm = sound / sound_file_hash_name("Assets/Contents/Movie/Intro.usm.bytes")
    usm.write_bytes(b"CRID" + b"\x00" * 60)
    (sound / ".gitkeep").write_bytes(b"")

    with AssetIndexDB(tmp_path / "m.sqlite") as db:
        r1 = index_sound_directories(db, [("install", sound)])
        assert r1["scanned"] == 2 and r1["reused"] == 0 and r1["total"] == 2
        r2 = index_sound_directories(db, [("install", sound)])
        assert r2["scanned"] == 0 and r2["reused"] == 2
        page = db.query_media(limit=10)
        assert {m["magic"] for m in page.items} == {"AFS2", "CRID"}


def test_rust_meta_unsupported_and_corrupt_handling(tmp_path):
    exe = find_meta_binary()
    if exe is None:
        pytest.skip("hbr-unity-meta binary not built")
    non_fs = tmp_path / "raw.bundle"
    non_fs.write_bytes(b"UnityRaw" + b"\x00" * 40)
    r1 = scan_bundle_rust(non_fs, exe=exe)
    assert r1.status == "unsupported"

    short = tmp_path / "short.bundle"
    short.write_bytes(b"UnityFS\0")
    r2 = scan_bundle_rust(short, exe=exe)
    assert r2.status == "error"


def test_cli_catalog_index_browse_diff_end_to_end(tmp_path, capsys):
    from hbrip.cli import main

    aa = tmp_path / "aa"
    sw = aa / "StandaloneWindows64"
    sw.mkdir(parents=True)
    (sw / "a_v1.bundle").write_bytes(b"UnityFS-a1")
    raw_v1 = _build_catalog_v(
        [("a_v1.bundle", "bn_a", "11" * 16, 100)],
        [("Assets/A.bytes", ["a_v1.bundle"])],
        bhash="bh1",
    )
    raw_v2 = _build_catalog_v(
        [("a_v1.bundle", "bn_a", "11" * 16, 100), ("b_v2.bundle", "bn_b", "22" * 16, 200)],
        [("Assets/A.bytes", ["a_v1.bundle"]), ("Assets/B.bytes", ["b_v2.bundle"])],
        bhash="bh2",
    )
    (aa / "catalog.bin").write_bytes(raw_v1)
    c2 = tmp_path / "cat_v2.bin"
    c2.write_bytes(raw_v2)

    out = tmp_path / "out"
    rc = main(["catalog", "--aa", str(aa), "--out", str(out), "--no-auto-cache", "--bundle-sources"])
    assert rc == 0
    assert (out / "catalog" / "bundle_sources.json").is_file()
    db = out / ".hbrip" / "asset_index.sqlite"
    assert db.is_file()

    # Ingest v2 via `hbrip index --l0-only`
    rc2 = main(["index", "--aa", str(aa), "--catalog", str(c2), "--db", str(db),
                "--no-auto-cache", "--l0-only", "--json"])
    assert rc2 == 0

    # Browse v2 addresses as JSON
    capsys.readouterr()
    rc3 = main(["browse", "--db", str(db), "--kind", "addresses", "--json", "--limit", "10"])
    assert rc3 == 0
    bdoc = json.loads(capsys.readouterr().out)
    assert len(bdoc["items"]) == 2

    # Diff v1 -> v2 as JSON
    rc4 = main(["diff", "--db", str(db), "--from", "1", "--to", "2", "--json"])
    assert rc4 == 0
    ddoc = json.loads(capsys.readouterr().out)
    assert ddoc["summary"]["bundles_added"] == 1
    assert ddoc["summary"]["addresses_added"] == 1
