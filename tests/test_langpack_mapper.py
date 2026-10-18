import json
from hbrip.langpack import mapper


def _write_overlay(p, items):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps({"items": [{"label": l, "text": t} for l, t in items]}),
                 encoding="utf-8")


def test_read_overlay(tmp_path):
    p = tmp_path / "x_ko.json"
    _write_overlay(p, [("AAA", "안녕"), ("BBB", "world")])
    assert mapper.read_overlay(p) == [("AAA", "안녕"), ("BBB", "world")]


def test_overlay_files_and_base_path(tmp_path):
    root = tmp_path
    _write_overlay(root / "translation/ko/lua/Story/S1/S1_00_ko.json", [("A", "x")])
    files = mapper.overlay_files(root, "ko")
    assert set(files) == {"Story/S1/S1_00"}
    assert files["Story/S1/S1_00"].name == "S1_00_ko.json"
    assert mapper.base_lua_path(root, "ja", "Story/S1/S1_00").as_posix().endswith(
        "translation/ja/lua/Story/S1/S1_00.lua")


def test_build_text_template_unions_langs(tmp_path):
    root = tmp_path
    _write_overlay(root / "translation/ko/lua/F/core_ko.json", [("A", "ko-a"), ("B", "ko-b")])
    _write_overlay(root / "translation/zhTW/lua/F/core_zhTW.json", [("A", "tw-a"), ("C", "tw-c")])
    tmpl = mapper.build_text_template(root, ("ko", "zhTW"))
    assert tmpl["A"] == {"ko": "ko-a", "zhTW": "tw-a"}
    assert tmpl["B"] == {"ko": "ko-b"}
    assert tmpl["C"] == {"zhTW": "tw-c"}
