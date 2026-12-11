from __future__ import annotations
import os, sys, types, dataclasses, pathlib, warnings


def _stub_if_missing(name: str) -> None:
    """Ensure ``import <name>`` succeeds even if the package can't load.

    UnityPy/export/__init__.py eagerly imports AudioClipConverter, whose first
    line is ``import fmod_toolkit``. So the first Texture2D/Sprite/Mesh export
    pulls in FMOD. We never decode AudioClips (CRIWARE audio uses vgmstream),
    and the frozen one-file exe cannot load fmod.dll -> every texture/mesh
    export would fail. If the real package can't import, register a stub so the
    eager import resolves; calling into it (we never do) raises a clear error.
    """
    try:
        __import__(name)
    except Exception:
        m = types.ModuleType(name)

        def _unavailable(*a, **k):
            raise RuntimeError(
                f"{name} is unavailable in this build; AudioClip decoding is unsupported"
            )

        m.raw_to_wav = _unavailable
        m.__hbrip_stub__ = True
        sys.modules[name] = m


for _m in ("fmod_toolkit", "pyfmodex"):
    _stub_if_missing(_m)

import UnityPy
UnityPy.config.FALLBACK_UNITY_VERSION = os.environ.get("HBRIP_UNITY_VERSION", "6000.0.65f1")

# UnityPy emits a UnityVersionFallbackWarning every time a bundle/serialized
# file has no embedded Unity version (HBR bundles never do), which floods the
# output. Suppress it now that we've configured a deliberate fallback version.
try:
    from UnityPy.exceptions import UnityVersionFallbackWarning
    warnings.filterwarnings("ignore", category=UnityVersionFallbackWarning)
except Exception:
    warnings.filterwarnings("ignore", message=r".*[Ff]allback.*version.*")

UNITY_VERSION = "6000.0.65f1"

HCA_KEYCODE = 7355875239102698567  # validated CRIWARE keycode


def read_catalog_hash(aa_dir):
    """Addressables content version: text of aa/catalog.hash, else md5 of catalog.bin."""
    aa = pathlib.Path(aa_dir)
    hf = aa / "catalog.hash"
    if hf.exists():
        return hf.read_text(encoding="utf-8", errors="replace").strip()
    cb = aa / "catalog.bin"
    if cb.exists():
        import hashlib
        h = hashlib.md5()
        with open(cb, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        return h.hexdigest()
    return None


@dataclasses.dataclass(frozen=True)
class GamePaths:
    root: pathlib.Path
    bundles_dir: pathlib.Path
    sound_dir: pathlib.Path

    @classmethod
    def detect(cls, root) -> "GamePaths":
        root = pathlib.Path(root)
        data = root / "HeavenBurnsRed_Data"
        sa = data / "StreamingAssets"
        return cls(root=root,
                   bundles_dir=sa / "aa" / "StandaloneWindows64",
                   sound_dir=sa / "Sound")

    @property
    def catalog_dir(self):
        return self.bundles_dir.parent  # .../StreamingAssets/aa

    @property
    def data_dir(self):
        return self.root / "HeavenBurnsRed_Data"

    @property
    def resources_assets(self):
        return self.data_dir / "resources.assets"

    @property
    def catalog_hash(self):
        return read_catalog_hash(self.catalog_dir)
