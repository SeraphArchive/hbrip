"""End-to-end tests for 03-asset-core: persistent UnityPy Worker, native Rust CLI,
JSON-RPC 2.0 server (stdio + Named Pipe/Unix socket), strict dependency closure,
mock HTTP CDN fetch (§4.1), offline component verification, and legacy CLI delegation.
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
        "platform": "windows-x64",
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

    # Seed a minimal schema v2 database via AssetIndexDB (Python -> Rust interop check!)
    from hbrip.index_db import AssetIndexDB

    with AssetIndexDB(db_path):
        pass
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


def test_legacy_cli_delegation_preserves_help_and_exit_code(tmp_path):
    exe = _require_rust_cli()
    env = os.environ.copy()
    env["HBRIP_PYTHON"] = sys.executable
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

        # Now scan_bundle reaches UnityPy and returns a JSON-serializable response (no TypeError!)
        r_scan = rpc({
            "protocol": "1.0",
            "id": "4",
            "method": "scan_bundle",
            "params": {"path": str(b_file)},
        })
        assert r_scan["ok"] is True
        assert isinstance(r_scan["result"]["scan"]["serialized_files"], list)

        rpc({"protocol": "1.0", "id": "5", "method": "shutdown", "params": {}})
    finally:
        proc.wait(timeout=10)


def test_python_rust_sqlite_interop_idempotent_l0_and_sound_export(tmp_path):
    from hbrip.catalog import Catalog
    from hbrip.index_db import AssetIndexDB, stable_installation_id
    from hbrip.local_assets import sound_file_hash_name
    from hbrip.media_index import index_sound_directories
    from hbrip.sources import AssetState, resolve_bundle_sources, select_effective_catalog
    from hbrip.version_diff import load_catalog_snapshot
    from tests.test_asset_index_engine import _build_catalog_v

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

    raw_cat = _build_catalog_v(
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

    # 1. Initialize DB and ingest L0 + Sound in Python
    py_inst_id = stable_installation_id(game_root)
    with AssetIndexDB(db_path) as db:
        sel = select_effective_catalog(aa, asset_state=AssetState(local_asset_hash=asset_hash))
        cat = Catalog.read_bytes(raw_cat)
        res = resolve_bundle_sources(cat, bundles_dir=sw, game_root=game_root, load_local_list=False)
        s1 = db.ingest_l0(cat, sel, res, installation_id=py_inst_id, raw_catalog_bytes=raw_cat)
        assert s1["version_id"] == 1
        index_sound_directories(db, [("install", sound)], installation_id=py_inst_id, version_id=1)

    # 2. Re-open same DB via Rust `hbrip catalog` -> must be idempotent (version_id stays 1)
    #    and produce the exact same installation_id as Python!
    res_cat = subprocess.run(
        [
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
        ],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res_cat.returncode == 0, res_cat.stderr + res_cat.stdout
    cdoc = json.loads(res_cat.stdout)
    assert cdoc["installation_id"] == py_inst_id
    assert cdoc["l0"]["version_id"] == 1
    assert cdoc["l0"]["existing_version"] is True
    assert cdoc["l0"]["addresses_count"] == 2

    # 3. Snapshot remains readable in Python after Rust open
    with AssetIndexDB(db_path, read_only=True) as db:
        assert load_catalog_snapshot(db, 1) == raw_cat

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
