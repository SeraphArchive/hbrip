from __future__ import annotations
import pathlib
from . import register
from ..dds import build_dds, flip_bc_vertical, mip0_size, ROW_SEPARABLE, UNITY_TO_DXGI


def _save_image(img, dst):
    dst = pathlib.Path(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    img.save(dst, format="PNG")


def _fallback(d, dst):
    """A texture UnityPy can't render to PNG.

    BC6H (fmt 24, HDR): tonemapped, correctly-oriented PNG (primary) + a fidelity
    DDS sibling with the true HDR block data in Unity's native orientation (a
    lossless BC6H flip is impossible without re-encoding). Row-separable BC1-5
    that reach here: flip-corrected DDS. Else: raw .fmt<N>.bin.
    """
    # A 0x0 texture (e.g. a dynamic-font atlas placeholder: empty m_StreamData,
    # width=height=0) has no pixel data at all. Reject it up front with a clear
    # message: otherwise d.get_image_data() below asks UnityPy to read a stream whose
    # path is empty, which UnityPy resolves against the CWD and raises an opaque
    # PermissionError against the current directory produces misleading skips in a real
    # run that look like a path/permission bug rather than "this texture is empty".
    if int(getattr(d, "m_Width", 0)) == 0 or int(getattr(d, "m_Height", 0)) == 0:
        raise ValueError("empty texture (0x0) -- no atlas data (e.g. a dynamic-font placeholder)")
    fmt = int(d.m_TextureFormat)
    # Some "Texture2D" objects (e.g. fonts) carry a stream resource that UnityPy
    # resolves to a bogus path (the CWD), raising PermissionError/OSError. Treat
    # any read failure as "no data" so it becomes a clean recordable skip rather
    # than an opaque OS error pointing at the working directory.
    try:
        raw = bytes(d.get_image_data() or b"")
    except Exception as e:
        raise ValueError(f"unreadable texture stream data: {e}")
    if not raw:
        raise ValueError("no texture data")
    w, h = int(d.m_Width), int(d.m_Height)
    dst = pathlib.Path(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)

    if fmt == 24:  # BC6H
        from texture2ddecoder import decode_bc6
        from PIL import Image
        rgba = bytes(decode_bc6(raw, w, h))
        img = Image.frombytes("RGBA", (w, h), rgba).transpose(Image.Transpose.FLIP_TOP_BOTTOM)
        _save_image(img, dst)  # primary PNG (dst already .png)
        mips = int(getattr(d, "m_MipCount", 1) or 1)
        pathlib.Path(str(dst) + ".dds").write_bytes(build_dds(w, h, UNITY_TO_DXGI[24], raw, mips))
        return (None, [".dds"])

    dxgi = UNITY_TO_DXGI.get(fmt)
    if dxgi is not None:
        if fmt in ROW_SEPARABLE:
            top = raw[: mip0_size(w, h, fmt)]
            dst.write_bytes(build_dds(w, h, dxgi, flip_bc_vertical(top, w, h, fmt), 1))
        else:
            mips = int(getattr(d, "m_MipCount", 1) or 1)
            dst.write_bytes(build_dds(w, h, dxgi, raw, mips))
        return ".dds"

    dst.write_bytes(raw)
    return f".fmt{fmt}.bin"


@register("Texture2D")
def export_texture(obj, dst):
    d = obj.read()
    try:
        img = d.image
        if img is None:
            raise ValueError("no decodable image")
        _save_image(img, dst)
        return None
    except Exception:
        return _fallback(d, dst)


@register("Sprite")
def export_sprite(obj, dst):
    _save_image(obj.read().image, dst)
    return None
