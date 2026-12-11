# Presets and language packs

## Preset selection

`hbr-asset-core/src/presets.rs` defines case-insensitive path rules over original asset paths and
relocates their outputs into purpose-specific trees. It uses a parseable catalog
when available; otherwise it builds an index of locally available bundles.
Resolve-only mode writes the selected bundle list without extracting assets.

| Preset | Selection | Output |
| --- | --- | --- |
| `gamedata` / plain `scripts` | Base Lua excluding localization overlays; base MasterBin | `gamedata/lua`, `gamedata/master` |
| `translation` | Base Lua/master plus Lua, master, UI and content localization | `translation/<language>/<category>` |

`--base-lang` labels base-language output. Translation `--roots` selects among
`lua`, `master`, `ui`, `contents`; omission selects all four. Overlay language
segments preserve their casing. Extraction passes a target-path set so resolving
a bundle does not export every unrelated asset inside it. A staging directory is
relocated into the preset output and a manifest/report records the result.

The source patterns include `Assets/Lua/Localize/LuaToLocaLizeBin/<language>`,
`Assets/Excel/Localize/<language>/MasterBin`, `Assets/UI/Localize/<language>` and
`Assets/Contents/Localize/<language>`. Base Lua and master assets carry their
language implicitly; `--base-lang` makes that explicit in the output tree.

## Language-pack generation

`hbrip advanced make-langpack` consumes extracted global and source-build trees
via the native Rust pipeline in `hbr-story-data/src/langpack.rs` (with MIT-clean
Traditional-to-Simplified Chinese fallback conversion in `zh_convert.rs`): it
reads reference overlays and image/font configs, tokenizes translatable Lua
strings, aligns base/source strings to fill labels, resolves and copies
image/font assets, and writes the pack and report.

The text key is uppercase MD5 of the UTF-8 base string. Reference overlays define
the allowed label set. Positional pairing is accepted only where source/base
structure aligns; drift is skipped and reported. Optional fallback text can fill
missing labels using Chinese conversion. Conversion does not create a verified
translation, and unmatched labels remain omitted.

Image/font configs identify base keys and localized assets. A source build's base
language may have its images/fonts outside a localization subtree; resolution
must account for that asymmetry. Missing assets stay visible in the report.
The CLI includes image/font generation unless `--text-only` is given.

```text
output/
  mapper.json
  langpack/<target>/
    text/overlay.json
    images/LoadLocalizeImageConfig.json
    fonts/LoadLocalizeFontConfig.json
    _langpack_report.json
```

Image/font files accompany their generated configs. This is a plain-file package
for a compatible runtime consumer. hbrip does not patch a game catalog, build an
injectable Addressables overlay, change the server locale or make languages
selectable in a running client. Runtime integration and actual glyph rendering
must be verified separately.

## Maintenance checks

Use synthetic source/global trees to check tokenization, label identity, alignment
drift, fallback counts, image/font resolution and output config paths. For real
inputs, compare `_langpack_report.json` counts and inspect missing entries before
claiming coverage. Keep extracted text, images, fonts and generated packs local.
