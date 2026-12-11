import os
from hbrip_worker import config


def test_fallback_version_set():
    import UnityPy

    expected = os.environ.get("HBRIP_UNITY_VERSION") or config.UNITY_VERSION
    assert UnityPy.config.FALLBACK_UNITY_VERSION == expected
