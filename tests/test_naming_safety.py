"""Windows path-segment safety + cross-worker collision safety for naming.

These pin the fixes for the crash categories observed in a real run's
``_skipped.log``:
  * ``OSError 22 Invalid argument`` (722x): ``(Clone)``-chained m_Names blow past
    the 255-char NTFS component limit.
  * ``FileNotFoundError 2`` (32x) + leading-space files: Windows silently drops
    trailing spaces/dots from path components, so the dir created and the file
    path written disagree.
  * ``PermissionError WinError 5`` (13x): two worker processes race to
    ``os.replace`` onto the SAME ``_unnamed/<type>/<name>`` path (per-bundle
    dedupe can't see across workers).
"""
from hbrip_worker.naming import Hierarchy, output_path_for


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


def _prefab(child_name, root_id=1):
    """One-child prefab fixture; returns (Hierarchy, child_obj)."""
    main = _File("CAB-1")
    root = _Obj(root_id, "GameObject", main, {"m_Name": "Root", "m_Component": [{"component": _pptr(2)}]})
    rtr = _Obj(2, "Transform", main, {"m_GameObject": _pptr(root_id), "m_Father": _pptr(0)})
    child = _Obj(3, "GameObject", main, {"m_Name": child_name, "m_Component": [{"component": _pptr(4)}]})
    ctr = _Obj(4, "Transform", main, {"m_GameObject": _pptr(3), "m_Father": _pptr(2)})
    h = Hierarchy(_Env([root, rtr, child, ctr]), {root_id: "Assets/P.prefab"})
    return h, child


def test_trailing_space_stripped_from_segment(tmp_path):
    h, child = _prefab("Attack Kazekiri ")  # trailing space (real HBR effect node)
    p = output_path_for(child, h, tmp_path, ".hierarchy.json")
    seg = p.name
    assert seg == "Attack Kazekiri.hierarchy.json"


def test_trailing_dot_stripped_from_segment(tmp_path):
    h, child = _prefab("Frame.")
    p = output_path_for(child, h, tmp_path, ".hierarchy.json")
    assert p.name == "Frame.hierarchy.json"


def test_long_segment_capped_under_255(tmp_path):
    name = "LocationPlayableClip" + "(Clone)" * 40  # ~300 chars
    h, child = _prefab(name)
    p = output_path_for(child, h, tmp_path, ".hierarchy.json")
    # every path component must fit the NTFS 255-unit component limit, with room
    # left for the ".part.<pid>" temp marker and the exporter suffix.
    for part in p.relative_to(tmp_path).parts:
        assert len(part) <= 255


def test_distinct_long_names_do_not_collapse(tmp_path):
    h1, c1 = _prefab("LocationPlayableClip" + "(Clone)" * 40)
    h2, c2 = _prefab("LocationPlayableClip" + "(Clone)" * 41)  # one more (Clone)
    p1 = output_path_for(c1, h1, tmp_path, ".hierarchy.json")
    p2 = output_path_for(c2, h2, tmp_path, ".hierarchy.json")
    assert p1.name != p2.name  # truncation must not merge two different assets


def test_long_name_segment_is_stable(tmp_path):
    name = "X" * 400
    h1, c1 = _prefab(name)
    h2, c2 = _prefab(name)
    assert output_path_for(c1, h1, tmp_path, ".hierarchy.json").name == \
           output_path_for(c2, h2, tmp_path, ".hierarchy.json").name


def test_reserved_device_name_escaped(tmp_path):
    # A GameObject literally named "NUL"/"CON" can't become a bare path component
    # on Windows (reserved device names).
    f = _File("CAB-1")
    o = _Obj(7, "GameObject", f, {"m_Name": "NUL", "m_Component": []})
    h = Hierarchy(_Env([o]), {})
    p = output_path_for(o, h, tmp_path, ".hierarchy.json")
    assert p.stem.split(".")[0].upper() != "NUL"


def test_unnamed_path_is_cab_qualified(tmp_path):
    # Two same-named GameObjects from DIFFERENT cabs (i.e. different worker
    # processes) must not target the same _unnamed path.
    a = _Obj(10, "GameObject", _File("CAB-aaaa"), {"m_Name": "Back", "m_Component": []})
    b = _Obj(10, "GameObject", _File("CAB-bbbb"), {"m_Name": "Back", "m_Component": []})
    pa = output_path_for(a, Hierarchy(_Env([a]), {}), tmp_path, ".hierarchy.json")
    pb = output_path_for(b, Hierarchy(_Env([b]), {}), tmp_path, ".hierarchy.json")
    assert pa != pb
    assert "CAB-aaaa" in str(pa) and "CAB-bbbb" in str(pb)


def test_container_lookup_is_cab_scoped(tmp_path):
    # path_id is unique only per file (catalog-wide: 13.0M distinct path_id vs
    # 29.26M distinct (cab, path_id)). An asset must not inherit a different
    # cab's container path just because they share a path_id -- a real risk now
    # that the transitive closure loads many cabs into one env.
    a = _Obj(50, "Texture2D", _File("CAB-aaaa"), {"m_Name": "A"})
    b = _Obj(50, "Texture2D", _File("CAB-bbbb"), {"m_Name": "B"})  # same path_id, other cab
    h = Hierarchy(_Env([a, b]), {("CAB-aaaa", 50): "Assets/Tex/A.png"})  # names ONLY a
    pa = output_path_for(a, h, tmp_path, ".png")
    pb = output_path_for(b, h, tmp_path, ".png")
    assert pa == tmp_path / "Assets" / "Tex" / "A.png"
    assert "_unnamed" in str(pb)  # b is not misnamed as A's path

