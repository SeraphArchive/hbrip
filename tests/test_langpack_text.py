import json
from hbrip.langpack import text
from hbrip.langpack.text import md5u


def _ov(p, items):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps({"items": [{"label": l, "text": t} for l, t in items]}), encoding="utf-8")


def _lua(p, body):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(body, encoding="utf-8")


def test_fill_text_pairs_positionally(tmp_path):
    g, s = tmp_path / "g", tmp_path / "s"
    ja0, ja1 = "あ", "い"
    _lua(g / "translation/ja/lua/F/x.lua", f'a=[[{ja0}]] b=[[{ja1}]]')
    _ov(g / "translation/ko/lua/F/x_ko.json", [(md5u(ja0), "ko0"), (md5u(ja1), "ko1")])
    _lua(s / "translation/en/lua/F/x.lua", 'a=[[EN0]] b=[[EN1]]')
    out, rep = text.fill_text(g, s, "en", ref_lang="ko", base_lang="ja")
    assert out == {md5u(ja0): "EN0", md5u(ja1): "EN1"}
    assert rep["filled_primary"] == 2


def test_fuzzy_alignment_recovers_drift_via_anchors(tmp_path):
    # en file has an EXTRA trailing string (count mismatch), but the dialogue is
    # anchored by the shared "VC_x"/"VC_y" tokens so it still pairs.
    g, s = tmp_path / "g", tmp_path / "s"
    _lua(g / "translation/ja/lua/F/x.lua", 'Talk([[あ]],"VC_x") Talk([[い]],"VC_y")')
    _lua(s / "translation/en/lua/F/x.lua",
         'Talk([[EN_A]],"VC_x") Talk([[EN_B]],"VC_y") Note([[added]])')
    _ov(g / "translation/ko/lua/F/x_ko.json", [(md5u("あ"), "ko0"), (md5u("い"), "ko1")])
    out, rep = text.fill_text(g, s, "en", ref_lang="ko", base_lang="ja")
    assert out == {md5u("あ"): "EN_A", md5u("い"): "EN_B"}


def test_cross_file_label_filled_from_other_file(tmp_path):
    # label lives in file X's overlay, but its ja string is only in file Y's base.
    g, s = tmp_path / "g", tmp_path / "s"
    _lua(g / "translation/ja/lua/X.lua", 'a=[[onlyX]]')
    _lua(g / "translation/ja/lua/Y.lua", 'a=[[shared]]')
    _lua(s / "translation/en/lua/X.lua", 'a=[[ONLYX]]')
    _lua(s / "translation/en/lua/Y.lua", 'a=[[SHARED]]')
    # X's overlay references the label whose source is "shared" (in Y)
    _ov(g / "translation/ko/lua/X_ko.json", [(md5u("shared"), "ko-shared")])
    out, _rep = text.fill_text(g, s, "en", ref_lang="ko", base_lang="ja")
    assert out[md5u("shared")] == "SHARED"


def test_fill_unequal_no_anchor_is_conservative(tmp_path):
    # no shared anchor + unequal counts -> nothing paired (never mis-pair)
    g, s = tmp_path / "g", tmp_path / "s"
    _lua(g / "translation/ja/lua/F/x.lua", 'a=[[あ]] b=[[い]]')
    _ov(g / "translation/ko/lua/F/x_ko.json", [(md5u("あ"), "ko0")])
    _lua(s / "translation/en/lua/F/x.lua", 'a=[[EN0]]')   # 1 token, no anchor
    out, _rep = text.fill_text(g, s, "en", ref_lang="ko", base_lang="ja")
    assert out == {}


def test_fill_zhcn_fallback_uses_zhconv(tmp_path):
    g, s = tmp_path / "g", tmp_path / "s"
    _lua(g / "translation/ja/lua/F/x.lua", 'a=[[あ]]')
    lab = md5u("あ")
    _ov(g / "translation/ko/lua/F/x_ko.json", [(lab, "ko0")])
    out, rep = text.fill_text(g, s, "zhCN", ref_lang="ko", base_lang="ja",
                              fallback="zhTW", fallback_texts={lab: "顏色"})
    assert out[lab] == "颜色"           # Traditional 顏色 -> Simplified 颜色
    assert rep["filled_fallback"] == 1
