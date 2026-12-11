"""Tests for the unified hbrip.index facade over AssetIndexDB."""
from __future__ import annotations

import pathlib
import pytest

from hbrip.index import Index, build_index
from hbrip.index_db import (
    AssetIndexDB,
    BUNDLE_STATUS_FAILED,
    BUNDLE_STATUS_INDEXED,
    BundleL1Scan,
    STANDARD_UNITY_CLASS_IDS,
    SerializedFileScan,
    stable_installation_id,
)
import hbrip.index_engine as index_engine


def _bsmp(samples):
    return sorted((samples / "bsmp").glob("*.bundle"))


def test_index_catalogs_and_resolves(samples, tmp_path):
    db = tmp_path / "idx.sqlite"
    bundles = _bsmp(samples)
    build_index(bundles, db)
    idx = Index(db)
    try:
        page = idx.query_objects(container_glob="Assets/Lua/Story/AC34*", limit=10)
        assert len(page.items) >= 1
        cab = idx.cab_for_bundle(str(samples / "bsmp" / "3a243791ab55618a9772c243885583fb.bundle"))
        assert idx.resolve_cab(cab).endswith("3a243791ab55618a9772c243885583fb.bundle")
    finally:
        idx.close()


def test_resume_skips_done(samples, tmp_path, monkeypatch):
    db = tmp_path / "i.sqlite"
    bundles = _bsmp(samples)
    build_index(bundles, db, catalog_hash="v1", backend="unitypy", workers=1)
    calls = []
    orig = index_engine.scan_bundle_unitypy
    monkeypatch.setattr(index_engine, "scan_bundle_unitypy", lambda p: (calls.append(p), orig(p))[1])
    build_index(bundles, db, workers=1, catalog_hash="v1", backend="unitypy")
    assert calls == []


def test_parallel_matches_serial(samples, tmp_path):
    bundles = _bsmp(samples)
    if len(bundles) < 2:
        pytest.skip("need >=2 sample bundles")
    d1, d2 = tmp_path / "s.sqlite", tmp_path / "p.sqlite"
    build_index(bundles, d1, workers=1, catalog_hash="v", backend="unitypy")
    build_index(bundles, d2, workers=4, catalog_hash="v", backend="unitypy")

    def rows(db):
        with AssetIndexDB(db, read_only=True) as d:
            return sorted(
                d.con.execute(
                    "SELECT sf.internal_name, o.path_id, o.class_id "
                    "FROM object o JOIN serialized_file sf ON sf.id = o.file_id"
                ).fetchall()
            )

    assert rows(d1) == rows(d2)


def test_corrupt_bundle_recorded_as_failed_not_indexed(samples, tmp_path, monkeypatch):
    bundles = _bsmp(samples)
    if len(bundles) < 2:
        pytest.skip("need >=2 sample bundles")
    bad = bundles[0]
    real = index_engine.scan_bundle_unitypy

    def flaky(p):
        if pathlib.Path(p) == pathlib.Path(bad):
            raise ValueError("corrupt-bundle-xyz")
        return real(p)

    monkeypatch.setattr(index_engine, "scan_bundle_unitypy", flaky)
    db = tmp_path / "i.sqlite"
    build_index(bundles, db, workers=1, catalog_hash="v", backend="unitypy")
    with AssetIndexDB(db, read_only=True) as d:
        statuses = {
            r["abs_path"]: r["status"]
            for r in d.con.execute(
                "SELECT lf.abs_path, b.status FROM bundle b JOIN local_file lf ON lf.bundle_id = b.id"
            ).fetchall()
        }
        assert statuses[str(bad)] == BUNDLE_STATUS_FAILED
        assert any(s == BUNDLE_STATUS_INDEXED for p, s in statuses.items() if p != str(bad))
        err = d.con.execute("SELECT message FROM index_error").fetchone()
        assert err is not None and "corrupt-bundle-xyz" in err["message"]


def test_index_bundles_for_paths(tmp_path):
    db = tmp_path / "index.sqlite"
    sw = tmp_path / "sw"
    sw.mkdir()
    fa = sw / "a.bundle"
    fb = sw / "b.bundle"
    fa.write_bytes(b"a")
    fb.write_bytes(b"b")
    with AssetIndexDB(db) as adb:
        inst = stable_installation_id(sw)
        bid_a, _ = adb.register_standalone_bundle(fa, installation_id=inst)
        bid_b, _ = adb.register_standalone_bundle(fb, installation_id=inst)
        ta = STANDARD_UNITY_CLASS_IDS["TextAsset"]
        adb.commit_l1_scan(
            bid_a,
            BundleL1Scan(
                serialized_files=(
                    SerializedFileScan(
                        internal_name="CAB-1",
                        format_version=22,
                        unity_version="0.0.0",
                        target_platform=19,
                        objects=((1, ta, 0, 10), (2, ta, 10, 10)),
                        external_refs=(),
                        containers=(
                            ("Assets/Lua/Foundation/core.bytes", 0, 1),
                            ("Assets/Lua/Localize/LuaToLocaLizeBin/ko/x_ko.bytes", 0, 2),
                        ),
                    ),
                )
            ),
        )
        adb.commit_l1_scan(
            bid_b,
            BundleL1Scan(
                serialized_files=(
                    SerializedFileScan(
                        internal_name="CAB-2",
                        format_version=22,
                        unity_version="0.0.0",
                        target_platform=19,
                        objects=((3, ta, 0, 10),),
                        external_refs=(),
                        containers=(("Assets/Excel/MasterBin/MasterWeapon.bytes", 0, 3),),
                    ),
                )
            ),
        )
    idx = Index(str(db))
    rules = [("assets/lua/*.bytes", ("assets/lua/localize/*",)),
             ("assets/excel/masterbin/*.bytes", ())]
    targets, bundles = idx.bundles_for_paths(rules)
    idx.close()
    assert targets == {"Assets/Lua/Foundation/core.bytes", "Assets/Excel/MasterBin/MasterWeapon.bytes"}
    assert sorted(bundles) == sorted([str(fa), str(fb)])
