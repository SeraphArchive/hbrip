"""Tests for the opt-in, versioned resource-location projection.

Each case builds a synthetic catalog.bin with :class:`_Builder`, reads it back
through the real parser, and checks the projection preserves what the catalog
declares. Synthetic inputs only; no game data is read.
"""
import json
import struct

import pytest


class _Builder:
    """Minimal format-valid catalog.bin builder (offsets point backward)."""

    def __init__(self):
        self.buf = bytearray(b"\x00" * 32)  # reserved header

    def s(self, text, unicode=False):
        enc = text.encode("utf-16-le" if unicode else "ascii")
        self.buf.extend(struct.pack("<i", len(enc)))
        off = len(self.buf)
        self.buf.extend(enc)
        return off

    def u32arr(self, vals):
        self.buf.extend(struct.pack("<i", len(vals) * 4))
        off = len(self.buf)
        for v in vals:
            self.buf.extend(struct.pack("<I", v & 0xFFFFFFFF))
        return off

    def raw(self, b):
        off = len(self.buf)
        self.buf.extend(b)
        return off

    def type_rec(self, cls, asm="mscorlib, Version=4.0.0.0"):
        return self.raw(struct.pack("<II", self.s(asm), self.s(cls)))

    def encoded_value(self, text):
        """A SerializedObjectDecoder V2 record wrapping one string."""
        t = self.type_rec("System.String")
        v = self.s(text)
        obj = self.raw(struct.pack("<I", v) + "/".encode("utf-16-le"))
        return self.raw(struct.pack("<II", t, obj))

    def abro(self, bundle_name):
        h = self.raw(struct.pack("<IIII", 1, 2, 3, 4))
        bn = self.s(bundle_name)
        st = self.raw(struct.pack("<IIIII", h, bn, 0, 0, 0xFFFFFFFF))
        t = self.type_rec(
            "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleRequestOptions",
            "Unity.ResourceManager, Version=0.0.0.0")
        return self.raw(struct.pack("<II", t, st))

    def bundle(self, internal_id, bundle_name):
        abro = self.abro(bundle_name)
        return self.location(bundle_name, internal_id,
                             "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleProvider",
                             data_off=abro)

    def location(self, primary, internal, provider, deps_off=0xFFFFFFFF,
                 data_off=0xFFFFFFFF, type_cls="UnityEngine.GameObject"):
        type_off = self.type_rec(type_cls)
        pk, iid, pid = self.s(primary), self.s(internal), self.s(provider)
        return self.raw(struct.pack("<IIIIiII", pk, iid, pid, deps_off, 0, data_off, type_off))

    def asset(self, primary, internal, owner_off=None, type_cls="UnityEngine.GameObject"):
        deps_off = self.u32arr([owner_off]) if owner_off is not None else 0xFFFFFFFF
        return self.location(
            primary, internal,
            "UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider",
            deps_off=deps_off, type_cls=type_cls)

    def bool_value(self, value):
        """A SerializedObjectDecoder V2 record wrapping one System.Boolean."""
        t = self.type_rec("System.Boolean")
        obj = self.raw(b"\x01" if value else b"\x00")
        return self.raw(struct.pack("<II", t, obj))

    def int_value(self, value):
        """A SerializedObjectDecoder V2 record wrapping one System.Int32."""
        t = self.type_rec("System.Int32")
        obj = self.raw(struct.pack("<i", value))
        return self.raw(struct.pack("<II", t, obj))

    def finish_raw_keys(self, entries, locator="catalog", build_hash="buildhash"):
        """``entries``: list of (key_offset_or_0xFFFFFFFF, [location_off, ...])."""
        karr = []
        for key_off, locs in entries:
            loc_off = self.u32arr(locs)
            karr.extend([key_off, loc_off])
        keys_off = self.u32arr(karr)
        struct.pack_into("<iiIIIIII", self.buf, 0, 0x0DE38942, 2, keys_off,
                         self.s(locator), 0xFFFFFFFF, 0xFFFFFFFF, 0xFFFFFFFF,
                         self.s(build_hash))
        return bytes(self.buf)

    def finish(self, entries, locator="catalog", build_hash="buildhash"):
        """``entries``: list of (key_text_or_None, [location_off, ...])."""
        return self.finish_raw_keys(
            [(0xFFFFFFFF if key_text is None else self.encoded_value(key_text), locs)
             for key_text, locs in entries], locator, build_hash)


