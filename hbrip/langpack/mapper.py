"""Build the base<->translated mapper from global's template-language data."""
from __future__ import annotations
import json
import pathlib


def read_overlay(path) -> list:
    data = json.loads(pathlib.Path(path).read_text(encoding="utf-8", errors="surrogatepass"))
    return [(it["label"], it.get("text", "")) for it in data.get("items", [])]


def overlay_files(root, lang) -> dict:
    base = pathlib.Path(root) / "translation" / lang / "lua"
    suffix = f"_{lang}.json"
    out = {}
    if not base.exists():
        return out
    for p in base.rglob(f"*{suffix}"):
        rel = p.relative_to(base).as_posix()
        rel = rel[: -len(suffix)]
        out[rel] = p
    return out


def base_lua_path(root, base_lang, rel) -> pathlib.Path:
    return pathlib.Path(root) / "translation" / base_lang / "lua" / f"{rel}.lua"


def base_lua_files(root, base_lang) -> dict:
    """rel -> path for every base `.lua` under translation/<base_lang>/lua/."""
    base = pathlib.Path(root) / "translation" / base_lang / "lua"
    out = {}
    if not base.exists():
        return out
    for p in base.rglob("*.lua"):
        out[p.relative_to(base).as_posix()[:-len(".lua")]] = p
    return out


def build_text_template(global_root, langs) -> dict:
    out: dict = {}
    for lang in langs:
        for _rel, path in overlay_files(global_root, lang).items():
            for label, text in read_overlay(path):
                out.setdefault(label, {}).setdefault(lang, text)
    return out


def read_image_config(path) -> list:
    data = json.loads(pathlib.Path(path).read_text(encoding="utf-8", errors="surrogatepass"))
    return list(data.get("localizeImageDataList", []))


def find_image_config(root, lang):
    for p in pathlib.Path(root).rglob("LoadLocalizeImageConfig.asset.json"):
        if f"/Localize/{lang}/" in p.as_posix():
            return p
    return None


def read_font_config(path) -> list:
    data = json.loads(pathlib.Path(path).read_text(encoding="utf-8", errors="surrogatepass"))
    return list(data.get("localizeFontDataList", []))


def find_font_config(root, lang):
    for p in pathlib.Path(root).rglob("LoadLocalizeFontConfig.asset.json"):
        if f"/Localize/{lang}/" in p.as_posix():
            return p
    return None
