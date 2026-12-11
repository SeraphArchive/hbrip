"""Versioned machine-readable projection of the catalog's resource locations.

Opt-in companion to :func:`hbrip.catalog.write_manifest` (which is bundle-centric
and human-readable). This module answers one question per lookup key: which
locations does the catalog declare, and what does each location itself say about
its provider, asset type and owning bundle? Nothing is joined across locations
and nothing is inferred from paths or internal ids.

The projection is written explicitly through
``hbrip catalog --resource-locations``. It never replaces the existing
``catalog.json``/``addresses.tsv``/``bundle_deps.json`` outputs and is not
produced by ``unpack``/``gamedata``.

One limit is structural: the parser's ``Catalog.resources`` map is keyed by the
decoded key and keeps the last occurrence when the key list repeats a decoded
key (equal strings, or Python-equal values such as ``True`` and ``1``). Those
earlier locations are gone before this module sees them, so the projection is
refused rather than written without them; see :func:`collision_refusal`.

Wire format ``hbrip.catalog.resource-locations`` version 1::

    {"format": "hbrip.catalog.resource-locations",
     "version": 1,
     "catalog": {"locatorId": str|null, "buildResultHash": str|null,
                 "sha256": str, "sha256Basis": "catalog.bin bytes parsed",
                 "keyCount": int, "locationCount": int},
     "resources": [{"key": <encoded key>,
                    "locations": [{"provider": str|null,
                                   "type": str|null,
                                   "ownerBundle": str|null}]}]}

Keys can be strings, integers, booleans, 128-bit hashes or null in the binary
catalog, so each key is tagged: ``{"kind": "string"|"integer"|"boolean"|
"hash128"|"null", "value": ...}``. Every location the catalog lists for a key
is emitted in catalog order; ``ownerBundle`` is the same first-dependency rule
the index uses, and stays ``null`` when it cannot be resolved. ``type`` is the
location's recorded type name and can be ``null``; it is never derived from an
asset path.
"""
from __future__ import annotations

import json
import os
import pathlib
import tempfile

from .catalog import Catalog, Location, owner_bundle

FORMAT = "hbrip.catalog.resource-locations"
SCHEMA_VERSION = 1


def encode_key(key) -> dict:
    """Encode a decoded catalog key without collapsing its Python type.

    ``bool`` is checked before ``int`` because ``isinstance(True, int)`` holds.
    """
    if key is None:
        return {"kind": "null", "value": None}
    if isinstance(key, bool):
        return {"kind": "boolean", "value": key}
    if isinstance(key, int):
        return {"kind": "integer", "value": key}
    if isinstance(key, str):
        return {"kind": "string", "value": key}
    if isinstance(key, tuple) and len(key) == 4 and all(isinstance(v, int) for v in key):
        return {"kind": "hash128", "value": [int(v) for v in key]}
    raise TypeError(f"catalog key has unsupported type {type(key)!r}")


def location_record(loc: Location) -> dict:
    """One location as the catalog records it; never a cross-location merge."""
    return {
        "provider": loc.provider,
        "type": loc.type_name,
        "ownerBundle": owner_bundle(loc),
    }


def catalog_record(cat: Catalog, location_count: int) -> dict:
    """Catalog identity markers measured from the parsed bytes.

    ``sha256`` covers the exact ``catalog.bin`` bytes the parser consumed;
    ``sha256Basis`` says so instead of implying bundle integrity. An external
    ``catalog.hash`` file is deliberately absent: it is not derived from these
    bytes and measures nothing this projection parsed.

    A catalog assembled without parsed bytes has no measured digest; emitting
    ``null`` there would read as "not measured", so that case is refused.
    """
    if cat.catalog_sha256 is None:
        raise ValueError(
            "catalog projection needs a digest of the parsed bytes; "
            "load the catalog with Catalog.read_binary/read_bytes")
    return {
        "locatorId": cat.locator_id,
        "buildResultHash": cat.build_result_hash,
        "sha256": cat.catalog_sha256,
        "sha256Basis": "catalog.bin bytes parsed",
        "keyCount": len(cat.resources),
        "locationCount": location_count,
    }


