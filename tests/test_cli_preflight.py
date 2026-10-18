import pytest
import hbrip.cli as c


def test_require_tools_audio_missing_raises(monkeypatch):
    monkeypatch.setattr("hbrip.media.find_vgmstream", lambda explicit=None: None)
    with pytest.raises(SystemExit):
        c._require_tools({"audio"})


def test_require_tools_audio_present_ok(monkeypatch):
    monkeypatch.setattr("hbrip.media.find_vgmstream", lambda explicit=None: "vg")
    c._require_tools({"audio"})  # no raise


def test_require_tools_ignores_unneeded_categories(monkeypatch):
    monkeypatch.setattr("hbrip.media.find_vgmstream", lambda explicit=None: None)
    monkeypatch.setattr("hbrip.media.find_ffmpeg", lambda explicit=None: None)
    c._require_tools({"textures"})  # no raise — neither tool needed


def test_require_tools_encode_needs_ffmpeg(monkeypatch):
    monkeypatch.setattr("hbrip.media.find_vgmstream", lambda explicit=None: "vg")
    monkeypatch.setattr("hbrip.media.find_ffmpeg", lambda explicit=None: None)
    with pytest.raises(SystemExit):
        c._require_tools({"audio"}, encode=True)   # non-wav encode requires ffmpeg


def test_require_tools_wav_no_ffmpeg_ok(monkeypatch):
    monkeypatch.setattr("hbrip.media.find_vgmstream", lambda explicit=None: "vg")
    monkeypatch.setattr("hbrip.media.find_ffmpeg", lambda explicit=None: None)
    c._require_tools({"audio"}, encode=False)      # wav: no ffmpeg needed


def test_run_all_preflights_before_work(monkeypatch, tmp_path):
    monkeypatch.setattr("hbrip.media.find_vgmstream", lambda explicit=None: None)
    called = {"index": False}
    monkeypatch.setattr(c, "build_index", lambda *a, **k: called.__setitem__("index", True))
    (tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64").mkdir(parents=True)
    with pytest.raises(SystemExit):
        c.run_all(str(tmp_path), str(tmp_path / "out"))
    assert called["index"] is False  # failed before indexing
