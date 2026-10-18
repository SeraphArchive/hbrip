from __future__ import annotations
import json, pathlib
from . import register
from ..jsonutil import to_jsonable
def _objmap(sf):
    # UnityPy SerializedFile exposes an object map; try common shapes.
    m = getattr(sf, "objects", None)
    if isinstance(m, dict): return m
    # fallback: build {path_id: reader}
    return {o.path_id: o for o in getattr(sf, "objects", []) } if m else {}
def _resolve(sf, pptr):
    if not isinstance(pptr, dict): return None
    if pptr.get("m_FileID", 0) != 0: return None  # cross-file ref: leave unresolved
    pid = pptr.get("m_PathID")
    return _objmap(sf).get(pid) if pid else None
@register("GameObject")
def export_gameobject(obj, dst):
    dst = pathlib.Path(dst); dst.parent.mkdir(parents=True, exist_ok=True)
    sf = obj.assets_file
    tt = obj.read_typetree()
    comps = []
    transform_summary = None
    for c in tt.get("m_Component", []):
        cp = c.get("component") if isinstance(c, dict) else None
        if cp is None and isinstance(c, dict):
            cp = c  # some versions store the PPtr directly
        r = _resolve(sf, cp)
        tname = r.type.name if r is not None else "?"
        comps.append({"type": tname, "m_PathID": (cp or {}).get("m_PathID")})
        if tname in ("Transform", "RectTransform") and r is not None:
            transform_summary = _transform_summary(r.read_typetree())
    node = {
        "m_Name": tt.get("m_Name"), "m_PathID": obj.path_id,
        "m_Layer": tt.get("m_Layer"), "m_Tag": tt.get("m_Tag"),
        "m_IsActive": tt.get("m_IsActive"),
        "components": comps, "transform": transform_summary,
    }
    dst.write_text(json.dumps(node, ensure_ascii=False, indent=1), encoding="utf-8")


def _transform_summary(ttt):
    return {
        "m_Father": (ttt.get("m_Father") or {}).get("m_PathID"),
        "m_Children": [(ch or {}).get("m_PathID") for ch in ttt.get("m_Children", [])],
        "m_LocalPosition": ttt.get("m_LocalPosition"),
        "m_LocalRotation": ttt.get("m_LocalRotation"),
        "m_LocalScale": ttt.get("m_LocalScale"),
    }


def build_node(go, hier, target_cabs=None, _seen=None):
    """Recursively describe a GameObject as one node of a consolidated prefab
    tree: its components (with each component MonoBehaviour's script class and
    full typetree inlined -- lossless), its transform, and its same-bundle
    children. Replaces one-file-per-GameObject (6.7M) + one-file-per-component
    MonoBehaviour (5.6M) with one file per hierarchy root."""
    if _seen is None:
        _seen = set()
    key = (getattr(getattr(go, "assets_file", None), "name", None), go.path_id)
    if key in _seen:  # cycle guard (malformed hierarchies)
        return {"m_Name": hier._tree(go).get("m_Name"), "m_PathID": go.path_id, "_cycle": True}
    _seen.add(key)
    tt = hier._tree(go)
    comps = []
    transform_summary = None
    for c in tt.get("m_Component", []) or []:
        cp = c.get("component") if isinstance(c, dict) else None
        if cp is None and isinstance(c, dict):
            cp = c
        r = hier.resolve(go, cp)
        tname = r.type.name if r is not None else "?"
        entry = {"type": tname, "m_PathID": (cp or {}).get("m_PathID")}
        if r is not None and tname in ("MonoBehaviour", "ScriptableObject"):
            cls = hier.class_name(r)
            if cls:
                entry["class"] = cls
            try:
                entry["data"] = to_jsonable(r.read_typetree())
            except Exception:
                entry["data"] = None
        comps.append(entry)
        if tname in ("Transform", "RectTransform") and r is not None:
            transform_summary = _transform_summary(r.read_typetree())
    return {
        "m_Name": tt.get("m_Name"), "m_PathID": go.path_id,
        "m_Layer": tt.get("m_Layer"), "m_Tag": tt.get("m_Tag"),
        "m_IsActive": tt.get("m_IsActive"),
        "components": comps, "transform": transform_summary,
        "children": [build_node(ch, hier, target_cabs, _seen)
                     for ch in hier.child_gos(go, target_cabs)],
    }


def export_hierarchy(root, hier, dst, target_cabs=None):
    """Write the consolidated hierarchy rooted at ``root`` to ``dst``."""
    dst = pathlib.Path(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    node = build_node(root, hier, target_cabs)
    dst.write_text(json.dumps(node, ensure_ascii=False, indent=1), encoding="utf-8")
