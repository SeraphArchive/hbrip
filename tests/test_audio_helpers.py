import shutil, struct, pytest
from hbrip import config
from hbrip.media import find_vgmstream, subsong_count
import pathlib
from tests.inputs import FIXTURES as _FIXTURES
SAMPLES = str(_FIXTURES)
def test_keycode():
    assert config.HCA_KEYCODE == 7355875239102698567
def test_find_vgmstream():
    if not find_vgmstream():
        pytest.skip("vgmstream not supplied")
def test_subsong_count(tmp_path):
    vg = find_vgmstream()
    if not vg: pytest.skip("vgmstream missing")
    awb = tmp_path / "bank.awb"
    from tests.inputs import fixture_file
    shutil.copy(fixture_file("awb_00031BD73D0E5319F180355B78A0FDD5"), awb)
    (tmp_path / "bank.awb.hcakey").write_bytes(struct.pack(">Q", config.HCA_KEYCODE))
    assert subsong_count(vg, awb) == 73


import os, stat, pathlib
from hbrip import media as audio


def _make_exe(p: pathlib.Path):
    p.write_text("x"); p.chmod(p.stat().st_mode | stat.S_IEXEC)


def test_find_ffmpeg_prefers_cwd_then_path(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(audio.shutil, "which", lambda n: str(tmp_path / "path" / n))
    # nothing local -> falls back to PATH
    assert audio.find_ffmpeg() == str(tmp_path / "path" / "ffmpeg")
    # a local tools/ffmpeg/ffmpeg.exe wins
    d = tmp_path / "tools" / "ffmpeg"; d.mkdir(parents=True)
    _make_exe(d / "ffmpeg.exe")
    assert pathlib.Path(audio.find_ffmpeg()).name == "ffmpeg.exe"


def test_find_ffmpeg_explicit_wins(tmp_path):
    exe = tmp_path / "ff.exe"; exe.write_text("x")
    assert audio.find_ffmpeg(str(exe)) == str(exe)


def test_find_ffmpeg_missing_returns_none(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(audio.shutil, "which", lambda n: None)
    assert audio.find_ffmpeg() is None
