"""L0 resource source discovery, effective Catalog selection, and availability.

Implements the resource source rules from the asset index design:

* **AssetState** (``local_asset_hash``, ``local_asset_version``,
  ``local_unity_version``, ``channel``, ``build_id``): passed in as read-only
  metadata by the caller / Runtime Host / CLI. The index core never touches the
  OS registry implicitly. An explicit opt-in helper
  :func:`read_windows_playerprefs_state` is provided for CLI users on Windows.
* **Cache roots**: on Windows, LocalLow download/remote-catalog roots are
  auto-detected by default unless disabled (``auto_detect_windows=False``), in
  addition to explicit overrides and bilibili's ``AssetBundleCache``.
* **Effective Catalog selection**:
  1. Explicit user-supplied catalog file (``catalog_source="user"``).
  2. Cached remote catalog ``<remote_catalog_dir>/catalog_<localAssetHash>.bin``
     matched by exact full ``localAssetHash`` (never guessed by mtime;
     ``catalog_source="cached_remote"``).
  3. Installed ``<aa_dir>/catalog.bin`` (``catalog_source="installed"``),
     comparing its ``settings.json`` asset hash against ``localAssetHash`` and
     setting ``possibly_stale=True`` whenever they disagree or
     ``localAssetHash`` is unknown.
* **Bundle source & availability resolution**:
  Classifies every catalog bundle into ``installed``, ``cached``, ``fetched``,
  ``remote_only``, ``missing``, or ``load_failed`` (updated during L1),
  distinguishing local-route vs remote-route via ``local_assets_list.json``
  when available (with explicit discrepancy reporting) and falling back to
  file-existence approximation otherwise.
"""
from __future__ import annotations

import dataclasses
import hashlib
import json
import os
import pathlib
import re
import sys
from typing import Iterable

from .catalog import Catalog, Location
from .discovery import find_asset_bundle_cache
from .local_assets import (
    LocalAssetsListResult,
    RoutingDiscrepancy,
    diff_routing_vs_disk,
    load_local_assets_list,
    sound_file_hash_name,
)

AVAILABILITY_INSTALLED = "installed"
AVAILABILITY_CACHED = "cached"
AVAILABILITY_FETCHED = "fetched"
AVAILABILITY_REMOTE_ONLY = "remote_only"
AVAILABILITY_LOAD_FAILED = "load_failed"
AVAILABILITY_MISSING = "missing"

ALL_AVAILABILITIES = frozenset({
    AVAILABILITY_INSTALLED,
    AVAILABILITY_CACHED,
    AVAILABILITY_FETCHED,
    AVAILABILITY_REMOTE_ONLY,
    AVAILABILITY_LOAD_FAILED,
    AVAILABILITY_MISSING,
})

CATALOG_SOURCE_CACHED_REMOTE = "cached_remote"
CATALOG_SOURCE_INSTALLED = "installed"
CATALOG_SOURCE_USER = "user"

ZERO_HASH_HEX = "0" * 32

_CATALOG_HASH_RE = re.compile(r"catalog_([0-9a-fA-F]{16,64})\.(?:hash|bin)\b")
_CATALOG_VER_RE = re.compile(r"/assets/([^/]+)/[^/]+/catalog_")
_HEX_HASH_RE = re.compile(r"^[0-9a-f]{16,64}$")


def is_sound_backed_relative_path(relative_path: str | None) -> bool:
    """Return True when a bundle record resolves to a CRIWARE Sound/ file."""
    if not relative_path:
        return False
    return relative_path.startswith("Sound/") or relative_path.startswith("persistent/Sound/")


@dataclasses.dataclass(frozen=True)
class AssetState:
    """Read-only runtime asset version state supplied by caller or host."""

    local_asset_hash: str | None = None
    local_asset_version: str | None = None
    local_unity_version: str | None = None
    channel: str = "global"
    build_id: str | None = None


@dataclasses.dataclass(frozen=True)
class CacheRoots:
    """Resolved on-disk roots for game caches and hbrip's fetched cache."""

    unity_cache_dirs: tuple[pathlib.Path, ...] = ()
    remote_catalog_dirs: tuple[pathlib.Path, ...] = ()
    fetched_cache_dir: pathlib.Path | None = None
    persistent_sound_dirs: tuple[pathlib.Path, ...] = ()


