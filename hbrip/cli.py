from __future__ import annotations
import argparse, json, pathlib, sys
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


def _build_asset_state_and_roots(a, game_or_aa):
    from .sources import AssetState, discover_cache_roots, read_windows_playerprefs_state

    state = AssetState()
    if getattr(a, "read_playerprefs", False):
        state = read_windows_playerprefs_state()
    asset_hash = getattr(a, "asset_hash", None) or state.local_asset_hash
    asset_ver = getattr(a, "asset_version", None) or state.local_asset_version
    state = AssetState(
        local_asset_hash=asset_hash,
        local_asset_version=asset_ver,
        local_unity_version=state.local_unity_version,
        channel=getattr(a, "channel", None) or state.channel,
        build_id=state.build_id,
    )
    roots = discover_cache_roots(
        game_or_aa,
        unity_cache_dirs=getattr(a, "cache_dir", None) or (),
        remote_catalog_dirs=getattr(a, "remote_catalog_dir", None) or (),
        fetched_cache_dir=getattr(a, "fetched_cache_dir", None),
        auto_detect_windows=not getattr(a, "no_auto_cache", False),
    )
    return state, roots


def _infer_game_root(
    game_root: pathlib.Path | None,
    *,
    aa_dir: pathlib.Path | None = None,
    sound_dirs: list[tuple[str, pathlib.Path]] | tuple[tuple[str, pathlib.Path], ...] = (),
) -> pathlib.Path | None:
    """Infer the game installation root from ``--game``, ``--aa``, or ``StreamingAssets/Sound``."""
    if game_root is not None:
        return pathlib.Path(game_root)
    if aa_dir is not None:
        ap = pathlib.Path(aa_dir)
        if ap.name.lower() == "aa" and ap.parent.name.lower() == "streamingassets":
            cand = ap.parent.parent.parent
            if ap.parent.parent.name.lower() == "heavenburnsred_data" or (cand / "HeavenBurnsRed_Data").is_dir():
                return cand
    for _src, sd in sound_dirs:
        sp = pathlib.Path(sd)
        if sp.name.lower() == "sound" and sp.parent.name.lower() == "streamingassets":
            cand = sp.parent.parent.parent
            if sp.parent.parent.name.lower() == "heavenburnsred_data" or (cand / "HeavenBurnsRed_Data").is_dir():
                return cand
    return None


