from hbrip.cli import main


def test_all_mode_dispatch(monkeypatch, tmp_path):
    called = {}
    import hbrip.cli as c

    def fake_run_all(game, out, **k):
        called["a"] = (str(game), str(out))
        return 0

    monkeypatch.setattr(c, "run_all", fake_run_all)
    rc = main([str(tmp_path / "game"), str(tmp_path / "out")])  # two positionals, no subcommand
    assert rc == 0 and called["a"] == (str(tmp_path / "game"), str(tmp_path / "out"))


def test_subcommands_still_work(monkeypatch, tmp_path):
    import hbrip.cli as c
    monkeypatch.setattr(c, "cmd_index", lambda a: 0)
    assert main(["index", "--bundles", str(tmp_path), "--db", str(tmp_path / "x.sqlite")]) == 0
