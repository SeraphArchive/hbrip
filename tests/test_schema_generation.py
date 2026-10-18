"""Schema generators preserve wire field order and reject ambiguous layouts."""
from pathlib import Path
import subprocess
import sys

import pytest

from tools import gen_masterbin_schema as stubs
from tools import gen_schema_from_dumpcs as dump


def test_dump_selects_annotated_namespace_and_preserves_fields(tmp_path):
    source = tmp_path / "dump.cs"
    source.write_text('''// Namespace: Other
public enum Foreign { A }
// Namespace: FlatbufferNative
public enum SampleKind { A }
// Namespace: FlatbufferNative
[MemoryPackable(1, 0)]
public class Sample
{
    [JsonProperty("displayName")]
    public readonly string Name;
    [JsonProperty("kind")] public readonly SampleKind Kind;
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
// Namespace: FlatbufferNative
public class SampleFormatter { }
''', encoding="utf-8")
    assert dump.build(source) == {"classes": {
        "Sample": {"gen": "VersionTolerant", "fields": [["displayName", "string"], ["kind", "SampleKind"]]},
        "SampleList": {"gen": "Object", "fields": [["items", "Sample[]"]]}}, "enums": ["SampleKind"]}


@pytest.mark.parametrize("argument", ["2", "GenerateType.CircularReference", "/* unreadable */"])
def test_dump_rejects_unsupported_or_unreadable_layout(tmp_path, argument):
    source = tmp_path / "dump.cs"
    source.write_text(f"// Namespace: FlatbufferNative\n[MemoryPackable({argument})]\npublic class Sample {{ }}", encoding="utf-8")
    with pytest.raises(ValueError, match="layout"):
        dump.build(source)


def test_bad_dump_does_not_replace_existing_output(tmp_path):
    source = tmp_path / "dump.cs"
    source.write_text("// Namespace: Other\npublic class Dummy { }", encoding="utf-8")
    destination = tmp_path / "schema.json"
    destination.write_text("original", encoding="utf-8")
    tool = Path(dump.__file__)
    result = subprocess.run([sys.executable, str(tool), str(source), str(destination)], capture_output=True)
    assert result.returncode != 0
    assert destination.read_text(encoding="utf-8") == "original"


@pytest.mark.parametrize("argument", ["GenerateType.Object", "0"])
def test_stubs_select_annotated_classes(tmp_path, argument):
    (tmp_path / "SampleList.cs").write_text(f'''[MemoryPackable({argument})]
public class SampleList
{{
    [JsonProperty("items")]
    public readonly int[] Items;
}}
''', encoding="utf-8")
    (tmp_path / "Dummy.cs").write_text("public class Dummy { }", encoding="utf-8")
    assert stubs.build(tmp_path) == {"classes": {
        "SampleList": {"gen": "Object", "fields": [["items", "int[]"]]}}, "enums": []}


def test_stubs_reject_unreadable_decompiler_attributes(tmp_path):
    (tmp_path / "Sample.cs").write_text('''[MemoryPackable(/*Could not decode attribute arguments.*/)]
public class Sample { }
''', encoding="utf-8")
    with pytest.raises(ValueError, match="use dump.cs"):
        stubs.build(tmp_path)
