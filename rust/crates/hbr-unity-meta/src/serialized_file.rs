//! Bounded SerializedFile metadata and AssetBundle m_Container reader.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{MetaError, Result};
use crate::unityfs::{DirectoryEntry, UnityFsArchive};

const DIR_FLAG_SERIALIZED_FILE: u32 = 0x4;
const CLASS_ID_TEXT_ASSET: i32 = 49;
const CLASS_ID_MONO_BEHAVIOUR: i32 = 114;
const CLASS_ID_ASSET_BUNDLE: i32 = 142;
const MAX_TEXT_ASSET_BYTES: usize = 64 * 1024 * 1024;

const MAX_METADATA_BYTES: usize = 64 * 1024 * 1024;
const MAX_TYPE_COUNT: usize = 131_072;
const MAX_OBJECT_COUNT: usize = 2_000_000;
const MAX_EXTERNALS_COUNT: usize = 65_536;
const MAX_TYPETREE_NODES: usize = 131_072;
const MAX_ASSETBUNDLE_OBJECT_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectMeta {
    /// Decimal string to preserve signed 64-bit PathID across JSON/JS boundaries.
    pub path_id: String,
    pub class_id: i32,
    pub byte_offset: u64,
    pub byte_size: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalRefMeta {
    pub ref_index: i32,
    pub cab: Option<String>,
    pub path: Option<String>,
    pub guid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerEntryMeta {
    pub container_path: String,
    pub target_file_ref: i32,
    pub target_path_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerializedFileMeta {
    pub internal_name: String,
    pub format_version: u32,
    pub unity_version: String,
    pub target_platform: i32,
    pub objects: Vec<ObjectMeta>,
    pub external_refs: Vec<ExternalRefMeta>,
    pub containers: Vec<ContainerEntryMeta>,
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
    big_endian: bool,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8], big_endian: bool) -> Self {
        Self {
            buf,
            pos: 0,
            big_endian,
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| MetaError::corrupt("sf_offset_overflow", "offset overflow"))?;
        if end > self.buf.len() {
            return Err(MetaError::corrupt(
                "sf_eof",
                format!("read [{}, {}) exceeds buffer len {}", self.pos, end, self.buf.len()),
            ));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn skip(&mut self, n: usize) -> Result<()> {
        let _ = self.take(n)?;
        Ok(())
    }

    fn align4(&mut self) -> Result<()> {
        let rem = self.pos & 3;
        if rem != 0 {
            self.skip(4 - rem)?;
        }
        Ok(())
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }

    fn i16(&mut self) -> Result<i16> {
        let b = self.take(2)?;
        Ok(if self.big_endian {
            i16::from_be_bytes([b[0], b[1]])
        } else {
            i16::from_le_bytes([b[0], b[1]])
        })
    }

    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(if self.big_endian {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        })
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(self.u32()? as i32)
    }

    fn i64(&mut self) -> Result<i64> {
        let b = self.take(8)?;
        Ok(if self.big_endian {
            i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
        } else {
            i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
        })
    }

    fn cstr(&mut self, max_len: usize) -> Result<String> {
        let start = self.pos;
        let limit = self.buf.len().min(start.saturating_add(max_len));
        let mut idx = start;
        while idx < limit {
            if self.buf[idx] == 0 {
                let s = String::from_utf8_lossy(&self.buf[start..idx]).into_owned();
                self.pos = idx + 1;
                return Ok(s);
            }
            idx += 1;
        }
        Err(MetaError::corrupt("sf_unterminated_cstr", "unterminated C string in SerializedFile"))
    }

    fn aligned_string(&mut self, max_len: usize) -> Result<String> {
        let len_i32 = self.i32()?;
        if len_i32 < 0 || (len_i32 as usize) > max_len {
            return Err(MetaError::corrupt(
                "sf_aligned_string_len",
                format!("invalid aligned string length {len_i32}"),
            ));
        }
        let raw = self.take(len_i32 as usize)?;
        let s = String::from_utf8_lossy(raw).into_owned();
        self.align4()?;
        Ok(s)
    }
}

fn extract_cab_name(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if &bytes[i..i + 4] == b"CAB-" {
            let mut j = i + 4;
            while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            if j > i + 4 {
                return Some(path[i..j].to_string());
            }
        }
        i += 1;
    }
    None
}

fn format_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn skip_serialized_type(
    cur: &mut Cursor<'_>,
    version: u32,
    enable_type_tree: bool,
    is_ref_type: bool,
) -> Result<i32> {
    let class_id = cur.i32()?;
    if version >= 16 {
        let _is_stripped = cur.bool()?;
    }
    let script_type_index = if version >= 17 { cur.i16()? } else { -1 };
    if version >= 13 {
        let has_script_id = (is_ref_type && script_type_index >= 0)
            || (version < 16 && class_id < 0)
            || (version >= 16 && class_id == CLASS_ID_MONO_BEHAVIOUR);
        if has_script_id {
            cur.skip(16)?;
        }
        cur.skip(16)?; // old_type_hash
    }
    if enable_type_tree {
        if version >= 12 || version == 10 {
            let node_count = cur.i32()?;
            let str_buf_size = cur.i32()?;
            if node_count < 0 || (node_count as usize) > MAX_TYPETREE_NODES || str_buf_size < 0 {
                return Err(MetaError::corrupt(
                    "invalid_typetree",
                    format!("invalid TypeTree counts nodes={node_count} str_buf={str_buf_size}"),
                ));
            }
            let node_stride: usize = if version >= 19 { 32 } else { 24 };
            let nodes_bytes = (node_count as usize)
                .checked_mul(node_stride)
                .ok_or_else(|| MetaError::corrupt("typetree_overflow", "TypeTree byte size overflow"))?;
            cur.skip(nodes_bytes)?;
            cur.skip(str_buf_size as usize)?;
        } else {
            return Err(MetaError::unsupported(
                "legacy_typetree",
                format!("SerializedFile version {version} legacy TypeTree not supported"),
            ));
        }

        if version >= 21 {
            if is_ref_type {
                let _cls = cur.cstr(1024)?;
                let _ns = cur.cstr(1024)?;
                let _asm = cur.cstr(1024)?;
            } else {
                let dep_count = cur.i32()?;
                if dep_count < 0 || (dep_count as usize) > MAX_TYPE_COUNT {
                    return Err(MetaError::corrupt(
                        "invalid_type_deps",
                        format!("invalid type_dependencies count {dep_count}"),
                    ));
                }
                cur.skip((dep_count as usize) * 4)?;
            }
        }
    }
    Ok(class_id)
}

fn parse_asset_bundle_containers(
    raw: &[u8],
    big_endian: bool,
) -> Result<Vec<ContainerEntryMeta>> {
    let mut cur = Cursor::new(raw, big_endian);
    let _name = cur.aligned_string(65_536)?;

    // m_PreloadTable: vector<PPtr<Object>> where each PPtr is (file_id: i32, path_id: i64)
    let preload_count = cur.i32()?;
    if preload_count < 0 || (preload_count as usize) > MAX_OBJECT_COUNT {
        return Err(MetaError::corrupt(
            "invalid_preload_count",
            format!("invalid m_PreloadTable count {preload_count}"),
        ));
    }
    let preload_bytes = (preload_count as usize)
        .checked_mul(12)
        .ok_or_else(|| MetaError::corrupt("preload_overflow", "m_PreloadTable size overflow"))?;
    cur.skip(preload_bytes)?;

    // m_Container: vector<pair<string, AssetInfo>>
    // AssetInfo = { preloadIndex: i32, preloadSize: i32, asset: PPtr{ fileID: i32, pathID: i64 } }
    let container_count = cur.i32()?;
    if container_count < 0 || (container_count as usize) > MAX_OBJECT_COUNT {
        return Err(MetaError::corrupt(
            "invalid_container_count",
            format!("invalid m_Container count {container_count}"),
        ));
    }
    let mut out = Vec::with_capacity((container_count as usize).min(4096));
    for _ in 0..(container_count as usize) {
        let key = cur.aligned_string(65_536)?;
        let _preload_index = cur.i32()?;
        let _preload_size = cur.i32()?;
        let file_id = cur.i32()?;
        let path_id = cur.i64()?;
        if !key.is_empty() {
            out.push(ContainerEntryMeta {
                container_path: key,
                target_file_ref: file_id,
                target_path_id: path_id.to_string(),
            });
        }
    }
    Ok(out)
}

/// Parse one SerializedFile directory entry inside a UnityFS archive using bounded block reads.
pub fn parse_serialized_file_entry(
    archive: &mut UnityFsArchive,
    entry: &DirectoryEntry,
) -> Result<Option<SerializedFileMeta>> {
    // Skip streaming resource payloads (.resS / .resource) and non-SerializedFile entries
    if (entry.flags & DIR_FLAG_SERIALIZED_FILE) == 0 {
        return Ok(None);
    }
    if entry.size < 20 {
        return Ok(None);
    }

    // Read fixed 48-byte header prefix (enough for both legacy 20B and v22 48B header)
    let hdr_read_len = (entry.size as usize).min(48);
    let hdr_bytes = archive.read_at(entry.offset, hdr_read_len)?;
    let mut hcur = Cursor::new(&hdr_bytes, true); // SerializedFile header is always big-endian
    let mut metadata_size = hcur.u32()? as u64;
    let mut file_size = hcur.u32()? as u64;
    let version = hcur.u32()?;
    let mut data_offset = hcur.u32()? as u64;

    if !(17..=22).contains(&version) {
        return Err(MetaError::unsupported(
            "unsupported_sf_version",
            format!("SerializedFile format version {version} in {:?} is outside supported range 17..=22", entry.path),
        ));
    }

    let big_endian = hcur.bool()?;
    hcur.skip(3)?; // reserved
    if version >= 22 {
        if hdr_bytes.len() < 48 {
            return Err(MetaError::corrupt("sf_v22_header_short", "v22 SerializedFile header < 48 bytes"));
        }
        metadata_size = hcur.u32()? as u64;
        file_size = hcur.i64()? as u64;
        data_offset = hcur.i64()? as u64;
        let _unknown = hcur.i64()?;
    }
    let header_len = hcur.pos as u64;

    if file_size > entry.size {
        return Err(MetaError::corrupt(
            "sf_file_size_exceeds_entry",
            format!("SerializedFile header file_size {file_size} > entry size {}", entry.size),
        ));
    }
    if metadata_size == 0 || (metadata_size as usize) > MAX_METADATA_BYTES {
        return Err(MetaError::corrupt(
            "sf_metadata_size_invalid",
            format!("invalid SerializedFile metadata size {metadata_size}"),
        ));
    }
    if header_len.saturating_add(metadata_size) > entry.size {
        return Err(MetaError::corrupt(
            "sf_metadata_past_eof",
            "SerializedFile metadata extends past directory entry",
        ));
    }

    // Read ONLY the metadata block (skipping all texture/mesh payload blocks!)
    let meta_bytes = archive.read_at(entry.offset + header_len, metadata_size as usize)?;
    let mut cur = Cursor::new(&meta_bytes, big_endian);

    let unity_version = cur.cstr(128)?;
    let target_platform = cur.i32()?;
    let enable_type_tree = cur.bool()?;

    // Types table
    let type_count_i32 = cur.i32()?;
    if type_count_i32 < 0 || (type_count_i32 as usize) > MAX_TYPE_COUNT {
        return Err(MetaError::corrupt(
            "sf_type_count",
            format!("invalid type count {type_count_i32}"),
        ));
    }
    let mut type_class_ids = Vec::with_capacity(type_count_i32 as usize);
    for _ in 0..(type_count_i32 as usize) {
        let cid = skip_serialized_type(&mut cur, version, enable_type_tree, false)?;
        type_class_ids.push(cid);
    }

    // Objects table
    let obj_count_i32 = cur.i32()?;
    if obj_count_i32 < 0 || (obj_count_i32 as usize) > MAX_OBJECT_COUNT {
        return Err(MetaError::corrupt(
            "sf_object_count",
            format!("invalid object count {obj_count_i32}"),
        ));
    }
    let mut objects = Vec::with_capacity(obj_count_i32 as usize);
    let mut asset_bundle_locs: Vec<(u64, u32)> = Vec::new();
    for _ in 0..(obj_count_i32 as usize) {
        cur.align4()?;
        let path_id = cur.i64()?;
        let rel_start = if version >= 22 {
            cur.i64()? as u64
        } else {
            cur.u32()? as u64
        };
        let byte_offset = rel_start
            .checked_add(data_offset)
            .ok_or_else(|| MetaError::corrupt("obj_offset_overflow", "object byte_offset overflow"))?;
        let byte_size = cur.u32()?;
        let type_id = cur.i32()?;
        if type_id < 0 || (type_id as usize) >= type_class_ids.len() {
            return Err(MetaError::corrupt(
                "sf_bad_type_id",
                format!("object type_id {type_id} out of range (len {})", type_class_ids.len()),
            ));
        }
        let class_id = type_class_ids[type_id as usize];
        if class_id == CLASS_ID_ASSET_BUNDLE {
            asset_bundle_locs.push((byte_offset, byte_size));
        }
        objects.push(ObjectMeta {
            path_id: path_id.to_string(),
            class_id,
            byte_offset,
            byte_size,
        });
    }

    // Script types
    let script_count = cur.i32()?;
    if script_count < 0 || (script_count as usize) > MAX_OBJECT_COUNT {
        return Err(MetaError::corrupt(
            "sf_script_count",
            format!("invalid script_types count {script_count}"),
        ));
    }
    for _ in 0..(script_count as usize) {
        let _local_sf_idx = cur.i32()?;
        cur.align4()?;
        let _local_id = cur.i64()?;
    }

    // External references
    let ext_count = cur.i32()?;
    if ext_count < 0 || (ext_count as usize) > MAX_EXTERNALS_COUNT {
        return Err(MetaError::corrupt(
            "sf_externals_count",
            format!("invalid externals count {ext_count}"),
        ));
    }
    let mut external_refs = Vec::with_capacity(ext_count as usize);
    for idx in 0..(ext_count as usize) {
        let _temp_empty = cur.cstr(1024)?;
        let guid_bytes = cur.take(16)?;
        let _ext_type = cur.i32()?;
        let ext_path = cur.cstr(4096)?;
        let cab = extract_cab_name(&ext_path);
        let guid = if guid_bytes.iter().any(|&b| b != 0) {
            Some(format_hex(guid_bytes))
        } else {
            None
        };
        external_refs.push(ExternalRefMeta {
            ref_index: (idx + 1) as i32,
            cab,
            path: if ext_path.is_empty() { None } else { Some(ext_path) },
            guid,
        });
    }

    // Read AssetBundle objects (on-demand block read!) to extract m_Container
    let mut containers = Vec::new();
    for (byte_offset, byte_size) in asset_bundle_locs {
        if (byte_size as usize) > MAX_ASSETBUNDLE_OBJECT_BYTES {
            return Err(MetaError::corrupt(
                "assetbundle_too_large",
                format!("AssetBundle object size {byte_size} exceeds limit"),
            ));
        }
        let end = byte_offset
            .checked_add(byte_size as u64)
            .ok_or_else(|| MetaError::corrupt("ab_offset_overflow", "AssetBundle offset overflow"))?;
        if end > entry.size {
            return Err(MetaError::corrupt(
                "ab_past_eof",
                "AssetBundle object extends past SerializedFile entry",
            ));
        }
        let ab_raw = archive.read_at(entry.offset + byte_offset, byte_size as usize)?;
        let mut parsed = parse_asset_bundle_containers(&ab_raw, big_endian)?;
        containers.append(&mut parsed);
    }

    // Normalize internal_name to basename (matching UnityPy's sf.name)
    let internal_name = entry
        .path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&entry.path)
        .to_string();

    Ok(Some(SerializedFileMeta {
        internal_name,
        format_version: version,
        unity_version,
        target_platform,
        objects,
        external_refs,
        containers,
    }))
}

