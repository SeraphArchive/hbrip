from __future__ import annotations
import json, pathlib
from . import register
from .. import lua, luadeobf, masterbin

# Set by the caller for one extraction. None means the bundled schema. A path
# here is read, never copied onto the schema shipped beside the module.
ACTIVE_SCHEMA = None


def _raw(obj):
    data = obj.read()
    s = data.m_Script
    return s.encode("utf-8", "surrogateescape") if isinstance(s, str) else bytes(s)


@register("TextAsset")
def export_text(obj, dst):
    dst = pathlib.Path(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    raw = _raw(obj)
    apath = str(dst).replace("\\", "/")
    low = ("/" + apath).lower()  # game ships inconsistent casing -> match case-insensitively
    # Assets/Lua/Localize/LuaToLocaLizeBin/*.bytes are MasterBin (always
    # LuaToLocalizeTableList), not XLua scripts -> force the type, emit JSON.
    if "/luatolocalizebin/" in low:
        try:
            dst.write_text(
                masterbin.unpack_to_json(raw, "LuaToLocalizeTableList", schema=ACTIVE_SCHEMA),
                encoding="utf-8",
            )
            return ".json"
        except Exception:
            pass  # unexpected format -> fall through to raw
    # Master data (Assets/Excel/**): full decrypt chain -> field-named JSON.
    if "/excel/" in low:
        table = dst.stem
        # dst is a per-process ".part.<pid>" temp (extract._temp_path); strip the
        # ".part" marker and anything after it to recover the real table name.
        i = table.rfind(".part")
        if i != -1:
            table = table[:i]
        try:
            if masterbin.has_schema(table, ACTIVE_SCHEMA):
                # AES -> gzip -> AES -> Brotli -> MemoryPack -> field-named JSON.
                # Write to dst (the temp) + return; extract renames it to .json.
                dst.write_text(masterbin.unpack_to_json(raw, table, schema=ACTIVE_SCHEMA), encoding="utf-8")
                return ".json"
            # No schema (legacy FlatBuffers or unknown) -> emit the most-decrypted
            # bytes we can. unpack_memorypack assumes an inner AES+Brotli layer that
            # FlatBuffers tables lack (Brotli throws); unpack_payload falls back to
            # the OUTER-only decrypt so a non-empty FlatBuffers table (e.g.
            # MasterDailyStamina) is recovered decrypted, not dumped raw+encrypted.
            dst.write_bytes(masterbin.unpack_payload(raw))
            return ".bin"
        except Exception:
            pass  # not MasterBin / decrypt failed -> fall through to raw
    # Only genuine XLua lives under Assets/Lua/ (extract names it `.lua`). A bare
    # `.bytes` outside Assets/Lua/ is NOT Lua (e.g. *.vfxb/*.vfxt VFX-graph data);
    # treating it as such wrote binary garbage to a `.lua` file.
    is_lua = "/assets/lua/" in low or apath.endswith(".lua")
    namemap = {}
    if is_lua and lua.is_probably_encrypted_lua(raw):
        try:
            dec = lua.decrypt_lua(raw)
            if lua.looks_like_text(dec):
                # decrypted text -> semantic deobfuscation (string-safe)
                text = dec.decode("utf-8", "surrogateescape")
                text, namemap = luadeobf.deobfuscate(text)
                raw = text.encode("utf-8", "surrogateescape")
        except Exception:
            pass  # leave raw if it wasn't actually encrypted
    dst.write_bytes(raw)
    # Sidecar mapping obfuscated -> renamed locals, for cross-reference.
    if namemap:
        side = dst.with_name(dst.name + ".namemap.json")
        side.write_text(json.dumps(namemap, ensure_ascii=False, indent=1), encoding="utf-8")

