"""Writer for the Unity Addressables binary content catalog (``catalog.bin``,
``BinaryStorageBuffer`` format, magic ``0x0DE38942``, version 2).

The *inverse* of :mod:`hbrip.catalog` (which only reads). Ported faithfully from
``_ref/AddressablesTools`` (``Binary/CatalogBinaryWriter.cs``,
``Catalog/{ContentCatalogData,ResourceLocation,SerializedObjectDecoder,SerializedType,
ObjectInitializationData}.cs``, ``Classes/{AssetBundleRequestOptions,Hash128}.cs``).

Enables building a self-contained zhCN catalog OFFLINE (no runtime work): construct
:class:`WCatalog` from scanned bundle data and call :func:`write_binary`. Stock
``Addressables.LoadContentCatalogAsync`` consumes the result (decryption is inline in
the game's custom loader, so a plaintext catalog is accepted directly).

All integers little-endian.
"""
from __future__ import annotations

import struct
from dataclasses import dataclass, field

_U32_MAX = 0xFFFFFFFF

# SerializedTypeAsmContainer.ForNet40()
STANDARD_LIB_ASM = "mscorlib, Version=4.0.0.0, Culture=neutral, PublicKeyToken=b77a5c561934e089"
HASH128_ASM = "UnityEngine.CoreModule, Version=0.0.0.0, Culture=neutral, PublicKeyToken=null"
ABRO_ASM = "Unity.ResourceManager, Version=0.0.0.0, Culture=neutral, PublicKeyToken=null"

INT_TYPENAME = "System.Int32"
LONG_TYPENAME = "System.Int64"
BOOL_TYPENAME = "System.Boolean"
STRING_TYPENAME = "System.String"
ABRO_TYPENAME = "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleRequestOptions"

_DYN_SEPS = ["/", "\\", ".", "-", "_", ","]


class _Writer:
    """Ports CatalogBinaryWriter: an append buffer with the content-dedup caches the
    format relies on (identical blocks/strings must share one offset)."""

    def __init__(self):
        self.buf = bytearray()
        self._data_cache: dict[bytes, int] = {}
        self._str_cache: dict[str, int] = {}
        self.version = 2

    @property
    def pos(self) -> int:
        return len(self.buf)

    def write(self, data: bytes):
        self.buf += data

    def write_at(self, pos: int, data: bytes):
        self.buf[pos:pos + len(data)] = data

    def reserve(self, space: int):
        self.buf += b"\x00" * space

    # --- CatalogBinaryWriter.WriteWithCache ---
    def write_with_cache(self, data: bytes) -> int:
        key = bytes(data)
        hit = self._data_cache.get(key)
        if hit is not None:
            return hit
        pos = self.pos
        self.write(key)
        self._data_cache[key] = pos
        return pos

    # --- WriteBasicString ---
    def _write_basic_string(self, data: str, unicode: bool) -> int:
        cached = self._str_cache.get(data)
        if cached is not None:
            return cached
        raw = data.encode("utf-16-le" if unicode else "ascii", "surrogatepass")
        blob = struct.pack("<i", len(raw)) + raw
        pos = self.write_with_cache(blob) + 4
        self._str_cache[data] = pos
        return pos

    # --- WriteDynamicString (split into linked parts, >= MIN_SPLIT_SIZE bytes each) ---
    def _write_dynamic_string(self, data: str, unicode: bool, sep: str) -> int:
        MIN = 8
        splits = data.split(sep)
        joined: list[str] = []
        cur_len = -1
        total = 0
        cur: list[str] = []
        enc = (lambda s: len(s.encode("utf-16-le"))) if unicode else (lambda s: len(s.encode("ascii", "surrogatepass")))
        for i in range(len(splits) - 1, -1, -1):
            ds = splits[i]
            cur.append(ds)
            cur_len += enc(ds) + 1
            if cur_len >= MIN or i == 0:
                joined.append(cur[0] if len(cur) == 1 else sep.join(reversed(cur)))
                total += max(cur_len, 0) - (len(cur) - 1)
                cur_len = -1
                cur = []
        # Unity's fallback check
        if len(splits) < 2 or (len(splits) == 2 and total < MIN):
            return self._write_basic_string(data, unicode)
        split_offsets = [self._write_basic_string(s, unicode) for s in joined]
        last = _U32_MAX
        for i in range(len(split_offsets) - 1, -1, -1):
            piece = struct.pack("<II", split_offsets[i], last)
            last = self.write_with_cache(piece)
        return last

    @staticmethod
    def _is_ascii(s: str) -> bool:
        return all(ord(c) <= 255 for c in s)

    # --- WriteEncodedString ---
    def write_encoded_string(self, data: str | None, dyn_sep: str = "\0") -> int:
        if data is None:
            return _U32_MAX
        unicode = len(data) > 0 and not self._is_ascii(data)
        dynamic = dyn_sep != "\0" and dyn_sep in data
        if dynamic:
            result = self._write_dynamic_string(data, unicode, dyn_sep) | 0x40000000
        else:
            result = self._write_basic_string(data, unicode)
        if unicode:
            result |= 0x80000000
        return result & 0xFFFFFFFF

    # --- WriteOffsetArray ---
    def write_offset_array(self, data: list[int], with_cache: bool = True) -> int:
        blob = struct.pack("<i", len(data) * 4) + b"".join(struct.pack("<I", x & 0xFFFFFFFF) for x in data)
        if with_cache:
            return self.write_with_cache(blob) + 4
        pos = self.pos
        self.write(blob)
        return pos + 4


