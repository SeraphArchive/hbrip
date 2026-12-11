import os
import pathlib
import struct
import pytest
from hbrip.catalog import _Reader


def _buf_with_basic_string(s: bytes):
    # layout: [len:i32][bytes...]; the string offset points AT the bytes (len is at off-4)
    return struct.pack("<i", len(s)) + s


def test_read_basic_ascii_string():
    body = _buf_with_basic_string(b"Assets/Foo.prefab")
    r = _Reader(body)
    # data starts at offset 4 (after the length prefix)
    assert r.read_encoded_string(4) == "Assets/Foo.prefab"


def test_read_basic_unicode_string():
    s = "ハロー".encode("utf-16-le")
    body = struct.pack("<i", len(s)) + s
    r = _Reader(body)
    # high bit 0x80000000 marks UTF-16LE
    assert r.read_encoded_string(0x80000000 | 4) == "ハロー"


def test_read_offset_array():
    elems = [0x11, 0x22, 0x33]
    body = struct.pack("<i", len(elems) * 4) + b"".join(struct.pack("<I", e) for e in elems)
    r = _Reader(body)
    assert r.read_offset_array(4) == elems


def test_encoded_string_none_sentinel():
    r = _Reader(b"\x00\x00\x00\x00")
    assert r.read_encoded_string(0xFFFFFFFF) is None


def test_offset_array_none_sentinel():
    r = _Reader(b"\x00\x00\x00\x00")
    assert r.read_offset_array(0xFFFFFFFF) == []


def test_encoded_string_cache_returns_same():
    body = _buf_with_basic_string(b"X")
    r = _Reader(body)
    first = r.read_encoded_string(4)
    assert first == "X"
    assert r.read_encoded_string(4) == "X"  # cached path


# ---- header + SerializedType + DecodeV2 ----

# real catalog.bin first 32 bytes (header), captured from the game install
_REAL_HEADER = bytes.fromhex(
    "4289e30d" "02000000" "24000000" "e8b21a00"
    "2fb41a00" "9eb41a00" "21b61a00" "35b61a00"
)


def test_header_matches_known_magic():
    from hbrip.catalog import _Reader as R, _read_header
    h = _read_header(R(_REAL_HEADER))
    assert h["magic"] == 0x0DE38942
    assert h["version"] == 2
    assert h["keys_off"] == 0x24
    assert h["build_hash_off"] == 0x1AB635


class _Heap:
    """Minimal builder for synthetic catalog records."""

    def __init__(self):
        self.buf = bytearray(b"\x00\x00\x00\x00")  # pad so no useful offset is 0

    def string(self, s, unicode=False):
        enc = s.encode("utf-16-le" if unicode else "ascii")
        self.buf.extend(struct.pack("<i", len(enc)))
        off = len(self.buf)
        self.buf.extend(enc)
        return off

    def type_record(self, asm, cls):
        asm_off = self.string(asm)
        cls_off = self.string(cls)
        off = len(self.buf)
        self.buf.extend(struct.pack("<II", asm_off, cls_off))
        return off

    def raw(self, b):
        off = len(self.buf)
        self.buf.extend(b)
        return off

    def reader(self):
        return _Reader(bytes(self.buf))


def test_decode_v2_string():
    from hbrip.catalog import _decode_v2
    h = _Heap()
    type_off = h.type_record("mscorlib, Version=4.0.0.0", "System.String")
    val_off = h.string("Assets/Key.prefab")
    obj_off = h.raw(struct.pack("<I", val_off) + "/".encode("utf-16-le"))
    dec_off = h.raw(struct.pack("<II", type_off, obj_off))
    assert _decode_v2(h.reader(), dec_off) == "Assets/Key.prefab"


def test_decode_v2_int():
    from hbrip.catalog import _decode_v2
    h = _Heap()
    type_off = h.type_record("mscorlib, Version=4.0.0.0", "System.Int32")
    obj_off = h.raw(struct.pack("<i", 42))
    dec_off = h.raw(struct.pack("<II", type_off, obj_off))
    assert _decode_v2(h.reader(), dec_off) == 42


def test_decode_v2_default_is_none_offset():
    from hbrip.catalog import _decode_v2, _U32_MAX
    h = _Heap()
    type_off = h.type_record("mscorlib, Version=4.0.0.0", "System.String")
    dec_off = h.raw(struct.pack("<II", type_off, _U32_MAX))  # default object
    assert _decode_v2(h.reader(), dec_off) is None