def cmd_index(a):
    from .index_db import AssetIndexDB, stable_installation_id
    from .index_engine import build_l0_index, ensure_l1_for_bundles, scan_l1_bundles
    from .media_index import index_sound_directories

    db_path = pathlib.Path(a.db)
    if getattr(a, "status", False):
        with AssetIndexDB(db_path, read_only=True) as db:
            st = db.index_status()
        if getattr(a, "json_out", False):
            print(json.dumps(st, ensure_ascii=False, indent=2))
        else:
            print(f"version={st['version_id']} addresses={st.get('address_count', 0)} "
                  f"objects={st['object_count']} media={st['media_file_count']} "
                  f"errors={st['error_count']} bundles={st['bundles_by_status']}")
        return 0

    if getattr(a, "gc", False):
        with AssetIndexDB(db_path) as db:
            removed = db.gc_unreachable_bundles()
            vacuumed = db.vacuum_if_safe()
            space = db.space_stats()
        if getattr(a, "json_out", False):
            print(json.dumps(
                {"gc_removed_bundles": removed, "vacuumed": vacuumed, "space": space},
                ensure_ascii=False,
                indent=2,
            ))
        else:
            print(f"gc: removed {removed} unreachable bundle(s); vacuumed={vacuumed}; db={space['total_bytes']} B")
        return 0

    mode = getattr(a, "mode", None) or scheduler.MODE_BALANCED
    backend = getattr(a, "backend", None) or "auto"
    budget = _parse_size(getattr(a, "memory_budget", None))

    if getattr(a, "game", None) or getattr(a, "aa", None) or getattr(a, "catalog", None):
        game_root = pathlib.Path(a.game) if getattr(a, "game", None) else None
        aa_dir = pathlib.Path(a.aa) if getattr(a, "aa", None) else (
            config.GamePaths.detect(game_root).catalog_dir if game_root else None
        )
        game_root = _infer_game_root(game_root, aa_dir=aa_dir)
        state, roots = _build_asset_state_and_roots(a, game_root or aa_dir)
        out_summary = {}
        with AssetIndexDB(db_path) as db:
            l0_summary, _cat, sel, res = build_l0_index(
                db,
                game_root=game_root,
                aa_dir=aa_dir,
                explicit_catalog=getattr(a, "catalog", None),
                asset_state=state,
                cache_roots=roots,
                auto_detect_windows=not getattr(a, "no_auto_cache", False),
                load_local_list=not getattr(a, "no_local_list", False),
            )
            out_summary["l0"] = l0_summary
            out_summary["routing_mode"] = res.routing_mode
            out_summary["discrepancies"] = len(res.discrepancies)
            vid = l0_summary["version_id"]

            if getattr(a, "media", False):
                sdirs = []
                if game_root is not None:
                    sd = config.GamePaths.detect(game_root).sound_dir
                    if sd.is_dir():
                        sdirs.append(("install", sd))
                for psd in roots.persistent_sound_dirs:
                    sdirs.append(("persistent", psd))
                eff_root = _infer_game_root(game_root, aa_dir=aa_dir, sound_dirs=sdirs)
                inst_id = stable_installation_id(eff_root or aa_dir or sel.catalog_path.parent)
                out_summary["media"] = index_sound_directories(
                    db,
                    sdirs,
                    installation_id=inst_id,
                    version_id=vid,
                )

            on_demand = getattr(a, "on_demand", None) or []
            if on_demand:
                prog = ensure_l1_for_bundles(db, on_demand, version_id=vid, backend=backend)
                out_summary["l1"] = prog.as_dict()
            elif not getattr(a, "l0_only", False):
                prog = scan_l1_bundles(
                    db,
                    version_id=vid,
                    backend=backend,
                    mode=mode,
                    workers=a.workers,
                    budget=budget,
                    limit=getattr(a, "limit", None),
                )
                out_summary["l1"] = prog.as_dict()

        if getattr(a, "json_out", False):
            print(json.dumps(out_summary, ensure_ascii=False, indent=2))
        else:
            l0 = out_summary["l0"]
            stale_tag = " [possibly_stale]" if l0["possibly_stale"] else ""
            print(
                f"L0 v{l0['version_id']} ({l0['catalog_source']}{stale_tag}): "
                f"{l0['total_bundles']} bundles (reused={l0['reused_indexed_bundles']}, "
                f"new={l0['new_bundles']}), routing={out_summary['routing_mode']}"
            )
            if "l1" in out_summary:
                l1 = out_summary["l1"]
                print(
                    f"L1: scanned={l1['scanned']} failed={l1['failed']} "
                    f"pending={l1['pending']} elapsed={l1['elapsed_sec']}s"
                )
            if "media" in out_summary:
                m = out_summary["media"]
                print(f"media: total={m['total']} scanned={m['scanned']} reused={m['reused']} paired={m['paired']}")
        return 0

    if not a.bundles:
        raise SystemExit("hbrip index: pass --bundles <dir>, --game <dir>, --aa <dir>, --status, or --gc")
    bundles = _bundles(a.bundles)
    cat = config.read_catalog_hash(pathlib.Path(a.bundles).parent)
    p, task = _bar(len(bundles), "index")
    with p:
        build_index(bundles, a.db, workers=a.workers,
                    budget=budget,
                    catalog_hash=cat, progress=lambda n: p.advance(task, n),
                    mode=mode, backend=backend)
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
    idx = Index(a.db, read_only=True)
    types = a.types.split(",") if a.types else None
    cat_db = pathlib.Path(a.db).with_name("catalog.sqlite")
    addr = getattr(a, "address", None) or []
    labels = getattr(a, "label", None) or []
    aglob = getattr(a, "address_glob", None)
    if addr or labels or aglob:
        # Prefer unified AssetIndexDB L0 addresses; fall back to catalog.sqlite if present
        if idx.db.latest_version_id() is not None:
            targets = idx.db.bundles_for_addresses(keys=(addr + labels) or None, glob=aglob)
        elif cat_db.exists():
            targets = _catalog.bundles_for_addresses(str(cat_db), a.bundles,
                                                     keys=(addr + labels) or None, glob=aglob)
        else:
            idx.close()
            raise SystemExit("hbrip extract --address/--address-glob/--label requires L0 catalog "
                             "data in --db (run 'hbrip catalog' or 'hbrip index --game' first)")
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
    from .index_db import AssetIndexDB, stable_installation_id
    from .sources import (
        read_steam_build_id,
        resolve_bundle_sources,
        select_effective_catalog,
        write_bundle_sources_report,
    )

    game_root = pathlib.Path(a.game) if a.game else None
    if a.aa:
        aa = pathlib.Path(a.aa)
        game_root = _infer_game_root(game_root, aa_dir=aa)
    elif game_root is not None:
        aa = config.GamePaths.detect(game_root).catalog_dir
    elif getattr(a, "catalog", None):
        aa = None
    else:
        raise SystemExit("hbrip catalog: pass --aa <aa-dir>, --game <install-dir>, or --catalog <file>")

    state, roots = _build_asset_state_and_roots(a, game_root or aa)
    bid = read_steam_build_id(game_root) if game_root is not None else None
    try:
        selection = select_effective_catalog(
            aa,
            explicit_catalog=getattr(a, "catalog", None),
            asset_state=state,
            cache_roots=roots,
            build_id=bid,
        )
    except FileNotFoundError as exc:
        raise SystemExit(f"hbrip catalog: {exc}")

    raw_bytes = selection.catalog_path.read_bytes()
    cat = _catalog.Catalog.read_bytes(raw_bytes)
    out = pathlib.Path(a.out)
    # An opt-in projection can be refused for reasons known as soon as parsing
    # finishes: a repeated decoded key or an unmeasured catalog. Decide that
    # before creating the database directory, writing the default manifest or
    # printing success, so a refused opt-in run leaves no partial output tree.
    # The writer runs the same predicates again; this is only an earlier gate.
    if getattr(a, "resource_locations", False) or getattr(a, "bundle_dependencies", False):
        from . import catalog_locations as _locations
        reason = _locations.preflight_refusal(cat)
        if reason is not None:
            raise SystemExit(f"hbrip catalog: {reason}")

    bundles_dir = (aa / "StandaloneWindows64") if aa is not None else None
    sound_dir = (config.GamePaths.detect(game_root).sound_dir if game_root is not None else None)
    resolution = resolve_bundle_sources(
        cat,
        bundles_dir=bundles_dir,
        cache_roots=roots,
        game_root=game_root,
        sound_dir=sound_dir,
        channel=selection.channel,
        load_local_list=not getattr(a, "no_local_list", False),
    )

    idx_db = out / ".hbrip" / "asset_index.sqlite"
    idx_db.parent.mkdir(parents=True, exist_ok=True)
    inst_id = stable_installation_id(game_root or aa or selection.catalog_path.parent)
    with AssetIndexDB(idx_db) as db:
        l0_summary = db.ingest_l0(
            cat,
            selection,
            resolution,
            installation_id=inst_id,
            save_snapshot=True,
            raw_catalog_bytes=raw_bytes,
        )

    mdir = _catalog.write_manifest(cat, out / "catalog")
    naddr = sum(1 for k in cat.resources if isinstance(k, str))
    stale_note = f" [possibly_stale: {selection.stale_reason}]" if selection.possibly_stale else ""
    print(
        f"catalog ({selection.catalog_source}{stale_note}): {naddr} addresses, "
        f"{len(resolution.bundles)} bundles (v{l0_summary['version_id']}) -> {mdir}"
    )
    if getattr(a, "bundle_sources", False):
        sp = write_bundle_sources_report(selection, resolution, out / "catalog" / "bundle_sources.json")
        print(
            f"bundle sources ({resolution.routing_mode}): {resolution.counts_by_availability} "
            f"discrepancies={len(resolution.discrepancies)} -> {sp}"
        )
    if getattr(a, "resource_locations", False):
        from . import catalog_locations as _locations
        try:
            lp = _locations.write_projection(
                cat, out / "catalog" / "resource_locations.json")
        except ValueError as e:
            raise SystemExit(f"hbrip catalog: {e}")
        print(f"resource locations: {len(cat.resources)} keys -> {lp}")
    if getattr(a, "bundle_dependencies", False):
        from . import catalog_dependencies as _dependencies
        try:
            dp = _dependencies.write_dependencies(
                cat, out / "catalog" / "bundle_dependencies.json")
        except ValueError as e:
            raise SystemExit(f"hbrip catalog: {e}")
        print(f"bundle dependencies: {len(cat.resources)} keys -> {dp}")
    return 0


