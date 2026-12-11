"""MasterBin MemoryPack schema generation from an Il2CppDumper ``dump.cs``.

Only ``FlatbufferNative`` ``[MemoryPackable]`` classes and enums are included.
Numeric and named Object/VersionTolerant layouts are supported; unreadable or
unsupported attributes fail instead of assigning an assumed layout.

This module is the whole generator. ``tools/gen_schema_from_dumpcs.py`` and the
frozen ``hbrip advanced masterbin-schema`` command both call it, so the two
entry points cannot drift apart. The dump is untrusted data: it is read as
UTF-8 text and matched, never imported or executed. A dump that is unreadable,
unsupported, duplicated or empty raises ``ValueError`` (or the underlying
``OSError``) and nothing is written, so an existing destination keeps its bytes.
"""
from __future__ import annotations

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
    """Return the schema document for the dump at ``source``.

    Class order is sorted by name and enums are sorted, so equal input text
    gives an equal document regardless of where the blocks appeared.
    """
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
    """The schema document as text, with ``\n`` line endings everywhere."""
    return json.dumps(document, ensure_ascii=False, separators=(",", ":")) + "\n"


def platform_bytes(document: dict) -> bytes:
    """The exact bytes the generator has always written on this platform.

    The original script used ``Path.write_text``, whose default newline
    translation turns each ``\n`` into ``os.linesep`` — CRLF on Windows, LF
    elsewhere. That is the contract a caller's pinned output follows, so the
    translation is explicit here rather than left to a text-mode handle, and the
    same bytes can be written and hashed.
    """
    return render(document).replace("\n", os.linesep).encode("utf-8")


def write(document: dict, destination) -> str:
    """Write ``document`` to ``destination`` and return the SHA-256 of its bytes.

    One byte string is built, written and hashed, so the digest names the file a
    caller can read back rather than a re-rendered guess. A uniquely named
    temporary is reserved beside the destination and renamed onto it; the rename
    only happens after the temporary is complete, so a failure leaves whatever
    ``destination`` held before untouched. The temporary is removed only when
    this call reserved it and the rename did not happen.
    """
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
