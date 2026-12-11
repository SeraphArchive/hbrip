//! Original HBR Lua story script decryption, text encoding inspection,
//! localization parsing, and lightweight asset reference extraction.

use std::collections::BTreeSet;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::Engine;
use hbr_asset_types::{AssetError, AssetResult};
use serde::{Deserialize, Serialize};

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

/// HBR XLua AES-128-CBC key and IV (matching `hbrip/lua.py`).
pub const LUA_AES_KEY: [u8; 16] = [
    0x51, 0x67, 0x69, 0x58, 0x32, 0x61, 0x69, 0x21, 0x41, 0x23, 0x6e, 0x62, 0x67, 0x3a, 0x49, 0x6f,
];
pub const LUA_AES_IV: [u8; 16] = [
    0x77, 0x7c, 0x51, 0x71, 0x4a, 0x30, 0x41, 0x52, 0x75, 0x4d, 0x54, 0x25, 0x73, 0x55, 0x70, 0x72,
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecodedStoryDocument {
    pub encoding: String,
    pub encrypted_lua: bool,
    pub text: String,
    pub line_count: usize,
    pub asset_references: Vec<StoryAssetReference>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StoryAssetReference {
    pub kind: String,
    pub value: String,
}

pub fn looks_like_text(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if std::str::from_utf8(bytes).is_ok() {
        return true;
    }
    let printable = bytes
        .iter()
        .filter(|&&b| (0x20..0x7F).contains(&b) || matches!(b, 0x09 | 0x0A | 0x0D))
        .count();
    (printable as f64) / (bytes.len() as f64) > 0.9
}

pub fn decrypt_lua(raw: &[u8]) -> AssetResult<Vec<u8>> {
    let trimmed = std::str::from_utf8(raw)
        .map_err(|_| AssetError::unsupported("lua payload is not valid UTF-8 base64"))?
        .trim();
    let mut ct = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|e| AssetError::unsupported(format!("lua base64 decode failed: {e}")))?;
    if ct.is_empty() || ct.len() % 16 != 0 {
        return Err(AssetError::unsupported(
            "lua ciphertext length is not a multiple of 16",
        ));
    }
    let plain = Aes128CbcDec::new(&LUA_AES_KEY.into(), &LUA_AES_IV.into())
        .decrypt_padded_mut::<Pkcs7>(&mut ct)
        .map_err(|_| AssetError::unsupported("lua AES-128-CBC PKCS7 decrypt failed"))?;
    Ok(plain.to_vec())
}

pub fn encrypt_lua(plain: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; plain.len() + 16];
    buf[..plain.len()].copy_from_slice(plain);
    let ct = Aes128CbcEnc::new(&LUA_AES_KEY.into(), &LUA_AES_IV.into())
        .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
        .expect("encrypt lua");
    base64::engine::general_purpose::STANDARD
        .encode(ct)
        .into_bytes()
}

/// Decode a TextAsset payload: decrypt if it's encrypted HBR Lua, detect BOM/UTF-8,
/// and extract referenced asset keys/paths/media cues.
pub fn decode_story_or_text(raw: &[u8], hint_path: Option<&str>) -> DecodedStoryDocument {
    let is_lua_hint = hint_path
        .map(|p| {
            let low = p.replace('\\', "/").to_ascii_lowercase();
            low.contains("/assets/lua/") || low.ends_with(".lua") || low.ends_with(".lua.bytes")
        })
        .unwrap_or(false);

    let (decoded_bytes, was_encrypted) = if is_lua_hint {
        match decrypt_lua(raw) {
            Ok(plain) if looks_like_text(&plain) => (plain, true),
            _ => (raw.to_vec(), false),
        }
    } else if !raw.starts_with(b"local ")
        && !raw.starts_with(b"return ")
        && !raw.starts_with(b"--")
    {
        match decrypt_lua(raw) {
            Ok(plain) if looks_like_text(&plain) => (plain, true),
            _ => (raw.to_vec(), false),
        }
    } else {
        (raw.to_vec(), false)
    };

    let (encoding, text) = decode_text_with_encoding(&decoded_bytes);
    let line_count = text.lines().count();
    let asset_references = extract_asset_references(&text);

    DecodedStoryDocument {
        encoding,
        encrypted_lua: was_encrypted,
        text,
        line_count,
        asset_references,
    }
}

