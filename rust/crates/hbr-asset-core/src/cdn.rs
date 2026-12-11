//! Opt-in HTTPS CDN fetcher per 03 §4.1.
//!
//! Safety guarantees:
//! * Disabled by default (`CdnConfig::enabled == false`).
//! * Sends plain HTTPS GET requests with no Steam credentials, game account, or
//!   session data.
//! * Writes ONLY to hbrip's own `fetched_cache_dir`, never to the Steam install
//!   directory or Unity's `LocalLow\Unity\wfs_HeavenBurnsRed`.
//! * Verifies exact `BundleSize` and streaming UnityFS decompressed CRC32
//!   before committing; discards corrupted downloads immediately.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hbr_asset_types::{AssetError, AssetResult, CdnConfig, MissingDependency};
use hbr_unity_meta::compute_bundle_crc32;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdnFetchTarget {
    pub bundle_file: String,
    pub content_hash: Option<String>,
    pub bundle_size: u64,
    pub crc: u32,
}

impl From<&MissingDependency> for CdnFetchTarget {
    fn from(m: &MissingDependency) -> Self {
        Self {
            bundle_file: m.bundle_file.clone(),
            content_hash: m.content_hash.clone(),
            bundle_size: m.bundle_size,
            crc: m.crc,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdnFetchRequest {
    pub channel: String,
    pub asset_version: String,
    pub targets: Vec<CdnFetchTarget>,
    /// Explicit confirmation required for multi-bundle batch fetches.
    pub confirm_batch: bool,
    /// When false, bypasses UnityFS CRC verification ONLY for non-UnityFS raw files.
    #[serde(default = "default_verify_unity_crc")]
    pub verify_unity_crc: bool,
}

fn default_verify_unity_crc() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdnFetchedItem {
    pub bundle_file: String,
    pub url: String,
    pub saved_path: String,
    pub bytes: u64,
    pub verified_crc: Option<u32>,
    pub sha256: String,
    pub already_cached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdnFetchSummary {
    pub asset_version: String,
    pub channel: String,
    pub fetched: Vec<CdnFetchedItem>,
    pub total_bytes: u64,
}

pub fn bundle_cdn_url(base_url: &str, asset_version: &str, bundle_file: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let ver = asset_version.trim_matches('/');
    let file = if bundle_file.ends_with(".bundle") {
        bundle_file.to_string()
    } else {
        format!("{bundle_file}.bundle")
    };
    format!("{base}/prod/assets/{ver}/StandaloneWindows64/{file}")
}

pub fn catalog_cdn_url(base_url: &str, asset_version: &str, asset_hash: &str, ext: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let ver = asset_version.trim_matches('/');
    let h = asset_hash.trim().to_ascii_lowercase();
    format!("{base}/prod/assets/{ver}/StandaloneWindows64/catalog_{h}.{ext}")
}

fn build_agent(cfg: &CdnConfig) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(cfg.timeout_secs.max(5)))
        .user_agent("hbrip/0.1")
        .build()
}

/// Download a single verified bundle from CDN into `fetched_cache_dir`.
pub fn fetch_single_bundle(
    cfg: &CdnConfig,
    fetched_cache_dir: &Path,
    channel: &str,
    asset_version: &str,
    target: &CdnFetchTarget,
    verify_unity_crc: bool,
    cancel: Option<&AtomicBool>,
) -> AssetResult<CdnFetchedItem> {
    if !cfg.enabled {
        return Err(AssetError::invalid_argument(
            "CDN fetch is disabled by default (03 §4.1); pass explicit opt-in to enable",
        ));
    }
    if let Some(c) = cancel {
        if c.load(Ordering::Relaxed) {
            return Err(AssetError::cancelled("CDN fetch cancelled"));
        }
    }
    fs::create_dir_all(fetched_cache_dir)?;

    let file_name = if let Some(h) = &target.content_hash {
        let hl = h.trim().to_ascii_lowercase();
        if !hl.is_empty() && hl.chars().all(|c| c.is_ascii_hexdigit()) {
            format!("{hl}.bundle")
        } else {
            sanitize_filename(&target.bundle_file)?
        }
    } else {
        sanitize_filename(&target.bundle_file)?
    };

    let base_url = cfg.resolve_base_url(channel)?;
    let url = bundle_cdn_url(&base_url, asset_version, &file_name);
    let final_path = fetched_cache_dir.join(&file_name);

    // Reuse existing verified file in hbrip's fetched cache if it already matches size & CRC.
    if final_path.is_file() {
        if let Ok(meta) = fs::metadata(&final_path) {
            let size_ok = target.bundle_size == 0 || meta.len() == target.bundle_size;
            if size_ok {
                let crc_ok = if verify_unity_crc && target.crc != 0 {
                    compute_bundle_crc32(&final_path)
                        .map(|c| c == target.crc)
                        .unwrap_or(false)
                } else {
                    true
                };
                if crc_ok {
                    let sha = sha256_file(&final_path)?;
                    return Ok(CdnFetchedItem {
                        bundle_file: target.bundle_file.clone(),
                        url,
                        saved_path: final_path.to_string_lossy().into_owned(),
                        bytes: meta.len(),
                        verified_crc: if target.crc != 0 { Some(target.crc) } else { None },
                        sha256: sha,
                        already_cached: true,
                    });
                }
            }
        }
    }

    let tmp_path = fetched_cache_dir.join(format!("{file_name}.part.{}", std::process::id()));
    let agent = build_agent(cfg);
    let resp = agent.get(&url).call().map_err(|e| match e {
        ureq::Error::Status(404, _) => AssetError::not_found(format!(
            "CDN returned 404 for {url} (check asset_version '{asset_version}')"
        )),
        ureq::Error::Status(code, _) => {
            AssetError::io(format!("CDN HTTP error {code} for {url}"))
        }
        ureq::Error::Transport(t) => AssetError::io(format!("CDN transport error for {url}: {t}")),
    })?;

    let mut reader = resp.into_reader();
    let mut out = File::create(&tmp_path)?;
    let mut sha = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    let started = Instant::now();

    let copy_res: AssetResult<()> = (|| {
        loop {
            if let Some(c) = cancel {
                if c.load(Ordering::Relaxed) {
                    return Err(AssetError::cancelled("CDN fetch cancelled during download"));
                }
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            sha.update(&buf[..n]);
            total += n as u64;
            if cfg.max_total_bytes > 0 && total > cfg.max_total_bytes {
                return Err(AssetError::integrity(format!(
                    "download exceeded max_total_bytes ({})",
                    cfg.max_total_bytes
                )));
            }
            if cfg.max_bytes_per_sec > 0 {
                let expected = Duration::from_secs_f64(total as f64 / cfg.max_bytes_per_sec as f64);
                let elapsed = started.elapsed();
                if expected > elapsed {
                    std::thread::sleep(expected - elapsed);
                }
            }
        }
        out.flush()?;
        Ok(())
    })();

    drop(out);
    if let Err(e) = copy_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    // 1. Verify BundleSize
    if target.bundle_size > 0 && total != target.bundle_size {
        let _ = fs::remove_file(&tmp_path);
        return Err(AssetError::integrity(format!(
            "BundleSize mismatch for {}: expected {} bytes, got {} bytes (discarded)",
            target.bundle_file, target.bundle_size, total
        )));
    }

    // 2. Verify UnityFS uncompressed block CRC32
    let mut verified_crc = None;
    if verify_unity_crc && target.crc != 0 {
        match compute_bundle_crc32(&tmp_path) {
            Ok(actual_crc) => {
                if actual_crc != target.crc {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(AssetError::integrity(format!(
                        "CRC32 mismatch for {}: expected 0x{:08x}, got 0x{:08x} (discarded)",
                        target.bundle_file, target.crc, actual_crc
                    )));
                }
                verified_crc = Some(actual_crc);
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(AssetError::integrity(format!(
                    "UnityFS integrity verification failed for {}: {e} (discarded)",
                    target.bundle_file
                )));
            }
        }
    }

    fs::rename(&tmp_path, &final_path)?;
    let digest = format!("{:x}", sha.finalize());

    Ok(CdnFetchedItem {
        bundle_file: target.bundle_file.clone(),
        url,
        saved_path: final_path.to_string_lossy().into_owned(),
        bytes: total,
        verified_crc,
        sha256: digest,
        already_cached: false,
    })
}

/// Fetch one or more bundles with batch size confirmation & safety cap.
pub fn fetch_bundles(
    cfg: &CdnConfig,
    fetched_cache_dir: &Path,
    req: &CdnFetchRequest,
    cancel: Option<&AtomicBool>,
) -> AssetResult<CdnFetchSummary> {
    if !cfg.enabled {
        return Err(AssetError::invalid_argument(
            "CDN fetch is disabled by default (03 §4.1); explicitly enable CDN access first",
        ));
    }
    if req.targets.is_empty() {
        return Ok(CdnFetchSummary {
            asset_version: req.asset_version.clone(),
            channel: req.channel.clone(),
            fetched: Vec::new(),
            total_bytes: 0,
        });
    }

    let planned_bytes: u64 = req.targets.iter().map(|t| t.bundle_size).sum();
    if req.targets.len() > 1 && !req.confirm_batch {
        return Err(AssetError::invalid_argument(format!(
            "batch CDN fetch of {} bundles ({} bytes) requires explicit confirm_batch=true",
            req.targets.len(),
            planned_bytes
        )));
    }
    if cfg.max_total_bytes > 0 && planned_bytes > cfg.max_total_bytes {
        return Err(AssetError::invalid_argument(format!(
            "planned CDN fetch ({planned_bytes} bytes) exceeds configured max_total_bytes ({})",
            cfg.max_total_bytes
        )));
    }

    let mut fetched = Vec::with_capacity(req.targets.len());
    let mut total_bytes = 0u64;
    for target in &req.targets {
        let item = fetch_single_bundle(
            cfg,
            fetched_cache_dir,
            &req.channel,
            &req.asset_version,
            target,
            req.verify_unity_crc,
            cancel,
        )?;
        total_bytes += item.bytes;
        fetched.push(item);
    }

    Ok(CdnFetchSummary {
        asset_version: req.asset_version.clone(),
        channel: req.channel.clone(),
        fetched,
        total_bytes,
    })
}

/// Fetch a historical catalog `.bin` from CDN into hbrip's fetched cache.
pub fn fetch_historical_catalog(
    cfg: &CdnConfig,
    fetched_cache_dir: &Path,
    channel: &str,
    asset_version: &str,
    asset_hash: &str,
) -> AssetResult<PathBuf> {
    if !cfg.enabled {
        return Err(AssetError::invalid_argument(
            "CDN fetch is disabled by default (03 §4.1); explicitly enable CDN access first",
        ));
    }
    let clean_hash = asset_hash.trim().to_ascii_lowercase();
    if clean_hash.is_empty() || !clean_hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(AssetError::invalid_argument("invalid historical asset_hash"));
    }
    let base_url = cfg.resolve_base_url(channel)?;
    let url = catalog_cdn_url(&base_url, asset_version, &clean_hash, "bin");
    let cat_dir = fetched_cache_dir.join("catalogs");
    fs::create_dir_all(&cat_dir)?;
    let dst = cat_dir.join(format!("catalog_{clean_hash}.bin"));
    if dst.is_file() {
        return Ok(dst);
    }
    let tmp = cat_dir.join(format!("catalog_{clean_hash}.bin.part.{}", std::process::id()));
    let agent = build_agent(cfg);
    let resp = agent.get(&url).call().map_err(|e| match e {
        ureq::Error::Status(404, _) => AssetError::unavailable(
            format!("historical catalog not retained on CDN: {url}"),
            Vec::new(),
        ),
        other => AssetError::io(format!("CDN catalog fetch failed for {url}: {other}")),
    })?;
    let mut reader = resp.into_reader();
    let mut out = File::create(&tmp)?;
    std::io::copy(&mut reader, &mut out)?;
    out.flush()?;
    drop(out);

    // Validate binary catalog header before committing
    let bytes = fs::read(&tmp)?;
    if let Err(e) = hbr_catalog::Catalog::read_bytes(&bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(AssetError::integrity(format!(
            "downloaded catalog failed validation: {}",
            e.message
        )));
    }
    fs::rename(&tmp, &dst)?;
    Ok(dst)
}

fn sanitize_filename(name: &str) -> AssetResult<String> {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| AssetError::invalid_argument(format!("invalid bundle filename: {name}")))?;
    if base.contains("..") || base.contains('/') || base.contains('\\') {
        return Err(AssetError::invalid_argument(format!(
            "unsafe bundle filename: {name}"
        )));
    }
    Ok(base.to_string())
}

fn sha256_file(path: &Path) -> AssetResult<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}
