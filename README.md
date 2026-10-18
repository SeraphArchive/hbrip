# hbrip

A command-line asset extractor for Heaven Burns Red: scripts, master data,
textures, models, localization and CRIWARE media.

## Usage

1. Download the Windows x64 ZIP from [Releases](https://github.com/SeraphArchive/hbrip/releases) and extract it.
2. For full extraction, place `vgmstream-cli.exe`, `ffmpeg.exe` and `ffprobe.exe`
   on PATH or beside `hbrip.exe` (download separately from
   [vgmstream](https://github.com/vgmstream/vgmstream/releases) and
   [FFmpeg](https://ffmpeg.org/download.html)).
3. Run from PowerShell, replacing `game` with your game folder:

   ```powershell
   .\hbrip.exe unpack "game" "output"
   ```

Use `scripts`, `images` or `translation` instead of `unpack` for selected content;
these commands need no media tools. Run `.\hbrip.exe --help` for other commands.
Game files are supplied by you.

## Building

With Python 3.14, uv and Windows x64:

```sh
uv sync --locked --extra dev
uv run --locked python build.py
```

ZIP and SHA-256 checksum: `dist/releases/`. See [docs](docs/README.md) for design,
development and release maintenance.

## License

[MIT](LICENSE). Dependencies retain their own licenses.
