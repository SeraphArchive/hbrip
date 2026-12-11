from __future__ import annotations
import pathlib
from . import register


@register("Font")
def export_font(obj, dst):
    """Export a Font asset's embedded ``m_FontData`` as ``.ttf``/``.otf``.

    Raises on an empty ``m_FontData`` (non-dynamic / placeholder fonts carry no
    bytes) so the object is recorded as a skip rather than written empty."""
    data = obj.read()
    fd = getattr(data, "m_FontData", None)
    if not fd:
        raise ValueError("empty m_FontData (non-dynamic or placeholder font)")
    raw = fd.encode("utf-8", "surrogateescape") if isinstance(fd, str) else bytes(fd)
    if not raw:
        raise ValueError("empty m_FontData")
    dst = pathlib.Path(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    dst.write_bytes(raw)
    return ".otf" if raw[:4] == b"OTTO" else ".ttf"