@dataclasses.dataclass(frozen=True)
class EffectiveCatalogSelection:
    """Result of selecting which Catalog file governs an installation."""

    catalog_path: pathlib.Path
    catalog_source: str  # "cached_remote" | "installed" | "user"
    asset_hash: str | None  # effective asset hash (from state or settings.json)
    installed_asset_hash: str | None
    asset_version: str | None
    catalog_digest: str  # SHA-256 of the exact catalog.bin bytes
    possibly_stale: bool
    stale_reason: str | None = None
    channel: str = "global"
    build_id: str | None = None


@dataclasses.dataclass(frozen=True)
class BundleSourceRecord:
    """Resolved source and availability for one catalog bundle."""

    bundle_file: str  # catalog filename (e.g. "<hash>.bundle")
    logical_name: str  # ABRO bundle_name or bundle_file
    internal_id: str | None
    is_remote_internal_id: bool
    catalog_hash: str | None  # ABRO hash (may be 32 zeros for local built-in bundles)
    catalog_crc: int
    catalog_size: int
    identity: bytes  # stable 32-byte content identity key for bundle table
    availability: str  # installed | cached | fetched | remote_only | missing
    source_kind: str | None  # "install" | "cache" | "fetched" | None
    local_path: pathlib.Path | None
    relative_path: str | None
    file_size: int | None
    mtime_ns: int | None
    listed_local: bool | None  # True/False from local_assets_list.json, else None


@dataclasses.dataclass(frozen=True)
class BundleResolutionReport:
    """Full L0 bundle resolution output for one catalog."""

    bundles: dict[str, BundleSourceRecord]
    local_assets: LocalAssetsListResult
    discrepancies: tuple[RoutingDiscrepancy, ...]
    routing_mode: str  # "local_assets_list" | "file_existence_approx"
    counts_by_availability: dict[str, int]


def is_remote_internal_id(internal_id: str | None) -> bool:
    """Return True when an Addressables InternalId is a remote HTTP(S) URI."""
    if not internal_id:
        return False
    low = internal_id.strip().lower()
    return low.startswith("http://") or low.startswith("https://")


def read_settings_catalog_info(aa_dir: str | pathlib.Path) -> tuple[str | None, str | None]:
    """Extract ``(installed_asset_hash, installed_asset_version)`` from ``aa/settings.json``.

    Unlike ``aa/catalog.hash`` (which is the Addressables content hash), the
    ``catalog_<assetHash>.hash`` URI inside ``settings.json`` carries the game's
    actual build-time asset hash and asset version.
    """
    settings_path = pathlib.Path(aa_dir) / "settings.json"
    if not settings_path.is_file():
        return None, None
    try:
        doc = json.loads(settings_path.read_text(encoding="utf-8-sig"))
    except Exception:  # noqa: BLE001
        return None, None
    asset_hash: str | None = None
    asset_ver: str | None = None
    for loc in doc.get("m_CatalogLocations", []) or []:
        iid = loc.get("m_InternalId") or ""
        if not isinstance(iid, str):
            continue
        if asset_hash is None:
            m = _CATALOG_HASH_RE.search(iid)
            if m:
                asset_hash = m.group(1).lower()
        if asset_ver is None:
            mv = _CATALOG_VER_RE.search(iid)
            if mv:
                asset_ver = mv.group(1)
    return asset_hash, asset_ver


def read_steam_build_id(game_root: str | pathlib.Path) -> str | None:
    """Optionally read Steam ``buildid`` from sibling ``appmanifest_*.acf`` if present."""
    root = pathlib.Path(game_root).resolve()
    steamapps = root.parent.parent if root.parent.name.lower() == "common" else None
    if steamapps is None or not steamapps.is_dir():
        return None
    installdir = root.name.lower()
    for acf in sorted(steamapps.glob("appmanifest_*.acf")):
        try:
            text = acf.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        m_dir = re.search(r'"installdir"\s+"([^"]+)"', text, re.I)
        if not m_dir or m_dir.group(1).lower() != installdir:
            continue
        m_bid = re.search(r'"buildid"\s+"([^"]+)"', text, re.I)
        if m_bid:
            return m_bid.group(1)
    return None