def collision_refusal(cat: Catalog) -> str | None:
    """Reason the projection must be refused, or ``None`` when it is lossless.

    ``Catalog.resources`` is a plain dict keyed by the decoded key, so a repeated
    decoded key overwrites the earlier key's location list before this module
    runs. The projection cannot recover those locations, and emitting the
    surviving entry would state a completeness it does not have.
    """
    collisions = cat.key_collisions
    if not collisions:
        return None
    first = collisions[0]
    return (
        "catalog projection refused: the key list contains "
        f"{len(collisions)} repeated decoded key(s), first {first!r}; "
        "Catalog.resources keeps only the last occurrence, so earlier "
        "locations cannot be projected without loss")


def preflight_refusal(cat: Catalog) -> str | None:
    """Reason any opt-in projection of ``cat`` must be refused, or ``None``.

    Both refusal predicates are decidable as soon as parsing finishes: a repeated
    decoded key (:func:`collision_refusal`) and a catalog with no digest of the
    bytes it was parsed from (:func:`catalog_record`). This performs no
    filesystem access, so a caller can run it before it writes anything — for
    example before ``catalog`` creates its database directory or manifest — and
    refuse a run that cannot produce its typed outputs without leaving the
    default artifacts behind. A direct writer still runs the same predicates
    itself; this is an extra early gate, not a replacement.
    """
    reason = collision_refusal(cat)
    if reason is not None:
        return reason
    if cat.catalog_sha256 is None:
        # Message mirrors catalog_record so the reason is identical whether it is
        # caught at preflight or inside the writer.
        return ("catalog projection needs a digest of the parsed bytes; "
                "load the catalog with Catalog.read_binary/read_bytes")
    return None


def iter_resource_records(cat: Catalog):
    """Yield one record per key in catalog order; no intermediate full copy."""
    for key, locs in cat.resources.items():
        yield {"key": encode_key(key),
               "locations": [location_record(loc) for loc in locs]}


def write_projection(cat: Catalog, dst) -> str:
    """Write the projection to ``dst`` via an exclusive temp file and one atomic
    replace.

    Records are serialized one at a time, so peak memory does not scale with the
    output size. On any failure the temp file is removed and the previous
    ``dst`` (if any) is left untouched.

    Refused when :func:`collision_refusal` finds a decoded-key collision: the
    catalog's ``resources`` map is last-wins, so the projection would silently
    omit the locations of every earlier occurrence while still claiming each
    key. Refusing is the only honest option without reconstructing the raw
    typed relations.

    Both refusals are decided before the destination's parent is created or a
    temp file exists, so a refused call leaves the filesystem untouched. This is
    the same order :func:`hbrip.catalog_dependencies.write_dependencies` uses;
    neither writer claims atomicity across a whole output tree, only that a
    refused call writes nothing.
    """
    reason = collision_refusal(cat)
    if reason is not None:
        raise ValueError(reason)
    location_count = sum(len(locs) for locs in cat.resources.values())
    # Raises for an unmeasured catalog before the destination's parent or the
    # temp file exists, so every refusal leaves the filesystem untouched.
    header = catalog_record(cat, location_count)
    dst = pathlib.Path(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    # Exclusive creation beside the destination: a name this call did not create
    # is never opened, truncated or deleted.
    fd, tmp_name = tempfile.mkstemp(dir=str(dst.parent), prefix=f".{dst.name}.",
                                    suffix=".tmp")
    tmp = pathlib.Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as fh:
            fh.write("{")
            fh.write(f'"format": {json.dumps(FORMAT)}, ')
            fh.write(f'"version": {SCHEMA_VERSION}, ')
            fh.write(f'"catalog": {json.dumps(header)}, ')
            fh.write('"resources": [')
            for i, record in enumerate(iter_resource_records(cat)):
                if i:
                    fh.write(",")
                fh.write(json.dumps(record))
            fh.write("]}\n")
        os.replace(tmp, dst)
    except BaseException:
        try:
            tmp.unlink()
        except OSError:
            pass
        raise
    return str(dst)
