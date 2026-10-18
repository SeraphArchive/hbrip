"""Validate and package the Windows x64 executable with notices and a checksum."""
from __future__ import annotations

import argparse
import hashlib
import importlib.metadata as metadata
import json
import marshal
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import types
import zipfile

from check_source import ROOT, check


def run(*args, **kwargs):
    subprocess.run(args, cwd=ROOT, check=True, **kwargs)


def collect_notices(stage):
    """Include installed distribution notices, including vendored notices."""
    directory = stage / "licenses"
    directory.mkdir()
    inventory = []
    for dist in sorted(metadata.distributions(), key=lambda d: d.metadata["Name"].lower()):
        name = dist.metadata["Name"]
        if name.lower() == "hbrip":
            continue
        notices = [p for p in (dist.files or []) if p.name.upper().startswith(
                   ("LICENSE", "COPYING", "NOTICE", "AUTHORS", "PATENTS"))]
        if not any(p.name.upper().startswith(("LICENSE", "COPYING")) for p in notices):
            raise SystemExit(f"Missing dependency license: {name}")
        safe_name = re.sub(r"[^A-Za-z0-9_.-]", "_", name)
        dest = directory / safe_name
        dest.mkdir()
        names = []
        for item in notices:
            # RECORD paths may contain parents; use only their relative components.
            parts = [p for p in item.parts if p not in {"..", "."}]
            target = dest.joinpath(*parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(dist.locate_file(item), target)
            names.append(target.relative_to(directory).as_posix())
        inventory.append({"name": name, "version": dist.version, "notices": names})
    python_license = Path(sys.base_prefix) / "LICENSE.txt"
    if not python_license.is_file():
        raise SystemExit("Python distribution LICENSE.txt is required for packaging")
    shutil.copyfile(python_license, directory / "Python-LICENSE.txt")
    inventory.append({"name": "Python", "version": platform.python_version(),
                      "notices": ["Python-LICENSE.txt"]})
    (directory / "dependencies.json").write_text(json.dumps(inventory, indent=2) + "\n", encoding="utf-8")


def smoke(executable):
    for args in (("--help",), ("advanced", "--help"), ("scripts", "--help"),
                 ("advanced", "make-langpack", "--help")):
        run(str(executable), *args, stdout=subprocess.DEVNULL, timeout=90)
    # Exercise bundled UnityPy/native texture decoding and the shipped schema.
    run(str(executable), "--self-check", timeout=90)


def check_frozen_paths(executable):
    from PyInstaller.archive.readers import CArchiveReader
    from pathlib import PureWindowsPath

    def inspect_code(code):
        filename = code.co_filename
        if Path(filename).is_absolute() or PureWindowsPath(filename).is_absolute():
            raise SystemExit("Absolute source filename in frozen Python code")
        for value in code.co_consts:
            if isinstance(value, types.CodeType):
                inspect_code(value)

    archive = CArchiveReader(str(executable))
    modules = archive.open_embedded_archive("PYZ.pyz")
    test_modules = ("Crypto.SelfTest", "fsspec.conftest", "fsspec.tests", "pytest", "_pytest")
    if any(name == prefix or name.startswith(prefix + ".") for name in modules.toc for prefix in test_modules):
        raise SystemExit("Development/test-only modules found in frozen archive")
    own_modules = [name for name in modules.toc if name == "hbrip" or name.startswith("hbrip.")]
    if not own_modules:
        raise SystemExit("Frozen archive contains no hbrip modules")
    for name in own_modules:
        inspect_code(modules.extract(name))
    inspect_code(marshal.loads(archive.extract("entry")))
    print(f"Frozen source paths checked ({len(own_modules)} modules).")


def scan_stage(stage):
    for path in stage.rglob("*"):
        if not path.is_file():
            continue
        data = path.read_bytes()
        for marker in {str(ROOT), ROOT.as_posix(), str(Path(sys.prefix)), str(Path(sys.base_prefix))}:
            for encoding in ("utf-8", "utf-16le"):
                if marker.encode(encoding) in data:
                    raise SystemExit(f"Build-machine path in package: {path.name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--skip-tests", action="store_true", help="Local packaging iteration only")
    parser.add_argument("--version", help="Require this release version to match pyproject.toml")
    compression = parser.add_mutually_exclusive_group()
    compression.add_argument("--upx-dir", type=Path, help="Directory containing upx.exe")
    compression.add_argument("--no-upx", action="store_true", help="Disable optional native-library compression")
    args = parser.parse_args()
    if sys.platform != "win32" or platform.machine().lower() not in {"amd64", "x86_64"}:
        parser.error("Executable packages must be built on Windows x64")
    version = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    if not re.fullmatch(r"\d+\.\d+\.\d+(?:[A-Za-z0-9.-]*)", version):
        parser.error("Unsafe package version")
    if args.version is not None and args.version != version:
        parser.error("Release version does not match pyproject.toml")
    upx_args = []
    if args.upx_dir is not None:
        if not (args.upx_dir / "upx.exe").is_file():
            parser.error("--upx-dir must contain upx.exe")
        upx_args = ["--upx-dir", str(args.upx_dir.resolve())]
    build_env = os.environ.copy()
    build_env["HBRIP_NO_UPX"] = "1" if args.no_upx else "0"
    check()
    if not args.skip_tests:
        run(sys.executable, "-m", "pytest", "-q", "-ra")
    run(sys.executable, "-m", "PyInstaller", "--noconfirm", "--clean", *upx_args, "hbrip.spec", env=build_env)
    executable = ROOT / "dist" / "hbrip.exe"
    smoke(executable)
    check_frozen_paths(executable)
    destination = ROOT / "dist" / "releases"
    destination.mkdir(parents=True, exist_ok=True)
    archive = destination / f"hbrip-{version}-windows-x64.zip"
    with tempfile.TemporaryDirectory(prefix="hbrip-package-") as temp:
        stage = Path(temp)
        for name in ("README.md", "LICENSE"):
            shutil.copyfile(ROOT / name, stage / name)
        shutil.copyfile(executable, stage / executable.name)
        collect_notices(stage)
        scan_stage(stage)
        partial = archive.with_suffix(".zip.part")
        try:
            with zipfile.ZipFile(partial, "w", zipfile.ZIP_DEFLATED) as package:
                for path in sorted(stage.rglob("*")):
                    if path.is_file():
                        package.write(path, path.relative_to(stage).as_posix())
            os.replace(partial, archive)
        finally:
            partial.unlink(missing_ok=True)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    archive.with_suffix(".zip.sha256").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
    print(f"Package: {archive.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