def read_windows_playerprefs_state(
    subkey: str = r"Software\wfs\HeavenBurnsRed",
    *,
    channel: str = "global",
) -> AssetState:
    """Explicit opt-in helper to read Unity PlayerPrefs on Windows.

    The index engine never calls this automatically; callers/CLI must request it
    explicitly. Returns an empty :class:`AssetState` on non-Windows or when the
    key is absent.
    """
    if sys.platform != "win32":
        return AssetState(channel=channel)
    try:
        import winreg
    except ImportError:
        return AssetState(channel=channel)
    values: dict[str, str] = {}
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, subkey) as key:
            i = 0
            while True:
                try:
                    name, val, _typ = winreg.EnumValue(key, i)
                except OSError:
                    break
                i += 1
                for prefix in (
                    "AssetHashManager.localAssetHash_h",
                    "AssetHashManager.localAssetVersion_h",
                    "AssetHashManager.localUnityVersion_h",
                ):
                    if name.startswith(prefix):
                        if isinstance(val, bytes):
                            s = val.rstrip(b"\x00").decode("utf-8", errors="replace")
                        else:
                            s = str(val)
                        values[prefix] = s.strip()
    except OSError:
        return AssetState(channel=channel)
    return AssetState(
        local_asset_hash=values.get("AssetHashManager.localAssetHash_h") or None,
        local_asset_version=values.get("AssetHashManager.localAssetVersion_h") or None,
        local_unity_version=values.get("AssetHashManager.localUnityVersion_h") or None,
        channel=channel,
    )


def default_windows_locallow_root() -> pathlib.Path | None:
    """Return ``%USERPROFILE%/AppData/LocalLow`` on Windows when available."""
    if sys.platform != "win32":
        return None
    profile = os.environ.get("USERPROFILE")
    if not profile:
        return None
    p = pathlib.Path(profile) / "AppData" / "LocalLow"
    return p if p.is_dir() else None


def discover_cache_roots(
    game_or_aa_path: str | pathlib.Path | None = None,
    *,
    unity_cache_dirs: Iterable[str | pathlib.Path] = (),
    remote_catalog_dirs: Iterable[str | pathlib.Path] = (),
    fetched_cache_dir: str | pathlib.Path | None = None,
    persistent_sound_dirs: Iterable[str | pathlib.Path] = (),
    auto_detect_windows: bool = True,
    locallow_override: str | pathlib.Path | None = None,
) -> CacheRoots:
    """Collect Unity download cache, remote catalog cache, Sound cache, and fetched cache dirs.

    On Windows, when ``auto_detect_windows=True`` (the default), automatically
    checks ``LocalLow/Unity/wfs_HeavenBurnsRed`` and
    ``LocalLow/wfs/HeavenBurnsRed/{com.unity.addressables,Sound}``. Also checks
    bilibili's ``AssetBundleCache`` near ``game_or_aa_path``.
    """
    u_dirs: list[pathlib.Path] = []
    r_dirs: list[pathlib.Path] = []
    s_dirs: list[pathlib.Path] = []

    def _add_unique(target: list[pathlib.Path], p: pathlib.Path | None) -> None:
        if p is None:
            return
        rp = pathlib.Path(p)
        if rp.is_dir() and rp not in target:
            target.append(rp)

    for d in unity_cache_dirs:
        _add_unique(u_dirs, pathlib.Path(d))
    for d in remote_catalog_dirs:
        _add_unique(r_dirs, pathlib.Path(d))
    for d in persistent_sound_dirs:
        _add_unique(s_dirs, pathlib.Path(d))

    if game_or_aa_path is not None:
        bili = find_asset_bundle_cache(game_or_aa_path)
        if bili is not None:
            _add_unique(u_dirs, bili)

    locallow: pathlib.Path | None = None
    if locallow_override is not None:
        p = pathlib.Path(locallow_override)
        locallow = p if p.is_dir() else None
    elif auto_detect_windows:
        locallow = default_windows_locallow_root()

    if locallow is not None:
        _add_unique(u_dirs, locallow / "Unity" / "wfs_HeavenBurnsRed")
        _add_unique(r_dirs, locallow / "wfs" / "HeavenBurnsRed" / "com.unity.addressables")
        _add_unique(s_dirs, locallow / "wfs" / "HeavenBurnsRed" / "Sound")

    f_dir = pathlib.Path(fetched_cache_dir) if fetched_cache_dir is not None else None
    if f_dir is not None and not f_dir.is_dir():
        f_dir = None

    return CacheRoots(
        unity_cache_dirs=tuple(u_dirs),
        remote_catalog_dirs=tuple(r_dirs),
        fetched_cache_dir=f_dir,
        persistent_sound_dirs=tuple(s_dirs),
    )


