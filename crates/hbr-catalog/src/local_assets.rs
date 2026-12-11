//! Decrypt `local_assets_list.json` (`EncryptedJsonDataProvider.Decrypt`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::Engine;
use hbr_asset_types::{AssetError, AssetResult};
use hbr_unity_meta::extract_text_asset_from_serialized_file;
use md5::Md5;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

const IV_SALT: [u8; 16] = [
    0x92, 0x9d, 0xd1, 0x1e, 0x87, 0xf3, 0x90, 0x1a, 0xd3, 0x8e, 0x50, 0x57, 0x55, 0x37, 0x50, 0x5d,
];
const IV_SCRAMBLED: [u8; 16] = [
    0xde, 0xb3, 0xf0, 0x27, 0xfe, 0x92, 0xde, 0x50, 0xaa, 0xa0, 0x31, 0x2c, 0x39, 0x71, 0x27, 0x1b,
];
const KEY_SALT: [u8; 16] = [
    0x49, 0x6c, 0xb8, 0x3d, 0xe2, 0xfe, 0x82, 0x34, 0x1f, 0x7b, 0x1b, 0x32, 0x7a, 0xf8, 0xf0, 0x18,
];
const KEY_SCRAMBLED: [u8; 16] = [
    0x31, 0x23, 0x87, 0x73, 0x90, 0x95, 0xaa, 0x4c, 0x31, 0x50, 0x52, 0x71, 0x33, 0xcd, 0xbb, 0x39,
];

fn xor16(a: [u8; 16], b: [u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = a[i] ^ b[i];
    }
    out
}

pub fn default_aes_key() -> [u8; 16] {
    xor16(KEY_SALT, KEY_SCRAMBLED)
}

pub fn default_aes_iv() -> [u8; 16] {
    xor16(IV_SALT, IV_SCRAMBLED)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalAssetsListResult {
    pub available: bool,
    pub files: BTreeSet<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plain_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LocalAssetsListResult {
    pub fn contains(&self, bundle_filename: &str) -> bool {
        self.files.contains(bundle_filename)
    }
}

/// Disagreement between `LocalAssetsManager.Contains` and `StandaloneWindows64` files on disk (02 §10.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingDiscrepancy {
    pub bundle_file: String,
    pub kind: String, // "listed_local_not_on_disk" | "on_disk_not_listed"
    pub has_sound_file: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound_address: Option<String>,
}

/// Compute the 32-char uppercase MD5 filename used in `StreamingAssets/Sound/`.
pub fn sound_file_hash_name(address: &str) -> String {
    let digest = Md5::digest(address.as_bytes());
    let mut s = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02X}");
    }
    s
}

/// Load and decrypt `local_assets_list.json` directly in pure Rust from an installation's
/// `HeavenBurnsRed_Data/resources.assets` (or an explicit `resources.assets` / raw ciphertext file).
pub fn load_local_assets_list(
    game_root: Option<&Path>,
    resources_assets: Option<&Path>,
    raw_file: Option<&Path>,
) -> LocalAssetsListResult {
    load_local_assets_list_with_key(
        game_root,
        resources_assets,
        raw_file,
        &default_aes_key(),
        &default_aes_iv(),
    )
}

pub fn load_local_assets_list_with_key(
    game_root: Option<&Path>,
    resources_assets: Option<&Path>,
    raw_file: Option<&Path>,
    key: &[u8; 16],
    iv: &[u8; 16],
) -> LocalAssetsListResult {
    if let Some(rf) = raw_file {
        let src_str = rf.to_string_lossy().into_owned();
        let raw = match fs::read(rf) {
            Ok(b) => b,
            Err(e) => {
                return LocalAssetsListResult {
                    available: false,
                    source_path: Some(src_str),
                    error: Some(format!("local_assets_list file read failed: {e}")),
                    ..Default::default()
                };
            }
        };
        return finish_decrypt_local_list(&raw, src_str, key, iv);
    }

    let src_buf = match (resources_assets, game_root) {
        (Some(ra), _) => ra.to_path_buf(),
        (None, Some(gr)) => gr.join("HeavenBurnsRed_Data").join("resources.assets"),
        (None, None) => {
            return LocalAssetsListResult {
                available: false,
                error: Some("no game_root, resources_assets, or raw_file supplied".to_string()),
                ..Default::default()
            };
        }
    };
    let src_str = src_buf.to_string_lossy().into_owned();
    if !src_buf.is_file() {
        return LocalAssetsListResult {
            available: false,
            source_path: Some(src_str),
            error: Some("resources.assets not found".to_string()),
            ..Default::default()
        };
    }

    match extract_text_asset_from_serialized_file(
        &src_buf,
        &["local_assets_list", "local_assets_list.json"],
    ) {
        Ok(Some(raw)) => finish_decrypt_local_list(&raw, src_str, key, iv),
        Ok(None) => LocalAssetsListResult {
            available: false,
            source_path: Some(src_str),
            error: Some("TextAsset 'local_assets_list' not found in resources.assets".to_string()),
            ..Default::default()
        },
        Err(e) => LocalAssetsListResult {
            available: false,
            source_path: Some(src_str),
            error: Some(format!("resources.assets read error: {e}")),
            ..Default::default()
        },
    }
}

