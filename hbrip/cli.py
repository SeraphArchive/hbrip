from __future__ import annotations
import argparse, pathlib, sys
from . import config  # noqa
from .index import build_index, Index
from .ledger import Ledger
from . import scheduler, extract as _extract, exporters
from .discovery import discover_bundles
from rich.progress import (
    Progress, BarColumn, TextColumn, TimeElapsedColumn, MofNCompleteColumn,
)


def _bar(total, desc):
    p = Progress(
        TextColumn("[bold]{task.description}"),
        BarColumn(),
        MofNCompleteColumn(),
        TimeElapsedColumn(),
    )
    return p, p.add_task(desc, total=total)


def _bundles(d):
    """All bundles under ``d``: StandaloneWindows64 ``*.bundle`` plus any
    bilibili ``AssetBundleCache/<name>/<hash>/__data`` (see discovery.py)."""
    return [pathlib.Path(p) for p in discover_bundles(d)]


def cmd_index(a):
    bundles = _bundles(a.bundles)
    cat = config.read_catalog_hash(pathlib.Path(a.bundles).parent)
    p, task = _bar(len(bundles), "index")
    with p:
        build_index(bundles, a.db, workers=a.workers,
                    budget=_parse_size(a.memory_budget),
                    catalog_hash=cat, progress=lambda n: p.advance(task, n))
    return 0


def _extract_worker(args):
    """Top-level (picklable) worker run in each process.

    Returns a ``(target, status, payload)`` result for the PARENT to record;
    workers never open the ledger, so there is exactly one SQLite writer and
    no 'database is locked' under multiprocessing. Workers also never raise:
    a single bad bundle is reported as ``failed`` instead of aborting the pool.
    """
    target, db, out, types, path_glob, mesh_format, catalog_db, max_bundles = args
    try:
        type_set = set(types) if types else set(exporters.supported_types())
        counts = {}
        files = _extract.extract_bundle(target, db, out, type_set,
                                        path_glob=path_glob, mesh_format=mesh_format,
                                        catalog_db=catalog_db, max_bundles=max_bundles,
                                        counts=counts)
        return (target, "done", len(files), counts)
    except Exception as e:
        return (target, "failed", str(e), {})


def _truncate_skiplog(out_root, fresh):
    """Remove a stale _skipped.log at the start of a fresh (non-resume) run so
    entries from previous runs don't accumulate. Resumed runs keep appending."""
    if not fresh:
        return
    log = pathlib.Path(out_root) / "_skipped.log"
    try:
        if log.exists():
            log.unlink()
    except OSError:
        pass


def _record(led, acc=None):
    """Build the scheduler ``on_result`` callback. Runs in the parent process,
    the sole ledger writer. When ``acc`` (a dict) is given, merges each worker's
    per-type ``counts`` into it for the run report."""
    def cb(result):
        target, status, payload, counts = result
        led.record(target, status, payload if status == "done" else 0)
        if acc is not None:
            from . import report as _report
            _report.merge_into(acc, counts, exported=(payload if status == "done" else 0))
    return cb


def cmd_extract(a):
    from . import catalog as _catalog
    idx = Index(a.db)
    types = a.types.split(",") if a.types else None
    cat_db = pathlib.Path(a.db).with_name("catalog.sqlite")
    addr = getattr(a, "address", None) or []
    labels = getattr(a, "label", None) or []
    aglob = getattr(a, "address_glob", None)
    if addr or labels or aglob:
        if not cat_db.exists():
            idx.close()
            raise SystemExit("hbrip extract --address/--address-glob/--label requires a "
                             "catalog.sqlite next to --db (run 'hbrip catalog' first)")
        targets = _catalog.bundles_for_addresses(str(cat_db), a.bundles,
                                                 keys=(addr + labels) or None, glob=aglob)
    elif a.bundle:
        targets = [str(p) for p in _bundles(a.bundles) if p.name == a.bundle or p.match(a.bundle)]
    elif types or a.path:
        targets = idx.bundles_for(types=types, path_glob=a.path)
    else:
        targets = [str(p) for p in _bundles(a.bundles)]
    idx.close()
    led = Ledger(a.ledger)
    try:
        from .scheduler import plan_max_bundles, resolve_budget
        budget = _parse_size(a.memory_budget)
        catalog_db = str(cat_db) if cat_db.exists() else None
        maxb = plan_max_bundles(resolve_budget(budget))
        todo = [t for t in targets if a.force or not led.is_done(t)]
        _truncate_skiplog(a.out, len(todo) == len(targets))
        args = [(t, a.db, a.out, types, a.path, a.mesh_format, catalog_db, maxb) for t in todo]
        p, task = _bar(len(todo), "extract")
        with p:
            scheduler.run(args, _extract_worker, workers=a.workers,
                          budget=budget,
                          progress=lambda n: p.advance(task, n),
                          on_result=_record(led))
    finally:
        led.close()
    return 0


