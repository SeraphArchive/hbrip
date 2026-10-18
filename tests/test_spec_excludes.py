import pathlib


def test_spec_excludes_fmod():
    spec = pathlib.Path(__file__).resolve().parent.parent / "hbrip.spec"
    text = spec.read_text(encoding="utf-8")
    # FMOD is excluded from the build (neutralized at runtime by config._stub_if_missing).
    assert "fmod_toolkit" in text and "pyfmodex" in text
    assert "excludes=[" in text
