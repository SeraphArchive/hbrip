import UnityPy
from hbrip import config  # noqa
from hbrip import lua
from hbrip.exporters import get_exporter
from hbrip.naming import output_path_for
from hbrip.index import build_index
from hbrip.extract import extract_bundle
from hbrip import exporters


def test_looks_like_text():
    assert lua.looks_like_text(b"local x = 1\n") is True
    assert lua.looks_like_text(bytes(range(256))) is False



def test_lua_bytes_decrypted(samples, tmp_path):
    env = UnityPy.load(str(samples / "bsmp" / "3a243791ab55618a9772c243885583fb.bundle"))
    cont = {}
    for o in env.objects:
        if o.type.name == "AssetBundle":
            for e in o.read_typetree().get("m_Container", []):
                cont[e[1]["asset"]["m_PathID"]] = e[0]
    obj = next(o for o in env.objects if o.type.name == "TextAsset"
               and cont.get(o.path_id, "").endswith("AC34_DayTransition04.bytes"))
    dst = output_path_for(obj, cont, tmp_path, "")
    get_exporter("TextAsset")(obj, dst)
    txt = dst.read_bytes()
    assert b"ROUTINE" in txt and b"Exit" in txt


def test_lua_extract_dot_lua_deobfuscated_with_namemap(samples, tmp_path):
    """Full pipeline: a decrypted Lua TextAsset must land as `.lua`, have its
    minified locals semantically renamed, leave dialogue/voice strings intact,
    and emit a <name>.lua.namemap.json sidecar."""
    src = samples / "bsmp"
    target = str(src / "74a66ddd07c5bea6cddbc4e8681f1f46.bundle")
    db = tmp_path / "idx.sqlite"
    out = tmp_path / "out"
    build_index(sorted(src.glob("*.bundle")), db)
    extract_bundle(target, db, out, set(exporters.supported_types()))

    lua_path = (out / "Assets" / "Lua" / "Jamaisvu" / "MemoryStory"
                / "MTsukishiro" / "MemoryStory_01_MTsukishiro.lua")
    assert lua_path.exists(), f"expected .lua output at {lua_path}"
    text = lua_path.read_text(encoding="utf-8", errors="surrogateescape")
    # deobfuscated identifier present
    assert "char_" in text
    # CRITICAL: dialogue + voice id inside the string literal are untouched,
    # and the speaker local was renamed semantically.
    assert ('Adv.talk(char_MTsukishiro,'
            '"貴様がここに来たということは…お楽しみの時間ということか。",'
            '"VC_Jamaisvu_00000_v002_MTsukishiro")') in text

    side = lua_path.with_name(lua_path.name + ".namemap.json")
    assert side.exists(), f"expected namemap sidecar at {side}"
    import json
    mp = json.loads(side.read_text(encoding="utf-8"))
    assert mp and any(v.startswith("char_") for v in mp.values())


def test_luatolocalize_bin_decoded_to_json(samples, tmp_path):
    """Files under Assets/Lua/Localize/LuaToLocalizeBin/*.bytes are MasterBin
    (LuaToLocalizeTableList), NOT XLua scripts. They must decode to <name>.json
    with {label,text} rows, not be written out still-encrypted (as .lua)."""
    import os, json, pytest
    from hbrip.extract import _temp_path, _textasset_dst

    sample = samples / "luatolocalize_work" / "MC04_01_01_01_zhTW.lua"
    if not sample.exists():
        pytest.skip(f"LuaToLocalize sample not found at {sample}")
    raw = sample.read_bytes()

    class _FD:
        def __init__(self, b): self.m_Script = b
    class _FT:
        name = "TextAsset"
    class _FO:
        type = _FT()
        def __init__(self, pid, b): self.path_id = pid; self._b = b
        def read(self): return _FD(self._b)

    # NOTE the game's real, inconsistent casing: `LuaToLocaLizeBin` (capital L).
    # A case-sensitive `/LuaToLocalizeBin/` check silently fell through to the XLua
    # path and wrote the still-encrypted MasterBin bytes out as `.lua`.
    cpath = "Assets/Lua/Localize/LuaToLocaLizeBin/MC04_01_01_01_zhTW.bytes"
    obj = _FO(1, raw)
    cont = {1: cpath}

    # Mirror extract_bundle's per-object contract: extract names the dst from the
    # container path, the exporter writes to a ".part" tmp and returns the final
    # suffix, then extract renames tmp -> <stem><suffix>.
    dst = output_path_for(obj, cont, tmp_path, "")
    dst = _textasset_dst(dst, cpath)
    tmp = _temp_path(dst)
    ret = get_exporter("TextAsset")(obj, tmp)
    final = dst if not ret else dst.with_name(dst.stem + ret)
    os.replace(tmp, final)

    assert final.name == "MC04_01_01_01_zhTW.json", f"got {final.name}"
    data = json.loads(final.read_text(encoding="utf-8"))
    items = data.get("items") or []
    assert any(it.get("text") == "到門衛所去吧！" for it in items), items[:3]
    # the raw encrypted bytes must not survive alongside as a .lua
    assert not final.with_suffix(".lua").exists()


