"""Type-restricted extraction must not silently drop component MonoBehaviours.

Component MonoBehaviours are normally *folded* into their owning GameObject's
consolidated `.hierarchy.json` rather than emitted standalone. That folding
presupposes GameObject export is active. When a user restricts `--types` to a
set that excludes GameObject, the owning GO file is never produced, so a folded
component would vanish entirely. extract_bundle must fall back to exporting such
components standalone in that case.
"""
import json
import UnityPy  # noqa
from hbrip import config  # noqa
from hbrip.index import build_index
from hbrip.extract import extract_bundle


def _captured_mb_count(out):
    """Every MonoBehaviour/ScriptableObject output: standalone `.json` files
    (no GameObject hierarchies exist in a GO-excluded run) plus per-CAB
    subasset-map entries."""
    standalone = [p for p in out.rglob("*.json")
                  if p.parent.name != "subassets" and not p.name.endswith(".hierarchy.json")]
    sub = 0
    for mp in out.glob("_unnamed/subassets/*.json"):
        sub += len(json.loads(mp.read_text(encoding="utf-8")))
    return len(standalone) + sub


def test_restricted_types_excluding_gameobject_keep_component_mbs(samples, tmp_path):
    src = samples / "census"
    # This bundle holds exactly one GameObject (root) with a single component
    # MonoBehaviour folded into its hierarchy, plus one standalone MonoBehaviour
    # asset -> 2 MonoBehaviours total. Restricting to MB/SO (no GameObject) must
    # still surface BOTH; the old code dropped the folded component.
    target = str(src / "0c7032e2fa8e60b7612fb0177a8ce055.bundle")
    n_mb = sum(1 for o in UnityPy.load(target).objects if o.type.name == "MonoBehaviour")
    assert n_mb >= 2, "fixture precondition: bundle should hold a component + a standalone MB"

    db = tmp_path / "i.sqlite"
    build_index(sorted(src.glob("*.bundle")), str(db))
    out = tmp_path / "out"
    extract_bundle(target, str(db), out, {"MonoBehaviour", "ScriptableObject"})

    # Every MonoBehaviour in the bundle is captured despite GameObject being
    # excluded from the type filter (no silent loss of folded components).
    assert _captured_mb_count(out) == n_mb