def cmd_browse(a):
    from .index_db import AssetIndexDB

    def _parse_int_cursor(val: str | None, label: str) -> int:
        if not val:
            return 0
        try:
            return int(val)
        except ValueError as exc:
            raise SystemExit(f"hbrip browse: invalid --cursor {val!r} for {label}") from exc

    sort_opt = getattr(a, "sort", "id_asc") or "id_asc"
    with AssetIndexDB(a.db, read_only=True) as db:
        if a.kind == "addresses":
            page = db.query_addresses(
                version_id=a.version_id,
                prefix=a.prefix,
                glob=a.glob,
                type_name=a.type_name,
                availability=a.availability,
                cursor=a.cursor,
                sort=sort_opt,
                limit=a.limit,
            )
        elif a.kind == "bundles":
            if sort_opt != "id_asc":
                raise SystemExit(
                    f"hbrip browse: --sort {sort_opt!r} is only supported for --kind addresses in Python CLI "
                    "(use native `hbrip search --kind bundles --sort ...`)"
                )
            page = db.query_bundles(
                version_id=a.version_id,
                availability=a.availability,
                status=a.status,
                name_glob=a.glob,
                after_bundle_id=_parse_int_cursor(a.cursor, "bundles"),
                limit=a.limit,
            )
        elif a.kind == "objects":
            if sort_opt != "id_asc":
                raise SystemExit(
                    f"hbrip browse: --sort {sort_opt!r} is only supported for --kind addresses in Python CLI "
                    "(use native `hbrip search --kind objects --sort ...`)"
                )
            after_fid, after_pid = 0, None
            if a.cursor:
                parts = str(a.cursor).split(":", 1)
                after_fid = _parse_int_cursor(parts[0], "objects")
                after_pid = _parse_int_cursor(parts[1], "objects") if len(parts) > 1 else None
            page = db.query_objects(
                bundle_id=a.bundle_id,
                class_name=a.type_name,
                container_glob=a.glob,
                after_file_id=after_fid,
                after_path_id=after_pid,
                limit=a.limit,
            )
        elif a.kind == "media":
            if sort_opt != "id_asc":
                raise SystemExit(
                    f"hbrip browse: --sort {sort_opt!r} is only supported for --kind addresses in Python CLI "
                    "(use native `hbrip search --kind media --sort ...`)"
                )
            page = db.query_media(
                magic=a.type_name,
                bank_glob=a.glob,
                after_id=_parse_int_cursor(a.cursor, "media"),
                limit=a.limit,
            )
        else:
            raise SystemExit(f"hbrip browse: unknown kind {a.kind!r}")

    if a.json_out:
        print(json.dumps({
            "kind": a.kind,
            "items": page.items,
            "nextCursor": page.next_cursor,
            "limit": page.limit,
        }, ensure_ascii=False, indent=2))
    else:
        for item in page.items:
            print(json.dumps(item, ensure_ascii=False))
        if page.next_cursor is not None:
            print(f"# next_cursor={page.next_cursor}")
    return 0


