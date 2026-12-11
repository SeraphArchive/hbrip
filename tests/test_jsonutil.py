from hbrip_worker.jsonutil import to_jsonable
def test_pptr_and_bytes():
    v = {"a": {"m_FileID": 0, "m_PathID": 7}, "b": b"\x01\x02", "c": [1, {"m_FileID":1,"m_PathID":9}]}
    out = to_jsonable(v)
    assert out["a"] == {"$pptr": True, "m_FileID": 0, "m_PathID": 7}
    assert out["b"] == [1, 2]
    assert out["c"][1]["$pptr"] is True
