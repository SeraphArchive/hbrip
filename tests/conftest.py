import hashlib, os, pathlib, struct, pytest
SAMPLES = pathlib.Path(os.environ.get("HBRIP_TEST_FIXTURES", pathlib.Path(__file__).parent / "fixtures"))


def sound_file_hash_name(address: str) -> str:
    return hashlib.md5(address.encode("utf-8")).hexdigest().upper()


class CatBuilder:
    """Minimal Addressables v2 binary catalog builder for synthetic Rust CLI tests."""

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

    def int_key(self, value: int):
        t = self.type_rec("mscorlib, Version=4.0.0.0", "System.Int32")
        obj = self.raw(struct.pack("<i", value))
        return self.raw(struct.pack("<II", t, obj))

    def bool_key(self, value: bool):
        t = self.type_rec("mscorlib, Version=4.0.0.0", "System.Boolean")
        obj = self.raw(struct.pack("<B", 1 if value else 0))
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
        struct.pack_into(
            "<iiIIIIII",
            self.buf,
            0,
            0x0DE38942,
            2,
            keys_off,
            id_off,
            0xFFFFFFFF,
            0xFFFFFFFF,
            0xFFFFFFFF,
            build_hash_off,
        )
        return bytes(self.buf)


def build_synthetic_catalog(bundles_spec, addrs_spec, bhash="bh1", extra_raw_kv=()):
    """Build synthetic catalog.bin from [(file, bname, hash_hex, size)] and [(key, [owner, dep...])]."""
    b = CatBuilder()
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
    for kind, val, dep_files in extra_raw_kv:
        deps_arr = b.u32arr([boffs[df] for df in dep_files])
        loc_off = b.location(str(val), str(val), bap, deps_off=deps_arr)
        if kind == "int":
            kv.append(b.int_key(val))
        elif kind == "bool":
            kv.append(b.bool_key(val))
        else:
            kv.append(b.string_key(str(val)))
        kv.append(b.u32arr([loc_off]))
    return b.finish(b.u32arr(kv), locator, bh)


@pytest.fixture(scope="session")
def samples():
    if not any(SAMPLES.glob("*/*.bundle")):
        pytest.skip(f"sample bundles not found at {SAMPLES}")
    return SAMPLES


@pytest.fixture
def tmp_out(tmp_path):
    return tmp_path / "out"


def export_bundle_via_worker(
    target,
    out_dir,
    *,
    dep_bundles=None,
    types=None,
    path_glob=None,
    path_set=None,
    mesh_format="glb",
):
    """Invoke the active UnityPy Worker `_handle_export` directly for bundle exporter tests.

    When `dep_bundles` is omitted (`None`), sibling `*.bundle` files in `target.parent`
    are automatically included so cross-bundle CAB dependency closures stay intact.
    """
    from backends.unitypy import worker

    target_p = pathlib.Path(target).resolve()
    out_p = pathlib.Path(out_dir).resolve()
    out_p.mkdir(parents=True, exist_ok=True)
    if dep_bundles is None:
        dep_bundles = sorted(target_p.parent.glob("*.bundle"))
    dep_list = [str(pathlib.Path(d).resolve()) for d in dep_bundles if pathlib.Path(d).resolve() != target_p]

    guard = worker.PathGuard()
    roots = {str(target_p.parent), str(out_p)}
    for d in dep_list:
        roots.add(str(pathlib.Path(d).parent))
    guard.set_roots(sorted(roots))
    guard.set_writable_roots([str(out_p)])
    cache = worker.BoundedEnvCache()

    params = {
        "target_bundle": str(target_p),
        "dep_bundles": dep_list,
        "staging_dir": str(out_p),
        "types": sorted(types) if types is not None else None,
        "path_glob": path_glob,
        "path_set": sorted(path_set) if path_set is not None else None,
        "mesh_format": mesh_format,
        "raw_only": False,
        "allow_raw_fallback": False,
    }
    resp = worker._handle_export(params, guard, cache)
    return resp["exported_files"]
