"""Decrypt + decode Heaven Burns Red master data (``Assets/Excel/MasterBin/*``).

The on-disk ``TextAsset`` for each master table is **four** nested layers, fully
described in ``docs/formats.md``:

1. **OUTER** — ``fbschema.fbschemaMasterTool.Packer.Unpack`` (runtime loader
   ``BinaryAssetsLoader``): AES-256-CBC + strip-16 + **GZip**.
2. **INNER** — ``FlatbufferNative.DataPacking.Deserialize<T>``: AES-256-CBC +
   strip-16 + **Brotli** → **MemoryPack**-serialized ``Master<Table>List``.

Both AES layers share one primitive: ``password = SHA256(key)``;
``salt = data[16:32]``; ``ct = data[0:16] + data[32:]``; PBKDF2-HMAC-SHA1, count=10,
dkLen=48 → AES key=kdf[:32], IV=kdf[32:48]; AES-256-CBC + PKCS7; then drop the first
16 plaintext bytes (a random nonce). The OUTER key is ``Packer.GetKey()``; the INNER
key is ``DataPacking.AesKey`` (a 32-byte static array baked into ``MasterData.dll``).

The MemoryPack wire format (also from the generated ``Serialize`` methods):

* ``GenerateType.Object`` (the ``*List`` wrappers): ``[u8 memberCount][members]``.
* ``GenerateType.VersionTolerant`` (row types): ``[u8 memberCount]``
  ``[memberCount VarInts: each member's byte size]`` ``[member values]``. ``0xFF`` = null.
* ``string``: ``i32 L`` — ``0`` empty, ``-1`` null, ``L <= -2`` UTF-8 (len ``~L``,
  then ``i32`` UTF-16 length, then the UTF-8 bytes), ``L > 0`` UTF-16 (``L`` chars).
* ``T[]``: ``i32 length`` (``-1`` = null), then ``length`` elements.
* enums serialize as their underlying ``int`` (all the game's are default ``int``).

``unpack(raw)`` returns the outer-decrypted blob (legacy/intermediate);
``unpack_to_obj(raw, table)`` returns the decoded Python object (``{"items": [...]}``).
"""
from __future__ import annotations
import gzip, hashlib, json, struct, pathlib, functools
from Crypto.Cipher import AES
from Crypto.Protocol.KDF import PBKDF2
from Crypto.Hash import SHA1
import brotli

# --- key material ----------------------------------------------------------
# OUTER: fbschema.fbschemaMasterTool.Packer.GetKey() = partA[i]^partB[31-i]^0x66
_ARR0 = bytes.fromhex("1db9829e8bf62404adc6f8dafb6b7c58e82243441a3cc38de782ea7392cf16eb")
_ARR1 = bytes.fromhex("442dbe43dff33fc45faa42e4d734bad2b2a58e8134580c7524da7a66b7339de2")
_OUTER_KEY = bytes(_ARR0[i] ^ _ARR1[31 - i] ^ 0x66 for i in range(32))
# INNER: FlatbufferNative.DataPacking.AesKey (static byte[32] in MasterData.dll)
_INNER_KEY = bytes.fromhex("9ad424d05af242ac42a962ec978223ad447241b940c7123fe556b3948dbe5731")
_OUTER_PW = hashlib.sha256(_OUTER_KEY).digest()
_INNER_PW = hashlib.sha256(_INNER_KEY).digest()

def _resolve_bundled_schema() -> pathlib.Path:
    beside = pathlib.Path(__file__).with_name("masterbin_schema.json")
    if beside.is_file():
        return beside
    repo_schema = pathlib.Path(__file__).resolve().parents[2] / "schemas" / "masterbin_schema.json"
    if repo_schema.is_file():
        return repo_schema
    return beside


_SCHEMA_PATH = _resolve_bundled_schema()


def bundled_schema_path() -> pathlib.Path:
    """The schema shipped with hbrip (beside the frozen package or under ``schemas/``).
    Callers that pass ``--schema`` must not write here."""
    return _SCHEMA_PATH


