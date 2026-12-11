"""Layered L0/L1 incremental indexing engine (02 §3, §4, §6, §7).

Orchestrates:
* L0 ingestion (effective catalog selection, bundle source discovery,
  ``local_assets_list.json`` verification, version/snapshot commit).
* L1 scanning via either the Rust UnityFS/SerializedFile metadata reader
  (``backend="rust"`` or ``"auto"``) or UnityPy (``backend="unitypy"``), with
  explicit ``unsupported`` fallback from Rust to UnityPy.
* Pre/post file identity verification (size + mtime_ns) around every bundle read
  so concurrent writes by Steam or a running game are detected and never
  committed as corrupted metadata.
* Single-writer atomic SQLite commits, pause/cancel at bundle/batch boundaries,
  priority scheduling (user browse > explicit task > background prescan), and
  progress reporting without fake percentages.
"""
from __future__ import annotations

import concurrent.futures as cf
import hashlib
import pathlib
import re
import threading
import time
from typing import Callable, Iterable, Sequence

from . import config  # noqa: F401  (sets fallback Unity version)
from .catalog import Catalog
from .index_db import (
    AssetIndexDB,
    BUNDLE_STATUS_INDEXED,
    BUNDLE_STATUS_PENDING,
    BUNDLE_STATUS_STALE,
    BundleL1Scan,
    L1_PARSER_REVISION,
    SerializedFileScan,
    stable_installation_id,
)
from .scheduler import (
    DEFAULT_PER_WORKER,
    IndexProgress,
    MODE_BACKGROUND,
    MODE_BALANCED,
    PRIORITY_BACKGROUND_PRESCAN,
    PRIORITY_EXPLICIT_TASK,
    PRIORITY_USER_BROWSE,
    PriorityWorkQueue,
    RUST_META_PER_WORKER,
    current_rss_bytes,
    is_game_running,
    plan_workers,
    resolve_budget,
)
from .sources import (
    AssetState,
    CacheRoots,
    discover_cache_roots,
    read_steam_build_id,
    resolve_bundle_sources,
    select_effective_catalog,
)

from .rust_meta import TRANSIENT_WORKER_ERROR_CODES

_CAB_RE = re.compile(r"CAB-[0-9a-fA-F]+")
_TRANSIENT_WORKER_ERRORS = frozenset(TRANSIENT_WORKER_ERROR_CODES) | frozenset(
    {"worker_eof", "worker_io_error", "protocol_json_error", "process_failed"}
)
_GAME_CHECK_INTERVAL_SEC = 2.0
_RSS_SAMPLE_EVERY = 32


def _sha256_file_bytes(path: pathlib.Path) -> bytes | None:
    try:
        h = hashlib.sha256()
        with open(path, "rb") as fh:
            for chunk in iter(lambda: fh.read(1 << 20), b""):
                h.update(chunk)
        return h.digest()
    except OSError:
        return None


def _file_stamp(path: pathlib.Path) -> tuple[int, int] | None:
    try:
        st = path.stat()
        return st.st_size, st.st_mtime_ns
    except OSError:
        return None


