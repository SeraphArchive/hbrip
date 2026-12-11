//! Pure-Rust reader for Unity Addressables v2 binary catalog (`catalog.bin`, magic `0x0DE38942`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::{MetaError, Result};

const CATALOG_MAGIC: i32 = 0x0DE38942;
const U32_MAX: u32 = 0xFFFF_FFFF;

const MATCH_INT: &str = "mscorlib; System.Int32";
const MATCH_LONG: &str = "mscorlib; System.Int64";
const MATCH_BOOL: &str = "mscorlib; System.Boolean";
const MATCH_STR: &str = "mscorlib; System.String";
const MATCH_HASH: &str = "UnityEngine.CoreModule; UnityEngine.Hash128";
const MATCH_ABRO: &str =
    "Unity.ResourceManager; UnityEngine.ResourceManagement.ResourceProviders.AssetBundleRequestOptions";

#[derive(Debug, Clone, Serialize)]
pub struct AbroInfo {
    pub hash: String,
    pub bundle_name: Option<String>,
    pub crc: u32,
    pub bundle_size: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogBundleEntry {
    pub bundle_file: String,
    pub internal_id: Option<String>,
    pub provider: Option<String>,
    pub abro: Option<AbroInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogSummary {
    pub locator_id: Option<String>,
    pub build_result_hash: Option<String>,
    pub sha256: String,
    pub version: i32,
    pub key_count: usize,
    pub string_key_count: usize,
    pub location_count: usize,
    pub bundle_count: usize,
}

struct Reader<'a> {
    data: &'a [u8],
    version: i32,
    str_cache: HashMap<(u32, char), String>,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            version: 2,
            str_cache: HashMap::new(),
        }
    }

    fn slice(&self, off: usize, len: usize) -> Result<&'a [u8]> {
        let end = off
            .checked_add(len)
            .ok_or_else(|| MetaError::corrupt("catalog_overflow", "offset overflow"))?;
        if end > self.data.len() {
            return Err(MetaError::corrupt(
                "catalog_eof",
                format!("read [{off}..{end}) exceeds catalog length {}", self.data.len()),
            ));
        }
        Ok(&self.data[off..end])
    }

    fn u32(&self, off: usize) -> Result<u32> {
        let b = self.slice(off, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&self, off: usize) -> Result<i32> {
        let b = self.slice(off, 4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u16(&self, off: usize) -> Result<u16> {
        let b = self.slice(off, 2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn i64(&self, off: usize) -> Result<i64> {
        let b = self.slice(off, 8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn u8(&self, off: usize) -> Result<u8> {
        Ok(self.slice(off, 1)?[0])
    }

    fn read_basic_string(&self, off: usize, unicode: bool) -> Result<String> {
        if off < 4 {
            return Err(MetaError::corrupt("catalog_str_off", "string offset < 4"));
        }
        let len = self.i32(off - 4)?;
        if len < 0 {
            return Err(MetaError::corrupt("catalog_str_len", "negative string length"));
        }
        let raw = self.slice(off, len as usize)?;
        if unicode {
            if raw.len() % 2 != 0 {
                return Err(MetaError::corrupt("catalog_utf16", "odd UTF-16 byte length"));
            }
            let units: Vec<u16> = raw
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            Ok(String::from_utf16_lossy(&units))
        } else {
            Ok(String::from_utf8_lossy(raw).into_owned())
        }
    }

    fn read_dynamic_string(&mut self, off: usize, sep: char) -> Result<String> {
        let mut parts = Vec::new();
        let mut pos = off;
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > 4096 {
                return Err(MetaError::corrupt("catalog_dyn_cycle", "dynamic string cycle"));
            }
            let part_off = self.u32(pos)?;
            let next_off = self.u32(pos + 4)?;
            if let Some(s) = self.read_encoded_string(part_off, '\0')? {
                parts.push(s);
            }
            if next_off == U32_MAX {
                break;
            }
            pos = next_off as usize;
        }
        if parts.len() <= 1 {
            return Ok(parts.pop().unwrap_or_default());
        }
        if self.version > 1 {
            parts.reverse();
        }
        let mut sep_buf = [0u8; 4];
        let sep_s = sep.encode_utf8(&mut sep_buf);
        Ok(parts.join(sep_s))
    }

    fn read_encoded_string(&mut self, enc_off: u32, sep: char) -> Result<Option<String>> {
        if enc_off == U32_MAX {
            return Ok(None);
        }
        let key = (enc_off, sep);
        if let Some(cached) = self.str_cache.get(&key) {
            return Ok(Some(cached.clone()));
        }
        let unicode = (enc_off & 0x8000_0000) != 0;
        let dynamic = (enc_off & 0x4000_0000) != 0 && sep != '\0';
        let off = (enc_off & 0x3FFF_FFFF) as usize;
        let val = if dynamic {
            self.read_dynamic_string(off, sep)?
        } else {
            self.read_basic_string(off, unicode)?
        };
        self.str_cache.insert(key, val.clone());
        Ok(Some(val))
    }

    fn read_offset_array(&self, enc_off: u32) -> Result<Vec<u32>> {
        if enc_off == U32_MAX {
            return Ok(Vec::new());
        }
        let off = enc_off as usize;
        if off < 4 {
            return Err(MetaError::corrupt("catalog_arr_off", "offset array offset < 4"));
        }
        let byte_size = self.i32(off - 4)?;
        if byte_size < 0 || byte_size % 4 != 0 {
            return Err(MetaError::corrupt(
                "catalog_arr_len",
                format!("invalid offset array byte_size {byte_size}"),
            ));
        }
        let count = (byte_size / 4) as usize;
        let raw = self.slice(off, byte_size as usize)?;
        let mut out = Vec::with_capacity(count);
        for chunk in raw.chunks_exact(4) {
            out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(out)
    }

    fn read_type(&mut self, off: usize) -> Result<String> {
        let asm_off = self.u32(off)?;
        let cls_off = self.u32(off + 4)?;
        let asm = self.read_encoded_string(asm_off, '.')?.unwrap_or_default();
        let cls = self.read_encoded_string(cls_off, '.')?.unwrap_or_default();
        let short = asm.split(',').next().unwrap_or("");
        Ok(format!("{short}; {cls}"))
    }

    fn decode_v2_is_string(&mut self, off: u32) -> Result<bool> {
        if off == U32_MAX {
            return Ok(false);
        }
        let o = off as usize;
        let t_off = self.u32(o)? as usize;
        let obj_off = self.u32(o + 4)?;
        let m = self.read_type(t_off)?;
        if obj_off == U32_MAX {
            return Ok(false);
        }
        match m.as_str() {
            MATCH_STR => {
                let s_off = self.u32(obj_off as usize)?;
                let sep_u16 = self.u16(obj_off as usize + 4)?;
                let sep = char::from_u32(sep_u16 as u32).unwrap_or('\0');
                let _ = self.read_encoded_string(s_off, sep)?;
                Ok(true)
            }
            MATCH_INT => {
                let _ = self.i32(obj_off as usize)?;
                Ok(false)
            }
            MATCH_LONG => {
                let _ = self.i64(obj_off as usize)?;
                Ok(false)
            }
            MATCH_BOOL => {
                let _ = self.u8(obj_off as usize)?;
                Ok(false)
            }
            MATCH_HASH => {
                let _ = self.slice(obj_off as usize, 16)?;
                Ok(false)
            }
            MATCH_ABRO => Ok(false),
            other => Err(MetaError::unsupported(
                "catalog_decode_type",
                format!("unsupported serialized type: {other}"),
            )),
        }
    }

    fn read_abro_if_present(&mut self, data_off: u32) -> Result<Option<AbroInfo>> {
        if data_off == U32_MAX {
            return Ok(None);
        }
        let o = data_off as usize;
        let t_off = self.u32(o)? as usize;
        let obj_off = self.u32(o + 4)?;
        if obj_off == U32_MAX {
            return Ok(None);
        }
        let m = self.read_type(t_off)?;
        if m != MATCH_ABRO {
            return Ok(None);
        }
        let ao = obj_off as usize;
        let hash_off = self.u32(ao)? as usize;
        let bn_off = self.u32(ao + 4)?;
        let crc = self.u32(ao + 8)?;
        let size = self.u32(ao + 12)?;
        let hb = self.slice(hash_off, 16)?;
        let mut hex = String::with_capacity(32);
        for b in hb {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        let bn = self.read_encoded_string(bn_off, '_')?;
        Ok(Some(AbroInfo {
            hash: hex,
            bundle_name: bn,
            crc,
            bundle_size: size,
        }))
    }
}

pub fn internal_id_basename(internal_id: &str) -> &str {
    let s = internal_id.split('?').next().unwrap_or(internal_id);
    let s = s.rsplit('/').next().unwrap_or(s);
    s.rsplit('\\').next().unwrap_or(s)
}

pub fn parse_catalog_summary_bytes(data: &[u8]) -> Result<(CatalogSummary, BTreeMap<String, CatalogBundleEntry>)> {
    if data.len() < 32 {
        return Err(MetaError::corrupt("catalog_short", "catalog smaller than 32-byte header"));
    }
    let mut sha = Sha256::new();
    sha.update(data);
    let digest = format!("{:x}", sha.finalize());

    let mut r = Reader::new(data);
    let magic = r.i32(0)?;
    if magic != CATALOG_MAGIC {
        return Err(MetaError::unsupported(
            "catalog_magic",
            format!("unexpected catalog magic 0x{magic:08x}"),
        ));
    }
    let version = r.i32(4)?;
    if version != 1 && version != 2 {
        return Err(MetaError::unsupported(
            "catalog_version",
            format!("unsupported catalog version {version}"),
        ));
    }
    r.version = version;
    let keys_off = r.u32(8)?;
    let id_off = r.u32(12)?;
    let build_hash_off = if version == 1 && keys_off == 0x20 {
        U32_MAX
    } else {
        r.u32(28)?
    };
    let locator_id = r.read_encoded_string(id_off, '\0')?;
    let build_result_hash = r.read_encoded_string(build_hash_off, '\0')?;

    let kl = r.read_offset_array(keys_off)?;
    if kl.len() % 2 != 0 {
        return Err(MetaError::corrupt("catalog_kl", "odd keys_off array length"));
    }
    let mut key_count = 0usize;
    let mut string_key_count = 0usize;
    let mut location_count = 0usize;
    let mut seen_locs: HashSet<u32> = HashSet::new();
    let mut bundles: BTreeMap<String, CatalogBundleEntry> = BTreeMap::new();

    let mut stack: Vec<u32> = Vec::new();
    for pair in kl.chunks_exact(2) {
        key_count += 1;
        if r.decode_v2_is_string(pair[0])? {
            string_key_count += 1;
        }
        let loc_offs = r.read_offset_array(pair[1])?;
        location_count += loc_offs.len();
        for lo in loc_offs {
            if seen_locs.insert(lo) {
                stack.push(lo);
            }
        }
    }

    while let Some(lo) = stack.pop() {
        let o = lo as usize;
        let iid_off = r.u32(o + 4)?;
        let pid_off = r.u32(o + 8)?;
        let deps_off = r.u32(o + 12)?;
        let data_off = r.u32(o + 20)?;
        let iid = r.read_encoded_string(iid_off, '/')?;
        let provider = r.read_encoded_string(pid_off, '.')?;
        let abro = r.read_abro_if_present(data_off)?;
        let is_bundle = provider
            .as_deref()
            .map(|p| p.ends_with("AssetBundleProvider"))
            .unwrap_or(false)
            || abro.is_some();
        if is_bundle {
            let bfile = iid
                .as_deref()
                .map(internal_id_basename)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| abro.as_ref().and_then(|a| a.bundle_name.clone()));
            if let Some(bf) = bfile {
                bundles.entry(bf.clone()).or_insert(CatalogBundleEntry {
                    bundle_file: bf,
                    internal_id: iid,
                    provider,
                    abro,
                });
            }
        }
        for dep_off in r.read_offset_array(deps_off)? {
            if seen_locs.insert(dep_off) {
                stack.push(dep_off);
            }
        }
    }

    let summary = CatalogSummary {
        locator_id,
        build_result_hash,
        sha256: digest,
        version,
        key_count,
        string_key_count,
        location_count,
        bundle_count: bundles.len(),
    };
    Ok((summary, bundles))
}

pub fn parse_catalog_summary_file(path: &Path) -> Result<(CatalogSummary, BTreeMap<String, CatalogBundleEntry>)> {
    let bytes = fs::read(path)?;
    parse_catalog_summary_bytes(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn str_cache_isolates_separators_for_same_encoded_offset() {
        // Build a synthetic byte buffer with two basic strings ("Bar", "Foo") and a
        // 2-node dynamic string chain (v2 reverses parts -> ["Foo", "Bar"]).
        let mut buf = Vec::new();
        buf.extend_from_slice(&[0u8; 4]); // padding so offsets >= 4

        // Basic string 1: "Bar" (len prefixed at off - 4)
        buf.extend_from_slice(&3i32.to_le_bytes());
        let bar_off = buf.len() as u32;
        buf.extend_from_slice(b"Bar");
        buf.push(0); // align

        // Basic string 2: "Foo"
        buf.extend_from_slice(&3i32.to_le_bytes());
        let foo_off = buf.len() as u32;
        buf.extend_from_slice(b"Foo");
        buf.push(0);

        // Node 2 (tail): part = "Foo", next = U32_MAX
        let node2_off = buf.len() as u32;
        buf.extend_from_slice(&foo_off.to_le_bytes());
        buf.extend_from_slice(&U32_MAX.to_le_bytes());

        // Node 1 (head): part = "Bar", next = node2_off
        let node1_off = buf.len() as u32;
        buf.extend_from_slice(&bar_off.to_le_bytes());
        buf.extend_from_slice(&node2_off.to_le_bytes());

        let dyn_enc_off = node1_off | 0x4000_0000;
        let mut r = Reader::new(&buf);
        assert_eq!(
            r.read_encoded_string(dyn_enc_off, '/').unwrap().as_deref(),
            Some("Foo/Bar")
        );
        assert_eq!(
            r.read_encoded_string(dyn_enc_off, '.').unwrap().as_deref(),
            Some("Foo.Bar")
        );
        assert_eq!(
            r.read_encoded_string(dyn_enc_off, '_').unwrap().as_deref(),
            Some("Foo_Bar")
        );
        // 2 cached leaf parts ("Foo", "Bar") + 3 distinct (dyn_enc_off, sep) entries
        assert_eq!(r.str_cache.len(), 5);
        assert_eq!(
            r.str_cache.get(&(dyn_enc_off, '/')).map(String::as_str),
            Some("Foo/Bar")
        );
        assert_eq!(
            r.str_cache.get(&(dyn_enc_off, '.')).map(String::as_str),
            Some("Foo.Bar")
        );
        assert_eq!(
            r.str_cache.get(&(dyn_enc_off, '_')).map(String::as_str),
            Some("Foo_Bar")
        );
    }
}
