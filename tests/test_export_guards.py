"""Per-object export guards: a single malformed asset must fail with a clean,
recordable error, not an opaque OS/TypeError that obscures the skip log.

Reproduces two real ``_skipped.log`` categories:
  * Mesh ``TypeError: data must be str, not bool`` -- UnityPy ``Mesh.export()``
    returns a non-str for a degenerate mesh, then ``write_text`` chokes.
  * Texture2D ``PermissionError [Errno 13]`` -- a font
    "Texture2D" whose stream resource resolves to the CWD directory.
"""
import pytest
from hbrip_worker import config  # noqa
from hbrip_worker.exporters import get_exporter


def test_mesh_export_nonstr_raises_clean_error(tmp_path):
    class _Mesh:
        m_Name = "degenerate"

        def export(self):
            return False  # UnityPy returns a falsy non-str for an empty mesh

    class _Obj:
        def read(self):
            return _Mesh()

    with pytest.raises(ValueError):
        get_exporter("Mesh")(_Obj(), tmp_path / "m.obj")


def test_texture_unreadable_resource_raises_clean_error(tmp_path):
    class _Tex:
        m_TextureFormat = 1
        m_Width = 4
        m_Height = 4
        m_MipCount = 1

        @property
        def image(self):
            raise PermissionError(13, "Permission denied", str(tmp_path))

        def get_image_data(self):
            raise PermissionError(13, "Permission denied", str(tmp_path))

    class _Obj:
        def read(self):
            return _Tex()

    with pytest.raises(ValueError):
        get_exporter("Texture2D")(_Obj(), tmp_path / "t.png")
