from __future__ import annotations
import os, sys, types, warnings


def _stub_if_missing(name: str) -> None:
    """Ensure ``import <name>`` succeeds even if the package can't load.

    UnityPy/export/__init__.py eagerly imports AudioClipConverter, whose first
    line is ``import fmod_toolkit``. So the first Texture2D/Sprite/Mesh export
    pulls in FMOD. We never decode AudioClips (CRIWARE audio uses vgmstream),
    and the frozen worker cannot load fmod.dll -> every texture/mesh export
    would fail. If the real package can't import, register a stub so the eager
    import resolves; calling into it (we never do) raises a clear error.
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

UNITY_VERSION = "6000.0.65f1"

import UnityPy
UnityPy.config.FALLBACK_UNITY_VERSION = os.environ.get("HBRIP_UNITY_VERSION") or UNITY_VERSION

# UnityPy emits a UnityVersionFallbackWarning every time a bundle/serialized
# file has no embedded Unity version (HBR bundles never do), which floods the
# output. Suppress it now that we've configured a deliberate fallback version.
try:
    from UnityPy.exceptions import UnityVersionFallbackWarning
    warnings.filterwarnings("ignore", category=UnityVersionFallbackWarning)
except Exception:
    warnings.filterwarnings("ignore", message=r".*[Ff]allback.*version.*")
