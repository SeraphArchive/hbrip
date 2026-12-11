"""Unit and synthetic integration tests for L0 catalog selection, bundle sources,
and local_assets_list.json decryption/discrepancy reporting (02 §3.1, §10 steps 2-3)."""
from __future__ import annotations

import json
import os
import pathlib
import struct
import pytest

from hbrip.catalog import Catalog
from hbrip.local_assets import (
    DEFAULT_AES_IV,
    DEFAULT_AES_KEY,
    decrypt_local_assets_bytes,
    diff_routing_vs_disk,
    encrypt_local_assets_json,
    load_local_assets_list,
    sound_file_hash_name,
)
from hbrip.sources import (
    AVAILABILITY_CACHED,
    AVAILABILITY_FETCHED,
    AVAILABILITY_INSTALLED,
    AVAILABILITY_MISSING,
    AVAILABILITY_REMOTE_ONLY,
    AssetState,
    CATALOG_SOURCE_CACHED_REMOTE,
    CATALOG_SOURCE_INSTALLED,
    CATALOG_SOURCE_USER,
    CacheRoots,
    ZERO_HASH_HEX,
    compute_bundle_identity,
    discover_cache_roots,
    resolve_bundle_sources,
    select_effective_catalog,
    write_bundle_sources_report,
)


class _CatBuilder:
    """Minimal Addressables v2 binary catalog builder with configurable ABRO hashes."""

    def __init__(self):
        self.buf = bytearray(b"\x00" * 32)

    def s(self, text, unicode=False):
        enc = text.encode("utf-16-le" if unicode else "ascii")
        self.buf.extend(struct.pack("<i", len(enc)))
        off = len(self.buf)
        self.buf.extend(enc)
        return off

    def u32arr(self, vals):
        self.buf.extend(struct.pack("<i", len(vals) * 4))
        off = len(self.buf)
        for v in vals:
            self.buf.extend(struct.pack("<I", v & 0xFFFFFFFF))
        return off

    def raw(self, b):
        off = len(self.buf)
        self.buf.extend(b)
        return off

    def type_rec(self, asm, cls):
        return self.raw(struct.pack("<II", self.s(asm), self.s(cls)))

    def string_key(self, text):
        t = self.type_rec("mscorlib, Version=4.0.0.0", "System.String")
        v = self.s(text)
        obj = self.raw(struct.pack("<I", v) + "/".encode("utf-16-le"))
        return self.raw(struct.pack("<II", t, obj))

    def abro(self, bundle_name, hash_hex="11" * 16, crc=123, size=456):
        h = self.raw(bytes.fromhex(hash_hex))
        bn = self.s(bundle_name)
        st = self.raw(struct.pack("<IIIII", h, bn, crc, size, 0xFFFFFFFF))
        t = self.type_rec(
            "Unity.ResourceManager, Version=0.0.0.0",
            "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleRequestOptions",
        )
        return self.raw(struct.pack("<II", t, st))

    def location(self, primary, internal, provider, deps_off=0xFFFFFFFF, data_off=0xFFFFFFFF):
        type_off = self.type_rec("UnityEngine.CoreModule, Version=0.0.0.0", "UnityEngine.TextAsset")
        pk, iid, pid = self.s(primary), self.s(internal), self.s(provider)
        return self.raw(struct.pack("<IIIIiII", pk, iid, pid, deps_off, 0, data_off, type_off))

    def finish(self, keys_off, id_off, build_hash_off):
        struct.pack_into("<iiIIIIII", self.buf, 0, 0x0DE38942, 2, keys_off, id_off,
                         0xFFFFFFFF, 0xFFFFFFFF, 0xFFFFFFFF, build_hash_off)
        return bytes(self.buf)