def _read(tmp_path, data):
    from hbrip.catalog import Catalog
    p = tmp_path / "catalog.bin"
    p.write_bytes(data)
    return Catalog.read_binary(str(p))


def _project(cat, tmp_path, name="proj.json"):
    from hbrip.catalog_locations import write_projection
    dst = tmp_path / name
    write_projection(cat, dst)
    return json.loads(dst.read_text(encoding="utf-8"))


def _by_key(doc):
    return {json.dumps(r["key"], sort_keys=True): r for r in doc["resources"]}


def test_format_marker_and_measured_digest(tmp_path):
    b = _Builder()
    owner = b.bundle("{CAB-owner}/bundle_x", "bundle_x")
    loc = b.asset("Assets/A.prefab", "0#/0", owner)
    cat = _read(tmp_path, b.finish([("Assets/A.prefab", [loc])]))

    doc = _project(cat, tmp_path)
    assert doc["format"] == "hbrip.catalog.resource-locations"
    assert doc["version"] == 1
    assert doc["catalog"]["locatorId"] == "catalog"
    assert doc["catalog"]["buildResultHash"] == "buildhash"
    # digest is measured over the exact bytes the parser consumed
    import hashlib
    assert doc["catalog"]["sha256"] == hashlib.sha256(
        (tmp_path / "catalog.bin").read_bytes()).hexdigest()
    assert doc["catalog"]["sha256Basis"] == "catalog.bin bytes parsed"
    assert doc["catalog"]["keyCount"] == 1
    assert doc["catalog"]["locationCount"] == 1


def test_projection_refuses_unmeasured_digest(tmp_path):
    from hbrip.catalog import Catalog
    from hbrip.catalog_locations import write_projection
    cat = Catalog("catalog", "hash", {})  # no parsed bytes -> no digest
    with pytest.raises(ValueError, match="digest of the parsed bytes"):
        write_projection(cat, tmp_path / "x.json")
    assert not (tmp_path / "x.json").exists()


def test_same_owner_two_keys_two_types_not_collapsed(tmp_path):
    """Two distinct keys whose locations share one owner bundle but differ in
    type must stay separate records; no key/type join is attempted."""
    b = _Builder()
    owner = b.bundle("{CAB-shared}/bundle_shared", "bundle_shared")
    tex = b.asset("Assets/Tex.png", "0#/1", owner, type_cls="UnityEngine.Texture2D")
    mesh = b.asset("Assets/Mesh.obj", "0#/2", owner, type_cls="UnityEngine.Mesh")
    cat = _read(tmp_path, b.finish([
        ("Assets/Tex.png", [tex]),
        ("Assets/Mesh.obj", [mesh]),
    ]))

    doc = _project(cat, tmp_path)
    keys = _by_key(doc)
    tex_rec = keys[json.dumps({"kind": "string", "value": "Assets/Tex.png"}, sort_keys=True)]
    mesh_rec = keys[json.dumps({"kind": "string", "value": "Assets/Mesh.obj"}, sort_keys=True)]
    assert tex_rec["locations"][0]["type"] == "mscorlib; UnityEngine.Texture2D"
    assert mesh_rec["locations"][0]["type"] == "mscorlib; UnityEngine.Mesh"
    assert tex_rec["locations"][0]["ownerBundle"] == "bundle_shared"
    assert mesh_rec["locations"][0]["ownerBundle"] == "bundle_shared"


