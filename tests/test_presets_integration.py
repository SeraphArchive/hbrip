import os
import shutil

import pytest

from hbrip.presets import run_preset

_GLOBAL = os.environ.get("HBRIP_TEST_AA", "")
_YOSTAR = os.environ.get("HBRIP_TEST_YOSTAR_AA", "")


@pytest.mark.skipif(not _GLOBAL or not os.path.exists(os.path.join(_GLOBAL, "catalog.bin")),
                    reason="global HBR install not present")
def test_gamedata_resolve_only_global(tmp_path):
    out = tmp_path / "out"
    rc = run_preset("gamedata", _GLOBAL, str(out), resolve_only=True)
    assert rc == 0
    names = (out / "gamedata" / "_bundles.txt").read_text(encoding="utf-8").split()
    assert len(names) > 100                    # catalog backend resolved a real set
    assert all(n.endswith(".bundle") for n in names)


@pytest.mark.skipif(not _YOSTAR or not os.path.exists(os.path.join(_YOSTAR, "StandaloneWindows64"))
                    or not os.environ.get("HBRIP_SLOW_TESTS"),
                    reason="Yostar install absent or HBRIP_SLOW_TESTS not set "
                           "(this builds a full ~13k-bundle index, ~4.5 min)")
def test_translation_resolve_only_yostar_index_backend(tmp_path):
    # Yostar catalog.bundle is encrypted -> index backend. Builds a full index
    # under <out>/.hbrip if none exists (slow -> opt-in via HBRIP_SLOW_TESTS=1).
    out = tmp_path / "out"
    rc = run_preset("translation", _YOSTAR, str(out), base_lang="en",
                    roots=["lua", "master"], resolve_only=True)
    assert rc == 0
    assert (out / "translation" / "_bundles.txt").exists()


def test_gamedata_extract_end_to_end(samples, tmp_path):
    """Full extract->staging->relocate on real sample bundles (index backend).
    Copies the bsmp lua bundles into a fake aa/ with no catalog.bin, runs the
    gamedata preset, and asserts decrypted .lua land under gamedata/lua/."""
    src = samples / "bsmp"
    aa = tmp_path / "aa"
    sw = aa / "StandaloneWindows64"
    sw.mkdir(parents=True)
    for b in sorted(src.glob("*.bundle")):
        shutil.copy(b, sw / b.name)
    out = tmp_path / "out"
    rc = run_preset("gamedata", str(aa), str(out))
    assert rc == 0
    luas = list((out / "gamedata" / "lua").rglob("*.lua"))
    assert luas, "expected decrypted .lua under gamedata/lua/"
    # decrypted XLua source is readable text, not the base64/AES wrapper
    assert any(b"ROUTINE" in p.read_bytes() or b"function" in p.read_bytes()
               for p in luas)
    import json
    rep = json.loads((out / "gamedata" / "_report.json").read_text(encoding="utf-8"))
    assert rep["preset"] == "gamedata" and rep["relocated_files"] >= len(luas)
    assert rep["failed_bundles"] == 0
