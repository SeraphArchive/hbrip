//! Opt-in HTTPS CDN fetcher per 03 §4.1.
//!
//! Guarantees:
//! * Disabled by default (`CdnConfig::enabled == false`); never auto-triggered.
//! * Plain HTTPS GET with no Steam/game credentials or session headers.
//! * Writes strictly to hbrip's own `fetched/` cache keyed by `<hash>.bundle`;
//!   never writes to Steam install or Unity `LocalLow` cache directories.
//! * Verifies Catalog `BundleSize` and streaming UnityFS uncompressed block CRC32
//!   before committing atomically; discards any mismatched download.
//! * Enforces bounded concurrency (`max_concurrency`), bandwidth throttling,
//!   cumulative byte limits, batch confirmation, and cancellation.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hbr_asset_types::{AssetError, AssetResult, CdnConfig, MissingDependency};
use hbr_unity_meta::{compute_bundle_crc32, error::MetaError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

static PART_SEQ: AtomicU64 = AtomicU64::new(1);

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
    /// Required when fetching more than one bundle interactively.
    #[serde(default)]
    pub confirm_batch: bool,
    /// When true (default), verify UnityFS uncompressed block CRC32 if `target.crc != 0`.
    #[serde(default = "default_true")]
    pub verify_unity_crc: bool,
}

fn default_true() -> bool {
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

/// Build bundle CDN URL: `<base>/<asset_version>/StandaloneWindows64/<file>`.
/// Per 03 §4.1, `DEFAULT_GLOBAL_CDN_BASE` already includes `/prod/assets`, so
/// overriding `--base-url` works cleanly for both global and non-global channels.
pub fn bundle_cdn_url(base_url: &str, asset_version: &str, bundle_file: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let ver = asset_version.trim_matches('/');
    let file = if bundle_file.ends_with(".bundle") {
        bundle_file.to_string()
    } else {
        format!("{bundle_file}.bundle")
    };
    format!("{base}/{ver}/StandaloneWindows64/{file}")
}

/// Build historical catalog CDN URL: `<base>/<asset_version>/StandaloneWindows64/catalog_<hash>.<ext>`.
pub fn catalog_cdn_url(base_url: &str, asset_version: &str, asset_hash: &str, ext: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let ver = asset_version.trim_matches('/');
    let h = asset_hash.trim().to_ascii_lowercase();
    format!("{base}/{ver}/StandaloneWindows64/catalog_{h}.{ext}")
}

fn build_agent(cfg: &CdnConfig) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(cfg.timeout_secs.max(5)))
        .user_agent("hbrip/0.1")
        .build()
}

/// Atomically replace `dst` with `tmp` on both Windows (`MoveFileExW` with
/// `MOVEFILE_REPLACE_EXISTING`) and POSIX (`fs::rename`), cleaning up `tmp` on error.
fn replace_file_safely(tmp: &Path, dst: &Path) -> AssetResult<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src_w: Vec<u16> = tmp
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = dst
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_file(tmp);
        Err(AssetError::io(format!(
            "failed to commit {}: {err}",
            dst.display()
        )))
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dst).map_err(|e| {
            let _ = fs::remove_file(tmp);
            AssetError::io(format!("failed to commit {}: {e}", dst.display()))
        })
    }
}

fn is_any_cancelled(a: Option<&AtomicBool>, b: Option<&AtomicBool>) -> bool {
    a.is_some_and(|c| c.load(Ordering::Relaxed)) || b.is_some_and(|c| c.load(Ordering::Relaxed))
}

fn sleep_cancellable_pair(
    dur: Duration,
    cancel: Option<&AtomicBool>,
    extra_stop: Option<&AtomicBool>,
) -> AssetResult<()> {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if is_any_cancelled(cancel, extra_stop) {
            return Err(AssetError::cancelled("CDN fetch cancelled"));
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(rem.min(Duration::from_millis(50)));
    }
    Ok(())
}

fn sleep_cancellable(dur: Duration, cancel: Option<&AtomicBool>) -> AssetResult<()> {
    sleep_cancellable_pair(dur, cancel, None)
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
    fetch_single_bundle_with_budget(
        cfg,
        fetched_cache_dir,
        channel,
        asset_version,
        target,
        verify_unity_crc,
        cancel,
        None,
        None,
    )
}

pub type CrcFallbackFn<'a> = &'a (dyn Fn(&Path) -> AssetResult<u32> + Sync);

#[allow(clippy::too_many_arguments)]
pub fn fetch_single_bundle_with_budget(
    cfg: &CdnConfig,
    fetched_cache_dir: &Path,
    channel: &str,
    asset_version: &str,
    target: &CdnFetchTarget,
    verify_unity_crc: bool,
    cancel: Option<&AtomicBool>,
    cumulative_bytes: Option<&AtomicU64>,
    crc_fallback: Option<CrcFallbackFn<'_>>,
) -> AssetResult<CdnFetchedItem> {
    fetch_single_bundle_inner(
        cfg,
        fetched_cache_dir,
        channel,
        asset_version,
        target,
        verify_unity_crc,
        cancel,
        None,
        cumulative_bytes,
        crc_fallback,
    )
}

