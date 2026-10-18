import pytest
from hbrip import simple


def _install(root):
    (root / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64").mkdir(parents=True)


def test_find_game_at_start(tmp_path):
    _install(tmp_path)
    assert simple.find_game(tmp_path) == tmp_path


def test_find_game_walks_up(tmp_path):
    _install(tmp_path)
    nested = tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound"
    assert simple.find_game(nested) == tmp_path


def test_find_game_missing_names_both_landmarks(tmp_path):
    with pytest.raises(simple.GameFolderError) as exc:
        simple.find_game(tmp_path)
    assert exc.value.code == 2
    assert "HeavenBurnsRed_Data" in str(exc.value)
    assert "StreamingAssets\\aa" in str(exc.value)


def test_unknown_folder_prints_its_reason(capsys, tmp_path):
    """The sentence has to reach the terminal, not just live on the exception."""
    from hbrip.cli import main
    with pytest.raises(SystemExit):
        main(["images", str(tmp_path), str(tmp_path / "out")])
    assert "HeavenBurnsRed_Data" in capsys.readouterr().err


def test_data_dir_without_aa_is_not_an_install(tmp_path):
    (tmp_path / "HeavenBurnsRed_Data").mkdir()
    with pytest.raises(simple.GameFolderError) as exc:
        simple.find_game(tmp_path)
    assert exc.value.code == 2


def test_find_game_does_not_walk_past_five_parents(tmp_path):
    _install(tmp_path)
    deep = tmp_path
    for i in range(7):
        deep = deep / f"d{i}"
    deep.mkdir(parents=True)
    with pytest.raises(simple.GameFolderError):
        simple.find_game(deep)
