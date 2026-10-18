"""Read-only probe of the real Addressables catalog.bin to validate the parser
and characterize the data shape (bundle naming, dependency edges). Not a test;
run manually: python tools/probe_catalog.py <game-folder>
"""
import argparse
import pathlib
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
from hbrip.catalog import Catalog, _is_bundle_location, _bundle_file  # noqa: E402

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("game", type=pathlib.Path)
    args = parser.parse_args()
    AA = args.game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    t0 = time.time()
    cat = Catalog.read_binary(str(AA / "catalog.bin"))
    t1 = time.time()
    print(f"parsed in {t1 - t0:.1f}s  locator={cat.locator_id!r}  build={cat.build_result_hash!r}")
    print(f"resources (keys): {len(cat.resources)}")

    # key type histogram
    kinds = {}
    for k in cat.resources:
        kinds[type(k).__name__] = kinds.get(type(k).__name__, 0) + 1
    print("key types:", kinds)

    bl = cat.bundle_locations()
    print(f"bundle_locations: {len(bl)}")

    on_disk = {p.name for p in (AA / "StandaloneWindows64").glob("*.bundle")}
    print(f"on-disk .bundle files: {len(on_disk)}")
    matched = set(bl) & on_disk
    print(f"bundle_file basenames matching on disk: {len(matched)} "
          f"({100*len(matched)/max(1,len(on_disk)):.1f}% of on-disk)")

    # sample a bundle location: internal_id vs bundle_name vs on-disk
    for i, (f, loc) in enumerate(bl.items()):
        bn = (loc.data or {}).get("bundle_name")
        print(f"  sample bundle[{i}] file={f!r} internal_id={loc.internal_id!r} "
              f"bundle_name={bn!r} ndeps={len(loc.dependencies)} on_disk={f in on_disk}")
        if i >= 4:
            break

    deps = cat.bundle_deps()
    nonempty = sum(1 for v in deps.values() if v)
    print(f"bundle_deps: {len(deps)} entries, {nonempty} with >=1 dep")

    a2b = cat.address_to_bundles()
    print(f"address_to_bundles: {len(a2b)} string keys map to bundles")
    for i, (k, v) in enumerate(a2b.items()):
        ok = all(b in on_disk for b in v)
        print(f"  sample addr[{i}] {k!r} -> {v}  (all on disk: {ok})")
        if i >= 4:
            break

    # how many asset locations carry MULTIPLE dependency bundles (=> real closure lives on assets)
    multi = 0
    for locs in list(cat.resources.values())[:50000]:
        for loc in locs:
            nb = sum(1 for d in loc.dependencies if _is_bundle_location(d))
            if nb > 1:
                multi += 1
                break
    print(f"asset-locations (first 50k keys) with >1 dependency bundle: {multi}")

    # dump a few multi-dep asset dependency-bundle lists to confirm deps[0]=owner
    print("--- multi-dep asset samples (ordered dependency bundles) ---")
    shown = 0
    for k, locs in cat.resources.items():
        if not isinstance(k, str) or k.endswith(".bundle"):
            continue
        for loc in locs:
            db = [_bundle_file(d) for d in loc.dependencies if _is_bundle_location(d)]
            if len(db) > 1:
                print(f"  {k!r}: owner={db[0]} deps={db[1:]}")
                shown += 1
                break
        if shown >= 6:
            break


if __name__ == "__main__":
    main()
