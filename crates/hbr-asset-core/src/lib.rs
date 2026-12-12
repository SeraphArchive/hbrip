//! Shared hbrip asset service core (03 §2, §4, §5, §6).
//!
//! Used directly by the Rust CLI (`hbrip-cli`), the JSON-RPC 2.0 server
//! (`hbr-asset-server` for Theia / HbrStory Editor), and in-process Rust
//! consumers (Dencho).

pub mod batch;
pub mod cdn;
pub mod components;
pub mod history;
pub mod jobs;
pub mod ledger;
pub mod presets;
pub mod report;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use hbr_asset_index::{
    schema::L2_PARSER_REVISION, AssetIndexDb, IndexStatusReport, L0IngestSummary, L1ScanOptions,
    L1ScanProgress, L1ScanSummary, SpaceStats, VersionDiffReport,
};
use hbr_asset_types::{
    AssetError, AssetMetadata, AssetPage, AssetQuery, AssetRef, AssetResult, AssetState,
    Availability, CdnConfig, ComponentStatus, ConflictPolicy, ContentVersion,
    DiscoveredInstallation, ExportRequest, ExportResult, JobId, JobProgress, JobRecord,
    MissingDependency, PreviewRequest, PreviewResult, StoragePaths, INDEX_SCHEMA_VERSION,
    PROTOCOL_VERSION,
};
use hbr_catalog::{
    discover_cache_roots_with_options, discover_installations, load_local_assets_list,
    normalize_installation_path, read_steam_build_id, read_windows_playerprefs_state,
    resolve_bundle_sources_with_sound, select_effective_catalog, stable_installation_id, Catalog,
};
use hbr_masterdata::{
    diff_table_docs, query_table_doc, rows_to_csv, unpack_to_value, MasterQuery, MasterQueryPage,
    MasterSchema, MasterTableDiff, SchemaStatus,
};
use hbr_media::{
    decode_awb_subsong_to_wav, decode_cri_audio_to_wavs, demux_usm_to_ivf_and_audio,
    find_external_tool, inspect_media_file, probe_media_components, remux_usm_to_mp4,
    sanitize_media_filename, transcode_wav_with_ffmpeg, DEFAULT_HCA_KEYCODE,
};
use hbr_story_data::decode_story_or_text;
use hbr_unity_backend::{UnityWorkerClient, WorkerLaunchConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cdn::{
    fetch_bundles, fetch_historical_catalog_cancellable, CdnFetchRequest, CdnFetchSummary,
    CdnFetchTarget,
};
use crate::components::{install_component_archive, safe_join_under, ComponentInstallReport};
use crate::history::{SteamHistoryProvider, UnconfiguredSteamHistoryProvider};
use crate::jobs::{JobEventSink, JobManager};

static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);
const MAX_CONCURRENT_ASYNC_JOBS: usize = 4;

fn next_nonce() -> u64 {
    TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
}

/// Core repository trait per 03 §5.
pub trait AssetRepository: Send + Sync {
    fn query(&self, query: AssetQuery) -> AssetResult<AssetPage>;
    fn metadata(&self, asset: AssetRef) -> AssetResult<AssetMetadata>;
    fn enqueue(&self, request: AssetJob) -> AssetResult<JobId>;
}

/// Asynchronous jobs that can be queued on `AssetCore`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AssetJob {
    Preview(PreviewRequest),
    Export(ExportRequest),
    IndexBuild(IndexBuildRequest),
    CdnFetch(CdnFetchBundlesRequest),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCatalogRequest {
    #[serde(default)]
    pub game_root: Option<String>,
    #[serde(default)]
    pub aa_dir: Option<String>,
    #[serde(default)]
    pub explicit_catalog: Option<String>,
    #[serde(default)]
    pub asset_state: AssetState,
    #[serde(default)]
    pub read_playerprefs: bool,
    #[serde(default)]
    pub unity_cache_dirs: Vec<String>,
    #[serde(default)]
    pub remote_catalog_dirs: Vec<String>,
    #[serde(default)]
    pub persistent_sound_dirs: Vec<String>,
    #[serde(default)]
    pub locallow_override: Option<String>,
    #[serde(default)]
    pub fetched_cache_dir: Option<String>,
    #[serde(default = "default_true")]
    pub load_local_list: bool,
    #[serde(default = "default_true")]
    pub auto_detect_windows_cache: bool,
    #[serde(default)]
    pub index_media: bool,
}

