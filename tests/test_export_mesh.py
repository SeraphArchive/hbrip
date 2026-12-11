import glob
import pathlib
from tests.inputs import FIXTURES as _FIXTURES
import UnityPy
import pytest
from hbrip_worker import config  # noqa
from hbrip_worker.exporters import get_exporter, mesh
from hbrip_worker.extract import _place_outputs


def _find(type_name, *subdirs, base=str(_FIXTURES)):
    bundles = [p for sub in subdirs for p in pathlib.Path(base, sub).glob("*.bundle")]
    if not bundles:
        pytest.skip("local bundle fixtures not supplied")
    for f in sorted(bundles):
        for o in UnityPy.load(str(f)).objects:
            if o.type.name == type_name:
                return o
    raise AssertionError(f"no {type_name} in fixtures")


def test_mesh_glb_is_default(tmp_path):
    """Default mode emits ONE .glb (glTF magic), no .obj."""
    o = _find("Mesh", "census", "bsmp")
    dst = tmp_path / "m.obj"
    tmp = tmp_path / "m.part.obj"
    ret = get_exporter("Mesh")(o, tmp)            # default mesh_format="glb"
    final = _place_outputs(tmp, dst, ret)
    assert final == tmp_path / "m.glb"
    assert final.read_bytes()[:4] == b"glTF"
    assert not (tmp_path / "m.obj").exists()


def test_mesh_obj_only(tmp_path):
    """obj mode emits ONE .obj, no .glb."""
    o = _find("Mesh", "census", "bsmp")
    dst = tmp_path / "m.obj"
    tmp = tmp_path / "m.part.obj"
    ret = get_exporter("Mesh")(o, tmp, "obj")
    final = _place_outputs(tmp, dst, ret)
    assert final == dst and final.stat().st_size > 0
    txt = final.read_text(encoding="utf-8", errors="replace")
    assert "\nv " in txt or txt.startswith("v ") or "g " in txt
    assert not (tmp_path / "m.glb").exists()


def test_mesh_both_emits_obj_and_glb(tmp_path):
    """both mode preserves the old dual output."""
    o = _find("Mesh", "census", "bsmp")
    dst = tmp_path / "m.obj"
    tmp = tmp_path / "m.part.obj"
    ret = get_exporter("Mesh")(o, tmp, "both")
    final = _place_outputs(tmp, dst, ret)
    assert final == dst and final.stat().st_size > 0
    assert (tmp_path / "m.glb").read_bytes()[:4] == b"glTF"


def test_mesh_glb_falls_back_to_obj_on_failure(tmp_path, monkeypatch):
    """glb mode must never lose a mesh: a glb-build failure writes the .obj."""
    o = _find("Mesh", "census", "bsmp")
    monkeypatch.setattr(mesh, "_glb_bytes", lambda m: (_ for _ in ()).throw(ValueError("boom")))
    dst = tmp_path / "m.obj"
    tmp = tmp_path / "m.part.obj"
    ret = get_exporter("Mesh")(o, tmp, "glb")
    final = _place_outputs(tmp, dst, ret)
    assert final == dst and final.stat().st_size > 0   # fell back to .obj
    assert not (tmp_path / "m.glb").exists()