def cmd_catalog(a):
    from . import catalog as _catalog
    if a.aa:
        aa = pathlib.Path(a.aa)
    elif a.game:
        aa = config.GamePaths.detect(a.game).catalog_dir
    else:
        raise SystemExit("hbrip catalog: pass --aa <aa-dir> or --game <install-dir>")
    cat_bin = aa / "catalog.bin"
    if not cat_bin.exists():
        raise SystemExit(f"hbrip catalog: {cat_bin} not found")
    cat = _catalog.Catalog.read_binary(str(cat_bin))
    out = pathlib.Path(a.out)
    db = out / ".hbrip" / "catalog.sqlite"
    db.parent.mkdir(parents=True, exist_ok=True)
    _catalog.build_catalog_db(cat, str(db), catalog_hash=config.read_catalog_hash(aa))
    mdir = _catalog.write_manifest(cat, out / "catalog")
    naddr = sum(1 for k in cat.resources if isinstance(k, str))
    print(f"catalog: {naddr} addresses, {len(cat.bundle_locations())} bundles -> {mdir}")
    return 0


def _preset_aa(a):
    if a.aa:
        return pathlib.Path(a.aa)
    if a.game:
        return config.GamePaths.detect(a.game).catalog_dir
    raise SystemExit("pass --aa <aa-dir> or --game <install-dir>")


def cmd_gamedata(a):
    from . import presets
    return presets.run_preset("gamedata", str(_preset_aa(a)), a.out,
                              base_lang=a.base_lang, resolve_only=a.resolve_only,
                              workers=a.workers, budget=_parse_size(a.memory_budget),
                              unity_version=a.unity_version)


def cmd_translation(a):
    from . import presets
    roots = [r.strip() for r in a.roots.split(",")] if a.roots else None
    return presets.run_preset("translation", str(_preset_aa(a)), a.out,
                              base_lang=a.base_lang, roots=roots,
                              resolve_only=a.resolve_only, workers=a.workers,
                              budget=_parse_size(a.memory_budget),
                              unity_version=a.unity_version)


def cmd_make_langpack(a):
    from .langpack import build
    build.build_langpack(a.global_dir, a.source_dir, a.target, a.out,
                         ref_lang=a.ref_lang, fallback=a.fallback, base_lang=a.base_lang,
                         do_images=not a.text_only, do_fonts=not a.text_only)
    return 0


def cmd_media(a):
    from . import media
    fmt = getattr(a, "audio_format", "opus")
    _require_tools({"audio", "video"}, vgmstream=a.vgmstream, ffmpeg=a.ffmpeg,
                   encode=(fmt != "wav"))
    sound_dir = pathlib.Path(a.sound)
    total = sum(1 for x in sound_dir.rglob("*") if x.is_file()) if sound_dir.exists() else 0
    p, task = _bar(total, "media")
    with p:
        n = media.extract_media(a.sound, a.out, a.ledger,
                                keycode=int(a.keycode) if a.keycode else None,
                                vgmstream=a.vgmstream, ffmpeg=a.ffmpeg,
                                audio_format=fmt, workers=a.workers,
                                budget=_parse_size(a.memory_budget),
                                progress=lambda c: p.advance(task, c))
    print(f"decoded {n} AWB bank(s)")
    return 0


cmd_audio = cmd_media  # backward-compatible subcommand alias


def _parse_size(s):
    if not s:
        return None
    s = s.strip().upper()
    mult = {"G": 2**30, "M": 2**20, "K": 2**10}
    if len(s) >= 2 and s[-1] in mult:
        return int(float(s[:-1]) * mult[s[-1]])
    return int(s)


def _require_tools(categories, vgmstream=None, ffmpeg=None, encode=False):
    """Raise SystemExit if an in-scope category's external tool is missing.
    ``encode=True`` means non-WAV audio encoding is requested, which needs ffmpeg
    even when USM video isn't in scope."""
    from . import media
    missing = []
    if "audio" in categories and not media.find_vgmstream(vgmstream):
        missing.append("vgmstream-cli (audio): place in tools/vgmstream/ or on PATH")
    if (("video" in categories) or encode) and not media.find_ffmpeg(ffmpeg):
        missing.append("ffmpeg (audio encoding / USM video): install it or add it to PATH")
    if missing:
        raise SystemExit("hbrip: missing required external tool(s):\n  - " + "\n  - ".join(missing))