def scan_bundle_unitypy(path: str | pathlib.Path) -> BundleL1Scan:
    """Extract normalized L1 metadata for one bundle using UnityPy."""
    import UnityPy
    from UnityPy.files.SerializedFile import SerializedFile as _UnitySerializedFile

    p = pathlib.Path(path)

    sf_objects: dict[str, list[tuple[int, int, int, int]]] = {}
    sf_meta: dict[str, tuple[int | None, str | None, int | None]] = {}
    sf_exts: dict[str, list[tuple[int, str | None, str | None, str | None]]] = {}
    sf_containers: dict[str, list[tuple[str, int, int]]] = {}
    sf_types: dict[str, dict[int, str]] = {}

    def _visit_file(fobj) -> None:
        if hasattr(fobj, "files") and isinstance(fobj.files, dict):
            for child in fobj.files.values():
                _visit_file(child)
        if isinstance(fobj, _UnitySerializedFile):
            name = getattr(fobj, "name", None) or p.name
            hdr = getattr(fobj, "header", None)
            fmt_ver = getattr(hdr, "version", None)
            u_ver = getattr(fobj, "unity_version", None)
            plat = getattr(fobj, "target_platform", None)
            plat_int = int(plat.value) if hasattr(plat, "value") else (int(plat) if isinstance(plat, int) else None)
            sf_meta.setdefault(name, (fmt_ver, u_ver, plat_int))
            sf_objects.setdefault(name, [])
            sf_containers.setdefault(name, [])
            sf_types.setdefault(name, {})
            if name not in sf_exts:
                exts = []
                for idx, ext in enumerate(getattr(fobj, "externals", []) or [], 1):
                    epath = getattr(ext, "path", None) or getattr(ext, "name", None) or ""
                    m = _CAB_RE.search(epath)
                    cab = m.group(0) if m else None
                    guid_raw = getattr(ext, "guid", None)
                    guid = guid_raw.hex() if isinstance(guid_raw, (bytes, bytearray)) else (str(guid_raw) if guid_raw else None)
                    exts.append((idx, cab, epath or None, guid))
                sf_exts[name] = exts

    with open(p, "rb") as fh:
        env = UnityPy.load(fh)

        # Walk SerializedFiles first so even empty CABs and all externals are captured
        for top in env.files.values():
            _visit_file(top)

        for obj in env.objects:
            sf = obj.assets_file
            sf_name = getattr(sf, "name", None) if sf is not None else p.name
            if sf_name not in sf_meta:
                hdr = getattr(sf, "header", None) if sf is not None else None
                sf_meta[sf_name] = (
                    getattr(hdr, "version", None),
                    getattr(sf, "unity_version", None) if sf is not None else None,
                    None,
                )
                sf_objects.setdefault(sf_name, [])
                sf_exts.setdefault(sf_name, [])
                sf_containers.setdefault(sf_name, [])
                sf_types.setdefault(sf_name, {})

            cid = int(obj.type.value) if hasattr(obj.type, "value") else int(getattr(obj, "type_id", 0))
            tname = obj.type.name if hasattr(obj.type, "name") else f"ClassID_{cid}"
            sf_types[sf_name][cid] = tname
            byte_off = int(getattr(obj, "byte_start", 0) or 0)
            byte_sz = int(getattr(obj, "byte_size", 0) or 0)
            sf_objects[sf_name].append((int(obj.path_id), cid, byte_off, byte_sz))

            if tname == "AssetBundle":
                try:
                    tt = obj.read_typetree()
                except Exception as exc:  # noqa: BLE001
                    raise ValueError(
                        f"malformed AssetBundle container in {sf_name} (path_id={obj.path_id}): {exc}"
                    ) from exc
                if not isinstance(tt, dict):
                    raise ValueError(
                        f"malformed AssetBundle typetree in {sf_name} (path_id={obj.path_id}): expected dict"
                    )
                for entry in tt.get("m_Container", []) or []:
                    if not isinstance(entry, (list, tuple)) or len(entry) < 2:
                        continue
                    cpath = entry[0]
                    info = entry[1] if isinstance(entry[1], dict) else {}
                    asset_pptr = info.get("asset") or {}
                    if isinstance(asset_pptr, dict) and "m_PathID" in asset_pptr:
                        fref = int(asset_pptr.get("m_FileID", 0) or 0)
                        pid = int(asset_pptr["m_PathID"])
                        if cpath:
                            sf_containers[sf_name].append((str(cpath), fref, pid))

    if not sf_meta:
        raise ValueError(f"corrupt or unsupported Unity bundle: no SerializedFile found ({p.name})")

    scans = []
    for name in sorted(sf_meta):
        fmt_ver, u_ver, plat = sf_meta[name]
        scans.append(
            SerializedFileScan(
                internal_name=name,
                format_version=fmt_ver,
                unity_version=u_ver,
                target_platform=plat,
                objects=tuple(sf_objects.get(name, ())),
                external_refs=tuple(sf_exts.get(name, ())),
                containers=tuple(sf_containers.get(name, ())),
                type_names=sf_types.get(name, {}),
            )
        )
    return BundleL1Scan(
        serialized_files=tuple(scans),
        backend="unitypy",
        parser_revision=L1_PARSER_REVISION,
    )


