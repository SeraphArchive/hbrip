import json
from hbrip.langpack import build
from hbrip.langpack.text import md5u


def _ov(p, items):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps({"items": [{"label": l, "text": t} for l, t in items]}), encoding="utf-8")


def _lua(p, body):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(body, encoding="utf-8")


def test_build_langpack_text(tmp_path):
    g, s, out = tmp_path / "g", tmp_path / "s", tmp_path / "out"
    _lua(g / "translation/ja/lua/F/x.lua", 'a=[[あ]]')
    _ov(g / "translation/ko/lua/F/x_ko.json", [(md5u("あ"), "ko0")])
    _lua(s / "translation/en/lua/F/x.lua", 'a=[[EN0]]')
    rep = build.build_langpack(g, s, "en", out, ref_lang="ko")
    overlay = json.loads((out / "langpack/en/text/overlay.json").read_text(encoding="utf-8"))
    assert overlay == {md5u("あ"): "EN0"}
    mp = json.loads((out / "mapper.json").read_text(encoding="utf-8"))
    assert mp["text"][md5u("あ")]["ko"] == "ko0"
    assert mp["text"][md5u("あ")]["en"] == "EN0"
    assert (out / "langpack/en/_langpack_report.json").exists()
    assert rep["filled_primary"] == 1
