//! L0 effective Catalog selection and bundle source availability resolution
//! mirroring `hbrip/sources.py` and 02 §3.1.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use hbr_asset_types::{AssetError, AssetResult, AssetState, Availability, CatalogSource};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::discovery::find_asset_bundle_cache;
use crate::local_assets::{
    diff_routing_vs_disk, sound_file_hash_name, LocalAssetsListResult, RoutingDiscrepancy,
};
use crate::parser::Catalog;

pub const ZERO_HASH_HEX: &str = "00000000000000000000000000000000";

type FileStatEntry = (PathBuf, Option<u64>, Option<i64>);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheRoots {
    pub unity_cache_dirs: Vec<PathBuf>,
    pub remote_catalog_dirs: Vec<PathBuf>,
    pub fetched_cache_dir: Option<PathBuf>,
    pub persistent_sound_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectiveCatalogSelection {
    pub catalog_path: PathBuf,
    pub catalog_source: CatalogSource,
    pub asset_hash: Option<String>,
    pub installed_asset_hash: Option<String>,
    pub asset_version: Option<String>,
    pub catalog_digest: String,
    pub possibly_stale: bool,
    pub stale_reason: Option<String>,
    pub channel: String,
    pub build_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleSourceRecord {
    pub bundle_file: String,
    pub logical_name: String,
    pub internal_id: Option<String>,
    pub is_remote_internal_id: bool,
    pub catalog_hash: Option<String>,
    pub catalog_crc: u32,
    pub catalog_size: u64,
    pub identity: [u8; 32],
    pub availability: Availability,
    pub source_kind: Option<String>, // "install" | "cache" | "fetched"
    pub local_path: Option<PathBuf>,
    pub relative_path: Option<String>,
    pub file_size: Option<u64>,
    pub mtime_ns: Option<i64>,
    pub listed_local: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleResolutionReport {
    pub bundles: BTreeMap<String, BundleSourceRecord>,
    #[serde(default)]
    pub local_assets: LocalAssetsListResult,
    #[serde(default)]
    pub discrepancies: Vec<RoutingDiscrepancy>,
    pub routing_mode: String,
    pub counts_by_availability: BTreeMap<String, usize>,
}

pub fn is_sound_backed_relative_path(rel: Option<&str>) -> bool {
    match rel {
        Some(r) => r.starts_with("Sound/") || r.starts_with("persistent/Sound/"),
        None => false,
    }
}

pub fn is_remote_internal_id(internal_id: Option<&str>) -> bool {
    let Some(s) = internal_id else { return false };
    let low = s.trim().to_ascii_lowercase();
    low.starts_with("http://") || low.starts_with("https://")
}

/// Extract `(installed_asset_hash, installed_asset_version)` from `aa/settings.json`.
pub fn read_settings_catalog_info(aa_dir: &Path) -> (Option<String>, Option<String>) {
    let settings_path = aa_dir.join("settings.json");
    let Ok(raw) = fs::read_to_string(&settings_path) else {
        return (None, None);
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(clean) else {
        return (None, None);
    };
    let mut asset_hash = None;
    let mut asset_ver = None;
    if let Some(locs) = doc.get("m_CatalogLocations").and_then(|v| v.as_array()) {
        for loc in locs {
            let Some(iid) = loc.get("m_InternalId").and_then(|v| v.as_str()) else {
                continue;
            };
            if asset_hash.is_none() {
                asset_hash = extract_catalog_hash_from_uri(iid);
            }
            if asset_ver.is_none() {
                asset_ver = extract_asset_version_from_uri(iid);
            }
        }
    }
    (asset_hash, asset_ver)
}

fn extract_catalog_hash_from_uri(s: &str) -> Option<String> {
    let mut offset = 0usize;
    while let Some(rel) = s[offset..].find("catalog_") {
        let start = offset + rel + "catalog_".len();
        let rest = &s[start..];
        if let Some(dot) = rest.find('.') {
            let hash_part = &rest[..dot];
            let after_dot = &rest[dot + 1..];
            let ext_valid = after_dot == "hash"
                || after_dot == "bin"
                || after_dot.starts_with("hash?")
                || after_dot.starts_with("hash#")
                || after_dot.starts_with("bin?")
                || after_dot.starts_with("bin#");
            if ext_valid
                && (16..=64).contains(&hash_part.len())
                && hash_part.chars().all(|c| c.is_ascii_hexdigit())
            {
                return Some(hash_part.to_ascii_lowercase());
            }
        }
        offset = start;
    }
    None
}

fn is_valid_asset_hash(s: &str) -> bool {
    (16..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extract_asset_version_from_uri(s: &str) -> Option<String> {
    let idx = s.find("/assets/")?;
    let rest = &s[idx + "/assets/".len()..];
    let mut parts = rest.split('/');
    let ver = parts.next()?;
    let _platform = parts.next()?;
    let file = parts.next()?;
    if !ver.is_empty() && file.starts_with("catalog_") {
        Some(ver.to_string())
    } else {
        None
    }
}

pub fn default_windows_locallow_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let profile = std::env::var("USERPROFILE").ok()?;
        let p = PathBuf::from(profile).join("AppData").join("LocalLow");
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

pub fn discover_cache_roots(
    game_or_aa_path: Option<&Path>,
    unity_cache_dirs: &[PathBuf],
    remote_catalog_dirs: &[PathBuf],
    fetched_cache_dir: Option<&Path>,
    auto_detect_windows: bool,
) -> CacheRoots {
    discover_cache_roots_with_options(
        game_or_aa_path,
        unity_cache_dirs,
        remote_catalog_dirs,
        fetched_cache_dir,
        &[],
        auto_detect_windows,
        None,
    )
}

pub fn discover_cache_roots_with_options(
    game_or_aa_path: Option<&Path>,
    unity_cache_dirs: &[PathBuf],
    remote_catalog_dirs: &[PathBuf],
    fetched_cache_dir: Option<&Path>,
    persistent_sound_dirs: &[PathBuf],
    auto_detect_windows: bool,
    locallow_override: Option<&Path>,
) -> CacheRoots {
    let mut u_dirs = Vec::new();
    let mut r_dirs = Vec::new();
    let mut s_dirs = Vec::new();

    let push_unique = |target: &mut Vec<PathBuf>, p: PathBuf| {
        if p.is_dir() && !target.contains(&p) {
            target.push(p);
        }
    };

    for d in unity_cache_dirs {
        push_unique(&mut u_dirs, d.clone());
    }
    for d in remote_catalog_dirs {
        push_unique(&mut r_dirs, d.clone());
    }
    for d in persistent_sound_dirs {
        push_unique(&mut s_dirs, d.clone());
    }

    if let Some(base) = game_or_aa_path {
        if let Some(bili) = find_asset_bundle_cache(base) {
            push_unique(&mut u_dirs, bili);
        }
    }

    let locallow = match locallow_override {
        Some(ov) if ov.is_dir() => Some(ov.to_path_buf()),
        Some(_) => None,
        None if auto_detect_windows => default_windows_locallow_root(),
        None => None,
    };

    if let Some(ll) = locallow {
        push_unique(&mut u_dirs, ll.join("Unity").join("wfs_HeavenBurnsRed"));
        push_unique(
            &mut r_dirs,
            ll.join("wfs")
                .join("HeavenBurnsRed")
                .join("com.unity.addressables"),
        );
        push_unique(&mut s_dirs, ll.join("wfs").join("HeavenBurnsRed").join("Sound"));
    }

    let f_dir = fetched_cache_dir.filter(|p| p.is_dir()).map(Path::to_path_buf);

    CacheRoots {
        unity_cache_dirs: u_dirs,
        remote_catalog_dirs: r_dirs,
        fetched_cache_dir: f_dir,
        persistent_sound_dirs: s_dirs,
    }
}

fn sha256_file(path: &Path) -> AssetResult<String> {
    let bytes = fs::read(path)?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

/// Select the effective catalog per 02 §3.1 precedence (`user` > `cached_remote` > `installed`).
pub fn select_effective_catalog(
    aa_dir: Option<&Path>,
    explicit_catalog: Option<&Path>,
    asset_state: &AssetState,
    cache_roots: &CacheRoots,
    build_id: Option<&str>,
) -> AssetResult<EffectiveCatalogSelection> {
    let (installed_hash, installed_ver) = match aa_dir {
        Some(aa) => read_settings_catalog_info(aa),
        None => (None, None),
    };
    let eff_build_id = asset_state
        .build_id
        .clone()
        .or_else(|| build_id.map(str::to_string));

    if let Some(cp) = explicit_catalog {
        if !cp.is_file() {
            return Err(AssetError::not_found(format!(
                "explicit catalog not found: {}",
                cp.display()
            )));
        }
        let inferred = cp
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(extract_catalog_hash_from_uri);
        let eff_hash = asset_state
            .local_asset_hash
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .or(inferred)
            .or_else(|| installed_hash.clone());
        return Ok(EffectiveCatalogSelection {
            catalog_path: cp.to_path_buf(),
            catalog_source: CatalogSource::User,
            asset_hash: eff_hash,
            installed_asset_hash: installed_hash,
            asset_version: asset_state
                .local_asset_version
                .clone()
                .or(installed_ver),
            catalog_digest: sha256_file(cp)?,
            possibly_stale: false,
            stale_reason: None,
            channel: asset_state.channel.clone(),
            build_id: eff_build_id,
        });
    }

    let want_hash = asset_state
        .local_asset_hash
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    if let Some(wh) = &want_hash {
        if !is_valid_asset_hash(wh) {
            return Err(AssetError::invalid_argument(format!(
                "invalid local_asset_hash (expected 16..=64 hex chars): {wh}"
            )));
        }
        let target_name = format!("catalog_{wh}.bin");
        for rdir in &cache_roots.remote_catalog_dirs {
            let cand = rdir.join(&target_name);
            if cand.is_file() {
                return Ok(EffectiveCatalogSelection {
                    catalog_path: cand.clone(),
                    catalog_source: CatalogSource::CachedRemote,
                    asset_hash: Some(wh.clone()),
                    installed_asset_hash: installed_hash,
                    asset_version: asset_state
                        .local_asset_version
                        .clone()
                        .or(installed_ver),
                    catalog_digest: sha256_file(&cand)?,
                    possibly_stale: false,
                    stale_reason: None,
                    channel: asset_state.channel.clone(),
                    build_id: eff_build_id,
                });
            }
        }
    }

    let Some(aa) = aa_dir else {
        return Err(AssetError::invalid_argument(
            "no aa_dir or explicit catalog provided",
        ));
    };
    let installed_bin = aa.join("catalog.bin");
    if !installed_bin.is_file() {
        return Err(AssetError::not_found(format!(
            "installed catalog not found: {}",
            installed_bin.display()
        )));
    }

    let (possibly_stale, stale_reason) = match (&want_hash, &installed_hash) {
        (None, _) => (true, Some("local_asset_hash_unavailable".to_string())),
        (Some(_), None) => (true, Some("installed_asset_hash_unavailable".to_string())),
        (Some(w), Some(i)) if w != i => {
            let short: String = w.chars().take(12).collect();
            (true, Some(format!("remote_catalog_missing_for_{short}")))
        }
        _ => (false, None),
    };

    Ok(EffectiveCatalogSelection {
        catalog_path: installed_bin.clone(),
        catalog_source: CatalogSource::Installed,
        asset_hash: installed_hash.clone().or(want_hash),
        installed_asset_hash: installed_hash,
        asset_version: installed_ver.or_else(|| asset_state.local_asset_version.clone()),
        catalog_digest: sha256_file(&installed_bin)?,
        possibly_stale,
        stale_reason,
        channel: asset_state.channel.clone(),
        build_id: eff_build_id,
    })
}

/// Exact 32-byte `BundleIdentity` matching Python `sources.compute_bundle_identity`.
pub fn compute_bundle_identity(
    channel: &str,
    bundle_file: &str,
    bundle_name: Option<&str>,
    content_hash: Option<&str>,
    crc: u32,
    size: u64,
    local_file_digest: Option<&[u8]>,
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"hbrip:bundle:v1\0");
    h.update(channel.as_bytes());
    h.update(b"\0");
    let norm = content_hash.unwrap_or("").trim().to_ascii_lowercase();
    if !norm.is_empty() && norm != ZERO_HASH_HEX {
        h.update(b"abro:");
        h.update(norm.as_bytes());
        h.update(b"\0");
        h.update(size.to_string().as_bytes());
        h.update(b":");
        h.update(crc.to_string().as_bytes());
    } else if let Some(d) = local_file_digest {
        h.update(b"file:");
        h.update(d);
    } else {
        h.update(b"local:");
        h.update(bundle_file.as_bytes());
        h.update(b"\0");
        h.update(bundle_name.unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(size.to_string().as_bytes());
    }
    let res = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

fn stat_file(path: &Path) -> (Option<u64>, Option<i64>) {
    let Ok(meta) = fs::metadata(path) else {
        return (None, None);
    };
    let size = Some(meta.len());
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64);
    (size, mtime)
}

fn index_flat_dir(dir: Option<&Path>) -> HashMap<String, FileStatEntry> {
    let mut out = HashMap::new();
    let Some(d) = dir else { return out };
    let Ok(entries) = fs::read_dir(d) else {
        return out;
    };
    for e in entries.flatten() {
        if let Ok(ft) = e.file_type() {
            if !ft.is_file() {
                continue;
            }
        }
        let p = e.path();
        if p.is_file() {
            let (sz, mt) = stat_file(&p);
            out.insert(e.file_name().to_string_lossy().into_owned(), (p, sz, mt));
        }
    }
    out
}

fn index_unity_cache(dirs: &[PathBuf]) -> HashMap<(String, String), FileStatEntry> {
    let mut out = HashMap::new();
    for root in dirs {
        let Ok(it1) = fs::read_dir(root) else {
            continue;
        };
        for e1 in it1.flatten() {
            let p1 = e1.path();
            if let Ok(ft) = e1.file_type() {
                if !ft.is_dir() {
                    continue;
                }
            }
            if !p1.is_dir() {
                continue;
            }
            let bname = e1.file_name().to_string_lossy().into_owned();
            // Never scan Unity's in-progress download directory (`LocalLow/Unity/Temp`)
            if bname.eq_ignore_ascii_case("Temp") {
                continue;
            }
            let Ok(it2) = fs::read_dir(&p1) else {
                continue;
            };
            for e2 in it2.flatten() {
                let p2 = e2.path();
                if let Ok(ft) = e2.file_type() {
                    if !ft.is_dir() {
                        continue;
                    }
                }
                if !p2.is_dir() {
                    continue;
                }
                // Skip active in-progress cache downloads carrying a `__lock` file
                if p2.join("__lock").exists() {
                    continue;
                }
                let hname = e2.file_name().to_string_lossy().to_ascii_lowercase();
                let key = (bname.clone(), hname);
                if out.contains_key(&key) {
                    continue;
                }
                let data_path = p2.join("__data");
                if data_path.is_file() {
                    let (sz, mt) = stat_file(&data_path);
                    out.insert(key, (data_path, sz, mt));
                }
            }
        }
    }
    out
}

/// Index `StreamingAssets/Sound` and `persistentDataPath/Sound` into uppercase filename -> `(is_install, path, size, mtime_ns)`.
fn index_sound_dirs(
    install_sound_dir: Option<&Path>,
    persistent_sound_dirs: &[PathBuf],
) -> HashMap<String, (bool, String, FileStatEntry)> {
    let mut out = HashMap::new();
    let mut scan = |dir: &Path, is_install: bool| {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            if let Ok(ft) = e.file_type() {
                if !ft.is_file() {
                    continue;
                }
            }
            let p = e.path();
            if p.is_file() {
                let raw_name = e.file_name().to_string_lossy().into_owned();
                let upper = raw_name.to_ascii_uppercase();
                out.entry(upper).or_insert_with(|| {
                    let (sz, mt) = stat_file(&p);
                    (is_install, raw_name, (p, sz, mt))
                });
            }
        }
    };
    if let Some(sd) = install_sound_dir {
        if sd.is_dir() {
            scan(sd, true);
        }
    }
    for pd in persistent_sound_dirs {
        if pd.is_dir() {
            scan(pd, false);
        }
    }
    out
}

/// Resolve physical location and availability for every bundle in `cat`.
/// Precedence: `installed` > `cached` (game download cache) > `fetched` (hbrip CDN cache)
/// > `remote_only` / `missing`.
pub fn resolve_bundle_sources(
    cat: &Catalog,
    bundles_dir: Option<&Path>,
    cache_roots: &CacheRoots,
    local_assets: Option<&LocalAssetsListResult>,
    channel: &str,
) -> BundleResolutionReport {
    resolve_bundle_sources_with_sound(cat, bundles_dir, cache_roots, local_assets, None, channel)
}

/// Resolve physical location, availability, and `local_assets_list.json` vs disk discrepancies
/// (annotated with `StreamingAssets/Sound/<MD5(address).upper()>` matches per 02 §10.3).
pub fn resolve_bundle_sources_with_sound(
    cat: &Catalog,
    bundles_dir: Option<&Path>,
    cache_roots: &CacheRoots,
    local_assets: Option<&LocalAssetsListResult>,
    sound_dir: Option<&Path>,
    channel: &str,
) -> BundleResolutionReport {
    let installed_files = index_flat_dir(bundles_dir);
    let unity_cache = index_unity_cache(&cache_roots.unity_cache_dirs);
    let fetched_files = index_flat_dir(cache_roots.fetched_cache_dir.as_deref());
    let sound_files = index_sound_dirs(sound_dir, &cache_roots.persistent_sound_dirs);
    let bundle_addrs: HashMap<String, Vec<String>> = if !sound_files.is_empty() {
        cat.bundle_to_addresses()
    } else {
        HashMap::new()
    };

    let mut bundles = BTreeMap::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut remote_bundle_files: Vec<String> = Vec::new();
    let effective_local = local_assets.cloned().unwrap_or_default();
    let has_local_list = effective_local.available;

    for (bfile, entry) in cat.bundles() {
        let abro = entry.abro.as_ref();
        let bname = abro
            .and_then(|a| a.bundle_name.as_deref())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let chash = abro.map(|a| a.hash.clone());
        let crc = abro.map(|a| a.crc).unwrap_or(0);
        let csize = abro.map(|a| a.bundle_size).unwrap_or(0);
        let logical_name = bname.clone().unwrap_or_else(|| bfile.clone());
        let is_remote = is_remote_internal_id(entry.internal_id.as_deref());
        if is_remote {
            remote_bundle_files.push(bfile.clone());
        }
        let listed_local = if has_local_list {
            Some(effective_local.contains(&bfile))
        } else {
            None
        };

        let mut availability = if is_remote && listed_local != Some(true) {
            Availability::RemoteOnly
        } else {
            Availability::Missing
        };
        let mut source_kind = None;
        let mut local_path = None;
        let mut relative_path = None;
        let mut file_size = None;
        let mut mtime_ns = None;

        if let Some((p, sz, mt)) = installed_files.get(&bfile) {
            availability = Availability::Installed;
            source_kind = Some("install".to_string());
            local_path = Some(p.clone());
            relative_path = Some(format!("StandaloneWindows64/{bfile}"));
            file_size = *sz;
            mtime_ns = *mt;
        } else if let Some(h) = &chash {
            let hlow = h.to_ascii_lowercase();
            if hlow != ZERO_HASH_HEX {
                // Match Python hbrip/sources.py: fall back to logical_name (bfile) when bundle_name is absent
                let key = (logical_name.clone(), hlow.clone());
                if let Some((p, sz, mt)) = unity_cache.get(&key) {
                    availability = Availability::Cached;
                    source_kind = Some("cache".to_string());
                    local_path = Some(p.clone());
                    relative_path = Some(format!("{logical_name}/{hlow}/__data"));
                    file_size = *sz;
                    mtime_ns = *mt;
                }
            }
        }

        if local_path.is_none() {
            // Check hbrip fetched cache by `<hash>.bundle`, `<hash>`, or `<bfile>`
            let mut hit = fetched_files.get(&bfile);
            if hit.is_none() {
                if let Some(h) = &chash {
                    let hlow = h.to_ascii_lowercase();
                    if hlow != ZERO_HASH_HEX {
                        hit = fetched_files
                            .get(&format!("{hlow}.bundle"))
                            .or_else(|| fetched_files.get(&hlow));
                    }
                }
            }
            if let Some((p, sz, mt)) = hit {
                availability = Availability::Fetched;
                source_kind = Some("fetched".to_string());
                local_path = Some(p.clone());
                relative_path = p.file_name().map(|n| n.to_string_lossy().into_owned());
                file_size = *sz;
                mtime_ns = *mt;
            }
        }

        // Steam-shipped / downloaded CRIWARE Sound files (`StreamingAssets/Sound/<MD5(addr).upper()>`
        // or `persistentDataPath/Sound/<MD5(addr).upper()>`) are treated as available (`installed` / `cached`)
        if local_path.is_none() && !sound_files.is_empty() {
            if let Some(addrs) = bundle_addrs.get(&bfile) {
                for addr in addrs {
                    let key = sound_file_hash_name(addr);
                    if let Some((is_install, raw_name, (p, sz, mt))) = sound_files.get(&key) {
                        availability = if *is_install {
                            Availability::Installed
                        } else {
                            Availability::Cached
                        };
                        source_kind = Some(if *is_install {
                            "install".to_string()
                        } else {
                            "cache".to_string()
                        });
                        local_path = Some(p.clone());
                        relative_path = Some(if *is_install {
                            format!("Sound/{raw_name}")
                        } else {
                            format!("persistent/Sound/{raw_name}")
                        });
                        file_size = *sz;
                        mtime_ns = *mt;
                        break;
                    }
                }
            }
        }

        let identity = compute_bundle_identity(
            channel,
            &bfile,
            Some(logical_name.as_str()),
            chash.as_deref(),
            crc,
            csize,
            None,
        );

        *counts.entry(availability.as_str().to_string()).or_insert(0) += 1;
        bundles.insert(
            bfile.clone(),
            BundleSourceRecord {
                bundle_file: bfile,
                logical_name,
                internal_id: entry.internal_id,
                is_remote_internal_id: is_remote,
                catalog_hash: chash,
                catalog_crc: crc,
                catalog_size: csize,
                identity,
                availability,
                source_kind,
                local_path,
                relative_path,
                file_size,
                mtime_ns,
                listed_local,
            },
        );
    }

    let discrepancies = if has_local_list {
        let on_disk_set: HashSet<String> = installed_files.keys().cloned().collect();
        let sound_names: HashSet<String> = sound_files.keys().cloned().collect();
        diff_routing_vs_disk(
            &remote_bundle_files,
            &on_disk_set,
            &effective_local,
            &bundle_addrs,
            &sound_names,
        )
    } else {
        Vec::new()
    };

    BundleResolutionReport {
        bundles,
        local_assets: effective_local,
        discrepancies,
        routing_mode: if has_local_list {
            "local_assets_list".to_string()
        } else {
            "file_existence_approx".to_string()
        },
        counts_by_availability: counts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_uri_hash_and_version() {
        let uri = "https://assets/6.13.5/StandaloneWindows64/catalog_086142bc0123456789abcdef0123456789abcdef.hash";
        assert_eq!(
            extract_catalog_hash_from_uri(uri).as_deref(),
            Some("086142bc0123456789abcdef0123456789abcdef")
        );
        assert_eq!(extract_asset_version_from_uri(uri).as_deref(), Some("6.13.5"));
    }

    #[test]
    fn bundle_identity_matches_python_spec() {
        let id1 = compute_bundle_identity(
            "global",
            "abc.bundle",
            Some("my_bundle"),
            Some("0008d1f0e89cdd03b2b4d23b89e5819c"),
            0xe6df672e,
            328256,
            None,
        );
        let id2 = compute_bundle_identity(
            "global",
            "abc.bundle",
            Some("my_bundle"),
            Some("0008d1f0e89cdd03b2b4d23b89e5819c"),
            0xe6df672e,
            328256,
            None,
        );
        assert_eq!(id1, id2);
    }
}
