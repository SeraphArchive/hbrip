"""Validate and package hbrip Windows x64 distributions with notices and checksums.

Supports split native distribution (03 §7):
  * ``core``: native Rust ``hbrip.exe`` + ``hbr-unity-meta.exe`` + MasterBin schema
  * ``worker``: directory-based (onedir) Python UnityPy Worker component with
    ``component.json`` SHA-256 manifest for offline ``hbrip components install``
  * ``split`` (default): builds both ``core`` and ``worker`` archives
  * ``legacy-onefile``: preserves the original PyInstaller onefile archive
"""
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


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def collect_notices(stage: Path):
    """Include installed distribution notices, including vendored notices."""
    directory = stage / "licenses"
    directory.mkdir(exist_ok=True)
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
        dest.mkdir(exist_ok=True)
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


def smoke_legacy(executable: Path):
    for args in (("--help",), ("advanced", "--help"), ("scripts", "--help"),
                 ("advanced", "make-langpack", "--help")):
        run(str(executable), *args, stdout=subprocess.DEVNULL, timeout=90)
    # Exercise bundled UnityPy/native texture decoding and the shipped schema.
    run(str(executable), "--self-check", timeout=90)


def smoke_rust_core(executable: Path):
    for args in (("--help",), ("--version",), ("components", "status", "--json")):
        run(str(executable), *args, stdout=subprocess.DEVNULL, timeout=15)


def smoke_worker_dir(worker_exe: Path):
    hello_req = json.dumps({"protocol": "1.0", "id": "smoke-1", "method": "hello", "params": {}}) + "\n"
    proc = subprocess.run(
        [str(worker_exe)],
        input=hello_req,
        text=True,
        capture_output=True,
        timeout=60,
        check=True,
    )
    line = proc.stdout.strip().splitlines()[0]
    resp = json.loads(line)
    if not resp.get("ok") or resp.get("result", {}).get("protocol") != "1.0":
        raise SystemExit(f"Worker smoke check failed: {resp}")


def check_frozen_paths(executable: Path):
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


def scan_stage(stage: Path):
    for path in stage.rglob("*"):
        if not path.is_file():
            continue
        data = path.read_bytes()
        for marker in {str(ROOT), ROOT.as_posix(), str(Path(sys.prefix)), str(Path(sys.base_prefix))}:
            for encoding in ("utf-8", "utf-16le"):
                if marker.encode(encoding) in data:
                    raise SystemExit(f"Build-machine path in package: {path.name}")


def write_zip_with_sha256(stage: Path, archive: Path) -> Path:
    archive.parent.mkdir(parents=True, exist_ok=True)
    partial = archive.with_suffix(".zip.part")
    try:
        with zipfile.ZipFile(partial, "w", zipfile.ZIP_DEFLATED) as package:
            for path in sorted(stage.rglob("*")):
                if path.is_file():
                    package.write(path, path.relative_to(stage).as_posix())
        os.replace(partial, archive)
    finally:
        partial.unlink(missing_ok=True)
    digest = sha256_file(archive)
    archive.with_suffix(".zip.sha256").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
    print(f"Package: {archive.relative_to(ROOT)}")
    return archive


def build_rust_core_package(version: str, destination: Path) -> Path:
    run("cargo", "build", "--release", "--manifest-path", "rust/Cargo.toml", "--bin", "hbrip", "--bin", "hbr-unity-meta")
    hbrip_exe = ROOT / "rust" / "target" / "release" / "hbrip.exe"
    meta_exe = ROOT / "rust" / "target" / "release" / "hbr-unity-meta.exe"
    smoke_rust_core(hbrip_exe)

    archive = destination / f"hbrip-{version}-windows-x64-core.zip"
    with tempfile.TemporaryDirectory(prefix="hbrip-core-pkg-") as temp:
        stage = Path(temp)
        for name in ("README.md", "LICENSE"):
            shutil.copyfile(ROOT / name, stage / name)
        shutil.copyfile(hbrip_exe, stage / "hbrip.exe")
        shutil.copyfile(meta_exe, stage / "hbr-unity-meta.exe")
        shutil.copyfile(ROOT / "hbrip" / "masterbin_schema.json", stage / "masterbin_schema.json")
        return write_zip_with_sha256(stage, archive)


def build_worker_component_package(version: str, destination: Path, upx_args: list[str], build_env: dict) -> Path:
    run(sys.executable, "-m", "PyInstaller", "--noconfirm", "--clean", *upx_args, "hbrip-worker.spec", env=build_env)
    worker_dir = ROOT / "dist" / "hbrip-unitypy-worker"
    worker_exe = worker_dir / "hbrip-unitypy-worker.exe"
    smoke_worker_dir(worker_exe)

    archive = destination / f"hbrip-worker-unitypy-{version}-windows-x64.zip"
    with tempfile.TemporaryDirectory(prefix="hbrip-worker-pkg-") as temp:
        stage = Path(temp)
        shutil.copytree(worker_dir, stage, dirs_exist_ok=True)
        collect_notices(stage)
        files_sha = {}
        for path in sorted(stage.rglob("*")):
            if path.is_file():
                rel = path.relative_to(stage).as_posix()
                files_sha[rel] = sha256_file(path)
        manifest = {
            "name": "unitypy",
            "version": version,
            "platform": "windows-x64",
            "entrypoint": "hbrip-unitypy-worker.exe",
            "files": files_sha,
        }
        (stage / "component.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
        return write_zip_with_sha256(stage, archive)


def build_legacy_onefile_package(version: str, destination: Path, upx_args: list[str], build_env: dict) -> Path:
    run(sys.executable, "-m", "PyInstaller", "--noconfirm", "--clean", *upx_args, "hbrip.spec", env=build_env)
    executable = ROOT / "dist" / "hbrip.exe"
    smoke_legacy(executable)
    check_frozen_paths(executable)
    archive = destination / f"hbrip-{version}-windows-x64.zip"
    with tempfile.TemporaryDirectory(prefix="hbrip-package-") as temp:
        stage = Path(temp)
        for name in ("README.md", "LICENSE"):
            shutil.copyfile(ROOT / name, stage / name)
        shutil.copyfile(executable, stage / executable.name)
        collect_notices(stage)
        scan_stage(stage)
        return write_zip_with_sha256(stage, archive)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--mode",
        choices=["split", "core", "worker", "legacy-onefile"],
        default="split",
        help="Packaging layout: split Rust core + onedir worker (default), core, worker, or legacy-onefile",
    )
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
        run("cargo", "test", "--manifest-path", "rust/Cargo.toml")

    destination = ROOT / "dist" / "releases"
    destination.mkdir(parents=True, exist_ok=True)
    if args.mode in ("split", "core"):
        build_rust_core_package(version, destination)
    if args.mode in ("split", "worker"):
        build_worker_component_package(version, destination, upx_args, build_env)
    if args.mode == "legacy-onefile":
        build_legacy_onefile_package(version, destination, upx_args, build_env)


if __name__ == "__main__":
    main()
