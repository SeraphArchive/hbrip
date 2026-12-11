from __future__ import annotations
def to_jsonable(v):
    if isinstance(v, dict):
        if "m_PathID" in v and "m_FileID" in v:
            return {"$pptr": True, "m_FileID": v.get("m_FileID"), "m_PathID": v.get("m_PathID")}
        return {k: to_jsonable(x) for k, x in v.items()}
    if isinstance(v, (list, tuple)):
        return [to_jsonable(x) for x in v]
    if isinstance(v, (bytes, bytearray)):
        return list(v)
    return v
