"""Transitive dependency closure.

Previously the loader resolved only the target's DIRECT externals (one level), so
a hierarchy walk whose parent chain crossed into a 2nd-level dependency CAB hit
an unresolved PPtr and the child dropped into _unnamed. The closure must follow
externals to a fixpoint (bounded, cycle-safe).

These are unit tests over a fake env/index so no sample bundles are required;
``_externals`` reads ``obj.assets_file.externals[].path`` via the CAB regex, so
the fakes mirror that shape.
"""
from hbrip.loader import BundleLoader
import pathlib


class _Ext:
    def __init__(self, cab):
        self.path = f"archive:/{cab}/{cab}"


class _AF:
    def __init__(self, cab, externals):
        self.name = cab
        self.externals = [_Ext(c) for c in externals]


class _Obj:
    def __init__(self, af):
        self.assets_file = af


class _FakeEnv:
    """Mimics UnityPy.Environment: load_file appends that bundle's objects."""
    def __init__(self, registry):
        self._reg = registry
        self.objects = []
        self.loaded = []

    def load_file(self, path):
        self.loaded.append(path)
        self.objects.extend(self._reg.get(path, []))


class _FakeIndex:
    def __init__(self, cab2path):
        self.m = cab2path

    def resolve_cab(self, cab):
        return self.m.get(cab)


def _setup(registry, cab2path):
    loader = BundleLoader(_FakeIndex(cab2path))
    env = _FakeEnv(registry)
    return loader, env


# A.bundle(CAB-A) -> CAB-B ; B.bundle(CAB-B) -> CAB-C ; C.bundle(CAB-C) -> none
_REG = {
    "A.bundle": [_Obj(_AF("CAB-A", ["CAB-B"]))],
    "B.bundle": [_Obj(_AF("CAB-B", ["CAB-C"]))],
    "C.bundle": [_Obj(_AF("CAB-C", []))],
}
_CAB2PATH = {"CAB-A": "A.bundle", "CAB-B": "B.bundle", "CAB-C": "C.bundle"}


def test_closure_follows_second_level_dependency():
    loader, env = _setup(_REG, _CAB2PATH)
    env.load_file("A.bundle")
    loaded = {"A.bundle"}
    loader._load_deps_transitive(env, loaded, {"CAB-A"}, max_bundles=128)
    assert loaded == {"A.bundle", "B.bundle", "C.bundle"}  # C reached via B (2nd level)


def test_closure_is_cycle_safe():
    reg = {
        "A.bundle": [_Obj(_AF("CAB-A", ["CAB-B"]))],
        "B.bundle": [_Obj(_AF("CAB-B", ["CAB-A"]))],  # back-edge
    }
    loader, env = _setup(reg, {"CAB-A": "A.bundle", "CAB-B": "B.bundle"})
    env.load_file("A.bundle")
    loaded = {"A.bundle"}
    loader._load_deps_transitive(env, loaded, {"CAB-A"}, max_bundles=128)
    assert loaded == {"A.bundle", "B.bundle"}  # terminates, no infinite loop


def test_closure_respects_max_bundles_cap():
    loader, env = _setup(_REG, _CAB2PATH)
    env.load_file("A.bundle")
    loaded = {"A.bundle"}
    loader._load_deps_transitive(env, loaded, {"CAB-A"}, max_bundles=2)
    assert len(loaded) == 2  # bounded memory: stops loading once cap reached


def test_unresolvable_external_is_skipped():
    reg = {"A.bundle": [_Obj(_AF("CAB-A", ["CAB-MISSING"]))]}
    loader, env = _setup(reg, {"CAB-A": "A.bundle"})  # CAB-MISSING has no bundle
    env.load_file("A.bundle")
    loaded = {"A.bundle"}
    loader._load_deps_transitive(env, loaded, {"CAB-A"}, max_bundles=128)
    assert loaded == {"A.bundle"}  # dangling external resolves to nothing, no crash
    assert loader.closure_truncated is False  # unresolvable != truncated-by-cap


def test_closure_truncation_is_flagged():
    """Hitting the ``max_bundles`` cap with deps still pending must set
    ``closure_truncated`` so the extractor can warn. A silent cap drops hierarchy
    nodes into ``_unnamed`` with no trace of why."""
    loader, env = _setup(_REG, _CAB2PATH)
    env.load_file("A.bundle")
    loaded = {"A.bundle"}
    loader._load_deps_transitive(env, loaded, {"CAB-A"}, max_bundles=2)
    assert len(loaded) == 2
    assert loader.closure_truncated is True


def test_complete_closure_not_flagged():
    loader, env = _setup(_REG, _CAB2PATH)
    env.load_file("A.bundle")
    loaded = {"A.bundle"}
    loader._load_deps_transitive(env, loaded, {"CAB-A"}, max_bundles=128)
    assert loaded == {"A.bundle", "B.bundle", "C.bundle"}
    assert loader.closure_truncated is False


# ---- catalog dep-map exact closure ----

def test_catalog_dep_paths_resolution():
    loader = BundleLoader(_FakeIndex({}), dep_map={"t.bundle": ["a.bundle", "b.bundle"]})
    paths = loader.catalog_dep_paths(str(pathlib.PurePath("X", "sw", "t.bundle")))
    assert [pathlib.Path(p).name for p in paths] == ["a.bundle", "b.bundle"]
    assert all(pathlib.Path(p).parent.name == "sw" for p in paths)
    # no dep_map -> empty
    assert BundleLoader(_FakeIndex({})).catalog_dep_paths("x/t.bundle") == []


def test_load_catalog_deps_flattened(tmp_path):
    bdir = tmp_path / "sw"
    bdir.mkdir()
    for n in ("t.bundle", "a.bundle", "b.bundle"):
        (bdir / n).write_bytes(b"x")
    loader = BundleLoader(_FakeIndex({}), dep_map={"t.bundle": ["a.bundle", "b.bundle"]})
    env = _FakeEnv({})
    target = str(bdir / "t.bundle")
    loaded = {target}
    env.load_file(target)
    loader._load_catalog_deps(env, target, loaded, cap=128)
    assert {pathlib.Path(p).name for p in loaded} == {"t.bundle", "a.bundle", "b.bundle"}
    assert loader.closure_truncated is False


def test_load_catalog_deps_skips_bundles_not_on_disk(tmp_path):
    bdir = tmp_path / "sw"
    bdir.mkdir()
    (bdir / "t.bundle").write_bytes(b"x")
    (bdir / "a.bundle").write_bytes(b"x")
    # 'remote.bundle' is in the catalog but not on disk (remote/optional content)
    loader = BundleLoader(_FakeIndex({}), dep_map={"t.bundle": ["a.bundle", "remote.bundle"]})
    env = _FakeEnv({})
    target = str(bdir / "t.bundle")
    loaded = {target}
    loader._load_catalog_deps(env, target, loaded, cap=128)
    assert {pathlib.Path(p).name for p in loaded} == {"t.bundle", "a.bundle"}


def test_load_catalog_deps_respects_cap(tmp_path):
    bdir = tmp_path / "sw"
    bdir.mkdir()
    for n in ("t.bundle", "a.bundle", "b.bundle"):
        (bdir / n).write_bytes(b"x")
    loader = BundleLoader(_FakeIndex({}), dep_map={"t.bundle": ["a.bundle", "b.bundle"]})
    env = _FakeEnv({})
    target = str(bdir / "t.bundle")
    loaded = {target}
    loader._load_catalog_deps(env, target, loaded, cap=2)
    assert len(loaded) == 2 and loader.closure_truncated is True
