"""Decrypt and inspect ``local_assets_list.json`` embedded in ``resources.assets``.

The game's ``LocalAssetsManager`` loads ``local_assets_list.json`` from Unity
``Resources`` (packed inside ``HeavenBurnsRed_Data/resources.assets`` as a
``TextAsset``), decrypts it with ``EncryptedJsonDataProvider.Decrypt``, and
parses ``{"files": ["<hash>.bundle", ...]}`` into a ``HashSet<string>``.

``EncryptedJsonDataProvider`` derives its 16-byte AES-128-CBC key and IV by
XORing two baked 16-byte arrays each (``DecodeKey(salt, scrambled)``), then
applies Base64 decode -> AES-128-CBC -> PKCS7 unpad over the UTF-8 ciphertext
text (stripping any leading UTF-8 BOM).

Because a future client build could rotate the baked arrays or change the JSON
layout, decryption failures are returned as structured results rather than
silently pretending the list is empty.
"""
from __future__ import annotations

import base64
import dataclasses
import hashlib
import json
import pathlib
import struct
from typing import Iterable

from Crypto.Cipher import AES

# EncryptedJsonDataProvider.DecodeKey(saltBytes, scrambledBytes) -> salt ^ scrambled
_IV_SALT = bytes.fromhex("929dd11e87f3901ad38e50575537505d")
_IV_SCRAMBLED = bytes.fromhex("deb3f027fe92de50aaa0312c3971271b")
_KEY_SALT = bytes.fromhex("496cb83de2fe82341f7b1b327af8f018")
_KEY_SCRAMBLED = bytes.fromhex("312387739095aa4c3150527133cdbb39")


def _xor_bytes(a: bytes, b: bytes) -> bytes:
    if len(a) != len(b):
        raise ValueError(f"XOR operands must have equal length ({len(a)} != {len(b)})")
    return bytes(x ^ y for x, y in zip(a, b))


DEFAULT_AES_KEY = _xor_bytes(_KEY_SALT, _KEY_SCRAMBLED)
DEFAULT_AES_IV = _xor_bytes(_IV_SALT, _IV_SCRAMBLED)


@dataclasses.dataclass(frozen=True)
class LocalAssetsListResult:
    """Result of loading and decrypting ``local_assets_list.json``."""

    available: bool
    files: frozenset[str] = frozenset()
    source_path: str | None = None
    raw_sha256: str | None = None
    plain_sha256: str | None = None
    error: str | None = None

    def contains(self, bundle_filename: str) -> bool:
        """Mirror ``LocalAssetsManager.Contains(path)`` (exact match on filename)."""
        return bundle_filename in self.files


@dataclasses.dataclass(frozen=True)
class RoutingDiscrepancy:
    """One disagreement between ``LocalAssetsManager.Contains`` and disk presence."""

    bundle_file: str
    kind: str  # "listed_local_not_on_disk" | "on_disk_not_listed"
    has_sound_file: bool = False
    sound_address: str | None = None


def encrypt_local_assets_json(
    files: Iterable[str],
    *,
    key: bytes = DEFAULT_AES_KEY,
    iv: bytes = DEFAULT_AES_IV,
    bom: bool = True,
) -> bytes:
    """Inverse of :func:`decrypt_local_assets_bytes` (for synthetic tests)."""
    payload = json.dumps({"files": list(files)}, indent=2).encode("utf-8")
    pad_len = 16 - (len(payload) % 16)
    padded = payload + bytes([pad_len]) * pad_len
    ct = AES.new(key, AES.MODE_CBC, iv).encrypt(padded)
    b64 = base64.b64encode(ct)
    return (b"\xef\xbb\xbf" if bom else b"") + b64


