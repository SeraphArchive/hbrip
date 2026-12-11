"""End-to-end tests for 03-asset-core: persistent UnityPy Worker, native Rust CLI,
JSON-RPC 2.0 server (stdio + Named Pipe/Unix socket), strict dependency closure,
mock HTTP CDN fetch (§4.1), offline component verification, and zero-Python routing.
"""
from __future__ import annotations

import hashlib
import http.server
import json
import os
import pathlib
import sqlite3
import subprocess
import sys
import threading
import time
import zipfile

import pytest

ROOT = pathlib.Path(__file__).resolve().parent.parent
WORKER_SCRIPT = ROOT / "backends" / "unitypy" / "worker.py"


def _find_rust_hbrip() -> pathlib.Path | None:
    exe = "hbrip.exe" if sys.platform == "win32" else "hbrip"
    for profile in ("release", "debug"):
        cand = ROOT / "rust" / "target" / profile / exe
        if cand.is_file():
            return cand
    return None


# ---------------------------------------------------------------------------
# 1. Persistent Python UnityPy Worker protocol tests
# ---------------------------------------------------------------------------

def test_unitypy_worker_handshake_allowlist_and_protocol_mismatch(tmp_path):
    allowed = tmp_path / "allowed"
    allowed.mkdir()
    outside = tmp_path / "outside"
    outside.mkdir()
    secret = outside / "secret.bundle"
    secret.write_bytes(b"not-a-bundle")

    proc = subprocess.Popen(
        [sys.executable, str(WORKER_SCRIPT)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert proc.stdin and proc.stdout
    try:
        def rpc(obj: dict) -> dict:
            proc.stdin.write(json.dumps(obj) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            assert line, f"worker closed stdout; stderr={proc.stderr.read() if proc.stderr else ''}"
            return json.loads(line)

        # 1. Versioned hello
        r1 = rpc({
            "protocol": "1.0",
            "id": "1",
            "method": "hello",
            "params": {"allowed_roots": [str(allowed)], "max_cache_entries": 4},
        })
        assert r1["ok"] is True
        assert r1["result"]["protocol"] == "1.0"
        assert "preview" in r1["result"]["capabilities"]
        assert "export" in r1["result"]["capabilities"]

        # 2. Protocol mismatch
        r2 = rpc({"protocol": "9.9", "id": "2", "method": "ping", "params": {}})
        assert r2["ok"] is False
        assert r2["error"]["code"] == "protocol_mismatch"

        # 3. Path allowlist enforcement
        r3 = rpc({
            "protocol": "1.0",
            "id": "3",
            "method": "preview",
            "params": {
                "bundle_paths": [str(secret)],
                "output_path": str(allowed / "out.png"),
            },
        })
        assert r3["ok"] is False
        assert r3["error"]["code"] == "invalid_argument"
        assert "outside allowed" in r3["error"]["message"]

        # 4. Ping & clean shutdown
        r4 = rpc({"protocol": "1.0", "id": "4", "method": "ping", "params": {}})
        assert r4["ok"] is True and r4["result"]["pong"] is True

        r5 = rpc({"protocol": "1.0", "id": "5", "method": "shutdown", "params": {}})
        assert r5["ok"] is True
    finally:
        proc.wait(timeout=10)


# ---------------------------------------------------------------------------
# 2. Native Rust CLI & JSON-RPC 2.0 Server tests
# ---------------------------------------------------------------------------

def _require_rust_cli() -> pathlib.Path:
    exe = _find_rust_hbrip()
    if exe is None:
        pytest.skip("Rust hbrip binary not built (run cargo build --manifest-path rust/Cargo.toml)")
    return exe


def test_rust_cli_help_fast_and_zero_python(tmp_path):
    exe = _require_rust_cli()
    env = os.environ.copy()
    env["HBRIP_DATA_DIR"] = str(tmp_path / "data")
    # Even with PATH emptied / no python, --help and components status must succeed
    env["HBRIP_PYTHON"] = str(tmp_path / "nonexistent-python")

    t0 = time.perf_counter()
    res = subprocess.run([str(exe), "--help"], capture_output=True, text=True, env=env, timeout=10)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    assert res.returncode == 0
    assert "native asset-core commands" in res.stdout
    assert elapsed_ms < 500.0, f"--help too slow: {elapsed_ms:.1f} ms"

    res2 = subprocess.run(
        [str(exe), "--data-dir", str(tmp_path / "data"), "--json", "components", "status"],
        capture_output=True,
        text=True,
        env=env,
        timeout=10,
    )
    assert res2.returncode == 0
    doc = json.loads(res2.stdout)
    assert doc["protocol_version"] == "1.0"
    assert doc["index_schema_version"] == 2
    assert doc["cdn_enabled_by_default"] is False


def test_rust_cli_masterdata_schema_native(tmp_path):
    exe = _require_rust_cli()
    schema = ROOT / "hbrip" / "masterbin_schema.json"
    res = subprocess.run(
        [
            str(exe),
            "--data-dir",
            str(tmp_path / "data"),
            "--json",
            "masterdata",
            "schema",
            "--schema",
            str(schema),
        ],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert res.returncode == 0
    doc = json.loads(res.stdout)
    assert doc["class_count"] > 100
    assert doc["table_count"] > 50
    assert len(doc["sha256"]) == 64


def test_rust_cli_component_install_verifies_sha256(tmp_path):
    exe = _require_rust_cli()
    data_dir = tmp_path / "data"

    payload_bytes = b"hello-component-v1"
    good_zip = tmp_path / "comp-good.zip"
    manifest = {
        "name": "dummy-tool",
        "version": "1.2.3",
        "platform": "any",
        "files": {
            "bin/tool.txt": hashlib.sha256(payload_bytes).hexdigest(),
        },
    }
    with zipfile.ZipFile(good_zip, "w") as zf:
        zf.writestr("component.json", json.dumps(manifest))
        zf.writestr("bin/tool.txt", payload_bytes)

    res = subprocess.run(
        [str(exe), "--data-dir", str(data_dir), "--json", "components", "install", str(good_zip)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert res.returncode == 0, res.stderr + res.stdout
    rep = json.loads(res.stdout)
    assert rep["name"] == "dummy-tool"
    assert rep["verified_files"] == 1
    assert (data_dir / "components" / "dummy-tool" / "bin" / "tool.txt").read_bytes() == payload_bytes

    # Tampered archive must be rejected
    bad_zip = tmp_path / "comp-bad.zip"
    with zipfile.ZipFile(bad_zip, "w") as zf:
        zf.writestr("component.json", json.dumps(manifest))
        zf.writestr("bin/tool.txt", b"tampered!")

    res_bad = subprocess.run(
        [str(exe), "--data-dir", str(data_dir), "--json", "components", "install", str(bad_zip)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert res_bad.returncode != 0
    err = json.loads(res_bad.stdout)["error"]
    assert err["code"] == "integrity_error"


def test_rpc_stdio_ndjson_and_content_length_and_errors(tmp_path):
    exe = _require_rust_cli()
    data_dir = tmp_path / "data"

    # 1. NDJSON stdio session
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "system/hello"},
        {"jsonrpc": "2.0", "id": 2, "method": "jobs/get", "params": {"job_id": "job-999"}},
        {"jsonrpc": "1.0", "id": 3, "method": "system/hello"},
        {"jsonrpc": "2.0", "id": 4, "method": "no/such_method"},
        {"jsonrpc": "2.0", "id": 5, "method": "system/shutdown"},
    ]
    raw_in = "\n".join(json.dumps(r) for r in requests) + "\n"
    res = subprocess.run(
        [str(exe), "--data-dir", str(data_dir), "server", "--stdio"],
        input=raw_in,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res.returncode == 0, res.stderr
    lines = [json.loads(l) for l in res.stdout.strip().splitlines() if l.strip()]
    assert len(lines) == 5
    assert lines[0]["result"]["protocol_version"] == "1.0"
    assert lines[1]["error"]["data"]["code"] == "not_found"
    assert lines[2]["error"]["data"]["code"] == "protocol_mismatch"
    assert lines[3]["error"]["code"] == -32601
    assert lines[4]["result"]["shutting_down"] is True

    # 2. Content-Length framed stdio session (Theia/LSP wire format)
    body1 = json.dumps({"jsonrpc": "2.0", "id": "cl-1", "method": "system/hello"})
    body2 = json.dumps({"jsonrpc": "2.0", "id": "cl-2", "method": "system/shutdown"})
    framed_in = (
        f"Content-Length: {len(body1)}\r\n\r\n{body1}"
        f"Content-Length: {len(body2)}\r\n\r\n{body2}"
    )
    res2 = subprocess.run(
        [str(exe), "--data-dir", str(data_dir), "server", "--stdio"],
        input=framed_in,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res2.returncode == 0, res2.stderr
    assert "Content-Length:" in res2.stdout
    assert '"cl-1"' in res2.stdout


def test_remote_only_blocks_export_and_cdn_fetch_respects_opt_in_and_integrity(tmp_path):
    """Verify:
    1. `remote_only` dependency blocks export (`unavailable` + missing list, zero partial files).
    2. `cdn fetch` is refused by default without `--allow-cdn`.
    3. Mock HTTP server: size mismatch / CRC mismatch is rejected and discarded.
    """
    exe = _require_rust_cli()
    data_dir = tmp_path / "data"
    db_path = data_dir / "asset_index.sqlite"
    data_dir.mkdir(parents=True, exist_ok=True)

    # Initialize a minimal schema v2 database via native Rust `hbrip index gc`
    init_res = subprocess.run(
        [str(exe), "--data-dir", str(data_dir), "--json", "index", "gc"],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert init_res.returncode == 0, init_res.stderr + init_res.stdout
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute(
            "INSERT INTO version(id, source, asset_hash, asset_version, catalog_source, catalog_digest, possibly_stale, created_at) "
            "VALUES(1, 'global', 'aaaa1111bbbb2222', '6.13.10', 'installed', 'deadbeef', 0, '2026-12-11T00:00:00Z')"
        )
        conn.execute(
            "INSERT INTO bundle(id, identity, bundle_name, content_hash, size, crc, parser_revision, status) "
            "VALUES(1, X'0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20', "
            "'remote_test', '11112222333344445555666677778888', 64, 123456, 0, 'unavailable')"
        )
        conn.execute(
            "INSERT INTO version_bundle(version_id, bundle_id, logical_name, bundle_file, internal_id, availability) "
            "VALUES(1, 1, 'remote_test', '11112222333344445555666677778888.bundle', "
            "'https://assets/6.13.10/StandaloneWindows64/11112222333344445555666677778888.bundle', 'remote_only')"
        )
        conn.execute("INSERT OR IGNORE INTO type_dict(id, name, class_id) VALUES(999, 'UnityEngine.Texture2D', 28)")
        conn.execute(
            "INSERT INTO asset_address(id, version_id, key, internal_id, type_id, owner_bundle_id, location_ordinal) "
            "VALUES(1, 1, 'Assets/Remote/Icon.png', 'Assets/Remote/Icon.png', 999, 1, 0)"
        )
        conn.commit()
    finally:
        conn.close()

    # 1. Export must fail with `unavailable` and list the missing remote_only bundle (no partial output!)
    export_out = tmp_path / "export_out"
    res = subprocess.run(
        [
            str(exe),
            "--data-dir",
            str(data_dir),
            "--json",
            "export",
            "--key",
            "Assets/Remote/Icon.png",
            "--out",
            str(export_out),
        ],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res.returncode != 0
    err = json.loads(res.stdout)["error"]
    assert err["code"] == "unavailable"
    assert len(err["missing"]) == 1
    assert err["missing"][0]["availability"] == "remote_only"
    assert err["missing"][0]["fetchable_via_cdn"] is True
    assert not export_out.exists()

    # 2. Protected game-directory write guard
    fake_game_out = tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets"
    res_prot = subprocess.run(
        [
            str(exe),
            "--data-dir",
            str(data_dir),
            "--json",
            "export",
            "--key",
            "Assets/Remote/Icon.png",
            "--out",
            str(fake_game_out),
        ],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res_prot.returncode != 0
    assert json.loads(res_prot.stdout)["error"]["code"] == "invalid_argument"

    # 3. CDN fetch refused without --allow-cdn
    res_no_opt = subprocess.run(
        [
            str(exe),
            "--data-dir",
            str(data_dir),
            "--json",
            "cdn",
            "fetch",
            "--bundle",
            "11112222333344445555666677778888.bundle",
        ],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res_no_opt.returncode != 0
    assert json.loads(res_no_opt.stdout)["error"]["code"] == "invalid_argument"

    # 4. Mock HTTP CDN server returning wrong size -> rejected with integrity_error & discarded!
    class _Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            payload = b"wrong-size-body"
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, fmt, *args):
            pass

    srv = http.server.HTTPServer(("127.0.0.1", 0), _Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        res_bad_sz = subprocess.run(
            [
                str(exe),
                "--data-dir",
                str(data_dir),
                "--json",
                "cdn",
                "fetch",
                "--bundle",
                "11112222333344445555666677778888.bundle",
                "--allow-cdn",
                "--base-url",
                f"http://127.0.0.1:{port}",
            ],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert res_bad_sz.returncode != 0
        assert json.loads(res_bad_sz.stdout)["error"]["code"] == "integrity_error"
        # Ensure nothing was committed to fetched cache
        fetched_file = data_dir / "fetched" / "11112222333344445555666677778888.bundle"
        assert not fetched_file.exists()
    finally:
        srv.shutdown()


def test_native_plain_scripts_help_runs_without_python(tmp_path):
    exe = _require_rust_cli()
    env = os.environ.copy()
    env["HBRIP_PYTHON"] = str(tmp_path / "nonexistent-python.exe")
    res = subprocess.run(
        [str(exe), "scripts", "--help"],
        capture_output=True,
        text=True,
        env=env,
        cwd=str(ROOT),
        timeout=30,
    )
    assert res.returncode == 0
    assert "hbrip scripts" in res.stdout


def test_worker_dynamic_allow_roots_and_scan_bundle_serialization(tmp_path):
    root_a = tmp_path / "root_a"
    root_b = tmp_path / "root_b"
    root_a.mkdir()
    root_b.mkdir()
    b_file = root_b / "later.bundle"
    b_file.write_bytes(b"not-a-valid-bundle")

    proc = subprocess.Popen(
        [sys.executable, str(WORKER_SCRIPT)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert proc.stdin and proc.stdout
    try:
        def rpc(obj: dict) -> dict:
            proc.stdin.write(json.dumps(obj) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            assert line
            return json.loads(line)

        r_hello = rpc({
            "protocol": "1.0",
            "id": "1",
            "method": "hello",
            "params": {"allowed_roots": [str(root_a)]},
        })
        assert r_hello["ok"] is True
        assert "allow_roots" in r_hello["result"]["capabilities"]

        # Initially root_b is rejected
        r_denied = rpc({
            "protocol": "1.0",
            "id": "2",
            "method": "scan_bundle",
            "params": {"path": str(b_file)},
        })
        assert r_denied["ok"] is False
        assert "outside allowed" in r_denied["error"]["message"]

        # Dynamically add root_b without restarting the worker
        r_allow = rpc({
            "protocol": "1.0",
            "id": "3",
            "method": "allow_roots",
            "params": {"allowed_roots": [str(root_b)]},
        })
        assert r_allow["ok"] is True
        assert r_allow["result"]["allowed_roots_count"] == 2

        # Now scan_bundle reaches UnityPy and rejects corrupt/non-bundle bytes
        # with unsupported_format (P0-5: never silently mark corrupt files indexed!)
        r_scan = rpc({
            "protocol": "1.0",
            "id": "4",
            "method": "scan_bundle",
            "params": {"path": str(b_file)},
        })
        assert r_scan["ok"] is False
        assert r_scan["error"]["code"] == "unsupported_format"

        rpc({"protocol": "1.0", "id": "5", "method": "shutdown", "params": {}})
    finally:
        proc.wait(timeout=10)


def test_rust_idempotent_l0_snapshot_sound_export_and_bg_pause(tmp_path):
    import zlib
    from tests.conftest import build_synthetic_catalog, sound_file_hash_name

    exe = _require_rust_cli()
    data_dir = tmp_path / "data"
    db_path = data_dir / "asset_index.sqlite"

    game_root = tmp_path / "HeavenBurnsRed"
    aa = game_root / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    sw = aa / "StandaloneWindows64"
    sound = game_root / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound"
    sw.mkdir(parents=True)
    sound.mkdir(parents=True)

    (sw / "a_v1.bundle").write_bytes(b"UnityFS\x00not_real")
    (sound / sound_file_hash_name("Sound/SV0055.acb")).write_bytes(b"@UTF" + b"\x00" * 60)

    raw_cat = build_synthetic_catalog(
        [("a_v1.bundle", "bn_a", "11" * 16, 100), ("snd.bundle", "bn_snd", "22" * 16, 200)],
        [("Assets/A.bytes", ["a_v1.bundle"]), ("Sound/SV0055.acb", ["snd.bundle"])],
        bhash="bh1",
    )
    (aa / "catalog.bin").write_bytes(raw_cat)
    asset_hash = "abcd1234" * 5
    (aa / "settings.json").write_text(
        json.dumps({
            "m_CatalogLocations": [
                {"m_InternalId": f"https://assets/6.13.5/StandaloneWindows64/catalog_{asset_hash}.hash"}
            ]
        }),
        encoding="utf-8",
    )

    cat_cmd = [
        str(exe),
        "--data-dir",
        str(data_dir),
        "--json",
        "catalog",
        "--game",
        str(game_root),
        "--asset-hash",
        asset_hash,
        "--no-auto-cache",
        "--index-media",
    ]

    # 1. First catalog ingestion creates version 1
    res_cat1 = subprocess.run(cat_cmd, capture_output=True, text=True, timeout=15)
    assert res_cat1.returncode == 0, res_cat1.stderr + res_cat1.stdout
    cdoc1 = json.loads(res_cat1.stdout)
    assert cdoc1["l0"]["version_id"] == 1
    assert cdoc1["l0"]["existing_version"] is False
    assert cdoc1["l0"]["addresses_count"] == 2

    # 2. Second catalog ingestion is idempotent (version_id stays 1, same installation_id)
    res_cat2 = subprocess.run(cat_cmd, capture_output=True, text=True, timeout=15)
    assert res_cat2.returncode == 0, res_cat2.stderr + res_cat2.stdout
    cdoc2 = json.loads(res_cat2.stdout)
    assert cdoc2["installation_id"] == cdoc1["installation_id"]
    assert cdoc2["l0"]["version_id"] == 1
    assert cdoc2["l0"]["existing_version"] is True
    assert cdoc2["l0"]["addresses_count"] == 2

    # 3. Compressed catalog snapshot is stored in SQLite and round-trips byte-identically
    conn = sqlite3.connect(str(db_path))
    try:
        row = conn.execute(
            "SELECT raw_blob FROM catalog_snapshot WHERE version_id = 1"
        ).fetchone()
        assert row is not None
        assert zlib.decompress(row[0]) == raw_cat
    finally:
        conn.close()

    # 4. Rust `--self-check` passes without error
    res_sc = subprocess.run(
        [str(exe), "--json", "--self-check"],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res_sc.returncode == 0, res_sc.stderr + res_sc.stdout
    assert json.loads(res_sc.stdout)["ok"] is True

    # 5. Rust `export --key Sound/SV0055.acb` exports the Sound/-backed CRI stream cleanly
    export_dir = tmp_path / "exported_sound"
    res_exp = subprocess.run(
        [
            str(exe),
            "--data-dir",
            str(data_dir),
            "--json",
            "export",
            "--key",
            "Sound/SV0055.acb",
            "--out",
            str(export_dir),
        ],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res_exp.returncode == 0, res_exp.stderr + res_exp.stdout
    edoc = json.loads(res_exp.stdout)
    assert len(edoc["exported_files"]) == 1
    assert (export_dir / "Sound" / "SV0055.acb").is_file()

    # 6. Background L1 scan pauses automatically when game is detected running
    env_game = os.environ.copy()
    env_game["HBRIP_ASSUME_GAME_RUNNING"] = "1"
    res_bg = subprocess.run(
        [
            str(exe),
            "--data-dir",
            str(data_dir),
            "--json",
            "index",
            "build",
            "--mode",
            "background",
        ],
        capture_output=True,
        text=True,
        env=env_game,
        timeout=15,
    )
    assert res_bg.returncode == 0, res_bg.stderr + res_bg.stdout
    bg_doc = json.loads(res_bg.stdout)
    assert bg_doc["paused"] is True
    assert bg_doc["scanned"] == 0


# ---------------------------------------------------------------------------
# 3. P0/P1 Regression & Full RPC / CLI / Worker / Component Coverage
# ---------------------------------------------------------------------------

def test_worker_fail_closed_and_cjk_unicode_roundtrip(tmp_path):
    """Verify PathGuard is fail-closed when allowed_roots is empty and handles CJK paths."""
    cjk_dir = tmp_path / "测试_日本語_目录"
    cjk_dir.mkdir()
    sample = cjk_dir / "サンプル.bundle"
    sample.write_bytes(b"not-a-unity-bundle")

    env = os.environ.copy()
    env["PYTHONUTF8"] = "1"
    env["PYTHONIOENCODING"] = "utf-8"

    proc = subprocess.Popen(
        [sys.executable, str(WORKER_SCRIPT)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        env=env,
    )
    assert proc.stdin and proc.stdout
    try:
        def rpc(obj: dict) -> dict:
            proc.stdin.write(json.dumps(obj, ensure_ascii=True) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            assert line
            return json.loads(line)

        # Fail-closed when hello supplies empty allowed_roots
        r1 = rpc({
            "protocol": "1.0",
            "id": "1",
            "method": "hello",
            "params": {"allowed_roots": []},
        })
        assert r1["ok"] is True

        r_denied = rpc({
            "protocol": "1.0",
            "id": "2",
            "method": "scan_bundle",
            "params": {"path": str(sample)},
        })
        assert r_denied["ok"] is False
        assert r_denied["error"]["code"] == "invalid_argument"

        # Allow CJK directory and ensure UTF-8 round-trip works cleanly
        r_allow = rpc({
            "protocol": "1.0",
            "id": "3",
            "method": "allow_roots",
            "params": {"allowed_roots": [str(cjk_dir)]},
        })
        assert r_allow["ok"] is True

        r_scan = rpc({
            "protocol": "1.0",
            "id": "4",
            "method": "scan_bundle",
            "params": {"path": str(sample)},
        })
        assert r_scan["ok"] is False
        assert r_scan["error"]["code"] == "unsupported_format"

        rpc({"protocol": "1.0", "id": "5", "method": "shutdown", "params": {}})
    finally:
        proc.wait(timeout=10)


def test_rpc_stdio_full_method_matrix(tmp_path):
    """Exercise all 14+ Design 03 §5 JSON-RPC methods over `hbrip serve --stdio`."""
    from tests.conftest import build_synthetic_catalog, sound_file_hash_name

    exe = _require_rust_cli()
    data_dir = tmp_path / "rpc_data"
    game_root = tmp_path / "HeavenBurnsRed"
    aa = game_root / "HeavenBurnsRed_Data" / "StreamingAssets" / "aa"
    sw = aa / "StandaloneWindows64"
    sound = game_root / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound"
    sw.mkdir(parents=True)
    sound.mkdir(parents=True)

    (sw / "b1.bundle").write_bytes(b"UnityFS\x00dummy")
    (sound / sound_file_hash_name("Sound/BGM_01.acb")).write_bytes(b"@UTF" + b"\x00" * 60)

    raw_cat1 = build_synthetic_catalog(
        [("b1.bundle", "bn_1", "11" * 16, 100), ("s1.bundle", "bn_s1", "22" * 16, 200)],
        [("Assets/A.bytes", ["b1.bundle"]), ("Sound/BGM_01.acb", ["s1.bundle"])],
        bhash="bh1",
    )
    (aa / "catalog.bin").write_bytes(raw_cat1)
    h1 = "aaaa1111" * 5
    (aa / "settings.json").write_text(
        json.dumps({
            "m_CatalogLocations": [
                {"m_InternalId": f"https://assets/6.13.5/StandaloneWindows64/catalog_{h1}.hash"}
            ]
        }),
        encoding="utf-8",
    )

    schema = ROOT / "hbrip" / "masterbin_schema.json"
    export_out = tmp_path / "rpc_export"

    proc = subprocess.Popen(
        [str(exe), "--data-dir", str(data_dir), "serve", "--stdio"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
    )
    assert proc.stdin and proc.stdout
    try:
        events: list[dict] = []

        def rpc(req_id, method: str, params=None) -> dict:
            payload = {"jsonrpc": "2.0", "id": req_id, "method": method}
            if params is not None:
                payload["params"] = params
            proc.stdin.write(json.dumps(payload) + "\n")
            proc.stdin.flush()
            while True:
                line = proc.stdout.readline()
                assert line, f"RPC server closed stdout; stderr={proc.stderr.read() if proc.stderr else ''}"
                msg = json.loads(line)
                if msg.get("method") == "jobs/event":
                    events.append(msg)
                    continue
                if msg.get("id") == req_id:
                    return msg

        # 1. system/hello + protocol check
        r = rpc(1, "system/hello", {"protocol_version": "1.0"})
        assert r["result"]["protocol_version"] == "1.0"
        r_bad = rpc(2, "system/hello", {"protocol_version": "9.0"})
        assert r_bad["error"]["data"]["code"] == "protocol_mismatch"

        # 2. installation/discover
        r = rpc(3, "installation/discover", {"hints": [str(game_root)]})
        assert any(pathlib.Path(x["game_root"]).resolve() == game_root.resolve() for x in r["result"])

        # 3. catalog/open (Sound/ must be marked installed, NOT missing!)
        r = rpc(4, "catalog/open", {
            "game_root": str(game_root),
            "asset_state": {"local_asset_hash": h1, "channel": "global"},
            "auto_detect_windows_cache": False,
            "load_local_list": False,
            "index_media": True,
        })
        assert r["result"]["l0"]["version_id"] == 1
        avail = r["result"]["l0"]["availability_counts"]
        assert avail.get("installed", 0) == 2
        assert avail.get("missing", 0) == 0

        # 4. index/status & versions/list & versions/diff
        r = rpc(5, "index/status", {"version_id": 1})
        assert r["result"]["address_count"] == 2
        r = rpc(6, "versions/list")
        assert len(r["result"]) == 1
        r = rpc(7, "versions/diff", {"from_version": 1, "to_version": 1, "include_l1": False})
        assert r["result"]["bundles_unchanged"] == 2

        # 5. assets/search & assets/metadata (Sound/ and Bundle)
        r = rpc(8, "assets/search", {"kind": "addresses", "sort": "key_asc", "limit": 10})
        assert len(r["result"]["items"]) == 2, r
        r = rpc(9, "assets/metadata", {"key": "Sound/BGM_01.acb"})
        assert r["result"]["availability"] == "installed"

        # 6. assets/preview (sync on Sound/ media -> zero Python)
        r = rpc(10, "assets/preview", {"sync": True, "asset": {"key": "Sound/BGM_01.acb"}})
        assert r["result"]["kind"] == "media", r

        # 7. jobs/subscribe, assets/export (async), jobs/list, jobs/get, jobs/cancel
        r = rpc(11, "jobs/subscribe")
        assert r["result"]["subscribed"] is True
        r_exp = rpc(12, "assets/export", {
            "assets": [{"key": "Sound/BGM_01.acb"}],
            "output_dir": str(export_out),
            "raw_only": True,
        })
        jid = r_exp["result"]["job_id"]
        # Wait for async export job to finish
        rj = None
        for _ in range(50):
            rj = rpc(13, "jobs/get", {"job_id": jid})
            if rj["result"]["status"] in ("succeeded", "failed", "cancelled"):
                break
            time.sleep(0.05)
        assert rj is not None and rj["result"]["status"] == "succeeded", rj
        assert (export_out / "Sound" / "BGM_01.acb").is_file()
        assert len(events) >= 1, "expected jobs/event notifications for async export"

        r = rpc(14, "jobs/list")
        assert any(j["id"] == jid for j in r["result"])
        r = rpc(15, "jobs/cancel", {"job_id": jid})
        assert r["result"]["id"] == jid

        # 8. masterdata/schema & index/build & index/gc & cdn/fetch (disabled by default)
        r = rpc(16, "masterdata/schema", {"schema_path": str(schema)})
        assert r["result"]["table_count"] > 50
        r = rpc(17, "index/build", {"version_id": 1, "limit": 0})
        assert "job_id" in r["result"]
        r = rpc(18, "index/gc", {"vacuum": False})
        assert "gc_removed_bundles" in r["result"]
        r_cdn = rpc(19, "cdn/fetch", {"bundle_files": ["b1.bundle"], "enable_cdn": False})
        assert "job_id" in r_cdn["result"]
        r = rpc(20, "jobs/unsubscribe")
        assert r["result"]["subscribed"] is False

        # 9. system/shutdown
        r = rpc(21, "system/shutdown")
        assert r["result"]["shutting_down"] is True
    finally:
        if proc.stdin:
            try:
                proc.stdin.close()
            except OSError:
                pass
        proc.wait(timeout=15)
    assert proc.returncode == 0


def test_native_browse_diff_nested_help_and_unknown_cmd(tmp_path):
    """Verify zero-Python browse/diff/serve, nested --help, and unknown command exit code 2."""
    exe = _require_rust_cli()
    env = os.environ.copy()
    env["HBRIP_PYTHON"] = str(tmp_path / "no-python-here")
    data_dir = tmp_path / "cli_data"

    # Unknown single-word command must fail natively with exit 2 (not component_missing)
    bad = subprocess.run(
        [str(exe), "--data-dir", str(data_dir), "--json", "not_a_real_command_xyz"],
        capture_output=True,
        text=True,
        env=env,
        timeout=10,
    )
    assert bad.returncode == 2
    assert json.loads(bad.stdout)["error"]["code"] == "invalid_argument"

    # Native zero-Python commands & nested --help flags must all succeed with exit 0
    for argv in [
        ["browse", "--help"],
        ["diff", "--help"],
        ["serve", "--help"],
        ["index", "build", "--help"],
        ["index", "gc", "--help"],
        ["index", "vacuum", "--help"],
        ["versions", "diff", "--help"],
        ["masterdata", "query", "--help"],
        ["media", "scan", "--help"],
        ["cdn", "fetch", "--help"],
        ["components", "install", "--help"],
    ]:
        res = subprocess.run(
            [str(exe), "--data-dir", str(data_dir), *argv],
            capture_output=True,
            text=True,
            env=env,
            timeout=10,
        )
        assert res.returncode == 0, f"{argv} failed: {res.stderr} {res.stdout}"
        assert "usage:" in res.stdout.lower()


def test_component_install_rejects_undeclared_extra_files_and_bad_platform(tmp_path):
    """Verify P1-18 strict component manifest validation."""
    exe = _require_rust_cli()
    data_dir = tmp_path / "comp_data"
    payload = b"legit"

    # 1. Extra undeclared file in zip must be rejected
    extra_zip = tmp_path / "extra.zip"
    manifest = {
        "name": "tool-extra",
        "version": "1.0.0",
        "platform": "any",
        "files": {"bin/a.txt": hashlib.sha256(payload).hexdigest()},
    }
    with zipfile.ZipFile(extra_zip, "w") as zf:
        zf.writestr("component.json", json.dumps(manifest))
        zf.writestr("bin/a.txt", payload)
        zf.writestr("bin/sneaky.exe", b"undeclared")

    r1 = subprocess.run(
        [str(exe), "--data-dir", str(data_dir), "--json", "components", "install", str(extra_zip)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert r1.returncode != 0
    assert json.loads(r1.stdout)["error"]["code"] == "integrity_error"

    # 2. Wrong platform must be rejected
    bad_plat_zip = tmp_path / "bad_plat.zip"
    bad_manifest = {
        "name": "tool-plat",
        "version": "1.0.0",
        "platform": "plan9-riscv64",
        "files": {"bin/a.txt": hashlib.sha256(payload).hexdigest()},
    }
    with zipfile.ZipFile(bad_plat_zip, "w") as zf:
        zf.writestr("component.json", json.dumps(bad_manifest))
        zf.writestr("bin/a.txt", payload)

    r2 = subprocess.run(
        [str(exe), "--data-dir", str(data_dir), "--json", "components", "install", str(bad_plat_zip)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert r2.returncode != 0
    assert json.loads(r2.stdout)["error"]["code"] == "protocol_mismatch"


def test_export_blocks_nonexistent_nested_game_subdir(tmp_path):
    """Verify reject_game_dir_write catches non-existent nested paths inside protected dirs."""
    exe = _require_rust_cli()
    data_dir = tmp_path / "guard_data"
    data_dir.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [str(exe), "--data-dir", str(data_dir), "--json", "index", "gc"],
        capture_output=True,
        text=True,
        timeout=10,
        check=True,
    )

    nested_game_out = (
        tmp_path / "HeavenBurnsRed_Data" / "StreamingAssets" / "does_not_exist" / "nested_out"
    )
    res = subprocess.run(
        [
            str(exe),
            "--data-dir",
            str(data_dir),
            "--json",
            "export",
            "--bundle",
            "any.bundle",
            "--out",
            str(nested_game_out),
        ],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert res.returncode != 0
    assert json.loads(res.stdout)["error"]["code"] == "invalid_argument"
    assert not nested_game_out.exists()


def test_worker_runtime_is_decoupled_from_legacy_modules(tmp_path):
    """Verify worker self-check and scan_bundle/export/preview paths never import legacy [C]/[B] modules."""
    repo_root = pathlib.Path(__file__).resolve().parent.parent

    # 1. Worker `--self-check` passes cleanly without importing legacy CLI or index modules
    sc = subprocess.run(
        [sys.executable, "-m", "backends.unitypy.worker_entry", "--self-check"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert sc.returncode == 0, sc.stderr + sc.stdout
    assert "Worker dependencies and MasterBin schema loaded." in sc.stdout

    # 2. Live worker dispatch (`hello`, `scan_bundle`, helper imports) imports zero superseded modules
    sample = tmp_path / "invalid.bundle"
    sample.write_bytes(b"not-a-unity-bundle")
    probe_code = (
        "import json, pathlib, sys\n"
        "from backends.unitypy import worker\n"
        "from backends.unitypy.worker_entry import _FORBIDDEN_WORKER_MODULES\n"
        "from hbrip import exporters, extract, lua, luadeobf, masterbin, naming, utf\n"
        "guard = worker.PathGuard()\n"
        f"guard.set_roots([{str(tmp_path)!r}])\n"
        "cache = worker.BoundedEnvCache()\n"
        "r_hello, _ = worker._dispatch({'protocol': '1.0', 'id': '1', 'method': 'hello', 'params': {}}, guard, cache)\n"
        "assert r_hello['ok'] is True\n"
        f"r_scan, _ = worker._dispatch({{'protocol': '1.0', 'id': '2', 'method': 'scan_bundle', 'params': {{'path': {str(sample)!r}}}}}, guard, cache)\n"
        "assert r_scan['ok'] is False and r_scan['error']['code'] == 'unsupported_format'\n"
        "leaked = sorted(m for m in _FORBIDDEN_WORKER_MODULES if m in sys.modules)\n"
        "print(json.dumps({'leaked': leaked}))\n"
    )
    proc = subprocess.run(
        [sys.executable, "-c", probe_code],
        cwd=repo_root,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 0, proc.stderr + proc.stdout
    leaked = json.loads(proc.stdout)["leaked"]
    assert leaked == [], f"Worker runtime unexpectedly imported legacy modules: {leaked}"


def test_worker_export_options_schema_unity_ver_raw_only_glob_and_prune(tmp_path, monkeypatch):
    """Synthetic CI coverage for worker `_handle_export`:
    - `BoundedEnvCache` isolates `FALLBACK_UNITY_VERSION`
    - `schema` override validates structure and restores `ACTIVE_SCHEMA`
    - `path_set` accepts iterables and rejects invalid types
    - `path_glob` works without `/`, `*`, `?`
    - `raw_only=True` with `target_path_id` exports raw object bytes
    - failed export prunes empty parent directories and records `skipped_records`/`skipped_types`
    """
    import types
    import UnityPy
    from backends.unitypy import worker
    from hbrip.exporters import text as text_exporter

    bundle = tmp_path / "fake.bundle"
    bundle.write_bytes(b"UnityFS\x00dummy")

    # 1. BoundedEnvCache key includes FALLBACK_UNITY_VERSION
    prev_ver = UnityPy.config.FALLBACK_UNITY_VERSION
    try:
        UnityPy.config.FALLBACK_UNITY_VERSION = "2022.3.1f1"
        k1, _ = worker.BoundedEnvCache._fingerprint([bundle], "fp")
        UnityPy.config.FALLBACK_UNITY_VERSION = "6000.0.65f1"
        k2, _ = worker.BoundedEnvCache._fingerprint([bundle], "fp")
        assert k1 != k2
    finally:
        UnityPy.config.FALLBACK_UNITY_VERSION = prev_ver

    guard = worker.PathGuard()
    guard.set_roots([str(tmp_path)])
    guard.set_writable_roots([str(tmp_path)])
    cache = worker.BoundedEnvCache()

    # 2. Invalid schema override fails fast (never silently falls back)
    with pytest.raises(ValueError, match="invalid MasterBin schema"):
        worker._handle_export(
            {
                "target_bundle": str(bundle),
                "staging_dir": str(tmp_path / "out_bad_schema"),
                "schema": "not-a-dict",
            },
            guard,
            cache,
        )
    with pytest.raises(ValueError, match="invalid MasterBin schema"):
        worker._handle_export(
            {
                "target_bundle": str(bundle),
                "staging_dir": str(tmp_path / "out_bad_schema2"),
                "schema": {"classes": {}},  # missing enums
            },
            guard,
            cache,
        )
    with pytest.raises(ValueError, match="path_set must be a list"):
        worker._handle_export(
            {
                "target_bundle": str(bundle),
                "staging_dir": str(tmp_path / "out_bad_ps"),
                "path_set": "not-a-list",
            },
            guard,
            cache,
        )

    # 3. Synthetic env testing raw_only + target_path_id, exact-name path_glob,
    #    schema restoration, unsupported type recording, and empty-dir pruning
    class _FakeType:
        def __init__(self, name):
            self.name = name

    class _FakeSF:
        name = "CAB-test"
        externals = []
        parent = types.SimpleNamespace(name=str(bundle))

    class _FakeObj:
        def __init__(self, pid, tname, name, raw=b"RAWBYTES", fail_read=False):
            self.path_id = pid
            self.type = _FakeType(tname)
            self.assets_file = _FakeSF()
            self._name = name
            self._raw = raw
            self._fail_read = fail_read

        def peek_name(self):
            return self._name

        def get_raw_data(self):
            return self._raw

        def read(self):
            if self._fail_read:
                raise RuntimeError("boom decode")
            return types.SimpleNamespace(m_Name=self._name, m_Script=self._raw)

    obj_txt = _FakeObj(10, "TextAsset", "Hero", raw=b"hello text")
    obj_fail = _FakeObj(20, "Texture2D", "BrokenTex", fail_read=True)
    obj_unsup = _FakeObj(30, "AudioClip", "Clip1", raw=b"AUDIO")
    ab_typetree = {
        "m_Container": [
            ["Hero.txt", {"asset": {"m_FileID": 0, "m_PathID": 10}}],
            ["Assets/Sub/Broken.png", {"asset": {"m_FileID": 0, "m_PathID": 20}}],
            ["Assets/Audio/Clip1.wav", {"asset": {"m_FileID": 0, "m_PathID": 30}}],
        ]
    }
    ab_obj = types.SimpleNamespace(
        path_id=1,
        type=_FakeType("AssetBundle"),
        assets_file=_FakeSF(),
        read_typetree=lambda: ab_typetree,
    )
    fake_env = types.SimpleNamespace(
        objects=[ab_obj, obj_txt, obj_fail, obj_unsup],
        files={str(bundle): _FakeSF()},
    )
    monkeypatch.setattr(
        cache,
        "get_or_load_with_cabs",
        lambda paths, fp: (fake_env, False, {str(bundle): {"CAB-test"}}),
    )

    # 3a. raw_only=True + target_path_id exports raw object bytes (not decoded)
    out_raw = tmp_path / "out_raw_obj"
    r_raw = worker._handle_export(
        {
            "target_bundle": str(bundle),
            "staging_dir": str(out_raw),
            "target_path_id": 10,
            "raw_only": True,
        },
        guard,
        cache,
    )
    assert len(r_raw["exported_files"]) == 1
    assert pathlib.Path(r_raw["exported_files"][0]).read_bytes() == b"hello text"
    assert r_raw["exported_files"][0].endswith(".textasset.bin")

    # 3b. path_glob without `/`, `*`, `?` still filters strictly to "Hero.txt"
    out_glob = tmp_path / "out_exact_glob"
    custom_schema = {"classes": {"Dummy": {"gen": "Object", "fields": []}}, "enums": []}
    prev_schema = text_exporter.ACTIVE_SCHEMA
    r_glob = worker._handle_export(
        {
            "target_bundle": str(bundle),
            "staging_dir": str(out_glob),
            "path_glob": "Hero.txt",
            "schema": custom_schema,
            "unity_version": "2022.3.1f1",
        },
        guard,
        cache,
    )
    assert text_exporter.ACTIVE_SCHEMA is prev_schema
    assert len(r_glob["exported_files"]) == 1
    assert r_glob["counts"] == {"TextAsset": 1}

    # 3c. Failed export prunes empty dirs and explicit unsupported type records skipped_types/records
    out_fail = tmp_path / "out_fail_prune"
    r_fail = worker._handle_export(
        {
            "target_bundle": str(bundle),
            "staging_dir": str(out_fail),
            "types": ["Texture2D", "AudioClip"],
        },
        guard,
        cache,
    )
    assert r_fail["exported_files"] == []
    assert r_fail["skipped_types"].get("AudioClip") == 1
    assert any(rec[0] == "Texture2D" for rec in r_fail["skipped_records"])
    assert any(rec[0] == "AudioClip" for rec in r_fail["skipped_records"])
    assert not (out_fail / "Assets" / "Sub").exists()
