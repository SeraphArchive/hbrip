//! Original HBR Lua story script decryption, text encoding inspection,
//! localization parsing, and lightweight asset reference extraction.

use std::collections::BTreeSet;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::Engine;
use hbr_asset_types::{AssetError, AssetResult};
use serde::{Deserialize, Serialize};

pub mod langpack;
pub mod zh_convert;

pub use langpack::{
    align_lua_tokens, base_lua_files, base_lua_path, build_langpack, build_pair_map,
    build_text_template, copy_asset, extract_langpack_lua_strings, fill_text, find_font_config,
    find_image_config, overlay_files, read_font_config, read_image_config, read_overlay,
    resolve_source_asset, resolve_source_font, LangpackAssetReport, LangpackBuildRequest,
    LangpackBuildSummary, LangpackFontEntry, LangpackImageEntry, LangpackPairStats,
    LangpackTextReport,
};
pub use zh_convert::to_simplified_chinese;

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

/// HBR XLua AES-128-CBC key and IV (matching `hbrip/lua.py`).
pub const LUA_AES_KEY: [u8; 16] = [
    0x51, 0x67, 0x69, 0x58, 0x32, 0x61, 0x69, 0x21, 0x41, 0x23, 0x6e, 0x62, 0x67, 0x3a, 0x49, 0x6f,
];
pub const LUA_AES_IV: [u8; 16] = [
    0x77, 0x7c, 0x51, 0x71, 0x4a, 0x30, 0x41, 0x52, 0x75, 0x4d, 0x54, 0x25, 0x73, 0x55, 0x70, 0x72,
];

