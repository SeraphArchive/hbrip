import json, UnityPy
from hbrip_worker import config  # noqa
from hbrip_worker.exporters import get_exporter


def test_mono_json(samples, tmp_path):
    env = UnityPy.load(str(samples / "bsmp" / "74a66ddd07c5bea6cddbc4e8681f1f46.bundle"))
    obj = next(o for o in env.objects if o.type.name == "MonoBehaviour")
    dst = tmp_path / "m.json"
    get_exporter("MonoBehaviour")(obj, dst)
    d = json.loads(dst.read_text(encoding="utf-8"))
    assert isinstance(d, dict) and "m_Name" in d