def test_read_type_matchname():
    from hbrip.catalog import _read_type
    h = _Heap()
    type_off = h.type_record("UnityEngine.CoreModule, Version=0.0.0.0", "UnityEngine.Hash128")
    assert _read_type(h.reader(), type_off) == "UnityEngine.CoreModule; UnityEngine.Hash128"


# ---- ResourceLocation + ABRO + read_binary ----

class _CatBuilder:
    """Builds a minimal but format-valid catalog.bin in memory. Offsets point
    backward, so records are emitted after the strings/records they reference;
    the 32-byte header is reserved up front and patched in finish()."""

    def __init__(self):
        self.buf = bytearray(b"\x00" * 32)  # header reserved (bytes 0..31)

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

    def abro(self, bundle_name, crc=0, size=0):
        h = self.raw(struct.pack("<IIII", 1, 2, 3, 4))  # 16-byte content hash
        bn = self.s(bundle_name)
        st = self.raw(struct.pack("<IIIII", h, bn, crc, size, 0xFFFFFFFF))
        t = self.type_rec(
            "Unity.ResourceManager, Version=0.0.0.0",
            "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleRequestOptions",
        )
        return self.raw(struct.pack("<II", t, st))

    def location(self, primary, internal, provider, deps_off=0xFFFFFFFF,
                 data_off=0xFFFFFFFF, type_off=None):
        if type_off is None:
            type_off = self.type_rec("UnityEngine.CoreModule, Version=0.0.0.0", "UnityEngine.GameObject")
        pk, iid, pid = self.s(primary), self.s(internal), self.s(provider)
        return self.raw(struct.pack("<IIIIiII", pk, iid, pid, deps_off, 0, data_off, type_off))

    def finish(self, keys_off, id_off, build_hash_off):
        struct.pack_into("<iiIIIIII", self.buf, 0, 0x0DE38942, 2, keys_off, id_off,
                         0xFFFFFFFF, 0xFFFFFFFF, 0xFFFFFFFF, build_hash_off)
        return bytes(self.buf)


def _build_minimal_catalog():
    b = _CatBuilder()
    locator = b.s("catalog")
    bhash = b.s("buildhash")
    abro = b.abro("abc.bundle")
    bundle_loc = b.location(
        "abc.bundle", "{RT}/StandaloneWindows64/abc.bundle",
        "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleProvider",
        deps_off=0xFFFFFFFF, data_off=abro,
    )
    deps = b.u32arr([bundle_loc])
    asset_loc = b.location(
        "Assets/X.prefab", "0#/x.bundle",
        "UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider",
        deps_off=deps, data_off=0xFFFFFFFF,
    )
    key = b.string_key("Assets/X.prefab")
    loclist = b.u32arr([asset_loc])
    keys_off = b.u32arr([key, loclist])
    return b.finish(keys_off, locator, bhash)


def test_read_binary_minimal_resource(tmp_path):
    from hbrip.catalog import Catalog
    p = tmp_path / "catalog.bin"
    p.write_bytes(_build_minimal_catalog())
    cat = Catalog.read_binary(str(p))
    assert cat.locator_id == "catalog"
    assert cat.build_result_hash == "buildhash"
    locs = cat.resources["Assets/X.prefab"]
    assert len(locs) == 1
    assert locs[0].internal_id == "0#/x.bundle"
    assert locs[0].provider.endswith("BundledAssetProvider")
    dep = locs[0].dependencies[0]
    assert dep.internal_id.endswith("abc.bundle")
    assert dep.data["bundle_name"] == "abc.bundle"
    assert dep.provider.endswith("AssetBundleProvider")


# ---- derived maps + internal-id basename ----

def test_internal_id_basename():
    from hbrip.catalog import internal_id_basename
    assert internal_id_basename("{RT}/StandaloneWindows64/abc.bundle") == "abc.bundle"
    assert internal_id_basename("a/b/c.bundle?v=1") == "c.bundle"
    assert internal_id_basename("plain.bundle") == "plain.bundle"
    assert internal_id_basename(r"a\b\d.bundle") == "d.bundle"


def test_derived_maps_minimal(tmp_path):
    from hbrip.catalog import Catalog
    p = tmp_path / "catalog.bin"
    p.write_bytes(_build_minimal_catalog())
    cat = Catalog.read_binary(str(p))
    assert cat.bundle_deps() == {"abc.bundle": []}
    assert cat.address_to_bundles() == {"Assets/X.prefab": ["abc.bundle"]}
    assert set(cat.bundle_locations()) == {"abc.bundle"}


