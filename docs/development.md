# Development

## Environment

Use Python 3.11+ and uv. From the repository root:

```sh
uv sync --locked --extra dev
uv run --locked hbrip --help
uv run --locked pytest -q -ra
python check_source.py
git diff --check
```

CI covers Python 3.11 and 3.14 on Linux and Windows. Frozen executable packaging
targets Windows x64 with Python 3.14. The Python API and native texture dependencies
must work together; changing the UnityPy version needs exporter and frozen-build
verification. The lock file is committed. Update it deliberately when changing
dependency constraints; `--locked` rejects stale resolution.

The root `hbrip.spec` is a maintained build input and must remain tracked. Local
media tools belong under ignored `tools/vgmstream` and `tools/ffmpeg` directories,
beside the executable, or on PATH. For advanced media commands, explicit tool
arguments are also available. ffmpeg/ffprobe handle encoding and video checks;
vgmstream handles CRIWARE audio. Assets-only commands need neither.

`tools/` uses a publication allowlist: the two schema generators and the catalog
probe are source files. Downloaded media binaries, private extraction probes and
tool caches stay ignored. For a fresh dump, regenerate explicitly with
`python tools/gen_schema_from_dumpcs.py path/to/dump.cs hbrip/masterbin_schema.json`.
The same generator is reachable from the packaged executable as
`hbrip advanced masterbin-schema --dump path/to/dump.cs --out schema.json`, which
is what a checkout needs when it can only run the tool instead of its source. Both
delegate to `hbrip/schema.py`; keep that module as the only parser. The dump is
read as text and never executed, so its origin does not change the trust model.
Use the stubs generator only when its MemoryPackable attribute arguments are readable.

## Test inputs

The default suite runs without a game install. Synthetic builders and fake Unity
objects cover parsing, routing, naming, dependency loading, resume and failure
handling. Real inputs are optional and are not distributed with source packages.
See [fixture layout](../tests/fixtures/README.md).

| Environment variable | Local opt-in input |
| --- | --- |
| `HBRIP_TEST_FIXTURES` | Fixture root; defaults to `tests/fixtures` |
| `HBRIP_TEST_AA` | Global `StreamingAssets/aa` directory |
| `HBRIP_TEST_YOSTAR_AA` | Source-build `StreamingAssets/aa` directory |
| `HBRIP_SLOW_TESTS` | Enable the source-build full-index integration test |
| `HBR_USM_SAMPLE` | A single USM/CRID file |
| `HBR_GAME` | Game root used by optional USM tests |
| `HBRIP_UNITY_VERSION` | Fallback Unity version for bundles lacking a version |

Use an empty ignored fixture directory and unset real-input variables to reproduce
the data-free CI suite. Tests must skip explicitly when their particular fixture
is absent; an existing directory with only README is not a supplied fixture set.

## Validation by change

- CLI routing: run `test_simple_*`, `test_cli_*` and help commands; verify both
  plain and advanced dispatch and the missing-game error/exit code.
- Dependency/naming/export paths: run the relevant loader, naming and exporter
  tests, including closure caps, duplicate object IDs and malformed resources.
  The catalog projections are covered by `test_catalog_locations` and
  `test_catalog_dependencies`, both driven by the same synthetic catalog
  builder and reading no game files.
- Resume/concurrency: run ledger, scheduler and simple-resume tests; changing a
  selected type must not reuse another type set's completed ledger.
- Formats: use synthetic byte vectors first. Real asset and media tests add
  compatibility evidence but do not replace deterministic unit checks.
- Packaging: follow [releasing](releasing.md), including frozen native import and
  schema checks and inspection of wheel/sdist contents.

Report pass/skip counts, Python/OS and missing optional inputs. Do not treat a
skipped real-input test or a successful help command as full-game validation.