#[allow(clippy::too_many_arguments)]
fn fetch_single_bundle_inner(
    cfg: &CdnConfig,
    fetched_cache_dir: &Path,
    channel: &str,
    asset_version: &str,
    target: &CdnFetchTarget,
    verify_unity_crc: bool,
    cancel: Option<&AtomicBool>,
    extra_stop: Option<&AtomicBool>,
    cumulative_bytes: Option<&AtomicU64>,
    crc_fallback: Option<CrcFallbackFn<'_>>,
) -> AssetResult<CdnFetchedItem> {
    if !cfg.enabled {
        return Err(AssetError::invalid_argument(
            "CDN fetch is disabled by default (03 §4.1); explicitly enable CDN access first",
        ));
    }
    if asset_version.trim().is_empty() {
        return Err(AssetError::invalid_argument(
            "asset_version is required for CDN fetch (e.g. '6.13.5' or '6.13.10')",
        ));
    }

    let base_url = cfg.resolve_base_url(channel)?;
    let file_name = if let Some(h) = target
        .content_hash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().all(|c| c == '0'))
    {
        if !h.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(AssetError::invalid_argument(format!(
                "invalid non-hex content_hash for CDN fetch: '{h}'"
            )));
        }
        format!("{}.bundle", h.to_ascii_lowercase())
    } else {
        sanitize_filename(&target.bundle_file)?
    };
    let url = bundle_cdn_url(&base_url, asset_version, &file_name);

    fs::create_dir_all(fetched_cache_dir)?;
    let final_path = fetched_cache_dir.join(&file_name);

    // If already present in hbrip fetched cache and matches expected size/CRC, reuse it.
    if final_path.is_file() {
        if let Ok(meta) = fs::metadata(&final_path) {
            let size_ok = target.bundle_size == 0 || meta.len() == target.bundle_size;
            if size_ok {
                let crc_ok = if verify_unity_crc && target.crc != 0 {
                    match compute_bundle_crc32(&final_path) {
                        Ok(c) => c == target.crc,
                        Err(MetaError::Unsupported { .. }) => crc_fallback
                            .and_then(|fb| fb(&final_path).ok())
                            .map(|c| c == target.crc)
                            .unwrap_or(false),
                        Err(_) => false,
                    }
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
                        verified_crc: if target.crc != 0 {
                            Some(target.crc)
                        } else {
                            None
                        },
                        sha256: sha,
                        already_cached: true,
                    });
                }
            }
        }
    }

    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = fetched_cache_dir.join(format!("{file_name}.part.{}.{seq}", std::process::id()));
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
            if is_any_cancelled(cancel, extra_stop) {
                return Err(AssetError::cancelled("CDN fetch cancelled during download"));
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            sha.update(&buf[..n]);
            total += n as u64;
            let global_total = if let Some(cum) = cumulative_bytes {
                cum.fetch_add(n as u64, Ordering::Relaxed) + (n as u64)
            } else {
                total
            };
            if cfg.max_total_bytes > 0 && global_total > cfg.max_total_bytes {
                return Err(AssetError::integrity(format!(
                    "download exceeded max_total_bytes ({})",
                    cfg.max_total_bytes
                )));
            }
            if cfg.max_bytes_per_sec > 0 {
                let expected =
                    Duration::from_secs_f64(total as f64 / cfg.max_bytes_per_sec as f64);
                let elapsed = started.elapsed();
                if expected > elapsed {
                    sleep_cancellable_pair(expected - elapsed, cancel, extra_stop)?;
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
        let crc_res = match compute_bundle_crc32(&tmp_path) {
            Ok(c) => Ok(c),
            Err(MetaError::Unsupported { code, message }) => {
                if let Some(fb) = crc_fallback {
                    fb(&tmp_path)
                } else {
                    Err(AssetError::unsupported(format!(
                        "cannot verify UnityFS CRC32 natively ({code}: {message}); enable UnityPy worker or disable CRC check"
                    )))
                }
            }
            Err(e) => Err(AssetError::integrity(format!(
                "UnityFS integrity verification failed for {}: {e} (discarded)",
                target.bundle_file
            ))),
        };
        match crc_res {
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
                return Err(e);
            }
        }
    }

    replace_file_safely(&tmp_path, &final_path)?;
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

/// Fetch one or more bundles with bounded concurrency (`cfg.max_concurrency`),
/// batch size confirmation, cumulative byte cap, and cancellation.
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

    let concurrency = cfg.max_concurrency.clamp(1, 16).min(req.targets.len());
    let cumulative = AtomicU64::new(0);

    if concurrency <= 1 {
        let mut fetched = Vec::with_capacity(req.targets.len());
        let mut total_bytes = 0u64;
        for target in &req.targets {
            let item = fetch_single_bundle_with_budget(
                cfg,
                fetched_cache_dir,
                &req.channel,
                &req.asset_version,
                target,
                req.verify_unity_crc,
                cancel,
                Some(&cumulative),
                None,
            )?;
            total_bytes += item.bytes;
            fetched.push(item);
        }
        return Ok(CdnFetchSummary {
            asset_version: req.asset_version.clone(),
            channel: req.channel.clone(),
            fetched,
            total_bytes,
        });
    }

    let next_idx = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    // Split aggregate rate limit evenly across active workers so aggregate bandwidth stays bounded
    let mut worker_cfg = cfg.clone();
    if worker_cfg.max_bytes_per_sec > 0 && concurrency > 1 {
        worker_cfg.max_bytes_per_sec = (worker_cfg.max_bytes_per_sec / (concurrency as u64)).max(1);
    }
    let results: Vec<Mutex<Option<AssetResult<CdnFetchedItem>>>> =
        (0..req.targets.len()).map(|_| Mutex::new(None)).collect();

    std::thread::scope(|s| {
        for _ in 0..concurrency {
            let next_ref = &next_idx;
            let stop_ref = &stop;
            let cum_ref = &cumulative;
            let res_ref = &results;
            let wcfg = &worker_cfg;
            s.spawn(move || loop {
                if stop_ref.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(c) = cancel {
                    if c.load(Ordering::Relaxed) {
                        stop_ref.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                if idx >= req.targets.len() {
                    break;
                }
                // Pass both external `cancel` and shared `stop_ref` so either cancels in-flight downloads promptly
                let r = fetch_single_bundle_inner(
                    wcfg,
                    fetched_cache_dir,
                    &req.channel,
                    &req.asset_version,
                    &req.targets[idx],
                    req.verify_unity_crc,
                    cancel,
                    Some(stop_ref),
                    Some(cum_ref),
                    None,
                );
                if r.is_err() {
                    stop_ref.store(true, Ordering::Relaxed);
                }
                if let Ok(mut slot) = res_ref[idx].lock() {
                    *slot = Some(r);
                }
            });
        }
    });

    let mut fetched = Vec::with_capacity(req.targets.len());
    let mut total_bytes = 0u64;
    for slot in results {
        let Some(res) = slot.into_inner().ok().flatten() else {
            return Err(AssetError::cancelled("CDN batch fetch stopped early"));
        };
        let item = res?;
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
    fetch_historical_catalog_cancellable(
        cfg,
        fetched_cache_dir,
        channel,
        asset_version,
        asset_hash,
        None,
    )
}

pub fn fetch_historical_catalog_cancellable(
    cfg: &CdnConfig,
    fetched_cache_dir: &Path,
    channel: &str,
    asset_version: &str,
    asset_hash: &str,
    cancel: Option<&AtomicBool>,
) -> AssetResult<PathBuf> {
    if !cfg.enabled {
        return Err(AssetError::invalid_argument(
            "CDN fetch is disabled by default (03 §4.1); explicitly enable CDN access first",
        ));
    }
    let clean_hash = asset_hash.trim().to_ascii_lowercase();
    if !(16..=64).contains(&clean_hash.len())
        || !clean_hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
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
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = cat_dir.join(format!(
        "catalog_{clean_hash}.bin.part.{}.{seq}",
        std::process::id()
    ));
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
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    let started = Instant::now();
    let copy_res: AssetResult<()> = (|| {
        loop {
            if let Some(c) = cancel {
                if c.load(Ordering::Relaxed) {
                    return Err(AssetError::cancelled("historical catalog fetch cancelled"));
                }
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            total += n as u64;
            if cfg.max_total_bytes > 0 && total > cfg.max_total_bytes {
                return Err(AssetError::integrity(format!(
                    "historical catalog exceeded max_total_bytes ({})",
                    cfg.max_total_bytes
                )));
            }
            if cfg.max_bytes_per_sec > 0 {
                let expected =
                    Duration::from_secs_f64(total as f64 / cfg.max_bytes_per_sec as f64);
                let elapsed = started.elapsed();
                if expected > elapsed {
                    sleep_cancellable(expected - elapsed, cancel)?;
                }
            }
        }
        out.flush()?;
        Ok(())
    })();
    drop(out);
    if let Err(e) = copy_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    // Validate binary catalog header before committing
    let bytes = fs::read(&tmp)?;
    if let Err(e) = hbr_catalog::Catalog::read_bytes(&bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(AssetError::integrity(format!(
            "downloaded catalog failed validation: {}",
            e.message
        )));
    }
    replace_file_safely(&tmp, &dst)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use hbr_asset_types::DEFAULT_GLOBAL_CDN_BASE;

    #[test]
    fn cdn_urls_match_design_03_format_without_double_prefix() {
        assert_eq!(
            bundle_cdn_url(DEFAULT_GLOBAL_CDN_BASE, "6.13.5", "abcd1234.bundle"),
            "https://heaven-burns-red-assets-ap.akamaized.net/prod/assets/6.13.5/StandaloneWindows64/abcd1234.bundle"
        );
        assert_eq!(
            catalog_cdn_url(DEFAULT_GLOBAL_CDN_BASE, "6.13.5", "086142bc", "bin"),
            "https://heaven-burns-red-assets-ap.akamaized.net/prod/assets/6.13.5/StandaloneWindows64/catalog_086142bc.bin"
        );
    }
}
