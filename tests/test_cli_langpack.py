import json
from hbrip.cli import main
from hbrip.langpack.text import md5u


def _ov(p, items):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps({"items": [{"label": l, "text": t} for l, t in items]}), encoding="utf-8")


def _lua(p, body):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(body, encoding="utf-8")


def test_cli_make_langpack_text(tmp_path):
    g, s, out = tmp_path / "g", tmp_path / "s", tmp_path / "out"
    _lua(g / "translation/ja/lua/F/x.lua", 'a=[[あ]]')
    _ov(g / "translation/ko/lua/F/x_ko.json", [(md5u("あ"), "ko0")])
    _lua(s / "translation/en/lua/F/x.lua", 'a=[[EN0]]')
    rc = main(["make-langpack", "--target", "en", "--global-dir", str(g),
               "--source-dir", str(s), "--out", str(out), "--text-only"])
    assert rc == 0
    overlay = json.loads((out / "langpack/en/text/overlay.json").read_text(encoding="utf-8"))
    assert overlay == {md5u("あ"): "EN0"}
