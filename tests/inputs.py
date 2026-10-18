"""Optional local fixture locations shared by real-input tests."""
import os
from pathlib import Path

import pytest

FIXTURES = Path(os.environ.get("HBRIP_TEST_FIXTURES", Path(__file__).parent / "fixtures"))


def fixture_file(*parts):
    path = FIXTURES.joinpath(*parts)
    if not path.is_file():
        pytest.skip(f"local fixture not supplied: {path.name}")
    return path
