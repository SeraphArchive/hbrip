"""Tests for the opt-in, versioned declared bundle-dependency projection.

Each case builds a synthetic catalog.bin with the catalog fixture builder in
:mod:`tests.test_catalog_locations`, reads it back through the real parser, and
checks that the projection reports each location's own declared dependency edges
without aggregating by owner, inferring across locations, or loading any bundle.
Synthetic inputs only; no game data is read.
"""
import json
import struct

import pytest

from tests.test_catalog_locations import _Builder, _read


def _project(cat, tmp_path, name="deps.json"):
    from hbrip.catalog_dependencies import write_dependencies
    dst = tmp_path / name
    write_dependencies(cat, dst)
    return json.loads(dst.read_text(encoding="utf-8"))


def _by_key(doc):
    return {json.dumps(r["key"], sort_keys=True): r for r in doc["resources"]}


def _string_key(value):
    return json.dumps({"kind": "string", "value": value}, sort_keys=True)


def _edges(record):
    """The location's edges without their ordinals, for order comparisons."""
    return [(e["kind"], e.get("bundle", e.get("reason")))
            for e in record["dependencies"]]


def test_format_marker_and_measured_digest(tmp_path):
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_x", "bundle_x")
    loc = b.asset("Assets/A.prefab", "0#/0", owner)
    cat = _read(tmp_path, b.finish([("Assets/A.prefab", [loc])]))

    doc = _project(cat, tmp_path)
    assert doc["format"] == "hbrip.catalog.bundle-dependencies"
    assert doc["version"] == 1
    assert doc["catalog"]["locatorId"] == "catalog"
    assert doc["catalog"]["buildResultHash"] == "buildhash"
    import hashlib
    assert doc["catalog"]["sha256"] == hashlib.sha256(
        (tmp_path / "catalog.bin").read_bytes()).hexdigest()
    assert doc["catalog"]["sha256Basis"] == "catalog.bin bytes parsed"
    assert doc["catalog"]["keyCount"] == 1
    assert doc["catalog"]["locationCount"] == 1


def test_projection_refuses_unmeasured_digest(tmp_path):
    from hbrip.catalog import Catalog
    from hbrip.catalog_dependencies import write_dependencies
    cat = Catalog("catalog", "hash", {})  # no parsed bytes -> no digest
    dst = tmp_path / "deps.json"
    with pytest.raises(ValueError, match="digest of the parsed bytes"):
        write_dependencies(cat, dst)
    assert not dst.exists()


def test_two_locations_share_owner_with_different_ordered_dependencies(tmp_path):
    """Two asset locations belonging to one bundle but declaring different,
    differently ordered dependency edges must stay distinct records with their
    own order. Aggregating by owner would merge them."""
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_owner", "bundle_owner")
    dep_b = b.bundle("{CAB-b}/bundle_b", "bundle_b")
    dep_c = b.bundle("{CAB-c}/bundle_c", "bundle_c")

    def asset_deps(primary, internal, deps):
        pk = b.s(primary)
        iid = b.s(internal)
        pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
        type_off = b.type_rec("UnityEngine.GameObject")
        return b.raw(struct.pack(
            "<IIIIiII", pk, iid, pid, b.u32arr(deps), 0, 0xFFFFFFFF, type_off))

    first = asset_deps("Assets/First.prefab", "0#/1", [owner, dep_b, dep_c])
    second = asset_deps("Assets/Second.prefab", "0#/2", [owner, dep_c])
    cat = _read(tmp_path, b.finish([
        ("Assets/First.prefab", [first]),
        ("Assets/Second.prefab", [second]),
    ]))

    doc = _project(cat, tmp_path)
    keys = _by_key(doc)
    rec_first = keys[_string_key("Assets/First.prefab")]["locations"][0]
    rec_second = keys[_string_key("Assets/Second.prefab")]["locations"][0]

    # Different list lengths and orders, not a merged set.
    assert _edges(rec_first) == [
        ("bundle", "bundle_owner"), ("bundle", "bundle_b"), ("bundle", "bundle_c")]
    assert _edges(rec_second) == [("bundle", "bundle_owner"), ("bundle", "bundle_c")]
    # Both report the same owner, but each keeps its own remaining edges.
    assert rec_first["owner"] == rec_second["owner"] == "bundle_owner"
    assert rec_first["ownerSource"] == rec_second["ownerSource"] == "dependency"
    assert rec_first["ownerOrdinal"] == rec_second["ownerOrdinal"] == 0
    assert [e["ordinal"] for e in rec_first["dependencies"]] == [0, 1, 2]
    assert [e["ordinal"] for e in rec_second["dependencies"]] == [0, 1]
    # "Owner plus remaining filenames" is readable without filtering the edges.
    assert rec_first["remainingDependencies"] == ["bundle_b", "bundle_c"]
    assert rec_second["remainingDependencies"] == ["bundle_c"]


