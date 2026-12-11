//! Offline optional component installer with version & SHA-256 verification (03 §7).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use hbr_asset_types::{AssetError, AssetResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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

/// Install a component archive (`.zip`) containing `component.json` into `<components_dir>/<name>/`.
/// Verifies SHA-256 of every declared file in a staging directory before swapping into place.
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

    fs::create_dir_all(components_dir)?;
    let stage = components_dir.join(format!(".stage-{}-{}", manifest.name, std::process::id()));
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
            let dst = safe_join_under(&stage, &raw_name)?;
            if let Some(p) = dst.parent() {
                fs::create_dir_all(p)?;
            }
            let mut out = File::create(&dst)?;
            std::io::copy(&mut entry, &mut out)?;
        }

        // Verify SHA-256 of every file declared in component.json
        for (rel, expected_sha) in &manifest.files {
            let p = safe_join_under(&stage, rel)?;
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
    if final_dir.exists() {
        fs::remove_dir_all(&final_dir)?;
    }
    fs::rename(&stage, &final_dir)?;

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
