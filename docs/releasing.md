# Releasing

## Repository and workflows

Public repository: [SeraphArchive/hbrip](https://github.com/SeraphArchive/hbrip).
The README stays minimal; design and maintenance information lives in this folder.

`ci.yml` runs on branch pushes, pull requests and manual dispatch. It installs the
committed dependency resolution using uv 0.11.2, sets up the stable Rust toolchain
(`dtolnay/rust-toolchain@stable`), checks public files, runs
`cargo test --workspace --locked` and `cargo build --release --locked` under
`rust/`, runs the data-free pytest suite (including Rust CLI/RPC/interop tests),
and builds wheel/sdist on Linux and Windows with Python 3.11/3.14. After those
jobs pass, Windows x64 packaging runs `build.py --mode split` to build, smoke-test
and scan both the native Rust core archive and the onedir UnityPy worker component
and uploads all ZIP/checksum artifacts for 14 days.
The uv setup action uses the verified `astral-sh/setup-uv@v7` ref.

CI has read-only repository permissions and does not publish GitHub Releases.
Tag pushes and release publication do not trigger this CI workflow.
`release.yml` runs when a Release with a `hbrip-v` tag is published, checks out
that tag, sets up Rust stable, Python 3.14, uv and UPX, validates its version
against `pyproject.toml`, runs `build.py --mode split`, and uploads all four
split Windows x64 release assets (`hbrip-<version>-windows-x64-core.zip`,
`hbrip-worker-unitypy-<version>-windows-x64.zip` and both `.sha256` checksum
files) to that same Release. For example, version `0.1.0` uses tag `hbrip-v0.1.0`.
Mismatched versions fail before packaging. Other tag prefixes are ignored.
Re-running the Release job replaces those assets.
Only the release job has repository write permission; CLI authentication is
supplied only to the upload step. Publish a tag containing both workflows and the local
UPX setup action; adding the workflow only to a different branch is insufficient.

## Build and package

On Windows x64 with Rust (stable), Python 3.14 and uv:

```sh
uv sync --locked --extra dev
uv run --locked python build.py
```

The package version comes from `pyproject.toml`. Keep `hbrip.__version__`,
`rust/Cargo.toml` (`[workspace.package].version`), and the version smoke
assertion aligned when changing it (validated automatically by `build.py`).
`--skip-tests` exists for local packaging iteration; release candidates must
pass the full default suite.

## Compression

CI and Release use the shared `.github/actions/setup-upx` action to download UPX
5.2.1 from its official release, verify the pinned SHA-256 checksum and pass the
directory to `build.py --upx-dir`. Locally, UPX can be supplied on PATH or with
`--upx-dir <directory>`; an explicit directory must contain `upx.exe`. Use
`--no-upx` to build without native-library compression for comparison.

PyInstaller compresses eligible DLL/PYD inputs before assembling the executable.
It preserves its built-in exclusions for incompatible binaries, including CFG
images. Do not run UPX over the completed one-file executable: its payload is a
PyInstaller archive. Smoke checks run against the resulting packaged executable.
Python bytecode/resources are already compressed by PyInstaller, so UPX cannot
eliminate the full runtime/dependency size.

The spec collects required data resources without duplicate Python source files.
Crypto's upstream self-tests, fsspec's test configuration and pytest are excluded;
runtime algorithms and native libraries remain included. The build checks that
these test-only modules are absent. Preserve UnityPy resources, archspec CPU data, zhconv's
dictionary and the MasterBin schema when changing collection rules.

## Package contents

`build.py` checks public source, runs tests, and supports split native packaging
(`--mode split`, the default) as well as `--mode core`, `--mode worker`, and
`--mode legacy-onefile`:

```text
dist/releases/hbrip-<version>-windows-x64-core.zip
dist/releases/hbrip-<version>-windows-x64-core.zip.sha256
dist/releases/hbrip-worker-unitypy-<version>-windows-x64.zip
dist/releases/hbrip-worker-unitypy-<version>-windows-x64.zip.sha256
```

The core archive contains the native Rust `hbrip.exe` and `hbr-unity-meta.exe`
binaries, MasterBin schema, README and LICENSE. The optional worker archive is a
directory-based PyInstaller distribution (`hbrip-worker.spec`) with upstream
notices and a `component.json` SHA-256 manifest that can be installed offline
with `hbrip components install <archive>`. `--mode legacy-onefile` retains the
single-file PyInstaller bundle (`hbrip-<version>-windows-x64.zip`).

The build collects installed distribution notices, including vendored notices,
plus Python's license and PyInstaller's bootloader license. Use a dedicated locked
environment to keep the inventory reproducible. Upstream terms remain applicable;
MIT covers hbrip's own code and documentation.

External ffmpeg, ffprobe and vgmstream executables are supplied separately and are
not bundled. Users performing full extraction need them discoverable next to
hbrip, under its corresponding tools folders, or on PATH. Check real media
extraction with the intended versions before declaring a release compatible.

## Public-file hygiene

`python check_source.py` scans tracked files and nonignored new files, rejects
machine paths, obsolete session instructions, unexpected binary files and commit
annotations, and verifies local Markdown links stay inside the repository and
resolve. Deleted tracked files are excluded. Source archives use the explicit
source-file selection when Git metadata is absent.

`.gitignore` keeps environments, test caches, build outputs, databases and journals,
secrets, captures, game files, extracted data, private tools and agent session state
local. Ignore rules do not remove files already tracked: inspect `git ls-files`
as well as `git status --short` before exporting a fresh repository. Keep the
maintained specs (`hbrip-worker.spec`, `hbrip.spec`), lock files (`uv.lock`,
`rust/Cargo.lock`), public schema generators and catalog probe included.

Binary packages (`core`, `worker` and `legacy-onefile`) are staged from an
allowlist, scanned for this build's repository and Python environment paths,
and accompanied by a SHA-256 checksum. Embedded `hbrip` and `backends` bytecode,
including nested functions and the entry point, is also checked for absolute
source filenames. Compiled
third-party libraries can carry their upstream build paths; package validation
does not prove every byte of native code is path-free. Inspect extracted PyInstaller
archive entries and native strings if changing the freezer or native dependencies.

## Release checklist

1. Run public-file checks, default tests, wheel/sdist builds and Windows packaging
   in a fresh checkout. Inspect source archives for private inputs or omitted files.
2. Verify ZIP entries, checksum, notices and execution after extracting to a clean
   directory. Test native decoding and schema loading in the frozen executable.
3. Run optional real-game asset/audio/movie checks against each claimed supported
   build. Inspect skips, errors, closure warnings and extraction reports.
4. Confirm the new public repository's Actions permissions, run hosted CI, and
   review all platform results. Local validation is separate evidence.
5. Publish a Release with the matching `hbrip-v<version>` tag and verify all four
   uploaded split ZIP archives and `.sha256` checksums from the Release workflow.
   State known format/version limits and separately supplied media-tool requirements.

Recommended follow-up work: an automated dependency update/security review policy,
and a full user guide maintained independently of
the minimal README. Preserve Git history during preparation; exporting a new
repository is a separate publication operation.
