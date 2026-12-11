//! Installation discovery, Steam library/ACF lookup, and explicit opt-in
//! Windows Unity PlayerPrefs reading.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use hbr_asset_types::{AssetState, DiscoveredInstallation};
use sha2::{Digest, Sha256};

use crate::sources::read_settings_catalog_info;

const MAX_PARENTS: usize = 5;

/// Normalize an installation path string identically to Python `index_db.normalize_installation_path`.
pub fn normalize_installation_path(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| {
        // Strip Windows verbatim prefix / detect Windows drive letter BEFORE checking
        // `Path::is_absolute()` so Linux/macOS callers never prepend POSIX `cwd` to verbatim or drive-letter paths.
        let raw_s = path.to_string_lossy().replace('\\', "/");
        let low_p = raw_s.to_ascii_lowercase();
        let stripped = if low_p.starts_with("//?/unc/") {
            format!("//{}", &raw_s[8..])
        } else if low_p.starts_with("//?/") || low_p.starts_with("//./") {
            raw_s[4..].to_string()
        } else {
            raw_s
        };
        let b = stripped.as_bytes();
        let looks_win_abs = b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && b[2] == b'/';
        let looks_abs = stripped.starts_with('/') || looks_win_abs || path.is_absolute();
        let abs = if looks_abs {
            PathBuf::from(&stripped)
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&stripped))
                .unwrap_or_else(|_| PathBuf::from(&stripped))
        };
        lexical_normalize(&abs)
    });
    let mut s = resolved.to_string_lossy().replace('\\', "/");
    let low_prefix = s.to_ascii_lowercase();
    if low_prefix.starts_with("//?/unc/") {
        s = format!("//{}", &s[8..]);
    } else if low_prefix.starts_with("//?/") || low_prefix.starts_with("//./") {
        s = s[4..].to_string();
    }
    // Collapse duplicate internal slashes (preserving leading UNC `//`)
    let unc = s.starts_with("//");
    let mut collapsed = String::with_capacity(s.len());
    if unc {
        collapsed.push_str("//");
    }
    let mut prev_slash = false;
    for ch in s[if unc { 2 } else { 0 }..].chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    s = collapsed;

    let bytes = s.as_bytes();
    let is_drive_root = bytes.len() == 3 && bytes[1] == b':' && bytes[2] == b'/';
    if s.len() > 1 && !is_drive_root {
        while s.len() > 1 && s.ends_with('/') {
            let b = s.as_bytes();
            if b.len() == 3 && b[1] == b':' && b[2] == b'/' {
                break;
            }
            s.pop();
        }
    }
    s.to_lowercase()
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Stable deterministic installation ID matching Python `index_db.stable_installation_id`.
pub fn stable_installation_id(path: &Path) -> String {
    let norm = normalize_installation_path(path);
    let mut h = Sha256::new();
    h.update(norm.as_bytes());
    let hex = format!("{:x}", h.finalize());
    hex[..16].to_string()
}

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

