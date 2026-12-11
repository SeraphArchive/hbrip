# Working on hbrip

This repository is published as `SeraphArchive/hbrip`. Keep build inputs and
documentation self-contained. Game files and extracted output are supplied locally
and belong in ignored directories. Preserve existing local changes.

For CLI, extraction, dependency loading or output changes, read
[docs/design.md](docs/design.md) and [docs/formats.md](docs/formats.md).
For presets or language packs, also read [docs/localization.md](docs/localization.md).
For test inputs and validation, read [docs/development.md](docs/development.md).
For workflows, dependencies or packaging, read [docs/releasing.md](docs/releasing.md).

## Validation

- Run `python check_source.py` and `git diff --check` after editing public files.
- Use `cargo test --workspace --locked` for Rust changes, and `uv sync --project worker --locked --extra dev` / `uv run --project worker --locked pytest -q` for worker and CLI integration tests.
- For packaging changes, run `uv run --project worker --locked python build.py` on Windows x64;
  check the ZIPs, checksums, notices and native CLI / frozen worker smoke checks.
- Report skipped real-input tests separately from passing tests. Local checks do
  not establish a hosted Actions result or compatibility with every game version.

## Compatibility

- Keep plain commands and the advanced CLI working. Delegate extraction to the
  shared pipelines; keep format handling out of the command dispatcher.
- Preserve original asset identity, dependency closure, filename safety,
  atomic output writes and resume ledger separation between type selections.
- Keep unsupported/failed exports visible in reports. Document fallbacks precisely.
- Use synthetic inputs for CI. Real fixture tests must skip explicitly when their
  inputs are absent; machine-specific paths must come from the environment.

## Public files

- Keep the README to download/run/build essentials; maintainer documents live
  directly under `docs/`.
- Keep workstation paths, references outside the repository, session instructions,
  historical review notes and commit annotations out of public files.
- Keep dependency integrity hashes and format keys intact. Include upstream
  notices in binary packages; the project MIT license does not replace them.
- CI validates branch commits and pull requests. Release publication is a separate
  explicit operation. Clean current files while preserving Git history.
