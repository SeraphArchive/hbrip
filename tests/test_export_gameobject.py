import json
from hbrip_worker import config  # noqa
from hbrip_worker.exporters import get_exporter
from tests.test_export_mesh import _find
def test_gameobject_hierarchy(tmp_path):
    o = _find("GameObject", "census", "bsmp")
    dst = tmp_path/"go.hierarchy.json"; get_exporter("GameObject")(o, dst)
    d = json.loads(dst.read_text(encoding="utf-8"))
    assert "m_Name" in d and isinstance(d["components"], list)
    # at least one component type was resolved to a real name (not just "?")
    assert any(c.get("type") and c["type"] != "?" for c in d["components"])
