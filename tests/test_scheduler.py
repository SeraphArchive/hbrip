from hbrip.scheduler import plan_workers, plan_max_bundles


def test_worker_math():
    assert plan_workers(free_bytes=16 * 2**30, cpu=8, per_worker=2 * 2**30) == 8
    assert plan_workers(free_bytes=3 * 2**30, cpu=8, per_worker=2 * 2**30) == 1
    assert plan_workers(free_bytes=64 * 2**30, cpu=32, per_worker=2 * 2**30, override=4) == 4


def test_worker_math_uses_cores():
    # 20 cores, generous budget, small per-worker -> use all cores
    assert plan_workers(free_bytes=16 * 2**30, cpu=20, per_worker=512 * 2**20) == 20
    # RAM-constrained: 4 GB budget, 512MB/worker -> 8 workers even on 20 cores
    assert plan_workers(free_bytes=4 * 2**30, cpu=20, per_worker=512 * 2**20) == 8
    # override wins
    assert plan_workers(free_bytes=99 * 2**30, cpu=20, per_worker=512 * 2**20, override=3) == 3


def test_plan_max_bundles():
    # override short-circuits
    assert plan_max_bundles(free_bytes=8 * 2**30, override=500) == 500
    # 8 GiB / 8 MiB-per-bundle = 1024, within [floor, ceiling]
    assert plan_max_bundles(free_bytes=8 * 2**30) == 1024
    # tiny RAM clamps up to the floor
    assert plan_max_bundles(free_bytes=1) == 128
    # huge RAM clamps down to the ceiling
    assert plan_max_bundles(free_bytes=10**15) == 4096
