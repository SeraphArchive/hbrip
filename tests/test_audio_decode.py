import wave, array, pytest
from hbrip import config
from hbrip.media import find_vgmstream, extract_one
import pathlib
from tests.inputs import FIXTURES as _FIXTURES
SAMPLES = str(_FIXTURES)
def _max_amp(wav):
    w = wave.open(str(wav)); raw = w.readframes(w.getnframes()); w.close()
    a = array.array("h"); a.frombytes(raw[:len(raw)//2*2])
    return max((abs(x) for x in a), default=0)
def test_extract_one_nonsilent(tmp_path):
    vg = find_vgmstream()
    if not vg: pytest.skip("vgmstream missing")
    from tests.inputs import fixture_file
    src = fixture_file("awb_00031BD73D0E5319F180355B78A0FDD5")
    wavs = extract_one(vg, src, tmp_path / "bank", config.HCA_KEYCODE)
    assert len(wavs) == 73                         # all subsongs decoded
    # CRITICAL: real audio, not silence (the bug we caught)
    assert _max_amp(wavs[0]) > 100
