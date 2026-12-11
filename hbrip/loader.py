from __future__ import annotations
import os
import pathlib
import re
import UnityPy
from . import config  # noqa: F401  (sets fallback version)

_CAB = re.compile(r"CAB-[0-9a-fA-F]+")


class BundleLoader:
    def __init__(self, index, dep_map=None, max_bundles=None, dep_path_resolver=None):
        self.index = index
        # Optional {bundle_filename: [dep_bundle_filename, ...]} from the
        # Addressables catalog -- a *pre-flattened* dependency closure per owner
        # bundle (see catalog.Catalog.bundle_deps). When present it gives the
        # exact closure in one hop instead of guessing via CAB externals.
        self.dep_map = dep_map or {}
        # Optional callable (dep_bundle_filename -> local_path | None) so
        # dependency closures can span installed, cached, and fetched bundles.
        self.dep_path_resolver = dep_path_resolver
        # RAM-scaled cap (resolved lazily in load_closure_env when None).
        self.max_bundles = max_bundles
        # Set True when the cap is hit with dependencies still pending -- the
        # closure is incomplete, so some hierarchy walks may break and their nodes
        # land in _unnamed. extract_bundle surfaces this in _skipped.log.
        self.closure_truncated = False

    def _cap(self, max_bundles):
        if max_bundles is not None:
            return max_bundles
        if self.max_bundles is not None:
            return self.max_bundles
        from .scheduler import plan_max_bundles
        return plan_max_bundles(None)

    def catalog_dep_paths(self, target):
        """Full paths of ``target``'s catalog dependency bundles (the flattened
        closure), resolved via ``dep_path_resolver`` when supplied or against
        the target's own directory. Empty without a dep_map or when the target
        isn't a catalog owner bundle."""
        if not self.dep_map:
            return []
        bdir = pathlib.Path(target).parent
        out = []
        for dep in self.dep_map.get(pathlib.Path(target).name, []):
            resolved = self.dep_path_resolver(dep) if self.dep_path_resolver else None
            out.append(resolved if resolved else str(bdir / dep))
        return out

    def _load_catalog_deps(self, env, target, loaded_paths, cap, exists=os.path.exists):
        """Load the target's catalog dependency bundles into ``env``. Skips
        bundles not present on disk (the catalog also lists remote/optional
        bundles). Sets ``closure_truncated`` if the cap is hit with deps pending."""
        for p in self.catalog_dep_paths(target):
            if p in loaded_paths:
                continue
            if len(loaded_paths) >= cap:
                self.closure_truncated = True
                return
            if exists(p):
                loaded_paths.add(p)
                env.load_file(p)

    def _externals(self, env):
        deps = set()
        for obj in env.objects:
            sf = obj.assets_file
            for ext in (getattr(sf, "externals", []) or []):
                p = getattr(ext, "path", "") or ""
                m = _CAB.search(p)
                if m:
                    deps.add(m.group(0))
        return deps

    def _load_deps_transitive(self, env, loaded_paths, processed_cabs, max_bundles=128):
        """Load the CAB-external dependency closure into ``env`` to a fixpoint.

        Each pass recomputes the externals of everything loaded so far; newly
        loaded bundles surface THEIR externals on the next pass, so 2nd-level
        (and deeper) dependencies are reached -- without this a hierarchy walk
        that crosses into a transitive dep hits an unresolved PPtr and the node
        drops to _unnamed. ``processed_cabs`` makes it cycle-safe; ``max_bundles``
        bounds memory for pathologically connected bundles. Hitting that cap with
        deps still pending sets ``self.closure_truncated`` (an unresolvable external
        -- one with no bundle -- is NOT truncation: it's processed and dropped).

        Does not reset ``closure_truncated`` (the caller owns that), so a catalog
        truncation set before this call is preserved.
        """
        while True:
            pending = self._externals(env) - processed_cabs
            if not pending:
                return  # closure complete
            if len(loaded_paths) >= max_bundles:
                self.closure_truncated = True  # cap reached, deps still pending
                return
            for cab in pending:
                processed_cabs.add(cab)
                dep = self.index.resolve_cab(cab)
                if dep and dep not in loaded_paths:
                    loaded_paths.add(dep)
                    env.load_file(dep)
                    if len(loaded_paths) >= max_bundles:
                        break  # re-check pending at the top (may set the flag)

    def closure_paths(self, target, max_bundles=None):
        cap = self._cap(max_bundles)
        self.closure_truncated = False
        env = UnityPy.Environment()
        env.load_file(target)
        loaded = {target}
        target_cabs = {o.assets_file.name for o in env.objects if o.assets_file}
        self._load_catalog_deps(env, target, loaded, cap)
        self._load_deps_transitive(env, loaded, set(target_cabs), cap)
        return loaded

    def load_closure_env(self, target, max_bundles=None):
        """Load the target bundle, then its dependency closure into the same
        Environment. Uses the catalog dep-map (exact, flattened) when available,
        unioned with the CAB-external transitive walk (covers non-owner targets
        and any catalog gaps). Returns (env, target_cabs) where target_cabs is the
        set of CAB names belonging to the TARGET (captured before deps load)."""
        cap = self._cap(max_bundles)
        self.closure_truncated = False
        env = UnityPy.Environment()
        env.load_file(target)
        target_cabs = {obj.assets_file.name for obj in env.objects if obj.assets_file}
        loaded = {target}
        self._load_catalog_deps(env, target, loaded, cap)
        self._load_deps_transitive(env, loaded, set(target_cabs), cap)
        return env, target_cabs

    def open(self, target):
        env = UnityPy.Environment()
        for p in self.closure_paths(target):
            env.load_file(p)
        for obj in env.objects:
            yield obj
