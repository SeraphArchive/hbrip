# Design

## Scope and entry points

hbrip reads locally available Heaven Burns Red Addressables bundles and CRIWARE
media. Bundle exports use embedded type trees through UnityPy. Runtime extraction
does not require IL2CPP decompilation; regenerating the MasterBin schema is a
separate maintainer operation.

`hbrip` (`crates/hbrip-cli`) is the native Rust executable handling all
asset-core, plain extraction, and `advanced` commands with zero Python CLI
delegation. Python is invoked only via the lazily spawned persistent UnityPy
Worker (`worker/hbrip_worker/worker.py`) when Unity bundle object decoding or export
is needed. The schema generator is an `advanced` command rather than a plain one,
because it takes an explicit dump and destination instead of an install and
output folder.

Plain commands accept an output folder, or a game folder followed by an output
folder. With one folder, discovery starts at the working directory and searches
up to five parents for `HeavenBurnsRed_Data/StreamingAssets/aa`.

| Command | Pipeline |
| --- | --- |
| `unpack` | Assets, audio and movies through `hbr-asset-core::batch::run_all_batch` |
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

## Discovery, catalog, and indexing

Discovery, L0 catalog parsing, effective catalog selection, source resolution,
layered SQLite v2 indexing, version diffs, and catalog projections are all
implemented natively in Rust (`hbr-catalog`, `hbr-unity-meta`, `hbr-asset-index`,
and `hbr-asset-core`):
- `hbr-unity-meta::discovery` finds ordinary `StandaloneWindows64/*.bundle` files
  and downloaded `AssetBundleCache/<name-hash>/<content-hash>/__data` bundles,
  plus Windows LocalLow download caches when enabled.
- `hbr-catalog` implements Addressables v2 binary catalog parsing, effective
  catalog selection (explicit `--catalog`, cached remote `catalog_<hash>.bin`, or
  installed `aa/catalog.bin` with `possibly_stale` detection), `local_assets_list.json`
  decryption and discrepancy reporting, default manifests (`catalog.json`,
  `bundle_deps.json`, `addresses.tsv`), and the three opt-in v1 projections
  (`--resource-locations`, `--bundle-dependencies`, `--bundle-sources`) with
  early duplicate-key and unmeasured-digest preflight refusal.
- `hbr-asset-index` provides the normalized layered SQLite v2 index
  (`.hbrip/asset_index.sqlite`) across L0 (`version`, `bundle`, `version_bundle`,
  `local_file`, `asset_address`, `dependency`, compressed `catalog_snapshot`),
  L1 (`serialized_file`, `object`, `external_ref`, `container_mapping`,
  `index_error`), L2 (`derived_cache` with LRU eviction), and `media_file` for
  incremental `Sound/` CRIWARE indexing. Opening a catalog selects that version
  for default queries, including after a rollback. The last installation that
  opened a version scopes its media lookups. Standalone indexes remain usable
  without a catalog. Additional logical names for identical contents in a single
  catalog have separate v2 rows and may require an extra L1 scan.
- `hbr-asset-core` provides transitive dependency closure loading (capped between
  128 and 4096 bundles with truncation reporting), batch extraction presets
  (`gamedata`/`scripts`/`translation`), SQLite resume ledgers (`extract*.sqlite`,
  `media.sqlite`), `_report.json` / `_skipped.log`, and CRIWARE batch decoding.

## Export and naming

`worker/hbrip_worker/worker.py` visits supported objects and dispatches to `worker/hbrip_worker/exporters/`. Names prefer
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

Address previews require the exact internal path and optional subasset name
in the owner bundle. Only bundle browsing can choose a representative object.
The export service checks dependencies before staging and publishes files one at
a time. A failure during publication can leave earlier files in place. Cross-volume
exports copy to a temporary sibling before replacing each destination.

## Scheduling, progress and resume

`hbr-asset-core::batch` computes the bundle dependency closure cap from the
configured memory budget (defaulting to a 4 GiB heuristic unless overridden with
`--memory-budget`) and executes Unity exports through the persistent UnityPy
Worker while updating ledgers from a single Rust coordinator thread.
`hbr-asset-core::ledger` compares input identity and file metadata. Failed work
remains eligible for retry. Type commands use separate `extract_<types>.sqlite`
files, so completing images does not mark models from the same bundle complete.
Full extraction has its own ledger. Bundle resume also checks the dependency
paths, sizes and modification times, export settings and presence of the listed
outputs. Entries without export context run once to populate it. Incomplete
closures and object errors remain eligible for retry. Media uses its own ledger.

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

Media defaults to Opus audio and losslessly remuxed video. `hbr-media::mediacat`
maps bank prefixes and movie tags into semantic categories with a prefix fallback.
Optional media executables are located externally; see [releasing](releasing.md).

## Rust asset-core, Worker, and RPC service

The root Rust Cargo workspace (`Cargo.toml`, `crates/*`) provides the shared native asset library, CLI,
and local JSON-RPC 2.0 service:

- `hbr-asset-types`, `hbr-catalog`, `hbr-unity-meta`, and `hbr-asset-index`:
  shared domain identifiers (with signed 64-bit `path_id` serialized as decimal
  strings), L0 Addressables v2 parsing, manifests/projections and effective catalog
  selection, bounded UnityFS/SerializedFile scanning + streaming uncompressed
  CRC32 verification, and normalized SQLite v2 storage with single-writer locking
  and read-only snapshot access.
- `hbr-masterdata`, `hbr-media`, and `hbr-story-data`: pure-Rust MasterBin
  decryption/MemoryPack querying/diffing and `dump.cs` schema generation, CRIWARE
  `@UTF`/ACB/AWB/USM inspection/demux/categorization, and HBR Lua decryption with
  asset-reference extraction and `make-langpack` assembly.
- `hbr-unity-backend` + `worker/hbrip_worker/worker.py`: lazily spawned persistent
  Python UnityPy Worker using versioned NDJSON control messages, stderr log
  isolation, root-path allowlisting, bounded environment caching, crash restart,
  and controlled temp-file handoff for previews and exports.
- `hbr-asset-core`: implements `AssetRepository`, strict all-or-nothing
  dependency closure checks (`remote_only`/`load_failed` returns `unavailable`
  with missing items and produces no partial export), staged, per-file atomic
  exports with path-traversal and game-directory write guards, L2 LRU preview
  cache, offline SHA-256 component installation, opt-in HTTPS CDN fetch (disabled
  by default, verified against catalog `BundleSize` and UnityFS CRC32, written
  only to hbrip's fetched cache), and native batch extraction/presets/ledger/report.
- `hbr-asset-server`: JSON-RPC 2.0 service over stdio (NDJSON and
  `Content-Length` framing) and local shared IPC (Windows Named Pipe / Unix
  Domain Socket).
- `hbrip-cli` (`hbrip` binary): runs all asset-core, plain extraction, and
  `advanced` commands natively in Rust, spawning the persistent UnityPy Worker
  lazily only when Unity object decoding or export is required.