def _sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def select_effective_catalog(
    aa_dir: str | pathlib.Path | None,
    *,
    explicit_catalog: str | pathlib.Path | None = None,
    asset_state: AssetState | None = None,
    cache_roots: CacheRoots | None = None,
    build_id: str | None = None,
) -> EffectiveCatalogSelection:
    """Select the effective binary catalog according to 02 §3.1 rules.

    1. Explicit ``explicit_catalog`` always wins (``catalog_source="user"``).
    2. If ``asset_state.local_asset_hash`` is set and a matching
       ``catalog_<localAssetHash>.bin`` exists under any remote catalog cache
       directory, select it by exact full-hash match
       (``catalog_source="cached_remote"``). Never guesses by file mtime.
    3. Otherwise select installed ``<aa_dir>/catalog.bin``
       (``catalog_source="installed"``) and mark ``possibly_stale=True`` if
       ``local_asset_hash`` is missing or differs from ``settings.json``'s
       installed asset hash.
    """
    state = asset_state or AssetState()
    roots = cache_roots or CacheRoots()
    installed_hash: str | None = None
    installed_ver: str | None = None
    if aa_dir is not None:
        installed_hash, installed_ver = read_settings_catalog_info(aa_dir)
    eff_build_id = state.build_id or build_id

    if explicit_catalog is not None:
        cp = pathlib.Path(explicit_catalog)
        if not cp.is_file():
            raise FileNotFoundError(f"explicit catalog not found: {cp}")
        # Try to infer asset hash from filename catalog_<hash>.bin if not supplied
        m = _CATALOG_HASH_RE.search(cp.name)
        inferred = m.group(1).lower() if m else None
        cleaned_state_hash = state.local_asset_hash.strip().lower() if state.local_asset_hash else None
        eff_hash = (cleaned_state_hash or None) or inferred or installed_hash
        return EffectiveCatalogSelection(
            catalog_path=cp,
            catalog_source=CATALOG_SOURCE_USER,
            asset_hash=eff_hash,
            installed_asset_hash=installed_hash,
            asset_version=state.local_asset_version or installed_ver,
            catalog_digest=_sha256_file(cp),
            possibly_stale=False,
            stale_reason=None,
            channel=state.channel,
            build_id=eff_build_id,
        )

    want_hash = state.local_asset_hash.strip().lower() if state.local_asset_hash else None
    if want_hash == "":
        want_hash = None
    if want_hash:
        if not _HEX_HASH_RE.match(want_hash):
            raise ValueError(f"invalid local_asset_hash (expected 16..=64 hex chars): {want_hash}")
        target_name = f"catalog_{want_hash}.bin"
        for rdir in roots.remote_catalog_dirs:
            cand = rdir / target_name
            if cand.is_file():
                return EffectiveCatalogSelection(
                    catalog_path=cand,
                    catalog_source=CATALOG_SOURCE_CACHED_REMOTE,
                    asset_hash=want_hash,
                    installed_asset_hash=installed_hash,
                    asset_version=state.local_asset_version or installed_ver,
                    catalog_digest=_sha256_file(cand),
                    possibly_stale=False,
                    stale_reason=None,
                    channel=state.channel,
                    build_id=eff_build_id,
                )

    if aa_dir is None:
        raise FileNotFoundError("no aa_dir or explicit_catalog provided")
    installed_bin = pathlib.Path(aa_dir) / "catalog.bin"
    if not installed_bin.is_file():
        raise FileNotFoundError(f"installed catalog not found: {installed_bin}")

    possibly_stale = False
    stale_reason: str | None = None
    if want_hash is None:
        possibly_stale = True
        stale_reason = "local_asset_hash_unavailable"
    elif installed_hash is None:
        possibly_stale = True
        stale_reason = "installed_asset_hash_unavailable"
    elif want_hash != installed_hash:
        possibly_stale = True
        stale_reason = f"remote_catalog_missing_for_{want_hash[:12]}"

    return EffectiveCatalogSelection(
        catalog_path=installed_bin,
        catalog_source=CATALOG_SOURCE_INSTALLED,
        asset_hash=installed_hash or want_hash,
        installed_asset_hash=installed_hash,
        asset_version=installed_ver or state.local_asset_version,
        catalog_digest=_sha256_file(installed_bin),
        possibly_stale=possibly_stale,
        stale_reason=stale_reason,
        channel=state.channel,
        build_id=eff_build_id,
    )