impl Default for OpenCatalogRequest {
    fn default() -> Self {
        Self {
            game_root: None,
            aa_dir: None,
            explicit_catalog: None,
            asset_state: AssetState::default(),
            read_playerprefs: false,
            unity_cache_dirs: Vec::new(),
            remote_catalog_dirs: Vec::new(),
            persistent_sound_dirs: Vec::new(),
            locallow_override: None,
            fetched_cache_dir: None,
            load_local_list: true,
            auto_detect_windows_cache: true,
            index_media: false,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCatalogResult {
    pub installation_id: String,
    pub l0: L0IngestSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_indexed: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexBuildRequest {
    #[serde(default)]
    pub version_id: Option<i64>,
    #[serde(default)]
    pub bundle_files: Vec<String>,
    #[serde(default)]
    pub priority_bundle_files: Vec<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub sound_dir: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub workers: Option<usize>,
    #[serde(default)]
    pub pause_when_game_running: bool,
    #[serde(default)]
    pub include_failed: bool,
    #[serde(default)]
    pub verify_digests: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdnFetchBundlesRequest {
    #[serde(default)]
    pub version_id: Option<i64>,
    #[serde(default)]
    pub asset_keys: Vec<String>,
    #[serde(default)]
    pub bundle_files: Vec<String>,
    #[serde(default)]
    pub confirm_batch: bool,
    #[serde(default)]
    pub enable_cdn: bool,
    #[serde(default)]
    pub override_base_url: Option<String>,
    #[serde(default)]
    pub max_total_bytes: Option<u64>,
    #[serde(default)]
    pub max_bytes_per_sec: Option<u64>,
    #[serde(default)]
    pub max_concurrency: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterdataQueryRequest {
    pub table: String,
    #[serde(default)]
    pub version_id: Option<i64>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub field: Option<String>,
    #[serde(default)]
    pub contains: Option<String>,
    #[serde(default)]
    pub equals: Option<String>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_md_limit")]
    pub limit: usize,
    #[serde(default)]
    pub format: Option<String>, // "json" | "csv"
    #[serde(default)]
    pub schema_path: Option<String>,
    #[serde(default)]
    pub raw_file: Option<String>,
}

fn default_md_limit() -> usize {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemHelloInfo {
    pub service: String,
    pub version: String,
    pub protocol_version: String,
    pub index_schema_version: u32,
    pub data_dir: String,
    pub index_db: String,
    pub cdn_enabled_by_default: bool,
    pub capabilities: Vec<String>,
    pub components: Vec<ComponentStatus>,
}

/// Configuration for `AssetCore`.
#[derive(Debug, Clone)]
pub struct AssetCoreConfig {
    pub storage: StoragePaths,
    pub cdn: CdnConfig,
    pub preview_cache_max_bytes: u64,
    pub read_only_db: bool,
    pub worker_config: Option<WorkerLaunchConfig>,
    pub protected_game_roots: Vec<PathBuf>,
}

impl Default for AssetCoreConfig {
    fn default() -> Self {
        let storage = StoragePaths::default_os_paths();
        let worker_config = UnityWorkerClient::discover(&storage.components_dir, &[]);
        Self {
            storage,
            cdn: CdnConfig::default(),
            preview_cache_max_bytes: 512 * 1024 * 1024, // 512 MiB LRU preview cache
            read_only_db: false,
            worker_config,
            protected_game_roots: Vec::new(),
        }
    }
}

/// Thread-safe shared resource service core.
pub struct AssetCore {
    config: Mutex<AssetCoreConfig>,
    worker: Arc<UnityWorkerClient>,
    jobs: Arc<JobManager>,
    job_gate: Arc<(Mutex<usize>, Condvar)>,
    steam_history: Mutex<Arc<dyn SteamHistoryProvider>>,
}

impl AssetCore {
    pub fn new(config: AssetCoreConfig) -> AssetResult<Arc<Self>> {
        if !config.read_only_db {
            config.storage.ensure_dirs()?;
        }
        let worker = Arc::new(UnityWorkerClient::new(config.worker_config.clone()));
        worker.add_allowed_root(config.storage.data_dir.clone());
        worker.add_allowed_root(config.storage.preview_cache_dir.clone());
        worker.add_allowed_root(config.storage.fetched_cache_dir.clone());
        worker.add_allowed_root(config.storage.temp_dir.clone());
        // Restrict worker writes strictly to managed cache/temp directories (never game dirs)
        worker.add_writable_root(config.storage.preview_cache_dir.clone());
        worker.add_writable_root(config.storage.temp_dir.clone());
        for root in &config.protected_game_roots {
            worker.add_allowed_root(root.clone());
        }
        Ok(Arc::new(Self {
            config: Mutex::new(config),
            worker,
            jobs: Arc::new(JobManager::new()),
            job_gate: Arc::new((Mutex::new(0), Condvar::new())),
            steam_history: Mutex::new(Arc::new(UnconfiguredSteamHistoryProvider)),
        }))
    }

    pub fn set_job_event_sink(&self, sink: JobEventSink) {
        self.jobs.set_event_sink(sink);
    }

    pub fn subscribe_job_events(&self, sink: JobEventSink) -> u64 {
        self.jobs.subscribe(sink)
    }

    pub fn unsubscribe_job_events(&self, subscription_id: u64) {
        self.jobs.unsubscribe(subscription_id);
    }

    pub fn set_steam_history_provider(&self, provider: Arc<dyn SteamHistoryProvider>) {
        if let Ok(mut g) = self.steam_history.lock() {
            *g = provider;
        }
    }

    pub fn set_cdn_config(&self, cdn: CdnConfig) {
        if let Ok(mut g) = self.config.lock() {
            g.cdn = cdn;
        }
    }

    pub fn register_protected_root(&self, root: PathBuf) {
        if let Ok(mut g) = self.config.lock() {
            if !g.protected_game_roots.contains(&root) {
                g.protected_game_roots.push(root.clone());
            }
        }
        self.worker.add_allowed_root(root);
    }

    fn snapshot_config(&self) -> AssetCoreConfig {
        self.config.lock().unwrap().clone()
    }

    fn open_db_ro(&self) -> AssetResult<AssetIndexDb> {
        let cfg = self.snapshot_config();
        AssetIndexDb::open_snapshot(&cfg.storage.index_db)
    }

    // Cache maintenance must never queue behind a full L1 scan.
    fn cache_db(&self) -> Option<AssetIndexDb> {
        let cfg = self.snapshot_config();
        if cfg.read_only_db {
            return None;
        }
        AssetIndexDb::try_open_rw(&cfg.storage.index_db).ok()
    }

    fn open_db_rw(&self) -> AssetResult<AssetIndexDb> {
        let cfg = self.snapshot_config();
        if cfg.read_only_db {
            return Err(AssetError::invalid_argument(
                "AssetCore is configured in read-only mode",
            ));
        }
        AssetIndexDb::open_rw(&cfg.storage.index_db)
    }

    /// Handshake metadata (`system/hello`) — never starts Python!
    pub fn system_hello(&self) -> SystemHelloInfo {
        let cfg = self.snapshot_config();
        let mut search_roots = vec![cfg.storage.components_dir.clone()];
        if let Ok(cwd) = std::env::current_dir() {
            search_roots.push(cwd);
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(p) = exe.parent() {
                search_roots.push(p.to_path_buf());
            }
        }

        let mut components = vec![self.worker.component_status()];
        components.extend(probe_media_components(&search_roots));

        SystemHelloInfo {
            service: "hbrip-asset-core".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_version: PROTOCOL_VERSION.to_string(),
            index_schema_version: INDEX_SCHEMA_VERSION,
            data_dir: cfg.storage.data_dir.to_string_lossy().into_owned(),
            index_db: cfg.storage.index_db.to_string_lossy().into_owned(),
            cdn_enabled_by_default: false,
            capabilities: vec![
                "system/hello".to_string(),
                "system/shutdown".to_string(),
                "installation/discover".to_string(),
                "catalog/open".to_string(),
                "assets/search".to_string(),
                "assets/metadata".to_string(),
                "assets/preview".to_string(),
                "assets/export".to_string(),
                "masterdata/query".to_string(),
                "masterdata/schema".to_string(),
                "masterdata/diff".to_string(),
                "index/status".to_string(),
                "index/build".to_string(),
                "index/gc".to_string(),
                "versions/list".to_string(),
                "versions/diff".to_string(),
                "jobs/get".to_string(),
                "jobs/list".to_string(),
                "jobs/cancel".to_string(),
                "jobs/subscribe".to_string(),
                "jobs/unsubscribe".to_string(),
                "cdn/fetch".to_string(),
                "cdn/fetch_catalog".to_string(),
            ],
            components,
        }
    }

    pub fn discover_installations(&self, hints: &[PathBuf]) -> Vec<DiscoveredInstallation> {
        discover_installations(hints)
    }

    /// Open and ingest effective Catalog (L0) directly in Rust (zero Python!).
    pub fn open_catalog(&self, req: &OpenCatalogRequest) -> AssetResult<OpenCatalogResult> {
        let cfg = self.snapshot_config();
        let mut game_root = req.game_root.as_deref().map(PathBuf::from);
        let aa_dir = match (&req.aa_dir, &game_root) {
            (Some(a), _) => Some(PathBuf::from(a)),
            (None, Some(gr)) => Some(
                gr.join("HeavenBurnsRed_Data")
                    .join("StreamingAssets")
                    .join("aa"),
            ),
            (None, None) => None,
        };
        // Derive game_root when caller supplied `aa_dir` (`.../HeavenBurnsRed_Data/StreamingAssets/aa`)
        if game_root.is_none() {
            if let Some(ap) = &aa_dir {
                let is_aa = ap
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case("aa"))
                    .unwrap_or(false);
                let is_sa = ap
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case("streamingassets"))
                    .unwrap_or(false);
                if is_aa && is_sa {
                    if let Some(cand) = ap.parent().and_then(Path::parent).and_then(Path::parent) {
                        if cand.join("HeavenBurnsRed_Data").is_dir() {
                            game_root = Some(cand.to_path_buf());
                        }
                    }
                }
            }
        }
        let explicit_cat = req.explicit_catalog.as_deref().map(PathBuf::from);

        let mut state = if req.read_playerprefs {
            read_windows_playerprefs_state(&req.asset_state.channel)
        } else {
            AssetState::default()
        };
        if req.asset_state.local_asset_hash.is_some() {
            state.local_asset_hash = req.asset_state.local_asset_hash.clone();
        }
        if req.asset_state.local_asset_version.is_some() {
            state.local_asset_version = req.asset_state.local_asset_version.clone();
        }
        if req.asset_state.local_unity_version.is_some() {
            state.local_unity_version = req.asset_state.local_unity_version.clone();
        }
        if !req.asset_state.channel.is_empty() {
            state.channel = req.asset_state.channel.clone();
        }
        if req.asset_state.build_id.is_some() {
            state.build_id = req.asset_state.build_id.clone();
        }

        let u_dirs: Vec<PathBuf> = req.unity_cache_dirs.iter().map(PathBuf::from).collect();
        let r_dirs: Vec<PathBuf> = req.remote_catalog_dirs.iter().map(PathBuf::from).collect();
        let ps_dirs: Vec<PathBuf> = req.persistent_sound_dirs.iter().map(PathBuf::from).collect();
        let fetched_override = req.fetched_cache_dir.as_deref().map(PathBuf::from);
        let eff_fetched = fetched_override
            .as_deref()
            .unwrap_or(&cfg.storage.fetched_cache_dir);
        let ll_override = req.locallow_override.as_deref().map(PathBuf::from);
        let roots = discover_cache_roots_with_options(
            game_root.as_deref().or(aa_dir.as_deref()),
            &u_dirs,
            &r_dirs,
            Some(eff_fetched),
            &ps_dirs,
            req.auto_detect_windows_cache,
            ll_override.as_deref(),
        );

        let build_id = game_root.as_deref().and_then(read_steam_build_id);
        let selection = select_effective_catalog(
            aa_dir.as_deref(),
            explicit_cat.as_deref(),
            &state,
            &roots,
            build_id.as_deref(),
        )?;

        let (cat, raw_bytes) = Catalog::read_file(&selection.catalog_path)?;
        let bundles_dir = aa_dir.as_ref().map(|a| a.join("StandaloneWindows64"));
        let sound_dir = game_root.as_ref().map(|gr| {
            gr.join("HeavenBurnsRed_Data")
                .join("StreamingAssets")
                .join("Sound")
        });
        let local_assets = if req.load_local_list {
            game_root
                .as_deref()
                .map(|gr| load_local_assets_list(Some(gr), None, None))
        } else {
            None
        };
        let resolution = resolve_bundle_sources_with_sound(
            &cat,
            bundles_dir.as_deref(),
            &roots,
            local_assets.as_ref(),
            sound_dir.as_deref(),
            &selection.channel,
        );

        let inst_anchor = game_root
            .as_deref()
            .or(aa_dir.as_deref())
            .or_else(|| selection.catalog_path.parent())
            .unwrap_or_else(|| Path::new("."));
        let installation_id = stable_installation_id(inst_anchor);

        if let Some(gr) = &game_root {
            self.register_protected_root(gr.clone());
        }
        for u in &roots.unity_cache_dirs {
            self.register_protected_root(u.clone());
        }
        for rc in &roots.remote_catalog_dirs {
            self.register_protected_root(rc.clone());
        }
        for psd in &roots.persistent_sound_dirs {
            self.register_protected_root(psd.clone());
        }
        self.worker
            .add_allowed_root(cfg.storage.data_dir.clone());

        let mut db = self.open_db_rw()?;
        let l0 = db.ingest_l0(
            &cat,
            &selection,
            &resolution,
            &installation_id,
            Some(&raw_bytes),
        )?;

        let mut media_indexed = None;
        if req.index_media {
            // Index install + persistent Sound dirs in ONE pass so cross-directory ACB<->AWB pairing works
            let mut sound_roots: Vec<(&str, PathBuf)> = Vec::new();
            if let Some(gr) = &game_root {
                let sd = gr
                    .join("HeavenBurnsRed_Data")
                    .join("StreamingAssets")
                    .join("Sound");
                if sd.is_dir() {
                    sound_roots.push(("install", sd));
                }
            }
            for psd in &roots.persistent_sound_dirs {
                if psd.is_dir() {
                    sound_roots.push(("persistent", psd.clone()));
                }
            }
            let pairs: Vec<(&str, &Path)> = sound_roots
                .iter()
                .map(|(s, p)| (*s, p.as_path()))
                .collect();
            let total_m = db.index_sound_directories(&installation_id, &pairs)?;
            media_indexed = Some(total_m);
        }

        Ok(OpenCatalogResult {
            installation_id,
            l0,
            media_indexed,
        })
    }

    pub fn index_status(&self) -> AssetResult<IndexStatusReport> {
        self.index_status_for_version(None)
    }

    pub fn index_status_for_version(
        &self,
        version_id: Option<i64>,
    ) -> AssetResult<IndexStatusReport> {
        let db = self.open_db_ro()?;
        db.index_status_for_version(version_id)
    }

    pub fn build_index_sync(
        &self,
        req: &IndexBuildRequest,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> AssetResult<L1ScanSummary> {
        self.build_index_with_progress(req, None, cancel, None)
    }

    fn build_index_with_progress(
        &self,
        req: &IndexBuildRequest,
        task_id: Option<&str>,
        cancel_arc: Option<&Arc<AtomicBool>>,
        on_progress: Option<&dyn Fn(&L1ScanProgress)>,
    ) -> AssetResult<L1ScanSummary> {
        let cancel_ref = cancel_arc.map(|c| c.as_ref());
        let mut db = self.open_db_rw()?;
        if let Some(sd) = &req.sound_dir {
            let p = Path::new(sd);
            // Infer game_root when given `.../HeavenBurnsRed_Data/StreamingAssets/Sound`
            let anchor = infer_game_root_from_sound_dir(p).unwrap_or_else(|| p.to_path_buf());
            let iid = stable_installation_id(&anchor);
            let _ = db.index_sound_dir(&iid, "install", p)?;
        }
        let only = if req.bundle_files.is_empty() {
            None
        } else {
            Some(req.bundle_files.as_slice())
        };
        let prio = if req.priority_bundle_files.is_empty() {
            None
        } else {
            Some(req.priority_bundle_files.as_slice())
        };
        let mode = req.mode.as_deref().unwrap_or("balanced");
        let n_workers = plan_l1_workers(mode, req.workers);
        let pause_for_game = req.pause_when_game_running || mode.eq_ignore_ascii_case("background");
        let pause_fn = || pause_for_game && is_game_process_running();

        let opts = L1ScanOptions {
            version_id: req.version_id,
            standalone_only: false,
            only_bundle_files: only,
            priority_bundle_files: prio,
            limit: req.limit,
            workers: n_workers,
            include_failed: req.include_failed,
            verify_digests: req.verify_digests,
            cancel: cancel_ref,
            pause: Some(&pause_fn),
            on_progress,
        };

        if self.worker.is_configured() {
            let mut fb = |bundle_path: &Path| -> AssetResult<hbr_unity_meta::BundleScanOutput> {
                if let Some(root) = coarse_bundle_root(bundle_path) {
                    self.worker.add_allowed_root(root);
                }
                let val = self.worker.call(
                    "scan_bundle",
                    serde_json::json!({ "path": bundle_path.to_string_lossy() }),
                    task_id,
                    cancel_arc,
                )?;
                let scan_val = val.get("scan").cloned().ok_or_else(|| {
                    AssetError::protocol_mismatch("worker scan_bundle missing 'scan'")
                })?;
                serde_json::from_value(scan_val).map_err(|e| {
                    AssetError::protocol_mismatch(format!("invalid worker scan_bundle payload: {e}"))
                })
            };
            db.scan_l1_pending_advanced(&opts, Some(&mut fb))
        } else {
            db.scan_l1_pending_advanced(&opts, None)
        }
    }

    pub fn versions_list(&self) -> AssetResult<Vec<ContentVersion>> {
        let db = self.open_db_ro()?;
        db.list_versions()
    }

    pub fn versions_diff(
        &self,
        from_version: i64,
        to_version: i64,
        sample_limit: usize,
    ) -> AssetResult<VersionDiffReport> {
        self.versions_diff_with_options(from_version, to_version, sample_limit, true)
    }

    pub fn versions_diff_with_options(
        &self,
        from_version: i64,
        to_version: i64,
        sample_limit: usize,
        include_l1: bool,
    ) -> AssetResult<VersionDiffReport> {
        let db = self.open_db_ro()?;
        db.diff_versions_with_options(from_version, to_version, sample_limit, include_l1)
    }

    pub fn gc_unreachable(&self) -> AssetResult<usize> {
        let mut db = self.open_db_rw()?;
        db.gc_unreachable_bundles()
    }

    pub fn space_stats(&self) -> AssetResult<SpaceStats> {
        let db = self.open_db_ro()?;
        db.space_stats()
    }

    pub fn vacuum_if_safe(&self, min_reclaimable_bytes: u64) -> AssetResult<bool> {
        let mut db = self.open_db_rw()?;
        db.vacuum_if_safe(min_reclaimable_bytes)
    }

    pub fn masterdata_schema_status(&self, schema_path: Option<&str>) -> AssetResult<SchemaStatus> {
        let sp = self.resolve_master_schema_path(schema_path)?;
        let schema = MasterSchema::from_file(&sp)?;
        Ok(schema.status())
    }

    /// Guard against accidentally modifying game installation or game cache directories.
    /// Consistently normalizes non-existent descendants and Windows `\\?\` prefixes so
    /// neither in-memory nor standalone CLI export calls can write into game-owned paths.
    fn reject_game_dir_write(&self, target_dir: &Path) -> AssetResult<()> {
        let norm_target = normalize_path_for_guard(target_dir);
        let cfg = self.snapshot_config();

        let mut protected: Vec<PathBuf> = cfg.protected_game_roots.clone();
        // Also protect discovered local Steam/HBR installs & Windows LocalLow game dirs in fresh CLI processes
        for inst in discover_installations(&[]) {
            protected.push(PathBuf::from(inst.game_root));
        }
        #[cfg(windows)]
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let ll = PathBuf::from(profile).join("AppData").join("LocalLow");
            protected.push(ll.join("Unity").join("wfs_HeavenBurnsRed"));
            protected.push(ll.join("wfs").join("HeavenBurnsRed"));
        }

        for prot in &protected {
            let norm_prot = normalize_path_for_guard(prot);
            if path_is_within(&norm_target, &norm_prot) {
                return Err(AssetError::invalid_argument(format!(
                    "refusing to write export inside protected game/cache directory: {}",
                    prot.display()
                )));
            }
        }
        if norm_target.contains("heavenburnsred_data")
            || norm_target.contains("wfs_heavenburnsred")
            || norm_target.contains("com.unity.addressables")
            || norm_target.contains("/assetbundlecache")
            || norm_target.contains("/wfs/heavenburnsred")
        {
            return Err(AssetError::invalid_argument(format!(
                "refusing to write into game-owned directory: {}",
                target_dir.display()
            )));
        }
        Ok(())
    }

    /// Generate or fetch cached preview for an asset (03 §4).
    pub fn preview_sync(
        &self,
        req: &PreviewRequest,
        task_id: Option<&str>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> AssetResult<PreviewResult> {
        let cfg = self.snapshot_config();

        // Sound/ CRIWARE media preview (pure Rust metadata + optional on-demand WAV preview)
        {
            let db = self.open_db_ro()?;
            if req.asset.media_path.is_some() {
                let meta = db.resolve_metadata(&req.asset)?;
                return self.build_media_preview(req, &meta);
            }
            if req.asset.key.is_some() {
                if let Ok(meta) = db.resolve_metadata(&req.asset) {
                    if meta.bundle_file.is_none() {
                        return self.build_media_preview(req, &meta);
                    }
                }
            }
        }

        // Resolve metadata & full dependency closure & check availability gate
        let (meta, closure) = {
            let db = self.open_db_ro()?;
            let m = db.resolve_metadata(&req.asset)?;
            let cl = db.resolve_dependency_closure(&req.asset)?;
            (m, cl)
        };
        if !closure.missing.is_empty() {
            return Err(AssetError::unavailable(
                format!(
                    "cannot preview '{}': {} bundle(s) in dependency closure are unavailable",
                    req.asset
                        .key
                        .as_deref()
                        .or(req.asset.bundle_file.as_deref())
                        .unwrap_or("<asset>"),
                    closure.missing.len()
                ),
                closure.missing,
            ));
        }

        let cache_key = compute_preview_cache_key(req, &closure.dep_fingerprint);

        // Check L2 derived_cache hit (works in BOTH RW and RO modes!)
        {
            let cache_hit = self.cache_db().or_else(|| self.open_db_ro().ok())
                .and_then(|mut db| {
                    db.get_derived_cache(&cache_key, Some(&closure.dep_fingerprint))
                        .ok()
                        .flatten()
                });
            if let Some((loc, meta_val)) = cache_hit {
                if let Some(mut cached) = meta_val
                    .and_then(|v| serde_json::from_value::<PreviewResult>(v).ok())
                {
                    cached.asset = req.asset.clone();
                    cached.from_cache = true;
                    if loc.is_some() {
                        cached.file_path = loc;
                    }
                    return Ok(cached);
                }
            }
        }

        // Dispatch to persistent Python UnityPy Worker
        let target_dir = if cfg.read_only_db {
            fs::create_dir_all(&cfg.storage.temp_dir)?;
            self.worker.add_allowed_root(cfg.storage.temp_dir.clone());
            self.worker.add_writable_root(cfg.storage.temp_dir.clone());
            cfg.storage.temp_dir.clone()
        } else {
            fs::create_dir_all(&cfg.storage.preview_cache_dir)?;
            self.worker
                .add_allowed_root(cfg.storage.preview_cache_dir.clone());
            self.worker
                .add_writable_root(cfg.storage.preview_cache_dir.clone());
            cfg.storage.preview_cache_dir.clone()
        };
        let out_file = if cfg.read_only_db {
            target_dir.join(format!("ro-preview-{}-{}.out", std::process::id(), next_nonce()))
        } else {
            target_dir.join(format!("{cache_key}.out"))
        };
        for p in &closure.all_local_paths {
            if let Some(root) = coarse_bundle_root(p) {
                self.worker.add_allowed_root(root);
            }
        }

        let bundle_paths: Vec<String> = closure
            .all_local_paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        // Forward resolved `internal_id` (falling back to `asset.key`) so Addressables aliases work cleanly
        let effective_key = req.asset.key.as_deref();

        let worker_val = self.worker.call(
            "preview",
            serde_json::json!({
                "bundle_paths": bundle_paths,
                "output_path": out_file.to_string_lossy(),
                "max_dimension": req.max_dimension,
                "format": req.format,
                "dep_fingerprint": closure.dep_fingerprint,
                "asset_key": effective_key,
                "internal_id": effective_key.and(meta.internal_id.as_deref()),
                "object": req.asset.object,
                "allow_raw_fallback": req.allow_raw_fallback,
            }),
            task_id,
            cancel,
        )?;

        let mut result = PreviewResult {
            asset: req.asset.clone(),
            kind: worker_val
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            mime_type: worker_val
                .get("mime_type")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_string(),
            file_path: worker_val
                .get("file_path")
                .and_then(Value::as_str)
                .map(str::to_string),
            text_preview: worker_val
                .get("text_preview")
                .and_then(Value::as_str)
                .map(str::to_string),
            json_preview: worker_val.get("json_preview").cloned(),
            width: worker_val
                .get("width")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            height: worker_val
                .get("height")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            has_alpha: worker_val.get("has_alpha").and_then(Value::as_bool),
            from_cache: false,
            metadata: worker_val
                .get("metadata")
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default(),
        };

        // Enrich Text/Story previews via `hbr-story-data` (encoding, Lua decrypt, asset refs)
        if matches!(result.kind.as_str(), "text" | "lua" | "story") {
            let raw_text_bytes: Option<Vec<u8>> = result
                .file_path
                .as_deref()
                .and_then(|p| fs::read(p).ok())
                .or_else(|| result.text_preview.as_deref().map(|s| s.as_bytes().to_vec()));
            if let Some(raw) = raw_text_bytes {
                let story_doc = decode_story_or_text(&raw, meta.internal_id.as_deref().or(effective_key));
                let worker_already_decrypted = result
                    .metadata
                    .get("decrypted_lua")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                result
                    .metadata
                    .insert("encoding".to_string(), Value::String(story_doc.encoding));
                result.metadata.insert(
                    "encrypted_lua".to_string(),
                    Value::Bool(story_doc.encrypted_lua || worker_already_decrypted),
                );
                result
                    .metadata
                    .insert("line_count".to_string(), Value::from(story_doc.line_count));
                if !story_doc.asset_references.is_empty() {
                    if let Ok(refs_val) = serde_json::to_value(&story_doc.asset_references) {
                        result
                            .metadata
                            .insert("asset_references".to_string(), refs_val);
                    }
                }
                if result.text_preview.is_none() || story_doc.encrypted_lua {
                    let truncated: String = story_doc.text.chars().take(16_384).collect();
                    result.text_preview = Some(truncated);
                }
            }
        }

        // Store in L2 derived_cache with LRU eviction (skip writes in RO mode)
        if !cfg.read_only_db {
            if let Some(mut db) = self.cache_db() {
                let sz = result
                    .file_path
                    .as_deref()
                    .and_then(|p| fs::metadata(p).ok())
                    .map(|m| m.len())
                    .unwrap_or(0);
                let meta_json = serde_json::to_value(&result).ok();
                let _ = db.put_derived_cache(
                    &cache_key,
                    &result.kind,
                    Some(&closure.dep_fingerprint),
                    result.file_path.as_deref().map(Path::new),
                    sz,
                    meta_json.as_ref(),
                    cfg.preview_cache_max_bytes,
                );
            }
        }

        Ok(result)
    }

    fn build_media_preview(
        &self,
        req: &PreviewRequest,
        meta: &AssetMetadata,
    ) -> AssetResult<PreviewResult> {
        let lp = meta.local_path.as_deref().ok_or_else(|| {
            AssetError::unavailable(
                "media file is unavailable on disk",
                vec![MissingDependency {
                    bundle_file: req
                        .asset
                        .media_path
                        .clone()
                        .or_else(|| req.asset.key.clone())
                        .unwrap_or_else(|| "<media>".to_string()),
                    bundle_name: None,
                    content_hash: None,
                    availability: Availability::Missing,
                    bundle_size: meta.bundle_size,
                    crc: 0,
                    fetchable_via_cdn: false,
                }],
            )
        })?;
        let src_path = Path::new(lp);
        if !src_path.is_file() {
            return Err(AssetError::unavailable(
                format!("media file missing on disk: {lp}"),
                vec![MissingDependency {
                    bundle_file: req
                        .asset
                        .media_path
                        .clone()
                        .or_else(|| req.asset.key.clone())
                        .unwrap_or_else(|| lp.to_string()),
                    bundle_name: None,
                    content_hash: None,
                    availability: Availability::Missing,
                    bundle_size: meta.bundle_size,
                    crc: 0,
                    fetchable_via_cdn: false,
                }],
            ));
        }

        let mut info = inspect_media_file(src_path, false)?;
        if info.paired_awb.is_none() {
            if let Some(linked) = meta.details.get("linked_awb_path").and_then(Value::as_str) {
                info.paired_awb = Some(linked.to_string());
            }
        }
        let mut m = meta.details.clone();
        m.insert("magic".to_string(), Value::String(info.magic.clone()));
        m.insert("size".to_string(), Value::from(info.size));
        let (width, height) = if let Some(usm) = &info.usm {
            (usm.width, usm.height)
        } else {
            (None, None)
        };

        // Optional on-demand playable audio preview when requested (`format: "wav" | "audio"`)
        let wants_audio = req
            .format
            .as_deref()
            .map(|f| matches!(f.to_ascii_lowercase().as_str(), "wav" | "audio"))
            .unwrap_or(false);
        if wants_audio && (info.magic == "@UTF" || info.magic == "AFS2") {
            let search_roots = self.media_search_roots();
            let vg = find_external_tool("vgmstream-cli", None, &search_roots, Some("vgmstream"))
                .ok_or_else(|| {
                    AssetError::component_missing(
                        "vgmstream-cli",
                        "vgmstream-cli is required to decode CRIWARE audio preview",
                    )
                })?;
            let cfg = self.snapshot_config();
            let out_dir = if cfg.read_only_db {
                &cfg.storage.temp_dir
            } else {
                &cfg.storage.preview_cache_dir
            };
            fs::create_dir_all(out_dir)?;
            let stamp_fp = fs::metadata(src_path)
                .ok()
                .map(|md| {
                    let mt = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    format!("{lp}:{}:{mt}", md.len())
                })
                .unwrap_or_else(|| lp.to_string());
            let cache_key = compute_preview_cache_key(req, &stamp_fp);
            let wav_dst = out_dir.join(format!("{cache_key}.wav"));

            let db_hit = self.cache_db().or_else(|| self.open_db_ro().ok())
                .and_then(|mut db| {
                    db.get_derived_cache(&cache_key, Some(&stamp_fp))
                        .ok()
                        .flatten()
                });
            let mut from_cache = db_hit
                .as_ref()
                .and_then(|(loc, _)| loc.as_deref())
                .map(|p| Path::new(p).is_file())
                .unwrap_or(false)
                || wav_dst.is_file();
            let final_wav = db_hit
                .and_then(|(loc, _)| loc)
                .filter(|p| Path::new(p).is_file())
                .map(PathBuf::from)
                .unwrap_or_else(|| wav_dst.clone());

            if !from_cache {
                let decode_src = if info.magic == "@UTF" {
                    info.paired_awb
                        .as_deref()
                        .map(PathBuf::from)
                        .filter(|p| p.is_file())
                        .unwrap_or_else(|| src_path.to_path_buf())
                } else {
                    src_path.to_path_buf()
                };
                let work_dir = cfg
                    .storage
                    .temp_dir
                    .join(format!("prev-vgm-{}-{}", std::process::id(), next_nonce()));
                let tmp_wav = out_dir.join(format!(
                    "{cache_key}.tmp.{}.{}.wav",
                    std::process::id(),
                    next_nonce()
                ));
                let dec_res = decode_awb_subsong_to_wav(
                    &vg,
                    &decode_src,
                    1,
                    &tmp_wav,
                    Some(DEFAULT_HCA_KEYCODE),
                    &work_dir,
                );
                let _ = fs::remove_dir_all(&work_dir);
                if let Err(e) = dec_res {
                    let _ = fs::remove_file(&tmp_wav);
                    return Err(e);
                }
                if fs::rename(&tmp_wav, &wav_dst).is_err() {
                    let _ = fs::copy(&tmp_wav, &wav_dst)?;
                    let _ = fs::remove_file(&tmp_wav);
                }
                from_cache = false;
                if !cfg.read_only_db {
                    if let Some(mut db) = self.cache_db() {
                        let sz = fs::metadata(&wav_dst).map(|md| md.len()).unwrap_or(0);
                        let _ = db.put_derived_cache(
                            &cache_key,
                            "audio_preview",
                            Some(&stamp_fp),
                            Some(&wav_dst),
                            sz,
                            None,
                            cfg.preview_cache_max_bytes,
                        );
                    }
                }
            }
            return Ok(PreviewResult {
                asset: req.asset.clone(),
                kind: "audio".to_string(),
                mime_type: "audio/wav".to_string(),
                file_path: Some(final_wav.to_string_lossy().into_owned()),
                text_preview: None,
                json_preview: serde_json::to_value(&info).ok(),
                width: None,
                height: None,
                has_alpha: None,
                from_cache,
                metadata: m,
            });
        }

        Ok(PreviewResult {
            asset: req.asset.clone(),
            kind: if info.magic == "CRID" {
                "video".to_string()
            } else {
                "media".to_string()
            },
            mime_type: "application/json".to_string(),
            file_path: Some(lp.to_string()),
            text_preview: None,
            json_preview: serde_json::to_value(&info).ok(),
            width,
            height,
            has_alpha: None,
            from_cache: false,
            metadata: m,
        })
    }

    fn media_search_roots(&self) -> Vec<PathBuf> {
        let cfg = self.snapshot_config();
        let mut search_roots = vec![cfg.storage.components_dir];
        if let Ok(cwd) = std::env::current_dir() {
            search_roots.push(cwd);
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(p) = exe.parent() {
                search_roots.push(p.to_path_buf());
            }
        }
        search_roots
    }

    /// Export one or more assets with strict closure completeness check, staging
    /// directory atomic commit, path traversal defense, and conflict handling (03 §4).
    pub fn export_sync(
        &self,
        req: &ExportRequest,
        task_id: Option<&str>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> AssetResult<ExportResult> {
        self.export_with_progress(req, task_id, cancel, None)
    }

    fn export_with_progress(
        &self,
        req: &ExportRequest,
        task_id: Option<&str>,
        cancel: Option<&Arc<AtomicBool>>,
        on_progress: Option<&dyn Fn(u64, u64)>,
    ) -> AssetResult<ExportResult> {
        if req.assets.is_empty() {
            return Err(AssetError::invalid_argument(
                "export requires at least one AssetRef",
            ));
        }
        let cfg = self.snapshot_config();
        let out_dir = PathBuf::from(&req.output_dir);
        self.reject_game_dir_write(&out_dir)?;

        // Phase 1: Resolve ALL closures & media targets upfront — if ANY item is
        // remote_only/load_failed/missing, abort with `unavailable` + full missing list
        // and DO NOT produce partial output!
        enum ExportPlanItem {
            Bundle(Box<(AssetRef, AssetMetadata, hbr_asset_index::ResolvedClosure)>),
            Media(Box<(AssetRef, AssetMetadata)>),
        }

        let mut plan: Vec<ExportPlanItem> = Vec::new();
        let mut all_missing: Vec<MissingDependency> = Vec::new();
        let mut seen_missing: BTreeSet<String> = BTreeSet::new();

        {
            let db = self.open_db_ro()?;
            for asset in &req.assets {
                let meta = db.resolve_metadata(asset)?;
                if meta.bundle_file.is_none() {
                    let ok = meta.availability.is_locally_readable()
                        && meta
                            .local_path
                            .as_deref()
                            .map(|p| Path::new(p).is_file())
                            .unwrap_or(false);
                    if !ok {
                        let label = asset
                            .media_path
                            .clone()
                            .or_else(|| asset.key.clone())
                            .unwrap_or_else(|| "<media>".to_string());
                        if seen_missing.insert(label.clone()) {
                            all_missing.push(MissingDependency {
                                bundle_file: label,
                                bundle_name: None,
                                content_hash: None,
                                availability: Availability::Missing,
                                bundle_size: meta.bundle_size,
                                crc: 0,
                                fetchable_via_cdn: false,
                            });
                        }
                    }
                    plan.push(ExportPlanItem::Media(Box::new((asset.clone(), meta))));
                } else {
                    let cl = db.resolve_dependency_closure(asset)?;
                    for m in &cl.missing {
                        if seen_missing.insert(m.bundle_file.clone()) {
                            all_missing.push(m.clone());
                        }
                    }
                    plan.push(ExportPlanItem::Bundle(Box::new((asset.clone(), meta, cl))));
                }
            }
        }

        if !all_missing.is_empty() {
            return Err(AssetError::unavailable(
                format!(
                    "export aborted: {} item(s) in dependency closure are unavailable (no partial export performed)",
                    all_missing.len()
                ),
                all_missing,
            ));
        }

        // Phase 2: Stage all exports under managed temp staging directory (with unique nonce)
        let stage_id = format!(
            "export-{}-{}-{}",
            std::process::id(),
            task_id
                .unwrap_or("sync")
                .replace(|c: char| !c.is_ascii_alphanumeric(), "_"),
            next_nonce()
        );
        fs::create_dir_all(&cfg.storage.temp_dir)?;
        let staging_raw = cfg.storage.temp_dir.join(stage_id);
        let _ = fs::remove_dir_all(&staging_raw);
        fs::create_dir_all(&staging_raw)?;
        // Canonicalize staging_dir (stripping Windows `\\?\` prefix) so strip_prefix matches Python Path.resolve()
        let staging_dir = canonicalize_strip_verbatim(&staging_raw);
        self.worker.add_allowed_root(cfg.storage.temp_dir.clone());
        self.worker.add_writable_root(cfg.storage.temp_dir.clone());

        let mut staged_entries: Vec<(PathBuf, String)> = Vec::new();
        let mut bundles_processed = 0usize;
        let total_items = plan.len() as u64;

        let mut skipped = Vec::new();
        let stage_res: AssetResult<()> = (|| {
            for (item_idx, item) in plan.iter().enumerate() {
                if let Some(c) = cancel {
                    if c.load(Ordering::Relaxed) {
                        return Err(AssetError::cancelled("export cancelled"));
                    }
                }
                let item_stage_dir = staging_dir.join(format!("item_{item_idx}"));
                fs::create_dir_all(&item_stage_dir)?;
                let mut push_item_rel = {
                    let mut seen_item_rels: HashSet<String> = HashSet::new();
                    let stage_ref = item_stage_dir.clone();
                    move |entries: &mut Vec<(PathBuf, String)>, rel: String| {
                        if seen_item_rels.insert(rel.clone()) {
                            entries.push((stage_ref.clone(), rel));
                        }
                    }
                };
                match item {
                    ExportPlanItem::Media(boxed) => {
                        let (asset, meta) = boxed.as_ref();
                        let lp = meta
                            .local_path
                            .as_deref()
                            .ok_or_else(|| AssetError::internal("missing media local_path"))?;
                        let src_path = Path::new(lp);
                        let magic = meta.asset_type.as_deref().unwrap_or("UNKNOWN");
                        let default_ext = match magic {
                            "@UTF" => "acb",
                            "AFS2" => "awb",
                            "CRID" => "usm",
                            _ => "bin",
                        };

                        let base_rel = sanitize_relative_export_path(
                            &meta
                                .details
                                .get("catalog_address")
                                .and_then(Value::as_str)
                                .or(asset.key.as_deref())
                                .map(|s| {
                                    let norm = s.replace('\\', "/").trim_start_matches('/').to_string();
                                    if !req.raw_only && norm.ends_with(".bytes") {
                                        norm.trim_end_matches(".bytes").to_string()
                                    } else {
                                        norm
                                    }
                                })
                                .unwrap_or_else(|| {
                                    let stem = meta
                                        .details
                                        .get("bank_name")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .or_else(|| {
                                            src_path.file_name().and_then(|s| s.to_str())
                                        })
                                        .unwrap_or("media");
                                    let low = stem.to_ascii_lowercase();
                                    if low.ends_with(".acb")
                                        || low.ends_with(".awb")
                                        || low.ends_with(".usm")
                                    {
                                        stem.to_string()
                                    } else {
                                        format!("{stem}.{default_ext}")
                                    }
                                }),
                        );

                        if !req.raw_only && magic == "CRID" {
                            // Pure-Rust CRIWARE USM de-masking + IVF demux (+ optional ffmpeg MP4 remux)
                            let stem_rel = base_rel
                                .rsplit_once('.')
                                .map(|(a, _)| a)
                                .unwrap_or(&base_rel);
                            let stem_parent = Path::new(stem_rel)
                                .parent()
                                .map(|p| p.to_string_lossy().replace('\\', "/"))
                                .unwrap_or_default();
                            let base_name = Path::new(stem_rel)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("movie");
                            let target_parent = if stem_parent.is_empty() {
                                item_stage_dir.clone()
                            } else {
                                safe_join_under(&item_stage_dir, &stem_parent)?
                            };
                            fs::create_dir_all(&target_parent)?;
                            let demux = demux_usm_to_ivf_and_audio(
                                src_path,
                                &target_parent,
                                base_name,
                                DEFAULT_HCA_KEYCODE,
                            )?;
                            let search_roots = self.media_search_roots();
                            let ff_opt = find_external_tool("ffmpeg", None, &search_roots, Some("ffmpeg"));
                            if let Some(ff) = ff_opt {
                                let mp4_rel = format!("{stem_rel}.mp4");
                                let mp4_dst = safe_join_under(&item_stage_dir, &mp4_rel)?;
                                if remux_usm_to_mp4(
                                    &ff,
                                    &demux.ivf_path,
                                    demux.audio_path.as_deref(),
                                    &mp4_dst,
                                )
                                .is_ok()
                                {
                                    let _ = fs::remove_file(&demux.ivf_path);
                                    if let Some(ap) = &demux.audio_path {
                                        let _ = fs::remove_file(ap);
                                    }
                                    push_item_rel(&mut staged_entries, mp4_rel);
                                    bundles_processed += 1;
                                    if let Some(cb) = on_progress {
                                        cb(bundles_processed as u64, total_items);
                                    }
                                    continue;
                                }
                            }
                            if let Ok(rel) = canonicalize_strip_verbatim(&demux.ivf_path)
                                .strip_prefix(&item_stage_dir)
                            {
                                push_item_rel(
                                    &mut staged_entries,
                                    rel.to_string_lossy().replace('\\', "/"),
                                );
                            }
                            if let Some(ap) = demux.audio_path {
                                if let Ok(rel) =
                                    canonicalize_strip_verbatim(&ap).strip_prefix(&item_stage_dir)
                                {
                                    push_item_rel(
                                        &mut staged_entries,
                                        rel.to_string_lossy().replace('\\', "/"),
                                    );
                                }
                            }
                            bundles_processed += 1;
                            if let Some(cb) = on_progress {
                                cb(bundles_processed as u64, total_items);
                            }
                            continue;
                        }

                        if !req.raw_only {
                            if let Some(audio_fmt) = req.audio_format.as_deref() {
                                if magic == "@UTF" || magic == "AFS2" {
                                    let search_roots = self.media_search_roots();
                                    let vg = find_external_tool(
                                        "vgmstream-cli",
                                        None,
                                        &search_roots,
                                        Some("vgmstream"),
                                    )
                                    .ok_or_else(|| {
                                        AssetError::component_missing(
                                            "vgmstream-cli",
                                            "vgmstream-cli is required to transcode CRIWARE ACB/AWB audio; install vgmstream-cli or omit --audio-format to export raw CRI streams",
                                        )
                                    })?;

                                    let linked_awb = if magic == "@UTF" {
                                        meta.details
                                            .get("linked_awb_path")
                                            .and_then(Value::as_str)
                                            .map(PathBuf::from)
                                            .filter(|p| p.is_file())
                                    } else {
                                        None
                                    };
                                    let stem_rel = base_rel
                                        .rsplit_once('.')
                                        .map(|(a, _)| a)
                                        .unwrap_or(&base_rel);
                                    let fmt_low = audio_fmt.to_ascii_lowercase();
                                    let wav_dir = safe_join_under(&item_stage_dir, stem_rel)?;
                                    fs::create_dir_all(&wav_dir)?;
                                    let wavs = decode_cri_audio_to_wavs(
                                        &vg,
                                        src_path,
                                        linked_awb.as_deref(),
                                        &wav_dir,
                                        DEFAULT_HCA_KEYCODE,
                                    )?;

                                    let ff = if fmt_low != "wav" {
                                        Some(
                                            find_external_tool(
                                                "ffmpeg",
                                                None,
                                                &search_roots,
                                                Some("ffmpeg"),
                                            )
                                            .ok_or_else(|| {
                                                AssetError::component_missing(
                                                    "ffmpeg",
                                                    format!("ffmpeg is required to encode '{fmt_low}'; install ffmpeg or use --audio-format wav"),
                                                )
                                            })?,
                                        )
                                    } else {
                                        None
                                    };

                                    for wav_path in wavs {
                                        let final_audio = if let Some(ff_bin) = &ff {
                                            let ext = match fmt_low.as_str() {
                                                "vorbis" | "ogg" => "ogg",
                                                "opus" => "opus",
                                                "flac" => "flac",
                                                "mp3" => "mp3",
                                                other => other,
                                            };
                                            let enc_path = wav_path.with_extension(ext);
                                            transcode_wav_with_ffmpeg(
                                                ff_bin, &wav_path, &enc_path, &fmt_low,
                                            )?;
                                            let _ = fs::remove_file(&wav_path);
                                            enc_path
                                        } else {
                                            wav_path
                                        };
                                        if let Ok(rel) = canonicalize_strip_verbatim(&final_audio)
                                            .strip_prefix(&item_stage_dir)
                                        {
                                            push_item_rel(
                                                &mut staged_entries,
                                                rel.to_string_lossy().replace('\\', "/"),
                                            );
                                        }
                                    }
                                    bundles_processed += 1;
                                    if let Some(cb) = on_progress {
                                        cb(bundles_processed as u64, total_items);
                                    }
                                    continue;
                                }
                            }
                        }

                        // Raw CRI stream export (.acb + paired .awb, .awb, or .usm)
                        let dst = safe_join_under(&item_stage_dir, &base_rel)?;
                        if let Some(par) = dst.parent() {
                            fs::create_dir_all(par)?;
                        }
                        fs::copy(src_path, &dst)?;
                        push_item_rel(&mut staged_entries, base_rel.clone());

                        if magic == "@UTF" {
                            if let Some(linked_awb) = meta
                                .details
                                .get("linked_awb_path")
                                .and_then(Value::as_str)
                            {
                                let awb_p = Path::new(linked_awb);
                                if awb_p.is_file() {
                                    let awb_rel = if let Some(stripped) = base_rel.strip_suffix(".acb") {
                                        format!("{stripped}.awb")
                                    } else {
                                        format!("{base_rel}.awb")
                                    };
                                    let awb_dst = safe_join_under(&item_stage_dir, &awb_rel)?;
                                    if let Some(par) = awb_dst.parent() {
                                        fs::create_dir_all(par)?;
                                    }
                                    fs::copy(awb_p, &awb_dst)?;
                                    push_item_rel(&mut staged_entries, awb_rel);
                                }
                            }
                        }
                        bundles_processed += 1;
                        if let Some(cb) = on_progress {
                            cb(bundles_processed as u64, total_items);
                        }
                    }
                    ExportPlanItem::Bundle(boxed) => {
                        let (asset, meta, cl) = boxed.as_ref();
                        let target_path = cl
                            .target_local_path
                            .as_ref()
                            .ok_or_else(|| AssetError::internal("missing target_local_path after closure check"))?;

                        if req.raw_only && asset.object.is_none() {
                            let fname = Path::new(&cl.target_bundle_file)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("bundle.bin");
                            let dst = safe_join_under(&item_stage_dir, fname)?;
                            fs::copy(target_path, &dst)?;
                            push_item_rel(&mut staged_entries, fname.to_string());
                            bundles_processed += 1;
                            if let Some(cb) = on_progress {
                                cb(bundles_processed as u64, total_items);
                            }
                            continue;
                        }

                        for p in &cl.all_local_paths {
                            if let Some(root) = coarse_bundle_root(p) {
                                self.worker.add_allowed_root(root);
                            }
                        }
                        let dep_paths: Vec<String> = cl
                            .all_local_paths
                            .iter()
                            .filter(|p| *p != target_path)
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect();

                        // Only forward internal_id/path_glob for address-keyed exports; for
                        // whole-bundle (`AssetRef::by_bundle`) exports, `meta.internal_id` is the
                        // Addressables bundle URL/RuntimePath and MUST NOT filter in-bundle objects!
                        // When internal_id is absent, only pass asset.key as path_glob if it looks
                        // like a container path or wildcard (bare Addressables labels are not paths).
                        let (effective_glob, effective_iid) = if asset.key.is_some() {
                            let iid = meta.internal_id.as_deref();
                            let key_glob = asset.key.as_deref().filter(|k| {
                                k.contains('/')
                                    || k.contains('\\')
                                    || k.contains('*')
                                    || k.contains('?')
                                    || k.contains('[')
                            });
                            (iid.or(key_glob), iid)
                        } else {
                            (None, None)
                        };

                        let resp = self.worker.call(
                            "export",
                            serde_json::json!({
                                "target_bundle": target_path.to_string_lossy(),
                                "dep_bundles": dep_paths,
                                "staging_dir": item_stage_dir.to_string_lossy(),
                                "types": req.types,
                                "path_glob": effective_glob,
                                "internal_id": effective_iid,
                                "object": asset.object,
                                "mesh_format": req.mesh_format.as_deref().unwrap_or("glb"),
                                "raw_only": req.raw_only,
                                "allow_raw_fallback": req.raw_only,
                                "dep_fingerprint": cl.dep_fingerprint,
                            }),
                            task_id,
                            cancel,
                        )?;

                        let mut batch_rels: Vec<String> = Vec::new();
                        if let Some(arr) = resp.get("exported_rel_files").and_then(Value::as_array) {
                            for f in arr {
                                if let Some(s) = f.as_str() {
                                    let rel = s.replace('\\', "/");
                                    if safe_join_under(&item_stage_dir, &rel).is_ok() {
                                        batch_rels.push(rel);
                                    }
                                }
                            }
                        } else if let Some(arr) = resp.get("exported_files").and_then(Value::as_array) {
                            for f in arr {
                                if let Some(s) = f.as_str() {
                                    let norm_p = canonicalize_strip_verbatim(Path::new(s));
                                    if let Ok(rel) = norm_p.strip_prefix(&item_stage_dir) {
                                        batch_rels.push(rel.to_string_lossy().replace('\\', "/"));
                                    }
                                }
                            }
                        }

                        let issues = export_issues(&resp);
                        if batch_rels.is_empty() && (asset.key.is_some() || asset.object.is_some()) {
                            return Err(if issues.is_empty() {
                                AssetError::not_found("no matching exportable object in target bundle")
                            } else {
                                AssetError::unsupported(issues.join("; "))
                            });
                        }
                        skipped.extend(issues);

                        // Bundle-internal CRIWARE audio (`Assets/Contents/Sound/**.acb`/`.awb`):
                        // when `--audio-format` is requested, transcode extracted `.acb`/`.awb` files!
                        if !req.raw_only {
                            if let Some(audio_fmt) = req.audio_format.as_deref() {
                                let cri_rels: Vec<String> = batch_rels
                                    .iter()
                                    .filter(|r| {
                                        let low = r.to_ascii_lowercase();
                                        low.ends_with(".acb") || low.ends_with(".awb")
                                    })
                                    .cloned()
                                    .collect();
                                if !cri_rels.is_empty() {
                                    let search_roots = self.media_search_roots();
                                    let vg = find_external_tool(
                                        "vgmstream-cli",
                                        None,
                                        &search_roots,
                                        Some("vgmstream"),
                                    )
                                    .ok_or_else(|| {
                                        AssetError::component_missing(
                                            "vgmstream-cli",
                                            "vgmstream-cli is required to transcode bundle-internal CRIWARE .acb/.awb audio",
                                        )
                                    })?;
                                    let fmt_low = audio_fmt.to_ascii_lowercase();
                                    let ff = if fmt_low != "wav" {
                                        Some(
                                            find_external_tool(
                                                "ffmpeg",
                                                None,
                                                &search_roots,
                                                Some("ffmpeg"),
                                            )
                                            .ok_or_else(|| {
                                                AssetError::component_missing(
                                                    "ffmpeg",
                                                    format!("ffmpeg is required to encode '{fmt_low}'"),
                                                )
                                            })?,
                                        )
                                    } else {
                                        None
                                    };
                                    let mut transcoded_rels: Vec<String> = Vec::new();
                                    for rel in &cri_rels {
                                        let low = rel.to_ascii_lowercase();
                                        // Prefer decoding from `.acb` (pairing sibling `.awb` if present); decode standalone `.awb` only if no sibling `.acb`
                                        let full = safe_join_under(&item_stage_dir, rel)?;
                                        if low.ends_with(".awb") && full.with_extension("acb").is_file() {
                                            continue;
                                        }
                                        let linked_awb = if low.ends_with(".acb") {
                                            let sib = full.with_extension("awb");
                                            sib.is_file().then_some(sib)
                                        } else {
                                            None
                                        };
                                        let stem_rel = rel
                                            .rsplit_once('.')
                                            .map(|(a, _)| a)
                                            .unwrap_or(rel);
                                        let out_wav_dir = safe_join_under(&item_stage_dir, stem_rel)?;
                                        fs::create_dir_all(&out_wav_dir)?;
                                        let wavs = decode_cri_audio_to_wavs(
                                            &vg,
                                            &full,
                                            linked_awb.as_deref(),
                                            &out_wav_dir,
                                            DEFAULT_HCA_KEYCODE,
                                        )?;
                                        for wav_p in wavs {
                                            let fin = if let Some(ff_bin) = &ff {
                                                let ext = match fmt_low.as_str() {
                                                    "vorbis" | "ogg" => "ogg",
                                                    "opus" => "opus",
                                                    "flac" => "flac",
                                                    "mp3" => "mp3",
                                                    other => other,
                                                };
                                                let enc = wav_p.with_extension(ext);
                                                transcode_wav_with_ffmpeg(ff_bin, &wav_p, &enc, &fmt_low)?;
                                                let _ = fs::remove_file(&wav_p);
                                                enc
                                            } else {
                                                wav_p
                                            };
                                            if let Ok(trel) = canonicalize_strip_verbatim(&fin)
                                                .strip_prefix(&item_stage_dir)
                                            {
                                                transcoded_rels
                                                    .push(trel.to_string_lossy().replace('\\', "/"));
                                            }
                                        }
                                    }
                                    batch_rels.extend(transcoded_rels);
                                }
                            }
                        }

                        for rel in batch_rels {
                            push_item_rel(&mut staged_entries, rel);
                        }
                        bundles_processed += 1;
                        if let Some(cb) = on_progress {
                            cb(bundles_processed as u64, total_items);
                        }
                    }
                }
            }
            Ok(())
        })();

        if let Err(e) = stage_res {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(e);
        }

        // Phase 3: Commit from per-item staging -> output_dir with traversal guard & conflict policy
        fs::create_dir_all(&out_dir)?;
        let mut final_exported = Vec::new();

        let commit_res: AssetResult<()> = (|| {
            if req.conflict == ConflictPolicy::Error {
                let mut seen_dsts: HashSet<String> = HashSet::new();
                for (_item_stage_dir, rel) in &staged_entries {
                    let dst = safe_join_under(&out_dir, rel)?;
                    let dst_key = {
                        let s = dst.to_string_lossy().replace('\\', "/");
                        #[cfg(windows)]
                        {
                            s.to_ascii_lowercase()
                        }
                        #[cfg(not(windows))]
                        {
                            s
                        }
                    };
                    if !seen_dsts.insert(dst_key) {
                        return Err(AssetError::conflict(format!(
                            "conflicting export destination within batch: {} (set conflict policy overwrite/skip/rename)",
                            dst.display()
                        )));
                    }
                    if dst.exists() {
                        return Err(AssetError::conflict(format!(
                            "destination file already exists: {} (set conflict policy overwrite/skip/rename)",
                            dst.display()
                        )));
                    }
                }
            }

            for (item_stage_dir, rel) in &staged_entries {
                let src = safe_join_under(item_stage_dir, rel)?;
                if !src.is_file() {
                    return Err(AssetError::io(format!("missing staged file: {}", src.display())));
                }
                let mut dst = safe_join_under(&out_dir, rel)?;
                if dst.exists() {
                    match req.conflict {
                        ConflictPolicy::Error => {
                            return Err(AssetError::conflict(format!(
                                "destination exists: {}",
                                dst.display()
                            )));
                        }
                        ConflictPolicy::Skip => {
                            skipped.push(dst.to_string_lossy().into_owned());
                            continue;
                        }
                        ConflictPolicy::Overwrite => {}
                        ConflictPolicy::Rename => {
                            dst = find_non_conflicting_path(&dst);
                        }
                    }
                }
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                publish_file(&src, &dst)?;
                final_exported.push(dst.to_string_lossy().into_owned());
            }
            Ok(())
        })();

        let _ = fs::remove_dir_all(&staging_dir);
        commit_res?;

        Ok(ExportResult {
            output_dir: out_dir.to_string_lossy().into_owned(),
            exported_files: final_exported,
            skipped_files: skipped,
            bundles_processed,
        })
    }

    /// Query a MasterData table (either from a direct MasterBin `.bytes` file
    /// or extracted from the indexed catalog bundle via Worker and decoded in pure Rust).
    pub fn masterdata_query(&self, req: &MasterdataQueryRequest) -> AssetResult<Value> {
        let schema_path = self.resolve_master_schema_path(req.schema_path.as_deref())?;
        let schema = MasterSchema::from_file(&schema_path)?;

        // Validate table name against schema BEFORE touching temp files or worker
        if !schema.has_table(&req.table) {
            return Err(AssetError::not_found(format!(
                "masterdata table '{}' is not defined in schema",
                req.table
            )));
        }

        let raw_bytes = if let Some(rf) = &req.raw_file {
            fs::read(rf)?
        } else {
            let db = self.open_db_ro()?;
            let q = AssetQuery {
                kind: hbr_asset_types::QueryKind::Addresses,
                source: req.source.clone(),
                version_id: req.version_id,
                text: Some(req.table.clone()),
                language: req.language.clone(),
                limit: 500,
                ..Default::default()
            };
            let page = db.query(&q)?;
            let want_low = req.table.to_ascii_lowercase();
            let lang_low = req.language.as_deref().map(str::to_ascii_lowercase);
            let matches_lang = |iid_low: &str| match &lang_low {
                Some(l) => iid_low.contains(&format!("/{l}/")) || iid_low.contains(&format!("_{l}.")),
                None => !iid_low.contains("/localize/"),
            };
            let target_item = page
                .items
                .iter()
                .find(|it| {
                    let iid_low = it
                        .internal_id
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    it.key.eq_ignore_ascii_case(&req.table)
                        && iid_low.contains("excel")
                        && matches_lang(&iid_low)
                })
                .or_else(|| {
                    page.items.iter().find(|it| {
                        let iid_low = it
                            .internal_id
                            .as_deref()
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        iid_low.contains("excel")
                            && iid_low.contains(&want_low)
                            && matches_lang(&iid_low)
                    })
                })
                .or_else(|| {
                    // Exact key match (non-Excel fixture/synthetic catalogs) only when language matches
                    page.items.iter().find(|it| {
                        let iid_low = it
                            .internal_id
                            .as_deref()
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        it.key.eq_ignore_ascii_case(&req.table) && matches_lang(&iid_low)
                    })
                })
                .ok_or_else(|| {
                    AssetError::not_found(format!(
                        "master table '{}' (lang={:?}) not found in catalog",
                        req.table, req.language
                    ))
                })?;

            let eff_source = req
                .source
                .clone()
                .or_else(|| {
                    page.coverage
                        .version_id
                        .and_then(|vid| db.get_version(vid).ok().flatten())
                        .map(|v| v.source)
                })
                .unwrap_or_else(|| "global".to_string());

            let aref = AssetRef {
                source: eff_source,
                version_id: req.version_id.or(page.coverage.version_id),
                key: None,
                bundle_file: target_item.bundle_file.clone(),
                object: None,
                media_path: None,
                internal_id: None,
                location_ordinal: None,
            };
            let closure = db.resolve_dependency_closure(&aref)?;
            if !closure.missing.is_empty() {
                return Err(AssetError::unavailable(
                    format!("master table '{}' bundle is unavailable", req.table),
                    closure.missing,
                ));
            }

            let cfg = self.snapshot_config();
            fs::create_dir_all(&cfg.storage.temp_dir)?;
            let safe_tbl = sanitize_media_filename(&req.table);
            let tmp_raw = cfg.storage.temp_dir.join(format!(
                "master-{safe_tbl}-{}-{}.bytes",
                std::process::id(),
                next_nonce()
            ));
            for p in &closure.all_local_paths {
                if let Some(root) = coarse_bundle_root(p) {
                    self.worker.add_allowed_root(root);
                }
            }
            self.worker.add_allowed_root(cfg.storage.temp_dir.clone());
            self.worker.add_writable_root(cfg.storage.temp_dir.clone());
            let bpaths: Vec<String> = closure
                .all_local_paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let call_res = self.worker.call(
                "extract_text_bytes",
                serde_json::json!({
                    "bundle_paths": bpaths,
                    "output_path": tmp_raw.to_string_lossy(),
                    "asset_key": target_item.internal_id.as_deref().unwrap_or(&target_item.key),
                    "name": req.table,
                    "dep_fingerprint": closure.dep_fingerprint,
                }),
                None,
                None,
            );
            if let Err(e) = call_res {
                let _ = fs::remove_file(&tmp_raw);
                return Err(e);
            }
            let bytes = fs::read(&tmp_raw)?;
            let _ = fs::remove_file(&tmp_raw);
            bytes
        };

        let decoded = unpack_to_value(&raw_bytes, &req.table, &schema)?;
        let mq = MasterQuery {
            table: req.table.clone(),
            field: req.field.clone(),
            contains: req.contains.clone(),
            equals: req.equals.clone(),
            offset: req.offset,
            limit: req.limit,
        };
        let page: MasterQueryPage = query_table_doc(&decoded, &mq);

        if req.format.as_deref() == Some("csv") {
            let csv = rows_to_csv(&page.rows);
            return Ok(serde_json::json!({
                "table": page.table,
                "format": "csv",
                "total_rows": page.total_rows,
                "matched_rows": page.matched_rows,
                "csv": csv,
            }));
        }
        serde_json::to_value(page)
            .map_err(|e| AssetError::internal(format!("serialize masterdata page: {e}")))
    }

    pub fn masterdata_diff_files(
        &self,
        table: &str,
        old_file: &Path,
        new_file: &Path,
        id_field: &str,
        schema_path: Option<&str>,
    ) -> AssetResult<MasterTableDiff> {
        let sp = self.resolve_master_schema_path(schema_path)?;
        let schema = MasterSchema::from_file(&sp)?;
        let old_doc = unpack_to_value(&fs::read(old_file)?, table, &schema)?;
        let new_doc = unpack_to_value(&fs::read(new_file)?, table, &schema)?;
        Ok(diff_table_docs(table, &old_doc, &new_doc, id_field))
    }

    /// Invoke the persistent UnityPy Worker's `scan_bundle` fallback for a bundle whose
    /// header cannot be decoded by the pure-Rust scanner.
    pub fn scan_bundle_via_worker(
        &self,
        bundle_path: &Path,
    ) -> AssetResult<hbr_unity_meta::BundleScanOutput> {
        if let Some(root) = coarse_bundle_root(bundle_path) {
            self.worker.add_allowed_root(root);
        }
        let val = self.worker.call(
            "scan_bundle",
            serde_json::json!({ "path": bundle_path.to_string_lossy() }),
            None,
            None,
        )?;
        let scan_val = val
            .get("scan")
            .cloned()
            .ok_or_else(|| AssetError::protocol_mismatch("worker scan_bundle missing 'scan'"))?;
        serde_json::from_value(scan_val).map_err(|e| {
            AssetError::protocol_mismatch(format!("invalid worker scan_bundle payload: {e}"))
        })
    }

    pub fn resolve_master_schema_path(&self, explicit: Option<&str>) -> AssetResult<PathBuf> {
        if let Some(p) = explicit {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Ok(pb);
            }
            return Err(AssetError::not_found(format!(
                "masterbin schema not found: {p}"
            )));
        }
        let cfg = self.snapshot_config();
        let mut cands = vec![cfg.storage.components_dir.join("masterbin_schema.json")];
        if let Ok(cwd) = std::env::current_dir() {
            cands.push(cwd.join("schemas").join("masterbin_schema.json"));
            cands.push(cwd.join("masterbin_schema.json"));
            if let Some(p) = cwd.parent() {
                cands.push(p.join("schemas").join("masterbin_schema.json"));
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            let mut cur = exe.parent().map(Path::to_path_buf);
            for _ in 0..6 {
                if let Some(d) = cur {
                    cands.push(d.join("schemas").join("masterbin_schema.json"));
                    cands.push(d.join("masterbin_schema.json"));
                    cur = d.parent().map(Path::to_path_buf);
                }
            }
        }
        for c in cands {
            if c.is_file() {
                return Ok(c);
            }
        }
        Err(AssetError::component_missing(
            "masterbin-schema",
            "masterbin_schema.json not found; pass --schema <path>",
        ))
    }

    /// Explicit opt-in CDN fetch for `remote_only` bundles (03 §4.1).
    pub fn cdn_fetch_sync(
        &self,
        req: &CdnFetchBundlesRequest,
        cancel: Option<&AtomicBool>,
    ) -> AssetResult<CdnFetchSummary> {
        let cfg = self.snapshot_config();
        let mut cdn_cfg = cfg.cdn.clone();
        if req.enable_cdn {
            cdn_cfg.enabled = true;
        }
        if let Some(ov) = &req.override_base_url {
            cdn_cfg.override_base_url = Some(ov.clone());
        }
        if let Some(mb) = req.max_total_bytes {
            cdn_cfg.max_total_bytes = mb;
        }
        if let Some(rate) = req.max_bytes_per_sec {
            cdn_cfg.max_bytes_per_sec = rate;
        }
        if let Some(conc) = req.max_concurrency {
            cdn_cfg.max_concurrency = conc.clamp(1, 16);
        }
        if !cdn_cfg.enabled {
            return Err(AssetError::invalid_argument(
                "CDN fetch is disabled by default (03 §4.1); pass enable_cdn=true / --allow-cdn to opt in",
            ));
        }

        let (vid, channel, asset_version, targets) = {
            let db = self.open_db_ro()?;
            let vid = match req.version_id {
                Some(v) => v,
                None => db
                    .latest_version_id()?
                    .ok_or_else(|| AssetError::index_incomplete("no catalog version indexed"))?,
            };
            let ver = db
                .get_version(vid)?
                .ok_or_else(|| AssetError::not_found(format!("version {vid} not found")))?;
            let asset_ver = ver.asset_version.ok_or_else(|| {
                AssetError::invalid_argument(format!(
                    "version {vid} lacks asset_version required for CDN URL construction"
                ))
            })?;

            let mut target_map: BTreeMap<String, CdnFetchTarget> = BTreeMap::new();
            for key in &req.asset_keys {
                let cl = db.resolve_dependency_closure(&AssetRef {
                    source: ver.source.clone(),
                    version_id: Some(vid),
                    key: Some(key.clone()),
                    bundle_file: None,
                    object: None,
                    media_path: None,
                    internal_id: None,
                    location_ordinal: None,
                })?;
                for m in cl.missing {
                    if m.availability == Availability::RemoteOnly {
                        target_map
                            .entry(m.bundle_file.clone())
                            .or_insert_with(|| CdnFetchTarget::from(&m));
                    }
                }
            }
            for bf in &req.bundle_files {
                let Some((_bid, _lname, chash, sz, crc, av)) =
                    db.find_bundle_in_version(vid, bf)?
                else {
                    return Err(AssetError::not_found(format!(
                        "bundle '{bf}' not found in version {vid}"
                    )));
                };
                if av == Availability::RemoteOnly || av == Availability::Missing {
                    target_map.entry(bf.clone()).or_insert(CdnFetchTarget {
                        bundle_file: bf.clone(),
                        content_hash: chash,
                        bundle_size: sz,
                        crc,
                    });
                }
            }
            (
                vid,
                ver.source,
                asset_ver,
                target_map.into_values().collect::<Vec<_>>(),
            )
        };

        let fetch_req = CdnFetchRequest {
            channel,
            asset_version,
            targets,
            confirm_batch: req.confirm_batch,
            verify_unity_crc: true,
        };
        let summary = fetch_bundles(&cdn_cfg, &cfg.storage.fetched_cache_dir, &fetch_req, cancel)?;

        // Update index DB so fetched bundles immediately become Availability::Fetched
        if !cfg.read_only_db && !summary.fetched.is_empty() {
            let mut db = self.open_db_rw()?;
            let inst_id = stable_installation_id(&cfg.storage.fetched_cache_dir);
            for item in &summary.fetched {
                db.record_fetched_bundle(
                    vid,
                    &inst_id,
                    &item.bundle_file,
                    Path::new(&item.saved_path),
                    item.bytes,
                )?;
            }
        }

        Ok(summary)
    }

    pub fn fetch_historical_catalog_sync(
        &self,
        channel: &str,
        asset_version: &str,
        asset_hash: &str,
        enable_cdn: bool,
        override_base_url: Option<&str>,
    ) -> AssetResult<PathBuf> {
        let cfg = self.snapshot_config();
        let mut cdn_cfg = cfg.cdn.clone();
        if enable_cdn {
            cdn_cfg.enabled = true;
        }
        if let Some(ov) = override_base_url {
            cdn_cfg.override_base_url = Some(ov.to_string());
        }
        fetch_historical_catalog_cancellable(
            &cdn_cfg,
            &cfg.storage.fetched_cache_dir,
            channel,
            asset_version,
            asset_hash,
            None,
        )
    }

    pub fn steam_history_provider(&self) -> Arc<dyn SteamHistoryProvider> {
        self.steam_history
            .lock()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|_| Arc::new(UnconfiguredSteamHistoryProvider))
    }

    pub fn install_component(&self, archive_path: &Path) -> AssetResult<ComponentInstallReport> {
        let cfg = self.snapshot_config();
        install_component_archive(archive_path, &cfg.storage.components_dir)
    }

    pub fn job_get(&self, id: &JobId) -> AssetResult<JobRecord> {
        self.jobs.get(id)
    }

    pub fn job_cancel(&self, id: &JobId) -> AssetResult<JobRecord> {
        let rec = self.jobs.cancel(id)?;
        // Wake any queued jobs waiting on the concurrency gate so they observe cancellation immediately
        let (_, cvar) = &*self.job_gate;
        cvar.notify_all();
        Ok(rec)
    }

    pub fn job_list(&self) -> Vec<JobRecord> {
        self.jobs.list()
    }

    /// Spawn a bounded async background job on `Arc<AssetCore>` and return its `JobId`.
    pub fn enqueue_arc(self: &Arc<Self>, request: AssetJob) -> AssetResult<JobId> {
        let kind = match &request {
            AssetJob::Preview(_) => "preview",
            AssetJob::Export(_) => "export",
            AssetJob::IndexBuild(_) => "index_build",
            AssetJob::CdnFetch(_) => "cdn_fetch",
        };
        let (job_id, cancel) = self.jobs.create(kind);
        let core = Arc::clone(self);
        let jid = job_id.clone();

        std::thread::spawn(move || {
            // Bounded concurrency semaphore (at most MAX_CONCURRENT_ASYNC_JOBS running at once)
            {
                let (lock, cvar) = &*core.job_gate;
                let mut active = lock.lock().unwrap();
                while *active >= MAX_CONCURRENT_ASYNC_JOBS {
                    if cancel.load(Ordering::Relaxed) {
                        core.jobs.complete(&jid, Err(AssetError::cancelled("job cancelled while queued")));
                        return;
                    }
                    active = cvar.wait(active).unwrap();
                }
                if cancel.load(Ordering::Relaxed) {
                    core.jobs.complete(&jid, Err(AssetError::cancelled("job cancelled before start")));
                    return;
                }
                *active += 1;
            }
            struct GateGuard(Arc<(Mutex<usize>, Condvar)>);
            impl Drop for GateGuard {
                fn drop(&mut self) {
                    let (lock, cvar) = &*self.0;
                    if let Ok(mut active) = lock.lock() {
                        *active = active.saturating_sub(1);
                        cvar.notify_one();
                    }
                }
            }
            let _gate_guard = GateGuard(Arc::clone(&core.job_gate));

            core.jobs.update_progress(
                &jid,
                JobProgress {
                    stage: "running".to_string(),
                    completed: 0,
                    total: None,
                    bytes_processed: 0,
                    message: None,
                },
            );
            let res: AssetResult<Value> = match request {
                AssetJob::Preview(req) => core
                    .preview_sync(&req, Some(&jid.0), Some(&cancel))
                    .and_then(|v| {
                        serde_json::to_value(v)
                            .map_err(|e| AssetError::internal(e.to_string()))
                    }),
                AssetJob::Export(req) => {
                    let jobs_ref = Arc::clone(&core.jobs);
                    let jid_cb = jid.clone();
                    let cb = |done: u64, total: u64| {
                        jobs_ref.update_progress(
                            &jid_cb,
                            JobProgress {
                                stage: "exporting".to_string(),
                                completed: done,
                                total: Some(total),
                                bytes_processed: 0,
                                message: None,
                            },
                        );
                    };
                    core.export_with_progress(&req, Some(&jid.0), Some(&cancel), Some(&cb))
                        .and_then(|v| {
                            serde_json::to_value(v)
                                .map_err(|e| AssetError::internal(e.to_string()))
                        })
                }
                AssetJob::IndexBuild(req) => {
                    let jobs_ref = Arc::clone(&core.jobs);
                    let jid_cb = jid.clone();
                    let cb = |p: &L1ScanProgress| {
                        jobs_ref.update_progress(
                            &jid_cb,
                            JobProgress {
                                stage: "scanning_l1".to_string(),
                                completed: p.scanned,
                                total: p.total,
                                bytes_processed: p.bytes_read,
                                message: None,
                            },
                        );
                    };
                    core.build_index_with_progress(&req, Some(&jid.0), Some(&cancel), Some(&cb))
                        .and_then(|v| {
                            serde_json::to_value(v)
                                .map_err(|e| AssetError::internal(e.to_string()))
                        })
                }
                AssetJob::CdnFetch(req) => core
                    .cdn_fetch_sync(&req, Some(&cancel))
                    .and_then(|v| {
                        serde_json::to_value(v)
                            .map_err(|e| AssetError::internal(e.to_string()))
                    }),
            };
            core.jobs.complete(&jid, res);
        });

        Ok(job_id)
    }
}

impl AssetRepository for Arc<AssetCore> {
    fn query(&self, query: AssetQuery) -> AssetResult<AssetPage> {
        let db = self.open_db_ro()?;
        db.query(&query)
    }

    fn metadata(&self, asset: AssetRef) -> AssetResult<AssetMetadata> {
        let db = self.open_db_ro()?;
        db.resolve_metadata(&asset)
    }

    fn enqueue(&self, request: AssetJob) -> AssetResult<JobId> {
        self.enqueue_arc(request)
    }
}

// A rename across volumes fails. Copy to a private sibling first so
// an interrupted transfer never truncates the previous destination.
fn publish_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let mut input = fs::File::open(src)?;
    let tmp = dst.with_file_name(format!(".hbrip-{}-{}.part", std::process::id(), next_nonce()));
    let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = (|| {
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        drop(output);
        fs::rename(&tmp, dst)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn export_issues(resp: &Value) -> Vec<String> {
    let mut issues = Vec::new();
    for row in resp["skipped_records"].as_array().into_iter().flatten() {
        let detail = row.as_array().into_iter().flatten()
            .filter_map(Value::as_str).collect::<Vec<_>>().join(": ");
        if !detail.is_empty() {
            issues.push(detail);
        }
    }
    // Older workers may only send a flat list. Current workers also
    // include the same failures in the more informative record list.
    if issues.is_empty() {
        issues.extend(resp["skipped_files"].as_array().into_iter().flatten()
            .filter_map(Value::as_str).map(str::to_owned));
    }
    if let Some(types) = resp["skipped_types"].as_object() {
        for (kind, count) in types {
            issues.push(format!("{kind}: {count} skipped"));
        }
    }
    issues
}

fn compute_preview_cache_key(req: &PreviewRequest, dep_fp: &str) -> String {
    let asset = &req.asset;
    let mut h = Sha256::new();
    h.update(b"hbrip:preview:v3\0");
    h.update(L2_PARSER_REVISION.to_string().as_bytes());
    h.update(b"\0");
    h.update(asset.source.as_bytes());
    h.update(b"\0");
    if let Some(k) = &asset.key {
        h.update(k.as_bytes());
    }
    h.update(b"\0");
    if let Some(iid) = &asset.internal_id {
        h.update(iid.as_bytes());
    }
    h.update(b"\0");
    if let Some(ord) = asset.location_ordinal {
        h.update(ord.to_string().as_bytes());
    }
    h.update(b"\0");
    if let Some(bf) = &asset.bundle_file {
        h.update(bf.as_bytes());
    }
    h.update(b"\0");
    if let Some(o) = &asset.object {
        h.update(o.serialized_file.as_bytes());
        h.update(b"#");
        h.update(o.path_id.to_string().as_bytes());
    }
    h.update(b"\0");
    h.update(req.max_dimension.to_string().as_bytes());
    h.update(b"\0");
    if let Some(fmt) = &req.format {
        h.update(fmt.to_ascii_lowercase().as_bytes());
    }
    h.update(b"\0");
    h.update(if req.allow_raw_fallback { b"1" } else { b"0" });
    h.update(b"\0");
    h.update(dep_fp.as_bytes());
    let hex = format!("{:x}", h.finalize());
    hex[..32].to_string()
}

fn canonicalize_strip_verbatim(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        resolved
    }
}

/// Normalize a path (including non-existent descendant subdirs and `..` segments) by
/// lexically collapsing `.` / `..`, canonicalizing the deepest existing ancestor, appending
/// remaining components, and stripping `\\?\`.
fn normalize_path_for_guard(path: &Path) -> String {
    let raw_abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    // Lexically collapse `.` and `..` FIRST so `/safe/nonexistent/../../protected` cannot bypass
    // the deepest-existing-ancestor walk (`Path::file_name()` returns None on `..`).
    let mut abs = PathBuf::new();
    for comp in raw_abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                abs.pop();
            }
            other => abs.push(other.as_os_str()),
        }
    }
    let mut existing = abs.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        }
        match existing.parent() {
            Some(p) if p != existing => existing = p,
            _ => break,
        }
    }
    let mut base = if existing.exists() {
        fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf())
    } else {
        existing.to_path_buf()
    };
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    normalize_installation_path(&base)
}

fn path_is_within(child_norm: &str, parent_norm: &str) -> bool {
    if parent_norm.is_empty() {
        return false;
    }
    if child_norm == parent_norm {
        return true;
    }
    let p = parent_norm.trim_end_matches('/');
    child_norm.starts_with(p)
        && child_norm
            .as_bytes()
            .get(p.len())
            .map(|&b| b == b'/')
            .unwrap_or(false)
}

/// Choose a coarse directory root for worker allowlisting (avoid adding one root per `<BundleName>/<Hash>` cache leaf!).
fn coarse_bundle_root(bundle_path: &Path) -> Option<PathBuf> {
    let resolved = if bundle_path.is_absolute() {
        bundle_path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(bundle_path)
    } else {
        bundle_path.to_path_buf()
    };
    let is_unity_cache_data = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s == "__data")
        .unwrap_or(false);
    if is_unity_cache_data {
        // `<cache_root>/<BundleName>/<Hash>/__data` -> `<cache_root>`
        if let Some(root) = resolved
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
        {
            if !root.as_os_str().is_empty() {
                return Some(root.to_path_buf());
            }
        }
    }
    resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

fn infer_game_root_from_sound_dir(sound_dir: &Path) -> Option<PathBuf> {
    let is_sound = sound_dir
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("Sound"))
        .unwrap_or(false);
    let is_sa = sound_dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("StreamingAssets"))
        .unwrap_or(false);
    if is_sound && is_sa {
        let cand = sound_dir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)?;
        if cand.join("HeavenBurnsRed_Data").is_dir() {
            return Some(cand.to_path_buf());
        }
    }
    None
}

