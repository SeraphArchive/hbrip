from hbrip_worker import exporters
from tests.conftest import export_bundle_via_worker


def test_path_glob_filters_assets_within_bundle(samples, tmp_path):
    """--path must filter assets WITHIN a selected bundle by container path.

    784ee70...bundle holds assets under Assets/Contents/Image/Background/31ARoom/...
    With path_glob='*31ARoom*' only those assets should be written; nothing
    outside that path prefix should land on disk.
    """
    src = samples / "bsmp"
    bundle_name = "784ee7029c83bcff81045c9236c30f74.bundle"
    target = str(src / bundle_name)
    out = tmp_path / "out"
    export_bundle_via_worker(
        target, out, types=set(exporters.supported_types()), path_glob="*31ARoom*"
    )

    files = [p for p in out.rglob("*") if p.is_file()]
    assert files, "expected at least one matching asset to be written"
    assert any("31ARoom" in str(p) for p in files), "no 31ARoom asset written"
    # Nothing outside the matched path prefix may be written.
    for p in files:
        assert "31ARoom" in str(p), f"asset outside path_glob written: {p}"


def test_path_set_filters_by_container(samples, tmp_path):
    """path_set must restrict output to objects whose container path is in the set.

    Same bundle as above; with a single prefab path in path_set, only that
    prefab's output is written and no sibling prefab leaks through."""
    src = samples / "bsmp"
    target = str(src / "784ee7029c83bcff81045c9236c30f74.bundle")
    out = tmp_path / "out"
    keep = "Assets/Contents/Image/Background/31ARoom/31ARoom_Noon.prefab"

    export_bundle_via_worker(
        target, out, types=set(exporters.supported_types()), path_set={keep}
    )

    files = [p for p in out.rglob("*") if p.is_file()]
    assert files, "expected the kept prefab to be written"
    assert all("31ARoom_Noon" in str(p) for p in files), \
        f"asset outside path_set written: {[str(p) for p in files]}"
    assert not any("31ARoom_Evening" in str(p) for p in files)
