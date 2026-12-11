"""The MasterBin schema generator is one algorithm with two entry points.

Every case builds its dump text inline, so the suite needs no game install. The
point of most cases is that the packaged CLI command and the direct
``tools/gen_schema_from_dumpcs.py`` script emit byte-identical documents for the
same dump: the script is the compatibility path, ``hbrip advanced
masterbin-schema`` is the path a frozen executable can reach, and neither may
drift from the other.
"""
from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

from hbrip import schema
from hbrip.cli import main

_ROOT = Path(__file__).resolve().parent.parent
_SCRIPT = _ROOT / "tools" / "gen_schema_from_dumpcs.py"

# Two classes with different generation types, a named field, an unnamed field
# (derived from the C# name), an array and an enum. Layout, not volume, is what
# the parser decides, so a tiny dump exercises every branch.
_LAYOUT = '''// Namespace: Other
public enum Foreign { A }
// Namespace: FlatbufferNative
public enum SampleKind { A, B }
// Namespace: FlatbufferNative
[MemoryPackable(1, 0)]
public class Sample
{
    [JsonProperty("displayName")]
    public readonly string Name;
    [JsonProperty("kind")] public readonly SampleKind Kind;
    public readonly int Plain;
}
// Namespace: FlatbufferNative
[MemoryPackable(GenerateType.Object)]
public class SampleList
{
    [JsonProperty("items")]
    public readonly Sample[] Items;
}
// Namespace: FlatbufferNative
public class Dummy { }
'''

_EXPECTED = {
    "classes": {
        "Sample": {"gen": "VersionTolerant",
                   "fields": [["displayName", "string"], ["kind", "SampleKind"],
                              ["plain", "int"]]},
        "SampleList": {"gen": "Object", "fields": [["items", "Sample[]"]]},
    },
    "enums": ["SampleKind"],
}


def _dump(directory, text, *, encoding="utf-8", name="dump.cs"):
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / name
    path.write_text(text, encoding=encoding)
    return path


def _cli(directory, dump_text, *, encoding="utf-8"):
    dump = _dump(directory, dump_text, encoding=encoding)
    out = directory / "cli-schema.json"
    assert main(["advanced", "masterbin-schema", "--dump", str(dump),
                 "--out", str(out)]) == 0
    return out