def run_all(game, out, workers=None, memory_budget=None, mesh_format="glb", audio_format="opus"):
    """All-in-one pipeline: index -> extract -> media with derived defaults."""
    from . import media
    gp = config.GamePaths.detect(game)
    _require_tools({"audio", "video"}, encode=(audio_format != "wav"))
    out = pathlib.Path(out)
    meta = out / ".hbrip"
    meta.mkdir(parents=True, exist_ok=True)

    # --- index ---
    index_db = meta / "index.sqlite"
    bundles = [pathlib.Path(p) for p in discover_bundles(gp.catalog_dir)]
    p, task = _bar(len(bundles), "index")
    with p:
        build_index(bundles, str(index_db), workers=workers, budget=memory_budget,
                    catalog_hash=gp.catalog_hash, progress=lambda n: p.advance(task, n))

    # --- catalog (decode catalog.bin -> sqlite + manifest; drives exact closure) ---
    from . import catalog as _catalog
    from .scheduler import plan_max_bundles, resolve_budget
    catalog_db = meta / "catalog.sqlite"
    cat_bin = gp.catalog_dir / "catalog.bin"
    catalog_db_arg = None
    catalog_summary = {}
    if cat_bin.exists():
        cat = _catalog.Catalog.read_binary(str(cat_bin))
        _catalog.build_catalog_db(cat, str(catalog_db), catalog_hash=gp.catalog_hash)
        _catalog.write_manifest(cat, out / "catalog")
        catalog_db_arg = str(catalog_db)
        naddr = sum(1 for k in cat.resources if isinstance(k, str))
        catalog_summary = {"addresses": naddr, "bundles": len(cat.bundle_locations())}
        print(f"catalog: {naddr} addresses, {catalog_summary['bundles']} bundles")
    else:
        print(f"note: {cat_bin} not found; closure falls back to CAB externals")
    maxb = plan_max_bundles(resolve_budget(memory_budget))

    # --- extract (all types) ---
    extract_ledger = meta / "extract.sqlite"
    assets_out = out / "assets"
    report_acc = {}
    led = Ledger(str(extract_ledger))
    try:
        todo = [str(b) for b in bundles if not led.is_done(str(b))]
        _truncate_skiplog(assets_out, len(todo) == len(bundles))
        args = [(t, str(index_db), str(assets_out), None, None, mesh_format,
                 catalog_db_arg, maxb) for t in todo]
        p, task = _bar(len(todo), "extract")
        with p:
            scheduler.run(args, _extract_worker, workers=workers,
                          budget=memory_budget,
                          progress=lambda n: p.advance(task, n),
                          on_result=_record(led, report_acc))
    finally:
        led.close()

    # --- media (skip gracefully if sound dir is unavailable) ---
    if not gp.sound_dir.exists():
        print(f"note: sound dir {gp.sound_dir} not found; skipping media extraction")
    else:
        media_ledger = meta / "media.sqlite"
        total = sum(1 for x in gp.sound_dir.rglob("*") if x.is_file())
        p, task = _bar(total, "media")
        with p:
            n = media.extract_media(str(gp.sound_dir), str(out / "media"),
                                    str(media_ledger), audio_format=audio_format,
                                    workers=workers, budget=memory_budget,
                                    progress=lambda c: p.advance(task, c))
        print(f"decoded {n} AWB bank(s)")

    # --- run report ---
    from . import report as _report
    rp = _report.write_report(out, report_acc, catalog_summary=catalog_summary)
    print(f"report: {rp}")
    return 0


# Flags that only the older subcommands accept. Seeing one means the invocation
# was written against that subcommand, not the plain command of the same name.
_LEGACY_FLAGS = {"--aa", "--game", "--resolve-only", "--unity-version", "--sound",
                  "--ledger", "--audio-format", "--vgmstream", "--ffmpeg", "--out",
                  "--keycode"}


