from __future__ import annotations

import hashlib
import pathlib
import re

_INVALID = '<>:"|?*'
_CAB = re.compile(r"CAB-[0-9a-fA-F]+")
_MISS = object()
_RESERVED = {"CON", "PRN", "AUX", "NUL",
             *(f"COM{i}" for i in range(1, 10)),
             *(f"LPT{i}" for i in range(1, 10))}
# NTFS caps a path *component* at 255 UTF-16 units; stay well under so the
# ".part.<pid>" temp marker (extract._temp_path) and exporter suffix still fit.
_MAX_SEG = 180


def _clean(part: str) -> str:
    """Make one path *segment* (a GameObject/class/asset-path name) safe on
    Windows/NTFS:

    * replace chars illegal in a filename, path separators (so one node name
      can't fan out into directories), and control chars;
    * strip leading spaces and trailing spaces/dots -- Windows silently drops
      these from a component, desyncing the dir it creates from the path it then
      writes into (the ``FileNotFoundError``/``OSError 22`` skips);
    * cap the length with a stable content hash so a 400-char ``(Clone)`` chain
      can't blow past the component limit (and two different long names can't
      collapse onto one file);
    * escape reserved device names (CON, NUL, COM1...).
    """
    s = "".join("_" if (c in _INVALID or c in "/\\" or ord(c) < 32) else c for c in part)
    s = s.lstrip(" ").rstrip(" .")
    if len(s) > _MAX_SEG:
        h = hashlib.blake2b(part.encode("utf-8", "surrogatepass"), digest_size=4).hexdigest()
        s = s[: _MAX_SEG - 9] + "~" + h  # body + '~' + 8 hex == _MAX_SEG (so re-cleaning is a no-op)
    if not s:
        return "_"
    if s.split(".", 1)[0].upper() in _RESERVED:
        s = "_" + s
    return s


# Asset-path parts (already split by PurePosixPath) and single name segments now
# share one rule -- killing separators in an already-split part is a harmless
# no-op, and both need the same Windows-safety treatment.
_sanitize = _clean
_seg = _clean


