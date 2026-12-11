from hbrip_worker.naming import output_path_for


class FakeObj:
    def __init__(self, path_id, type_name):
        self.path_id = path_id
        self.type = type(self).T(type_name)

    class T:
        def __init__(self, n):
            self.name = n


def test_named(tmp_path):
    o = FakeObj(5, "TextAsset")
    p = output_path_for(o, {5: "Assets/Lua/x.bytes"}, tmp_path, ".bytes")
    assert p == tmp_path / "Assets" / "Lua" / "x.bytes"


def test_unnamed(tmp_path):
    o = FakeObj(9, "Texture2D")
    p = output_path_for(o, {}, tmp_path, ".png")
    assert p == tmp_path / "_unnamed" / "Texture2D" / "9.png"


def test_dedupe(tmp_path):
    from hbrip_worker.naming import dedupe
    used = set()
    a = dedupe(tmp_path/"Assets"/"x.png", used, 5)
    b = dedupe(tmp_path/"Assets"/"x.png", used, 9)   # same path, different asset
    assert a == tmp_path/"Assets"/"x.png"
    assert b == tmp_path/"Assets"/"x__9.png"
    assert a != b
