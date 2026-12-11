import UnityPy
import pathlib
from tests.inputs import FIXTURES as _FIXTURES
from hbrip_worker import config  # noqa
from hbrip_worker.exporters import get_exporter


def test_texture_png(samples, tmp_path):
    env = UnityPy.load(str(samples / "bsmp" / "784ee7029c83bcff81045c9236c30f74.bundle"))
    obj = next(o for o in env.objects if o.type.name == "Texture2D")
    dst = tmp_path / "t.png"
    get_exporter("Texture2D")(obj, dst)
    assert dst.exists() and dst.stat().st_size > 0
    from PIL import Image
    assert Image.open(dst).size[0] > 0


import glob
import UnityPy
from PIL import Image
from hbrip_worker import config  # noqa
from hbrip_worker.exporters import get_exporter
from hbrip_worker.extract import _place_outputs

_BASE = str(_FIXTURES)


def _find_bc6h():
    for f in pathlib.Path(_BASE).rglob("*.bundle"):
        try:
            env = UnityPy.load(str(f))
        except Exception:
            continue
        for o in env.objects:
            if o.type.name == "Texture2D":
                d = o.read()
                if int(getattr(d, "m_TextureFormat", 0)) == 24:
                    return o
    return None


def test_bc6h_emits_png_and_dds(tmp_path):
    o = _find_bc6h()
    if o is None:
        import pytest
        pytest.skip("no BC6H Texture2D in samples")
    dst = tmp_path / "tex.png"
    tmp = tmp_path / "tex.part.png"
    ret = get_exporter("Texture2D")(o, tmp)
    final = _place_outputs(tmp, dst, ret)
    assert final == dst
    Image.open(dst).verify()                                  # valid PNG
    assert (tmp_path / "tex.dds").read_bytes()[:4] == b"DDS "  # fidelity DDS sibling


def test_empty_zero_dim_texture_raises_clean_valueerror(tmp_path):
    """A 0x0 texture (e.g. a dynamic-font atlas placeholder: m_StreamData empty,
    width=height=0) has no pixel data. ``_fallback`` must reject it with a clear
    ValueError BEFORE asking UnityPy for image data -- UnityPy resolves the empty
    stream path against the CWD and raises an opaque ``PermissionError: ...<cwd>``
    that misleadingly looks like a path/permission bug."""
    import pytest
    from hbrip_worker.exporters import texture
    reached = {"data": False}

    class _D:
        m_Width = 0
        m_Height = 0
        m_TextureFormat = 4

        def get_image_data(self):
            reached["data"] = True
            raise PermissionError(13, "Permission denied", "<cwd>")

    with pytest.raises(ValueError):
        texture._fallback(_D(), tmp_path / "x.png")
    assert reached["data"] is False, "0x0 texture must be rejected before reading image data"