def _build_two_bundle_catalog():
    """One asset whose ordered dependency bundles are [owner a, dep b]."""
    b = _CatBuilder()
    locator = b.s("catalog")
    abp = "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleProvider"
    bundle_a = b.location("a", "{RT}/StandaloneWindows64/a.bundle", abp)
    bundle_b = b.location("b", "{RT}/StandaloneWindows64/b.bundle", abp)
    deps = b.u32arr([bundle_a, bundle_b])
    asset = b.location(
        "Assets/Y.prefab", "Assets/Y.prefab",
        "UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider",
        deps_off=deps,
    )
    key = b.string_key("Assets/Y.prefab")
    loclist = b.u32arr([asset])
    keys_off = b.u32arr([key, loclist])
    return b.finish(keys_off, locator, 0xFFFFFFFF)


def test_bundle_deps_owner_first(tmp_path):
    from hbrip.catalog import Catalog
    p = tmp_path / "catalog.bin"
    p.write_bytes(_build_two_bundle_catalog())
    cat = Catalog.read_binary(str(p))
    # owner = deps[0]; its dependencies = deps[1:]
    assert cat.bundle_deps()["a.bundle"] == ["b.bundle"]
    assert cat.address_to_bundles()["Assets/Y.prefab"] == ["a.bundle", "b.bundle"]
    assert set(cat.bundle_locations()) == {"a.bundle", "b.bundle"}


# ---- validation against the real catalog.bin (read-only, gated) ----

_AA = os.environ.get("HBRIP_TEST_AA", "")


@pytest.mark.skipif(not _AA or not os.path.exists(os.path.join(_AA, "catalog.bin")),
                    reason="HBR game install not present")
def test_real_catalog_invariants():
    from hbrip.catalog import Catalog
    cat = Catalog.read_binary(os.path.join(_AA, "catalog.bin"))
    assert cat.locator_id == "AddressablesMainContentCatalog"
    assert len(cat.resources) > 100_000
    bl = cat.bundle_locations()
    on_disk = {p.name for p in pathlib.Path(_AA, "StandaloneWindows64").glob("*.bundle")}
    assert on_disk and on_disk <= set(bl)            # every on-disk bundle is in the catalog
    deps = cat.bundle_deps()
    assert sum(1 for v in deps.values() if v) > 1000  # real bundle->bundle edges exist
    a2b = cat.address_to_bundles()
    assert any(b in on_disk for bs in a2b.values() for b in bs)


# ---- catalog.sqlite builder + manifests ----

def test_build_catalog_db_and_manifest(tmp_path):
    import json
    import sqlite3
    from hbrip.catalog import Catalog, build_catalog_db, write_manifest
    binp = tmp_path / "catalog.bin"
    binp.write_bytes(_build_two_bundle_catalog())
    cat = Catalog.read_binary(str(binp))

    db = tmp_path / "catalog.sqlite"
    build_catalog_db(cat, str(db))
    con = sqlite3.connect(str(db))
    addr_rows = con.execute("SELECT key, bundle FROM address").fetchall()
    # address stores the OWNER bundle only (deps[0]); the dep bundle is reached
    # via bundle_dep, not duplicated per address.
    assert ("Assets/Y.prefab", "a.bundle") in addr_rows
    assert ("Assets/Y.prefab", "b.bundle") not in addr_rows
    assert ("a.bundle", "b.bundle") in con.execute(
        "SELECT bundle, dep_bundle FROM bundle_dep").fetchall()
    con.close()

    mdir = write_manifest(cat, tmp_path / "catalog")
    cj = json.loads((tmp_path / "catalog" / "catalog.json").read_text(encoding="utf-8"))
    assert "a.bundle" in cj["bundles"]
    bd = json.loads((tmp_path / "catalog" / "bundle_deps.json").read_text(encoding="utf-8"))
    assert bd["a.bundle"] == ["b.bundle"]
    assert "Assets/Y.prefab" in (tmp_path / "catalog" / "addresses.tsv").read_text(encoding="utf-8")


def test_build_catalog_db_hash_gate_skips_rebuild(tmp_path):
    from hbrip.catalog import Catalog, build_catalog_db
    import sqlite3
    binp = tmp_path / "catalog.bin"
    binp.write_bytes(_build_two_bundle_catalog())
    cat = Catalog.read_binary(str(binp))
    db = tmp_path / "catalog.sqlite"
    build_catalog_db(cat, str(db), catalog_hash="v1")
    con = sqlite3.connect(str(db))
    con.execute("INSERT INTO address VALUES('sentinel', 'z.bundle')")
    con.commit()
    con.close()
    # same hash -> no rebuild -> sentinel survives
    build_catalog_db(cat, str(db), catalog_hash="v1")
    con = sqlite3.connect(str(db))
    n = con.execute("SELECT COUNT(*) FROM address WHERE key='sentinel'").fetchone()[0]
    con.close()
    assert n == 1