def test_one_key_two_locations_share_owner_but_not_dependencies(tmp_path):
    """Two locations of the same key with the same owning bundle but different
    dependency lists are reported as two locations, each with its own ordinal
    and ordered edges. A projection keyed on owner would collapse them."""
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_shared", "bundle_shared")
    dep_b = b.bundle("{CAB-b}/bundle_b", "bundle_b")
    dep_c = b.bundle("{CAB-c}/bundle_c", "bundle_c")

    def asset_deps(internal, deps):
        pk = b.s("Assets/Multi.prefab")
        iid = b.s(internal)
        pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
        type_off = b.type_rec("UnityEngine.GameObject")
        return b.raw(struct.pack(
            "<IIIIiII", pk, iid, pid, b.u32arr(deps), 0, 0xFFFFFFFF, type_off))

    first = asset_deps("0#/x", [owner, dep_c, dep_b])
    second = asset_deps("0#/y", [owner, dep_b])
    cat = _read(tmp_path, b.finish([("Assets/Multi.prefab", [first, second])]))

    doc = _project(cat, tmp_path)
    locations = doc["resources"][0]["locations"]
    assert len(locations) == 2
    assert [loc["ordinal"] for loc in locations] == [0, 1]
    assert [loc["owner"] for loc in locations] == ["bundle_shared", "bundle_shared"]
    assert _edges(locations[0]) == [
        ("bundle", "bundle_shared"), ("bundle", "bundle_c"), ("bundle", "bundle_b")]
    assert _edges(locations[1]) == [("bundle", "bundle_shared"), ("bundle", "bundle_b")]
    assert locations[0]["remainingDependencies"] == ["bundle_c", "bundle_b"]
    assert locations[1]["remainingDependencies"] == ["bundle_b"]


def test_bundle_location_owner_is_itself(tmp_path):
    """A bundle-keyed location has no dependency edge, so its owner comes from
    its own recorded bundle name and the edge list stays empty but complete."""
    b = _Builder()
    bundle = b.bundle("{CAB-self}/bundle_self", "bundle_self")
    cat = _read(tmp_path, b.finish([("bundle_self", [bundle])]))

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["owner"] == "bundle_self"
    assert loc["ownerSource"] == "self-bundle"
    assert loc["ownerOrdinal"] is None
    assert loc["remainingDependencies"] == []
    assert loc["dependencies"] == []
    assert loc["dependenciesComplete"] is True


def test_asset_with_one_bundle_dependency_is_owner_only(tmp_path):
    """The simplest positive case: one named dependency, which is the owner and
    leaves nothing in the remaining list, with no unknown edges."""
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_only", "bundle_only")
    asset = b.asset("Assets/Only.prefab", "0#/1", owner)
    cat = _read(tmp_path, b.finish([("Assets/Only.prefab", [asset])]))

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["owner"] == "bundle_only"
    assert loc["ownerSource"] == "dependency"
    assert loc["ownerOrdinal"] == 0
    assert loc["remainingDependencies"] == []
    assert loc["dependencies"] == [
        {"ordinal": 0, "kind": "bundle", "bundle": "bundle_only"}]
    assert loc["dependenciesComplete"] is True