def _script(directory, dump_text, *, encoding="utf-8"):
    dump = _dump(directory, dump_text, encoding=encoding)
    out = directory / "script-schema.json"
    result = subprocess.run([sys.executable, str(_SCRIPT), str(dump), str(out)],
                            capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    return out


def test_numeric_and_named_generation_types_keep_wire_layout(tmp_path):
    """`1` is VersionTolerant and `GenerateType.Object` is Object; fields keep
    dump order and an unnamed field is lower-camel from its C# name."""
    out = _cli(tmp_path, _LAYOUT)
    assert json.loads(out.read_text(encoding="utf-8")) == _EXPECTED


def test_script_and_cli_write_identical_bytes(tmp_path):
    """The compatibility script and the packaged command are one algorithm: for
    the same dump their output files are byte-equal, trailing newline included."""
    cli_out = _cli(tmp_path / "cli", _LAYOUT)
    script_out = _script(tmp_path / "script", _LAYOUT)
    assert script_out.read_bytes() == cli_out.read_bytes()


@pytest.mark.parametrize("argument", ["2", "GenerateType.CircularReference", "/* unreadable */"])
def test_unsupported_or_unreadable_layout_is_refused(tmp_path, argument):
    text = (f"// Namespace: FlatbufferNative\n[MemoryPackable({argument})]\n"
            "public class Sample { }")
    with pytest.raises(ValueError, match="layout"):
        schema.build(_dump(tmp_path, text))


def test_same_name_collision_is_refused(tmp_path):
    """Two MemoryPackable classes called `Sample` would silently replace one
    another in a dict; the generator refuses instead."""
    text = ("// Namespace: FlatbufferNative\n[MemoryPackable(0)]\npublic class Sample { }\n"
            "// Namespace: FlatbufferNative\n[MemoryPackable(0)]\npublic class Sample { }\n")
    with pytest.raises(ValueError, match="Duplicate MemoryPackable class: Sample"):
        schema.build(_dump(tmp_path, text))


def test_dump_without_classes_is_refused(tmp_path):
    text = "// Namespace: Other\npublic class Dummy { }\n"
    with pytest.raises(ValueError, match="No FlatbufferNative MemoryPackable classes"):
        schema.build(_dump(tmp_path, text))


def test_utf8_bom_is_accepted(tmp_path):
    """A BOM-prefixed dump and the same text without one are the same document,
    so the `utf-8-sig` read is load-bearing rather than incidental.

    The first namespace has to be `FlatbufferNative`: a BOM before an `Other`
    block is dropped with that block anyway, so such a sample would stay green
    even if the encoding silently changed to plain `utf-8`."""
    first = ("// Namespace: FlatbufferNative\n[MemoryPackable(0)]\n"
             "public class First { public readonly int A; }\n")
    text = first + _LAYOUT
    plain = schema.build(_dump(tmp_path / "plain", text))
    bom = schema.build(_dump(tmp_path / "bom", "﻿" + text, encoding="utf-8"))
    assert bom == plain
    assert "First" in bom["classes"]


def test_block_order_does_not_change_the_document(tmp_path):
    """Sorted class keys mean the same classes in a different order render the
    same bytes, so a regenerated file does not churn unrelated lines."""
    first = schema.render(schema.build(_dump(tmp_path / "a", _LAYOUT)))
    blocks = _LAYOUT.split("// Namespace: ")[1:]
    reordered = "".join("// Namespace: " + b for b in reversed(blocks))
    second = schema.render(schema.build(_dump(tmp_path / "b", reordered)))
    assert second == first


def test_printed_digest_is_the_file_on_disk(tmp_path):
    """The digest the command prints names the bytes a caller can read back.

    The original script wrote through ``Path.write_text``, which translates
    ``\n`` to ``os.linesep`` on Windows. Hashing the un-translated text would
    report a digest of bytes that are not on disk. This asserts the printed
    digest equals an independently measured hash of the output file, and that
    the file ends with the platform's line ending (the document's one newline)."""
    dump = _dump(tmp_path, _LAYOUT)
    out = tmp_path / "schema.json"
    printed = _run_and_capture_digest(dump, out)
    raw = out.read_bytes()
    assert printed == hashlib.sha256(raw).hexdigest()
    assert raw.endswith(os.linesep.encode("utf-8"))
    # And the file's line ending is the platform one, not always LF.
    if os.linesep != "\n":
        assert b"\r\n" in raw and raw.count(b"\r\n") >= 1


def test_write_and_platform_bytes_agree(tmp_path):
    """``write`` and ``platform_bytes`` are one byte string: the value it
    returns is the hash of the file it wrote and of the explicit platform bytes,
    not of a re-rendered LF text."""
    document = schema.build(_dump(tmp_path, _LAYOUT))
    out = tmp_path / "schema.json"
    returned = schema.write(document, out)
    assert returned == hashlib.sha256(schema.platform_bytes(document)).hexdigest()
    assert returned == hashlib.sha256(out.read_bytes()).hexdigest()
    # On Windows the explicit bytes carry CRLF; the LF-only render does not, and
    # the two must not be the same digest. On POSIX they coincide by contract.
    if os.linesep != "\n":
        assert returned != hashlib.sha256(schema.render(document).encode("utf-8")).hexdigest()


def test_write_leaves_no_temporary_behind(tmp_path):
    """The reserved temporary is renamed onto the destination, so a successful
    write leaves only the destination file."""
    document = schema.build(_dump(tmp_path / "src", _LAYOUT))
    out_dir = tmp_path / "out"
    out_dir.mkdir()
    out = out_dir / "schema.json"
    schema.write(document, out)
    assert sorted(p.name for p in out_dir.iterdir()) == ["schema.json"]


def _run_and_capture_digest(dump, out):
    """Run the command with stdout captured and return the printed sha256."""
    buffer = io.StringIO()
    with contextlib.redirect_stdout(buffer):
        assert main(["advanced", "masterbin-schema", "--dump", str(dump),
                     "--out", str(out)]) == 0
    return buffer.getvalue().split("sha256 ", 1)[1].strip()


def test_bad_dump_keeps_existing_destination_bytes(tmp_path):
    """Refusal happens before any write, so a destination that already existed
    still holds exactly what it held before the failed call."""
    dump = _dump(tmp_path, "// Namespace: Other\npublic class Dummy { }\n")
    destination = tmp_path / "schema.json"
    destination.write_text("original", encoding="utf-8")
    with pytest.raises(SystemExit) as exc:
        main(["advanced", "masterbin-schema", "--dump", str(dump),
              "--out", str(destination)])
    assert "No FlatbufferNative MemoryPackable classes" in str(exc.value)
    assert destination.read_text(encoding="utf-8") == "original"


def test_bad_dump_writes_nothing_at_all(tmp_path):
    """The refusal path creates no destination and leaves no `.part` temporary."""
    dump = _dump(tmp_path, "[MemoryPackable(2)]\npublic class Sample { }")
    destination = tmp_path / "absent.json"
    with pytest.raises(SystemExit):
        main(["advanced", "masterbin-schema", "--dump", str(dump),
              "--out", str(destination)])
    assert not destination.exists()
    assert sorted(p.name for p in tmp_path.iterdir()) == ["dump.cs"]


def test_missing_dump_is_a_refusal_not_a_traceback(tmp_path):
    """An unreadable input is a reported refusal, not an exception escaping as a
    stack trace."""
    with pytest.raises(SystemExit) as exc:
        main(["advanced", "masterbin-schema", "--dump", str(tmp_path / "none.cs"),
              "--out", str(tmp_path / "schema.json")])
    assert "masterbin-schema" in str(exc.value)


def test_importing_the_script_does_not_evict_hbrip_modules():
    """The script is importable as a module, and importing it must not rebuild
    ``sys.modules['hbrip.cli']``. A patch a caller installed on ``hbrip.cli``
    before this import would otherwise be stranded on a dead module object."""
    import importlib

    import hbrip.cli as live_cli
    before = sys.modules["hbrip.cli"]
    assert before is live_cli
    spec = importlib.util.spec_from_file_location("_lane_generator_probe", _SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    assert module.build
    assert sys.modules["hbrip.cli"] is live_cli


def test_script_without_its_sibling_fails_instead_of_choosing_an_installed_copy(tmp_path):
    """The script's algorithm is the checkout's ``hbrip/schema.py``.

    A checkout missing that file must fail with a clear message and write
    nothing, even when an installed ``hbrip`` happens to be importable. Falling
    back to another copy would generate a schema from code the caller's pin
    never measured.
    """
    checkout = tmp_path / "checkout"
    (checkout / "tools").mkdir(parents=True)
    (checkout / "tools" / "gen_schema_from_dumpcs.py").write_bytes(_SCRIPT.read_bytes())
    dump = _dump(checkout, "// Namespace: FlatbufferNative\n[MemoryPackable(0)]\n"
                           "public class T { public readonly int X; }\n")
    out = checkout / "out.json"
    result = subprocess.run([sys.executable, str(checkout / "tools" / "gen_schema_from_dumpcs.py"),
                             str(dump), str(out)], capture_output=True, text=True)
    assert result.returncode != 0
    assert "hbrip" in result.stderr and "missing" in result.stderr
    assert not out.exists()


def test_advanced_help_names_the_packaged_command(tmp_path):
    """The frozen-build smoke path runs `advanced --help`. The new command has to
    be in that listing, or a packaged user cannot discover it."""
    result = subprocess.run([sys.executable, "-m", "hbrip.cli", "advanced", "--help"],
                            capture_output=True, text=True, cwd=str(_ROOT))
    assert result.returncode == 0, result.stderr
    assert "masterbin-schema" in result.stdout
    command_help = subprocess.run(
        [sys.executable, "-m", "hbrip.cli", "advanced", "masterbin-schema", "--help"],
        capture_output=True, text=True, cwd=str(_ROOT))
    assert command_help.returncode == 0, command_help.stderr
    assert "--dump" in command_help.stdout and "--out" in command_help.stdout
