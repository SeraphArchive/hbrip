"""Frozen entrypoint for the directory-based UnityPy Worker component (03 §3, §7).

Avoids PyInstaller onefile unpack latency while keeping `hbrip.cli` available
for delegated legacy batch commands (`--legacy-cli`).
"""
from __future__ import annotations

import multiprocessing
import sys


def main() -> int:
    multiprocessing.freeze_support()
    if len(sys.argv) > 1 and sys.argv[1] == "--legacy-cli":
        from hbrip.cli import main as cli_main
        return cli_main(sys.argv[2:])
    from backends.unitypy.worker import main as worker_main
    return worker_main()


if __name__ == "__main__":
    raise SystemExit(main())
