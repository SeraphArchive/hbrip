# Development

## Environment

Use Rust (stable), Python 3.11+ and uv. From the repository root:

```sh
uv sync --locked --extra dev
cargo test --workspace --locked --manifest-path rust/Cargo.toml
cargo build --release --locked --manifest-path rust/Cargo.toml
./rust/target/release/hbrip --help
uv run --locked pytest -q -ra
python check_source.py
git diff --check
```

Build the Rust release binaries before running `pytest` so the Rust CLI, JSON-RPC,
CDN and end-to-end parity tests in `tests/test_asset_core.py` and
`tests/test_native_cli_parity.py` execute rather than skip.

CI covers Python 3.11 and 3.14 with Rust stable on Linux and Windows. Frozen
executable packaging targets Windows x64 with Python 3.14. The Python API and
native texture dependencies must work together; changing the UnityPy version
needs exporter and frozen-build verification. Both `uv.lock` and `rust/Cargo.lock`
are committed. Update them deliberately when changing dependency constraints;
`--locked` rejects stale resolution.

The root PyInstaller spec `hbrip-worker.spec` (onedir UnityPy worker component
for split releases) is a maintained build input and must remain tracked. Local media tools belong under ignored
`tools/vgmstream` and `tools/ffmpeg` directories, beside the executable, or on
PATH. For advanced media commands, explicit tool arguments are also available.
ffmpeg/ffprobe handle encoding and video checks; vgmstream handles CRIWARE audio.
Assets-only commands need neither.

`tools/` uses a publication allowlist: the two schema generators and the catalog
probe are source files. Downloaded media binaries, private extraction probes and
tool caches stay ignored. For a fresh dump, regenerate explicitly with
`python tools/gen_schema_from_dumpcs.py path/to/dump.cs hbrip/masterbin_schema.json`.
The same algorithm is built into the native Rust executable as
`hbrip advanced masterbin-schema --dump path/to/dump.cs --out schema.json`, which
runs with zero Python installation. The dump is
read as text and never executed, so its origin does not change the trust model.
Use the stubs generator only when its MemoryPackable attribute arguments are readable.

## Rust workspace

The native core lives in the Cargo workspace under `rust/` (`rust/Cargo.toml`,
`rust/Cargo.lock`, `rust/crates/*`):

| Crate | Responsibility |
| --- | --- |
| `rust/crates/hbr-asset-types` | Shared domain IDs, error taxonomy, query/response models, job state and storage/CDN config |
| `rust/crates/hbr-unity-meta` | UnityFS and SerializedFile metadata reader plus the `hbr-unity-meta` scanner binary |
| `rust/crates/hbr-catalog` | Addressables v2 binary catalog parser, effective catalog selector, installation discovery, source resolver, manifests and v1 projections |
| `rust/crates/hbr-asset-index` | Normalized SQLite schema v2 L0/L1/L2 index engine |
| `rust/crates/hbr-masterdata` | MasterBin AES/GZip/Brotli decryption, MemoryPack schema deserialization, `dump.cs` schema generator, querying and semantic diff |
| `rust/crates/hbr-media` | CRIWARE `@UTF` reader, magic sniffing, ACB/AWB pairing, USM metadata/demux, folder categorization and external tool discovery |
| `rust/crates/hbr-story-data` | Lua story decryption, text inspection, localization parsing, asset reference extraction and `make-langpack` builder |
| `rust/crates/hbr-unity-backend` | Persistent Python UnityPy worker supervisor and versioned NDJSON client |
| `rust/crates/hbr-asset-core` | Shared service core backing both CLI and RPC (`discover`, `catalog`, `search`, `metadata`, `index`, `preview`, `export`, `versions`, `masterdata`, `cdn`, `components`, batch presets/media/ledger/report) |
| `rust/crates/hbr-asset-server` | JSON-RPC 2.0 server over stdio (NDJSON and `Content-Length` framing) and local IPC (Windows Named Pipe / Unix Domain Socket) |
| `rust/crates/hbrip-cli` | Native `hbrip` CLI binary; runs all asset-core, plain, and `advanced` commands natively with zero Python CLI delegation |

Run Rust tests and builds from the repository root or inside `rust/`:

```sh
cargo test --workspace --locked --manifest-path rust/Cargo.toml
cargo build --release --locked --manifest-path rust/Cargo.toml
```