# ---------------------------------------------------------------------------
# Model (writer-side; mirrors AddressablesTools object graph)
# ---------------------------------------------------------------------------
@dataclass
class WSerializedType:
    assembly_name: str
    class_name: str

    def write(self, w: _Writer) -> int:
        b = struct.pack("<II", w.write_encoded_string(self.assembly_name, "."),
                        w.write_encoded_string(self.class_name, "."))
        return w.write_with_cache(b)


@dataclass
class WCommonInfo:
    timeout: int = 0
    redirect_limit: int = 0
    retry_count: int = 0
    asset_load_mode: int = 0
    chunked_transfer: bool = False
    use_crc_for_cached_bundle: bool = False
    use_uwr_for_local_bundles: bool = False
    clear_other_cached_versions: bool = False

    def write(self, w: _Writer) -> int:
        flags = (self.asset_load_mode & 1)
        flags |= (1 if self.chunked_transfer else 0) << 1
        flags |= (1 if self.use_crc_for_cached_bundle else 0) << 2
        flags |= (1 if self.use_uwr_for_local_bundles else 0) << 3
        flags |= (1 if self.clear_other_cached_versions else 0) << 4
        data = struct.pack("<hBBi", self.timeout, self.redirect_limit & 0xFF,
                           self.retry_count & 0xFF, flags)
        return w.write_with_cache(data)


@dataclass
class WAbro:
    """AssetBundleRequestOptions — the bundle location's Data blob."""
    hash_hex: str            # 32 hex chars (Hash128)
    bundle_name: str
    crc: int = 0
    bundle_size: int = 0
    common: WCommonInfo = field(default_factory=WCommonInfo)

    def _hash_write(self, w: _Writer) -> int:
        v = self.hash_hex
        data = struct.pack("<IIII", int(v[0:8], 16), int(v[8:16], 16),
                           int(v[16:24], 16), int(v[24:32], 16))
        return w.write_with_cache(data)

    def write_binary(self, w: _Writer) -> int:
        hash_off = self._hash_write(w)
        bn_off = w.write_encoded_string(self.bundle_name, "_")
        common_off = self.common.write(w)
        b = struct.pack("<IIIII", hash_off, bn_off, self.crc & 0xFFFFFFFF,
                        self.bundle_size & 0xFFFFFFFF, common_off)
        return w.write_with_cache(b)


def _encode_v2(w: _Writer, ob) -> int:
    """SerializedObjectDecoder.EncodeV2 — returns the offset of a [typeOff, objOff] pair."""
    if ob is None:
        return _U32_MAX
    object_offset = _U32_MAX
    if isinstance(ob, bool):
        if ob:
            w.write_with_cache(b"\x01")
        st = WSerializedType(STANDARD_LIB_ASM, BOOL_TYPENAME)
    elif isinstance(ob, int):
        if ob != 0:
            w.write_with_cache(struct.pack("<i", ob))
        st = WSerializedType(STANDARD_LIB_ASM, INT_TYPENAME)
    elif isinstance(ob, str):
        if ob != "":
            sep = _sep_most_occurrences(ob)
            s_off = w.write_encoded_string(ob, sep)
            object_offset = w.write_with_cache(struct.pack("<II", s_off, ord(sep)))
        st = WSerializedType(STANDARD_LIB_ASM, STRING_TYPENAME)
    elif isinstance(ob, WAbro):
        object_offset = ob.write_binary(w)
        st = WSerializedType(ABRO_ASM, ABRO_TYPENAME)
    else:
        raise TypeError(f"EncodeV2: unsupported {type(ob)!r}")
    final = struct.pack("<II", st.write(w), object_offset & 0xFFFFFFFF)
    return w.write_with_cache(final)