def decrypt_local_assets_bytes(
    raw: bytes,
    *,
    key: bytes = DEFAULT_AES_KEY,
    iv: bytes = DEFAULT_AES_IV,
) -> tuple[frozenset[str], str]:
    """Decrypt raw ``local_assets_list.json`` TextAsset bytes.

    Returns ``(files_frozenset, plain_sha256_hex)``. Raises ``ValueError`` if
    decryption, PKCS7 padding, UTF-8 decoding, or JSON schema validation fails.
    """
    if not raw:
        raise ValueError("local_assets_list payload is empty")
    try:
        text = "".join(raw.decode("utf-8-sig").split())
    except UnicodeDecodeError as exc:
        raise ValueError(f"local_assets_list is not valid UTF-8 text: {exc}") from None
    try:
        ct = base64.b64decode(text, validate=True)
    except Exception as exc:
        raise ValueError(f"local_assets_list is not valid base64: {exc}") from None
    if not ct or len(ct) % 16 != 0:
        raise ValueError(f"ciphertext length {len(ct)} is not a positive multiple of 16")
    pt = AES.new(key, AES.MODE_CBC, iv).decrypt(ct)
    pad = pt[-1]
    if not (1 <= pad <= 16) or pt[-pad:] != bytes([pad]) * pad:
        raise ValueError("AES decryption failed: invalid PKCS7 padding (key/IV mismatch?)")
    plain = pt[:-pad]
    try:
        doc = json.loads(plain.decode("utf-8"))
    except Exception as exc:
        raise ValueError(f"decrypted local_assets_list is not valid JSON: {exc}") from None
    if not isinstance(doc, dict) or not isinstance(doc.get("files"), list):
        raise ValueError("decrypted local_assets_list lacks a 'files' list")
    if not all(isinstance(entry, str) for entry in doc["files"]):
        raise ValueError("decrypted local_assets_list contains non-string file entries")
    return frozenset(doc["files"]), hashlib.sha256(plain).hexdigest()


