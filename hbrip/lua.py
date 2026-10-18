from __future__ import annotations
import base64
from Crypto.Cipher import AES
from Crypto.Util.Padding import unpad

KEY = bytes.fromhex("516769583261692141236e62673a496f")
IV = bytes.fromhex("777c51714a304152754d542573557072")


def is_probably_encrypted_lua(raw: bytes) -> bool:
    try:
        base64.b64decode(raw, validate=True)
        return True
    except Exception:
        return False


def looks_like_text(b: bytes) -> bool:
    """Heuristic: decrypted output is text if it decodes as UTF-8, or is
    >90% printable/whitespace ASCII. Guards against accepting garbage from a
    non-Lua .bytes that happened to base64-decode and unpad cleanly."""
    if not b:
        return False
    try:
        b.decode("utf-8")
        return True
    except UnicodeDecodeError:
        pass
    printable = sum(1 for c in b if 0x20 <= c < 0x7F or c in (0x09, 0x0A, 0x0D))
    return printable / len(b) > 0.9


def decrypt_lua(raw: bytes) -> bytes:
    ct = base64.b64decode(raw)
    return unpad(AES.new(KEY, AES.MODE_CBC, IV).decrypt(ct), 16)
