import pytest
from hbrip import simple
from hbrip.cli import main


def test_overview_lists_every_command_and_advanced():
    text = simple.overview()
    for name in ("unpack", "scripts", "translation", "images", "models",
                 "text", "fonts", "prefabs", "data", "audio", "movies", "advanced"):
        assert name in text
    assert "--bundles" not in text
    assert "--ledger" not in text


def test_top_level_help_is_the_overview(capsys):
    with pytest.raises(SystemExit) as exc:
        main(["--help"])
    assert exc.value.code == 0
    out = capsys.readouterr().out
    assert "images" in out and "--bundles" not in out


def test_advanced_help_keeps_the_old_subcommands(capsys):
    with pytest.raises(SystemExit) as exc:
        main(["advanced", "--help"])
    assert exc.value.code == 0
    out = capsys.readouterr().out
    for name in ("index", "extract", "catalog", "gamedata", "make-langpack"):
        assert name in out


def test_translation_help_shows_only_its_flags(capsys):
    with pytest.raises(SystemExit):
        main(["translation", "--help"])
    out = capsys.readouterr().out
    assert "--base-lang" in out and "--roots" in out
    assert "--bundles" not in out and "--ledger" not in out


def test_images_help_has_no_media_flags(capsys):
    with pytest.raises(SystemExit):
        main(["images", "--help"])
    out = capsys.readouterr().out
    assert "--format" not in out and "--base-lang" not in out
    assert "--workers" not in out and "--memory-budget" not in out
    assert "scans every bundle once" in out


def test_data_help_describes_asset_data(capsys):
    with pytest.raises(SystemExit) as exc:
        main(["data", "--help"])
    assert exc.value.code == 0
    out = capsys.readouterr().out
    assert "configs and other asset data" in out
    assert "--format" not in out and "--base-lang" not in out


def test_bare_two_positionals_still_dispatch(monkeypatch, tmp_path):
    import hbrip.cli as cli
    got = {}
    monkeypatch.setattr(cli, "run_all", lambda *a, **k: got.update(a=a) or 0)
    assert main([str(tmp_path / "game"), str(tmp_path / "out")]) == 0
    assert got["a"][0] == str(tmp_path / "game")
