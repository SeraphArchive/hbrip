"""Orchestrate mapper build + per-language fill + langpack emit."""
from __future__ import annotations
import json
import pathlib

from . import mapper, text

_TEMPLATE_LANGS = ("ko", "zhTW")


def build_langpack(global_root, source_root, target, out, *, ref_lang="ko",
                   fallback=None, base_lang="ja", do_images=False, do_fonts=False) -> dict:
    out = pathlib.Path(out)
    lp = out / "langpack" / target
    (lp / "text").mkdir(parents=True, exist_ok=True)

    text_tmpl = mapper.build_text_template(global_root, _TEMPLATE_LANGS)
    fills, rep = text.fill_text(global_root, source_root, target,
                                ref_lang=ref_lang, base_lang=base_lang, fallback=fallback)
    for label, t in fills.items():
        text_tmpl.setdefault(label, {})[target] = t

    (lp / "text" / "overlay.json").write_text(
        json.dumps(fills, ensure_ascii=False, indent=1), encoding="utf-8")

    image_rows, image_rep = [], {"total": 0, "resolved": 0, "missing": 0}
    if do_images:
        from . import assets
        cfg_path = mapper.find_image_config(global_root, ref_lang)
        entries = mapper.read_image_config(cfg_path) if cfg_path else []
        (lp / "images").mkdir(parents=True, exist_ok=True)
        out_entries = []
        for e in entries:
            image_rep["total"] += 1
            target_name = f"{e['imageName']}_{target}"
            src = assets.resolve_source_asset(source_root, target, e.get("path", ""), e["imageName"])
            rel_out = f"images/{target_name}.png"
            if src is not None:
                assets.copy_asset(src, lp / "images" / f"{target_name}.png")
                image_rep["resolved"] += 1
                out_entries.append({"imageName": e["imageName"], "path": rel_out,
                                    "localizeImageName": target_name, "type": e.get("type", 0)})
                image_rows.append({"imageName": e["imageName"], "type": e.get("type", 0),
                                   target: rel_out})
            else:
                image_rep["missing"] += 1
                image_rows.append({"imageName": e["imageName"], "type": e.get("type", 0),
                                   target: None})
        (lp / "images" / "LoadLocalizeImageConfig.json").write_text(
            json.dumps({"localizeImageDataList": out_entries}, ensure_ascii=False, indent=1),
            encoding="utf-8")

    font_rows, font_rep = [], {"total": 0, "resolved": 0, "missing": 0}
    if do_fonts:
        from . import assets
        cfg_path = mapper.find_font_config(global_root, ref_lang)
        entries = mapper.read_font_config(cfg_path) if cfg_path else []
        (lp / "fonts").mkdir(parents=True, exist_ok=True)
        out_entries = []
        for e in entries:
            font_rep["total"] += 1
            src = assets.resolve_source_font(source_root, target, e.get("path", ""), e["name"])
            if src is not None:
                dst_name = src.name
                assets.copy_asset(src, lp / "fonts" / dst_name)
                rel_out = f"fonts/{dst_name}"
                font_rep["resolved"] += 1
                out_entries.append({"name": e["name"], "path": rel_out, "type": e.get("type", 0)})
                font_rows.append({"name": e["name"], "type": e.get("type", 0), target: rel_out})
            else:
                font_rep["missing"] += 1
                font_rows.append({"name": e["name"], "type": e.get("type", 0), target: None})
        (lp / "fonts" / "LoadLocalizeFontConfig.json").write_text(
            json.dumps({"localizeFontDataList": out_entries}, ensure_ascii=False, indent=1),
            encoding="utf-8")

    mapper_obj = {"text": text_tmpl, "images": image_rows, "fonts": font_rows}
    (out / "mapper.json").write_text(
        json.dumps(mapper_obj, ensure_ascii=False, indent=1), encoding="utf-8")
    report = {"target": target, "text": rep, "images": image_rep, "fonts": font_rep}
    (lp / "_langpack_report.json").write_text(
        json.dumps(report, ensure_ascii=False, indent=1), encoding="utf-8")
    return rep
