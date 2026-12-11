from tests.inputs import FIXTURES as _FIXTURES
import pathlib, pytest
from hbrip_worker.utf import UTF
ACB = _FIXTURES / "acb_work" / "VP_INatsume_Duel.acb"
def test_parse_acb_streamawbhash():
    if not ACB.exists(): pytest.skip("validated ACB fixture missing")
    data = ACB.read_bytes()
    t = UTF(data)
    blob = t.get_cell(0, "StreamAwbHash")     # nested @UTF (DATA)
    assert isinstance(blob, (bytes, bytearray))
    saw = UTF(bytes(blob))
    name = saw.get_cell(0, "Name"); h = saw.get_cell(0, "Hash")
    assert isinstance(name, str) and name
    assert isinstance(h, (bytes, bytearray)) and len(h) == 16   # MD5 of external AWB
