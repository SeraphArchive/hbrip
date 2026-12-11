pub mod catalog;
pub mod discovery;
pub mod error;
pub mod serialized_file;
pub mod unityfs;

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::serialized_file::{parse_serialized_file_entry, SerializedFileMeta};
use crate::unityfs::UnityFsArchive;

pub use crate::serialized_file::extract_text_asset_from_serialized_file;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleScanOutput {
    pub path: String,
    pub unityfs_version: u32,
    pub flags: u32,
    pub serialized_files: Vec<SerializedFileMeta>,
}

/// Scan one UnityFS bundle using bounded block-level reads and return its L1 metadata.
pub fn scan_bundle(path: &Path) -> Result<BundleScanOutput> {
    let mut archive = UnityFsArchive::open(path)?;
    let dirs = archive.directories.clone();
    let mut serialized_files = Vec::new();
    for entry in &dirs {
        if let Some(sf) = parse_serialized_file_entry(&mut archive, entry)? {
            serialized_files.push(sf);
        }
    }
    Ok(BundleScanOutput {
        path: path.to_string_lossy().into_owned(),
        unityfs_version: archive.header.version,
        flags: archive.header.flags,
        serialized_files,
    })
}

/// Verify a UnityFS bundle's uncompressed block stream CRC32 against the
/// catalog's `AssetBundleRequestOptions.Crc` value using bounded memory.
pub fn compute_bundle_crc32(path: &Path) -> Result<u32> {
    let mut archive = UnityFsArchive::open(path)?;
    archive.compute_decompressed_crc32()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::MetaError;
    use std::io::Write;

    #[test]
    fn non_unityfs_returns_unsupported() {
        let dir = std::env::temp_dir().join("hbr_unity_meta_test_non_fs");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("fake.bundle");
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(b"UnityRaw\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0")
            .unwrap();
        let err = scan_bundle(&p).unwrap_err();
        assert!(matches!(err, MetaError::Unsupported { .. }));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn truncated_file_returns_corrupt() {
        let dir = std::env::temp_dir().join("hbr_unity_meta_test_short");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("short.bundle");
        std::fs::write(&p, b"UnityFS\0").unwrap();
        let err = scan_bundle(&p).unwrap_err();
        assert!(matches!(err, MetaError::Corrupt { .. }));
        let _ = std::fs::remove_file(&p);
    }
}
