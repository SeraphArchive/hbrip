"""Generate a MasterBin schema from an Il2CppDumper dump.cs file.

Only FlatbufferNative MemoryPackable classes and enums are included. Numeric
and named Object/VersionTolerant layouts are supported; unreadable or unsupported
attributes fail instead of assigning an assumed layout.

Usage: python tools/gen_schema_from_dumpcs.py <dump.cs> [out.json]
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re

_GEN = {"0": "Object", "1": "VersionTolerant",
        "Object": "Object", "VersionTolerant": "VersionTolerant"}
_ENUM = re.compile(r"public enum (\w+)\b")
_ATTR = re.compile(r"\[MemoryPackable\(\s*(?:\w+\.)*(\w+)")
_CLS = re.compile(r"^public (?:sealed )?class (\w+)\b", re.MULTILINE)
_JSON = re.compile(r'\[JsonProperty\("([^\"]*)"\)\]')
_FLD = re.compile(r"public readonly ([\w.\[\]]+) (\w+);")


def build(path: str) -> dict:
    classes = {}
    enums = set()
    text = Path(path).read_text(encoding="utf-8-sig")
    for block in re.split(r"^// Namespace: *", text, flags=re.MULTILINE)[1:]:
        namespace, _, body = block.partition("\n")
        if namespace.strip() != "FlatbufferNative":
            continue
        enums.update(_ENUM.findall(body))
        declaration = _CLS.search(body)
        if declaration is None:
            continue
        name = declaration[1]
        attributes = body[:declaration.start()]
        if "[MemoryPackable" not in attributes:
            continue
        attribute = _ATTR.search(attributes)
        generation = _GEN.get(attribute[1]) if attribute else None
        if generation is None:
            raise ValueError(f"Unreadable or unsupported MemoryPackable layout: {name}")
        fields = []
        pending = None
        for line in body[declaration.end():].splitlines():
            prop = _JSON.search(line)
            if prop:
                pending = prop[1]
            field = _FLD.search(line)
            if field:
                json_name = pending if pending is not None else field[2][:1].lower() + field[2][1:]
                fields.append([json_name, field[1]])
                pending = None
        if name in classes:
            raise ValueError(f"Duplicate MemoryPackable class: {name}")
        classes[name] = {"gen": generation, "fields": fields}
    if not classes:
        raise ValueError("No FlatbufferNative MemoryPackable classes found in the supplied dump")
    return {"classes": dict(sorted(classes.items())), "enums": sorted(enums)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("output", nargs="?", type=Path, default=Path("masterbin_schema.json"))
    args = parser.parse_args()
    schema = build(args.source)
    temporary = args.output.with_name(args.output.name + f".part.{os.getpid()}")
    try:
        temporary.write_text(json.dumps(schema, ensure_ascii=False, separators=(",", ":")) + "\n", encoding="utf-8")
        os.replace(temporary, args.output)
    finally:
        temporary.unlink(missing_ok=True)
    print(f"wrote {args.output}: {len(schema['classes'])} classes, {len(schema['enums'])} enums")


if __name__ == "__main__":
    main()
