//! Normalized SQLite L0/L1/L2 asset index engine in Rust.
//!
//! Shares the exact SQLite schema v2 as `hbrip/index_db.py` so Python and Rust
//! tooling operate over the same database seamlessly.

pub mod lock;
pub mod schema;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, UNIX_EPOCH};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use hbr_asset_types::{
    utc_now_iso, AssetError, AssetErrorCode, AssetMetadata, AssetPage, AssetQuery, AssetRef,
    AssetResult, AssetSummary, Availability, CatalogSource, ContentVersion, DependencyStatus,
    IndexCoverage, MissingDependency, ObjectMetaSummary, QueryKind, SortOrder,
};
use hbr_catalog::{
    is_sound_backed_relative_path, sound_file_hash_name, BundleResolutionReport, Catalog,
    EffectiveCatalogSelection, RoutingDiscrepancy,
};
use hbr_media::{inspect_media_file, CriKind};
use hbr_unity_meta::{scan_bundle, BundleScanOutput};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::lock::SingleWriterLock;
use crate::schema::{
    class_id_to_name, class_name_to_id, L0_PARSER_REVISION, L1_PARSER_REVISION, L2_PARSER_REVISION,
    SCHEMA_SQL, SCHEMA_VERSION, STANDARD_UNITY_CLASSES,
};

