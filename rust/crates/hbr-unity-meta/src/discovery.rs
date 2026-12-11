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

/// Return `%USERPROFILE%/AppData/LocalLow` on Windows when present.
pub fn default_windows_locallow_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let profile = std::env::var_os("USERPROFILE")?;
        let p = PathBuf::from(profile).join("AppData").join("LocalLow");
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

/// Return `<LocalLow>/Unity/wfs_HeavenBurnsRed` when present, honoring an optional
/// `locallow_override` for deterministic testing.
pub fn default_windows_unity_cache_dir(locallow_override: Option<&Path>) -> Option<PathBuf> {
    let locallow = match locallow_override {
        Some(p) => p.to_path_buf(),
        None => default_windows_locallow_root()?,
    };
    let cand = locallow.join("Unity").join("wfs_HeavenBurnsRed");
    if cand.is_dir() {
        Some(cand)
    } else {
        None
    }
}

fn should_skip_cache_dir(path: &Path) -> bool {
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("Temp"))
    {
        return true;
    }
    path.join("__lock").exists()
}

/// Discover `StandaloneWindows64/*.bundle` and `<cache>/<name>/<hash>/__data` bundles
/// using explicit `root` and `extra_cache_dirs` (without auto-probing Windows LocalLow).
pub fn discover_bundles(root: &Path, extra_cache_dirs: &[PathBuf]) -> Vec<PathBuf> {
    discover_bundles_with_options(root, extra_cache_dirs, false, None)
}

/// Discover `StandaloneWindows64/*.bundle` and `<cache>/<name>/<hash>/__data` bundles,
/// skipping Unity `Temp` staging folders and any directory containing `__lock`.
/// When `auto_detect_windows` is `true` (or `locallow_override` is provided), also
/// discovers Unity's Windows LocalLow download cache (`Unity/wfs_HeavenBurnsRed`).
pub fn discover_bundles_with_options(
    root: &Path,
    extra_cache_dirs: &[PathBuf],
    auto_detect_windows: bool,
    locallow_override: Option<&Path>,
) -> Vec<PathBuf> {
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
        if !cache_dirs.contains(&bili) {
            cache_dirs.push(bili);
        }
    }
    if auto_detect_windows || locallow_override.is_some() {
        if let Some(win_cache) = default_windows_unity_cache_dir(locallow_override) {
            if !cache_dirs.contains(&win_cache) {
                cache_dirs.push(win_cache);
            }
        }
    }

    for cdir in cache_dirs {
        if !cdir.is_dir() || should_skip_cache_dir(&cdir) {
            continue;
        }
        let Ok(level1) = fs::read_dir(&cdir) else {
            continue;
        };
        for e1 in level1.flatten() {
            let p1 = e1.path();
            if !p1.is_dir() || should_skip_cache_dir(&p1) {
                continue;
            }
            let Ok(level2) = fs::read_dir(&p1) else {
                continue;
            };
            for e2 in level2.flatten() {
                let p2 = e2.path();
                if !p2.is_dir() || should_skip_cache_dir(&p2) {
                    continue;
                }
                let data = p2.join("__data");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_temp_and_lock_dirs_and_supports_locallow_cache() {
        let base = std::env::temp_dir().join(format!("hbr_disc_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("game");
        let cache = base.join("AssetBundleCache");
        let locallow = base.join("LocalLow");

        // Good cache bundle
        let good = cache.join("bundleA").join("hash1");
        fs::create_dir_all(&good).unwrap();
        fs::write(good.join("__data"), b"ok").unwrap();

        // Temp staging dir -> MUST be skipped
        let temp_dir = cache.join("Temp").join("hash2");
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("__data"), b"tmp").unwrap();

        // Locked hash dir -> MUST be skipped
        let locked_hash = cache.join("bundleB").join("hash3");
        fs::create_dir_all(&locked_hash).unwrap();
        fs::write(locked_hash.join("__data"), b"locked").unwrap();
        fs::write(locked_hash.join("__lock"), b"").unwrap();

        // Locked bundle-name dir -> MUST be skipped
        let locked_parent = cache.join("bundleC");
        let locked_child = locked_parent.join("hash4");
        fs::create_dir_all(&locked_child).unwrap();
        fs::write(locked_parent.join("__lock"), b"").unwrap();
        fs::write(locked_child.join("__data"), b"locked_parent").unwrap();

        // Windows LocalLow Unity cache bundle
        let win_good = locallow
            .join("Unity")
            .join("wfs_HeavenBurnsRed")
            .join("bundleW")
            .join("hash5");
        fs::create_dir_all(&win_good).unwrap();
        fs::write(win_good.join("__data"), b"win_ok").unwrap();

        fs::create_dir_all(&root).unwrap();

        // Without locallow override / auto_detect_windows: only `good` found
        let found_no_win = discover_bundles(&root, &[]);
        assert_eq!(found_no_win, vec![good.join("__data")]);

        // With locallow override: both `good` and `win_good` found, Temp & __lock skipped
        let found_with_win = discover_bundles_with_options(&root, &[], true, Some(&locallow));
        assert_eq!(found_with_win.len(), 2);
        assert!(found_with_win.contains(&good.join("__data")));
        assert!(found_with_win.contains(&win_good.join("__data")));

        let _ = fs::remove_dir_all(&base);
    }
}
