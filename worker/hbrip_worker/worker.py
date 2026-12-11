"""Persistent UnityPy Worker for hbrip (03 §3).

Communicates over stdin/stdout using versioned NDJSON control messages while
isolating OS file descriptor 1 (duplicating fd=1 to a dedicated UTF-8 protocol
stream and redirecting fd=1 -> fd=2 + sys.stdout -> sys.stderr) BEFORE any
native/C extensions (UnityPy, Pillow, etcpak, astc_encoder, UnityPyBoost) are
imported. Large binary outputs (thumbnails, exported assets, raw streams) are
written atomically to caller-controlled temp/staging paths instead of being
Base64-encoded inline.
"""
from __future__ import annotations

import collections
import fnmatch
import hashlib
import json
import os
import pathlib
import re
import shutil
import struct
import sys
import time
import traceback
import warnings

if not getattr(sys, "frozen", False):
    _worker_root = str(pathlib.Path(__file__).resolve().parents[1])
    if _worker_root not in sys.path:
        sys.path.insert(0, _worker_root)

PROTOCOL_VERSION = "1.0"
WORKER_VERSION = "0.2.0"
L1_PARSER_REVISION = 1

_CAB_RE = re.compile(r"CAB-[0-9a-fA-F]+")

_PROTO_OUT = sys.stdout
_STDIO_ISOLATED = False


def _isolate_stdio() -> None:
    """Isolate OS fd=1 for the NDJSON protocol stream before any native imports.

    * Reconfigures stdin to UTF-8 (strict) and stderr to UTF-8 (replace).
    * Duplicates OS fd=1 to `_PROTO_OUT` (UTF-8, line-buffered, LF newlines).
    * Redirects OS fd=1 to fd=2 via `os.dup2(2, 1)` and sets `sys.stdout = sys.stderr`
      so neither Python `print()` nor C/native `stdout` writes can pollute NDJSON.
    """
    global _PROTO_OUT, _STDIO_ISOLATED
    if _STDIO_ISOLATED:
        return
    _STDIO_ISOLATED = True

    if hasattr(sys.stdin, "reconfigure"):
        try:
            sys.stdin.reconfigure(encoding="utf-8", errors="strict")
        except Exception:
            pass
    if hasattr(sys.stderr, "reconfigure"):
        try:
            sys.stderr.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass
    try:
        sys.stdout.flush()
    except Exception:
        pass
    try:
        proto_fd = os.dup(1)
        os.dup2(2, 1)
        _PROTO_OUT = os.fdopen(proto_fd, "w", encoding="utf-8", buffering=1, newline="\n")
    except OSError:
        _PROTO_OUT = sys.stdout
        if hasattr(_PROTO_OUT, "reconfigure"):
            try:
                _PROTO_OUT.reconfigure(encoding="utf-8", errors="strict")
            except Exception:
                pass
    sys.stdout = sys.stderr


if __name__ == "__main__":
    _isolate_stdio()

# Ensure repository root is importable when invoked directly as a script.
_HERE = pathlib.Path(__file__).resolve()
_REPO_ROOT = _HERE.parent.parent.parent
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))


class UnsupportedFormatError(ValueError):
    """Raised when a bundle or Unity object uses a corrupt or unsupported format."""


class FileMutatedError(RuntimeError):
    """Raised when an input file changes on disk while being loaded or scanned."""


def _log(msg: str) -> None:
    try:
        sys.stderr.write(f"[unitypy-worker] {msg}\n")
        sys.stderr.flush()
    except OSError:
        pass


def _write_msg(payload: dict) -> None:
    # Defense-in-depth: ensure_ascii=True keeps every NDJSON line pure ASCII on the wire
    # while preserving lossless Unicode round-trips via standard JSON \uXXXX escapes.
    line = json.dumps(payload, ensure_ascii=True, separators=(",", ":"))
    _PROTO_OUT.write(line + "\n")
    _PROTO_OUT.flush()


_write_response = _write_msg


def _ok(req_id, task_id, result: dict) -> dict:
    return {
        "protocol": PROTOCOL_VERSION,
        "id": req_id,
        "task_id": task_id,
        "ok": True,
        "result": result,
    }


def _err(req_id, task_id, code: str, message: str) -> dict:
    return {
        "protocol": PROTOCOL_VERSION,
        "id": req_id,
        "task_id": task_id,
        "ok": False,
        "error": {
            "code": code,
            "message": message,
        },
    }


def _strip_win_extended_prefix(s: str) -> str:
    """Strip Windows verbatim prefixes (`\\\\?\\UNC\\` -> `\\\\`, `\\\\?\\` -> ``)
    so `pathlib.Path.relative_to` comparisons never fail across canonicalized vs
    regular Windows paths on Python 3.11+."""
    if os.name == "nt":
        if s.startswith(("\\\\?\\UNC\\", "\\\\?\\unc\\", "//?/UNC/", "//?/unc/")):
            return "\\\\" + s[8:].replace("/", "\\")
        if s.startswith(("\\\\?\\", "//?/")):
            return s[4:]
    return s


def _normalize_path(path_str: str | pathlib.Path) -> pathlib.Path:
    raw = _strip_win_extended_prefix(str(path_str))
    resolved = pathlib.Path(raw).resolve()
    cleaned = _strip_win_extended_prefix(str(resolved))
    return pathlib.Path(cleaned)


def _replace_with_retry(src: pathlib.Path, dst: pathlib.Path, attempts: int = 10) -> None:
    """Atomic `os.replace` with bounded retry for transient Windows AV/indexer locks."""
    delay = 0.02
    for i in range(attempts):
        try:
            os.replace(src, dst)
            return
        except OSError as exc:
            if getattr(exc, "winerror", None) not in (5, 32) or i == attempts - 1:
                raise
            time.sleep(delay)
            delay = min(delay * 2, 0.4)


def _atomic_write_bytes(out_file: pathlib.Path, data: bytes) -> None:
    out_file.parent.mkdir(parents=True, exist_ok=True)
    tmp = out_file.with_name(f"{out_file.name}.part.{os.getpid()}.{time.monotonic_ns()}")
    try:
        tmp.write_bytes(data)
        _replace_with_retry(tmp, out_file)
    except BaseException:
        try:
            if tmp.exists():
                tmp.unlink()
        except OSError:
            pass
        raise


def _atomic_copy_file(src_file: pathlib.Path, out_file: pathlib.Path) -> None:
    out_file.parent.mkdir(parents=True, exist_ok=True)
    tmp = out_file.with_name(f"{out_file.name}.part.{os.getpid()}.{time.monotonic_ns()}")
    try:
        shutil.copyfile(src_file, tmp)
        _replace_with_retry(tmp, out_file)
    except BaseException:
        try:
            if tmp.exists():
                tmp.unlink()
        except OSError:
            pass
        raise


def _atomic_save_png(out_file: pathlib.Path, img) -> None:
    out_file.parent.mkdir(parents=True, exist_ok=True)
    tmp = out_file.with_name(f"{out_file.name}.part.{os.getpid()}.{time.monotonic_ns()}")
    try:
        img.save(str(tmp), format="PNG")
        _replace_with_retry(tmp, out_file)
    except BaseException:
        try:
            if tmp.exists():
                tmp.unlink()
        except OSError:
            pass
        raise


