"""Extraction presets: declarative path rules + pure output relocation.

A preset selects a minimal set of assets by path rule (resolved against the
catalog or index backend) and relocates the extracted output into a
preset/language-organized tree. See
docs/localization.md.
"""
from __future__ import annotations
import json
import os
import pathlib
import re

from .discovery import discover_bundles, bundle_id as _bundle_id

TRANSLATION_ROOTS = ("lua", "master", "ui", "contents")

# --- resolution rules (globs over the ORIGINAL asset path, *.bytes etc.) ---
_LUA_BASE = ("assets/lua/*.bytes", ("assets/lua/localize/*",))
_MASTER_BASE = ("assets/excel/masterbin/*.bytes", ())
_LUA_OVERLAY = ("assets/lua/localize/luatolocalizebin/*", ())
_MASTER_OVERLAY = ("assets/excel/localize/*", ())
_UI_OVERLAY = ("assets/ui/localize/*", ())
_CONTENTS_OVERLAY = ("assets/contents/localize/*", ())


def preset_rules(preset, roots=None):
    """(include_glob, exclude_globs) rules for the preset. For 'translation',
    ``roots`` selects which categories to include (default: all)."""
    if preset == "gamedata":
        return [_LUA_BASE, _MASTER_BASE]
    if preset == "translation":
        roots = set(roots) if roots is not None else set(TRANSLATION_ROOTS)
        rules = []
        if "lua" in roots:
            rules += [_LUA_BASE, _LUA_OVERLAY]
        if "master" in roots:
            rules += [_MASTER_BASE, _MASTER_OVERLAY]
        if "ui" in roots:
            rules += [_UI_OVERLAY]
        if "contents" in roots:
            rules += [_CONTENTS_OVERLAY]
        return rules
    raise ValueError(f"unknown preset {preset!r}")


# --- output relocation (structural; matches the STAGING path, any extension) ---
_OVERLAYS = (
    ("lua", re.compile(r"^Assets/Lua/Localize/LuaToLocaLizeBin/(?P<lang>[^/]+)/(?P<rel>.+)$", re.I)),
    ("master", re.compile(r"^Assets/Excel/Localize/(?P<lang>[^/]+)/MasterBin/(?P<rel>.+)$", re.I)),
    ("ui", re.compile(r"^Assets/UI/Localize/(?P<lang>[^/]+)/(?P<rel>.+)$", re.I)),
    ("contents", re.compile(r"^Assets/Contents/Localize/(?P<lang>[^/]+)/(?P<rel>.+)$", re.I)),
)
_LUA_BASE_RE = re.compile(r"^Assets/Lua/(?P<rel>.+)$", re.I)
_MASTER_BASE_RE = re.compile(r"^Assets/Excel/MasterBin/(?P<rel>.+)$", re.I)
_LUA_LOCALIZE_PREFIX = re.compile(r"^Assets/Lua/Localize/", re.I)


def relocate(preset, base_lang, path):
    """Map a staging Assets/... path to '<preset>/...' or None if out of scope.
    Pure, no I/O. Lang segments preserve case; matching is case-insensitive."""
    p = path.replace("\\", "/")
    if preset == "gamedata":
        if _LUA_LOCALIZE_PREFIX.match(p):
            return None
        m = _MASTER_BASE_RE.match(p)
        if m:
            return f"gamedata/master/{m['rel']}"
        m = _LUA_BASE_RE.match(p)
        if m:
            return f"gamedata/lua/{m['rel']}"
        return None
    if preset == "translation":
        for cat, rx in _OVERLAYS:
            m = rx.match(p)
            if m:
                return f"translation/{m['lang']}/{cat}/{m['rel']}"
        if _LUA_LOCALIZE_PREFIX.match(p):
            return None  # an overlay we didn't match above -> not base
        m = _MASTER_BASE_RE.match(p)
        if m:
            return f"translation/{base_lang}/master/{m['rel']}"
        m = _LUA_BASE_RE.match(p)
        if m:
            return f"translation/{base_lang}/lua/{m['rel']}"
        return None
    raise ValueError(f"unknown preset {preset!r}")


def _apply_unity_version(version):
    """Export the fallback Unity version so this process AND its worker
    subprocesses pick it up via config.py's env read."""
    if version:
        os.environ["HBRIP_UNITY_VERSION"] = version
        import UnityPy
        UnityPy.config.FALLBACK_UNITY_VERSION = version


def _preset_worker(args):
    """Picklable pool worker: extract one bundle with a path_set filter into the
    staging dir. Never raises -- a bad bundle is reported, not fatal."""
    from . import extract as _extract
    from .exporters import text as _text
    target, index_db, staging, catalog_db, max_bundles, path_set_list, schema = args
    _text.ACTIVE_SCHEMA = schema
    try:
        files = _extract.extract_bundle(
            target, index_db, staging, types=None, catalog_db=catalog_db,
            max_bundles=max_bundles, path_set=set(path_set_list))
        return (target, "done", len(files), {})
    except Exception as e:  # noqa: BLE001
        return (target, "failed", str(e), {})