def compute_bundle_identity(
    *,
    channel: str,
    bundle_file: str,
    bundle_name: str | None,
    content_hash: str | None,
    crc: int,
    size: int,
    local_file_digest: bytes | None = None,
) -> bytes:
    """Compute a 32-byte ``BundleIdentity`` BLOB (02 §4).

    Combines channel namespace, content hash (or actual file digest / filename
    when the catalog carries an all-zero hash for local built-in bundles), and
    container metadata so distinct bundles never collide even when ABRO hash is
    all zeros.
    """
    h = hashlib.sha256()
    h.update(b"hbrip:bundle:v1\0")
    h.update(channel.encode("utf-8"))
    h.update(b"\0")
    norm_hash = (content_hash or "").strip().lower()
    if norm_hash and norm_hash != ZERO_HASH_HEX:
        h.update(b"abro:")
        h.update(norm_hash.encode("ascii", errors="ignore"))
        h.update(b"\0")
        h.update(str(int(size)).encode("ascii"))
        h.update(b":")
        h.update(str(int(crc)).encode("ascii"))
    elif local_file_digest is not None:
        h.update(b"file:")
        h.update(local_file_digest)
    else:
        h.update(b"local:")
        h.update(bundle_file.encode("utf-8"))
        h.update(b"\0")
        h.update((bundle_name or "").encode("utf-8"))
        h.update(b"\0")
        h.update(str(int(size)).encode("ascii"))
    return h.digest()


def _index_unity_cache(
    cache_dirs: Iterable[pathlib.Path],
) -> dict[tuple[str, str], tuple[pathlib.Path, int | None, int | None]]:
    """Map ``(bundle_name, hash_lower) -> (__data path, size, mtime_ns)`` across caches.

    Handles multiple ``<Hash>`` subdirectories under the same ``<BundleName>``
    cleanly by keying on the exact ``(bundle_name, hash)`` pair.
    """
    out: dict[tuple[str, str], tuple[pathlib.Path, int | None, int | None]] = {}
    for root in cache_dirs:
        if not root.is_dir():
            continue
        try:
            with os.scandir(root) as it1:
                for bdir in it1:
                    if not bdir.is_dir(follow_symlinks=False):
                        continue
                    bname = bdir.name
                    if bname.lower() == "temp":
                        continue
                    try:
                        with os.scandir(bdir.path) as it2:
                            for hdir in it2:
                                if not hdir.is_dir(follow_symlinks=False):
                                    continue
                                hpath = pathlib.Path(hdir.path)
                                if (hpath / "__lock").exists():
                                    continue
                                key = (bname, hdir.name.lower())
                                if key in out:
                                    continue
                                data_path = hpath / "__data"
                                try:
                                    st = data_path.stat()
                                    if data_path.is_file():
                                        out[key] = (data_path, st.st_size, st.st_mtime_ns)
                                except OSError:
                                    continue
                    except OSError:
                        continue
        except OSError:
            continue
    return out


