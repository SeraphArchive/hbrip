"""Category tables for organizing decoded media into folders.

Both functions are pure and table-driven: a curated map handles the prefixes/tags
we recognize, and anything unrecognized falls back to a deterministic bucket so a
file is never dropped or mis-filed silently. Tables are seeded from a census of the
extracted HBR Sound banks and Movie names and are trivially extensible.
"""
from __future__ import annotations

import re

# Sound bank leading-token -> friendly category. V* banks are character/system
# voice; AC and the ActivityAt* family are adventure/event audio; SYSTEM/SY/SI are
# UI/system. Anything else groups under its own raw leading token (still organized,
# e.g. weapon/enemy skill banks like "Sword"/"NeedleBird").
_BANK_CATEGORY = {
    "VC": "Voice", "VP": "Voice", "VB": "Voice", "VSB": "Voice",
    "VSM": "Voice", "VO": "Voice",
    "AC": "Event",
    "SYSTEM": "System", "SY": "System", "SI": "System",
}

# Movie trailing tokens that are *variants* of a base movie, stripped to find the
# semantic tag (so "<id>_RKayamori_top" groups with the character).
_MOVIE_VARIANT = {"top"}

# Movie language codes -> their own Localized/<lang> folder.
_MOVIE_LANGS = {"zhTW", "ko", "ja", "en", "zhCN"}

# Movie keyword tokens that name their own category rather than a character.
_MOVIE_KEYWORD = {"RegularLive", "HomeNovel", "Recollection"}

_LEADING_ALPHA = re.compile(r"^([A-Za-z]+)")
_CHAR_CODE = re.compile(r"^[A-Z][A-Za-z]+$")     # UpperCamel character code, e.g. RKayamori
_MV = re.compile(r"^MV\d+$")


def category_for_bank(name: str) -> str:
    """Folder category for a Sound bank directory name."""
    m = _LEADING_ALPHA.match(name)
    if not m:
        return "_misc"                       # hash-named orphan AWB (no alpha prefix)
    prefix = m.group(1)
    if prefix in _BANK_CATEGORY:
        return _BANK_CATEGORY[prefix]
    if name.startswith("ActivityAt"):
        return "Event"
    return prefix                            # raw-prefix fallback


def category_for_movie(name: str) -> str:
    """Folder category for a Movie file stem (without ``.mp4``)."""
    parts = name.split("_")
    if len(parts) < 2:
        return "_misc"
    tags = parts[1:]
    # peel trailing variant / numeric-variant tokens to expose the semantic tag
    while len(tags) > 1 and (tags[-1] in _MOVIE_VARIANT or tags[-1].isdigit()):
        tags.pop()
    tag = tags[-1]
    if tag in _MOVIE_KEYWORD:
        return tag
    if tag in _MOVIE_LANGS:
        return f"Localized/{tag}"
    if _MV.match(tag):
        return "MV"
    if _CHAR_CODE.match(tag):
        return f"Characters/{tag}"
    return "_misc"
