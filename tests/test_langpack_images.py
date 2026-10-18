import json
from hbrip.langpack import mapper, assets


def test_read_image_config(tmp_path):
    p = tmp_path / "LoadLocalizeImageConfig.asset.json"
    p.write_text(json.dumps({"localizeImageDataList": [
        {"imageName": "Foo", "path": "Assets/UI/Localize/ko/T/Foo_ko.png",
         "localizeImageName": "Foo_ko", "type": 0}]}), encoding="utf-8")
    rows = mapper.read_image_config(p)
    assert rows[0]["imageName"] == "Foo" and rows[0]["type"] == 0


def test_resolve_source_base_asset(tmp_path):
    # source build has no Localize/en; base art named Foo.png lives in base assets
    s = tmp_path / "s"
    base = s / "assets/Assets/Contents/Image/Cards/Foo.png"
    base.parent.mkdir(parents=True, exist_ok=True)
    base.write_bytes(b"ENPNG")
    got = assets.resolve_source_asset(s, "en", "Assets/UI/Localize/ko/T/Foo_ko.png", "Foo")
    assert got is not None and got.read_bytes() == b"ENPNG"


def test_copy_asset(tmp_path):
    src = tmp_path / "a.png"; src.write_bytes(b"X")
    dst = tmp_path / "out/sub/a.png"
    assets.copy_asset(src, dst)
    assert dst.read_bytes() == b"X"