class PathGuard:
    """Fail-closed filesystem access guard with optional read/write root split.

    * Normalizes Windows `\\\\?\\` and `\\\\?\\UNC\\` prefixes before `relative_to`.
    * Fails closed when no allowed roots are configured.
    * When `writable_roots` is configured, `check_write` allows writes ONLY under
      `writable_roots`, while `check_read` allows reads under `allowed_roots | writable_roots`.
    * When `writable_roots` is `None` (backwards-compatible default), `check_write`
      falls back to `allowed_roots`.
    """

    def __init__(
        self,
        roots: list[str] | None = None,
        writable_roots: list[str] | None = None,
    ) -> None:
        self._roots: list[pathlib.Path] = []
        self._writable_roots: list[pathlib.Path] | None = None
        if roots is not None:
            self.set_roots(roots)
        if writable_roots is not None:
            self.set_writable_roots(writable_roots)

    @staticmethod
    def _normalize_root_list(roots: list[str]) -> list[pathlib.Path]:
        resolved: list[pathlib.Path] = []
        for r in roots:
            if not r:
                continue
            try:
                p = _normalize_path(r)
                if p not in resolved:
                    resolved.append(p)
            except OSError:
                continue
        return resolved

    def set_roots(self, roots: list[str]) -> None:
        self._roots = self._normalize_root_list(roots)

    def add_roots(self, roots: list[str]) -> None:
        for p in self._normalize_root_list(roots):
            if p not in self._roots:
                self._roots.append(p)

    def set_writable_roots(self, roots: list[str] | None) -> None:
        if roots is None:
            self._writable_roots = None
        else:
            self._writable_roots = self._normalize_root_list(roots)

    def add_writable_roots(self, roots: list[str]) -> None:
        if self._writable_roots is None:
            self._writable_roots = []
        for p in self._normalize_root_list(roots):
            if p not in self._writable_roots:
                self._writable_roots.append(p)

    def check_read(self, path_str: str) -> pathlib.Path:
        effective_roots: list[pathlib.Path] = list(self._roots)
        if self._writable_roots:
            for r in self._writable_roots:
                if r not in effective_roots:
                    effective_roots.append(r)
        if not effective_roots:
            raise PermissionError("worker allowed_roots is empty; refusing filesystem access")
        p = _normalize_path(path_str)
        for root in effective_roots:
            try:
                p.relative_to(root)
                return p
            except ValueError:
                continue
        raise PermissionError(f"path outside allowed worker roots: {p}")

    def check_write(self, path_str: str) -> pathlib.Path:
        if self._writable_roots is not None:
            if not self._writable_roots:
                raise PermissionError(
                    "worker writable_roots is empty; refusing filesystem write access"
                )
            p = _normalize_path(path_str)
            for root in self._writable_roots:
                try:
                    p.relative_to(root)
                    return p
                except ValueError:
                    continue
            raise PermissionError(f"write path outside allowed writable worker roots: {p}")
        if not self._roots:
            raise PermissionError("worker allowed_roots is empty; refusing filesystem access")
        p = _normalize_path(path_str)
        for root in self._roots:
            try:
                p.relative_to(root)
                return p
            except ValueError:
                continue
        raise PermissionError(f"path outside allowed worker roots: {p}")

    def check(self, path_str: str) -> pathlib.Path:
        return self.check_read(path_str)


def _collect_sf_names(fobj) -> set[str]:
    """Collect all `SerializedFile.name` values belonging to one loaded UnityPy file object."""
    from UnityPy.files.SerializedFile import SerializedFile as _UnitySerializedFile

    names: set[str] = set()
    stack = [fobj] if fobj is not None else []
    seen: set[int] = set()
    while stack:
        cur = stack.pop()
        if cur is None or id(cur) in seen:
            continue
        seen.add(id(cur))
        if isinstance(cur, _UnitySerializedFile):
            name = getattr(cur, "name", None)
            if name:
                names.add(str(name))
        children = getattr(cur, "files", None)
        if isinstance(children, dict):
            stack.extend(children.values())
    return names


class BoundedEnvCache:
    """LRU cache of loaded UnityPy environments bounded by both entry count and
    total bundle byte size, invalidated by file mtime/size and dependency
    fingerprint, with pre/post stat verification to detect concurrent mutations."""

    def __init__(self, max_entries: int = 8, max_bytes: int = 512 * 1024 * 1024) -> None:
        self.max_entries = max(1, int(max_entries))
        self.max_bytes = max(1, int(max_bytes))
        # key -> (env, cabs_by_path, total_bytes)
        self._cache: collections.OrderedDict[tuple, tuple[object, dict[str, set[str]], int]] = (
            collections.OrderedDict()
        )
        self._total_bytes: int = 0

    @staticmethod
    def _fingerprint(paths: list[pathlib.Path], dep_fingerprint: str) -> tuple[tuple, int]:
        import hbrip_worker.config  # noqa: F401
        import UnityPy

        unity_ver = getattr(UnityPy.config, "FALLBACK_UNITY_VERSION", "")
        items = []
        total_size = 0
        for p in paths:
            st = p.stat()
            sz = max(0, int(st.st_size))
            items.append((str(p), sz, st.st_mtime_ns))
            total_size += sz
        items.sort()
        return (dep_fingerprint, unity_ver, tuple(items)), total_size

    def _evict_to_budget(self, incoming_bytes: int = 0, reserve_slot: bool = False) -> None:
        max_len = max(0, self.max_entries - 1) if reserve_slot else self.max_entries
        while self._cache and (
            len(self._cache) > max_len
            or (self._total_bytes + incoming_bytes > self.max_bytes)
        ):
            _, (_, _, entry_bytes) = self._cache.popitem(last=False)
            self._total_bytes = max(0, self._total_bytes - entry_bytes)

    def set_limits(
        self,
        max_entries: int | None = None,
        max_bytes: int | None = None,
    ) -> None:
        if max_entries is not None:
            self.max_entries = max(1, int(max_entries))
        if max_bytes is not None:
            self.max_bytes = max(1, int(max_bytes))
        self._evict_to_budget()

    def get_or_load_with_cabs(
        self,
        paths: list[pathlib.Path],
        dep_fingerprint: str,
    ) -> tuple[object, bool, dict[str, set[str]]]:
        import hbrip_worker.config  # noqa: F401
        import UnityPy

        key_before, total_size = self._fingerprint(paths, dep_fingerprint)
        if key_before in self._cache:
            self._cache.move_to_end(key_before)
            env, cabs_by_path, _ = self._cache[key_before]
            return env, True, cabs_by_path

        env = UnityPy.Environment()
        cabs_by_path: dict[str, set[str]] = {}
        for p in paths:
            fobj = env.load_file(str(p))
            cabs_by_path[str(p)] = _collect_sf_names(fobj)

        # Re-stat all input files after loading to detect concurrent mutations.
        key_after, _ = self._fingerprint(paths, dep_fingerprint)
        if key_after != key_before:
            raise FileMutatedError("one or more input bundles changed on disk during load")

        if total_size <= self.max_bytes:
            self._evict_to_budget(incoming_bytes=total_size, reserve_slot=True)
            self._cache[key_before] = (env, cabs_by_path, total_size)
            self._cache.move_to_end(key_before)
            self._total_bytes += total_size

        return env, False, cabs_by_path

    def get_or_load(self, paths: list[pathlib.Path], dep_fingerprint: str):
        env, hit, _ = self.get_or_load_with_cabs(paths, dep_fingerprint)
        return env, hit

    def clear(self) -> None:
        self._cache.clear()
        self._total_bytes = 0


def _container_map(env) -> dict[tuple[str | None, int], str]:
    from hbrip_worker.extract import _container_map as extract_container_map

    return extract_container_map(env)


def _split_subasset(path: str) -> tuple[str, str | None]:
    """Split optional Addressables sub-asset syntax `Assets/Foo.png[SubName]`."""
    norm = path.replace("\\", "/")
    if norm.endswith("]") and "[" in norm:
        idx = norm.rfind("[")
        base = norm[:idx]
        sub = norm[idx + 1 : -1]
        if base and sub:
            return base, sub
    return norm, None


def _obj_name(obj) -> str:
    try:
        peek = getattr(obj, "peek_name", None)
        if callable(peek):
            n = peek()
            if isinstance(n, str):
                return n
    except Exception:
        pass
    try:
        d = obj.read()
        n = getattr(d, "m_Name", None)
        if isinstance(n, str):
            return n
    except Exception:
        pass
    return ""


