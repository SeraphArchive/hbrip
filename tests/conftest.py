import os, pathlib, pytest
SAMPLES = pathlib.Path(os.environ.get("HBRIP_TEST_FIXTURES", pathlib.Path(__file__).parent / "fixtures"))

@pytest.fixture(scope="session")
def samples():
    if not any(SAMPLES.glob("*/*.bundle")) and not any(SAMPLES.glob("acb_work/*.acb")) and not any(SAMPLES.glob("awb_*")):
        pytest.skip(f"sample bundles not found at {SAMPLES}")
    return SAMPLES

@pytest.fixture
def tmp_out(tmp_path):
    return tmp_path / "out"
