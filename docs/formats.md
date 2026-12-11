# Formats and exporters

## Output types

| Input | Output and limits |
| --- | --- |
| Texture2D, Sprite | PNG; identical sprite/texture output is deduplicated |
| BC6H/HDR texture | Display PNG plus original-block DDS for fidelity |
| TextAsset | Raw bytes, or the specialized Lua/MasterBin path below |
| MonoBehaviour / ScriptableObject | Type-tree JSON; unnamed objects may share a CAB map |
| Mesh | GLB by default, OBJ fallback; explicit OBJ/both modes available |
| Material, AnimationClip and other registered data | Structured JSON |
| GameObject | Hierarchy JSON with transform and component summaries |
| Font | Extracted font data and associated structured assets where supported |
| CRIWARE AWB/ACB | Cue-named audio via vgmstream, optionally encoded by ffmpeg |
| CRIWARE USM | Decrypted/demuxed VP9 stream, losslessly remuxed to MP4 |

The exporter registry is authoritative for supported Unity types. Unity AudioClip
decoding is unsupported. FMOD imports required transitively by UnityPy's export
package are stubbed when unavailable and excluded from frozen builds; actual audio
extraction uses CRIWARE/vgmstream.

## Texture and mesh fidelity

Zero-sized texture placeholders have no atlas data and produce a recorded skip.
Unreadable stream resources become a clear export error. BC6H DDS preserves the
native HDR blocks and their original orientation: a lossless vertical flip is not
available for this format. Row-separable BC1–5 fallback blocks can be flipped.
Other unhandled texture formats can emit raw `.fmt<N>.bin` data.

`gltf.py` writes GLB geometry and supported vertex attributes. If GLB construction
cannot represent a mesh, OBJ is the fallback. Both formats are emitted only when
requested. Hierarchy JSON and mesh output do not reconstruct a complete editable
Unity project or all renderer/material/animation behavior.

## Lua

Lua processing applies to the game's Lua asset paths, not every `.bytes` file.
Encrypted scripts use a base64/AES-CBC wrapper; plain UTF-8 scripts pass through.
`luadeobf.py` uses assignment context to rename minified local variables and emits
a `.lua.namemap.json` sidecar. This is semantic renaming, not recovery of original
variable names. String contents, including dialogue and IDs, retain their values.

`Assets/Lua/Localize/LuaToLocaLizeBin` holds localization MasterBin data, not Lua.
Other binary formats such as VFX blobs retain their real extension and raw bytes.

## MasterBin

`masterbin.py` handles master tables under `Assets/Excel/MasterBin` and localization
tables. The current chain is:

1. Outer AES-256-CBC, remove the first 16 plaintext bytes, then gzip.
2. Inner AES-256-CBC, remove the first 16 plaintext bytes, then Brotli.
3. MemoryPack decoding using `schemas/masterbin_schema.json`, or the file named by
   `--schema` on `gamedata` and `translation`.

For both AES layers, the password is SHA-256 of the layer key. Input bytes 16–31
are the salt; ciphertext joins bytes 0–15 with bytes 32 onward. PBKDF2-HMAC-SHA1
with 10 iterations produces 48 bytes: a 32-byte key and 16-byte IV.

`unpack` removes only the outer layer. `unpack_memorypack` handles the inner layer,
and returns tiny legacy payloads directly. `unpack_to_obj` applies the table schema
and emits field-named objects. Unknown-schema payloads use the most-decoded `.bin`
fallback, including legacy FlatBuffers tables that carry only the outer layer.

`--schema <path>` selects the schema for that one command. The path is read as
given. It is not copied over `schemas/masterbin_schema.json`, and omitting the flag
keeps that shipped file. The command prints `schema: <sha256>` for the file it
loaded, and the same digest is `schemaDigest` in the preset report. A missing or
non-JSON file fails the command; it does not fall back to the shipped schema.

MemoryPack list wrappers use object member counts. Version-tolerant rows carry
member counts, tagged member-size varints and values; `0xFF` denotes a null object.
Strings support UTF-8/UTF-16 encodings and null/empty values; arrays carry a signed
length and enums use their underlying integer. Unsupported schema shapes need
explicit decoder work. The shipped schema is version-dependent, not a promise
that all future tables are supported.

To regenerate the schema from an Il2CppDumper `dump.cs`, use
`tools/gen_schema_from_dumpcs.py`, or the native Rust generator through the
executable with `hbrip advanced masterbin-schema --dump <dump.cs> --out <schema.json>`
(`hbr-masterdata/src/schema_gen.rs`). Both take an explicit input and destination and
neither command reads a game install. For per-class decompiled MasterData C#
files, use `tools/gen_masterbin_schema.py` with the `FlatbufferNative` source
directory. The generators read `MemoryPackable` layouts and ordered
`JsonProperty` fields; unannotated helper classes are excluded. Numeric and
named Object/VersionTolerant layouts are supported. Unreadable or unsupported
layout attributes, a duplicate class name and a dump with no annotated class
fail explicitly, and a refused dump leaves an existing destination unchanged.
If a decompiler cannot decode attribute arguments, use the dump containing their
actual numeric values instead of guessing the layout from the class name.

Keep input dumps/stubs local. Compare the generated schema with the previous one,
cross-check field order/types against the matching assembly, then rerun format
tests before replacing the shipped file. A local dump describes that binary
version; it does not establish compatibility with newer game builds.

## Addressables

The binary catalog parser expects magic `0x0DE38942` and version 2. Its header
stores offsets to keys, locator ID, provider information and build-result hash.
Encoded strings use high bits to distinguish UTF-16 and dynamic joined strings.
Offset arrays describe resource locations, dependencies and request options.

