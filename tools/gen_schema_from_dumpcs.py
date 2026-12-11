"""Generate a MasterBin schema from an Il2CppDumper dump.cs file.

This is a self-contained maintainer script whose algorithm matches Rust
``hbrip advanced masterbin-schema`` (``hbr-masterdata::schema_gen``) byte-for-byte.
Unreadable or unsupported attributes fail instead of assigning an assumed layout.

Usage: python tools/gen_schema_from_dumpcs.py <dump.cs> [out.json]
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import tempfile

_GEN = {"0": "Object", "1": "VersionTolerant",
        "Object": "Object", "VersionTolerant": "VersionTolerant"}
_ENUM = re.compile(r"public enum (\w+)\b")
_ATTR = re.compile(r"\[MemoryPackable\(\s*(?:\w+\.)*(\w+)")
_CLS = re.compile(r"^public (?:sealed )?class (\w+)\b", re.MULTILINE)
_JSON = re.compile(r'\[JsonProperty\("([^\"]*)"\)\]')
_FLD = re.compile(r"public readonly ([\w.\[\]]+) (\w+);")


def build(source) -> dict:
    """Return the schema document for the Il2CppDumper dump at ``source``."""
    classes = {}
    enums = set()
    text = pathlib.Path(source).read_text(encoding="utf-8-sig")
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


def render(document: dict) -> str:
    return json.dumps(document, ensure_ascii=False, separators=(",", ":")) + "\n"


def platform_bytes(document: dict) -> bytes:
    return render(document).replace("\n", os.linesep).encode("utf-8")


def write(document: dict, destination) -> str:
    destination = pathlib.Path(destination)
    data = platform_bytes(document)
    reserved = None
    try:
        handle = tempfile.NamedTemporaryFile(
            mode="wb", dir=str(destination.parent),
            prefix=destination.name + ".part.", suffix=".tmp", delete=False)
        reserved = pathlib.Path(handle.name)
        try:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        finally:
            handle.close()
        os.replace(reserved, destination)
        reserved = None
    finally:
        if reserved is not None:
            reserved.unlink(missing_ok=True)
    return hashlib.sha256(data).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=pathlib.Path)
    parser.add_argument("output", nargs="?", type=pathlib.Path,
                        default=pathlib.Path("masterbin_schema.json"))
    args = parser.parse_args()
    schema = build(args.source)
    write(schema, args.output)
    print(f"wrote {args.output}: {len(schema['classes'])} classes, {len(schema['enums'])} enums")


if __name__ == "__main__":
    main()
