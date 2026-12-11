import os, pathlib
from hbrip_worker.extract import _place_outputs


def test_place_primary_only(tmp_path):
    tmp = tmp_path / "Foo.part.png"; tmp.write_bytes(b"png")
    dst = tmp_path / "Foo.png"
    final = _place_outputs(tmp, dst, None)
    assert final == dst and dst.read_bytes() == b"png"


def test_place_suffix_override(tmp_path):
    tmp = tmp_path / "Foo.part.png"; tmp.write_bytes(b"raw")
    dst = tmp_path / "Foo.png"
    final = _place_outputs(tmp, dst, ".dds")
    assert final == tmp_path / "Foo.dds" and final.read_bytes() == b"raw"


def test_place_primary_plus_extras(tmp_path):
    tmp = tmp_path / "Foo.part.png"; tmp.write_bytes(b"png")
    (tmp_path / "Foo.part.png.dds").write_bytes(b"dds")     # extra written next to tmp
    dst = tmp_path / "Foo.png"
    final = _place_outputs(tmp, dst, (None, [".dds"]))
    assert final == dst and dst.read_bytes() == b"png"
    assert (tmp_path / "Foo.dds").read_bytes() == b"dds"
    assert not (tmp_path / "Foo.part.png.dds").exists()


def test_place_obj_plus_glb(tmp_path):
    tmp = tmp_path / "M.part.obj"; tmp.write_bytes(b"obj")
    (tmp_path / "M.part.obj.glb").write_bytes(b"glb")
    dst = tmp_path / "M.obj"
    final = _place_outputs(tmp, dst, (None, [".glb"]))
    assert final == dst and (tmp_path / "M.glb").read_bytes() == b"glb"
