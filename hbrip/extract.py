from __future__ import annotations
import fnmatch, filecmp, os, pathlib, time
from . import config  # noqa
from .naming import output_path_for, dedupe, Hierarchy, _CAB
from . import exporters
from .exporters.gameobject import export_hierarchy
from .exporters.subassets import subasset_entry, write_map
_EXT = {"Texture2D": ".png", "Sprite": ".png", "MonoBehaviour": ".json", "ScriptableObject": ".json", "TextAsset": "", "Mesh": ".obj", "Material": ".json", "AnimationClip": ".json", "GameObject": ".hierarchy.json", "Font": ""}


def _obj_cab(obj):
    return getattr(getattr(obj, "assets_file", None), "name", None)


def _cpath(cont, obj):
    """Container path for an object, keyed by (cab, path_id). Falls back to a
    bare path_id key for legacy/plain-dict callers; the fallback never fires on a
    real (cab, path_id)-keyed map (its keys are tuples), so no cross-cab leak."""
    v = cont.get((_obj_cab(obj), obj.path_id))
    if v is None:
        v = cont.get(obj.path_id)
    return v or ""


def _container_map(env):
    """Map (cab, path_id) -> container path. Keying by (cab, path_id) -- not
    path_id alone -- stops an asset inheriting another cab's path when path_ids
    collide: path_id is unique only per file, and the transitive closure now
    loads many cabs into one env, so collisions are likely."""
    cont = {}
    for o in env.objects:
        if o.type.name != "AssetBundle":
            continue
        sf = o.assets_file
        base = getattr(sf, "name", None)
        exts = []
        for e in (getattr(sf, "externals", []) or []):
            m = _CAB.search(getattr(e, "path", "") or "")
            exts.append(m.group(0) if m else None)
        for e in o.read_typetree().get("m_Container", []):
            try:
                pptr = e[1]["asset"]
                pid = pptr["m_PathID"]
                fid = pptr.get("m_FileID", 0)
                cab = base if fid == 0 else (exts[fid - 1] if 1 <= fid <= len(exts) else None)
                if cab is not None:
                    cont[(cab, pid)] = e[0]
            except Exception:
                pass
    return cont


def _temp_path(dst: pathlib.Path) -> pathlib.Path:
    # Per-process-unique temp: two workers extracting different bundles that map
    # to the SAME output path must not share one ".part" file, or their writes /
    # os.replace race and fail with WinError 32 ("another program is using this
    # file"). The PID token gives each process its own temp; the real suffix is
    # kept LAST so exporters that branch on the path (TextAsset/Lua ".bytes",
    # masterbin table name) still see the FINAL extension, and the ".part" marker
    # stays recoverable (see exporters/text.py).
    return dst.with_name(f"{dst.stem}.part.{os.getpid()}{dst.suffix}")


def _final_base(final: pathlib.Path) -> pathlib.Path:
    """`Foo.png` -> `Foo` (strip the primary suffix) for naming sibling extras."""
    return final.with_name(final.name[: -len(final.suffix)]) if final.suffix else final


def _replace_with_retry(src, dst, attempts=10):
    """``os.replace`` with bounded backoff for the transient Windows lock errors --
    WinError 5 (ACCESS_DENIED) / 32 (SHARING_VIOLATION) -- that Defender or the
    Search indexer raise when they momentarily hold a handle to a just-written file.

    Per-CAB ``_unnamed`` bucketing removed the *logical* same-target race, but at
    full-run scale (millions of files, real-time AV) these transient locks still
    occur; without a retry each one becomes a silently skipped asset (the WinError 5
    lines in ``_skipped.log``). Non-transient ``OSError``\\s are re-raised at once so
    genuine bugs aren't masked or slowed. On non-Windows ``winerror`` is ``None`` ->
    immediate re-raise (no behaviour change)."""
    delay = 0.02
    for i in range(attempts):
        try:
            os.replace(src, dst)
            return
        except OSError as e:
            if getattr(e, "winerror", None) not in (5, 32) or i == attempts - 1:
                raise
            time.sleep(delay)
            delay = min(delay * 2, 0.4)


def _place_outputs(tmp: pathlib.Path, dst: pathlib.Path, ret) -> pathlib.Path:
    """Move the exporter's temp output(s) to their final name(s); return primary path.

    ret: None -> primary at dst.
         str  -> primary suffix override (final = dst.stem + ret).
         (primary_suffix|None, [extra_suffix, ...]) -> primary + sibling extras
            written by the exporter at str(tmp)+extra_suffix.
    """
    tmp = pathlib.Path(tmp); dst = pathlib.Path(dst)
    primary, extras = (ret, []) if not isinstance(ret, tuple) else ret
    final = dst if not primary else dst.with_name(dst.stem + primary)
    _replace_with_retry(tmp, final)
    base = _final_base(final)
    for ex in extras:
        src = tmp.with_name(tmp.name + ex)
        if src.exists():
            _replace_with_retry(src, base.with_name(base.name + ex))
    return final