def _build_multi_source_catalog():
    b = _CatBuilder()
    locator = b.s("AddressablesMainContentCatalog")
    bhash = b.s("bhash-1")
    abp = "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleProvider"
    bap = "UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider"

    # 1. installed remote-IID bundle
    b_inst = b.location("inst", "https://assets/6.13.5/StandaloneWindows64/inst.bundle", abp,
                        data_off=b.abro("bn_inst", hash_hex="aa" * 16, crc=10, size=100))
    # 2. cached remote-IID bundle (Unity cache <BundleName>/<Hash>/__data)
    b_cache = b.location("cach", "https://assets/6.13.5/StandaloneWindows64/cach.bundle", abp,
                         data_off=b.abro("bn_cache", hash_hex="bb" * 16, crc=20, size=200))
    # 3. fetched remote-IID bundle (hbrip CDN cache)
    b_fetch = b.location("ftch", "https://assets/6.13.5/StandaloneWindows64/ftch.bundle", abp,
                         data_off=b.abro("bn_fetch", hash_hex="cc" * 16, crc=30, size=300))
    # 4. remote_only bundle
    b_rem = b.location("rem", "https://assets/6.13.5/StandaloneWindows64/rem.bundle", abp,
                       data_off=b.abro("bn_rem", hash_hex="dd" * 16, crc=40, size=400))
    # 5. Sound entry listed in local_assets_list.json but shipped in StreamingAssets/Sound/
    b_snd = b.location("snd", "https://assets/6.13.5/StandaloneWindows64/snd.bundle", abp,
                       data_off=b.abro("bn_snd", hash_hex="ee" * 16, crc=50, size=500))
    # 6 & 7. Two local {RuntimePath} bundles with all-zero ABRO hashes
    b_z1 = b.location("z1", "{RuntimePath}/StandaloneWindows64/zero1.bundle", abp,
                      data_off=b.abro("bn_z1", hash_hex=ZERO_HASH_HEX, crc=0, size=70))
    b_z2 = b.location("z2", "{RuntimePath}/StandaloneWindows64/zero2.bundle", abp,
                      data_off=b.abro("bn_z2", hash_hex=ZERO_HASH_HEX, crc=0, size=80))

    entries = [
        ("Assets/Installed.bytes", b.location("Assets/Installed.bytes", "Assets/Installed.bytes", bap, deps_off=b.u32arr([b_inst, b_cache]))),
        ("Assets/Cached.bytes", b.location("Assets/Cached.bytes", "Assets/Cached.bytes", bap, deps_off=b.u32arr([b_cache]))),
        ("Assets/Fetched.bytes", b.location("Assets/Fetched.bytes", "Assets/Fetched.bytes", bap, deps_off=b.u32arr([b_fetch]))),
        ("Assets/Remote.bytes", b.location("Assets/Remote.bytes", "Assets/Remote.bytes", bap, deps_off=b.u32arr([b_rem]))),
        ("Sound/SV0055.acb", b.location("Sound/SV0055.acb", "Sound/SV0055.acb", bap, deps_off=b.u32arr([b_snd]))),
        ("Assets/Zero1.bytes", b.location("Assets/Zero1.bytes", "Assets/Zero1.bytes", bap, deps_off=b.u32arr([b_z1]))),
        ("Assets/Zero2.bytes", b.location("Assets/Zero2.bytes", "Assets/Zero2.bytes", bap, deps_off=b.u32arr([b_z2]))),
    ]
    kv = []
    for k, loc_off in entries:
        kv.append(b.string_key(k))
        kv.append(b.u32arr([loc_off]))
    return b.finish(b.u32arr(kv), locator, bhash)


def test_local_assets_encrypt_decrypt_roundtrip_and_wrong_key(tmp_path):
    files = ["a.bundle", "b.bundle", "c.bundle"]
    raw = encrypt_local_assets_json(files)
    got, sha = decrypt_local_assets_bytes(raw)
    assert got == frozenset(files)
    assert len(sha) == 64

    # Wrong key fails explicitly instead of returning an empty set
    bad_key = bytes(b ^ 0xFF for b in DEFAULT_AES_KEY)
    with pytest.raises(ValueError):
        decrypt_local_assets_bytes(raw, key=bad_key, iv=DEFAULT_AES_IV)

    p = tmp_path / "local_assets_list.json"
    p.write_bytes(raw)
    ok_res = load_local_assets_list(raw_file=p)
    assert ok_res.available and ok_res.contains("b.bundle") and not ok_res.contains("z.bundle")

    bad_res = load_local_assets_list(raw_file=p, key=bad_key)
    assert not bad_res.available and bad_res.error is not None