fn sanitize_relative_export_path(rel: &str) -> String {
    let norm = rel.replace('\\', "/");
    let parts: Vec<String> = norm
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .map(sanitize_media_filename)
        .collect();
    if parts.is_empty() {
        "media.bin".to_string()
    } else {
        parts.join("/")
    }
}

fn find_non_conflicting_path(dst: &Path) -> PathBuf {
    let stem = dst
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = dst.extension().and_then(|s| s.to_str());
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    for idx in 1..10_000 {
        let name = match ext {
            Some(e) => format!("{stem}_{idx}.{e}"),
            None => format!("{stem}_{idx}"),
        };
        let cand = parent.join(name);
        if !cand.exists() {
            return cand;
        }
    }
    dst.to_path_buf()
}

/// Plan bounded RAM/RSS-aware L1 worker concurrency for Background / Balanced / Performance modes (02 §7).
pub fn plan_l1_workers(mode: &str, explicit_override: Option<usize>) -> usize {
    if let Some(w) = explicit_override {
        return w.clamp(1, 16);
    }
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let (cpu_frac, ram_frac, max_cap) = if mode.eq_ignore_ascii_case("background") {
        (0.25_f64, 0.25_f64, 2usize)
    } else if mode.eq_ignore_ascii_case("performance") {
        (1.0_f64, 0.80_f64, 12usize)
    } else {
        (0.50_f64, 0.50_f64, 4usize)
    };
    let cpu_target = ((cpus as f64 * cpu_frac).floor() as usize).clamp(1, max_cap);

    // Combine with actual available system memory & process RSS (~64 MiB per Rust metadata worker)
    if let Some(avail_bytes) = available_system_memory_bytes() {
        let rss = current_process_rss_bytes().unwrap_or(0);
        let budget = ((avail_bytes as f64) * ram_frac) as u64;
        let effective = budget.saturating_sub(rss.saturating_sub(128 * 1024 * 1024));
        const PER_WORKER_BYTES: u64 = 64 * 1024 * 1024;
        let ram_target = (effective / PER_WORKER_BYTES).max(1) as usize;
        return cpu_target.min(ram_target).clamp(1, max_cap);
    }
    cpu_target
}

