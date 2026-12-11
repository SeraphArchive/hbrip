from __future__ import annotations
import filecmp, os, pathlib, time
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
