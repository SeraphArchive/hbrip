import ast
import pathlib


def test_worker_spec_excludes_fmod_and_legacy_deps_and_pins_allowlist():
    root = pathlib.Path(__file__).resolve().parent.parent
    worker_dir = root / "worker"
    spec = worker_dir / "hbrip-worker.spec"
    text = spec.read_text(encoding="utf-8")
    # FMOD is excluded from the build (neutralized at runtime by config._stub_if_missing).
    assert "fmod_toolkit" in text and "pyfmodex" in text
    # Legacy Python CLI dependencies are excluded from the worker distribution.
    assert "'zhconv'" in text and "'rich'" in text and "'psutil'" in text
    assert "excludes=[" in text
    # Explicit Worker module allowlist instead of sweeping `collect_submodules(...)`.
    assert "WORKER_MODULES" in text
    assert "collect_submodules(" not in text

    # Assert exact parity between WORKER_MODULES and every Python module under worker/hbrip_worker
    tree = ast.parse(text)
    spec_modules = None
    for node in tree.body:
        if isinstance(node, ast.Assign):
            for tgt in node.targets:
                if isinstance(tgt, ast.Name) and tgt.id == "WORKER_MODULES":
                    spec_modules = set(ast.literal_eval(node.value))
    assert spec_modules is not None

    disk_modules = set()
    for py in (worker_dir / "hbrip_worker").rglob("*.py"):
        rel = py.relative_to(worker_dir).with_suffix("")
        parts = list(rel.parts)
        if parts[-1] == "__init__":
            parts = parts[:-1]
        disk_modules.add(".".join(parts))
    assert spec_modules == disk_modules
