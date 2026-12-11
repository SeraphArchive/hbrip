import json, os, pathlib
import pytest
from hbrip import masterbin

_MB = pathlib.Path(os.environ.get("HBRIP_TEST_FIXTURES", pathlib.Path(__file__).parent / "fixtures")) / "masterbin"


def _raw(name):
    path = _MB / f"{name}.bytes"
    if not path.is_file():
        pytest.skip("local MasterBin fixture not supplied")
    return path.read_bytes()


# --- opt-in tests on locally supplied .bytes (no UnityPy / bundles needed) ---

def test_full_chain_octopus():
    """Full AES->gzip->AES->Brotli->MemoryPack chain decodes to field-named rows."""
    obj = masterbin.unpack_to_obj(_raw("MasterOctopusHuntingEnemy"), "MasterOctopusHuntingEnemy")
    rows = obj["items"]
    assert len(rows) == 3
    assert rows[0] == {
        "id": 279000001,
        "label": "OctopusHuntingEnemySmall",
        "baseScore": 10,
        "modelPath": "",
        "releaseLabel": "release.AC0041_start",
    }
    assert rows[2]["label"] == "OctopusHuntingEnemyLarge"


def test_full_chain_types_and_unicode():
    """Strings (incl. multi-byte UTF-8), arrays, nulls, floats, bools, enums."""
    rows = masterbin.unpack_to_obj(_raw("MasterLiveMusic"), "MasterLiveMusic")["items"]
    r = rows[0]
    assert r["name"] == "Burn My Soul" and r["vocal"] == "She is Legend"
    assert r["bpm"] == 180
    assert isinstance(r["duration"], float) and abs(r["duration"] - 95.0) < 1e-3
    assert r["latency"] < 0                     # signed float
    assert isinstance(r["locked"], bool)

    deck = masterbin.unpack_to_obj(_raw("MasterCustomDeck"), "MasterCustomDeck")["items"][0]
    assert deck["skillLabels"] == ["MTsukishiroSkill01", "MTsukishiroSkill04", "MTsukishiroSkill51"]
    assert deck["passiveSkillLabels"] is None   # null array


def test_empty_table():
    """An empty list decodes to {"items": []} (MemoryPack 01 00000000)."""
    assert masterbin.unpack_to_obj(_raw("MasterAccessoryLevel"), "MasterAccessoryLevel") == {"items": []}


def test_no_schema_table_falls_back_to_bin():
    """A table absent from the shipped schema is reported and still decrypts to bytes."""
    assert not masterbin.has_schema("MasterArcadeStageCardGroup")
    out = masterbin.unpack_memorypack(_raw("MasterArcadeStageCardGroup"))
    assert isinstance(out, bytes) and out
    with pytest.raises(KeyError):
        masterbin.unpack_to_obj(_raw("MasterArcadeStageCardGroup"), "MasterArcadeStageCardGroup")


def test_no_schema_nonempty_flatbuffers_recovered_via_payload():
    """A *non-empty* legacy FlatBuffers table has no inner MemoryPack layer, so
    ``unpack_memorypack`` throws (Brotli can't decode the FlatBuffers bytes).
    ``unpack_payload`` must fall back to the OUTER-only decrypt and still return the
    *decrypted* blob -- otherwise the extractor dumps the table raw+encrypted (the
    ``MasterDailyStamina.bytes`` leak observed in a real run)."""
    raw = _raw("MasterDailyStamina")
    assert not masterbin.has_schema("MasterDailyStamina")
    with pytest.raises(Exception):
        masterbin.unpack_memorypack(raw)          # inner AES+Brotli layer is absent
    out = masterbin.unpack_payload(raw)
    assert isinstance(out, bytes) and len(out) >= 32
    assert out == masterbin.unpack(raw)           # == the OUTER-decrypted FlatBuffers
    assert out != raw                             # genuinely decrypted, not the raw leak


def test_payload_uses_inner_layer_when_present():
    """For a real inner-layered table, ``unpack_payload`` returns the full decrypted
    MemoryPack bytes (identical to ``unpack_memorypack``), not just the OUTER blob."""
    raw = _raw("MasterOctopusHuntingEnemy")
    assert masterbin.unpack_payload(raw) == masterbin.unpack_memorypack(raw)


def test_unpack_to_json_is_valid_json():
    txt = masterbin.unpack_to_json(_raw("MasterOctopusHuntingEnemy"), "MasterOctopusHuntingEnemy")
    assert json.loads(txt)["items"][0]["id"] == 279000001