def _extract_text_asset_pure_python(
    path: pathlib.Path, target_names: tuple[str, ...] = ("local_assets_list.json", "local_assets_list")
) -> tuple[bool, bytes | None]:
    """Bounded pure-Python SerializedFile v17..22 TextAsset reader (no UnityPy startup in L0).

    Returns ``(handled, payload_or_none)``. ``handled=False`` signals callers to
    fall back to UnityPy for older/unusual SerializedFile versions.
    """
    CLASS_ID_TEXT_ASSET = 49
    MAX_METADATA_BYTES = 64 * 1024 * 1024
    MAX_TEXT_ASSET_BYTES = 64 * 1024 * 1024
    total_size = path.stat().st_size
    if total_size < 20:
        return False, None
    with open(path, "rb") as fh:
        hdr = fh.read(min(total_size, 48))
        if len(hdr) < 20 or hdr.startswith(b"UnityFS\0"):
            return False, None
        meta_size, file_size, version, data_offset = struct.unpack_from(">IIII", hdr, 0)
        if not (17 <= version <= 22):
            return False, None
        big_endian = hdr[16] != 0
        pos = 20
        if version >= 22:
            if len(hdr) < 48:
                return False, None
            meta_size, file_size, data_offset, _unk = struct.unpack_from(">Iqqq", hdr, 20)
            pos = 48
        if (
            file_size < 0
            or data_offset < 0
            or file_size > total_size
            or meta_size <= 0
            or meta_size > MAX_METADATA_BYTES
            or pos + meta_size > total_size
        ):
            return False, None
        fh.seek(pos)
        meta = fh.read(meta_size)
        if len(meta) != meta_size:
            return False, None

        bo = ">" if big_endian else "<"
        mp = 0

        def _u32() -> int:
            nonlocal mp
            v = struct.unpack_from(bo + "I", meta, mp)[0]
            mp += 4
            return v

        def _i32() -> int:
            nonlocal mp
            v = struct.unpack_from(bo + "i", meta, mp)[0]
            mp += 4
            return v

        def _i64() -> int:
            nonlocal mp
            v = struct.unpack_from(bo + "q", meta, mp)[0]
            mp += 8
            return v

        def _align4() -> None:
            nonlocal mp
            mp = (mp + 3) & ~3

        try:
            nul = meta.index(b"\x00", mp)
            mp = nul + 1
            _target_platform = _i32()
            enable_type_tree = meta[mp] != 0
            mp += 1
            type_count = _i32()
            if type_count < 0 or type_count > 100_000:
                return False, None
            type_class_ids: list[int] = []
            for _ in range(type_count):
                cid = _i32()
                mp += 1  # is_stripped_type
                mp += 2  # script_type_index
                if cid == 114:
                    mp += 16  # script_id
                mp += 16  # old_type_hash
                if enable_type_tree:
                    node_count = _i32()
                    str_buf_size = _i32()
                    if node_count < 0 or str_buf_size < 0:
                        return False, None
                    node_size = 32 if version >= 19 else 24
                    mp += node_count * node_size + str_buf_size
                    if version >= 21:
                        dep_count = _i32()
                        if dep_count < 0:
                            return False, None
                        mp += dep_count * 4
                type_class_ids.append(cid)

            obj_count = _i32()
            if obj_count < 0 or obj_count > 2_000_000:
                return False, None
            text_locs: list[tuple[int, int]] = []
            for _ in range(obj_count):
                _align4()
                _path_id = _i64()
                rel_start = _i64() if version >= 22 else _u32()
                byte_size = _u32()
                type_id = _i32()
                if rel_start < 0 or type_id < 0 or type_id >= len(type_class_ids):
                    return False, None
                if type_class_ids[type_id] == CLASS_ID_TEXT_ASSET:
                    text_locs.append((data_offset + rel_start, byte_size))
        except (ValueError, IndexError, struct.error):
            return False, None

        for byte_offset, byte_size in text_locs:
            if byte_size < 8 or byte_size > MAX_TEXT_ASSET_BYTES:
                continue
            if byte_offset + byte_size > total_size:
                continue
            fh.seek(byte_offset)
            peek = fh.read(min(byte_size, 264))
            if len(peek) < 4:
                continue
            name_len = struct.unpack_from(bo + "i", peek, 0)[0]
            if name_len < 0 or name_len > 256 or 4 + name_len > len(peek):
                continue
            try:
                name = peek[4:4 + name_len].decode("utf-8")
            except UnicodeDecodeError:
                continue
            if name not in target_names:
                continue
            fh.seek(byte_offset)
            full = fh.read(byte_size)
            after_name = (4 + name_len + 3) & ~3
            if after_name + 4 > len(full):
                return False, None
            script_len = struct.unpack_from(bo + "i", full, after_name)[0]
            if script_len < 0 or after_name + 4 + script_len > len(full):
                return False, None
            return True, full[after_name + 4:after_name + 4 + script_len]
    return True, None


def extract_raw_from_resources_assets(resources_assets_path: str | pathlib.Path) -> bytes | None:
    """Read the ``local_assets_list.json`` TextAsset bytes from ``resources.assets``.

    Uses a bounded pure-Python SerializedFile v17..22 reader first so L0 does not
    start UnityPy on standard HBR installations, falling back to UnityPy only for
    older/unusual SerializedFile layouts.
    """
    path = pathlib.Path(resources_assets_path)
    if not path.is_file():
        return None
    handled, payload = _extract_text_asset_pure_python(path)
    if handled:
        return payload

    from . import config  # noqa: F401  (sets fallback Unity version)
    import UnityPy

    env = UnityPy.load(str(path))
    for obj in env.objects:
        if obj.type.name != "TextAsset":
            continue
        data = obj.read()
        name = getattr(data, "m_Name", "") or ""
        if name == "local_assets_list.json" or name == "local_assets_list":
            script = getattr(data, "m_Script", None)
            if isinstance(script, bytes):
                return script
            if isinstance(script, str):
                return script.encode("utf-8", "surrogateescape")
    return None