/// Walk up at most 5 parents looking for `HeavenBurnsRed_Data/StreamingAssets/aa`.
pub fn find_game_from_start(start: Option<&Path>) -> Option<PathBuf> {
    let mut cur = match start {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir().ok()?,
    };
    for _ in 0..=MAX_PARENTS {
        let aa = cur
            .join("HeavenBurnsRed_Data")
            .join("StreamingAssets")
            .join("aa");
        if aa.is_dir() {
            return Some(cur);
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

/// Inspect a candidate game directory and return installation metadata if valid.
pub fn inspect_installation(game_root: &Path, channel: &str) -> Option<DiscoveredInstallation> {
    let data = game_root.join("HeavenBurnsRed_Data");
    let aa = data.join("StreamingAssets").join("aa");
    if !aa.is_dir() {
        return None;
    }
    let sound = data.join("StreamingAssets").join("Sound");
    let sound_dir = if sound.is_dir() {
        Some(sound.to_string_lossy().into_owned())
    } else {
        None
    };
    let (installed_asset_hash, installed_asset_version) = read_settings_catalog_info(&aa);
    let build_id = read_steam_build_id(game_root);
    let complete = aa.join("catalog.bin").is_file() && aa.join("StandaloneWindows64").is_dir();

    Some(DiscoveredInstallation {
        installation_id: stable_installation_id(game_root),
        game_root: game_root.to_string_lossy().into_owned(),
        aa_dir: aa.to_string_lossy().into_owned(),
        sound_dir,
        build_id,
        installed_asset_hash,
        installed_asset_version,
        channel: channel.to_string(),
        complete,
    })
}

/// Read Steam `buildid` from sibling `appmanifest_*.acf` when present.
pub fn read_steam_build_id(game_root: &Path) -> Option<String> {
    let root = fs::canonicalize(game_root).unwrap_or_else(|_| game_root.to_path_buf());
    let parent = root.parent()?;
    if !parent
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.eq_ignore_ascii_case("common"))
        .unwrap_or(false)
    {
        return None;
    }
    let steamapps = parent.parent()?;
    let installdir = root.file_name()?.to_str()?.to_lowercase();

    let entries = fs::read_dir(steamapps).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("appmanifest_") || !name_str.ends_with(".acf") {
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path()) else {
            continue;
        };
        if extract_vdf_value(&text, "installdir")
            .map(|v| v.to_lowercase() == installdir)
            .unwrap_or(false)
        {
            if let Some(bid) = extract_vdf_value(&text, "buildid") {
                return Some(bid);
            }
        }
    }
    None
}

fn extract_vdf_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.split('"');
        let _ = parts.next();
        let Some(k) = parts.next() else { continue };
        let _ = parts.next();
        let Some(v) = parts.next() else { continue };
        if k.eq_ignore_ascii_case(key) && !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

fn extract_library_paths_from_vdf(vdf_path: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(vdf_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.split('"');
        let _ = parts.next();
        let Some(k) = parts.next() else { continue };
        let _ = parts.next();
        let Some(v) = parts.next() else { continue };
        if k.eq_ignore_ascii_case("path") {
            let unescaped = v.replace("\\\\", "\\");
            out.push(PathBuf::from(unescaped));
        }
    }
    out
}

/// Discover Heaven Burns Red installations from explicit hints, env var
/// `HBRIP_GAME_DIR`, current working directory ancestors, and Steam libraries.
pub fn discover_installations(hints: &[PathBuf]) -> Vec<DiscoveredInstallation> {
    let mut candidates: BTreeSet<PathBuf> = BTreeSet::new();

    for h in hints {
        if let Some(found) = find_game_from_start(Some(h)) {
            candidates.insert(found);
        } else {
            candidates.insert(h.clone());
        }
    }

    if let Ok(env_dir) = std::env::var("HBRIP_GAME_DIR") {
        if !env_dir.trim().is_empty() {
            candidates.insert(PathBuf::from(env_dir));
        }
    }

    if let Some(cwd_found) = find_game_from_start(None) {
        candidates.insert(cwd_found);
    }

    for steam_root in discover_steam_roots() {
        let vdf = steam_root.join("steamapps").join("libraryfolders.vdf");
        let mut libs = extract_library_paths_from_vdf(&vdf);
        libs.push(steam_root);
        for lib in libs {
            let common = lib.join("steamapps").join("common");
            for folder in ["HeavenBurnsRed", "Heaven Burns Red"] {
                let cand = common.join(folder);
                if cand.is_dir() {
                    candidates.insert(cand);
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for cand in candidates {
        if let Some(inst) = inspect_installation(&cand, "global") {
            if seen_ids.insert(inst.installation_id.clone()) {
                out.push(inst);
            }
        }
    }
    out
}

#[cfg(windows)]
fn discover_steam_roots() -> Vec<PathBuf> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
        KEY_READ, REG_SZ,
    };

    fn read_reg_string(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
        let sub_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
        let val_w: Vec<u16> = value_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(root, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc != 0 {
            return None;
        }
        let mut typ = 0u32;
        let mut len = 0u32;
        let rc2 = unsafe {
            RegQueryValueExW(
                hkey,
                val_w.as_ptr(),
                std::ptr::null_mut(),
                &mut typ,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if rc2 != 0 || typ != REG_SZ || len < 2 {
            unsafe { RegCloseKey(hkey) };
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        let rc3 = unsafe {
            RegQueryValueExW(
                hkey,
                val_w.as_ptr(),
                std::ptr::null_mut(),
                &mut typ,
                buf.as_mut_ptr() as *mut u8,
                &mut len,
            )
        };
        unsafe { RegCloseKey(hkey) };
        if rc3 != 0 {
            return None;
        }
        while buf.last() == Some(&0) {
            buf.pop();
        }
        Some(String::from_utf16_lossy(&buf))
    }

    let mut roots = Vec::new();
    if let Some(p) = read_reg_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath") {
        roots.push(PathBuf::from(p));
    }
    if let Some(p) = read_reg_string(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\WOW6432Node\Valve\Steam",
        "InstallPath",
    ) {
        roots.push(PathBuf::from(p));
    }
    roots
}

#[cfg(not(windows))]
fn discover_steam_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        for rel in [
            ".local/share/Steam",
            ".steam/steam",
            "Library/Application Support/Steam",
        ] {
            let cand = h.join(rel);
            if cand.is_dir() {
                roots.push(cand);
            }
        }
    }
    roots
}

/// Explicit opt-in helper to read Windows Unity PlayerPrefs for `localAssetHash`/`localAssetVersion`.
/// Never called automatically by the index core without explicit opt-in.
#[cfg(windows)]
pub fn read_windows_playerprefs_state(channel: &str) -> AssetState {
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_BINARY,
        REG_SZ,
    };

    let subkey = r"Software\wfs\HeavenBurnsRed";
    let sub_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc != 0 {
        return AssetState {
            channel: channel.to_string(),
            ..Default::default()
        };
    }

    let mut local_asset_hash = None;
    let mut local_asset_version = None;
    let mut local_unity_version = None;

    const MAX_REG_DATA_BYTES: usize = 64 * 1024;
    let mut idx = 0u32;
    'outer: loop {
        let mut name_buf = vec![0u16; 512];
        let mut data_buf = vec![0u8; 4096];
        let mut typ = 0u32;
        let mut name_len: u32;
        let mut data_len: u32;
        let mut read_ok = false;

        loop {
            name_len = name_buf.len() as u32;
            data_len = data_buf.len() as u32;
            let r = unsafe {
                RegEnumValueW(
                    hkey,
                    idx,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    &mut typ,
                    data_buf.as_mut_ptr(),
                    &mut data_len,
                )
            };
            if r == 0 {
                read_ok = true;
                break;
            }
            if r == ERROR_NO_MORE_ITEMS {
                break 'outer;
            }
            if r == ERROR_MORE_DATA {
                let needed = (data_len as usize).max(data_buf.len() * 2);
                if needed > MAX_REG_DATA_BYTES {
                    // Skip huge unrelated PlayerPrefs blobs (e.g. saved JSON) without aborting enumeration!
                    break;
                }
                if (name_len as usize) + 1 >= name_buf.len() && name_buf.len() < 4096 {
                    name_buf.resize(name_buf.len() * 2, 0);
                }
                data_buf.resize(needed, 0);
                continue;
            }
            // Unexpected registry error -> stop enumeration safely
            break 'outer;
        }
        idx += 1;
        if !read_ok {
            continue;
        }
        let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let val = if typ == REG_BINARY {
            let slice = &data_buf[..data_len as usize];
            let trimmed = slice
                .iter()
                .rposition(|&b| b != 0)
                .map(|i| &slice[..=i])
                .unwrap_or(&[]);
            String::from_utf8_lossy(trimmed).trim().to_string()
        } else if typ == REG_SZ {
            let u16s: Vec<u16> = data_buf[..data_len as usize]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&c| c != 0)
                .collect();
            String::from_utf16_lossy(&u16s).trim().to_string()
        } else {
            continue;
        };
        if val.is_empty() {
            continue;
        }
        if name.starts_with("AssetHashManager.localAssetHash_h") {
            local_asset_hash = Some(val);
        } else if name.starts_with("AssetHashManager.localAssetVersion_h") {
            local_asset_version = Some(val);
        } else if name.starts_with("AssetHashManager.localUnityVersion_h") {
            local_unity_version = Some(val);
        }
    }
    unsafe { RegCloseKey(hkey) };

    AssetState {
        local_asset_hash,
        local_asset_version,
        local_unity_version,
        channel: channel.to_string(),
        build_id: None,
    }
}

#[cfg(not(windows))]
pub fn read_windows_playerprefs_state(channel: &str) -> AssetState {
    AssetState {
        channel: channel.to_string(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_installation_id_normalizes_verbatim_and_separators() {
        let dir = std::env::temp_dir().join(format!("hbr_inst_id_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let id_base = stable_installation_id(&dir);

        let with_slash = PathBuf::from(format!("{}/", dir.to_string_lossy()));
        assert_eq!(stable_installation_id(&with_slash), id_base);

        // Simulate Windows verbatim prefix on non-existent synthetic path
        let drive = ['h', ':'].iter().collect::<String>();
        let p_plain = PathBuf::from(format!("{drive}/SteamLibrary/common/HeavenBurnsRed"));
        let sep = std::char::from_u32(92).unwrap().to_string();
        let p_verbatim = PathBuf::from(
            ["", "", "?", &drive, "steamlibrary", "COMMON", "HeavenBurnsRed", ""].join(&sep),
        );
        assert_eq!(
            normalize_installation_path(&p_plain),
            normalize_installation_path(&p_verbatim)
        );
        assert_eq!(
            stable_installation_id(&p_plain),
            stable_installation_id(&p_verbatim)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_vdf_value_parses_real_steam_acf_structure() {
        let acf = r#""AppState"
{
	"appid"		"1973710"
	"Universe"		"1"
	"name"		"Heaven Burns Red"
	"installdir"		"HeavenBurnsRed"
	"buildid"		"26958027"
}
"#;
        assert_eq!(
            extract_vdf_value(acf, "installdir").as_deref(),
            Some("HeavenBurnsRed")
        );
        assert_eq!(
            extract_vdf_value(acf, "buildid").as_deref(),
            Some("26958027")
        );
    }

    #[test]
    fn normalize_installation_path_collapses_dot_segments() {
        let drive = ['h', ':'].iter().collect::<String>();
        let a = PathBuf::from(format!("{drive}/SteamLibrary/steamapps/common/sub/../HeavenBurnsRed//"));
        let b = PathBuf::from(format!("{drive}/SteamLibrary/steamapps/common/HeavenBurnsRed"));
        assert_eq!(
            normalize_installation_path(&a),
            normalize_installation_path(&b)
        );
    }
}
