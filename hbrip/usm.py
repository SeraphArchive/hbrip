"""CRIWARE USM (Sofdec2) demuxer for HBR movies.

HBR USMs are VP9 video, video-only (@SFV; no @SFA). CHARACTERIZED on the real sample
(MdAngelis07.1080p, 2026-06-17): the @SFV data (type 0) chunks are NOT individual VP9
frames to be re-wrapped — concatenated, they ARE a complete, pre-built **IVF** file
(chunk 0 begins with the ``DKIF`` header; the remaining chunks are its frame records).
So we recover the video by concatenating the @SFV payloads, then let ffmpeg remux the
IVF to .mp4 (ffmpeg is the muxer only; it cannot read USM). For robustness we still
support the bare-VP9-frames shape (no DKIF) by wrapping the payloads in a fresh IVF.

MASKING: HBR's video IS masked with the CRIWARE keycode (``MASKED = True``), confirmed
by decoding the real sample. It's a trap to read the header and conclude otherwise: the
CRI cipher leaves each packet's first 0x40 bytes in the clear, so the embedded IVF
``DKIF`` magic and the per-frame size fields stay readable and the framing parses (even
ffprobe reports ``vp9``) — but every frame body is garbage until de-masked, so ffmpeg
fails to DECODE. We de-mask each @SFV packet with the exact CRIWARE video cipher (ported
from WannaCRI) before concatenating. Pass ``keycode=None`` only for an unmasked stream.
"""
from __future__ import annotations
import struct
import posixpath
import shutil
import subprocess
import tempfile
import pathlib
from .utf import UTF

_SIGS = (b"CRID", b"@SFV", b"@SFA", b"@SBT", b"@ALP", b"@USR", b"@SFC")


def iter_chunks(data):
    """Yield (signature, payload_type, payload_memoryview) for each USM chunk.

    payload_type: 0=stream data, 1=header/@UTF metadata, 2=section end, 3=seek metadata.
    Stops at the first non-USM signature (graceful on trailing garbage/padding).
    """
    mv = memoryview(data)
    off, n = 0, len(data)
    while off + 8 <= n:
        sig = bytes(mv[off:off + 4])
        if sig not in _SIGS:
            break
        size = struct.unpack_from(">I", data, off + 4)[0]
        hsz = data[off + 9]
        fsz = struct.unpack_from(">H", data, off + 10)[0]
        ptype = struct.unpack_from(">I", data, off + 12)[0]
        start = off + 8 + hsz
        end = off + 8 + size - fsz
        yield sig, ptype, mv[start:end]
        off += 8 + size


def _utf_get(payload, *keys):
    try:
        t = UTF(bytes(payload))
    except Exception:
        return {}
    out = {}
    for k in keys:
        try:
            out[k] = t.get_cell(0, k)
        except Exception:
            out[k] = None
    return out


def video_info(data) -> dict:
    """Extract width/height/total_frames/framerate and a human name from a USM.

    Reads the @SFV header (@UTF, type==1) for VIDEO_* fields and the CRID header
    for the source 'filename' (used to name the output).
    """
    info = {"width": 0, "height": 0, "total_frames": 0,
            "framerate_n": 30000, "framerate_d": 1001, "name": ""}
    for sig, ptype, payload in iter_chunks(data):
        if ptype != 1 or not payload:
            continue
        cells = _utf_get(payload, "width", "height", "total_frames",
                         "framerate_n", "framerate_d", "filename")
        if sig == b"@SFV":
            for k in ("width", "height", "total_frames", "framerate_n", "framerate_d"):
                if cells.get(k):
                    info[k] = int(cells[k])
        fn = cells.get("filename")
        if fn and not info["name"]:
            stem = posixpath.basename(str(fn))
            # Strip the stacked container suffixes repeatedly, in any order
            # (real names look like "MdAngelis07.1080p.usm.bytes.usm").
            changed = True
            while changed:
                changed = False
                for suf in (".usm", ".bytes", ".ivf"):
                    if stem.lower().endswith(suf):
                        stem = stem[: -len(suf)]
                        changed = True
            info["name"] = stem
    return info


