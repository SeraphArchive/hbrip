"""Persistent UnityPy Worker for hbrip (03 §3).

Communicates over stdin/stdout using versioned NDJSON control messages while
redirecting all Python stdout/warnings/logging to stderr so the protocol stream
is never polluted. Large binary outputs (thumbnails, exported assets, raw
streams) are written to caller-controlled temp/staging paths instead of being
Base64-encoded inline.
"""
from __future__ import annotations

import collections
import io
import json
import os
import pathlib
import sys
import traceback
import warnings

PROTOCOL_VERSION = "1.0"
WORKER_VERSION = "0.1.0"

# Preserve protocol stdout and redirect all incidental stdout to stderr.
_PROTO_OUT = sys.stdout
sys.stdout = sys.stderr

# Ensure repository root is importable when invoked directly as a script.
_HERE = pathlib.Path(__file__).resolve()
_REPO_ROOT = _HERE.parent.parent.parent
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))


def _log(msg: str) -> None:
    try:
        sys.stderr.write(f"[unitypy-worker] {msg}\n")
        sys.stderr.flush()
    except OSError:
        pass


def _write_response(payload: dict) -> None:
    line = json.dumps(payload, ensure_ascii=False, separators=(",", ":"))
    _PROTO_OUT.write(line + "\n")
    _PROTO_OUT.flush()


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


class PathGuard:
    """Restricts file reads and writes to configured root directories."""

    def __init__(self, roots: list[str] | None = None) -> None:
        self._roots: list[pathlib.Path] = []
        if roots:
            self.set_roots(roots)

    def set_roots(self, roots: list[str]) -> None:
        resolved = []
        for r in roots:
            if not r:
                continue
            try:
                p = pathlib.Path(r).resolve()
                if p not in resolved:
                    resolved.append(p)
            except OSError:
                continue
        self._roots = resolved

    def add_roots(self, roots: list[str]) -> None:
        for r in roots:
            if not r:
                continue
            try:
                p = pathlib.Path(r).resolve()
                if p not in self._roots:
                    self._roots.append(p)
            except OSError:
                continue

    def check(self, path_str: str) -> pathlib.Path:
        p = pathlib.Path(path_str).resolve()
        if not self._roots:
            return p
        for root in self._roots:
            try:
                p.relative_to(root)
                return p
            except ValueError:
                continue
        raise PermissionError(f"path outside allowed worker roots: {p}")


class BoundedEnvCache:
    """LRU cache of loaded UnityPy environments invalidated by file mtime/size and dependency fingerprint."""

    def __init__(self, max_entries: int = 8) -> None:
        self.max_entries = max(1, int(max_entries))
        self._cache: collections.OrderedDict[tuple, object] = collections.OrderedDict()

    @staticmethod
    def _fingerprint(paths: list[pathlib.Path], dep_fingerprint: str) -> tuple:
        items = []
        for p in paths:
            st = p.stat()
            items.append((str(p), st.st_size, st.st_mtime_ns))
        items.sort()
        return (dep_fingerprint, tuple(items))

    def get_or_load(self, paths: list[pathlib.Path], dep_fingerprint: str):
        import hbrip.config  # noqa: F401
        import UnityPy

        key = self._fingerprint(paths, dep_fingerprint)
        if key in self._cache:
            self._cache.move_to_end(key)
            return self._cache[key], True

        env = UnityPy.Environment()
        for p in paths:
            env.load_file(str(p))

        self._cache[key] = env
        self._cache.move_to_end(key)
        while len(self._cache) > self.max_entries:
            self._cache.popitem(last=False)
        return env, False

    def clear(self) -> None:
        self._cache.clear()


def _container_map(env) -> dict[tuple[str | None, int], str]:
    from hbrip.extract import _container_map as extract_container_map
    return extract_container_map(env)


