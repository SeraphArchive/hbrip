from __future__ import annotations
import re

# Adv loader -> (rename prefix, arg index of the asset id)
_LOADER = {
    "characterAsync": ("char", 0),
    "loadBGAsync": ("bg", 0),
    "loadImageAsync": ("img", 0),
    "effectAsync": ("fx", 0),
    "loadCGAsync": ("cg", 0),
    "movieAsync": ("movie", 0),
}

# local <name> = Adv.<loader>("<arg>" ...
_DECL = re.compile(r'\blocal\s+([A-Za-z_]\w*)\s*=\s*Adv\.(\w+)\s*\(\s*"([^"]*)"')


def _last(seg):
    return seg.replace("\\", "/").split("/")[-1]


def _build_map(src):
    m = {}
    used = set()
    for name, loader, arg in _DECL.findall(src):
        if loader not in _LOADER:
            continue
        prefix, _ = _LOADER[loader]
        base = _last(arg) or "x"
        cand = f"{prefix}_{base}"
        cand = re.sub(r'[^0-9A-Za-z_]', '_', cand)
        u = cand
        i = 2
        while u in used:
            u = f"{cand}_{i}"
            i += 1
        used.add(u)
        m[name] = u
    return m


# Split into code / string-literal / comment spans so identifier renames only
# ever touch code, never the contents of "..." '...' [[...]] or comments.
_TOKEN = re.compile(
    r'''(\[\[.*?\]\]|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|--\[\[.*?\]\]|--[^\n]*)''',
    re.S,
)


def deobfuscate(src: str):
    """Return (deobfuscated_text, {obfuscated_name: renamed_name}).

    Renames are best-effort and semantic: only locals assigned directly from a
    known ``Adv.<loader>("id")`` call are renamed, by tracing the asset id.
    String literals and comments are NEVER modified, so dialogue text and
    voice/asset ids embedded in strings stay byte-for-byte intact.
    """
    m = _build_map(src)
    if not m:
        return src, {}
    pat = re.compile(
        r'\b(' + '|'.join(re.escape(k) for k in sorted(m, key=len, reverse=True)) + r')\b'
    )
    out = []
    last = 0
    for tok in _TOKEN.finditer(src):
        seg = src[last:tok.start()]
        out.append(pat.sub(lambda x: m[x.group(1)], seg))  # rename in code
        out.append(tok.group(0))                           # leave strings/comments verbatim
        last = tok.end()
    out.append(pat.sub(lambda x: m[x.group(1)], src[last:]))
    return ''.join(out), m
