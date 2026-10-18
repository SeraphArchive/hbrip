# Design

## Scope and entry points

hbrip reads locally available Heaven Burns Red Addressables bundles and CRIWARE
media. Bundle exports use embedded type trees through UnityPy. Runtime extraction
does not require IL2CPP decompilation; regenerating the MasterBin schema is a
separate maintainer operation.

`entry.py` is the frozen executable entry point and calls
`multiprocessing.freeze_support()`. The Python console script calls `hbrip.cli:main`.
`simple.py` resolves input/output folders and delegates work to existing pipelines.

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
`AssetBundleCache/<name-hash>/<content-hash>/__data` bundles. Cache bundle identifiers
include both parent hashes, since the filename alone is shared by every entry.

`index.py` records CAB identity and asset path/type/path ID in SQLite. It is
resumable and uses the catalog content hash as a rebuild gate. Type commands scan
the available bundles once before selecting the bundles containing their types.

`catalog.py` parses the Addressables v2 binary catalog and derives address/label
maps and dependency edges. An asset's first dependency is its owning bundle;
additional dependencies are loaded through the dependency graph rather than
treated as duplicate owners. `catalog_write.py` produces human-readable manifests.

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
