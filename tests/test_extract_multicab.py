from hbrip.index import build_index
from hbrip.extract import extract_bundle
from hbrip import exporters


def test_shared_assets_cab_monobehaviour_is_exported(samples, tmp_path):
    """Regression: a bundle with a main CAB + a `.sharedAssets` companion CAB
    must export assets from BOTH cabs.

    396b5c6e...bundle has a main CAB (1770 exportable MonoBehaviours) plus a
    `.sharedAssets` CAB containing exactly one exportable MonoBehaviour at
    path_id 8. It has a null m_GameObject (an asset, not a component) and no
    container entry, so it lands in _unnamed -- named by its m_Name
    ("PostProcessResources") rather than the path_id.

    The old code filtered on a single `cab_for_bundle` (SELECT ... LIMIT 1),
    so only ONE cab's assets survived; which one depended on non-deterministic
    SQLite row order. Asserting BOTH a shared-CAB asset and a main-CAB asset
    are present makes this fail deterministically on the buggy code.
    """
    src = samples / "bsmp"
    bundle_name = "396b5c6edda62719cdcef85c1ee50e4b.bundle"
    target = str(src / bundle_name)
    db = tmp_path / "idx.sqlite"
    out = tmp_path / "out"

    build_index(sorted(src.glob("*.bundle")), db)
    extract_bundle(target, db, out, set(exporters.supported_types()))

    # .sharedAssets-CAB asset: PostProcessResources is a ScriptableObject (null
    # m_GameObject, no container) -> now consolidated into a per-CAB subassets
    # map instead of a standalone _unnamed/MonoBehaviour file.
    import json
    maps = list(out.glob("_unnamed/subassets/*.json"))
    names = []
    for mp in maps:
        names += [e.get("m_Name") for e in json.loads(mp.read_text(encoding="utf-8")).values()]
    assert "PostProcessResources" in names, "shared-CAB SO should be an entry in a _unnamed/subassets map"
    assert not list(out.glob("_unnamed/MonoBehaviour/**/*.json")), "no standalone _unnamed MB files anymore"
    # The main CAB must also export its own content (consolidated hierarchies + assets).
    others = [p for p in out.rglob("*")
              if p.is_file() and p.name != "_skipped.log" and p.parent.name != "subassets"]
    assert others, "main-CAB assets should also export (both cabs contribute)"
