import sqlite3

from hbrip.cli import main


def _stub_index(db, rows):
    con = sqlite3.connect(str(db))
    con.executescript(
        "CREATE TABLE asset(bundle TEXT, cab TEXT, asset_path TEXT, type TEXT, path_id INTEGER);"
        "CREATE TABLE cab(cab TEXT PRIMARY KEY, bundle TEXT);"
        "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);"
        "CREATE TABLE done_bundle(bundle TEXT PRIMARY KEY);")
    con.executemany("INSERT INTO asset VALUES(?,?,?,?,?)", rows)
    con.commit(); con.close()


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


def test_cli_translation_resolve_only_roots(tmp_path):
    aa, out = _aa_with_index(tmp_path)
    rc = main(["translation", "--aa", str(aa), "--out", str(out),
               "--resolve-only", "--roots", "lua"])
    assert rc == 0
    got = set((out / "translation" / "_bundles.txt").read_text(encoding="utf-8").split())
    assert got == {"a.bundle", "b.bundle"}   # base lua + ko overlay both under 'lua'
