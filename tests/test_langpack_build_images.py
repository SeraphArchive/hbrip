import json
from hbrip.langpack import build


def _img_cfg(p, entries):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps({"localizeImageDataList": entries}), encoding="utf-8")


def test_build_images(tmp_path):
    g, s, out = tmp_path / "g", tmp_path / "s", tmp_path / "out"
    # global ko image config: one localizable image "Foo"
    _img_cfg(g / "assets/Assets/UI/Localize/ko/LoadLocalizeImageConfig.asset.json",
             [{"imageName": "Foo", "path": "Assets/UI/Localize/ko/T/Foo_ko.png",
               "localizeImageName": "Foo_ko", "type": 0}])
    # minimal text inputs so the text pass is a no-op
    (g / "translation/ko/lua").mkdir(parents=True, exist_ok=True)
    # source en base art
    base = s / "assets/Assets/Contents/Image/Foo.png"
    base.parent.mkdir(parents=True, exist_ok=True); base.write_bytes(b"ENPNG")
    build.build_langpack(g, s, "en", out, ref_lang="ko", do_images=True)
    img = out / "langpack/en/images/Foo_en.png"
    assert img.read_bytes() == b"ENPNG"
    cfg = json.loads((out / "langpack/en/images/LoadLocalizeImageConfig.json").read_text(encoding="utf-8"))
    e = cfg["localizeImageDataList"][0]
    assert e["imageName"] == "Foo" and e["localizeImageName"] == "Foo_en"
    assert e["path"] == "images/Foo_en.png"
    mp = json.loads((out / "mapper.json").read_text(encoding="utf-8"))
    assert mp["images"][0]["imageName"] == "Foo" and mp["images"][0]["en"] == "images/Foo_en.png"