def test_bundle_location_with_non_bundle_dependency_keeps_self_owner(tmp_path):
    """A bundle location that also declares a non-bundle dependency has no
    owning *edge*: the owner is still its own bundle, while the unknown edge is
    reported and marks the list incomplete."""
    b = _Builder()
    scene = b.location(
        "Assets/Scene5.unity", "0#/s5",
        "UnityEngine.ResourceManagement.ResourceProviders.SceneProvider",
        type_cls="UnityEngine.SceneManagement.Scene")
    abro = b.abro("bundle_with_scene")
    bundle = b.location(
        "bundle_with_scene", "{CAB-self}/bundle_with_scene",
        "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleProvider",
        deps_off=b.u32arr([scene]), data_off=abro)
    cat = _read(tmp_path, b.finish([("bundle_with_scene", [bundle])]))

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["owner"] == "bundle_with_scene"
    assert loc["ownerSource"] == "self-bundle"
    assert loc["ownerOrdinal"] is None
    assert loc["remainingDependencies"] == []
    assert loc["dependencies"] == [
        {"ordinal": 0, "kind": "unknown", "reason": "not-a-bundle-location"}]
    assert loc["dependenciesComplete"] is False


def test_asset_location_without_dependencies_is_complete_and_ownerless(tmp_path):
    b = _Builder()
    asset = b.asset("Assets/Loose.prefab", "0#/9", owner_off=None)
    cat = _read(tmp_path, b.finish([("Assets/Loose.prefab", [asset])]))

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["owner"] is None
    assert loc["ownerSource"] is None
    assert loc["remainingDependencies"] == []
    assert loc["dependencies"] == []
    assert loc["dependenciesComplete"] is True


def test_remaining_dependencies_ignore_unknown_edges_but_report_them(tmp_path):
    """The remaining view never invents a filename for an unknown edge, and an
    unknown edge is still reported separately, so the two cannot disagree."""
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_ok", "bundle_ok")
    dep = b.bundle("{CAB-dep}/bundle_dep", "bundle_dep")
    unresolved = b.location(
        "primary", "",
        "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleProvider")
    scene = b.location(
        "Assets/Scene3.unity", "0#/s3",
        "UnityEngine.ResourceManagement.ResourceProviders.SceneProvider",
        type_cls="UnityEngine.SceneManagement.Scene")
    pk = b.s("Assets/Mixed.prefab")
    iid = b.s("0#/m")
    pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
    type_off = b.type_rec("UnityEngine.GameObject")
    asset = b.raw(struct.pack("<IIIIiII", pk, iid, pid,
                              b.u32arr([owner, unresolved, dep, scene]),
                              0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("Assets/Mixed.prefab", [asset])]))

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["owner"] == "bundle_ok"
    assert loc["remainingDependencies"] == ["bundle_dep"]
    assert loc["dependenciesComplete"] is False
    assert loc["dependencies"] == [
        {"ordinal": 0, "kind": "bundle", "bundle": "bundle_ok"},
        {"ordinal": 1, "kind": "unknown", "reason": "bundle-filename-unresolved"},
        {"ordinal": 2, "kind": "bundle", "bundle": "bundle_dep"},
        {"ordinal": 3, "kind": "unknown", "reason": "not-a-bundle-location"},
    ]
    # The remaining view is exactly the named edges minus the owner edge; it
    # cannot gain or lose an entry relative to the edge list it summarises.
    named_minus_owner = [e["bundle"] for e in loc["dependencies"]
                         if e["kind"] == "bundle" and e["ordinal"] != loc["ownerOrdinal"]]
    assert loc["remainingDependencies"] == named_minus_owner


