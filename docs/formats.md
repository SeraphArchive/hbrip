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
3. MemoryPack decoding using `hbrip/masterbin_schema.json`.

For both AES layers, the password is SHA-256 of the layer key. Input bytes 16–31
are the salt; ciphertext joins bytes 0–15 with bytes 32 onward. PBKDF2-HMAC-SHA1
with 10 iterations produces 48 bytes: a 32-byte key and 16-byte IV.

`unpack` removes only the outer layer. `unpack_memorypack` handles the inner layer,
and returns tiny legacy payloads directly. `unpack_to_obj` applies the table schema
and emits field-named objects. Unknown-schema payloads use the most-decoded `.bin`
fallback, including legacy FlatBuffers tables that carry only the outer layer.

MemoryPack list wrappers use object member counts. Version-tolerant rows carry
member counts, tagged member-size varints and values; `0xFF` denotes a null object.
Strings support UTF-8/UTF-16 encodings and null/empty values; arrays carry a signed
length and enums use their underlying integer. Unsupported schema shapes need
explicit decoder work. The shipped schema is version-dependent, not a promise
that all future tables are supported.

To regenerate the schema from an Il2CppDumper `dump.cs`, use
`tools/gen_schema_from_dumpcs.py`. For per-class decompiled MasterData C# files,
use `tools/gen_masterbin_schema.py` with the `FlatbufferNative` source directory.
Both read `MemoryPackable` layouts and ordered `JsonProperty` fields; unannotated
helper classes are excluded. Numeric and named Object/VersionTolerant layouts
are supported. Unreadable or unsupported layout attributes fail explicitly.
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

## CRIWARE

`criware.py` identifies files by magic instead of relying on extensions. `utf.py`
reads CRI UTF tables. AWB banks are paired to ACB cue sheets by the content MD5 in
`StreamAwbHash`, preserving cue names when available. HCA decoding uses the
configured keycode through vgmstream. WAV is the decoded intermediate; final audio
can be Opus, Vorbis, FLAC or WAV. The default Opus conversion is lossy.

`usm.py` iterates CRID chunks, reads metadata and removes the CRIWARE video mask
before building IVF/VP9 frames. Merely recognizing VP9 metadata is insufficient:
real-input validation must decode the frames, not just run ffprobe. ffmpeg remuxes
the stream without re-encoding. Tool availability and unsupported streams can
still cause recorded skips/failures.