def _lua_dst(dst: pathlib.Path) -> pathlib.Path:
    """Rewrite a decrypted-Lua TextAsset destination to a .lua suffix.

    ``Foo.bytes`` -> ``Foo.lua`` (replace, don't append); anything else just
    gets ``.lua`` appended.
    """
    if dst.suffix.lower() == ".bytes":
        return dst.with_suffix(".lua")
    if dst.suffix.lower() == ".lua":
        return dst
    return dst.with_name(dst.name + ".lua")


def _textasset_dst(dst: pathlib.Path, cpath: str) -> pathlib.Path:
    """Pick the on-disk name for a TextAsset from its container path.

    A ``*.bytes`` TextAsset can be one of four very different things, and only
    one of them is an XLua script:

    * ``Assets/Lua/Localize/LuaToLocaLizeBin/**`` -- MasterBin
      (``LuaToLocalizeTableList``), **not** XLua. The exporter overrides the
      suffix to ``.json``, so the name is left untouched here.
      (Note the game's own mixed casing: ``LuaToLocaLizeBin``.)
    * ``Assets/Excel/**`` master data -- MasterBin; exporter overrides to
      ``.json`` (schema-known) or ``.bin``.
    * other ``Assets/Lua/**`` -- AES-128/base64 (or already-plain) XLua
      scripts -> ``.lua``.
    * anything else (``*.vfxb.bytes``, ``*.vfxt.bytes``, ...) is **not** Lua:
      drop the ``.bytes`` TextAsset wrapper to reveal the real asset extension
      (``Foo.vfxb.bytes`` -> ``Foo.vfxb``); the exporter writes it raw.

    Matching is case-insensitive because the game ships inconsistent casing.
    """
    dst = pathlib.Path(dst)
    low = ("/" + (cpath or "").replace("\\", "/")).lower()
    if "/luatolocalizebin/" in low or "/excel/" in low:
        return dst  # exporter emits .json/.bin via a returned suffix override
    if "/assets/lua/" in low:
        return _lua_dst(dst)  # encrypted/plain XLua -> .lua
    if dst.suffix.lower() == ".bytes" and pathlib.PurePath(dst.stem).suffix:
        return dst.with_suffix("")  # non-Lua wrapper: Foo.vfxb.bytes -> Foo.vfxb
    return dst


def _sprite_texture_shared(env, cont) -> set:
    """Container paths claimed by BOTH a Sprite and a Texture2D.

    A Unity sprite import yields two objects at one container path: the source
    ``Texture2D`` (full, often power-of-2 padded) and the ``Sprite`` (the game's
    cropped/mesh-tightened view). They are usually *different* images, so we keep
    both -- the texture as ``Foo.png`` and the sprite as ``Foo.sprite.png`` -- and
    drop the sprite only when it renders byte-identically to the texture. This
    set drives that deterministic split (replacing the old order-dependent
    ``__<pathid>`` collision suffix / silent overwrite)."""
    sprites, textures = set(), set()
    for o in env.objects:
        t = o.type.name
        if t == "Sprite" or t == "Texture2D":
            cp = _cpath(cont, o)
            if cp:
                (sprites if t == "Sprite" else textures).add(cp)
    return sprites & textures


def _sprite_dst(dst: pathlib.Path) -> pathlib.Path:
    """``Foo.png`` -> ``Foo.sprite.png`` (the Sprite crop, beside its ``Foo.png``
    backing Texture2D)."""
    dst = pathlib.Path(dst)
    return dst.with_name(dst.stem + ".sprite" + dst.suffix)


def _dedup_identical_sprite(final: pathlib.Path, type_name: str, written: list) -> None:
    """Remove ``Foo.sprite.png`` when byte-identical to its ``Foo.png`` texture.

    Order-independent: invoked after either side is written, so whichever object
    lands second finds its twin and deletes the redundant sprite copy (e.g. for a
    full-frame sprite whose rect == the whole texture)."""
    final = pathlib.Path(final)
    if final.suffix.lower() != ".png":
        return  # texture fell back to .dds/.bin -> nothing to dedup against
    if type_name == "Sprite":
        if not final.name.endswith(".sprite.png"):
            return  # a deduped atlas sprite (Foo.sprite__<id>.png) -> leave it
        sprite = final
        texture = final.with_name(final.name[: -len(".sprite.png")] + ".png")
    elif type_name == "Texture2D":
        texture = final
        sprite = final.with_name(final.stem + ".sprite" + final.suffix)
    else:
        return
    try:
        if (sprite.exists() and texture.exists()
                and filecmp.cmp(sprite, texture, shallow=False)):
            sprite.unlink()
            try:
                written.remove(str(sprite))
            except ValueError:
                pass
    except OSError:
        pass


