from __future__ import annotations
import json
import os
import pathlib
from ..jsonutil import to_jsonable
from ..naming import _clean


def subasset_entry(obj, hier):
    """One flat-map entry for an unnamed MB/SO: its name, MonoScript class, and
    full typetree (the exact value export_mono serializes today -> lossless)."""
    tt = obj.read_typetree()
    return {
        "m_Name": tt.get("m_Name"),
        "class": hier.class_name(obj),
        "data": to_jsonable(tt),
    }


def map_path(out_root, cab):
    return pathlib.Path(out_root) / "_unnamed" / "subassets" / f"{_clean(cab)}.json"


def write_map(out_root, cab, entries, replace):
    """Atomically write {str(path_id): entry} to _unnamed/subassets/<cab>.json.

    ``replace(src, dst)`` is injected (extract passes its ``_replace_with_retry``,
    which tolerates the transient Windows AV/indexer locks). One CAB is written
    by exactly one bundle, so there is no cross-worker contention here."""
    dst = map_path(out_root, cab)
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp = dst.with_name(f"{dst.stem}.part.{os.getpid()}{dst.suffix}")
    try:
        tmp.write_text(json.dumps(entries, ensure_ascii=False, indent=1), encoding="utf-8")
        replace(str(tmp), str(dst))
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise
    return dst
