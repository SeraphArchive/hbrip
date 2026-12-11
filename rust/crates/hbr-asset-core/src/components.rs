//! Offline optional component installer with version, platform, and strict
//! SHA-256 manifest verification (03 §7).

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hbr_asset_types::{AssetError, AssetResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentManifest {
    pub name: String,
    pub version: String,
    pub platform: String,
    #[serde(default)]
    pub entrypoint: Option<String>,
    pub files: BTreeMap<String, String>, // relative_path -> sha256_hex
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentInstallReport {
    pub name: String,
    pub version: String,
    pub installed_dir: String,
    pub verified_files: usize,
}

/// Safely join a relative path under `root`, rejecting `..`, absolute paths, or drive prefixes.
pub fn safe_join_under(root: &Path, rel: &str) -> AssetResult<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(AssetError::invalid_argument(format!(
            "absolute path rejected: {rel}"
        )));
    }
    let mut out = root.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AssetError::invalid_argument(format!(
                    "path traversal rejected: {rel}"
                )));
            }
        }
    }
    Ok(out)
}

fn current_platform_tag() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-arm64"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        "unknown"
    }
}

fn is_valid_component_version(version: &str) -> bool {
    let v = version.trim();
    if v.is_empty() || v.len() > 64 {
        return false;
    }
    let has_digit = v.bytes().any(|b| b.is_ascii_digit());
    let chars_ok = v
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'));
    has_digit && chars_ok
}

fn is_compatible_platform(platform: &str) -> bool {
    let p = platform.trim().to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    if matches!(p.as_str(), "any" | "noarch" | "universal") {
        return true;
    }
    let cur = current_platform_tag();
    if p == cur {
        return true;
    }
    // Allow OS-only tags matching host OS (e.g. "windows" on windows-x64)
    #[cfg(target_os = "windows")]
    if p == "windows" || p == "win64" {
        return true;
    }
    #[cfg(target_os = "macos")]
    if p == "macos" || p == "darwin" {
        return true;
    }
    #[cfg(target_os = "linux")]
    if p == "linux" {
        return true;
    }
    false
}

fn normalize_manifest_rel(rel: &str) -> AssetResult<String> {
    let replaced = rel.replace('\\', "/");
    let trimmed = replaced.trim_start_matches("./");
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(AssetError::invalid_argument(format!(
                "path traversal rejected: {rel}"
            )));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(AssetError::invalid_argument(format!(
            "empty manifest relative path: {rel}"
        )));
    }
    Ok(parts.join("/"))
}