def cmd_diff(a):
    from .index_db import AssetIndexDB
    from .version_diff import diff_versions

    with AssetIndexDB(a.db, read_only=True) as db:
        try:
            diff = diff_versions(db, a.from_version, a.to_version, include_l1=not a.no_l1)
        except ValueError as exc:
            raise SystemExit(f"hbrip diff: {exc}")
    if a.json_out:
        print(json.dumps(diff, ensure_ascii=False, indent=2))
    else:
        s = diff["summary"]
        print(
            f"diff v{a.from_version} -> v{a.to_version}: "
            f"bundles +{s['bundles_added']} -{s['bundles_removed']} ~{s['bundles_changed']} (={s['bundles_unchanged']}); "
            f"addresses +{s['addresses_added']} -{s['addresses_removed']} ~{s['addresses_changed']}; "
            f"deps +{s['dependencies_added']} -{s['dependencies_removed']}"
        )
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
                              unity_version=a.unity_version, schema=a.schema)


def cmd_translation(a):
    from . import presets
    roots = [r.strip() for r in a.roots.split(",")] if a.roots else None
    return presets.run_preset("translation", str(_preset_aa(a)), a.out,
                              base_lang=a.base_lang, roots=roots,
                              resolve_only=a.resolve_only, workers=a.workers,
                              budget=_parse_size(a.memory_budget),
                              unity_version=a.unity_version, schema=a.schema)


