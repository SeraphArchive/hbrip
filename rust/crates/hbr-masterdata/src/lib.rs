//! Pure-Rust Heaven Burns Red MasterBin decryption (OUTER AES-256-CBC/GZip +
//! INNER AES-256-CBC/Brotli), MemoryPack schema-driven deserialization,
//! schema generation from Il2CppDumper `dump.cs`, structured querying
//! (filter/cursor/limit/JSON/CSV), and semantic table diff.

pub mod schema_gen;
pub use schema_gen::{
    build_schema_from_dumpcs, build_schema_from_dumpcs_str, platform_schema_bytes,
    read_and_validate_schema_file, render_schema_json, write_schema_atomic, GeneratedClass,
    GeneratedSchema,
};

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use flate2::read::GzDecoder;
use hbr_asset_types::{AssetError, AssetResult};
use hmac::Hmac;
use pbkdf2::pbkdf2;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};

type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

const ARR0: [u8; 32] = [
    0x1d, 0xb9, 0x82, 0x9e, 0x8b, 0xf6, 0x24, 0x04, 0xad, 0xc6, 0xf8, 0xda, 0xfb, 0x6b, 0x7c, 0x58,
    0xe8, 0x22, 0x43, 0x44, 0x1a, 0x3c, 0xc3, 0x8d, 0xe7, 0x82, 0xea, 0x73, 0x92, 0xcf, 0x16, 0xeb,
];
const ARR1: [u8; 32] = [
    0x44, 0x2d, 0xbe, 0x43, 0xdf, 0xf3, 0x3f, 0xc4, 0x5f, 0xaa, 0x42, 0xe4, 0xd7, 0x34, 0xba, 0xd2,
    0xb2, 0xa5, 0x8e, 0x81, 0x34, 0x58, 0x0c, 0x75, 0x24, 0xda, 0x7a, 0x66, 0xb7, 0x33, 0x9d, 0xe2,
];
const INNER_KEY: [u8; 32] = [
    0x9a, 0xd4, 0x24, 0xd0, 0x5a, 0xf2, 0x42, 0xac, 0x42, 0xa9, 0x62, 0xec, 0x97, 0x82, 0x23, 0xad,
    0x44, 0x72, 0x41, 0xb9, 0x40, 0xc7, 0x12, 0x3f, 0xe5, 0x56, 0xb3, 0x94, 0x8d, 0xbe, 0x57, 0x31,
];

fn outer_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    for i in 0..32 {
        key[i] = ARR0[i] ^ ARR1[31 - i] ^ 0x66;
    }
    key
}

