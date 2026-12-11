"""End-to-end: extracting a real prefab bundle yields ONE consolidated hierarchy
file per root -- child GameObjects and their component MonoBehaviours folded in --
instead of one file per node (the old behavior produced ~one file per GameObject
and per MonoBehaviour, flooding _unnamed with millions of files)."""
import json
import UnityPy
from hbrip_worker import config  # noqa
from hbrip_worker.exporters import supported_types
from tests.conftest import export_bundle_via_worker


def _nodes(n):
    return 1 + sum(_nodes(c) for c in (n.get("children") or []))


def _has_inlined_component(n):
    if any(c.get("type") == "MonoBehaviour" and "data" in c for c in (n.get("components") or [])):
        return True
    return any(_has_inlined_component(c) for c in (n.get("children") or []))


def test_prefab_hierarchy_is_consolidated(samples, tmp_path):
    src = samples / "bsmp"
    target = str(src / "396b5c6edda62719cdcef85c1ee50e4b.bundle")
    n_go = sum(1 for o in UnityPy.load(target).objects if o.type.name == "GameObject")
    assert n_go > 100, "fixture should be a large hierarchy"

    out = tmp_path / "out"
    export_bundle_via_worker(target, out, types=set(supported_types()))

    hier = list(out.rglob("*.hierarchy.json"))
    assert hier, "expected at least one consolidated hierarchy file"
    # one file per root, not per node: far fewer files than GameObjects.
    assert len(hier) < n_go / 10, f"{len(hier)} hierarchy files for {n_go} GameObjects -- not consolidated"

    big = max(hier, key=lambda p: p.stat().st_size)
    d = json.loads(big.read_text(encoding="utf-8"))
    assert _nodes(d) > 100, "the tree should fold many descendants into one file"
    assert isinstance(d.get("children"), list) and d["children"], "root must nest its children"
    assert _has_inlined_component(d), "component MonoBehaviour typetrees must be inlined (lossless)"
