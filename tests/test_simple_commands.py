import pytest
from hbrip import simple


def _install(tmp_path):
    aa = tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64"
    aa.mkdir(parents=True)
    (aa.parent.parent / "Sound").mkdir()
    return tmp_path


def test_command_table_matches_spec():
    assert set(simple.COMMANDS) == {
        "unpack", "scripts", "translation", "images", "models",
        "text", "fonts", "prefabs", "data", "audio", "movies",
    }
    assert simple.COMMANDS["images"]["types"] == ["Texture2D", "Sprite"]
    assert simple.COMMANDS["models"]["types"] == ["Mesh"]
    assert simple.COMMANDS["text"]["types"] == ["TextAsset"]
    assert simple.COMMANDS["fonts"]["types"] == ["Font"]
    assert simple.COMMANDS["prefabs"]["types"] == ["GameObject"]
    assert simple.COMMANDS["scripts"]["preset"] == "gamedata"
    assert simple.COMMANDS["audio"]["video"] is False
    assert simple.COMMANDS["movies"]["video"] is True


def test_partial_asset_commands_cover_every_supported_type():
    from hbrip import exporters
    groups = {name: set(simple.asset_types(name)) for name, spec in simple.COMMANDS.items()
              if spec["kind"] == "assets"}
    assert set.union(*groups.values()) == exporters.supported_types()
    assert {"MonoBehaviour", "ScriptableObject", "Material", "AnimationClip"} <= groups["data"]
    assert not groups["data"].intersection(set.union(*(types for name, types in groups.items()
                                                     if name != "data")))


def test_data_picks_up_new_exporters_until_another_command_covers_them(monkeypatch):
    from hbrip import exporters
    monkeypatch.setitem(exporters._REGISTRY, "NewAsset", lambda *a: None)
    assert "NewAsset" in simple.asset_types("data")
    monkeypatch.setitem(simple.COMMANDS, "new", {"kind": "assets", "types": ["NewAsset"]})
    assert "NewAsset" not in simple.asset_types("data")


def test_data_dispatches_with_remaining_types(monkeypatch, tmp_path):
    from hbrip.cli import main
    game = _install(tmp_path)
    got = {}
    monkeypatch.setattr(simple, "run_assets",
                        lambda *a: got.update(args=a) or 0)
    out = str(tmp_path / "out")
    assert main(["data", str(game), out, "--workers", "1", "--memory-budget", "1G"]) == 0
    assert got["args"] == (game, out, simple.asset_types("data"), 1, 1024 ** 3)


def test_empty_data_remainder_does_not_extract_everything(monkeypatch, tmp_path):
    from hbrip import exporters, index
    game = _install(tmp_path)
    covered = {t for spec in simple.COMMANDS.values() for t in spec.get("types", [])}
    monkeypatch.setattr(exporters, "supported_types", lambda: covered)

    def unexpected_index(*a, **k):
        pytest.fail("an empty data selection must not index or extract all assets")

    monkeypatch.setattr(index, "build_index", unexpected_index)
    assert simple.run(["data", str(game), str(tmp_path / "out")]) == 0
    assert not (tmp_path / "out").exists()


def test_unpack_calls_run_all(monkeypatch, tmp_path):
    game = _install(tmp_path)
    import hbrip.cli as cli
    got = {}
    monkeypatch.setattr(cli, "run_all", lambda *a, **k: got.update(game=a[0], out=a[1], kw=k) or 0)
    assert simple.run(["unpack", str(game), str(tmp_path / "out"), "--format", "flac"]) == 0
    assert got["game"] == str(game)
    assert got["kw"]["audio_format"] == "flac"


def test_scripts_calls_gamedata_preset(monkeypatch, tmp_path):
    game = _install(tmp_path)
    import hbrip.presets as presets
    got = {}
    monkeypatch.setattr(presets, "run_preset", lambda *a, **k: got.update(args=a, kw=k) or 0)
    assert simple.run(["scripts", str(game), str(tmp_path / "out"), "--base-lang", "en"]) == 0
    assert got["args"][0] == "gamedata"
    assert got["args"][1].endswith("aa")
    assert got["kw"]["base_lang"] == "en"


