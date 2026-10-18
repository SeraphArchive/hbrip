import os, struct, pathlib, glob, pytest

GAME = os.environ.get("HBR_GAME")
SOUND = pathlib.Path(GAME) / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound" if GAME else None


def _first_crid():
    if SOUND is None or not SOUND.exists():
        return None
    for f in sorted(glob.glob(str(SOUND / "*")))[:20000]:
        p = pathlib.Path(f)
        if p.is_file():
            with open(p, "rb") as fh:
                if fh.read(4) == b"CRID":
                    return p
    return None


def _iter(data):
    SIGS = (b"CRID", b"@SFV", b"@SFA", b"@SBT", b"@ALP", b"@USR", b"@SFC")
    off, n = 0, len(data)
    while off + 8 <= n:
        sig = data[off:off + 4]
        if sig not in SIGS:
            break
        size = struct.unpack_from(">I", data, off + 4)[0]
        hsz = data[off + 9]
        fsz = struct.unpack_from(">H", data, off + 10)[0]
        ptype = struct.unpack_from(">I", data, off + 12)[0]
        payload = data[off + 8 + hsz: off + 8 + size - fsz]
        yield sig, ptype, payload
        off += 8 + size


def test_characterize_usm():
    f = _first_crid()
    if f is None:
        pytest.skip("no game install / USM sample present")
    data = f.read_bytes()
    counts, first_sfv_data = {}, None
    for sig, ptype, payload in _iter(data):
        counts[(sig, ptype)] = counts.get((sig, ptype), 0) + 1
        if sig == b"@SFV" and ptype == 0 and first_sfv_data is None and payload:
            first_sfv_data = payload
    print("CHUNK_COUNTS:", counts)
    print("SAMPLE_FILE:", f.name)
    assert first_sfv_data is not None
    head = first_sfv_data[:16]
    print("FIRST_SFV_DATA_HEAD_HEX:", head.hex())
    print("FIRST_SFV_BYTE0: 0x%02X" % head[0])
    # Also dump head of the SECOND @SFV data chunk for cross-check
    seen = 0
    for sig, ptype, payload in _iter(data):
        if sig == b"@SFV" and ptype == 0 and payload:
            seen += 1
            if seen == 2:
                print("SECOND_SFV_HEAD_HEX:", payload[:16].hex()); break