def _index_flat_dir(
    directory: pathlib.Path | None,
) -> dict[str, tuple[pathlib.Path, int | None, int | None]]:
    """Map ``filename -> (path, size, mtime_ns)`` using ``os.scandir`` (no extra stat on Windows)."""
    out: dict[str, tuple[pathlib.Path, int | None, int | None]] = {}
    if directory is None or not directory.is_dir():
        return out
    try:
        with os.scandir(directory) as it:
            for entry in it:
                if entry.is_file(follow_symlinks=False):
                    try:
                        st = entry.stat(follow_symlinks=False)
                        out[entry.name] = (pathlib.Path(entry.path), st.st_size, st.st_mtime_ns)
                    except OSError:
                        out[entry.name] = (pathlib.Path(entry.path), None, None)
    except OSError:
        pass
    return out


def _safe_stat(path: pathlib.Path) -> tuple[int | None, int | None]:
    try:
        st = path.stat()
        return st.st_size, st.st_mtime_ns
    except OSError:
        return None, None


def _index_sound_dirs(
    install_sound_dir: pathlib.Path | None,
    persistent_sound_dirs: Iterable[pathlib.Path],
) -> dict[str, tuple[bool, str, pathlib.Path, int | None, int | None]]:
    """Map uppercase Sound filename -> ``(is_install, raw_name, path, size, mtime_ns)``."""
    out: dict[str, tuple[bool, str, pathlib.Path, int | None, int | None]] = {}

    def _scan(d: pathlib.Path, is_install: bool) -> None:
        if not d.is_dir():
            return
        try:
            with os.scandir(d) as it:
                for entry in it:
                    if entry.is_file(follow_symlinks=False):
                        upper = entry.name.upper()
                        if upper in out:
                            continue
                        try:
                            st = entry.stat(follow_symlinks=False)
                            out[upper] = (is_install, entry.name, pathlib.Path(entry.path), st.st_size, st.st_mtime_ns)
                        except OSError:
                            out[upper] = (is_install, entry.name, pathlib.Path(entry.path), None, None)
        except OSError:
            pass

    if install_sound_dir is not None:
        _scan(install_sound_dir, True)
    for pd in persistent_sound_dirs:
        _scan(pathlib.Path(pd), False)
    return out


