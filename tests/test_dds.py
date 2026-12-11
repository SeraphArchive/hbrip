import struct
from hbrip_worker.dds import build_dds, UNITY_TO_DXGI


def test_build_dds_bc6h():
    data = b"\x00" * 16
    dds = build_dds(4, 4, UNITY_TO_DXGI[24], data)   # 24=BC6H -> DXGI 95
    assert dds[:4] == b"DDS "
    assert len(dds) == 4 + 124 + 20 + len(data)      # magic + header + DXT10 + payload
    assert struct.unpack_from("<I", dds, 12)[0] == 4         # height
    assert struct.unpack_from("<I", dds, 16)[0] == 4         # width
    assert struct.unpack_from("<I", dds, 128)[0] == 95       # dxgiFormat (DXT10 header)
    assert dds[84:88] == b"DX10"                             # pixelformat fourCC


from texture2ddecoder import decode_bc1, decode_bc3, decode_bc4, decode_bc5
from hbrip_worker.dds import flip_bc_vertical, mip0_size


def _vflip_rgba(buf, w, h):
    row = w * 4
    return b"".join(buf[(h - 1 - r) * row:(h - r) * row] for r in range(h))


def _vflip(buf, h):
    # length-agnostic vertical flip: works regardless of bytes-per-pixel the decoder returns
    row = len(buf) // h
    return b"".join(buf[(h - 1 - r) * row:(h - r) * row] for r in range(h))


def _bc1_block(rows):
    # color0=white(0xFFFF), color1=black(0x0000); 2-bit indices, idx0->white idx1->black
    idx = 0
    for r in range(4):
        for c in range(4):
            idx |= (rows[r][c] & 1) << (2 * (r * 4 + c))
    return b"\xff\xff\x00\x00" + idx.to_bytes(4, "little")


def test_flip_bc1_matches_pixel_vflip():
    # distinct, vertically-asymmetric blocks so block-row reversal MUST happen
    top = _bc1_block([[0, 0, 0, 0], [0, 0, 0, 0], [1, 1, 1, 1], [0, 1, 0, 1]])
    bot = _bc1_block([[1, 1, 1, 1], [1, 0, 1, 0], [0, 0, 0, 0], [1, 1, 1, 1]])
    data = top + bot  # 4x8 = 1 block wide, 2 tall
    flipped = flip_bc_vertical(data, 4, 8, 10)  # BC1
    a = bytes(decode_bc1(data, 4, 8))
    b = bytes(decode_bc1(flipped, 4, 8))
    assert b == _vflip_rgba(a, 4, 8)
    assert b != a  # guard: the flip actually reorders pixels


def test_flip_bc3_matches_pixel_vflip():
    # two DISTINCT BC3 blocks; non-trivial alpha indices exercise the alpha flip too
    def _bc3(a0, a1, aidx6, cidx4):
        return bytes([a0, a1]) + bytes(aidx6) + b"\xff\xff\x00\x00" + bytes(cidx4)
    top = _bc3(0xFF, 0x10, [0x01, 0x23, 0x45, 0x00, 0x00, 0x00], [0b00011011, 0, 0b00000001, 0])
    bot = _bc3(0x80, 0x00, [0x11, 0x22, 0x33, 0x00, 0x00, 0x00], [0b11100100, 0, 0b00000010, 0])
    data = top + bot  # 4x8
    flipped = flip_bc_vertical(data, 4, 8, 12)  # BC3
    a = bytes(decode_bc3(data, 4, 8))
    b = bytes(decode_bc3(flipped, 4, 8))
    assert b == _vflip_rgba(a, 4, 8)
    assert b != a


def test_mip0_size_bc1_bc3():
    assert mip0_size(8, 8, 10) == 4 * 8   # BC1: 4 blocks * 8 bytes
    assert mip0_size(8, 8, 12) == 4 * 16  # BC3: 4 blocks * 16 bytes


def test_flip_bc4_matches_pixel_vflip():
    # BC4 block = 2 endpoint bytes + 6-byte 3-bit index payload (four 12-bit texel rows).
    # Two DISTINCT, vertically-asymmetric stacked blocks so block-row reversal MUST happen.
    top = bytes([0xFF, 0x10]) + bytes([0x01, 0x23, 0x45, 0x67, 0x89, 0xAB])
    bot = bytes([0x80, 0x00]) + bytes([0xBA, 0x98, 0x76, 0x54, 0x32, 0x10])
    data = top + bot  # 4x8 = 1 block wide, 2 tall
    flipped = flip_bc_vertical(data, 4, 8, 26)  # BC4
    a = bytes(decode_bc4(data, 4, 8))
    b = bytes(decode_bc4(flipped, 4, 8))
    assert b == _vflip(a, 8)
    assert b != a  # guard: the flip actually reorders pixels


def test_flip_bc5_matches_pixel_vflip():
    # BC5 block = 16 bytes = two BC4 blocks (R then G), each 2 endpoint + 6 index bytes.
    top = (bytes([0xFF, 0x10]) + bytes([0x01, 0x23, 0x45, 0x67, 0x89, 0xAB])
           + bytes([0x90, 0x20]) + bytes([0x10, 0x32, 0x54, 0x76, 0x98, 0xBA]))
    bot = (bytes([0x80, 0x00]) + bytes([0xBA, 0x98, 0x76, 0x54, 0x32, 0x10])
           + bytes([0x70, 0x05]) + bytes([0xAB, 0x89, 0x67, 0x45, 0x23, 0x01]))
    data = top + bot  # 4x8
    flipped = flip_bc_vertical(data, 4, 8, 27)  # BC5
    a = bytes(decode_bc5(data, 4, 8))
    b = bytes(decode_bc5(flipped, 4, 8))
    assert b == _vflip(a, 8)
    assert b != a