def test_audio_extracts_sound_only(monkeypatch, tmp_path):
    game = _install(tmp_path)
    import hbrip.media as media
    import hbrip.cli as cli
    got = {}
    monkeypatch.setattr(media, "extract_media", lambda *a, **k: got.update(args=a, kw=k) or 0)
    monkeypatch.setattr(cli, "_require_tools", lambda *a, **k: None)
    assert simple.run(["audio", str(game), str(tmp_path / "out")]) == 0
    assert got["args"][0].endswith("Sound")
    assert got["kw"]["video"] is False
    assert got["kw"]["audio_format"] == "opus"


def test_movies_pass_video_flag(monkeypatch, tmp_path):
    game = _install(tmp_path)
    import hbrip.media as media
    import hbrip.cli as cli
    got = {}
    monkeypatch.setattr(media, "extract_media", lambda *a, **k: got.update(kw=k) or 0)
    monkeypatch.setattr(cli, "_require_tools", lambda *a, **k: None)
    assert simple.run(["movies", str(game), str(tmp_path / "out")]) == 0
    assert got["kw"]["video"] is True


def test_audio_wav_does_not_ask_for_ffmpeg(monkeypatch, tmp_path):
    game = _install(tmp_path)
    import hbrip.media as media
    import hbrip.cli as cli
    seen = {}
    monkeypatch.setattr(media, "extract_media", lambda *a, **k: 0)
    monkeypatch.setattr(cli, "_require_tools", lambda cats, **k: seen.update(cats=cats, kw=k))
    simple.run(["audio", str(game), str(tmp_path / "out"), "--format", "wav"])
    assert seen["kw"]["encode"] is False


def test_audio_opus_asks_for_ffmpeg(monkeypatch, tmp_path):
    game = _install(tmp_path)
    import hbrip.media as media
    import hbrip.cli as cli
    seen = {}
    monkeypatch.setattr(media, "extract_media", lambda *a, **k: 0)
    monkeypatch.setattr(cli, "_require_tools", lambda cats, **k: seen.update(kw=k))
    simple.run(["audio", str(game), str(tmp_path / "out")])
    assert seen["kw"]["encode"] is True


def test_movies_do_not_ask_for_vgmstream(monkeypatch, tmp_path):
    game = _install(tmp_path)
    import hbrip.media as media
    import hbrip.cli as cli
    seen = {}
    monkeypatch.setattr(media, "extract_media", lambda *a, **k: 0)
    monkeypatch.setattr(cli, "_require_tools", lambda cats, **k: seen.update(cats=cats))
    simple.run(["movies", str(game), str(tmp_path / "out")])
    assert "audio" not in seen["cats"]
    assert "video" in seen["cats"]


def test_images_ask_for_no_external_tool(monkeypatch, tmp_path):
    game = _install(tmp_path)
    import hbrip.cli as cli
    called = {"tools": False}
    monkeypatch.setattr(cli, "_require_tools", lambda *a, **k: called.__setitem__("tools", True))
    monkeypatch.setattr(simple, "run_assets", lambda *a, **k: 0)
    simple.run(["images", str(game), str(tmp_path / "out")])
    assert called["tools"] is False


def test_game_folder_optional_when_inside_install(monkeypatch, tmp_path):
    game = _install(tmp_path)
    import hbrip.cli as cli
    got = {}
    monkeypatch.setattr(cli, "run_all", lambda *a, **k: got.update(game=a[0]) or 0)
    monkeypatch.chdir(game)
    assert simple.run(["unpack", str(tmp_path / "out")]) == 0
    assert got["game"] == str(game)


def test_legacy_translation_flags_reach_the_old_command(monkeypatch, tmp_path):
    """`translation --aa` is the existing subcommand, not the plain command."""
    import hbrip.cli as cli
    monkeypatch.setattr(cli, "cmd_translation", lambda a: 0)
    assert cli.main(["translation", "--aa", str(tmp_path), "--out", str(tmp_path / "out"),
                     "--resolve-only"]) == 0


def test_old_audio_format_flag_is_not_rejected(monkeypatch, capsys):
    """`--audio-format` belongs to the old subcommand and must not be 'unknown'."""
    import hbrip.cli as cli
    monkeypatch.setattr(cli, "cmd_media", lambda a: 0)
    with pytest.raises(SystemExit) as exc:
        cli.main(["audio", "--audio-format", "wav"])
    assert "unrecognized arguments" not in capsys.readouterr().err
    assert exc.value.code == 2   # the old command then asks for --sound/--out/--ledger


def test_unknown_folder_exits_2(tmp_path):
    with pytest.raises(SystemExit) as exc:
        simple.run(["images", str(tmp_path), str(tmp_path / "out")])
    assert exc.value.code == 2
