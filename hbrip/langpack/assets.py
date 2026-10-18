"""Resolve and copy localized image/font assets from a source build."""
from __future__ import annotations
import pathlib
import shutil


def resolve_source_asset(source_root, target, rel_localized_path, base_key):
    """Find the source build's asset for a localize entry. Prefer the localized
    copy under the source's <target> Localize tree; else fall back to the source's
    base asset whose stem matches base_key (the imageName/font name)."""
    src = pathlib.Path(source_root)
    # 1) localized variant in the source build (overlay-language source)
    localized = rel_localized_path.replace(f"/Localize/{_ref_lang_of(rel_localized_path)}/",
                                           f"/Localize/{target}/")
    cand = src / "assets" / localized
    if cand.exists():
        return cand
    # 2) base asset by key (base-language source, e.g. en in Yostar)
    for p in (src / "assets").rglob(f"{base_key}.png"):
        return p
    return None


def _ref_lang_of(rel_localized_path: str) -> str:
    parts = rel_localized_path.split("/Localize/", 1)
    return parts[1].split("/", 1)[0] if len(parts) == 2 else ""


def copy_asset(src, dst) -> None:
    dst = pathlib.Path(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src, dst)


def resolve_source_font(source_root, target, rel_localized_path, base_key):
    """Resolve a font/material asset: localized variant under the source <target>
    tree first, else any base asset whose stem matches base_key (.asset/.asset.json/.mat)."""
    src = pathlib.Path(source_root)
    localized = rel_localized_path.replace(f"/Localize/{_ref_lang_of(rel_localized_path)}/",
                                           f"/Localize/{target}/")
    for ext in (".asset.json", ".asset", ".mat", ".mat.json"):
        cand = src / "assets" / (localized.rsplit(".", 1)[0] + ext)
        if cand.exists():
            return cand
    for ext in (".asset.json", ".asset", ".mat", ".mat.json"):
        for p in (src / "assets").rglob(f"{base_key}{ext}"):
            return p
    return None
