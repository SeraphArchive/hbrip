from __future__ import annotations
import json, pathlib
from . import register
from ..jsonutil import to_jsonable


# UnityPy surfaces ScriptableObjects under ClassID 114 ("MonoBehaviour"); the "ScriptableObject" alias is a harmless safeguard.
@register("MonoBehaviour", "ScriptableObject")
def export_mono(obj, dst):
    dst = pathlib.Path(dst); dst.parent.mkdir(parents=True, exist_ok=True)
    tt = obj.read_typetree()
    dst.write_text(json.dumps(to_jsonable(tt), ensure_ascii=False, indent=1), encoding="utf-8")
