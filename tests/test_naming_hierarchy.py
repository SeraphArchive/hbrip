"""Hierarchy-aware naming for prefab sub-assets (child GameObjects + components).

These are unit tests over a hand-built fake closure whose object shapes mirror
what UnityPy actually surfaces (verified against a real bundle):
  - GameObject.read_typetree() -> {"m_Name", "m_Component": [{"component": PPtr}]}
  - Transform.read_typetree()  -> {"m_GameObject": PPtr, "m_Father": PPtr}
  - MonoBehaviour.read_typetree() -> {"m_GameObject": PPtr, "m_Script": PPtr}
  - MonoScript.read_typetree() -> {"m_ClassName": str}
A PPtr is {"m_FileID": int, "m_PathID": int}; m_FileID==0 means same file,
otherwise it is a 1-based index into the SerializedFile's externals list.
"""
from hbrip_worker.naming import Hierarchy, output_path_for


def _pptr(pid, fid=0):
    return {"m_FileID": fid, "m_PathID": pid}


class _Ext:
    def __init__(self, path):
        self.path = path


class _File:
    def __init__(self, name, externals=()):
        self.name = name
        self.externals = [_Ext(p) for p in externals]


class _Obj:
    def __init__(self, path_id, type_name, file, tt=None):
        self.path_id = path_id
        self.type = type("T", (), {"name": type_name})()
        self.assets_file = file
        self._tt = tt or {}

    def read_typetree(self):
        return self._tt


class _Env:
    def __init__(self, objects):
        self.objects = objects


def _build():
    """A 2-level UI prefab in one CAB, with its MonoScripts in a second CAB.

    Foo.prefab (root GO, has container)
      └─ Bar (child GO)
           └─ MonoBehaviour: class BarController (script lives cross-file)
    """
    # Real CAB names are hex (CAB-99bc30...); the _CAB regex only accepts hex,
    # so fixtures must use hex names too or cross-file resolution won't match.
    main = _File("CAB-deadbeef01", externals=["archive:/CAB-a1a1a1a1/CAB-a1a1a1a1"])
    scripts = _File("CAB-a1a1a1a1")

    # Root prefab GameObject + its Transform
    root_go = _Obj(1, "GameObject", main, {
        "m_Name": "Foo",
        "m_Component": [{"component": _pptr(2)}],
    })
    root_tr = _Obj(2, "Transform", main, {
        "m_GameObject": _pptr(1),
        "m_Father": _pptr(0),  # null
    })
    # Child GameObject + its Transform (father = root transform)
    child_go = _Obj(3, "GameObject", main, {
        "m_Name": "Bar",
        "m_Component": [{"component": _pptr(4)}, {"component": _pptr(5)}],
    })
    child_tr = _Obj(4, "Transform", main, {
        "m_GameObject": _pptr(3),
        "m_Father": _pptr(2),
    })
    # MonoBehaviour component on the child, script is cross-file (m_FileID=1)
    mb = _Obj(5, "MonoBehaviour", main, {
        "m_GameObject": _pptr(3),
        "m_Script": _pptr(100, fid=1),
        "m_Name": "",
    })
    script = _Obj(100, "MonoScript", scripts, {"m_ClassName": "BarController"})

    env = _Env([root_go, root_tr, child_go, child_tr, mb, script])
    container = {1: "Assets/UI/Foo.prefab"}
    return env, container, dict(root_go=root_go, child_go=child_go, mb=mb)


def test_child_gameobject_nests_under_prefab_path(tmp_path):
    env, container, o = _build()
    h = Hierarchy(env, container)
    p = output_path_for(o["child_go"], h, tmp_path, ".hierarchy.json")
    assert p == tmp_path / "Assets" / "UI" / "Foo.prefab" / "Bar.hierarchy.json"


def test_monobehaviour_named_by_owner_and_class(tmp_path):
    env, container, o = _build()
    h = Hierarchy(env, container)
    p = output_path_for(o["mb"], h, tmp_path, ".json")
    assert p == tmp_path / "Assets" / "UI" / "Foo.prefab" / "Bar.BarController.json"