def load_local_assets_list(
    *,
    game_root: str | pathlib.Path | None = None,
    resources_assets: str | pathlib.Path | None = None,
    raw_file: str | pathlib.Path | None = None,
    key: bytes = DEFAULT_AES_KEY,
    iv: bytes = DEFAULT_AES_IV,
) -> LocalAssetsListResult:
    """Load and decrypt ``local_assets_list.json`` from an install or explicit file.

    Never raises for missing/undecryptable inputs: returns a
    :class:`LocalAssetsListResult` with ``available=False`` and an explicit
    ``error`` so callers can fall back to file-existence approximation while
    surfacing the reason.
    """
    src: pathlib.Path | None = None
    raw: bytes | None = None
    try:
        if raw_file is not None:
            src = pathlib.Path(raw_file)
            if not src.is_file():
                return LocalAssetsListResult(
                    available=False,
                    source_path=str(src),
                    error=f"local_assets_list file not found: {src}",
                )
            raw = src.read_bytes()
        else:
            if resources_assets is not None:
                src = pathlib.Path(resources_assets)
            elif game_root is not None:
                src = pathlib.Path(game_root) / "HeavenBurnsRed_Data" / "resources.assets"
            else:
                return LocalAssetsListResult(
                    available=False,
                    error="no game_root, resources_assets, or raw_file supplied",
                )
            if not src.is_file():
                return LocalAssetsListResult(
                    available=False,
                    source_path=str(src),
                    error=f"resources.assets not found: {src}",
                )
            raw = extract_raw_from_resources_assets(src)
            if raw is None:
                return LocalAssetsListResult(
                    available=False,
                    source_path=str(src),
                    error=f"TextAsset 'local_assets_list.json' not found in {src}",
                )
        raw_sha = hashlib.sha256(raw).hexdigest()
        files, plain_sha = decrypt_local_assets_bytes(raw, key=key, iv=iv)
        return LocalAssetsListResult(
            available=True,
            files=files,
            source_path=str(src),
            raw_sha256=raw_sha,
            plain_sha256=plain_sha,
        )
    except Exception as exc:  # noqa: BLE001
        return LocalAssetsListResult(
            available=False,
            source_path=str(src) if src is not None else None,
            raw_sha256=hashlib.sha256(raw).hexdigest() if raw else None,
            error=f"{type(exc).__name__}: {exc}",
        )


def sound_file_hash_name(address: str) -> str:
    """Compute the 32-char uppercase MD5 filename used in ``StreamingAssets/Sound/``."""
    return hashlib.md5(address.encode("utf-8")).hexdigest().upper()


def diff_routing_vs_disk(
    catalog_remote_bundles: Iterable[str],
    on_disk_installed: set[str],
    local_assets: LocalAssetsListResult,
    *,
    bundle_addresses: dict[str, list[str]] | None = None,
    sound_filenames: set[str] | None = None,
) -> list[RoutingDiscrepancy]:
    """Compare ``LocalAssetsManager.Contains`` against actual ``StandaloneWindows64`` files.

    Reports every remote catalog bundle where the encrypted list disagrees with
    on-disk presence in ``StandaloneWindows64/``. When ``bundle_addresses`` and
    ``sound_filenames`` are supplied, entries missing from ``StandaloneWindows64/``
    are also checked against ``StreamingAssets/Sound/<MD5(address).upper()>``
    (which accounts for Steam-shipped raw CRI Sound/Movie files).
    """
    if not local_assets.available:
        return []
    discrepancies: list[RoutingDiscrepancy] = []
    upper_sounds = {s.upper() for s in (sound_filenames or ())}
    bundle_addresses = bundle_addresses or {}
    for bfile in sorted(set(catalog_remote_bundles)):
        listed = local_assets.contains(bfile)
        present = bfile in on_disk_installed
        if listed and not present:
            matched_addr = None
            has_sound = False
            if upper_sounds:
                for addr in bundle_addresses.get(bfile, ()):
                    if sound_file_hash_name(addr) in upper_sounds:
                        has_sound = True
                        matched_addr = addr
                        break
            discrepancies.append(
                RoutingDiscrepancy(
                    bundle_file=bfile,
                    kind="listed_local_not_on_disk",
                    has_sound_file=has_sound,
                    sound_address=matched_addr,
                )
            )
        elif present and not listed:
            discrepancies.append(
                RoutingDiscrepancy(
                    bundle_file=bfile,
                    kind="on_disk_not_listed",
                )
            )
    return discrepancies