class Hierarchy:
    """Per-bundle index over a loaded closure ``Environment`` that reconstructs
    Unity sub-asset paths for objects absent from ``m_Container``.

    Only the *root* asset of a prefab/scene appears in ``m_Container``; every
    hierarchy child GameObject and every attached component is omitted. We
    rebuild their names by walking ``Transform.m_Father`` up to a
    container-rooted ancestor (GameObjects) or via ``m_GameObject`` + the
    ``m_Script`` MonoScript class name (MonoBehaviours).
    """

    def __init__(self, env, container):
        self.container = container
        self._by_file = {}     # file_name -> {path_id: obj}
        self._ext = {}         # file_name -> [external CAB name | None, ...] (1-based via m_FileID)
        for o in env.objects:
            sf = getattr(o, "assets_file", None)
            if sf is None or not getattr(sf, "name", None):
                continue
            self._by_file.setdefault(sf.name, {})[o.path_id] = o
            if sf.name not in self._ext:
                exts = []
                for e in (getattr(sf, "externals", []) or []):
                    m = _CAB.search(getattr(e, "path", "") or "")
                    exts.append(m.group(0) if m else None)
                self._ext[sf.name] = exts
        self._tt = {}          # (file, path_id) -> typetree cache
        self._stem = {}        # (file, path_id) -> PurePosixPath | None

    def _tree(self, obj):
        k = (obj.assets_file.name, obj.path_id)
        t = self._tt.get(k, _MISS)
        if t is _MISS:
            try:
                t = obj.read_typetree()
            except Exception:
                t = {}
            self._tt[k] = t
        return t

    def resolve(self, obj, pptr):
        """Resolve a PPtr dict reached from ``obj``'s SerializedFile, following
        ``m_FileID`` through that file's externals (1-based). Returns the target
        object or ``None`` (null pointer / unresolved external)."""
        if not isinstance(pptr, dict):
            return None
        pid = pptr.get("m_PathID")
        if not pid:
            return None
        fid = pptr.get("m_FileID", 0)
        fname = obj.assets_file.name
        if fid == 0:
            return self._by_file.get(fname, {}).get(pid)
        exts = self._ext.get(fname, [])
        if 1 <= fid <= len(exts):
            return self._by_file.get(exts[fid - 1], {}).get(pid)
        return None

    def _go_transform(self, go):
        for c in self._tree(go).get("m_Component", []):
            cp = c.get("component") if isinstance(c, dict) else None
            if cp is None and isinstance(c, dict):
                cp = c  # some versions store the PPtr directly
            r = self.resolve(go, cp)
            if r is not None and r.type.name in ("Transform", "RectTransform"):
                return r
        return None

    def _transform_go(self, tr):
        return self.resolve(tr, self._tree(tr).get("m_GameObject"))

    def _father_go(self, go):
        """The parent GameObject via Transform.m_Father, or None for a root /
        unresolved (cross-closure) father."""
        tr = self._go_transform(go)
        if tr is None:
            return None
        father_tr = self.resolve(tr, self._tree(tr).get("m_Father"))
        return self._transform_go(father_tr) if father_tr is not None else None

    def _in(self, obj, cabs):
        return cabs is None or getattr(getattr(obj, "assets_file", None), "name", None) in cabs

    def is_tree_root(self, go, target_cabs=None):
        """True when ``go`` heads a hierarchy *within this bundle*: its father is
        null/unresolved, or lives in a different bundle (so the father owns its
        own consolidated tree). Partitions the bundle's GameObjects into a forest
        where every node is emitted exactly once."""
        father = self._father_go(go)
        return father is None or not self._in(father, target_cabs)

    def child_gos(self, go, target_cabs=None):
        """Direct child GameObjects (via Transform.m_Children), restricted to
        ``target_cabs`` so a nested-prefab child living in a dependency isn't
        duplicated here -- it's emitted by its own bundle."""
        tr = self._go_transform(go)
        if tr is None:
            return []
        out = []
        for ch in self._tree(tr).get("m_Children", []) or []:
            ctr = self.resolve(tr, ch)
            cgo = self._transform_go(ctr) if ctr is not None else None
            if cgo is not None and self._in(cgo, target_cabs):
                out.append(cgo)
        return out

    def mb_owner(self, mb):
        """The GameObject a MonoBehaviour is attached to (a *component*), or None
        when m_GameObject is null/unresolved (a ScriptableObject *asset*)."""
        return self.resolve(mb, self._tree(mb).get("m_GameObject"))

    def class_name(self, mono):
        """Public alias: the MonoScript class of a MonoBehaviour, or None."""
        return self._class_name(mono)

    def go_stem(self, go):
        """The extension-less output path for a GameObject, anchored at its
        prefab's container path: a container-rooted GO returns its container
        path; a child returns ``<parent stem>/<name>``. ``None`` when no rooted
        ancestor exists (orphan / root lives outside the loaded closure)."""
        k = (go.assets_file.name, go.path_id)
        cached = self._stem.get(k, _MISS)
        if cached is not _MISS:
            return cached
        self._stem[k] = None  # cycle guard
        cont = _container_get(self.container, go)
        if cont:
            res = pathlib.PurePosixPath(cont)
            self._stem[k] = res
            return res
        tr = self._go_transform(go)
        father = self.resolve(tr, self._tree(tr).get("m_Father")) if tr is not None else None
        parent_go = self._transform_go(father) if father is not None else None
        parent_stem = self.go_stem(parent_go) if parent_go is not None else None
        if parent_stem is None:
            return None
        name = _seg(self._tree(go).get("m_Name") or "")
        res = parent_stem / name if name else None
        self._stem[k] = res
        return res

    def _class_name(self, mono):
        ms = self.resolve(mono, self._tree(mono).get("m_Script"))
        if ms is None:
            return None
        nm = self._tree(ms).get("m_ClassName")
        return _seg(nm) if nm else None

    def subasset_path(self, obj):
        """Extension-less output path for a non-``m_Container`` object, or
        ``None`` to leave it in ``_unnamed``."""
        t = obj.type.name
        if t == "GameObject":
            return self.go_stem(obj)
        if t in ("MonoBehaviour", "ScriptableObject"):
            go = self.resolve(obj, self._tree(obj).get("m_GameObject"))
            stem = self.go_stem(go) if go is not None else None
            if stem is None:
                return None
            cls = self._class_name(obj) or t
            return stem.with_name(stem.name + "." + cls)
        return None

    def fallback_name(self, obj):
        """Filename stem for the ``_unnamed/<type>/`` bucket: the object's own
        ``m_Name`` when present (readable, e.g. an orphan ScriptableObject or
        Material), otherwise the raw ``path_id``."""
        nm = self._tree(obj).get("m_Name")
        return _seg(nm) if nm else str(obj.path_id)


