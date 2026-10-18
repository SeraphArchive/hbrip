from __future__ import annotations


def classify(data: bytes):
    return {b"AFS2": "AWB", b"@UTF": "ACB", b"CRID": "USM"}.get(data[:4])
