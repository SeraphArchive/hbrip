"""Frozen entrypoint for the directory-based UnityPy Worker component (03 §3, §7).

Runs the persistent stdin/stdout NDJSON UnityPy Worker (or `--self-check` for
packaging verification). All CLI subcommands run natively in Rust `hbrip`.
"""
from __future__ import annotations

import multiprocessing
import sys

_FORBIDDEN_WORKER_MODULES = (
    "hbrip.cli",
    "hbrip.simple",
    "hbrip.presets",
    "hbrip.mediacat",
    "hbrip.ledger",
    "hbrip.report",
    "hbrip.schema",
    "hbrip.catalog_locations",
    "hbrip.catalog_dependencies",
    "hbrip.criware",
    "hbrip.langpack",
    "hbrip.index_db",
    "hbrip.index_engine",
    "hbrip.catalog",
    "hbrip.sources",
    "hbrip.local_assets",
    "hbrip.rust_meta",
    "hbrip.scheduler",
    "hbrip.index",
    "hbrip.loader",
    "hbrip.discovery",
    "hbrip.media",
    "hbrip.media_index",
    "hbrip.version_diff",
    "hbrip.usm",
    "zhconv",
    "rich",
    "psutil",
)


def run_worker_self_check() -> int:
    """Verify bundled UnityPy/native decoders and MasterBin schema without loading removed legacy modules."""
    from hbrip_worker import (  # noqa: F401
        config,
        exporters,
        extract,
        lua,
        luadeobf,
        masterbin,
        naming,
        utf,
        worker as _worker,
    )
    from UnityPy.export import Texture2DConverter  # noqa: F401
    from PIL import Image
    import astc_encoder  # noqa: F401
    import brotli  # noqa: F401
    import etcpak  # noqa: F401
    import lz4  # noqa: F401
    import texture2ddecoder

    assert masterbin._schema()["classes"]
    pixels = texture2ddecoder.decode_bc1(bytes(8), 4, 4)
    assert Image.frombytes("RGBA", (4, 4), pixels).size == (4, 4)
    leaked = sorted(m for m in _FORBIDDEN_WORKER_MODULES if m in sys.modules)
    if leaked:
        raise RuntimeError(f"Worker self-check unexpectedly imported forbidden modules: {leaked}")
    print("Worker dependencies and MasterBin schema loaded.")
    return 0


def main() -> int:
    multiprocessing.freeze_support()
    if len(sys.argv) > 1 and sys.argv[1] == "--self-check":
        return run_worker_self_check()
    from hbrip_worker.worker import main as worker_main
    return worker_main()


if __name__ == "__main__":
    raise SystemExit(main())
