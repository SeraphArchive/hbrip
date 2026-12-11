//! Bounded UnityFS v6/v7/v8 reader with on-demand block-level decompression.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::{MetaError, Result};

const COMPRESSION_MASK: u32 = 0x3F;
const FLAG_BLOCKS_AND_DIR_COMBINED: u32 = 0x40;
const FLAG_BLOCKS_INFO_AT_END: u32 = 0x80;
const FLAG_BLOCK_INFO_NEED_PADDING_AT_START: u32 = 0x200;
const FLAG_ENCRYPTION_OLD: u32 = 0x200;
const FLAG_ENCRYPTION_NEW_MASK: u32 = 0x1400; // 0x400 (UnityCN) | 0x1000 (UsesAssetBundleEncryption)

const COMP_NONE: u32 = 0;
const COMP_LZMA: u32 = 1;
const COMP_LZ4: u32 = 2;
const COMP_LZ4HC: u32 = 3;

pub(crate) const FALLBACK_UNITY_VERSION: &str = "6000.0.65f1";

const MAX_BLOCKS_INFO_UNCOMPRESSED: usize = 64 * 1024 * 1024;
const MAX_SINGLE_BLOCK_UNCOMPRESSED: usize = 32 * 1024 * 1024;
const MAX_BLOCKS_COUNT: usize = 262_144;
const MAX_DIR_ENTRIES: usize = 65_536;
const MAX_COMPRESSION_RATIO: usize = 512;
const MAX_BLOCK_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_BLOCK_CACHE_ENTRIES: usize = 32;
const MAX_PREALLOC_VEC_CAPACITY: usize = 4096;

#[derive(Debug, Clone)]
pub struct StorageBlock {
    pub uncompressed_offset: u64,
    pub uncompressed_size: u32,
    pub compressed_offset: u64,
    pub compressed_size: u32,
    pub flags: u16,
}

#[derive(Debug, Clone)]
pub struct DirectoryEntry {
    pub offset: u64,
    pub size: u64,
    pub flags: u32,
    pub path: String,
}

#[derive(Debug)]
pub struct UnityFsHeader {
    pub signature: String,
    pub version: u32,
    pub unity_version: String,
    pub generator_version: String,
    pub file_size: u64,
    pub flags: u32,
}

pub struct UnityFsArchive {
    file: File,
    pub header: UnityFsHeader,
    pub blocks: Vec<StorageBlock>,
    pub directories: Vec<DirectoryEntry>,
    pub total_uncompressed_size: u64,
    cache: VecDeque<(usize, Vec<u8>)>,
    cache_bytes: usize,
    cache_max_bytes: usize,
    cache_max_entries: usize,
}

fn read_be_u16(buf: &[u8], pos: &mut usize) -> Result<u16> {
    let end = pos.checked_add(2).ok_or_else(|| MetaError::corrupt("u16_overflow", "offset overflow"))?;
    if end > buf.len() {
        return Err(MetaError::corrupt("eof_u16", "unexpected EOF reading u16"));
    }
    let v = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]);
    *pos = end;
    Ok(v)
}

fn read_be_u32(buf: &[u8], pos: &mut usize) -> Result<u32> {
    let end = pos.checked_add(4).ok_or_else(|| MetaError::corrupt("u32_overflow", "offset overflow"))?;
    if end > buf.len() {
        return Err(MetaError::corrupt("eof_u32", "unexpected EOF reading u32"));
    }
    let v = u32::from_be_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
    *pos = end;
    Ok(v)
}

fn read_be_i32(buf: &[u8], pos: &mut usize) -> Result<i32> {
    Ok(read_be_u32(buf, pos)? as i32)
}

fn read_be_u64(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let end = pos.checked_add(8).ok_or_else(|| MetaError::corrupt("u64_overflow", "offset overflow"))?;
    if end > buf.len() {
        return Err(MetaError::corrupt("eof_u64", "unexpected EOF reading u64"));
    }
    let v = u64::from_be_bytes([
        buf[*pos],
        buf[*pos + 1],
        buf[*pos + 2],
        buf[*pos + 3],
        buf[*pos + 4],
        buf[*pos + 5],
        buf[*pos + 6],
        buf[*pos + 7],
    ]);
    *pos = end;
    Ok(v)
}

fn read_cstr(buf: &[u8], pos: &mut usize, max_len: usize) -> Result<String> {
    let start = *pos;
    let limit = buf.len().min(start.saturating_add(max_len));
    let mut idx = start;
    while idx < limit {
        if buf[idx] == 0 {
            let s = String::from_utf8_lossy(&buf[start..idx]).into_owned();
            *pos = idx + 1;
            return Ok(s);
        }
        idx += 1;
    }
    Err(MetaError::corrupt("unterminated_cstr", "unterminated C string in UnityFS"))
}

