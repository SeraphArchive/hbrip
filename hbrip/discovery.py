"""On-disk bundle discovery, shared by the index/extract/preset paths.

Two install shapes exist:
  * Steam GLOBAL / Yostar: every bundle ships in
    ``.../StreamingAssets/aa/StandaloneWindows64/<hash>.bundle``.
  * bilibili: only a couple of bootstrap bundles ship there; the real content is
    streamed through Unity's WebRequest download cache and lands in
    ``<game-root>/AssetBundleCache/<name-hash>/<content-hash>/__data``. Those
    ``__data`` files are ordinary UnityFS bundles, so the whole pipeline can treat
    them like any other bundle once they are discovered.

``discover_bundles`` is tolerant about its argument: pass the ``aa`` dir, the
``StandaloneWindows64`` dir, or the game root — it finds the bundles either way.
"""
from __future__ import annotations
import pathlib


def find_asset_bundle_cache(start):
    """Return the ``AssetBundleCache`` dir at or above ``start`` (bilibili), or
    None for installs that ship bundles in StandaloneWindows64."""
    start = pathlib.Path(start)
    for base in (start, *start.parents):
        cand = base / "AssetBundleCache"
        if cand.is_dir():
            return cand
    return None


def _standalone_dirs(path):
    """Candidate StandaloneWindows64 dirs, whether ``path`` is that dir itself, the
    ``aa`` dir, or the game root."""
    path = pathlib.Path(path)
    yield path  # path may itself be the bundles dir
    yield path / "StandaloneWindows64"
    yield path / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64"


def discover_bundles(path, *, extra_cache_dirs=(), include_windows_cache=False):
    """Every on-disk bundle for an install: ``StandaloneWindows64/*.bundle`` plus,
    when present, every ``AssetBundleCache/<name>/<hash>/__data`` and any
    additional Unity download cache roots (``<bundleName>/<hash>/__data``).
    Returns a sorted list of unique string paths."""
    seen = set()
    for d in _standalone_dirs(path):
        if d.is_dir():
            for b in d.glob("*.bundle"):
                seen.add(str(b))
    cache_dirs = []
    cache = find_asset_bundle_cache(path)
    if cache is not None:
        cache_dirs.append(cache)
    for extra in extra_cache_dirs:
        p = pathlib.Path(extra)
        if p.is_dir():
            cache_dirs.append(p)
    if include_windows_cache:
        import os, sys
        if sys.platform == "win32":
            prof = os.environ.get("USERPROFILE")
            if prof:
                u_cache = pathlib.Path(prof) / "AppData" / "LocalLow" / "Unity" / "wfs_HeavenBurnsRed"
                if u_cache.is_dir():
                    cache_dirs.append(u_cache)
    for cdir in cache_dirs:
        for b in cdir.glob("*/*/__data"):
            # Never pick Unity's in-progress Temp cache or locked active downloads
            if b.parent.parent.name.lower() == "temp":
                continue
            if (b.parent / "__lock").exists():
                continue
            seen.add(str(b))
    return sorted(seen)


def bundle_id(bundle_path) -> str:
    """Stable manifest identifier for a bundle. StandaloneWindows64 bundles are
    named by their content hash (``<hash>.bundle``); AssetBundleCache bundles are
    ALL named ``__data``, so identify them by their two cache dirs
    ``<name-hash>/<content-hash>`` — otherwise every bilibili bundle collapses to
    one name."""
    p = pathlib.Path(bundle_path)
    if p.name == "__data" and len(p.parts) >= 3:
        return "/".join(p.parts[-3:-1])
    return p.name