def _find_target_objects(
    env,
    cont: dict[tuple[str | None, int], str],
    asset_key: str | None,
    object_spec: dict | None,
    internal_id: str | None = None,
):
    """Select matching objects from `env` by ObjectKey, exact internal_id/asset_key, or fallback."""
    if object_spec and object_spec.get("path_id") is not None:
        want_sf = object_spec.get("serialized_file")
        want_pid = int(object_spec["path_id"])
        out = []
        for obj in env.objects:
            sf_name = getattr(getattr(obj, "assets_file", None), "name", None)
            if obj.path_id == want_pid and (not want_sf or sf_name == want_sf):
                out.append(obj)
        return out

    def _match_path_query(query: str) -> tuple[list, list]:
        base, sub = _split_subasset(query)
        base_low = base.lower()
        sub_low = sub.lower() if sub else None
        exact = []
        suffix = []
        for obj in env.objects:
            if obj.type.name == "AssetBundle":
                continue
            sf_name = getattr(getattr(obj, "assets_file", None), "name", None)
            cp = (cont.get((sf_name, obj.path_id)) or "").replace("\\", "/").lower()
            if cp == base_low:
                exact.append(obj)
            elif cp and (cp.endswith("/" + base_low) or base_low.endswith("/" + cp)):
                suffix.append(obj)
        if sub_low:
            exact_sub = [o for o in exact if _obj_name(o).lower() == sub_low]
            if exact_sub:
                exact = exact_sub
            suffix_sub = [o for o in suffix if _obj_name(o).lower() == sub_low]
            if suffix_sub:
                suffix = suffix_sub
        return exact, suffix

    exact_i, suffix_i = _match_path_query(internal_id) if internal_id else ([], [])
    if exact_i:
        return exact_i
    exact_k, suffix_k = _match_path_query(asset_key) if asset_key else ([], [])
    if exact_k:
        return exact_k
    if suffix_i:
        return suffix_i
    if suffix_k:
        return suffix_k

    # Fallback: first non-AssetBundle meaningful object
    preferred = (
        "Texture2D",
        "Sprite",
        "TextAsset",
        "AudioClip",
        "Mesh",
        "Font",
        "GameObject",
        "MonoBehaviour",
    )
    by_type = {t: [] for t in preferred}
    others = []
    for obj in env.objects:
        t = obj.type.name
        if t == "AssetBundle":
            continue
        if t in by_type:
            by_type[t].append(obj)
        else:
            others.append(obj)
    for t in preferred:
        if by_type[t]:
            return by_type[t]
    return others


def _parse_cri_audio_preview(raw: bytes) -> dict:
    """Parse CRIWARE `@UTF` (ACB) or `AFS2` (AWB) metadata for bundle-internal audio TextAssets."""
    from hbrip_worker.utf import UTF

    info: dict = {"byte_size": len(raw)}
    if raw.startswith(b"@UTF"):
        info["kind"] = "acb"
        info["magic"] = "@UTF"
        bank_name: str | None = None
        cue_names: list[str] = []
        stream_awb_md5: str | None = None
        has_memory_awb = False
        try:
            root = UTF(raw)
            if root.row_count > 0:
                try:
                    nv = root.get_cell(0, "Name")
                    if isinstance(nv, str) and nv:
                        bank_name = nv
                except Exception:
                    pass
                try:
                    blob = root.get_cell(0, "StreamAwbHash")
                    if isinstance(blob, (bytes, bytearray)):
                        bbytes = bytes(blob)
                        if bbytes.startswith(b"@UTF"):
                            saw = UTF(bbytes)
                            if saw.row_count > 0:
                                try:
                                    sname = saw.get_cell(0, "Name")
                                    if not bank_name and isinstance(sname, str) and sname:
                                        bank_name = sname
                                except Exception:
                                    pass
                                try:
                                    shash = saw.get_cell(0, "Hash")
                                    if isinstance(shash, (bytes, bytearray)) and len(shash) == 16:
                                        stream_awb_md5 = bytes(shash).hex()
                                except Exception:
                                    pass
                        elif len(bbytes) == 16:
                            stream_awb_md5 = bbytes.hex()
                except Exception:
                    pass
                try:
                    cn_blob = root.get_cell(0, "CueNameTable")
                    if isinstance(cn_blob, (bytes, bytearray)) and bytes(cn_blob).startswith(b"@UTF"):
                        cnt = UTF(bytes(cn_blob))
                        for idx in range(cnt.row_count):
                            try:
                                cn = cnt.get_cell(idx, "CueName")
                                if isinstance(cn, str) and cn:
                                    cue_names.append(cn)
                            except Exception:
                                pass
                except Exception:
                    pass
                try:
                    awb_blob = root.get_cell(0, "AwbFile")
                    has_memory_awb = isinstance(awb_blob, (bytes, bytearray)) and len(awb_blob) > 0
                except Exception:
                    pass
        except Exception as exc:
            info["parse_error"] = str(exc)

        info["acb"] = {
            "bank_name": bank_name,
            "cue_names": cue_names,
            "stream_awb_md5": stream_awb_md5,
            "has_memory_awb": has_memory_awb,
        }
        info["bank_name"] = bank_name
        info["cue_names"] = cue_names
        info["cue_count"] = len(cue_names)
        info["stream_awb_md5"] = stream_awb_md5
        info["has_memory_awb"] = has_memory_awb
    elif raw.startswith(b"AFS2"):
        info["kind"] = "awb"
        info["magic"] = "AFS2"
        if len(raw) >= 12:
            info["stream_count"] = struct.unpack_from("<I", raw, 8)[0]
        info["awb_md5"] = hashlib.md5(raw).hexdigest()
    else:
        info["kind"] = "unknown"
        info["magic"] = raw[:4].decode("ascii", "replace")
    return info


def _decode_texture_or_sprite_image(obj, tname: str, meta: dict):
    """Decode a Texture2D or Sprite to a PIL Image with 0x0 guard and BC6H HDR fallback."""
    data = obj.read()
    tex_data = data if tname == "Texture2D" else None
    if tname == "Sprite":
        try:
            rd = getattr(data, "m_RD", None)
            tex_pptr = getattr(rd, "texture", None)
            if tex_pptr is not None and getattr(tex_pptr, "path_id", 0):
                tex_data = tex_pptr.read()
        except Exception:
            tex_data = None

    tex_fmt_int: int | None = None
    if tex_data is not None:
        tex_fmt = getattr(tex_data, "m_TextureFormat", None)
        if tex_fmt is not None:
            tex_fmt_int = int(tex_fmt.value) if hasattr(tex_fmt, "value") else int(tex_fmt)
            meta["m_TextureFormat"] = tex_fmt_int
            if hasattr(tex_fmt, "name"):
                meta["texture_format_name"] = str(tex_fmt.name)
        mip_count = getattr(tex_data, "m_MipCount", None)
        if mip_count is not None:
            meta["m_MipCount"] = int(mip_count)

        # Guard 0x0 dynamic-font atlas placeholders before invoking UnityPy image decode,
        # which otherwise tries to open an empty m_StreamData path against CWD.
        w_raw = int(getattr(tex_data, "m_Width", 0) or 0)
        h_raw = int(getattr(tex_data, "m_Height", 0) or 0)
        if w_raw == 0 or h_raw == 0:
            raise UnsupportedFormatError(
                "empty texture (0x0) -- no atlas data (e.g. a dynamic-font placeholder)"
            )

    img = None
    try:
        img = data.image
    except Exception as primary_exc:
        if tex_data is not None and tex_fmt_int == 24:  # BC6H HDR
            try:
                raw_tex = bytes(tex_data.get_image_data() or b"")
            except Exception as stream_exc:
                raise UnsupportedFormatError(
                    f"unreadable texture stream data: {stream_exc}"
                ) from stream_exc
            if not raw_tex:
                raise UnsupportedFormatError(
                    "no texture data for BC6H HDR texture"
                ) from primary_exc
            from PIL import Image
            from texture2ddecoder import decode_bc6

            w_raw = int(getattr(tex_data, "m_Width", 0) or 0)
            h_raw = int(getattr(tex_data, "m_Height", 0) or 0)
            rgba = bytes(decode_bc6(raw_tex, w_raw, h_raw))
            img = Image.frombytes("RGBA", (w_raw, h_raw), rgba).transpose(
                Image.Transpose.FLIP_TOP_BOTTOM
            )
            if tname == "Sprite":
                rect = getattr(data, "m_Rect", None)
                if rect is not None:
                    rx = max(0, int(getattr(rect, "x", 0)))
                    ry = max(0, int(getattr(rect, "y", 0)))
                    rw = int(getattr(rect, "width", 0))
                    rh = int(getattr(rect, "height", 0))
                    if rw > 0 and rh > 0:
                        top = max(0, h_raw - (ry + rh))
                        bottom = min(h_raw, h_raw - ry)
                        right = min(w_raw, rx + rw)
                        if right > rx and bottom > top:
                            img = img.crop((rx, top, right, bottom))
            meta["decoded_via"] = "bc6h_tonemap"
        else:
            raise UnsupportedFormatError(
                f"unable to decode {tname} (format={tex_fmt_int}): {primary_exc}"
            ) from primary_exc

    if img is None:
        raise UnsupportedFormatError(f"no decodable image for {tname} (format={tex_fmt_int})")
    if img.size[0] == 0 or img.size[1] == 0:
        raise UnsupportedFormatError("empty decoded image (0x0)")
    return img


