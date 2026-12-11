import ast
import pathlib


def test_worker_spec_excludes_fmod_and_legacy_deps_and_pins_allowlist():
    root = pathlib.Path(__file__).resolve().parent.parent
    spec = root / "hbrip-worker.spec"
    text = spec.read_text(encoding="utf-8")
    # FMOD is excluded from the build (neutralized at runtime by config._stub_if_missing).
    assert "fmod_toolkit" in text and "pyfmodex" in text
    # Legacy Python CLI dependencies are excluded from the worker distribution.
    assert "'zhconv'" in text and "'rich'" in text and "'psutil'" in text
    assert "excludes=[" in text
    # Explicit Worker module allowlist instead of sweeping `collect_submodules('hbrip')`.
    assert "WORKER_HBRIP_MODULES" in text
    assert "collect_submodules('hbrip')" not in text

    # Assert exact parity between WORKER_HBRIP_MODULES and every tracked Python module on disk
    tree = ast.parse(text)
    spec_modules = None
    for node in tree.body:
        if isinstance(node, ast.Assign):
            for tgt in node.targets:
                if isinstance(tgt, ast.Name) and tgt.id == "WORKER_HBRIP_MODULES":
                    spec_modules = set(ast.literal_eval(node.value))
    assert spec_modules is not None

    disk_modules = {"backends"}
    for pkg in ("hbrip", "backends"):
        for py in (root / pkg).rglob("*.py"):
            rel = py.relative_to(root).with_suffix("")
            parts = list(rel.parts)
            if parts[-1] == "__init__":
                parts = parts[:-1]
            disk_modules.add(".".join(parts))
    assert spec_modules == disk_modules
