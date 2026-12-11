//! On-disk bundle discovery mirroring hbrip's Python discovery rules.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Walk up from `start` looking for a bilibili `AssetBundleCache` directory.
pub fn find_asset_bundle_cache(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        let cand = dir.join("AssetBundleCache");
        if cand.is_dir() {
            return Some(cand);
        }
        cur = dir.parent();
    }
    None
}

/// Discover `StandaloneWindows64/*.bundle` and `<cache>/<name>/<hash>/__data` bundles.
pub fn discover_bundles(root: &Path, extra_cache_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();

    let standalone_cands = [
        root.to_path_buf(),
        root.join("StandaloneWindows64"),
        root.join("HeavenBurnsRed_Data")
            .join("StreamingAssets")
            .join("aa")
            .join("StandaloneWindows64"),
    ];
    for dir in standalone_cands {
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("bundle") && path.is_file() {
                    seen.insert(path);
                }
            }
        }
    }

    let mut cache_dirs: Vec<PathBuf> = extra_cache_dirs.to_vec();
    if let Some(bili) = find_asset_bundle_cache(root) {
        cache_dirs.push(bili);
    }

    for cdir in cache_dirs {
        let Ok(level1) = fs::read_dir(&cdir) else {
            continue;
        };
        for e1 in level1.flatten() {
            let p1 = e1.path();
            if !p1.is_dir() {
                continue;
            }
            let Ok(level2) = fs::read_dir(&p1) else {
                continue;
            };
            for e2 in level2.flatten() {
                let data = e2.path().join("__data");
                if data.is_file() {
                    seen.insert(data);
                }
            }
        }
    }

    seen.into_iter().collect()
}

/// Stable bundle identifier matching Python `discovery.bundle_id`.
pub fn bundle_id(path: &Path) -> String {
    if path.file_name().and_then(|n| n.to_str()) == Some("__data") {
        let mut comps = path.components().rev();
        let _data = comps.next();
        if let (Some(hash_dir), Some(name_dir)) = (comps.next(), comps.next()) {
            return format!(
                "{}/{}",
                name_dir.as_os_str().to_string_lossy(),
                hash_dir.as_os_str().to_string_lossy()
            );
        }
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}
