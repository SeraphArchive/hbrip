"""The plain hbrip commands: folder in, files out.

Each command resolves an install folder and an output folder, then calls the
existing pipeline entry points. Nothing here extracts, indexes, or decodes.
"""
from __future__ import annotations
import argparse
import pathlib

_MAX_PARENTS = 5


_NO_GAME = (
    "hbrip: could not find a Heaven Burns Red install. Looked for "
    "HeavenBurnsRed_Data and StreamingAssets\\aa in the folder given "
    "and its parent folders."
)


class GameFolderError(SystemExit):
    def __init__(self):
        super().__init__(_NO_GAME)
        self.code = 2


def _missing_game():
    """Exit 2 with the reason on stderr.

    ``SystemExit(message)`` prints but exits 1, and exiting 2 with the message
    only on the exception prints nothing, because these commands bypass
    argparse. Both are needed: code 2, and a sentence the person can read."""
    import sys
    print(_NO_GAME, file=sys.stderr)
    raise GameFolderError()


def find_game(start) -> pathlib.Path:
    """Return the install root containing ``HeavenBurnsRed_Data``.

    ``start`` is the directory to begin at, or None to begin at the current
    directory. Walks up at most five parents."""
    cur = pathlib.Path.cwd() if start is None else pathlib.Path(start)
    for _ in range(_MAX_PARENTS + 1):
        data = cur / "HeavenBurnsRed_Data"
        if data.is_dir() and (data / "StreamingAssets" / "aa").is_dir():
            return cur
        if cur.parent == cur:
            break
        cur = cur.parent
    _missing_game()


COMMANDS = {
    "unpack":      {"summary": "everything: assets, audio, and movies", "kind": "all"},
    "scripts":     {"summary": "Lua scripts and master data", "kind": "preset", "preset": "gamedata"},
    "translation": {"summary": "localization files, grouped by language", "kind": "preset", "preset": "translation"},
    "images":      {"summary": "textures and sprites as PNG (scans every bundle once first)", "kind": "assets", "types": ["Texture2D", "Sprite"]},
    "models":      {"summary": "meshes (scans every bundle once first)", "kind": "assets", "types": ["Mesh"]},
    "text":        {"summary": "every text asset, not just scripts (scans every bundle once first)", "kind": "assets", "types": ["TextAsset"]},
    "fonts":       {"summary": "fonts (scans every bundle once first)", "kind": "assets", "types": ["Font"]},
    "prefabs":     {"summary": "prefab hierarchies with their components (scans every bundle once first)", "kind": "assets", "types": ["GameObject"]},
    "data":        {"summary": "configs and other asset data (scans every bundle once first)", "kind": "assets", "remaining": True},
    "audio":       {"summary": "cue-named audio, no movies", "kind": "media", "video": False},
    "movies":      {"summary": "movies only, no audio", "kind": "media", "video": True},
}

_FORMATS = ["opus", "vorbis", "flac", "wav"]


def asset_types(name):
    """Resolve data as the supported types not covered by other asset commands."""
    spec = COMMANDS[name]
    if not spec.get("remaining"):
        return spec["types"]
    from . import exporters
    covered = {t for command in COMMANDS.values() if command["kind"] == "assets"
               for t in command.get("types", [])}
    return sorted(exporters.supported_types() - covered)


def _parser(name):
    spec = COMMANDS[name]
    ap = argparse.ArgumentParser(prog=f"hbrip {name}", description=spec["summary"])
    ap.add_argument("paths", nargs="+", metavar="path",
                    help="output folder, or <game folder> <output folder>")
    # Accepted but undocumented here: `hbrip advanced --help` is where the
    # tuning flags are explained.
    ap.add_argument("--workers", type=int, help=argparse.SUPPRESS)
    ap.add_argument("--memory-budget", dest="memory_budget", help=argparse.SUPPRESS)
    if spec["kind"] == "preset":
        ap.add_argument("--base-lang", dest="base_lang", default="ja", choices=["ja", "en", "zhCN"])
        ap.add_argument("--schema", dest="schema",
                        help="MasterBin schema JSON for this run; read, not copied "
                             "over the schema shipped with hbrip")
    if name == "translation":
        ap.add_argument("--roots", help="comma-separated: lua,master,ui,contents (default all)")
    if spec["kind"] in ("all", "media") and name != "movies":
        ap.add_argument("--format", dest="audio_format", default="opus", choices=_FORMATS)
    if spec["kind"] == "all":
        ap.add_argument("--mesh", dest="mesh_format", default="glb", choices=["glb", "obj", "both"])
    return ap


def _paths(parsed):
    """Split the positional paths into (game or None, out). One path means the
    game folder is detected from the current directory."""
    if len(parsed.paths) == 1:
        return None, parsed.paths[0]
    if len(parsed.paths) == 2:
        return parsed.paths[0], parsed.paths[1]
    raise SystemExit("hbrip: give an output folder, or a game folder and an output folder")


