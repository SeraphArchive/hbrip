"""Read-only probe of a Heaven Burns Red Addressables catalog.bin via native `hbrip`.

Run manually: python tools/probe_catalog.py <game-folder>
"""
from __future__ import annotations

import argparse
import json
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time


def _find_hbrip() -> str:
    root = pathlib.Path(__file__).resolve().parents[1]
    suffix = ".exe" if sys.platform == "win32" else ""
    for cand in (
        root / "rust" / "target" / "release" / f"hbrip{suffix}",
        root / "rust" / "target" / "debug" / f"hbrip{suffix}",
    ):
        if cand.is_file():
            return str(cand)
    found = shutil.which("hbrip")
    if found:
        return found
    raise SystemExit("hbrip binary not found; run `cargo build --release --manifest-path rust/Cargo.toml`")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("game", type=pathlib.Path)
    args = parser.parse_args()
    hbrip = _find_hbrip()

    with tempfile.TemporaryDirectory(prefix="hbrip-probe-") as tmp:
        t0 = time.time()
        subprocess.run(
            [hbrip, "catalog", "--game", str(args.game), "--out", tmp, "--bundle-sources"],
            check=True,
        )
        t1 = time.time()
        cdir = pathlib.Path(tmp) / "catalog"
        cat_doc = json.loads((cdir / "catalog.json").read_text(encoding="utf-8"))
        src_doc = json.loads((cdir / "bundle_sources.json").read_text(encoding="utf-8"))
        print(
            f"parsed in {t1 - t0:.2f}s  locator={cat_doc.get('locator_id')!r}  "
            f"build={cat_doc.get('build_result_hash')!r}"
        )
        print(
            f"addresses={cat_doc.get('address_count')}  bundles={cat_doc.get('bundle_count')}  "
            f"availability={src_doc.get('countsByAvailability')}"
        )


if __name__ == "__main__":
    main()
