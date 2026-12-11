import pytest
from hbrip_worker.exporters import get_exporter
from hbrip_worker.exporters.font import export_font


class _FontData:
    def __init__(self, b):
        self.m_FontData = b


class _Obj:
    def __init__(self, b):
        self._b = b

    def read(self):
        return _FontData(self._b)


def test_font_registered():
    assert get_exporter("Font") is not None


def test_export_font_ttf(tmp_path):
    dst = tmp_path / "F"
    ret = export_font(_Obj(b"\x00\x01\x00\x00rest-of-font"), dst)
    assert ret == ".ttf"
    assert dst.read_bytes().startswith(b"\x00\x01\x00\x00")


def test_export_font_otf(tmp_path):
    ret = export_font(_Obj(b"OTTO----glyf"), tmp_path / "F")
    assert ret == ".otf"


def test_export_font_empty_raises(tmp_path):
    with pytest.raises(Exception):
        export_font(_Obj(b""), tmp_path / "F")
