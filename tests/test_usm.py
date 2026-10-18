import struct
from hbrip.usm import iter_chunks


def _chunk(sig, ptype, payload, header_size=0x18, footer=b""):
    # total after offset 0x08 = header_size + len(payload) + len(footer)
    size = header_size + len(payload) + len(footer)
    h = bytearray(8 + header_size)
    h[0:4] = sig
    struct.pack_into(">I", h, 4, size)
    h[9] = header_size
    struct.pack_into(">H", h, 10, len(footer))
    struct.pack_into(">I", h, 12, ptype)
    return bytes(h) + payload + footer


def test_iter_chunks_deinterleaves():
    data = (
        _chunk(b"CRID", 1, b"\x00\x01\x02\x03")
        + _chunk(b"@SFV", 0, b"FRAME0")
        + _chunk(b"@SFV", 0, b"FRAME1")
        + _chunk(b"@SFV", 2, b"")  # section end
    )
    got = [(sig, ptype, bytes(p)) for sig, ptype, p in iter_chunks(data)]
    assert got[0][0] == b"CRID" and got[0][1] == 1
    sfv = [p for sig, pt, p in got if sig == b"@SFV" and pt == 0]
    assert sfv == [b"FRAME0", b"FRAME1"]


def test_iter_chunks_stops_on_garbage():
    data = _chunk(b"@SFV", 0, b"X") + b"not-a-chunk-signature...."
    got = list(iter_chunks(data))
    assert len(got) == 1


import glob, pathlib, pytest
import os
from hbrip.usm import video_info

# Real-sample source. Override on any machine with HBR_USM_SAMPLE=<file> (a USM/CRID
# file) or HBR_GAME=<game root> (its StreamingAssets/Sound is scanned).