#[cfg(windows)]
fn available_system_memory_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    unsafe {
        let mut st: MEMORYSTATUSEX = std::mem::zeroed();
        st.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut st) != 0 {
            Some(st.ullAvailPhys)
        } else {
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn available_system_memory_bytes() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

#[cfg(not(any(windows, target_os = "linux")))]
fn available_system_memory_bytes() -> Option<u64> {
    None
}

#[cfg(windows)]
fn current_process_rss_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, cb) != 0 {
            Some(pmc.WorkingSetSize as u64)
        } else {
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn current_process_rss_bytes() -> Option<u64> {
    let text = fs::read_to_string("/proc/self/statm").ok()?;
    let rss_pages: u64 = text.split_whitespace().nth(1)?.parse().ok()?;
    Some(rss_pages.saturating_mul(4096))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn current_process_rss_bytes() -> Option<u64> {
    None
}

/// Detect whether `HeavenBurnsRed.exe` is currently running so background L1
/// prescans pause automatically at batch boundaries (02 §7).
pub fn is_game_process_running() -> bool {
    if let Ok(v) = std::env::var("HBRIP_ASSUME_GAME_RUNNING") {
        let t = v.trim();
        if t == "1" || t.eq_ignore_ascii_case("true") {
            return true;
        }
        if t == "0" || t.eq_ignore_ascii_case("false") {
            return false;
        }
    }
    is_game_process_running_os()
}

#[cfg(windows)]
fn is_game_process_running_os() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return false;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if exe.eq_ignore_ascii_case("HeavenBurnsRed.exe") {
                    found = true;
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }
}

#[cfg(target_os = "linux")]
fn is_game_process_running_os() -> bool {
    // Check `/proc/<pid>/cmdline` argv[0] basename (not truncated 15-byte `comm` and not arbitrary args)
    // and skip our own PID so `hbrip` CLI flags never self-trigger.
    let self_pid = std::process::id().to_string();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let pid_str = fname.to_string_lossy();
            if !pid_str.chars().all(|c| c.is_ascii_digit()) || pid_str == self_pid {
                continue;
            }
            let p = entry.path();
            if let Ok(cmdline) = fs::read(p.join("cmdline")) {
                if let Some(argv0) = cmdline.split(|&b| b == 0).next() {
                    let arg0_str = String::from_utf8_lossy(argv0).to_ascii_lowercase();
                    let base = arg0_str.rsplit(['/', '\\']).next().unwrap_or("");
                    if base == "heavenburnsred.exe" {
                        return true;
                    }
                }
            }
            if let Ok(comm) = fs::read_to_string(p.join("comm")) {
                let t = comm.trim();
                if t.eq_ignore_ascii_case("HeavenBurnsRed.exe")
                    || t.eq_ignore_ascii_case("HeavenBurnsRed.")
                {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn is_game_process_running_os() -> bool {
    let self_pid = std::process::id().to_string();
    if let Ok(out) = std::process::Command::new("ps")
        .args(["-axo", "pid=,comm="])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let mut parts = line.trim().splitn(2, char::is_whitespace);
            let pid = parts.next().unwrap_or("").trim();
            let comm = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if pid == self_pid || comm.is_empty() {
                continue;
            }
            let base = comm.rsplit(['/', '\\']).next().unwrap_or("");
            if base == "heavenburnsred.exe" || base == "heavenburnsred" {
                return true;
            }
        }
    }
    false
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn is_game_process_running_os() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_game_dir_write_blocks_nonexistent_subdirs_under_protected_root() {
        let base = std::env::temp_dir().join(format!("hbr_guard_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let fake_game = base.join("GameInstall");
        let data_dir = base.join("data");
        fs::create_dir_all(&fake_game).unwrap();
        let mut cfg = AssetCoreConfig {
            storage: StoragePaths::from_root(&data_dir),
            worker_config: None,
            ..Default::default()
        };
        cfg.protected_game_roots.push(fake_game.clone());
        let core = AssetCore::new(cfg).unwrap();

        // Non-existent nested subdir under protected game root MUST be rejected on Windows too!
        let nested = fake_game.join("new_export_dir").join("sub");
        assert!(core.reject_game_dir_write(&nested).is_err());

        // `..` traversal after a non-existent dir back into protected game root MUST be rejected!
        let traversal = base
            .join("safe_exports")
            .join("nonexistent_dir")
            .join("..")
            .join("..")
            .join("GameInstall")
            .join("out");
        assert!(core.reject_game_dir_write(&traversal).is_err());

        // Sibling unrelated dir MUST be allowed
        let ok_dir = base.join("safe_exports");
        assert!(core.reject_game_dir_write(&ok_dir).is_ok());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn export_failures_are_visible_and_failed_publish_preserves_destination() {
        let issues = export_issues(&serde_json::json!({
            "skipped_records": [["Texture2D", "icon", "decode failure"]],
            "skipped_types": {"AudioClip": 1}
        }));
        assert!(issues.iter().any(|s| s.contains("decode failure")));
        assert!(issues.iter().any(|s| s.contains("AudioClip")));
        let dir = std::env::temp_dir().join(format!("hbr_publish_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("result");
        fs::write(&dst, b"previous").unwrap();
        assert!(publish_file(&dir.join("missing"), &dst).is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"previous");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn preview_cache_key_varies_by_format_and_raw_fallback() {
        let r1 = PreviewRequest {
            asset: AssetRef::by_key("Assets/A.png"),
            max_dimension: 512,
            format: Some("png".to_string()),
            allow_raw_fallback: false,
        };
        let r2 = PreviewRequest {
            format: Some("wav".to_string()),
            ..r1.clone()
        };
        let r3 = PreviewRequest {
            allow_raw_fallback: true,
            ..r1.clone()
        };
        assert_ne!(
            compute_preview_cache_key(&r1, "fp"),
            compute_preview_cache_key(&r2, "fp")
        );
        assert_ne!(
            compute_preview_cache_key(&r1, "fp"),
            compute_preview_cache_key(&r3, "fp")
        );
    }
}