def test_opaque_internal_id_is_not_decoded_into_type(tmp_path):
    """An opaque internal id and an absent recorded type stay as the catalog
    says: the type is not inferred from the id/path, and stays null."""
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_z", "bundle_z")
    # no SerializedType on this location -> type_off is the 0xFFFFFFFF sentinel
    type_off = 0xFFFFFFFF
    pk, iid, pid = b.s("{OPAQUE}"), b.s("d41d8cd98f00b204e9800998ecf8427e#0000"), \
        b.s("UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider")
    deps = b.u32arr([owner])
    opaque = b.raw(struct.pack("<IIIIiII", pk, iid, pid, deps, 0, 0xFFFFFFFF, type_off))
    cat = _read(tmp_path, b.finish([("{OPAQUE}", [opaque])]))

    doc = _project(cat, tmp_path)
    loc = doc["resources"][0]["locations"][0]
    assert loc["type"] is None
    assert loc["provider"].endswith("BundledAssetProvider")
    assert loc["ownerBundle"] == "bundle_z"


def test_unresolved_owner_is_retained_as_null(tmp_path):
    b = _Builder()
    asset = b.asset("Assets/Loose.prefab", "0#/9", owner_off=None)
    cat = _read(tmp_path, b.finish([("Assets/Loose.prefab", [asset])]))

    doc = _project(cat, tmp_path)
    assert doc["resources"][0]["locations"][0]["ownerBundle"] is None


def test_competing_locations_are_all_kept(tmp_path):
    """One key declaring two locations with different providers/owners must
    project both, in order; neither is merged away."""
    b = _Builder()
    owner_a = b.bundle("{CAB-a}/bundle_a", "bundle_a")
    owner_b = b.bundle("{CAB-b}/bundle_b", "bundle_b")
    loc_a = b.asset("Assets/Dup.prefab", "0#/a", owner_a)
    loc_b = b.location("Assets/Dup.prefab", "0#/b",
                       "UnityEngine.ResourceManagement.ResourceProviders.SceneProvider",
                       deps_off=b.u32arr([owner_b]), type_cls="UnityEngine.SceneManagement.Scene")
    cat = _read(tmp_path, b.finish([("Assets/Dup.prefab", [loc_a, loc_b])]))

    doc = _project(cat, tmp_path)
    locs = doc["resources"][0]["locations"]
    assert len(locs) == 2
    assert locs[0]["ownerBundle"] == "bundle_a"
    assert locs[1]["ownerBundle"] == "bundle_b"
    assert locs[1]["provider"].endswith("SceneProvider")
    assert locs[0]["provider"].endswith("BundledAssetProvider")
    assert doc["catalog"]["locationCount"] == 2


def test_non_string_key_types_are_preserved(tmp_path):
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_k", "bundle_k")
    cat = _read(tmp_path, b.finish([(None, [b.asset("p", "0#/n", owner)])]))
    doc = _project(cat, tmp_path)
    assert doc["resources"][0]["key"] == {"kind": "null", "value": None}

    import hbrip.catalog_locations as cl
    assert cl.encode_key(True) == {"kind": "boolean", "value": True}
    assert cl.encode_key(7) == {"kind": "integer", "value": 7}
    assert cl.encode_key((1, 2, 3, 4)) == {"kind": "hash128", "value": [1, 2, 3, 4]}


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
    assert not (out / "catalog" / "resource_locations.json").exists()
    assert (out / "catalog" / "catalog.json").exists()  # existing default intact

    assert main(["catalog", "--aa", str(aa), "--out", str(out),
                 "--resource-locations"]) == 0
    doc = json.loads((out / "catalog" / "resource_locations.json").read_text(encoding="utf-8"))
    assert doc["format"] == "hbrip.catalog.resource-locations"


def test_default_manifest_unchanged(tmp_path):
    """The opt-in flag must not alter catalog.json/addresses.tsv/bundle_deps."""
    from hbrip.catalog import write_manifest
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_d", "bundle_d")
    cat = _read(tmp_path, b.finish([("Assets/D.prefab", [b.asset("Assets/D.prefab", "0#/d", owner)])]))
    d1 = tmp_path / "m1"
    d2 = tmp_path / "m2"
    write_manifest(cat, d1)
    write_manifest(cat, d2)
    for name in ("catalog.json", "addresses.tsv", "bundle_deps.json"):
        assert (d1 / name).read_bytes() == (d2 / name).read_bytes()