def _sample_usm():
    env_file = os.environ.get("HBR_USM_SAMPLE")
    if env_file and pathlib.Path(env_file).is_file():
        return pathlib.Path(env_file)
    roots = []
    game = os.environ.get("HBR_GAME")
    if game:
        roots.append(pathlib.Path(game) / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound")
    for snd in roots:
        if not snd.exists():
            continue
        for f in sorted(snd.glob("*"))[:20000]:
            if f.is_file() and f.read_bytes()[:4] == b"CRID":
                return f
    return None


def test_video_info_from_sample():
    f = _sample_usm()
    if f is None:
        pytest.skip("no USM sample")
    info = video_info(f.read_bytes())
    assert info["width"] >= 1 and info["height"] >= 1
    assert info["name"]  # recovered from filename metadata


import struct as _struct
from hbrip.usm import build_ivf


def test_build_ivf_structure():
    frames = [b"\x82abc", b"\x00def"]
    blob = build_ivf(frames, 16, 16, 30000, 1001)
    assert blob[:4] == b"DKIF" and blob[8:12] == b"VP90"
    w, h = _struct.unpack_from("<HH", blob, 12)
    assert (w, h) == (16, 16)
    assert _struct.unpack_from("<I", blob, 24)[0] == 2  # frame count
    sz, pts = _struct.unpack_from("<IQ", blob, 32)
    assert sz == 4 and pts == 0 and blob[44:48] == b"\x82abc"


from hbrip.usm import collect_frames, decrypt_video, build_video_mask, demux_usm, MASKED
from hbrip import config


def test_demux_yields_valid_ivf_vp9():
    f = _sample_usm()
    if f is None:
        pytest.skip("no USM sample")
    kc = config.HCA_KEYCODE if MASKED else None
    d = demux_usm(f.read_bytes(), keycode=kc)
    ivf = d["ivf"]
    assert ivf[:4] == b"DKIF" and ivf[8:12] == b"VP90"   # complete IVF container
    hdr_len = _struct.unpack_from("<H", ivf, 6)[0]
    # walk every IVF frame record; it must end exactly at EOF (intact stream)
    off, count = hdr_len, 0
    while off + 12 <= len(ivf):
        off += 12 + _struct.unpack_from("<I", ivf, off)[0]
        count += 1
    assert off == len(ivf) and count == d["frames"] >= 1
    # first VP9 frame: keyframe marker (10) + sync code 0x498342
    f0 = ivf[hdr_len + 12: hdr_len + 12 + 8]
    assert (f0[0] & 0xC0) == 0x80 and f0[1:4] == b"\x49\x83\x42"


# --- offline validation of the ported CRIWARE video cipher (no game sample needed) ---


def _encrypt_video_packet(packet, video_key):
    """Inverse (game-side) encoder, exact port of WannaCRI encrypt_video_packet.
    Used only to prove decrypt_video is its correct inverse, offline."""
    data = bytearray(packet)
    if len(data) >= 0x240:
        encrypted_part_size = len(data) - 0x40
        rolling = bytearray(video_key)
        for i in range(0x100):
            rolling[i % 0x20] ^= data[0x140 + i]
            data[0x40 + i] ^= rolling[i % 0x20]
        for i in range(0x100, encrypted_part_size):
            plainbyte = data[0x40 + i]
            data[0x40 + i] ^= rolling[0x20 + i % 0x20]
            rolling[0x20 + i % 0x20] = plainbyte ^ video_key[0x20 + i % 0x20]
    return bytes(data)


def test_video_mask_is_pinned():
    # Regression pin: guards against an accidental edit to the key-derivation constants.
    key = build_video_mask(config.HCA_KEYCODE)
    assert len(key) == 0x40
    assert key.hex() == (
        "47d4ce5a874276b8a21c312b4748b7069c24f94a552f8544e7d7110a88e1bdab"
        "b82b31a578bd89475de3ced4b8b748f963db06b5aad07abb1828eef5771e4254"
    )
    # second half is the bitwise complement of the first (CRIWARE construction)
    assert bytes(b ^ 0xFF for b in key[:0x20]) == key[0x20:]


def test_video_demask_is_exact_inverse():
    kc = config.HCA_KEYCODE
    key = build_video_mask(kc)
    plain = bytes(range(256)) * 4  # 0x400 bytes, >= 0x240 so the cipher engages
    enc = _encrypt_video_packet(plain, key)
    assert enc != plain                 # payload is actually masked
    assert enc[:0x40] == plain[:0x40]   # head stays in the clear
    assert decrypt_video(enc, kc) == plain


def test_video_demask_skips_small_packets():
    # CRI never masks packets below 0x240 bytes; they pass through untouched.
    small = bytes(range(0x100))
    assert decrypt_video(small, config.HCA_KEYCODE) == small


def test_demux_remux_real(tmp_path):
    import json, subprocess
    from hbrip.media import find_ffmpeg, find_ffprobe
    from hbrip.usm import demux_usm, remux_to_mp4
    f = _sample_usm()
    if f is None:
        pytest.skip("no USM sample")
    ff, fp = find_ffmpeg(), find_ffprobe()
    if not ff or not fp:
        pytest.skip("ffmpeg/ffprobe not on PATH")
    d = demux_usm(f.read_bytes(), keycode=(config.HCA_KEYCODE if MASKED else None))
    assert d["frames"] > 0 and d["name"]
    out = tmp_path / "m.mp4"
    remux_to_mp4(d["ivf"], out, ff)
    r = subprocess.run([fp, "-v", "quiet", "-print_format", "json", "-show_streams", str(out)],
                       stdout=subprocess.PIPE)
    streams = json.loads(r.stdout)["streams"]
    assert any(s.get("codec_name") == "vp9" for s in streams)
    # Decode EVERY frame (not just read container metadata) — this is what actually
    # proves de-masking worked: a still-masked stream parses + reports vp9 but fails to
    # decode. Require ffprobe to count all frames back.
    r = subprocess.run([fp, "-v", "error", "-count_frames", "-select_streams", "v:0",
                        "-show_entries", "stream=nb_read_frames", "-of", "csv=p=0", str(out)],
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert r.returncode == 0 and r.stderr.strip() == b"", r.stderr.decode("utf-8", "replace")
    assert int(r.stdout.strip()) == d["frames"]