def _handle_preview(params: dict, guard: PathGuard, cache: BoundedEnvCache) -> dict:
    from hbrip_worker import lua as hbr_lua
    from hbrip_worker import masterbin

    bundle_paths = [guard.check_read(p) for p in params.get("bundle_paths", [])]
    if not bundle_paths:
        raise ValueError("preview requires non-empty bundle_paths")
    out_file = guard.check_write(params["output_path"]) if params.get("output_path") else None
    max_dim = int(params.get("max_dimension") or 512)
    dep_fp = str(params.get("dep_fingerprint") or "")
    asset_key = params.get("asset_key")
    internal_id = params.get("internal_id")
    object_spec = params.get("object")
    if object_spec is None and params.get("target_path_id") is not None:
        object_spec = {
            "path_id": params["target_path_id"],
            "serialized_file": params.get("target_serialized_file"),
        }

    env, cache_hit = cache.get_or_load(bundle_paths, dep_fp)
    cont = _container_map(env)
    targets = _find_target_objects(env, cont, asset_key, object_spec, internal_id=internal_id)
    if not targets:
        raise LookupError("no matching Unity object found in bundle closure")

    # Prefer Sprite/Texture2D/TextAsset if multiple objects share a container path
    def _rank(o):
        order = {
            "Sprite": 0,
            "Texture2D": 1,
            "TextAsset": 2,
            "AudioClip": 3,
            "Mesh": 4,
            "Font": 5,
            "MonoBehaviour": 6,
        }
        return order.get(o.type.name, 50)

    obj = sorted(targets, key=_rank)[0]
    tname = obj.type.name
    sf_name = getattr(getattr(obj, "assets_file", None), "name", None)
    cpath = cont.get((sf_name, obj.path_id)) or ""
    meta = {
        "unity_type": tname,
        "serialized_file": sf_name,
        "path_id": str(obj.path_id),
        "container_path": cpath,
        "byte_offset": max(0, int(getattr(obj, "byte_start", 0) or 0)),
        "byte_size": max(0, int(getattr(obj, "byte_size", 0) or 0)),
        "worker_cache_hit": cache_hit,
    }

    if tname in ("Texture2D", "Sprite"):
        img = _decode_texture_or_sprite_image(obj, tname, meta)
        orig_w, orig_h = img.size
        has_alpha = img.mode in ("RGBA", "LA", "PA") or (
            "transparency" in getattr(img, "info", {})
        )
        if max_dim > 0 and max(orig_w, orig_h) > max_dim:
            img = img.copy()
            img.thumbnail((max_dim, max_dim))
        if out_file is None:
            raise ValueError("image preview requires output_path")
        _atomic_save_png(out_file, img)
        meta["original_width"] = orig_w
        meta["original_height"] = orig_h
        meta["mode"] = img.mode
        return {
            "kind": "image",
            "mime_type": "image/png",
            "file_path": str(out_file),
            "width": img.size[0],
            "height": img.size[1],
            "has_alpha": has_alpha,
            "metadata": meta,
        }

    if tname == "TextAsset":
        data = obj.read()
        script = getattr(data, "m_Script", b"")
        raw = (
            script.encode("utf-8", "surrogateescape")
            if isinstance(script, str)
            else bytes(script)
        )
        m_name = getattr(data, "m_Name", "") or ""
        meta["byte_size"] = len(raw)
        low = ("/" + cpath.replace("\\", "/")).lower()
        low_name = ("/" + m_name.replace("\\", "/")).lower()

        # Bundle-internal CRIWARE audio (.acb.bytes / .awb.bytes or @UTF / AFS2 magic)
        if (
            low.endswith(".acb.bytes")
            or low.endswith(".awb.bytes")
            or low_name.endswith(".acb.bytes")
            or low_name.endswith(".awb.bytes")
            or raw.startswith((b"@UTF", b"AFS2"))
        ):
            if out_file is not None:
                _atomic_write_bytes(out_file, raw)
            cri_info = _parse_cri_audio_preview(raw)
            for k in (
                "magic",
                "bank_name",
                "cue_count",
                "stream_awb_md5",
                "has_memory_awb",
                "stream_count",
                "awb_md5",
            ):
                if k in cri_info:
                    meta[k] = cri_info[k]
            return {
                "kind": "audio_container",
                "mime_type": "application/json",
                "file_path": str(out_file) if out_file else None,
                "json_preview": cri_info,
                "metadata": meta,
            }

        # MasterBin table (LuaToLocaLizeBin always uses schema "LuaToLocalizeTableList")
        key_low = ("/" + str(asset_key or "").replace("\\", "/")).lower()
        iid_low = ("/" + str(internal_id or "").replace("\\", "/")).lower()
        is_localize_bin = any(
            "/luatolocalizebin/" in s for s in (low, low_name, key_low, iid_low)
        )
        is_excel = any(
            "/excel/" in s for s in (low, low_name, key_low, iid_low)
        )
        if is_localize_bin or is_excel:
            if is_localize_bin:
                t_stem = "LuaToLocalizeTableList"
            else:
                t_stem = pathlib.PurePosixPath(cpath).stem if cpath else m_name
                if t_stem.lower().endswith(".bytes"):
                    t_stem = t_stem[:-6]
            if masterbin.has_schema(t_stem):
                try:
                    decoded = masterbin.unpack_to_obj(raw, t_stem)
                    items = decoded.get("items", []) if isinstance(decoded, dict) else []
                    meta["table"] = t_stem
                    meta["row_count"] = len(items)
                    if is_localize_bin and m_name:
                        meta["source_name"] = m_name
                    return {
                        "kind": "masterdata",
                        "mime_type": "application/json",
                        "json_preview": {
                            "table": t_stem,
                            "total_rows": len(items),
                            "sample": items[:20],
                        },
                        "metadata": meta,
                    }
                except Exception as exc:
                    meta["masterbin_error"] = str(exc)

        # Encrypted Lua
        decoded_bytes = raw
        if hbr_lua.is_probably_encrypted_lua(raw):
            try:
                plain = hbr_lua.decrypt_lua(raw)
                if hbr_lua.looks_like_text(plain):
                    decoded_bytes = plain
                    meta["decrypted_lua"] = True
            except Exception:
                pass
        text = decoded_bytes.decode("utf-8", "replace")
        snippet = text[:8192]
        if out_file is not None:
            _atomic_write_bytes(out_file, decoded_bytes)
        return {
            "kind": "text",
            "mime_type": "text/plain; charset=utf-8",
            "file_path": str(out_file) if out_file else None,
            "text_preview": snippet,
            "metadata": meta,
        }

    # Structured metadata fallback (Mesh, AnimationClip, MonoBehaviour, GameObject, AudioClip, Unknown)
    json_preview = None
    try:
        tree = obj.read_typetree()
        if isinstance(tree, dict):
            summary = {}
            for k, v in list(tree.items())[:32]:
                if isinstance(v, (str, int, float, bool)) or v is None:
                    summary[k] = v
                elif isinstance(v, (list, dict)):
                    summary[k] = f"<{type(v).__name__} len={len(v)}>"
            json_preview = summary
    except Exception:
        pass

    raw_bytes = None
    try:
        raw_bytes = obj.get_raw_data()
        meta["raw_byte_size"] = len(raw_bytes)
        if out_file is not None and params.get("allow_raw_fallback"):
            _atomic_write_bytes(out_file, raw_bytes)
    except Exception:
        pass

    return {
        "kind": tname.lower(),
        "mime_type": "application/json" if json_preview is not None else "application/octet-stream",
        "file_path": (
            str(out_file)
            if (out_file and params.get("allow_raw_fallback") and raw_bytes is not None)
            else None
        ),
        "json_preview": json_preview,
        "metadata": meta,
    }


