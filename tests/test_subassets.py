import json
import os
from hbrip_worker.naming import Hierarchy
from hbrip_worker.jsonutil import to_jsonable
from hbrip_worker.exporters.subassets import subasset_entry, map_path, write_map


class _File:
    def __init__(self, name, externals=()):
        self.name = name
        self.externals = [type("E", (), {"path": p})() for p in externals]


class _Obj:
    def __init__(self, path_id, type_name, file, tt):
        self.path_id = path_id
        self.type = type("T", (), {"name": type_name})()
        self.assets_file = file
        self._tt = tt

    def read_typetree(self):
        return self._tt


class _Env:
    def __init__(self, objs):
        self.objects = objs


def _hier():
    main = _File("CAB-main", externals=["archive:/CAB-5c50/CAB-5c50"])
    scr = _File("CAB-5c50")
    orphan = _Obj(7, "MonoBehaviour", main,
                  {"m_GameObject": {"m_FileID": 0, "m_PathID": 0},
                   "m_Script": {"m_FileID": 1, "m_PathID": 100},
                   "m_Name": "01_Sky", "speed": 42})
    script = _Obj(100, "MonoScript", scr, {"m_ClassName": "ActivationTrack"})
    h = Hierarchy(_Env([orphan, script]), {})
    return h, orphan


def test_subasset_entry_is_lossless():
    h, orphan = _hier()
    e = subasset_entry(orphan, h)
    assert e["m_Name"] == "01_Sky"
    assert e["class"] == "ActivationTrack"          # MonoScript class resolved (cross-file)
    assert e["data"] == to_jsonable(orphan.read_typetree())   # full typetree, lossless
    assert e["data"]["speed"] == 42


def test_map_path_is_cab_qualified(tmp_path):
    assert map_path(tmp_path, "CAB-main") == tmp_path / "_unnamed" / "subassets" / "CAB-main.json"


def test_write_map_writes_keyed_json(tmp_path):
    h, orphan = _hier()
    entries = {str(orphan.path_id): subasset_entry(orphan, h)}
    final = write_map(tmp_path, "CAB-main", entries, os.replace)
    assert final == tmp_path / "_unnamed" / "subassets" / "CAB-main.json"
    loaded = json.loads(final.read_text(encoding="utf-8"))
    assert list(loaded) == ["7"] and loaded["7"]["m_Name"] == "01_Sky"
