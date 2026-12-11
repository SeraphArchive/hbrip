"""Versioned machine-readable projection of the catalog's declared bundle
dependency edges.

Opt-in companion to :func:`hbrip.catalog_locations.write_projection`. That
projection reports provider/type/owner per resource location; the aggregate
``catalog/bundle_deps.json`` merges every location's edges into one
owner -> dependency set. This module answers a third question, per location:
which bundle files does *this* location declare as its direct dependencies, in
what order, and which of those edges cannot be named from the catalog?

Nothing is joined across locations, nothing is inferred from a neighbouring
location, and nothing is loaded. The edges are the catalog's own
``Location.dependencies`` list, classified with the same predicates that
:func:`hbrip.catalog.owner_bundle` uses, so the first resolvable bundle edge is
exactly the owner that helper returns. No bundle file is read, hashed or checked
for existence: this projection measures declarations, not the dependency graph a
loader would actually load, and it does not certify the integrity of any bundle.

The projection is written explicitly through ``hbrip catalog
--bundle-dependencies``. It never replaces ``catalog.json``/``addresses.tsv``/
``bundle_deps.json``/``resource_locations.json`` and is not produced by
``unpack``/``gamedata``.

Wire format ``hbrip.catalog.bundle-dependencies`` version 1::

    {"format": "hbrip.catalog.bundle-dependencies",
     "version": 1,
     "catalog": {"locatorId": str|null, "buildResultHash": str|null,
                 "sha256": str, "sha256Basis": "catalog.bin bytes parsed",
                 "keyCount": int, "locationCount": int},
     "resources": [{"key": <encoded key>,
                    "locations": [{"ordinal": int,
                                   "owner": str|null,
                                   "ownerSource": "dependency"|"self-bundle"|null,
                                   "ownerOrdinal": int|null,
                                   "remainingDependencies": [str],
                                   "dependenciesComplete": bool,
                                   "dependencies": [
                                     {"ordinal": int, "kind": "bundle",
                                      "bundle": str}
                                   | {"ordinal": int, "kind": "unknown",
                                      "reason": str}]}]}]}

``ordinal`` is the location's position in the catalog's list for that key.
``dependencies`` lists every declared direct dependency edge in declared order,
including the edge that supplied ``owner`` (identified by ``ownerOrdinal``).
``remainingDependencies`` is the same list reduced to bundle filenames other
than the owner edge, in declared order; it is a view of ``dependencies``, not a
substitute for it. Repeated edges are kept in both: deduplicating would change
the declared list.

``kind: "unknown"`` means the catalog declares an edge whose bundle filename is
not recoverable. The reasons are distinct because the causes are different:
``"not-a-bundle-location"`` for a dependency that is not a bundle location at
all, ``"bundle-filename-unresolved"`` for a bundle location whose ``InternalId``
and recorded bundle name both yield no filename. Either way the edge is kept, so
a location with unknown edges never serializes as an empty dependency list.
``dependenciesComplete`` is false exactly when some edge is unknown. A ``null``
owner with ``dependenciesComplete: true`` means the location declares no owning
bundle at all (for example an asset location with no dependencies), not that an
edge was dropped.

Two limits are the same as resource-locations v1: a catalog assembled without a
digest of its parsed bytes is refused, and a key list with repeated decoded keys
is refused because ``Catalog.resources`` keeps only the last occurrence. Both
checks run for this projection on its own; requesting it does not depend on
``--resource-locations`` being present.
"""
from __future__ import annotations

import json
import os
import pathlib
import tempfile

from .catalog import (
    _bundle_file,
    _is_bundle_location,
    Catalog,
    Location,
    owner_bundle,
)
from .catalog_locations import catalog_record, collision_refusal, encode_key

FORMAT = "hbrip.catalog.bundle-dependencies"
SCHEMA_VERSION = 1

NOT_A_BUNDLE = "not-a-bundle-location"
UNRESOLVED_BUNDLE_FILE = "bundle-filename-unresolved"


def dependency_edges(loc: Location) -> list[dict]:
    """Every declared direct dependency of ``loc``, in declared order.

    Each edge is either a named bundle file (``kind: "bundle"``) or an explicit
    unknown. The bundle predicate and filename rule are the ones
    :func:`hbrip.catalog.owner_bundle` uses, so the first ``kind: "bundle"``
    edge is exactly the owner that helper reports for this location.
    """
    edges: list[dict] = []
    for ordinal, dep in enumerate(loc.dependencies):
        if not _is_bundle_location(dep):
            edges.append({"ordinal": ordinal, "kind": "unknown",
                          "reason": NOT_A_BUNDLE})
            continue
        name = _bundle_file(dep)
        if not name:
            edges.append({"ordinal": ordinal, "kind": "unknown",
                          "reason": UNRESOLVED_BUNDLE_FILE})
            continue
        edges.append({"ordinal": ordinal, "kind": "bundle", "bundle": name})
    return edges


def location_record(loc: Location, ordinal: int) -> dict:
    """One location's own declared edges; never a cross-location merge.

    ``owner`` reuses :func:`hbrip.catalog.owner_bundle`; ``ownerSource`` and
    ``ownerOrdinal`` only record where that value came from, since the owner
    helper itself does not expose that.
    """
    edges = dependency_edges(loc)
    owner = owner_bundle(loc)
    owner_ordinal = next(
        (edge["ordinal"] for edge in edges if edge["kind"] == "bundle"), None)
    # ownerOrdinal marks the edge whose filename supplied ``owner``; every other
    # named edge is a remaining dependency. When there is no such edge (a
    # self-bundle owner, or no named edge at all) nothing is excluded.
    if owner is None:
        owner_source = None
    elif owner_ordinal is not None:
        owner_source = "dependency"
    else:
        owner_source = "self-bundle"
    remaining = [edge["bundle"] for edge in edges
                 if edge["kind"] == "bundle" and edge["ordinal"] != owner_ordinal]
    return {
        "ordinal": ordinal,
        "owner": owner,
        "ownerSource": owner_source,
        "ownerOrdinal": owner_ordinal,
        "remainingDependencies": remaining,
        "dependenciesComplete": all(edge["kind"] != "unknown" for edge in edges),
        "dependencies": edges,
    }


def iter_resource_records(cat: Catalog):
    """Yield one record per key in catalog order; no intermediate full copy."""
    for key, locs in cat.resources.items():
        yield {"key": encode_key(key),
               "locations": [location_record(loc, i)
                             for i, loc in enumerate(locs)]}


def write_dependencies(cat: Catalog, dst) -> str:
    """Write the projection to ``dst`` via an exclusive temp file and one atomic
    replace.

    Refused when the catalog's key list repeats a decoded key (the parser's
    ``resources`` map is last-wins, so earlier locations are unrecoverable) or
    when the catalog carries no digest of the bytes it was parsed from. On any
    failure the temp file is removed and the previous ``dst``, if any, is left
    untouched.
    """
    reason = collision_refusal(cat)
    if reason is not None:
        raise ValueError(reason)
    location_count = sum(len(locs) for locs in cat.resources.values())
    # Raises for an unmeasured catalog before any temp file exists, so both
    # refusals leave the filesystem untouched.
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