def _find_target_objects(env, cont, asset_key: str | None, object_spec: dict | None):
    """Select matching objects from `env` by object_key, container path/key, or all primary objects."""
    if object_spec:
        want_sf = object_spec.get("serialized_file")
        want_pid = int(object_spec["path_id"])
        out = []
        for obj in env.objects:
            sf_name = getattr(getattr(obj, "assets_file", None), "name", None)
            if obj.path_id == want_pid and (not want_sf or sf_name == want_sf):
                out.append(obj)
        return out

    if asset_key:
        norm = asset_key.replace("\\", "/").lower()
        exact = []
        suffix = []
        for obj in env.objects:
            if obj.type.name == "AssetBundle":
                continue
            sf_name = getattr(getattr(obj, "assets_file", None), "name", None)
            cp = (cont.get((sf_name, obj.path_id)) or "").replace("\\", "/").lower()
            if cp == norm:
                exact.append(obj)
            elif cp and (cp.endswith("/" + norm) or norm.endswith("/" + cp)):
                suffix.append(obj)
        if exact:
            return exact
        if suffix:
            return suffix

    # Fallback: first non-AssetBundle meaningful object
    preferred = ("Texture2D", "Sprite", "TextAsset", "AudioClip", "Mesh", "Font", "GameObject", "MonoBehaviour")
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