def _prune_empty_dirs(folder: pathlib.Path, stop: pathlib.Path) -> None:
    """Remove now-empty output folders left by a failed/skipped export."""
    try:
        folder = pathlib.Path(folder)
        stop = pathlib.Path(stop)
        while folder != stop and folder.is_dir() and not any(folder.iterdir()):
            folder.rmdir()
            folder = folder.parent
    except OSError:
        pass


def extract_bundle(target, db_path, out_root, types, path_glob=None, mesh_format="glb",
                   catalog_db=None, max_bundles=None, counts=None, path_set=None):
    # counts (optional out-param): {"skipped_type": {type: n}, "truncated": 0|1}.
    # Records whole TYPES that have no exporter (today they vanish silently) and
    # closure truncations, for the run report. Keeping `written` as the return
    # value leaves direct callers unaffected.
    if counts is not None:
        counts.setdefault("skipped_type", {})
        counts.setdefault("truncated", 0)
    from .index import Index
    from .loader import BundleLoader

    idx = Index(db_path, read_only=True)
    try:
        dep_map = None
        dep_path_resolver = None
        name = os.path.basename(str(target))
        # Prefer unified AssetIndexDB L0 dependency edges (spans installed/cached/fetched)
        closure_rows = idx.db.dep_closure_for_bundle_file(name)
        if closure_rows:
            dep_map = {name: [r["bundle_file"] for r in closure_rows]}
            path_by_file = {r["bundle_file"]: r["abs_path"] for r in closure_rows if r.get("abs_path")}
            dep_path_resolver = path_by_file.get
        elif catalog_db:
            from . import catalog as _catalog
            deps = _catalog.bundle_deps_for(catalog_db, name)
            if deps:
                dep_map = {name: deps}   # the target's pre-flattened catalog closure
        loader = BundleLoader(idx, dep_map=dep_map, max_bundles=max_bundles,
                              dep_path_resolver=dep_path_resolver)
        env, target_cabs = loader.load_closure_env(target)
        cont = _container_map(env)
        hier = Hierarchy(env, cont)
        shared_img = _sprite_texture_shared(env, cont)
        out_root = pathlib.Path(out_root)
        written = []
        skipped = []
        subassets = {}   # cab -> {str(path_id): entry}; flushed once per CAB below
        if getattr(loader, "closure_truncated", False):
            # The dependency closure hit its bundle cap with deps still pending, so
            # some cross-bundle hierarchy walks may be incomplete (nodes can fall to
            # _unnamed). Record it rather than letting it pass silently.
            skipped.append(("(closure)", target,
                            "dependency closure truncated at the bundle cap; some "
                            "hierarchy nodes may be incomplete or land in _unnamed"))
            if counts is not None:
                counts["truncated"] = 1
        used = set()
        def _emit(obj, dst, write_fn, post=None):
            """Write one output via temp -> atomic replace, isolating per-object
            failures into _skipped.log (one bad asset must not abort the bundle,
            nor leave an empty folder behind)."""
            dst.parent.mkdir(parents=True, exist_ok=True)
            tmp = _temp_path(dst)
            try:
                ret = write_fn(tmp)
                final = _place_outputs(tmp, dst, ret)
                written.append(str(final))
                if post:
                    post(final, tmp)
                return final
            except Exception as e:
                strays = [tmp, tmp.with_name(tmp.name + ".namemap.json")]
                strays += list(tmp.parent.glob(tmp.name + ".*"))
                for stray in strays:
                    try:
                        if stray.exists():
                            stray.unlink()
                    except OSError:
                        pass
                skipped.append((obj.type.name, _cpath(cont, obj), f"{type(e).__name__}: {e}"))
                _prune_empty_dirs(dst.parent, out_root)
                return None

        for obj in env.objects:
            tname = obj.type.name
            if types and tname not in types:
                continue
            if target_cabs and obj.assets_file and obj.assets_file.name not in target_cabs:
                continue  # don't re-export dependency-bundle assets
            cpath = _cpath(cont, obj)
            if path_glob is not None:
                if not cpath or not fnmatch.fnmatch(cpath.replace("\\", "/"), path_glob):
                    continue
            if path_set is not None and (cpath or "").replace("\\", "/") not in path_set:
                continue

            # GameObjects are consolidated: ONE file per hierarchy root, with all
            # same-bundle descendant GameObjects and their component
            # MonoBehaviours folded in (lossless). Non-root GameObjects are
            # skipped -- they live inside their root's file. This collapses the
            # 6.7M GameObject + 5.6M MonoBehaviour per-object files (almost none
            # of which have a container path) down to ~one per prefab.
            if tname == "GameObject":
                if not hier.is_tree_root(obj, target_cabs):
                    continue
                dst = dedupe(output_path_for(obj, hier, out_root, _EXT["GameObject"]), used, obj.path_id)
                _emit(obj, dst, lambda tmp, _o=obj: export_hierarchy(_o, hier, tmp, target_cabs))
                continue

            # A MonoBehaviour attached to a GameObject we export here is a
            # *component* -> folded into that GO's consolidated file, not emitted
            # standalone. A null/foreign owner means it's a ScriptableObject
            # *asset* -> keep exporting it on its own (named by m_Name/container).
            # Only fold when GameObject export is actually active: under a
            # restricted `--types` set that excludes GameObject, the owning GO's
            # file is never produced, so folding would silently drop the
            # component. In that case fall through and export it standalone.
            go_export = not types or "GameObject" in types
            if tname in ("MonoBehaviour", "ScriptableObject") and go_export:
                owner = hier.mb_owner(obj)
                if owner is not None and hier._in(owner, target_cabs):
                    continue

            fn = exporters.get_exporter(tname)
            if not fn:
                if counts is not None:
                    counts["skipped_type"][tname] = counts["skipped_type"].get(tname, 0) + 1
                continue
            ext = _EXT.get(tname, "")
            dst = output_path_for(obj, hier, out_root, ext)
            # An MB/SO that would land under _unnamed/ (no container, no prefab
            # stem) is consolidated into one per-CAB flat map keyed by path_id,
            # instead of one file each. Lossless (full typetree), DAG/cycle-safe,
            # and it kills the _unnamed MB/SO fan-out (~50% of output files).
            # Requires a CAB name to key/name the map: a degenerate object from a
            # nameless SerializedFile (cab falsy) falls through to a standalone
            # _unnamed file instead -- routing it here would later crash the whole
            # bundle in write_map -> _clean(None).
            cab = _obj_cab(obj)
            if cab and tname in ("MonoBehaviour", "ScriptableObject") and (out_root / "_unnamed") in dst.parents:
                try:
                    subassets.setdefault(cab, {})[str(obj.path_id)] = subasset_entry(obj, hier)
                except Exception as e:
                    skipped.append((tname, cpath, f"{type(e).__name__}: {e}"))
                continue
            if tname == "TextAsset":
                dst = _textasset_dst(dst, cpath)
            # A Sprite that shares its container path with its source Texture2D is
            # written as Foo.sprite.png (the texture keeps Foo.png); identical
            # copies are pruned after writing.
            is_shared_img = tname in ("Sprite", "Texture2D") and cpath in shared_img
            if tname == "Sprite" and is_shared_img:
                dst = _sprite_dst(dst)
            dst = dedupe(dst, used, obj.path_id)

            def _post(final, tmp, _is=is_shared_img, _tn=tname):
                if _is:
                    _dedup_identical_sprite(final, _tn, written)
                # Exporters may drop a sidecar next to their output (e.g. the Lua
                # deobfuscator's <name>.lua.namemap.json), written next to the
                # temp path; move it to the final name too.
                side = tmp.with_name(tmp.name + ".namemap.json")
                if side.exists():
                    fside = final.with_name(final.name + ".namemap.json")
                    _replace_with_retry(side, fside)
                    written.append(str(fside))

            if tname == "Mesh":
                _emit(obj, dst, lambda tmp, _o=obj, _fn=fn, _mf=mesh_format: _fn(_o, tmp, _mf), post=_post)
            else:
                _emit(obj, dst, lambda tmp, _o=obj, _fn=fn: _fn(_o, tmp), post=_post)
        for cab, entries in subassets.items():
            if not entries:
                continue
            try:
                written.append(str(write_map(out_root, cab, entries, _replace_with_retry)))
            except OSError as e:
                skipped.append(("(subassets)", cab, f"{type(e).__name__}: {e}"))
        if skipped:
            try:
                with open(out_root / "_skipped.log", "a", encoding="utf-8") as fh:
                    for t, p, e in skipped:
                        fh.write(f"{t}\t{p}\t{e}\n")
            except OSError:
                pass
        return written
    finally:
        idx.close()
