"""Generate the MasterBin MemoryPack schema shipped with hbrip.

Reads the Il2CppInspector-dumped C# stubs for the game's ``MasterData`` assembly
(namespace ``FlatbufferNative``) and emits a compact JSON describing, for every
``[MemoryPackable]`` table type: the serialize layout (``Object`` for the
``*List`` wrappers, ``VersionTolerant`` for the row types) and the ordered list of
``(jsonName, csType)`` members (jsonName comes from each field's
``[JsonProperty("...")]``, matching what the game's own Newtonsoft JSON uses).
Enum names are collected so the reader can treat them as their underlying ``int``.

Usage:
    python tools/gen_masterbin_schema.py <DummyDll FlatbufferNative dir> [out.json]

e.g. python tools/gen_masterbin_schema.py \
        <MasterData FlatbufferNative dir> schemas/masterbin_schema.json
    Supply your own decompiled MasterData assembly stubs as the input directory.
"""
from __future__ import annotations
import re, glob, json, os, sys

_ATTR = re.compile(r"\[MemoryPackable\(\s*(?:\w+\.)*(\w+)")
_GEN = {"0": "Object", "1": "VersionTolerant",
        "Object": "Object", "VersionTolerant": "VersionTolerant"}
_CLS = re.compile(r"public (?:sealed )?class (\w+)\b")
_ENUM = re.compile(r"public enum (\w+)\b")
_JSON = re.compile(r'\[JsonProperty\("([^"]*)"\)\]')
_FLD = re.compile(r"public readonly ([\w\.\[\]]+) (\w+);")


def build(src_dir: str) -> dict:
    classes: dict[str, dict] = {}
    enums: set[str] = set()
    for path in sorted(glob.glob(os.path.join(src_dir, "*.cs"))):
        with open(path, encoding="utf-8") as fh:
            lines = fh.read().splitlines()
        for ln in lines:
            m = _ENUM.search(ln)
            if m:
                enums.add(m.group(1))
        gen = cname = None
        memorypackable = False
        fields = []
        pend = None
        for ln in lines:
            if "[MemoryPackable" in ln:
                memorypackable = True
            a = _ATTR.search(ln)
            if a and gen is None:
                gen = _GEN.get(a.group(1))
                if gen is None:
                    raise ValueError(f"Unsupported MemoryPack generation type in {os.path.basename(path)}")
            c = _CLS.search(ln)
            if c and cname is None and "Formatter" not in ln:
                cname = c.group(1)
            j = _JSON.search(ln)
            if j:
                pend = j.group(1)
                continue
            t = _FLD.search(ln)
            if t:
                jname = pend if pend is not None else t.group(2)[:1].lower() + t.group(2)[1:]
                fields.append([jname, t.group(1)])
                pend = None
        if cname and memorypackable:
            if gen is None:
                raise ValueError(f"Unreadable MemoryPackable arguments in {os.path.basename(path)}; use dump.cs instead")
            classes[cname] = {"gen": gen, "fields": fields}
    if not classes:
        raise ValueError("No MemoryPackable classes found in the supplied C# directory")
    return {"classes": classes, "enums": sorted(enums)}


if __name__ == "__main__":
    src = sys.argv[1]
    out = sys.argv[2] if len(sys.argv) > 2 else "masterbin_schema.json"
    sch = build(src)
    with open(out, "w", encoding="utf-8") as fh:
        json.dump(sch, fh, ensure_ascii=False, separators=(",", ":"))
    print(f"wrote {out}: {len(sch['classes'])} classes, {len(sch['enums'])} enums")
