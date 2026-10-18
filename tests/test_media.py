import pathlib
import shutil
import pytest
from hbrip import config
from hbrip.media import _encode, EXT, find_vgmstream, find_ffmpeg, extract_media

import pathlib
from tests.inputs import FIXTURES as _FIXTURES
SAMPLES = str(_FIXTURES)
_AWB_SAMPLE = str(_FIXTURES / "awb_002ADA43153F3C201BD3F59078027A60")


# ---- _encode + --audio-format ----

def test_ext_table():
    assert EXT["opus"] == ".opus" and EXT["flac"] == ".flac" and EXT["wav"] == ".wav"


def test_encode_wav_moves(tmp_path):
    wav = tmp_path / "a.wav"
    wav.write_bytes(b"data")
    dst = tmp_path / "b.wav"
    assert _encode(str(wav), str(dst), "wav", None) == str(dst)
    assert dst.exists() and not wav.exists()


def test_encode_opus_invokes_ffmpeg(tmp_path, monkeypatch):
    import hbrip.media as m
    calls = []

    def fake_run(cmd, **kw):
        calls.append(cmd)
        pathlib.Path(cmd[-1]).write_bytes(b"OggS")

        class R:
            returncode = 0
        return R()

    monkeypatch.setattr(m.subprocess, "run", fake_run)
    wav = tmp_path / "a.wav"
    wav.write_bytes(b"RIFF")
    out = _encode(str(wav), str(tmp_path / "a.opus"), "opus", "ffmpeg")
    assert out.endswith(".opus")
    assert not wav.exists()                      # source wav removed after encode
    assert "libopus" in calls[0] and "96k" in calls[0]


@pytest.mark.skipif(not (find_vgmstream() and find_ffmpeg() and pathlib.Path(_AWB_SAMPLE).exists()),
                    reason="vgmstream/ffmpeg/sample missing")
def test_pipeline_opus_default(tmp_path):
    snd = tmp_path / "Sound"
    snd.mkdir()
    shutil.copy(_AWB_SAMPLE, snd / "b0")
    out = tmp_path / "out"
    n = extract_media(snd, out, str(tmp_path / "a.sqlite"),
                      keycode=config.HCA_KEYCODE, audio_format="opus", workers=1)
    assert n >= 1
    assert list(out.rglob("*.opus")) and not list(out.rglob("*.wav"))


@pytest.mark.skipif(not (find_vgmstream() and find_ffmpeg() and pathlib.Path(_AWB_SAMPLE).exists()),
                    reason="vgmstream/ffmpeg/sample missing")
def test_media_parallel_two_banks(tmp_path):
    # two orphan AWBs decoded+encoded across a real process pool (validates
    # the picklable worker + parent-only ledger writes)
    snd = tmp_path / "Sound"
    snd.mkdir()
    shutil.copy(_AWB_SAMPLE, snd / "b0")
    shutil.copy(_AWB_SAMPLE, snd / "b1")
    out = tmp_path / "out"
    n = extract_media(snd, out, str(tmp_path / "a.sqlite"),
                      keycode=config.HCA_KEYCODE, audio_format="opus", workers=2)
    assert n == 2
    assert (out / "Sound" / "b" / "b0").is_dir()
    assert (out / "Sound" / "b" / "b1").is_dir()
    assert len(list(out.rglob("*.opus"))) >= 2


# ---- media/audio subcommands + format plumbing ----

def test_movies_only_does_not_need_vgmstream(monkeypatch, tmp_path):
    """`hbrip movies` with ffmpeg present must not fail on a missing vgmstream."""
    import hbrip.media as m
    from hbrip import simple
    monkeypatch.setattr(m, "find_vgmstream", lambda explicit=None: None)
    monkeypatch.setattr(m, "find_ffmpeg", lambda explicit=None: "ff")
    game = tmp_path / "game"
    snd = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound"
    (game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa").mkdir(parents=True)
    snd.mkdir()
    (snd / "clip.usm").write_bytes(b"CRID")
    assert simple.run(["movies", str(game), str(tmp_path / "out")]) == 0


def test_cli_media_and_audio_alias(monkeypatch, tmp_path):
    import hbrip.media as m
    from hbrip.cli import main
    captured = {}

    def fake_extract(sound, out, ledger, **kw):
        captured.clear()
        captured.update(kw)
        return 0

    monkeypatch.setattr(m, "extract_media", fake_extract)
    monkeypatch.setattr(m, "find_vgmstream", lambda explicit=None: "vg")
    monkeypatch.setattr(m, "find_ffmpeg", lambda explicit=None: "ff")
    snd = tmp_path / "S"
    snd.mkdir()

    rc = main(["media", "--sound", str(snd), "--out", str(tmp_path / "o"),
               "--ledger", str(tmp_path / "l.sqlite"), "--audio-format", "flac", "--workers", "1"])
    assert rc == 0 and captured["audio_format"] == "flac" and captured["workers"] == 1

    rc = main(["audio", "--sound", str(snd), "--out", str(tmp_path / "o2"),
               "--ledger", str(tmp_path / "l2.sqlite")])
    assert rc == 0 and captured["audio_format"] == "opus"   # alias defaults to opus


# ---- category-folder output paths ----

def test_bank_out_dir_categorized(tmp_path):
    from hbrip.media import bank_out_dir
    assert bank_out_dir(tmp_path, "VC_AC01_01") == tmp_path / "Sound" / "Voice" / "VC_AC01_01"
    assert bank_out_dir(tmp_path, "SB_12") == tmp_path / "Sound" / "SB" / "SB_12"
    assert bank_out_dir(tmp_path, "0959476D41C843FF74E7EC94F860B20D") == \
        tmp_path / "Sound" / "_misc" / "0959476D41C843FF74E7EC94F860B20D"


def test_movie_out_path_categorized(tmp_path):
    from hbrip.media import movie_out_path
    assert movie_out_path(tmp_path, "1001103_RKayamori") == \
        tmp_path / "Movie" / "Characters" / "RKayamori" / "1001103_RKayamori.mp4"