fn read_cstr_from_file(file: &mut File, max_len: usize) -> Result<String> {
    let mut bytes = Vec::with_capacity(32);
    let mut b = [0u8; 1];
    for _ in 0..max_len {
        file.read_exact(&mut b)?;
        if b[0] == 0 {
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        bytes.push(b[0]);
    }
    Err(MetaError::corrupt("unterminated_cstr", "unterminated header C string"))
}

fn read_exact_u32_be(file: &mut File) -> Result<u32> {
    let mut b = [0u8; 4];
    file.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn read_exact_u64_be(file: &mut File) -> Result<u64> {
    let mut b = [0u8; 8];
    file.read_exact(&mut b)?;
    Ok(u64::from_be_bytes(b))
}

fn align16(pos: u64) -> u64 {
    (pos + 15) & !15
}

fn is_valid_unity_major(major: u32) -> bool {
    major == 5 || (2017..=2023).contains(&major) || (6000..=6099).contains(&major)
}

/// Parse a Unity version string into `(major, Option<minor>, Option<patch>)`.
/// Supports concrete versions (`6000.0.65f1`, `2022.3.62f2c1`, `5.6.7f1`) as well
/// as wildcard forms (`5.x.x`, `5.x`, `2022.3.x`).
fn parse_unity_version_parts(ver: &str) -> Option<(u32, Option<u32>, Option<u32>)> {
    let mut parts = ver.split('.');
    let major_s = parts.next()?;
    if major_s.is_empty() || !major_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let major: u32 = major_s.parse().ok()?;

    let minor_s = parts.next()?;
    let minor = if minor_s.eq_ignore_ascii_case("x") {
        None
    } else if !minor_s.is_empty() && minor_s.bytes().all(|b| b.is_ascii_digit()) {
        Some(minor_s.parse().ok()?)
    } else {
        return None;
    };

    let patch = match parts.next() {
        None => None,
        Some(patch_s) => {
            if patch_s.eq_ignore_ascii_case("x") {
                None
            } else {
                let digits_len = patch_s.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digits_len == 0 {
                    return None;
                }
                Some(patch_s[..digits_len].parse().ok()?)
            }
        }
    };

    if parts.next().is_some() {
        return None;
    }

    Some((major, minor, patch))
}

/// Normalize empty / `0.0.0` Unity version strings to `6000.0.65f1` and validate
/// that the major version belongs to a recognized Unity generation (`5.x`, `2017–2023`, `6000–6099`).
pub(crate) fn normalize_and_validate_unity_version(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0.0.0" {
        return Ok(FALLBACK_UNITY_VERSION.to_string());
    }
    match parse_unity_version_parts(trimmed) {
        Some((0, Some(0), Some(0))) => Ok(FALLBACK_UNITY_VERSION.to_string()),
        Some((major, _, _)) if is_valid_unity_major(major) => Ok(trimmed.to_string()),
        _ => Err(MetaError::unsupported(
            "unknown_unity_version",
            format!("unsupported or unparseable Unity version: {raw:?}"),
        )),
    }
}

/// Validate and normalize a UnityFS directory entry path, rejecting control/NUL
/// characters and `..` path traversal components.
pub(crate) fn validate_and_sanitize_dir_path(raw: &str) -> Result<String> {
    if raw.is_empty() {
        return Err(MetaError::corrupt(
            "invalid_dir_path",
            "empty directory entry path",
        ));
    }
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(MetaError::corrupt(
            "invalid_dir_path",
            format!("directory entry path contains control characters: {raw:?}"),
        ));
    }
    let mut clean_parts: Vec<&str> = Vec::new();
    for part in raw.split(['/', '\\']) {
        if part == ".." {
            return Err(MetaError::corrupt(
                "dir_path_traversal",
                format!("directory entry path contains '..' traversal: {raw:?}"),
            ));
        }
        if part.is_empty() || part == "." {
            continue;
        }
        clean_parts.push(part);
    }
    if clean_parts.is_empty() {
        return Err(MetaError::corrupt(
            "invalid_dir_path",
            format!("directory entry path has no valid components: {raw:?}"),
        ));
    }
    Ok(clean_parts.join("/"))
}

/// Bounds-checked pure-Rust LZ4 block decompressor (supports LZ4 & LZ4HC blocks).
fn decompress_lz4_block(src: &[u8], uncompressed_size: usize) -> Result<Vec<u8>> {
    let mut dst = Vec::with_capacity(uncompressed_size.min(256 * 1024));
    let mut ip = 0usize;
    let src_len = src.len();

    while ip < src_len {
        let token = src[ip];
        ip += 1;

        // Literal length
        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= src_len {
                    return Err(MetaError::corrupt("lz4_eof", "EOF reading literal length"));
                }
                let b = src[ip];
                ip += 1;
                lit_len = lit_len
                    .checked_add(b as usize)
                    .ok_or_else(|| MetaError::corrupt("lz4_overflow", "literal length overflow"))?;
                if b != 255 {
                    break;
                }
            }
        }

        let lit_end = ip
            .checked_add(lit_len)
            .ok_or_else(|| MetaError::corrupt("lz4_overflow", "literal range overflow"))?;
        if lit_end > src_len {
            return Err(MetaError::corrupt("lz4_eof", "literal extends past compressed input"));
        }
        if dst.len().saturating_add(lit_len) > uncompressed_size {
            return Err(MetaError::corrupt("lz4_overflow", "literal exceeds uncompressed size"));
        }
        dst.extend_from_slice(&src[ip..lit_end]);
        ip = lit_end;

        // Last sequence ends right after literals (no match)
        if ip >= src_len {
            break;
        }

        // Match offset (2-byte little-endian)
        if ip + 2 > src_len {
            return Err(MetaError::corrupt("lz4_eof", "EOF reading match offset"));
        }
        let offset = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > dst.len() {
            return Err(MetaError::corrupt(
                "lz4_bad_offset",
                format!("invalid LZ4 match offset {offset} at out_len {}", dst.len()),
            ));
        }

        // Match length (+ 4 minmatch)
        let mut match_len = ((token & 0x0F) as usize) + 4;
        if (token & 0x0F) == 15 {
            loop {
                if ip >= src_len {
                    return Err(MetaError::corrupt("lz4_eof", "EOF reading match length"));
                }
                let b = src[ip];
                ip += 1;
                match_len = match_len
                    .checked_add(b as usize)
                    .ok_or_else(|| MetaError::corrupt("lz4_overflow", "match length overflow"))?;
                if b != 255 {
                    break;
                }
            }
        }

        if dst.len().saturating_add(match_len) > uncompressed_size {
            return Err(MetaError::corrupt("lz4_overflow", "match exceeds uncompressed size"));
        }

        // Copy match bytes (supports overlapping RLE copies when offset < match_len)
        let mut copy_from = dst.len() - offset;
        if offset >= match_len {
            let end = copy_from + match_len;
            dst.extend_from_within(copy_from..end);
        } else {
            for _ in 0..match_len {
                let b = dst[copy_from];
                dst.push(b);
                copy_from += 1;
            }
        }
    }

    if dst.len() != uncompressed_size {
        return Err(MetaError::corrupt(
            "lz4_size_mismatch",
            format!("LZ4 output len {} != expected {}", dst.len(), uncompressed_size),
        ));
    }
    Ok(dst)
}

