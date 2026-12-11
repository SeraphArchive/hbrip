"""Consolidated prefab hierarchy: one JSON per root, children + component
MonoBehaviours folded in (lossless), instead of one file per GameObject (6.7M)
and per component (5.6M).

Drives the traversal helpers on Hierarchy and the recursive exporter.
"""
import json
from hbrip_worker.naming import Hierarchy
from hbrip_worker.exporters.gameobject import export_hierarchy


def _pptr(pid, fid=0):
    return {"m_FileID": fid, "m_PathID": pid}


class _File:
    def __init__(self, name, externals=()):
        self.name = name
        self.externals = [type("E", (), {"path": p})() for p in externals]


class _Obj:
    def __init__(self, path_id, type_name, file, tt=None):
        self.path_id = path_id
        self.type = type("T", (), {"name": type_name})()
        self.assets_file = file
        self._tt = tt or {}

    def read_typetree(self):
        return self._tt


class _Env:
    def __init__(self, objs):
        self.objects = objs


def _closure():
    """Foo.prefab (root) -> Bar (child) -> [Transform, MonoBehaviour BarController].
    Plus a standalone ScriptableObject asset (null m_GameObject).
    MonoScript lives in a second CAB (cross-file)."""
    main = _File("CAB-main", externals=["archive:/CAB-5c50/CAB-5c50"])
    scr = _File("CAB-5c50")  # CAB names must be hex (the _CAB regex only accepts hex)

    root = _Obj(1, "GameObject", main, {"m_Name": "Foo", "m_IsActive": True,
                                        "m_Component": [{"component": _pptr(2)}]})
    root_tr = _Obj(2, "Transform", main, {"m_GameObject": _pptr(1), "m_Father": _pptr(0),
                                          "m_Children": [_pptr(4)]})
    child = _Obj(3, "GameObject", main, {"m_Name": "Bar", "m_IsActive": True,
                                         "m_Component": [{"component": _pptr(4)},
                                                         {"component": _pptr(5)}]})
    child_tr = _Obj(4, "Transform", main, {"m_GameObject": _pptr(3), "m_Father": _pptr(2),
                                           "m_Children": []})
    comp = _Obj(5, "MonoBehaviour", main, {"m_GameObject": _pptr(3),
                                           "m_Script": _pptr(100, fid=1),
                                           "m_Name": "", "speed": 42})
    script = _Obj(100, "MonoScript", scr, {"m_ClassName": "BarController"})
    asset_so = _Obj(6, "MonoBehaviour", main, {"m_GameObject": _pptr(0),
                                               "m_Script": _pptr(0), "m_Name": "Config"})
    env = _Env([root, root_tr, child, child_tr, comp, script, asset_so])
    h = Hierarchy(env, {1: "Assets/UI/Foo.prefab"})
    return h, dict(root=root, child=child, comp=comp, asset_so=asset_so)


def test_is_tree_root_distinguishes_root_from_child():
    h, o = _closure()
    assert h.is_tree_root(o["root"], {"CAB-main"}) is True
    assert h.is_tree_root(o["child"], {"CAB-main"}) is False


def test_child_gos_lists_same_bundle_children():
    h, o = _closure()
    kids = h.child_gos(o["root"], {"CAB-main"})
    assert [k.path_id for k in kids] == [3]


def test_mb_owner_resolves_component_owner_and_null_for_asset():
    h, o = _closure()
    assert h.mb_owner(o["comp"]).path_id == 3       # component -> owning GO
    assert h.mb_owner(o["asset_so"]) is None         # ScriptableObject asset


def test_export_hierarchy_nests_children(tmp_path):
    h, o = _closure()
    dst = tmp_path / "Foo.prefab.hierarchy.json"
    export_hierarchy(o["root"], h, dst, {"CAB-main"})
    d = json.loads(dst.read_text(encoding="utf-8"))
    assert d["m_Name"] == "Foo"
    assert len(d["children"]) == 1
    assert d["children"][0]["m_Name"] == "Bar"


def test_export_hierarchy_inlines_component_class_and_data(tmp_path):
    h, o = _closure()
    dst = tmp_path / "Foo.prefab.hierarchy.json"
    export_hierarchy(o["root"], h, dst, {"CAB-main"})
    d = json.loads(dst.read_text(encoding="utf-8"))
    bar = d["children"][0]
    mb = next(c for c in bar["components"] if c["type"] == "MonoBehaviour")
    assert mb["class"] == "BarController"     # script class resolved (cross-file)
    assert mb["data"]["speed"] == 42          # component typetree inlined (lossless)
