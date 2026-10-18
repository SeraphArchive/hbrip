import json
from hbrip.cli import main
def test_extract_small(samples, tmp_path, monkeypatch):
    out = tmp_path/"out"; db = tmp_path/"idx.sqlite"; led = tmp_path/"led.sqlite"
    src = samples/"bsmp"
    rc = main(["index","--bundles",str(src),"--db",str(db)])
    assert rc == 0
    rc = main(["extract","--bundles",str(src),"--db",str(db),"--out",str(out),
               "--ledger",str(led),"--workers","1",
               "--bundle","3a243791ab55618a9772c243885583fb.bundle"])
    assert rc == 0
    f = out/"Assets"/"Lua"/"Story"/"AC34"/"DayTransition"/"AC34_DayTransition04.lua"
    assert f.exists() and b"ROUTINE" in f.read_bytes()
    assert main(["extract","--bundles",str(src),"--db",str(db),"--out",str(out),
                 "--ledger",str(led),"--workers","1",
                 "--bundle","3a243791ab55618a9772c243885583fb.bundle"]) == 0