# Confirmed by decoding the real sample (MdAngelis07.1080p, 2026-06-17): HBR's USM
# video IS masked with the CRIWARE keycode. The masking is NOT visible from the header
# because the CRI cipher leaves each packet's first 0x40 bytes in the clear — that clear
# head carries the embedded IVF 'DKIF' magic and the per-frame size fields, so the
# framing parses and ffprobe reports vp9, yet every frame's body is garbage until
# de-masked (ffmpeg then fails to DECODE). So we de-mask whenever a keycode is supplied.
MASKED = True


def _generate_video_key(keycode: int) -> bytes:
    """0x40-byte CRI video key from the 64-bit keycode.

    EXACT port of WannaCRI ``generate_keys`` (video-key half). Do not "fix" these
    constants — they are the published CRIWARE derivation; correctness is proven
    by real-sample decode checks in tests/test_usm.py.
    """
    cipher_key = (keycode & 0xFFFFFFFFFFFFFFFF).to_bytes(8, "little")
    key = bytearray(0x20)
    key[0x00] = cipher_key[0]
    key[0x01] = cipher_key[1]
    key[0x02] = cipher_key[2]
    key[0x03] = (cipher_key[3] - 0x34) & 0xFF
    key[0x04] = (cipher_key[4] + 0xF9) & 0xFF
    key[0x05] = cipher_key[5] ^ 0x13
    key[0x06] = (cipher_key[6] + 0x61) & 0xFF
    key[0x07] = key[0x00] ^ 0xFF
    key[0x08] = (key[0x01] + key[0x02]) & 0xFF
    key[0x09] = (key[0x01] - key[0x07]) & 0xFF
    key[0x0A] = key[0x02] ^ 0xFF
    key[0x0B] = key[0x01] ^ 0xFF
    key[0x0C] = (key[0x0B] + key[0x09]) & 0xFF
    key[0x0D] = (key[0x08] - key[0x03]) & 0xFF
    key[0x0E] = key[0x0D] ^ 0xFF
    key[0x0F] = (key[0x0A] - key[0x0B]) & 0xFF
    key[0x10] = (key[0x08] - key[0x0F]) & 0xFF
    key[0x11] = key[0x10] ^ key[0x07]
    key[0x12] = key[0x0F] ^ 0xFF
    key[0x13] = key[0x03] ^ 0x10
    key[0x14] = (key[0x04] - 0x32) & 0xFF
    key[0x15] = (key[0x05] + 0xED) & 0xFF
    key[0x16] = key[0x06] ^ 0xF3
    key[0x17] = (key[0x13] - key[0x0F]) & 0xFF
    key[0x18] = (key[0x15] + key[0x07]) & 0xFF
    key[0x19] = (0x21 - key[0x13]) & 0xFF
    key[0x1A] = key[0x14] ^ key[0x17]
    key[0x1B] = (key[0x16] + key[0x16]) & 0xFF
    key[0x1C] = (key[0x17] + 0x44) & 0xFF
    key[0x1D] = (key[0x03] + key[0x04]) & 0xFF
    key[0x1E] = (key[0x05] - key[0x16]) & 0xFF
    key[0x1F] = key[0x1D] ^ key[0x13]

    video_key = bytearray(0x40)
    for i in range(0x20):
        video_key[i] = key[i]
        video_key[0x20 + i] = key[i] ^ 0xFF
    return bytes(video_key)


def build_video_mask(keycode: int) -> bytes:
    """The 0x40-byte CRI video mask (video key) for the given 64-bit keycode."""
    return _generate_video_key(keycode)