def test_select_effective_catalog_rules(tmp_path):
    aa = tmp_path / "aa"
    aa.mkdir()
    cat_bytes_old = _build_multi_source_catalog()
    (aa / "catalog.bin").write_bytes(cat_bytes_old)
    h_installed = "086142bc" * 5  # 40 hex chars
    h_remote = "d06df18b" * 5
    (aa / "settings.json").write_text(json.dumps({
        "m_CatalogLocations": [
            {"m_InternalId": f"https://assets/6.13.5/StandaloneWindows64/catalog_{h_installed}.hash"},
        ]
    }), encoding="utf-8")

    rcache = tmp_path / "remote_cat"
    rcache.mkdir()
    # Unrelated newer catalog in remote cache must NOT be picked by mtime
    (rcache / f"catalog_{'ffffffff' * 5}.bin").write_bytes(cat_bytes_old + b"\x00")
    roots = CacheRoots(remote_catalog_dirs=(rcache,))

    # 1. No AssetState -> installed catalog, marked possibly_stale
    sel1 = select_effective_catalog(aa, cache_roots=roots)
    assert sel1.catalog_source == CATALOG_SOURCE_INSTALLED
    assert sel1.possibly_stale is True
    assert sel1.asset_hash == h_installed
    assert sel1.asset_version == "6.13.5"

    # 2. Matching localAssetHash -> installed catalog, NOT stale
    sel2 = select_effective_catalog(aa, asset_state=AssetState(local_asset_hash=h_installed), cache_roots=roots)
    assert sel2.catalog_source == CATALOG_SOURCE_INSTALLED
    assert sel2.possibly_stale is False

    # 3. Newer localAssetHash without cached file -> falls back to installed, marked possibly_stale
    sel3 = select_effective_catalog(aa, asset_state=AssetState(local_asset_hash=h_remote), cache_roots=roots)
    assert sel3.catalog_source == CATALOG_SOURCE_INSTALLED
    assert sel3.possibly_stale is True
    assert "remote_catalog_missing" in (sel3.stale_reason or "")

    # 4. Exact matching cached remote catalog -> selects cached_remote, NOT stale
    (rcache / f"catalog_{h_remote}.bin").write_bytes(cat_bytes_old)
    sel4 = select_effective_catalog(
        aa,
        asset_state=AssetState(local_asset_hash=h_remote, local_asset_version="6.13.10"),
        cache_roots=roots,
    )
    assert sel4.catalog_source == CATALOG_SOURCE_CACHED_REMOTE
    assert sel4.catalog_path == rcache / f"catalog_{h_remote}.bin"
    assert sel4.possibly_stale is False
    assert sel4.asset_version == "6.13.10"

    # 5. Explicit user catalog always wins
    user_cat = tmp_path / "manual.bin"
    user_cat.write_bytes(cat_bytes_old)
    sel5 = select_effective_catalog(aa, explicit_catalog=user_cat, cache_roots=roots)
    assert sel5.catalog_source == CATALOG_SOURCE_USER
    assert sel5.catalog_path == user_cat


def test_resolve_bundle_sources_all_availabilities_and_discrepancies(tmp_path):
    cat = Catalog.read_bytes(_build_multi_source_catalog())
    sw = tmp_path / "StandaloneWindows64"
    sw.mkdir()
    (sw / "inst.bundle").write_bytes(b"UnityFS-inst")
    (sw / "zero1.bundle").write_bytes(b"UnityFS-z1")
    # zero2.bundle intentionally absent -> missing

    # Unity cache with MULTIPLE hash subdirectories under the same BundleName
    ucache = tmp_path / "unity_cache"
    (ucache / "bn_cache" / ("12" * 16)).mkdir(parents=True)
    (ucache / "bn_cache" / ("12" * 16) / "__data").write_bytes(b"UnityFS-old")
    (ucache / "bn_cache" / ("bb" * 16)).mkdir(parents=True)
    (ucache / "bn_cache" / ("bb" * 16) / "__data").write_bytes(b"UnityFS-match")

    fcache = tmp_path / "fetched"
    fcache.mkdir()
    (fcache / f"{'cc' * 16}.bundle").write_bytes(b"UnityFS-fetched")

    sound_dir = tmp_path / "Sound"
    sound_dir.mkdir()
    (sound_dir / sound_file_hash_name("Sound/SV0055.acb")).write_bytes(b"@UTF")

    # local_assets_list lists inst.bundle and snd.bundle (not on disk in sw/), omits nothing on disk
    list_raw = encrypt_local_assets_json(["inst.bundle", "snd.bundle"])
    list_file = tmp_path / "local_list.enc"
    list_file.write_bytes(list_raw)
    la = load_local_assets_list(raw_file=list_file)

    roots = CacheRoots(unity_cache_dirs=(ucache,), fetched_cache_dir=fcache)
    rep = resolve_bundle_sources(
        cat,
        bundles_dir=sw,
        cache_roots=roots,
        local_assets=la,
        sound_dir=sound_dir,
    )
    assert rep.routing_mode == "local_assets_list"
    assert rep.bundles["inst.bundle"].availability == AVAILABILITY_INSTALLED
    assert rep.bundles["cach.bundle"].availability == AVAILABILITY_CACHED
    assert rep.bundles["cach.bundle"].local_path == ucache / "bn_cache" / ("bb" * 16) / "__data"
    assert rep.bundles["ftch.bundle"].availability == AVAILABILITY_FETCHED
    assert rep.bundles["rem.bundle"].availability == AVAILABILITY_REMOTE_ONLY
    assert rep.bundles["snd.bundle"].availability == AVAILABILITY_INSTALLED
    assert rep.bundles["snd.bundle"].source_kind == "install"
    assert rep.bundles["snd.bundle"].local_path == sound_dir / sound_file_hash_name("Sound/SV0055.acb")
    assert rep.bundles["zero1.bundle"].availability == AVAILABILITY_INSTALLED
    assert rep.bundles["zero2.bundle"].availability == AVAILABILITY_MISSING

    # All-zero ABRO hashes produce DISTINCT bundle identities
    assert rep.bundles["zero1.bundle"].identity != rep.bundles["zero2.bundle"].identity

    # Discrepancy still records snd.bundle as listed_local_not_on_disk with matched Sound file
    assert len(rep.discrepancies) == 1
    d = rep.discrepancies[0]
    assert d.bundle_file == "snd.bundle"
    assert d.kind == "listed_local_not_on_disk"
    assert d.has_sound_file is True
    assert d.sound_address == "Sound/SV0055.acb"

    # Also verify bundle_sources.json report writer
    sel = select_effective_catalog(None, explicit_catalog=_write_tmp_cat(tmp_path))
    out_json = pathlib.Path(write_bundle_sources_report(sel, rep, tmp_path / "bundle_sources.json"))
    doc = json.loads(out_json.read_text(encoding="utf-8"))
    assert doc["format"] == "hbrip.catalog.bundle-sources"
    assert doc["routing"]["discrepancySummary"]["listedLocalMatchedSoundFile"] == 1


