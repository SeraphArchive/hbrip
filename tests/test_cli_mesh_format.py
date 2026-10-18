"""The --mesh-format choice must reach extract_bundle through the worker tuple."""
import hbrip.cli as cli


def test_extract_worker_passes_mesh_format(monkeypatch):
    seen = {}

    def fake_extract_bundle(target, db, out, types, path_glob=None, mesh_format="glb",
                            catalog_db=None, max_bundles=None, counts=None):
        seen["mesh_format"] = mesh_format
        return []

    monkeypatch.setattr(cli._extract, "extract_bundle", fake_extract_bundle)
    # worker tuple carries (target, db, out, types, path_glob, mesh_format, catalog_db, max_bundles)
    cli._extract_worker(("t.bundle", "i.sqlite", "out", None, None, "obj", None, None))
    assert seen["mesh_format"] == "obj"


def test_extract_parser_defaults_to_glb():
    ap = cli._build_extract_parser_for_test()
    a = ap.parse_args(["--bundles", "b", "--db", "d", "--out", "o", "--ledger", "l"])
    assert a.mesh_format == "glb"
    a2 = ap.parse_args(["--bundles", "b", "--db", "d", "--out", "o", "--ledger", "l",
                        "--mesh-format", "both"])
    assert a2.mesh_format == "both"
