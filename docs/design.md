# Design

## Scope and entry points

hbrip reads locally available Heaven Burns Red Addressables bundles and CRIWARE
media. Bundle exports use embedded type trees through UnityPy. Runtime extraction
does not require IL2CPP decompilation; regenerating the MasterBin schema is a
separate maintainer operation.

`entry.py` is the frozen executable entry point and calls
`multiprocessing.freeze_support()`. The Python console script calls `hbrip.cli:main`.
`simple.py` resolves input/output folders and delegates work to existing pipelines.
The schema generator is an `advanced` command rather than a plain one, because it
takes an explicit dump and destination instead of an install and output folder.

Plain commands accept an output folder, or a game folder followed by an output
folder. With one folder, discovery starts at the working directory and searches
up to five parents for `HeavenBurnsRed_Data/StreamingAssets/aa`.

| Command | Pipeline |
| --- | --- |
| `unpack` | Assets, audio and movies through `cli.run_all` |
| `scripts` | `gamedata` preset: base Lua and master data |
| `translation` | Language-organized localization preset |
| `images`, `models`, `text`, `fonts`, `prefabs` | Index, then export selected types |
| `data` | Supported types left after the explicit asset categories |
| `audio`, `movies` | Sound-only or movie-only media extraction |
| `advanced` | Full flag-based command interface |

Legacy two-folder invocation and flag-based subcommands remain supported.
Overlapping commands use legacy flags to choose the advanced route. An empty
`data` type remainder returns without extracting anything: an empty filter in the
underlying extractor would otherwise mean every supported type.

## Discovery and resolution

`discovery.py` finds ordinary `StandaloneWindows64/*.bundle` files and downloaded
`AssetBundleCache/<name-hash>/<content-hash>/__data` bundles, plus Windows
LocalLow download caches when enabled. Cache bundle identifiers include both
parent hashes, since the filename alone is shared by every entry.

`sources.py` and `local_assets.py` implement L0 effective catalog selection and
bundle availability resolution:
- Explicit `--catalog` overrides take precedence, followed by an exact full-hash
  match against cached remote catalogs (`catalog_<localAssetHash>.bin`), and
  otherwise the installed `aa/catalog.bin` (marking `possibly_stale` when
  `localAssetHash` is absent or disagrees with `settings.json`).
- `local_assets_list.json` in `resources.assets` is decrypted when readable to
  compare `LocalAssetsManager.Contains` routing against on-disk files, falling
  back to file-existence approximation with an explicit warning if unavailable.
- Bundles are classified into `installed`, `cached`, `fetched`, `remote_only`,
  `load_failed`, or `missing`.

`index_db.py`, `index_engine.py`, `rust_meta.py`, `media_index.py`,
`derived_cache.py`, and `version_diff.py` provide the normalized layered index
(`.hbrip/asset_index.sqlite`):
- L0 stores `version`, `bundle` (keyed by 32-byte content identity BLOB),
  `version_bundle`, `local_file`, `asset_address`, `dependency`, and compressed
  `catalog_snapshot` rows so unchanged bundles are reused across versions.
- L1 stores `serialized_file`, `object` (numeric `class_id`, signed 64-bit
  `path_id`, offsets/sizes without redundant empty paths), `external_ref`,
  `container_mapping`, and `index_error` rows. Scanning prefers the bounded
  block-level Rust reader (`rust/crates/hbr-unity-meta`) and falls back to
  UnityPy on explicit `unsupported` format responses.
- L2 (`derived_cache`) keys derived artifacts on content identity, dependency
  fingerprint, decoder configuration, and parser revision with LRU pruning.
- `media_file` incrementally indexes `Sound/` CRIWARE files (`@UTF`, `AFS2`,
  `CRID`), pairs ACB/AWB banks by `StreamAwbHash`, and cross-references catalog
  addresses.
- Keyset-paginated `browse` queries and `diff` version comparisons are exposed
  through `hbrip advanced`.

`catalog.py` parses the Addressables v2 binary catalog and derives address/label
maps and dependency edges. An asset's first dependency is its owning bundle;
additional dependencies are loaded through the dependency graph rather than
treated as duplicate owners. `catalog_write.py` produces human-readable manifests.
`catalog_locations.py` writes an opt-in, versioned key-to-location projection
(`hbrip catalog --resource-locations`) that keeps every competing location and
each location's own provider, recorded type and nullable owner bundle. It is
refused when the key list repeats a decoded key, because the parser's key dict
is last-wins and the earlier locations are no longer available.
`catalog_dependencies.py` writes a second opt-in projection
(`hbrip catalog --bundle-dependencies`) of each location's own ordered declared
dependency edges, including edges whose bundle filename cannot be named. It
shares the parser and the same two refusals but has its own collision and
digest checks, and it reads no bundle file. An opt-in run tests both refusal
conditions before it writes the default artifacts or prints success.

