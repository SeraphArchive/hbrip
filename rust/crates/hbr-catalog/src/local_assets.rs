//! Decrypt `local_assets_list.json` (`EncryptedJsonDataProvider.Decrypt`).

use std::collections::BTreeSet;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::Engine;
use hbr_asset_types::{AssetError, AssetResult};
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
    pub plain_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LocalAssetsListResult {
    pub fn contains(&self, bundle_filename: &str) -> bool {
        self.files.contains(bundle_filename)
    }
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
    let text = std::str::from_utf8(stripped)
        .map_err(|e| AssetError::unsupported(format!("local_assets_list invalid UTF-8: {e}")))?
        .trim();
    let mut ct = base64::engine::general_purpose::STANDARD
        .decode(text)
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