## Persistent UnityPy worker and split packaging

Unity object decoding and texture/model/asset export are isolated behind the
persistent worker under `backends/unitypy/` and the minimal `hbrip/` exporter
modules:

- `backends/unitypy/worker.py`: long-lived stdin/stdout NDJSON worker
  (`protocol: "1.0"`). Redirects incidental Python stdout/warnings to `stderr` so
  the protocol stream stays clean, enforces configured path allowlists
  (`PathGuard` and dynamic `allow_roots`), caches loaded `UnityPy.Environment`
  closures in a bounded LRU cache (`BoundedEnvCache`), and serves `hello`, `ping`,
  `clear_cache`, `preview`, `export`, `extract_text_bytes`, `scan_bundle` and
  `shutdown`.
- `backends/unitypy/worker_entry.py`: frozen PyInstaller entry point that runs the
  persistent worker by default or `--self-check` for verifying frozen native
  decoders and `masterbin_schema.json`.
- `hbrip-worker.spec`: directory-based (`onedir`) PyInstaller spec producing
  `dist/hbrip-unitypy-worker/` without onefile unpack latency while collecting
  only the explicit minimal `hbrip` worker allowlist, UnityPy, native texture
  decoders (`texture2ddecoder`, `etcpak`, `astc_encoder`, `archspec`), `brotli`,
  `Crypto` and `hbrip/masterbin_schema.json` and excluding test-only and removed
  CLI modules (`zhconv`, `rich`, `psutil`, `pytest`).

`build.py` defaults to split packaging (`--mode split`):

```sh
uv run --locked python build.py --mode split
```

It runs `check_source.py`, `cargo test --workspace --locked`,
`cargo build --release --locked` and `pytest`, then stages, smoke-tests, scans for
leaked build-machine paths and packages both archives into `dist/releases/`:

- `hbrip-<version>-<platform>-core.zip` + `.sha256`: native `hbrip`,
  `hbr-unity-meta`, `masterbin_schema.json`, `README.md` and `LICENSE`, verified
  with `--help`, `--version`, `advanced --help`, `scripts --help`,
  `components status --json` and `--self-check`.
- `hbrip-worker-unitypy-<version>-<platform>.zip` + `.sha256`: onedir worker
  directory, dependency notices under `licenses/` and a `component.json` SHA-256
  manifest for offline `hbrip components install`, verified with a `hello`
  handshake, `--self-check` and frozen bytecode path inspection.

Single-target modes (`--mode core`, `--mode worker`) are
also supported. Official releases target `windows-x64`; non-Windows hosts emit a
warning and tag archives with their host platform.

## Test inputs

The default suite runs without a game install. Synthetic builders and fake Unity
objects cover parsing, routing, naming, dependency loading, resume and failure
handling. Real inputs are optional and are not distributed with source packages.
See [fixture layout](../tests/fixtures/README.md).

| Environment variable | Local opt-in input |
| --- | --- |
| `HBRIP_TEST_FIXTURES` | Fixture root; defaults to `tests/fixtures` |
| `HBRIP_UNITY_VERSION` | Fallback Unity version for bundles lacking a version |

Use an empty ignored fixture directory and unset real-input variables to reproduce
the data-free CI suite. Tests must skip explicitly when their particular fixture
is absent; an existing directory with only README is not a supplied fixture set.

## Validation by change

- Rust core, CLI, RPC server and UnityPy worker: run `cargo test --workspace --locked`,
  `cargo build --release --locked`, and `pytest tests/test_asset_core.py tests/test_native_cli_parity.py`.
- CLI routing, catalog projections, schema generation, presets and langpacks:
  covered end-to-end by `tests/test_native_cli_parity.py` and the Rust crate test
  suites (`hbr-catalog`, `hbr-masterdata`, `hbr-story-data`, `hbr-asset-core`, `hbrip-cli`).
- Exporters and naming paths: run the unit tests in `tests/test_export_*.py`,
  `tests/test_naming*.py`, `tests/test_masterbin*.py`, `tests/test_subassets.py`.
- Packaging: follow [releasing](releasing.md), including core `--self-check`,
  worker `hello` and `--self-check`, frozen native import and schema
  checks, and inspection of wheel/sdist contents.

Report pass/skip counts, Python/OS and missing optional inputs. Do not treat a
skipped real-input test or a successful help command as full-game validation.