def test_unresolved_edge_is_explicit_unknown_not_dropped(tmp_path):
    """A declared dependency whose bundle filename cannot be recovered must
    remain visible. Dropping it would leave an empty list that reads as a
    complete "no dependencies" declaration."""
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_ok", "bundle_ok")
    # A bundle location whose provider marks it as a bundle but whose InternalId
    # is empty and which records no ABRO data: _bundle_file yields None for it.
    empty_bundle = b.location(
        "primary", "",
        "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleProvider")
    pk = b.s("Assets/Partial.prefab")
    iid = b.s("0#/p")
    pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
    type_off = b.type_rec("UnityEngine.GameObject")
    asset = b.raw(struct.pack("<IIIIiII", pk, iid, pid,
                              b.u32arr([owner, empty_bundle]), 0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("Assets/Partial.prefab", [asset])]))

    from hbrip.catalog import _bundle_file
    locs = cat.resources["Assets/Partial.prefab"]
    assert _bundle_file(locs[0].dependencies[1]) is None  # the edge is unnamed

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["dependencies"] == [
        {"ordinal": 0, "kind": "bundle", "bundle": "bundle_ok"},
        {"ordinal": 1, "kind": "unknown", "reason": "bundle-filename-unresolved"},
    ]
    assert loc["dependenciesComplete"] is False
    assert loc["owner"] == "bundle_ok"  # owner still comes from the first named edge
    assert loc["ownerOrdinal"] == 0


def test_owner_ordinal_tracks_position_not_first_dependency(tmp_path):
    """A non-bundle dependency before the owning bundle must not be reported as
    the owner edge: ownerOrdinal points at the first named bundle edge."""
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_late", "bundle_late")
    dep = b.bundle("{CAB-dep}/bundle_extra", "bundle_extra")
    scene = b.location(
        "Assets/Scene4.unity", "0#/s4",
        "UnityEngine.ResourceManagement.ResourceProviders.SceneProvider",
        type_cls="UnityEngine.SceneManagement.Scene")
    pk = b.s("Assets/Late.prefab")
    iid = b.s("0#/l")
    pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
    type_off = b.type_rec("UnityEngine.GameObject")
    asset = b.raw(struct.pack("<IIIIiII", pk, iid, pid,
                              b.u32arr([scene, owner, dep]), 0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("Assets/Late.prefab", [asset])]))

    from hbrip.catalog import owner_bundle
    locs = cat.resources["Assets/Late.prefab"]
    assert owner_bundle(locs[0]) == "bundle_late"

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["owner"] == "bundle_late"
    assert loc["ownerSource"] == "dependency"
    assert loc["ownerOrdinal"] == 1
    assert loc["remainingDependencies"] == ["bundle_extra"]
    assert loc["dependenciesComplete"] is False


def test_non_bundle_edge_is_explicit_unknown(tmp_path):
    """A declared dependency that is not a bundle location at all is reported
    as its own kind of unknown, and still does not become an empty list."""
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_main", "bundle_main")
    scene = b.location(
        "Assets/Scene.unity", "0#/s",
        "UnityEngine.ResourceManagement.ResourceProviders.SceneProvider",
        type_cls="UnityEngine.SceneManagement.Scene")
    pk = b.s("Assets/Holder.prefab")
    iid = b.s("0#/h")
    pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
    type_off = b.type_rec("UnityEngine.GameObject")
    asset = b.raw(struct.pack("<IIIIiII", pk, iid, pid,
                              b.u32arr([owner, scene]), 0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("Assets/Holder.prefab", [asset])]))

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["dependencies"] == [
        {"ordinal": 0, "kind": "bundle", "bundle": "bundle_main"},
        {"ordinal": 1, "kind": "unknown", "reason": "not-a-bundle-location"},
    ]
    assert loc["dependenciesComplete"] is False


