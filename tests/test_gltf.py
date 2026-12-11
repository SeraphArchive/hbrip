import json, struct
from hbrip_worker.gltf import build_glb


def test_build_glb_minimal_triangle():
    pos = [(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, 1.0, 0.0)]
    glb = build_glb(pos, None, None, [[(0, 1, 2)]], name="t")
    assert glb[:4] == b"glTF"
    ver, total = struct.unpack_from("<II", glb, 4)
    assert ver == 2 and total == len(glb)
    jlen, = struct.unpack_from("<I", glb, 12)
    assert glb[16:20] == b"JSON"
    doc = json.loads(glb[20:20 + jlen])
    assert doc["asset"]["version"] == "2.0"
    pacc = doc["accessors"][doc["meshes"][0]["primitives"][0]["attributes"]["POSITION"]]
    assert pacc["type"] == "VEC3" and pacc["count"] == 3
    assert any(a["type"] == "SCALAR" for a in doc["accessors"])  # indices


def test_build_glb_with_normals_uv():
    pos = [(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, 1.0, 0.0)]
    nrm = [(0.0, 0.0, 1.0)] * 3
    uv = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0)]
    glb = build_glb(pos, nrm, uv, [[(0, 1, 2)]], name="t")
    jlen, = struct.unpack_from("<I", glb, 12)
    doc = json.loads(glb[20:20 + jlen])
    attrs = doc["meshes"][0]["primitives"][0]["attributes"]
    assert "NORMAL" in attrs and "TEXCOORD_0" in attrs