`loader.py` loads the target bundle and its dependency closure. Catalog edges are
preferred where available; external CAB references can be resolved through the
index. The closure cap scales with the memory budget, between 128 and 4096 bundles.
A truncated closure is reported. Encrypted or unsupported catalogs can use the
index backend in the preset pipeline; this does not make those catalogs parseable.

## Export and naming

`extract.py` visits supported objects and dispatches to `exporters/`. Names prefer
container paths, then reconstructed GameObject/component hierarchy, and finally
CAB-qualified unnamed identity. Cross-file references are resolved within the
loaded closure where possible; an unresolved reference remains explicit.

`naming.py` sanitizes filename components for Windows, including device names,
control characters, separators, trailing spaces/dots and long components. Long
names retain a stable hash suffix. Atomic temporary outputs include the process
identity so workers do not share temporary filenames.

Unnamed MonoBehaviour/ScriptableObject subassets are consolidated into per-CAB
maps. Prefab hierarchy exports carry component data; separate unnamed component
exports already represented there are reduced. Texture/sprite pairs are deduplicated
only when their exported bytes match. [Formats](formats.md) describes fidelity
limits and fallback output.

## Scheduling, progress and resume

`scheduler.py` chooses workers from CPU and available RAM, with a nominal 512 MiB
per worker. Default budget is 90% of available RAM; budgets exceeding physical RAM
are capped. Explicit worker settings and native library allocations mean this is
a scheduling estimate, not an operating-system memory limit.

Workers return results; the coordinator updates ledgers through one writer.
`ledger.py` compares input identity and file metadata. Failed work remains eligible
for retry. Type commands use separate `extract_<types>.sqlite` files, so completing
images does not mark models from the same bundle complete. Full extraction has its
own ledger.

## Output contract

Full extraction writes the following tree. Presets and single-category commands
write only the relevant portions.

```text
output/
  assets/          # Container/hierarchy paths and CAB-qualified fallbacks
  media/
    Sound/         # Category, bank, cue
    Movie/         # Category and movie name
  catalog/         # Catalog JSON, addresses TSV and dependency JSON
  .hbrip/          # Index, catalog and resume SQLite databases
  _report.json     # Full-run aggregate and output statistics
```

Failures and unsupported types are counted; `assets/_skipped.log` records detailed
asset skips and closure warnings. Fresh extraction clears stale skip logs, while
resumed extraction preserves relevant records. Read reports as partial extraction
evidence: a successful process exit alone does not establish complete asset parity.

Media defaults to Opus audio and losslessly remuxed video. `mediacat.py` maps bank
prefixes and movie tags into semantic categories with a prefix fallback. Optional
media executables are located externally; see [releasing](releasing.md).

## Rust asset-core, Worker, and RPC service

The Rust workspace under `rust/` provides the shared native asset library, CLI,
and local JSON-RPC 2.0 service while preserving legacy Python pipelines:

- `hbr-asset-types`, `hbr-catalog`, `hbr-unity-meta`, and `hbr-asset-index`:
  shared domain identifiers (with signed 64-bit `path_id` serialized as decimal
  strings), L0 Addressables v2 parsing and effective catalog selection, bounded
  UnityFS/SerializedFile scanning + streaming uncompressed CRC32 verification,
  and normalized SQLite v2 storage with single-writer locking and read-only
  snapshot access.
- `hbr-masterdata`, `hbr-media`, and `hbr-story-data`: pure-Rust MasterBin
  decryption/MemoryPack querying/diffing, CRIWARE `@UTF`/ACB/AWB/USM inspection
  and pairing, and HBR Lua decryption with asset-reference extraction.
- `hbr-unity-backend` + `backends/unitypy/worker.py`: lazily spawned persistent
  Python UnityPy Worker using versioned NDJSON control messages, stderr log
  isolation, root-path allowlisting, bounded environment caching, crash restart,
  and controlled temp-file handoff for previews and exports.
- `hbr-asset-core`: implements `AssetRepository`, strict all-or-nothing
  dependency closure checks (`remote_only`/`load_failed` returns `unavailable`
  with missing items and produces no partial export), staging-then-atomic-commit
  exports with path-traversal and game-directory write guards, L2 LRU preview
  cache, offline SHA-256 component installation, and opt-in HTTPS CDN fetch
  (disabled by default, verified against catalog `BundleSize` and UnityFS CRC32,
  written only to hbrip's fetched cache).
- `hbr-asset-server`: JSON-RPC 2.0 service over stdio (NDJSON and
  `Content-Length` framing) and local shared IPC (Windows Named Pipe / Unix
  Domain Socket).
- `hbrip-cli` (`hbrip` binary): fast zero-Python paths for `--help`, `discover`,
  `catalog`, `search`, `metadata`, `index`, `versions`, `masterdata`, `media`,
  `cdn`, `server`, and `components`, plus transparent delegation for legacy
  plain and `advanced` batch commands.
