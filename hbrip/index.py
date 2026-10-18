from __future__ import annotations
import dataclasses, pathlib, sqlite3
import UnityPy
from . import config  # noqa: F401  (sets fallback version)


@dataclasses.dataclass
class Asset:
    bundle: str
    cab: str
    asset_path: str
    type: str
    path_id: int


SCHEMA = """
CREATE TABLE IF NOT EXISTS cab(cab TEXT PRIMARY KEY, bundle TEXT);
CREATE TABLE IF NOT EXISTS asset(bundle TEXT, cab TEXT, asset_path TEXT, type TEXT, path_id INTEGER);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS done_bundle(bundle TEXT PRIMARY KEY);
CREATE INDEX IF NOT EXISTS asset_type ON asset(type);
CREATE INDEX IF NOT EXISTS asset_path ON asset(asset_path);
"""


def _scan_one(path: pathlib.Path):
    """Return (cab_names, [Asset...]) for one bundle."""
    env = UnityPy.load(str(path))
    cabs, assets = set(), []
    container = {}
    for obj in env.objects:
        sf = obj.assets_file
        if sf is not None and getattr(sf, "name", None):
            cabs.add(sf.name)
        if obj.type.name == "AssetBundle":
            tt = obj.read_typetree()
            for entry in tt.get("m_Container", []):
                apath = entry[0] if isinstance(entry, (list, tuple)) else entry
                info = entry[1] if isinstance(entry, (list, tuple)) and len(entry) > 1 else {}
                pid = (info.get("asset", {}) or {}).get("m_PathID")
                if pid is not None:
                    container[pid] = apath
    for obj in env.objects:
        if obj.type.name == "AssetBundle":
            continue
        cab = obj.assets_file.name if obj.assets_file else ""
        assets.append(Asset(str(path), cab, container.get(obj.path_id, ""),
                            obj.type.name, obj.path_id))
    return cabs, assets


def _index_worker(path):
    """Picklable pool worker: parse one bundle. Returns (path, cabs, assets, error)."""
    try:
        cabs, assets = _scan_one(pathlib.Path(path))
        return (str(path), list(cabs), assets, None)
    except Exception as e:
        return (str(path), [], [], f"{type(e).__name__}: {e}")


def _write_one(con, path, cabs, assets):
    for cab in cabs:
        con.execute("INSERT OR REPLACE INTO cab VALUES(?,?)", (cab, str(path)))
    if assets:
        con.executemany("INSERT INTO asset VALUES(?,?,?,?,?)",
                        [(a.bundle, a.cab, a.asset_path, a.type, a.path_id) for a in assets])
    con.execute("INSERT OR REPLACE INTO done_bundle VALUES(?)", (str(path),))


def _gate(con, catalog_hash):
    """Apply the content-version gate. Returns the set of already-done bundle paths."""
    con.executescript(SCHEMA)
    row = con.execute("SELECT value FROM meta WHERE key='catalog_hash'").fetchone()
    stored = row[0] if row else None
    if catalog_hash is not None and stored is not None and stored != catalog_hash:
        con.execute("DELETE FROM asset")
        con.execute("DELETE FROM cab")
        con.execute("DELETE FROM done_bundle")
        stored = None
    if catalog_hash is not None and stored != catalog_hash:
        con.execute("INSERT OR REPLACE INTO meta VALUES('catalog_hash',?)", (catalog_hash,))
    con.commit()
    return {r[0] for r in con.execute("SELECT bundle FROM done_bundle")}


def build_index(bundles, db_path, workers=None, budget=None, catalog_hash=None, progress=None):
    con = sqlite3.connect(db_path)
    errors = []
    try:
        done = _gate(con, catalog_hash)
        todo = [p for p in bundles if str(p) not in done]
        if progress:
            for _ in range(len(bundles) - len(todo)):
                progress(1)  # account for skipped/resumed bundles
        from .scheduler import plan_workers, resolve_budget
        n = plan_workers(free_bytes=resolve_budget(budget), override=workers)
        if n <= 1 or len(todo) <= 1:
            for path in todo:
                _, cabs, assets, err = _index_worker(path)
                if err:
                    errors.append((path, err))
                _write_one(con, path, cabs, assets)  # marks done_bundle even on error so resume won't re-hit
                con.commit()
                if progress:
                    progress(1)
        else:
            import concurrent.futures as cf
            with cf.ProcessPoolExecutor(max_workers=n) as ex:
                for i, (path, cabs, assets, err) in enumerate(ex.map(_index_worker, todo), 1):
                    if err:
                        errors.append((path, err))
                    _write_one(con, path, cabs, assets)  # marks done_bundle even on error so resume won't re-hit
                    if i % 200 == 0:
                        con.commit()
                    if progress:
                        progress(1)
            con.commit()
        if errors:
            try:
                with open(str(db_path) + ".skipped.log", "a", encoding="utf-8") as fh:
                    for p, e in errors:
                        fh.write(f"{p}\t{e}\n")
            except OSError:
                pass
    finally:
        con.close()


class Index:
    def __init__(self, db_path):
        self.con = sqlite3.connect(db_path)

    def resolve_cab(self, cab: str):
        r = self.con.execute("SELECT bundle FROM cab WHERE cab=?", (cab,)).fetchone()
        return r[0] if r else None

    def cab_for_bundle(self, bundle: str):
        r = self.con.execute("SELECT cab FROM cab WHERE bundle=? LIMIT 1", (bundle,)).fetchone()
        return r[0] if r else None

    def cabs_for_bundle(self, bundle: str):
        return [r[0] for r in self.con.execute("SELECT cab FROM cab WHERE bundle=?", (bundle,))]

    def all_assets(self):
        return [Asset(*row) for row in self.con.execute(
            "SELECT bundle,cab,asset_path,type,path_id FROM asset")]

    def bundles_for(self, types=None, path_glob=None):
        q, args = "SELECT DISTINCT bundle FROM asset WHERE 1=1", []
        if types:
            q += " AND type IN (%s)" % ",".join("?" * len(types)); args += list(types)
        if path_glob:
            q += " AND asset_path GLOB ?"; args.append(path_glob)
        return [r[0] for r in self.con.execute(q, args)]

    def bundles_for_paths(self, rules):
        """Resolve preset path rules to (target_paths, bundle_paths) from the
        index. ``rules`` = list of (include_glob, exclude_globs), matched
        case-insensitively against asset_path. ``bundle_paths`` are the full
        on-disk paths stored in the index (dep closure is handled by the loader
        at extract time)."""
        import fnmatch
        targets, bundles = set(), set()
        for path, bundle in self.con.execute("SELECT DISTINCT asset_path, bundle FROM asset"):
            if not path:
                continue
            low = path.replace("\\", "/").lower()
            if any(fnmatch.fnmatch(low, inc.lower())
                   and not any(fnmatch.fnmatch(low, ex.lower()) for ex in exc)
                   for inc, exc in rules):
                targets.add(path)
                bundles.add(bundle)
        return targets, sorted(bundles)

    def close(self):
        self.con.close()