def test_non_bundle_only_location_has_unknown_edge_and_no_owner(tmp_path):
    """A location declaring only a non-bundle dependency has unknown edges but
    no owner; the two facts are reported independently."""
    b = _Builder()
    scene = b.location(
        "Assets/Scene2.unity", "0#/s2",
        "UnityEngine.ResourceManagement.ResourceProviders.SceneProvider",
        type_cls="UnityEngine.SceneManagement.Scene")
    pk = b.s("Assets/OnlyScene.prefab")
    iid = b.s("0#/o")
    pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
    type_off = b.type_rec("UnityEngine.GameObject")
    asset = b.raw(struct.pack("<IIIIiII", pk, iid, pid,
                              b.u32arr([scene]), 0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("Assets/OnlyScene.prefab", [asset])]))

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["owner"] is None
    assert loc["ownerSource"] is None
    assert loc["dependenciesComplete"] is False
    assert loc["dependencies"][0]["reason"] == "not-a-bundle-location"


def test_repeated_edge_is_kept_as_declared(tmp_path):
    """The declared edge list is not deduplicated; two identical dependency
    entries stay two entries with distinct ordinals."""
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_rep", "bundle_rep")
    pk = b.s("Assets/Rep.prefab")
    iid = b.s("0#/r")
    pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
    type_off = b.type_rec("UnityEngine.GameObject")
    asset = b.raw(struct.pack("<IIIIiII", pk, iid, pid,
                              b.u32arr([owner, owner]), 0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("Assets/Rep.prefab", [asset])]))

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert _edges(loc) == [("bundle", "bundle_rep"), ("bundle", "bundle_rep")]
    assert [e["ordinal"] for e in loc["dependencies"]] == [0, 1]
    # The owner ordinal is the first edge; the repeated edge stays visible.
    assert loc["ownerOrdinal"] == 0
    assert loc["remainingDependencies"] == ["bundle_rep"]


def test_competing_locations_keep_their_own_ordinals_and_edges(tmp_path):
    """One key with two locations must report each location's ordinal and its
    own dependency list; no neighbour's edges are borrowed."""
    b = _Builder()
    owner_a = b.bundle("{CAB-a}/bundle_a", "bundle_a")
    owner_b = b.bundle("{CAB-b}/bundle_b", "bundle_b")
    dep_c = b.bundle("{CAB-c}/bundle_c", "bundle_c")
    loc_a = b.asset("Assets/Dup.prefab", "0#/a", owner_a)
    pk = b.s("Assets/Dup.prefab")
    iid = b.s("0#/b")
    pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.SceneProvider")
    type_off = b.type_rec("UnityEngine.SceneManagement.Scene")
    loc_b = b.raw(struct.pack("<IIIIiII", pk, iid, pid,
                              b.u32arr([owner_b, dep_c]), 0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("Assets/Dup.prefab", [loc_a, loc_b])]))

    doc = _project(cat, tmp_path)
    locations = doc["resources"][0]["locations"]
    assert [loc["ordinal"] for loc in locations] == [0, 1]
    assert _edges(locations[0]) == [("bundle", "bundle_a")]
    assert _edges(locations[1]) == [("bundle", "bundle_b"), ("bundle", "bundle_c")]
    assert locations[1]["owner"] == "bundle_b"
    assert locations[0]["remainingDependencies"] == []
    assert locations[1]["remainingDependencies"] == ["bundle_c"]


def test_key_types_are_tagged_like_resource_locations(tmp_path):
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_k", "bundle_k")
    cat = _read(tmp_path, b.finish([(None, [b.asset("p", "0#/n", owner)])]))
    doc = _project(cat, tmp_path)
    assert doc["resources"][0]["key"] == {"kind": "null", "value": None}


def test_projection_is_deterministic(tmp_path):
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_det", "bundle_det")
    dep = b.bundle("{CAB-dep}/bundle_dep", "bundle_dep")
    pk = b.s("Assets/Det.prefab")
    iid = b.s("0#/d")
    pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
    type_off = b.type_rec("UnityEngine.GameObject")
    asset = b.raw(struct.pack("<IIIIiII", pk, iid, pid,
                              b.u32arr([owner, dep]), 0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("Assets/Det.prefab", [asset])]))

    from hbrip.catalog_dependencies import write_dependencies
    first = tmp_path / "one.json"
    second = tmp_path / "two.json"
    write_dependencies(cat, first)
    write_dependencies(cat, second)
    assert first.read_bytes() == second.read_bytes()


