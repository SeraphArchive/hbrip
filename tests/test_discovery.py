"""Bundle discovery across install shapes (Steam/Yostar StandaloneWindows64 and
bilibili AssetBundleCache). Pure path logic — no UnityPy needed."""
from __future__ import annotations
import pathlib

from hbrip.discovery import discover_bundles, bundle_id, find_asset_bundle_cache


def _make_global(root: pathlib.Path, n=3):
    sw = root / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64"
    sw.mkdir(parents=True)
    for i in range(n):
        (sw / f"{i:032x}.bundle").write_bytes(b"UnityFS")
    return sw


def _make_bilibili_cache(root: pathlib.Path, n=4):
    cache = root / "AssetBundleCache"
    made = []
    for i in range(n):
        d = cache / f"name{i:028x}" / f"hash{i:028x}"
        d.mkdir(parents=True)
        (d / "__data").write_bytes(b"UnityFS")
        (d / "__info").write_text("-1\n0\n1\n__data\n")
        made.append(d / "__data")
    return cache, made


def test_global_only_finds_standalone_bundles(tmp_path):
    sw = _make_global(tmp_path, n=3)
    aa = sw.parent
    got = discover_bundles(aa)
    assert len(got) == 3
    assert all(p.endswith(".bundle") for p in got)
    # no AssetBundleCache in a Steam/Yostar layout
    assert find_asset_bundle_cache(aa) is None


def test_bilibili_cache_data_files_are_discovered(tmp_path):
    _make_global(tmp_path, n=2)  # bilibili keeps a couple of bootstrap bundles
    _cache, data = _make_bilibili_cache(tmp_path, n=5)
    aa = tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    got = discover_bundles(aa)
    assert sum(p.endswith("__data") for p in got) == 5
    assert sum(p.endswith(".bundle") for p in got) == 2
    assert len(got) == 7
    for d in data:
        assert str(d) in got


def test_discovery_is_tolerant_of_input_dir(tmp_path):
    sw = _make_global(tmp_path, n=2)
    _make_bilibili_cache(tmp_path, n=3)
    aa = sw.parent
    root = tmp_path
    # aa dir, StandaloneWindows64 dir, and game root all resolve the same set
    a = set(discover_bundles(aa))
    b = set(discover_bundles(sw))
    c = set(discover_bundles(root))
    assert a == b == c
    assert sum(p.endswith("__data") for p in a) == 3


def test_bundle_id_distinguishes_cache_bundles(tmp_path):
    _cache, data = _make_bilibili_cache(tmp_path, n=2)
    ids = {bundle_id(str(d)) for d in data}
    # each cache bundle keeps its two-dir identity, never collapses to "__data"
    assert "__data" not in ids
    assert len(ids) == 2
    for i in ids:
        assert "/" in i and i.count("/") == 1
    # StandaloneWindows64 bundles keep their filename
    assert bundle_id("/x/aa/StandaloneWindows64/deadbeef.bundle") == "deadbeef.bundle"


def test_find_cache_walks_up_from_any_depth(tmp_path):
    cache, _ = _make_bilibili_cache(tmp_path, n=1)
    deep = tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64"
    deep.mkdir(parents=True)
    assert find_asset_bundle_cache(deep) == cache
