from hbrip.index import build_index, Index
import hbrip.index as index


def test_index_catalogs_and_resolves(samples, tmp_path):
    db = tmp_path / "idx.sqlite"
    bundles = sorted((samples / "bsmp").glob("*.bundle"))
    build_index(bundles, db)
    idx = Index(db)
    rows = idx.all_assets()
    assert any(a.asset_path.startswith("Assets/Lua/Story/AC34") for a in rows)
    cab = idx.cab_for_bundle(str(samples / "bsmp" / "3a243791ab55618a9772c243885583fb.bundle"))
    assert idx.resolve_cab(cab).endswith("3a243791ab55618a9772c243885583fb.bundle")
    idx.close()


def _bsmp(samples):
    return sorted((samples / "bsmp").glob("*.bundle"))


def test_resume_skips_done(samples, tmp_path, monkeypatch):
    db = tmp_path / "i.sqlite"
    bundles = _bsmp(samples)
    build_index(bundles, db, catalog_hash="v1")
    calls = []
    orig = index._scan_one
    monkeypatch.setattr(index, "_scan_one", lambda p: (calls.append(p), orig(p))[1])
    build_index(bundles, db, workers=1, catalog_hash="v1")  # workers=1: spy can't observe child-process calls (inert here, todo is empty)
    assert calls == []  # everything already in done_bundle


def test_stale_hash_rebuilds(samples, tmp_path, monkeypatch):
    db = tmp_path / "i.sqlite"
    bundles = _bsmp(samples)
    build_index(bundles, db, catalog_hash="v1")
    calls = []
    orig = index._scan_one
    monkeypatch.setattr(index, "_scan_one", lambda p: (calls.append(p), orig(p))[1])
    build_index(bundles, db, workers=1, catalog_hash="v2")  # workers=1: the _scan_one spy can't observe child-process calls
    assert len(calls) == len(bundles)  # cleared + rebuilt


def test_parallel_matches_serial(samples, tmp_path):
    bundles = _bsmp(samples)
    if len(bundles) < 2:
        import pytest
        pytest.skip("need >=2 sample bundles")
    d1, d2 = tmp_path / "s.sqlite", tmp_path / "p.sqlite"
    build_index(bundles, d1, workers=1, catalog_hash="v")
    build_index(bundles, d2, workers=4, catalog_hash="v")

    def rows(db):
        i = Index(db)
        r = sorted((a.cab, a.asset_path, a.type, a.path_id) for a in i.all_assets())
        i.close()
        return r

    assert rows(d1) == rows(d2)


def test_corrupt_bundle_does_not_abort(samples, tmp_path, monkeypatch):
    import pathlib as _pl
    bundles = _bsmp(samples)
    if len(bundles) < 2:
        import pytest; pytest.skip("need >=2 sample bundles")
    bad = bundles[0]
    real = index._scan_one
    def flaky(p):
        if _pl.Path(p) == _pl.Path(bad):
            raise ValueError("corrupt-bundle-xyz")
        return real(p)
    monkeypatch.setattr(index, "_scan_one", flaky)
    db = tmp_path / "i.sqlite"
    build_index(bundles, db, workers=1, catalog_hash="v")  # serial so the spy is in-process
    idx = Index(db)
    try:
        done = {r[0] for r in idx.con.execute("SELECT bundle FROM done_bundle")}
        assert str(bad) in done                      # bad bundle marked done -> resume won't re-hit
        assert any(a.bundle != str(bad) for a in idx.all_assets())  # other bundles still indexed
    finally:
        idx.close()
    log = _pl.Path(str(db) + ".skipped.log")
    assert log.exists() and "corrupt-bundle-xyz" in log.read_text(encoding="utf-8")


def test_index_bundles_for_paths(tmp_path):
    import sqlite3
    from hbrip.index import Index
    db = tmp_path / "index.sqlite"
    con = sqlite3.connect(str(db))
    con.execute("CREATE TABLE asset(bundle TEXT, cab TEXT, asset_path TEXT, type TEXT, path_id INTEGER)")
    con.executemany("INSERT INTO asset VALUES(?,?,?,?,?)", [
        ("sw/a.bundle", "CAB-1", "Assets/Lua/Foundation/core.bytes", "TextAsset", 1),
        ("sw/a.bundle", "CAB-1", "Assets/Lua/Localize/LuaToLocaLizeBin/ko/x_ko.bytes", "TextAsset", 2),
        ("sw/b.bundle", "CAB-2", "Assets/Excel/MasterBin/MasterWeapon.bytes", "TextAsset", 3),
    ])
    con.commit(); con.close()
    idx = Index(str(db))
    rules = [("assets/lua/*.bytes", ("assets/lua/localize/*",)),
             ("assets/excel/masterbin/*.bytes", ())]
    targets, bundles = idx.bundles_for_paths(rules)
    idx.close()
    assert targets == {"Assets/Lua/Foundation/core.bytes", "Assets/Excel/MasterBin/MasterWeapon.bytes"}
    assert sorted(bundles) == ["sw/a.bundle", "sw/b.bundle"]
