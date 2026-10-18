"""Minimal DDS (DirectDraw Surface) container writer for textures that can't be
rendered to PNG (e.g. BC6H/HDR). We wrap the raw GPU block data in a DDS header
with the DX10 extension so the file is valid and openable (texconv, Photoshop,
RenderDoc, etc.). No transcoding — the data is preserved as-is."""
from __future__ import annotations
import struct

# Unity TextureFormat -> DXGI_FORMAT, for block-compressed formats DDS stores verbatim.
UNITY_TO_DXGI = {
    10: 71,   # DXT1 (BC1)  -> BC1_UNORM
    11: 74,   # DXT3 (BC2)  -> BC2_UNORM
    12: 77,   # DXT5 (BC3)  -> BC3_UNORM
    24: 95,   # BC6H        -> BC6H_UF16 (Unity BC6H is unsigned float)
    25: 98,   # BC7         -> BC7_UNORM
    26: 80,   # BC4         -> BC4_UNORM
    27: 83,   # BC5         -> BC5_UNORM
}

_DDSD = 0x1 | 0x2 | 0x4 | 0x1000 | 0x80000  # CAPS|HEIGHT|WIDTH|PIXELFORMAT|LINEARSIZE
_DDSD_MIPMAPCOUNT = 0x20000


def build_dds(width: int, height: int, dxgi_format: int, data: bytes, mip_count: int = 1) -> bytes:
    """Return a complete DDS file (magic + 124-byte header + DXT10 header + data)."""
    mip = max(1, int(mip_count or 1))
    flags = _DDSD | (_DDSD_MIPMAPCOUNT if mip > 1 else 0)
    h = b"DDS "
    h += struct.pack("<I", 124)            # dwSize
    h += struct.pack("<I", flags)
    h += struct.pack("<I", int(height))
    h += struct.pack("<I", int(width))
    h += struct.pack("<I", len(data))      # pitchOrLinearSize (total bytes for BC)
    h += struct.pack("<I", 0)              # depth
    h += struct.pack("<I", mip)            # mipMapCount
    h += b"\x00" * (11 * 4)                # reserved1[11]
    # DDS_PIXELFORMAT (32 bytes) -> DX10 fourCC
    h += struct.pack("<I", 32)             # size
    h += struct.pack("<I", 0x4)            # DDPF_FOURCC
    h += b"DX10"                           # fourCC
    h += struct.pack("<IIIII", 0, 0, 0, 0, 0)
    h += struct.pack("<I", 0x1000)         # dwCaps (TEXTURE)
    h += struct.pack("<IIII", 0, 0, 0, 0)  # caps2..4 + reserved2
    # DDS_HEADER_DXT10 (20 bytes)
    h += struct.pack("<I", int(dxgi_format))
    h += struct.pack("<I", 3)              # resourceDimension = TEXTURE2D
    h += struct.pack("<I", 0)              # miscFlag
    h += struct.pack("<I", 1)              # arraySize
    h += struct.pack("<I", 0)              # miscFlags2
    return h + bytes(data)


# Unity TextureFormat -> bytes per 4x4 block, for the row-separable BC formats.
_BLOCK_BYTES = {10: 8, 26: 8, 11: 16, 12: 16, 27: 16}  # BC1,BC4 = 8; BC2,BC3,BC5 = 16
ROW_SEPARABLE = frozenset(_BLOCK_BYTES)  # excludes 24 (BC6H), 25 (BC7)


def mip0_size(width: int, height: int, fmt: int) -> int:
    bw, bh = (width + 3) // 4, (height + 3) // 4
    return bw * bh * _BLOCK_BYTES[fmt]


def _flip_bc4_idx(b6: bytes) -> bytes:
    """Reverse the four 12-bit (4-texel) rows of a BC4/alpha 3-bit index block."""
    v = int.from_bytes(b6, "little")
    rows = [(v >> (12 * i)) & 0xFFF for i in range(4)]
    out = 0
    for i, r in enumerate(reversed(rows)):
        out |= r << (12 * i)
    return out.to_bytes(6, "little")


def _flip_block(b: bytes, fmt: int) -> bytes:
    if fmt == 10:  # BC1: 4B color + 4B indices (1 byte/row)
        return b[:4] + bytes(b[4:8][::-1])
    if fmt == 26:  # BC4: 2B endpoints + 6B 3-bit indices
        return b[:2] + _flip_bc4_idx(b[2:8])
    if fmt == 12:  # BC3: 8B alpha (BC4-style) + 8B color (BC1)
        return (b[:2] + _flip_bc4_idx(b[2:8])) + (b[8:12] + bytes(b[12:16][::-1]))
    if fmt == 11:  # BC2: 8B explicit alpha (4 rows x 2B) + 8B color (BC1)
        rows = [b[i * 2:i * 2 + 2] for i in range(4)]
        return b"".join(reversed(rows)) + (b[8:12] + bytes(b[12:16][::-1]))
    if fmt == 27:  # BC5: two BC4 blocks
        return (b[:2] + _flip_bc4_idx(b[2:8])) + (b[8:10] + _flip_bc4_idx(b[10:16]))
    raise ValueError(f"format {fmt} is not row-separable")


def flip_bc_vertical(data: bytes, width: int, height: int, fmt: int) -> bytes:
    """Vertically flip block-compressed top-mip data for a row-separable BC format.

    Pixel-exact only when height is a multiple of 4 (block-aligned); for non-multiple-of-4
    height the result is shifted by ``(-height) % 4`` rows (a lossless block reordering, not a
    true pixel flip — a true pixel flip would require re-encoding the partial bottom block row).
    """
    bb = _BLOCK_BYTES[fmt]
    bw, bh = (width + 3) // 4, (height + 3) // 4
    out = bytearray(bw * bh * bb)
    for by in range(bh):
        for bx in range(bw):
            src = (by * bw + bx) * bb
            dpos = ((bh - 1 - by) * bw + bx) * bb
            out[dpos:dpos + bb] = _flip_block(data[src:src + bb], fmt)
    return bytes(out)
