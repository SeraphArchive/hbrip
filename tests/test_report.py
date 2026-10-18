import json
import pathlib
from hbrip.report import merge_into, write_report


def test_merge_into_accumulates():
    acc = {}
    merge_into(acc, {"skipped_type": {"Shader": 2}, "truncated": 1}, exported=5)
    merge_into(acc, {"skipped_type": {"Shader": 1, "Font": 3}, "truncated": 0}, exported=2)
    assert acc["exported_files"] == 7
    assert acc["truncated_bundles"] == 1
    assert acc["skipped_types"] == {"Shader": 3, "Font": 3}


def test_merge_into_handles_empty_counts():
    acc = {}
    merge_into(acc, {}, exported=3)
    merge_into(acc, None, exported=0)
    assert acc["exported_files"] == 3 and acc["truncated_bundles"] == 0


def test_write_report(tmp_path):
    un = tmp_path / "assets" / "_unnamed" / "GameObject"
    un.mkdir(parents=True)
    (un / "x.hierarchy.json").write_text("{}", encoding="utf-8")
    (tmp_path / "assets" / "Assets").mkdir()
    (tmp_path / "assets" / "Assets" / "a.png").write_bytes(b"12345")
    acc = {"exported_files": 10, "skipped_types": {"Shader": 4}, "truncated_bundles": 2}
    p = write_report(tmp_path, acc, catalog_summary={"addresses": 100})
    r = json.loads(pathlib.Path(p).read_text(encoding="utf-8"))
    assert r["exported_files"] == 10
    assert r["skipped_types"] == {"Shader": 4}
    assert r["truncated_bundles"] == 2
    assert r["unnamed"]["GameObject"] == 1
    assert r["sizes"]["assets"]["files"] >= 2
    assert r["catalog"] == {"addresses": 100}