Catalog JSON/TSV are derived manifests, not catalog patches. Bundle discovery also
supports downloaded UnityFS cache files; it does not download missing content.

### Resource-location projection

`hbrip catalog --resource-locations` additionally writes
`catalog/resource_locations.json`. It is opt-in and versioned
(`"format": "hbrip.catalog.resource-locations", "version": 1`); the default
manifest and `unpack`/`gamedata` outputs are unchanged. For every lookup key it
lists each location the catalog declares for that key, in catalog order, with
that location's own `provider`, recorded `type` and `ownerBundle`.

- Keys are tagged (`string`, `integer`, `boolean`, `hash128`, `null`) because the
  binary catalog stores keys of several types; they are not all strings.
- Locations are never merged or deduplicated. A key with competing locations
  keeps all of them, and two keys that share one owning bundle stay separate
  records.
- `ownerBundle` is the location's first dependency bundle, or its own bundle for
  a bundle-keyed entry. When no owner can be resolved it is `null`; the
  location is still emitted.
- `type` is the type name the location records. It is not inferred from the
  internal id or asset path; an absent type stays `null`.
- `catalog.sha256` is the SHA-256 of the `catalog.bin` bytes that were parsed,
  labelled by `sha256Basis`. It measures the catalog input, not the integrity of
  the bundles the catalog points at. A `catalog.hash` sidecar is not used here
  because it is not derived from those bytes.

The file is serialized one record at a time, written to an exclusively-created
temporary file beside it, and published with one atomic replace, so a failed run
leaves any previous projection untouched and a look-alike temp name that already
existed is not touched.

The projection is refused, with the command exiting non-zero and no file
written, when the catalog's key list repeats a decoded key. The parser tracks
last-wins key lookup (`resources_last_wins`) alongside exact collision metadata,
including integer `1` colliding with boolean `true` for compatibility with the
legacy catalog semantics.
Emitting the surviving entry would report a key while silently omitting some of
its locations, so the projection stops instead. This limit is structural: the
default manifest and extraction keep their existing last-occurrence behavior.

Both refusal conditions are known once parsing finishes, so an opt-in run tests
them before it creates the database directory, writes the default manifest or
prints success. A refused opt-in run therefore leaves no default or typed output
and an existing output tree byte-unchanged. This is a refusal gate, not a claim
that the whole output tree is written atomically: a run that passes the gate
still writes its files one at a time.

### Declared bundle-dependency projection

`hbrip catalog --bundle-dependencies` additionally writes
`catalog/bundle_dependencies.json`. It is opt-in, versioned
(`"format": "hbrip.catalog.bundle-dependencies", "version": 1`) and independent
of `--resource-locations`; either flag can be used alone. The default manifest
and the resource-location projection are unchanged.

For every lookup key it lists each location the catalog declares for that key,
in catalog order, with that location's `ordinal` and its own ordered list of
declared direct dependency edges. Unlike `bundle_deps.json`, which merges every
location's edges into one owner-to-dependencies set, these records are not
aggregated by owner: two locations of one bundle with different or differently
ordered edges stay separate.

- Each edge keeps its declared position (`ordinal`) and is either
  `{"kind": "bundle", "bundle": <filename>}` or `{"kind": "unknown", "reason":
  ...}`. Edges are not deduplicated.
- `unknown` reasons distinguish an edge that is not a bundle location
  (`not-a-bundle-location`) from a bundle location whose `InternalId` and
  recorded bundle name both yield no filename
  (`bundle-filename-unresolved`). An unknown edge is kept, so a location never
  serializes as an empty list when it in fact declared an edge.
- `dependenciesComplete` is false exactly when some edge is unknown. A `null`
  `owner` with `dependenciesComplete: true` states that the location declares no
  owning bundle, not that an edge was dropped.
- `owner` reuses the resource-location owner rule, the first named dependency
  bundle or the location's own bundle; `ownerSource` and `ownerOrdinal` record
  which of the two supplied it and where the edge sits in the list.
  `remainingDependencies` is a view of the same edge list reduced to the bundle
  filenames other than the owner edge, in declared order.

The edges are declarations from the parsed catalog. No bundle is opened, hashed
or checked for existence, so this does not describe the dependency graph a
loader would actually load and does not certify local bundle integrity.
`catalog.sha256` measures the parsed `catalog.bin` bytes, as in the
resource-location projection. The projection is refused, with the command
exiting non-zero and no `bundle_dependencies.json` written, on a repeated
decoded key or when the catalog carries no digest of its parsed bytes; as with
the resource-location projection, the opt-in run tests those conditions before
any default artifact or success line is produced. These checks are made for this
output on its own, not inherited from the other opt-in
projection. Writes use the same exclusive temporary file and single atomic
replace.


## CRIWARE

`hbr-media` identifies files by magic instead of relying on extensions and reads
CRI `@UTF` tables (with `worker/hbrip_worker/utf.py` kept as a lightweight helper for tests).
AWB banks are paired to ACB cue sheets by the content MD5 in `StreamAwbHash`,
preserving cue names when available. HCA decoding uses the configured keycode
through vgmstream. WAV is the decoded intermediate; final audio can be Opus,
Vorbis, FLAC or WAV. The default Opus conversion is lossy.

`hbr-media` iterates CRID/USM chunks, reads metadata and removes the CRIWARE video mask
before building IVF/VP9 frames. Merely recognizing VP9 metadata is insufficient:
real-input validation must decode the frames, not just run ffprobe. ffmpeg remuxes
the stream without re-encoding. Tool availability and unsupported streams can
still cause recorded skips/failures.
