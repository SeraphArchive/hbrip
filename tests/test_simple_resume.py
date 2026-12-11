def _populate_normalized(db, bundle):
    from hbrip.index_db import (
        AssetIndexDB,
        BundleL1Scan,
        STANDARD_UNITY_CLASS_IDS,
        SerializedFileScan,
        stable_installation_id,
    )
    with AssetIndexDB(db) as adb:
        bid, _ = adb.register_standalone_bundle(bundle, installation_id=stable_installation_id(bundle.parent))
        adb.commit_l1_scan(
            bid,
            BundleL1Scan(
                serialized_files=(
                    SerializedFileScan(
                        internal_name="C",
                        format_version=22,
                        unity_version="0.0.0",
                        target_platform=19,
                        objects=(
                            (1, STANDARD_UNITY_CLASS_IDS["Texture2D"], 0, 10),
                            (2, STANDARD_UNITY_CLASS_IDS["Mesh"], 10, 10),
                        ),
                        external_refs=(),
                        containers=(
                            ("Assets/X.png", 0, 1),
                            ("Assets/X.mesh", 0, 2),
                        ),
                    ),
                )
            ),
        )


def test_rerunning_a_category_skips_what_it_finished(monkeypatch, tmp_path):
    """Running images twice extracts each bundle once."""
    from hbrip import simple
    game = tmp_path / "game"
    (game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64").mkdir(parents=True)
    bundle = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64" / "a.bundle"
    bundle.write_bytes(b"bundle-bytes")
    out = tmp_path / "out"

    import hbrip.index as index
    import hbrip.cli as cli
    extracted = []

    def fake_build(bundles, db, **k):
        _populate_normalized(db, bundle)

    monkeypatch.setattr(index, "build_index", fake_build)
    monkeypatch.setattr(cli, "_extract_worker",
                        lambda args: extracted.append(args[0]) or (args[0], "done", 1, {}))
    monkeypatch.setattr(cli, "_bar", lambda total, desc: (_Null(), None))

    assert simple.run(["images", str(game), str(out), "--workers", "1"]) == 0
    assert extracted == [str(bundle)]
    assert simple.run(["images", str(game), str(out), "--workers", "1"]) == 0
    assert extracted == [str(bundle)]


def test_a_category_does_not_satisfy_a_different_one(monkeypatch, tmp_path):
    """images finishing a bundle must not stop models extracting the mesh in it."""
    from hbrip import simple
    game = tmp_path / "game"
    (game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64").mkdir(parents=True)
    bundle = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa" / "StandaloneWindows64" / "a.bundle"
    bundle.write_bytes(b"bundle-bytes")
    out = tmp_path / "out"

    import hbrip.index as index
    import hbrip.cli as cli
    extracted = []

    def fake_build(bundles, db, **k):
        _populate_normalized(db, bundle)

    monkeypatch.setattr(index, "build_index", fake_build)
    monkeypatch.setattr(cli, "_extract_worker",
                        lambda args: extracted.append(args[2:4]) or (args[0], "done", 1, {}))
    monkeypatch.setattr(cli, "_bar", lambda total, desc: (_Null(), None))

    assert simple.run(["images", str(game), str(out), "--workers", "1"]) == 0
    assert simple.run(["models", str(game), str(out), "--workers", "1"]) == 0
    assert [e[1] for e in extracted] == [["Texture2D", "Sprite"], ["Mesh"]]


class _Null:
    def __enter__(self): return self
    def __exit__(self, *a): return False
    def advance(self, *a): pass