def _cleanup_temp_strays(tmp: pathlib.Path) -> None:
    strays = [tmp, tmp.with_name(tmp.name + ".namemap.json")]
    try:
        strays.extend(tmp.parent.glob(tmp.name + ".*"))
    except OSError:
        pass
    for stray in strays:
        try:
            if stray.exists():
                stray.unlink()
        except OSError:
            pass


def _handle_export(params: dict, guard: PathGuard, cache: BoundedEnvCache) -> dict:
    from hbrip_worker import exporters, extract as hbr_extract

    target_bundle = guard.check_read(params["target_bundle"])
    dep_bundles = [guard.check_read(p) for p in params.get("dep_bundles", [])]
    staging_dir = guard.check_write(params["staging_dir"])
    staging_dir.mkdir(parents=True, exist_ok=True)
    types = params.get("types") or None
    explicit_types = bool(types)
    type_set = set(types) if explicit_types else set(exporters.supported_types())
    path_glob = params.get("path_glob")
    raw_path_set = params.get("path_set")
    if raw_path_set is None:
        norm_path_set: set[str] | None = None
    elif isinstance(raw_path_set, (list, tuple, set, frozenset)):
        norm_path_set = {str(p).replace("\\", "/").lower() for p in raw_path_set if isinstance(p, str)}
    else:
        raise ValueError("path_set must be a list of strings")
    internal_id = params.get("internal_id")
    mesh_format = params.get("mesh_format") or "glb"
    raw_only = bool(params.get("raw_only", False))
    allow_raw_fallback = bool(params.get("allow_raw_fallback", False))
    dep_fp = str(params.get("dep_fingerprint") or "")
    schema_override = params.get("schema")
    unity_version_override = params.get("unity_version")

    obj_spec = params.get("object") if isinstance(params.get("object"), dict) else None
    raw_pid = params.get("target_path_id")
    if raw_pid is None and obj_spec is not None:
        raw_pid = obj_spec.get("path_id")
    target_path_id = (
        int(raw_pid) if raw_pid is not None and str(raw_pid).strip() != "" else None
    )
    target_sf = params.get("target_serialized_file")
    if not target_sf and obj_spec is not None:
        target_sf = obj_spec.get("serialized_file")
    target_sf = str(target_sf) if target_sf else None

    norm_internal_base: str | None = None
    norm_internal_sub: str | None = None
    if isinstance(internal_id, str) and internal_id.strip():
        raw_iid = internal_id.strip()
        raw_iid_low = raw_iid.lower()
        # Guard against Addressables bundle location IDs (HTTP URLs / RuntimePath / .bundle)
        # which are NOT in-bundle object container paths.
        is_bundle_loc = (
            raw_iid_low.startswith(("http://", "https://", "{unityengine.addressableassets"))
            or raw_iid_low.endswith(".bundle")
        )
        if not is_bundle_loc:
            ibase, isub = _split_subasset(raw_iid)
            norm_internal_base = ibase.lower()
            norm_internal_sub = isub.lower() if isub else None

    all_paths = [target_bundle] + [p for p in dep_bundles if p != target_bundle]

    if raw_only and target_path_id is None:
        dst = _normalize_path(staging_dir / target_bundle.name)
        _atomic_copy_file(target_bundle, dst)
        rel = dst.relative_to(staging_dir).as_posix()
        return {
            "exported_files": [str(dst)],
            "exported_rel_files": [rel],
            "skipped_files": [],
            "skipped_records": [],
            "skipped_types": {},
            "counts": {"raw": 1},
        }

    if schema_override is not None:
        if (
            not isinstance(schema_override, dict)
            or not isinstance(schema_override.get("classes"), dict)
            or not isinstance(schema_override.get("enums"), list)
        ):
            raise ValueError("invalid MasterBin schema object")

    # Load closure ONCE via cache and obtain target_bundle's SerializedFile names directly.
    import UnityPy
    from hbrip_worker.exporters import text as text_exporter

    prev_schema = text_exporter.ACTIVE_SCHEMA
    prev_unity_ver = UnityPy.config.FALLBACK_UNITY_VERSION
    if schema_override is not None:
        text_exporter.ACTIVE_SCHEMA = schema_override
    if isinstance(unity_version_override, str) and unity_version_override.strip():
        UnityPy.config.FALLBACK_UNITY_VERSION = unity_version_override.strip()

    try:
        return _handle_export_loaded(
            target_bundle=target_bundle,
            dep_bundles=dep_bundles,
            all_paths=all_paths,
            staging_dir=staging_dir,
            explicit_types=explicit_types,
            type_set=type_set,
            path_glob=path_glob,
            norm_path_set=norm_path_set,
            norm_internal_base=norm_internal_base,
            norm_internal_sub=norm_internal_sub,
            target_path_id=target_path_id,
            target_sf=target_sf,
            mesh_format=mesh_format,
            raw_only=raw_only,
            allow_raw_fallback=allow_raw_fallback,
            dep_fp=dep_fp,
            cache=cache,
            exporters=exporters,
            hbr_extract=hbr_extract,
        )
    finally:
        text_exporter.ACTIVE_SCHEMA = prev_schema
        UnityPy.config.FALLBACK_UNITY_VERSION = prev_unity_ver