def _legacy_flags(argv):
    return any(a in _LEGACY_FLAGS or a.startswith("--keycode") for a in argv)


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    subs = {"index", "extract", "audio", "media", "catalog", "gamedata", "translation", "make-langpack"}
    from . import simple
    if not argv or argv[0] in ("-h", "--help"):
        print(simple.overview())
        raise SystemExit(0)
    if argv[0] == "advanced":
        argv = argv[1:]
        if not argv:
            argv = ["--help"]
    # `translation` exists as both a plain command and the older subcommand.
    # The older one is recognized by its own flags, which the plain command
    # does not accept, so a script written against it keeps working.
    elif argv[0] in simple.COMMANDS and not (argv[0] in subs and _legacy_flags(argv)):
        return simple.run(argv)
    if argv and argv[0] not in subs and not argv[0].startswith("-"):
        ap = argparse.ArgumentParser(prog="hbrip")
        ap.add_argument("game")
        ap.add_argument("out")
        ap.add_argument("--workers", type=int)
        ap.add_argument("--memory-budget", dest="memory_budget")
        ap.add_argument("--mesh-format", choices=["glb", "obj", "both"], default="glb")
        ap.add_argument("--audio-format", dest="audio_format",
                        choices=["opus", "vorbis", "flac", "wav"], default="opus")
        a = ap.parse_args(argv)
        return run_all(a.game, a.out, workers=a.workers,
                       memory_budget=_parse_size(a.memory_budget),
                       mesh_format=a.mesh_format, audio_format=a.audio_format)

    ap = argparse.ArgumentParser(prog="hbrip")
    sub = ap.add_subparsers(dest="cmd", required=True)
    pi = sub.add_parser("index")
    pi.add_argument("--bundles", required=True)
    pi.add_argument("--db", required=True)
    pi.add_argument("--workers", type=int)
    pi.add_argument("--memory-budget", dest="memory_budget")
    pi.set_defaults(fn=cmd_index)
    pc = sub.add_parser("catalog")
    pc.add_argument("--game")
    pc.add_argument("--aa")
    pc.add_argument("--out", required=True)
    pc.set_defaults(fn=cmd_catalog)

    def _add_preset_args(pp):
        pp.add_argument("--game")
        pp.add_argument("--aa")
        pp.add_argument("--out", required=True)
        pp.add_argument("--base-lang", dest="base_lang", default="ja")
        pp.add_argument("--resolve-only", dest="resolve_only", action="store_true")
        pp.add_argument("--workers", type=int)
        pp.add_argument("--memory-budget", dest="memory_budget")
        pp.add_argument("--unity-version", dest="unity_version")

    pg = sub.add_parser("gamedata")
    _add_preset_args(pg)
    pg.set_defaults(fn=cmd_gamedata)
    pt = sub.add_parser("translation")
    _add_preset_args(pt)
    pt.add_argument("--roots")
    pt.set_defaults(fn=cmd_translation)

    pl = sub.add_parser("make-langpack")
    pl.add_argument("--target", required=True)
    pl.add_argument("--global-dir", dest="global_dir", required=True)
    pl.add_argument("--source-dir", dest="source_dir", required=True)
    pl.add_argument("--out", required=True)
    pl.add_argument("--ref-lang", dest="ref_lang", default="ko")
    pl.add_argument("--fallback")
    pl.add_argument("--base-lang", dest="base_lang", default="ja")
    pl.add_argument("--text-only", dest="text_only", action="store_true")
    pl.set_defaults(fn=cmd_make_langpack)
    pe = sub.add_parser("extract")
    for n in ("--bundles", "--db", "--out", "--ledger"):
        pe.add_argument(n, required=True)
    pe.add_argument("--types")
    pe.add_argument("--path")
    pe.add_argument("--bundle")
    pe.add_argument("--address", action="append")
    pe.add_argument("--address-glob", dest="address_glob")
    pe.add_argument("--label", action="append")
    pe.add_argument("--workers", type=int)
    pe.add_argument("--memory-budget", dest="memory_budget")
    pe.add_argument("--force", action="store_true")
    pe.add_argument("--mesh-format", choices=["glb", "obj", "both"], default="glb")
    pe.set_defaults(fn=cmd_extract)

    def _add_media_args(pp):
        for n in ("--sound", "--out", "--ledger"):
            pp.add_argument(n, required=True)
        pp.add_argument("--keycode")
        pp.add_argument("--vgmstream")
        pp.add_argument("--ffmpeg")
        pp.add_argument("--audio-format", dest="audio_format",
                        choices=["opus", "vorbis", "flac", "wav"], default="opus")
        pp.add_argument("--workers", type=int)
        pp.add_argument("--memory-budget", dest="memory_budget")
        pp.set_defaults(fn=cmd_media)

    _add_media_args(sub.add_parser("media"))
    _add_media_args(sub.add_parser("audio"))   # backward-compatible alias
    a = ap.parse_args(argv)
    return a.fn(a)


def _build_extract_parser_for_test():
    ap = argparse.ArgumentParser(prog="hbrip-extract")
    for n in ("--bundles", "--db", "--out", "--ledger"):
        ap.add_argument(n, required=True)
    ap.add_argument("--types")
    ap.add_argument("--path")
    ap.add_argument("--bundle")
    ap.add_argument("--address", action="append")
    ap.add_argument("--address-glob", dest="address_glob")
    ap.add_argument("--label", action="append")
    ap.add_argument("--workers", type=int)
    ap.add_argument("--memory-budget", dest="memory_budget")
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--mesh-format", choices=["glb", "obj", "both"], default="glb")
    return ap


if __name__ == "__main__":
    sys.exit(main())
