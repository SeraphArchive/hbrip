from hbrip.criware import classify
import pathlib
from tests.inputs import FIXTURES as _FIXTURES
SAMPLES = str(_FIXTURES)
def test_classify_awb():
    from tests.inputs import fixture_file
    assert classify(fixture_file("awb_00031BD73D0E5319F180355B78A0FDD5").read_bytes()) == "AWB"
def test_classify_magics():
    assert classify(b"@UTF\0\0\0\0") == "ACB"
    assert classify(b"CRID\0\0\0\0") == "USM"
    assert classify(b"AFS2\0\0\0\0") == "AWB"
    assert classify(b"nope") is None
