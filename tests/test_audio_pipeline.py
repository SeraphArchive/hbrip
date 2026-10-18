import shutil, wave, array, pytest
from hbrip import config
from hbrip.media import find_vgmstream, extract_audio
import pathlib
from tests.inputs import FIXTURES as _FIXTURES
SAMPLES = str(_FIXTURES)
def test_pipeline_small(tmp_path):
    if not find_vgmstream(): pytest.skip("vgmstream missing")
    sound = tmp_path / "Sound"; sound.mkdir()
    from tests.inputs import fixture_file
    shutil.copy(fixture_file("awb_002ADA43153F3C201BD3F59078027A60"), sound / "b0")  # extension-less, like the game
    out = tmp_path / "out"; led = tmp_path / "a.sqlite"
    n = extract_audio(sound, out, led, keycode=config.HCA_KEYCODE, audio_format="wav", workers=1)
    wavs = list(out.rglob("*.wav"))
    assert n >= 1 and wavs
    w = wave.open(str(wavs[0])); raw = w.readframes(w.getnframes()); w.close()
    a = array.array("h"); a.frombytes(raw[:len(raw)//2*2])
    assert max((abs(x) for x in a), default=0) > 100      # non-silent
    # resume: second run does no new work
    assert extract_audio(sound, out, led, keycode=config.HCA_KEYCODE, audio_format="wav", workers=1) == 0


def test_extract_audio_routes_usm_to_mp4(tmp_path, monkeypatch):
    import hbrip.media as audio
    import hbrip.usm as usm
    snd = tmp_path / "Sound"; snd.mkdir()
    (snd / "movie001").write_bytes(b"CRID" + b"\x00" * 64)  # CRID magic -> USM
    monkeypatch.setattr(audio, "find_vgmstream", lambda explicit=None: "vg")
    monkeypatch.setattr(audio, "find_ffmpeg", lambda explicit=None: "ff")
    monkeypatch.setattr(usm, "demux_usm",
                        lambda data, keycode=None: {"name": "Mov", "ivf": b"x", "frames": 1, "info": {}})

    def fake_remux(ivf, out, ff):
        import pathlib
        p = pathlib.Path(out); p.parent.mkdir(parents=True, exist_ok=True); p.write_bytes(b"mp4")
        return p

    monkeypatch.setattr(usm, "remux_to_mp4", fake_remux)
    audio.extract_audio(str(snd), str(tmp_path / "out"), str(tmp_path / "a.sqlite"), workers=1)
    # "Mov" has no character tag -> _misc category folder
    assert (tmp_path / "out" / "Movie" / "_misc" / "Mov.mp4").exists()