def run_assets(game_root, out, types, workers, budget):
    """Index the install (resumable), then extract only bundles holding ``types``."""
    # An empty remainder means nothing to export; the pipeline treats an empty
    # type filter as ALL types, so do not pass it through.
    if not types:
        return 0
    from . import config
    from .discovery import discover_bundles
    from .index import Index, build_index
    from .ledger import Ledger
    from .scheduler import plan_max_bundles, resolve_budget, run
    from . import cli

    gp = config.GamePaths.detect(game_root)
    out = pathlib.Path(out)
    meta = out / ".hbrip"
    meta.mkdir(parents=True, exist_ok=True)
    bundles = [pathlib.Path(p) for p in discover_bundles(gp.catalog_dir)]
    index_db = meta / "index.sqlite"
    bar, task = cli._bar(len(bundles), "index")
    with bar:
        build_index(bundles, str(index_db), workers=workers, budget=budget,
                    catalog_hash=gp.catalog_hash, progress=lambda n: bar.advance(task, n))
    idx = Index(str(index_db), read_only=True)
    try:
        targets = idx.bundles_for(types=types)
    finally:
        idx.close()
    # One ledger per type set. The ledger keys only on the bundle path, so a
    # shared one would record a bundle done after `images` and make `models`
    # skip the mesh inside it. `unpack` keeps its own (extract.sqlite).
    led = Ledger(str(meta / ("extract_" + "+".join(types) + ".sqlite")))
    try:
        todo = [t for t in targets if not led.is_done(t)]
        cli._truncate_skiplog(out / "assets", len(todo) == len(targets))
        maxb = plan_max_bundles(resolve_budget(budget))
        args = [(t, str(index_db), str(out / "assets"), types, None, "glb", None, maxb)
                for t in todo]
        bar, task = cli._bar(len(todo), "extract")
        with bar:
            run(args, cli._extract_worker, workers=workers, budget=budget,
                progress=lambda n: bar.advance(task, n), on_result=cli._record(led))
    finally:
        led.close()
    return 0


def run(argv):
    """Run one plain command. ``argv`` starts with the command name."""
    from . import cli, config
    name, rest = argv[0], argv[1:]
    parsed = _parser(name).parse_args(rest)
    game_arg, out = _paths(parsed)
    game = find_game(game_arg)
    spec = COMMANDS[name]
    budget = cli._parse_size(parsed.memory_budget)
    if spec["kind"] == "all":
        return cli.run_all(str(game), out, workers=parsed.workers, memory_budget=budget,
                           mesh_format=parsed.mesh_format, audio_format=parsed.audio_format)
    if spec["kind"] == "preset":
        from . import presets
        gp = config.GamePaths.detect(game)
        roots = [r.strip() for r in parsed.roots.split(",")] if getattr(parsed, "roots", None) else None
        return presets.run_preset(spec["preset"], str(gp.catalog_dir), out,
                                  base_lang=parsed.base_lang, roots=roots,
                                  workers=parsed.workers, budget=budget,
                                  schema=parsed.schema)
    if spec["kind"] == "media":
        from . import media
        fmt = getattr(parsed, "audio_format", "opus")
        if spec["video"]:
            cli._require_tools({"video"})
        else:
            cli._require_tools({"audio"}, encode=(fmt != "wav"))
        gp = config.GamePaths.detect(game)
        if not gp.sound_dir.exists():
            raise SystemExit(f"hbrip: no Sound folder at {gp.sound_dir}")
        (pathlib.Path(out) / ".hbrip").mkdir(parents=True, exist_ok=True)
        total = sum(1 for x in gp.sound_dir.rglob("*") if x.is_file())
        bar, task = cli._bar(total, name)
        with bar:
            media.extract_media(str(gp.sound_dir), str(pathlib.Path(out) / "media"),
                                str(pathlib.Path(out) / ".hbrip" / "media.sqlite"),
                                video=spec["video"], audio=not spec["video"], audio_format=fmt,
                                workers=parsed.workers, budget=budget,
                                progress=lambda c: bar.advance(task, c))
        return 0
    return run_assets(game, out, asset_types(name), parsed.workers, budget)


def overview() -> str:
    width = max(len(n) for n in (*COMMANDS, "advanced"))
    lines = ["usage: hbrip <command> [<game folder>] <output folder>", "",
             "commands:"]
    for name, spec in COMMANDS.items():
        lines.append(f"  {name:<{width}}  {spec['summary']}")
    lines.append(f"  {'advanced':<{width}}  the full command set (hbrip advanced --help)")
    lines.append("")
    lines.append("the game folder is optional when hbrip is run from the install folder")
    return "\n".join(lines)