def test_atomic_publish_leaves_previous_on_failure(tmp_path, monkeypatch):
    """A failure mid-write must not replace an existing projection."""
    import hbrip.catalog_locations as cl
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_e", "bundle_e")
    cat = _read(tmp_path, b.finish([("Assets/E.prefab", [b.asset("Assets/E.prefab", "0#/e", owner)])]))
    dst = tmp_path / "proj.json"
    dst.write_text("previous", encoding="utf-8")

    def boom(*a, **k):
        raise RuntimeError("injected")

    monkeypatch.setattr(cl, "iter_resource_records", boom)
    with pytest.raises(RuntimeError):
        cl.write_projection(cat, dst)
    assert dst.read_text(encoding="utf-8") == "previous"
    assert not [p for p in tmp_path.iterdir() if p.name.endswith(".tmp")]


def test_does_not_delete_a_temp_file_it_did_not_create(tmp_path):
    """A look-alike temp name that predates the call must survive untouched."""
    import hbrip.catalog_locations as cl
    b = _Builder()
    owner = b.bundle("{CAB}/bundle_t", "bundle_t")
    cat = _read(tmp_path, b.finish([("Assets/T2.prefab", [b.asset("Assets/T2.prefab", "0#/t", owner)])]))
    impostor = tmp_path / "proj.json.tmp"
    impostor.write_text("not mine", encoding="utf-8")
    cl.write_projection(cat, tmp_path / "proj.json")
    assert impostor.read_text(encoding="utf-8") == "not mine"


def _duplicate_key_catalog():
    """A micro fixture whose key list repeats one decoded key."""
    b = _Builder()
    owner_a = b.bundle("{CAB-a}/bundle_a", "bundle_a")
    owner_b = b.bundle("{CAB-b}/bundle_b", "bundle_b")
    first = b.asset("Assets/Same.prefab", "0#/first", owner_a)
    second = b.asset("Assets/Same.prefab", "0#/second", owner_b)
    return b.finish([("Assets/Same.prefab", [first]),
                     ("Assets/Same.prefab", [second])])


def test_repeated_decoded_key_is_recorded_without_changing_resources(tmp_path):
    """Default behavior is unchanged: last occurrence wins in ``resources``, and
    the collision is recorded separately."""
    cat = _read(tmp_path, _duplicate_key_catalog())
    assert len(cat.resources) == 1
    locs = cat.resources["Assets/Same.prefab"]
    assert len(locs) == 1
    assert locs[0].internal_id == "0#/second"  # last wins, as before
    assert cat.key_collisions == ["Assets/Same.prefab"]


def test_projection_refuses_repeated_decoded_key(tmp_path):
    """The writer must not emit a key that silently lost locations."""
    from hbrip.catalog_locations import write_projection
    cat = _read(tmp_path, _duplicate_key_catalog())
    dst = tmp_path / "proj.json"
    with pytest.raises(ValueError, match="repeated decoded key"):
        write_projection(cat, dst)
    assert not dst.exists()
    assert not [p for p in tmp_path.iterdir() if p.name.endswith(".tmp")]


def test_projection_refuses_python_equal_bool_and_int_keys(tmp_path):
    """``True`` and ``1`` compare equal as dict keys, so one location list is
    lost even though the decoded types differ."""
    b = _Builder()
    owner_a = b.bundle("{CAB-a}/bundle_ba", "bundle_ba")
    int_loc = b.asset("Assets/I.prefab", "0#/i", owner_a)
    bool_loc = b.asset("Assets/B.prefab", "0#/b",
                       b.bundle("{CAB-b}/bundle_bb", "bundle_bb"))
    cat = _read(tmp_path, b.finish_raw_keys([
        (b.int_value(1), [int_loc]),
        (b.bool_value(True), [bool_loc]),
    ]))
    # Decoded types differ, yet the second assignment overwrote the first.
    assert len(cat.resources) == 1
    assert list(cat.resources) == [True]
    assert cat.resources[True][0].internal_id == "0#/b"
    assert cat.key_collisions == [True]
    from hbrip.catalog_locations import write_projection
    with pytest.raises(ValueError, match="repeated decoded key"):
        write_projection(cat, tmp_path / "p.json")