type FileStamp = (u64, i128);
type RawL1WorkItem = (
    i64,
    String,
    u64,
    Option<FileStamp>,
    Option<std::result::Result<BundleScanOutput, hbr_unity_meta::error::MetaError>>,
    Option<FileStamp>,
    Option<Vec<u8>>,
);
type MediaQueryRow = (
    String,
    String,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
);
type AddrMetaRow = (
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
);
type DepQueryRow = (i64, String, Option<String>, Option<String>, String, i64, i64);
type BundleVersionLookup = (i64, String, Option<String>, u64, u32, Availability);
type DerivedCacheEntry = (Option<String>, Option<serde_json::Value>);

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_assets_error: Option<String>,
    #[serde(default)]
    pub discrepancy_count: usize,
    #[serde(default)]
    pub matched_sound_files: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discrepancies_sample: Vec<RoutingDiscrepancy>,
    pub total_bundles: usize,
    pub new_bundles: usize,
    pub reused_indexed_bundles: usize,
    pub addresses_count: usize,
    pub dependencies_count: usize,
    pub availability_counts: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct L1ScanProgress {
    pub scanned: u64,
    pub total: Option<u64>,
    pub failed: u64,
    pub bytes_read: u64,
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
    #[serde(default)]
    pub bytes_read: u64,
    pub cancelled: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub version_changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceStats {
    pub page_size: u64,
    pub page_count: u64,
    pub freelist_count: u64,
    pub total_bytes: u64,
    pub reclaimable_bytes: u64,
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
    l0_revision_changed: bool,
    _writer_lock: Option<SingleWriterLock>,
}

fn map_sql_err(e: rusqlite::Error) -> AssetError {
    AssetError::internal(format!("sqlite error: {e}"))
}

impl AssetIndexDb {
    pub fn open_rw(path: impl AsRef<Path>) -> AssetResult<Self> {
        Self::open_with_timeout(path, Duration::from_secs(10))
    }

    pub fn try_open_rw(path: impl AsRef<Path>) -> AssetResult<Self> {
        Self::open_with_timeout(path, Duration::ZERO)
    }

    fn open_with_timeout(path: impl AsRef<Path>, timeout: Duration) -> AssetResult<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let writer_lock = SingleWriterLock::acquire(&path, timeout)?;
        let mut conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(map_sql_err)?;
        conn.busy_timeout(timeout)
            .map_err(map_sql_err)?;
        // Enable WAL when filesystem supports it, with bounded checkpoint/file growth (02 §5)
        let _ = conn.execute_batch("PRAGMA journal_mode=WAL;");
        conn.execute_batch(
            "PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-65536;
             PRAGMA wal_autocheckpoint=1000;
             PRAGMA journal_size_limit=67108864;",
        )
        .map_err(map_sql_err)?;

        let l0_revision_changed = Self::verify_or_init_schema(&mut conn)?;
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
            l0_revision_changed,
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
            l0_revision_changed: false,
            _writer_lock: None,
        })
    }

    /// Keep multi-statement resource lookups on the same committed snapshot.
    pub fn open_snapshot(path: impl AsRef<Path>) -> AssetResult<Self> {
        let db = Self::open_ro(path)?;
        db.conn.execute_batch("BEGIN DEFERRED").map_err(map_sql_err)?;
        Ok(db)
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

    /// Atomically initialize or migrate schema v1 -> v2 inside an IMMEDIATE transaction.
    /// Returns `true` if `l0_parser_revision` in the DB was older than `L0_PARSER_REVISION`.
    fn verify_or_init_schema(conn: &mut Connection) -> AssetResult<bool> {
        let has_meta: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
                [],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        let mut prev_l0_rev: Option<i64> = None;
        if has_meta {
            let ver_val: Option<String> = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'schema_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            if let Some(v) = ver_val {
                let parsed = v.parse::<u32>().unwrap_or(0);
                // Allow v1 -> v2 upgrade; reject unknown/future versions cleanly
                if parsed == 0 || parsed > SCHEMA_VERSION {
                    return Err(AssetError::protocol_mismatch(format!(
                        "incompatible index schema_version {parsed} (supported <= {SCHEMA_VERSION})"
                    )));
                }
            }
            prev_l0_rev = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'l0_parser_revision'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .and_then(|s| s.parse::<i64>().ok());
        }

        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute_batch(SCHEMA_SQL).map_err(map_sql_err)?;
        Self::migrate_catalog_snapshot_columns(&tx)?;
        Self::migrate_media_file_columns(&tx)?;
        let now = utc_now_iso();
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )
        .map_err(map_sql_err)?;
        // Preserve stored l0_parser_revision until ingest_l0 actually re-ingests L0 rows!
        tx.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('l0_parser_revision', ?1)",
            params![L0_PARSER_REVISION.to_string()],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('l1_parser_revision', ?1)",
            params![L1_PARSER_REVISION.to_string()],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('l2_parser_revision', ?1)",
            params![L2_PARSER_REVISION.to_string()],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('created_at', ?1)",
            params![now],
        )
        .map_err(map_sql_err)?;
        {
            let mut ins_type = tx
                .prepare("INSERT OR IGNORE INTO type_dict(name, class_id) VALUES(?1, ?2)")
                .map_err(map_sql_err)?;
            for &(cid, name) in STANDARD_UNITY_CLASSES {
                ins_type.execute(params![name, cid]).map_err(map_sql_err)?;
            }
        }
        tx.commit().map_err(map_sql_err)?;
        Ok(prev_l0_rev.map(|r| r != L0_PARSER_REVISION).unwrap_or(false))
    }

    fn migrate_catalog_snapshot_columns(tx: &rusqlite::Transaction<'_>) -> AssetResult<()> {
        let mut cols = HashSet::new();
        {
            let mut stmt = tx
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
            tx.execute_batch(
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
            tx.execute(
                "ALTER TABLE catalog_snapshot ADD COLUMN raw_size INTEGER",
                [],
            )
            .map_err(map_sql_err)?;
        }
        Ok(())
    }

    fn migrate_media_file_columns(tx: &rusqlite::Transaction<'_>) -> AssetResult<()> {
        let mut cols = HashSet::new();
        {
            let mut stmt = tx
                .prepare("PRAGMA table_info(media_file)")
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(map_sql_err)?;
            for item in rows {
                cols.insert(item.map_err(map_sql_err)?);
            }
        }
        if !cols.is_empty() && !cols.contains("stream_awb_md5") {
            tx.execute(
                "ALTER TABLE media_file ADD COLUMN stream_awb_md5 TEXT",
                [],
            )
            .map_err(map_sql_err)?;
        }
        Ok(())
    }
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
        self.latest_version_id_for_source(None)
    }

    pub fn latest_version_id_for_source(&self, source: Option<&str>) -> AssetResult<Option<i64>> {
        if let Some(src) = source.map(str::trim).filter(|s| !s.is_empty()) {
            let exact: Option<i64> = self
                .conn
                .query_row(
                    "SELECT COALESCE(MAX(CASE WHEN id = (SELECT value FROM meta WHERE key = 'active_version:' || ?1)
                        THEN id END), MAX(id)) FROM version WHERE source = ?1",
                    params![src],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            if exact.is_some() || !src.eq_ignore_ascii_case("global") {
                return Ok(exact);
            }
        }
        self.conn
            .query_row("SELECT COALESCE(MAX(CASE WHEN id = (SELECT value FROM meta WHERE key = 'active_version')
                        THEN id END), MAX(id)) FROM version", [], |r| r.get(0))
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

        if let Some(raw) = raw_catalog_bytes {
            if hex_lower(&Sha256::digest(raw)) != selection.catalog_digest {
                return Err(AssetError::version_changed("catalog changed while opening it"));
            }
        }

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

        tx.execute("INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
            params![format!("version:{version_id}:installation"), installation_id]).map_err(map_sql_err)?;
        for key in ["active_version".to_owned(), format!("active_version:{}", selection.channel)] {
            tx.execute("INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
                params![key, version_id.to_string()]).map_err(map_sql_err)?;
        }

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

        let mut prior_load_failed_bids: HashSet<i64> = HashSet::new();
        {
            let mut stmt = tx
                .prepare("SELECT DISTINCT bundle_id FROM version_bundle WHERE availability = 'load_failed'")
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, i64>(0))
                .map_err(map_sql_err)?;
            for item in rows {
                prior_load_failed_bids.insert(item.map_err(map_sql_err)?);
            }
        }
        let mut prior_lf_stamps: HashMap<(i64, String), (Option<i64>, Option<i64>)> = HashMap::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT bundle_id, source, size, mtime_ns FROM local_file WHERE installation_id = ?1",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![installation_id], |r| {
                    Ok((
                        (r.get::<_, i64>(0)?, r.get::<_, String>(1)?),
                        (r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?),
                    ))
                })
                .map_err(map_sql_err)?;
            for item in rows {
                let (k, v) = item.map_err(map_sql_err)?;
                prior_lf_stamps.insert(k, v);
            }
        }

        let mut bundle_ids: HashMap<String, i64> = HashMap::with_capacity(resolution.bundles.len());
        // SQLite v2 keys version_bundle by content. Scope duplicate locators
        // separately so upserting an alias cannot overwrite the first location.
        let mut seen_content = HashSet::new();
        let mut has_aliases = false;
        let mut new_bundles = 0usize;
        let mut reused_indexed_bundles = 0usize;

        {
            let mut ins_bundle = tx
                .prepare(
                    "INSERT INTO bundle(identity, bundle_name, content_hash, size, crc, parser_revision, status, updated_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(map_sql_err)?;
            let mut upd_bundle_status = tx
                .prepare("UPDATE bundle SET status = ?1, parser_revision = ?2, updated_at = ?3 WHERE id = ?4")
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
                            WHEN version_bundle.availability = 'load_failed'
                                 AND excluded.availability IN ('installed','cached','fetched')
                                 AND (SELECT status FROM bundle WHERE id = excluded.bundle_id) = 'failed'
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
                let mut identity = rec.identity;
                if !seen_content.insert(identity) {
                    has_aliases = true;
                    let mut hash = Sha256::new();
                    hash.update(b"hbrip:alias:v1");
                    hash.update(identity);
                    hash.update(bfile.as_bytes());
                    identity = hash.finalize().into();
                }
                let is_local = rec.availability.is_locally_readable();
                let is_sound_backed = is_sound_backed_relative_path(rec.relative_path.as_deref());
                let (bid, bundle_load_failed) = if let Some((id, status, prev)) =
                    existing_bundles.get(&identity[..]).cloned()
                {
                    let mut load_failed =
                        status == "failed" && prior_load_failed_bids.contains(&id);
                    if is_sound_backed {
                        if status != "indexed" || prev != L1_PARSER_REVISION {
                            upd_bundle_status
                                .execute(params!["indexed", L1_PARSER_REVISION, now, id])
                                .map_err(map_sql_err)?;
                        } else {
                            reused_indexed_bundles += 1;
                        }
                        load_failed = false;
                    } else if status == "indexed" && prev == L1_PARSER_REVISION {
                        let changed = rec.source_kind.as_ref().and_then(|sk|
                            prior_lf_stamps.get(&(id, sk.clone()))
                        ).is_some_and(|old| *old != (rec.file_size.map(|s| s as i64), rec.mtime_ns));
                        if changed {
                            upd_bundle_status.execute(params!["stale", prev, now, id]).map_err(map_sql_err)?;
                        } else {
                            reused_indexed_bundles += 1;
                        }
                    } else if status == "indexed" && prev != L1_PARSER_REVISION {
                        upd_bundle_status
                            .execute(params!["stale", prev, now, id])
                            .map_err(map_sql_err)?;
                    } else if status == "unavailable" && is_local {
                        upd_bundle_status
                            .execute(params!["pending", prev, now, id])
                            .map_err(map_sql_err)?;
                    } else if status == "failed" && is_local {
                        if let Some(sk) = &rec.source_kind {
                            let cur_stamp = (rec.file_size.map(|s| s as i64), rec.mtime_ns);
                            if let Some(prev_stamp) = prior_lf_stamps.get(&(id, sk.clone())) {
                                if *prev_stamp != cur_stamp {
                                    // Repaired/updated file on disk -> reset failed bundle for rescan
                                    upd_bundle_status
                                        .execute(params!["stale", prev, now, id])
                                        .map_err(map_sql_err)?;
                                    prior_load_failed_bids.remove(&id);
                                    load_failed = false;
                                }
                            }
                        }
                    }
                    (id, load_failed)
                } else {
                    new_bundles += 1;
                    let (init_status, init_rev) = if is_sound_backed {
                        ("indexed", L1_PARSER_REVISION)
                    } else if is_local {
                        ("pending", 0)
                    } else {
                        ("unavailable", 0)
                    };
                    ins_bundle
                        .execute(params![
                            &identity[..],
                            rec.logical_name,
                            rec.catalog_hash,
                            rec.catalog_size as i64,
                            rec.catalog_crc as i64,
                            init_rev,
                            init_status,
                            now,
                        ])
                        .map_err(map_sql_err)?;
                    let id = tx.last_insert_rowid();
                    existing_bundles.insert(
                        identity.to_vec(),
                        (id, init_status.to_string(), init_rev),
                    );
                    (id, false)
                };
                bundle_ids.insert(bfile.clone(), bid);

                // Preserve `load_failed` across versions only when previously confirmed load_failed & unchanged on disk
                let eff_avail = if bundle_load_failed && is_local {
                    Availability::LoadFailed
                } else {
                    rec.availability
                };
                let listed = rec.listed_local.map(|b| if b { 1i64 } else { 0i64 });
                ins_vb
                    .execute(params![
                        version_id,
                        bid,
                        rec.logical_name,
                        rec.bundle_file,
                        rec.internal_id,
                        eff_avail.as_str(),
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

        // Re-ingest L0 rows when `L0_PARSER_REVISION` changed for this version (matches Python)
        let ver_l0_key = format!("version:{version_id}:l0_parser_revision");
        let stored_ver_l0_rev: Option<i64> = tx
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![&ver_l0_key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .and_then(|s| s.parse::<i64>().ok());
        let stored_global_l0_rev: Option<i64> = tx
            .query_row(
                "SELECT value FROM meta WHERE key = 'l0_parser_revision'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .and_then(|s| s.parse::<i64>().ok());
        let aliases_changed = if has_aliases {
            // Rebuild mappings once for v2 databases that had collapsed aliases.
            tx.execute("INSERT OR IGNORE INTO meta(key,value) VALUES(?1,'1')",
                [format!("version:{version_id}:alias_mapping")]).map_err(map_sql_err)? != 0
        } else {
            false
        };
        let need_l0_reingest = aliases_changed || self.l0_revision_changed
            || stored_ver_l0_rev
                .or(stored_global_l0_rev)
                .map(|r| r != L0_PARSER_REVISION)
                .unwrap_or(false);
        if need_l0_reingest && existing_ver_addrs > 0 {
            tx.execute(
                "DELETE FROM asset_address WHERE version_id = ?1",
                params![version_id],
            )
            .map_err(map_sql_err)?;
            tx.execute(
                "DELETE FROM dependency WHERE version_id = ?1",
                params![version_id],
            )
            .map_err(map_sql_err)?;
        }

        let (addresses_count, dependencies_count) =
            if existing_ver.is_some() && existing_ver_addrs > 0 && !need_l0_reingest {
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

        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
            params![&ver_l0_key, L0_PARSER_REVISION.to_string()],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('l0_parser_revision', ?1)",
            params![L0_PARSER_REVISION.to_string()],
        )
        .map_err(map_sql_err)?;

        tx.commit().map_err(map_sql_err)?;
        self.l0_revision_changed = false;

        let matched_sound_files = resolution
            .discrepancies
            .iter()
            .filter(|d| d.has_sound_file)
            .count();
        let discrepancies_sample: Vec<RoutingDiscrepancy> = resolution
            .discrepancies
            .iter()
            .filter(|d| !d.has_sound_file)
            .take(50)
            .cloned()
            .collect();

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
            local_assets_error: resolution.local_assets.error.clone(),
            discrepancy_count: resolution.discrepancies.len(),
            matched_sound_files,
            discrepancies_sample,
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
                "SELECT bundle_id FROM version_bundle WHERE version_id = ?1 AND (bundle_file = ?2 OR logical_name = ?2) LIMIT 1",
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
            "UPDATE bundle SET status = CASE WHEN status IN ('unavailable', 'failed') THEN 'pending' ELSE status END,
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
        self.store_l1_scan_with_digest(bundle_id, scan, None)
    }

    pub fn store_l1_scan_with_digest(
        &mut self,
        bundle_id: i64,
        scan: &BundleScanOutput,
        verified_digest: Option<&[u8]>,
    ) -> AssetResult<()> {
        let physical = file_stamp(Path::new(&scan.path)).map(|stamp| (scan.path.as_str(), stamp));
        self.commit_scan(bundle_id, scan, verified_digest, physical)
    }

    fn store_scanned_file(&mut self, bid: i64, scan: &BundleScanOutput, digest: Option<&[u8]>,
                          path: &str, stamp: FileStamp, require_digest: bool) -> AssetResult<()> {
        if file_stamp(Path::new(path)) != Some(stamp) || (require_digest && digest.is_none()) {
            self.conn.execute("UPDATE bundle SET status='stale' WHERE id=?1", [bid]).map_err(map_sql_err)?;
            return Err(AssetError::version_changed(format!("cannot verify stable file: {path}")));
        }
        if let Some(actual) = digest {
            let expected: Option<Vec<u8>> = self.conn.query_row(
                "SELECT verified_digest FROM local_file WHERE bundle_id=?1 AND abs_path=?2
                 AND verified_digest IS NOT NULL LIMIT 1", params![bid, path], |r| r.get(0)
            ).optional().map_err(map_sql_err)?;
            if expected.as_deref().is_some_and(|old| old != actual) {
                // Keep the previous L1 rows for history. Never publish replacement
                // bytes under an already verified identity.
                self.record_l1_error(bid, None, "digest_mismatch", "local file digest changed", false)?;
                return Err(AssetError::version_changed(format!("bundle digest mismatch: {path}")));
            }
        }
        self.commit_scan(bid, scan, digest, Some((path, stamp)))
    }

    fn commit_scan(&mut self, bundle_id: i64, scan: &BundleScanOutput,
                   verified_digest: Option<&[u8]>, physical: Option<(&str, FileStamp)>) -> AssetResult<()> {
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
        // Restore any previously `load_failed` version_bundle rows back to their physical availability on retry success
        let restored_avail: Option<String> = tx
            .query_row(
                "SELECT CASE source WHEN 'install' THEN 'installed' WHEN 'cache' THEN 'cached' ELSE 'fetched' END
                 FROM local_file
                 WHERE bundle_id = ?1
                 ORDER BY CASE source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                 LIMIT 1",
                params![bundle_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        if let Some(av) = restored_avail {
            tx.execute(
                "UPDATE version_bundle SET availability = ?1
                 WHERE bundle_id = ?2 AND availability IN ('load_failed', 'missing')",
                params![av, bundle_id],
            )
            .map_err(map_sql_err)?;
        }
        if let Some((path, (size, mtime))) = physical {
            tx.execute(
                "UPDATE local_file SET verified_digest = COALESCE(?1, verified_digest), size = ?4, mtime_ns = ?5
                 WHERE bundle_id = ?2 AND abs_path = ?3",
                params![verified_digest, bundle_id, path, size as i64, mtime as i64],
            )
            .map_err(map_sql_err)?;
        }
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
        if error_code == "digest_mismatch" {
            tx.execute("UPDATE version_bundle SET availability='load_failed' WHERE bundle_id=?1
                        AND availability IN ('installed','cached','fetched')", [bundle_id])
                .map_err(map_sql_err)?;
        }
        if let Some(vid) = version_id {
            if error_code == "file_missing" {
                tx.execute(
                    "UPDATE version_bundle SET availability = 'missing'
                     WHERE version_id = ?1 AND bundle_id = ?2",
                    params![vid, bundle_id],
                )
                .map_err(map_sql_err)?;
            } else if mark_load_failed {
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
}

#[derive(Default)]
pub struct L1ScanOptions<'a> {
    pub version_id: Option<i64>,
    pub standalone_only: bool,
    pub only_bundle_files: Option<&'a [String]>,
    pub priority_bundle_files: Option<&'a [String]>,
    pub limit: Option<usize>,
    pub workers: usize,
    pub include_failed: bool,
    pub verify_digests: bool,
    pub cancel: Option<&'a AtomicBool>,
    pub pause: Option<&'a dyn Fn() -> bool>,
    pub on_progress: Option<&'a dyn Fn(&L1ScanProgress)>,
}

/// Scan pending locally-available bundles in-process using `hbr-unity-meta` (zero Python).
impl AssetIndexDb {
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
    /// Full-featured streaming L1 scan supporting priority bundles, completion-order SQLite writes,
    /// progress callbacks, `verified_digest` on size anomalies, `include_failed` retry, and
    /// mid-scan `version_changed` detection.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn scan_l1_pending_with_options(
        &mut self,
        version_id: Option<i64>,
        only_bundle_files: Option<&[String]>,
        limit: Option<usize>,
        workers: usize,
        cancel: Option<&AtomicBool>,
        pause: Option<&dyn Fn() -> bool>,
        fallback: Option<&mut dyn FnMut(&Path) -> AssetResult<BundleScanOutput>>,
    ) -> AssetResult<L1ScanSummary> {
        let opts = L1ScanOptions {
            version_id,
            standalone_only: false,
            only_bundle_files,
            priority_bundle_files: None,
            limit,
            workers,
            include_failed: false,
            verify_digests: false,
            cancel,
            pause,
            on_progress: None,
        };
        self.scan_l1_pending_advanced(&opts, fallback)
    }

    /// Full-featured streaming L1 scan supporting priority bundles, completion-order SQLite writes,
    /// progress callbacks, `verified_digest` on size anomalies, `include_failed` retry, and
    /// mid-scan `version_changed` detection.
    #[allow(clippy::type_complexity)]
    pub fn scan_l1_pending_advanced(
        &mut self,
        opts: &L1ScanOptions<'_>,
        mut fallback: Option<&mut dyn FnMut(&Path) -> AssetResult<BundleScanOutput>>,
    ) -> AssetResult<L1ScanSummary> {
        self.ensure_writable()?;
        let initial_latest_vid = self.latest_version_id()?;
        let vid_opt = if opts.standalone_only {
            None
        } else {
            Some(match opts.version_id {
                Some(v) => v,
                None => initial_latest_vid
                    .ok_or_else(|| AssetError::index_incomplete("no catalog version ingested yet"))?,
            })
        };

        // Candidate tuple: (bundle_id, bundle_file, abs_path, catalog_size)
        let mut recheck = HashSet::new();
        let mut candidates: Vec<(i64, String, String, u64)> = Vec::new();
        {
            let filter_set: Option<HashSet<&str>> = opts
                .only_bundle_files
                .map(|list| list.iter().map(String::as_str).collect());

            if let Some(vid) = vid_opt {
                let avail_clause = if opts.include_failed {
                    "vb.availability IN ('installed', 'cached', 'fetched', 'load_failed')"
                } else {
                    "vb.availability IN ('installed', 'cached', 'fetched')"
                };
                let sql = format!(
                    "SELECT vb.bundle_id, vb.bundle_file, chosen.abs_path,
                            b.status, b.parser_revision, b.size, chosen.size, chosen.mtime_ns
                     FROM version_bundle vb
                     JOIN bundle b ON b.id = vb.bundle_id
                     LEFT JOIN local_file chosen ON chosen.id = (
                         SELECT lf.id FROM local_file lf
                         WHERE lf.bundle_id = vb.bundle_id
                           AND lf.relative_path NOT LIKE 'Sound/%'
                           AND lf.relative_path NOT LIKE 'persistent/Sound/%'
                         ORDER BY CASE WHEN lf.installation_id = ?2 THEN 0 ELSE 1 END,
                                  CASE lf.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END, lf.id
                         LIMIT 1)
                     WHERE vb.version_id = ?1
                       AND {avail_clause}
                     ORDER BY vb.bundle_id ASC"
                );
                let mut stmt = self.conn.prepare(&sql).map_err(map_sql_err)?;
                let rows = stmt
                    .query_map(params![vid, self.installation_for_version(Some(vid))?], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, Option<i64>>(6)?,
                            r.get::<_, Option<i64>>(7)?,
                        ))
                    })
                    .map_err(map_sql_err)?;

                for row in rows {
                    let (bid, bfile, abs_path, status, rev, cat_sz, size, mtime) = row.map_err(map_sql_err)?;
                    if let Some(fset) = &filter_set {
                        if !fset.contains(bfile.as_str()) {
                            continue;
                        }
                    }
                    if status == "indexed" && rev == L1_PARSER_REVISION && !opts.verify_digests {
                        // A direct index/build need not be preceded by catalog/open.
                        let Some(path) = abs_path.as_deref() else { continue };
                        let stored = size.zip(mtime).map(|(s, t)| (s as u64, t as i128));
                        if stored.is_some() && file_stamp(Path::new(path)) == stored {
                            continue;
                        }
                    }
                    if status == "stale" || status == "failed" || status == "indexed" {
                        recheck.insert(bid);
                    }
                    if !opts.include_failed && status == "failed" {
                        continue;
                    }
                    if let Some(p) = abs_path {
                        candidates.push((bid, bfile, p, cat_sz.max(0) as u64));
                    }
                }
            } else {
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT b.id, b.bundle_name,
                                (SELECT lf.abs_path FROM local_file lf
                                 WHERE lf.bundle_id = b.id
                                   AND lf.relative_path NOT LIKE 'Sound/%'
                                   AND lf.relative_path NOT LIKE 'persistent/Sound/%'
                                 ORDER BY CASE lf.source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                                 LIMIT 1) AS abs_path,
                                b.status, b.parser_revision, b.size
                         FROM bundle b
                         WHERE EXISTS (
                             SELECT 1 FROM local_file lf
                             WHERE lf.bundle_id = b.id
                               AND lf.relative_path NOT LIKE 'Sound/%'
                               AND lf.relative_path NOT LIKE 'persistent/Sound/%'
                         )
                         ORDER BY b.id ASC",
                    )
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map([], |r| {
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

                for row in rows {
                    let (bid, bfile, abs_path, status, rev, cat_sz) = row.map_err(map_sql_err)?;
                    if let Some(fset) = &filter_set {
                        if !fset.contains(bfile.as_str()) {
                            continue;
                        }
                    }
                    if status == "indexed" && rev == L1_PARSER_REVISION && !opts.verify_digests {
                        continue;
                    }
                    if status == "stale" || status == "failed" || status == "indexed" {
                        recheck.insert(bid);
                    }
                    if !opts.include_failed && status == "failed" {
                        continue;
                    }
                    if let Some(p) = abs_path {
                        candidates.push((bid, bfile, p, cat_sz.max(0) as u64));
                    }
                }
            }
        }

        // Prioritize user-selected/requested bundles first (02 §7)
        if let Some(prio_list) = opts.priority_bundle_files {
            if !prio_list.is_empty() {
                let prio_set: HashSet<&str> = prio_list.iter().map(String::as_str).collect();
                candidates.sort_by_key(|(bid, bfile, _, _)| {
                    if prio_set.contains(bfile.as_str()) {
                        (0u8, *bid)
                    } else {
                        (1u8, *bid)
                    }
                });
            }
        }

        let mut summary = L1ScanSummary::default();
        let total_candidates = candidates.len();
        let take_n = opts.limit.unwrap_or(total_candidates).min(total_candidates);
        candidates.truncate(take_n);
        let planned_total = Some(candidates.len() as u64);

        let n_workers = opts.workers.clamp(1, 16);
        let verify_digests = opts.verify_digests;
        let mut work_res: AssetResult<()> = Ok(());

        // Stream results in completion order to the sole SQLite writer on the main thread
        let run_stream: AssetResult<()> = (|| {
            if candidates.is_empty() {
                return Ok(());
            }
            if let Some(flag) = opts.cancel {
                if flag.load(Ordering::Relaxed) {
                    summary.cancelled = true;
                    return Ok(());
                }
            }
            if let Some(should_pause) = opts.pause {
                if should_pause() {
                    summary.paused = true;
                    return Ok(());
                }
            }

            // Bounded streaming window so we never hold all candidates in 'indexing' state at once
            let window = (n_workers * 8).max(8);
            for chunk in candidates.chunks(window) {
                if let Some(flag) = opts.cancel {
                    if flag.load(Ordering::Relaxed) {
                        summary.cancelled = true;
                        break;
                    }
                }
                if let Some(should_pause) = opts.pause {
                    if should_pause() {
                        summary.paused = true;
                        break;
                    }
                }
                if opts.version_id.is_none() {
                    if let Ok(cur_latest) = self.latest_version_id() {
                        if cur_latest != initial_latest_vid {
                            summary.version_changed = true;
                            return Err(AssetError::version_changed(
                                "catalog version changed during L1 scan; requeue required",
                            ));
                        }
                    }
                }

                {
                    let tx = self.conn.transaction().map_err(map_sql_err)?;
                    {
                        let mut st = tx
                            .prepare("UPDATE bundle SET status = 'indexing' WHERE id = ?1")
                            .map_err(map_sql_err)?;
                        for (bid, _, _, _) in chunk {
                            let _ = st.execute(params![bid]);
                        }
                    }
                    tx.commit().map_err(map_sql_err)?;
                }

                // Process items in completion order via bounded sync_channel
                let next_idx = std::sync::atomic::AtomicUsize::new(0);
                let stop_flag = AtomicBool::new(false);
                let (tx_res, rx_res) = mpsc::sync_channel::<RawL1WorkItem>((n_workers * 2).max(4));
                let worker_count = n_workers.min(chunk.len());

                let mut inner_err: Option<AssetError> = None;
                std::thread::scope(|s| {
                    for _ in 0..worker_count {
                        let tx_w = tx_res.clone();
                        let next_ref = &next_idx;
                        let stop_ref = &stop_flag;
                        let cancel_ref = opts.cancel;
                        let recheck = &recheck;
                        s.spawn(move || loop {
                            if stop_ref.load(Ordering::Relaxed) {
                                break;
                            }
                            if let Some(flag) = cancel_ref {
                                if flag.load(Ordering::Relaxed) {
                                    stop_ref.store(true, Ordering::Relaxed);
                                    break;
                                }
                            }
                            let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                            if idx >= chunk.len() {
                                break;
                            }
                            let (bid, _, abs_path, cat_sz) = &chunk[idx];
                            let p = Path::new(abs_path);
                            let before = file_stamp(p);
                            let item: RawL1WorkItem = if before.is_none() {
                                (*bid, abs_path.clone(), *cat_sz, None, None, None, None)
                            } else {
                                let res = scan_bundle(p);
                                let after = file_stamp(p);
                                let digest = if res.is_ok()
                                    && after == before
                                    && (verify_digests || recheck.contains(bid)
                                        || (*cat_sz > 0
                                            && before.map(|(sz, _)| sz != *cat_sz).unwrap_or(false)))
                                {
                                    sha256_file_bytes(p).ok()
                                } else {
                                    None
                                };
                                (*bid, abs_path.clone(), *cat_sz, before, Some(res), after, digest)
                            };
                            if tx_w.send(item).is_err() {
                                break;
                            }
                        });
                    }
                    drop(tx_res);

                    // Main thread receives items immediately as workers finish and writes to SQLite
                    for (bid, abs_path, cat_sz, before, res_opt, after, digest) in rx_res {
                        if let Some(flag) = opts.cancel {
                            if flag.load(Ordering::Relaxed) {
                                summary.cancelled = true;
                                stop_flag.store(true, Ordering::Relaxed);
                            }
                        }
                        if let Some(should_pause) = opts.pause {
                            if should_pause() {
                                summary.paused = true;
                                stop_flag.store(true, Ordering::Relaxed);
                            }
                        }
                        let Some(before_stamp) = before else {
                            summary.failed += 1;
                            if let Err(e) = self.record_l1_error(
                                bid,
                                vid_opt,
                                "file_missing",
                                &format!("bundle file not found: {abs_path}"),
                                false,
                            ) {
                                inner_err = Some(e);
                                stop_flag.store(true, Ordering::Relaxed);
                                break;
                            }
                            continue;
                        };
                        summary.bytes_read = summary.bytes_read.saturating_add(before_stamp.0);
                        if after != Some(before_stamp) {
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
                        let step_res: AssetResult<()> = match res {
                            Ok(out) => {
                                self.store_scanned_file(bid, &out, digest.as_deref(), &abs_path, before_stamp, verify_digests || recheck.contains(&bid)).map(
                                    |()| {
                                        summary.scanned += 1;
                                    },
                                )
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
                                        let Some(fb_b) = fb_before else {
                                            summary.failed += 1;
                                            if let Err(e) = self.record_l1_error(
                                                bid,
                                                vid_opt,
                                                "file_missing",
                                                &format!("bundle vanished before fallback: {abs_path}"),
                                                false,
                                            ) {
                                                inner_err = Some(e);
                                                stop_flag.store(true, Ordering::Relaxed);
                                                break;
                                            }
                                            continue;
                                        };
                                        let fb_res = fb(p);
                                        let fb_after = file_stamp(p);
                                        if fb_after != Some(fb_b) {
                                            let _ = self.conn.execute(
                                                "UPDATE bundle SET status = 'stale', updated_at = ?1 WHERE id = ?2",
                                                params![utc_now_iso(), bid],
                                            );
                                            summary.skipped_mutated += 1;
                                            continue;
                                        }
                                        match fb_res {
                                            Ok(fb_out) => {
                                                let fb_digest = if verify_digests || recheck.contains(&bid)
                                                    || (cat_sz > 0 && fb_b.0 != cat_sz)
                                                {
                                                    sha256_file_bytes(p).ok()
                                                } else {
                                                    None
                                                };
                                                self.store_scanned_file(
                                                    bid, &fb_out, fb_digest.as_deref(), &abs_path, fb_b,
                                                    verify_digests || recheck.contains(&bid),
                                                )
                                                .map(|()| {
                                                    summary.scanned += 1;
                                                    summary.fallback_scanned += 1;
                                                })
                                            }
                                            Err(fb_err) => {
                                                summary.failed += 1;
                                                summary.unsupported += 1;
                                                let mark_lf = !matches!(
                                                    fb_err.code,
                                                    AssetErrorCode::Cancelled
                                                        | AssetErrorCode::ComponentMissing
                                                        | AssetErrorCode::VersionChanged
                                                        | AssetErrorCode::IoError
                                                );
                                                self.record_l1_error(
                                                    bid,
                                                    vid_opt,
                                                    err.code(),
                                                    &format!("{err}; fallback failed: {fb_err}"),
                                                    mark_lf,
                                                )
                                            }
                                        }
                                    } else {
                                        summary.unsupported += 1;
                                        self.record_l1_error(
                                            bid,
                                            vid_opt,
                                            err.code(),
                                            &err.to_string(),
                                            false,
                                        )
                                    }
                                } else {
                                    summary.failed += 1;
                                    self.record_l1_error(
                                        bid,
                                        vid_opt,
                                        err.code(),
                                        &err.to_string(),
                                        true,
                                    )
                                }
                            }
                        };
                        if let Err(e) = step_res {
                            inner_err = Some(e);
                            stop_flag.store(true, Ordering::Relaxed);
                            break;
                        }
                        if let Some(cb) = opts.on_progress {
                            cb(&L1ScanProgress {
                                scanned: summary.scanned as u64,
                                total: planned_total,
                                failed: summary.failed as u64,
                                bytes_read: summary.bytes_read,
                            });
                        }
                    }
                });

                if let Some(e) = inner_err {
                    return Err(e);
                }
                if let Some(flag) = opts.cancel {
                    if flag.load(Ordering::Relaxed) {
                        summary.cancelled = true;
                        break;
                    }
                }
                if summary.paused {
                    break;
                }
            }
            Ok(())
        })();

        // Always reset any bundle left in 'indexing' back to 'pending' even on error/cancel
        let _ = self.conn.execute(
            "UPDATE bundle SET status = 'pending' WHERE status = 'indexing'",
            [],
        );

        if let Err(e) = run_stream {
            work_res = Err(e);
        }
        work_res?;

        let remaining: i64 = if let Some(vid) = vid_opt {
            self.conn
                .query_row(
                    "SELECT COUNT(*) FROM version_bundle vb
                     JOIN bundle b ON b.id = vb.bundle_id
                     WHERE vb.version_id = ?1
                       AND vb.availability IN ('installed', 'cached', 'fetched')
                       AND b.status IN ('pending', 'stale')
                       AND EXISTS (
                           SELECT 1 FROM local_file lf
                           WHERE lf.bundle_id = vb.bundle_id
                             AND NOT (lf.relative_path LIKE 'Sound/%' OR lf.relative_path LIKE 'persistent/Sound/%')
                       )",
                    params![vid],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?
        } else {
            self.conn
                .query_row(
                    "SELECT COUNT(*) FROM bundle b
                     WHERE b.status IN ('pending', 'stale')
                       AND EXISTS (
                           SELECT 1 FROM local_file lf
                           WHERE lf.bundle_id = b.id
                             AND NOT (lf.relative_path LIKE 'Sound/%' OR lf.relative_path LIKE 'persistent/Sound/%')
                       )",
                    [],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?
        };
        summary.pending_remaining = remaining.max(0) as usize;
        Ok(summary)
    }

    fn installation_for_version(&self, version: Option<i64>) -> AssetResult<Option<String>> {
        let Some(id) = version else { return Ok(None) };
        self.conn.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("version:{id}:installation")], |r| r.get(0)).optional().map_err(map_sql_err)
    }

    pub fn coverage(&self, version_id: Option<i64>) -> AssetResult<IndexCoverage> {
        self.coverage_for_source(version_id, None)
    }

    pub fn coverage_for_source(
        &self,
        version_id: Option<i64>,
        source: Option<&str>,
    ) -> AssetResult<IndexCoverage> {
        let vid = match version_id {
            Some(v) => Some(v),
            None => self.latest_version_id_for_source(source)?,
        };
        let media_indexed: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM media_file WHERE ?1 IS NULL OR installation_id=?1",
                params![self.installation_for_version(vid)?], |r| r.get(0))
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
                 WHERE vb.version_id = ?1
                   AND b.status = 'indexed'
                   AND b.parser_revision = ?2",
                params![v, L1_PARSER_REVISION],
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
        let cov = self.coverage_for_source(q.version_id, q.source.as_deref())?;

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
                    vb.bundle_file, vb.availability, b.status, b.size, aa.location_ordinal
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
            let l = escape_like(&lang.to_lowercase());
            sql.push_str(&format!(
                " AND (LOWER(aa.key) LIKE ?{p_idx} ESCAPE '\\' OR LOWER(aa.key) LIKE ?{} ESCAPE '\\' OR LOWER(aa.key) LIKE ?{} ESCAPE '\\' OR LOWER(aa.key) LIKE ?{} ESCAPE '\\' OR LOWER(COALESCE(aa.internal_id,'')) LIKE ?{p_idx} ESCAPE '\\' OR LOWER(COALESCE(aa.internal_id,'')) LIKE ?{} ESCAPE '\\' OR LOWER(COALESCE(aa.internal_id,'')) LIKE ?{} ESCAPE '\\' OR LOWER(COALESCE(aa.internal_id,'')) LIKE ?{} ESCAPE '\\')",
                p_idx + 1,
                p_idx + 2,
                p_idx + 3,
                p_idx + 1,
                p_idx + 2,
                p_idx + 3,
            ));
            binds.push(format!("%/{l}/%").into());
            binds.push(format!("%_{l}.%").into());
            binds.push(format!("%_{l}_%").into());
            binds.push(format!("{l}/%").into());
            p_idx += 4;
        }
        if let Some(avail) = q.availability {
            match avail {
                Availability::Installed => {
                    sql.push_str(&format!(" AND source = ?{p_idx}"));
                    binds.push("install".to_string().into());
                    p_idx += 1;
                }
                Availability::Cached => {
                    sql.push_str(&format!(" AND source = ?{p_idx}"));
                    binds.push("persistent".to_string().into());
                    p_idx += 1;
                }
                _ => {
                    return Ok(AssetPage {
                        kind: QueryKind::Media,
                        items: Vec::new(),
                        next_cursor: None,
                        total: Some(0),
                        limit,
                        coverage: cov,
                    });
                }
            }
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
                    extra: BTreeMap::from([("location_ordinal".into(), serde_json::Value::from(r.get::<_, i64>(9)?))]),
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

        let mut sql = String::from(
            "SELECT vb.bundle_id, vb.bundle_file, vb.logical_name, vb.internal_id,
                    vb.availability, b.status, b.size, b.crc, b.content_hash
             FROM version_bundle vb
             JOIN bundle b ON b.id = vb.bundle_id
             WHERE vb.version_id = ?1",
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![vid.into()];
        let mut p_idx = 2usize;

        if let Some(raw_cursor) = q.cursor.as_deref().filter(|s| !s.is_empty()) {
            match q.sort {
                SortOrder::IdAsc => {
                    let after_bid = raw_cursor.parse::<i64>().unwrap_or(0);
                    sql.push_str(&format!(" AND vb.bundle_id > ?{p_idx}"));
                    binds.push(after_bid.into());
                    p_idx += 1;
                }
                SortOrder::KeyAsc | SortOrder::KeyDesc => {
                    let parsed_pair: Option<(i64, String)> =
                        if let Some(rest) = raw_cursor.strip_prefix("k:") {
                            rest.split_once(':').and_then(|(id_s, k_s)| {
                                id_s.parse::<i64>().ok().map(|id| (id, k_s.to_string()))
                            })
                        } else if let Ok(id_only) = raw_cursor.parse::<i64>() {
                            self.conn
                                .query_row(
                                    "SELECT bundle_file FROM version_bundle WHERE version_id = ?1 AND bundle_id = ?2",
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
                            " AND (vb.bundle_file {cmp_op} ?{k_idx} OR (vb.bundle_file = ?{k_idx} AND vb.bundle_id > ?{id_idx}))"
                        ));
                        binds.push(after_key.into());
                        binds.push(after_id.into());
                        p_idx += 2;
                    }
                }
            }
        }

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
        if let Some(prefix) = &q.prefix {
            sql.push_str(&format!(
                " AND (vb.bundle_file LIKE ?{p_idx} ESCAPE '\\' OR vb.logical_name LIKE ?{p_idx} ESCAPE '\\')"
            ));
            binds.push(format!("{}%", escape_like(prefix)).into());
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
        let order = match q.sort {
            SortOrder::IdAsc => "vb.bundle_id ASC",
            SortOrder::KeyAsc => "vb.bundle_file ASC, vb.bundle_id ASC",
            SortOrder::KeyDesc => "vb.bundle_file DESC, vb.bundle_id ASC",
        };
        sql.push_str(&format!(" ORDER BY {order} LIMIT ?{p_idx}"));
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

    fn resolve_class_id_filter(&self, asset_type: &str) -> AssetResult<Option<i32>> {
        if let Ok(parsed) = asset_type.trim().parse::<i32>() {
            return Ok(Some(parsed));
        }
        let short = asset_type
            .rsplit(['.', ';', ' '])
            .next()
            .unwrap_or(asset_type)
            .trim();
        if let Some(cid) = class_name_to_id(short) {
            return Ok(Some(cid));
        }
        let row: Option<Option<i32>> = self
            .conn
            .query_row(
                "SELECT class_id FROM type_dict
                 WHERE class_id IS NOT NULL
                   AND (LOWER(name) = LOWER(?1) OR LOWER(name) = LOWER(?2) OR LOWER(name) LIKE '%.' || LOWER(?2))
                 LIMIT 1",
                params![asset_type.trim(), short],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        Ok(row.flatten())
    }

    fn class_name_map(&self) -> AssetResult<HashMap<i32, String>> {
        let mut map = HashMap::new();
        let mut stmt = self
            .conn
            .prepare("SELECT class_id, name FROM type_dict WHERE class_id IS NOT NULL")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?)))
            .map_err(map_sql_err)?;
        for item in rows {
            let (cid, name) = item.map_err(map_sql_err)?;
            map.entry(cid).or_insert(name);
        }
        Ok(map)
    }

    fn format_class_name(cid: i32, dict: &HashMap<i32, String>) -> String {
        if let Some(name) = dict.get(&cid) {
            return name.clone();
        }
        let std_name = class_id_to_name(cid);
        if std_name != "Unknown" {
            std_name.to_string()
        } else {
            format!("ClassID_{cid}")
        }
    }

    fn query_objects(
        &self,
        q: &AssetQuery,
        limit: usize,
        cov: IndexCoverage,
    ) -> AssetResult<AssetPage> {
        let filter_cid = if let Some(tn) = &q.asset_type {
            match self.resolve_class_id_filter(tn)? {
                Some(cid) => Some(cid),
                None => {
                    // Unknown asset_type MUST return empty page, never silently drop the filter!
                    return Ok(AssetPage {
                        kind: QueryKind::Objects,
                        items: Vec::new(),
                        next_cursor: None,
                        total: Some(0),
                        limit,
                        coverage: cov,
                    });
                }
            }
        } else {
            None
        };

        let class_dict = self.class_name_map()?;
        // Resolve container_path via indexed same-file lookup first, then indexed target_path_id
        // cross-SF lookup (avoids O(N*M) full scan of container_mapping).
        let key_expr = "COALESCE(
                            (SELECT cm.container_path FROM container_mapping cm
                             WHERE cm.file_id = o.file_id AND cm.target_file_ref = 0 AND cm.target_path_id = o.path_id
                             LIMIT 1),
                            (SELECT cm.container_path FROM container_mapping cm
                             WHERE cm.target_path_id = o.path_id AND cm.target_file_ref > 0
                               AND EXISTS (
                                   SELECT 1 FROM external_ref er
                                   WHERE er.file_id = cm.file_id
                                     AND er.ref_index = cm.target_file_ref
                                     AND er.cab = sf.internal_name COLLATE NOCASE
                               )
                             LIMIT 1),
                            sf.internal_name || '#' || o.path_id
                        )";

        let mut sql = format!(
            "SELECT o.file_id, o.path_id, o.class_id, o.byte_size, sf.bundle_id, sf.internal_name,
                    {key_expr} AS obj_key, COALESCE(v.bundle_file, b.bundle_name),
                    v.availability, b.status
             FROM object o
             JOIN serialized_file sf ON sf.id = o.file_id
             JOIN bundle b ON b.id = sf.bundle_id
             LEFT JOIN version_bundle v ON v.bundle_id = sf.bundle_id AND v.version_id = ?1
             WHERE b.status = 'indexed'"
        );
        let mut binds: Vec<rusqlite::types::Value> = vec![cov.version_id.into()];
        let mut p_idx = 2usize;
        if cov.version_id.is_some() || q.source.is_some() || q.version_id.is_some() {
            sql.push_str(" AND v.bundle_id IS NOT NULL");
        }
        if let Some(avail) = q.availability {
            sql.push_str(&format!(" AND v.availability = ?{p_idx}"));
            binds.push(avail.as_str().to_string().into());
            p_idx += 1;
        }
        if let Some(st) = &q.status {
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM bundle b WHERE b.id = sf.bundle_id AND b.status = ?{p_idx})"
            ));
            binds.push(st.clone().into());
            p_idx += 1;
        }

        if let Some(raw_cursor) = q.cursor.as_deref().filter(|s| !s.is_empty()) {
            match q.sort {
                SortOrder::IdAsc => {
                    if let Some((a, b)) = raw_cursor.split_once(':') {
                        let after_fid = a.parse::<i64>().unwrap_or(0);
                        let after_pid = b.parse::<i64>().unwrap_or(i64::MIN);
                        sql.push_str(&format!(
                            " AND (o.file_id > ?{p_idx} OR (o.file_id = ?{p_idx} AND o.path_id > ?{}))",
                            p_idx + 1
                        ));
                        binds.push(after_fid.into());
                        binds.push(after_pid.into());
                        p_idx += 2;
                    } else if let Ok(after_fid) = raw_cursor.parse::<i64>() {
                        sql.push_str(&format!(" AND o.file_id > ?{p_idx}"));
                        binds.push(after_fid.into());
                        p_idx += 1;
                    }
                }
                SortOrder::KeyAsc | SortOrder::KeyDesc => {
                    // Format: `k:<fid>:<pid>:<key>`
                    if let Some(rest) = raw_cursor.strip_prefix("k:") {
                        let mut parts = rest.splitn(3, ':');
                        if let (Some(fid_s), Some(pid_s), Some(k_s)) =
                            (parts.next(), parts.next(), parts.next())
                        {
                            if let (Ok(after_fid), Ok(after_pid)) =
                                (fid_s.parse::<i64>(), pid_s.parse::<i64>())
                            {
                                let cmp_op = if q.sort == SortOrder::KeyAsc { ">" } else { "<" };
                                let k_idx = p_idx;
                                let f_idx = p_idx + 1;
                                let pid_idx = p_idx + 2;
                                sql.push_str(&format!(
                                    " AND (({key_expr}) {cmp_op} ?{k_idx} OR (({key_expr}) = ?{k_idx} AND (o.file_id > ?{f_idx} OR (o.file_id = ?{f_idx} AND o.path_id > ?{pid_idx}))))"
                                ));
                                binds.push(k_s.to_string().into());
                                binds.push(after_fid.into());
                                binds.push(after_pid.into());
                                p_idx += 3;
                            }
                        }
                    }
                }
            }
        }

        if let Some(bid) = q.bundle_id {
            sql.push_str(&format!(" AND sf.bundle_id = ?{p_idx}"));
            binds.push(bid.into());
            p_idx += 1;
        }
        if let Some(cid) = filter_cid {
            sql.push_str(&format!(" AND o.class_id = ?{p_idx}"));
            binds.push(cid.into());
            p_idx += 1;
        }
        if let Some(prefix) = &q.prefix {
            sql.push_str(&format!(" AND ({key_expr}) LIKE ?{p_idx} ESCAPE '\\'"));
            binds.push(format!("{}%", escape_like(prefix)).into());
            p_idx += 1;
        }
        if let Some(glob) = &q.glob {
            sql.push_str(&format!(" AND ({key_expr}) GLOB ?{p_idx}"));
            binds.push(glob.clone().into());
            p_idx += 1;
        }
        if let Some(text) = &q.text {
            sql.push_str(&format!(" AND LOWER({key_expr}) LIKE ?{p_idx} ESCAPE '\\'"));
            binds.push(format!("%{}%", escape_like(&text.to_lowercase())).into());
            p_idx += 1;
        }

        let order = match q.sort {
            SortOrder::IdAsc => "o.file_id ASC, o.path_id ASC",
            SortOrder::KeyAsc => "obj_key ASC, o.file_id ASC, o.path_id ASC",
            SortOrder::KeyDesc => "obj_key DESC, o.file_id ASC, o.path_id ASC",
        };
        sql.push_str(&format!(" ORDER BY {order} LIMIT ?{p_idx}"));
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
                let obj_key: String = r.get(6)?;
                let mut extra = BTreeMap::new();
                extra.insert(
                    "serialized_file".to_string(),
                    serde_json::Value::String(sf_name.clone()),
                );
                extra.insert("class_id".to_string(), serde_json::Value::from(cid));
                Ok(AssetSummary {
                    kind: QueryKind::Objects,
                    id: format!("{fid}:{pid}"),
                    key: obj_key,
                    internal_id: Some(sf_name),
                    asset_type: Some(Self::format_class_name(cid, &class_dict)),
                    bundle_id: Some(bid),
                    bundle_file: r.get(7)?,
                    availability: r.get::<_, Option<String>>(8)?.as_deref().and_then(Availability::parse),
                    index_status: r.get(9)?,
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
        let key_expr = "COALESCE(bank_name, relative_path)";
        let mut sql = String::from(
            "SELECT id, source, relative_path, abs_path, magic, size, bank_name, linked_awb_path, catalog_address
             FROM media_file WHERE 1=1",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        let mut p_idx = 1usize;

        if let Some(iid) = self.installation_for_version(cov.version_id)? {
            sql.push_str(" AND installation_id = ?1");
            binds.push(iid.into());
            p_idx += 1;
        }
        if let Some(raw_cursor) = q.cursor.as_deref().filter(|s| !s.is_empty()) {
            match q.sort {
                SortOrder::IdAsc => {
                    let after_id = raw_cursor.parse::<i64>().unwrap_or(0);
                    sql.push_str(&format!(" AND id > ?{p_idx}"));
                    binds.push(after_id.into());
                    p_idx += 1;
                }
                SortOrder::KeyAsc | SortOrder::KeyDesc => {
                    let parsed_pair: Option<(i64, String)> =
                        if let Some(rest) = raw_cursor.strip_prefix("k:") {
                            rest.split_once(':').and_then(|(id_s, k_s)| {
                                id_s.parse::<i64>().ok().map(|id| (id, k_s.to_string()))
                            })
                        } else if let Ok(id_only) = raw_cursor.parse::<i64>() {
                            self.conn
                                .query_row(
                                    "SELECT COALESCE(bank_name, relative_path) FROM media_file WHERE id = ?1",
                                    params![id_only],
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
                            " AND ({key_expr} {cmp_op} ?{k_idx} OR ({key_expr} = ?{k_idx} AND id > ?{id_idx}))"
                        ));
                        binds.push(after_key.into());
                        binds.push(after_id.into());
                        p_idx += 2;
                    }
                }
            }
        }

        if let Some(avail) = q.availability {
            match avail {
                Availability::Installed => {
                    sql.push_str(&format!(" AND source = ?{p_idx}"));
                    binds.push("install".to_string().into());
                    p_idx += 1;
                }
                Availability::Cached => {
                    sql.push_str(&format!(" AND source = ?{p_idx}"));
                    binds.push("persistent".to_string().into());
                    p_idx += 1;
                }
                _ => {
                    return Ok(AssetPage {
                        kind: QueryKind::Media,
                        items: Vec::new(),
                        next_cursor: None,
                        total: Some(0),
                        limit,
                        coverage: cov,
                    });
                }
            }
        }
        if let Some(tn) = &q.asset_type {
            sql.push_str(&format!(" AND magic = ?{p_idx}"));
            binds.push(tn.clone().into());
            p_idx += 1;
        }
        if let Some(prefix) = &q.prefix {
            sql.push_str(&format!(
                " AND (COALESCE(bank_name,'') LIKE ?{p_idx} ESCAPE '\\' OR relative_path LIKE ?{p_idx} ESCAPE '\\')"
            ));
            binds.push(format!("{}%", escape_like(prefix)).into());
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

        let order = match q.sort {
            SortOrder::IdAsc => "id ASC",
            SortOrder::KeyAsc => "COALESCE(bank_name, relative_path) ASC, id ASC",
            SortOrder::KeyDesc => "COALESCE(bank_name, relative_path) DESC, id ASC",
        };
        sql.push_str(&format!(" ORDER BY {order} LIMIT ?{p_idx}"));
        binds.push(((limit + 1) as i64).into());

        let mut stmt = self.conn.prepare(&sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds), |r| {
                let id: i64 = r.get(0)?;
                let src: String = r.get(1)?;
                let rel: String = r.get(2)?;
                let abs: String = r.get(3)?;
                let magic: String = r.get(4)?;
                let size: i64 = r.get(5)?;
                let bank: Option<String> = r.get(6)?;
                let linked: Option<String> = r.get(7)?;
                let caddr: Option<String> = r.get(8)?;
                let mut extra = BTreeMap::new();
                extra.insert("abs_path".to_string(), serde_json::Value::String(abs));
                extra.insert("source".to_string(), serde_json::Value::String(src.clone()));
                if let Some(la) = linked {
                    extra.insert("linked_awb_path".to_string(), serde_json::Value::String(la));
                }
                if let Some(ca) = caddr {
                    extra.insert("catalog_address".to_string(), serde_json::Value::String(ca));
                }
                let avail = if src == "persistent" {
                    Availability::Cached
                } else {
                    Availability::Installed
                };
                Ok(AssetSummary {
                    kind: QueryKind::Media,
                    id: id.to_string(),
                    key: bank.unwrap_or_else(|| rel.clone()),
                    internal_id: Some(rel),
                    asset_type: Some(magic),
                    bundle_id: None,
                    bundle_file: None,
                    availability: Some(avail),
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

    fn best_local_file_with_rel(&self, bundle_id: i64, version_id: i64) -> AssetResult<Option<(String, String)>> {
        self.conn
            .query_row(
                "SELECT abs_path, relative_path FROM local_file
                 WHERE bundle_id = ?1
                 ORDER BY CASE WHEN installation_id = ?2 THEN 0 ELSE 1 END, CASE source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END
                 LIMIT 1",
                params![bundle_id, self.installation_for_version(Some(version_id))?],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err)
    }

    /// Resolve full metadata and dependency statuses for one `AssetRef`.
    pub fn resolve_metadata(&self, asset: &AssetRef) -> AssetResult<AssetMetadata> {
        let cov = self.coverage_for_source(asset.version_id, Some(asset.source.as_str()))?;

        // Sound/ media path resolution
        if let Some(mp) = &asset.media_path {
            let row: Option<MediaQueryRow> = self
                .conn
                .query_row(
                    "SELECT source, relative_path, abs_path, magic, size, bank_name, cue_names_json, linked_awb_path
                     FROM media_file
                     WHERE (relative_path = ?1 OR abs_path = ?1 OR bank_name = ?1)
                     AND (?2 IS NULL OR installation_id = ?2)
                     ORDER BY CASE source WHEN 'persistent' THEN 0 ELSE 1 END, id
                     LIMIT 1",
                    params![mp, self.installation_for_version(cov.version_id)?],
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
                        ))
                    },
                )
                .optional()
                .map_err(map_sql_err)?;
            let Some((src, rel, abs, magic, size, bank, cues_json, linked_awb)) = row else {
                return Err(AssetError::not_found(format!("media file not found: {mp}")));
            };
            let mut details = BTreeMap::new();
            details.insert("magic".to_string(), serde_json::Value::String(magic.clone()));
            details.insert("source".to_string(), serde_json::Value::String(src.clone()));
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
            let avail = if Path::new(&abs).is_file() {
                if src == "persistent" {
                    Availability::Cached
                } else {
                    Availability::Installed
                }
            } else {
                Availability::Missing
            };
            return Ok(AssetMetadata {
                asset_ref: asset.clone(),
                availability: avail,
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

        let mut extra_details: BTreeMap<String, serde_json::Value> = BTreeMap::new();

        // Locate owning bundle & address metadata
        let (bid, bfile, bname, internal_id, asset_type, avail_str, status, chash, bsize, crc): AddrMetaRow =
            if let Some(key) = &asset.key {
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT vb.bundle_id, vb.bundle_file, vb.logical_name, aa.internal_id, td.name,
                                vb.availability, b.status, b.content_hash, b.size, b.crc, aa.location_ordinal
                         FROM asset_address aa
                         LEFT JOIN type_dict td ON td.id = aa.type_id
                         JOIN version_bundle vb ON vb.version_id = aa.version_id AND vb.bundle_id = aa.owner_bundle_id
                         JOIN bundle b ON b.id = vb.bundle_id
                         WHERE aa.version_id = ?1 AND aa.key = ?2
                         ORDER BY aa.location_ordinal ASC, aa.id ASC",
                    )
                    .map_err(map_sql_err)?;
                let mut all_matches: Vec<(AddrMetaRow, i64)> = Vec::new();
                let rows = stmt
                    .query_map(params![vid, key], |r| {
                        Ok((
                            (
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
                            ),
                            r.get::<_, i64>(10)?,
                        ))
                    })
                    .map_err(map_sql_err)?;
                for item in rows {
                    all_matches.push(item.map_err(map_sql_err)?);
                }
                if all_matches.is_empty() {
                    return Err(AssetError::not_found(format!(
                        "asset address '{key}' not found in version {vid}"
                    )));
                }
                if all_matches.len() > 1 {
                    extra_details.insert(
                        "location_count".to_string(),
                        serde_json::Value::from(all_matches.len()),
                    );
                    let locs_json: Vec<serde_json::Value> = all_matches
                        .iter()
                        .take(32)
                        .map(|(m, ord)| {
                            serde_json::json!({
                                "location_ordinal": ord,
                                "bundle_file": m.1,
                                "internal_id": m.3,
                                "asset_type": m.4,
                                "availability": m.5,
                            })
                        })
                        .collect();
                    extra_details.insert(
                        "all_locations".to_string(),
                        serde_json::Value::Array(locs_json),
                    );
                }
                let chosen = all_matches
                    .iter()
                    .find(|(m, ord)| {
                        let ord_ok = asset
                            .location_ordinal
                            .map(|want| *ord == want as i64)
                            .unwrap_or(true);
                        let iid_ok = asset
                            .internal_id
                            .as_deref()
                            .map(|want| m.3.as_deref() == Some(want))
                            .unwrap_or(true);
                        ord_ok && iid_ok && asset.bundle_file.as_ref().map_or(true, |bf| bf == &m.1 || m.2.as_ref() == Some(bf))
                    })
                    .map(|(m, _)| m.clone());
                match chosen {
                    Some(r) => r,
                    None => {
                        return Err(AssetError::not_found(format!(
                            "asset address '{key}' with requested locator not found in version {vid}"
                        )));
                    }
                }
            } else if let Some(bf) = asset
                .bundle_file
                .as_deref()
                .or_else(|| asset.object.as_ref().map(|o| o.bundle_file.as_str()))
            {
                let row: Option<AddrMetaRow> = self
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

        if let Some(obj) = &asset.object {
            if obj.bundle_file != bfile && bname.as_ref() != Some(&obj.bundle_file) {
                return Err(AssetError::invalid_argument("object and address refer to different bundles"));
            }
        }
        let availability = Availability::parse(&avail_str).unwrap_or(Availability::Missing);
        let local_with_rel = self.best_local_file_with_rel(bid, vid)?;
        let is_sound_backed = local_with_rel
            .as_ref()
            .map(|(_, rel)| is_sound_backed_relative_path(Some(rel.as_str())))
            .unwrap_or(false);
        if (!availability.is_locally_readable() || is_sound_backed) && asset.object.is_none() {
            if let Some(key) = &asset.key {
                if let Some(sound_meta) =
                    self.try_resolve_sound_backed_address(asset, key, cov.clone())?
                {
                    return Ok(sound_meta);
                }
            }
        }
        let local_path = local_with_rel.map(|(abs, _)| abs);
        let dependencies = self.load_dependencies_for_bundle(vid, bid)?;

        // When an explicit `ObjectKey` is requested, validate L1 coverage and return ONLY that exact object!
        let objects = if let Some(obj_key) = &asset.object {
            if status != "indexed" {
                return Err(AssetError::index_incomplete(format!(
                    "L1 object index not yet built for bundle '{bfile}' (status={status})"
                )));
            }
            let exact = self.load_exact_object(bid, &obj_key.serialized_file, obj_key.path_id)?;
            match exact {
                Some(o) => vec![o],
                None => {
                    return Err(AssetError::not_found(format!(
                        "object {}#{} not found in bundle '{bfile}'",
                        obj_key.serialized_file, obj_key.path_id
                    )));
                }
            }
        } else if status == "indexed" {
            self.load_objects_for_bundle(bid, 200)?
        } else {
            Vec::new()
        };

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
            details: extra_details,
            coverage: cov,
        })
    }

    fn load_exact_object(
        &self,
        bundle_id: i64,
        serialized_file: &str,
        path_id: i64,
    ) -> AssetResult<Option<ObjectMetaSummary>> {
        let class_dict = self.class_name_map()?;
        self.conn
            .query_row(
                "SELECT sf.internal_name, o.path_id, o.class_id, o.byte_offset, o.byte_size,
                        COALESCE(
                            (SELECT cm.container_path FROM container_mapping cm
                             WHERE cm.file_id = o.file_id AND cm.target_file_ref = 0 AND cm.target_path_id = o.path_id
                             LIMIT 1),
                            (SELECT cm.container_path FROM container_mapping cm
                             WHERE cm.target_path_id = o.path_id AND cm.target_file_ref > 0
                               AND EXISTS (
                                   SELECT 1 FROM external_ref er
                                   WHERE er.file_id = cm.file_id
                                     AND er.ref_index = cm.target_file_ref
                                     AND er.cab = sf.internal_name COLLATE NOCASE
                               )
                             LIMIT 1)
                        )
                 FROM object o
                 JOIN serialized_file sf ON sf.id = o.file_id
                 WHERE sf.bundle_id = ?1
                   AND sf.internal_name = ?2 COLLATE NOCASE
                   AND o.path_id = ?3
                 LIMIT 1",
                params![bundle_id, serialized_file, path_id],
                |r| {
                    let cid: i32 = r.get(2)?;
                    Ok(ObjectMetaSummary {
                        serialized_file: r.get(0)?,
                        path_id: r.get(1)?,
                        class_id: cid,
                        class_name: Self::format_class_name(cid, &class_dict),
                        byte_offset: r.get::<_, i64>(3)?.max(0) as u64,
                        byte_size: r.get::<_, i64>(4)?.max(0) as u64,
                        container_path: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(map_sql_err)
    }

    fn try_resolve_sound_backed_address(
        &self,
        asset: &AssetRef,
        key: &str,
        cov: IndexCoverage,
    ) -> AssetResult<Option<AssetMetadata>> {
        let iid = self.installation_for_version(cov.version_id)?;
        let hash_name = sound_file_hash_name(key);
        let row: Option<MediaQueryRow> = self
            .conn
            .query_row(
                "SELECT source, relative_path, abs_path, magic, size, bank_name, cue_names_json, linked_awb_path
                 FROM media_file
                 WHERE (catalog_address = ?1 OR UPPER(relative_path) = ?2) AND (?3 IS NULL OR installation_id=?3)
                 ORDER BY CASE source WHEN 'persistent' THEN 0 ELSE 1 END
                 LIMIT 1",
                params![key, hash_name, iid],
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
                    ))
                },
            )
            .optional()
            .map_err(map_sql_err)?;

        if let Some((src, rel, abs, magic, size, bank, cues_json, linked_awb)) = row {
            if Path::new(&abs).is_file() {
                let mut details = BTreeMap::new();
                details.insert("magic".to_string(), serde_json::Value::String(magic.clone()));
                details.insert("source".to_string(), serde_json::Value::String(src.clone()));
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
                    availability: if src == "persistent" {
                        Availability::Cached
                    } else {
                        Availability::Installed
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
                }));
            }
        }

        // Direct O(1) on-disk fallback via local_file (StreamingAssets/Sound or persistent/Sound)
        // even before `index_sound_dir` runs.
        let mut sound_dirs: Vec<(PathBuf, Availability)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT source, abs_path FROM local_file
                     WHERE (relative_path LIKE 'Sound/%' OR relative_path LIKE 'persistent/Sound/%'
                        OR source = 'install') AND (?1 IS NULL OR installation_id=?1)
                     GROUP BY source
                     ORDER BY CASE source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 ELSE 2 END",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![iid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(map_sql_err)?;
            for item in rows {
                let (src, sample) = item.map_err(map_sql_err)?;
                let sp = Path::new(&sample);
                let sound_dir_opt = if sp
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(|s| s.eq_ignore_ascii_case("Sound"))
                    .unwrap_or(false)
                {
                    sp.parent().map(Path::to_path_buf)
                } else if src == "install" {
                    sp.parent()
                        .and_then(Path::parent)
                        .and_then(Path::parent)
                        .map(|sa| sa.join("Sound"))
                } else {
                    None
                };
                if let Some(sdir) = sound_dir_opt {
                    let av = if src == "cache" || src == "persistent" {
                        Availability::Cached
                    } else {
                        Availability::Installed
                    };
                    sound_dirs.push((sdir, av));
                }
            }
        }
        for (sound_dir, cand_avail) in &sound_dirs {
            let cand = sound_dir.join(&hash_name);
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
                            // Resolve linked AWB by StreamAwbHash MD5 via `media_file` or sibling `.awb` key
                            if let Some(md5) = &acb.stream_awb_md5 {
                                let linked: Option<String> = self
                                    .conn
                                    .query_row(
                                        "SELECT abs_path FROM media_file WHERE content_md5 = ?1 AND (?2 IS NULL OR installation_id=?2) LIMIT 1",
                                        params![md5, iid],
                                        |r| r.get(0),
                                    )
                                    .optional()
                                    .map_err(map_sql_err)?;
                                let linked_path = linked.or_else(|| {
                                    let awb_key = key.strip_suffix(".acb").map(|p| format!("{p}.awb"))?;
                                    let awb_h = sound_file_hash_name(&awb_key);
                                    for (sd, _) in &sound_dirs {
                                        let awb_cand = sd.join(&awb_h);
                                        if awb_cand.is_file() {
                                            return Some(awb_cand.to_string_lossy().into_owned());
                                        }
                                    }
                                    None
                                });
                                if let Some(la) = linked_path {
                                    details.insert(
                                        "linked_awb_path".to_string(),
                                        serde_json::Value::String(la),
                                    );
                                }
                            }
                        }
                        return Ok(Some(AssetMetadata {
                            asset_ref: asset.clone(),
                            availability: *cand_avail,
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
        Ok(None)
    }

    /// Load dependency closure for a bundle: unions L0 declared `dependency` edges
    /// with transitive L1 `external_ref.cab -> serialized_file.internal_name` edges (03 §4).
    fn load_dependencies_for_bundle(
        &self,
        version_id: i64,
        owner_bundle_id: i64,
    ) -> AssetResult<Vec<DependencyStatus>> {
        let mut seen: HashSet<i64> = HashSet::new();
        seen.insert(owner_bundle_id);
        let mut queue: VecDeque<i64> = VecDeque::new();
        queue.push_back(owner_bundle_id);
        let mut dep_ids: Vec<i64> = Vec::new();

        let mut l0_stmt = self
            .conn
            .prepare(
                "SELECT dep_bundle_id FROM dependency
                 WHERE version_id = ?1 AND owner_bundle_id = ?2",
            )
            .map_err(map_sql_err)?;
        let mut l1_stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT sf_target.bundle_id
                 FROM serialized_file sf_src
                 JOIN external_ref er ON er.file_id = sf_src.id
                 JOIN serialized_file sf_target ON sf_target.internal_name = er.cab COLLATE NOCASE
                 JOIN version_bundle vb ON vb.version_id = ?1 AND vb.bundle_id = sf_target.bundle_id
                 WHERE sf_src.bundle_id = ?2 AND er.cab IS NOT NULL AND er.cab != ''",
            )
            .map_err(map_sql_err)?;

        while let Some(cur_bid) = queue.pop_front() {
            // 1. L0 catalog dependencies
            let l0_rows = l0_stmt
                .query_map(params![version_id, cur_bid], |r| r.get::<_, i64>(0))
                .map_err(map_sql_err)?;
            for item in l0_rows {
                let dbid = item.map_err(map_sql_err)?;
                if seen.insert(dbid) {
                    dep_ids.push(dbid);
                    queue.push_back(dbid);
                }
            }
            // 2. L1 CAB external_ref transitive dependencies
            let l1_rows = l1_stmt
                .query_map(params![version_id, cur_bid], |r| r.get::<_, i64>(0))
                .map_err(map_sql_err)?;
            for item in l1_rows {
                let dbid = item.map_err(map_sql_err)?;
                if seen.insert(dbid) {
                    dep_ids.push(dbid);
                    queue.push_back(dbid);
                }
            }
        }
        drop(l0_stmt);
        drop(l1_stmt);

        let mut stmt = self
            .conn
            .prepare(
                "SELECT vb.bundle_id, vb.bundle_file, vb.logical_name, b.content_hash,
                        vb.availability, b.size, b.crc
                 FROM version_bundle vb
                 JOIN bundle b ON b.id = vb.bundle_id
                 WHERE vb.version_id = ?1 AND vb.bundle_id = ?2
                 LIMIT 1",
            )
            .map_err(map_sql_err)?;

        let mut out = Vec::with_capacity(dep_ids.len());
        for dep_bid in dep_ids {
            let row: Option<DepQueryRow> = stmt
                .query_row(params![version_id, dep_bid], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })
                .optional()
                .map_err(map_sql_err)?;
            if let Some((bid, bfile, bname, chash, av, sz, crc)) = row {
                let lp = self.best_local_file_with_rel(bid, version_id)?.map(|(path, _)| path);
                out.push(DependencyStatus {
                    bundle_file: bfile,
                    bundle_name: bname,
                    content_hash: chash,
                    availability: Availability::parse(&av).unwrap_or(Availability::Missing),
                    local_path: lp,
                    bundle_size: sz.max(0) as u64,
                    crc: crc.max(0) as u32,
                });
            }
        }
        out.sort_by(|a, b| a.bundle_file.cmp(&b.bundle_file));
        Ok(out)
    }

    fn load_objects_for_bundle(
        &self,
        bundle_id: i64,
        limit: usize,
    ) -> AssetResult<Vec<ObjectMetaSummary>> {
        let class_dict = self.class_name_map()?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT sf.internal_name, o.path_id, o.class_id, o.byte_offset, o.byte_size,
                        COALESCE(
                            (SELECT cm.container_path FROM container_mapping cm
                             WHERE cm.file_id = o.file_id AND cm.target_file_ref = 0 AND cm.target_path_id = o.path_id
                             LIMIT 1),
                            (SELECT cm.container_path FROM container_mapping cm
                             WHERE cm.target_path_id = o.path_id AND cm.target_file_ref > 0
                               AND EXISTS (
                                   SELECT 1 FROM external_ref er
                                   WHERE er.file_id = cm.file_id
                                     AND er.ref_index = cm.target_file_ref
                                     AND er.cab = sf.internal_name COLLATE NOCASE
                               )
                             LIMIT 1)
                        )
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
                    class_name: Self::format_class_name(cid, &class_dict),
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

    fn bundle_identity_hex(&self, version_id: i64, bundle_file: &str) -> Option<String> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT b.identity FROM version_bundle vb
                 JOIN bundle b ON b.id = vb.bundle_id
                 WHERE vb.version_id = ?1 AND (vb.bundle_file = ?2 OR vb.logical_name = ?2)
                 LIMIT 1",
                params![version_id, bundle_file],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        blob.map(|b| hex_lower(&b))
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
            fp_parts.push(
                self.bundle_identity_hex(vid, &target_bfile)
                    .unwrap_or_else(|| format!("{target_bfile}:{}", meta.crc)),
            );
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
                    content_hash: dep.content_hash.clone(),
                    availability: eff_av,
                    bundle_size: dep.bundle_size,
                    crc: dep.crc,
                    fetchable_via_cdn: eff_av == Availability::RemoteOnly,
                });
            } else if let Some(p) = &dep.local_path {
                // Skip raw Sound/ CRIWARE files from UnityPy bundle dep lists
                let is_sound_dep = p
                    .replace('\\', "/")
                    .to_ascii_lowercase()
                    .contains("/sound/");
                if !is_sound_dep {
                    all_local_paths.push(PathBuf::from(p));
                }
                fp_parts.push(
                    self.bundle_identity_hex(vid, &dep.bundle_file)
                        .unwrap_or_else(|| format!("{}:{}", dep.bundle_file, dep.crc)),
                );
            }
        }

        fp_parts.sort();
        fp_parts.dedup();
        let mut h = Sha256::new();
        // Keep the selected owner distinct from dependencies even when two
        // addresses have the same set of bundles.
        h.update(target_bfile.as_bytes());
        h.update([0]);
        if let Some(iid) = &meta.internal_id {
            h.update(iid.as_bytes());
        }
        h.update([0]);
        for path in &all_local_paths {
            if let Some((size, mtime)) = file_stamp(path) {
                h.update(size.to_le_bytes());
                h.update(mtime.to_le_bytes());
            }
        }
        for part in &fp_parts {
            h.update(part.as_bytes());
            h.update(b"\n");
        }
        let dep_fingerprint = hex_lower(&h.finalize());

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
            dep_fingerprint,
        })
    }

    pub fn index_status(&self) -> AssetResult<IndexStatusReport> {
        self.index_status_for_version(None)
    }

    pub fn index_status_for_version(&self, version_id: Option<i64>) -> AssetResult<IndexStatusReport> {
        let vid = match version_id {
            Some(v) => Some(v),
            None => self.latest_version_id()?,
        };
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
        self.diff_versions_with_options(from_version, to_version, sample_limit, true)
    }

    pub fn diff_versions_with_options(
        &self,
        from_version: i64,
        to_version: i64,
        sample_limit: usize,
        include_l1: bool,
    ) -> AssetResult<VersionDiffReport> {
        let fv = self
            .get_version(from_version)?
            .ok_or_else(|| AssetError::not_found(format!("version {from_version} not found")))?;
        let tv = self
            .get_version(to_version)?
            .ok_or_else(|| AssetError::not_found(format!("version {to_version} not found")))?;

        type BundleRowMap = HashMap<String, (i64, Vec<u8>, String)>;
        let load_bundles = |vid: i64| -> AssetResult<BundleRowMap> {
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
        let mut changed_meta: Vec<(String, i64, i64, String, String)> = Vec::new();

        for (name, (bid_new, id_new, st_new)) in &new_b {
            match old_b.get(name) {
                None => bundles_added.push(name.clone()),
                Some((_, id_old, _)) if id_old == id_new => bundles_unchanged += 1,
                Some((bid_old, _, st_old)) => {
                    bundles_changed.push(name.clone());
                    changed_meta.push((
                        name.clone(),
                        *bid_old,
                        *bid_new,
                        st_old.clone(),
                        st_new.clone(),
                    ));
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
        // Deterministic sorting BEFORE applying L1 diff truncation limit
        changed_meta.sort_by(|a, b| a.0.cmp(&b.0));

        let mut bundle_l1_diffs: BTreeMap<String, BundleL1DiffSummary> = BTreeMap::new();
        if include_l1 {
            let class_dict = self.class_name_map()?;
            for (name, bid_old, bid_new, st_old, st_new) in
                changed_meta.into_iter().take(sample_limit.max(50))
            {
                bundle_l1_diffs.insert(
                    name,
                    self.diff_bundle_l1(bid_old, bid_new, &st_old, &st_new, &class_dict)?,
                );
            }
        }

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
        class_dict: &HashMap<i32, String>,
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

        let count_mapped_objects = |bid: i64| -> AssetResult<usize> {
            let cnt: i64 = self
                .conn
                .query_row(
                    "SELECT COUNT(DISTINCT cm.file_id || ':' || cm.target_path_id)
                     FROM container_mapping cm
                     JOIN serialized_file sf ON sf.id = cm.file_id
                     WHERE sf.bundle_id = ?1 AND cm.target_file_ref = 0",
                    params![bid],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            Ok(cnt.max(0) as usize)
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
        let mapped_from = count_mapped_objects(from_bid)?;
        let mapped_to = count_mapped_objects(to_bid)?;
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
            let delta =
                cc_to.get(&cid).copied().unwrap_or(0) - cc_from.get(&cid).copied().unwrap_or(0);
            if delta != 0 {
                class_count_deltas.insert(Self::format_class_name(cid, class_dict), delta);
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
            unkeyed_from_count: total_from.saturating_sub(mapped_from),
            unkeyed_to_count: total_to.saturating_sub(mapped_to),
        })
    }

    pub fn gc_unreachable_bundles(&mut self) -> AssetResult<usize> {
        self.ensure_writable()?;
        let tx = self.conn.transaction().map_err(map_sql_err)?;
        // First prune orphaned `local_file` rows for bundles no longer referenced by any version, address, or dependency
        tx.execute(
            "DELETE FROM local_file
             WHERE bundle_id NOT IN (SELECT DISTINCT bundle_id FROM version_bundle)
               AND bundle_id NOT IN (SELECT DISTINCT owner_bundle_id FROM asset_address WHERE owner_bundle_id IS NOT NULL)
               AND bundle_id NOT IN (SELECT DISTINCT owner_bundle_id FROM dependency)
               AND bundle_id NOT IN (SELECT DISTINCT dep_bundle_id FROM dependency)",
            [],
        )
        .map_err(map_sql_err)?;
        let removed = tx
            .execute(
                "DELETE FROM bundle
                 WHERE id NOT IN (SELECT DISTINCT bundle_id FROM version_bundle)
                   AND id NOT IN (SELECT DISTINCT bundle_id FROM local_file)
                   AND id NOT IN (SELECT DISTINCT owner_bundle_id FROM asset_address WHERE owner_bundle_id IS NOT NULL)
                   AND id NOT IN (SELECT DISTINCT owner_bundle_id FROM dependency)
                   AND id NOT IN (SELECT DISTINCT dep_bundle_id FROM dependency)",
                [],
            )
            .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(removed)
    }

    pub fn space_stats(&self) -> AssetResult<SpaceStats> {
        let page_size: i64 = self
            .conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        let page_count: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        let freelist_count: i64 = self
            .conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        let ps = page_size.max(0) as u64;
        let pc = page_count.max(0) as u64;
        let fc = freelist_count.max(0) as u64;
        Ok(SpaceStats {
            page_size: ps,
            page_count: pc,
            freelist_count: fc,
            total_bytes: ps.saturating_mul(pc),
            reclaimable_bytes: ps.saturating_mul(fc),
        })
    }

    /// Execute WAL truncate + `VACUUM` only when reclaimable space meets threshold AND
    /// available disk space is at least `2 * db_size` (02 §5, matching Python).
    pub fn vacuum_if_safe(&mut self, min_reclaimable_bytes: u64) -> AssetResult<bool> {
        self.ensure_writable()?;
        let stats = self.space_stats()?;
        if stats.reclaimable_bytes < min_reclaimable_bytes {
            return Ok(false);
        }
        if let Some(parent) = self.path.parent() {
            if let Some(free_bytes) = available_disk_bytes(parent) {
                if free_bytes < stats.total_bytes.saturating_mul(2) {
                    return Ok(false);
                }
            }
        }
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        self.conn.execute_batch("VACUUM;").map_err(map_sql_err)?;
        Ok(true)
    }

    /// Incrementally index CRIWARE `Sound/` files from one directory.
    pub fn index_sound_dir(
        &mut self,
        installation_id: &str,
        source: &str,
        sound_dir: &Path,
    ) -> AssetResult<usize> {
        if !sound_dir.is_dir() {
            return Err(AssetError::not_found(format!(
                "sound directory not found: {}",
                sound_dir.display()
            )));
        }
        self.index_sound_directories(installation_id, &[(source, sound_dir)])
    }

    /// Incrementally index one or more CRIWARE `Sound/` directories (`install` + `persistent`)
    /// together in a single pass so ACBs in `persistentDataPath/Sound` pair cleanly with AWBs
    /// in `StreamingAssets/Sound` (and vice versa), pruning vanished files and re-pairing
    /// previously unmatched ACBs once their AWB appears.
    pub fn index_sound_directories(
        &mut self,
        installation_id: &str,
        dirs: &[(&str, &Path)],
    ) -> AssetResult<usize> {
        self.ensure_writable()?;
        let valid_dirs: Vec<(&str, &Path)> = dirs
            .iter()
            .copied()
            .filter(|(_, d)| d.is_dir())
            .collect();
        if valid_dirs.is_empty() {
            return Ok(0);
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
            source: String,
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

        let mut existing: HashMap<(String, String), MediaRow> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT source, relative_path, abs_path, magic, size, mtime_ns, bank_name,
                            cue_names_json, linked_awb_path, catalog_address, content_md5, stream_awb_md5
                     FROM media_file
                     WHERE installation_id = ?1",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![installation_id], |r| {
                    Ok(MediaRow {
                        source: r.get(0)?,
                        rel: r.get(1)?,
                        abs_path: r.get(2)?,
                        magic: r.get(3)?,
                        size: r.get(4)?,
                        mtime_ns: r.get(5)?,
                        bank_name: r.get(6)?,
                        cue_names_json: r.get(7)?,
                        linked_awb_path: r.get(8)?,
                        catalog_address: r.get(9)?,
                        content_md5: r.get(10)?,
                        stream_awb_md5: r.get(11)?,
                    })
                })
                .map_err(map_sql_err)?;
            for item in rows {
                let row = item.map_err(map_sql_err)?;
                existing.insert((row.source.clone(), row.rel.clone()), row);
            }
        }

        // Seed `awb_by_md5` with existing AWB records across all sources for cross-directory pairing
        let mut awb_by_md5: HashMap<String, String> = HashMap::new();
        for prev in existing.values() {
            if prev.magic == "AFS2" && Path::new(&prev.abs_path).is_file() {
                if let Some(m) = &prev.content_md5 {
                    awb_by_md5.insert(m.clone(), prev.abs_path.clone());
                }
            }
        }

        let mut rows_to_upsert: Vec<MediaRow> = Vec::new();
        let mut seen_per_source: HashMap<String, HashSet<String>> = HashMap::new();

        for (source, root_dir) in &valid_dirs {
            let src_str = (*source).to_string();
            let seen_rels = seen_per_source.entry(src_str.clone()).or_default();
            let files = walk_files_recursive(root_dir);
            for p in files {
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
                let rel = p
                    .strip_prefix(root_dir)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                seen_rels.insert(rel.clone());
                let base_upper = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_ascii_uppercase())
                    .unwrap_or_else(|| rel.to_ascii_uppercase());
                let cat_addr = addr_by_hash.get(&base_upper).cloned();

                if let Some(prev) = existing.get(&(src_str.clone(), rel.clone())) {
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
                        } else if reused.magic == "@UTF" {
                            // Clear stale linked_awb_path if the previously linked AWB vanished on disk
                            if let Some(la) = &reused.linked_awb_path {
                                if !Path::new(la).is_file() {
                                    reused.linked_awb_path = None;
                                }
                            }
                            if reused.stream_awb_md5.is_none() {
                                // Lightweight re-parse only for legacy rows that lacked `stream_awb_md5`
                                if let Ok(info) = inspect_media_file(&p, false) {
                                    reused.stream_awb_md5 =
                                        info.acb.and_then(|a| a.stream_awb_md5);
                                }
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
                    source: src_str.clone(),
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
        }

        for row in &mut rows_to_upsert {
            if let Some(s_md5) = &row.stream_awb_md5 {
                if let Some(awb_path) = awb_by_md5.get(s_md5) {
                    row.linked_awb_path = Some(awb_path.clone());
                } else if row
                    .linked_awb_path
                    .as_deref()
                    .map(|p| !Path::new(p).is_file())
                    .unwrap_or(false)
                {
                    row.linked_awb_path = None;
                }
            }
        }

        let tx = self.conn.transaction().map_err(map_sql_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO media_file(installation_id, source, relative_path, abs_path, magic, size, mtime_ns,
                                            bank_name, cue_names_json, linked_awb_path, catalog_address, content_md5, stream_awb_md5)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                     ON CONFLICT(installation_id, source, relative_path) DO UPDATE SET
                        abs_path = excluded.abs_path,
                        magic = excluded.magic,
                        size = excluded.size,
                        mtime_ns = excluded.mtime_ns,
                        bank_name = COALESCE(excluded.bank_name, media_file.bank_name),
                        cue_names_json = COALESCE(excluded.cue_names_json, media_file.cue_names_json),
                        linked_awb_path = excluded.linked_awb_path,
                        catalog_address = COALESCE(excluded.catalog_address, media_file.catalog_address),
                        content_md5 = COALESCE(excluded.content_md5, media_file.content_md5),
                        stream_awb_md5 = COALESCE(excluded.stream_awb_md5, media_file.stream_awb_md5)",
                )
                .map_err(map_sql_err)?;
            for r in &rows_to_upsert {
                stmt.execute(params![
                    installation_id,
                    r.source,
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
                    r.stream_awb_md5,
                ])
                .map_err(map_sql_err)?;
            }
        }

        // Prune vanished Sound files for scanned sources
        {
            let mut del = tx
                .prepare(
                    "DELETE FROM media_file WHERE installation_id = ?1 AND source = ?2 AND relative_path = ?3",
                )
                .map_err(map_sql_err)?;
            for (src, rel) in existing.keys() {
                if let Some(seen) = seen_per_source.get(src) {
                    if !seen.contains(rel) {
                        let _ = del.execute(params![installation_id, src, rel]);
                    }
                }
            }
        }
        tx.commit().map_err(map_sql_err)?;
        Ok(rows_to_upsert.len())
    }

    /// Lookup an L2 derived cache entry (checking `L2_PARSER_REVISION`) and touch `last_access`.
    pub fn get_derived_cache(
        &mut self,
        cache_key: &str,
        expected_dep_fp: Option<&str>,
    ) -> AssetResult<Option<DerivedCacheEntry>> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT location, dep_fingerprint, metadata_json
                 FROM derived_cache
                 WHERE cache_key = ?1 AND revision = ?2",
                params![cache_key, L2_PARSER_REVISION],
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
                if !self.read_only {
                    let _ = self.conn.execute(
                        "DELETE FROM derived_cache WHERE cache_key = ?1",
                        params![cache_key],
                    );
                }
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
    #[allow(clippy::too_many_arguments)]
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
        let effective_size = if size == 0 {
            meta_str.as_ref().map(|s| s.len() as u64).unwrap_or(0)
        } else {
            size
        };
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
                    L2_PARSER_REVISION,
                    dep_fingerprint,
                    loc_str,
                    effective_size as i64,
                    now,
                    meta_str,
                ],
            )
            .map_err(map_sql_err)?;
        self.prune_derived_cache_lru(max_total_bytes)?;
        Ok(())
    }

    pub fn invalidate_derived_by_dependency(&mut self, dep_fingerprint: &str) -> AssetResult<usize> {
        self.ensure_writable()?;
        let mut locs: Vec<String> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT location FROM derived_cache WHERE dep_fingerprint = ?1 AND location IS NOT NULL",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![dep_fingerprint], |r| r.get::<_, String>(0))
                .map_err(map_sql_err)?;
            for item in rows {
                locs.push(item.map_err(map_sql_err)?);
            }
        }
        for p in locs {
            let _ = fs::remove_file(p);
        }
        let removed = self
            .conn
            .execute(
                "DELETE FROM derived_cache WHERE dep_fingerprint = ?1",
                params![dep_fingerprint],
            )
            .map_err(map_sql_err)?;
        Ok(removed)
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
    ) -> AssetResult<Option<BundleVersionLookup>> {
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

    /// Register a list of standalone on-disk Unity bundle files (without a `catalog.bin`)
    /// so `scan_l1_pending_advanced(standalone_only: true)` can scan them incrementally using
    /// `(path, size, mtime_ns)` as the content identity. Does NOT insert a synthetic `version`
    /// row (so it never shadows L0 catalog versions or tricks `extract --address`).
    pub fn register_standalone_bundles(
        &mut self,
        installation_id: &str,
        bundle_paths: &[PathBuf],
        _catalog_hash: Option<&str>,
    ) -> AssetResult<usize> {
        self.ensure_writable()?;
        let now = utc_now_iso();
        let tx = self.conn.transaction().map_err(map_sql_err)?;

        let mut registered = 0usize;
        for p in bundle_paths {
            let Some((sz, mtime_ns)) = file_stamp(p) else {
                continue;
            };
            let abs = p.to_string_lossy().into_owned();
            let norm_id = abs.replace('\\', "/");
            let mut h = Sha256::new();
            h.update(b"standalone:");
            h.update(norm_id.as_bytes());
            h.update(b":");
            h.update(sz.to_le_bytes());
            h.update(b":");
            h.update(mtime_ns.to_le_bytes());
            let ident = h.finalize().to_vec();
            let bid_label = hbr_unity_meta::discovery::bundle_id(p);

            let existing_bid: Option<i64> = tx
                .query_row(
                    "SELECT id FROM bundle WHERE identity = ?1",
                    params![ident],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            let bundle_id = if let Some(id) = existing_bid {
                id
            } else {
                tx.execute(
                    "INSERT INTO bundle(identity, bundle_name, size, crc, status, parser_revision, updated_at)
                     VALUES(?1, ?2, ?3, 0, 'pending', 0, ?4)",
                    params![ident, bid_label, sz as i64, now],
                )
                .map_err(map_sql_err)?;
                tx.last_insert_rowid()
            };

            // Remove stale local_file rows for the same path pointing at an older identity
            tx.execute(
                "DELETE FROM local_file WHERE installation_id = ?1 AND abs_path = ?2 AND bundle_id != ?3",
                params![installation_id, abs, bundle_id],
            )
            .map_err(map_sql_err)?;

            tx.execute(
                "INSERT INTO local_file(installation_id, bundle_id, source, relative_path, abs_path, size, mtime_ns)
                 VALUES(?1, ?2, 'install', ?3, ?4, ?5, ?6)
                 ON CONFLICT(installation_id, bundle_id, source) DO UPDATE SET
                     relative_path = excluded.relative_path,
                     abs_path = excluded.abs_path,
                     size = excluded.size,
                     mtime_ns = excluded.mtime_ns",
                params![installation_id, bundle_id, bid_label, abs, sz as i64, mtime_ns as i64],
            )
            .map_err(map_sql_err)?;
            registered += 1;
        }

        tx.commit().map_err(map_sql_err)?;
        Ok(registered)
    }

    fn preferred_local_path_for_bundle(&self, bundle_id: i64) -> AssetResult<Option<PathBuf>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT abs_path FROM local_file
                 WHERE bundle_id = ?1
                   AND relative_path NOT LIKE 'Sound/%'
                   AND relative_path NOT LIKE 'persistent/Sound/%'
                 ORDER BY CASE source WHEN 'install' THEN 0 WHEN 'cache' THEN 1 WHEN 'fetched' THEN 2 ELSE 3 END, id ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![bundle_id], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        for item in rows {
            let pb = PathBuf::from(item.map_err(map_sql_err)?);
            if pb.is_file() {
                return Ok(Some(pb));
            }
        }
        Ok(None)
    }

    /// Query distinct existing local bundle paths containing objects matching optional Unity
    /// `types` and/or case-insensitive container path glob (mirrors Python `Index.bundles_for`).
    pub fn local_bundles_for_types_or_glob(
        &self,
        types: Option<&[String]>,
        container_glob: Option<&str>,
    ) -> AssetResult<Vec<PathBuf>> {
        let mut class_ids: Option<HashSet<i32>> = None;
        if let Some(tlist) = types {
            if !tlist.is_empty() {
                let mut set = HashSet::new();
                for tname in tlist {
                    if let Some(cid) = class_name_to_id(tname) {
                        set.insert(cid);
                    }
                    let db_cid: Option<i32> = self
                        .conn
                        .query_row(
                            "SELECT class_id FROM type_dict WHERE lower(name) = lower(?1) LIMIT 1",
                            params![tname],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(map_sql_err)?;
                    if let Some(cid) = db_cid {
                        set.insert(cid);
                    }
                }
                if set.is_empty() {
                    return Ok(Vec::new());
                }
                class_ids = Some(set);
            }
        }

        let norm_glob = container_glob.map(|g| g.replace('\\', "/").to_ascii_lowercase());
        let mut matched_bids: BTreeSet<i64> = BTreeSet::new();

        if let Some(g) = norm_glob {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT DISTINCT sf.bundle_id, cm.container_path, o.class_id
                     FROM container_mapping cm
                     JOIN serialized_file sf ON sf.id = cm.file_id
                     LEFT JOIN object o ON o.file_id = cm.file_id
                                        AND o.path_id = cm.target_path_id
                                        AND cm.target_file_ref = 0",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i32>>(2)?,
                    ))
                })
                .map_err(map_sql_err)?;
            for item in rows {
                let (bid, cpath, cid_opt) = item.map_err(map_sql_err)?;
                let clow = cpath.replace('\\', "/").to_ascii_lowercase();
                if !fnmatch_ci(&g, &clow) {
                    continue;
                }
                if let Some(cids) = &class_ids {
                    if let Some(cid) = cid_opt {
                        if !cids.contains(&cid) {
                            continue;
                        }
                    } else {
                        continue;
                    }
                }
                matched_bids.insert(bid);
            }
        } else if let Some(cids) = class_ids {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT DISTINCT sf.bundle_id, o.class_id
                     FROM object o
                     JOIN serialized_file sf ON sf.id = o.file_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i32>(1)?)))
                .map_err(map_sql_err)?;
            for item in rows {
                let (bid, cid) = item.map_err(map_sql_err)?;
                if cids.contains(&cid) {
                    matched_bids.insert(bid);
                }
            }
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT DISTINCT bundle_id FROM local_file")
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, i64>(0))
                .map_err(map_sql_err)?;
            for item in rows {
                matched_bids.insert(item.map_err(map_sql_err)?);
            }
        }

        let mut out_set: BTreeSet<PathBuf> = BTreeSet::new();
        for bid in matched_bids {
            if let Some(pb) = self.preferred_local_path_for_bundle(bid)? {
                out_set.insert(pb);
            }
        }
        Ok(out_set.into_iter().collect())
    }

    /// Query distinct existing local bundle paths owning (and depended on by) catalog addresses
    /// matching exact `keys` and/or case-insensitive `glob` (mirrors `AssetIndexDB.bundles_for_addresses`).
    pub fn local_bundles_for_addresses(
        &self,
        keys: Option<&[String]>,
        glob: Option<&str>,
    ) -> AssetResult<Vec<PathBuf>> {
        let Some(vid) = self.latest_version_id()? else {
            return Ok(Vec::new());
        };
        let key_set: Option<HashSet<String>> = keys.and_then(|ks| {
            if ks.is_empty() {
                None
            } else {
                Some(ks.iter().map(|s| s.to_ascii_lowercase()).collect())
            }
        });
        let glob_low = glob.map(|g| g.replace('\\', "/").to_ascii_lowercase());

        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT aa.key, aa.owner_bundle_id
                 FROM asset_address aa
                 WHERE aa.version_id = ?1 AND aa.owner_bundle_id IS NOT NULL",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![vid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(map_sql_err)?;
        let mut owner_bids: BTreeSet<i64> = BTreeSet::new();
        for item in rows {
            let (k, owner_bid) = item.map_err(map_sql_err)?;
            let klow = k.replace('\\', "/").to_ascii_lowercase();
            let mut matched = false;
            if let Some(ks) = &key_set {
                if ks.contains(&klow) {
                    matched = true;
                }
            }
            if let Some(g) = &glob_low {
                if fnmatch_ci(g, &klow) {
                    matched = true;
                }
            }
            if key_set.is_none() && glob_low.is_none() {
                matched = true;
            }
            if matched {
                owner_bids.insert(owner_bid);
            }
        }

        // Union dependency bundles for all matched owner bundles (mirrors Python bundles_for_addresses)
        let mut all_bids = owner_bids.clone();
        let mut dep_stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT dep_bundle_id FROM dependency
                 WHERE version_id = ?1 AND owner_bundle_id = ?2",
            )
            .map_err(map_sql_err)?;
        for obid in &owner_bids {
            let drows = dep_stmt
                .query_map(params![vid, obid], |r| r.get::<_, i64>(0))
                .map_err(map_sql_err)?;
            for ditem in drows {
                all_bids.insert(ditem.map_err(map_sql_err)?);
            }
        }

        let mut out = BTreeSet::new();
        for bid in all_bids {
            if let Some(pb) = self.preferred_local_path_for_bundle(bid)? {
                out.insert(pb);
            }
        }
        Ok(out.into_iter().collect())
    }

    /// Return all `(container_path, abs_path)` pairs from indexed local bundles (one preferred
    /// local file per `bundle_id`; used by preset index-backend fallback).
    pub fn local_containers_by_bundle(&self) -> AssetResult<Vec<(String, PathBuf)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT cm.container_path, sf.bundle_id
                 FROM container_mapping cm
                 JOIN serialized_file sf ON sf.id = cm.file_id",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(map_sql_err)?;
        let mut path_cache: HashMap<i64, Option<PathBuf>> = HashMap::new();
        let mut out = Vec::new();
        for item in rows {
            let (cpath, bid) = item.map_err(map_sql_err)?;
            let cached = match path_cache.get(&bid) {
                Some(v) => v.clone(),
                None => {
                    let resolved = self.preferred_local_path_for_bundle(bid)?;
                    path_cache.insert(bid, resolved.clone());
                    resolved
                }
            };
            if let Some(pb) = cached {
                out.push((cpath, pb));
            }
        }
        Ok(out)
    }

    /// Resolve transitive dependency bundle paths (L0 `dependency` + L1 `external_ref` CABs)
    /// for a local bundle file path, capped at `max_bundles` (mirrors Python `BundleLoader`).
    /// Returns `(dep_paths_excluding_self, closure_truncated)`.
    pub fn resolve_local_bundle_closure(
        &self,
        target_path: &Path,
        max_bundles: usize,
    ) -> AssetResult<(Vec<PathBuf>, bool)> {
        let abs = target_path.to_string_lossy().into_owned();
        let fname = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let norm_suffix = format!("/{fname}");
        let latest_vid = self.latest_version_id()?;

        let mut bid_opt: Option<i64> = self
            .conn
            .query_row(
                "SELECT lf.bundle_id FROM local_file lf
                 WHERE lf.abs_path = ?1
                    OR lf.relative_path = ?2
                    OR lf.relative_path LIKE '%' || ?3
                 ORDER BY CASE
                     WHEN lf.abs_path = ?1 THEN 0
                     WHEN lf.relative_path = ?2 THEN 1
                     ELSE 2
                 END
                 LIMIT 1",
                params![abs, fname, norm_suffix],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;

        if bid_opt.is_none() {
            if let Some(vid) = latest_vid {
                bid_opt = self
                    .conn
                    .query_row(
                        "SELECT bundle_id FROM version_bundle
                         WHERE version_id = ?1 AND bundle_file = ?2
                         LIMIT 1",
                        params![vid, fname],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(map_sql_err)?;
            }
        }

        let Some(root_bid) = bid_opt else {
            return Ok((Vec::new(), false));
        };

        let latest_vid = match latest_vid {
            Some(v) if self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM version_bundle WHERE version_id=?1 AND bundle_id=?2)",
                params![v, root_bid], |r| r.get::<_, bool>(0)).map_err(map_sql_err)? => Some(v),
            _ => None,
        };
        let cap = max_bundles.max(1);
        let mut visited: HashSet<i64> = HashSet::new();
        visited.insert(root_bid);
        let mut queue: VecDeque<i64> = VecDeque::new();
        queue.push_back(root_bid);
        let mut dep_paths: Vec<PathBuf> = Vec::new();
        let mut truncated = false;
        let mut missing = false;

        let mut l0_stmt = self
            .conn
            .prepare(
                "SELECT dep_bundle_id FROM dependency
                 WHERE version_id = ?1 AND owner_bundle_id = ?2",
            )
            .map_err(map_sql_err)?;
        let mut l1_stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT sf_target.bundle_id
                 FROM serialized_file sf_src
                 JOIN external_ref er ON er.file_id = sf_src.id
                 JOIN serialized_file sf_target
                   ON sf_target.internal_name = er.cab COLLATE NOCASE
                 WHERE sf_src.bundle_id = ?1 AND er.cab IS NOT NULL AND er.cab != ''
                   AND (?2 IS NULL OR EXISTS (SELECT 1 FROM version_bundle vb
                       WHERE vb.version_id=?2 AND vb.bundle_id=sf_target.bundle_id))",
            )
            .map_err(map_sql_err)?;

        while let Some(cur) = queue.pop_front() {
            let mut next_ids: Vec<i64> = Vec::new();
            if let Some(vid) = latest_vid {
                let rows = l0_stmt
                    .query_map(params![vid, cur], |r| r.get::<_, i64>(0))
                    .map_err(map_sql_err)?;
                for item in rows {
                    next_ids.push(item.map_err(map_sql_err)?);
                }
            }
            let l1_rows = l1_stmt
                .query_map(params![cur, latest_vid], |r| r.get::<_, i64>(0))
                .map_err(map_sql_err)?;
            for item in l1_rows {
                next_ids.push(item.map_err(map_sql_err)?);
            }

            for dep_id in next_ids {
                if !visited.insert(dep_id) {
                    continue;
                }
                if let Some(pb) = self.preferred_local_path_for_bundle(dep_id)? {
                    if pb != target_path {
                        // Only count loaded on-disk bundles (target + dep_paths) against cap
                        if 1 + dep_paths.len() >= cap {
                            truncated = true;
                            break;
                        }
                        dep_paths.push(pb);
                        queue.push_back(dep_id);
                    }
                } else {
                    // Keep visiting the remaining dependencies for best-effort batch output.
                    missing = true;
                }
            }
            if truncated {
                break;
            }
        }

        Ok((dep_paths, truncated || missing))
    }
}