def schema_digest(path) -> str:
    """SHA-256 of one read of the schema file. Prefer :func:`read_schema` when the
    digest must match the bytes that were decoded: this reads the file again."""
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def read_schema(path) -> tuple:
    """Read ``path`` once. Returns ``(parsed, sha256)`` of that one byte string.

    The caller keeps both. Decoding and the reported digest then share the bytes
    even if the file is edited afterwards. The file is not copied anywhere.
    """
    try:
        raw = pathlib.Path(path).read_bytes()
    except OSError as exc:
        raise OSError(f"master schema not readable: {path}: {exc.strerror}") from None
    try:
        loaded = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ValueError(f"master schema is not JSON: {path}: {exc}") from None
    if not isinstance(loaded, dict):
        raise ValueError(f"master schema must be a JSON object: {path}")
    return loaded, hashlib.sha256(raw).hexdigest()


def load_schema(path=None) -> dict:
    """Read one schema document. ``None`` is the bundled schema. A supplied path
    is read as given and is never copied over the bundled file. The result is not
    cached: two targets in one process must not share a schema."""
    if path is None:
        parsed, _digest = read_schema(_SCHEMA_PATH)
        return parsed
    parsed, _digest = read_schema(path)
    return parsed


@functools.lru_cache(maxsize=1)
def _schema() -> dict:
    """{'classes': {name: {'gen','fields':[[jsonName,csType],...]}}, 'enums': [...]}"""
    return load_schema(None)


def _aes_strip16(data: bytes, password: bytes) -> bytes:
    """Invert the shared AES primitive: PBKDF2(SHA1,10) over `password`, salt=[16:32],
    ct=[0:16]+[32:], AES-256-CBC, PKCS7 unpad, then drop the first 16 plaintext bytes."""
    if len(data) < 32:
        raise ValueError("too short for AES layer")
    salt = data[16:32]
    ct = data[0:16] + data[32:]
    kdf = PBKDF2(password, salt, dkLen=48, count=10, hmac_hash_module=SHA1)
    dec = AES.new(kdf[:32], AES.MODE_CBC, kdf[32:48]).decrypt(ct)
    p = dec[-1]
    if 1 <= p <= 16 and dec[-p:] == bytes([p]) * p:
        dec = dec[:-p]
    return dec[16:]


def unpack(raw: bytes) -> bytes:
    """OUTER decrypt + gunzip → the inner blob. For non-empty tables this blob is still
    INNER-encrypted (AES + Brotli + MemoryPack); use :func:`unpack_to_obj` for JSON.
    Raises on non-MasterBin / wrong-key input (gzip CRC check fails)."""
    if len(raw) < 33:
        raise ValueError("too short for MasterBin")
    return gzip.decompress(_aes_strip16(raw, _OUTER_PW))


def unpack_memorypack(raw: bytes) -> bytes:
    """Full decrypt chain → raw MemoryPack bytes of the ``Master<Table>List``.
    Tiny/empty legacy tables (<32B after gunzip) have no inner layer and are returned
    as-is (already plain)."""
    blob = unpack(raw)
    if len(blob) < 32:
        return blob
    return brotli.decompress(_aes_strip16(blob, _INNER_PW))


def unpack_payload(raw: bytes) -> bytes:
    """Best-effort decrypt of a *schema-less* master table to the most-decoded bytes
    we can emit as a ``.bin``.

    Tables that carry the inner MemoryPack layer (AES + Brotli) are returned fully
    decrypted. Legacy **FlatBuffers** tables have no inner layer, so
    :func:`unpack_memorypack` throws when Brotli meets the FlatBuffers bytes -- we
    then fall back to the OUTER-only :func:`unpack`, so a *non-empty* FlatBuffers
    table (e.g. ``MasterDailyStamina``) is still recovered **decrypted** instead of
    being dumped raw + still-encrypted. (Empty FlatBuffers tables are <32B after
    gunzip, so ``unpack_memorypack`` already returns them as-is.) Raises only if even
    the OUTER layer fails -- i.e. the blob isn't MasterBin -- which the caller treats
    as "not master data" and writes raw."""
    try:
        return unpack_memorypack(raw)
    except Exception:
        return unpack(raw)


# --- MemoryPack reader -----------------------------------------------------
_PRIM = {
    "long": ("<q", 8), "ulong": ("<Q", 8), "int": ("<i", 4), "uint": ("<I", 4),
    "short": ("<h", 2), "ushort": ("<H", 2), "byte": ("<B", 1), "sbyte": ("<b", 1),
    "float": ("<f", 4), "double": ("<d", 8),
}


