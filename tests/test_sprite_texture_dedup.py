"""Sprite + Texture2D collision handling.

Every imported sprite produces two objects at one container path: the source
Texture2D and the cropped Sprite. They are kept as `Foo.png` (texture) and
`Foo.sprite.png` (sprite), deterministically -- and the sprite is dropped when
it is byte-identical to the texture.
"""
import types
import pathlib

from hbrip_worker.extract import (
    _sprite_texture_shared,
    _sprite_dst,
    _dedup_identical_sprite,
)


def _obj(type_name, path_id):
    return types.SimpleNamespace(type=types.SimpleNamespace(name=type_name), path_id=path_id)


def test_shared_paths_detected():
    cont = {1: "Assets/Img/Foo.png", 2: "Assets/Img/Foo.png", 3: "Assets/Img/Bar.png", 4: "Assets/Atlas.png"}
    env = types.SimpleNamespace(objects=[
        _obj("Sprite", 1),       # Foo: sprite + texture -> shared
        _obj("Texture2D", 2),
        _obj("Sprite", 3),       # Bar: sprite only (atlas) -> not shared
        _obj("Texture2D", 4),    # Atlas: texture only -> not shared
    ])
    assert _sprite_texture_shared(env, cont) == {"Assets/Img/Foo.png"}


def test_sprite_dst_infix():
    assert _sprite_dst(pathlib.Path("a/b/Foo.png")).name == "Foo.sprite.png"


def _write(p, b):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_bytes(b)


def test_dedup_removes_identical_sprite_when_texture_written_second(tmp_path):
    tex = tmp_path / "Foo.png"
    spr = tmp_path / "Foo.sprite.png"
    _write(spr, b"PNGDATA-identical")
    _write(tex, b"PNGDATA-identical")
    written = [str(spr), str(tex)]
    _dedup_identical_sprite(tex, "Texture2D", written)  # texture lands second
    assert tex.exists() and not spr.exists()
    assert str(spr) not in written and str(tex) in written


def test_dedup_removes_identical_sprite_when_sprite_written_second(tmp_path):
    tex = tmp_path / "Foo.png"
    spr = tmp_path / "Foo.sprite.png"
    _write(tex, b"same-bytes")
    _write(spr, b"same-bytes")
    written = [str(tex), str(spr)]
    _dedup_identical_sprite(spr, "Sprite", written)  # sprite lands second
    assert tex.exists() and not spr.exists()
    assert str(spr) not in written


def test_dedup_keeps_both_when_different(tmp_path):
    tex = tmp_path / "Foo.png"
    spr = tmp_path / "Foo.sprite.png"
    _write(tex, b"full-padded-texture-bytes")
    _write(spr, b"tight-cropped-sprite")
    written = [str(tex), str(spr)]
    _dedup_identical_sprite(tex, "Texture2D", written)
    assert tex.exists() and spr.exists()
    assert str(spr) in written and str(tex) in written


def test_dedup_noop_when_texture_is_dds(tmp_path):
    # Texture2D that UnityPy can't render to PNG falls back to .dds; there is no
    # Foo.png to compare against, so the sprite must be left intact.
    dds = tmp_path / "Foo.dds"
    spr = tmp_path / "Foo.sprite.png"
    _write(dds, b"DDS")
    _write(spr, b"DDS")
    written = [str(dds), str(spr)]
    _dedup_identical_sprite(dds, "Texture2D", written)
    assert dds.exists() and spr.exists()
