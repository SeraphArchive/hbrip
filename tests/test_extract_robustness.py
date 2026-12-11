import os
import pathlib
import pytest
from hbrip_worker.exporters import supported_types
from hbrip_worker.extract import _temp_path
from tests.conftest import export_bundle_via_worker


def test_bc6h_exported_as_dds_no_empty_dirs(samples, tmp_path):
    """A BC6H/HDR texture UnityPy can't PNG-encode must NOT abort its bundle or
    leave empty folders behind; it is unpacked as-is to a valid DDS, and the
    bundle's other assets still export."""
    out = tmp_path / "out"
    target = samples / "census" / "9849defebd21fed597261aa11f8bbe85.bundle"  # 4 BC6H + 18 other
    written = export_bundle_via_worker(target, out, types=set(supported_types()))
    assert written, "good assets should still export"
    dds = list(out.rglob("*.dds"))
    assert dds, "BC6H textures should be unpacked as-is to DDS"
    assert dds[0].read_bytes()[:4] == b"DDS "
    empties = [d for d in out.rglob("*") if d.is_dir() and not any(d.iterdir())]
    assert not empties, f"empty dirs left behind: {empties[:5]}"


def test_replace_with_retry_recovers_transient_winerror(monkeypatch, tmp_path):
    """``os.replace`` transiently failing with WinError 5/32 (Defender/Search-indexer
    holding a brief lock on a just-written file) must be retried, not surfaced as a
    skipped asset."""
    import hbrip_worker.extract as ex
    real = os.replace
    calls = {"n": 0}

    def flaky(src, dst):
        calls["n"] += 1
        if calls["n"] < 3:
            e = OSError("transient lock"); e.winerror = 32
            raise e
        return real(src, dst)

    monkeypatch.setattr(ex.os, "replace", flaky)
    src = tmp_path / "a.part"; src.write_text("payload", encoding="utf-8")
    dst = tmp_path / "a.json"
    ex._replace_with_retry(src, dst)
    assert dst.read_text(encoding="utf-8") == "payload"
    assert calls["n"] == 3


def test_replace_with_retry_reraises_non_transient(monkeypatch, tmp_path):
    """A non-transient OSError (e.g. ENOENT/winerror 3) is surfaced immediately so
    the retry loop can't mask a real bug as a slow hang."""
    import hbrip_worker.extract as ex

    def boom(src, dst):
        e = OSError("nope"); e.winerror = 3
        raise e

    monkeypatch.setattr(ex.os, "replace", boom)
    src = tmp_path / "a.part"; src.write_text("x", encoding="utf-8")
    with pytest.raises(OSError):
        ex._replace_with_retry(src, tmp_path / "a.json")


def test_temp_path_is_per_process_unique(tmp_path):
    """Two workers extracting different bundles can map to the same output path;
    the temp must carry this process's PID so they never share one '.part' file."""
    dst = pathlib.Path("Foo.json")
    tmp = _temp_path(dst)
    assert tmp.name == f"Foo.part.{os.getpid()}.json"
    assert tmp.suffix == ".json"
    assert ".part." in tmp.name