def test_cli_opt_in_only(tmp_path):
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_o", "bundle_o")
    (aa / "catalog.bin").write_bytes(
        b.finish([("Assets/C.prefab", [b.asset("Assets/C.prefab", "0#/c", owner)])]))

    out = tmp_path / "out"
    assert main(["catalog", "--aa", str(aa), "--out", str(out)]) == 0
    assert not (out / "catalog" / "bundle_dependencies.json").exists()
    assert not (out / "catalog" / "resource_locations.json").exists()
    assert (out / "catalog" / "catalog.json").exists()

    assert main(["catalog", "--aa", str(aa), "--out", str(out),
                 "--bundle-dependencies"]) == 0
    doc = json.loads(
        (out / "catalog" / "bundle_dependencies.json").read_text(encoding="utf-8"))
    assert doc["format"] == "hbrip.catalog.bundle-dependencies"
    # The other opt-in projection is not implied by this flag.
    assert not (out / "catalog" / "resource_locations.json").exists()

    # And the older flag on its own does not produce this projection.
    other = tmp_path / "out-old"
    assert main(["catalog", "--aa", str(aa), "--out", str(other),
                 "--resource-locations"]) == 0
    assert (other / "catalog" / "resource_locations.json").exists()
    assert not (other / "catalog" / "bundle_dependencies.json").exists()


def test_cli_outputs_coexist_and_are_independent(tmp_path):
    """Requesting both opt-in projections writes both; each refusal is its
    own check rather than one gate for the other."""
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_both", "bundle_both")
    (aa / "catalog.bin").write_bytes(
        b.finish([("Assets/B.prefab", [b.asset("Assets/B.prefab", "0#/b", owner)])]))
    out = tmp_path / "out"
    assert main(["catalog", "--aa", str(aa), "--out", str(out),
                 "--resource-locations", "--bundle-dependencies"]) == 0
    assert (out / "catalog" / "resource_locations.json").exists()
    assert (out / "catalog" / "bundle_dependencies.json").exists()


def test_default_manifest_and_resource_locations_bytes_unchanged(tmp_path):
    """The new flag must not alter the default manifest or the v1
    resource-locations projection."""
    from hbrip.catalog import write_manifest
    from hbrip.catalog_locations import write_projection
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_d", "bundle_d")
    dep = b.bundle("{CAB-dep}/bundle_dd", "bundle_dd")
    pk = b.s("Assets/D.prefab")
    iid = b.s("0#/d")
    pid = b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
    type_off = b.type_rec("UnityEngine.GameObject")
    asset = b.raw(struct.pack("<IIIIiII", pk, iid, pid,
                              b.u32arr([owner, dep]), 0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("Assets/D.prefab", [asset])]))

    base = tmp_path / "base"
    write_manifest(cat, base)
    write_projection(cat, base / "resource_locations.json")
    other = tmp_path / "other"
    _project(cat, other)
    # The dependency projection writes only its own file.
    assert sorted(p.name for p in other.iterdir()) == ["deps.json"]
    # Recomputing the existing outputs after the new one must be byte-identical.
    again = tmp_path / "again"
    write_manifest(cat, again)
    write_projection(cat, again / "resource_locations.json")
    for name in ("catalog.json", "addresses.tsv", "bundle_deps.json",
                 "resource_locations.json"):
        assert (base / name).read_bytes() == (again / name).read_bytes()


def _duplicate_key_catalog():
    b = _Builder()
    owner_a = b.bundle("{CAB-a}/bundle_a", "bundle_a")
    owner_b = b.bundle("{CAB-b}/bundle_b", "bundle_b")
    first = b.asset("Assets/Same.prefab", "0#/first", owner_a)
    second = b.asset("Assets/Same.prefab", "0#/second", owner_b)
    return b.finish([("Assets/Same.prefab", [first]),
                     ("Assets/Same.prefab", [second])])


