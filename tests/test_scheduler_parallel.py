import os

from hbrip import scheduler
from hbrip.extract import _temp_path
from hbrip.ledger import Ledger
import pathlib


def _fake_worker(args):
    """Mirror cli._extract_worker's contract: return a result tuple, never touch
    the ledger. Must be top-level so ProcessPoolExecutor (spawn) can pickle it."""
    target, n = args
    return (target, "done", n)


def test_parallel_run_single_writer_no_lock(tmp_path):
    """The reported crash: many worker processes hammering one SQLite ledger gave
    'database is locked'. Under the single-writer design the parent is the sole
    writer (workers just return results), so a real multi-process run records
    every result without locking."""
    bundles = []
    for i in range(24):
        b = tmp_path / f"b{i}.bundle"
        b.write_bytes(b"x" * (i + 1))   # real files so Ledger._key() can stat them
        bundles.append(str(b))

    led = Ledger(tmp_path / "led.sqlite")
    try:
        args = [(b, i) for i, b in enumerate(bundles)]
        recorded = []

        def on_result(r):                 # runs in the PARENT -> the only writer
            recorded.append(r)
            led.record(r[0], r[1], r[2])

        # override=4 forces a real ProcessPoolExecutor (n>1) regardless of RAM/CPU
        scheduler.run(args, _fake_worker, workers=4, on_result=on_result)

        assert len(recorded) == len(bundles)
        for b in bundles:
            assert led.is_done(b)
    finally:
        led.close()


def test_temp_path_is_per_process_unique(tmp_path):
    """Two workers extracting different bundles can map to the same output path;
    the temp must carry this process's PID so they never share one '.part' file
    (the os.replace race that surfaced as WinError 32)."""
    dst = pathlib.Path("Foo.json")
    tmp = _temp_path(dst)
    assert tmp.name == f"Foo.part.{os.getpid()}.json"
    assert tmp.suffix == ".json"          # real final suffix preserved (text.py)
    assert ".part." in tmp.name           # marker recoverable