def cmd_make_langpack(a):
    from .langpack import build
    build.build_langpack(a.global_dir, a.source_dir, a.target, a.out,
                         ref_lang=a.ref_lang, fallback=a.fallback, base_lang=a.base_lang,
                         do_images=not a.text_only, do_fonts=not a.text_only)
    return 0


def cmd_masterbin_schema(a):
    """Regenerate the MasterBin schema from an explicit dump.cs.

    The same algorithm as `tools/gen_schema_from_dumpcs.py`, reached through the
    frozen executable. Both the dump and the destination are explicit, so this
    command reads no game install and writes no path the caller did not name.
    """
    from . import schema as _schema
    destination = pathlib.Path(a.out)
    try:
        document = _schema.build(a.dump)
    except (OSError, UnicodeDecodeError, ValueError) as e:
        raise SystemExit(f"hbrip masterbin-schema: {e}")
    try:
        digest = _schema.write(document, destination)
    except OSError as e:
        raise SystemExit(f"hbrip masterbin-schema: cannot write {destination}: {e}")
    print(f"wrote {destination}: {len(document['classes'])} classes, "
          f"{len(document['enums'])} enums, sha256 {digest}")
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
    """All-in-one pipeline: L0 catalog -> incremental L1 index -> extract -> media."""
    from . import media, catalog as _catalog
    from .index_db import AssetIndexDB
    from .index_engine import build_l0_index, scan_l1_bundles
    from .scheduler import plan_max_bundles, resolve_budget
    from .sources import is_sound_backed_relative_path

    gp = config.GamePaths.detect(game)
    _require_tools({"audio", "video"}, encode=(audio_format != "wav"))
    out = pathlib.Path(out)
    meta = out / ".hbrip"
    meta.mkdir(parents=True, exist_ok=True)

    index_db = meta / "asset_index.sqlite"
    catalog_summary = {}
    cat_bin = gp.catalog_dir / "catalog.bin"
    if cat_bin.exists():
        with AssetIndexDB(index_db) as db:
            l0_summary, cat, _sel, res = build_l0_index(
                db,
                game_root=gp.root,
                aa_dir=gp.catalog_dir,
            )
            vid = l0_summary["version_id"]
            pending = db.pending_local_bundles(version_id=vid)
            p, task = _bar(len(pending), "index")
            prev_done = 0

            def _on_prog(p_info):
                nonlocal prev_done
                done_now = p_info.scanned + p_info.failed + p_info.skipped
                delta = done_now - prev_done
                if delta > 0:
                    p.advance(task, delta)
                    prev_done = done_now

            with p:
                scan_l1_bundles(
                    db,
                    version_id=vid,
                    workers=workers,
                    budget=memory_budget,
                    on_progress=_on_prog,
                )
        _catalog.write_manifest(cat, out / "catalog")
        naddr = sum(1 for k in cat.resources if isinstance(k, str))
        catalog_summary = {"addresses": naddr, "bundles": l0_summary["total_bundles"]}
        print(f"catalog: {naddr} addresses, {catalog_summary['bundles']} bundles")
        bundles = list(
            dict.fromkeys(
                rec.local_path
                for rec in res.bundles.values()
                if rec.local_path is not None
                and not is_sound_backed_relative_path(rec.relative_path)
                and rec.local_path.is_file()
            )
        )
    else:
        print(f"note: {cat_bin} not found; closure falls back to CAB externals")
        # --- index (standalone fallback without catalog.bin) ---
        bundles = [pathlib.Path(p) for p in discover_bundles(gp.catalog_dir, include_windows_cache=True)]
        p, task = _bar(len(bundles), "index")
        with p:
            build_index(bundles, str(index_db), workers=workers, budget=memory_budget,
                        catalog_hash=gp.catalog_hash, progress=lambda n: p.advance(task, n))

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
                 None, maxb) for t in todo]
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
_LEGACY_FLAGS = {"--aa", "--game", "--resolve-only", "--unity-version",
                  "--sound", "--ledger", "--audio-format", "--vgmstream", "--ffmpeg",
                  "--out", "--keycode"}