def _handle_export_loaded(
    *,
    target_bundle: pathlib.Path,
    dep_bundles: list[pathlib.Path],
    all_paths: list[pathlib.Path],
    staging_dir: pathlib.Path,
    explicit_types: bool,
    type_set: set[str],
    path_glob: str | None,
    norm_path_set: set[str] | None,
    norm_internal_base: str | None,
    norm_internal_sub: str | None,
    target_path_id: int | None,
    target_sf: str | None,
    mesh_format: str,
    raw_only: bool,
    allow_raw_fallback: bool,
    dep_fp: str,
    cache: BoundedEnvCache,
    exporters,
    hbr_extract,
) -> dict:
    env, _, cabs_by_path = cache.get_or_load_with_cabs(all_paths, dep_fp)
    target_cabs = set(cabs_by_path.get(str(target_bundle), ()))
    if not target_cabs:
        # Fallback lookup inside already-loaded `env` without re-opening target_bundle.
        fobj = env.files.get(str(target_bundle))
        if fobj is not None:
            target_cabs = _collect_sf_names(fobj)
        else:
            for obj in env.objects:
                sf = obj.assets_file
                parent_name = getattr(getattr(sf, "parent", None), "name", None)
                if sf is not None and sf.name and parent_name in (
                    str(target_bundle),
                    target_bundle.name,
                ):
                    target_cabs.add(sf.name)
    if not target_cabs:
        raise UnsupportedFormatError(
            "corrupt or unsupported Unity bundle: no SerializedFile found"
        )

    # Reuse hbrip_worker.extract's naming, deduplication, and exporter dispatch logic
    cont = hbr_extract._container_map(env)
    shared_st = hbr_extract._sprite_texture_shared(env, cont)
    hier = hbr_extract.Hierarchy(env, cont)
    used: set = set()
    written: list[str] = []
    written_set: set[str] = set()
    skipped: list[str] = []
    skipped_records: list[list[str]] = []
    skipped_types: dict[str, int] = {}
    counts: dict[str, int] = {}
    subassets: dict[str, dict] = {}

    def _record_written(path: pathlib.Path) -> None:
        norm = _normalize_path(path)
        key = str(norm)
        if key not in written_set:
            written_set.add(key)
            written.append(key)

    def _place_and_record(tmp: pathlib.Path, dst: pathlib.Path, ret) -> pathlib.Path:
        before_entries = {
            _normalize_path(p)
            for p in dst.parent.iterdir()
            if ".part." not in p.name
        }
        final = hbr_extract._place_outputs(tmp, dst, ret)
        _record_written(final)
        if isinstance(ret, tuple) and len(ret) >= 2 and ret[1]:
            base = hbr_extract._final_base(final)
            for ex in ret[1]:
                sibling = base.with_name(base.name + ex)
                if sibling.is_file():
                    _record_written(sibling)
        for p in dst.parent.iterdir():
            if ".part." in p.name or not p.is_file():
                continue
            np = _normalize_path(p)
            if np not in before_entries:
                _record_written(np)
        return final

    def _export_raw_object(obj, tname: str) -> None:
        raw_bytes = obj.get_raw_data()
        raw_dst = hbr_extract.dedupe(
            hbr_extract.output_path_for(obj, hier, staging_dir, f".{tname.lower()}.bin"),
            used,
            obj.path_id,
        )
        _atomic_write_bytes(raw_dst, raw_bytes)
        _record_written(raw_dst)
        counts[tname] = counts.get(tname, 0) + 1

    # Only apply path_glob when not using explicit ObjectKey or internal_id filtering.
    norm_glob = None
    if target_path_id is None and norm_internal_base is None and path_glob is not None:
        g = str(path_glob).replace("\\", "/").strip()
        if g:
            norm_glob = g.lower()

    is_narrow_target = (
        target_path_id is not None
        or norm_internal_base is not None
        or norm_glob is not None
        or norm_path_set is not None
    )
    go_export = not explicit_types or "GameObject" in type_set
    matched_target_object = False

    for obj in env.objects:
        sf = obj.assets_file
        if sf is None or sf.name not in target_cabs:
            continue
        if target_sf is not None and sf.name != target_sf:
            continue
        if target_path_id is not None and obj.path_id != target_path_id:
            continue

        t = obj.type.name
        cpath = hbr_extract._cpath(cont, obj)
        cpath_low = cpath.replace("\\", "/").lower() if cpath else ""

        if target_path_id is None:
            if norm_internal_base is not None:
                if cpath_low != norm_internal_base:
                    continue
                if norm_internal_sub is not None and _obj_name(obj).lower() != norm_internal_sub:
                    continue
            elif norm_glob is not None:
                if not cpath_low or (
                    cpath_low != norm_glob and not fnmatch.fnmatch(cpath_low, norm_glob)
                ):
                    continue
            if norm_path_set is not None:
                if cpath_low not in norm_path_set:
                    continue

        if target_path_id is not None:
            matched_target_object = True
            if raw_only:
                try:
                    _export_raw_object(obj, t)
                except Exception as exc:
                    skipped.append(f"{t}:{obj.path_id}:{exc}")
                    skipped_records.append([t, cpath, f"{type(exc).__name__}: {exc}"])
                continue

        # Type filtering: allow unknown/unsupported types through when explicitly
        # targeted (or explicitly listed in `types`) and `allow_raw_fallback` is set.
        if explicit_types:
            if t not in type_set:
                continue
        elif t not in type_set:
            if not (allow_raw_fallback and is_narrow_target and t != "AssetBundle"):
                if target_path_id is not None:
                    reason = (
                        f"unsupported object type {t} "
                        "(enable allow_raw_fallback for raw bytes)"
                    )
                    skipped.append(f"{t}:{obj.path_id}:{reason}")
                    skipped_records.append([t, cpath, reason])
                    skipped_types[t] = skipped_types.get(t, 0) + 1
                else:
                    skipped_types[t] = skipped_types.get(t, 0) + 1
                continue

        if t == "GameObject":
            if target_path_id is None and not hier.is_tree_root(obj, target_cabs):
                continue
            dst = hbr_extract.dedupe(
                hbr_extract.output_path_for(
                    obj, hier, staging_dir, hbr_extract._EXT["GameObject"]
                ),
                used,
                obj.path_id,
            )
            dst.parent.mkdir(parents=True, exist_ok=True)
            tmp = hbr_extract._temp_path(dst)
            try:
                ret = hbr_extract.export_hierarchy(obj, hier, tmp, target_cabs)
                _place_and_record(tmp, dst, ret)
                counts[t] = counts.get(t, 0) + 1
            except Exception as exc:
                _cleanup_temp_strays(tmp)
                if allow_raw_fallback:
                    try:
                        _export_raw_object(obj, t)
                        continue
                    except Exception as raw_exc:
                        hbr_extract._prune_empty_dirs(dst.parent, staging_dir)
                        skipped.append(f"{t}:{obj.path_id}:{exc}; raw fallback failed: {raw_exc}")
                        skipped_records.append([t, cpath, f"{type(exc).__name__}: {exc}"])
                        continue
                hbr_extract._prune_empty_dirs(dst.parent, staging_dir)
                skipped.append(f"{t}:{obj.path_id}:{exc}")
                skipped_records.append([t, cpath, f"{type(exc).__name__}: {exc}"])
            continue

        if target_path_id is None and t in ("MonoBehaviour", "ScriptableObject") and go_export:
            owner = hier.mb_owner(obj)
            if owner is not None and hier._in(owner, target_cabs):
                continue

        exp = exporters.get_exporter(t)
        if exp is None:
            if allow_raw_fallback:
                try:
                    _export_raw_object(obj, t)
                except Exception as exc:
                    skipped.append(f"{t}:{obj.path_id}:{exc}")
                    skipped_records.append([t, cpath, f"{type(exc).__name__}: {exc}"])
            elif target_path_id is not None or explicit_types:
                reason = (
                    f"no exporter for type {t} "
                    "(enable allow_raw_fallback for raw bytes)"
                )
                skipped.append(f"{t}:{obj.path_id}:{reason}")
                skipped_records.append([t, cpath, reason])
                skipped_types[t] = skipped_types.get(t, 0) + 1
            else:
                skipped_types[t] = skipped_types.get(t, 0) + 1
            continue

        ext = hbr_extract._EXT.get(t, "")
        dst = hbr_extract.output_path_for(obj, hier, staging_dir, ext)
        cab = hbr_extract._obj_cab(obj)
        if (
            target_path_id is None
            and cab
            and t in ("MonoBehaviour", "ScriptableObject")
            and (staging_dir / "_unnamed") in dst.parents
        ):
            try:
                subassets.setdefault(cab, {})[str(obj.path_id)] = hbr_extract.subasset_entry(
                    obj, hier
                )
            except Exception as exc:
                skipped.append(f"{t}:{obj.path_id}:{exc}")
                skipped_records.append([t, cpath, f"{type(exc).__name__}: {exc}"])
            continue

        if t == "TextAsset":
            dst = hbr_extract._textasset_dst(dst, cpath)
        is_shared_img = t in ("Sprite", "Texture2D") and cpath in shared_st
        if t == "Sprite" and is_shared_img:
            dst = hbr_extract._sprite_dst(dst)
        dst = hbr_extract.dedupe(dst, used, obj.path_id)
        dst.parent.mkdir(parents=True, exist_ok=True)
        tmp = hbr_extract._temp_path(dst)
        try:
            if t == "Mesh":
                ret = exp(obj, tmp, mesh_format)
            else:
                ret = exp(obj, tmp)
            final = _place_and_record(tmp, dst, ret)
            counts[t] = counts.get(t, 0) + 1
            if is_shared_img:
                before_len = len(written)
                hbr_extract._dedup_identical_sprite(final, t, written)
                if len(written) != before_len:
                    written_set = set(written)
                    rem = counts.get("Sprite", 0) - 1
                    if rem > 0:
                        counts["Sprite"] = rem
                    else:
                        counts.pop("Sprite", None)
            side = tmp.with_name(tmp.name + ".namemap.json")
            if side.exists():
                fside = final.with_name(final.name + ".namemap.json")
                hbr_extract._replace_with_retry(side, fside)
                _record_written(fside)
        except Exception as exc:
            _cleanup_temp_strays(tmp)
            if allow_raw_fallback:
                try:
                    _export_raw_object(obj, t)
                    continue
                except Exception as raw_exc:
                    hbr_extract._prune_empty_dirs(dst.parent, staging_dir)
                    _log(f"export raw fallback failed {t} path_id={obj.path_id}: {raw_exc}")
                    skipped.append(f"{t}:{obj.path_id}:{exc}; raw fallback failed: {raw_exc}")
                    skipped_records.append([t, cpath, f"{type(exc).__name__}: {exc}"])
                    continue
            hbr_extract._prune_empty_dirs(dst.parent, staging_dir)
            _log(f"export skipped {t} path_id={obj.path_id}: {exc}")
            skipped.append(f"{t}:{obj.path_id}:{exc}")
            skipped_records.append([t, cpath, f"{type(exc).__name__}: {exc}"])

    if target_path_id is not None and not matched_target_object:
        raise LookupError(
            f"no matching Unity object path_id={target_path_id}"
            + (f" in serialized_file={target_sf}" if target_sf else "")
            + " found in target bundle"
        )

    for cab, entries in subassets.items():
        if entries:
            try:
                map_path = hbr_extract.write_map(
                    staging_dir, cab, entries, hbr_extract._replace_with_retry
                )
                _record_written(pathlib.Path(map_path))
            except OSError as exc:
                skipped.append(f"subassets:{cab}:{exc}")
                skipped_records.append(["(subassets)", cab, f"{type(exc).__name__}: {exc}"])

    final_abs: list[str] = []
    final_rel: list[str] = []
    seen_rel: set[str] = set()
    for w in written:
        wp = _normalize_path(w)
        if not wp.is_file():
            continue
        try:
            rel = wp.relative_to(staging_dir).as_posix()
        except ValueError:
            continue
        if rel not in seen_rel:
            seen_rel.add(rel)
            final_abs.append(str(wp))
            final_rel.append(rel)

    return {
        "exported_files": final_abs,
        "exported_rel_files": final_rel,
        "skipped_files": skipped,
        "skipped_records": skipped_records,
        "skipped_types": skipped_types,
        "counts": counts,
    }