def resolve_bundle_sources(
    cat: Catalog,
    *,
    bundles_dir: str | pathlib.Path | None = None,
    cache_roots: CacheRoots | None = None,
    local_assets: LocalAssetsListResult | None = None,
    game_root: str | pathlib.Path | None = None,
    sound_dir: str | pathlib.Path | None = None,
    channel: str = "global",
    load_local_list: bool = True,
) -> BundleResolutionReport:
    """Resolve on-disk location, availability, and routing discrepancies for every catalog bundle.

    Precedence of physical sources:
    1. ``installed``: ``<bundles_dir>/<bundle_file>``
    2. ``cached``: ``<unity_cache>/<bundle_name>/<hash>/__data``
    3. ``fetched``: ``<fetched_cache>/<hash>.bundle``, ``<fetched_cache>/<hash>``, or ``<fetched_cache>/<bundle_file>``
    4. ``Sound/`` CRIWARE files matched via ``MD5(address).upper()``:
       ``StreamingAssets/Sound`` -> ``installed``; ``persistentDataPath/Sound`` -> ``cached``.

    When absent from all local sources:
    * Non-remote InternalId -> ``missing``
    * Remote InternalId:
      - If ``local_assets_list.json`` is available and lists the file -> ``missing``
        (also recorded in ``discrepancies`` as ``listed_local_not_on_disk``).
      - Otherwise -> ``remote_only`` (not split by download tags).
    """
    roots = cache_roots or CacheRoots()
    bdir = pathlib.Path(bundles_dir) if bundles_dir is not None else None
    installed_map = _index_flat_dir(bdir)
    cached_map = _index_unity_cache(roots.unity_cache_dirs)
    fetched_map = _index_flat_dir(roots.fetched_cache_dir)

    eff_sound_dir: pathlib.Path | None = pathlib.Path(sound_dir) if sound_dir is not None else None
    if eff_sound_dir is None and game_root is not None:
        cand_sound = pathlib.Path(game_root) / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound"
        if cand_sound.is_dir():
            eff_sound_dir = cand_sound
    sound_map = _index_sound_dirs(eff_sound_dir, roots.persistent_sound_dirs)

    if local_assets is None:
        if load_local_list and game_root is not None:
            local_assets = load_local_assets_list(game_root=game_root)
        else:
            local_assets = LocalAssetsListResult(
                available=False,
                error="local_assets_list not supplied",
            )

    blocs: dict[str, Location] = cat.bundle_locations()
    bundle_addrs: dict[str, list[str]] = {}
    if sound_map:
        for key, owners in cat.address_owner_bundles().items():
            for o in owners:
                bundle_addrs.setdefault(o, []).append(key)

    records: dict[str, BundleSourceRecord] = {}
    counts: dict[str, int] = {}
    remote_bundle_files: list[str] = []

    for bfile, loc in blocs.items():
        data = loc.data if isinstance(loc.data, dict) else {}
        bname = data.get("bundle_name") or bfile
        chash = (data.get("hash") or "").lower() or None
        crc = int(data.get("crc") or 0)
        csize = int(data.get("bundle_size") or 0)
        is_remote = is_remote_internal_id(loc.internal_id)
        if is_remote:
            remote_bundle_files.append(bfile)
        listed_local = local_assets.contains(bfile) if local_assets.available else None

        local_path: pathlib.Path | None = None
        source_kind: str | None = None
        rel_path: str | None = None
        fsize: int | None = None
        mtime_ns: int | None = None
        availability: str

        fetched_hit_name: str | None = None
        if bfile in fetched_map:
            fetched_hit_name = bfile
        elif chash and chash != ZERO_HASH_HEX:
            if f"{chash}.bundle" in fetched_map:
                fetched_hit_name = f"{chash}.bundle"
            elif chash in fetched_map:
                fetched_hit_name = chash

        if bfile in installed_map:
            local_path, fsize, mtime_ns = installed_map[bfile]
            source_kind = "install"
            rel_path = f"StandaloneWindows64/{bfile}"
            availability = AVAILABILITY_INSTALLED
        elif chash and chash != ZERO_HASH_HEX and (bname, chash) in cached_map:
            local_path, fsize, mtime_ns = cached_map[(bname, chash)]
            source_kind = "cache"
            rel_path = f"{bname}/{chash}/__data"
            availability = AVAILABILITY_CACHED
        elif fetched_hit_name is not None:
            local_path, fsize, mtime_ns = fetched_map[fetched_hit_name]
            source_kind = "fetched"
            rel_path = fetched_hit_name
            availability = AVAILABILITY_FETCHED
        else:
            # Check Sound/ CRIWARE media match (`StreamingAssets/Sound` -> installed, `persistentDataPath/Sound` -> cached)
            matched_sound = None
            if sound_map:
                for addr in bundle_addrs.get(bfile, ()):
                    hit = sound_map.get(sound_file_hash_name(addr))
                    if hit is not None:
                        matched_sound = hit
                        break
            if matched_sound is not None:
                is_inst, raw_name, spath, fsize, mtime_ns = matched_sound
                local_path = spath
                source_kind = "install" if is_inst else "cache"
                rel_path = f"Sound/{raw_name}" if is_inst else f"persistent/Sound/{raw_name}"
                availability = AVAILABILITY_INSTALLED if is_inst else AVAILABILITY_CACHED
            elif not is_remote:
                availability = AVAILABILITY_MISSING
            elif listed_local is True:
                availability = AVAILABILITY_MISSING
            else:
                availability = AVAILABILITY_REMOTE_ONLY

        identity = compute_bundle_identity(
            channel=channel,
            bundle_file=bfile,
            bundle_name=bname,
            content_hash=chash,
            crc=crc,
            size=csize,
        )
        records[bfile] = BundleSourceRecord(
            bundle_file=bfile,
            logical_name=bname,
            internal_id=loc.internal_id,
            is_remote_internal_id=is_remote,
            catalog_hash=chash,
            catalog_crc=crc,
            catalog_size=csize,
            identity=identity,
            availability=availability,
            source_kind=source_kind,
            local_path=local_path,
            relative_path=rel_path,
            file_size=fsize,
            mtime_ns=mtime_ns,
            listed_local=listed_local,
        )
        counts[availability] = counts.get(availability, 0) + 1

    # Compute local_assets_list vs on-disk StandaloneWindows64 discrepancies when available
    discrepancies: list[RoutingDiscrepancy] = []
    if local_assets.available:
        on_disk_set = set(installed_map.keys())
        sound_names = set(sound_map.keys())
        discrepancies = diff_routing_vs_disk(
            remote_bundle_files,
            on_disk_set,
            local_assets,
            bundle_addresses=bundle_addrs,
            sound_filenames=sound_names,
        )

    return BundleResolutionReport(
        bundles=records,
        local_assets=local_assets,
        discrepancies=tuple(discrepancies),
        routing_mode="local_assets_list" if local_assets.available else "file_existence_approx",
        counts_by_availability=counts,
    )


