//! Bounded UnityFS v6/v7/v8 reader with on-demand block-level decompression.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::{MetaError, Result};

const COMPRESSION_MASK: u32 = 0x3F;
const FLAG_BLOCKS_AND_DIR_COMBINED: u32 = 0x40;
const FLAG_BLOCKS_INFO_AT_END: u32 = 0x80;
const FLAG_BLOCK_INFO_NEED_PADDING_AT_START: u32 = 0x200;

const COMP_NONE: u32 = 0;
const COMP_LZMA: u32 = 1;
const COMP_LZ4: u32 = 2;
const COMP_LZ4HC: u32 = 3;

const MAX_BLOCKS_INFO_UNCOMPRESSED: usize = 64 * 1024 * 1024;
const MAX_SINGLE_BLOCK_UNCOMPRESSED: usize = 32 * 1024 * 1024;
const MAX_BLOCKS_COUNT: usize = 262_144;
const MAX_DIR_ENTRIES: usize = 65_536;
const MAX_COMPRESSION_RATIO: usize = 512;
const DEFAULT_BLOCK_CACHE_CAPACITY: usize = 16;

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
    cache_cap: usize,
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

fn parse_unity_major_minor_patch(ver: &str) -> Option<(u32, u32, u32)> {
    let mut parts = ver.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch_part = parts.next()?;
    let patch_digits: String = patch_part.chars().take_while(|c| c.is_ascii_digit()).collect();
    let patch: u32 = patch_digits.parse().ok()?;
    Some((major, minor, patch))
}

/// Bounds-checked pure-Rust LZ4 block decompressor (supports LZ4 & LZ4HC blocks).
fn decompress_lz4_block(src: &[u8], uncompressed_size: usize) -> Result<Vec<u8>> {
    let mut dst = Vec::with_capacity(uncompressed_size);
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
    if uncompressed_size > max_uncompressed {
        return Err(MetaError::corrupt(
            "block_too_large",
            format!("uncompressed block size {uncompressed_size} exceeds limit {max_uncompressed}"),
        ));
    }
    let comp = flags & COMPRESSION_MASK;
    if comp != COMP_NONE && !compressed.is_empty() {
        let max_allowed = compressed.len().saturating_mul(MAX_COMPRESSION_RATIO).max(256 * 1024);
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
    match comp {
        COMP_NONE => {
            if compressed.len() != uncompressed_size {
                return Err(MetaError::corrupt(
                    "uncompressed_size_mismatch",
                    format!("raw block len {} != expected {}", compressed.len(), uncompressed_size),
                ));
            }
            Ok(compressed.to_vec())
        }
        COMP_LZ4 | COMP_LZ4HC => decompress_lz4_block(compressed, uncompressed_size),
        COMP_LZMA => Err(MetaError::unsupported(
            "lzma_fallback",
            "LZMA UnityFS block delegated to UnityPy fallback",
        )),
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
        let unity_version = read_cstr_from_file(&mut file, 64)?;
        let generator_version = read_cstr_from_file(&mut file, 64)?;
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
        let parsed_gen = parse_unity_major_minor_patch(&generator_version);
        let is_old_flags = match parsed_gen {
            Some((0, 0, 0)) | None => false, // HBR clears generator_version to 0.0.0 -> Unity 6000.0.65f1
            Some((maj, min, pat)) => {
                maj < 2020
                    || (maj == 2020 && (min < 3 || (min == 3 && pat < 34)))
                    || (maj == 2021 && (min < 3 || (min == 3 && pat < 2)))
                    || (maj == 2022 && (min < 1 || (min == 1 && pat < 1)))
            }
        };
        if (is_old_flags && (flags & 0x200) != 0) || (!is_old_flags && (flags & 0x400) != 0) {
            return Err(MetaError::unsupported(
                "encrypted_unityfs",
                "UnityCN encrypted AssetBundle is not supported",
            ));
        }

        let mut cur_pos = file.stream_position()?;
        if version >= 7
            || matches!(parsed_gen, Some((2019, min, pat)) if min > 4 || (min == 4 && pat >= 15))
        {
            cur_pos = align16(cur_pos);
            file.seek(SeekFrom::Start(cur_pos))?;
        }

        let blocks_start_pos: u64;
        let blocks_info_raw = if (flags & FLAG_BLOCKS_INFO_AT_END) != 0 {
            blocks_start_pos = cur_pos;
            let info_off = actual_len
                .checked_sub(comp_blocks_info_size as u64)
                .ok_or_else(|| MetaError::corrupt("blocks_info_eof", "blocks info size exceeds file length"))?;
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

        let mut blocks = Vec::with_capacity(blocks_count);
        let mut uncomp_off: u64 = 0;
        for _ in 0..blocks_count {
            let uncomp_sz = read_be_u32(&blocks_info, &mut bpos)?;
            let comp_sz = read_be_u32(&blocks_info, &mut bpos)?;
            let bflags = read_be_u16(&blocks_info, &mut bpos)?;
            if (uncomp_sz as usize) > MAX_SINGLE_BLOCK_UNCOMPRESSED {
                return Err(MetaError::corrupt(
                    "block_size_limit",
                    format!("block uncompressed size {uncomp_sz} exceeds cap"),
                ));
            }
            let next_data_off = data_offset
                .checked_add(comp_sz as u64)
                .ok_or_else(|| MetaError::corrupt("block_offset_overflow", "compressed block offset overflow"))?;
            if next_data_off > actual_len {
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
        let mut directories = Vec::with_capacity(nodes_count_i32 as usize);
        for _ in 0..(nodes_count_i32 as usize) {
            let offset = read_be_u64(&blocks_info, &mut bpos)?;
            let size = read_be_u64(&blocks_info, &mut bpos)?;
            let dflags = read_be_u32(&blocks_info, &mut bpos)?;
            let dpath = read_cstr(&blocks_info, &mut bpos, 4096)?;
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
            cache: VecDeque::with_capacity(DEFAULT_BLOCK_CACHE_CAPACITY),
            cache_cap: DEFAULT_BLOCK_CACHE_CAPACITY,
        })
    }

    fn get_block_bytes(&mut self, block_idx: usize) -> Result<&[u8]> {
        if let Some(pos) = self.cache.iter().position(|(idx, _)| *idx == block_idx) {
            if pos != self.cache.len() - 1 {
                let item = self.cache.remove(pos).unwrap();
                self.cache.push_back(item);
            }
            return Ok(&self.cache.back().unwrap().1);
        }

        let blk = &self.blocks[block_idx];
        self.file.seek(SeekFrom::Start(blk.compressed_offset))?;
        let mut comp = vec![0u8; blk.compressed_size as usize];
        self.file.read_exact(&mut comp)?;
        let raw = decompress_block(
            &comp,
            blk.uncompressed_size as usize,
            blk.flags as u32,
            MAX_SINGLE_BLOCK_UNCOMPRESSED,
        )?;
        if self.cache.len() >= self.cache_cap {
            self.cache.pop_front();
        }
        self.cache.push_back((block_idx, raw));
        Ok(&self.cache.back().unwrap().1)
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