/// Extract raw `m_Script` bytes of a named `TextAsset` (ClassID 49) directly from
/// an uncompressed standalone Unity SerializedFile on disk (e.g. `resources.assets`),
/// using bounded reads without loading non-matching object payloads.
pub fn extract_text_asset_from_serialized_file(
    path: &Path,
    target_names: &[&str],
) -> Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    let total_size = file.metadata()?.len();
    if total_size < 20 {
        return Err(MetaError::corrupt(
            "sf_too_small",
            "SerializedFile smaller than 20-byte header",
        ));
    }

    let hdr_read_len = (total_size as usize).min(48);
    let mut hdr_bytes = vec![0u8; hdr_read_len];
    file.read_exact(&mut hdr_bytes)?;
    if hdr_bytes.starts_with(b"UnityFS\0") {
        return Err(MetaError::unsupported(
            "unexpected_unityfs",
            "expected standalone SerializedFile, found UnityFS archive",
        ));
    }

    let mut hcur = Cursor::new(&hdr_bytes, true);
    let mut metadata_size = hcur.u32()? as u64;
    let mut file_size = hcur.u32()? as u64;
    let version = hcur.u32()?;
    let mut data_offset = hcur.u32()? as u64;

    if !(17..=22).contains(&version) {
        return Err(MetaError::unsupported(
            "unsupported_sf_version",
            format!("standalone SerializedFile version {version} outside 17..=22"),
        ));
    }
    let big_endian = hcur.bool()?;
    hcur.skip(3)?;
    if version >= 22 {
        if hdr_bytes.len() < 48 {
            return Err(MetaError::corrupt(
                "sf_v22_header_short",
                "v22 SerializedFile header < 48 bytes",
            ));
        }
        metadata_size = hcur.u32()? as u64;
        file_size = hcur.i64()? as u64;
        data_offset = hcur.i64()? as u64;
        let _unknown = hcur.i64()?;
    }
    let header_len = hcur.pos as u64;
    if file_size > total_size {
        return Err(MetaError::corrupt(
            "sf_file_size_exceeds_disk",
            format!("SerializedFile header file_size {file_size} > disk size {total_size}"),
        ));
    }
    if metadata_size == 0 || (metadata_size as usize) > MAX_METADATA_BYTES {
        return Err(MetaError::corrupt(
            "sf_metadata_size_invalid",
            format!("invalid SerializedFile metadata size {metadata_size}"),
        ));
    }
    if header_len.saturating_add(metadata_size) > total_size {
        return Err(MetaError::corrupt(
            "sf_metadata_past_eof",
            "SerializedFile metadata extends past EOF",
        ));
    }

    file.seek(SeekFrom::Start(header_len))?;
    let mut meta_bytes = vec![0u8; metadata_size as usize];
    file.read_exact(&mut meta_bytes)?;

    let mut cur = Cursor::new(&meta_bytes, big_endian);
    let _unity_version = cur.cstr(128)?;
    let _target_platform = cur.i32()?;
    let enable_type_tree = cur.bool()?;

    let type_count_i32 = cur.i32()?;
    if type_count_i32 < 0 || (type_count_i32 as usize) > MAX_TYPE_COUNT {
        return Err(MetaError::corrupt(
            "sf_type_count",
            format!("invalid type count {type_count_i32}"),
        ));
    }
    let mut type_class_ids = Vec::with_capacity(type_count_i32 as usize);
    for _ in 0..(type_count_i32 as usize) {
        let cid = skip_serialized_type(&mut cur, version, enable_type_tree, false)?;
        type_class_ids.push(cid);
    }

    let obj_count_i32 = cur.i32()?;
    if obj_count_i32 < 0 || (obj_count_i32 as usize) > MAX_OBJECT_COUNT {
        return Err(MetaError::corrupt(
            "sf_object_count",
            format!("invalid object count {obj_count_i32}"),
        ));
    }
    let mut text_locs: Vec<(u64, u32)> = Vec::new();
    for _ in 0..(obj_count_i32 as usize) {
        cur.align4()?;
        let _path_id = cur.i64()?;
        let rel_start = if version >= 22 {
            cur.i64()? as u64
        } else {
            cur.u32()? as u64
        };
        let byte_offset = rel_start
            .checked_add(data_offset)
            .ok_or_else(|| MetaError::corrupt("obj_offset_overflow", "object byte_offset overflow"))?;
        let byte_size = cur.u32()?;
        let type_id = cur.i32()?;
        if type_id < 0 || (type_id as usize) >= type_class_ids.len() {
            return Err(MetaError::corrupt(
                "sf_bad_type_id",
                format!("object type_id {type_id} out of range"),
            ));
        }
        if type_class_ids[type_id as usize] == CLASS_ID_TEXT_ASSET {
            text_locs.push((byte_offset, byte_size));
        }
    }

    for (byte_offset, byte_size) in text_locs {
        if byte_size < 8 || (byte_size as usize) > MAX_TEXT_ASSET_BYTES {
            continue;
        }
        let end = match byte_offset.checked_add(byte_size as u64) {
            Some(e) if e <= total_size => e,
            _ => continue,
        };
        let _ = end;

        // Read small prefix first to check `m_Name` without reading huge unrelated TextAssets
        let peek_len = (byte_size as usize).min(264);
        let mut peek = vec![0u8; peek_len];
        file.seek(SeekFrom::Start(byte_offset))?;
        file.read_exact(&mut peek)?;
        let mut pcur = Cursor::new(&peek, big_endian);
        let Ok(name) = pcur.aligned_string(256) else {
            continue;
        };
        if !target_names.iter().any(|&want| want == name) {
            continue;
        }

        // Matched target TextAsset -> read full object and slice `m_Script`
        let mut full = vec![0u8; byte_size as usize];
        file.seek(SeekFrom::Start(byte_offset))?;
        file.read_exact(&mut full)?;
        let mut fcur = Cursor::new(&full, big_endian);
        let _ = fcur.aligned_string(256)?;
        let script_len_i32 = fcur.i32()?;
        if script_len_i32 < 0 || (script_len_i32 as usize) > full.len().saturating_sub(fcur.pos) {
            return Err(MetaError::corrupt(
                "text_asset_script_len",
                format!("invalid TextAsset m_Script length {script_len_i32}"),
            ));
        }
        let script = fcur.take(script_len_i32 as usize)?;
        return Ok(Some(script.to_vec()));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_aligned_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as i32).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
    }

    fn build_text_asset_payload(name: &str, script: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        push_aligned_str(&mut out, name);
        out.extend_from_slice(&(script.len() as i32).to_le_bytes());
        out.extend_from_slice(script);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out
    }

    #[test]
    fn extract_named_text_asset_from_standalone_v22_serialized_file() {
        let obj1 = build_text_asset_payload("other_config", b"ignore-me");
        let want_bytes = b"\xef\xbb\xbfENCRYPTED_LOCAL_ASSETS_B64==";
        let obj2 = build_text_asset_payload("local_assets_list", want_bytes);

        // Metadata block (v22, little-endian, enable_type_tree = false)
        let mut meta = Vec::new();
        meta.extend_from_slice(b"6000.0.65f1\0");
        meta.extend_from_slice(&19i32.to_le_bytes()); // target_platform = StandaloneWindows64
        meta.push(0); // enable_type_tree = false
        meta.extend_from_slice(&1i32.to_le_bytes()); // type_count = 1
        meta.extend_from_slice(&CLASS_ID_TEXT_ASSET.to_le_bytes()); // class_id = 49
        meta.push(0); // is_stripped = false
        meta.extend_from_slice(&(-1i16).to_le_bytes()); // script_type_index = -1
        meta.extend_from_slice(&[0u8; 16]); // old_type_hash

        meta.extend_from_slice(&2i32.to_le_bytes()); // obj_count = 2
        // Obj 1
        while meta.len() % 4 != 0 {
            meta.push(0);
        }
        meta.extend_from_slice(&101i64.to_le_bytes());
        meta.extend_from_slice(&0i64.to_le_bytes());
        meta.extend_from_slice(&(obj1.len() as u32).to_le_bytes());
        meta.extend_from_slice(&0i32.to_le_bytes());
        // Obj 2
        while meta.len() % 4 != 0 {
            meta.push(0);
        }
        meta.extend_from_slice(&202i64.to_le_bytes());
        meta.extend_from_slice(&(obj1.len() as i64).to_le_bytes());
        meta.extend_from_slice(&(obj2.len() as u32).to_le_bytes());
        meta.extend_from_slice(&0i32.to_le_bytes());

        meta.extend_from_slice(&0i32.to_le_bytes()); // script_count = 0
        meta.extend_from_slice(&0i32.to_le_bytes()); // ext_count = 0

        let header_len = 48usize;
        let mut data_offset = header_len + meta.len();
        while data_offset % 16 != 0 {
            data_offset += 1;
        }
        let total_size = data_offset + obj1.len() + obj2.len();

        let mut file_bytes = Vec::with_capacity(total_size);
        // 48-byte v22 big-endian header
        file_bytes.extend_from_slice(&0u32.to_be_bytes());
        file_bytes.extend_from_slice(&0u32.to_be_bytes());
        file_bytes.extend_from_slice(&22u32.to_be_bytes());
        file_bytes.extend_from_slice(&0u32.to_be_bytes());
        file_bytes.push(0); // big_endian = false
        file_bytes.extend_from_slice(&[0u8; 3]);
        file_bytes.extend_from_slice(&(meta.len() as u32).to_be_bytes());
        file_bytes.extend_from_slice(&(total_size as i64).to_be_bytes());
        file_bytes.extend_from_slice(&(data_offset as i64).to_be_bytes());
        file_bytes.extend_from_slice(&0i64.to_be_bytes());

        file_bytes.extend_from_slice(&meta);
        file_bytes.resize(data_offset, 0);
        file_bytes.extend_from_slice(&obj1);
        file_bytes.extend_from_slice(&obj2);

        let dir = std::env::temp_dir().join(format!("hbr_sf_text_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("resources.assets");
        std::fs::write(&p, &file_bytes).unwrap();

        let got = extract_text_asset_from_serialized_file(
            &p,
            &["local_assets_list", "local_assets_list.json"],
        )
        .unwrap();
        assert_eq!(got.as_deref(), Some(&want_bytes[..]));

        let miss = extract_text_asset_from_serialized_file(&p, &["missing_asset"]).unwrap();
        assert!(miss.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
