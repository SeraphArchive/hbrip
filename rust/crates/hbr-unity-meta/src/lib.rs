pub mod catalog;
pub mod discovery;
pub mod error;
pub mod serialized_file;
pub mod unityfs;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{MetaError, Result};
use crate::serialized_file::{
    is_known_resource_entry, parse_serialized_file_entry, SerializedFileMeta,
};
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
    let mut parsed: Vec<(SerializedFileMeta, String)> = Vec::new();
    let mut has_non_resource_entries = false;
    for entry in &dirs {
        if !is_known_resource_entry(&entry.path) {
            has_non_resource_entries = true;
        }
        if let Some(sf) = parse_serialized_file_entry(&mut archive, entry)? {
            parsed.push((sf, entry.path.clone()));
        }
    }
    if parsed.is_empty() && has_non_resource_entries {
        return Err(MetaError::unsupported(
            "no_serialized_files",
            format!(
                "UnityFS bundle {} has non-resource directory entries but yielded 0 SerializedFiles",
                path.display()
            ),
        ));
    }

    // Deduplicate internal_name: if multiple SerializedFiles share a basename,
    // fall back to each entry's full sanitized relative path (and append `#N`
    // if identical full paths appear) so SQLite UNIQUE(bundle_id, internal_name)
    // never collides.
    let mut basename_counts: HashMap<String, usize> = HashMap::new();
    for (sf, _) in &parsed {
        *basename_counts.entry(sf.internal_name.clone()).or_insert(0) += 1;
    }
    let mut used_names: HashSet<String> = HashSet::new();
    let mut serialized_files = Vec::with_capacity(parsed.len());
    for (mut sf, full_path) in parsed {
        let mut candidate = if basename_counts.get(&sf.internal_name).copied().unwrap_or(0) > 1 {
            full_path
        } else {
            sf.internal_name.clone()
        };
        if !used_names.insert(candidate.clone()) {
            let base = candidate;
            let mut suffix = 1usize;
            loop {
                let next = format!("{base}#{suffix}");
                if used_names.insert(next.clone()) {
                    candidate = next;
                    break;
                }
                suffix += 1;
            }
        }
        sf.internal_name = candidate;
        serialized_files.push(sf);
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

    fn build_minimal_v22_sf(unity_ver: &str, obj_rel_start: i64, obj_size: u32) -> Vec<u8> {
        let mut meta = Vec::new();
        meta.extend_from_slice(unity_ver.as_bytes());
        meta.push(0);
        meta.extend_from_slice(&19i32.to_le_bytes()); // StandaloneWindows64
        meta.push(0); // enable_type_tree = false
        meta.extend_from_slice(&1i32.to_le_bytes()); // type_count = 1
        meta.extend_from_slice(&49i32.to_le_bytes()); // TextAsset
        meta.push(0); // is_stripped
        meta.extend_from_slice(&(-1i16).to_le_bytes()); // script_type_index
        meta.extend_from_slice(&[0u8; 16]); // old_type_hash

        meta.extend_from_slice(&1i32.to_le_bytes()); // obj_count = 1
        while !meta.len().is_multiple_of(4) {
            meta.push(0);
        }
        meta.extend_from_slice(&777i64.to_le_bytes()); // path_id
        meta.extend_from_slice(&obj_rel_start.to_le_bytes()); // rel_start
        meta.extend_from_slice(&obj_size.to_le_bytes()); // byte_size
        meta.extend_from_slice(&0i32.to_le_bytes()); // type_id

        meta.extend_from_slice(&0i32.to_le_bytes()); // script_count = 0
        meta.extend_from_slice(&0i32.to_le_bytes()); // ext_count = 0

        let header_len = 48usize;
        let mut data_offset = header_len + meta.len();
        while !data_offset.is_multiple_of(16) {
            data_offset += 1;
        }
        let payload_len = (obj_size as usize).max(16);
        let total_size = data_offset + payload_len;

        let mut sf = Vec::with_capacity(total_size);
        sf.extend_from_slice(&0u32.to_be_bytes());
        sf.extend_from_slice(&0u32.to_be_bytes());
        sf.extend_from_slice(&22u32.to_be_bytes());
        sf.extend_from_slice(&0u32.to_be_bytes());
        sf.push(0); // big_endian = false
        sf.extend_from_slice(&[0u8; 3]);
        sf.extend_from_slice(&(meta.len() as u32).to_be_bytes());
        sf.extend_from_slice(&(total_size as i64).to_be_bytes());
        sf.extend_from_slice(&(data_offset as i64).to_be_bytes());
        sf.extend_from_slice(&0i64.to_be_bytes());
        sf.extend_from_slice(&meta);
        sf.resize(total_size, 0);
        sf
    }

    fn build_uncompressed_bundle(
        unity_ver: &str,
        gen_ver: &str,
        entries: &[(&str, u32, &[u8])],
    ) -> Vec<u8> {
        let mut data_blob = Vec::new();
        let mut dir_records: Vec<(u64, u64, u32, &str)> = Vec::new();
        for &(name, dflags, payload) in entries {
            let off = data_blob.len() as u64;
            data_blob.extend_from_slice(payload);
            dir_records.push((off, payload.len() as u64, dflags, name));
        }

        let mut blocks_info = Vec::new();
        blocks_info.extend_from_slice(&[0u8; 16]); // hash
        blocks_info.extend_from_slice(&1i32.to_be_bytes()); // 1 uncompressed block
        blocks_info.extend_from_slice(&(data_blob.len() as u32).to_be_bytes());
        blocks_info.extend_from_slice(&(data_blob.len() as u32).to_be_bytes());
        blocks_info.extend_from_slice(&0u16.to_be_bytes()); // flags = COMP_NONE
        blocks_info.extend_from_slice(&(dir_records.len() as i32).to_be_bytes());
        for (off, sz, dflags, dpath) in dir_records {
            blocks_info.extend_from_slice(&off.to_be_bytes());
            blocks_info.extend_from_slice(&sz.to_be_bytes());
            blocks_info.extend_from_slice(&dflags.to_be_bytes());
            blocks_info.extend_from_slice(dpath.as_bytes());
            blocks_info.push(0);
        }

        let mut hdr = Vec::new();
        hdr.extend_from_slice(b"UnityFS\0");
        hdr.extend_from_slice(&8u32.to_be_bytes());
        hdr.extend_from_slice(unity_ver.as_bytes());
        hdr.push(0);
        hdr.extend_from_slice(gen_ver.as_bytes());
        hdr.push(0);
        let fsize_pos = hdr.len();
        hdr.extend_from_slice(&0u64.to_be_bytes());
        hdr.extend_from_slice(&(blocks_info.len() as u32).to_be_bytes());
        hdr.extend_from_slice(&(blocks_info.len() as u32).to_be_bytes());
        hdr.extend_from_slice(&0x40u32.to_be_bytes()); // FLAG_BLOCKS_AND_DIR_COMBINED
        while !hdr.len().is_multiple_of(16) {
            hdr.push(0);
        }

        let mut out = hdr;
        out.extend_from_slice(&blocks_info);
        out.extend_from_slice(&data_blob);
        let total = out.len() as u64;
        out[fsize_pos..fsize_pos + 8].copy_from_slice(&total.to_be_bytes());
        out
    }

    #[test]
    fn flag_0_serialized_file_probing_and_version_normalization() {
        let dir = std::env::temp_dir().join(format!("hbr_meta_flag0_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("flag0.bundle");

        let sf = build_minimal_v22_sf("0.0.0", 0, 16);
        let ress = vec![0xDEu8; 64];
        let bundle = build_uncompressed_bundle(
            "5.x.x",
            "0.0.0",
            &[("CAB-flag0", 0x0, &sf), ("CAB-flag0.resS", 0x0, &ress)],
        );
        std::fs::write(&p, &bundle).unwrap();

        let out = scan_bundle(&p).unwrap();
        assert_eq!(out.serialized_files.len(), 1);
        assert_eq!(out.serialized_files[0].internal_name, "CAB-flag0");
        assert_eq!(out.serialized_files[0].unity_version, "6000.0.65f1");
        assert_eq!(out.serialized_files[0].objects.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_resource_zero_sf_returns_unsupported_while_ress_only_is_ok() {
        let dir = std::env::temp_dir().join(format!("hbr_meta_nosf_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // Non-resource entry that is not a valid SF -> Unsupported("no_serialized_files")
        let p_non_res = dir.join("weird.bundle");
        let raw_non_res = build_uncompressed_bundle(
            "5.x.x",
            "2022.3.x",
            &[("CAB-opaque", 0x0, b"NOT_A_SERIALIZED_FILE_PAYLOAD_1234567890")],
        );
        std::fs::write(&p_non_res, &raw_non_res).unwrap();
        let err = scan_bundle(&p_non_res).unwrap_err();
        assert!(matches!(
            err,
            MetaError::Unsupported {
                code: "no_serialized_files",
                ..
            }
        ));

        // Pure .resS-only bundle remains safe Ok(empty)
        let p_ress = dir.join("ress_only.bundle");
        let raw_ress = build_uncompressed_bundle(
            "5.x.x",
            "6000.0.65f1",
            &[("CAB-stream.resS", 0x0, &[1u8; 32])],
        );
        std::fs::write(&p_ress, &raw_ress).unwrap();
        let ok = scan_bundle(&p_ress).unwrap();
        assert!(ok.serialized_files.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_basenames_are_deduplicated_to_sanitized_relative_paths() {
        let dir = std::env::temp_dir().join(format!("hbr_meta_dedup_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        let sf1 = build_minimal_v22_sf("2022.3.x", 0, 16);
        let sf2 = build_minimal_v22_sf("6000.0.65f1", 0, 16);
        let sf3 = build_minimal_v22_sf("0.0.0", 0, 16);

        let p1 = dir.join("dup_basenames.bundle");
        let b1 = build_uncompressed_bundle(
            "5.x.x",
            "0.0.0",
            &[
                ("dir_a/CAB-shared", 0x4, &sf1),
                ("dir_b\\CAB-shared", 0x4, &sf2),
                ("dir_c/CAB-unique", 0x4, &sf3),
            ],
        );
        std::fs::write(&p1, &b1).unwrap();
        let out1 = scan_bundle(&p1).unwrap();
        let names1: Vec<&str> = out1
            .serialized_files
            .iter()
            .map(|s| s.internal_name.as_str())
            .collect();
        assert_eq!(names1, vec!["dir_a/CAB-shared", "dir_b/CAB-shared", "CAB-unique"]);
        assert_eq!(out1.serialized_files[0].unity_version, "2022.3.x");
        assert_eq!(out1.serialized_files[2].unity_version, "6000.0.65f1");

        // Identical full paths also get unique disambiguated names
        let p2 = dir.join("identical_paths.bundle");
        let b2 = build_uncompressed_bundle(
            "5.x.x",
            "0.0.0",
            &[
                ("dir_a/CAB-same", 0x4, &sf1),
                ("dir_a/CAB-same", 0x4, &sf2),
            ],
        );
        std::fs::write(&p2, &b2).unwrap();
        let out2 = scan_bundle(&p2).unwrap();
        let names2: Vec<&str> = out2
            .serialized_files
            .iter()
            .map(|s| s.internal_name.as_str())
            .collect();
        assert_eq!(names2, vec!["dir_a/CAB-same", "dir_a/CAB-same#1"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn negative_object_offset_in_bundle_sf_returns_corrupt() {
        let dir = std::env::temp_dir().join(format!("hbr_meta_negoff_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("neg_off.bundle");

        let bad_sf = build_minimal_v22_sf("6000.0.65f1", -16, 16);
        let b = build_uncompressed_bundle("5.x.x", "6000.0.65f1", &[("CAB-neg", 0x4, &bad_sf)]);
        std::fs::write(&p, &b).unwrap();

        let err = scan_bundle(&p).unwrap_err();
        assert!(matches!(
            err,
            MetaError::Corrupt {
                code: "sf_negative_obj_offset",
                ..
            }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_unity_version_in_bundle_sf_returns_unsupported() {
        let dir = std::env::temp_dir().join(format!("hbr_meta_badver_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("bad_sf_ver.bundle");

        let bad_sf = build_minimal_v22_sf("9999.0.0f1", 0, 16);
        let b = build_uncompressed_bundle("5.x.x", "6000.0.65f1", &[("CAB-badver", 0x4, &bad_sf)]);
        std::fs::write(&p, &b).unwrap();

        let err = scan_bundle(&p).unwrap_err();
        assert!(matches!(
            err,
            MetaError::Unsupported {
                code: "unknown_unity_version",
                ..
            }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