def _legacy_flags(argv):
    return any(a in _LEGACY_FLAGS or a.startswith("--keycode") for a in argv)


def _add_source_args(parser):
    parser.add_argument("--catalog", help="explicit catalog.bin path (overrides remote/installed selection)")
    parser.add_argument("--asset-hash", dest="asset_hash", help="effective localAssetHash (e.g. from Runtime Host)")
    parser.add_argument("--asset-version", dest="asset_version", help="effective localAssetVersion")
    parser.add_argument("--channel", default="global", help="release channel namespace (default: global)")
    parser.add_argument("--remote-catalog-dir", dest="remote_catalog_dir", action="append",
                        help="remote catalog cache dir (com.unity.addressables); repeatable")
    parser.add_argument("--cache-dir", dest="cache_dir", action="append",
                        help="Unity download cache dir (<BundleName>/<Hash>/__data); repeatable")
    parser.add_argument("--fetched-cache-dir", dest="fetched_cache_dir",
                        help="hbrip CDN-fetched bundle cache dir")
    parser.add_argument("--no-auto-cache", dest="no_auto_cache", action="store_true",
                        help="disable Windows LocalLow cache auto-detection")
    parser.add_argument("--read-playerprefs", dest="read_playerprefs", action="store_true",
                        help="explicitly read Windows Unity PlayerPrefs for localAssetHash/version")
    parser.add_argument("--no-local-list", dest="no_local_list", action="store_true",
                        help="skip decrypting resources.assets local_assets_list.json")


