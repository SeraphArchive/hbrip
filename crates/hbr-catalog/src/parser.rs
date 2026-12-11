//! Full Addressables v2 binary catalog parser (`catalog.bin`, magic `0x0DE38942`).
//!
//! Preserves all keys, ordered resource locations, owner bundle resolution,
//! declared dependency edges, and AssetBundleRequestOptions (`hash`, `crc`,
//! `bundle_size`, `bundle_name`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use hbr_asset_types::{AssetError, AssetResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const CATALOG_MAGIC: i32 = 0x0DE38942;
const U32_MAX: u32 = 0xFFFF_FFFF;

const MATCH_INT: &str = "mscorlib; System.Int32";
const MATCH_LONG: &str = "mscorlib; System.Int64";
const MATCH_BOOL: &str = "mscorlib; System.Boolean";
const MATCH_STR: &str = "mscorlib; System.String";
const MATCH_HASH: &str = "UnityEngine.CoreModule; UnityEngine.Hash128";
const MATCH_ABRO: &str =
    "Unity.ResourceManager; UnityEngine.ResourceManagement.ResourceProviders.AssetBundleRequestOptions";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbroInfo {
    pub hash: String,
    pub bundle_name: Option<String>,
    pub crc: u32,
    pub bundle_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CatalogKey {
    Str(String),
    Int(i64),
    Bool(bool),
    Hash128([u32; 4]),
    Null,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PyEqKey<'a> {
    Str(&'a str),
    IntOrBool(i64),
    Hash128([u32; 4]),
    Null,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PyEqKeyOwned {
    Str(String),
    IntOrBool(i64),
    Hash128([u32; 4]),
    Null,
}

impl CatalogKey {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Lowercase 32-character hex representation for a `Hash128` key
    /// (little-endian encoding of the 4 words, matching `struct.pack("<IIII", ...).hex()`).
    pub fn hash128_hex(&self) -> Option<String> {
        match self {
            Self::Hash128(words) => {
                let mut hex = String::with_capacity(32);
                for w in words {
                    for b in w.to_le_bytes() {
                        use std::fmt::Write;
                        let _ = write!(&mut hex, "{b:02x}");
                    }
                }
                Some(hex)
            }
            _ => None,
        }
    }

    /// String representation matching Python `ingest_l0` (`str` as-is, non-strings JSON-encoded).
    pub fn to_index_key(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            Self::Int(n) => n.to_string(),
            Self::Bool(b) => b.to_string(),
            Self::Hash128(words) => {
                format!("[{}, {}, {}, {}]", words[0], words[1], words[2], words[3])
            }
            Self::Null => "null".to_string(),
        }
    }

    /// Python-style `repr(...)` formatting matching `hbrip.catalog_locations.collision_refusal`.
    pub fn py_repr(&self) -> String {
        match self {
            Self::Null => "None".to_string(),
            Self::Bool(true) => "True".to_string(),
            Self::Bool(false) => "False".to_string(),
            Self::Int(n) => n.to_string(),
            Self::Hash128(w) => format!("({}, {}, {}, {})", w[0], w[1], w[2], w[3]),
            Self::Str(s) => py_repr_str(s),
        }
    }

    fn py_eq_key(&self) -> PyEqKey<'_> {
        match self {
            Self::Str(s) => PyEqKey::Str(s.as_str()),
            Self::Int(n) => PyEqKey::IntOrBool(*n),
            Self::Bool(b) => PyEqKey::IntOrBool(i64::from(*b)),
            Self::Hash128(w) => PyEqKey::Hash128(*w),
            Self::Null => PyEqKey::Null,
        }
    }

    fn to_py_eq_key_owned(&self) -> PyEqKeyOwned {
        match self {
            Self::Str(s) => PyEqKeyOwned::Str(s.clone()),
            Self::Int(n) => PyEqKeyOwned::IntOrBool(*n),
            Self::Bool(b) => PyEqKeyOwned::IntOrBool(i64::from(*b)),
            Self::Hash128(w) => PyEqKeyOwned::Hash128(*w),
            Self::Null => PyEqKeyOwned::Null,
        }
    }
}

fn py_repr_str(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\'' if !use_double => out.push_str("\\'"),
            '"' if use_double => out.push_str("\\\""),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                use std::fmt::Write;
                let _ = write!(&mut out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogLocation {
    pub offset: u32,
    pub primary_key: Option<String>,
    pub internal_id: Option<String>,
    pub provider: Option<String>,
    pub dep_offsets: Vec<u32>,
    pub dep_hash: i32,
    pub abro: Option<AbroInfo>,
    pub type_name: Option<String>,
}

impl CatalogLocation {
    pub fn is_bundle(&self) -> bool {
        self.provider
            .as_deref()
            .map(|p| p.ends_with("AssetBundleProvider"))
            .unwrap_or(false)
            || self.abro.is_some()
    }

    pub fn bundle_file(&self) -> Option<String> {
        if let Some(iid) = self.internal_id.as_deref() {
            if !iid.is_empty() {
                let base = internal_id_basename(iid);
                return (!base.is_empty()).then(|| base.to_string());
            }
        }
        self.abro
            .as_ref()
            .and_then(|a| a.bundle_name.as_deref())
            .filter(|bn| !bn.is_empty())
            .map(str::to_string)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogBundleEntry {
    pub bundle_file: String,
    pub internal_id: Option<String>,
    pub provider: Option<String>,
    pub abro: Option<AbroInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecodedAddress {
    pub key: String,
    pub internal_id: Option<String>,
    pub type_name: Option<String>,
    pub owner_bundle: Option<String>,
    pub dep_bundles: Vec<String>,
    pub location_ordinal: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub locator_id: Option<String>,
    pub build_result_hash: Option<String>,
    pub sha256: String,
    pub sha256_measured: bool,
    pub version: i32,
    pub locations: HashMap<u32, CatalogLocation>,
    pub key_entries: Vec<(CatalogKey, Vec<u32>)>,
    pub key_collisions: Vec<CatalogKey>,
}

impl Catalog {
    /// Measured SHA-256 digest of the exact `catalog.bin` bytes parsed, or `None`
    /// when the catalog was constructed without parsed bytes.
    pub fn catalog_sha256(&self) -> Option<&str> {
        if self.sha256_measured && !self.sha256.is_empty() {
            Some(self.sha256.as_str())
        } else {
            None
        }
    }
    pub fn read_file(path: &Path) -> AssetResult<(Self, Vec<u8>)> {
        let bytes = fs::read(path)?;
        let cat = Self::read_bytes(&bytes)?;
        Ok((cat, bytes))
    }

    pub fn read_bytes(data: &[u8]) -> AssetResult<Self> {
        if data.len() < 32 {
            return Err(AssetError::unsupported(
                "catalog smaller than 32-byte header",
            ));
        }
        let mut sha = Sha256::new();
        sha.update(data);
        let digest = format!("{:x}", sha.finalize());

        let mut r = Reader::new(data);
        let magic = r.i32(0)?;
        if magic != CATALOG_MAGIC {
            return Err(AssetError::unsupported(format!(
                "unexpected catalog magic 0x{magic:08x}"
            )));
        }
        let version = r.i32(4)?;
        if version != 1 && version != 2 {
            return Err(AssetError::unsupported(format!(
                "unsupported catalog version {version}"
            )));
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
            return Err(AssetError::unsupported("odd keys_off array length"));
        }

        let mut key_entries = Vec::with_capacity(kl.len() / 2);
        let mut key_collisions = Vec::new();
        let mut seen_keys: HashSet<PyEqKeyOwned> = HashSet::with_capacity(kl.len() / 2);
        let mut locations: HashMap<u32, CatalogLocation> = HashMap::new();
        let mut stack: Vec<u32> = Vec::new();

        for pair in kl.chunks_exact(2) {
            let key = r.decode_key(pair[0])?;
            let loc_offs = r.read_offset_array(pair[1])?;
            for &lo in &loc_offs {
                if !locations.contains_key(&lo) {
                    stack.push(lo);
                }
            }
            if !seen_keys.insert(key.to_py_eq_key_owned()) {
                key_collisions.push(key.clone());
            }
            key_entries.push((key, loc_offs));
        }

        while let Some(lo) = stack.pop() {
            if locations.contains_key(&lo) {
                continue;
            }
            let o = lo as usize;
            let pk_off = r.u32(o)?;
            let iid_off = r.u32(o + 4)?;
            let pid_off = r.u32(o + 8)?;
            let deps_off = r.u32(o + 12)?;
            let dep_hash = r.i32(o + 16)?;
            let data_off = r.u32(o + 20)?;
            let type_off = r.u32(o + 24)?;

            let primary_key = r.read_encoded_string(pk_off, '/')?;
            let internal_id = r.read_encoded_string(iid_off, '/')?;
            let provider = r.read_encoded_string(pid_off, '.')?;
            let dep_offsets = r.read_offset_array(deps_off)?;
            let abro = r.read_abro_if_present(data_off)?;
            let type_name = if type_off != U32_MAX {
                Some(r.read_type(type_off as usize)?)
            } else {
                None
            };

            for &d in &dep_offsets {
                if !locations.contains_key(&d) {
                    stack.push(d);
                }
            }

            locations.insert(
                lo,
                CatalogLocation {
                    offset: lo,
                    primary_key,
                    internal_id,
                    provider,
                    dep_offsets,
                    dep_hash,
                    abro,
                    type_name,
                },
            );
        }

        Ok(Self {
            locator_id,
            build_result_hash,
            sha256: digest,
            sha256_measured: true,
            version,
            locations,
            key_entries,
            key_collisions,
        })
    }

    /// Last-wins resource view in first-appearance key order, matching Python
    /// `dict` insertion-order overwrite semantics (including `Bool(true) == Int(1)`
    /// and `Bool(false) == Int(0)`).
    pub fn resources_last_wins(&self) -> Vec<(&CatalogKey, &[u32])> {
        let mut out: Vec<(&CatalogKey, &[u32])> = Vec::with_capacity(self.key_entries.len());
        let mut index_by_key: HashMap<PyEqKey<'_>, usize> =
            HashMap::with_capacity(self.key_entries.len());
        for (key, loc_offs) in &self.key_entries {
            let eq_key = key.py_eq_key();
            if let Some(&idx) = index_by_key.get(&eq_key) {
                out[idx].1 = loc_offs.as_slice();
            } else {
                let idx = out.len();
                index_by_key.insert(eq_key, idx);
                out.push((key, loc_offs.as_slice()));
            }
        }
        out
    }

    /// On-disk bundle filename -> first-seen bundle location in DFS traversal
    /// order over `resources_last_wins()`, matching Python `Catalog.bundle_locations()`.
    pub fn bundle_locations_ordered(&self) -> Vec<(String, &CatalogLocation)> {
        let mut out: Vec<(String, &CatalogLocation)> = Vec::new();
        let mut seen_files: HashSet<String> = HashSet::new();
        let mut seen_offsets: HashSet<u32> = HashSet::new();
        let mut stack: Vec<u32> = Vec::new();

        for (_, loc_offs) in self.resources_last_wins() {
            for &lo in loc_offs {
                if seen_offsets.contains(&lo) {
                    continue;
                }
                stack.push(lo);
                while let Some(off) = stack.pop() {
                    if !seen_offsets.insert(off) {
                        continue;
                    }
                    let Some(loc) = self.locations.get(&off) else {
                        continue;
                    };
                    if loc.is_bundle() {
                        if let Some(bf) = loc.bundle_file() {
                            if seen_files.insert(bf.clone()) {
                                out.push((bf, loc));
                            }
                        }
                    }
                    for &dep_off in loc.dep_offsets.iter().rev() {
                        if !seen_offsets.contains(&dep_off) {
                            stack.push(dep_off);
                        }
                    }
                }
            }
        }
        out
    }

    /// Owner bundle -> ordered unique dependency bundle files, matching Python
    /// `Catalog.bundle_deps()` (owner-first, encounter order, includes owners
    /// with 0 extra deps as `vec![]`, excludes self-edges).
    pub fn bundle_deps_ordered(&self) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        let mut owner_idx: HashMap<String, usize> = HashMap::new();
        let mut seen_sets: Vec<HashSet<String>> = Vec::new();

        for (_, loc_offs) in self.resources_last_wins() {
            for &lo in loc_offs {
                let Some(loc) = self.locations.get(&lo) else {
                    continue;
                };
                let db = self.dependency_bundle_files(loc);
                let Some(owner) = db.first() else {
                    continue;
                };
                let idx = if let Some(&i) = owner_idx.get(owner) {
                    i
                } else {
                    let i = out.len();
                    owner_idx.insert(owner.clone(), i);
                    out.push((owner.clone(), Vec::new()));
                    seen_sets.push(HashSet::new());
                    i
                };
                let out_list = &mut out[idx].1;
                let seen = &mut seen_sets[idx];
                for dep in db.iter().skip(1) {
                    if dep != owner && seen.insert(dep.clone()) {
                        out_list.push(dep.clone());
                    }
                }
            }
        }
        out
    }

    /// String address/label -> ordered unique bundle files among its locations
    /// and their direct dependencies, matching Python `Catalog.address_to_bundles()`.
    pub fn address_to_bundles(&self) -> Vec<(String, Vec<String>)> {
        let mut out = Vec::new();
        for (key, loc_offs) in self.resources_last_wins() {
            let Some(skey) = key.as_str() else {
                continue;
            };
            let mut bundles: Vec<String> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for &lo in loc_offs {
                let Some(loc) = self.locations.get(&lo) else {
                    continue;
                };
                if loc.is_bundle() {
                    if let Some(bf) = loc.bundle_file() {
                        if seen.insert(bf.clone()) {
                            bundles.push(bf);
                        }
                    }
                }
                for &dep_off in &loc.dep_offsets {
                    if let Some(dloc) = self.locations.get(&dep_off) {
                        if dloc.is_bundle() {
                            if let Some(bf) = dloc.bundle_file() {
                                if seen.insert(bf.clone()) {
                                    bundles.push(bf);
                                }
                            }
                        }
                    }
                }
            }
            if !bundles.is_empty() {
                out.push((skey.to_string(), bundles));
            }
        }
        out
    }

    /// String address -> ordered unique owning bundle file(s), matching Python
    /// `Catalog.address_owner_bundles()` (omits non-string and ownerless keys).
    pub fn address_owner_bundles(&self) -> Vec<(String, Vec<String>)> {
        let mut out = Vec::new();
        for (key, loc_offs) in self.resources_last_wins() {
            let Some(skey) = key.as_str() else {
                continue;
            };
            let mut owners: Vec<String> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for &lo in loc_offs {
                let Some(loc) = self.locations.get(&lo) else {
                    continue;
                };
                if let Some(owner) = self.owner_bundle(loc) {
                    if seen.insert(owner.clone()) {
                        owners.push(owner);
                    }
                }
            }
            if !owners.is_empty() {
                out.push((skey.to_string(), owners));
            }
        }
        out
    }

    /// String address -> `(provider, type_name)` from its first non-bundle location,
    /// matching Python `_address_provider_type`.
    pub fn address_provider_types(&self) -> HashMap<String, (Option<String>, Option<String>)> {
        let mut out = HashMap::new();
        for (key, loc_offs) in self.resources_last_wins() {
            let Some(skey) = key.as_str() else {
                continue;
            };
            for &lo in loc_offs {
                let Some(loc) = self.locations.get(&lo) else {
                    continue;
                };
                if !loc.is_bundle() {
                    out.insert(
                        skey.to_string(),
                        (loc.provider.clone(), loc.type_name.clone()),
                    );
                    break;
                }
            }
        }
        out
    }

    /// Non-bundle asset locations: `(internal_id, type_name, owner_bundle)` for
    /// first-seen non-empty `internal_id` with a non-empty owner bundle, matching
    /// Python `Catalog.asset_locations()`.
    pub fn asset_locations(&self) -> Vec<(String, Option<String>, String)> {
        let mut out = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for (_, loc_offs) in self.resources_last_wins() {
            for &lo in loc_offs {
                let Some(loc) = self.locations.get(&lo) else {
                    continue;
                };
                if loc.is_bundle() {
                    continue;
                }
                let Some(iid) = loc.internal_id.as_deref() else {
                    continue;
                };
                if iid.is_empty() || seen.contains(iid) {
                    continue;
                }
                if let Some(owner) = self.dependency_bundle_files(loc).into_iter().next() {
                    seen.insert(iid.to_string());
                    out.push((iid.to_string(), loc.type_name.clone(), owner));
                }
            }
        }
        out
    }

    /// Extract unique catalog bundles keyed by on-disk bundle filename (deterministic offset order).
    pub fn bundles(&self) -> BTreeMap<String, CatalogBundleEntry> {
        let mut locs: Vec<&CatalogLocation> = self.locations.values().collect();
        locs.sort_by_key(|l| l.offset);
        let mut out: BTreeMap<String, CatalogBundleEntry> = BTreeMap::new();
        for loc in locs {
            if !loc.is_bundle() {
                continue;
            }
            if let Some(bf) = loc.bundle_file() {
                out.entry(bf.clone()).or_insert_with(|| CatalogBundleEntry {
                    bundle_file: bf,
                    internal_id: loc.internal_id.clone(),
                    provider: loc.provider.clone(),
                    abro: loc.abro.clone(),
                });
            }
        }
        out
    }

    /// Ordered dependency bundle filenames for one location.
    pub fn dependency_bundle_files(&self, loc: &CatalogLocation) -> Vec<String> {
        let mut out = Vec::new();
        for dep_off in &loc.dep_offsets {
            if let Some(dloc) = self.locations.get(dep_off) {
                if dloc.is_bundle() {
                    if let Some(bf) = dloc.bundle_file() {
                        out.push(bf);
                    }
                }
            }
        }
        out
    }

    /// Owning bundle filename for one location (first dependency bundle, or
    /// itself when it is a bundle location).
    pub fn owner_bundle(&self, loc: &CatalogLocation) -> Option<String> {
        let deps = self.dependency_bundle_files(loc);
        if let Some(first) = deps.into_iter().next() {
            return Some(first);
        }
        if loc.is_bundle() {
            loc.bundle_file()
        } else {
            None
        }
    }

    /// Decode all addresses (preserving string & non-string keys) and deduplicated owner -> dependency edges.
    pub fn extract_addresses_and_deps(
        &self,
    ) -> (Vec<DecodedAddress>, BTreeMap<String, BTreeSet<String>>) {
        let mut addrs = Vec::new();
        let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

        for (key, loc_offs) in self.resources_last_wins() {
            let skey = key.to_index_key();
            for (ord, lo) in loc_offs.iter().enumerate() {
                let Some(loc) = self.locations.get(lo) else {
                    continue;
                };
                let dep_bundles = self.dependency_bundle_files(loc);
                let owner = if let Some(first) = dep_bundles.first() {
                    Some(first.clone())
                } else if loc.is_bundle() {
                    loc.bundle_file()
                } else {
                    None
                };

                if let Some(ob) = &owner {
                    for db in dep_bundles.iter().skip(1) {
                        if db != ob {
                            deps.entry(ob.clone()).or_default().insert(db.clone());
                        }
                    }
                }

                addrs.push(DecodedAddress {
                    key: skey.clone(),
                    internal_id: loc.internal_id.clone(),
                    type_name: loc.type_name.clone(),
                    owner_bundle: owner,
                    dep_bundles,
                    location_ordinal: ord,
                });
            }
        }
        (addrs, deps)
    }

    /// Map `owner_bundle_file -> Vec<address_key>` for routing discrepancy checks against `Sound/`.
    pub fn bundle_to_addresses(&self) -> HashMap<String, Vec<String>> {
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        for (skey, owners) in self.address_owner_bundles() {
            for owner in owners {
                out.entry(owner).or_default().push(skey.clone());
            }
        }
        out
    }
}

pub fn internal_id_basename(internal_id: &str) -> &str {
    let s = internal_id.split('?').next().unwrap_or(internal_id);
    let s = s.rsplit('/').next().unwrap_or(s);
    s.rsplit('\\').next().unwrap_or(s)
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

    fn slice(&self, off: usize, len: usize) -> AssetResult<&'a [u8]> {
        let end = off
            .checked_add(len)
            .ok_or_else(|| AssetError::unsupported("catalog offset overflow"))?;
        if end > self.data.len() {
            return Err(AssetError::unsupported(format!(
                "catalog read [{off}..{end}) exceeds length {}",
                self.data.len()
            )));
        }
        Ok(&self.data[off..end])
    }

    fn u32(&self, off: usize) -> AssetResult<u32> {
        let b = self.slice(off, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&self, off: usize) -> AssetResult<i32> {
        let b = self.slice(off, 4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u16(&self, off: usize) -> AssetResult<u16> {
        let b = self.slice(off, 2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn i64(&self, off: usize) -> AssetResult<i64> {
        let b = self.slice(off, 8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn u8(&self, off: usize) -> AssetResult<u8> {
        Ok(self.slice(off, 1)?[0])
    }

    fn read_basic_string(&self, off: usize, unicode: bool) -> AssetResult<String> {
        if off < 4 {
            return Err(AssetError::unsupported("catalog string offset < 4"));
        }
        let len = self.i32(off - 4)?;
        if len < 0 {
            return Err(AssetError::unsupported("negative catalog string length"));
        }
        let raw = self.slice(off, len as usize)?;
        if unicode {
            if raw.len() % 2 != 0 {
                return Err(AssetError::unsupported("odd UTF-16 byte length"));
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

    fn read_dynamic_string(&mut self, off: usize, sep: char) -> AssetResult<String> {
        let mut parts = Vec::new();
        let mut pos = off;
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > 4096 {
                return Err(AssetError::unsupported("catalog dynamic string cycle"));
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

    fn read_encoded_string(&mut self, enc_off: u32, sep: char) -> AssetResult<Option<String>> {
        if enc_off == U32_MAX {
            return Ok(None);
        }
        if let Some(cached) = self.str_cache.get(&(enc_off, sep)) {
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
        self.str_cache.insert((enc_off, sep), val.clone());
        Ok(Some(val))
    }

    fn read_offset_array(&self, enc_off: u32) -> AssetResult<Vec<u32>> {
        if enc_off == U32_MAX {
            return Ok(Vec::new());
        }
        let off = enc_off as usize;
        if off < 4 {
            return Err(AssetError::unsupported("offset array offset < 4"));
        }
        let byte_size = self.i32(off - 4)?;
        if byte_size < 0 || byte_size % 4 != 0 {
            return Err(AssetError::unsupported(format!(
                "invalid offset array byte_size {byte_size}"
            )));
        }
        let raw = self.slice(off, byte_size as usize)?;
        let mut out = Vec::with_capacity((byte_size / 4) as usize);
        for chunk in raw.chunks_exact(4) {
            out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(out)
    }

    fn read_type(&mut self, off: usize) -> AssetResult<String> {
        let asm_off = self.u32(off)?;
        let cls_off = self.u32(off + 4)?;
        let asm = self.read_encoded_string(asm_off, '.')?.unwrap_or_default();
        let cls = self.read_encoded_string(cls_off, '.')?.unwrap_or_default();
        let short = asm.split(',').next().unwrap_or("");
        Ok(format!("{short}; {cls}"))
    }

    fn decode_key(&mut self, off: u32) -> AssetResult<CatalogKey> {
        if off == U32_MAX {
            return Ok(CatalogKey::Null);
        }
        let o = off as usize;
        let t_off = self.u32(o)? as usize;
        let obj_off = self.u32(o + 4)?;
        let m = self.read_type(t_off)?;
        let default = obj_off == U32_MAX;
        match m.as_str() {
            MATCH_STR => {
                if default {
                    return Ok(CatalogKey::Null);
                }
                let s_off = self.u32(obj_off as usize)?;
                let sep_u16 = self.u16(obj_off as usize + 4)?;
                let sep = char::from_u32(sep_u16 as u32).unwrap_or('\0');
                match self.read_encoded_string(s_off, sep)? {
                    Some(s) => Ok(CatalogKey::Str(s)),
                    None => Ok(CatalogKey::Null),
                }
            }
            MATCH_INT => Ok(CatalogKey::Int(if default {
                0
            } else {
                self.i32(obj_off as usize)? as i64
            })),
            MATCH_LONG => Ok(CatalogKey::Int(if default {
                0
            } else {
                self.i64(obj_off as usize)?
            })),
            MATCH_BOOL => Ok(CatalogKey::Bool(
                !default && self.u8(obj_off as usize)? != 0,
            )),
            MATCH_HASH => {
                if default {
                    return Ok(CatalogKey::Null);
                }
                let base = obj_off as usize;
                Ok(CatalogKey::Hash128([
                    self.u32(base)?,
                    self.u32(base + 4)?,
                    self.u32(base + 8)?,
                    self.u32(base + 12)?,
                ]))
            }
            MATCH_ABRO => Ok(CatalogKey::Null),
            other => Err(AssetError::unsupported(format!(
                "unsupported catalog key type: {other}"
            ))),
        }
    }

    fn read_abro_if_present(&mut self, data_off: u32) -> AssetResult<Option<AbroInfo>> {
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
            bundle_size: size as u64,
        }))
    }
}
