from hbrip.ledger import Ledger


def test_ledger_skip(tmp_path):
    b = tmp_path / "a.bundle"
    b.write_bytes(b"x" * 10)
    led = Ledger(tmp_path / "l.sqlite")
    assert not led.is_done(b)
    led.mark_done(b, ["out/a.png"])
    assert led.is_done(b)
    b.write_bytes(b"y" * 20)  # size changed -> not done
    assert not led.is_done(b)
    led.close()
