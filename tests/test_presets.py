import fnmatch

from hbrip.presets import preset_rules, relocate, TRANSLATION_ROOTS


def _hit(rules, p):
    low = p.lower()
    return any(fnmatch.fnmatch(low, i.lower())
               and not any(fnmatch.fnmatch(low, e.lower()) for e in exc)
               for i, exc in rules)


def test_gamedata_rules_match():
    rules = preset_rules("gamedata")
    assert _hit(rules, "Assets/Lua/Foundation/core.bytes")
    assert _hit(rules, "Assets/Excel/MasterBin/MasterWeapon.bytes")
    assert not _hit(rules, "Assets/Lua/Localize/LuaToLocaLizeBin/ko/core_ko.bytes")
    assert not _hit(rules, "Assets/Lua/Story/SC05/SC05_01.unity")   # not .bytes
    assert not _hit(rules, "Assets/Contents/Foo.png")


def test_translation_roots_filter():
    only_text = preset_rules("translation", roots=["lua", "master"])
    assert _hit(only_text, "Assets/Lua/Localize/LuaToLocaLizeBin/ko/x_ko.bytes")
    assert _hit(only_text, "Assets/Lua/Foundation/core.bytes")          # base lua
    assert not _hit(only_text, "Assets/UI/Localize/ko/Font/x.asset")    # ui excluded
    assert not _hit(only_text, "Assets/Contents/Localize/ko/Image/x.png")
    full = preset_rules("translation")
    assert _hit(full, "Assets/UI/Localize/ko/Font/x.asset")
    assert _hit(full, "Assets/Contents/Localize/zhTW/Image/x.png")


def test_relocate_gamedata():
    assert relocate("gamedata", "ja", "Assets/Lua/Foundation/core.lua") == "gamedata/lua/Foundation/core.lua"
    assert relocate("gamedata", "ja", "Assets/Excel/MasterBin/MasterWeapon.json") == "gamedata/master/MasterWeapon.json"
    assert relocate("gamedata", "ja", "Assets/Lua/Localize/LuaToLocaLizeBin/ko/x_ko.json") is None
    assert relocate("gamedata", "ja", "Assets/Contents/Foo.png") is None


def test_relocate_translation_overlay_and_base():
    # overlay languages keyed by their path segment
    assert relocate("translation", "ja", "Assets/Lua/Localize/LuaToLocaLizeBin/ko/Foundation/core_ko.json") \
        == "translation/ko/lua/Foundation/core_ko.json"
    assert relocate("translation", "ja", "Assets/Excel/Localize/zhTW/MasterBin/MasterLocalize.json") \
        == "translation/zhTW/master/MasterLocalize.json"
    assert relocate("translation", "ja", "Assets/UI/Localize/ko/Font/x.asset") == "translation/ko/ui/Font/x.asset"
    assert relocate("translation", "ja", "Assets/Contents/Localize/zhTW/Image/x.png") \
        == "translation/zhTW/contents/Image/x.png"
    # base language filed under base_lang (parameterized)
    assert relocate("translation", "ja", "Assets/Lua/Foundation/core.lua") == "translation/ja/lua/Foundation/core.lua"
    assert relocate("translation", "en", "Assets/Lua/Foundation/core.lua") == "translation/en/lua/Foundation/core.lua"
    assert relocate("translation", "en", "Assets/Excel/MasterBin/MasterWeapon.json") \
        == "translation/en/master/MasterWeapon.json"


def test_translation_roots_constant():
    assert TRANSLATION_ROOTS == ("lua", "master", "ui", "contents")


# ---- orchestration (run_preset), manifest, unity env ----
import os
import pathlib
import sqlite3
from hbrip.presets import run_preset, discover_bundles


def test_discover_bundles_standalone_only(tmp_path):
    # global / Yostar: every bundle ships in StandaloneWindows64, no cache.
    aa = tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    sw = aa / "StandaloneWindows64"
    sw.mkdir(parents=True)
    (sw / "a.bundle").write_bytes(b"x")
    (sw / "b.bundle").write_bytes(b"x")
    got = sorted(pathlib.Path(p).name for p in discover_bundles(str(aa)))
    assert got == ["a.bundle", "b.bundle"]


