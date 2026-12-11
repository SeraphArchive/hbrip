from __future__ import annotations
import json, pathlib
from . import register
from ..jsonutil import to_jsonable
def _write_json(obj, dst):
    dst = pathlib.Path(dst); dst.parent.mkdir(parents=True, exist_ok=True)
    dst.write_text(json.dumps(to_jsonable(obj.read_typetree()), ensure_ascii=False, indent=1), encoding="utf-8")
@register("Material")
def export_material(obj, dst): _write_json(obj, dst)
@register("AnimationClip")
def export_animclip(obj, dst): _write_json(obj, dst)
