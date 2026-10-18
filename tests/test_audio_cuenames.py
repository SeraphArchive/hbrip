from tests.inputs import FIXTURES as _FIXTURES
import shutil, pathlib, wave, array, pytest
from hbrip import config
from hbrip.media import find_vgmstream, extract_audio, acb_pair, awb_md5_index
ACBW = _FIXTURES / "acb_work"
def _amp(w):
    x=wave.open(str(w)); r=x.readframes(x.getnframes()); x.close()
    a=array.array("h"); a.frombytes(r[:len(r)//2*2]); return max((abs(v) for v in a), default=0)
def test_cue_named_extraction(tmp_path):
    if not find_vgmstream(): pytest.skip("vgmstream missing")
    acb = ACBW / "VP_INatsume_Duel.acb"; awb = ACBW / "VP_INatsume_Duel.awb"
    if not (acb.exists() and awb.exists()): pytest.skip("validated pair missing")
    sound = tmp_path / "Sound"; sound.mkdir()
    shutil.copy(acb, sound / "acb0"); shutil.copy(awb, sound / "awb0")   # extension-less, like the game
    # pairing resolves
    idx = awb_md5_index(sound); name, md5 = acb_pair((sound/"acb0").read_bytes())
    assert md5 in idx
    out = tmp_path / "out"; led = tmp_path / "a.sqlite"
    extract_audio(sound, out, led, keycode=config.HCA_KEYCODE, audio_format="wav", workers=1)
    wavs = list(out.rglob("*.wav"))
    assert wavs, "no wavs"
    # cue-named: at least one filename carries a cue-ish name (not a bare 0001.wav)
    assert any("INatsume" in w.name or "VP_" in w.name for w in wavs)
    assert _amp(wavs[0]) > 100   # non-silent
