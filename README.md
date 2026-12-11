# hbrip

A command-line asset extractor for Heaven Burns Red: scripts, master data,
textures, models, localization and CRIWARE media.

## Usage

Releases ship as split Windows x64 archives on [Releases](https://github.com/SeraphArchive/hbrip/releases):

1. Download and extract the native core archive (`hbrip-<version>-windows-x64-core.zip`).
   It contains `hbrip.exe`, `hbr-unity-meta.exe` and `masterbin_schema.json`, and
   runs with zero Python installation for fast discovery, catalog ingestion, layered
   SQLite indexing, asset search/metadata, version diffs, MasterBin schema queries,
   CRIWARE media inspection and the JSON-RPC 2.0 server (`hbrip serve` / alias `hbrip server`).
2. For Unity asset previews, selective exports and full batch extraction (`preview`,
   `export`, `unpack`, `scripts`, `images`, `translation`, `advanced`, etc.), also
   download the optional UnityPy worker component
   (`hbrip-worker-unitypy-<version>-windows-x64.zip`) and install it offline with
   SHA-256 verification:

   ```powershell
   .\hbrip.exe components install .\hbrip-worker-unitypy-<version>-windows-x64.zip
   .\hbrip.exe components status
   ```

3. For full media extraction (CRIWARE audio decoding and USM video remuxing), place
   `vgmstream-cli.exe`, `ffmpeg.exe` and `ffprobe.exe` on PATH or beside `hbrip.exe`
   (download separately from
   [vgmstream](https://github.com/vgmstream/vgmstream/releases) and
   [FFmpeg](https://ffmpeg.org/download.html)).
4. Run from PowerShell, replacing `game` with your game folder:

   ```powershell
   .\hbrip.exe discover
   .\hbrip.exe catalog --game "game"
   .\hbrip.exe unpack "game" "output"
   ```

Use `scripts`, `images` or `translation` instead of `unpack` for selected content;
these commands need no media tools. Run `.\hbrip.exe --help` for all native
asset-core, plain, and `advanced` commands. Game files are supplied by you.

## Building

With Rust (stable), Python 3.14, uv and Windows x64:

```sh
cargo test --workspace --locked
cargo build --release --locked
uv sync --project worker --locked --extra dev
uv run --project worker --locked python build.py
```

Split ZIP archives (`hbrip-<version>-windows-x64-core.zip` and
`hbrip-worker-unitypy-<version>-windows-x64.zip`) and SHA-256 checksums are
written to `dist/releases/`. See [docs](docs/README.md) for design,
development and release maintenance.

## License

[MIT](LICENSE). Dependencies retain their own licenses.