def test_load_dep_map_and_bundle_deps_for(tmp_path):
    from hbrip.catalog import Catalog, build_catalog_db, load_dep_map, bundle_deps_for
    binp = tmp_path / "catalog.bin"
    binp.write_bytes(_build_two_bundle_catalog())
    cat = Catalog.read_binary(str(binp))
    db = tmp_path / "c.sqlite"
    build_catalog_db(cat, str(db))
    assert load_dep_map(str(db)) == {"a.bundle": ["b.bundle"]}
    assert bundle_deps_for(str(db), "a.bundle") == ["b.bundle"]
    assert bundle_deps_for(str(db), "missing.bundle") == []


def test_bundles_for_addresses(tmp_path):
    from hbrip.catalog import Catalog, build_catalog_db, bundles_for_addresses
    binp = tmp_path / "catalog.bin"
    binp.write_bytes(_build_two_bundle_catalog())
    cat = Catalog.read_binary(str(binp))
    db = tmp_path / "c.sqlite"
    build_catalog_db(cat, str(db))
    bdir = tmp_path / "sw"
    bdir.mkdir()
    for n in ("a.bundle", "b.bundle"):
        (bdir / n).write_bytes(b"x")
    # owner (a) + its flattened dep closure (b)
    got = bundles_for_addresses(str(db), str(bdir), keys=["Assets/Y.prefab"])
    assert sorted(pathlib.Path(p).name for p in got) == ["a.bundle", "b.bundle"]
    # glob over addresses
    got2 = bundles_for_addresses(str(db), str(bdir), glob="Assets/*")
    assert {pathlib.Path(p).name for p in got2} == {"a.bundle", "b.bundle"}
    # bundles not present on disk are skipped
    (bdir / "b.bundle").unlink()
    got3 = bundles_for_addresses(str(db), str(bdir), keys=["Assets/Y.prefab"])
    assert [pathlib.Path(p).name for p in got3] == ["a.bundle"]


def test_cmd_catalog_cli(tmp_path):
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    (aa / "catalog.bin").write_bytes(_build_two_bundle_catalog())
    out = tmp_path / "out"
    rc = main(["catalog", "--aa", str(aa), "--out", str(out)])
    assert rc == 0
    assert (out / "catalog" / "catalog.json").exists()
    assert (out / "catalog" / "addresses.tsv").exists()
    assert (out / ".hbrip" / "asset_index.sqlite").exists()


# ---- asset(path,type,bundle) table + bundles_for_paths resolver ----

def test_asset_locations_and_table(tmp_path):
    import sqlite3
    from hbrip.catalog import Catalog, build_catalog_db
    binp = tmp_path / "catalog.bin"
    binp.write_bytes(_build_two_bundle_catalog())
    cat = Catalog.read_binary(str(binp))
    # internal_id path -> (type, owner). Y.prefab's owner is a.bundle (deps[0]).
    al = cat.asset_locations()
    assert al["Assets/Y.prefab"][1] == "a.bundle"
    db = tmp_path / "catalog.sqlite"
    build_catalog_db(cat, str(db))
    con = sqlite3.connect(str(db))
    rows = con.execute("SELECT path, bundle FROM asset").fetchall()
    con.close()
    assert ("Assets/Y.prefab", "a.bundle") in rows


def test_bundles_for_paths_with_closure(tmp_path):
    from hbrip.catalog import Catalog, build_catalog_db, bundles_for_paths
    binp = tmp_path / "catalog.bin"
    binp.write_bytes(_build_two_bundle_catalog())
    cat = Catalog.read_binary(str(binp))
    db = tmp_path / "catalog.sqlite"
    build_catalog_db(cat, str(db))
    bdir = tmp_path / "sw"; bdir.mkdir()
    for n in ("a.bundle", "b.bundle"):
        (bdir / n).write_bytes(b"x")
    rules = [("assets/y.*", ())]
    targets, bundles = bundles_for_paths(str(db), str(bdir), rules)
    assert targets == {"Assets/Y.prefab"}
    # owner a.bundle + its dep closure b.bundle, both on disk
    assert sorted(pathlib.Path(p).name for p in bundles) == ["a.bundle", "b.bundle"]
    # exclude knocks the only match out -> nothing
    t2, b2 = bundles_for_paths(str(db), str(bdir), [("assets/*", ("assets/y.*",))])
    assert t2 == set() and b2 == []