fn decompress_block(
    compressed: &[u8],
    uncompressed_size: usize,
    flags: u32,
    max_uncompressed: usize,
) -> Result<Vec<u8>> {
    if compressed.is_empty() && uncompressed_size > 0 {
        return Err(MetaError::corrupt(
            "empty_compressed_block",
            format!("empty compressed block for non-empty uncompressed size {uncompressed_size}"),
        ));
    }
    let comp = flags & COMPRESSION_MASK;
    match comp {
        COMP_LZMA => Err(MetaError::unsupported(
            "lzma_fallback",
            "LZMA UnityFS block delegated to UnityPy fallback",
        )),
        COMP_NONE => {
            if compressed.len() != uncompressed_size {
                return Err(MetaError::corrupt(
                    "uncompressed_size_mismatch",
                    format!(
                        "raw block len {} != expected {}",
                        compressed.len(),
                        uncompressed_size
                    ),
                ));
            }
            if uncompressed_size > max_uncompressed {
                return Err(MetaError::unsupported(
                    "uncompressed_block_too_large_for_meta",
                    format!(
                        "uncompressed block size {uncompressed_size} exceeds pure-Rust cap {max_uncompressed}; delegating to UnityPy"
                    ),
                ));
            }
            Ok(compressed.to_vec())
        }
        COMP_LZ4 | COMP_LZ4HC => {
            if uncompressed_size > max_uncompressed {
                return Err(MetaError::corrupt(
                    "block_too_large",
                    format!(
                        "uncompressed block size {uncompressed_size} exceeds limit {max_uncompressed}"
                    ),
                ));
            }
            if !compressed.is_empty() {
                let max_allowed = compressed
                    .len()
                    .saturating_mul(MAX_COMPRESSION_RATIO)
                    .max(256 * 1024);
                if uncompressed_size > max_allowed {
                    return Err(MetaError::corrupt(
                        "compression_ratio_exceeded",
                        format!(
                            "suspicious compression ratio: compressed={} uncompressed={}",
                            compressed.len(),
                            uncompressed_size
                        ),
                    ));
                }
            }
            decompress_lz4_block(compressed, uncompressed_size)
        }
        other => Err(MetaError::unsupported(
            "unsupported_compression",
            format!("unsupported UnityFS compression type {other}"),
        )),
    }
}

impl UnityFsArchive {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let actual_len = file.metadata()?.len();
        if actual_len < 32 {
            return Err(MetaError::corrupt("file_too_short", "file smaller than UnityFS header"));
        }

        let signature = read_cstr_from_file(&mut file, 32)?;
        if signature != "UnityFS" {
            return Err(MetaError::unsupported(
                "unsupported_bundle_signature",
                format!("unsupported bundle signature: {signature:?}"),
            ));
        }

        let version = read_exact_u32_be(&mut file)?;
        if !(6..=8).contains(&version) {
            return Err(MetaError::unsupported(
                "unsupported_unityfs_version",
                format!("unsupported UnityFS version {version}"),
            ));
        }
        let raw_unity_version = read_cstr_from_file(&mut file, 64)?;
        let raw_generator_version = read_cstr_from_file(&mut file, 64)?;
        let unity_version = normalize_and_validate_unity_version(&raw_unity_version)?;
        let generator_version = normalize_and_validate_unity_version(&raw_generator_version)?;
        let file_size = read_exact_u64_be(&mut file)?;
        let comp_blocks_info_size = read_exact_u32_be(&mut file)?;
        let uncomp_blocks_info_size = read_exact_u32_be(&mut file)?;
        let flags = read_exact_u32_be(&mut file)?;

        if file_size > actual_len {
            return Err(MetaError::corrupt(
                "truncated_bundle",
                format!("header file_size {file_size} exceeds actual length {actual_len}"),
            ));
        }
        if (flags & FLAG_BLOCKS_AND_DIR_COMBINED) == 0 {
            return Err(MetaError::unsupported(
                "missing_blocks_dir_info",
                "UnityFS archive lacks combined blocks & directory info flag (0x40)",
            ));
        }

        // Check if old-style UnityCN encryption flag could be set (only applies to < 2020.3.34 / 2021.3.2 / 2022.1.1)
        let parsed_gen = parse_unity_version_parts(&generator_version).ok_or_else(|| {
            MetaError::unsupported(
                "unknown_unity_version",
                format!("unparseable Unity generator version: {generator_version:?}"),
            )
        })?;
        let is_old_flags = match parsed_gen {
            (maj, min, pat) if maj < 2020 => {
                let _ = (min, pat);
                true
            }
            (2020, Some(min), pat) => min < 3 || (min == 3 && pat.is_some_and(|p| p < 34)),
            (2021, Some(min), pat) => min < 3 || (min == 3 && pat.is_some_and(|p| p < 2)),
            (2022, Some(min), pat) => min < 1 || (min == 1 && pat.is_some_and(|p| p < 1)),
            _ => false,
        };
        if (is_old_flags && (flags & FLAG_ENCRYPTION_OLD) != 0)
            || (!is_old_flags && (flags & FLAG_ENCRYPTION_NEW_MASK) != 0)
        {
            return Err(MetaError::unsupported(
                "encrypted_unityfs",
                format!("encrypted UnityFS AssetBundle (flags=0x{flags:x}) is not supported"),
            ));
        }