def _scan_worker_unitypy(task: tuple[int, str, int | None]):
    """Picklable worker for ProcessPoolExecutor.

    Performs pre/post file identity checks around parsing so concurrent mutations
    by Steam or the game are flagged as ``file_changed`` instead of committing
    inconsistent metadata.
    """
    bundle_id, abs_path, local_file_id = task
    p = pathlib.Path(abs_path)
    before = _file_stamp(p)
    if before is None:
        return (bundle_id, local_file_id, abs_path, None, "file_missing", f"file not found: {abs_path}", 0)
    try:
        scan = scan_bundle_unitypy(p)
    except Exception as exc:  # noqa: BLE001
        return (bundle_id, local_file_id, abs_path, None, type(exc).__name__, str(exc), before[0])
    after = _file_stamp(p)
    if after != before:
        return (
            bundle_id,
            local_file_id,
            abs_path,
            None,
            "file_changed",
            f"file mutated during scan: before={before} after={after}",
            before[0],
        )
    return (bundle_id, local_file_id, abs_path, scan, None, None, before[0])


def build_l0_index(
    db: AssetIndexDB,
    *,
    game_root: str | pathlib.Path | None = None,
    aa_dir: str | pathlib.Path | None = None,
    explicit_catalog: str | pathlib.Path | None = None,
    asset_state: AssetState | None = None,
    cache_roots: CacheRoots | None = None,
    auto_detect_windows: bool = True,
    load_local_list: bool = True,
    save_snapshot: bool = True,
) -> tuple[dict, Catalog, object, object]:
    """Run full L0 indexing (catalog selection -> parse -> source resolution -> DB commit).

    Returns ``(ingest_summary, catalog, selection, resolution)``.
    """
    if aa_dir is None and game_root is not None:
        aa_dir = config.GamePaths.detect(game_root).catalog_dir
    if game_root is None and aa_dir is not None:
        # Derive game root if aa_dir is .../HeavenBurnsRed_Data/StreamingAssets/aa
        ap = pathlib.Path(aa_dir)
        if ap.name.lower() == "aa" and ap.parent.name.lower() == "streamingassets":
            cand = ap.parent.parent.parent
            if (cand / "HeavenBurnsRed_Data").is_dir():
                game_root = cand

    roots = cache_roots
    if roots is None:
        roots = discover_cache_roots(
            game_root or aa_dir,
            auto_detect_windows=auto_detect_windows,
        )
    build_id = (asset_state.build_id if asset_state else None) or (
        read_steam_build_id(game_root) if game_root is not None else None
    )
    selection = select_effective_catalog(
        aa_dir,
        explicit_catalog=explicit_catalog,
        asset_state=asset_state,
        cache_roots=roots,
        build_id=build_id,
    )
    raw_bytes = selection.catalog_path.read_bytes()
    cat = Catalog.read_bytes(raw_bytes)
    bundles_dir = pathlib.Path(aa_dir) / "StandaloneWindows64" if aa_dir is not None else None
    sound_dir = (
        pathlib.Path(game_root) / "HeavenBurnsRed_Data" / "StreamingAssets" / "Sound"
        if game_root is not None
        else None
    )
    resolution = resolve_bundle_sources(
        cat,
        bundles_dir=bundles_dir,
        cache_roots=roots,
        game_root=game_root,
        sound_dir=sound_dir,
        channel=selection.channel,
        load_local_list=load_local_list,
    )
    inst_id = stable_installation_id(game_root or aa_dir or selection.catalog_path.parent)
    summary = db.ingest_l0(
        cat,
        selection,
        resolution,
        installation_id=inst_id,
        save_snapshot=save_snapshot,
        raw_catalog_bytes=raw_bytes,
    )
    return summary, cat, selection, resolution