def test_discover_bundles_includes_asset_bundle_cache(tmp_path):
    # bilibili: real content lives in <root>/AssetBundleCache/<name>/<hash>/__data;
    # StandaloneWindows64 holds only bootstrap bundles. __info is metadata, not a bundle.
    root = tmp_path / "HeavenBurnsRed Game"
    aa = root / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    sw = aa / "StandaloneWindows64"
    sw.mkdir(parents=True)
    (sw / "boot.bundle").write_bytes(b"x")
    for name, chash in (("name1", "hashA"), ("name2", "hashB")):
        d = root / "AssetBundleCache" / name / chash
        d.mkdir(parents=True)
        (d / "__data").write_bytes(b"UnityFS")
        (d / "__info").write_bytes(b"meta")
    got = discover_bundles(str(aa))
    names = sorted(pathlib.Path(p).name for p in got)
    assert names == ["__data", "__data", "boot.bundle"]
    assert all(pathlib.Path(p).name != "__info" for p in got)


def test_bundle_id_identifies_cache_bundles_by_dirs():
    from hbrip.presets import _bundle_id
    # StandaloneWindows64: hash-named .bundle -> basename
    assert _bundle_id("g/aa/StandaloneWindows64/abc123.bundle") == "abc123.bundle"
    # AssetBundleCache: all __data -> <name-hash>/<content-hash> (not "__data")
    assert _bundle_id("g/AssetBundleCache/NAMEHASH/CONTENTHASH/__data") == "NAMEHASH/CONTENTHASH"


def _stub_index(db, rows):
    from hbrip.index_db import (
        AssetIndexDB,
        BundleL1Scan,
        STANDARD_UNITY_CLASS_IDS,
        SerializedFileScan,
        stable_installation_id,
    )
    by_bundle: dict[str, list] = {}
    for bpath, cab, apath, tname, pid in rows:
        by_bundle.setdefault(bpath, []).append((cab, apath, tname, pid))
    with AssetIndexDB(db) as adb:
        for bpath, items in by_bundle.items():
            p = pathlib.Path(bpath)
            bid, _ = adb.register_standalone_bundle(p, installation_id=stable_installation_id(p.parent))
            by_cab: dict[str, list] = {}
            for cab, apath, tname, pid in items:
                by_cab.setdefault(cab, []).append((apath, tname, pid))
            sfs = []
            for cab, entries in by_cab.items():
                objs = tuple((pid, STANDARD_UNITY_CLASS_IDS.get(tname, 49), 0, 10) for _, tname, pid in entries)
                conts = tuple((apath, 0, pid) for apath, _, pid in entries if apath)
                sfs.append(SerializedFileScan(cab, 22, "0.0.0", 19, objs, (), conts))
            adb.commit_l1_scan(bid, BundleL1Scan(serialized_files=tuple(sfs)))


def test_run_preset_resolve_only_writes_manifest(tmp_path):
    # index backend: no catalog.bin in aa_dir -> uses the index.
    aa = tmp_path / "aa"
    sw = aa / "StandaloneWindows64"
    sw.mkdir(parents=True)
    (sw / "a.bundle").write_bytes(b"x")
    out = tmp_path / "out"
    idx = out / ".hbrip" / "index.sqlite"
    idx.parent.mkdir(parents=True)
    _stub_index(idx, [
        (str(sw / "a.bundle"), "CAB-1", "Assets/Lua/Foundation/core.bytes", "TextAsset", 1),
        (str(sw / "a.bundle"), "CAB-1", "Assets/Misc/other.png", "Texture2D", 2),
    ])
    rc = run_preset("gamedata", str(aa), str(out), resolve_only=True)
    assert rc == 0
    manifest = (out / "gamedata" / "_bundles.txt").read_text(encoding="utf-8").split()
    assert manifest == ["a.bundle"]                       # only the lua bundle, basename
    assert not (out / "gamedata" / "lua").exists()        # resolve-only -> no extraction


def test_run_preset_unity_env():
    import UnityPy
    from hbrip import presets
    orig_env = os.environ.get("HBRIP_UNITY_VERSION")
    orig_cfg = UnityPy.config.FALLBACK_UNITY_VERSION
    try:
        presets._apply_unity_version("2022.3.62f2c1")
        assert os.environ["HBRIP_UNITY_VERSION"] == "2022.3.62f2c1"
        assert UnityPy.config.FALLBACK_UNITY_VERSION == "2022.3.62f2c1"
    finally:
        if orig_env is None:
            os.environ.pop("HBRIP_UNITY_VERSION", None)
        else:
            os.environ["HBRIP_UNITY_VERSION"] = orig_env
        UnityPy.config.FALLBACK_UNITY_VERSION = orig_cfg