def test_projection_refuses_repeated_decoded_key(tmp_path):
    from hbrip.catalog_dependencies import write_dependencies
    cat = _read(tmp_path, _duplicate_key_catalog())
    dst = tmp_path / "deps.json"
    with pytest.raises(ValueError, match="repeated decoded key"):
        write_dependencies(cat, dst)
    assert not dst.exists()
    assert not [p for p in tmp_path.iterdir() if p.name.endswith(".tmp")]


def test_cli_refuses_collision_independently_of_resource_locations(tmp_path):
    """The collision refusal must hold for --bundle-dependencies alone, not
    only for the older projection."""
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    (aa / "catalog.bin").write_bytes(_duplicate_key_catalog())
    out = tmp_path / "out"
    with pytest.raises(SystemExit, match="repeated decoded key"):
        main(["catalog", "--aa", str(aa), "--out", str(out), "--bundle-dependencies"])
    assert not (out / "catalog" / "bundle_dependencies.json").exists()
    assert not (out / "catalog" / "resource_locations.json").exists()


def test_cli_refuses_bundle_dependencies_before_any_output(tmp_path, capsys):
    """``--bundle-dependencies`` alone on a duplicate key must refuse before the
    database directory, default manifest and success line, leaving no output."""
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    (aa / "catalog.bin").write_bytes(_duplicate_key_catalog())
    out = tmp_path / "out"
    with pytest.raises(SystemExit, match="repeated decoded key"):
        main(["catalog", "--aa", str(aa), "--out", str(out), "--bundle-dependencies"])
    assert capsys.readouterr().out == ""
    assert not out.exists()


def test_clean_catalog_still_emits_both_typed_files(tmp_path, capsys):
    """The preflight gate must not refuse the normal two-wire success."""
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_ok", "bundle_ok")
    (aa / "catalog.bin").write_bytes(
        b.finish([("Assets/Ok.prefab", [b.asset("Assets/Ok.prefab", "0#/ok", owner)])]))
    out = tmp_path / "out"
    assert main(["catalog", "--aa", str(aa), "--out", str(out),
                 "--resource-locations", "--bundle-dependencies"]) == 0
    assert (out / "catalog" / "resource_locations.json").exists()
    assert (out / "catalog" / "bundle_dependencies.json").exists()
    assert capsys.readouterr().out.count("\n") == 3


def test_atomic_publish_leaves_previous_on_failure(tmp_path, monkeypatch):
    import hbrip.catalog_dependencies as cd
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_e", "bundle_e")
    cat = _read(tmp_path, b.finish(
        [("Assets/E.prefab", [b.asset("Assets/E.prefab", "0#/e", owner)])]))
    dst = tmp_path / "deps.json"
    dst.write_text("previous", encoding="utf-8")

    def boom(*a, **k):
        raise RuntimeError("injected")

    monkeypatch.setattr(cd, "iter_resource_records", boom)
    with pytest.raises(RuntimeError):
        cd.write_dependencies(cat, dst)
    assert dst.read_text(encoding="utf-8") == "previous"
    assert not [p for p in tmp_path.iterdir() if p.name.endswith(".tmp")]


def test_does_not_delete_a_temp_file_it_did_not_create(tmp_path):
    import hbrip.catalog_dependencies as cd
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_t", "bundle_t")
    cat = _read(tmp_path, b.finish(
        [("Assets/T2.prefab", [b.asset("Assets/T2.prefab", "0#/t", owner)])]))
    impostor = tmp_path / "deps.json.tmp"
    impostor.write_text("not mine", encoding="utf-8")
    cd.write_dependencies(cat, tmp_path / "deps.json")
    assert impostor.read_text(encoding="utf-8") == "not mine"
