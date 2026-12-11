//! Normalized SQLite L0/L1/L2 asset index engine in Rust.
//!
//! Shares the exact SQLite schema v2 as `hbrip/index_db.py` so Python and Rust
//! tooling operate over the same database seamlessly.

pub mod lock;
pub mod schema;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use hbr_asset_types::{
    utc_now_iso, AssetError, AssetMetadata, AssetPage, AssetQuery, AssetRef,
    AssetResult, AssetSummary, Availability, CatalogSource, ContentVersion, DependencyStatus,
    IndexCoverage, MissingDependency, ObjectMetaSummary, QueryKind, SortOrder,
};
use hbr_catalog::{
    sound_file_hash_name, BundleResolutionReport, Catalog, EffectiveCatalogSelection,
};
use hbr_media::{inspect_media_file, CriKind};
use hbr_unity_meta::{scan_bundle, BundleScanOutput};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::lock::SingleWriterLock;
use crate::schema::{
    class_id_to_name, class_name_to_id, L0_PARSER_REVISION, L1_PARSER_REVISION, L2_PARSER_REVISION,
    SCHEMA_SQL, SCHEMA_VERSION, STANDARD_UNITY_CLASSES,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct L0IngestSummary {
    pub version_id: i64,
    #[serde(default)]
    pub existing_version: bool,
    pub catalog_source: String,
    pub catalog_digest: String,
    pub asset_hash: Option<String>,
    pub asset_version: Option<String>,
    pub possibly_stale: bool,
    #[serde(default)]
    pub routing_mode: String,
    #[serde(default)]
    pub local_assets_count: usize,
    #[serde(default)]
    pub discrepancy_count: usize,
    #[serde(default)]
    pub matched_sound_files: usize,
    pub total_bundles: usize,
    pub new_bundles: usize,
    pub reused_indexed_bundles: usize,
    pub addresses_count: usize,
    pub dependencies_count: usize,
    pub availability_counts: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct L1ScanSummary {
    pub scanned: usize,
    #[serde(default)]
    pub fallback_scanned: usize,
    pub skipped_already_indexed: usize,
    #[serde(default)]
    pub skipped_mutated: usize,
    pub failed: usize,
    pub unsupported: usize,
    pub pending_remaining: usize,
    pub cancelled: bool,
    #[serde(default)]
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexStatusReport {
    pub schema_version: u32,
    pub version_id: Option<i64>,
    pub version: Option<ContentVersion>,
    pub address_count: u64,
    pub bundle_count: u64,
    pub object_count: u64,
    pub media_file_count: u64,
    pub error_count: u64,
    pub derived_cache_bytes: u64,
    pub bundles_by_status: BTreeMap<String, u64>,
    pub bundles_by_availability: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleL1DiffSummary {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub containers_added: Vec<String>,
    #[serde(default)]
    pub containers_removed: Vec<String>,
    #[serde(default)]
    pub containers_kept: usize,
    #[serde(default)]
    pub class_count_deltas: BTreeMap<String, i64>,
    pub unkeyed_objects_match_status: String,
    pub unkeyed_from_count: usize,
    pub unkeyed_to_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionDiffReport {
    pub from_version: ContentVersion,
    pub to_version: ContentVersion,
    pub bundles_added: Vec<String>,
    pub bundles_removed: Vec<String>,
    pub bundles_changed: Vec<String>,
    pub bundles_unchanged: usize,
    pub addresses_added: usize,
    pub addresses_removed: usize,
    pub addresses_changed: usize,
    #[serde(default)]
    pub dependencies_added: usize,
    #[serde(default)]
    pub dependencies_removed: usize,
    pub sample_addresses_added: Vec<String>,
    pub sample_addresses_removed: Vec<String>,
    pub sample_addresses_changed: Vec<String>,
    #[serde(default)]
    pub sample_dependencies_added: Vec<(String, String)>,
    #[serde(default)]
    pub sample_dependencies_removed: Vec<(String, String)>,
    #[serde(default)]
    pub bundle_l1_diffs: BTreeMap<String, BundleL1DiffSummary>,
}

#[derive(Debug, Clone)]
pub struct ResolvedClosure {
    pub version_id: i64,
    pub asset_version: Option<String>,
    pub channel: String,
    pub target_bundle_file: String,
    pub target_local_path: Option<PathBuf>,
    pub target_availability: Availability,
    pub dependencies: Vec<DependencyStatus>,
    pub missing: Vec<MissingDependency>,
    pub all_local_paths: Vec<PathBuf>,
    pub dep_fingerprint: String,
}

pub struct AssetIndexDb {
    path: PathBuf,
    conn: Connection,
    read_only: bool,
    _writer_lock: Option<SingleWriterLock>,
}

fn map_sql_err(e: rusqlite::Error) -> AssetError {
    AssetError::internal(format!("sqlite error: {e}"))
}

impl AssetIndexDb {
    pub fn open_rw(path: impl AsRef<Path>) -> AssetResult<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let writer_lock = SingleWriterLock::acquire(&path, Duration::from_secs(10))?;
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(map_sql_err)?;
        conn.busy_timeout(Duration::from_secs(10))
            .map_err(map_sql_err)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-65536;",
        )
        .map_err(map_sql_err)?;

        Self::verify_or_init_schema(&conn)?;
        // Crash recovery: reset any bundle left in 'indexing' to 'pending'.
        conn.execute(
            "UPDATE bundle SET status = 'pending' WHERE status = 'indexing'",
            [],
        )
        .map_err(map_sql_err)?;

        Ok(Self {
            path,
            conn,
            read_only: false,
            _writer_lock: Some(writer_lock),
        })
    }

    pub fn open_ro(path: impl AsRef<Path>) -> AssetResult<Self> {
        let path = path.as_ref().to_path_buf();
        if !path.is_file() {
            return Err(AssetError::not_found(format!(
                "index database not found: {}",
                path.display()
            )));
        }
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(map_sql_err)?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(map_sql_err)?;
        Self::check_schema_version_ro(&conn)?;
        Ok(Self {
            path,
            conn,
            read_only: true,
            _writer_lock: None,
        })
    }

    fn check_schema_version_ro(conn: &Connection) -> AssetResult<()> {
        let val: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        if let Some(v) = val {
            let parsed = v.parse::<u32>().unwrap_or(0);
            if parsed != SCHEMA_VERSION {
                return Err(AssetError::protocol_mismatch(format!(
                    "incompatible index schema_version {parsed} (expected {SCHEMA_VERSION})"
                )));
            }
        }
        Ok(())
    }

    fn verify_or_init_schema(conn: &Connection) -> AssetResult<()> {
        let has_meta: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
                [],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        if has_meta {
            Self::check_schema_version_ro(conn)?;
        }
        conn.execute_batch(SCHEMA_SQL).map_err(map_sql_err)?;
        Self::migrate_catalog_snapshot_columns(conn)?;
        let now = utc_now_iso();
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )
        .map_err(map_sql_err)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('l0_parser_revision', ?1)",
            params![L0_PARSER_REVISION.to_string()],
        )
        .map_err(map_sql_err)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('l1_parser_revision', ?1)",
            params![L1_PARSER_REVISION.to_string()],
        )
        .map_err(map_sql_err)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('l2_parser_revision', ?1)",
            params![L2_PARSER_REVISION.to_string()],
        )
        .map_err(map_sql_err)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('created_at', ?1)",
            params![now],
        )
        .map_err(map_sql_err)?;
        {
            let mut ins_type = conn
                .prepare("INSERT OR IGNORE INTO type_dict(name, class_id) VALUES(?1, ?2)")
                .map_err(map_sql_err)?;
            for &(cid, name) in STANDARD_UNITY_CLASSES {
                ins_type.execute(params![name, cid]).map_err(map_sql_err)?;
            }
        }
        Ok(())
    }

    fn migrate_catalog_snapshot_columns(conn: &Connection) -> AssetResult<()> {
        let mut cols = HashSet::new();
        {
            let mut stmt = conn
                .prepare("PRAGMA table_info(catalog_snapshot)")
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(map_sql_err)?;
            for item in rows {
                cols.insert(item.map_err(map_sql_err)?);
            }
        }
        if cols.is_empty() {
            return Ok(());
        }
        if cols.contains("compressed_bytes") && !cols.contains("raw_blob") {
            conn.execute_batch(
                "ALTER TABLE catalog_snapshot RENAME TO catalog_snapshot_legacy;
                 CREATE TABLE catalog_snapshot (
                     version_id INTEGER PRIMARY KEY REFERENCES version(id) ON DELETE CASCADE,
                     catalog_digest TEXT NOT NULL,
                     compression TEXT NOT NULL DEFAULT 'zlib',
                     raw_size INTEGER,
                     raw_blob BLOB NOT NULL,
                     created_at TEXT NOT NULL
                 );
                 INSERT INTO catalog_snapshot(version_id, catalog_digest, compression, raw_size, raw_blob, created_at)
                 SELECT version_id, catalog_digest, 'zlib', raw_size, compressed_bytes, created_at
                 FROM catalog_snapshot_legacy;
                 DROP TABLE catalog_snapshot_legacy;",
            )
            .map_err(map_sql_err)?;
        } else if !cols.contains("raw_size") {
            conn.execute(
                "ALTER TABLE catalog_snapshot ADD COLUMN raw_size INTEGER",
                [],
            )
            .map_err(map_sql_err)?;
        }
        Ok(())
    }

    /// Load and decompress a stored `catalog_snapshot` blob written by either Rust or Python.
    pub fn load_catalog_snapshot(&self, version_id: i64) -> AssetResult<Option<Vec<u8>>> {
        let row: Option<(String, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT compression, raw_blob FROM catalog_snapshot WHERE version_id = ?1",
                params![version_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err)?;
        let Some((comp, blob)) = row else {
            return Ok(None);
        };
        match comp.as_str() {
            "zlib" => {
                let mut dec = ZlibDecoder::new(&blob[..]);
                let mut out = Vec::new();
                dec.read_to_end(&mut out).map_err(|e| {
                    AssetError::integrity(format!("corrupt zlib catalog_snapshot: {e}"))
                })?;
                Ok(Some(out))
            }
            "none" => Ok(Some(blob)),
            other => Err(AssetError::unsupported(format!(
                "unsupported catalog_snapshot compression '{other}'"
            ))),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn ensure_writable(&self) -> AssetResult<()> {
        if self.read_only {
            return Err(AssetError::invalid_argument(
                "database opened in read-only mode",
            ));
        }
        Ok(())
    }

    pub fn latest_version_id(&self) -> AssetResult<Option<i64>> {
        self.conn
            .query_row("SELECT MAX(id) FROM version", [], |r| r.get(0))
            .map_err(map_sql_err)
    }

    pub fn get_version(&self, version_id: i64) -> AssetResult<Option<ContentVersion>> {
        self.conn
            .query_row(
                "SELECT id, source, asset_hash, asset_version, catalog_source, catalog_digest,
                        build_id, possibly_stale, stale_reason, locator_id, build_result_hash, created_at
                 FROM version WHERE id = ?1",
                params![version_id],
                |r| {
                    let cs_str: String = r.get(4)?;
                    Ok(ContentVersion {
                        version_id: r.get(0)?,
                        source: r.get(1)?,
                        asset_hash: r.get(2)?,
                        asset_version: r.get(3)?,
                        catalog_source: CatalogSource::parse(&cs_str)
                            .unwrap_or(CatalogSource::Installed),
                        catalog_digest: r.get(5)?,
                        build_id: r.get(6)?,
                        possibly_stale: r.get::<_, i64>(7)? != 0,
                        stale_reason: r.get(8)?,
                        locator_id: r.get(9)?,
                        build_result_hash: r.get(10)?,
                        created_at: r.get(11)?,
                    })
                },
            )
            .optional()
            .map_err(map_sql_err)
    }

    pub fn list_versions(&self) -> AssetResult<Vec<ContentVersion>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, source, asset_hash, asset_version, catalog_source, catalog_digest,
                        build_id, possibly_stale, stale_reason, locator_id, build_result_hash, created_at
                 FROM version ORDER BY id DESC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                let cs_str: String = r.get(4)?;
                Ok(ContentVersion {
                    version_id: r.get(0)?,
                    source: r.get(1)?,
                    asset_hash: r.get(2)?,
                    asset_version: r.get(3)?,
                    catalog_source: CatalogSource::parse(&cs_str)
                        .unwrap_or(CatalogSource::Installed),
                    catalog_digest: r.get(5)?,
                    build_id: r.get(6)?,
                    possibly_stale: r.get::<_, i64>(7)? != 0,
                    stale_reason: r.get(8)?,
                    locator_id: r.get(9)?,
                    build_result_hash: r.get(10)?,
                    created_at: r.get(11)?,
                })
            })
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(map_sql_err)?);
        }
        Ok(out)
    }

    /// Transactional, idempotent L0 ingestion directly from a parsed Rust `Catalog`.
    ///
    /// Reuses an existing `version` row when `(source, catalog_digest, catalog_source, asset_hash)`
    /// already exists (updating bundle availability and local paths without duplicating version or
    /// `asset_address` rows), matching Python `AssetIndexDB.ingest_l0`.
    pub fn ingest_l0(
        &mut self,
        cat: &Catalog,
        selection: &EffectiveCatalogSelection,
        resolution: &BundleResolutionReport,
        installation_id: &str,
        raw_catalog_bytes: Option<&[u8]>,
    ) -> AssetResult<L0IngestSummary> {
        self.ensure_writable()?;
        let now = utc_now_iso();

        let existing_ver: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM version
                 WHERE source = ?1 AND catalog_digest = ?2 AND catalog_source = ?3
                   AND COALESCE(asset_hash, '') = COALESCE(?4, '')
                 ORDER BY id DESC LIMIT 1",
                params![
                    selection.channel,
                    selection.catalog_digest,
                    selection.catalog_source.as_str(),
                    selection.asset_hash,
                ],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;

        let prior_addr_total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM asset_address", [], |r| r.get(0))
            .map_err(map_sql_err)?;

        let tx = self.conn.transaction().map_err(map_sql_err)?;

        let version_id = if let Some(vid) = existing_ver {
            tx.execute(
                "UPDATE version
                 SET asset_version = COALESCE(?1, asset_version),
                     build_id = COALESCE(?2, build_id),
                     possibly_stale = ?3,
                     stale_reason = ?4
                 WHERE id = ?5",
                params![
                    selection.asset_version,
                    selection.build_id,
                    if selection.possibly_stale { 1i64 } else { 0i64 },
                    selection.stale_reason,
                    vid,
                ],
            )
            .map_err(map_sql_err)?;
            vid
        } else {
            tx.execute(
                "INSERT INTO version(source, asset_hash, asset_version, catalog_source, catalog_digest,
                                     build_id, possibly_stale, stale_reason, locator_id, build_result_hash, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    selection.channel,
                    selection.asset_hash,
                    selection.asset_version,
                    selection.catalog_source.as_str(),
                    selection.catalog_digest,
                    selection.build_id,
                    if selection.possibly_stale { 1i64 } else { 0i64 },
                    selection.stale_reason,
                    cat.locator_id,
                    cat.build_result_hash,
                    now,
                ],
            )
            .map_err(map_sql_err)?;
            tx.last_insert_rowid()
        };

        if let Some(raw) = raw_catalog_bytes {
            let has_snap: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM catalog_snapshot WHERE version_id = ?1)",
                    params![version_id],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            if !has_snap {
                let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
                let _ = enc.write_all(raw);
                if let Ok(compressed) = enc.finish() {
                    tx.execute(
                        "INSERT OR REPLACE INTO catalog_snapshot(version_id, catalog_digest, compression, raw_size, raw_blob, created_at)
                         VALUES(?1, ?2, 'zlib', ?3, ?4, ?5)",
                        params![
                            version_id,
                            selection.catalog_digest,
                            raw.len() as i64,
                            compressed,
                            now
                        ],
                    )
                    .map_err(map_sql_err)?;
                }
            }
        }

        // Preload existing bundles in a single scan instead of 33k point queries
        let mut existing_bundles: HashMap<Vec<u8>, (i64, String, i64)> = HashMap::new();
        {
            let mut stmt = tx
                .prepare("SELECT id, identity, status, parser_revision FROM bundle")
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
                .map_err(map_sql_err)?;
            for item in rows {
                let (id, ident, st, rev) = item.map_err(map_sql_err)?;
                existing_bundles.insert(ident, (id, st, rev));
            }
        }

        let mut bundle_ids: HashMap<String, i64> = HashMap::with_capacity(resolution.bundles.len());
        let mut new_bundles = 0usize;
        let mut reused_indexed_bundles = 0usize;

        {
            let mut ins_bundle = tx
                .prepare(
                    "INSERT INTO bundle(identity, bundle_name, content_hash, size, crc, parser_revision, status, updated_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6, ?7)",
                )
                .map_err(map_sql_err)?;
            let mut upd_bundle_status = tx
                .prepare("UPDATE bundle SET status = ?1, updated_at = ?2 WHERE id = ?3")
                .map_err(map_sql_err)?;
            let mut ins_vb = tx
                .prepare(
                    "INSERT INTO version_bundle(version_id, bundle_id, logical_name, bundle_file, internal_id, availability, listed_local)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(version_id, bundle_id) DO UPDATE SET
                        logical_name = excluded.logical_name,
                        bundle_file = excluded.bundle_file,
                        internal_id = excluded.internal_id,
                        availability = CASE
                            WHEN version_bundle.availability = 'load_failed' AND excluded.availability IN ('installed','cached','fetched')
                            THEN 'load_failed'
                            ELSE excluded.availability
                        END,
                        listed_local = excluded.listed_local",
                )
                .map_err(map_sql_err)?;
            let mut ins_lf = tx
                .prepare(
                    "INSERT INTO local_file(installation_id, bundle_id, source, relative_path, abs_path, size, mtime_ns)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(installation_id, bundle_id, source) DO UPDATE SET
                        relative_path = excluded.relative_path,
                        abs_path = excluded.abs_path,
                        size = excluded.size,
                        mtime_ns = excluded.mtime_ns",
                )
                .map_err(map_sql_err)?;

            for (bfile, rec) in &resolution.bundles {
                let is_local = rec.availability.is_locally_readable();
                let bid = if let Some((id, status, prev)) =
                    existing_bundles.get(&rec.identity[..]).cloned()
                {
                    if status == "indexed" && prev == L1_PARSER_REVISION {
                        reused_indexed_bundles += 1;
                    } else if status == "indexed" && prev != L1_PARSER_REVISION {
                        upd_bundle_status
                            .execute(params!["stale", now, id])
                            .map_err(map_sql_err)?;
                    } else if status == "unavailable" && is_local {
                        upd_bundle_status
                            .execute(params!["pending", now, id])
                            .map_err(map_sql_err)?;
                    }
                    id
                } else {
                    new_bundles += 1;
                    let init_status = if is_local { "pending" } else { "unavailable" };
                    ins_bundle
                        .execute(params![
                            &rec.identity[..],
                            rec.logical_name,
                            rec.catalog_hash,
                            rec.catalog_size as i64,
                            rec.catalog_crc as i64,
                            init_status,
                            now,
                        ])
                        .map_err(map_sql_err)?;
                    let id = tx.last_insert_rowid();
                    existing_bundles.insert(rec.identity.to_vec(), (id, init_status.to_string(), 0));
                    id
                };
                bundle_ids.insert(bfile.clone(), bid);

                let listed = rec.listed_local.map(|b| if b { 1i64 } else { 0i64 });
                ins_vb
                    .execute(params![
                        version_id,
                        bid,
                        rec.logical_name,
                        rec.bundle_file,
                        rec.internal_id,
                        rec.availability.as_str(),
                        listed,
                    ])
                    .map_err(map_sql_err)?;

                if let (Some(sk), Some(lp)) = (&rec.source_kind, &rec.local_path) {
                    let rel = rec
                        .relative_path
                        .as_deref()
                        .unwrap_or(&rec.bundle_file);
                    ins_lf
                        .execute(params![
                            installation_id,
                            bid,
                            sk,
                            rel,
                            lp.to_string_lossy().as_ref(),
                            rec.file_size.map(|s| s as i64),
                            rec.mtime_ns,
                        ])
                        .map_err(map_sql_err)?;
                }
            }
        }

        let existing_ver_addrs: i64 = if existing_ver.is_some() {
            tx.query_row(
                "SELECT COUNT(*) FROM asset_address WHERE version_id = ?1",
                params![version_id],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?
        } else {
            0
        };

        let (addresses_count, dependencies_count) = if existing_ver.is_some() && existing_ver_addrs > 0 {
            let dep_cnt: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM dependency WHERE version_id = ?1",
                    params![version_id],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            (existing_ver_addrs.max(0) as usize, dep_cnt.max(0) as usize)
        } else {
            let (addrs, deps) = cat.extract_addresses_and_deps();

            // Per 02 §5: on initial bulk L0 ingest into an empty table, stage rows first
            // and build secondary B-tree indexes afterwards; keep indexes online for incremental versions.
            let stage_addr_indexes = prior_addr_total == 0;
            if stage_addr_indexes {
                tx.execute_batch(
                    "DROP INDEX IF EXISTS idx_asset_address_ver_key;
                     DROP INDEX IF EXISTS idx_asset_address_ver_iid;
                     DROP INDEX IF EXISTS idx_asset_address_ver_owner;
                     DROP INDEX IF EXISTS idx_asset_address_ver_type;
                     DROP INDEX IF EXISTS idx_asset_address_vkey;
                     DROP INDEX IF EXISTS idx_asset_address_vowner;
                     DROP INDEX IF EXISTS idx_asset_address_vtype;",
                )
                .map_err(map_sql_err)?;
            }

            let mut type_cache: HashMap<String, i64> = HashMap::new();
            {
                let mut stmt = tx
                    .prepare("SELECT name, id FROM type_dict")
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                    .map_err(map_sql_err)?;
                for item in rows {
                    let (n, id) = item.map_err(map_sql_err)?;
                    type_cache.insert(n, id);
                }
            }

            {
                let mut ins_type = tx
                    .prepare("INSERT OR IGNORE INTO type_dict(name, class_id) VALUES(?1, ?2)")
                    .map_err(map_sql_err)?;
                let mut get_type = tx
                    .prepare("SELECT id FROM type_dict WHERE name = ?1")
                    .map_err(map_sql_err)?;
                let mut ins_addr = tx
                    .prepare(
                        "INSERT INTO asset_address(version_id, key, internal_id, type_id, owner_bundle_id, location_ordinal)
                         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                    )
                    .map_err(map_sql_err)?;

                for a in &addrs {
                    let type_id = if let Some(tn) = &a.type_name {
                        if let Some(&id) = type_cache.get(tn) {
                            Some(id)
                        } else {
                            let short = tn.rsplit('.').next().unwrap_or(tn.as_str());
                            let cid = class_name_to_id(short);
                            ins_type.execute(params![tn, cid]).map_err(map_sql_err)?;
                            let id: i64 = get_type
                                .query_row(params![tn], |r| r.get(0))
                                .map_err(map_sql_err)?;
                            type_cache.insert(tn.clone(), id);
                            Some(id)
                        }
                    } else {
                        None
                    };
                    let owner_bid = a
                        .owner_bundle
                        .as_deref()
                        .and_then(|bf| bundle_ids.get(bf).copied());
                    ins_addr
                        .execute(params![
                            version_id,
                            a.key,
                            a.internal_id,
                            type_id,
                            owner_bid,
                            a.location_ordinal as i64,
                        ])
                        .map_err(map_sql_err)?;
                }
            }

            if stage_addr_indexes {
                tx.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_asset_address_ver_key ON asset_address(version_id, key, id);
                     CREATE INDEX IF NOT EXISTS idx_asset_address_ver_iid ON asset_address(version_id, internal_id);
                     CREATE INDEX IF NOT EXISTS idx_asset_address_ver_owner ON asset_address(version_id, owner_bundle_id);
                     CREATE INDEX IF NOT EXISTS idx_asset_address_ver_type ON asset_address(version_id, type_id, id);",
                )
                .map_err(map_sql_err)?;
            }

            let mut dep_cnt = 0usize;
            {
                let mut ins_dep = tx
                    .prepare(
                        "INSERT OR IGNORE INTO dependency(version_id, owner_bundle_id, dep_bundle_id)
                         VALUES(?1, ?2, ?3)",
                    )
                    .map_err(map_sql_err)?;
                for (owner, dep_set) in &deps {
                    let Some(&obid) = bundle_ids.get(owner) else {
                        continue;
                    };
                    for d in dep_set {
                        let Some(&dbid) = bundle_ids.get(d) else {
                            continue;
                        };
                        ins_dep
                            .execute(params![version_id, obid, dbid])
                            .map_err(map_sql_err)?;
                        dep_cnt += 1;
                    }
                }
            }
            (addrs.len(), dep_cnt)
        };

        tx.commit().map_err(map_sql_err)?;

        let matched_sound_files = resolution
            .discrepancies
            .iter()
            .filter(|d| d.has_sound_file)
            .count();

        Ok(L0IngestSummary {
            version_id,
            existing_version: existing_ver.is_some(),
            catalog_source: selection.catalog_source.as_str().to_string(),
            catalog_digest: selection.catalog_digest.clone(),
            asset_hash: selection.asset_hash.clone(),
            asset_version: selection.asset_version.clone(),
            possibly_stale: selection.possibly_stale,
            routing_mode: resolution.routing_mode.clone(),
            local_assets_count: resolution.local_assets.files.len(),
            discrepancy_count: resolution.discrepancies.len(),
            matched_sound_files,
            total_bundles: resolution.bundles.len(),
            new_bundles,
            reused_indexed_bundles,
            addresses_count,
            dependencies_count,
            availability_counts: resolution.counts_by_availability.clone(),
        })
    }

    /// Record a bundle that was verified and saved to hbrip's fetched cache (§4.1).
    pub fn record_fetched_bundle(
        &mut self,
        version_id: i64,
        installation_id: &str,
        bundle_file: &str,
        fetched_path: &Path,
        file_size: u64,
    ) -> AssetResult<()> {
        self.ensure_writable()?;
        let bid: Option<i64> = self
            .conn
            .query_row(
                "SELECT bundle_id FROM version_bundle WHERE version_id = ?1 AND bundle_file = ?2",
                params![version_id, bundle_file],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        let Some(bid) = bid else {
            return Err(AssetError::not_found(format!(
                "bundle '{bundle_file}' not found in version {version_id}"
            )));
        };

        let mtime_ns = fs::metadata(fetched_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64);
        let rel = fetched_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| bundle_file.to_string());

        let tx = self.conn.transaction().map_err(map_sql_err)?;
        tx.execute(
            "INSERT INTO local_file(installation_id, bundle_id, source, relative_path, abs_path, size, mtime_ns)
             VALUES(?1, ?2, 'fetched', ?3, ?4, ?5, ?6)
             ON CONFLICT(installation_id, bundle_id, source) DO UPDATE SET
                relative_path = excluded.relative_path,
                abs_path = excluded.abs_path,
                size = excluded.size,
                mtime_ns = excluded.mtime_ns",
            params![
                installation_id,
                bid,
                rel,
                fetched_path.to_string_lossy().as_ref(),
                file_size as i64,
                mtime_ns,
            ],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE version_bundle SET availability = 'fetched'
             WHERE version_id = ?1 AND bundle_id = ?2",
            params![version_id, bid],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE bundle SET status = CASE WHEN status = 'unavailable' THEN 'pending' ELSE status END,
                               updated_at = ?1
             WHERE id = ?2",
            params![utc_now_iso(), bid],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    /// Write L1 metadata from `hbr-unity-meta` for a single bundle atomically.
    pub fn store_l1_scan(&mut self, bundle_id: i64, scan: &BundleScanOutput) -> AssetResult<()> {
        self.ensure_writable()?;
        let now = utc_now_iso();
        let tx = self.conn.transaction().map_err(map_sql_err)?;
        tx.execute(
            "DELETE FROM serialized_file WHERE bundle_id = ?1",
            params![bundle_id],
        )
        .map_err(map_sql_err)?;

        for sf in &scan.serialized_files {
            tx.execute(
                "INSERT INTO serialized_file(bundle_id, internal_name, format_version, unity_version, target_platform)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![
                    bundle_id,
                    sf.internal_name,
                    sf.format_version as i64,
                    sf.unity_version,
                    sf.target_platform as i64,
                ],
            )
            .map_err(map_sql_err)?;
            let fid = tx.last_insert_rowid();

            {
                let mut ins_obj = tx
                    .prepare(
                        "INSERT OR REPLACE INTO object(file_id, path_id, class_id, byte_offset, byte_size)
                         VALUES(?1, ?2, ?3, ?4, ?5)",
                    )
                    .map_err(map_sql_err)?;
                for obj in &sf.objects {
                    let pid: i64 = obj.path_id.parse::<i64>().map_err(|e| {
                        AssetError::invalid_argument(format!(
                            "invalid object path_id '{}': {e}",
                            obj.path_id
                        ))
                    })?;
                    ins_obj
                        .execute(params![
                            fid,
                            pid,
                            obj.class_id,
                            obj.byte_offset as i64,
                            obj.byte_size as i64,
                        ])
                        .map_err(map_sql_err)?;
                }
            }
            {
                let mut ins_ext = tx
                    .prepare(
                        "INSERT OR REPLACE INTO external_ref(file_id, ref_index, cab, path, guid)
                         VALUES(?1, ?2, ?3, ?4, ?5)",
                    )
                    .map_err(map_sql_err)?;
                for ext in &sf.external_refs {
                    ins_ext
                        .execute(params![
                            fid,
                            ext.ref_index as i64,
                            ext.cab,
                            ext.path,
                            ext.guid,
                        ])
                        .map_err(map_sql_err)?;
                }
            }
            {
                let mut ins_cont = tx
                    .prepare(
                        "INSERT INTO container_mapping(file_id, container_path, target_file_ref, target_path_id)
                         VALUES(?1, ?2, ?3, ?4)",
                    )
                    .map_err(map_sql_err)?;
                for c in &sf.containers {
                    let target_pid: i64 = c.target_path_id.parse::<i64>().map_err(|e| {
                        AssetError::invalid_argument(format!(
                            "invalid container target_path_id '{}': {e}",
                            c.target_path_id
                        ))
                    })?;
                    ins_cont
                        .execute(params![
                            fid,
                            c.container_path,
                            c.target_file_ref,
                            target_pid,
                        ])
                        .map_err(map_sql_err)?;
                }
            }
        }

        tx.execute(
            "UPDATE bundle SET status = 'indexed', parser_revision = ?1, updated_at = ?2 WHERE id = ?3",
            params![L1_PARSER_REVISION, now, bundle_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "DELETE FROM index_error WHERE bundle_id = ?1 AND stage IN ('L1', 'l1')",
            params![bundle_id],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    pub fn record_l1_error(
        &mut self,
        bundle_id: i64,
        version_id: Option<i64>,
        error_code: &str,
        message: &str,
        mark_load_failed: bool,
    ) -> AssetResult<()> {
        self.ensure_writable()?;
        let now = utc_now_iso();
        let tx = self.conn.transaction().map_err(map_sql_err)?;
        tx.execute(
            "INSERT INTO index_error(bundle_id, stage, revision, error_code, message, attempts, last_error_at)
             VALUES(?1, 'L1', ?2, ?3, ?4, 1, ?5)
             ON CONFLICT(bundle_id, stage, revision) DO UPDATE SET
                error_code = excluded.error_code,
                message = excluded.message,
                attempts = index_error.attempts + 1,
                last_error_at = excluded.last_error_at",
            params![bundle_id, L1_PARSER_REVISION, error_code, message, now],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE bundle SET status = 'failed', updated_at = ?1 WHERE id = ?2",
            params![now, bundle_id],
        )
        .map_err(map_sql_err)?;
        if mark_load_failed {
            if let Some(vid) = version_id {
                tx.execute(
                    "UPDATE version_bundle SET availability = 'load_failed'
                     WHERE version_id = ?1 AND bundle_id = ?2",
                    params![vid, bundle_id],
                )
                .map_err(map_sql_err)?;
            }
        }
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    /// Scan pending locally-available bundles in-process using `hbr-unity-meta` (zero Python).
    pub fn scan_l1_pending(
        &mut self,
        version_id: Option<i64>,
        only_bundle_files: Option<&[String]>,
        limit: Option<usize>,
        cancel: Option<&AtomicBool>,
    ) -> AssetResult<L1ScanSummary> {
        self.scan_l1_pending_with_options(
            version_id,
            only_bundle_files,
            limit,
            1,
            cancel,
            None,
            None,
        )
    }

    /// Scan pending locally-available bundles with pre/post `(size, mtime_ns)` verification,
    /// bounded worker threads, pause/cancel boundaries, and optional `Unsupported` fallback
    /// (e.g., persistent UnityPy worker per 02 §4, §6, §7).
    pub fn scan_l1_pending_with_options(
        &mut self,
        version_id: Option<i64>,
        only_bundle_files: Option<&[String]>,
        limit: Option<usize>,
        workers: usize,
        cancel: Option<&AtomicBool>,
        pause: Option<&dyn Fn() -> bool>,
        mut fallback: Option<&mut dyn FnMut(&Path) -> AssetResult<BundleScanOutput>>,
    ) -> AssetResult<L1ScanSummary> {
        self.ensure_writable()?;
        let vid = match version_id {
            Some(v) => v,
            None => self
                .latest_version_id()?
                .ok_or_else(|| AssetError::index_incomplete("no catalog version ingested yet"))?,
        };

        let mut candidates: Vec<(i64, String, String)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT vb.bundle_id, vb.bundle_file,
                            (SELECT lf.abs_path FROM local_file lf
                             WHERE lf.bundle_id = vb.bundle_id
                             ORDER BY CASE lf.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                             LIMIT 1) AS abs_path,
                            b.status, b.parser_revision
                     FROM version_bundle vb
                     JOIN bundle b ON b.id = vb.bundle_id
                     WHERE vb.version_id = ?1
                       AND vb.availability IN ('installed', 'cached', 'fetched')
                     ORDER BY vb.bundle_id ASC",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![vid], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .map_err(map_sql_err)?;

            let filter_set: Option<HashSet<&str>> =
                only_bundle_files.map(|list| list.iter().map(String::as_str).collect());

            for row in rows {
                let (bid, bfile, abs_path, status, rev) = row.map_err(map_sql_err)?;
                if let Some(fset) = &filter_set {
                    if !fset.contains(bfile.as_str()) {
                        continue;
                    }
                }
                if status == "indexed" && rev == L1_PARSER_REVISION {
                    continue;
                }
                if let Some(p) = abs_path {
                    candidates.push((bid, bfile, p));
                }
            }
        }

        let mut summary = L1ScanSummary::default();
        let total_candidates = candidates.len();
        let take_n = limit.unwrap_or(total_candidates).min(total_candidates);
        candidates.truncate(take_n);

        let n_workers = workers.clamp(1, 16);
        let chunk_size = (n_workers * 8).max(8);

        for chunk in candidates.chunks(chunk_size) {
            if let Some(flag) = cancel {
                if flag.load(Ordering::Relaxed) {
                    summary.cancelled = true;
                    break;
                }
            }
            if let Some(should_pause) = pause {
                if should_pause() {
                    summary.paused = true;
                    break;
                }
            }

            {
                let tx = self.conn.transaction().map_err(map_sql_err)?;
                {
                    let mut st = tx
                        .prepare("UPDATE bundle SET status = 'indexing' WHERE id = ?1")
                        .map_err(map_sql_err)?;
                    for (bid, _, _) in chunk {
                        let _ = st.execute(params![bid]);
                    }
                }
                tx.commit().map_err(map_sql_err)?;
            }

            let raw_results: Vec<(
                i64,
                String,
                Option<(u64, i128)>,
                Option<std::result::Result<BundleScanOutput, hbr_unity_meta::error::MetaError>>,
                Option<(u64, i128)>,
            )> = if n_workers <= 1 || chunk.len() <= 1 {
                chunk
                    .iter()
                    .map(|(bid, _, abs_path)| {
                        let p = Path::new(abs_path);
                        let before = file_stamp(p);
                        if before.is_none() {
                            return (*bid, abs_path.clone(), None, None, None);
                        }
                        let res = scan_bundle(p);
                        let after = file_stamp(p);
                        (*bid, abs_path.clone(), before, Some(res), after)
                    })
                    .collect()
            } else {
                let next_idx = std::sync::atomic::AtomicUsize::new(0);
                let slots: Vec<Mutex<Option<(
                    i64,
                    String,
                    Option<(u64, i128)>,
                    Option<std::result::Result<BundleScanOutput, hbr_unity_meta::error::MetaError>>,
                    Option<(u64, i128)>,
                )>>> = (0..chunk.len()).map(|_| Mutex::new(None)).collect();
                std::thread::scope(|s| {
                    for _ in 0..n_workers.min(chunk.len()) {
                        s.spawn(|| loop {
                            if let Some(flag) = cancel {
                                if flag.load(Ordering::Relaxed) {
                                    break;
                                }
                            }
                            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            if idx >= chunk.len() {
                                break;
                            }
                            let (bid, _, abs_path) = &chunk[idx];
                            let p = Path::new(abs_path);
                            let before = file_stamp(p);
                            let item = if before.is_none() {
                                (*bid, abs_path.clone(), None, None, None)
                            } else {
                                let res = scan_bundle(p);
                                let after = file_stamp(p);
                                (*bid, abs_path.clone(), before, Some(res), after)
                            };
                            if let Ok(mut g) = slots[idx].lock() {
                                *g = Some(item);
                            }
                        });
                    }
                });
                slots
                    .into_iter()
                    .filter_map(|m| m.into_inner().ok().flatten())
                    .collect()
            };

            for (bid, abs_path, before, res_opt, after) in raw_results {
                let Some(before_stamp) = before else {
                    summary.failed += 1;
                    self.record_l1_error(
                        bid,
                        Some(vid),
                        "file_missing",
                        &format!("bundle file not found: {abs_path}"),
                        false,
                    )?;
                    continue;
                };
                if after != Some(before_stamp) {
                    // Concurrent modification during read (02 §4): mark stale for clean retry.
                    let _ = self.conn.execute(
                        "UPDATE bundle SET status = 'stale', updated_at = ?1 WHERE id = ?2",
                        params![utc_now_iso(), bid],
                    );
                    summary.skipped_mutated += 1;
                    continue;
                }
                let Some(res) = res_opt else {
                    continue;
                };
                match res {
                    Ok(out) => {
                        self.store_l1_scan(bid, &out)?;
                        summary.scanned += 1;
                    }
                    Err(err) => {
                        let is_unsupported = matches!(
                            err,
                            hbr_unity_meta::error::MetaError::Unsupported { .. }
                        );
                        if is_unsupported {
                            if let Some(fb) = fallback.as_deref_mut() {
                                let p = Path::new(&abs_path);
                                let fb_before = file_stamp(p);
                                let fb_res = fb(p);
                                let fb_after = file_stamp(p);
                                if fb_before.is_some() && fb_after != fb_before {
                                    let _ = self.conn.execute(
                                        "UPDATE bundle SET status = 'stale', updated_at = ?1 WHERE id = ?2",
                                        params![utc_now_iso(), bid],
                                    );
                                    summary.skipped_mutated += 1;
                                    continue;
                                }
                                match fb_res {
                                    Ok(fb_out) => {
                                        self.store_l1_scan(bid, &fb_out)?;
                                        summary.scanned += 1;
                                        summary.fallback_scanned += 1;
                                        continue;
                                    }
                                    Err(fb_err) => {
                                        summary.unsupported += 1;
                                        self.record_l1_error(
                                            bid,
                                            Some(vid),
                                            err.code(),
                                            &format!("{err}; fallback failed: {fb_err}"),
                                            false,
                                        )?;
                                        continue;
                                    }
                                }
                            }
                            summary.unsupported += 1;
                        } else {
                            summary.failed += 1;
                        }
                        self.record_l1_error(
                            bid,
                            Some(vid),
                            err.code(),
                            &err.to_string(),
                            !is_unsupported,
                        )?;
                    }
                }
            }
        }

        // Reset any bundle left in 'indexing' (e.g. if cancelled mid-chunk) back to 'pending'
        let _ = self.conn.execute(
            "UPDATE bundle SET status = 'pending' WHERE status = 'indexing'",
            [],
        );

        let remaining: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM version_bundle vb
                 JOIN bundle b ON b.id = vb.bundle_id
                 WHERE vb.version_id = ?1
                   AND vb.availability IN ('installed', 'cached', 'fetched')
                   AND NOT (b.status = 'indexed' AND b.parser_revision = ?2)",
                params![vid, L1_PARSER_REVISION],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        summary.pending_remaining = remaining.max(0) as usize;
        Ok(summary)
    }

    pub fn coverage(&self, version_id: Option<i64>) -> AssetResult<IndexCoverage> {
        let vid = match version_id {
            Some(v) => Some(v),
            None => self.latest_version_id()?,
        };
        let media_indexed: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM media_file", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        let Some(v) = vid else {
            return Ok(IndexCoverage {
                version_id: None,
                l0_ready: false,
                l1_indexed_bundles: 0,
                l1_total_bundles: 0,
                media_indexed: media_indexed.max(0) as u64,
                possibly_stale: false,
            });
        };
        let possibly_stale: bool = self
            .conn
            .query_row(
                "SELECT possibly_stale FROM version WHERE id = ?1",
                params![v],
                |r| Ok(r.get::<_, i64>(0)? != 0),
            )
            .optional()
            .map_err(map_sql_err)?
            .unwrap_or(false);
        let l1_total: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM version_bundle WHERE version_id = ?1",
                params![v],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        let l1_indexed: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM version_bundle vb
                 JOIN bundle b ON b.id = vb.bundle_id
                 WHERE vb.version_id = ?1 AND b.status = 'indexed'",
                params![v],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;

        Ok(IndexCoverage {
            version_id: Some(v),
            l0_ready: true,
            l1_indexed_bundles: l1_indexed.max(0) as u64,
            l1_total_bundles: l1_total.max(0) as u64,
            media_indexed: media_indexed.max(0) as u64,
            possibly_stale,
        })
    }

    /// Unified keyset-paginated query across addresses, bundles, objects, and Sound/ media.
    pub fn query(&self, q: &AssetQuery) -> AssetResult<AssetPage> {
        let limit = q.limit.clamp(1, 500);
        let cov = self.coverage(q.version_id)?;

        match q.kind {
            QueryKind::Addresses => self.query_addresses(q, limit, cov),
            QueryKind::Bundles => self.query_bundles(q, limit, cov),
            QueryKind::Objects => self.query_objects(q, limit, cov),
            QueryKind::Media => self.query_media(q, limit, cov),
        }
    }

    fn query_addresses(
        &self,
        q: &AssetQuery,
        limit: usize,
        cov: IndexCoverage,
    ) -> AssetResult<AssetPage> {
        let Some(vid) = cov.version_id else {
            return Ok(AssetPage {
                kind: QueryKind::Addresses,
                items: Vec::new(),
                next_cursor: None,
                total: Some(0),
                limit,
                coverage: cov,
            });
        };
        let mut sql = String::from(
            "SELECT aa.id, aa.key, aa.internal_id, td.name, aa.owner_bundle_id,
                    vb.bundle_file, vb.availability, b.status, b.size
             FROM asset_address aa
             LEFT JOIN type_dict td ON td.id = aa.type_id
             LEFT JOIN version_bundle vb ON vb.version_id = aa.version_id AND vb.bundle_id = aa.owner_bundle_id
             LEFT JOIN bundle b ON b.id = aa.owner_bundle_id
             WHERE aa.version_id = ?1",
        );

        let mut binds: Vec<rusqlite::types::Value> = vec![vid.into()];
        let mut p_idx = 2usize;

        if let Some(raw_cursor) = q.cursor.as_deref().filter(|s| !s.is_empty()) {
            match q.sort {
                SortOrder::IdAsc => {
                    let after_id = raw_cursor.parse::<i64>().unwrap_or(0);
                    sql.push_str(&format!(" AND aa.id > ?{p_idx}"));
                    binds.push(after_id.into());
                    p_idx += 1;
                }
                SortOrder::KeyAsc | SortOrder::KeyDesc => {
                    // Composite cursor `k:<id>:<key>` (or fallback lookup if plain `<id>` was supplied)
                    let parsed_pair: Option<(i64, String)> = if let Some(rest) =
                        raw_cursor.strip_prefix("k:")
                    {
                        rest.split_once(':')
                            .and_then(|(id_s, k_s)| id_s.parse::<i64>().ok().map(|id| (id, k_s.to_string())))
                    } else if let Ok(id_only) = raw_cursor.parse::<i64>() {
                        self.conn
                            .query_row(
                                "SELECT key FROM asset_address WHERE version_id = ?1 AND id = ?2",
                                params![vid, id_only],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()
                            .map_err(map_sql_err)?
                            .map(|k| (id_only, k))
                    } else {
                        None
                    };
                    if let Some((after_id, after_key)) = parsed_pair {
                        let cmp_op = if q.sort == SortOrder::KeyAsc { ">" } else { "<" };
                        let k_idx = p_idx;
                        let id_idx = p_idx + 1;
                        sql.push_str(&format!(
                            " AND (aa.key {cmp_op} ?{k_idx} OR (aa.key = ?{k_idx} AND aa.id > ?{id_idx}))"
                        ));
                        binds.push(after_key.into());
                        binds.push(after_id.into());
                        p_idx += 2;
                    }
                }
            }
        }

        if let Some(prefix) = &q.prefix {
            sql.push_str(&format!(" AND aa.key LIKE ?{p_idx} ESCAPE '\\'"));
            binds.push(format!("{}%", escape_like(prefix)).into());
            p_idx += 1;
        }
        if let Some(glob) = &q.glob {
            sql.push_str(&format!(" AND aa.key GLOB ?{p_idx}"));
            binds.push(glob.clone().into());
            p_idx += 1;
        }
        if let Some(text) = &q.text {
            sql.push_str(&format!(
                " AND (LOWER(aa.key) LIKE ?{p_idx} ESCAPE '\\' OR LOWER(COALESCE(aa.internal_id,'')) LIKE ?{p_idx} ESCAPE '\\')"
            ));
            binds.push(format!("%{}%", escape_like(&text.to_lowercase())).into());
            p_idx += 1;
        }
        if let Some(lang) = &q.language {
            sql.push_str(&format!(" AND LOWER(aa.key) LIKE ?{p_idx} ESCAPE '\\'"));
            binds.push(format!("%{}%", escape_like(&lang.to_lowercase())).into());
            p_idx += 1;
        }
        if let Some(tn) = &q.asset_type {
            sql.push_str(&format!(" AND LOWER(COALESCE(td.name,'')) LIKE ?{p_idx} ESCAPE '\\'"));
            binds.push(format!("%{}%", escape_like(&tn.to_lowercase())).into());
            p_idx += 1;
        }
        if let Some(avail) = q.availability {
            sql.push_str(&format!(" AND vb.availability = ?{p_idx}"));
            binds.push(avail.as_str().to_string().into());
            p_idx += 1;
        }
        if let Some(label) = &q.label {
            sql.push_str(&format!(
                " AND aa.owner_bundle_id IN (SELECT owner_bundle_id FROM asset_address WHERE version_id = ?1 AND key = ?{p_idx})"
            ));
            binds.push(label.clone().into());
            p_idx += 1;
        }

        let order = match q.sort {
            SortOrder::IdAsc => "aa.id ASC",
            SortOrder::KeyAsc => "aa.key ASC, aa.id ASC",
            SortOrder::KeyDesc => "aa.key DESC, aa.id ASC",
        };
        sql.push_str(&format!(" ORDER BY {order} LIMIT ?{p_idx}"));
        binds.push(((limit + 1) as i64).into());

        let mut stmt = self.conn.prepare(&sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds), |r| {
                let id: i64 = r.get(0)?;
                let avail_str: Option<String> = r.get(6)?;
                Ok(AssetSummary {
                    kind: QueryKind::Addresses,
                    id: id.to_string(),
                    key: r.get(1)?,
                    internal_id: r.get(2)?,
                    asset_type: r.get(3)?,
                    bundle_id: r.get(4)?,
                    bundle_file: r.get(5)?,
                    availability: avail_str.as_deref().and_then(Availability::parse),
                    index_status: r.get(7)?,
                    path_id: None,
                    size: r.get::<_, Option<i64>>(8)?.map(|s| s.max(0) as u64),
                    extra: BTreeMap::new(),
                })
            })
            .map_err(map_sql_err)?;

        let mut items = Vec::new();
        for item in rows {
            items.push(item.map_err(map_sql_err)?);
        }
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|it| match q.sort {
                SortOrder::IdAsc => it.id.clone(),
                SortOrder::KeyAsc | SortOrder::KeyDesc => format!("k:{}:{}", it.id, it.key),
            })
        } else {
            None
        };

        Ok(AssetPage {
            kind: QueryKind::Addresses,
            items,
            next_cursor,
            total: None,
            limit,
            coverage: cov,
        })
    }

    fn query_bundles(
        &self,
        q: &AssetQuery,
        limit: usize,
        cov: IndexCoverage,
    ) -> AssetResult<AssetPage> {
        let Some(vid) = cov.version_id else {
            return Ok(AssetPage {
                kind: QueryKind::Bundles,
                items: Vec::new(),
                next_cursor: None,
                total: Some(0),
                limit,
                coverage: cov,
            });
        };
        let after_bid = q
            .cursor
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);

        let mut sql = String::from(
            "SELECT vb.bundle_id, vb.bundle_file, vb.logical_name, vb.internal_id,
                    vb.availability, b.status, b.size, b.crc, b.content_hash
             FROM version_bundle vb
             JOIN bundle b ON b.id = vb.bundle_id
             WHERE vb.version_id = ?1 AND vb.bundle_id > ?2",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![vid.into(), after_bid.into()];
        let mut p_idx = 3usize;

        if let Some(avail) = q.availability {
            sql.push_str(&format!(" AND vb.availability = ?{p_idx}"));
            binds.push(avail.as_str().to_string().into());
            p_idx += 1;
        }
        if let Some(st) = &q.status {
            sql.push_str(&format!(" AND b.status = ?{p_idx}"));
            binds.push(st.clone().into());
            p_idx += 1;
        }
        if let Some(glob) = &q.glob {
            sql.push_str(&format!(
                " AND (vb.bundle_file GLOB ?{p_idx} OR vb.logical_name GLOB ?{p_idx})"
            ));
            binds.push(glob.clone().into());
            p_idx += 1;
        }
        if let Some(text) = &q.text {
            sql.push_str(&format!(
                " AND (LOWER(vb.bundle_file) LIKE ?{p_idx} ESCAPE '\\' OR LOWER(vb.logical_name) LIKE ?{p_idx} ESCAPE '\\')"
            ));
            binds.push(format!("%{}%", escape_like(&text.to_lowercase())).into());
            p_idx += 1;
        }
        sql.push_str(&format!(" ORDER BY vb.bundle_id ASC LIMIT ?{p_idx}"));
        binds.push(((limit + 1) as i64).into());

        let mut stmt = self.conn.prepare(&sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds), |r| {
                let bid: i64 = r.get(0)?;
                let bfile: String = r.get(1)?;
                let lname: String = r.get(2)?;
                let avail: String = r.get(4)?;
                let crc: i64 = r.get(7)?;
                let chash: Option<String> = r.get(8)?;
                let mut extra = BTreeMap::new();
                extra.insert("logical_name".to_string(), serde_json::Value::String(lname));
                extra.insert("crc".to_string(), serde_json::Value::from(crc as u32));
                if let Some(ch) = chash {
                    extra.insert("content_hash".to_string(), serde_json::Value::String(ch));
                }
                Ok(AssetSummary {
                    kind: QueryKind::Bundles,
                    id: bid.to_string(),
                    key: bfile.clone(),
                    internal_id: r.get(3)?,
                    asset_type: Some("AssetBundle".to_string()),
                    bundle_id: Some(bid),
                    bundle_file: Some(bfile),
                    availability: Availability::parse(&avail),
                    index_status: r.get(5)?,
                    path_id: None,
                    size: Some(r.get::<_, i64>(6)?.max(0) as u64),
                    extra,
                })
            })
            .map_err(map_sql_err)?;

        let mut items = Vec::new();
        for item in rows {
            items.push(item.map_err(map_sql_err)?);
        }
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|it| match q.sort {
                SortOrder::IdAsc => it.id.clone(),
                SortOrder::KeyAsc | SortOrder::KeyDesc => format!("k:{}:{}", it.id, it.key),
            })
        } else {
            None
        };

        Ok(AssetPage {
            kind: QueryKind::Bundles,
            items,
            next_cursor,
            total: None,
            limit,
            coverage: cov,
        })
    }

    fn query_objects(
        &self,
        q: &AssetQuery,
        limit: usize,
        cov: IndexCoverage,
    ) -> AssetResult<AssetPage> {
        let (after_fid, after_pid) = match &q.cursor {
            Some(c) => {
                if let Some((a, b)) = c.split_once(':') {
                    (
                        a.parse::<i64>().unwrap_or(0),
                        Some(b.parse::<i64>().unwrap_or(i64::MIN)),
                    )
                } else {
                    (c.parse::<i64>().unwrap_or(0), None)
                }
            }
            None => (0, None),
        };

        let mut sql = String::from(
            "SELECT o.file_id, o.path_id, o.class_id, o.byte_size, sf.bundle_id, sf.internal_name,
                    (SELECT cm.container_path FROM container_mapping cm
                     WHERE cm.file_id = o.file_id AND cm.target_file_ref = 0 AND cm.target_path_id = o.path_id
                     LIMIT 1) AS container_path
             FROM object o
             JOIN serialized_file sf ON sf.id = o.file_id
             WHERE 1=1",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        let mut p_idx = 1usize;

        if let Some(pid) = after_pid {
            sql.push_str(&format!(
                " AND (o.file_id > ?{p_idx} OR (o.file_id = ?{p_idx} AND o.path_id > ?{}))",
                p_idx + 1
            ));
            binds.push(after_fid.into());
            binds.push(pid.into());
            p_idx += 2;
        } else if after_fid > 0 {
            sql.push_str(&format!(" AND o.file_id > ?{p_idx}"));
            binds.push(after_fid.into());
            p_idx += 1;
        }

        if let Some(bid) = q.bundle_id {
            sql.push_str(&format!(" AND sf.bundle_id = ?{p_idx}"));
            binds.push(bid.into());
            p_idx += 1;
        }
        if let Some(tn) = &q.asset_type {
            if let Some(cid) = class_name_to_id(tn) {
                sql.push_str(&format!(" AND o.class_id = ?{p_idx}"));
                binds.push(cid.into());
                p_idx += 1;
            }
        }
        if let Some(glob) = &q.glob {
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM container_mapping cm
                              WHERE cm.file_id = o.file_id AND cm.target_file_ref = 0
                                AND cm.target_path_id = o.path_id AND cm.container_path GLOB ?{p_idx})"
            ));
            binds.push(glob.clone().into());
            p_idx += 1;
        }

        sql.push_str(&format!(" ORDER BY o.file_id ASC, o.path_id ASC LIMIT ?{p_idx}"));
        binds.push(((limit + 1) as i64).into());

        let mut stmt = self.conn.prepare(&sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds), |r| {
                let fid: i64 = r.get(0)?;
                let pid: i64 = r.get(1)?;
                let cid: i32 = r.get(2)?;
                let bsize: i64 = r.get(3)?;
                let bid: i64 = r.get(4)?;
                let sf_name: String = r.get(5)?;
                let cpath: Option<String> = r.get(6)?;
                let mut extra = BTreeMap::new();
                extra.insert("serialized_file".to_string(), serde_json::Value::String(sf_name.clone()));
                extra.insert("class_id".to_string(), serde_json::Value::from(cid));
                Ok(AssetSummary {
                    kind: QueryKind::Objects,
                    id: format!("{fid}:{pid}"),
                    key: cpath.unwrap_or_else(|| format!("{sf_name}#{pid}")),
                    internal_id: Some(sf_name),
                    asset_type: Some(class_id_to_name(cid).to_string()),
                    bundle_id: Some(bid),
                    bundle_file: None,
                    availability: None,
                    index_status: Some("indexed".to_string()),
                    path_id: Some(pid),
                    size: Some(bsize.max(0) as u64),
                    extra,
                })
            })
            .map_err(map_sql_err)?;

        let mut items = Vec::new();
        for item in rows {
            items.push(item.map_err(map_sql_err)?);
        }
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|it| match q.sort {
                SortOrder::IdAsc => it.id.clone(),
                SortOrder::KeyAsc | SortOrder::KeyDesc => format!("k:{}:{}", it.id, it.key),
            })
        } else {
            None
        };

        Ok(AssetPage {
            kind: QueryKind::Objects,
            items,
            next_cursor,
            total: None,
            limit,
            coverage: cov,
        })
    }

    fn query_media(
        &self,
        q: &AssetQuery,
        limit: usize,
        cov: IndexCoverage,
    ) -> AssetResult<AssetPage> {
        let after_id = q
            .cursor
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);

        let mut sql = String::from(
            "SELECT id, relative_path, abs_path, magic, size, bank_name, linked_awb_path, catalog_address
             FROM media_file WHERE id > ?1",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![after_id.into()];
        let mut p_idx = 2usize;

        if let Some(tn) = &q.asset_type {
            sql.push_str(&format!(" AND magic = ?{p_idx}"));
            binds.push(tn.clone().into());
            p_idx += 1;
        }
        if let Some(glob) = &q.glob {
            sql.push_str(&format!(
                " AND (COALESCE(bank_name,'') GLOB ?{p_idx} OR relative_path GLOB ?{p_idx})"
            ));
            binds.push(glob.clone().into());
            p_idx += 1;
        }
        if let Some(text) = &q.text {
            sql.push_str(&format!(
                " AND (LOWER(COALESCE(bank_name,'')) LIKE ?{p_idx} ESCAPE '\\' OR LOWER(relative_path) LIKE ?{p_idx} ESCAPE '\\')"
            ));
            binds.push(format!("%{}%", escape_like(&text.to_lowercase())).into());
            p_idx += 1;
        }

        sql.push_str(&format!(" ORDER BY id ASC LIMIT ?{p_idx}"));
        binds.push(((limit + 1) as i64).into());

        let mut stmt = self.conn.prepare(&sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds), |r| {
                let id: i64 = r.get(0)?;
                let rel: String = r.get(1)?;
                let abs: String = r.get(2)?;
                let magic: String = r.get(3)?;
                let size: i64 = r.get(4)?;
                let bank: Option<String> = r.get(5)?;
                let linked: Option<String> = r.get(6)?;
                let caddr: Option<String> = r.get(7)?;
                let mut extra = BTreeMap::new();
                extra.insert("abs_path".to_string(), serde_json::Value::String(abs));
                if let Some(la) = linked {
                    extra.insert("linked_awb_path".to_string(), serde_json::Value::String(la));
                }
                if let Some(ca) = caddr {
                    extra.insert("catalog_address".to_string(), serde_json::Value::String(ca));
                }
                Ok(AssetSummary {
                    kind: QueryKind::Media,
                    id: id.to_string(),
                    key: bank.unwrap_or_else(|| rel.clone()),
                    internal_id: Some(rel),
                    asset_type: Some(magic),
                    bundle_id: None,
                    bundle_file: None,
                    availability: Some(Availability::Installed),
                    index_status: Some("indexed".to_string()),
                    path_id: None,
                    size: Some(size.max(0) as u64),
                    extra,
                })
            })
            .map_err(map_sql_err)?;

        let mut items = Vec::new();
        for item in rows {
            items.push(item.map_err(map_sql_err)?);
        }
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|it| match q.sort {
                SortOrder::IdAsc => it.id.clone(),
                SortOrder::KeyAsc | SortOrder::KeyDesc => format!("k:{}:{}", it.id, it.key),
            })
        } else {
            None
        };

        Ok(AssetPage {
            kind: QueryKind::Media,
            items,
            next_cursor,
            total: None,
            limit,
            coverage: cov,
        })
    }

    fn best_local_path_for_bundle(&self, bundle_id: i64) -> AssetResult<Option<String>> {
        self.conn
            .query_row(
                "SELECT abs_path FROM local_file
                 WHERE bundle_id = ?1
                 ORDER BY CASE source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                 LIMIT 1",
                params![bundle_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)
    }

    /// Resolve full metadata and dependency statuses for one `AssetRef`.
    pub fn resolve_metadata(&self, asset: &AssetRef) -> AssetResult<AssetMetadata> {
        let cov = self.coverage(asset.version_id)?;

        // Sound/ media path resolution
        if let Some(mp) = &asset.media_path {
            let row: Option<(String, String, String, i64, Option<String>, Option<String>, Option<String>)> = self
                .conn
                .query_row(
                    "SELECT relative_path, abs_path, magic, size, bank_name, cue_names_json, linked_awb_path
                     FROM media_file
                     WHERE relative_path = ?1 OR abs_path = ?1 OR bank_name = ?1
                     LIMIT 1",
                    params![mp],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                )
                .optional()
                .map_err(map_sql_err)?;
            let Some((rel, abs, magic, size, bank, cues_json, linked_awb)) = row else {
                return Err(AssetError::not_found(format!("media file not found: {mp}")));
            };
            let mut details = BTreeMap::new();
            details.insert("magic".to_string(), serde_json::Value::String(magic.clone()));
            if let Some(b) = bank {
                details.insert("bank_name".to_string(), serde_json::Value::String(b));
            }
            if let Some(la) = linked_awb {
                details.insert("linked_awb_path".to_string(), serde_json::Value::String(la));
            }
            if let Some(cj) = cues_json {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&cj) {
                    details.insert("cues".to_string(), v);
                }
            }
            return Ok(AssetMetadata {
                asset_ref: asset.clone(),
                availability: if Path::new(&abs).is_file() {
                    Availability::Installed
                } else {
                    Availability::Missing
                },
                index_status: "indexed".to_string(),
                asset_type: Some(magic),
                internal_id: Some(rel),
                bundle_file: None,
                bundle_name: None,
                content_hash: None,
                local_path: Some(abs),
                bundle_size: size.max(0) as u64,
                crc: 0,
                dependencies: Vec::new(),
                objects: Vec::new(),
                details,
                coverage: cov,
            });
        }

        let Some(vid) = cov.version_id else {
            return Err(AssetError::index_incomplete(
                "no catalog version indexed; run `hbrip catalog` or `catalog/open` first",
            ));
        };

        // Locate owning bundle & address metadata
        let (bid, bfile, bname, internal_id, asset_type, avail_str, status, chash, bsize, crc): (
            i64,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            String,
            Option<String>,
            i64,
            i64,
        ) = if let Some(key) = &asset.key {
            let row = self
                .conn
                .query_row(
                    "SELECT vb.bundle_id, vb.bundle_file, vb.logical_name, aa.internal_id, td.name,
                            vb.availability, b.status, b.content_hash, b.size, b.crc
                     FROM asset_address aa
                     LEFT JOIN type_dict td ON td.id = aa.type_id
                     JOIN version_bundle vb ON vb.version_id = aa.version_id AND vb.bundle_id = aa.owner_bundle_id
                     JOIN bundle b ON b.id = vb.bundle_id
                     WHERE aa.version_id = ?1 AND aa.key = ?2
                     ORDER BY aa.location_ordinal ASC
                     LIMIT 1",
                    params![vid, key],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                        ))
                    },
                )
                .optional()
                .map_err(map_sql_err)?;
            match row {
                Some(r) => r,
                None => {
                    return Err(AssetError::not_found(format!(
                        "asset address '{key}' not found in version {vid}"
                    )));
                }
            }
        } else if let Some(bf) = asset
            .bundle_file
            .as_deref()
            .or_else(|| asset.object.as_ref().map(|o| o.bundle_file.as_str()))
        {
            let row = self
                .conn
                .query_row(
                    "SELECT vb.bundle_id, vb.bundle_file, vb.logical_name, vb.internal_id, NULL,
                            vb.availability, b.status, b.content_hash, b.size, b.crc
                     FROM version_bundle vb
                     JOIN bundle b ON b.id = vb.bundle_id
                     WHERE vb.version_id = ?1 AND (vb.bundle_file = ?2 OR vb.logical_name = ?2)
                     LIMIT 1",
                    params![vid, bf],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                        ))
                    },
                )
                .optional()
                .map_err(map_sql_err)?;
            match row {
                Some(r) => r,
                None => {
                    return Err(AssetError::not_found(format!(
                        "bundle '{bf}' not found in version {vid}"
                    )));
                }
            }
        } else {
            return Err(AssetError::invalid_argument(
                "AssetRef must specify key, bundle_file, object, or media_path",
            ));
        };

        let availability = Availability::parse(&avail_str).unwrap_or(Availability::Missing);
        if !availability.is_locally_readable() {
            if let Some(key) = &asset.key {
                if let Some(sound_meta) = self.try_resolve_sound_backed_address(asset, key, cov.clone())? {
                    return Ok(sound_meta);
                }
            }
        }
        let local_path = self.best_local_path_for_bundle(bid)?;
        let dependencies = self.load_dependencies_for_bundle(vid, bid)?;
        let objects = self.load_objects_for_bundle(bid, 200)?;

        Ok(AssetMetadata {
            asset_ref: asset.clone(),
            availability,
            index_status: status,
            asset_type,
            internal_id,
            bundle_file: Some(bfile),
            bundle_name: bname,
            content_hash: chash,
            local_path,
            bundle_size: bsize.max(0) as u64,
            crc: crc.max(0) as u32,
            dependencies,
            objects,
            details: BTreeMap::new(),
            coverage: cov,
        })
    }

    fn try_resolve_sound_backed_address(
        &self,
        asset: &AssetRef,
        key: &str,
        cov: IndexCoverage,
    ) -> AssetResult<Option<AssetMetadata>> {
        let hash_name = sound_file_hash_name(key);
        let row: Option<(
            String,
            String,
            String,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        )> = self
            .conn
            .query_row(
                "SELECT relative_path, abs_path, magic, size, bank_name, cue_names_json, linked_awb_path
                 FROM media_file
                 WHERE catalog_address = ?1 OR UPPER(relative_path) = ?2
                 ORDER BY CASE source WHEN 'persistent' THEN 0 ELSE 1 END
                 LIMIT 1",
                params![key, hash_name],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sql_err)?;

        if let Some((rel, abs, magic, size, bank, cues_json, linked_awb)) = row {
            if Path::new(&abs).is_file() {
                let mut details = BTreeMap::new();
                details.insert("magic".to_string(), serde_json::Value::String(magic.clone()));
                details.insert("backed_by_sound_dir".to_string(), serde_json::Value::Bool(true));
                details.insert("catalog_address".to_string(), serde_json::Value::String(key.to_string()));
                if let Some(b) = bank {
                    details.insert("bank_name".to_string(), serde_json::Value::String(b));
                }
                if let Some(la) = linked_awb {
                    details.insert("linked_awb_path".to_string(), serde_json::Value::String(la));
                }
                if let Some(cj) = cues_json {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&cj) {
                        details.insert("cues".to_string(), v);
                    }
                }
                return Ok(Some(AssetMetadata {
                    asset_ref: asset.clone(),
                    availability: Availability::Installed,
                    index_status: "indexed".to_string(),
                    asset_type: Some(magic),
                    internal_id: Some(rel),
                    bundle_file: None,
                    bundle_name: None,
                    content_hash: None,
                    local_path: Some(abs),
                    bundle_size: size.max(0) as u64,
                    crc: 0,
                    dependencies: Vec::new(),
                    objects: Vec::new(),
                    details,
                    coverage: cov,
                }));
            }
        }

        // Direct O(1) on-disk fallback via StreamingAssets/Sound/<MD5(key).upper()> even before `index_sound_dir` runs
        let sample_install_bundle: Option<String> = self
            .conn
            .query_row(
                "SELECT abs_path FROM local_file WHERE source = 'install' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        if let Some(sample) = sample_install_bundle {
            if let Some(streaming_assets) = Path::new(&sample)
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
            {
                let cand = streaming_assets.join("Sound").join(&hash_name);
                if cand.is_file() {
                    if let Ok(info) = inspect_media_file(&cand, false) {
                        if info.kind != CriKind::Unknown {
                            let mut details = BTreeMap::new();
                            details.insert(
                                "magic".to_string(),
                                serde_json::Value::String(info.magic.clone()),
                            );
                            details.insert(
                                "backed_by_sound_dir".to_string(),
                                serde_json::Value::Bool(true),
                            );
                            details.insert(
                                "catalog_address".to_string(),
                                serde_json::Value::String(key.to_string()),
                            );
                            if let Some(acb) = &info.acb {
                                if let Some(b) = &acb.bank_name {
                                    details.insert(
                                        "bank_name".to_string(),
                                        serde_json::Value::String(b.clone()),
                                    );
                                }
                                if !acb.cue_names.is_empty() {
                                    if let Ok(v) = serde_json::to_value(&acb.cue_names) {
                                        details.insert("cues".to_string(), v);
                                    }
                                }
                            }
                            return Ok(Some(AssetMetadata {
                                asset_ref: asset.clone(),
                                availability: Availability::Installed,
                                index_status: "indexed".to_string(),
                                asset_type: Some(info.magic),
                                internal_id: Some(hash_name),
                                bundle_file: None,
                                bundle_name: None,
                                content_hash: None,
                                local_path: Some(cand.to_string_lossy().into_owned()),
                                bundle_size: info.size,
                                crc: 0,
                                dependencies: Vec::new(),
                                objects: Vec::new(),
                                details,
                                coverage: cov,
                            }));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    fn load_dependencies_for_bundle(
        &self,
        version_id: i64,
        owner_bundle_id: i64,
    ) -> AssetResult<Vec<DependencyStatus>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT vb.bundle_id, vb.bundle_file, vb.logical_name, vb.availability, b.size, b.crc
                 FROM dependency d
                 JOIN version_bundle vb ON vb.version_id = d.version_id AND vb.bundle_id = d.dep_bundle_id
                 JOIN bundle b ON b.id = vb.bundle_id
                 WHERE d.version_id = ?1 AND d.owner_bundle_id = ?2
                 ORDER BY vb.bundle_file ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![version_id, owner_bundle_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for item in rows {
            let (dep_bid, bfile, bname, av, sz, crc) = item.map_err(map_sql_err)?;
            let lp = self.best_local_path_for_bundle(dep_bid)?;
            out.push(DependencyStatus {
                bundle_file: bfile,
                bundle_name: bname,
                availability: Availability::parse(&av).unwrap_or(Availability::Missing),
                local_path: lp,
                bundle_size: sz.max(0) as u64,
                crc: crc.max(0) as u32,
            });
        }
        Ok(out)
    }

    fn load_objects_for_bundle(
        &self,
        bundle_id: i64,
        limit: usize,
    ) -> AssetResult<Vec<ObjectMetaSummary>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT sf.internal_name, o.path_id, o.class_id, o.byte_offset, o.byte_size,
                        (SELECT cm.container_path FROM container_mapping cm
                         WHERE cm.file_id = o.file_id AND cm.target_file_ref = 0 AND cm.target_path_id = o.path_id
                         LIMIT 1)
                 FROM object o
                 JOIN serialized_file sf ON sf.id = o.file_id
                 WHERE sf.bundle_id = ?1
                 ORDER BY sf.id ASC, o.path_id ASC
                 LIMIT ?2",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![bundle_id, limit as i64], |r| {
                let cid: i32 = r.get(2)?;
                Ok(ObjectMetaSummary {
                    serialized_file: r.get(0)?,
                    path_id: r.get(1)?,
                    class_id: cid,
                    class_name: class_id_to_name(cid).to_string(),
                    byte_offset: r.get::<_, i64>(3)?.max(0) as u64,
                    byte_size: r.get::<_, i64>(4)?.max(0) as u64,
                    container_path: r.get(5)?,
                })
            })
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(map_sql_err)?);
        }
        Ok(out)
    }

    /// Resolve the complete dependency closure for an asset and collect any
    /// unavailable/missing bundles (per 03 §4: any `remote_only`/`load_failed`/`missing`
    /// item blocks partial export and returns `unavailable` with the missing list).
    pub fn resolve_dependency_closure(&self, asset: &AssetRef) -> AssetResult<ResolvedClosure> {
        let meta = self.resolve_metadata(asset)?;
        let Some(vid) = meta.coverage.version_id else {
            return Err(AssetError::index_incomplete("no version indexed"));
        };
        let ver = self
            .get_version(vid)?
            .ok_or_else(|| AssetError::not_found(format!("version {vid} not found")))?;
        let target_bfile = meta
            .bundle_file
            .clone()
            .ok_or_else(|| AssetError::unsupported("asset is not backed by a Unity bundle"))?;

        let mut missing = Vec::new();
        let mut all_local_paths = Vec::new();
        let mut fp_parts = Vec::new();

        let target_ok = meta.availability.is_locally_readable()
            && meta
                .local_path
                .as_deref()
                .map(|p| Path::new(p).is_file())
                .unwrap_or(false);
        if !target_ok {
            let eff_av = if meta.availability.is_locally_readable() {
                Availability::Missing
            } else {
                meta.availability
            };
            missing.push(MissingDependency {
                bundle_file: target_bfile.clone(),
                bundle_name: meta.bundle_name.clone(),
                content_hash: meta.content_hash.clone(),
                availability: eff_av,
                bundle_size: meta.bundle_size,
                crc: meta.crc,
                fetchable_via_cdn: eff_av == Availability::RemoteOnly,
            });
        } else if let Some(p) = &meta.local_path {
            all_local_paths.push(PathBuf::from(p));
            fp_parts.push(format!("{}:{}", target_bfile, meta.crc));
        }

        for dep in &meta.dependencies {
            let dep_ok = dep.availability.is_locally_readable()
                && dep
                    .local_path
                    .as_deref()
                    .map(|p| Path::new(p).is_file())
                    .unwrap_or(false);
            if !dep_ok {
                let eff_av = if dep.availability.is_locally_readable() {
                    Availability::Missing
                } else {
                    dep.availability
                };
                missing.push(MissingDependency {
                    bundle_file: dep.bundle_file.clone(),
                    bundle_name: dep.bundle_name.clone(),
                    content_hash: None,
                    availability: eff_av,
                    bundle_size: dep.bundle_size,
                    crc: dep.crc,
                    fetchable_via_cdn: eff_av == Availability::RemoteOnly,
                });
            } else if let Some(p) = &dep.local_path {
                all_local_paths.push(PathBuf::from(p));
                fp_parts.push(format!("{}:{}", dep.bundle_file, dep.crc));
            }
        }

        fp_parts.sort();
        Ok(ResolvedClosure {
            version_id: vid,
            asset_version: ver.asset_version,
            channel: ver.source,
            target_bundle_file: target_bfile,
            target_local_path: meta.local_path.map(PathBuf::from),
            target_availability: meta.availability,
            dependencies: meta.dependencies,
            missing,
            all_local_paths,
            dep_fingerprint: fp_parts.join("|"),
        })
    }

    pub fn index_status(&self) -> AssetResult<IndexStatusReport> {
        let vid = self.latest_version_id()?;
        let version = match vid {
            Some(v) => self.get_version(v)?,
            None => None,
        };
        let address_count: i64 = match vid {
            Some(v) => self
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM asset_address WHERE version_id = ?1",
                    params![v],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?,
            None => 0,
        };
        let bundle_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM bundle", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        let object_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM object", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        let media_file_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM media_file", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        let error_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM index_error", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        let derived_cache_bytes: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(size), 0) FROM derived_cache",
                [],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;

        let mut bundles_by_status = BTreeMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT status, COUNT(*) FROM bundle GROUP BY status")
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(map_sql_err)?;
            for item in rows {
                let (k, c) = item.map_err(map_sql_err)?;
                bundles_by_status.insert(k, c.max(0) as u64);
            }
        }

        let mut bundles_by_availability = BTreeMap::new();
        if let Some(v) = vid {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT availability, COUNT(*) FROM version_bundle WHERE version_id = ?1 GROUP BY availability",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![v], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(map_sql_err)?;
            for item in rows {
                let (k, c) = item.map_err(map_sql_err)?;
                bundles_by_availability.insert(k, c.max(0) as u64);
            }
        }

        Ok(IndexStatusReport {
            schema_version: SCHEMA_VERSION,
            version_id: vid,
            version,
            address_count: address_count.max(0) as u64,
            bundle_count: bundle_count.max(0) as u64,
            object_count: object_count.max(0) as u64,
            media_file_count: media_file_count.max(0) as u64,
            error_count: error_count.max(0) as u64,
            derived_cache_bytes: derived_cache_bytes.max(0) as u64,
            bundles_by_status,
            bundles_by_availability,
        })
    }

    pub fn diff_versions(
        &self,
        from_version: i64,
        to_version: i64,
        sample_limit: usize,
    ) -> AssetResult<VersionDiffReport> {
        let fv = self
            .get_version(from_version)?
            .ok_or_else(|| AssetError::not_found(format!("version {from_version} not found")))?;
        let tv = self
            .get_version(to_version)?
            .ok_or_else(|| AssetError::not_found(format!("version {to_version} not found")))?;

        let load_bundles = |vid: i64| -> AssetResult<HashMap<String, (i64, Vec<u8>, String)>> {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT vb.logical_name, vb.bundle_id, b.identity, b.status
                     FROM version_bundle vb
                     JOIN bundle b ON b.id = vb.bundle_id
                     WHERE vb.version_id = ?1",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![vid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        (
                            r.get::<_, i64>(1)?,
                            r.get::<_, Vec<u8>>(2)?,
                            r.get::<_, String>(3)?,
                        ),
                    ))
                })
                .map_err(map_sql_err)?;
            let mut m = HashMap::new();
            for item in rows {
                let (k, v) = item.map_err(map_sql_err)?;
                m.insert(k, v);
            }
            Ok(m)
        };

        let old_b = load_bundles(from_version)?;
        let new_b = load_bundles(to_version)?;
        let mut bundles_added = Vec::new();
        let mut bundles_removed = Vec::new();
        let mut bundles_changed = Vec::new();
        let mut bundles_unchanged = 0usize;
        let mut bundle_l1_diffs: BTreeMap<String, BundleL1DiffSummary> = BTreeMap::new();

        for (name, (bid_new, id_new, st_new)) in &new_b {
            match old_b.get(name) {
                None => bundles_added.push(name.clone()),
                Some((_, id_old, _)) if id_old == id_new => bundles_unchanged += 1,
                Some((bid_old, _, st_old)) => {
                    bundles_changed.push(name.clone());
                    if bundle_l1_diffs.len() < sample_limit.max(50) {
                        bundle_l1_diffs.insert(
                            name.clone(),
                            self.diff_bundle_l1(*bid_old, *bid_new, st_old, st_new)?,
                        );
                    }
                }
            }
        }
        for name in old_b.keys() {
            if !new_b.contains_key(name) {
                bundles_removed.push(name.clone());
            }
        }
        bundles_added.sort();
        bundles_removed.sort();
        bundles_changed.sort();

        // Preserve full ordered multi-location vectors per key (matching Python `version_diff.py`)
        type AddrLocSig = (Option<String>, Option<String>, Option<String>, Option<Vec<u8>>);
        let load_addrs = |vid: i64| -> AssetResult<HashMap<String, Vec<AddrLocSig>>> {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT aa.key, aa.internal_id, td.name, vb.logical_name, b.identity
                     FROM asset_address aa
                     LEFT JOIN type_dict td ON td.id = aa.type_id
                     LEFT JOIN version_bundle vb
                         ON vb.version_id = aa.version_id AND vb.bundle_id = aa.owner_bundle_id
                     LEFT JOIN bundle b ON b.id = aa.owner_bundle_id
                     WHERE aa.version_id = ?1
                     ORDER BY aa.key ASC, aa.location_ordinal ASC, aa.id ASC",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![vid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        (
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<Vec<u8>>>(4)?,
                        ),
                    ))
                })
                .map_err(map_sql_err)?;
            let mut m: HashMap<String, Vec<AddrLocSig>> = HashMap::new();
            for item in rows {
                let (k, sig) = item.map_err(map_sql_err)?;
                m.entry(k).or_default().push(sig);
            }
            Ok(m)
        };

        let old_a = load_addrs(from_version)?;
        let new_a = load_addrs(to_version)?;
        let mut a_added = Vec::new();
        let mut a_removed = Vec::new();
        let mut a_changed = Vec::new();

        for (k, v_new) in &new_a {
            match old_a.get(k) {
                None => a_added.push(k.clone()),
                Some(v_old) if v_old != v_new => a_changed.push(k.clone()),
                _ => {}
            }
        }
        for k in old_a.keys() {
            if !new_a.contains_key(k) {
                a_removed.push(k.clone());
            }
        }
        a_added.sort();
        a_removed.sort();
        a_changed.sort();

        // Dependency edge diff by `(owner_logical_name, dep_logical_name)`
        let load_deps = |vid: i64| -> AssetResult<HashSet<(String, String)>> {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT vo.logical_name, vd.logical_name
                     FROM dependency d
                     JOIN version_bundle vo ON vo.version_id = d.version_id AND vo.bundle_id = d.owner_bundle_id
                     JOIN version_bundle vd ON vd.version_id = d.version_id AND vd.bundle_id = d.dep_bundle_id
                     WHERE d.version_id = ?1",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![vid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(map_sql_err)?;
            let mut s = HashSet::new();
            for item in rows {
                s.insert(item.map_err(map_sql_err)?);
            }
            Ok(s)
        };

        let old_deps = load_deps(from_version)?;
        let new_deps = load_deps(to_version)?;
        let mut deps_added: Vec<(String, String)> = new_deps.difference(&old_deps).cloned().collect();
        let mut deps_removed: Vec<(String, String)> = old_deps.difference(&new_deps).cloned().collect();
        deps_added.sort();
        deps_removed.sort();

        Ok(VersionDiffReport {
            from_version: fv,
            to_version: tv,
            bundles_added,
            bundles_removed,
            bundles_changed,
            bundles_unchanged,
            addresses_added: a_added.len(),
            addresses_removed: a_removed.len(),
            addresses_changed: a_changed.len(),
            dependencies_added: deps_added.len(),
            dependencies_removed: deps_removed.len(),
            sample_addresses_added: a_added.into_iter().take(sample_limit).collect(),
            sample_addresses_removed: a_removed.into_iter().take(sample_limit).collect(),
            sample_addresses_changed: a_changed.into_iter().take(sample_limit).collect(),
            sample_dependencies_added: deps_added.into_iter().take(sample_limit).collect(),
            sample_dependencies_removed: deps_removed.into_iter().take(sample_limit).collect(),
            bundle_l1_diffs,
        })
    }

    fn diff_bundle_l1(
        &self,
        from_bid: i64,
        to_bid: i64,
        from_status: &str,
        to_status: &str,
    ) -> AssetResult<BundleL1DiffSummary> {
        if from_status != "indexed" || to_status != "indexed" {
            return Ok(BundleL1DiffSummary {
                status: "unavailable".to_string(),
                reason: Some(format!("from={from_status}, to={to_status}")),
                containers_added: Vec::new(),
                containers_removed: Vec::new(),
                containers_kept: 0,
                class_count_deltas: BTreeMap::new(),
                unkeyed_objects_match_status: "unknown".to_string(),
                unkeyed_from_count: 0,
                unkeyed_to_count: 0,
            });
        }

        let load_containers = |bid: i64| -> AssetResult<HashSet<String>> {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT DISTINCT cm.container_path
                     FROM container_mapping cm
                     JOIN serialized_file sf ON sf.id = cm.file_id
                     WHERE sf.bundle_id = ?1",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![bid], |r| r.get::<_, String>(0))
                .map_err(map_sql_err)?;
            let mut s = HashSet::new();
            for item in rows {
                s.insert(item.map_err(map_sql_err)?);
            }
            Ok(s)
        };

        let load_class_counts = |bid: i64| -> AssetResult<BTreeMap<i32, i64>> {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT o.class_id, COUNT(*)
                     FROM object o
                     JOIN serialized_file sf ON sf.id = o.file_id
                     WHERE sf.bundle_id = ?1
                     GROUP BY o.class_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![bid], |r| {
                    Ok((r.get::<_, i32>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(map_sql_err)?;
            let mut m = BTreeMap::new();
            for item in rows {
                let (cid, cnt) = item.map_err(map_sql_err)?;
                m.insert(cid, cnt);
            }
            Ok(m)
        };

        let c_from = load_containers(from_bid)?;
        let c_to = load_containers(to_bid)?;
        let cc_from = load_class_counts(from_bid)?;
        let cc_to = load_class_counts(to_bid)?;

        let mut containers_added: Vec<String> = c_to.difference(&c_from).cloned().collect();
        let mut containers_removed: Vec<String> = c_from.difference(&c_to).cloned().collect();
        containers_added.sort();
        containers_removed.sort();
        let containers_kept = c_from.intersection(&c_to).count();

        let all_cids: HashSet<i32> = cc_from.keys().chain(cc_to.keys()).copied().collect();
        let mut class_count_deltas = BTreeMap::new();
        for cid in all_cids {
            let delta = cc_to.get(&cid).copied().unwrap_or(0) - cc_from.get(&cid).copied().unwrap_or(0);
            if delta != 0 {
                class_count_deltas.insert(class_id_to_name(cid).to_string(), delta);
            }
        }

        let total_from: usize = cc_from.values().map(|&v| v.max(0) as usize).sum();
        let total_to: usize = cc_to.values().map(|&v| v.max(0) as usize).sum();

        Ok(BundleL1DiffSummary {
            status: "compared".to_string(),
            reason: None,
            containers_added,
            containers_removed,
            containers_kept,
            class_count_deltas,
            unkeyed_objects_match_status: "unknown".to_string(),
            unkeyed_from_count: total_from.saturating_sub(c_from.len()),
            unkeyed_to_count: total_to.saturating_sub(c_to.len()),
        })
    }

    pub fn gc_unreachable_bundles(&mut self) -> AssetResult<usize> {
        self.ensure_writable()?;
        let removed = self
            .conn
            .execute(
                "DELETE FROM bundle
                 WHERE id NOT IN (SELECT DISTINCT bundle_id FROM version_bundle)
                   AND id NOT IN (SELECT DISTINCT bundle_id FROM local_file)",
                [],
            )
            .map_err(map_sql_err)?;
        Ok(removed)
    }

    /// Incrementally index CRIWARE `Sound/` files into `media_file`, skipping unchanged
    /// `(size, mtime_ns)` files and linking `catalog_address` via `MD5(address).upper()`.
    pub fn index_sound_dir(
        &mut self,
        installation_id: &str,
        source: &str,
        sound_dir: &Path,
    ) -> AssetResult<usize> {
        self.ensure_writable()?;
        if !sound_dir.is_dir() {
            return Err(AssetError::not_found(format!(
                "sound directory not found: {}",
                sound_dir.display()
            )));
        }

        let mut addr_by_hash: HashMap<String, String> = HashMap::new();
        if let Some(vid) = self.latest_version_id()? {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT DISTINCT key FROM asset_address
                     WHERE version_id = ?1
                       AND (key LIKE 'Sound/%' OR key LIKE 'Assets/Contents/Movie/%')",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![vid], |r| r.get::<_, String>(0))
                .map_err(map_sql_err)?;
            for item in rows {
                let k = item.map_err(map_sql_err)?;
                addr_by_hash.insert(sound_file_hash_name(&k), k);
            }
        }

        #[derive(Clone)]
        struct MediaRow {
            rel: String,
            abs_path: String,
            magic: String,
            size: i64,
            mtime_ns: i64,
            bank_name: Option<String>,
            cue_names_json: Option<String>,
            linked_awb_path: Option<String>,
            catalog_address: Option<String>,
            content_md5: Option<String>,
            stream_awb_md5: Option<String>,
        }

        let mut existing: HashMap<String, MediaRow> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT relative_path, abs_path, magic, size, mtime_ns, bank_name,
                            cue_names_json, linked_awb_path, catalog_address, content_md5
                     FROM media_file
                     WHERE installation_id = ?1 AND source = ?2",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![installation_id, source], |r| {
                    Ok(MediaRow {
                        rel: r.get(0)?,
                        abs_path: r.get(1)?,
                        magic: r.get(2)?,
                        size: r.get(3)?,
                        mtime_ns: r.get(4)?,
                        bank_name: r.get(5)?,
                        cue_names_json: r.get(6)?,
                        linked_awb_path: r.get(7)?,
                        catalog_address: r.get(8)?,
                        content_md5: r.get(9)?,
                        stream_awb_md5: None,
                    })
                })
                .map_err(map_sql_err)?;
            for item in rows {
                let row = item.map_err(map_sql_err)?;
                existing.insert(row.rel.clone(), row);
            }
        }

        let mut rows_to_upsert: Vec<MediaRow> = Vec::new();
        let mut awb_by_md5: HashMap<String, String> = HashMap::new();

        for entry in fs::read_dir(sound_dir)?.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Ok(md) = fs::metadata(&p) else {
                continue;
            };
            let fsize = md.len() as i64;
            let mtime_ns = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(0);
            let rel = entry.file_name().to_string_lossy().replace('\\', "/");
            let cat_addr = addr_by_hash.get(&rel.to_ascii_uppercase()).cloned();

            if let Some(prev) = existing.get(&rel) {
                if prev.size == fsize && prev.mtime_ns == mtime_ns {
                    let mut reused = prev.clone();
                    reused.abs_path = p.to_string_lossy().into_owned();
                    if reused.catalog_address.is_none() {
                        reused.catalog_address = cat_addr;
                    }
                    if reused.magic == "AFS2" {
                        if let Some(m) = &reused.content_md5 {
                            awb_by_md5.insert(m.clone(), reused.abs_path.clone());
                        }
                    }
                    rows_to_upsert.push(reused);
                    continue;
                }
            }

            let Ok(info) = inspect_media_file(&p, true) else {
                continue;
            };
            if info.kind == CriKind::Unknown {
                continue;
            }
            if let Some(m) = &info.awb_md5 {
                awb_by_md5.insert(m.clone(), info.path.clone());
            }
            let bank_name = info.acb.as_ref().and_then(|a| a.bank_name.clone());
            let cue_names_json = info.acb.as_ref().and_then(|a| {
                if a.cue_names.is_empty() {
                    None
                } else {
                    serde_json::to_string(&a.cue_names).ok()
                }
            });
            let stream_awb_md5 = info.acb.as_ref().and_then(|a| a.stream_awb_md5.clone());
            rows_to_upsert.push(MediaRow {
                rel,
                abs_path: info.path,
                magic: info.magic,
                size: fsize,
                mtime_ns,
                bank_name,
                cue_names_json,
                linked_awb_path: None,
                catalog_address: cat_addr,
                content_md5: info.awb_md5,
                stream_awb_md5,
            });
        }

        for row in &mut rows_to_upsert {
            if let Some(s_md5) = &row.stream_awb_md5 {
                if let Some(awb_path) = awb_by_md5.get(s_md5) {
                    row.linked_awb_path = Some(awb_path.clone());
                }
            }
        }

        let tx = self.conn.transaction().map_err(map_sql_err)?;
        let mut stmt = tx
            .prepare(
                "INSERT INTO media_file(installation_id, source, relative_path, abs_path, magic, size, mtime_ns,
                                        bank_name, cue_names_json, linked_awb_path, catalog_address, content_md5)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(installation_id, source, relative_path) DO UPDATE SET
                    abs_path = excluded.abs_path,
                    magic = excluded.magic,
                    size = excluded.size,
                    mtime_ns = excluded.mtime_ns,
                    bank_name = COALESCE(excluded.bank_name, media_file.bank_name),
                    cue_names_json = COALESCE(excluded.cue_names_json, media_file.cue_names_json),
                    linked_awb_path = COALESCE(excluded.linked_awb_path, media_file.linked_awb_path),
                    catalog_address = COALESCE(excluded.catalog_address, media_file.catalog_address),
                    content_md5 = COALESCE(excluded.content_md5, media_file.content_md5)",
            )
            .map_err(map_sql_err)?;
        for r in &rows_to_upsert {
            stmt.execute(params![
                installation_id,
                source,
                r.rel,
                r.abs_path,
                r.magic,
                r.size,
                r.mtime_ns,
                r.bank_name,
                r.cue_names_json,
                r.linked_awb_path,
                r.catalog_address,
                r.content_md5,
            ])
            .map_err(map_sql_err)?;
        }
        drop(stmt);
        tx.commit().map_err(map_sql_err)?;
        Ok(rows_to_upsert.len())
    }

    /// Lookup an L2 derived cache entry and touch `last_access`.
    pub fn get_derived_cache(
        &mut self,
        cache_key: &str,
        expected_dep_fp: Option<&str>,
    ) -> AssetResult<Option<(Option<String>, Option<serde_json::Value>)>> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT location, dep_fingerprint, metadata_json FROM derived_cache WHERE cache_key = ?1",
                params![cache_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(map_sql_err)?;
        let Some((loc, dep_fp, meta_json)) = row else {
            return Ok(None);
        };
        if let Some(exp) = expected_dep_fp {
            if dep_fp.as_deref() != Some(exp) {
                return Ok(None);
            }
        }
        if let Some(p) = &loc {
            if !Path::new(p).is_file() {
                return Ok(None);
            }
        }
        if !self.read_only {
            let _ = self.conn.execute(
                "UPDATE derived_cache SET last_access = ?1 WHERE cache_key = ?2",
                params![utc_now_iso(), cache_key],
            );
        }
        let meta = meta_json.and_then(|s| serde_json::from_str(&s).ok());
        Ok(Some((loc, meta)))
    }

    /// Store an L2 derived cache entry and enforce LRU byte cap.
    pub fn put_derived_cache(
        &mut self,
        cache_key: &str,
        kind: &str,
        dep_fingerprint: Option<&str>,
        location: Option<&Path>,
        size: u64,
        metadata: Option<&serde_json::Value>,
        max_total_bytes: u64,
    ) -> AssetResult<()> {
        self.ensure_writable()?;
        let now = utc_now_iso();
        let loc_str = location.map(|p| p.to_string_lossy().into_owned());
        let meta_str = metadata.map(|m| m.to_string());
        self.conn
            .execute(
                "INSERT INTO derived_cache(cache_key, kind, revision, dep_fingerprint, location, size, last_access, metadata_json)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(cache_key) DO UPDATE SET
                    kind = excluded.kind,
                    revision = excluded.revision,
                    dep_fingerprint = excluded.dep_fingerprint,
                    location = excluded.location,
                    size = excluded.size,
                    last_access = excluded.last_access,
                    metadata_json = excluded.metadata_json",
                params![
                    cache_key,
                    kind,
                    crate::schema::L2_PARSER_REVISION,
                    dep_fingerprint,
                    loc_str,
                    size as i64,
                    now,
                    meta_str,
                ],
            )
            .map_err(map_sql_err)?;
        self.prune_derived_cache_lru(max_total_bytes)?;
        Ok(())
    }

    pub fn prune_derived_cache_lru(&mut self, max_total_bytes: u64) -> AssetResult<usize> {
        self.ensure_writable()?;
        let mut total: u64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(size), 0) FROM derived_cache",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(map_sql_err)?
            .max(0) as u64;
        if total <= max_total_bytes {
            return Ok(0);
        }
        let mut victims: Vec<(String, Option<String>, u64)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT cache_key, location, size FROM derived_cache ORDER BY last_access ASC",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)?.max(0) as u64,
                    ))
                })
                .map_err(map_sql_err)?;
            for item in rows {
                if total <= max_total_bytes {
                    break;
                }
                let (k, loc, sz) = item.map_err(map_sql_err)?;
                total = total.saturating_sub(sz);
                victims.push((k, loc, sz));
            }
        }
        let mut removed = 0usize;
        for (k, loc, _) in victims {
            if let Some(p) = loc {
                let _ = fs::remove_file(p);
            }
            self.conn
                .execute("DELETE FROM derived_cache WHERE cache_key = ?1", params![k])
                .map_err(map_sql_err)?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Return all bundle filenames referenced by any version (used to check bundle existence).
    pub fn find_bundle_in_version(
        &self,
        version_id: i64,
        bundle_file: &str,
    ) -> AssetResult<Option<(i64, String, Option<String>, u64, u32, Availability)>> {
        self.conn
            .query_row(
                "SELECT vb.bundle_id, vb.logical_name, b.content_hash, b.size, b.crc, vb.availability
                 FROM version_bundle vb
                 JOIN bundle b ON b.id = vb.bundle_id
                 WHERE vb.version_id = ?1 AND (vb.bundle_file = ?2 OR vb.logical_name = ?2)
                 LIMIT 1",
                params![version_id, bundle_file],
                |r| {
                    let av: String = r.get(5)?;
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get::<_, i64>(3)?.max(0) as u64,
                        r.get::<_, i64>(4)?.max(0) as u32,
                        Availability::parse(&av).unwrap_or(Availability::Missing),
                    ))
                },
            )
            .optional()
            .map_err(map_sql_err)
    }
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn file_stamp(path: &Path) -> Option<(u64, i128)> {
    let md = fs::metadata(path).ok()?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    Some((md.len(), mtime))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn open_rw_and_ro_share_schema_v2() {
        let dir = std::env::temp_dir().join(format!(
            "hbr_asset_index_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let db_path = dir.join("asset_index.sqlite");

        {
            let db = AssetIndexDb::open_rw(&db_path).unwrap();
            let st = db.index_status().unwrap();
            assert_eq!(st.schema_version, 2);
            assert_eq!(st.bundle_count, 0);
            // Concurrent read-only client opens cleanly while writer lock is held
            let ro = AssetIndexDb::open_ro(&db_path).unwrap();
            assert_eq!(ro.index_status().unwrap().schema_version, 2);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn derived_cache_lru_evicts_oldest() {
        let dir = std::env::temp_dir().join(format!(
            "hbr_asset_index_lru_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("asset_index.sqlite");
        let f1 = dir.join("a.png");
        let f2 = dir.join("b.png");
        fs::write(&f1, vec![1u8; 100]).unwrap();
        fs::write(&f2, vec![2u8; 100]).unwrap();

        let mut db = AssetIndexDb::open_rw(&db_path).unwrap();
        db.put_derived_cache("k1", "thumb", Some("fp1"), Some(&f1), 100, None, 150)
            .unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        db.put_derived_cache("k2", "thumb", Some("fp2"), Some(&f2), 100, None, 150)
            .unwrap();
        assert!(!f1.exists());
        assert!(f2.exists());
        let _ = BTreeMap::<String, String>::new();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keyset_pagination_preserves_all_rows_for_key_asc_and_desc() {
        let dir = std::env::temp_dir().join(format!(
            "hbr_asset_index_page_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("asset_index.sqlite");

        let db = AssetIndexDb::open_rw(&db_path).unwrap();
        db.conn
            .execute(
                "INSERT INTO version(id, source, catalog_source, catalog_digest, possibly_stale, created_at)
                 VALUES(1, 'global', 'installed', 'dig1', 0, '2026-12-11T00:00:00Z')",
                [],
            )
            .unwrap();
        // Insert keys intentionally out of alphabetical ID order, including duplicate keys & colons
        let sample_keys = [
            "ThirdDownload",
            "Assets/Alpha:01.png",
            "ThirdDownload",
            "Assets/Zeta.png",
            "Assets/Alpha:01.png",
            "Assets/Beta.png",
            "FirstDownload",
        ];
        for (idx, k) in sample_keys.iter().enumerate() {
            db.conn
                .execute(
                    "INSERT INTO asset_address(version_id, key, location_ordinal) VALUES(1, ?1, ?2)",
                    params![k, (idx % 2) as i64],
                )
                .unwrap();
        }

        for sort in [SortOrder::IdAsc, SortOrder::KeyAsc, SortOrder::KeyDesc] {
            let mut collected = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let page = db
                    .query(&AssetQuery {
                        kind: QueryKind::Addresses,
                        version_id: Some(1),
                        sort,
                        cursor: cursor.clone(),
                        limit: 2,
                        ..Default::default()
                    })
                    .unwrap();
                for it in &page.items {
                    collected.push((it.id.clone(), it.key.clone()));
                }
                if page.next_cursor.is_none() {
                    break;
                }
                cursor = page.next_cursor;
            }
            assert_eq!(
                collected.len(),
                sample_keys.len(),
                "dropped or duplicated rows under sort={sort:?}"
            );
            let unique_ids: HashSet<String> = collected.iter().map(|(id, _)| id.clone()).collect();
            assert_eq!(unique_ids.len(), sample_keys.len());
            if sort == SortOrder::KeyAsc {
                for w in collected.windows(2) {
                    assert!(w[0].1 <= w[1].1);
                }
            } else if sort == SortOrder::KeyDesc {
                for w in collected.windows(2) {
                    assert!(w[0].1 >= w[1].1);
                }
            }
        }
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }
}
