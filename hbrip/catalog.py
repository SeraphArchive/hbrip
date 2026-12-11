"""Pure-Python reader for the Unity Addressables binary content catalog
(``catalog.bin``, ``BinaryStorageBuffer`` format, magic ``0x0DE38942``).

Mirrors the *read* path of nesrak1/AddressablesTools (reference checkout under
``_ref/AddressablesTools``): ``Binary/CatalogBinaryReader.cs``,
``Binary/ContentCatalogDataBinaryHeader.cs``,
``Catalog/{ContentCatalogData,ResourceLocation,SerializedObjectDecoder,SerializedType}.cs``,
``Classes/AssetBundleRequestOptions.cs``. We only ever read (never write) the
catalog, so the Encode/Write paths are intentionally omitted.

All integers are little-endian.
"""
from __future__ import annotations

import hashlib
import json
import pathlib
import sqlite3
import struct
from dataclasses import dataclass, field

_U32_MAX = 0xFFFFFFFF


class _Reader:
    """Random-access reader over the catalog byte buffer with the offset->object
    cache that the format relies on (encoded strings and offset arrays are
    referenced by offset from many places and must decode identically/once)."""

    def __init__(self, data: bytes, version: int = 2):
        self.d = data
        self.version = version
        self._cache: dict[tuple[int, str], object] = {}

    # --- fixed-width scalar reads ---
    def u32(self, pos: int) -> int:
        return struct.unpack_from("<I", self.d, pos)[0]

    def i32(self, pos: int) -> int:
        return struct.unpack_from("<i", self.d, pos)[0]

    def u16(self, pos: int) -> int:
        return struct.unpack_from("<H", self.d, pos)[0]

    def i16(self, pos: int) -> int:
        return struct.unpack_from("<h", self.d, pos)[0]

    def i64(self, pos: int) -> int:
        return struct.unpack_from("<q", self.d, pos)[0]

    def u8(self, pos: int) -> int:
        return self.d[pos]

    def char(self, pos: int) -> str:
        """A C# ``BinaryReader.ReadChar`` -- one UTF-16LE code unit (2 bytes)."""
        return chr(self.u16(pos))

    # --- strings (CatalogBinaryReader.ReadEncodedString) ---
    def _basic_string(self, off: int, unicode: bool) -> str:
        length = struct.unpack_from("<i", self.d, off - 4)[0]
        raw = self.d[off:off + length]
        return raw.decode("utf-16-le" if unicode else "ascii", "surrogatepass")

    def _dynamic_string(self, off: int, unicode: bool, sep: str) -> str:
        parts: list[str] = []
        pos = off
        while True:
            part_off = self.u32(pos)
            next_off = self.u32(pos + 4)
            parts.append(self.read_encoded_string(part_off))  # nested part, no sep
            if next_off == _U32_MAX:
                break
            pos = next_off
        if len(parts) == 1:
            return parts[0]
        return sep.join(reversed(parts) if self.version > 1 else parts)

    def read_encoded_string(self, enc_off: int, sep: str = "\0") -> str | None:
        if enc_off == _U32_MAX:
            return None
        cache_key = (enc_off, sep)
        if cache_key in self._cache:
            return self._cache[cache_key]
        unicode = (enc_off & 0x80000000) != 0
        dynamic = (enc_off & 0x40000000) != 0 and sep != "\0"
        off = enc_off & 0x3FFFFFFF
        val = (self._dynamic_string(off, unicode, sep) if dynamic
               else self._basic_string(off, unicode))
        self._cache[cache_key] = val
        return val

    # --- offset arrays (CatalogBinaryReader.ReadOffsetArray) ---
    def read_offset_array(self, enc_off: int) -> list[int]:
        if enc_off == _U32_MAX:
            return []
        byte_size = struct.unpack_from("<i", self.d, enc_off - 4)[0]
        if byte_size % 4 != 0:
            raise ValueError("offset array byte-size is not a multiple of 4")
        return [self.u32(enc_off + 4 * i) for i in range(byte_size // 4)]


# --- header (ContentCatalogDataBinaryHeader.Read) ---
def _read_header(r: _Reader) -> dict:
    h = {"magic": r.i32(0), "version": r.i32(4)}
    if h["magic"] != 0x0DE38942:
        raise ValueError(f"unexpected catalog magic 0x{h['magic'] & 0xFFFFFFFF:08x}")
    if h["version"] not in (1, 2):
        raise ValueError(f"unsupported catalog version {h['version']}")
    r.version = h["version"]
    h["keys_off"] = r.u32(8)
    h["id_off"] = r.u32(12)
    h["instance_off"] = r.u32(16)
    h["scene_off"] = r.u32(20)
    h["init_off"] = r.u32(24)
    # v1.21.18 lacks BuildResultHash (KeysOffset sits right after at 0x20);
    # every other version stores the offset at 0x1C.
    h["build_hash_off"] = (_U32_MAX if (h["version"] == 1 and h["keys_off"] == 0x20)
                           else r.u32(28))
    return h


# --- SerializedType match names (SerializedObjectDecoder constants) ---
_INT = "mscorlib; System.Int32"
_LONG = "mscorlib; System.Int64"
_BOOL = "mscorlib; System.Boolean"
_STR = "mscorlib; System.String"
_HASH = "UnityEngine.CoreModule; UnityEngine.Hash128"
_ABRO = ("Unity.ResourceManager; "
         "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleRequestOptions")


def _read_type(r: _Reader, off: int) -> str:
    """SerializedType.GetMatchName(): '<short-assembly>; <class>' (sep '.')."""
    asm = r.read_encoded_string(r.u32(off), ".")
    cls = r.read_encoded_string(r.u32(off + 4), ".")
    short = asm.split(",")[0] if asm and "," in asm else (asm or "")
    return f"{short}; {cls}"


def _decode_v2(r: _Reader, off: int):
    """SerializedObjectDecoder.DecodeV2: returns str | int | bool | Hash128-tuple
    | ('ABRO', obj_off) | None. ABRO blobs are returned as a sentinel for the
    caller (ResourceLocation) to expand, avoiding an import cycle."""
    if off == _U32_MAX:
        return None
    type_name_off = r.u32(off)
    obj_off = r.u32(off + 4)
    match = _read_type(r, type_name_off)
    default = obj_off == _U32_MAX
    if match == _STR:
        if default:
            return None
        s_off = r.u32(obj_off)
        sep = r.char(obj_off + 4)
        return r.read_encoded_string(s_off, sep)
    if match == _INT:
        return 0 if default else r.i32(obj_off)
    if match == _LONG:
        return 0 if default else r.i64(obj_off)
    if match == _BOOL:
        return False if default else bool(r.u8(obj_off))
    if match == _HASH:
        return None if default else tuple(r.u32(obj_off + 4 * i) for i in range(4))
    if match == _ABRO:
        return None if default else ("ABRO", obj_off)
    raise NotImplementedError(f"catalog: unsupported decode type {match!r}")


# --- AssetBundleRequestOptions.Read (the bundle Data blob) ---
def _read_abro(r: _Reader, off: int) -> dict:
    hash_off = r.u32(off)
    bn_off = r.u32(off + 4)
    crc = r.u32(off + 8)
    size = r.u32(off + 12)
    # off+16 is commonInfoOff (timeout/retry/flags) -- not needed; skipped.
    h = struct.pack("<IIII", r.u32(hash_off), r.u32(hash_off + 4),
                    r.u32(hash_off + 8), r.u32(hash_off + 12)).hex()
    return {"hash": h, "bundle_name": r.read_encoded_string(bn_off, "_"),
            "crc": crc, "bundle_size": size}


@dataclass
class Location:
    """One ResourceLocation: where/how a key's content loads. For a bundle
    location ``data`` is the AssetBundleRequestOptions dict (carrying the
    canonical ``bundle_name``); ``dependencies`` are the bundle locations this
    location needs."""
    primary_key: str | None
    internal_id: str | None
    provider: str | None
    dependencies: list["Location"]
    dep_hash: int
    data: dict | None
    type_name: str | None


def internal_id_basename(internal_id: str) -> str:
    """The on-disk filename component of a location's InternalId: strip any
    ``?query``, then take the last path segment (handles ``/`` and ``\\``)."""
    s = internal_id.split("?", 1)[0]
    s = s.rsplit("/", 1)[-1]
    s = s.rsplit("\\", 1)[-1]
    return s


def _is_bundle_location(loc: "Location") -> bool:
    return (loc.provider or "").endswith("AssetBundleProvider") or (
        isinstance(loc.data, dict) and "bundle_name" in loc.data)


def _bundle_file(loc: "Location") -> str | None:
    """On-disk bundle filename for a bundle location. Prefers the InternalId
    basename (content-hash-named local bundles match the files on disk);
    falls back to the AssetBundleRequestOptions BundleName."""
    if loc.internal_id:
        return internal_id_basename(loc.internal_id)
    if isinstance(loc.data, dict):
        return loc.data.get("bundle_name")
    return None


def dependency_bundle_files(loc: "Location") -> list[str]:
    """Ordered bundle files among a location's dependencies (its load set)."""
    return [f for f in (_bundle_file(d) for d in loc.dependencies
                        if _is_bundle_location(d)) if f]


def owner_bundle(loc: "Location") -> str | None:
    """The location's owning bundle file: its first dependency bundle, or the
    location's own bundle when it is a bundle entry. ``None`` means no owner
    could be resolved from the catalog; callers must retain that location."""
    deps = dependency_bundle_files(loc)
    if deps:
        return deps[0]
    return _bundle_file(loc) if _is_bundle_location(loc) else None


def _read_location(r: _Reader, off: int, cache: dict) -> Location:
    """ResourceLocation.Read. ``cache`` (offset -> Location) dedups shared
    dependency locations and breaks cycles."""
    if off in cache:
        return cache[off]
    loc = Location(None, None, None, [], 0, None, None)
    cache[off] = loc  # register before recursing so cycles resolve to this node
    pk = r.u32(off)
    iid = r.u32(off + 4)
    pid = r.u32(off + 8)
    deps_off = r.u32(off + 12)
    dep_hash = r.i32(off + 16)
    data_off = r.u32(off + 20)
    type_off = r.u32(off + 24)
    loc.primary_key = r.read_encoded_string(pk, "/")
    loc.internal_id = r.read_encoded_string(iid, "/")
    loc.provider = r.read_encoded_string(pid, ".")
    loc.dependencies = [_read_location(r, o, cache) for o in r.read_offset_array(deps_off)]
    loc.dep_hash = dep_hash
    d = _decode_v2(r, data_off)
    if isinstance(d, tuple) and d and d[0] == "ABRO":
        d = _read_abro(r, d[1])
    loc.data = d if isinstance(d, dict) else None
    loc.type_name = _read_type(r, type_off) if type_off != _U32_MAX else None
    return loc


@dataclass
class Catalog:
    locator_id: str | None
    build_result_hash: str | None
    resources: dict = field(default_factory=dict)  # key -> [Location]
    catalog_sha256: str | None = None  # SHA-256 of the exact catalog.bin bytes parsed
    # Decoded keys that occurred more than once in the key list, in encounter
    # order. ``resources`` keeps its existing last-wins assignment (default
    # extraction is unchanged); this list exists so an opt-in consumer can
    # refuse a view it cannot represent without loss.
    key_collisions: list = field(default_factory=list)

    @classmethod
    def read_binary(cls, path) -> "Catalog":
        with open(path, "rb") as f:
            data = f.read()
        return cls.read_bytes(data)

    @classmethod
    def read_bytes(cls, data: bytes) -> "Catalog":
        r = _Reader(data)
        h = _read_header(r)
        locator = r.read_encoded_string(h["id_off"])
        build_hash = r.read_encoded_string(h["build_hash_off"])
        resources: dict = {}
        key_collisions: list = []
        loc_cache: dict = {}
        kl = r.read_offset_array(h["keys_off"])
        for i in range(0, len(kl), 2):
            key = _decode_v2(r, kl[i])
            locs = [_read_location(r, o, loc_cache) for o in r.read_offset_array(kl[i + 1])]
            # Dict membership is the right test: Python-equal keys collide here
            # even with different decoded types (True and 1), and the assignment
            # below discards the earlier location list. Record the key so the
            # loss is visible; do not change what ``resources`` contains.
            if key in resources:
                key_collisions.append(key)
            resources[key] = locs
        # The digest covers the same bytes the parser consumed above: it measures
        # the catalog input, not the bundles the catalog points at.
        return cls(locator, build_hash, resources, hashlib.sha256(data).hexdigest(),
                   key_collisions)

    # --- derived views ---
    def bundle_locations(self) -> dict[str, "Location"]:
        """On-disk bundle filename -> its (first-seen) bundle Location."""
        out: dict[str, Location] = {}
        seen: set[int] = set()
        for locs in self.resources.values():
            for loc in locs:
                _collect_bundle_locs(loc, out, seen)
        return out

    def bundle_deps(self) -> dict[str, list[str]]:
        """Bundle file -> list of dependency bundle files.

        Addressables does not store bundle->bundle edges on bundle locations
        (those carry no dependencies). The real closure lives on each *asset*
        location, whose ordered dependency-bundle list is ``[owning_bundle,
        *dependency_bundles]``. We aggregate those per owner."""
        out: dict[str, list[str]] = {}
        seen_sets: dict[str, set[str]] = {}
        for locs in self.resources.values():
            for loc in locs:
                db = [f for f in (_bundle_file(d) for d in loc.dependencies
                                  if _is_bundle_location(d)) if f]
                if not db:
                    continue
                owner = db[0]
                out_list = out.setdefault(owner, [])
                seen = seen_sets.setdefault(owner, set())
                for dep in db[1:]:
                    if dep != owner and dep not in seen:
                        seen.add(dep)
                        out_list.append(dep)
        return out

    def address_to_bundles(self) -> dict[str, list[str]]:
        """String address/label -> bundle files it (transitively at one hop)
        resolves to: the bundle locations among its locations and their direct
        dependencies."""
        out: dict[str, list[str]] = {}
        for key, locs in self.resources.items():
            if not isinstance(key, str):
                continue
            bundles: list[str] = []
            seen: set[str] = set()
            for loc in locs:
                if _is_bundle_location(loc):
                    bf = _bundle_file(loc)
                    if bf and bf not in seen:
                        seen.add(bf)
                        bundles.append(bf)
                for c in loc.dependencies:
                    if _is_bundle_location(c):
                        bf = _bundle_file(c)
                        if bf and bf not in seen:
                            seen.add(bf)
                            bundles.append(bf)
            if bundles:
                out[key] = bundles
        return out

    def address_owner_bundles(self) -> dict[str, list[str]]:
        """Address -> its owning bundle file(s): ``deps[0]`` of each location
        (or the bundle itself for a bundle-keyed entry). The *full* load set is
        an owner plus its :meth:`bundle_deps` closure -- storing only the owner
        keeps the index ~one row per address instead of one per dependency
        bundle (the asset dependency lists are the pre-flattened closure, ~30
        bundles each)."""
        out: dict[str, list[str]] = {}
        for key, locs in self.resources.items():
            if not isinstance(key, str):
                continue
            owners: list[str] = []
            seen: set[str] = set()
            for loc in locs:
                owner = None
                for d in loc.dependencies:
                    if _is_bundle_location(d):
                        owner = _bundle_file(d)
                        if owner:
                            break
                if owner is None and _is_bundle_location(loc):
                    owner = _bundle_file(loc)
                if owner and owner not in seen:
                    seen.add(owner)
                    owners.append(owner)
            if owners:
                out[key] = owners
        return out

    def asset_locations(self) -> dict[str, tuple]:
        """internal_id path -> (type_name, owner_bundle_basename), deduped.
        owner = deps[0] basename (the asset's owning bundle). Carries the full
        Assets/... path even when the addressable key is a GUID/simplified
        name/label (first-seen path wins)."""
        out: dict[str, tuple] = {}
        for locs in self.resources.values():
            for loc in locs:
                if _is_bundle_location(loc):
                    continue
                iid = loc.internal_id
                if not iid or iid in out:
                    continue
                db = [f for f in (_bundle_file(d) for d in loc.dependencies
                                  if _is_bundle_location(d)) if f]
                owner = db[0] if db else None
                if owner:
                    out[iid] = (loc.type_name, owner)
        return out


def _collect_bundle_locs(loc: "Location", out: dict, seen: set | None = None) -> None:
    seen = set() if seen is None else seen
    if id(loc) in seen:
        return
    seen.add(id(loc))
    if _is_bundle_location(loc):
        f = _bundle_file(loc)
        if f:
            out.setdefault(f, loc)
    for d in loc.dependencies:
        _collect_bundle_locs(d, out, seen)


def _address_provider_type(cat: "Catalog") -> dict[str, tuple]:
    """address -> (provider, type_name) from its first non-bundle location."""
    out: dict[str, tuple] = {}
    for key, locs in cat.resources.items():
        if not isinstance(key, str):
            continue
        for loc in locs:
            if not _is_bundle_location(loc):
                out[key] = (loc.provider, loc.type_name)
                break
    return out


_CATALOG_SCHEMA = """
CREATE TABLE IF NOT EXISTS address(key TEXT, bundle TEXT);
CREATE TABLE IF NOT EXISTS bundle_dep(bundle TEXT, dep_bundle TEXT);
CREATE TABLE IF NOT EXISTS asset(path TEXT, type TEXT, bundle TEXT);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
CREATE INDEX IF NOT EXISTS address_key ON address(key);
CREATE INDEX IF NOT EXISTS address_bundle ON address(bundle);
CREATE INDEX IF NOT EXISTS bundle_dep_b ON bundle_dep(bundle);
CREATE INDEX IF NOT EXISTS asset_path ON asset(path);
"""


def build_catalog_db(cat: "Catalog", db_path, catalog_hash=None) -> None:
    """Persist ``address`` (key->provider/type/bundle) and ``bundle_dep``
    (bundle->dep_bundle) for O(1) lookup by the extractor. Content-hash gated
    like :func:`hbrip.index.build_index` so re-runs on an unchanged catalog are
    cheap and resumable."""
    con = sqlite3.connect(str(db_path))
    try:
        con.executescript(_CATALOG_SCHEMA)
        row = con.execute("SELECT value FROM meta WHERE key='catalog_hash'").fetchone()
        stored = row[0] if row else None
        already = con.execute("SELECT COUNT(*) FROM address").fetchone()[0]
        if already and catalog_hash is not None and stored == catalog_hash:
            return  # already built for this content version
        con.execute("DELETE FROM address")
        con.execute("DELETE FROM bundle_dep")
        con.execute("DELETE FROM asset")
        owners = cat.address_owner_bundles()
        # The extractor only needs key -> owner bundle; provider/type live in the
        # human-readable manifest (TSV), not the DB, to keep it small.
        addr_rows = [(key, bnd) for key, bundles in owners.items() for bnd in bundles]
        con.executemany("INSERT INTO address VALUES(?,?)", addr_rows)
        dep_rows = [(b, d) for b, deps in cat.bundle_deps().items() for d in deps]
        con.executemany("INSERT INTO bundle_dep VALUES(?,?)", dep_rows)
        asset_rows = [(p, t, b) for p, (t, b) in cat.asset_locations().items()]
        con.executemany("INSERT INTO asset VALUES(?,?,?)", asset_rows)
        if catalog_hash is not None:
            con.execute("INSERT OR REPLACE INTO meta VALUES('catalog_hash',?)", (catalog_hash,))
        con.commit()
    finally:
        con.close()


def load_dep_map(db_path) -> dict:
    """Read the full bundle -> [dep_bundle] map from a catalog.sqlite."""
    con = sqlite3.connect(str(db_path))
    try:
        out: dict = {}
        for b, d in con.execute("SELECT bundle, dep_bundle FROM bundle_dep"):
            out.setdefault(b, []).append(d)
        return out
    finally:
        con.close()


def bundle_deps_for(db_path, bundle_name) -> list:
    """Dependency bundle files for one bundle from a catalog.sqlite (its
    pre-flattened closure). Empty when the bundle has no catalog entry."""
    con = sqlite3.connect(str(db_path))
    try:
        return [r[0] for r in con.execute(
            "SELECT dep_bundle FROM bundle_dep WHERE bundle=?", (bundle_name,))]
    finally:
        con.close()


def bundles_for_addresses(db_path, bundles_dir, keys=None, glob=None) -> list:
    """Resolve addressable keys to the concrete ``.bundle`` paths to extract:
    the owning bundle(s) plus each owner's flattened dependency closure. ``keys``
    are exact addresses/labels; ``glob`` is an SQLite GLOB over addresses. Only
    bundles present on disk are returned."""
    con = sqlite3.connect(str(db_path))
    try:
        owners = set()
        if keys:
            qs = ",".join("?" * len(keys))
            owners.update(r[0] for r in con.execute(
                f"SELECT DISTINCT bundle FROM address WHERE key IN ({qs})", list(keys)))
        if glob:
            owners.update(r[0] for r in con.execute(
                "SELECT DISTINCT bundle FROM address WHERE key GLOB ?", (glob,)))
        want = set(owners)
        for o in owners:
            want.update(r[0] for r in con.execute(
                "SELECT dep_bundle FROM bundle_dep WHERE bundle=?", (o,)))
    finally:
        con.close()
    bdir = pathlib.Path(bundles_dir)
    return [str(bdir / b) for b in sorted(want) if (bdir / b).exists()]


def bundles_for_paths(db_path, bundles_dir, rules) -> tuple:
    """Resolve preset path rules to (target_paths, owner_bundle_paths).

    ``rules`` is a list of (include_glob, exclude_globs) matched case-insensitively
    against the asset path. Returns the matched asset paths and the full on-disk
    paths of their owner bundles plus each owner's bundle_dep closure (only files
    present on disk)."""
    import fnmatch
    con = sqlite3.connect(str(db_path))
    try:
        targets, owners = set(), set()
        for path, bundle in con.execute("SELECT path, bundle FROM asset"):
            low = path.replace("\\", "/").lower()
            if any(fnmatch.fnmatch(low, inc.lower())
                   and not any(fnmatch.fnmatch(low, ex.lower()) for ex in exc)
                   for inc, exc in rules):
                targets.add(path)
                owners.add(bundle)
        want = set(owners)
        for o in owners:
            want.update(r[0] for r in con.execute(
                "SELECT dep_bundle FROM bundle_dep WHERE bundle=?", (o,)))
    finally:
        con.close()
    bdir = pathlib.Path(bundles_dir)
    paths = [str(bdir / b) for b in sorted(want) if (bdir / b).exists()]
    return targets, paths


def write_manifest(cat: "Catalog", out_dir) -> str:
    """Write the human-readable catalog manifest: ``catalog.json`` (bundle-centric:
    deps + ABRO info), ``bundle_deps.json``, and the grep-friendly ``addresses.tsv``."""
    out = pathlib.Path(out_dir)
    out.mkdir(parents=True, exist_ok=True)
    deps = cat.bundle_deps()
    bundles = {}
    for f, loc in cat.bundle_locations().items():
        d = loc.data or {}
        bundles[f] = {"bundle_name": d.get("bundle_name"), "hash": d.get("hash"),
                      "crc": d.get("crc"), "size": d.get("bundle_size"),
                      "deps": deps.get(f, [])}
    (out / "catalog.json").write_text(json.dumps(
        {"locator_id": cat.locator_id, "build_result_hash": cat.build_result_hash,
         "address_count": sum(1 for k in cat.resources if isinstance(k, str)),
         "bundle_count": len(bundles), "bundles": bundles}, indent=1), encoding="utf-8")
    (out / "bundle_deps.json").write_text(json.dumps(deps, indent=1), encoding="utf-8")
    prov_type = _address_provider_type(cat)
    owners = cat.address_owner_bundles()
    with open(out / "addresses.tsv", "w", encoding="utf-8", newline="") as fh:
        fh.write("address\tprovider\towner_bundles\n")
        for key in sorted(owners):
            prov = (prov_type.get(key, (None, None))[0]) or ""
            fh.write(f"{key}\t{prov}\t{','.join(owners[key])}\n")
    return str(out)
