//! Shared hbrip asset service core (03 §2, §4, §5, §6).
//!
//! Used directly by the Rust CLI (`hbrip-cli`), the JSON-RPC 2.0 server
//! (`hbr-asset-server` for Theia / HbrStory Editor), and in-process Rust
//! consumers (Dencho).

pub mod cdn;
pub mod components;
pub mod history;
pub mod jobs;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use hbr_asset_index::{
    AssetIndexDb, IndexStatusReport, L0IngestSummary, L1ScanSummary, VersionDiffReport,
};
use hbr_asset_types::{
    AssetError, AssetMetadata, AssetPage, AssetQuery, AssetRef, AssetResult, AssetState,
    Availability, CdnConfig, ComponentStatus, ConflictPolicy, ContentVersion,
    DiscoveredInstallation, ExportRequest, ExportResult, JobId, JobProgress, JobRecord,
    MissingDependency, PreviewRequest, PreviewResult, StoragePaths, INDEX_SCHEMA_VERSION,
    PROTOCOL_VERSION,
};
use hbr_catalog::{
    discover_cache_roots, discover_installations, load_local_assets_list, read_steam_build_id,
    read_windows_playerprefs_state, resolve_bundle_sources_with_sound, select_effective_catalog,
    stable_installation_id, Catalog,
};
use hbr_masterdata::{
    diff_table_docs, query_table_doc, rows_to_csv, unpack_to_value, MasterQuery, MasterQueryPage,
    MasterSchema, MasterTableDiff,
};
use hbr_media::{
    decode_awb_subsong_to_wav, find_external_tool, inspect_media_file, probe_media_components,
};
use hbr_unity_backend::{UnityWorkerClient, WorkerLaunchConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cdn::{
    fetch_bundles, fetch_historical_catalog, CdnFetchRequest, CdnFetchSummary, CdnFetchTarget,
};
use crate::components::{install_component_archive, safe_join_under, ComponentInstallReport};
use crate::history::{SteamHistoryProvider, UnconfiguredSteamHistoryProvider};
use crate::jobs::{JobEventSink, JobManager};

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    #[serde(default = "default_true")]
    pub auto_detect_windows_cache: bool,
    #[serde(default)]
    pub index_media: bool,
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
    pub limit: Option<usize>,
    #[serde(default)]
    pub sound_dir: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub workers: Option<usize>,
    #[serde(default)]
    pub pause_when_game_running: bool,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterdataQueryRequest {
    pub table: String,
    #[serde(default)]
    pub version_id: Option<i64>,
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
    steam_history: Arc<dyn SteamHistoryProvider>,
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
        for root in &config.protected_game_roots {
            worker.add_allowed_root(root.clone());
        }
        Ok(Arc::new(Self {
            config: Mutex::new(config),
            worker,
            jobs: Arc::new(JobManager::new()),
            steam_history: Arc::new(UnconfiguredSteamHistoryProvider),
        }))
    }

    pub fn set_job_event_sink(&self, sink: JobEventSink) {
        self.jobs.set_event_sink(sink);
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
        AssetIndexDb::open_ro(&cfg.storage.index_db)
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
                "installation/discover".to_string(),
                "catalog/open".to_string(),
                "assets/search".to_string(),
                "assets/metadata".to_string(),
                "assets/preview".to_string(),
                "assets/export".to_string(),
                "masterdata/query".to_string(),
                "index/status".to_string(),
                "index/build".to_string(),
                "versions/list".to_string(),
                "versions/diff".to_string(),
                "jobs/get".to_string(),
                "jobs/cancel".to_string(),
                "cdn/fetch".to_string(),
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
        if !req.asset_state.channel.is_empty() {
            state.channel = req.asset_state.channel.clone();
        }
        if req.asset_state.build_id.is_some() {
            state.build_id = req.asset_state.build_id.clone();
        }

        let u_dirs: Vec<PathBuf> = req.unity_cache_dirs.iter().map(PathBuf::from).collect();
        let r_dirs: Vec<PathBuf> = req.remote_catalog_dirs.iter().map(PathBuf::from).collect();
        let roots = discover_cache_roots(
            game_root.as_deref().or(aa_dir.as_deref()),
            &u_dirs,
            &r_dirs,
            Some(&cfg.storage.fetched_cache_dir),
            req.auto_detect_windows_cache,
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
        let local_assets = if let Some(gr) = game_root.as_deref() {
            Some(load_local_assets_list(Some(gr), None, None))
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
            let mut total_m = 0usize;
            if let Some(gr) = &game_root {
                let sd = gr
                    .join("HeavenBurnsRed_Data")
                    .join("StreamingAssets")
                    .join("Sound");
                if sd.is_dir() {
                    total_m += db.index_sound_dir(&installation_id, "install", &sd)?;
                }
            }
            for psd in &roots.persistent_sound_dirs {
                if psd.is_dir() {
                    total_m += db.index_sound_dir(&installation_id, "persistent", psd)?;
                }
            }
            media_indexed = Some(total_m);
        }

        Ok(OpenCatalogResult {
            installation_id,
            l0,
            media_indexed,
        })
    }

    pub fn index_status(&self) -> AssetResult<IndexStatusReport> {
        let db = self.open_db_ro()?;
        db.index_status()
    }

    pub fn build_index_sync(
        &self,
        req: &IndexBuildRequest,
        cancel: Option<&AtomicBool>,
    ) -> AssetResult<L1ScanSummary> {
        let mut db = self.open_db_rw()?;
        if let Some(sd) = &req.sound_dir {
            let p = Path::new(sd);
            let iid = stable_installation_id(p);
            let _ = db.index_sound_dir(&iid, "install", p)?;
        }
        let only = if req.bundle_files.is_empty() {
            None
        } else {
            Some(req.bundle_files.as_slice())
        };
        let mode = req.mode.as_deref().unwrap_or("balanced");
        let n_workers = plan_l1_workers(mode, req.workers);
        let pause_for_game = req.pause_when_game_running || mode.eq_ignore_ascii_case("background");
        let pause_fn = || pause_for_game && is_game_process_running();

        if self.worker.is_configured() {
            let mut fb = |bundle_path: &Path| -> AssetResult<hbr_unity_meta::BundleScanOutput> {
                if let Some(parent) = bundle_path.parent() {
                    self.worker.add_allowed_root(parent.to_path_buf());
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
            };
            db.scan_l1_pending_with_options(
                req.version_id,
                only,
                req.limit,
                n_workers,
                cancel,
                Some(&pause_fn),
                Some(&mut fb),
            )
        } else {
            db.scan_l1_pending_with_options(
                req.version_id,
                only,
                req.limit,
                n_workers,
                cancel,
                Some(&pause_fn),
                None,
            )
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
        let db = self.open_db_ro()?;
        db.diff_versions(from_version, to_version, sample_limit)
    }

    pub fn gc_unreachable(&self) -> AssetResult<usize> {
        let mut db = self.open_db_rw()?;
        db.gc_unreachable_bundles()
    }

    /// Guard against accidentally modifying game installation or game cache directories.
    fn reject_game_dir_write(&self, target_dir: &Path) -> AssetResult<()> {
        let norm_target = fs::canonicalize(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());
        let cfg = self.snapshot_config();
        for protected in &cfg.protected_game_roots {
            let norm_prot = fs::canonicalize(protected).unwrap_or_else(|_| protected.clone());
            if norm_target.starts_with(&norm_prot) {
                return Err(AssetError::invalid_argument(format!(
                    "refusing to write export inside protected game/cache directory: {}",
                    norm_prot.display()
                )));
            }
        }
        let lower = norm_target.to_string_lossy().to_ascii_lowercase();
        if lower.contains("heavenburnsred_data")
            || lower.contains("wfs_heavenburnsred")
            || lower.contains("com.unity.addressables")
        {
            return Err(AssetError::invalid_argument(format!(
                "refusing to write into game-owned directory: {}",
                norm_target.display()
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

        // Sound/ CRIWARE media preview (pure Rust metadata, no Python!)
        // Applies both to explicit `media_path` refs and catalog keys backed by `StreamingAssets/Sound/`.
        {
            let db = self.open_db_ro()?;
            if req.asset.media_path.is_some() {
                let meta = db.resolve_metadata(&req.asset)?;
                return self.build_media_preview(&req.asset, &meta);
            }
            if req.asset.key.is_some() {
                if let Ok(meta) = db.resolve_metadata(&req.asset) {
                    if meta.bundle_file.is_none() {
                        return self.build_media_preview(&req.asset, &meta);
                    }
                }
            }
        }

        // Resolve full dependency closure & check availability gate
        let closure = {
            let db = self.open_db_ro()?;
            db.resolve_dependency_closure(&req.asset)?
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

        let cache_key = compute_preview_cache_key(&req.asset, req.max_dimension, &closure.dep_fingerprint);

        // Check L2 derived_cache hit
        if !cfg.read_only_db {
            if let Ok(mut db) = self.open_db_rw() {
                if let Ok(Some((loc, meta_val))) =
                    db.get_derived_cache(&cache_key, Some(&closure.dep_fingerprint))
                {
                    if let Some(mut cached) = meta_val
                        .and_then(|v| serde_json::from_value::<PreviewResult>(v).ok())
                    {
                        cached.from_cache = true;
                        if loc.is_some() {
                            cached.file_path = loc;
                        }
                        return Ok(cached);
                    }
                }
            }
        }

        // Dispatch to persistent Python UnityPy Worker
        fs::create_dir_all(&cfg.storage.preview_cache_dir)?;
        let out_file = cfg
            .storage
            .preview_cache_dir
            .join(format!("{cache_key}.out"));
        for p in &closure.all_local_paths {
            if let Some(parent) = p.parent() {
                self.worker.add_allowed_root(parent.to_path_buf());
            }
        }
        self.worker
            .add_allowed_root(cfg.storage.preview_cache_dir.clone());

        let bundle_paths: Vec<String> = closure
            .all_local_paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        let worker_val = self.worker.call(
            "preview",
            serde_json::json!({
                "bundle_paths": bundle_paths,
                "output_path": out_file.to_string_lossy(),
                "max_dimension": req.max_dimension,
                "dep_fingerprint": closure.dep_fingerprint,
                "asset_key": req.asset.key,
                "object": req.asset.object,
                "allow_raw_fallback": req.allow_raw_fallback,
            }),
            task_id,
            cancel,
        )?;

        let result = PreviewResult {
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

        // Store in L2 derived_cache with LRU eviction
        if !cfg.read_only_db {
            if let Ok(mut db) = self.open_db_rw() {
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

    fn build_media_preview(&self, asset: &AssetRef, meta: &AssetMetadata) -> AssetResult<PreviewResult> {
        let lp = meta
            .local_path
            .as_deref()
            .ok_or_else(|| AssetError::not_found("media file missing on disk"))?;
        let mut info = inspect_media_file(Path::new(lp), false)?;
        if info.paired_awb.is_none() {
            if let Some(linked) = meta.details.get("linked_awb_path").and_then(Value::as_str) {
                info.paired_awb = Some(linked.to_string());
            }
        }
        let mut m = meta.details.clone();
        m.insert("magic".to_string(), Value::String(info.magic.clone()));
        m.insert("size".to_string(), Value::from(info.size));
        Ok(PreviewResult {
            asset: asset.clone(),
            kind: "media".to_string(),
            mime_type: "application/json".to_string(),
            file_path: Some(lp.to_string()),
            text_preview: None,
            json_preview: serde_json::to_value(&info).ok(),
            width: None,
            height: None,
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
            Bundle(AssetRef, hbr_asset_index::ResolvedClosure),
            Media(AssetRef, AssetMetadata),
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
                    plan.push(ExportPlanItem::Media(asset.clone(), meta));
                } else {
                    let cl = db.resolve_dependency_closure(asset)?;
                    for m in &cl.missing {
                        if seen_missing.insert(m.bundle_file.clone()) {
                            all_missing.push(m.clone());
                        }
                    }
                    plan.push(ExportPlanItem::Bundle(asset.clone(), cl));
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

        // Phase 2: Stage all exports under managed temp staging directory
        let stage_id = format!(
            "export-{}-{}",
            std::process::id(),
            task_id.unwrap_or("sync").replace(|c: char| !c.is_ascii_alphanumeric(), "_")
        );
        let staging_dir = cfg.storage.temp_dir.join(stage_id);
        let _ = fs::remove_dir_all(&staging_dir);
        fs::create_dir_all(&staging_dir)?;
        self.worker.add_allowed_root(staging_dir.clone());

        let mut staged_rel_files: Vec<String> = Vec::new();
        let mut bundles_processed = 0usize;

        let stage_res: AssetResult<()> = (|| {
            for item in &plan {
                match item {
                    ExportPlanItem::Media(asset, meta) => {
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

                        let base_rel = meta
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
                            });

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

                                    let decode_src = if magic == "@UTF" {
                                        meta.details
                                            .get("linked_awb_path")
                                            .and_then(Value::as_str)
                                            .map(PathBuf::from)
                                            .filter(|p| p.is_file())
                                            .unwrap_or_else(|| src_path.to_path_buf())
                                    } else {
                                        src_path.to_path_buf()
                                    };

                                    let work_dir = cfg
                                        .storage
                                        .temp_dir
                                        .join(format!("vgm-{}-{}", std::process::id(), bundles_processed));
                                    let _ = fs::remove_dir_all(&work_dir);
                                    let stem_rel = base_rel
                                        .rsplit_once('.')
                                        .map(|(a, _)| a)
                                        .unwrap_or(&base_rel);
                                    let fmt_low = audio_fmt.to_ascii_lowercase();
                                    let wav_rel = format!("{stem_rel}.wav");
                                    let wav_dst = safe_join_under(&staging_dir, &wav_rel)?;
                                    let dec_res = decode_awb_subsong_to_wav(
                                        &vg,
                                        &decode_src,
                                        1,
                                        &wav_dst,
                                        None,
                                        &work_dir,
                                    );
                                    let _ = fs::remove_dir_all(&work_dir);
                                    dec_res?;

                                    if fmt_low == "wav" {
                                        staged_rel_files.push(wav_rel);
                                    } else {
                                        let ff = find_external_tool(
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
                                        })?;
                                        let ext = match fmt_low.as_str() {
                                            "vorbis" | "ogg" => "ogg",
                                            "opus" => "opus",
                                            "flac" => "flac",
                                            other => other,
                                        };
                                        let enc_rel = format!("{stem_rel}.{ext}");
                                        let enc_dst = safe_join_under(&staging_dir, &enc_rel)?;
                                        let status = std::process::Command::new(&ff)
                                            .args([
                                                "-y",
                                                "-loglevel",
                                                "error",
                                                "-i",
                                                &wav_dst.to_string_lossy(),
                                                &enc_dst.to_string_lossy(),
                                            ])
                                            .status()?;
                                        let _ = fs::remove_file(&wav_dst);
                                        if !status.success() || !enc_dst.is_file() {
                                            return Err(AssetError::unsupported(format!(
                                                "ffmpeg failed encoding '{enc_rel}'"
                                            )));
                                        }
                                        staged_rel_files.push(enc_rel);
                                    }
                                    bundles_processed += 1;
                                    continue;
                                }
                            }
                        }

                        // Raw CRI stream export (.acb + paired .awb, .awb, or .usm)
                        let dst = safe_join_under(&staging_dir, &base_rel)?;
                        if let Some(par) = dst.parent() {
                            fs::create_dir_all(par)?;
                        }
                        fs::copy(src_path, &dst)?;
                        staged_rel_files.push(base_rel.clone());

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
                                    let awb_dst = safe_join_under(&staging_dir, &awb_rel)?;
                                    if let Some(par) = awb_dst.parent() {
                                        fs::create_dir_all(par)?;
                                    }
                                    fs::copy(awb_p, &awb_dst)?;
                                    staged_rel_files.push(awb_rel);
                                }
                            }
                        }
                        bundles_processed += 1;
                    }
                    ExportPlanItem::Bundle(asset, cl) => {
                        let target_path = cl
                            .target_local_path
                            .as_ref()
                            .ok_or_else(|| AssetError::internal("missing target_local_path after closure check"))?;

                        if req.raw_only {
                            let fname = Path::new(&cl.target_bundle_file)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("bundle.bin");
                            let dst = safe_join_under(&staging_dir, fname)?;
                            fs::copy(target_path, &dst)?;
                            staged_rel_files.push(fname.to_string());
                            bundles_processed += 1;
                            continue;
                        }

                        for p in &cl.all_local_paths {
                            if let Some(parent) = p.parent() {
                                self.worker.add_allowed_root(parent.to_path_buf());
                            }
                        }
                        let dep_paths: Vec<String> = cl
                            .all_local_paths
                            .iter()
                            .filter(|p| *p != target_path)
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect();

                        let resp = self.worker.call(
                            "export",
                            serde_json::json!({
                                "target_bundle": target_path.to_string_lossy(),
                                "dep_bundles": dep_paths,
                                "staging_dir": staging_dir.to_string_lossy(),
                                "types": req.types,
                                "path_glob": asset.key,
                                "mesh_format": req.mesh_format.as_deref().unwrap_or("glb"),
                                "raw_only": false,
                                "dep_fingerprint": cl.dep_fingerprint,
                            }),
                            task_id,
                            cancel,
                        )?;

                        if let Some(arr) = resp.get("exported_files").and_then(Value::as_array) {
                            for f in arr {
                                if let Some(s) = f.as_str() {
                                    let p = Path::new(s);
                                    if let Ok(rel) = p.strip_prefix(&staging_dir) {
                                        staged_rel_files
                                            .push(rel.to_string_lossy().replace('\\', "/"));
                                    }
                                }
                            }
                        }
                        bundles_processed += 1;
                    }
                }
            }
            Ok(())
        })();

        if let Err(e) = stage_res {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(e);
        }

        // Phase 3: Commit from staging -> output_dir with traversal guard & conflict policy
        fs::create_dir_all(&out_dir)?;
        let mut final_exported = Vec::new();
        let mut skipped = Vec::new();

        let commit_res: AssetResult<()> = (|| {
            // Check conflicts upfront if policy == Error
            if req.conflict == ConflictPolicy::Error {
                for rel in &staged_rel_files {
                    let dst = safe_join_under(&out_dir, rel)?;
                    if dst.exists() {
                        return Err(AssetError::conflict(format!(
                            "destination file already exists: {} (set conflict policy overwrite/skip/rename)",
                            dst.display()
                        )));
                    }
                }
            }

            for rel in &staged_rel_files {
                let src = safe_join_under(&staging_dir, rel)?;
                if !src.is_file() {
                    continue;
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
                if fs::rename(&src, &dst).is_err() {
                    fs::copy(&src, &dst)?;
                    let _ = fs::remove_file(&src);
                }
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

        let raw_bytes = if let Some(rf) = &req.raw_file {
            fs::read(rf)?
        } else {
            // Find MasterBin asset address in L0 catalog
            let db = self.open_db_ro()?;
            let q = AssetQuery {
                kind: hbr_asset_types::QueryKind::Addresses,
                version_id: req.version_id,
                text: Some(req.table.clone()),
                limit: 20,
                ..Default::default()
            };
            let page = db.query(&q)?;
            let want_low = req.table.to_ascii_lowercase();
            let target_item = page
                .items
                .iter()
                .find(|it| {
                    it.key.eq_ignore_ascii_case(&req.table)
                        && it
                            .internal_id
                            .as_deref()
                            .map(|s| s.to_ascii_lowercase().contains("excel"))
                            .unwrap_or(false)
                })
                .or_else(|| {
                    page.items.iter().find(|it| {
                        it.internal_id
                            .as_deref()
                            .map(|s| {
                                let l = s.to_ascii_lowercase();
                                l.contains("excel") && l.contains(&want_low)
                            })
                            .unwrap_or(false)
                    })
                })
                .or_else(|| page.items.first())
                .ok_or_else(|| {
                    AssetError::not_found(format!(
                        "master table '{}' not found in catalog",
                        req.table
                    ))
                })?;

            let aref = AssetRef {
                source: "global".to_string(),
                version_id: req.version_id,
                key: None,
                bundle_file: target_item.bundle_file.clone(),
                object: None,
                media_path: None,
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
            let tmp_raw = cfg
                .storage
                .temp_dir
                .join(format!("master-{}-{}.bytes", req.table, std::process::id()));
            for p in &closure.all_local_paths {
                if let Some(par) = p.parent() {
                    self.worker.add_allowed_root(par.to_path_buf());
                }
            }
            self.worker.add_allowed_root(cfg.storage.temp_dir.clone());
            let bpaths: Vec<String> = closure
                .all_local_paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let _ = self.worker.call(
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
            )?;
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
            cands.push(cwd.join("hbrip").join("masterbin_schema.json"));
            cands.push(cwd.join("masterbin_schema.json"));
            if let Some(p) = cwd.parent() {
                cands.push(p.join("hbrip").join("masterbin_schema.json"));
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            let mut cur = exe.parent().map(Path::to_path_buf);
            for _ in 0..6 {
                if let Some(d) = cur {
                    cands.push(d.join("hbrip").join("masterbin_schema.json"));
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
        fetch_historical_catalog(
            &cdn_cfg,
            &cfg.storage.fetched_cache_dir,
            channel,
            asset_version,
            asset_hash,
        )
    }

    pub fn steam_history_provider(&self) -> &dyn SteamHistoryProvider {
        self.steam_history.as_ref()
    }

    pub fn install_component(&self, archive_path: &Path) -> AssetResult<ComponentInstallReport> {
        let cfg = self.snapshot_config();
        install_component_archive(archive_path, &cfg.storage.components_dir)
    }

    pub fn job_get(&self, id: &JobId) -> AssetResult<JobRecord> {
        self.jobs.get(id)
    }

    pub fn job_cancel(&self, id: &JobId) -> AssetResult<JobRecord> {
        self.jobs.cancel(id)
    }

    pub fn job_list(&self) -> Vec<JobRecord> {
        self.jobs.list()
    }

    /// Spawn an async background job on `Arc<AssetCore>` and return its `JobId`.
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
                AssetJob::Export(req) => core
                    .export_sync(&req, Some(&jid.0), Some(&cancel))
                    .and_then(|v| {
                        serde_json::to_value(v)
                            .map_err(|e| AssetError::internal(e.to_string()))
                    }),
                AssetJob::IndexBuild(req) => core
                    .build_index_sync(&req, Some(&cancel))
                    .and_then(|v| {
                        serde_json::to_value(v)
                            .map_err(|e| AssetError::internal(e.to_string()))
                    }),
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

fn compute_preview_cache_key(asset: &AssetRef, max_dim: u32, dep_fp: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"hbrip:preview:v1\0");
    h.update(asset.source.as_bytes());
    h.update(b"\0");
    if let Some(k) = &asset.key {
        h.update(k.as_bytes());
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
    h.update(max_dim.to_string().as_bytes());
    h.update(b"\0");
    h.update(dep_fp.as_bytes());
    let hex = format!("{:x}", h.finalize());
    hex[..32].to_string()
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

/// Plan bounded L1 worker concurrency for Background / Balanced / Performance modes (02 §7).
pub fn plan_l1_workers(mode: &str, explicit_override: Option<usize>) -> usize {
    if let Some(w) = explicit_override {
        return w.clamp(1, 16);
    }
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    if mode.eq_ignore_ascii_case("background") {
        1
    } else if mode.eq_ignore_ascii_case("performance") {
        cpus.clamp(1, 12)
    } else {
        (cpus / 2).clamp(1, 4)
    }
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

#[cfg(not(windows))]
fn is_game_process_running_os() -> bool {
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let comm = entry.path().join("comm");
            if let Ok(name) = fs::read_to_string(comm) {
                if name.trim().eq_ignore_ascii_case("HeavenBurnsRed.exe") {
                    return true;
                }
            }
        }
    }
    false
}
