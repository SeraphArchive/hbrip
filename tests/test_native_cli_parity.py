"""End-to-end parity tests for all CLI commands migrated from Python to native Rust `hbrip`."""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
import sqlite3
import subprocess
import sys

import pytest

from tests.conftest import build_synthetic_catalog

ROOT = pathlib.Path(__file__).resolve().parent.parent


def _hbrip_exe() -> pathlib.Path:
    suffix = ".exe" if sys.platform == "win32" else ""
    for cand in (
        ROOT / "target" / "release" / f"hbrip{suffix}",
        ROOT / "target" / "debug" / f"hbrip{suffix}",
    ):
        if cand.is_file():
            return cand
    pytest.skip("Rust hbrip binary not built; run `cargo build --release`")


def _run(*args: str, cwd: pathlib.Path | None = None, env: dict | None = None):
    return subprocess.run(
        [str(_hbrip_exe()), *args],
        cwd=cwd or ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )


def _md5u(text: str) -> str:
    return hashlib.md5(text.encode("utf-8")).hexdigest().upper()


def _make_fake_game(root: pathlib.Path, *, with_sound: bool = False) -> pathlib.Path:
    aa = root / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    (aa / "StandaloneWindows64").mkdir(parents=True, exist_ok=True)
    if with_sound:
        (root / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound").mkdir(parents=True, exist_ok=True)
    return root


# ---------------------------------------------------------------------------
# 1. Help, routing, and game-root auto-discovery
# ---------------------------------------------------------------------------


def test_help_overview_advanced_and_plain_flag_visibility():
    r_main = _run("--help")
    assert r_main.returncode == 0
    for word in ("unpack", "scripts", "translation", "images", "models", "audio", "movies", "advanced", "serve"):
        assert word in r_main.stdout

    r_adv = _run("advanced", "--help")
    assert r_adv.returncode == 0
    for sub in ("make-langpack", "masterbin-schema", "catalog", "extract", "gamedata", "browse", "diff"):
        assert sub in r_adv.stdout

    # Hidden flags must NOT appear in plain command help; images/data must not expose media flags
    for cmd in ("images", "data"):
        r = _run(cmd, "--help")
        assert r.returncode == 0
        assert "--workers" not in r.stdout
        assert "--memory-budget" not in r.stdout
        assert "--format" not in r.stdout
        assert "--mesh" not in r.stdout

    # Single unknown command fails natively with exit 2
    r_bad = _run("definitely_not_a_command_xyz")
    assert r_bad.returncode == 2


def test_find_game_walks_up_five_parents_and_exits_2_when_missing(tmp_path):
    game = _make_fake_game(tmp_path / "HBR")
    # 6 levels deep -> exceeds max 5 parent walk -> must exit 2 with exact landmarks
    too_deep = game / "a" / "b" / "c" / "d" / "e" / "f"
    too_deep.mkdir(parents=True)
    r = _run("images", str(tmp_path / "out_miss"), cwd=too_deep)
    assert r.returncode == 2
    assert "HeavenBurnsRed_Data" in r.stderr
    assert "StreamingAssets" in r.stderr


# ---------------------------------------------------------------------------
# 2. Tool preflight rules (audio/wav/opus, movies without vgmstream, unpack)
# ---------------------------------------------------------------------------


def test_media_tool_preflight_matrix(tmp_path):
    game = _make_fake_game(tmp_path / "HBR", with_sound=True)
    # Minimal PATH with zero external tools AND isolated cwd + --data-dir so repo tools/ is excluded
    empty_bin = tmp_path / "empty_bin"
    empty_bin.mkdir()
    empty_data = tmp_path / "empty_data"
    clean_env = {k: v for k, v in os.environ.items() if k.upper() != "PATH"}
    clean_env["PATH"] = str(empty_bin)

    # `audio` default (opus) requires BOTH vgmstream-cli and ffmpeg
    r_opus = _run(
        "--data-dir", str(empty_data), "audio", str(game), str(tmp_path / "o1"),
        cwd=tmp_path, env=clean_env,
    )
    assert r_opus.returncode != 0
    assert "vgmstream-cli" in r_opus.stderr
    assert "ffmpeg" in r_opus.stderr

    # `audio --format wav` requires ONLY vgmstream-cli (not ffmpeg!)
    r_wav = _run(
        "--data-dir", str(empty_data), "audio", str(game), str(tmp_path / "o2"),
        "--format", "wav", cwd=tmp_path, env=clean_env,
    )
    assert r_wav.returncode != 0
    assert "vgmstream-cli" in r_wav.stderr
    assert "ffmpeg" not in r_wav.stderr

    # `movies` requires ONLY ffmpeg (must NOT require vgmstream-cli!)
    r_mov = _run(
        "--data-dir", str(empty_data), "movies", str(game), str(tmp_path / "o3"),
        cwd=tmp_path, env=clean_env,
    )
    assert r_mov.returncode != 0
    assert "ffmpeg" in r_mov.stderr
    assert "vgmstream-cli" not in r_mov.stderr

    # `movies` with a stub ffmpeg on PATH succeeds even without vgmstream-cli!
    fake_bin = tmp_path / "fake_bin"
    fake_bin.mkdir()
    ff_name = "ffmpeg.exe" if sys.platform == "win32" else "ffmpeg"
    ff_path = fake_bin / ff_name
    ff_path.write_bytes(b"stub")
    if sys.platform != "win32":
        ff_path.chmod(0o755)
    mov_env = dict(clean_env)
    mov_env["PATH"] = str(fake_bin)
    r_mov_ok = _run(
        "--data-dir", str(empty_data), "movies", str(game), str(tmp_path / "o4"),
        cwd=tmp_path, env=mov_env,
    )
    assert r_mov_ok.returncode == 0, r_mov_ok.stderr
    assert (tmp_path / "o4" / ".hbrip" / "media.sqlite").is_file()


# ---------------------------------------------------------------------------
# 3. Catalog manifests, 3 opt-in projections, and duplicate-key refusal gate
# ---------------------------------------------------------------------------


def test_catalog_manifests_projections_and_collision_preflight(tmp_path):
    game = _make_fake_game(tmp_path / "HBR")
    aa = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    sw = aa / "StandaloneWindows64"
    (sw / "b1.bundle").write_bytes(b"UnityFS\x00a")
    (sw / "b2.bundle").write_bytes(b"UnityFS\x00b")

    raw_ok = build_synthetic_catalog(
        [("b1.bundle", "bn_1", "11" * 16, 100), ("b2.bundle", "bn_2", "22" * 16, 200)],
        [("Assets/A.bytes", ["b1.bundle", "b2.bundle"]), ("Assets/B.bytes", ["b2.bundle"])],
        bhash="bh1",
    )
    (aa / "catalog.bin").write_bytes(raw_ok)

    out_ok = tmp_path / "cat_out"
    r = _run(
        "catalog",
        "--game",
        str(game),
        "--out",
        str(out_ok),
        "--no-auto-cache",
        "--no-local-list",
        "--bundle-sources",
        "--resource-locations",
        "--bundle-dependencies",
    )
    assert r.returncode == 0, r.stderr + r.stdout
    assert len(r.stdout.strip().splitlines()) == 4

    cdir = out_ok / "catalog"
    assert (out_ok / ".hbrip" / "asset_index.sqlite").is_file()
    assert (cdir / "catalog.json").is_file()
    assert (cdir / "bundle_deps.json").is_file()
    assert (cdir / "addresses.tsv").is_file()

    rl = json.loads((cdir / "resource_locations.json").read_text(encoding="utf-8"))
    assert rl["format"] == "hbrip.catalog.resource-locations"
    assert rl["version"] == 1
    assert rl["catalog"]["sha256"] == hashlib.sha256(raw_ok).hexdigest()

    bd = json.loads((cdir / "bundle_dependencies.json").read_text(encoding="utf-8"))
    assert bd["format"] == "hbrip.catalog.bundle-dependencies"
    assert bd["version"] == 1
    assert bd["catalog"]["sha256"] == hashlib.sha256(raw_ok).hexdigest()

    bs = json.loads((cdir / "bundle_sources.json").read_text(encoding="utf-8"))
    assert bs["format"] == "hbrip.catalog.bundle-sources"
    assert bs["version"] == 1
    assert bs["countsByAvailability"]["installed"] == 2

    # Duplicate-key catalog (including Python-equal Int(1) + Bool(True)!)
    raw_dup = build_synthetic_catalog(
        [("b1.bundle", "bn_1", "11" * 16, 100)],
        [("Assets/A.bytes", ["b1.bundle"])],
        extra_raw_kv=[("int", 1, ["b1.bundle"]), ("bool", True, ["b1.bundle"])],
    )
    dup_cat = tmp_path / "dup_catalog.bin"
    dup_cat.write_bytes(raw_dup)

    # Opt-in projection MUST refuse BEFORE creating output dir or printing anything to stdout
    refused_out = tmp_path / "must_not_exist"
    r_ref = _run("catalog", "--catalog", str(dup_cat), "--out", str(refused_out), "--resource-locations")
    assert r_ref.returncode == 1
    assert r_ref.stdout == ""
    assert "repeated decoded key" in r_ref.stderr
    assert not refused_out.exists()

    # Plain `catalog --out` on the same duplicate-key catalog succeeds with last-wins defaults (1 line)
    plain_out = tmp_path / "plain_dup_out"
    r_plain = _run("catalog", "--catalog", str(dup_cat), "--out", str(plain_out))
    assert r_plain.returncode == 0, r_plain.stderr
    assert len(r_plain.stdout.strip().splitlines()) == 1
    assert (plain_out / "catalog" / "catalog.json").is_file()


# ---------------------------------------------------------------------------
# 4. `advanced masterbin-schema` byte-for-byte parity with tools/gen_schema_from_dumpcs.py
# ---------------------------------------------------------------------------


def test_masterbin_schema_cli_byte_parity_and_refusal(tmp_path):
    from tools import gen_schema_from_dumpcs as tool

    dump = tmp_path / "dump.cs"
    dump.write_bytes(
        "\ufeff// Namespace: FlatbufferNative\n"
        "public enum SampleKind { A = 0 }\n"
        "// Namespace: FlatbufferNative\n"
        "[MemoryPackable(1, 0)]\n"
        "public class Sample\n{\n"
        '    [JsonProperty("displayName")]\n'
        "    public readonly string Name;\n"
        "    public readonly SampleKind Kind;\n"
        "}\n"
        "// Namespace: FlatbufferNative\n"
        "[MemoryPackable(GenerateType.Object)]\n"
        "public sealed class SampleList\n{\n"
        '    [JsonProperty("items")] public readonly Sample[] Items;\n'
        "}\n".encode("utf-8")
    )

    rust_out = tmp_path / "rust_schema.json"
    py_out = tmp_path / "py_schema.json"
    py_digest = tool.write(tool.build(dump), py_out)

    r = _run("advanced", "masterbin-schema", "--dump", str(dump), "--out", str(rust_out))
    assert r.returncode == 0, r.stderr + r.stdout
    assert rust_out.read_bytes() == py_out.read_bytes()
    assert f"sha256 {py_digest}" in r.stdout

    # Unsupported layout must refuse without modifying existing destination
    bad_dump = tmp_path / "bad_dump.cs"
    bad_dump.write_text(
        "// Namespace: FlatbufferNative\n[MemoryPackable(GenerateType.CircularReference)]\npublic class Bad {}\n",
        encoding="utf-8",
    )
    existing = tmp_path / "keep.json"
    existing.write_bytes(b"KEEP_ME")
    r_bad = _run("advanced", "masterbin-schema", "--dump", str(bad_dump), "--out", str(existing))
    assert r_bad.returncode == 1
    assert existing.read_bytes() == b"KEEP_ME"


# ---------------------------------------------------------------------------
# 5. `advanced make-langpack` (text + images + fonts + TW->CN fallback)
# ---------------------------------------------------------------------------


def test_make_langpack_native_end_to_end(tmp_path):
    gdir = tmp_path / "global"
    sdir = tmp_path / "source"
    out = tmp_path / "lp_out"

    # Global JA lua + KO/zhTW overlays (two files: Ch1 has source zhCN; Ch2 falls back to zhTW -> Simplified)
    (gdir / "translation" / "ja" / "lua").mkdir(parents=True)
    (gdir / "translation" / "ja" / "lua" / "Ch1.lua").write_text(
        'Adv.talk("VC_1", "おはよう")\nAdv.end("VC_END")\n',
        encoding="utf-8",
    )
    (gdir / "translation" / "ja" / "lua" / "Ch2.lua").write_text(
        'Adv.talk("VC_2", "色")\n',
        encoding="utf-8",
    )
    lbl1, lbl2 = _md5u("おはよう"), _md5u("色")
    (gdir / "translation" / "ko" / "lua").mkdir(parents=True)
    (gdir / "translation" / "ko" / "lua" / "Ch1_ko.json").write_text(
        json.dumps({"items": [{"label": lbl1, "text": "안녕"}]}, ensure_ascii=False),
        encoding="utf-8",
    )
    (gdir / "translation" / "ko" / "lua" / "Ch2_ko.json").write_text(
        json.dumps({"items": [{"label": lbl2, "text": "색"}]}, ensure_ascii=False),
        encoding="utf-8",
    )
    (gdir / "translation" / "zhTW" / "lua").mkdir(parents=True)
    (gdir / "translation" / "zhTW" / "lua" / "Ch1_zhTW.json").write_text(
        json.dumps({"items": [{"label": lbl1, "text": "早安"}]}, ensure_ascii=False),
        encoding="utf-8",
    )
    (gdir / "translation" / "zhTW" / "lua" / "Ch2_zhTW.json").write_text(
        json.dumps({"items": [{"label": lbl2, "text": "顏色與後台"}]}, ensure_ascii=False),
        encoding="utf-8",
    )

    # Source target lua: Ch1 has an inserted extra token after VC_END to verify anchored alignment,
    # while Ch2 is absent from source so lbl2 falls back to zhTW -> Simplified conversion!
    (sdir / "translation" / "zhCN" / "lua").mkdir(parents=True)
    (sdir / "translation" / "zhCN" / "lua" / "Ch1.lua").write_text(
        'Adv.talk("VC_1", "早上好")\nAdv.end("VC_END")\nAdv.note("extra_tail")\n',
        encoding="utf-8",
    )

    # Image & Font configs
    img_cfg_dir = gdir / "Localize" / "ko"
    img_cfg_dir.mkdir(parents=True)
    (img_cfg_dir / "LoadLocalizeImageConfig.asset.json").write_text(
        json.dumps({
            "localizeImageDataList": [
                {"imageName": "Banner", "path": "Assets/UI/Localize/ko/Banner_ko.png", "type": 0},
                {"imageName": "MissingImg", "path": "Assets/UI/Localize/ko/Missing_ko.png", "type": 1},
            ]
        }),
        encoding="utf-8",
    )
    (img_cfg_dir / "LoadLocalizeFontConfig.asset.json").write_text(
        json.dumps({
            "localizeFontDataList": [
                {"name": "MainFont", "path": "Assets/UI/Localize/ko/MainFont.asset", "type": 0},
            ]
        }),
        encoding="utf-8",
    )
    (sdir / "assets" / "Assets" / "UI").mkdir(parents=True)
    (sdir / "assets" / "Assets" / "UI" / "Banner.png").write_bytes(b"PNGDATA")
    (sdir / "assets" / "Assets" / "UI" / "MainFont.asset.json").write_text('{"font":1}', encoding="utf-8")

    r = _run(
        "advanced",
        "make-langpack",
        "--target",
        "zhCN",
        "--global-dir",
        str(gdir),
        "--source-dir",
        str(sdir),
        "--out",
        str(out),
        "--ref-lang",
        "ko",
        "--fallback",
        "zhTW",
        "--base-lang",
        "ja",
    )
    assert r.returncode == 0, r.stderr + r.stdout
    assert r.stdout == ""

    ov = json.loads((out / "langpack" / "zhCN" / "text" / "overlay.json").read_text(encoding="utf-8"))
    assert ov[lbl1] == "早上好"
    assert ov[lbl2] == "颜色与后台"

    mp = json.loads((out / "mapper.json").read_text(encoding="utf-8"))
    assert mp["text"][lbl1]["ko"] == "안녕"
    assert mp["text"][lbl1]["zhTW"] == "早安"
    assert mp["text"][lbl1]["zhCN"] == "早上好"
    assert mp["images"][0]["zhCN"] == "images/Banner_zhCN.png"
    assert mp["images"][1]["zhCN"] is None
    assert mp["fonts"][0]["zhCN"] == "fonts/MainFont.asset.json"

    assert (out / "langpack" / "zhCN" / "images" / "Banner_zhCN.png").read_bytes() == b"PNGDATA"
    assert (out / "langpack" / "zhCN" / "fonts" / "MainFont.asset.json").is_file()
    rep = json.loads((out / "langpack" / "zhCN" / "_langpack_report.json").read_text(encoding="utf-8"))
    assert rep["text"]["filled_primary"] == 1
    assert rep["text"]["filled_fallback"] == 1
    assert rep["images"] == {"total": 2, "resolved": 1, "missing": 1}
    assert rep["fonts"] == {"total": 1, "resolved": 1, "missing": 0}


# ---------------------------------------------------------------------------
# 6. Presets (`scripts`/`gamedata`/`translation`) `--resolve-only` & `--schema`
# ---------------------------------------------------------------------------


def test_presets_resolve_only_and_schema_validation(tmp_path):
    game = _make_fake_game(tmp_path / "HBR")
    aa = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    sw = aa / "StandaloneWindows64"
    (sw / "lua_b.bundle").write_bytes(b"UnityFS\x00lua")
    (sw / "loc_b.bundle").write_bytes(b"UnityFS\x00loc")

    raw_cat = build_synthetic_catalog(
        [("lua_b.bundle", "bn_lua", "11" * 16, 50), ("loc_b.bundle", "bn_loc", "22" * 16, 60)],
        [
            ("Assets/Lua/Main/Ch1.bytes", ["lua_b.bundle"]),
            ("Assets/Lua/Localize/LuaToLocaLizeBin/ko/Ch1_ko.bytes", ["loc_b.bundle"]),
        ],
    )
    (aa / "catalog.bin").write_bytes(raw_cat)

    # Empty `--schema ""` must fail clearly without silently falling back to bundled schema
    r_empty = _run("advanced", "gamedata", "--aa", str(aa), "--out", str(tmp_path / "g_bad"), "--resolve-only", "--schema", "")
    assert r_empty.returncode != 0

    # `gamedata --resolve-only` includes base lua but excludes Assets/Lua/Localize/*
    out_gd = tmp_path / "g_ok"
    r_gd = _run("advanced", "gamedata", "--aa", str(aa), "--out", str(out_gd), "--resolve-only")
    assert r_gd.returncode == 0, r_gd.stderr + r_gd.stdout
    assert (out_gd / "gamedata" / "_bundles.txt").read_text(encoding="utf-8").splitlines() == ["lua_b.bundle"]

    # `translation --resolve-only` includes both base and localize overlay
    out_tr = tmp_path / "t_ok"
    r_tr = _run("advanced", "translation", "--aa", str(aa), "--out", str(out_tr), "--resolve-only", "--roots", "lua")
    assert r_tr.returncode == 0, r_tr.stderr + r_tr.stdout
    assert (out_tr / "translation" / "_bundles.txt").read_text(encoding="utf-8").splitlines() == [
        "loc_b.bundle",
        "lua_b.bundle",
    ]


# ---------------------------------------------------------------------------
# 7. Flag-based `index`, `advanced browse`, `advanced diff`, and ledger separation
# ---------------------------------------------------------------------------


def test_advanced_index_browse_diff_and_plain_ledger_isolation(tmp_path):
    game = _make_fake_game(tmp_path / "HBR")
    aa = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    sw = aa / "StandaloneWindows64"
    (sw / "a_v1.bundle").write_bytes(b"UnityFS\x00a1")
    (sw / "b_v2.bundle").write_bytes(b"UnityFS\x00b2")

    raw_v1 = build_synthetic_catalog(
        [("a_v1.bundle", "bn_a", "11" * 16, 100)],
        [("Assets/A.bytes", ["a_v1.bundle"])],
        bhash="bh1",
    )
    raw_v2 = build_synthetic_catalog(
        [("a_v1.bundle", "bn_a", "11" * 16, 100), ("b_v2.bundle", "bn_b", "22" * 16, 200)],
        [("Assets/A.bytes", ["a_v1.bundle"]), ("Assets/B.bytes", ["b_v2.bundle"])],
        bhash="bh2",
    )
    (aa / "catalog.bin").write_bytes(raw_v1)
    c2 = tmp_path / "cat_v2.bin"
    c2.write_bytes(raw_v2)

    db = tmp_path / "idx.sqlite"
    r1 = _run("advanced", "index", "--aa", str(aa), "--db", str(db), "--l0-only", "--no-auto-cache", "--no-local-list")
    assert r1.returncode == 0, r1.stderr + r1.stdout
    r2 = _run("advanced", "index", "--catalog", str(c2), "--db", str(db), "--l0-only", "--no-auto-cache", "--no-local-list")
    assert r2.returncode == 0, r2.stderr + r2.stdout

    rb = _run("advanced", "browse", "--db", str(db), "--kind", "addresses", "--json")
    assert rb.returncode == 0, rb.stderr + rb.stdout
    items = json.loads(rb.stdout)["items"]
    assert {it["key"] for it in items} == {"Assets/A.bytes", "Assets/B.bytes"}

    rd = _run("advanced", "diff", "--db", str(db), "--from", "1", "--to", "2", "--no-l1", "--json")
    assert rd.returncode == 0, rd.stderr + rd.stdout
    dd = json.loads(rd.stdout)
    assert len(dd["bundles_added"]) == 1

    # Verify plain `images` vs `models` create separate resume ledger SQLite files
    out_plain = tmp_path / "plain_out"
    r_img = _run("images", str(game), str(out_plain))
    assert r_img.returncode == 0, r_img.stderr
    r_mod = _run("models", str(game), str(out_plain))
    assert r_mod.returncode == 0, r_mod.stderr
    assert (out_plain / ".hbrip" / "extract_Texture2D+Sprite.sqlite").is_file()
    assert (out_plain / ".hbrip" / "extract_Mesh.sqlite").is_file()
    # Verify SQLite ledger schema has `done` table
    conn = sqlite3.connect(str(out_plain / ".hbrip" / "extract_Texture2D+Sprite.sqlite"))
    try:
        cols = [r[1] for r in conn.execute("PRAGMA table_info(done)").fetchall()]
        assert cols == ["bundle", "size", "mtime", "status", "nfiles"]
    finally:
        conn.close()


def test_audit_regressions_catalog_flags_presets_closure_index_gc_and_help(tmp_path):
    """Regression suite covering all findings from the post-migration parity audit."""
    game = _make_fake_game(tmp_path / "HBR")
    aa = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    sw = aa / "StandaloneWindows64"

    # 1. B1: `--cache-dir` vs `--remote-catalog-dir` are NOT swapped in `catalog --out`
    rem_cat_dir = tmp_path / "remote_cats"
    rem_cat_dir.mkdir()
    ucache_dir = tmp_path / "unity_cache"
    (ucache_dir / "bn_cached" / ("aa" * 16)).mkdir(parents=True)
    (ucache_dir / "bn_cached" / ("aa" * 16) / "__data").write_bytes(b"UnityFS\x00cached")
    h_remote = "deadbeef" * 4
    rem_raw = build_synthetic_catalog(
        [("bn_cached.bundle", "bn_cached", "aa" * 16, 14)],
        [("Assets/Cached.bytes", ["bn_cached.bundle"])],
        bhash="bh_remote",
    )
    (rem_cat_dir / f"catalog_{h_remote}.bin").write_bytes(rem_raw)
    out_cat = tmp_path / "cat_out"
    r_cat = _run(
        "catalog",
        "--game", str(game),
        "--out", str(out_cat),
        "--asset-hash", h_remote,
        "--remote-catalog-dir", str(rem_cat_dir),
        "--cache-dir", str(ucache_dir),
        "--no-auto-cache",
        "--no-local-list",
        "--bundle-sources",
    )
    assert r_cat.returncode == 0, r_cat.stderr + r_cat.stdout
    bs = json.loads((out_cat / "catalog" / "bundle_sources.json").read_text(encoding="utf-8"))
    assert bs["catalog"]["source"] == "cached_remote"
    assert bs["countsByAvailability"].get("cached") == 1
    assert bs["routing"]["localAssetsListError"] == "local_assets_list not supplied"

    # 2. B4: Preset catalog backend includes transitive `bundle_dep` closure AND bilibili `__data`
    bili_cache = aa / "AssetBundleCache" / "bn_dep" / ("cc" * 16)
    bili_cache.mkdir(parents=True)
    (bili_cache / "__data").write_bytes(b"UnityFS\x00dep")
    (sw / "lua_owner.bundle").write_bytes(b"UnityFS\x00owner")
    preset_cat = build_synthetic_catalog(
        [
            ("lua_owner.bundle", "bn_owner", "11" * 16, 13),
            ("bn_dep.bundle", "bn_dep", "cc" * 16, 11),
        ],
        [("Assets/Lua/Main/Ch1.bytes", ["lua_owner.bundle", "bn_dep.bundle"])],
    )
    (aa / "catalog.bin").write_bytes(preset_cat)
    out_preset = tmp_path / "preset_out"
    r_pre = _run("advanced", "gamedata", "--aa", str(aa), "--out", str(out_preset), "--resolve-only")
    assert r_pre.returncode == 0, r_pre.stderr + r_pre.stdout
    listed = (out_preset / "gamedata" / "_bundles.txt").read_text(encoding="utf-8").splitlines()
    assert "lua_owner.bundle" in listed
    assert any("bn_dep" in x for x in listed), listed

    # 3. M4, M5, M6: `index --bundles` creates NO synthetic version; bare `index --db` fails; `--gc --json` has vacuumed+space
    db_standalone = tmp_path / "standalone.sqlite"
    r_st = _run("advanced", "index", "--bundles", str(sw), "--db", str(db_standalone))
    assert r_st.returncode == 0, r_st.stderr + r_st.stdout
    conn = sqlite3.connect(str(db_standalone))
    try:
        assert conn.execute("SELECT COUNT(*) FROM version").fetchone()[0] == 0
    finally:
        conn.close()

    # `extract --address` on standalone DB without L0 must fail clearly (not exit 0)
    r_ex_no_l0 = _run(
        "advanced", "extract",
        "--bundles", str(sw),
        "--db", str(db_standalone),
        "--out", str(tmp_path / "ex_out"),
        "--ledger", str(tmp_path / "ex.sqlite"),
        "--address", "Assets/Lua/Main/Ch1.bytes",
    )
    assert r_ex_no_l0.returncode != 0
    assert "L0 catalog" in r_ex_no_l0.stderr

    # Bare `advanced index --db <db>` with no source/action must exit non-zero
    r_bare = _run("advanced", "index", "--db", str(db_standalone))
    assert r_bare.returncode == 2

    # `advanced index --db <db> --gc --json` includes gc_removed_bundles, vacuumed, space
    r_gc = _run("advanced", "index", "--db", str(db_standalone), "--gc", "--json")
    assert r_gc.returncode == 0, r_gc.stderr + r_gc.stdout
    gc_doc = json.loads(r_gc.stdout)
    assert {"gc_removed_bundles", "vacuumed", "space"} <= set(gc_doc)

    # 4. M8 & M10: Help routes for `advanced catalog/index/media --help`, `catalog --out x --help`, and `--flag=value`
    for cmd in (
        ("advanced", "catalog", "--help"),
        ("catalog", "--out", str(tmp_path / "x"), "--help"),
        ("advanced", "index", "--help"),
        ("advanced", "media", "--help"),
    ):
        rh = _run(*cmd)
        assert rh.returncode == 0, f"{cmd}: {rh.stderr}"
    assert "--resource-locations" in _run("advanced", "catalog", "--help").stdout
    assert "--on-demand" in _run("advanced", "index", "--help").stdout
    assert "--sound" in _run("advanced", "media", "--help").stdout

    # `--flag=value` works on native commands (M10)
    r_eq = _run("search", f"--db={db_standalone}", "--kind=bundles", "--limit=5", "--json")
    assert r_eq.returncode == 0, r_eq.stderr + r_eq.stdout

    # 5. M7: `versions diff` text output includes `; deps +X -Y`
    db_l0 = tmp_path / "l0.sqlite"
    assert _run("advanced", "index", "--aa", str(aa), "--db", str(db_l0), "--l0-only", "--no-auto-cache", "--no-local-list").returncode == 0
    c2 = tmp_path / "c2.bin"
    c2.write_bytes(rem_raw)
    assert _run("advanced", "index", "--catalog", str(c2), "--db", str(db_l0), "--l0-only", "--no-auto-cache", "--no-local-list").returncode == 0
    r_diff = _run("diff", f"--db={db_l0}", "--from=1", "--to=2", "--no-l1")
    assert r_diff.returncode == 0, r_diff.stderr + r_diff.stdout
    assert "deps +" in r_diff.stdout


def test_same_content_aliases_and_replaced_file(tmp_path):
    game = _make_fake_game(tmp_path / "HBR")
    aa = game / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    sw = aa / "StandaloneWindows64"
    for name in ("a.bundle", "b.bundle"):
        (sw / name).write_bytes(b"abc")
    (aa / "catalog.bin").write_bytes(build_synthetic_catalog(
        [("a.bundle", "first", "11" * 16, 3), ("b.bundle", "second", "11" * 16, 3)],
        [("Assets/A.bytes", ["a.bundle"]), ("Assets/B.bytes", ["b.bundle"])],
    ))
    db = tmp_path / "index.sqlite"

    def ingest():
        res = _run("advanced", "index", "--aa", str(aa), "--db", str(db),
                   "--l0-only", "--no-auto-cache", "--no-local-list")
        assert res.returncode == 0, res.stderr + res.stdout

    ingest()
    with sqlite3.connect(db) as conn:
        assert conn.execute("SELECT COUNT(*) FROM version_bundle").fetchone() == (2,)
        conn.execute("UPDATE bundle SET status='indexed', parser_revision=1")
    (sw / "a.bundle").write_bytes(b"new contents")
    ingest()
    with sqlite3.connect(db) as conn:
        rows = conn.execute(
            "SELECT a.key, v.bundle_file, b.status FROM asset_address a "
            "JOIN version_bundle v ON a.owner_bundle_id=v.bundle_id AND a.version_id=v.version_id "
            "JOIN bundle b ON b.id=v.bundle_id ORDER BY a.key"
        ).fetchall()
        assert rows == [("Assets/A.bytes", "a.bundle", "stale"),
                        ("Assets/B.bytes", "b.bundle", "indexed")]