def test_root_gameobject_still_uses_container_path(tmp_path):
    env, container, o = _build()
    h = Hierarchy(env, container)
    p = output_path_for(o["root_go"], h, tmp_path, ".hierarchy.json")
    # root has a container entry -> named branch (ext appended to the .prefab name)
    assert p == tmp_path / "Assets" / "UI" / "Foo.prefab.hierarchy.json"


def test_cross_file_pptr_resolves_via_externals(tmp_path):
    env, container, o = _build()
    h = Hierarchy(env, container)
    mono = o["mb"]
    script = h.resolve(mono, mono.read_typetree()["m_Script"])
    assert script is not None and script.read_typetree()["m_ClassName"] == "BarController"


def test_orphan_gameobject_uses_m_name(tmp_path):
    # A GameObject with no rooted ancestor can't be placed in the prefab tree,
    # but its own m_Name is still better than the raw path_id.
    f = _File("CAB-aa00bb11")
    orphan = _Obj(42, "GameObject", f, {"m_Name": "Floating", "m_Component": []})
    env = _Env([orphan])
    h = Hierarchy(env, {})
    p = output_path_for(orphan, h, tmp_path, ".hierarchy.json")
    assert p == tmp_path / "_unnamed" / "GameObject" / "CAB-aa00bb11" / "Floating.hierarchy.json"


def test_orphan_scriptableobject_named_by_m_name(tmp_path):
    # A MonoBehaviour asset (ScriptableObject) has a null m_GameObject but a real
    # m_Name -> name it by m_Name, not the path_id hash.
    f = _File("CAB-aa00bb11")
    so = _Obj(55, "MonoBehaviour", f, {
        "m_GameObject": _pptr(0),   # null owner -> it's an asset, not a component
        "m_Script": _pptr(0),
        "m_Name": "UIKeyMapIconDefinition",
    })
    env = _Env([so])
    h = Hierarchy(env, {})
    p = output_path_for(so, h, tmp_path, ".json")
    assert p == tmp_path / "_unnamed" / "MonoBehaviour" / "CAB-aa00bb11" / "UIKeyMapIconDefinition.json"


def test_orphan_material_uses_m_name(tmp_path):
    # The m_Name fallback is general: any unnamed asset with a real m_Name uses
    # it (Materials, Textures, ...), not just GameObjects/MonoBehaviours.
    f = _File("CAB-aa00bb11")
    mat = _Obj(88, "Material", f, {"m_Name": "char_body_mat"})
    env = _Env([mat])
    h = Hierarchy(env, {})
    p = output_path_for(mat, h, tmp_path, ".json")
    assert p == tmp_path / "_unnamed" / "Material" / "CAB-aa00bb11" / "char_body_mat.json"


def test_monobehaviour_unresolved_owner_and_no_name_falls_back(tmp_path):
    f = _File("CAB-aa00bb11")
    mb = _Obj(7, "MonoBehaviour", f, {
        "m_GameObject": _pptr(0),   # null owner
        "m_Script": _pptr(0),
        "m_Name": "",               # no name either -> path_id
    })
    env = _Env([mb])
    h = Hierarchy(env, {})
    p = output_path_for(mb, h, tmp_path, ".json")
    assert p == tmp_path / "_unnamed" / "MonoBehaviour" / "CAB-aa00bb11" / "7.json"


def test_name_parts_are_sanitized(tmp_path):
    # GO names can contain characters illegal in Windows paths or path separators.
    main = _File("CAB-main")
    root = _Obj(1, "GameObject", main, {"m_Name": "Root", "m_Component": [{"component": _pptr(2)}]})
    rtr = _Obj(2, "Transform", main, {"m_GameObject": _pptr(1), "m_Father": _pptr(0)})
    child = _Obj(3, "GameObject", main, {"m_Name": "a:b/c (1)", "m_Component": [{"component": _pptr(4)}]})
    ctr = _Obj(4, "Transform", main, {"m_GameObject": _pptr(3), "m_Father": _pptr(2)})
    env = _Env([root, rtr, child, ctr])
    h = Hierarchy(env, {1: "Assets/Root.prefab"})
    p = output_path_for(child, h, tmp_path, ".hierarchy.json")
    assert p == tmp_path / "Assets" / "Root.prefab" / "a_b_c (1).hierarchy.json"