def _handle_preview(params: dict, guard: PathGuard, cache: BoundedEnvCache) -> dict:
    from hbrip import lua as hbr_lua
    from hbrip import masterbin

    bundle_paths = [guard.check(p) for p in params.get("bundle_paths", [])]
    if not bundle_paths:
        raise ValueError("preview requires non-empty bundle_paths")
    out_file = guard.check(params["output_path"]) if params.get("output_path") else None
    max_dim = int(params.get("max_dimension") or 512)
    dep_fp = str(params.get("dep_fingerprint") or "")
    asset_key = params.get("asset_key")
    object_spec = params.get("object")

    env, cache_hit = cache.get_or_load(bundle_paths, dep_fp)
    cont = _container_map(env)
    targets = _find_target_objects(env, cont, asset_key, object_spec)
    if not targets:
        raise LookupError("no matching Unity object found in bundle closure")

    # Prefer Sprite/Texture2D/TextAsset if multiple objects share a container path
    def _rank(o):
        order = {"Sprite": 0, "Texture2D": 1, "TextAsset": 2, "AudioClip": 3, "Mesh": 4, "Font": 5, "MonoBehaviour": 6}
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
        "worker_cache_hit": cache_hit,
    }

    if tname in ("Texture2D", "Sprite"):
        data = obj.read()
        img = data.image
        orig_w, orig_h = img.size
        has_alpha = img.mode in ("RGBA", "LA", "PA") or ("transparency" in getattr(img, "info", {}))
        if max_dim > 0 and max(orig_w, orig_h) > max_dim:
            img = img.copy()
            img.thumbnail((max_dim, max_dim))
        if out_file is None:
            raise ValueError("image preview requires output_path")
        out_file.parent.mkdir(parents=True, exist_ok=True)
        tmp = out_file.with_suffix(out_file.suffix + f".part.{os.getpid()}")
        img.save(str(tmp), format="PNG")
        os.replace(tmp, out_file)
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
        raw = script.encode("utf-8", "surrogateescape") if isinstance(script, str) else bytes(script)
        meta["byte_size"] = len(raw)
        low = ("/" + cpath.replace("\\", "/")).lower()
        # Bundle-internal CRIWARE audio (.acb.bytes / .awb.bytes)
        if low.endswith(".acb.bytes") or low.endswith(".awb.bytes") or raw.startswith((b"@UTF", b"AFS2")):
            if out_file is not None:
                out_file.parent.mkdir(parents=True, exist_ok=True)
                out_file.write_bytes(raw)
            return {
                "kind": "audio_container",
                "mime_type": "application/octet-stream",
                "file_path": str(out_file) if out_file else None,
                "metadata": meta,
            }
        # MasterBin table
        if "/excel/" in low or "/luatolocalizebin/" in low:
            t_stem = pathlib.PurePosixPath(cpath).stem if cpath else (getattr(data, "m_Name", "") or "")
            if t_stem.endswith(".bytes"):
                t_stem = t_stem[:-6]
            if masterbin.has_schema(t_stem):
                try:
                    decoded = masterbin.unpack_to_obj(raw, t_stem)
                    items = decoded.get("items", []) if isinstance(decoded, dict) else []
                    meta["table"] = t_stem
                    meta["row_count"] = len(items)
                    return {
                        "kind": "masterdata",
                        "mime_type": "application/json",
                        "json_preview": {"table": t_stem, "total_rows": len(items), "sample": items[:20]},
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
            out_file.parent.mkdir(parents=True, exist_ok=True)
            out_file.write_bytes(decoded_bytes)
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
            out_file.parent.mkdir(parents=True, exist_ok=True)
            out_file.write_bytes(raw_bytes)
    except Exception:
        pass

    return {
        "kind": tname.lower(),
        "mime_type": "application/json" if json_preview is not None else "application/octet-stream",
        "file_path": str(out_file) if (out_file and params.get("allow_raw_fallback") and raw_bytes is not None) else None,
        "json_preview": json_preview,
        "metadata": meta,
    }


def _handle_export(params: dict, guard: PathGuard, cache: BoundedEnvCache) -> dict:
    from hbrip import exporters, extract as hbr_extract

    target_bundle = guard.check(params["target_bundle"])
    dep_bundles = [guard.check(p) for p in params.get("dep_bundles", [])]
    staging_dir = guard.check(params["staging_dir"])
    staging_dir.mkdir(parents=True, exist_ok=True)
    types = params.get("types") or None
    type_set = set(types) if types else set(exporters.supported_types())
    path_glob = params.get("path_glob")
    mesh_format = params.get("mesh_format") or "glb"
    raw_only = bool(params.get("raw_only", False))
    dep_fp = str(params.get("dep_fingerprint") or "")

    all_paths = [target_bundle] + [p for p in dep_bundles if p != target_bundle]

    if raw_only:
        dst = staging_dir / target_bundle.name
        dst.write_bytes(target_bundle.read_bytes())
        return {
            "exported_files": [str(dst)],
            "skipped_files": [],
            "counts": {"raw": 1},
        }

    # Build a minimal in-memory loader shim using the exact verified closure paths
    env, _ = cache.get_or_load(all_paths, dep_fp)

    # Identify CAB names belonging to target_bundle
    import hbrip.config  # noqa: F401
    import UnityPy
    t_env = UnityPy.load(str(target_bundle))
    target_cabs = {o.assets_file.name for o in t_env.objects if o.assets_file}

    # Reuse hbrip.extract's naming, deduplication, and exporter dispatch logic
    cont = hbr_extract._container_map(env)
    shared_st = hbr_extract._sprite_texture_shared(env, cont)
    hier = hbr_extract.Hierarchy(env, cont)
    used: set = set()
    written: list[str] = []
    skipped: list[str] = []
    counts: dict[str, int] = {}
    subassets: dict[str, dict] = {}
    import fnmatch

    # Only apply path_glob when it looks like a container path or wildcard
    norm_glob = None
    if path_glob:
        g = path_glob.replace("\\", "/")
        if "/" in g or "*" in g or "?" in g:
            norm_glob = g.lower()

    go_export = not types or "GameObject" in type_set

    for obj in env.objects:
        sf = obj.assets_file
        if sf is None or sf.name not in target_cabs:
            continue
        t = obj.type.name
        if t not in type_set:
            continue
        cpath = hbr_extract._cpath(cont, obj)
        if norm_glob is not None:
            if not cpath or not fnmatch.fnmatch(cpath.replace("\\", "/").lower(), norm_glob):
                continue

        if t == "GameObject":
            if not hier.is_tree_root(obj, target_cabs):
                continue
            dst = hbr_extract.dedupe(
                hbr_extract.output_path_for(obj, hier, staging_dir, hbr_extract._EXT["GameObject"]),
                used,
                obj.path_id,
            )
            dst.parent.mkdir(parents=True, exist_ok=True)
            tmp = hbr_extract._temp_path(dst)
            try:
                ret = hbr_extract.export_hierarchy(obj, hier, tmp, target_cabs)
                final = hbr_extract._place_outputs(tmp, dst, ret)
                written.append(str(final))
                counts[t] = counts.get(t, 0) + 1
            except Exception as exc:
                skipped.append(f"{t}:{obj.path_id}:{exc}")
                try:
                    if tmp.exists():
                        tmp.unlink()
                except OSError:
                    pass
            continue

        if t in ("MonoBehaviour", "ScriptableObject") and go_export:
            owner = hier.mb_owner(obj)
            if owner is not None and hier._in(owner, target_cabs):
                continue

        exp = exporters.get_exporter(t)
        if exp is None:
            continue

        ext = hbr_extract._EXT.get(t, "")
        dst = hbr_extract.output_path_for(obj, hier, staging_dir, ext)
        cab = hbr_extract._obj_cab(obj)
        if cab and t in ("MonoBehaviour", "ScriptableObject") and (staging_dir / "_unnamed") in dst.parents:
            try:
                subassets.setdefault(cab, {})[str(obj.path_id)] = hbr_extract.subasset_entry(obj, hier)
            except Exception as exc:
                skipped.append(f"{t}:{obj.path_id}:{exc}")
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
            final = hbr_extract._place_outputs(tmp, dst, ret)
            written.append(str(final))
            counts[t] = counts.get(t, 0) + 1
            if is_shared_img:
                hbr_extract._dedup_identical_sprite(final, t, written)
            side = tmp.with_name(tmp.name + ".namemap.json")
            if side.exists():
                fside = final.with_name(final.name + ".namemap.json")
                hbr_extract._replace_with_retry(side, fside)
                written.append(str(fside))
        except Exception as exc:
            _log(f"export skipped {t} path_id={obj.path_id}: {exc}")
            skipped.append(f"{t}:{obj.path_id}:{exc}")
            try:
                if tmp.exists():
                    tmp.unlink()
            except OSError:
                pass

    for cab, entries in subassets.items():
        if entries:
            try:
                written.append(str(hbr_extract.write_map(staging_dir, cab, entries, hbr_extract._replace_with_retry)))
            except OSError as exc:
                skipped.append(f"subassets:{cab}:{exc}")

    return {
        "exported_files": written,
        "skipped_files": skipped,
        "counts": counts,
    }


def _handle_extract_text_bytes(params: dict, guard: PathGuard, cache: BoundedEnvCache) -> dict:
    bundle_paths = [guard.check(p) for p in params.get("bundle_paths", [])]
    if not bundle_paths:
        raise ValueError("extract_text_bytes requires bundle_paths")
    out_file = guard.check(params["output_path"])
    dep_fp = str(params.get("dep_fingerprint") or "")
    asset_key = params.get("asset_key")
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
        if asset_key and cp.lower() == asset_key.replace("\\", "/").lower():
            matched = True
        elif want_name and (m_name == want_name or m_name.lower() == want_name.lower()):
            matched = True
        elif not asset_key and not want_name:
            matched = True
        if matched:
            script = getattr(data, "m_Script", b"")
            raw = script.encode("utf-8", "surrogateescape") if isinstance(script, str) else bytes(script)
            out_file.parent.mkdir(parents=True, exist_ok=True)
            out_file.write_bytes(raw)
            return {
                "file_path": str(out_file),
                "name": m_name,
                "container_path": cp,
                "byte_size": len(raw),
            }
    raise LookupError("matching TextAsset not found in bundle")


def _handle_scan_bundle(params: dict, guard: PathGuard) -> dict:
    from hbrip.index_engine import scan_bundle_unitypy

    bundle_path = guard.check(params["path"])
    res = scan_bundle_unitypy(bundle_path)
    serialized_files = []
    for sf in res.serialized_files:
        serialized_files.append({
            "internal_name": sf.internal_name,
            "format_version": int(sf.format_version or 0),
            "unity_version": sf.unity_version or "",
            "target_platform": int(sf.target_platform or 0),
            "objects": [
                {
                    "path_id": str(pid),
                    "class_id": int(cid),
                    "byte_offset": max(0, int(off)),
                    "byte_size": max(0, int(sz)),
                }
                for pid, cid, off, sz in sf.objects
            ],
            "external_refs": [
                {
                    "ref_index": int(ridx),
                    "cab": cab,
                    "path": p,
                    "guid": guid,
                }
                for ridx, cab, p, guid in sf.external_refs
            ],
            "containers": [
                {
                    "container_path": cpath,
                    "target_file_ref": int(fref),
                    "target_path_id": str(pid),
                }
                for cpath, fref, pid in sf.containers
            ],
        })
    return {
        "scan": {
            "path": str(bundle_path),
            "unityfs_version": 0,
            "flags": 0,
            "serialized_files": serialized_files,
            "backend": res.backend,
            "parser_revision": res.parser_revision,
        }
    }


def main() -> int:
    warnings.simplefilter("ignore")
    guard = PathGuard()
    env_roots = os.environ.get("HBRIP_WORKER_ALLOWED_ROOTS")
    if env_roots:
        guard.set_roots([p for p in env_roots.split(os.pathsep) if p])
    cache = BoundedEnvCache(max_entries=int(os.environ.get("HBRIP_WORKER_CACHE_SIZE", "8")))

    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        req_id = None
        task_id = None
        try:
            req = json.loads(line)
            req_id = req.get("id")
            task_id = req.get("task_id")
            proto = req.get("protocol", PROTOCOL_VERSION)
            if proto != PROTOCOL_VERSION:
                _write_response(
                    _err(
                        req_id,
                        task_id,
                        "protocol_mismatch",
                        f"unsupported protocol {proto!r}, expected {PROTOCOL_VERSION!r}",
                    )
                )
                continue

            method = req.get("method")
            params = req.get("params") or {}

            if method == "hello":
                if "allowed_roots" in params and isinstance(params["allowed_roots"], list):
                    guard.set_roots([str(r) for r in params["allowed_roots"]])
                if "max_cache_entries" in params:
                    cache.max_entries = max(1, int(params["max_cache_entries"]))
                try:
                    import UnityPy
                    upy_ver = getattr(UnityPy, "__version__", "unknown")
                except Exception:
                    upy_ver = None
                _write_response(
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
                            ],
                        },
                    )
                )
            elif method == "allow_roots":
                if "allowed_roots" in params and isinstance(params["allowed_roots"], list):
                    guard.add_roots([str(r) for r in params["allowed_roots"]])
                _write_response(_ok(req_id, task_id, {"allowed_roots_count": len(guard._roots)}))
            elif method == "ping":
                _write_response(_ok(req_id, task_id, {"pong": True}))
            elif method == "clear_cache":
                cache.clear()
                _write_response(_ok(req_id, task_id, {"cleared": True}))
            elif method == "preview":
                res = _handle_preview(params, guard, cache)
                _write_response(_ok(req_id, task_id, res))
            elif method == "export":
                res = _handle_export(params, guard, cache)
                _write_response(_ok(req_id, task_id, res))
            elif method == "extract_text_bytes":
                res = _handle_extract_text_bytes(params, guard, cache)
                _write_response(_ok(req_id, task_id, res))
            elif method == "scan_bundle":
                res = _handle_scan_bundle(params, guard)
                _write_response(_ok(req_id, task_id, res))
            elif method == "shutdown":
                _write_response(_ok(req_id, task_id, {"bye": True}))
                return 0
            else:
                _write_response(_err(req_id, task_id, "invalid_argument", f"unknown method {method!r}"))
        except PermissionError as exc:
            _write_response(_err(req_id, task_id, "invalid_argument", str(exc)))
        except LookupError as exc:
            _write_response(_err(req_id, task_id, "not_found", str(exc)))
        except ValueError as exc:
            _write_response(_err(req_id, task_id, "invalid_argument", str(exc)))
        except Exception as exc:
            _log(traceback.format_exc())
            _write_response(_err(req_id, task_id, "internal", str(exc)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