        let mut cur_pos = file.stream_position()?;
        if version >= 7
            || matches!(parsed_gen, (2019, Some(min), Some(pat)) if min > 4 || (min == 4 && pat >= 15))
        {
            cur_pos = align16(cur_pos);
            file.seek(SeekFrom::Start(cur_pos))?;
        }

        if (comp_blocks_info_size as usize) > MAX_BLOCKS_INFO_UNCOMPRESSED {
            return Err(MetaError::corrupt(
                "blocks_info_too_large",
                format!(
                    "compressed blocks info size {comp_blocks_info_size} exceeds limit {MAX_BLOCKS_INFO_UNCOMPRESSED}"
                ),
            ));
        }
        if (uncomp_blocks_info_size as usize) > MAX_BLOCKS_INFO_UNCOMPRESSED {
            return Err(MetaError::corrupt(
                "block_too_large",
                format!(
                    "uncompressed blocks info size {uncomp_blocks_info_size} exceeds limit {MAX_BLOCKS_INFO_UNCOMPRESSED}"
                ),
            ));
        }

        let blocks_start_pos: u64;
        let blocks_info_raw = if (flags & FLAG_BLOCKS_INFO_AT_END) != 0 {
            blocks_start_pos = cur_pos;
            let info_off = actual_len
                .checked_sub(comp_blocks_info_size as u64)
                .ok_or_else(|| MetaError::corrupt("blocks_info_eof", "blocks info size exceeds file length"))?;
            if info_off < cur_pos {
                return Err(MetaError::corrupt(
                    "blocks_info_eof",
                    "blocks info at end overlaps UnityFS header",
                ));
            }
            file.seek(SeekFrom::Start(info_off))?;
            let mut buf = vec![0u8; comp_blocks_info_size as usize];
            file.read_exact(&mut buf)?;
            buf
        } else {
            if cur_pos.saturating_add(comp_blocks_info_size as u64) > actual_len {
                return Err(MetaError::corrupt("blocks_info_eof", "blocks info extends past EOF"));
            }
            let mut buf = vec![0u8; comp_blocks_info_size as usize];
            file.read_exact(&mut buf)?;
            blocks_start_pos = file.stream_position()?;
            buf
        };

        let blocks_info = decompress_block(
            &blocks_info_raw,
            uncomp_blocks_info_size as usize,
            flags,
            MAX_BLOCKS_INFO_UNCOMPRESSED,
        )?;

        let mut bpos = 16usize; // skip 16-byte uncompressedDataHash
        if bpos > blocks_info.len() {
            return Err(MetaError::corrupt("blocks_info_short", "blocks info shorter than 16-byte hash"));
        }
        let blocks_count_i32 = read_be_i32(&blocks_info, &mut bpos)?;
        if blocks_count_i32 < 0 || (blocks_count_i32 as usize) > MAX_BLOCKS_COUNT {
            return Err(MetaError::corrupt(
                "invalid_blocks_count",
                format!("invalid block count {blocks_count_i32}"),
            ));
        }
        let blocks_count = blocks_count_i32 as usize;

        let mut data_offset = if !is_old_flags && (flags & FLAG_BLOCK_INFO_NEED_PADDING_AT_START) != 0 {
            align16(blocks_start_pos)
        } else {
            blocks_start_pos
        };

        let mut blocks = Vec::with_capacity(blocks_count.min(MAX_PREALLOC_VEC_CAPACITY));
        let mut uncomp_off: u64 = 0;
        for _ in 0..blocks_count {
            let uncomp_sz = read_be_u32(&blocks_info, &mut bpos)?;
            let comp_sz = read_be_u32(&blocks_info, &mut bpos)?;
            let bflags = read_be_u16(&blocks_info, &mut bpos)?;
            let bcomp = (bflags as u32) & COMPRESSION_MASK;
            let next_data_off = data_offset
                .checked_add(comp_sz as u64)
                .ok_or_else(|| MetaError::corrupt("block_offset_overflow", "compressed block offset overflow"))?;
            let in_file_bounds = next_data_off <= actual_len;

            // Delegate valid LZMA / unsupported-compression / >32 MiB single-block uncompressed
            // UnityFS archives to UnityPy rather than falsely flagging them Corrupt / load_failed.
            if in_file_bounds && bcomp == COMP_LZMA {
                return Err(MetaError::unsupported(
                    "lzma_fallback",
                    "LZMA UnityFS archive delegated to UnityPy fallback",
                ));
            }
            if in_file_bounds && !matches!(bcomp, COMP_NONE | COMP_LZ4 | COMP_LZ4HC) {
                return Err(MetaError::unsupported(
                    "unsupported_compression",
                    format!("unsupported UnityFS block compression {bcomp}"),
                ));
            }
            if in_file_bounds
                && bcomp == COMP_NONE
                && comp_sz == uncomp_sz
                && (uncomp_sz as usize) > MAX_SINGLE_BLOCK_UNCOMPRESSED
            {
                return Err(MetaError::unsupported(
                    "uncompressed_block_too_large_for_meta",
                    format!(
                        "uncompressed UnityFS block ({uncomp_sz} bytes) exceeds pure-Rust cap {MAX_SINGLE_BLOCK_UNCOMPRESSED}; delegating to UnityPy"
                    ),
                ));
            }
            if (uncomp_sz as usize) > MAX_SINGLE_BLOCK_UNCOMPRESSED {
                return Err(MetaError::corrupt(
                    "block_size_limit",
                    format!("block uncompressed size {uncomp_sz} exceeds cap {MAX_SINGLE_BLOCK_UNCOMPRESSED}"),
                ));
            }
            if (comp_sz as usize) > MAX_SINGLE_BLOCK_UNCOMPRESSED {
                return Err(MetaError::corrupt(
                    "block_compressed_size_limit",
                    format!("block compressed size {comp_sz} exceeds cap {MAX_SINGLE_BLOCK_UNCOMPRESSED}"),
                ));
            }
            if !in_file_bounds {
                return Err(MetaError::corrupt(
                    "block_past_eof",
                    format!("block compressed range [{data_offset}..{next_data_off}) exceeds file len {actual_len}"),
                ));
            }
            let next_uncomp_off = uncomp_off
                .checked_add(uncomp_sz as u64)
                .ok_or_else(|| MetaError::corrupt("uncomp_offset_overflow", "uncompressed offset overflow"))?;
            blocks.push(StorageBlock {
                uncompressed_offset: uncomp_off,
                uncompressed_size: uncomp_sz,
                compressed_offset: data_offset,
                compressed_size: comp_sz,
                flags: bflags,
            });
            data_offset = next_data_off;
            uncomp_off = next_uncomp_off;
        }