fn outer_password() -> [u8; 32] {
    let d = Sha256::digest(outer_key());
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

fn inner_password() -> [u8; 32] {
    let d = Sha256::digest(INNER_KEY);
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ClassSchema {
    pub gen: String,
    pub fields: Vec<[String; 2]>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MasterSchema {
    pub classes: BTreeMap<String, ClassSchema>,
    pub enums: Vec<String>,
    #[serde(skip)]
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaStatus {
    pub class_count: usize,
    pub enum_count: usize,
    pub table_count: usize,
    pub sha256: String,
}

impl MasterSchema {
    pub fn from_file(path: &Path) -> AssetResult<Self> {
        let raw = fs::read(path)?;
        Self::from_bytes(&raw)
    }

    pub fn from_bytes(raw: &[u8]) -> AssetResult<Self> {
        let mut doc: Self = serde_json::from_slice(raw)
            .map_err(|e| AssetError::unsupported(format!("invalid masterbin schema JSON: {e}")))?;
        doc.sha256 = format!("{:x}", Sha256::digest(raw));
        Ok(doc)
    }

    pub fn status(&self) -> SchemaStatus {
        let table_count = self
            .classes
            .keys()
            .filter(|k| k.ends_with("List"))
            .count();
        SchemaStatus {
            class_count: self.classes.len(),
            enum_count: self.enums.len(),
            table_count,
            sha256: self.sha256.clone(),
        }
    }

    pub fn table_names(&self) -> Vec<String> {
        self.classes
            .keys()
            .filter(|k| k.ends_with("List"))
            .map(|k| k.strip_suffix("List").unwrap_or(k).to_string())
            .collect()
    }

    pub fn has_table(&self, name: &str) -> bool {
        self.classes.contains_key(&table_type(name))
    }

    pub fn get_class(&self, name: &str) -> Option<&ClassSchema> {
        self.classes.get(name)
    }
}

/// JavaScript `Number.MAX_SAFE_INTEGER` (`2^53 - 1`).
pub const JS_MAX_SAFE_INT: i64 = 9_007_199_254_740_991;
/// JavaScript `Number.MIN_SAFE_INTEGER` (`-(2^53 - 1)`).
pub const JS_MIN_SAFE_INT: i64 = -9_007_199_254_740_991;

/// Serialize `i64` as a JSON number within JS safe integer range (`[-(2^53-1), 2^53-1]`),
/// or as a lossless decimal string when outside that range.
pub fn i64_to_json_value(v: i64) -> Value {
    if (JS_MIN_SAFE_INT..=JS_MAX_SAFE_INT).contains(&v) {
        Value::from(v)
    } else {
        Value::String(v.to_string())
    }
}

/// Serialize `u64` as a JSON number within JS safe integer range (`0..=2^53-1`),
/// or as a lossless decimal string when exceeding `2^53 - 1`.
pub fn u64_to_json_value(v: u64) -> Value {
    if v <= JS_MAX_SAFE_INT as u64 {
        Value::from(v)
    } else {
        Value::String(v.to_string())
    }
}

pub fn table_type(name: &str) -> String {
    if name.ends_with("List") {
        name.to_string()
    } else {
        format!("{name}List")
    }
}

fn aes_strip16(data: &[u8], password: &[u8; 32]) -> AssetResult<Vec<u8>> {
    if data.len() < 32 {
        return Err(AssetError::unsupported("too short for MasterBin AES layer"));
    }
    let salt = &data[16..32];
    let mut ct = Vec::with_capacity(data.len() - 16);
    ct.extend_from_slice(&data[0..16]);
    ct.extend_from_slice(&data[32..]);
    if ct.len() % 16 != 0 {
        return Err(AssetError::unsupported(
            "MasterBin ciphertext length is not a multiple of 16",
        ));
    }

    let mut kdf = [0u8; 48];
    let _ = pbkdf2::<Hmac<Sha1>>(password, salt, 10, &mut kdf);
    let key: &[u8; 32] = kdf[0..32].try_into().unwrap();
    let iv: &[u8; 16] = kdf[32..48].try_into().unwrap();

    let plain = Aes256CbcDec::new(key.into(), iv.into())
        .decrypt_padded_mut::<Pkcs7>(&mut ct)
        .map_err(|_| AssetError::unsupported("MasterBin AES-256-CBC decryption failed"))?;
    if plain.len() < 16 {
        return Err(AssetError::unsupported(
            "MasterBin plaintext shorter than 16-byte nonce",
        ));
    }
    Ok(plain[16..].to_vec())
}

pub fn unpack_outer(raw: &[u8]) -> AssetResult<Vec<u8>> {
    if raw.len() < 33 {
        return Err(AssetError::unsupported("too short for MasterBin"));
    }
    let pw = outer_password();
    let gz = aes_strip16(raw, &pw)?;
    let mut dec = GzDecoder::new(&gz[..]);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)
        .map_err(|e| AssetError::unsupported(format!("MasterBin outer gzip failed: {e}")))?;
    Ok(out)
}

pub fn unpack_memorypack(raw: &[u8]) -> AssetResult<Vec<u8>> {
    let blob = unpack_outer(raw)?;
    if blob.len() < 32 {
        return Ok(blob);
    }
    let pw = inner_password();
    let br = aes_strip16(&blob, &pw)?;
    let mut out = Vec::new();
    let mut dec = brotli::Decompressor::new(&br[..], 4096);
    dec.read_to_end(&mut out)
        .map_err(|e| AssetError::unsupported(format!("MasterBin inner brotli failed: {e}")))?;
    Ok(out)
}

/// Best-effort MasterBin decrypt matching `hbrip/masterbin.py` `unpack_payload`:
/// tries full MemoryPack decrypt (`OUTER` + `INNER`), falling back to `OUTER`-only
/// for legacy FlatBuffers tables (e.g. `MasterDailyStamina`).
pub fn unpack_payload(raw: &[u8]) -> AssetResult<Vec<u8>> {
    match unpack_memorypack(raw) {
        Ok(bytes) => Ok(bytes),
        Err(_) => unpack_outer(raw),
    }
}

pub fn unpack_to_value(raw: &[u8], table: &str, schema: &MasterSchema) -> AssetResult<Value> {
    let ltype = table_type(table);
    if !schema.classes.contains_key(&ltype) {
        return Err(AssetError::not_found(format!(
            "unknown master table '{table}' ({ltype} not in schema)"
        )));
    }
    let mp = unpack_memorypack(raw)?;
    decode_memorypack(&mp, &ltype, schema)
}

pub fn decode_memorypack(mp: &[u8], root_type: &str, schema: &MasterSchema) -> AssetResult<Value> {
    let enums: HashSet<&str> = schema.enums.iter().map(String::as_str).collect();
    let mut r = MpReader {
        b: mp,
        p: 0,
        schema,
        enums,
    };
    r.read_obj(root_type)
}

struct MpReader<'a> {
    b: &'a [u8],
    p: usize,
    schema: &'a MasterSchema,
    enums: HashSet<&'a str>,
}

impl<'a> MpReader<'a> {
    fn take(&mut self, n: usize) -> AssetResult<&'a [u8]> {
        let end = self
            .p
            .checked_add(n)
            .ok_or_else(|| AssetError::unsupported("MemoryPack offset overflow"))?;
        if end > self.b.len() {
            return Err(AssetError::unsupported(format!(
                "MemoryPack EOF at {} (need {n}, len {})",
                self.p,
                self.b.len()
            )));
        }
        let s = &self.b[self.p..end];
        self.p = end;
        Ok(s)
    }

    fn u8(&mut self) -> AssetResult<u8> {
        Ok(self.take(1)?[0])
    }
    fn i8(&mut self) -> AssetResult<i8> {
        Ok(self.u8()? as i8)
    }
    fn i16(&mut self) -> AssetResult<i16> {
        let s = self.take(2)?;
        Ok(i16::from_le_bytes([s[0], s[1]]))
    }
    fn u16(&mut self) -> AssetResult<u16> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn i32(&mut self) -> AssetResult<i32> {
        let s = self.take(4)?;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u32(&mut self) -> AssetResult<u32> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn i64(&mut self) -> AssetResult<i64> {
        let s = self.take(8)?;
        Ok(i64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
    fn u64(&mut self) -> AssetResult<u64> {
        let s = self.take(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
    fn f32(&mut self) -> AssetResult<f32> {
        Ok(f32::from_bits(self.u32()?))
    }
    fn f64(&mut self) -> AssetResult<f64> {
        Ok(f64::from_bits(self.u64()?))
    }

    fn varint(&mut self) -> AssetResult<i32> {
        let b = self.i8()?;
        if b >= 0 {
            return Ok(b as i32);
        }
        match b {
            -126 => self.i32(),
            -124 => Ok(self.i16()? as i32),
            -122 => Ok(self.i8()? as i32),
            _ => Ok(b as i32),
        }
    }

    fn read_string(&mut self) -> AssetResult<Value> {
        let l = self.i32()?;
        if l == -1 {
            return Ok(Value::Null);
        }
        if l == 0 {
            return Ok(Value::String(String::new()));
        }
        if l < 0 {
            let n = (!l) as usize;
            let _utf16_len = self.i32()?;
            let raw = self.take(n)?;
            return Ok(Value::String(String::from_utf8_lossy(raw).into_owned()));
        }
        let raw = self.take((l as usize) * 2)?;
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Ok(Value::String(String::from_utf16_lossy(&units)))
    }

    fn read_value(&mut self, t: &str) -> AssetResult<Value> {
        if let Some(et) = t.strip_suffix("[]") {
            let n = self.i32()?;
            if n == -1 {
                return Ok(Value::Null);
            }
            if n < 0 {
                return Err(AssetError::unsupported(format!(
                    "negative MemoryPack array length {n}"
                )));
            }
            let mut arr = Vec::with_capacity((n as usize).min(65536));
            for _ in 0..n {
                arr.push(self.read_value(et)?);
            }
            return Ok(Value::Array(arr));
        }
        match t {
            "string" => self.read_string(),
            "bool" => Ok(Value::Bool(self.u8()? != 0)),
            "long" => Ok(i64_to_json_value(self.i64()?)),
            "ulong" => Ok(u64_to_json_value(self.u64()?)),
            "int" => Ok(Value::from(self.i32()?)),
            "uint" => Ok(Value::from(self.u32()?)),
            "short" => Ok(Value::from(self.i16()?)),
            "ushort" => Ok(Value::from(self.u16()?)),
            "byte" => Ok(Value::from(self.u8()?)),
            "sbyte" => Ok(Value::from(self.i8()?)),
            "float" => Ok(serde_json::Number::from_f64(self.f32()? as f64)
                .map(Value::Number)
                .unwrap_or(Value::Null)),
            "double" => Ok(serde_json::Number::from_f64(self.f64()?)
                .map(Value::Number)
                .unwrap_or(Value::Null)),
            other => {
                if self.enums.contains(other) {
                    Ok(Value::from(self.i32()?))
                } else if self.schema.classes.contains_key(other) {
                    self.read_obj(other)
                } else {
                    Ok(Value::from(self.i32()?))
                }
            }
        }
    }

    fn read_obj(&mut self, tname: &str) -> AssetResult<Value> {
        let spec = self.schema.classes.get(tname).ok_or_else(|| {
            AssetError::not_found(format!("MasterBin schema missing class {tname}"))
        })?;
        let cnt = self.u8()?;
        if cnt == 0xFF {
            return Ok(Value::Null);
        }
        if spec.gen == "Object" {
            let mut out = Map::new();
            for i in 0..(cnt as usize) {
                if let Some([jn, ty]) = spec.fields.get(i) {
                    out.insert(jn.clone(), self.read_value(ty)?);
                }
            }
            return Ok(Value::Object(out));
        }

        let mut sizes = Vec::with_capacity(cnt as usize);
        for _ in 0..(cnt as usize) {
            let sz = self.varint()?;
            if sz < 0 {
                return Err(AssetError::unsupported(format!(
                    "negative VersionTolerant member size {sz}"
                )));
            }
            sizes.push(sz as usize);
        }
        let mut out = Map::new();
        for (i, sz) in sizes.into_iter().enumerate() {
            let end = self
                .p
                .checked_add(sz)
                .ok_or_else(|| AssetError::unsupported("VersionTolerant member overflow"))?;
            if let Some([jn, ty]) = spec.fields.get(i) {
                match self.read_value(ty) {
                    Ok(v) => {
                        out.insert(jn.clone(), v);
                    }
                    Err(e) => {
                        out.insert(
                            jn.clone(),
                            Value::String(format!("<decode-error {ty}: {}>", e.message)),
                        );
                    }
                }
            }
            self.p = end.min(self.b.len());
        }
        Ok(Value::Object(out))
    }
}

/// Structured query over a decoded MasterData table (`{"items": [...]}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MasterQuery {
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equals: Option<String>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_master_limit")]
    pub limit: usize,
}

fn default_master_limit() -> usize {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterQueryPage {
    pub table: String,
    pub total_rows: usize,
    pub matched_rows: usize,
    pub offset: usize,
    pub limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub rows: Vec<Value>,
}

pub fn extract_rows(doc: &Value) -> &[Value] {
    if let Some(arr) = doc.get("items").and_then(Value::as_array) {
        return arr;
    }
    if let Some(obj) = doc.as_object() {
        for v in obj.values() {
            if let Some(arr) = v.as_array() {
                return arr;
            }
        }
    }
    if let Some(arr) = doc.as_array() {
        return arr;
    }
    &[]
}

pub fn query_table_doc(doc: &Value, q: &MasterQuery) -> MasterQueryPage {
    let all = extract_rows(doc);
    let total_rows = all.len();
    let needle_contains = q.contains.as_deref().map(str::to_lowercase);
    let needle_eq = q.equals.as_deref();

    let mut matched: Vec<&Value> = Vec::new();
    for row in all {
        if let Some(field) = &q.field {
            let cell = row.get(field);
            let cell_str = cell.map(value_to_plain_string).unwrap_or_default();
            if let Some(eq) = needle_eq {
                if cell_str != eq {
                    continue;
                }
            }
            if let Some(sub) = &needle_contains {
                if !cell_str.to_lowercase().contains(sub) {
                    continue;
                }
            }
        } else if let Some(sub) = &needle_contains {
            let serialized = row.to_string().to_lowercase();
            if !serialized.contains(sub) {
                continue;
            }
        }
        matched.push(row);
    }

    let matched_rows = matched.len();
    let limit = q.limit.clamp(1, 5000);
    let start = q.offset.min(matched_rows);
    let end = (start + limit).min(matched_rows);
    let rows = matched[start..end].iter().map(|v| (*v).clone()).collect();
    let next_offset = if end < matched_rows { Some(end) } else { None };

    MasterQueryPage {
        table: q.table.clone(),
        total_rows,
        matched_rows,
        offset: start,
        limit,
        next_offset,
        rows,
    }
}

fn value_to_plain_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Convert a decoded MasterData row array to RFC-4180 CSV text.
pub fn rows_to_csv(rows: &[Value]) -> String {
    let mut columns: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for r in rows {
        if let Some(obj) = r.as_object() {
            for k in obj.keys() {
                if seen.insert(k.clone()) {
                    columns.push(k.clone());
                }
            }
        }
    }
    let mut out = String::new();
    for (i, col) in columns.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_csv_cell(&mut out, col);
    }
    out.push('\n');
    for r in rows {
        for (i, col) in columns.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let val = r
                .as_object()
                .and_then(|o| o.get(col))
                .map(value_to_plain_string)
                .unwrap_or_default();
            push_csv_cell(&mut out, &val);
        }
        out.push('\n');
    }
    out
}

fn push_csv_cell(out: &mut String, s: &str) {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        out.push('"');
        for ch in s.chars() {
            if ch == '"' {
                out.push_str("\"\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
    } else {
        out.push_str(s);
    }
}

/// Semantic row-level diff between two decoded MasterData table snapshots keyed by `id_field`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterTableDiff {
    pub table: String,
    pub id_field: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<MasterRowChange>,
    pub unchanged_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterRowChange {
    pub id: String,
    pub changed_fields: Vec<String>,
}

pub fn diff_table_docs(table: &str, old_doc: &Value, new_doc: &Value, id_field: &str) -> MasterTableDiff {
    let old_map = index_by_id(extract_rows(old_doc), id_field);
    let new_map = index_by_id(extract_rows(new_doc), id_field);

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    let mut unchanged_count = 0usize;

    for (id, new_row) in &new_map {
        match old_map.get(id) {
            None => added.push(id.clone()),
            Some(old_row) => {
                if old_row == new_row {
                    unchanged_count += 1;
                } else {
                    let mut fields = Vec::new();
                    if let (Some(oo), Some(no)) = (old_row.as_object(), new_row.as_object()) {
                        let keys: HashSet<&String> = oo.keys().chain(no.keys()).collect();
                        for k in keys {
                            if oo.get(k) != no.get(k) {
                                fields.push(k.clone());
                            }
                        }
                        fields.sort();
                    }
                    changed.push(MasterRowChange {
                        id: id.clone(),
                        changed_fields: fields,
                    });
                }
            }
        }
    }
    for id in old_map.keys() {
        if !new_map.contains_key(id) {
            removed.push(id.clone());
        }
    }

    MasterTableDiff {
        table: table.to_string(),
        id_field: id_field.to_string(),
        added,
        removed,
        changed,
        unchanged_count,
    }
}

fn index_by_id<'a>(rows: &'a [Value], id_field: &str) -> BTreeMap<String, &'a Value> {
    let mut out = BTreeMap::new();
    for (idx, r) in rows.iter().enumerate() {
        let key = r
            .get(id_field)
            .map(value_to_plain_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("#{idx}"));
        out.insert(key, r);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_csv_and_diff_master_rows() {
        let old_doc = serde_json::json!({
            "items": [
                {"id": 1, "name": "Ruka", "hp": 100},
                {"id": 2, "name": "Yuki", "hp": 90}
            ]
        });
        let new_doc = serde_json::json!({
            "items": [
                {"id": 1, "name": "Ruka", "hp": 120},
                {"id": 3, "name": "Karen", "hp": 110}
            ]
        });
        let page = query_table_doc(
            &new_doc,
            &MasterQuery {
                table: "MasterCharacter".to_string(),
                field: Some("name".to_string()),
                contains: Some("kar".to_string()),
                equals: None,
                offset: 0,
                limit: 10,
            },
        );
        assert_eq!(page.matched_rows, 1);
        assert_eq!(page.rows[0]["id"], 3);

        let csv = rows_to_csv(&page.rows);
        assert!(csv.contains("Karen"));

        let diff = diff_table_docs("MasterCharacter", &old_doc, &new_doc, "id");
        assert_eq!(diff.added, vec!["3"]);
        assert_eq!(diff.removed, vec!["2"]);
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(diff.changed[0].id, "1");
        assert_eq!(diff.changed[0].changed_fields, vec!["hp"]);
    }

    #[test]
    fn safe_64bit_integer_serialization_bounds() {
        assert_eq!(i64_to_json_value(0), Value::from(0i64));
        assert_eq!(
            i64_to_json_value(JS_MAX_SAFE_INT),
            Value::from(JS_MAX_SAFE_INT)
        );
        assert_eq!(
            i64_to_json_value(JS_MIN_SAFE_INT),
            Value::from(JS_MIN_SAFE_INT)
        );
        assert_eq!(
            i64_to_json_value(JS_MAX_SAFE_INT + 1),
            Value::String("9007199254740992".to_string())
        );
        assert_eq!(
            i64_to_json_value(JS_MIN_SAFE_INT - 1),
            Value::String("-9007199254740992".to_string())
        );
        assert_eq!(
            i64_to_json_value(i64::MAX),
            Value::String(i64::MAX.to_string())
        );
        assert_eq!(
            i64_to_json_value(i64::MIN),
            Value::String(i64::MIN.to_string())
        );

        assert_eq!(
            u64_to_json_value(JS_MAX_SAFE_INT as u64),
            Value::from(JS_MAX_SAFE_INT as u64)
        );
        assert_eq!(
            u64_to_json_value(JS_MAX_SAFE_INT as u64 + 1),
            Value::String("9007199254740992".to_string())
        );
        assert_eq!(
            u64_to_json_value(u64::MAX),
            Value::String(u64::MAX.to_string())
        );

        // Verify through MemoryPack reader for both long and ulong fields
        let schema_json = serde_json::json!({
            "classes": {
                "BigIntRow": {
                    "gen": "Object",
                    "fields": [
                        ["safeLong", "long"],
                        ["unsafeLong", "long"],
                        ["negUnsafeLong", "long"],
                        ["safeUlong", "ulong"],
                        ["unsafeUlong", "ulong"]
                    ]
                }
            },
            "enums": []
        });
        let schema = MasterSchema::from_bytes(schema_json.to_string().as_bytes()).unwrap();
        let mut mp = vec![5u8]; // 5 fields
        mp.extend_from_slice(&42i64.to_le_bytes());
        mp.extend_from_slice(&(JS_MAX_SAFE_INT + 100).to_le_bytes());
        mp.extend_from_slice(&(JS_MIN_SAFE_INT - 100).to_le_bytes());
        mp.extend_from_slice(&123u64.to_le_bytes());
        mp.extend_from_slice(&u64::MAX.to_le_bytes());

        let decoded = decode_memorypack(&mp, "BigIntRow", &schema).unwrap();
        assert_eq!(decoded["safeLong"], Value::from(42));
        assert_eq!(
            decoded["unsafeLong"],
            Value::String((JS_MAX_SAFE_INT + 100).to_string())
        );
        assert_eq!(
            decoded["negUnsafeLong"],
            Value::String((JS_MIN_SAFE_INT - 100).to_string())
        );
        assert_eq!(decoded["safeUlong"], Value::from(123));
        assert_eq!(decoded["unsafeUlong"], Value::String(u64::MAX.to_string()));
    }

    #[test]
    fn real_masterbin_fixtures_decode_identically() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("..");
        let schema_path = repo_root.join("hbrip").join("masterbin_schema.json");
        let fixtures_dir = repo_root.join("tests").join("fixtures").join("masterbin");
        if !schema_path.is_file() || !fixtures_dir.is_dir() {
            return;
        }
        let schema = MasterSchema::from_file(&schema_path).unwrap();

        let octo = unpack_to_value(
            &fs::read(fixtures_dir.join("MasterOctopusHuntingEnemy.bytes")).unwrap(),
            "MasterOctopusHuntingEnemy",
            &schema,
        )
        .unwrap();
        let rows = extract_rows(&octo);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["id"], 279000001);
        assert_eq!(rows[0]["label"], "OctopusHuntingEnemySmall");
        assert_eq!(rows[2]["label"], "OctopusHuntingEnemyLarge");

        let music = unpack_to_value(
            &fs::read(fixtures_dir.join("MasterLiveMusic.bytes")).unwrap(),
            "MasterLiveMusic",
            &schema,
        )
        .unwrap();
        let m0 = &extract_rows(&music)[0];
        assert_eq!(m0["name"], "Burn My Soul");
        assert_eq!(m0["vocal"], "She is Legend");
        assert_eq!(m0["bpm"], 180);

        let deck = unpack_to_value(
            &fs::read(fixtures_dir.join("MasterCustomDeck.bytes")).unwrap(),
            "MasterCustomDeck",
            &schema,
        )
        .unwrap();
        let d0 = &extract_rows(&deck)[0];
        assert_eq!(
            d0["skillLabels"],
            serde_json::json!(["MTsukishiroSkill01", "MTsukishiroSkill04", "MTsukishiroSkill51"])
        );
        assert!(d0["passiveSkillLabels"].is_null());

        let acc = unpack_to_value(
            &fs::read(fixtures_dir.join("MasterAccessoryLevel.bytes")).unwrap(),
            "MasterAccessoryLevel",
            &schema,
        )
        .unwrap();
        assert_eq!(acc, serde_json::json!({"items": []}));

        let daily_raw = fs::read(fixtures_dir.join("MasterDailyStamina.bytes")).unwrap();
        assert!(unpack_memorypack(&daily_raw).is_err());
        let daily_plain = unpack_payload(&daily_raw).unwrap();
        assert_eq!(daily_plain, unpack_outer(&daily_raw).unwrap());
    }
}
