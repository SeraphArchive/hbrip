"""Check public source files and local documentation links before packaging."""
from __future__ import annotations

import io
from pathlib import Path
import re
import subprocess
import tokenize

ROOT = Path(__file__).resolve().parent
TEXT = {".py", ".md", ".toml", ".lock", ".json", ".yml", ".yaml", ".spec", ".rs", ".manifest"}
DRIVE = re.compile(r"\b[A-Za-z]:[\\/]")
HOST = re.compile(r"(?<![\w\x3a\x2f])\x2f(?:home|Users|mnt|workspace|tmp|opt|var|etc|usr)(?:\x2f|\b)")
UNC = re.compile(r"(?<!\\)\\{2,4}[A-Za-z0-9_.-]+\\{1,2}[A-Za-z0-9_.-]+")
HISTORY = re.compile(r"\b(?:commit|revision|review|audit)\b[^\n]{0,50}\b[0-9a-f]{7,40}\b|\b[0-9a-f]{40}\b", re.I)
LINK = re.compile(r"(?<!!)\[[^\]\n]+\]\(([^)\n]+)\)")


def public_files():
    if (ROOT / ".git").exists():
        raw = subprocess.check_output(
            ["git", "-c", f"safe.directory={ROOT.as_posix()}", "ls-files", "-z",
             "--cached", "--others", "--exclude-standard"], cwd=ROOT)
        return sorted({ROOT / name.decode("utf-8") for name in raw.split(b"\0") if name})
    files = [ROOT / name for name in ("README.md", "LICENSE", "AGENTS.md", "Cargo.toml",
             "Cargo.lock", "build.py", "check_source.py", ".gitignore")]
    for name in ("crates", "schemas", "worker", "docs", "tests", ".github"):
        base = ROOT / name
        if not base.exists():
            continue
        files.extend(p for p in base.rglob("*") if p.is_file()
                     and "__pycache__" not in p.parts
                     and ".venv" not in p.parts
                     and p.suffix not in {".pyc", ".pyo", ".pyd"}
                     and not (name == "worker" and ("build" in p.relative_to(base).parts or "dist" in p.relative_to(base).parts))
                     and ("fixtures" not in p.parts or p.name == "README.md"))
    files.extend(ROOT / "tools" / name for name in (
        "gen_masterbin_schema.py", "gen_schema_from_dumpcs.py", "probe_catalog.py"))
    return sorted(set(files))


def check():
    errors = []
    files = [p for p in public_files() if p.is_file()]
    for path in files:
        rel = path.relative_to(ROOT).as_posix()
        if path.is_symlink() or not path.resolve().is_relative_to(ROOT):
            errors.append(f"{rel}: external or symbolic file reference")
            continue
        if path.suffix not in TEXT and path.name not in {"LICENSE", ".gitignore"}:
            errors.append(f"{rel}: unexpected public file type")
            continue
        text = path.read_text(encoding="utf-8-sig")
        for number, line in enumerate(text.splitlines(), 1):
            if path.name != ".gitignore" and (DRIVE.search(line) or HOST.search(line) or UNC.search(line)):
                errors.append(f"{rel}:{number}: absolute filesystem path")
            if re.search(r"(?:\.\./)+(?:_il2cpp|dummycs|sa_samples|analysis|clientpatch|lilypad)\b", line):
                errors.append(f"{rel}:{number}: reference outside the repository")
            if path.suffix == ".md" and re.search(r"docs/superpowers|REQUIRED SUB-SKILL|For agentic workers", line):
                errors.append(f"{rel}:{number}: obsolete session instruction")
            if "-----BEGIN " in line and "PRIVATE" + " KEY-----" in line:
                errors.append(f"{rel}:{number}: private key")
        if path.suffix in {".py", ".spec"}:
            for token in tokenize.generate_tokens(io.StringIO(text).readline):
                if token.type == tokenize.COMMENT and HISTORY.search(token.string):
                    errors.append(f"{rel}:{token.start[0]}: historical commit annotation")
        if path.suffix == ".md":
            if HISTORY.search(text):
                errors.append(f"{rel}: historical commit/review annotation")
            for match in LINK.finditer(text):
                target = match.group(1).strip().strip("<>").split("#", 1)[0]
                if not target or re.match(r"[a-z][a-z0-9+.-]*:", target, re.I):
                    continue
                destination = (path.parent / target).resolve()
                if not destination.is_relative_to(ROOT) or not destination.exists():
                    errors.append(f"{rel}: missing or external link: {target}")
    if errors:
        raise SystemExit("\n".join(errors))
    print(f"Public source check passed ({len(files)} files).")


if __name__ == "__main__":
    check()