def decrypt_video(payload: bytes, keycode: int) -> bytes:
    """De-mask one @SFV data payload with the CRIWARE Sofdec2 video cipher.

    EXACT port of WannaCRI ``decrypt_video_packet``: the first 0x40 bytes are always
    in the clear, packets smaller than 0x240 bytes are not masked at all, and the
    remainder is unmasked by a rolling XOR keyed off the 0x40-byte video key.
    """
    video_key = build_video_mask(keycode)
    data = bytearray(payload)
    encrypted_part_size = len(data) - 0x40
    if encrypted_part_size >= 0x200:
        rolling = bytearray(video_key)
        for i in range(0x100, encrypted_part_size):
            data[0x40 + i] ^= rolling[0x20 + i % 0x20]
            rolling[0x20 + i % 0x20] = data[0x40 + i] ^ video_key[0x20 + i % 0x20]
        for i in range(0x100):
            rolling[i % 0x20] ^= data[0x140 + i]
            data[0x40 + i] ^= rolling[i % 0x20]
    return bytes(data)


def collect_frames(data, keycode=None):
    """Ordered @SFV data (type 0) payloads, de-masked when a keycode is given.

    For HBR these payloads are the byte-fragments of an embedded IVF file (chunk 0 is
    the DKIF header), not standalone VP9 frames; ``demux_usm`` concatenates them. HBR
    masks the video, so the pipeline passes the CRIWARE keycode and we de-mask every
    packet with the exact CRI cipher. The masking can't be auto-detected from the bytes
    (the cipher leaves each packet's first 0x40 bytes — DKIF header + frame sizes — in
    the clear), so de-masking is driven by the keycode: pass one for masked USMs, pass
    ``keycode=None`` for an already-clear stream.
    """
    raw = [bytes(p) for sig, ptype, p in iter_chunks(data)
           if sig == b"@SFV" and ptype == 0 and len(p) > 0]
    if not keycode or not raw:
        return raw
    return [decrypt_video(b, keycode) for b in raw]


def build_ivf(frames, width, height, fps_n=30000, fps_d=1001) -> bytes:
    """Wrap bare VP9 frames in a fresh IVF container (one frame per record).

    Used only for the fallback shape where @SFV payloads are standalone VP9 frames;
    HBR's USMs already carry a complete IVF (see demux_usm), so this isn't hit there.
    """
    hdr = b"DKIF" + struct.pack("<HH", 0, 32) + b"VP90" + struct.pack("<HH", int(width), int(height))
    hdr += struct.pack("<IIII", int(fps_n), int(fps_d), len(frames), 0)
    parts = [hdr]
    for i, fr in enumerate(frames):
        parts.append(struct.pack("<IQ", len(fr), i))
        parts.append(fr)
    return b"".join(parts)


def demux_usm(data, keycode=None) -> dict:
    """Demux a USM into an IVF VP9 blob + metadata. ffmpeg remuxes it later.

    HBR stores the video as a complete IVF split across the @SFV chunks, so the
    payloads concatenate directly into the container. If a stream instead carries
    bare VP9 frames (no DKIF header), we wrap them in a fresh IVF from @UTF metadata.
    """
    info = video_info(data)
    payloads = collect_frames(data, keycode=keycode)
    blob = b"".join(payloads)
    if blob[:4] == b"DKIF":
        ivf = blob                       # embedded IVF (HBR's actual format)
    else:
        ivf = build_ivf(payloads, info["width"] or 1920, info["height"] or 1080,
                        info["framerate_n"] or 30000, info["framerate_d"] or 1001)
    return {"name": info["name"] or "movie", "ivf": ivf,
            "frames": len(payloads), "info": info}


def remux_to_mp4(ivf_bytes: bytes, out_path, ffmpeg: str):
    """Lossless remux of the IVF VP9 stream into .mp4 (`-c:v copy`, no re-encode)."""
    out_path = pathlib.Path(out_path)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    work = pathlib.Path(tempfile.mkdtemp())
    try:
        ivf = work / "v.ivf"
        ivf.write_bytes(ivf_bytes)
        r = subprocess.run([ffmpeg, "-y", "-i", str(ivf), "-c:v", "copy", str(out_path)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        if r.returncode != 0 or not out_path.exists():
            raise RuntimeError("ffmpeg remux failed: " + r.stderr.decode("utf-8", "replace")[-400:])
        return out_path
    finally:
        shutil.rmtree(work, ignore_errors=True)