def write_bundle_sources_report(
    selection: EffectiveCatalogSelection,
    resolution: BundleResolutionReport,
    dst: str | pathlib.Path,
) -> str:
    """Atomically write ``bundle_sources.json`` (L0 source & routing projection)."""
    import tempfile

    dst_path = pathlib.Path(dst)
    dst_path.parent.mkdir(parents=True, exist_ok=True)
    payload = {
        "format": "hbrip.catalog.bundle-sources",
        "version": 1,
        "catalog": {
            "source": selection.catalog_source,
            "path": str(selection.catalog_path),
            "assetHash": selection.asset_hash,
            "installedAssetHash": selection.installed_asset_hash,
            "assetVersion": selection.asset_version,
            "sha256": selection.catalog_digest,
            "possiblyStale": selection.possibly_stale,
            "staleReason": selection.stale_reason,
            "channel": selection.channel,
            "buildId": selection.build_id,
        },
        "routing": {
            "mode": resolution.routing_mode,
            "localAssetsListAvailable": resolution.local_assets.available,
            "localAssetsListCount": len(resolution.local_assets.files),
            "localAssetsListSha256": resolution.local_assets.plain_sha256,
            "localAssetsListError": resolution.local_assets.error,
            "discrepancyCount": len(resolution.discrepancies),
            "discrepancySummary": {
                "listedLocalNotOnDisk": sum(
                    1 for d in resolution.discrepancies if d.kind == "listed_local_not_on_disk"
                ),
                "listedLocalMatchedSoundFile": sum(
                    1
                    for d in resolution.discrepancies
                    if d.kind == "listed_local_not_on_disk" and d.has_sound_file
                ),
                "onDiskNotListed": sum(
                    1 for d in resolution.discrepancies if d.kind == "on_disk_not_listed"
                ),
            },
        },
        "countsByAvailability": dict(sorted(resolution.counts_by_availability.items())),
        "discrepancies": [
            {
                "bundle": d.bundle_file,
                "kind": d.kind,
                "hasSoundFile": d.has_sound_file,
                "soundAddress": d.sound_address,
            }
            for d in resolution.discrepancies
        ],
        "bundles": [
            {
                "bundleFile": rec.bundle_file,
                "logicalName": rec.logical_name,
                "internalId": rec.internal_id,
                "hash": rec.catalog_hash,
                "crc": rec.catalog_crc,
                "catalogSize": rec.catalog_size,
                "availability": rec.availability,
                "source": rec.source_kind,
                "relativePath": rec.relative_path,
                "fileSize": rec.file_size,
                "listedLocal": rec.listed_local,
            }
            for _, rec in sorted(resolution.bundles.items())
        ],
    }
    fd, tmp_name = tempfile.mkstemp(
        dir=str(dst_path.parent),
        prefix=f".{dst_path.name}.",
        suffix=".tmp",
    )
    tmp = pathlib.Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as fh:
            json.dump(payload, fh, ensure_ascii=False, indent=1)
            fh.write("\n")
        os.replace(tmp, dst_path)
    except BaseException:
        try:
            tmp.unlink()
        except OSError:
            pass
        raise
    return str(dst_path)
