"""End-to-end: a bundle's unnamed MB/SO are consolidated into one per-CAB
_unnamed/subassets/<cab>.json map instead of one file each."""
import json
import UnityPy  # noqa
from hbrip import config  # noqa
from hbrip.index import build_index
from hbrip.extract import extract_bundle
from hbrip.exporters import supported_types


def test_unnamed_mb_consolidated_into_per_cab_map(samples, tmp_path):
    src = samples / "census"
    target = str(src / "0ffcf1501042c1ff7ff405445607f814.bundle")  # 4 unnamed MBs today
    db = tmp_path / "i.sqlite"
    build_index(sorted(src.glob("*.bundle")), db)
    out = tmp_path / "out"
    extract_bundle(target, str(db), out, set(supported_types()))

    # No standalone unnamed MB/SO files remain.
    assert not list(out.glob("_unnamed/MonoBehaviour/**/*.json"))
    assert not list(out.glob("_unnamed/ScriptableObject/**/*.json"))

    # They are entries in a per-CAB map keyed by path_id.
    maps = list(out.glob("_unnamed/subassets/*.json"))
    assert maps, "expected a per-CAB subassets map"
    entries = {}
    for mp in maps:
        entries.update(json.loads(mp.read_text(encoding="utf-8")))
    assert len(entries) >= 4
    sample = next(iter(entries.values()))
    assert {"m_Name", "class", "data"} <= set(sample) and isinstance(sample["data"], dict)