def _resolve(aa_dir, out, preset, roots):
    """Pick the backend and resolve (target_paths, owner_bundle_paths, catalog_db).
    Catalog backend when a parseable catalog.bin exists; else index backend
    (builds a full index of the bundles dir first)."""
    from . import catalog as _catalog, config as _config
    from .index import Index, build_index
    from .index_db import AssetIndexDB
    from .index_engine import build_l0_index
    aa = pathlib.Path(aa_dir)
    sw = aa / "StandaloneWindows64"
    rules = preset_rules(preset, roots)
    cat_bin = aa / "catalog.bin"
    meta = pathlib.Path(out) / ".hbrip"
    meta.mkdir(parents=True, exist_ok=True)
    if cat_bin.exists():
        try:
            index_db = meta / "index.sqlite"
            with AssetIndexDB(index_db) as db:
                summary, cat, _sel, res = build_l0_index(
                    db,
                    aa_dir=aa,
                    auto_detect_windows=False,
                    load_local_list=False,
                    save_snapshot=False,
                )
            cat_db = meta / "catalog.sqlite"
            _catalog.build_catalog_db(cat, str(cat_db),
                                      catalog_hash=_config.read_catalog_hash(aa))
            targets, bundles = _catalog.bundles_for_paths(str(cat_db), str(sw), rules)
            return targets, bundles, str(cat_db)
        except Exception:
            pass  # fall through to index backend
    # index backend: incremental index of all discovered bundles, then filter.
    index_db = meta / "index.sqlite"
    build_index(discover_bundles(aa), str(index_db),
                catalog_hash=_config.read_catalog_hash(aa))
    idx = Index(str(index_db), read_only=True)
    try:
        targets, bundles = idx.bundles_for_paths(rules)
    finally:
        idx.close()
    return targets, bundles, None


def run_preset(preset, aa_dir, out, *, base_lang="ja", roots=None,
               resolve_only=False, workers=None, budget=None, unity_version=None,
               schema=None):
    """``schema`` is a path to a MasterBin schema for this run. ``None`` keeps the
    schema shipped beside the module. The file is only read; it is not copied
    over that shipped schema. Its SHA-256 is printed so a caller can record which
    schema the decoded tables came from."""
    from . import scheduler, masterbin
    from .index import build_index
    _apply_unity_version(unity_version)
    schema_note = ""
    loaded = None
    if schema is not None:
        # One read. Workers receive the parsed document, so a later edit of the
        # file cannot change what they decode or disagree with the digest.
        try:
            loaded, schema_note = masterbin.read_schema(schema)
        except (OSError, ValueError) as exc:
            raise SystemExit(f"hbrip: {exc}")
        if not isinstance(loaded.get("classes"), dict) or not isinstance(loaded.get("enums"), list):
            raise SystemExit(f"hbrip: {schema} is not a master schema (needs classes and enums)")
    out = pathlib.Path(out)
    pdir = out / preset
    pdir.mkdir(parents=True, exist_ok=True)
    targets, bundles, catalog_db = _resolve(aa_dir, str(out), preset, roots)
    # manifest: owner-bundle identifiers (the minimal download/host set)
    names = sorted({_bundle_id(b) for b in bundles})
    (pdir / "_bundles.txt").write_text("\n".join(names) + ("\n" if names else ""),
                                       encoding="utf-8")
    if resolve_only:
        print(f"{preset}: {len(targets)} assets in {len(names)} bundles -> {pdir / '_bundles.txt'}")
        return 0

    staging = out / ".hbrip" / f"staging_{preset}"
    staging.mkdir(parents=True, exist_ok=True)
    # extraction needs an index covering the loaded bundles (for CAB dep resolution)
    index_db = out / ".hbrip" / "index.sqlite"
    if not index_db.exists():
        build_index([pathlib.Path(b) for b in bundles], str(index_db))
    maxb = scheduler.plan_max_bundles(scheduler.resolve_budget(budget))
    tlist = sorted(targets)
    args = [(b, str(index_db), str(staging), catalog_db, maxb, tlist, loaded) for b in bundles]
    acc = {"done": 0, "failed": 0, "files": 0}

    def on_result(r):
        _t, status, n, _c = r
        acc[status] = acc.get(status, 0) + 1
        if status == "done":
            acc["files"] += n

    scheduler.run(args, _preset_worker, workers=workers, budget=budget,
                  on_result=on_result)

    # relocate staging -> out/<preset>/...
    moved, langs = 0, {}
    for src in staging.rglob("*"):
        if not src.is_file():
            continue
        rel = src.relative_to(staging).as_posix()
        dst_rel = relocate(preset, base_lang, rel)
        if dst_rel is None:
            continue
        dst = out / dst_rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        os.replace(src, dst)
        moved += 1
        parts = dst_rel.split("/")
        if preset == "translation" and len(parts) > 1:
            langs[parts[1]] = langs.get(parts[1], 0) + 1
    report = {"preset": preset, "base_lang": base_lang, "assets": len(targets),
              "bundles": len(names), "extracted_files": acc["files"],
              "relocated_files": moved, "failed_bundles": acc.get("failed", 0),
              "langs": langs, "schemaDigest": schema_note}
    (pdir / "_report.json").write_text(json.dumps(report, indent=1), encoding="utf-8")
    print(f"{preset}: {moved} files -> {pdir}  (report: {pdir / '_report.json'})")
    if schema_note:
        print(f"schema: {schema_note}")
    return 0