        let nodes_count_i32 = read_be_i32(&blocks_info, &mut bpos)?;
        if nodes_count_i32 < 0 || (nodes_count_i32 as usize) > MAX_DIR_ENTRIES {
            return Err(MetaError::corrupt(
                "invalid_dir_count",
                format!("invalid directory count {nodes_count_i32}"),
            ));
        }
        let mut directories =
            Vec::with_capacity((nodes_count_i32 as usize).min(MAX_PREALLOC_VEC_CAPACITY));
        for _ in 0..(nodes_count_i32 as usize) {
            let offset = read_be_u64(&blocks_info, &mut bpos)?;
            let size = read_be_u64(&blocks_info, &mut bpos)?;
            let dflags = read_be_u32(&blocks_info, &mut bpos)?;
            let raw_dpath = read_cstr(&blocks_info, &mut bpos, 4096)?;
            let dpath = validate_and_sanitize_dir_path(&raw_dpath)?;
            let end = offset
                .checked_add(size)
                .ok_or_else(|| MetaError::corrupt("dir_overflow", "directory entry range overflow"))?;
            if end > uncomp_off {
                return Err(MetaError::corrupt(
                    "dir_out_of_bounds",
                    format!("directory entry {dpath:?} [{offset}..{end}) exceeds uncompressed size {uncomp_off}"),
                ));
            }
            directories.push(DirectoryEntry {
                offset,
                size,
                flags: dflags,
                path: dpath,
            });
        }

