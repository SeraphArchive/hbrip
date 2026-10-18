import pathlib
from hbrip.index import build_index, Index
from hbrip.loader import BundleLoader


def test_closure_resolves_to_real_files(samples, tmp_path):
    db = tmp_path / "i.sqlite"
    allb = []
    for sub in ("bsmp", "census", "batch"):
        allb += sorted((samples / sub).glob("*.bundle"))
    build_index(allb, db)
    idx = Index(db)
    target = str(samples / "census" / "0ff8ce9395c1fb811a275196afa22538.bundle")
    loader = BundleLoader(idx)
    closure = loader.closure_paths(target)
    assert target in closure                                  # target always present
    assert all(pathlib.Path(p).exists() for p in closure)     # resolved deps are real files
    assert list(loader.open(target))                          # yields objects
    idx.close()