fn fnmatch_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fn rec(p: &[char], t: &[char], pi: usize, ti: usize) -> bool {
        let mut pi = pi;
        let mut ti = ti;
        while pi < p.len() {
            match p[pi] {
                '*' => {
                    while pi < p.len() && p[pi] == '*' {
                        pi += 1;
                    }
                    if pi == p.len() {
                        return true;
                    }
                    for k in ti..=t.len() {
                        if rec(p, t, pi, k) {
                            return true;
                        }
                    }
                    return false;
                }
                '?' => {
                    if ti >= t.len() {
                        return false;
                    }
                    pi += 1;
                    ti += 1;
                }
                c => {
                    if ti >= t.len() || t[ti] != c {
                        return false;
                    }
                    pi += 1;
                    ti += 1;
                }
            }
        }
        ti == t.len()
    }
    rec(&p, &t, 0, 0)
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sha256_file_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().to_vec())
}

fn walk_files_recursive(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let md = fs::metadata(path).ok()?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    Some((md.len(), mtime))
}

fn available_disk_bytes(dir: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let path_w: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_avail: u64 = 0;
        let mut total: u64 = 0;
        let mut total_free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                path_w.as_ptr(),
                &mut free_avail,
                &mut total,
                &mut total_free,
            )
        };
        if ok != 0 {
            Some(free_avail)
        } else {
            None
        }
    }
    #[cfg(unix)]
    {
        let out = std::process::Command::new("df")
            .arg("-kP")
            .arg(dir)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().nth(1)?;
        let avail_kib: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
        Some(avail_kib.saturating_mul(1024))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = dir;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn digest_is_scoped_to_the_read_file_and_replacement_is_rejected() {
        let dir = std::env::temp_dir().join(format!("hbr_verify_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut db = AssetIndexDb::open_rw(dir.join("db.sqlite")).unwrap();
        let target = dir.join("a.bundle");
        fs::write(&target, b"one").unwrap();
        let path = target.to_str().unwrap();
        db.conn.execute("INSERT INTO bundle(id, identity) VALUES(1,X'11')", []).unwrap();
        db.conn.execute("INSERT INTO local_file(installation_id,bundle_id,source,relative_path,abs_path)
            VALUES('a',1,'install','a',?1),('b',1,'install','b','another')", [path]).unwrap();
        let scan = BundleScanOutput { path: path.into(), unityfs_version: 6, flags: 0, serialized_files: vec![] };
        db.store_scanned_file(1, &scan, Some(b"one"), path, file_stamp(&target).unwrap(), true).unwrap();
        let count: i64 = db.conn.query_row("SELECT COUNT(*) FROM local_file WHERE verified_digest IS NOT NULL",
            [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1);
        fs::write(&target, b"two").unwrap();
        assert!(db.store_scanned_file(1, &scan, Some(b"two"), path, file_stamp(&target).unwrap(), true).is_err());
        drop(db);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn object_results_follow_active_catalog_and_include_locator() {
        let dir = std::env::temp_dir().join(format!("hbr_object_scope_{}", std::process::id()));
        let db = AssetIndexDb::open_rw(dir.join("db.sqlite")).unwrap();
        db.conn.execute_batch("
            INSERT INTO version(id,source,catalog_source,catalog_digest,created_at)
                VALUES(1,'global','installed','a','now'),(2,'global','installed','b','now');
            INSERT INTO bundle(id,identity,status) VALUES(1,X'01','indexed'),(2,X'02','indexed');
            INSERT INTO version_bundle(version_id,bundle_id,logical_name,bundle_file,availability)
                VALUES(1,1,'a','a.bundle','installed'),(2,2,'b','b.bundle','cached');
            INSERT INTO serialized_file(id,bundle_id,internal_name) VALUES(1,1,'A'),(2,2,'B');
            INSERT INTO object(file_id,path_id,class_id) VALUES(1,17,213),(2,17,213);
        ").unwrap();
        let q = AssetQuery { kind: QueryKind::Objects, limit: 10, ..Default::default() };
        let page = db.query(&q).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].bundle_file.as_deref(), Some("b.bundle"));
        assert_eq!(page.items[0].availability, Some(Availability::Cached));
        db.conn.execute("INSERT INTO meta VALUES('active_version','1')", []).unwrap();
        assert_eq!(db.query(&q).unwrap().items[0].bundle_file.as_deref(), Some("a.bundle"));
        assert!(AssetIndexDb::try_open_rw(dir.join("db.sqlite")).is_err());
        drop(db);
        let _ = fs::remove_dir_all(dir);
    }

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

    #[test]
    fn keyset_pagination_works_for_bundles_objects_and_media_without_loops() {
        let dir = std::env::temp_dir().join(format!(
            "hbr_asset_index_all_kinds_{}",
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
        // Add SortingGroup (class_id 210, outside 35-class hardcoded list) to type_dict
        db.conn
            .execute("INSERT OR IGNORE INTO type_dict(name, class_id) VALUES('SortingGroup', 210)", [])
            .unwrap();

        for (idx, bname) in ["zeta.bundle", "alpha.bundle", "mid.bundle", "beta.bundle"]
            .iter()
            .enumerate()
        {
            let bid = (idx + 1) as i64;
            let ident = vec![bid as u8; 32];
            db.conn
                .execute(
                    "INSERT INTO bundle(id, identity, bundle_name, status, parser_revision) VALUES(?1, ?2, ?3, 'indexed', 1)",
                    params![bid, ident, bname],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO version_bundle(version_id, bundle_id, logical_name, bundle_file, availability)
                     VALUES(1, ?1, ?2, ?2, 'installed')",
                    params![bid, bname],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO serialized_file(id, bundle_id, internal_name) VALUES(?1, ?1, ?2)",
                    params![bid, format!("CAB-{bid}")],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO object(file_id, path_id, class_id, byte_offset, byte_size) VALUES(?1, ?2, 210, 0, 16)",
                    params![bid, bid * 100],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO media_file(installation_id, source, relative_path, abs_path, magic, size, mtime_ns, bank_name)
                     VALUES('inst1', 'install', ?1, ?1, '@UTF', 100, 1, ?2)",
                    params![format!("F{bid}"), format!("Bank_{bname}")],
                )
                .unwrap();
        }

        for kind in [QueryKind::Bundles, QueryKind::Objects, QueryKind::Media] {
            for sort in [SortOrder::IdAsc, SortOrder::KeyAsc, SortOrder::KeyDesc] {
                let mut collected = Vec::new();
                let mut cursor: Option<String> = None;
                let mut guard = 0usize;
                loop {
                    guard += 1;
                    assert!(guard <= 10, "infinite pagination loop for {kind:?} {sort:?}");
                    let page = db
                        .query(&AssetQuery {
                            kind,
                            version_id: Some(1),
                            sort,
                            cursor: cursor.clone(),
                            limit: 2,
                            ..Default::default()
                        })
                        .unwrap();
                    collected.extend(page.items.into_iter().map(|i| (i.id, i.key)));
                    if page.next_cursor.is_none() {
                        break;
                    }
                    cursor = page.next_cursor;
                }
                assert_eq!(collected.len(), 4, "mismatch for {kind:?} {sort:?}");
            }
        }

        // Verify type_dict lookup for SortingGroup AND empty page for unknown asset_type
        let sg = db
            .query(&AssetQuery {
                kind: QueryKind::Objects,
                asset_type: Some("SortingGroup".to_string()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(sg.items.len(), 4);
        assert_eq!(sg.items[0].asset_type.as_deref(), Some("SortingGroup"));

        let unknown = db
            .query(&AssetQuery {
                kind: QueryKind::Objects,
                asset_type: Some("NonExistentUnityClass".to_string()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(unknown.items.is_empty());

        // Verify media availability filter (`Installed` -> install, `Cached` -> persistent, `RemoteOnly` -> empty)
        db.conn
            .execute(
                "INSERT INTO media_file(installation_id, source, relative_path, abs_path, magic, size, mtime_ns, bank_name)
                 VALUES('inst1', 'persistent', 'P1', 'P1', '@UTF', 200, 2, 'Bank_Persistent')",
                [],
            )
            .unwrap();
        let media_inst = db
            .query(&AssetQuery {
                kind: QueryKind::Media,
                availability: Some(Availability::Installed),
                limit: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(media_inst.items.len(), 4);
        let media_cached = db
            .query(&AssetQuery {
                kind: QueryKind::Media,
                availability: Some(Availability::Cached),
                limit: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(media_cached.items.len(), 1);
        assert_eq!(media_cached.items[0].availability, Some(Availability::Cached));
        let media_remote = db
            .query(&AssetQuery {
                kind: QueryKind::Media,
                availability: Some(Availability::RemoteOnly),
                limit: 20,
                ..Default::default()
            })
            .unwrap();
        assert!(media_remote.items.is_empty());

        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_prunes_orphaned_local_files_and_bundles() {
        let dir = std::env::temp_dir().join(format!("hbr_asset_index_gc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("asset_index.sqlite");

        let mut db = AssetIndexDb::open_rw(&db_path).unwrap();
        db.conn
            .execute(
                "INSERT INTO bundle(id, identity, bundle_name, status) VALUES(1, ?1, 'orphan.bundle', 'indexed')",
                params![vec![9u8; 32]],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO local_file(installation_id, bundle_id, source, relative_path, abs_path)
                 VALUES('i1', 1, 'install', 'orphan.bundle', 'orphan.bundle')",
                [],
            )
            .unwrap();
        let removed = db.gc_unreachable_bundles().unwrap();
        assert_eq!(removed, 1);
        let lf_cnt: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM local_file", [], |r| r.get(0))
            .unwrap();
        assert_eq!(lf_cnt, 0);
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_v1_catalog_snapshot_atomically_to_v2() {
        let dir = std::env::temp_dir().join(format!("hbr_asset_index_mig_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("asset_index.sqlite");

        {
            let raw = Connection::open(&db_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta(key, value) VALUES('schema_version', '1');
                 CREATE TABLE version(
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     source TEXT NOT NULL,
                     asset_hash TEXT,
                     asset_version TEXT,
                     catalog_source TEXT NOT NULL,
                     catalog_digest TEXT NOT NULL,
                     build_id TEXT,
                     possibly_stale INTEGER NOT NULL DEFAULT 0,
                     stale_reason TEXT,
                     locator_id TEXT,
                     build_result_hash TEXT,
                     created_at TEXT NOT NULL
                 );
                 INSERT INTO version(id, source, catalog_source, catalog_digest, created_at)
                 VALUES(1, 'global', 'installed', 'dig1', '2026-01-01T00:00:00Z');
                 CREATE TABLE catalog_snapshot(
                     version_id INTEGER PRIMARY KEY REFERENCES version(id) ON DELETE CASCADE,
                     catalog_digest TEXT NOT NULL,
                     raw_size INTEGER,
                     compressed_bytes BLOB NOT NULL,
                     created_at TEXT NOT NULL
                 );",
            )
            .unwrap();
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(b"test").unwrap();
            let zbytes = enc.finish().unwrap();
            raw.execute(
                "INSERT INTO catalog_snapshot(version_id, catalog_digest, raw_size, compressed_bytes, created_at)
                 VALUES(1, 'dig1', 4, ?1, '2026-01-01T00:00:00Z')",
                params![zbytes],
            )
            .unwrap();
        }

        let db = AssetIndexDb::open_rw(&db_path).unwrap();
        assert_eq!(db.index_status().unwrap().schema_version, 2);
        let ver_str: String = db
            .conn
            .query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver_str, "2");
        let snap = db.load_catalog_snapshot(1).unwrap();
        assert_eq!(snap.as_deref(), Some(b"test".as_slice()));
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }
}