/// Install a component archive (`.zip`) containing `component.json` into `<components_dir>/<name>/`.
///
/// Validates `version`, `platform`, rejects empty manifests and undeclared extra
/// archive files, verifies SHA-256 of every declared file in a staging directory,
/// and swaps into place with backup rollback on failure.
pub fn install_component_archive(
    archive_path: &Path,
    components_dir: &Path,
) -> AssetResult<ComponentInstallReport> {
    if !archive_path.is_file() {
        return Err(AssetError::not_found(format!(
            "component archive not found: {}",
            archive_path.display()
        )));
    }
    let file = File::open(archive_path)?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| AssetError::unsupported(format!("invalid component zip: {e}")))?;

    let manifest: ComponentManifest = {
        let mut mf = zip.by_name("component.json").map_err(|_| {
            AssetError::integrity("component archive missing required component.json manifest")
        })?;
        let mut text = String::new();
        mf.read_to_string(&mut text)?;
        serde_json::from_str(&text)
            .map_err(|e| AssetError::integrity(format!("invalid component.json: {e}")))?
    };

    if manifest.name.is_empty()
        || manifest
            .name
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    {
        return Err(AssetError::invalid_argument(format!(
            "unsafe component name '{}'",
            manifest.name
        )));
    }
    if !is_valid_component_version(&manifest.version) {
        return Err(AssetError::integrity(format!(
            "invalid component version '{}'",
            manifest.version
        )));
    }
    if !is_compatible_platform(&manifest.platform) {
        return Err(AssetError::protocol_mismatch(format!(
            "component '{}' targets platform '{}', incompatible with host '{}'",
            manifest.name,
            manifest.platform,
            current_platform_tag()
        )));
    }
    if manifest.files.is_empty() {
        return Err(AssetError::integrity(format!(
            "component '{}' manifest declares zero files",
            manifest.name
        )));
    }

    let mut declared_norm: HashSet<String> = HashSet::with_capacity(manifest.files.len() + 1);
    declared_norm.insert("component.json".to_string());
    for (rel, sha_hex) in &manifest.files {
        let norm = normalize_manifest_rel(rel)?;
        if sha_hex.len() != 64 || !sha_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AssetError::integrity(format!(
                "invalid SHA-256 digest in component.json for '{rel}'"
            )));
        }
        declared_norm.insert(norm);
    }

    fs::create_dir_all(components_dir)?;
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage = components_dir.join(format!(
        ".stage-{}-{}-{seq}",
        manifest.name,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage)?;

    let extract_res: AssetResult<()> = (|| {
        for i in 0..zip.len() {
            let mut entry = zip
                .by_index(i)
                .map_err(|e| AssetError::io(format!("zip entry error: {e}")))?;
            let raw_name = entry.name().replace('\\', "/");
            if raw_name.ends_with('/') {
                let d = safe_join_under(&stage, &raw_name)?;
                fs::create_dir_all(d)?;
                continue;
            }
            let norm_name = normalize_manifest_rel(&raw_name)?;
            if !declared_norm.contains(&norm_name) {
                return Err(AssetError::integrity(format!(
                    "archive contains undeclared file not listed in component.json: {norm_name}"
                )));
            }
            let dst = safe_join_under(&stage, &norm_name)?;
            if let Some(p) = dst.parent() {
                fs::create_dir_all(p)?;
            }
            let mut out = File::create(&dst)?;
            std::io::copy(&mut entry, &mut out)?;
            drop(out);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Some(mode) = entry.unix_mode() {
                    let safe_mode = mode & 0o777;
                    if safe_mode != 0 {
                        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(safe_mode));
                    }
                }
            }
        }

        // On Unix, ensure declared entrypoint executable bit is set even if archive omitted Unix mode
        #[cfg(unix)]
        if let Some(ep) = manifest.entrypoint.as_deref() {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(norm_ep) = normalize_manifest_rel(ep) {
                if let Ok(ep_path) = safe_join_under(&stage, &norm_ep) {
                    if ep_path.is_file() {
                        if let Ok(md) = fs::metadata(&ep_path) {
                            let cur = md.permissions().mode();
                            if (cur & 0o111) == 0 {
                                let _ = fs::set_permissions(
                                    &ep_path,
                                    fs::Permissions::from_mode((cur & 0o777) | 0o755),
                                );
                            }
                        }
                    }
                }
            }
        }

        // Verify SHA-256 of every file declared in component.json
        for (rel, expected_sha) in &manifest.files {
            let norm = normalize_manifest_rel(rel)?;
            let p = safe_join_under(&stage, &norm)?;
            if !p.is_file() {
                return Err(AssetError::integrity(format!(
                    "manifest file missing from archive: {rel}"
                )));
            }
            let actual = sha256_file(&p)?;
            if !actual.eq_ignore_ascii_case(expected_sha) {
                return Err(AssetError::integrity(format!(
                    "SHA-256 mismatch for {rel}: expected {expected_sha}, got {actual}"
                )));
            }
        }
        Ok(())
    })();

    if let Err(e) = extract_res {
        let _ = fs::remove_dir_all(&stage);
        return Err(e);
    }

    let final_dir = components_dir.join(&manifest.name);
    let backup_dir = components_dir.join(format!(
        ".backup-{}-{}-{seq}",
        manifest.name,
        std::process::id()
    ));
    let had_existing = final_dir.exists();
    if had_existing {
        let _ = fs::remove_dir_all(&backup_dir);
        fs::rename(&final_dir, &backup_dir)?;
    }
    if let Err(e) = fs::rename(&stage, &final_dir) {
        if had_existing {
            let _ = fs::rename(&backup_dir, &final_dir);
        }
        let _ = fs::remove_dir_all(&stage);
        return Err(AssetError::io(format!(
            "failed to install component '{}': {e}",
            manifest.name
        )));
    }
    if had_existing {
        let _ = fs::remove_dir_all(&backup_dir);
    }

    Ok(ComponentInstallReport {
        name: manifest.name,
        version: manifest.version,
        installed_dir: final_dir.to_string_lossy().into_owned(),
        verified_files: manifest.files.len(),
    })
}

fn sha256_file(path: &Path) -> AssetResult<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let f = File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn rejects_undeclared_extra_files_and_wrong_platform() {
        let dir = std::env::temp_dir().join(format!("hbr_comp_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let payload = b"hello-tool";
        let sha = format!("{:x}", Sha256::digest(payload));
        let manifest = serde_json::json!({
            "name": "vgmstream",
            "version": "1.0.0",
            "platform": "any",
            "entrypoint": "vgmstream-cli.exe",
            "files": { "vgmstream-cli.exe": sha }
        });

        let bad_zip = dir.join("extra.zip");
        make_zip(
            &bad_zip,
            &[
                ("component.json", manifest.to_string().as_bytes()),
                ("vgmstream-cli.exe", payload),
                ("sneaky.dll", b"evil"),
            ],
        );
        let err = install_component_archive(&bad_zip, &dir.join("components")).unwrap_err();
        assert_eq!(err.code, hbr_asset_types::AssetErrorCode::IntegrityError);

        let wrong_plat = serde_json::json!({
            "name": "vgmstream",
            "version": "1.0.0",
            "platform": "plan9-riscv",
            "files": { "vgmstream-cli.exe": sha }
        });
        let plat_zip = dir.join("plat.zip");
        make_zip(
            &plat_zip,
            &[
                ("component.json", wrong_plat.to_string().as_bytes()),
                ("vgmstream-cli.exe", payload),
            ],
        );
        let err2 = install_component_archive(&plat_zip, &dir.join("components")).unwrap_err();
        assert_eq!(err2.code, hbr_asset_types::AssetErrorCode::ProtocolMismatch);

        let good_zip = dir.join("good.zip");
        make_zip(
            &good_zip,
            &[
                ("component.json", manifest.to_string().as_bytes()),
                ("vgmstream-cli.exe", payload),
            ],
        );
        let rep = install_component_archive(&good_zip, &dir.join("components")).unwrap();
        assert_eq!(rep.verified_files, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