def test_resolve_bundle_sources_persistent_sound_is_cached_and_l1_skips_sound(tmp_path):
    from hbrip.index_db import AssetIndexDB

    raw = _build_multi_source_catalog()
    cat = Catalog.read_bytes(raw)
    sw = tmp_path / "StandaloneWindows64"
    sw.mkdir()
    psound = tmp_path / "persistent_sound"
    psound.mkdir()
    sound_hash = sound_file_hash_name("Sound/SV0055.acb")
    (psound / sound_hash).write_bytes(b"@UTF" + b"\x00" * 32)

    roots = CacheRoots(persistent_sound_dirs=(psound,))
    rep = resolve_bundle_sources(
        cat,
        bundles_dir=sw,
        cache_roots=roots,
        load_local_list=False,
    )
    assert rep.bundles["snd.bundle"].availability == AVAILABILITY_CACHED
    assert rep.bundles["snd.bundle"].source_kind == "cache"
    assert rep.bundles["snd.bundle"].local_path == psound / sound_hash
    assert rep.bundles["snd.bundle"].relative_path == f"persistent/Sound/{sound_hash}"

    # Verify ingest_l0 marks Sound-backed bundle as already indexed so L1 skips it
    sel = select_effective_catalog(None, explicit_catalog=_write_tmp_cat(tmp_path))
    with AssetIndexDB(tmp_path / "idx.sqlite") as db:
        db.ingest_l0(cat, sel, rep, installation_id="inst-sound-test")
        pending = db.pending_local_bundles(version_id=1)
        assert all(p.get("bundle_file") != "snd.bundle" for p in pending)


def _write_tmp_cat(tmp_path: pathlib.Path) -> pathlib.Path:
    p = tmp_path / "c.bin"
    p.write_bytes(_build_multi_source_catalog())
    return p


def test_discover_cache_roots_with_locallow_override(tmp_path):
    ll = tmp_path / "LocalLow"
    (ll / "Unity" / "wfs_HeavenBurnsRed").mkdir(parents=True)
    (ll / "wfs" / "HeavenBurnsRed" / "com.unity.addressables").mkdir(parents=True)
    (ll / "wfs" / "HeavenBurnsRed" / "Sound").mkdir(parents=True)
    roots = discover_cache_roots(auto_detect_windows=False, locallow_override=ll)
    assert ll / "Unity" / "wfs_HeavenBurnsRed" in roots.unity_cache_dirs
    assert ll / "wfs" / "HeavenBurnsRed" / "com.unity.addressables" in roots.remote_catalog_dirs
    assert ll / "wfs" / "HeavenBurnsRed" / "Sound" in roots.persistent_sound_dirs


_TEST_GAME = os.environ.get("HBRIP_TEST_GAME", "")


@pytest.mark.skipif(not _TEST_GAME or not os.path.isdir(_TEST_GAME), reason="HBRIP_TEST_GAME not set")
def test_real_local_assets_list_decrypts():
    res = load_local_assets_list(game_root=_TEST_GAME)
    assert res.available, res.error
    assert len(res.files) > 20_000
