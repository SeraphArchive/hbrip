import sqlite3
import pathlib
import hbrip.cli as cli
from hbrip.catalog import _CATALOG_SCHEMA


def _make_catalog_db(path):
    con = sqlite3.connect(str(path))
    con.executescript(_CATALOG_SCHEMA)
    con.execute("INSERT INTO address VALUES('Assets/Y.prefab', 'a.bundle')")
    con.execute("INSERT INTO address VALUES('Assets/Z.prefab', 'c.bundle')")
    con.execute("INSERT INTO bundle_dep VALUES('a.bundle', 'b.bundle')")
    con.commit()
    con.close()


def _setup(tmp_path):
    (tmp_path / "index.sqlite").write_bytes(b"")          # empty index (Index just connects)
    _make_catalog_db(tmp_path / "catalog.sqlite")
    bdir = tmp_path / "sw"
    bdir.mkdir()
    for n in ("a.bundle", "b.bundle", "c.bundle"):
        (bdir / n).write_bytes(b"x")
    return bdir


def _run_capture(monkeypatch, tmp_path, bdir, extra):
    captured = {}
    monkeypatch.setattr(cli.scheduler, "run",
                        lambda args, fn, **k: captured.update(targets=[x[0] for x in args]))
    parser = cli._build_extract_parser_for_test()
    argv = ["--bundles", str(bdir), "--db", str(tmp_path / "index.sqlite"),
            "--out", str(tmp_path / "o"), "--ledger", str(tmp_path / "l.sqlite")] + extra
    cli.cmd_extract(parser.parse_args(argv))
    return sorted(pathlib.Path(t).name for t in captured.get("targets", []))


def test_extract_address_resolves_owner_plus_deps(monkeypatch, tmp_path):
    bdir = _setup(tmp_path)
    assert _run_capture(monkeypatch, tmp_path, bdir, ["--address", "Assets/Y.prefab"]) == \
        ["a.bundle", "b.bundle"]


def test_extract_address_glob(monkeypatch, tmp_path):
    bdir = _setup(tmp_path)
    assert _run_capture(monkeypatch, tmp_path, bdir, ["--address-glob", "Assets/Y*"]) == \
        ["a.bundle", "b.bundle"]


def test_extract_label_is_a_key(monkeypatch, tmp_path):
    bdir = _setup(tmp_path)
    assert _run_capture(monkeypatch, tmp_path, bdir, ["--label", "Assets/Z.prefab"]) == \
        ["c.bundle"]


def test_extract_no_selector_uses_all_bundles(monkeypatch, tmp_path):
    bdir = _setup(tmp_path)
    assert _run_capture(monkeypatch, tmp_path, bdir, []) == ["a.bundle", "b.bundle", "c.bundle"]


def test_extract_truncates_stale_skiplog_on_fresh_run(monkeypatch, tmp_path):
    bdir = _setup(tmp_path)
    out = tmp_path / "o"
    out.mkdir()
    (out / "_skipped.log").write_text("STALE\n", encoding="utf-8")
    monkeypatch.setattr(cli.scheduler, "run", lambda *a, **k: None)
    parser = cli._build_extract_parser_for_test()
    a = parser.parse_args(["--bundles", str(bdir), "--db", str(tmp_path / "index.sqlite"),
                           "--out", str(out), "--ledger", str(tmp_path / "l.sqlite")])
    cli.cmd_extract(a)
    assert not (out / "_skipped.log").exists()   # fresh run cleared the stale log