def test_excel_masterbin_pipeline_to_json(tmp_path):
    """A schema-known Excel/MasterBin table must survive the real extract contract
    (the ".bytes"->".lua" rename + ".part" temp) and land as <name>.json equal to
    a direct decode — not as .bin or an orphaned <name>.part.json."""
    import os, json, pathlib
    from hbrip import masterbin
    from hbrip.extract import _temp_path, _textasset_dst

    name = "MasterOctopusHuntingEnemy"
    from tests.inputs import fixture_file
    raw = fixture_file("masterbin", f"{name}.bytes").read_bytes()
    assert masterbin.has_schema(name)

    class _FD:
        def __init__(self, b): self.m_Script = b
    class _FT:
        name = "TextAsset"
    class _FO:
        type = _FT()
        def __init__(self, pid, b): self.path_id = pid; self._b = b
        def read(self): return _FD(self._b)

    cpath = f"Assets/Excel/MasterBin/{name}.bytes"
    obj = _FO(1, raw)
    cont = {1: cpath}

    # Mirror extract_bundle's per-object contract.
    dst = output_path_for(obj, cont, tmp_path, "")
    dst = _textasset_dst(dst, cpath)
    tmp = _temp_path(dst)
    ret = get_exporter("TextAsset")(obj, tmp)
    final = dst if not ret else dst.with_name(dst.stem + ret)
    os.replace(tmp, final)

    assert final.name == f"{name}.json", f"got {final.name}"
    assert json.loads(final.read_text(encoding="utf-8")) == masterbin.unpack_to_obj(raw, name)


def test_non_lua_bytes_kept_raw_not_dot_lua(tmp_path):
    """A `.bytes` TextAsset OUTSIDE Assets/Lua/ (e.g. a VFX-graph *.vfxb.bytes) is
    NOT an XLua script. It must be written raw under its real extension
    (`Foo.vfxb`), never renamed to `.lua` with the binary payload intact."""
    import os
    from hbrip.extract import _temp_path, _textasset_dst

    payload = bytes(range(256)) * 4  # binary, not base64, not text

    class _FD:
        def __init__(self, b): self.m_Script = b
    class _FT:
        name = "TextAsset"
    class _FO:
        type = _FT()
        def __init__(self, pid, b): self.path_id = pid; self._b = b
        def read(self): return _FD(self._b)

    cpath = "Assets/Contents/Effect/Adventure/Parry/Parry.vfxb.bytes"
    obj = _FO(1, payload)
    cont = {1: cpath}

    dst = output_path_for(obj, cont, tmp_path, "")
    dst = _textasset_dst(dst, cpath)
    tmp = _temp_path(dst)
    ret = get_exporter("TextAsset")(obj, tmp)
    final = dst if not ret else dst.with_name(dst.stem + ret)
    os.replace(tmp, final)

    assert final.name == "Parry.vfxb", f"got {final.name}"
    assert final.read_bytes() == payload
    assert not final.with_suffix(".lua").exists()
    assert not final.parent.joinpath("Parry.vfxb.lua").exists()

