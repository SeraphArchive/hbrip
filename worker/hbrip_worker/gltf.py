"""Minimal, dependency-free glTF 2.0 binary (.glb) writer for UnityPy meshes.

Unity is left-handed (+X right, +Y up, +Z forward); glTF is right-handed. We mirror
the working OBJ exporter's convention: negate X on positions/normals and reverse
triangle winding so faces stay front-facing. UV V is flipped to glTF's top-left origin.
"""
from __future__ import annotations
import json, struct


def build_glb(positions, normals, uvs, submesh_tris, name="mesh"):
    pos = [(-x, y, z) for (x, y, z) in positions]
    nrm = [(-x, y, z) for (x, y, z) in normals] if normals else None
    uv = [(u, 1.0 - v) for (u, v) in uvs] if uvs else None
    n = len(pos)

    bin_parts = []
    views = []
    accessors = []

    def add_view(data: bytes, target):
        off = sum(len(p) for p in bin_parts)
        pad = (4 - (off % 4)) % 4
        if pad:
            bin_parts.append(b"\x00" * pad); off += pad
        bin_parts.append(data)
        v = {"buffer": 0, "byteOffset": off, "byteLength": len(data)}
        if target:
            v["target"] = target
        views.append(v)
        return len(views) - 1

    pdata = b"".join(struct.pack("<3f", *p) for p in pos)
    pv = add_view(pdata, 34962)
    mins = [min((p[i] for p in pos), default=0.0) for i in range(3)]
    maxs = [max((p[i] for p in pos), default=0.0) for i in range(3)]
    attrs = {"POSITION": len(accessors)}
    accessors.append({"bufferView": pv, "componentType": 5126, "count": n,
                      "type": "VEC3", "min": mins, "max": maxs})
    if nrm and len(nrm) == n:
        nv = add_view(b"".join(struct.pack("<3f", *q) for q in nrm), 34962)
        attrs["NORMAL"] = len(accessors)
        accessors.append({"bufferView": nv, "componentType": 5126, "count": n, "type": "VEC3"})
    if uv and len(uv) == n:
        uvv = add_view(b"".join(struct.pack("<2f", *q) for q in uv), 34962)
        attrs["TEXCOORD_0"] = len(accessors)
        accessors.append({"bufferView": uvv, "componentType": 5126, "count": n, "type": "VEC2"})

    prims = []
    for tris in submesh_tris:
        if not tris:
            continue
        idx = []
        for (a, b, c) in tris:
            idx += [c, b, a]  # reverse winding (negated X flips handedness)
        iv = add_view(struct.pack("<%dI" % len(idx), *idx), 34963)
        prims.append({"attributes": attrs, "indices": len(accessors), "mode": 4})
        accessors.append({"bufferView": iv, "componentType": 5125, "count": len(idx), "type": "SCALAR"})
    if not prims:
        prims = [{"attributes": attrs, "mode": 4}]

    buf_len = sum(len(p) for p in bin_parts)
    doc = {
        "asset": {"version": "2.0", "generator": "hbrip"},
        "buffers": [{"byteLength": buf_len}],
        "bufferViews": views,
        "accessors": accessors,
        "meshes": [{"name": name, "primitives": prims}],
        "nodes": [{"mesh": 0, "name": name}],
        "scenes": [{"nodes": [0]}],
        "scene": 0,
    }

    bin_blob = b"".join(bin_parts)
    if len(bin_blob) % 4:
        bin_blob += b"\x00" * (4 - len(bin_blob) % 4)
    jb = json.dumps(doc, separators=(",", ":")).encode("utf-8")
    if len(jb) % 4:
        jb += b" " * (4 - len(jb) % 4)
    total = 12 + 8 + len(jb) + 8 + len(bin_blob)
    out = b"glTF" + struct.pack("<II", 2, total)
    out += struct.pack("<I", len(jb)) + b"JSON" + jb
    out += struct.pack("<I", len(bin_blob)) + b"BIN\x00" + bin_blob
    return out
