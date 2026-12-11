"""Generate a MasterBin schema from an Il2CppDumper dump.cs file.

This is the source-checkout entry point. The algorithm lives in the checkout's
own ``hbrip/schema.py`` so the frozen ``hbrip advanced masterbin-schema`` command
and this script cannot disagree. Unreadable or unsupported attributes fail
instead of assigning an assumed layout.

Usage: python tools/gen_schema_from_dumpcs.py <dump.cs> [out.json]
"""
from __future__ import annotations

import argparse
import importlib.util
import pathlib
import sys

_ROOT = pathlib.Path(__file__).resolve().parent.parent
_SCHEMA_PATH = _ROOT / "hbrip" / "schema.py"
_MODULE_NAME = "_hbrip_checkout_schema"


def _load_schema():
    """The checkout's generator module, or a clear failure.

    The caller's content pin measures this script and ``hbrip/schema.py``
    together, so the checkout copy *is* the algorithm. There is deliberately no
    fallback to an installed ``hbrip``: choosing a different copy would generate
    a schema from something the pin never measured. The module is loaded by path
    under a private name so importing this script neither imports nor evicts
    ``hbrip`` from another importer's ``sys.modules``.
    """
    if not _SCHEMA_PATH.is_file():
        raise SystemExit(
            f"{pathlib.Path(__file__).name}: {_SCHEMA_PATH} is missing; "
            "this script only runs from a complete hbrip checkout")
    spec = importlib.util.spec_from_file_location(_MODULE_NAME, _SCHEMA_PATH)
    if spec is None or spec.loader is None:
        raise SystemExit(
            f"{pathlib.Path(__file__).name}: cannot load {_SCHEMA_PATH} as a module")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_schema = _load_schema()


def build(path) -> dict:
    """The schema document for ``path``; identical to ``hbrip.schema.build``."""
    return _schema.build(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=pathlib.Path)
    parser.add_argument("output", nargs="?", type=pathlib.Path,
                        default=pathlib.Path("masterbin_schema.json"))
    args = parser.parse_args()
    schema = build(args.source)
    _schema.write(schema, args.output)
    print(f"wrote {args.output}: {len(schema['classes'])} classes, {len(schema['enums'])} enums")


if __name__ == "__main__":
    main()