        Ok(Self {
            file,
            header: UnityFsHeader {
                signature,
                version,
                unity_version,
                generator_version,
                file_size,
                flags,
            },
            blocks,
            directories,
            total_uncompressed_size: uncomp_off,
            cache: VecDeque::with_capacity(MAX_BLOCK_CACHE_ENTRIES),
            cache_bytes: 0,
            cache_max_bytes: MAX_BLOCK_CACHE_BYTES,
            cache_max_entries: MAX_BLOCK_CACHE_ENTRIES,
        })
    }

    #[cfg(test)]
    pub(crate) fn cache_stats(&self) -> (usize, usize) {
        (self.cache.len(), self.cache_bytes)
    }

    fn get_block_bytes(&mut self, block_idx: usize) -> Result<Cow<'_, [u8]>> {
        if let Some(pos) = self.cache.iter().position(|(idx, _)| *idx == block_idx) {
            if pos != self.cache.len() - 1 {
                let item = self.cache.remove(pos).unwrap();
                self.cache.push_back(item);
            }
            return Ok(Cow::Borrowed(&self.cache.back().unwrap().1));
        }

        let blk = &self.blocks[block_idx];
        if (blk.compressed_size as usize) > MAX_SINGLE_BLOCK_UNCOMPRESSED {
            return Err(MetaError::corrupt(
                "block_compressed_size_limit",
                format!(
                    "block compressed size {} exceeds cap {MAX_SINGLE_BLOCK_UNCOMPRESSED}",
                    blk.compressed_size
                ),
            ));
        }
        if (blk.uncompressed_size as usize) > MAX_SINGLE_BLOCK_UNCOMPRESSED {
            return Err(MetaError::corrupt(
                "block_size_limit",
                format!(
                    "block uncompressed size {} exceeds cap {MAX_SINGLE_BLOCK_UNCOMPRESSED}",
                    blk.uncompressed_size
                ),
            ));
        }
        self.file.seek(SeekFrom::Start(blk.compressed_offset))?;
        let mut comp = vec![0u8; blk.compressed_size as usize];
        self.file.read_exact(&mut comp)?;
        let raw = decompress_block(
            &comp,
            blk.uncompressed_size as usize,
            blk.flags as u32,
            MAX_SINGLE_BLOCK_UNCOMPRESSED,
        )?;
        if raw.len() > self.cache_max_bytes {
            return Ok(Cow::Owned(raw));
        }
        while !self.cache.is_empty()
            && (self.cache.len() >= self.cache_max_entries
                || self.cache_bytes.saturating_add(raw.len()) > self.cache_max_bytes)
        {
            if let Some((_, evicted)) = self.cache.pop_front() {
                self.cache_bytes = self.cache_bytes.saturating_sub(evicted.len());
            }
        }
        self.cache_bytes = self.cache_bytes.saturating_add(raw.len());
        self.cache.push_back((block_idx, raw));
        Ok(Cow::Borrowed(&self.cache.back().unwrap().1))
    }

    /// Bounded random read over the virtual uncompressed block stream.
    pub fn read_at(&mut self, offset: u64, len: usize) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| MetaError::corrupt("read_overflow", "virtual read offset overflow"))?;
        if end > self.total_uncompressed_size {
            return Err(MetaError::corrupt(
                "read_past_virtual_eof",
                format!(
                    "read [{offset}..{end}) exceeds virtual bundle size {}",
                    self.total_uncompressed_size
                ),
            ));
        }

        let mut out = vec![0u8; len];
        let mut written = 0usize;
        let mut cur = offset;

        // Binary search for starting block
        let mut bidx = match self.blocks.binary_search_by(|b| {
            let b_end = b.uncompressed_offset + b.uncompressed_size as u64;
            if cur < b.uncompressed_offset {
                std::cmp::Ordering::Greater
            } else if cur >= b_end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        }) {
            Ok(i) => i,
            Err(_) => {
                return Err(MetaError::corrupt(
                    "block_lookup_failed",
                    format!("offset {cur} not mapped to any storage block"),
                ))
            }
        };

        while written < len {
            if bidx >= self.blocks.len() {
                return Err(MetaError::corrupt("block_chain_eof", "ran out of storage blocks"));
            }
            let b_start = self.blocks[bidx].uncompressed_offset;
            let b_len = self.blocks[bidx].uncompressed_size as usize;
            let in_block = (cur - b_start) as usize;
            let avail = b_len.saturating_sub(in_block);
            let take = avail.min(len - written);
            if take == 0 {
                bidx += 1;
                continue;
            }
            let bytes = self.get_block_bytes(bidx)?;
            out[written..written + take].copy_from_slice(&bytes[in_block..in_block + take]);
            written += take;
            cur += take as u64;
            bidx += 1;
        }
        Ok(out)
    }

    /// Stream every storage block in order with bounded memory and compute the
    /// standard IEEE CRC32 over the decompressed block stream.
    ///
    /// Empirically verified against HBR Addressables bundles: Unity's
    /// `AssetBundleRequestOptions.Crc` matches this uncompressed-block CRC32.
    pub fn compute_decompressed_crc32(&mut self) -> Result<u32> {
        let mut hasher = crc32fast::Hasher::new();
        let count = self.blocks.len();
        for bidx in 0..count {
            let blk = &self.blocks[bidx];
            if (blk.compressed_size as usize) > MAX_SINGLE_BLOCK_UNCOMPRESSED {
                return Err(MetaError::corrupt(
                    "block_compressed_size_limit",
                    format!(
                        "block compressed size {} exceeds cap {MAX_SINGLE_BLOCK_UNCOMPRESSED}",
                        blk.compressed_size
                    ),
                ));
            }
            if (blk.uncompressed_size as usize) > MAX_SINGLE_BLOCK_UNCOMPRESSED {
                return Err(MetaError::corrupt(
                    "block_size_limit",
                    format!(
                        "block uncompressed size {} exceeds cap {MAX_SINGLE_BLOCK_UNCOMPRESSED}",
                        blk.uncompressed_size
                    ),
                ));
            }
            self.file.seek(SeekFrom::Start(blk.compressed_offset))?;
            let mut comp = vec![0u8; blk.compressed_size as usize];
            self.file.read_exact(&mut comp)?;
            let raw = decompress_block(
                &comp,
                blk.uncompressed_size as usize,
                blk.flags as u32,
                MAX_SINGLE_BLOCK_UNCOMPRESSED,
            )?;
            hasher.update(&raw);
        }
        Ok(hasher.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_bundle_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hbr_unityfs_tests_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir.join(name)
    }

    fn build_unityfs_with_blocks(
        unity_ver: &str,
        gen_ver: &str,
        flags: u32,
        blocks: &[(u32, u32, u16, &[u8])],
        dirs: &[(u64, u64, u32, &str)],
    ) -> Vec<u8> {
        let mut blocks_info = Vec::new();
        blocks_info.extend_from_slice(&[0u8; 16]); // hash
        blocks_info.extend_from_slice(&(blocks.len() as i32).to_be_bytes());
        for (uncomp_sz, comp_sz, bflags, _) in blocks {
            blocks_info.extend_from_slice(&uncomp_sz.to_be_bytes());
            blocks_info.extend_from_slice(&comp_sz.to_be_bytes());
            blocks_info.extend_from_slice(&bflags.to_be_bytes());
        }
        blocks_info.extend_from_slice(&(dirs.len() as i32).to_be_bytes());
        for (off, sz, dflags, dpath) in dirs {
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
        let file_size_pos = hdr.len();
        hdr.extend_from_slice(&0u64.to_be_bytes());
        hdr.extend_from_slice(&(blocks_info.len() as u32).to_be_bytes());
        hdr.extend_from_slice(&(blocks_info.len() as u32).to_be_bytes());
        hdr.extend_from_slice(&flags.to_be_bytes());
        while !hdr.len().is_multiple_of(16) {
            hdr.push(0);
        }

        let mut out = hdr;
        out.extend_from_slice(&blocks_info);
        for (_, _, _, payload) in blocks {
            out.extend_from_slice(payload);
        }
        let total_len = out.len() as u64;
        out[file_size_pos..file_size_pos + 8].copy_from_slice(&total_len.to_be_bytes());
        out
    }

    #[test]
    fn rejects_huge_comp_blocks_info_size_before_alloc() {
        let p = temp_bundle_path("huge_blocks_info.bundle");
        let mut raw = Vec::new();
        raw.extend_from_slice(b"UnityFS\0");
        raw.extend_from_slice(&8u32.to_be_bytes());
        raw.extend_from_slice(b"5.x.x\0");
        raw.extend_from_slice(b"0.0.0\0");
        raw.extend_from_slice(&64u64.to_be_bytes()); // file_size
        raw.extend_from_slice(&(128u32 * 1024 * 1024).to_be_bytes()); // comp_blocks_info_size = 128 MiB
        raw.extend_from_slice(&64u32.to_be_bytes()); // uncomp_blocks_info_size
        raw.extend_from_slice(&FLAG_BLOCKS_AND_DIR_COMBINED.to_be_bytes());
        raw.resize(64, 0);
        std::fs::write(&p, &raw).unwrap();

        let err = UnityFsArchive::open(&p).err().unwrap();
        assert!(matches!(err, MetaError::Corrupt { code: "blocks_info_too_large", .. }));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn rejects_huge_block_compressed_size_in_open_and_reads() {
        // 1) open() rejects compressed_size > MAX_SINGLE_BLOCK_UNCOMPRESSED
        let p1 = temp_bundle_path("huge_comp_blk_open.bundle");
        let raw1 = build_unityfs_with_blocks(
            "5.x.x",
            "0.0.0",
            FLAG_BLOCKS_AND_DIR_COMBINED,
            &[(16, (MAX_SINGLE_BLOCK_UNCOMPRESSED as u32) + 1, 0, &[])],
            &[],
        );
        std::fs::write(&p1, &raw1).unwrap();
        let err = UnityFsArchive::open(&p1).err().unwrap();
        assert!(matches!(
            err,
            MetaError::Corrupt {
                code: "block_compressed_size_limit",
                ..
            }
        ));
        let _ = std::fs::remove_file(&p1);

        // 2) get_block_bytes and compute_decompressed_crc32 enforce cap even if blocks are mutated
        let p2 = temp_bundle_path("huge_comp_blk_mut.bundle");
        let payload = vec![0xAAu8; 32];
        let raw2 = build_unityfs_with_blocks(
            "5.x.x",
            "0.0.0",
            FLAG_BLOCKS_AND_DIR_COMBINED,
            &[(32, 32, 0, &payload)],
            &[(0, 32, 0, "CAB-test")],
        );
        std::fs::write(&p2, &raw2).unwrap();
        let mut archive = UnityFsArchive::open(&p2).unwrap();
        archive.blocks[0].compressed_size = (MAX_SINGLE_BLOCK_UNCOMPRESSED as u32) + 4;
        assert!(matches!(
            archive.read_at(0, 8),
            Err(MetaError::Corrupt {
                code: "block_compressed_size_limit",
                ..
            })
        ));
        assert!(matches!(
            archive.compute_decompressed_crc32(),
            Err(MetaError::Corrupt {
                code: "block_compressed_size_limit",
                ..
            })
        ));
        let _ = std::fs::remove_file(&p2);
    }

    #[test]
    fn rejects_empty_compressed_block_with_nonzero_uncompressed() {
        for comp in [COMP_NONE, COMP_LZ4, COMP_LZ4HC, COMP_LZMA] {
            let err = decompress_block(&[], 128, comp, MAX_SINGLE_BLOCK_UNCOMPRESSED).unwrap_err();
            assert!(matches!(
                err,
                MetaError::Corrupt {
                    code: "empty_compressed_block",
                    ..
                }
            ));
        }
        // Empty compressed with 0 uncompressed is allowed
        assert!(decompress_block(&[], 0, COMP_NONE, MAX_SINGLE_BLOCK_UNCOMPRESSED)
            .unwrap()
            .is_empty());
        assert!(decompress_block(&[], 0, COMP_LZ4, MAX_SINGLE_BLOCK_UNCOMPRESSED)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn block_cache_enforces_byte_and_entry_limits() {
        // Test entry cap (32 entries) with 40 tiny blocks
        let p_entries = temp_bundle_path("cache_entries.bundle");
        let tiny_payload = vec![0x42u8; 64];
        let tiny_blocks: Vec<(u32, u32, u16, &[u8])> = (0..40)
            .map(|_| (64u32, 64u32, 0u16, tiny_payload.as_slice()))
            .collect();
        let raw_entries = build_unityfs_with_blocks(
            "5.x.x",
            "0.0.0",
            FLAG_BLOCKS_AND_DIR_COMBINED,
            &tiny_blocks,
            &[],
        );
        std::fs::write(&p_entries, &raw_entries).unwrap();
        let mut arch = UnityFsArchive::open(&p_entries).unwrap();
        for i in 0..40u64 {
            let b = arch.read_at(i * 64, 64).unwrap();
            assert_eq!(b[0], 0x42);
        }
        let (len, bytes) = arch.cache_stats();
        assert!(len <= MAX_BLOCK_CACHE_ENTRIES);
        assert_eq!(len, MAX_BLOCK_CACHE_ENTRIES);
        assert_eq!(bytes, MAX_BLOCK_CACHE_ENTRIES * 64);
        let _ = std::fs::remove_file(&p_entries);

        // Test byte cap (16 MiB) with 4 blocks of 5 MiB each (20 MiB total)
        let p_bytes = temp_bundle_path("cache_bytes.bundle");
        let blk_sz = 5 * 1024 * 1024usize;
        let big_payload = vec![0x5Au8; blk_sz];
        let big_blocks: Vec<(u32, u32, u16, &[u8])> = (0..4)
            .map(|_| (blk_sz as u32, blk_sz as u32, 0u16, big_payload.as_slice()))
            .collect();
        let raw_bytes = build_unityfs_with_blocks(
            "5.x.x",
            "6000.0.65f1",
            FLAG_BLOCKS_AND_DIR_COMBINED,
            &big_blocks,
            &[],
        );
        std::fs::write(&p_bytes, &raw_bytes).unwrap();
        let mut arch_big = UnityFsArchive::open(&p_bytes).unwrap();
        for i in 0..4u64 {
            let b = arch_big.read_at(i * (blk_sz as u64), 16).unwrap();
            assert_eq!(b[0], 0x5A);
            let (clen, cbytes) = arch_big.cache_stats();
            assert!(cbytes <= MAX_BLOCK_CACHE_BYTES);
            assert!(clen <= 3);
        }
        let (final_len, final_bytes) = arch_big.cache_stats();
        assert_eq!(final_len, 3);
        assert_eq!(final_bytes, 3 * blk_sz);
        let _ = std::fs::remove_file(&p_bytes);
    }

    #[test]
    fn rejects_encryption_flags_0x1000_0x400_and_old_0x200() {
        for (gen_ver, enc_flag, fname) in [
            ("0.0.0", 0x1000u32, "enc_0x1000.bundle"),
            ("6000.0.65f1", 0x400u32, "enc_0x400.bundle"),
            ("2019.4.15f1", 0x200u32, "enc_old_0x200.bundle"),
        ] {
            let p = temp_bundle_path(fname);
            let raw = build_unityfs_with_blocks(
                "5.x.x",
                gen_ver,
                FLAG_BLOCKS_AND_DIR_COMBINED | enc_flag,
                &[],
                &[],
            );
            std::fs::write(&p, &raw).unwrap();
            let err = UnityFsArchive::open(&p).err().unwrap();
            assert!(
                matches!(err, MetaError::Unsupported { code: "encrypted_unityfs", .. }),
                "expected encrypted_unityfs for {fname}, got {err:?}"
            );
            let _ = std::fs::remove_file(&p);
        }
    }

    #[test]
    fn normalizes_0_0_0_and_validates_unity_versions() {
        assert_eq!(normalize_and_validate_unity_version("").unwrap(), "6000.0.65f1");
        assert_eq!(normalize_and_validate_unity_version("0.0.0").unwrap(), "6000.0.65f1");
        assert_eq!(normalize_and_validate_unity_version("5.x.x").unwrap(), "5.x.x");
        assert_eq!(normalize_and_validate_unity_version("2022.3.x").unwrap(), "2022.3.x");
        assert_eq!(normalize_and_validate_unity_version("6000.0.65f1").unwrap(), "6000.0.65f1");
        assert_eq!(normalize_and_validate_unity_version("2017.4.40f1").unwrap(), "2017.4.40f1");

        for bad in ["bogus", "4.7.2f1", "6.0.0f1", "2016.4.0f1", "2024.1.0f1", "6100.0.0", "0.1.0"] {
            let err = normalize_and_validate_unity_version(bad).unwrap_err();
            assert!(
                matches!(err, MetaError::Unsupported { code: "unknown_unity_version", .. }),
                "expected unknown_unity_version for {bad:?}, got {err:?}"
            );
        }

        // End-to-end UnityFS header check
        let p_ok = temp_bundle_path("ver_0_0_0.bundle");
        let raw_ok = build_unityfs_with_blocks(
            "0.0.0",
            "0.0.0",
            FLAG_BLOCKS_AND_DIR_COMBINED,
            &[],
            &[],
        );
        std::fs::write(&p_ok, &raw_ok).unwrap();
        let arch = UnityFsArchive::open(&p_ok).unwrap();
        assert_eq!(arch.header.unity_version, "6000.0.65f1");
        assert_eq!(arch.header.generator_version, "6000.0.65f1");
        let _ = std::fs::remove_file(&p_ok);

        let p_bad = temp_bundle_path("ver_bad.bundle");
        let raw_bad = build_unityfs_with_blocks(
            "5.x.x",
            "9999.0.0",
            FLAG_BLOCKS_AND_DIR_COMBINED,
            &[],
            &[],
        );
        std::fs::write(&p_bad, &raw_bad).unwrap();
        let err = UnityFsArchive::open(&p_bad).err().unwrap();
        assert!(matches!(
            err,
            MetaError::Unsupported {
                code: "unknown_unity_version",
                ..
            }
        ));
        let _ = std::fs::remove_file(&p_bad);
    }

    #[test]
    fn rejects_dir_path_traversal_and_control_chars() {
        assert_eq!(
            validate_and_sanitize_dir_path("archive:/CAB-1/CAB-1").unwrap(),
            "archive:/CAB-1/CAB-1"
        );
        let sep = char::from(92).to_string();
        assert_eq!(
            validate_and_sanitize_dir_path(&["dir", "sub", "CAB-1"].join(&sep)).unwrap(),
            "dir/sub/CAB-1"
        );
        assert!(matches!(
            validate_and_sanitize_dir_path("../evil/CAB-1"),
            Err(MetaError::Corrupt { code: "dir_path_traversal", .. })
        ));
        assert!(matches!(
            validate_and_sanitize_dir_path(&["foo", "..", "bar"].join(&sep)),
            Err(MetaError::Corrupt { code: "dir_path_traversal", .. })
        ));
        assert!(matches!(
            validate_and_sanitize_dir_path("CAB-1\nnewline"),
            Err(MetaError::Corrupt { code: "invalid_dir_path", .. })
        ));
        assert!(matches!(
            validate_and_sanitize_dir_path("CAB-1\0nul"),
            Err(MetaError::Corrupt { code: "invalid_dir_path", .. })
        ));
    }
}