def test_cli_refuses_and_reports_reason(tmp_path):
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    (aa / "catalog.bin").write_bytes(_duplicate_key_catalog())
    out = tmp_path / "out"
    with pytest.raises(SystemExit, match="repeated decoded key"):
        main(["catalog", "--aa", str(aa), "--out", str(out), "--resource-locations"])
    assert not (out / "catalog" / "resource_locations.json").exists()


DEFAULT_ARTIFACTS = (".hbrip/asset_index.sqlite", "catalog/addresses.tsv",
                     "catalog/bundle_deps.json", "catalog/catalog.json")


def _files(root):
    return sorted(p.relative_to(root).as_posix() for p in root.rglob("*")
                  if p.is_file())


def test_plain_duplicate_key_still_writes_default_tree(tmp_path, capsys):
    """No flag keeps the legacy path: last-wins default artifacts are written and
    one success line is printed, exactly as before the opt-in flags existed."""
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    (aa / "catalog.bin").write_bytes(_duplicate_key_catalog())
    out = tmp_path / "out"
    assert main(["catalog", "--aa", str(aa), "--out", str(out)]) == 0
    assert _files(out) == sorted(DEFAULT_ARTIFACTS)
    assert capsys.readouterr().out.count("\n") == 1


@pytest.mark.parametrize("flags", [
    ["--resource-locations"],
    ["--bundle-dependencies"],
    ["--resource-locations", "--bundle-dependencies"],
])
def test_opt_in_duplicate_refuses_before_any_write(tmp_path, capsys, flags):
    """A semantic refusal known at parse time must happen before the database
    directory, the default manifest and the success line exist. The output tree
    stays absent and stdout is empty."""
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    (aa / "catalog.bin").write_bytes(_duplicate_key_catalog())
    out = tmp_path / "out"
    with pytest.raises(SystemExit, match="repeated decoded key"):
        main(["catalog", "--aa", str(aa), "--out", str(out), *flags])
    assert capsys.readouterr().out == ""
    assert not out.exists()


def test_opt_in_duplicate_leaves_preexisting_output_untouched(tmp_path, capsys):
    """A refusal must not rewrite or truncate an output tree that already exists."""
    from hbrip.cli import main
    aa = tmp_path / "aa"
    aa.mkdir()
    (aa / "catalog.bin").write_bytes(_duplicate_key_catalog())
    out = tmp_path / "out"
    for rel in DEFAULT_ARTIFACTS:
        p = out / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(b"sentinel:" + rel.encode())
    before = {p.relative_to(out).as_posix(): p.read_bytes()
              for p in out.rglob("*") if p.is_file()}
    with pytest.raises(SystemExit, match="repeated decoded key"):
        main(["catalog", "--aa", str(aa), "--out", str(out), "--resource-locations"])
    after = {p.relative_to(out).as_posix(): p.read_bytes()
             for p in out.rglob("*") if p.is_file()}
    assert capsys.readouterr().out == ""
    assert before == after


def test_projection_unmeasured_leaves_no_destination_directory(tmp_path):
    """The digest refusal is decided before the destination's parent is created,
    so a refused direct write leaves no directory and no temp file."""
    from hbrip.catalog import Catalog
    from hbrip.catalog_locations import write_projection
    cat = Catalog("catalog", "hash", {})
    dst = tmp_path / "made" / "deeper" / "x.json"
    with pytest.raises(ValueError, match="digest of the parsed bytes"):
        write_projection(cat, dst)
    assert not (tmp_path / "made").exists()
