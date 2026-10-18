from __future__ import annotations
import pathlib
from . import register
from .. import gltf


def _write(dst, data):
    dst = pathlib.Path(dst)
    if isinstance(data, (bytes, bytearray)):
        dst.write_bytes(data)
    else:
        dst.write_text(data, encoding="utf-8")


def _obj_bytes(m):
    """OBJ text (or bytes) from a UnityPy Mesh; raise on a degenerate mesh."""
    data = m.export()  # UnityPy Mesh.export() -> OBJ text
    # A degenerate mesh (no faces) makes export() return a falsy non-str (e.g.
    # False); writing that as text crashed with "data must be str, not bool".
    if not isinstance(data, (str, bytes)) or not data:
        raise ValueError("mesh has no exportable OBJ geometry")
    return data


def _glb_bytes(m):
    """Binary glTF bytes from a UnityPy Mesh; raise if it has no geometry."""
    from UnityPy.helpers.MeshHelper import MeshHandler
    h = MeshHandler(m)
    h.process()
    positions = [(p[0], p[1], p[2]) for p in (h.m_Vertices or [])]
    if not positions:
        raise ValueError("mesh has no vertices for glb")
    normals = [(q[0], q[1], q[2]) for q in (h.m_Normals or [])] or None
    uvs = [(q[0], q[1]) for q in (h.m_UV0 or [])] or None
    tris = [list(s) for s in h.get_triangles()]
    return gltf.build_glb(positions, normals, uvs, tris,
                          name=str(getattr(m, "m_Name", "mesh")))


@register("Mesh")
def export_mesh(obj, dst, mesh_format="glb"):
    """Emit a mesh in one format (default glb), or both. glb carries everything
    the obj does (positions/normals/UV0/triangles), so glb-only is lossless vs
    the old obj+glb pair; the obj fallback guarantees no mesh is ever dropped."""
    dst = pathlib.Path(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    m = obj.read()
    if mesh_format == "obj":
        _write(dst, _obj_bytes(m))
        return None
    if mesh_format == "both":
        _write(dst, _obj_bytes(m))
        try:
            pathlib.Path(str(dst) + ".glb").write_bytes(_glb_bytes(m))
            return (None, [".glb"])
        except Exception:
            return None  # OBJ already written; glb unavailable for this mesh
    # default "glb": glb primary, obj fallback
    try:
        blob = _glb_bytes(m)
    except Exception:
        _write(dst, _obj_bytes(m))
        return None      # -> dst keeps its .obj
    _write(dst, blob)
    return ".glb"        # _place_outputs renames dst-stem + ".glb"