def test_schema_argument_reads_the_given_file_and_leaves_the_shipped_one(tmp_path):
    """A schema path decodes with that file. It is not copied onto the schema that
    ships beside the module, and a missing path is an error rather than a fallback."""
    from .test_masterbin_synthetic import _pack
    raw = _pack(b"\x01\x00\x00\x00\x00", inner=False)
    shipped = masterbin.bundled_schema_path()
    before = shipped.read_bytes()
    other = tmp_path / "other-schema.json"
    other.write_text(json.dumps({"classes": {
        "MadeUpTableList": {"gen": "Object", "fields": [["items", "int[]"]]}},
        "enums": []}), encoding="utf-8")
    assert masterbin.unpack_to_obj(raw, "MadeUpTable", schema=str(other)) == {"items": []}
    with pytest.raises(KeyError):
        masterbin.unpack_to_obj(raw, "MadeUpTable")
    assert not masterbin.has_schema("MadeUpTable")
    assert masterbin.has_schema("MadeUpTable", schema=str(other))
    assert shipped.read_bytes() == before
    with pytest.raises(OSError):
        masterbin.load_schema(tmp_path / "missing.json")
    assert masterbin.schema_digest(other) != masterbin.schema_digest(shipped)


def test_a_snapshot_is_not_reread_when_the_file_changes(tmp_path):
    """The digest and the decode come from one read. Editing the file after that
    read changes neither."""
    import hashlib
    from .test_masterbin_synthetic import _pack
    raw = _pack(b"\x01\x00\x00\x00\x00", inner=False)
    path = tmp_path / "schema.json"
    original = json.dumps({"classes": {
        "FrozenList": {"gen": "Object", "fields": [["items", "int[]"]]}},
        "enums": []}).encode("utf-8")
    path.write_bytes(original)
    loaded, digest = masterbin.read_schema(path)
    path.write_bytes(b'{"classes": {}, "enums": []}')
    assert digest == hashlib.sha256(original).hexdigest()
    assert masterbin.unpack_to_obj(raw, "Frozen", schema=loaded) == {"items": []}
    with pytest.raises(KeyError):
        masterbin.unpack_to_obj(raw, "Frozen", schema=str(path))


def test_an_explicit_empty_schema_is_rejected_not_the_bundled_one():
    with pytest.raises((OSError, ValueError)):
        masterbin.load_schema("")
    with pytest.raises((OSError, ValueError)):
        masterbin.has_schema("MasterAccessoryLevel", schema="")


def test_wrong_input_raises():
    with pytest.raises(Exception):
        masterbin.unpack(b"not a masterbin blob at all, definitely too short or wrong")


# --- bundle-driven test (skips unless real sample bundles + UnityPy are present) ----

def _find_masterbin(samples):
    import UnityPy
    for f in sorted((samples / "census").glob("*.bundle")):
        env = UnityPy.load(str(f))
        cont = {}
        for o in env.objects:
            if o.type.name == "AssetBundle":
                for e in o.read_typetree().get("m_Container", []):
                    try:
                        cont[e[1]["asset"]["m_PathID"]] = e[0]
                    except Exception:
                        pass
        for o in env.objects:
            if o.type.name == "TextAsset" and "/Excel/MasterBin/" in cont.get(o.path_id, ""):
                s = o.read().m_Script
                raw = s.encode("utf-8", "surrogateescape") if isinstance(s, str) else bytes(s)
                return f, cont[o.path_id], raw
    return None


def test_masterbin_extracts_to_json(samples, tmp_path):
    pytest.importorskip("UnityPy")
    from hbrip.index import build_index
    from hbrip.extract import extract_bundle
    from hbrip.exporters import supported_types
    found = _find_masterbin(samples)
    if not found:
        pytest.skip("no MasterBin sample")
    f, path, raw = found
    db = tmp_path / "i.sqlite"
    build_index(sorted((samples / "census").glob("*.bundle")), db)
    out = tmp_path / "out"
    extract_bundle(str(f), str(db), out, set(supported_types()))
    name = path.split("/")[-1].rsplit(".", 1)[0]
    mbdir = out / "Assets" / "Excel" / "MasterBin"
    # schema-known tables export as field-named .json; unknown ones as decrypted .bin
    outputs = list(mbdir.rglob("*.json")) + list(mbdir.rglob("*.bin"))
    assert outputs, "MasterBin should export as .json (or .bin if no schema)"
    if masterbin.has_schema(name):
        jf = [j for j in mbdir.rglob("*.json") if j.stem == name]
        assert jf, f"{name} should export as .json"
        assert json.loads(jf[0].read_text(encoding="utf-8")) == masterbin.unpack_to_obj(raw, name)