/// Real HBR CRIWARE audio / voice cue prefixes (matching `hbrip/mediacat.py`).
const SOUND_CUE_PREFIXES: &[&str] = &[
    "VC_", "VP_", "VB_", "VSB_", "VSM_", "SE_", "BGM_", "VO_", "Amb_", "AMB_", "Jingle_",
    "JINGLE_",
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
    let raw_no_bom = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    let text = std::str::from_utf8(raw_no_bom)
        .map_err(|_| AssetError::unsupported("lua payload is not valid UTF-8 base64"))?;
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Err(AssetError::unsupported("empty lua base64 payload"));
    }
    let mut ct = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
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

    let should_try_decrypt = is_lua_hint
        || (!raw.starts_with(b"local ")
            && !raw.starts_with(b"return ")
            && !raw.starts_with(b"--"));

    let (decoded_bytes, was_encrypted) = if should_try_decrypt {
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

fn scan_lua_string_literals(lua_text: &str) -> Vec<String> {
    let bytes = lua_text.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < n {
        match bytes[i] {
            b'-' if i + 1 < n && bytes[i + 1] == b'-' => {
                // Skip Lua comments: block comments `--[[...]]` / `--[=[...]=]` and single-line `--...`
                i += 2;
                if i < n && bytes[i] == b'[' {
                    let mut eq = 0usize;
                    while i + 1 + eq < n && bytes[i + 1 + eq] == b'=' {
                        eq += 1;
                    }
                    if i + 1 + eq < n && bytes[i + 1 + eq] == b'[' {
                        let content_start = i + 2 + eq;
                        let mut closing = String::with_capacity(eq + 2);
                        closing.push(']');
                        for _ in 0..eq {
                            closing.push('=');
                        }
                        closing.push(']');
                        if let Some(rel_end) = lua_text[content_start..].find(&closing) {
                            i = content_start + rel_end + closing.len();
                            continue;
                        } else {
                            break;
                        }
                    }
                }
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'[' => {
                // Lua long-bracket string: [[...]], [=[...]=], [==[...]==], ...
                let mut eq = 0usize;
                while i + 1 + eq < n && bytes[i + 1 + eq] == b'=' {
                    eq += 1;
                }
                if i + 1 + eq < n && bytes[i + 1 + eq] == b'[' {
                    let content_start = i + 2 + eq;
                    let mut closing = String::with_capacity(eq + 2);
                    closing.push(']');
                    for _ in 0..eq {
                        closing.push('=');
                    }
                    closing.push(']');
                    if let Some(rel_end) = lua_text[content_start..].find(&closing) {
                        out.push(lua_text[content_start..content_start + rel_end].to_string());
                        i = content_start + rel_end + closing.len();
                        continue;
                    }
                }
                i += 1;
            }
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                let mut buf = String::new();
                while i < n {
                    let b = bytes[i];
                    if b == b'\\' && i + 1 < n {
                        let next_str = &lua_text[i + 1..];
                        if let Some(ch) = next_str.chars().next() {
                            match ch {
                                'n' => buf.push('\n'),
                                't' => buf.push('\t'),
                                'r' => buf.push('\r'),
                                '"' => buf.push('"'),
                                '\'' => buf.push('\''),
                                '\\' => buf.push('\\'),
                                other => buf.push(other),
                            }
                            i += 1 + ch.len_utf8();
                            continue;
                        }
                    }
                    if b == quote {
                        i += 1;
                        break;
                    }
                    if b == b'\n' {
                        // Unterminated quoted string: bail this token (matching hbrip/langpack/strings.py)
                        break;
                    }
                    let ch = lua_text[i..].chars().next().unwrap();
                    buf.push(ch);
                    i += ch.len_utf8();
                }
                out.push(buf);
            }
            _ => {
                let ch = lua_text[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
        }
    }

    out
}

/// Extract translatable Lua string literals in document order, matching `hbrip/langpack/strings.py`.
/// Supports `"..."`, `'...'`, `[[...]]`, and `[=[...]=]` long-bracket strings, and splits
/// `|`-delimited choice strings (emitting the whole string followed by each non-empty choice).
pub fn extract_lua_strings(lua_text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for s in scan_lua_string_literals(lua_text) {
        if s.contains('|') {
            let parts: Vec<String> = s
                .split('|')
                .filter(|p| !p.is_empty())
                .map(ToString::to_string)
                .collect();
            out.push(s);
            out.extend(parts);
        } else {
            out.push(s);
        }
    }
    out
}

fn classify_asset_path(lit: &str) -> &'static str {
    let low = lit.to_ascii_lowercase();
    // Extension checks first (most specific)
    if low.ends_with(".png")
        || low.ends_with(".jpg")
        || low.ends_with(".jpeg")
        || low.ends_with(".tga")
        || low.ends_with(".webp")
        || low.ends_with(".psd")
    {
        "texture"
    } else if low.ends_with(".acb")
        || low.ends_with(".acb.bytes")
        || low.ends_with(".awb")
        || low.ends_with(".awb.bytes")
        || low.ends_with(".wav")
        || low.ends_with(".ogg")
        || low.ends_with(".opus")
    {
        "audio"
    } else if low.ends_with(".usm") || low.ends_with(".usm.bytes") || low.ends_with(".mp4") {
        "video"
    } else if low.ends_with(".lua") || low.ends_with(".lua.bytes") {
        "script"
    } else if low.ends_with(".prefab") {
        "prefab"
    // Directory heuristics
    } else if low.contains("/masterbin/") || low.contains("/excel/master") {
        "masterdata"
    } else if low.contains("/lua/") {
        "script"
    } else if low.contains("/sound/") {
        "audio"
    } else if low.contains("/movie/") {
        "video"
    } else if low.contains("/texture") {
        "texture"
    } else if low.contains("/prefab") {
        "prefab"
    } else {
        "asset_path"
    }
}

fn is_sound_cue_token(lit: &str) -> bool {
    if lit.contains('\n') || lit.contains('\r') || lit.contains(' ') {
        return false;
    }
    SOUND_CUE_PREFIXES
        .iter()
        .any(|prefix| lit.starts_with(prefix) && lit.len() > prefix.len())
}

fn record_reference(lit: &str, found: &mut BTreeSet<StoryAssetReference>) {
    let lit = lit.trim();
    if lit.is_empty() || lit.len() > 256 || lit.contains('\n') || lit.contains('\r') {
        return;
    }
    if lit.starts_with("Assets/") {
        found.insert(StoryAssetReference {
            kind: classify_asset_path(lit).to_string(),
            value: lit.to_string(),
        });
    } else if is_sound_cue_token(lit) {
        found.insert(StoryAssetReference {
            kind: "sound_cue".to_string(),
            value: lit.to_string(),
        });
    } else if lit.starts_with("l10n.") && lit.len() > 5 {
        found.insert(StoryAssetReference {
            kind: "localization_key".to_string(),
            value: lit.to_string(),
        });
    }
}

/// Extract quoted and Lua long-bracket (`[[...]]`, `[=[...]=]`) `Assets/...` paths,
/// HBR BGM/SE/Voice/Ambience/Jingle cue tokens, and `l10n.*` localization labels
/// from HBR Lua story scripts.
pub fn extract_asset_references(text: &str) -> Vec<StoryAssetReference> {
    let mut found: BTreeSet<StoryAssetReference> = BTreeSet::new();
    for lit in scan_lua_string_literals(text) {
        record_reference(&lit, &mut found);
        if lit.contains('|') {
            for part in lit.split('|') {
                record_reference(part, &mut found);
            }
        }
    }
    found.into_iter().collect()
}

/// Compute the uppercase hex MD5 localization key for a UTF-8 story string,
/// matching `hbrip/langpack/text.py` (`hashlib.md5(s.encode("utf-8")).hexdigest().upper()`).
pub fn localization_md5_key(text: &str) -> String {
    let digest = md5_rfc1321(text.as_bytes());
    let mut out = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02X}");
    }
    out
}

