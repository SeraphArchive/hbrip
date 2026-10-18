import json
from hbrip.langpack import build, mapper


def _font_cfg(p, entries):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps({"localizeFontDataList": entries}), encoding="utf-8")


def test_read_font_config(tmp_path):
    p = tmp_path / "LoadLocalizeFontConfig.asset.json"
    _font_cfg(p, [{"name": "UI", "path": "Assets/UI/Localize/ko/Font/ko_UI.asset", "type": 0}])
    assert mapper.read_font_config(p)[0]["name"] == "UI"


def test_build_fonts(tmp_path):
    g, s, out = tmp_path / "g", tmp_path / "s", tmp_path / "out"
    (g / "translation/ko/lua").mkdir(parents=True, exist_ok=True)
    # source provides a base font asset whose stem matches the key
    fa = s / "assets/Assets/UI/Font/zhCN_UI.asset.json"
    fa.parent.mkdir(parents=True, exist_ok=True); fa.write_text("{}", encoding="utf-8")
    # key is "zhCN_UI" so it resolves by base-stem
    _font_cfg(g / "assets/Assets/UI/Localize/ko/LoadLocalizeFontConfig.asset.json",
              [{"name": "zhCN_UI", "path": "Assets/UI/Localize/ko/Font/ko_UI.asset", "type": 0}])
    build.build_langpack(g, s, "zhCN", out, ref_lang="ko", do_fonts=True)
    assert (out / "langpack/zhCN/fonts/zhCN_UI.asset.json").exists()
    cfg = json.loads((out / "langpack/zhCN/fonts/LoadLocalizeFontConfig.json").read_text(encoding="utf-8"))
    assert cfg["localizeFontDataList"][0]["name"] == "zhCN_UI"
    rep = json.loads((out / "langpack/zhCN/_langpack_report.json").read_text(encoding="utf-8"))
    assert rep["fonts"]["resolved"] == 1