def _handle_extract_text_bytes(params: dict, guard: PathGuard, cache: BoundedEnvCache) -> dict:
    bundle_paths = [guard.check_read(p) for p in params.get("bundle_paths", [])]
    if not bundle_paths:
        raise ValueError("extract_text_bytes requires bundle_paths")
    out_file = guard.check_write(params["output_path"])
    dep_fp = str(params.get("dep_fingerprint") or "")
    asset_key = params.get("asset_key")
    internal_id = params.get("internal_id")
    want_name = params.get("name")

    env, _ = cache.get_or_load(bundle_paths, dep_fp)
    cont = _container_map(env)
    for obj in env.objects:
        if obj.type.name != "TextAsset":
            continue
        sf_name = getattr(getattr(obj, "assets_file", None), "name", None)
        cp = (cont.get((sf_name, obj.path_id)) or "").replace("\\", "/")
        data = obj.read()
        m_name = getattr(data, "m_Name", "") or ""
        matched = False
        if internal_id and cp.lower() == str(internal_id).replace("\\", "/").lower():
            matched = True
        elif asset_key and cp.lower() == str(asset_key).replace("\\", "/").lower():
            matched = True
        elif want_name and (m_name == want_name or m_name.lower() == str(want_name).lower()):
            matched = True
        elif not internal_id and not asset_key and not want_name:
            matched = True
        if matched:
            script = getattr(data, "m_Script", b"")
            raw = (
                script.encode("utf-8", "surrogateescape")
                if isinstance(script, str)
                else bytes(script)
            )
            _atomic_write_bytes(out_file, raw)
            return {
                "file_path": str(out_file),
                "name": m_name,
                "container_path": cp,
                "byte_size": len(raw),
            }
    raise LookupError("matching TextAsset not found in bundle")


def _scan_bundle_unitypy(bundle_path: pathlib.Path) -> list[dict]:
    """Extract normalized L1 metadata dicts directly via UnityPy without importing legacy index modules."""
    import hbrip_worker.config  # noqa: F401  (sets fallback Unity version & FMOD stubs)
    import UnityPy
    from UnityPy.files.SerializedFile import SerializedFile as _UnitySerializedFile

    sf_objects: dict[str, list[dict]] = {}
    sf_meta: dict[str, tuple[int | None, str | None, int | None]] = {}
    sf_exts: dict[str, list[dict]] = {}
    sf_containers: dict[str, list[dict]] = {}

    def _visit_file(fobj) -> None:
        if hasattr(fobj, "files") and isinstance(fobj.files, dict):
            for child in fobj.files.values():
                _visit_file(child)
        if isinstance(fobj, _UnitySerializedFile):
            name = getattr(fobj, "name", None) or bundle_path.name
            hdr = getattr(fobj, "header", None)
            fmt_ver = getattr(hdr, "version", None)
            u_ver = getattr(fobj, "unity_version", None)
            plat = getattr(fobj, "target_platform", None)
            plat_int = (
                int(plat.value)
                if hasattr(plat, "value")
                else (int(plat) if isinstance(plat, int) else None)
            )
            sf_meta.setdefault(name, (fmt_ver, u_ver, plat_int))
            sf_objects.setdefault(name, [])
            sf_containers.setdefault(name, [])
            if name not in sf_exts:
                exts: list[dict] = []
                for idx, ext in enumerate(getattr(fobj, "externals", []) or [], 1):
                    epath = getattr(ext, "path", None) or getattr(ext, "name", None) or ""
                    m = _CAB_RE.search(epath)
                    cab = m.group(0) if m else None
                    guid_raw = getattr(ext, "guid", None)
                    guid = (
                        guid_raw.hex()
                        if isinstance(guid_raw, (bytes, bytearray))
                        else (str(guid_raw) if guid_raw else None)
                    )
                    exts.append(
                        {
                            "ref_index": int(idx),
                            "cab": cab,
                            "path": epath or None,
                            "guid": guid,
                        }
                    )
                sf_exts[name] = exts

    with open(bundle_path, "rb") as fh:
        env = UnityPy.load(fh)

        for top in env.files.values():
            _visit_file(top)

        for obj in env.objects:
            sf = obj.assets_file
            sf_name = getattr(sf, "name", None) if sf is not None else bundle_path.name
            if sf_name not in sf_meta:
                hdr = getattr(sf, "header", None) if sf is not None else None
                sf_meta[sf_name] = (
                    getattr(hdr, "version", None),
                    getattr(sf, "unity_version", None) if sf is not None else None,
                    None,
                )
                sf_objects.setdefault(sf_name, [])
                sf_exts.setdefault(sf_name, [])
                sf_containers.setdefault(sf_name, [])

            cid = (
                int(obj.type.value)
                if hasattr(obj.type, "value")
                else int(getattr(obj, "type_id", 0))
            )
            tname = obj.type.name if hasattr(obj.type, "name") else f"ClassID_{cid}"
            byte_off = max(0, int(getattr(obj, "byte_start", 0) or 0))
            byte_sz = max(0, int(getattr(obj, "byte_size", 0) or 0))
            sf_objects[sf_name].append(
                {
                    "path_id": str(int(obj.path_id)),
                    "class_id": cid,
                    "byte_offset": byte_off,
                    "byte_size": byte_sz,
                }
            )

            if tname == "AssetBundle":
                try:
                    tt = obj.read_typetree()
                except Exception as exc:  # noqa: BLE001
                    raise ValueError(
                        f"malformed AssetBundle container in {sf_name} (path_id={obj.path_id}): {exc}"
                    ) from exc
                if not isinstance(tt, dict):
                    raise ValueError(
                        f"malformed AssetBundle typetree in {sf_name} (path_id={obj.path_id}): expected dict"
                    )
                for entry in tt.get("m_Container", []) or []:
                    if not isinstance(entry, (list, tuple)) or len(entry) < 2:
                        continue
                    cpath = entry[0]
                    info = entry[1] if isinstance(entry[1], dict) else {}
                    asset_pptr = info.get("asset") or {}
                    if isinstance(asset_pptr, dict) and "m_PathID" in asset_pptr:
                        fref = int(asset_pptr.get("m_FileID", 0) or 0)
                        pid = int(asset_pptr["m_PathID"])
                        if cpath:
                            sf_containers[sf_name].append(
                                {
                                    "container_path": str(cpath),
                                    "target_file_ref": fref,
                                    "target_path_id": str(pid),
                                }
                            )

    if not sf_meta:
        raise UnsupportedFormatError(
            f"corrupt or unsupported Unity bundle: no SerializedFile found ({bundle_path.name})"
        )

    serialized_files: list[dict] = []
    for name in sorted(sf_meta):
        fmt_ver, u_ver, plat = sf_meta[name]
        serialized_files.append(
            {
                "internal_name": name,
                "format_version": int(fmt_ver or 0),
                "unity_version": u_ver or "",
                "target_platform": int(plat or 0),
                "objects": sf_objects.get(name, []),
                "external_refs": sf_exts.get(name, []),
                "containers": sf_containers.get(name, []),
            }
        )
    return serialized_files