def scan_l1_bundles(
    db: AssetIndexDB,
    *,
    version_id: int | None = None,
    bundle_ids: Sequence[int] | None = None,
    backend: str = "auto",
    mode: str = MODE_BALANCED,
    workers: int | None = None,
    budget: int | None = None,
    include_failed: bool = False,
    limit: int | None = None,
    priority: int = PRIORITY_EXPLICIT_TASK,
    cancel_event: threading.Event | None = None,
    pause_event: threading.Event | None = None,
    pause_when_game_running: bool | None = None,
    on_progress: Callable[[IndexProgress], None] | None = None,
    rust_bin: str | pathlib.Path | None = None,
) -> IndexProgress:
    """Scan pending/stale local bundles into L1 tables with single-writer commits.

    ``backend`` choices:
    * ``"auto"``: use Rust metadata reader if binary is available, falling back
      to UnityPy per-bundle on ``unsupported`` errors.
    * ``"rust"``: require Rust metadata reader (still falls back to UnityPy on
      explicit ``unsupported`` format errors).
    * ``"unitypy"``: always use UnityPy workers.
    """
    t0 = time.perf_counter()
    auto_pause_game = (
        (mode == MODE_BACKGROUND or priority >= PRIORITY_BACKGROUND_PRESCAN)
        if pause_when_game_running is None
        else bool(pause_when_game_running)
    )

    last_game_check: float | None = None
    cached_game_running = False

    def _check_game_running() -> bool:
        nonlocal last_game_check, cached_game_running
        now = time.monotonic()
        if last_game_check is None or (now - last_game_check) >= _GAME_CHECK_INTERVAL_SEC:
            cached_game_running = is_game_running()
            last_game_check = now
        return cached_game_running

    initial_latest_vid = db.latest_version_id()
    vid = version_id if version_id is not None else initial_latest_vid
    todo = db.pending_local_bundles(
        version_id=vid,
        bundle_ids=bundle_ids,
        include_failed=include_failed,
        limit=limit,
    )
    prog = IndexProgress(
        stage=f"L1:{priority}",
        pending=len(todo),
        total=len(todo),
    )

    def _should_stop() -> bool:
        if cancel_event is not None and cancel_event.is_set():
            return True
        if pause_event is not None and pause_event.is_set():
            prog.paused = True
            return True
        if auto_pause_game and _check_game_running():
            prog.paused = True
            return True
        if db.latest_version_id() != initial_latest_vid:
            prog.version_changed = True
            return True
        return False

    if not todo:
        prog.elapsed_sec = time.perf_counter() - t0
        if on_progress:
            on_progress(prog)
        return prog

    if _should_stop():
        prog.elapsed_sec = time.perf_counter() - t0
        if on_progress:
            on_progress(prog)
        return prog

    resolved_budget = resolve_budget(budget, mode=mode)
    catalog_sizes: dict[int, int] = {
        int(r["bundle_id"]): int(r.get("catalog_size") or 0) for r in todo
    }
    work_queue = PriorityWorkQueue(maxsize=256)
    todo_iter = iter(todo)

    def _fill_queue() -> None:
        while work_queue.maxsize == 0 or len(work_queue) < work_queue.maxsize:
            try:
                r = next(todo_iter)
            except StopIteration:
                break
            task = (int(r["bundle_id"]), r["abs_path"], int(r["local_file_id"]))
            if not work_queue.push(task, priority):
                break

    _fill_queue()

    use_rust = False
    rust_client = None
    effective_workers = 1
    if backend in ("auto", "rust"):
        from . import rust_meta

        exe = rust_meta.find_meta_binary(rust_bin)
        if exe is not None:
            use_rust = True
            effective_workers = plan_workers(
                free_bytes=resolved_budget,
                per_worker=RUST_META_PER_WORKER,
                override=workers,
                mode=mode,
                current_rss=current_rss_bytes(),
            )
            rust_client = rust_meta.RustMetaPool(exe, workers=effective_workers)
        elif backend == "rust":
            raise RuntimeError(
                "Rust metadata reader binary (hbr-unity-meta) not found; "
                "build rust/ with 'cargo build --release' or pass --backend unitypy"
            )

    processed_since_start = 0

    def _maybe_sample_rss(per_worker_bytes: int) -> None:
        nonlocal effective_workers
        if processed_since_start > 0 and (processed_since_start % _RSS_SAMPLE_EVERY) == 0:
            effective_workers = plan_workers(
                free_bytes=resolved_budget,
                per_worker=per_worker_bytes,
                override=workers,
                mode=mode,
                current_rss=current_rss_bytes(),
            )

    def _handle_result(
        bid: int,
        lf_id: int | None,
        abs_path: str,
        scan: BundleL1Scan | None,
        err_code: str | None,
        err_msg: str | None,
        nbytes: int,
        *,
        mark_load_failed_override: bool | None = None,
    ) -> None:
        nonlocal processed_since_start
        prog.bytes_read += nbytes
        prog.pending = max(0, prog.pending - 1)
        if err_code is None and scan is not None:
            verified_digest: bytes | None = None
            expected_size = catalog_sizes.get(bid, 0)
            if expected_size > 0 and nbytes != expected_size:
                verified_digest = _sha256_file_bytes(pathlib.Path(abs_path))
            db.commit_l1_scan(
                bid,
                scan,
                verified_digest=verified_digest,
                local_file_id=lf_id,
            )
            prog.scanned += 1
        elif err_code == "file_changed":
            # File was updated mid-read by Steam/game: leave pending for retry
            with db.con:
                db.con.execute(
                    "UPDATE bundle SET status = ? WHERE id = ?",
                    (BUNDLE_STATUS_STALE, bid),
                )
            prog.skipped += 1
        else:
            if mark_load_failed_override is not None:
                mark_lf = mark_load_failed_override
            else:
                mark_lf = err_code not in ("file_missing", *_TRANSIENT_WORKER_ERRORS)
            db.record_bundle_failure(
                bid,
                stage="L1",
                error_code=err_code or "scan_error",
                message=err_msg or "unknown L1 scan failure",
                mark_load_failed=mark_lf,
                version_id=vid,
            )
            prog.failed += 1
        processed_since_start += 1
        prog.elapsed_sec = time.perf_counter() - t0
        if on_progress:
            on_progress(prog)

    try:
        if use_rust and rust_client is not None:
            with rust_client:
                while True:
                    if _should_stop():
                        break
                    _fill_queue()
                    cur_w = max(1, min(rust_client.workers, effective_workers))
                    chunk_size = min(max(16, cur_w * 8), work_queue.maxsize or 256)
                    chunk: list[tuple[int, str, int]] = []
                    for _ in range(chunk_size):
                        item = work_queue.pop()
                        if item is None:
                            break
                        chunk.append(item)  # type: ignore[arg-type]
                    if not chunk:
                        break
                    stamps = {bid: _file_stamp(pathlib.Path(ap)) for bid, ap, _ in chunk}
                    for bid, ap, lf_id in chunk:
                        db.mark_bundle_indexing(bid)
                    results = rust_client.scan_batch([ap for _, ap, _ in chunk])
                    for (bid, ap, lf_id), rres in zip(chunk, results):
                        before = stamps.get(bid)
                        nbytes = before[0] if before else 0
                        after = _file_stamp(pathlib.Path(ap))
                        if before is None:
                            _handle_result(bid, lf_id, ap, None, "file_missing", f"file not found: {ap}", 0)
                            _maybe_sample_rss(RUST_META_PER_WORKER)
                            continue
                        if after != before:
                            _handle_result(bid, lf_id, ap, None, "file_changed", "file mutated during Rust scan", nbytes)
                            _maybe_sample_rss(RUST_META_PER_WORKER)
                            continue
                        if rres.status == "ok" and rres.scan is not None:
                            _handle_result(bid, lf_id, ap, rres.scan, None, None, nbytes)
                        elif rres.transient or rres.error_code in _TRANSIENT_WORKER_ERRORS:
                            # Transient Rust worker crash/EOF: check BEFORE generic `unsupported`
                            # and never corrupt availability to load_failed.
                            if backend == "auto":
                                _, _, _, up_scan, up_code, up_msg, up_bytes = _scan_worker_unitypy((bid, ap, lf_id))
                                if up_code is None and up_scan is not None:
                                    _handle_result(bid, lf_id, ap, up_scan, None, None, up_bytes)
                                else:
                                    _handle_result(
                                        bid,
                                        lf_id,
                                        ap,
                                        None,
                                        up_code or rres.error_code,
                                        up_msg or rres.message,
                                        up_bytes,
                                        mark_load_failed_override=False,
                                    )
                            else:
                                _handle_result(
                                    bid,
                                    lf_id,
                                    ap,
                                    None,
                                    rres.error_code,
                                    rres.message,
                                    nbytes,
                                    mark_load_failed_override=False,
                                )
                        elif rres.status == "unsupported":
                            # Explicit fallback to UnityPy on unsupported format variant (02 §6)
                            _, _, _, up_scan, up_code, up_msg, up_bytes = _scan_worker_unitypy((bid, ap, lf_id))
                            _handle_result(bid, lf_id, ap, up_scan, up_code, up_msg, up_bytes)
                        else:
                            _handle_result(bid, lf_id, ap, None, rres.error_code or "rust_error", rres.message, nbytes)
                        _maybe_sample_rss(RUST_META_PER_WORKER)
            return prog

        # UnityPy backend (serial or bounded ProcessPoolExecutor)
        n_workers = plan_workers(
            free_bytes=resolved_budget,
            override=workers,
            mode=mode,
            current_rss=current_rss_bytes(),
        )
        effective_workers = n_workers
        if n_workers <= 1 or len(todo) <= 1:
            while True:
                if _should_stop():
                    break
                _fill_queue()
                t = work_queue.pop()
                if t is None:
                    break
                db.mark_bundle_indexing(t[0])  # type: ignore[index]
                bid, lf_id, ap, scan, ec, em, nb = _scan_worker_unitypy(t)  # type: ignore[arg-type]
                _handle_result(bid, lf_id, ap, scan, ec, em, nb)
                _maybe_sample_rss(DEFAULT_PER_WORKER)
        else:
            with cf.ProcessPoolExecutor(max_workers=n_workers) as ex:
                inflight: set[cf.Future] = set()
                exhausted = False

                def _refill() -> None:
                    nonlocal exhausted
                    max_inflight = max(1, min(n_workers, effective_workers) * 2)
                    while not exhausted and len(inflight) < max_inflight:
                        if _should_stop():
                            exhausted = True
                            break
                        _fill_queue()
                        item = work_queue.pop()
                        if item is None:
                            exhausted = True
                            break
                        db.mark_bundle_indexing(item[0])  # type: ignore[index]
                        inflight.add(ex.submit(_scan_worker_unitypy, item))  # type: ignore[arg-type]

                _refill()
                while inflight:
                    done, inflight = cf.wait(inflight, return_when=cf.FIRST_COMPLETED)
                    for fut in done:
                        bid, lf_id, ap, scan, ec, em, nb = fut.result()
                        _handle_result(bid, lf_id, ap, scan, ec, em, nb)
                        _maybe_sample_rss(DEFAULT_PER_WORKER)
                    if not exhausted and not _should_stop():
                        _refill()
    finally:
        # Ensure any unconsumed 'indexing' rows return cleanly to 'pending' on pause/cancel
        db.recover_interrupted_indexing()
        prog.elapsed_sec = time.perf_counter() - t0
    return prog


