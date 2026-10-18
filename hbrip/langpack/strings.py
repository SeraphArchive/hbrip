"""Pure tokenizer: translatable Lua string literals in document order.

One scanner applied identically to base and target Lua so the i-th extracted
string refers to the same logical string in both (positional pairing).

Choice lists from ``Adv.question(prompt, [[a|b|c]], ...)`` are split on ``|`` and
each choice is hashed separately by the game, so a ``|``-containing string emits
the whole token followed by each non-empty part. Both base and target files share
the same ``|`` structure, so this keeps positional alignment while recovering the
per-choice labels."""
from __future__ import annotations

_ESCAPES = {"n": "\n", "t": "\t", "r": "\r", '"': '"', "'": "'", "\\": "\\"}


def _emit(out: list[str], s: str) -> None:
    out.append(s)
    if "|" in s:
        out.extend(p for p in s.split("|") if p)


def extract(lua_text: str) -> list[str]:
    out: list[str] = []
    i, n = 0, len(lua_text)
    while i < n:
        c = lua_text[i]
        if c == "[" and i + 1 < n and lua_text[i + 1] == "[":
            end = lua_text.find("]]", i + 2)
            if end == -1:
                break
            _emit(out, lua_text[i + 2:end])
            i = end + 2
            continue
        if c == '"' or c == "'":
            quote = c
            i += 1
            buf = []
            while i < n:
                ch = lua_text[i]
                if ch == "\\" and i + 1 < n:
                    buf.append(_ESCAPES.get(lua_text[i + 1], lua_text[i + 1]))
                    i += 2
                    continue
                if ch == quote:
                    i += 1
                    break
                if ch == "\n":  # unterminated quoted string; bail this token
                    break
                buf.append(ch)
                i += 1
            _emit(out, "".join(buf))
            continue
        i += 1
    return out