def _sep_most_occurrences(s: str) -> str:
    best, best_n = "\0", 0
    for sep in _DYN_SEPS:
        n = s.count(sep)
        if n > best_n:
            best, best_n = sep, n
    return best


@dataclass
class WObjInitData:
    obj_id: str
    obj_type: WSerializedType
    data: str = ""

    def write(self, w: _Writer) -> int:
        b = struct.pack("<III", w.write_encoded_string(self.obj_id),
                        self.obj_type.write(w), w.write_encoded_string(self.data))
        return w.write_with_cache(b)


@dataclass
class WLocation:
    internal_id: str
    provider_id: str
    primary_key: str
    dependencies: list["WLocation"] = field(default_factory=list)
    dep_hash: int = 0
    data: object = None                 # WAbro for bundles, None for assets
    type_: WSerializedType | None = None

    def write(self, w: _Writer) -> int:
        if self.dependencies:
            deps = [d.write(w) for d in self.dependencies]
            deps_off = w.write_offset_array(deps)
        else:
            deps_off = _U32_MAX
        pk = w.write_encoded_string(self.primary_key, "/")
        iid = w.write_encoded_string(self.internal_id, "/")
        pid = w.write_encoded_string(self.provider_id, ".")
        data_off = _encode_v2(w, self.data)
        type_off = self.type_.write(w) if self.type_ else _U32_MAX
        b = struct.pack("<IIIIiII", pk, iid, pid, deps_off,
                        self.dep_hash, data_off, type_off)
        return w.write_with_cache(b)


@dataclass
class WCatalog:
    locator_id: str
    build_result_hash: str              # must be non-null (32 hex); header size depends on it
    instance_provider: WObjInitData
    scene_provider: WObjInitData
    resource_providers: list[WObjInitData]
    # key (address str) -> list of locations
    resources: dict[str, list[WLocation]] = field(default_factory=dict)


def write_binary(cat: WCatalog) -> bytes:
    """Serialize a WCatalog to catalog.bin bytes (BinaryStorageBuffer v2)."""
    w = _Writer()
    # header layout: magic,version,keysOff,idOff,instOff,sceneOff,initOff,buildHashOff
    HEADER_SIZE = 32
    w.reserve(HEADER_SIZE)  # empty header placeholder

    keys_off_target = w.pos + 4
    w.reserve(4 + len(cat.resources) * 4 * 2)  # key-location offset array

    id_off = w.write_encoded_string(cat.locator_id)
    inst_off = cat.instance_provider.write(w)
    scene_off = cat.scene_provider.write(w)
    init_offsets = [rp.write(w) for rp in cat.resource_providers]
    init_off = w.write_offset_array(init_offsets)
    build_hash_off = w.write_encoded_string(cat.build_result_hash)

    # WriteResources: locations first, then keys + per-key location-offset arrays
    tmp_loc_offsets: list[list[int]] = []
    for locs in cat.resources.values():
        tmp_loc_offsets.append([loc.write(w) for loc in locs])

    key_loc_offsets: list[int] = []
    for i, key in enumerate(cat.resources):
        key_loc_offsets.append(_encode_v2(w, key))
        key_loc_offsets.append(w.write_offset_array(tmp_loc_offsets[i]))

    # write the key array into the reserved region (no cache)
    save = w.pos
    w.buf[keys_off_target - 4:keys_off_target - 4] = b""  # (no-op; write in place below)
    # emulate seek+write: build the offset-array blob and place it at keys_off_target-4
    blob = struct.pack("<i", len(key_loc_offsets) * 4) + b"".join(
        struct.pack("<I", x & 0xFFFFFFFF) for x in key_loc_offsets)
    w.write_at(keys_off_target - 4, blob)
    keys_off = keys_off_target
    _ = save

    header = struct.pack("<iiIIIIII", 0x0de38942, 2, keys_off, id_off,
                         inst_off, scene_off, init_off, build_hash_off)
    w.write_at(0, header)
    return bytes(w.buf)