def ensure_l1_for_bundles(
    db: AssetIndexDB,
    bundle_files: Iterable[str],
    *,
    version_id: int | None = None,
    backend: str = "auto",
    rust_bin: str | pathlib.Path | None = None,
) -> IndexProgress:
    """On-demand high-priority L1 scan for specific catalog bundle filenames (02 §3, §7)."""
    vid = version_id if version_id is not None else db.latest_version_id()
    names = list(dict.fromkeys(bundle_files))
    if not names or vid is None:
        return IndexProgress(stage="L1:on_demand", total=0)
    qs = ",".join("?" * len(names))
    rows = db.con.execute(
        f"""
        SELECT vb.bundle_id
        FROM version_bundle vb
        JOIN bundle b ON b.id = vb.bundle_id
        WHERE vb.version_id = ? AND vb.bundle_file IN ({qs})
          AND b.status != ?
        """,
        [vid, *names, BUNDLE_STATUS_INDEXED],
    ).fetchall()
    bids = [int(r["bundle_id"]) for r in rows]
    if not bids:
        return IndexProgress(stage="L1:on_demand", total=0)
    return scan_l1_bundles(
        db,
        version_id=vid,
        bundle_ids=bids,
        backend=backend,
        workers=1 if len(bids) <= 2 else None,
        priority=PRIORITY_USER_BROWSE,
        rust_bin=rust_bin,
    )
