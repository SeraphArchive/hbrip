import json
from hbrip_worker import config  # noqa
from hbrip_worker.exporters import get_exporter
from tests.test_export_mesh import _find  # reuse the fixture finder
def test_material_json(tmp_path):
    o = _find("Material", "census", "bsmp")
    dst = tmp_path/"mat.json"; get_exporter("Material")(o, dst)
    d = json.loads(dst.read_text(encoding="utf-8")); assert "m_Name" in d and "m_Shader" in d
def test_animclip_json(tmp_path):
    o = _find("AnimationClip", "census", "bsmp")
    dst = tmp_path/"anim.json"; get_exporter("AnimationClip")(o, dst)
    d = json.loads(dst.read_text(encoding="utf-8")); assert "m_Name" in d
