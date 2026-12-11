import importlib, sys
import pytest
from hbrip_worker import config


def test_stub_installed_for_missing_module():
    name = "definitely_not_real_pkg_xyz"
    sys.modules.pop(name, None)
    config._stub_if_missing(name)
    assert getattr(sys.modules[name], "__hbrip_stub__", False)


def test_stubbed_name_is_importable_and_raw_to_wav_raises():
    name = "fake_fmod_pkg_xyz"
    sys.modules.pop(name, None)
    config._stub_if_missing(name)
    mod = importlib.import_module(name)          # resolves to the stub
    assert mod is sys.modules[name]
    with pytest.raises(RuntimeError):
        mod.raw_to_wav(b"", "n", 2, 44100)


def test_real_unitypy_export_imports():
    # The concrete outcome we care about: export package (which eagerly imports
    # AudioClipConverter -> `import fmod_toolkit`) loads without raising.
    import UnityPy.export  # noqa: F401
