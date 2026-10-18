def test_rerunning_a_category_skips_what_it_finished(monkeypatch, tmp_path):
    """Running images twice extracts each bundle once."""
    from hbrip import simple
    game = tmp_path / "game"
    (game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64").mkdir(parents=True)
    bundle = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64" / "a.bundle"
    bundle.write_bytes(b"bundle-bytes")
    out = tmp_path / "out"

    import hbrip.index as index
    import hbrip.cli as cli
    extracted = []

    def fake_build(bundles, db, **k):
        import sqlite3
        con = sqlite3.connect(db)
        con.executescript(
            "CREATE TABLE IF NOT EXISTS asset(bundle TEXT, cab TEXT, asset_path TEXT, type TEXT, path_id INTEGER);"
            "CREATE TABLE IF NOT EXISTS cab(cab TEXT PRIMARY KEY, bundle TEXT);"
            "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);"
            "CREATE TABLE IF NOT EXISTS done_bundle(bundle TEXT PRIMARY KEY);")
        con.execute("INSERT INTO asset VALUES(?,?,?,?,?)",
                    (str(bundle), "C", "Assets/X.png", "Texture2D", 1))
        con.execute("INSERT INTO asset VALUES(?,?,?,?,?)",
                    (str(bundle), "C", "Assets/X.obj", "Mesh", 2))
        con.commit(); con.close()

    monkeypatch.setattr(index, "build_index", fake_build)
    monkeypatch.setattr(cli, "_extract_worker",
                        lambda args: extracted.append(args[0]) or (args[0], "done", 1, {}))
    monkeypatch.setattr(cli, "_bar", lambda total, desc: (_Null(), None))

    # --workers 1 keeps the scheduler in-process: the fake worker is a local
    # lambda, which a process pool cannot pickle.
    assert simple.run(["images", str(game), str(out), "--workers", "1"]) == 0
    assert extracted == [str(bundle)]
    assert simple.run(["images", str(game), str(out), "--workers", "1"]) == 0
    assert extracted == [str(bundle)]   # the second images run found it done


def test_a_category_does_not_satisfy_a_different_one(monkeypatch, tmp_path):
    """images finishing a bundle must not stop models extracting the mesh in it."""
    from hbrip import simple
    game = tmp_path / "game"
    (game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64").mkdir(parents=True)
    bundle = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64" / "a.bundle"
    bundle.write_bytes(b"bundle-bytes")
    out = tmp_path / "out"

    import hbrip.index as index
    import hbrip.cli as cli
    extracted = []

    def fake_build(bundles, db, **k):
        import sqlite3
        con = sqlite3.connect(db)
        con.executescript(
            "CREATE TABLE IF NOT EXISTS asset(bundle TEXT, cab TEXT, asset_path TEXT, type TEXT, path_id INTEGER);"
            "CREATE TABLE IF NOT EXISTS cab(cab TEXT PRIMARY KEY, bundle TEXT);"
            "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);"
            "CREATE TABLE IF NOT EXISTS done_bundle(bundle TEXT PRIMARY KEY);")
        con.execute("INSERT INTO asset VALUES(?,?,?,?,?)",
                    (str(bundle), "C", "Assets/X.png", "Texture2D", 1))
        con.execute("INSERT INTO asset VALUES(?,?,?,?,?)",
                    (str(bundle), "C", "Assets/X.mesh", "Mesh", 2))
        con.commit(); con.close()

    monkeypatch.setattr(index, "build_index", fake_build)
    monkeypatch.setattr(cli, "_extract_worker",
                        lambda args: extracted.append(args[2:4]) or (args[0], "done", 1, {}))
    monkeypatch.setattr(cli, "_bar", lambda total, desc: (_Null(), None))

    assert simple.run(["images", str(game), str(out), "--workers", "1"]) == 0
    assert simple.run(["models", str(game), str(out), "--workers", "1"]) == 0
    assert [e[1] for e in extracted] == [["Texture2D", "Sprite"], ["Mesh"]]


class _Null:
    def __enter__(self): return self
    def __exit__(self, *a): return False
    def advance(self, *a): pass