fn finish_decrypt_local_list(
    raw: &[u8],
    source_path: String,
    key: &[u8; 16],
    iv: &[u8; 16],
) -> LocalAssetsListResult {
    let raw_sha = format!("{:x}", Sha256::digest(raw));
    match decrypt_local_assets_bytes_with_key(raw, key, iv) {
        Ok((files, plain_sha)) => LocalAssetsListResult {
            available: true,
            files,
            source_path: Some(source_path),
            raw_sha256: Some(raw_sha),
            plain_sha256: Some(plain_sha),
            error: None,
        },
        Err(e) => LocalAssetsListResult {
            available: false,
            files: BTreeSet::new(),
            source_path: Some(source_path),
            raw_sha256: Some(raw_sha),
            plain_sha256: None,
            error: Some(e.to_string()),
        },
    }
}

/// Compare `LocalAssetsManager.Contains` against `StandaloneWindows64` files on disk,
/// matching `StreamingAssets/Sound/<MD5(address).upper()>` for raw CRI Sound/Movie files.
pub fn diff_routing_vs_disk(
    catalog_remote_bundles: &[String],
    on_disk_installed: &HashSet<String>,
    local_assets: &LocalAssetsListResult,
    bundle_addresses: &HashMap<String, Vec<String>>,
    sound_filenames: &HashSet<String>,
) -> Vec<RoutingDiscrepancy> {
    if !local_assets.available {
        return Vec::new();
    }
    let upper_sounds: HashSet<String> = sound_filenames
        .iter()
        .map(|s| s.to_ascii_uppercase())
        .collect();
    let unique: BTreeSet<&String> = catalog_remote_bundles.iter().collect();
    let mut out = Vec::new();
    for bfile in unique {
        let listed = local_assets.contains(bfile);
        let present = on_disk_installed.contains(bfile);
        if listed && !present {
            let mut has_sound = false;
            let mut matched_addr = None;
            if !upper_sounds.is_empty() {
                if let Some(addrs) = bundle_addresses.get(bfile) {
                    for addr in addrs {
                        if upper_sounds.contains(&sound_file_hash_name(addr)) {
                            has_sound = true;
                            matched_addr = Some(addr.clone());
                            break;
                        }
                    }
                }
            }
            out.push(RoutingDiscrepancy {
                bundle_file: bfile.clone(),
                kind: "listed_local_not_on_disk".to_string(),
                has_sound_file: has_sound,
                sound_address: matched_addr,
            });
        } else if present && !listed {
            out.push(RoutingDiscrepancy {
                bundle_file: bfile.clone(),
                kind: "on_disk_not_listed".to_string(),
                has_sound_file: false,
                sound_address: None,
            });
        }
    }
    out
}

#[derive(Deserialize)]
struct LocalAssetsDoc {
    files: Vec<String>,
}

pub fn decrypt_local_assets_bytes(raw: &[u8]) -> AssetResult<(BTreeSet<String>, String)> {
    decrypt_local_assets_bytes_with_key(raw, &default_aes_key(), &default_aes_iv())
}

pub fn decrypt_local_assets_bytes_with_key(
    raw: &[u8],
    key: &[u8; 16],
    iv: &[u8; 16],
) -> AssetResult<(BTreeSet<String>, String)> {
    if raw.is_empty() {
        return Err(AssetError::unsupported("local_assets_list payload is empty"));
    }
    let stripped = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    let text: String = std::str::from_utf8(stripped)
        .map_err(|e| AssetError::unsupported(format!("local_assets_list invalid UTF-8: {e}")))?
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let mut ct = base64::engine::general_purpose::STANDARD
        .decode(text.as_bytes())
        .map_err(|e| AssetError::unsupported(format!("local_assets_list invalid base64: {e}")))?;
    if ct.is_empty() || ct.len() % 16 != 0 {
        return Err(AssetError::unsupported(
            "local_assets_list ciphertext length is not a multiple of 16",
        ));
    }
    let plain = Aes128CbcDec::new(key.into(), iv.into())
        .decrypt_padded_mut::<Pkcs7>(&mut ct)
        .map_err(|_| AssetError::unsupported("local_assets_list AES/PKCS7 decryption failed"))?;
    let doc: LocalAssetsDoc = serde_json::from_slice(plain)
        .map_err(|e| AssetError::unsupported(format!("local_assets_list invalid JSON: {e}")))?;
    let digest = format!("{:x}", Sha256::digest(plain));
    Ok((doc.files.into_iter().collect(), digest))
}

pub fn encrypt_local_assets_json(files: &[String], bom: bool) -> Vec<u8> {
    let payload = serde_json::json!({ "files": files }).to_string();
    let key = default_aes_key();
    let iv = default_aes_iv();
    let msg = payload.as_bytes();
    let mut buf = vec![0u8; msg.len() + 16];
    buf[..msg.len()].copy_from_slice(msg);
    let ct = Aes128CbcEnc::new(&key.into(), &iv.into())
        .encrypt_padded_mut::<Pkcs7>(&mut buf, msg.len())
        .expect("encrypt padded");
    let b64 = base64::engine::general_purpose::STANDARD.encode(ct);
    let mut out = Vec::new();
    if bom {
        out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    out.extend_from_slice(b64.as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_local_assets_list() {
        let files = vec!["aaa.bundle".to_string(), "bbb.bundle".to_string()];
        let enc = encrypt_local_assets_json(&files, true);
        let (dec, digest) = decrypt_local_assets_bytes(&enc).unwrap();
        assert_eq!(dec.len(), 2);
        assert!(dec.contains("aaa.bundle"));
        assert!(dec.contains("bbb.bundle"));
        assert_eq!(digest.len(), 64);
    }
}