def _apply(out_root, rel: "pathlib.PurePosixPath", ext: str):
    parts = [_sanitize(p) for p in rel.parts]
    dst = out_root.joinpath(*parts)
    if dst.suffix.lower() != ext.lower():
        dst = dst.with_name(dst.name + ext)
    return dst


def _container_get(container, obj):
    """Container path for an object. Real maps are keyed by ``(cab, path_id)``
    (path_id is unique only per file); fall back to a bare ``path_id`` key for
    legacy/plain-dict callers. The bare fallback never fires on a real
    ``(cab, path_id)``-keyed map (its keys are tuples), so it can't reintroduce
    the cross-cab collision."""
    cab = getattr(getattr(obj, "assets_file", None), "name", None)
    v = container.get((cab, obj.path_id))
    if v is None:
        v = container.get(obj.path_id)
    return v


def output_path_for(obj, ctx, out_root, ext):
    """Map an object to its output path. ``ctx`` is either a plain ``{path_id:
    container_path}`` dict (container-only naming, no hierarchy) or a
    :class:`Hierarchy` (also reconstructs prefab sub-asset paths)."""
    out_root = pathlib.Path(out_root)
    container = ctx.container if isinstance(ctx, Hierarchy) else ctx
    apath = _container_get(container, obj) if isinstance(ctx, Hierarchy) else container.get(obj.path_id)
    if apath:
        return _apply(out_root, pathlib.PurePosixPath(apath), ext)
    if isinstance(ctx, Hierarchy):
        sub = ctx.subasset_path(obj)
        if sub is not None:
            return _apply(out_root, sub, ext)
        stem = ctx.fallback_name(obj)
        # Qualify the _unnamed bucket by source CAB. path_id is only unique
        # *per file* (13.0M distinct path_ids vs 29.26M distinct (cab, path_id)
        # across the catalog), so two worker processes extracting different
        # bundles that each hold a "Back" GameObject would otherwise race to
        # os.replace onto one _unnamed/<type>/Back path (the WinError 5 skips).
        cab = getattr(getattr(obj, "assets_file", None), "name", None)
        if cab:
            return out_root / "_unnamed" / obj.type.name / _clean(cab) / f"{stem}{ext}"
        return out_root / "_unnamed" / obj.type.name / f"{stem}{ext}"
    stem = str(obj.path_id)
    return out_root / "_unnamed" / obj.type.name / f"{stem}{ext}"


def dedupe(dst, used: set, path_id) -> "pathlib.Path":
    import pathlib
    dst = pathlib.Path(dst)
    key = str(dst).lower()
    if key not in used:
        used.add(key); return dst
    alt = dst.with_name(f"{dst.stem}__{path_id}{dst.suffix}")
    used.add(str(alt).lower()); return alt