pub fn decode_text_with_encoding(raw: &[u8]) -> (String, String) {
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return (
            "utf-8-bom".to_string(),
            String::from_utf8_lossy(rest).into_owned(),
        );
    }
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return ("utf-16-le".to_string(), String::from_utf16_lossy(&units));
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return ("utf-16-be".to_string(), String::from_utf16_lossy(&units));
    }
    match std::str::from_utf8(raw) {
        Ok(s) => ("utf-8".to_string(), s.to_string()),
        Err(_) => (
            "utf-8-lossy".to_string(),
            String::from_utf8_lossy(raw).into_owned(),
        ),
    }
}

/// Extract quoted `Assets/...`, BGM/SE/Voice cue tokens, and localization labels
/// from HBR Lua story scripts.
pub fn extract_asset_references(text: &str) -> Vec<StoryAssetReference> {
    let mut found: BTreeSet<StoryAssetReference> = BTreeSet::new();
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch != '"' && ch != '\'' {
            continue;
        }
        let quote = ch;
        let start = idx + ch.len_utf8();
        let mut end = None;
        let mut escaped = false;
        for (i, c) in chars.by_ref() {
            if escaped {
                escaped = false;
                continue;
            }
            if c == '\\' {
                escaped = true;
                continue;
            }
            if c == quote {
                end = Some(i);
                break;
            }
            if c == '\n' {
                break;
            }
        }
        let Some(e) = end else { continue };
        let lit = &text[start..e];
        if lit.is_empty() || lit.len() > 256 {
            continue;
        }
        if lit.starts_with("Assets/") {
            let kind = if lit.ends_with(".png") || lit.ends_with(".jpg") || lit.contains("/Texture") {
                "texture"
            } else if lit.contains("/Sound/") || lit.ends_with(".acb.bytes") || lit.ends_with(".awb.bytes") {
                "audio"
            } else if lit.contains("/Lua/") {
                "script"
            } else {
                "asset_path"
            };
            found.insert(StoryAssetReference {
                kind: kind.to_string(),
                value: lit.to_string(),
            });
        } else if lit.starts_with("BGM_") || lit.starts_with("SE_") || lit.starts_with("VO_") {
            found.insert(StoryAssetReference {
                kind: "sound_cue".to_string(),
                value: lit.to_string(),
            });
        } else if lit.starts_with("l10n.") {
            found.insert(StoryAssetReference {
                kind: "localization_key".to_string(),
                value: lit.to_string(),
            });
        }
    }
    found.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_encrypted_lua_and_extract_refs() {
        let script = r#"
local bg = "Assets/Contents/Bg/BgCampus.png"
PlayBgm("BGM_001_Title")
ShowText("l10n.story.ch1.line1")
"#;
        let enc = encrypt_lua(script.as_bytes());
        let doc = decode_story_or_text(&enc, Some("Assets/Lua/Scenario/Ch1.bytes"));
        assert!(doc.encrypted_lua);
        assert_eq!(doc.encoding, "utf-8");
        assert!(doc.text.contains("PlayBgm"));
        assert!(doc
            .asset_references
            .iter()
            .any(|r| r.kind == "texture" && r.value == "Assets/Contents/Bg/BgCampus.png"));
        assert!(doc
            .asset_references
            .iter()
            .any(|r| r.kind == "sound_cue" && r.value == "BGM_001_Title"));
        assert!(doc
            .asset_references
            .iter()
            .any(|r| r.kind == "localization_key" && r.value == "l10n.story.ch1.line1"));
    }
}