fn md5_rfc1321(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(input.len() + 72);
    msg.extend_from_slice(input);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let off = i * 4;
            *word = u32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }

        let mut a = a0;
        let mut b = b0;
        let mut c = c0;
        let mut d = d0;

        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    digest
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

    #[test]
    fn extract_lua_long_bracket_strings_and_hbr_voice_cues() {
        let script = r#"
Adv.voice([[VC_AC01_0010]], [=[VP_RKayamori_002]=])
Adv.battleVoice("VSB_31A_0042", 'VB_Skill_01', [[VSM_System_03]])
Adv.sfx([[SE_UI_Click]], "Amb_Rain_Loop", [==[Jingle_Victory_01]==])
Adv.load(
    [[Assets/Contents/Prefabs/Chara/RKayamori.prefab]],
    [=[Assets/Excel/MasterBin/MasterCharacter.bytes]=],
    "Assets/Contents/Sound/VC_AC01.acb.bytes",
    [[Assets/Lua/Scenario/Main/Ch1_01.lua.bytes]],
    [[l10n.chapter1.opening]]
)
Adv.question([[選ぶ？]], [[選択肢A|選択肢B]])
"#;
        let refs = extract_asset_references(script);
        let has = |kind: &str, value: &str| {
            refs.iter()
                .any(|r| r.kind == kind && r.value == value)
        };
        assert!(has("sound_cue", "VC_AC01_0010"));
        assert!(has("sound_cue", "VP_RKayamori_002"));
        assert!(has("sound_cue", "VSB_31A_0042"));
        assert!(has("sound_cue", "VB_Skill_01"));
        assert!(has("sound_cue", "VSM_System_03"));
        assert!(has("sound_cue", "SE_UI_Click"));
        assert!(has("sound_cue", "Amb_Rain_Loop"));
        assert!(has("sound_cue", "Jingle_Victory_01"));
        assert!(has("prefab", "Assets/Contents/Prefabs/Chara/RKayamori.prefab"));
        assert!(has("masterdata", "Assets/Excel/MasterBin/MasterCharacter.bytes"));
        assert!(has("audio", "Assets/Contents/Sound/VC_AC01.acb.bytes"));
        assert!(has("script", "Assets/Lua/Scenario/Main/Ch1_01.lua.bytes"));
        assert!(has("localization_key", "l10n.chapter1.opening"));

        let strings = extract_lua_strings(script);
        assert!(strings.iter().any(|s| s == "選択肢A|選択肢B"));
        assert!(strings.iter().any(|s| s == "選択肢A"));
        assert!(strings.iter().any(|s| s == "選択肢B"));
    }

    #[test]
    fn localization_md5_key_matches_rfc1321_and_python_utf8() {
        assert_eq!(localization_md5_key(""), "D41D8CD98F00B204E9800998ECF8427E");
        assert_eq!(
            localization_md5_key("abc"),
            "900150983CD24FB0D6963F7D28E17F72"
        );
        assert_eq!(
            localization_md5_key("message digest"),
            "F96B697D7CB7938D525A2F31AAF161D0"
        );
        assert_eq!(
            localization_md5_key("abcdefghijklmnopqrstuvwxyz"),
            "C3FCD3D76192E4007DFB496CCA67E13B"
        );
        // Verified against Python hashlib.md5("茅森月歌".encode("utf-8")).hexdigest().upper()
        assert_eq!(
            localization_md5_key("茅森月歌"),
            "F692FDC802ACFA0011FBDCB5742B3CD9"
        );
    }

    #[test]
    fn lua_comments_are_ignored_when_scanning_strings() {
        let script = r#"
-- PlayBgm("BGM_Commented_SingleLine")
--[[
  Adv.voice("VC_Commented_Block")
  local dead = "Assets/Contents/Bg/CommentedOut.png"
]]
--[=[
  Adv.voice([[VC_Commented_LongBracket]])
  local also_dead = [[Assets/Contents/Bg/StillCommented.png]]
]=]
PlayBgm("BGM_Real_Track")
"#;
        let strings = extract_lua_strings(script);
        assert!(strings.iter().any(|s| s == "BGM_Real_Track"));
        assert!(!strings.iter().any(|s| s.contains("Commented")));
        let refs = extract_asset_references(script);
        assert!(refs.iter().any(|r| r.value == "BGM_Real_Track"));
        assert!(!refs.iter().any(|r| r.value.contains("Commented")));
    }
}
