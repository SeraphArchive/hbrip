from hbrip import config


def test_fallback_version_set():
    import UnityPy
    assert UnityPy.config.FALLBACK_UNITY_VERSION == "6000.0.65f1"


def test_detect_paths(tmp_path):
    aa = tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64"
    aa.mkdir(parents=True)
    (aa / "x.bundle").write_bytes(b"UnityFS\0")
    gp = config.GamePaths.detect(tmp_path)
    assert gp.bundles_dir == aa
    assert gp.sound_dir == tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound"


def test_read_catalog_hash_prefers_hash_file(tmp_path):
    aa = tmp_path / "aa"; aa.mkdir()
    (aa / "catalog.hash").write_text("ABC123\n", encoding="utf-8")
    assert config.read_catalog_hash(aa) == "ABC123"


def test_read_catalog_hash_missing_is_none(tmp_path):
    assert config.read_catalog_hash(tmp_path) is None


def test_gamepaths_catalog_hash(tmp_path):
    aa = tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    (aa / "StandaloneWindows64").mkdir(parents=True)
    (aa / "catalog.hash").write_text("HASH", encoding="utf-8")
    gp = config.GamePaths.detect(tmp_path)
    assert gp.catalog_hash == "HASH"