def _handle_scan_bundle(params: dict, guard: PathGuard) -> dict:
    bundle_path = guard.check_read(params["path"])
    if not bundle_path.is_file():
        raise FileNotFoundError(f"bundle file not found: {bundle_path}")
    st_before = bundle_path.stat()
    serialized_files = _scan_bundle_unitypy(bundle_path)
    st_after = bundle_path.stat()
    if (st_after.st_size, st_after.st_mtime_ns) != (st_before.st_size, st_before.st_mtime_ns):
        raise FileMutatedError(f"bundle file mutated during scan: {bundle_path}")
    return {
        "scan": {
            "path": str(bundle_path),
            "unityfs_version": 0,
            "flags": 0,
            "serialized_files": serialized_files,
            "backend": "unitypy",
            "parser_revision": L1_PARSER_REVISION,
        }
    }


def _dispatch(
    req: dict,
    guard: PathGuard,
    cache: BoundedEnvCache,
) -> tuple[dict, bool]:
    """Dispatch one parsed NDJSON request. Returns `(response_payload, should_exit)`."""
    req_id = req.get("id")
    task_id = req.get("task_id")
    proto = req.get("protocol", PROTOCOL_VERSION)
    if proto != PROTOCOL_VERSION:
        return (
            _err(
                req_id,
                task_id,
                "protocol_mismatch",
                f"unsupported protocol {proto!r}, expected {PROTOCOL_VERSION!r}",
            ),
            False,
        )

    method = req.get("method")
    params = req.get("params") or {}

    try:
        if method == "hello":
            if "allowed_roots" in params and isinstance(params["allowed_roots"], list):
                guard.set_roots([str(r) for r in params["allowed_roots"]])
            if "writable_roots" in params:
                wr = params["writable_roots"]
                if isinstance(wr, list):
                    guard.set_writable_roots([str(r) for r in wr])
                elif wr is None:
                    guard.set_writable_roots(None)
            if "max_cache_entries" in params or "max_cache_bytes" in params:
                cache.set_limits(
                    max_entries=params.get("max_cache_entries"),
                    max_bytes=params.get("max_cache_bytes"),
                )
            try:
                import hbrip_worker.config  # noqa: F401
                import UnityPy

                upy_ver = getattr(UnityPy, "__version__", "unknown")
            except Exception:
                upy_ver = None
            return (
                _ok(
                    req_id,
                    task_id,
                    {
                        "worker_version": WORKER_VERSION,
                        "protocol": PROTOCOL_VERSION,
                        "python_version": sys.version.split()[0],
                        "unitypy_version": upy_ver,
                        "capabilities": [
                            "preview",
                            "export",
                            "extract_text_bytes",
                            "scan_bundle",
                            "allow_roots",
                            "set_roots",
                        ],
                    },
                ),
                False,
            )
        if method == "set_roots":
            if "allowed_roots" in params and isinstance(params["allowed_roots"], list):
                guard.set_roots([str(r) for r in params["allowed_roots"]])
            if "writable_roots" in params:
                wr = params["writable_roots"]
                if isinstance(wr, list):
                    guard.set_writable_roots([str(r) for r in wr])
                elif wr is None:
                    guard.set_writable_roots(None)
            return (
                _ok(
                    req_id,
                    task_id,
                    {
                        "allowed_roots_count": len(guard._roots),
                        "writable_roots_count": (
                            None
                            if guard._writable_roots is None
                            else len(guard._writable_roots)
                        ),
                    },
                ),
                False,
            )
        if method == "allow_roots":
            if "allowed_roots" in params and isinstance(params["allowed_roots"], list):
                guard.add_roots([str(r) for r in params["allowed_roots"]])
            if "writable_roots" in params and isinstance(params["writable_roots"], list):
                guard.add_writable_roots([str(r) for r in params["writable_roots"]])
            return (
                _ok(
                    req_id,
                    task_id,
                    {
                        "allowed_roots_count": len(guard._roots),
                        "writable_roots_count": (
                            None
                            if guard._writable_roots is None
                            else len(guard._writable_roots)
                        ),
                    },
                ),
                False,
            )
        if method == "ping":
            return _ok(req_id, task_id, {"pong": True}), False
        if method == "clear_cache":
            cache.clear()
            return _ok(req_id, task_id, {"cleared": True}), False
        if method == "preview":
            return _ok(req_id, task_id, _handle_preview(params, guard, cache)), False
        if method == "export":
            return _ok(req_id, task_id, _handle_export(params, guard, cache)), False
        if method == "extract_text_bytes":
            return _ok(req_id, task_id, _handle_extract_text_bytes(params, guard, cache)), False
        if method == "scan_bundle":
            return _ok(req_id, task_id, _handle_scan_bundle(params, guard)), False
        if method == "shutdown":
            return _ok(req_id, task_id, {"bye": True}), True
        return _err(req_id, task_id, "invalid_argument", f"unknown method {method!r}"), False
    except PermissionError as exc:
        return _err(req_id, task_id, "invalid_argument", str(exc)), False
    except (LookupError, FileNotFoundError) as exc:
        return _err(req_id, task_id, "not_found", str(exc)), False
    except (NotImplementedError, UnsupportedFormatError) as exc:
        return _err(req_id, task_id, "unsupported_format", str(exc)), False
    except FileMutatedError as exc:
        return _err(req_id, task_id, "version_changed", str(exc)), False
    except ValueError as exc:
        msg = str(exc)
        code = "unsupported_format" if "unsupported" in msg.lower() else "invalid_argument"
        return _err(req_id, task_id, code, msg), False
    except Exception as exc:
        _log(traceback.format_exc())
        return _err(req_id, task_id, "internal", str(exc)), False


def main() -> int:
    _isolate_stdio()
    warnings.simplefilter("ignore")
    guard = PathGuard()
    env_roots = os.environ.get("HBRIP_WORKER_ALLOWED_ROOTS")
    if env_roots:
        guard.set_roots([p for p in env_roots.split(os.pathsep) if p])
    env_writable = os.environ.get("HBRIP_WORKER_WRITABLE_ROOTS")
    if env_writable:
        guard.set_writable_roots([p for p in env_writable.split(os.pathsep) if p])
    cache = BoundedEnvCache(
        max_entries=int(os.environ.get("HBRIP_WORKER_CACHE_SIZE", "8")),
        max_bytes=int(os.environ.get("HBRIP_WORKER_CACHE_BYTES", str(512 * 1024 * 1024))),
    )

    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            if not isinstance(req, dict):
                _write_msg(_err(None, None, "invalid_argument", "request must be a JSON object"))
                continue
        except Exception as exc:
            _write_msg(_err(None, None, "invalid_argument", f"invalid JSON request: {exc}"))
            continue

        resp, should_exit = _dispatch(req, guard, cache)
        _write_msg(resp)
        if should_exit:
            return 0
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
