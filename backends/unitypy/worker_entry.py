"""Frozen entrypoint for the directory-based UnityPy Worker component (03 §3, §7).

Avoids PyInstaller onefile unpack latency while keeping `hbrip.cli` available
for delegated legacy batch commands (`--legacy-cli`).
"""
from __future__ import annotations

import multiprocessing
import sys

_FORBIDDEN_WORKER_MODULES = (
    "hbrip.cli",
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
)


def run_worker_self_check() -> int:
    """Verify bundled UnityPy/native decoders and MasterBin schema without loading legacy CLI modules."""
    from backends.unitypy import worker as _worker  # noqa: F401
    from hbrip import config, exporters, extract, lua, luadeobf, masterbin, naming, utf  # noqa: F401
    from UnityPy.export import Texture2DConverter  # noqa: F401
    from PIL import Image
    import texture2ddecoder

    assert masterbin._schema()["classes"]
    pixels = texture2ddecoder.decode_bc1(bytes(8), 4, 4)
    assert Image.frombytes("RGBA", (4, 4), pixels).size == (4, 4)
    leaked = sorted(m for m in _FORBIDDEN_WORKER_MODULES if m in sys.modules)
    if leaked:
        raise RuntimeError(f"Worker self-check unexpectedly imported legacy modules: {leaked}")
    print("Worker dependencies and MasterBin schema loaded.")
    return 0


def main() -> int:
    multiprocessing.freeze_support()
    if len(sys.argv) > 1 and sys.argv[1] == "--self-check":
        return run_worker_self_check()
    if len(sys.argv) > 1 and sys.argv[1] == "--legacy-cli":
        from hbrip.cli import main as cli_main
        return cli_main(sys.argv[2:])
    from backends.unitypy.worker import main as worker_main
    return worker_main()


if __name__ == "__main__":
    raise SystemExit(main())
