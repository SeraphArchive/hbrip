"""Fill a target language's text column via a global MD5(ja)->target map built
from per-file alignment.

Each base lua file present in both builds contributes (ja[i], target[j]) pairs to
one global map; overlay labels (global MD5s) are then filled from it. This unifies
two recoveries:
  * fuzzy alignment — drift files (ja/target string counts differ) are aligned with
    difflib, anchored on the identical non-translatable tokens both files share
    (asset paths, "VC_*" voice keys, ...); only structurally-aligned spans pair, so
    diverged regions are skipped, never mis-paired.
  * cross-file — a label whose ja source lives in a *different* file resolves from
    that file's pairing via the shared global map.
"""
from __future__ import annotations
import difflib
import hashlib
import pathlib

from . import mapper
from .strings import extract


def md5u(s: str) -> str:
    return hashlib.md5(s.encode("utf-8")).hexdigest().upper()


def _read(path) -> str | None:
    p = pathlib.Path(path)
    return p.read_text(encoding="utf-8", errors="surrogatepass") if p.exists() else None


def _align(ja: list[str], en: list[str]) -> list[tuple[int, int]]:
    """(i, j) index pairs. Equal-length files map positionally; otherwise difflib
    anchors on equal blocks and pairs equal-length 'replace' spans only."""
    if len(ja) == len(en):
        return [(i, i) for i in range(len(ja))]
    pairs: list[tuple[int, int]] = []
    for tag, i1, i2, j1, j2 in difflib.SequenceMatcher(None, ja, en, autojunk=False).get_opcodes():
        if tag == "equal" or (tag == "replace" and (i2 - i1) == (j2 - j1)):
            for k in range(i2 - i1):
                pairs.append((i1 + k, j1 + k))
    return pairs


def build_pair_map(global_root, source_root, target, *, base_lang="ja"):
    """Global MD5(ja_string) -> target_string over every base lua present in both
    builds. Returns (gmap, stats)."""
    gmap: dict[str, str] = {}
    stats = {"files_total": 0, "files_paired": 0, "drift_files": 0}
    for rel, jap in mapper.base_lua_files(global_root, base_lang).items():
        stats["files_total"] += 1
        en_txt = _read(mapper.base_lua_path(source_root, target, rel))
        if en_txt is None:
            continue
        ja = extract(_read(jap) or "")
        en = extract(en_txt)
        stats["files_paired"] += 1
        if len(ja) != len(en):
            stats["drift_files"] += 1
        for i, j in _align(ja, en):
            if j < len(en):
                gmap.setdefault(md5u(ja[i]), en[j])
    return gmap, stats


def fill_text(global_root, source_root, target, *, ref_lang="ko", base_lang="ja",
              fallback=None, fallback_texts=None):
    fallback_texts = fallback_texts or {}
    gmap, stats = build_pair_map(global_root, source_root, target, base_lang=base_lang)

    labels: set[str] = set()
    for _rel, ov_path in mapper.overlay_files(global_root, ref_lang).items():
        labels.update(lbl for lbl, _ in mapper.read_overlay(ov_path))

    out: dict[str, str] = {}
    for lbl in labels:
        if lbl in gmap:
            out[lbl] = gmap[lbl]
    rep = {"labels_total": len(labels), "filled_primary": len(out),
           "filled_fallback": 0, "map_pairs": len(gmap), **stats}

    if fallback:
        import zhconv
        tmpl = mapper.build_text_template(global_root, (fallback,))
        for lbl in labels:
            if lbl in out:
                continue
            src = fallback_texts.get(lbl) or tmpl.get(lbl, {}).get(fallback)
            if src is not None:
                out[lbl] = zhconv.convert(src, "zh-cn")
                rep["filled_fallback"] += 1

    rep["omitted"] = rep["labels_total"] - len(out)
    return out, rep
