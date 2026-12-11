"""Validate and package hbrip native distributions with notices and checksums.

Supports split native distribution (03 §7):
  * ``core``: native Rust ``hbrip`` + ``hbr-unity-meta`` + MasterBin schema
  * ``worker``: directory-based (onedir) Python UnityPy Worker component with
    ``component.json`` SHA-256 manifest for offline ``hbrip components install``
  * ``split`` (default): builds both ``core`` and ``worker`` archives
  * ``legacy-onefile``: preserves the original PyInstaller onefile archive

Official release packages target ``windows-x64``; non-Windows hosts build
matching platform archives with a warning.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.metadata as metadata
import json
import marshal
import os
from pathlib import Path, PurePosixPath, PureWindowsPath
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


def detect_platform() -> tuple[str, str]:
    """Return ``(platform_tag, exe_suffix)``, e.g. ``('windows-x64', '.exe')``."""
    machine = platform.machine().lower()
    arch_map = {
        "amd64": "x64",
        "x86_64": "x64",
        "arm64": "arm64",
        "aarch64": "arm64",
    }
    arch = arch_map.get(machine, machine or "unknown")
    if sys.platform == "win32":
        return f"windows-{arch}", ".exe"
    if sys.platform == "darwin":
        return f"macos-{arch}", ""
    if sys.platform.startswith("linux"):
        return f"linux-{arch}", ""
    return f"{sys.platform}-{arch}", ""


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
    python_license_candidates = (
        Path(sys.base_prefix) / "LICENSE.txt",
        Path(sys.base_prefix) / "LICENSE",
        Path(sys.base_prefix) / "lib" / f"python{sys.version_info.major}.{sys.version_info.minor}" / "LICENSE.txt",
    )
    python_license = next((p for p in python_license_candidates if p.is_file()), None)
    if python_license is not None:
        shutil.copyfile(python_license, directory / "Python-LICENSE.txt")
        inventory.append({"name": "Python", "version": platform.python_version(),
                          "notices": ["Python-LICENSE.txt"]})
    elif sys.platform == "win32":
        raise SystemExit("Python distribution LICENSE.txt is required for packaging")
    else:
        print(
            "Warning: Python distribution LICENSE.txt not found under sys.base_prefix; omitting Python notice.",
            file=sys.stderr,
        )
    (directory / "dependencies.json").write_text(json.dumps(inventory, indent=2) + "\n", encoding="utf-8")


def run_validation():
    """Run Rust tests and release build before pytest so Rust CLI/RPC tests never skip."""
    run("cargo", "test", "--workspace", "--locked", "--manifest-path", "rust/Cargo.toml")
    run("cargo", "build", "--release", "--locked", "--manifest-path", "rust/Cargo.toml")
    run(sys.executable, "-m", "pytest", "-q", "-ra")


def smoke_legacy(executable: Path):
    for args in (("--help",), ("advanced", "--help"), ("scripts", "--help"),
                 ("advanced", "make-langpack", "--help")):
        run(str(executable), *args, stdout=subprocess.DEVNULL, timeout=90)
    # Exercise bundled UnityPy/native texture decoding and the shipped schema.
    run(str(executable), "--self-check", timeout=90)


def smoke_rust_core(executable: Path, *, cwd: Path | None = None):
    work_dir = cwd or ROOT
    for args in (("--help",), ("--version",), ("components", "status", "--json"), ("--self-check",)):
        subprocess.run([str(executable), *args], cwd=work_dir, stdout=subprocess.DEVNULL, timeout=15, check=True)
    proc = subprocess.run(
        [str(executable), "--json", "--self-check"],
        cwd=work_dir,
        text=True,
        capture_output=True,
        timeout=15,
        check=True,
    )
    doc = json.loads(proc.stdout)
    if not doc.get("ok") or not doc.get("masterbin_schema"):
        raise SystemExit(f"Rust core self-check failed: {doc}")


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
    lines = [line for line in proc.stdout.splitlines() if line.strip()]
    if not lines:
        raise SystemExit(f"Worker smoke check produced no output; stderr={proc.stderr}")
    resp = json.loads(lines[0])
    if not resp.get("ok") or resp.get("result", {}).get("protocol") != "1.0":
        raise SystemExit(f"Worker smoke check failed: {resp}")
    # Exercise bundled UnityPy/native texture decoding and the shipped schema without loading legacy CLI.
    subprocess.run(
        [str(worker_exe), "--self-check"],
        cwd=worker_exe.parent,
        timeout=90,
        check=True,
    )


def check_frozen_paths(
    executable: Path,
    *,
    entry_name: str = "entry",
    own_prefixes: tuple[str, ...] = ("hbrip",),
):
    from PyInstaller.archive.readers import CArchiveReader

    def inspect_code(code):
        filename = code.co_filename
        if PurePosixPath(filename).is_absolute() or PureWindowsPath(filename).is_absolute():
            raise SystemExit(f"Absolute source filename in frozen Python code ({Path(filename).name})")
        for value in code.co_consts:
            if isinstance(value, types.CodeType):
                inspect_code(value)

    archive = CArchiveReader(str(executable))
    modules = archive.open_embedded_archive("PYZ.pyz")
    test_modules = ("Crypto.SelfTest", "fsspec.conftest", "fsspec.tests", "pytest", "_pytest")
    if any(name == prefix or name.startswith(prefix + ".") for name in modules.toc for prefix in test_modules):
        raise SystemExit("Development/test-only modules found in frozen archive")
    own_modules = [
        name
        for name in modules.toc
        if any(name == prefix or name.startswith(prefix + ".") for prefix in own_prefixes)
    ]
    if not own_modules:
        raise SystemExit(f"Frozen archive contains no expected modules ({', '.join(own_prefixes)})")
    checked = 0
    for name in own_modules:
        code = modules.extract(name)
        if code is None:
            # PEP 420 namespace packages (PYZ_ITEM_NSPKG) have no bytecode blob.
            continue
        inspect_code(code)
        checked += 1
    if checked == 0:
        raise SystemExit(f"Frozen archive contains no bytecode modules ({', '.join(own_prefixes)})")
    inspect_code(marshal.loads(archive.extract(entry_name)))
    print(f"Frozen source paths checked ({checked} modules).")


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
    partial = archive.with_name(archive.name + ".part")
    try:
        with zipfile.ZipFile(partial, "w", zipfile.ZIP_DEFLATED) as package:
            for path in sorted(stage.rglob("*")):
                if path.is_file():
                    package.write(path, path.relative_to(stage).as_posix())
        os.replace(partial, archive)
    finally:
        partial.unlink(missing_ok=True)
    digest = sha256_file(archive)
    archive.with_name(archive.name + ".sha256").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
    display = archive.relative_to(ROOT) if archive.is_relative_to(ROOT) else archive
    print(f"Package: {display}")
    return archive


def build_rust_core_package(version: str, destination: Path, platform_tag: str, exe_suffix: str) -> Path:
    cargo_env = os.environ.copy()
    cargo_home = Path(cargo_env.get("CARGO_HOME") or (Path.home() / ".cargo")).resolve()
    remap_flags = [
        f"--remap-path-prefix={ROOT.resolve()}=hbrip",
        f"--remap-path-prefix={cargo_home}=cargo",
    ]
    existing_rustflags = cargo_env.get("RUSTFLAGS", "").strip()
    cargo_env["RUSTFLAGS"] = " ".join([existing_rustflags, *remap_flags]).strip()
    run(
        "cargo", "build", "--release", "--locked",
        "--manifest-path", "rust/Cargo.toml",
        "--bin", "hbrip", "--bin", "hbr-unity-meta",
        env=cargo_env,
    )
    hbrip_name = f"hbrip{exe_suffix}"
    meta_name = f"hbr-unity-meta{exe_suffix}"
    hbrip_exe = ROOT / "rust" / "target" / "release" / hbrip_name
    meta_exe = ROOT / "rust" / "target" / "release" / meta_name

    archive = destination / f"hbrip-{version}-{platform_tag}-core.zip"
    with tempfile.TemporaryDirectory(prefix="hbrip-core-pkg-") as temp:
        stage = Path(temp)
        for name in ("README.md", "LICENSE"):
            shutil.copyfile(ROOT / name, stage / name)
        shutil.copy2(hbrip_exe, stage / hbrip_name)
        shutil.copy2(meta_exe, stage / meta_name)
        shutil.copyfile(ROOT / "hbrip" / "masterbin_schema.json", stage / "masterbin_schema.json")
        smoke_rust_core(stage / hbrip_name, cwd=stage)
        subprocess.run(
            [str(stage / meta_name), "--help"],
            cwd=stage,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=15,
            check=True,
        )
        scan_stage(stage)
        return write_zip_with_sha256(stage, archive)


def build_worker_component_package(
    version: str,
    destination: Path,
    upx_args: list[str],
    build_env: dict,
    platform_tag: str,
    exe_suffix: str,
) -> Path:
    run(sys.executable, "-m", "PyInstaller", "--noconfirm", "--clean", *upx_args, "hbrip-worker.spec", env=build_env)
    worker_dir = ROOT / "dist" / "hbrip-unitypy-worker"
    worker_name = f"hbrip-unitypy-worker{exe_suffix}"
    worker_exe = worker_dir / worker_name
    smoke_worker_dir(worker_exe)
    check_frozen_paths(worker_exe, entry_name="worker_entry", own_prefixes=("hbrip", "backends"))

    archive = destination / f"hbrip-worker-unitypy-{version}-{platform_tag}.zip"
    with tempfile.TemporaryDirectory(prefix="hbrip-worker-pkg-") as temp:
        stage = Path(temp)
        shutil.copytree(worker_dir, stage, dirs_exist_ok=True)
        collect_notices(stage)
        scan_stage(stage)
        files_sha = {}
        for path in sorted(stage.rglob("*")):
            if path.is_file():
                rel = path.relative_to(stage).as_posix()
                files_sha[rel] = sha256_file(path)
        manifest = {
            "name": "unitypy",
            "version": version,
            "platform": platform_tag,
            "entrypoint": worker_name,
            "files": files_sha,
        }
        (stage / "component.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
        return write_zip_with_sha256(stage, archive)


def build_legacy_onefile_package(
    version: str,
    destination: Path,
    upx_args: list[str],
    build_env: dict,
    platform_tag: str,
    exe_suffix: str,
) -> Path:
    run(sys.executable, "-m", "PyInstaller", "--noconfirm", "--clean", *upx_args, "hbrip.spec", env=build_env)
    executable = ROOT / "dist" / f"hbrip{exe_suffix}"
    smoke_legacy(executable)
    check_frozen_paths(executable)
    archive = destination / f"hbrip-{version}-{platform_tag}.zip"
    with tempfile.TemporaryDirectory(prefix="hbrip-package-") as temp:
        stage = Path(temp)
        for name in ("README.md", "LICENSE"):
            shutil.copyfile(ROOT / name, stage / name)
        shutil.copy2(executable, stage / executable.name)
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
    compression.add_argument("--upx-dir", type=Path, help="Directory containing upx executable")
    compression.add_argument("--no-upx", action="store_true", help="Disable optional native-library compression")
    args = parser.parse_args()
    platform_tag, exe_suffix = detect_platform()
    if platform_tag != "windows-x64":
        print(
            f"Warning: official release packages target windows-x64; building for {platform_tag}.",
            file=sys.stderr,
        )
    version = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    rust_version = tomllib.loads((ROOT / "rust" / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    import hbrip as _hbrip_mod
    if not re.fullmatch(r"\d+\.\d+\.\d+(?:[A-Za-z0-9.-]*)", version):
        parser.error("Unsafe package version")
    if rust_version != version:
        parser.error(f"rust/Cargo.toml workspace version ({rust_version}) does not match pyproject.toml ({version})")
    if _hbrip_mod.__version__ != version:
        parser.error(f"hbrip.__version__ ({_hbrip_mod.__version__}) does not match pyproject.toml ({version})")
    if args.version is not None and args.version != version:
        parser.error("Release version does not match pyproject.toml")
    upx_args = []
    if args.upx_dir is not None:
        upx_bin = f"upx{exe_suffix}"
        if not (args.upx_dir / upx_bin).is_file():
            parser.error(f"--upx-dir must contain {upx_bin}")
        upx_args = ["--upx-dir", str(args.upx_dir.resolve())]
    build_env = os.environ.copy()
    build_env["HBRIP_NO_UPX"] = "1" if args.no_upx else "0"
    check()
    if not args.skip_tests:
        run_validation()

    destination = ROOT / "dist" / "releases"
    destination.mkdir(parents=True, exist_ok=True)
    if args.mode in ("split", "core"):
        build_rust_core_package(version, destination, platform_tag, exe_suffix)
    if args.mode in ("split", "worker"):
        build_worker_component_package(version, destination, upx_args, build_env, platform_tag, exe_suffix)
    if args.mode == "legacy-onefile":
        build_legacy_onefile_package(version, destination, upx_args, build_env, platform_tag, exe_suffix)


if __name__ == "__main__":
    main()