class _Reader:
    __slots__ = ("b", "p", "classes", "enums")

    def __init__(self, b: bytes, classes: dict, enums: set):
        self.b = b
        self.p = 0
        self.classes = classes
        self.enums = enums

    def _i(self, fmt, n):
        v = struct.unpack_from(fmt, self.b, self.p)[0]
        self.p += n
        return v

    def varint(self) -> int:
        b = self._i("<b", 1)        # MemoryPack tagged varint
        if b >= 0:
            return b
        if b == -126:
            return self._i("<i", 4)
        if b == -124:
            return self._i("<h", 2)
        if b == -122:
            return self._i("<b", 1)
        return b                     # single-byte negative

    def string(self):
        L = self._i("<i", 4)
        if L == -1:
            return None
        if L == 0:
            return ""
        if L < 0:                    # UTF-8: ~L bytes, preceded by an int32 utf16 length
            n = ~L
            self._i("<i", 4)
            s = self.b[self.p:self.p + n].decode("utf-8", "replace")
            self.p += n
            return s
        s = self.b[self.p:self.p + L * 2].decode("utf-16-le", "replace")
        self.p += L * 2
        return s

    def value(self, t: str):
        if t.endswith("[]"):
            n = self._i("<i", 4)
            if n == -1:
                return None
            et = t[:-2]
            return [self.value(et) for _ in range(n)]
        if t == "string":
            return self.string()
        if t == "bool":
            return bool(self._i("<B", 1))
        prim = _PRIM.get(t)
        if prim:
            return self._i(*prim)
        if t in self.enums:
            return self._i("<i", 4)          # enums = underlying int
        if t in self.classes:
            return self.obj(t)               # nested MemoryPackable
        return self._i("<i", 4)              # unknown scalar -> assume int

    def obj(self, tname: str):
        spec = self.classes[tname]
        fields = spec["fields"]
        cnt = self._i("<B", 1)
        if cnt == 0xFF:
            return None
        if spec["gen"] == "Object":          # *List wrappers: no size table
            out = {}
            for i in range(cnt):
                if i < len(fields):
                    jn, ty = fields[i]
                    out[jn] = self.value(ty)
            return out
        # VersionTolerant rows: member-count, per-member byte sizes, then values
        sizes = [self.varint() for _ in range(cnt)]
        out = {}
        for i in range(cnt):
            end = self.p + sizes[i]
            if i < len(fields):
                jn, ty = fields[i]
                try:
                    out[jn] = self.value(ty)
                except Exception as e:        # honor the size table -> stay aligned
                    out[jn] = f"<decode-error {ty}: {e}>"
            self.p = end                      # robust: skip extra/unknown members
        return out


def table_type(name: str) -> str:
    """`MasterAccessoryLevel` (TextAsset name) -> `MasterAccessoryLevelList` (List type)."""
    return name if name.endswith("List") else name + "List"


def _resolve_schema(schema):
    """``None`` is the bundled schema. Anything else is used as given.

    An empty string is not ``None``, so it is not the bundled schema: it fails
    when read. A dict is the already-loaded document and is not read from disk.
    """
    if schema is None:
        return _schema()
    if isinstance(schema, dict):
        return schema
    return load_schema(schema)


def has_schema(name: str, schema=None) -> bool:
    """``schema`` is a loaded document or a path. ``None`` uses the bundled schema."""
    return table_type(name) in _resolve_schema(schema)["classes"]


def unpack_to_obj(raw: bytes, table: str, schema=None) -> dict:
    """Full pipeline → decoded object ``{"items": [ {field: value, ...}, ... ]}``.
    `table` is the TextAsset name (e.g. ``MasterAccessoryLevel``). ``schema`` is a
    loaded document or a path to one; ``None`` uses the bundled schema and does not
    read or write any other file. Raises ``KeyError`` if the table type is unknown
    to the schema that was actually supplied."""
    sch = _resolve_schema(schema)
    ltype = table_type(table)
    if ltype not in sch["classes"]:
        raise KeyError(f"unknown master table {table!r} ({ltype} not in schema)")
    data = unpack_memorypack(raw)
    r = _Reader(data, sch["classes"], set(sch["enums"]))
    return r.obj(ltype)


def unpack_to_json(raw: bytes, table: str, indent: int = 1, schema=None) -> str:
    return json.dumps(unpack_to_obj(raw, table, schema=schema), ensure_ascii=False, indent=indent)
