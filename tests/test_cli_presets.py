import sqlite3

from hbrip.cli import main


def _stub_index(db, rows):
    import pathlib
    from hbrip.index_db import (
        AssetIndexDB,
        BundleL1Scan,
        STANDARD_UNITY_CLASS_IDS,
        SerializedFileScan,
        stable_installation_id,
    )
    by_bundle: dict[str, list] = {}
    for bpath, cab, apath, tname, pid in rows:
        by_bundle.setdefault(bpath, []).append((cab, apath, tname, pid))
    with AssetIndexDB(db) as adb:
        for bpath, items in by_bundle.items():
            p = pathlib.Path(bpath)
            bid, _ = adb.register_standalone_bundle(p, installation_id=stable_installation_id(p.parent))
            by_cab: dict[str, list] = {}
            for cab, apath, tname, pid in items:
                by_cab.setdefault(cab, []).append((apath, tname, pid))
            sfs = []
            for cab, entries in by_cab.items():
                objs = tuple((pid, STANDARD_UNITY_CLASS_IDS.get(tname, 49), 0, 10) for _, tname, pid in entries)
                conts = tuple((apath, 0, pid) for apath, _, pid in entries if apath)
                sfs.append(SerializedFileScan(cab, 22, "0.0.0", 19, objs, (), conts))
            adb.commit_l1_scan(bid, BundleL1Scan(serialized_files=tuple(sfs)))


def _aa_with_index(tmp_path):
    aa = tmp_path / "aa"
    sw = aa / "StandaloneWindows64"
    sw.mkdir(parents=True)
    (sw / "a.bundle").write_bytes(b"x")
    (sw / "b.bundle").write_bytes(b"x")
    out = tmp_path / "out"
    (out / ".hbrip").mkdir(parents=True)
    _stub_index(out / ".hbrip" / "index.sqlite", [
        (str(sw / "a.bundle"), "C1", "Assets/Lua/Foundation/core.bytes", "TextAsset", 1),
        (str(sw / "b.bundle"), "C2", "Assets/Lua/Localize/LuaToLocaLizeBin/ko/x_ko.bytes", "TextAsset", 2),
    ])
    return aa, out


def test_cli_gamedata_resolve_only(tmp_path):
    aa, out = _aa_with_index(tmp_path)
    rc = main(["gamedata", "--aa", str(aa), "--out", str(out), "--resolve-only"])
    assert rc == 0
    assert (out / "gamedata" / "_bundles.txt").read_text(encoding="utf-8").split() == ["a.bundle"]


def test_cli_schema_is_frozen_before_workers_run(tmp_path, monkeypatch, capsys):
    """The command reads the schema once. A worker decodes with that document,
    and the reported digest is of the same bytes, after the file has changed."""
    import hashlib
    import json

    from hbrip import masterbin
    from .test_masterbin_synthetic import _pack

    aa, out = _aa_with_index(tmp_path)
    schema = tmp_path / "schema.json"
    original = json.dumps({"classes": {
        "FrozenList": {"gen": "Object", "fields": [["items", "int[]"]]}},
        "enums": []}).encode("utf-8")
    schema.write_bytes(original)
    seen = {}

    def worker(args):
        _target, _index, _staging, _catalog, _max, _paths, loaded = args
        schema.write_bytes(b'{"classes": {}, "enums": []}')
        raw = _pack(b"\x01\x00\x00\x00\x00", inner=False)
        seen["decoded"] = masterbin.unpack_to_obj(raw, "Frozen", schema=loaded)
        seen["loaded"] = loaded
        return (_target, "done", 0, {})

    monkeypatch.setattr("hbrip.presets._preset_worker", worker)
    monkeypatch.setattr("hbrip.scheduler.run", lambda args, fn, **_k: [fn(a) for a in args])
    rc = main(["advanced", "gamedata", "--aa", str(aa), "--out", str(out),
               "--schema", str(schema)])
    assert rc == 0
    assert seen["decoded"] == {"items": []}
    assert hashlib.sha256(original).hexdigest() in capsys.readouterr().out
    report = json.loads((out / "gamedata" / "_report.json").read_text(encoding="utf-8"))
    assert report["schemaDigest"] == hashlib.sha256(original).hexdigest()


def test_cli_rejects_an_empty_schema(tmp_path):
    aa, out = _aa_with_index(tmp_path)
    try:
        main(["advanced", "gamedata", "--aa", str(aa), "--out", str(out), "--schema", ""])
    except SystemExit as exc:
        assert "schema" in str(exc).lower()
    else:
        raise AssertionError("an empty --schema was accepted")


def test_plain_and_advanced_translation_freeze_the_same_schema(tmp_path, monkeypatch):
    """``--schema`` is accepted by both forms of ``translation``. Each reads the
    file once and decodes with that document after the file has been replaced."""
    import json

    from hbrip import masterbin
    from .test_masterbin_synthetic import _pack

    game = tmp_path / "game"
    aa = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    (aa / "StandaloneWindows64").mkdir(parents=True)
    (aa / "StandaloneWindows64" / "a.bundle").write_bytes(b"x")
    out = tmp_path / "out"
    (out / "plain" / ".hbrip").mkdir(parents=True)
    (out / "advanced" / ".hbrip").mkdir(parents=True)
    rows = [(str(aa / "StandaloneWindows64" / "a.bundle"), "C1",
             "Assets/Lua/Foundation/core.bytes", "TextAsset", 1)]
    _stub_index(out / "plain" / ".hbrip" / "index.sqlite", rows)
    _stub_index(out / "advanced" / ".hbrip" / "index.sqlite", rows)
    schema = tmp_path / "schema.json"
    original = json.dumps({"classes": {
        "FrozenList": {"gen": "Object", "fields": [["items", "int[]"]]}},
        "enums": []}).encode("utf-8")
    schema.write_bytes(original)
    decoded = []

    def worker(args):
        loaded = args[6]
        schema.write_bytes(b'{"classes": {}, "enums": []}')
        raw = _pack(b"\x01\x00\x00\x00\x00", inner=False)
        decoded.append(masterbin.unpack_to_obj(raw, "Frozen", schema=loaded))
        return (args[0], "done", 0, {})

    monkeypatch.setattr("hbrip.presets._preset_worker", worker)
    monkeypatch.setattr("hbrip.scheduler.run", lambda args, fn, **_k: [fn(a) for a in args])
    plain = main(["translation", str(game), str(out / "plain"), "--schema", str(schema)])
    schema.write_bytes(original)
    advanced = main(["advanced", "translation", "--game", str(game), "--out", str(out / "advanced"),
                     "--schema", str(schema)])
    assert plain == 0 and advanced == 0
    assert decoded == [{"items": []}, {"items": []}]
    for name in ("plain", "advanced"):
        report = json.loads((out / name / "translation" / "_report.json").read_text(encoding="utf-8"))
        assert report["schemaDigest"] == __import__("hashlib").sha256(original).hexdigest()


def test_cli_translation_resolve_only_roots(tmp_path):
    aa, out = _aa_with_index(tmp_path)
    rc = main(["translation", "--aa", str(aa), "--out", str(out),
               "--resolve-only", "--roots", "lua"])
    assert rc == 0
    got = set((out / "translation" / "_bundles.txt").read_text(encoding="utf-8").split())
    assert got == {"a.bundle", "b.bundle"}   # base lua + ko overlay both under 'lua'