def run_self_check() -> int:
    """Verify MasterBin schema and native texture/localization dependencies."""
    from . import masterbin
    from PIL import Image
    from UnityPy.export import Texture2DConverter  # noqa: F401
    import texture2ddecoder
    import zhconv

    assert masterbin._schema()["classes"]
    pixels = texture2ddecoder.decode_bc1(bytes(8), 4, 4)
    assert Image.frombytes("RGBA", (4, 4), pixels).size == (4, 4)
    assert zhconv.convert("後", "zh-cn") == "后"
    print("Frozen dependencies and MasterBin schema loaded.")
    return 0


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv == ["--self-check"]:
        return run_self_check()
    subs = {"index", "extract", "audio", "media", "catalog", "gamedata", "translation",
            "make-langpack", "masterbin-schema", "browse", "diff"}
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

    pi = sub.add_parser("index", help="build/update layered L0/L1/media asset index")
    pi.add_argument("--bundles")
    pi.add_argument("--game")
    pi.add_argument("--aa")
    pi.add_argument("--db", required=True)
    pi.add_argument("--mode", choices=["background", "balanced", "performance"], default="balanced")
    pi.add_argument("--backend", choices=["auto", "rust", "unitypy"], default="auto")
    pi.add_argument("--on-demand", dest="on_demand", action="append",
                    help="prioritize L1 scan for specific catalog bundle filename(s)")
    pi.add_argument("--limit", type=int, help="limit number of L1 bundles scanned in this invocation")
    pi.add_argument("--l0-only", dest="l0_only", action="store_true", help="ingest L0 catalog/sources only")
    pi.add_argument("--media", action="store_true", help="also index Sound/ CRIWARE media files")
    pi.add_argument("--status", action="store_true", help="print index coverage/status and exit")
    pi.add_argument("--gc", action="store_true", help="prune unreachable bundles not referenced by any version")
    pi.add_argument("--workers", type=int)
    pi.add_argument("--memory-budget", dest="memory_budget")
    pi.add_argument("--json", dest="json_out", action="store_true")
    _add_source_args(pi)
    pi.set_defaults(fn=cmd_index)

    pc = sub.add_parser("catalog", help="select effective catalog, ingest L0 index, and emit manifests")
    pc.add_argument("--game")
    pc.add_argument("--aa")
    pc.add_argument("--out", required=True)
    _add_source_args(pc)
    pc.add_argument("--bundle-sources", dest="bundle_sources", action="store_true",
                    help="also write catalog/bundle_sources.json (availability and local_assets_list discrepancies)")
    pc.add_argument("--resource-locations", dest="resource_locations",
                    action="store_true",
                    help="also write catalog/resource_locations.json (versioned "
                         "key -> provider/type/owner projection)")
    pc.add_argument("--bundle-dependencies", dest="bundle_dependencies",
                    action="store_true",
                    help="also write catalog/bundle_dependencies.json (versioned "
                         "per-location declared dependency edges)")
    pc.set_defaults(fn=cmd_catalog)

    pb = sub.add_parser("browse", help="keyset-paginated L0/L1/media query over asset_index.sqlite")
    pb.add_argument("--db", required=True)
    pb.add_argument("--kind", choices=["addresses", "bundles", "objects", "media"], default="addresses")
    pb.add_argument("--version-id", dest="version_id", type=int)
    pb.add_argument("--prefix")
    pb.add_argument("--glob")
    pb.add_argument("--type", dest="type_name")
    pb.add_argument("--availability")
    pb.add_argument("--status")
    pb.add_argument("--bundle-id", dest="bundle_id", type=int)
    pb.add_argument("--sort", choices=["id_asc", "key_asc", "key_desc"], default="id_asc")
    pb.add_argument("--cursor")
    pb.add_argument("--limit", type=int, default=50)
    pb.add_argument("--json", dest="json_out", action="store_true")
    pb.set_defaults(fn=cmd_browse)

    pd = sub.add_parser("diff", help="compare two indexed catalog versions (L0 + optional L1)")
    pd.add_argument("--db", required=True)
    pd.add_argument("--from", dest="from_version", type=int, required=True)
    pd.add_argument("--to", dest="to_version", type=int, required=True)
    pd.add_argument("--no-l1", dest="no_l1", action="store_true")
    pd.add_argument("--json", dest="json_out", action="store_true")
    pd.set_defaults(fn=cmd_diff)

    def _add_preset_args(pp):
        pp.add_argument("--game")
        pp.add_argument("--aa")
        pp.add_argument("--out", required=True)
        pp.add_argument("--base-lang", dest="base_lang", default="ja")
        pp.add_argument("--resolve-only", dest="resolve_only", action="store_true")
        pp.add_argument("--workers", type=int)
        pp.add_argument("--memory-budget", dest="memory_budget")
        pp.add_argument("--unity-version", dest="unity_version")
        pp.add_argument("--schema", dest="schema",
                        help="MasterBin schema JSON for this run; the file is read, "
                             "not copied over the schema shipped with hbrip")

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
    ps = sub.add_parser("masterbin-schema",
                        help="regenerate the MasterBin schema from an explicit dump.cs")
    ps.add_argument("--dump", required=True,
                    help="Il2CppDumper dump.cs to read; never executed")
    ps.add_argument("--out", required=True,
                    help="schema JSON to write; kept unchanged if the dump is refused")
    ps.set_defaults(fn=cmd_masterbin_schema)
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
