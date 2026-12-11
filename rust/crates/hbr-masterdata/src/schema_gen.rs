//! MasterBin MemoryPack schema generation from an Il2CppDumper `dump.cs`.
//!
//! Pure-Rust port of `hbrip/schema.py` preserving 100% byte-for-byte parity:
//! - Only `FlatbufferNative` `[MemoryPackable]` classes and enums are included.
//! - Numeric (`0`, `1`) and named (`Object`, `VersionTolerant`) layouts are
//!   supported; unreadable or unsupported attributes are refused cleanly.
//! - Compact single-line UTF-8 JSON with deterministic key order (`classes` then
//!   `enums`, sorted class keys, `gen` then `fields`, dump-order fields) and
//!   platform line ending translation matching `hbrip/schema.py`.
//! - Atomic write via exclusive temporary sibling + `MoveFileExW` / `rename` so
//!   failed runs leave any preexisting destination untouched.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hbr_asset_types::{AssetError, AssetResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::MasterSchema;

static SCHEMA_PART_NONCE: AtomicU64 = AtomicU64::new(1);

/// Single `[MemoryPackable]` class entry in a generated MasterBin schema.
///
/// Field declaration order (`gen`, then `fields`) is load-bearing because
/// compact JSON serialization must match `hbrip/schema.py` byte-for-byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedClass {
    pub gen: String,
    pub fields: Vec<[String; 2]>,
}

/// Generated MasterBin schema document (`{"classes":{...},"enums":[...]}`).
///
/// Field declaration order (`classes`, then `enums`) and `BTreeMap` sorting
/// guarantee byte-identical output regardless of input block ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedSchema {
    pub classes: BTreeMap<String, GeneratedClass>,
    pub enums: Vec<String>,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_field_type_char(c: char) -> bool {
    is_word_char(c) || matches!(c, '.' | '[' | ']')
}

fn take_while_slice<F>(s: &str, mut pred: F) -> &str
where
    F: FnMut(char) -> bool,
{
    let end = s
        .char_indices()
        .find(|&(_, c)| !pred(c))
        .map_or(s.len(), |(idx, _)| idx);
    &s[..end]
}

fn take_word(s: &str) -> &str {
    take_while_slice(s, is_word_char)
}

fn lower_camel(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => {
            let mut out = String::with_capacity(name.len());
            for lc in first.to_lowercase() {
                out.push(lc);
            }
            out.push_str(chars.as_str());
            out
        }
    }
}

fn normalize_newlines(s: &str) -> Cow<'_, str> {
    if !s.contains('\r') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Split `text` identically to Python `re.split(r"^// Namespace: *", text, flags=re.MULTILINE)[1:]`.
fn split_namespace_blocks(text: &str) -> Vec<&str> {
    const MARKER: &str = "// Namespace:";
    let bytes = text.as_bytes();
    let mut matches: Vec<(usize, usize)> = Vec::new();

    let mut line_start = 0usize;
    loop {
        if text[line_start..].starts_with(MARKER) {
            let mut end = line_start + MARKER.len();
            while end < bytes.len() && bytes[end] == b' ' {
                end += 1;
            }
            matches.push((line_start, end));
        }
        match text[line_start..].find('\n') {
            Some(rel) => {
                line_start = line_start + rel + 1;
                if line_start >= text.len() {
                    break;
                }
            }
            None => break,
        }
    }

    let mut blocks = Vec::with_capacity(matches.len());
    for i in 0..matches.len() {
        let start = matches[i].1;
        let end = if i + 1 < matches.len() {
            matches[i + 1].0
        } else {
            text.len()
        };
        blocks.push(&text[start..end]);
    }
    blocks
}

/// Collect all matches of `public enum (\w+)\b` in `body`.
fn collect_enums(body: &str, enums: &mut BTreeSet<String>) {
    const PREFIX: &str = "public enum ";
    let mut offset = 0usize;
    while let Some(rel) = body[offset..].find(PREFIX) {
        let start = offset + rel + PREFIX.len();
        let word = take_word(&body[start..]);
        if !word.is_empty() {
            enums.insert(word.to_string());
            offset = start + word.len();
        } else {
            offset = start;
        }
    }
}

/// Find the first match of `^public (?:sealed )?class (\w+)\b` (`re.MULTILINE`) in `body`.
/// Returns `(match_start, match_end, class_name)`.
fn find_first_class(body: &str) -> Option<(usize, usize, &str)> {
    let mut line_start = 0usize;
    loop {
        let rest = &body[line_start..];
        let after_prefix = rest
            .strip_prefix("public class ")
            .or_else(|| rest.strip_prefix("public sealed class "));
        if let Some(after) = after_prefix {
            let name = take_word(after);
            if !name.is_empty() {
                let prefix_len = rest.len() - after.len();
                let end = line_start + prefix_len + name.len();
                return Some((line_start, end, name));
            }
        }
        match rest.find('\n') {
            Some(rel) => {
                line_start = line_start + rel + 1;
                if line_start >= body.len() {
                    break;
                }
            }
            None => break,
        }
    }
    None
}

/// Find the first match of `\[MemoryPackable\(\s*(?:\w+\.)*(\w+)` in `attributes`.
fn find_memorypackable_arg(attributes: &str) -> Option<&str> {
    const PREFIX: &str = "[MemoryPackable(";
    let mut offset = 0usize;
    while let Some(rel) = attributes[offset..].find(PREFIX) {
        let after_prefix = offset + rel + PREFIX.len();
        let ws_len: usize = attributes[after_prefix..]
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(char::len_utf8)
            .sum();
        let mut pos = after_prefix + ws_len;
        let first = take_word(&attributes[pos..]);
        if !first.is_empty() {
            let mut last = first;
            pos += first.len();
            while let Some(after_dot) = attributes[pos..].strip_prefix('.') {
                let next = take_word(after_dot);
                if next.is_empty() {
                    break;
                }
                last = next;
                pos += 1 + next.len();
            }
            return Some(last);
        }
        offset = after_prefix;
    }
    None
}

fn map_generation_type(token: &str) -> Option<&'static str> {
    match token {
        "0" | "Object" => Some("Object"),
        "1" | "VersionTolerant" => Some("VersionTolerant"),
        _ => None,
    }
}

/// Find the first match of `\[JsonProperty\("([^"]*)"\)\]` in `line`.
fn find_json_property(line: &str) -> Option<&str> {
    const PREFIX: &str = "[JsonProperty(\"";
    let mut offset = 0usize;
    while let Some(rel) = line[offset..].find(PREFIX) {
        let start = offset + rel + PREFIX.len();
        if let Some(quote_rel) = line[start..].find('"') {
            let after_quote = start + quote_rel + 1;
            if line[after_quote..].starts_with(")]") {
                return Some(&line[start..start + quote_rel]);
            }
        }
        offset = start;
    }
    None
}

/// Find the first match of `public readonly ([\w.\[\]]+) (\w+);` in `line`.
fn find_readonly_field(line: &str) -> Option<(&str, &str)> {
    const PREFIX: &str = "public readonly ";
    let mut offset = 0usize;
    while let Some(rel) = line[offset..].find(PREFIX) {
        let after_prefix = offset + rel + PREFIX.len();
        let cs_type = take_while_slice(&line[after_prefix..], is_field_type_char);
        if !cs_type.is_empty() {
            let after_type = after_prefix + cs_type.len();
            if let Some(after_space) = line[after_type..].strip_prefix(' ') {
                let field_name = take_word(after_space);
                if !field_name.is_empty() && after_space[field_name.len()..].starts_with(';') {
                    return Some((cs_type, field_name));
                }
            }
        }
        offset = after_prefix;
    }
    None
}

/// Build a `GeneratedSchema` from an in-memory Il2CppDumper `dump.cs` string.
pub fn build_schema_from_dumpcs_str(raw: &str) -> AssetResult<GeneratedSchema> {
    let stripped = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let normalized = normalize_newlines(stripped);
    let text = normalized.as_ref();

    let mut classes: BTreeMap<String, GeneratedClass> = BTreeMap::new();
    let mut enums: BTreeSet<String> = BTreeSet::new();

    for block in split_namespace_blocks(text) {
        let (namespace, body) = match block.split_once('\n') {
            Some((ns, rest)) => (ns, rest),
            None => (block, ""),
        };
        if namespace.trim() != "FlatbufferNative" {
            continue;
        }
        collect_enums(body, &mut enums);

        let Some((decl_start, decl_end, name)) = find_first_class(body) else {
            continue;
        };
        let attributes = &body[..decl_start];
        if !attributes.contains("[MemoryPackable") {
            continue;
        }
        let generation = find_memorypackable_arg(attributes)
            .and_then(map_generation_type)
            .ok_or_else(|| {
                AssetError::invalid_argument(format!(
                    "Unreadable or unsupported MemoryPackable layout: {name}"
                ))
            })?;

        if classes.contains_key(name) {
            return Err(AssetError::invalid_argument(format!(
                "Duplicate MemoryPackable class: {name}"
            )));
        }

        let mut fields: Vec<[String; 2]> = Vec::new();
        let mut pending: Option<String> = None;
        for line in body[decl_end..].lines() {
            if let Some(prop) = find_json_property(line) {
                pending = Some(prop.to_string());
            }
            if let Some((cs_type, field_name)) = find_readonly_field(line) {
                let json_name = pending
                    .take()
                    .unwrap_or_else(|| lower_camel(field_name));
                fields.push([json_name, cs_type.to_string()]);
            }
        }

        classes.insert(
            name.to_string(),
            GeneratedClass {
                gen: generation.to_string(),
                fields,
            },
        );
    }

    if classes.is_empty() {
        return Err(AssetError::invalid_argument(
            "No FlatbufferNative MemoryPackable classes found in the supplied dump",
        ));
    }

    Ok(GeneratedSchema {
        classes,
        enums: enums.into_iter().collect(),
    })
}

/// Read an Il2CppDumper `dump.cs` file as UTF-8 (with optional BOM) and build a `GeneratedSchema`.
pub fn build_schema_from_dumpcs(path: &Path) -> AssetResult<GeneratedSchema> {
    let raw_bytes = fs::read(path).map_err(|e| {
        AssetError::io(format!(
            "failed to read dump.cs {}: {e}",
            path.display()
        ))
    })?;
    let raw_text = String::from_utf8(raw_bytes).map_err(|e| {
        AssetError::invalid_argument(format!(
            "dump.cs is not valid UTF-8 ({}): {e}",
            path.display()
        ))
    })?;
    build_schema_from_dumpcs_str(&raw_text)
}

/// Render `doc` as compact single-line UTF-8 JSON with a trailing `\n`.
///
/// Matches Python `json.dumps(doc, ensure_ascii=False, separators=(",", ":")) + "\n"`.
pub fn render_schema_json(doc: &GeneratedSchema) -> AssetResult<String> {
    let mut json = serde_json::to_string(doc).map_err(|e| {
        AssetError::internal(format!("failed to serialize generated schema JSON: {e}"))
    })?;
    json.push('\n');
    Ok(json)
}

/// Render `doc` into the exact platform bytes (`\r\n` on Windows, `\n` elsewhere).
pub fn platform_schema_bytes(doc: &GeneratedSchema) -> AssetResult<Vec<u8>> {
    let lf = render_schema_json(doc)?;
    #[cfg(windows)]
    {
        Ok(lf.replace('\n', "\r\n").into_bytes())
    }
    #[cfg(not(windows))]
    {
        Ok(lf.into_bytes())
    }
}

fn reserve_temp_file(dest: &Path) -> AssetResult<(PathBuf, fs::File)> {
    let fname = dest.file_name().filter(|n| !n.is_empty()).ok_or_else(|| {
        AssetError::invalid_argument(format!(
            "invalid schema destination path: {}",
            dest.display()
        ))
    })?;
    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => {
            return Err(AssetError::invalid_argument(format!(
                "invalid schema destination path without parent: {}",
                dest.display()
            )));
        }
    };
    let pid = std::process::id();
    for _ in 0..1024 {
        let nonce = SCHEMA_PART_NONCE.fetch_add(1, Ordering::Relaxed);
        let mut name = fname.to_os_string();
        name.push(format!(".part.{pid}.{nonce}.tmp"));
        let candidate = parent.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(AssetError::io(format!(
                    "failed to create temporary schema file beside {}: {e}",
                    dest.display()
                )));
            }
        }
    }
    Err(AssetError::io(format!(
        "failed to allocate unique temporary schema file beside {}",
        dest.display()
    )))
}

fn replace_file_atomic(tmp: &Path, dst: &Path) -> AssetResult<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;

        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }

        let src_w: Vec<u16> = tmp
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = dst
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        Err(AssetError::io(format!(
            "failed to replace {}: {err}",
            dst.display()
        )))
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dst)
            .map_err(|e| AssetError::io(format!("failed to replace {}: {e}", dst.display())))
    }
}

/// Atomically write `doc` to `dest` and return the lowercase SHA-256 hex digest
/// of the exact bytes written to disk.
///
/// The parent directory is never created automatically; preexisting sibling
/// `.tmp` files are never overwritten; and any write or replace error removes
/// only the temporary file reserved by this call, leaving any preexisting
/// `dest` untouched.
pub fn write_schema_atomic(doc: &GeneratedSchema, dest: &Path) -> AssetResult<String> {
    let data = platform_schema_bytes(doc)?;
    let digest = format!("{:x}", Sha256::digest(&data));
    let (tmp_path, mut file) = reserve_temp_file(dest)?;

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(&data)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(AssetError::io(format!(
            "failed to write temporary schema {}: {e}",
            tmp_path.display()
        )));
    }

    if let Err(e) = replace_file_atomic(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    Ok(digest)
}

/// Read a MasterBin schema file once, validate that it is a JSON object with a
/// `"classes"` object and `"enums"` array, and return `(MasterSchema, sha256)`
/// computed over the exact raw bytes read.
///
/// Used to freeze `--schema` inputs before preset workers run so later edits on
/// disk cannot affect decoding or diverge from the reported digest.
pub fn read_and_validate_schema_file(path: &Path) -> AssetResult<(MasterSchema, String)> {
    if path.as_os_str().is_empty() {
        return Err(AssetError::invalid_argument(
            "master schema path must not be empty",
        ));
    }
    let raw = fs::read(path).map_err(|e| {
        AssetError::io(format!(
            "master schema not readable: {}: {e}",
            path.display()
        ))
    })?;
    let digest = format!("{:x}", Sha256::digest(&raw));

    let value: Value = serde_json::from_slice(&raw).map_err(|e| {
        AssetError::invalid_argument(format!(
            "master schema is not JSON: {}: {e}",
            path.display()
        ))
    })?;
    let Some(obj) = value.as_object() else {
        return Err(AssetError::invalid_argument(format!(
            "master schema must be a JSON object: {}",
            path.display()
        )));
    };
    let has_classes = obj.get("classes").is_some_and(Value::is_object);
    let has_enums = obj.get("enums").is_some_and(Value::is_array);
    if !has_classes || !has_enums {
        return Err(AssetError::invalid_argument(format!(
            "{} is not a master schema (needs classes and enums)",
            path.display()
        )));
    }

    let mut schema: MasterSchema = serde_json::from_value(value).map_err(|e| {
        AssetError::invalid_argument(format!(
            "invalid master schema structure in {}: {e}",
            path.display()
        ))
    })?;
    schema.sha256 = digest.clone();
    Ok((schema, digest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbr_asset_types::AssetErrorCode;
    use std::sync::atomic::AtomicU64;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hbr_masterdata_schema_test_{}_{}_{}",
                std::process::id(),
                n,
                label
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const LAYOUT: &str = "// Namespace: Other\n\
public enum Foreign { A }\n\
// Namespace: FlatbufferNative\n\
public enum SampleKind { A, B }\n\
// Namespace: FlatbufferNative\n\
[MemoryPackable(1, 0)]\n\
public class Sample\n\
{\n\
    [JsonProperty(\"displayName\")]\n\
    public readonly string Name;\n\
    [JsonProperty(\"kind\")] public readonly SampleKind Kind;\n\
    public readonly int Plain;\n\
}\n\
// Namespace: FlatbufferNative\n\
[MemoryPackable(GenerateType.Object)]\n\
public class SampleList\n\
{\n\
    [JsonProperty(\"items\")]\n\
    public readonly Sample[] Items;\n\
}\n\
// Namespace: FlatbufferNative\n\
public class Dummy { }\n";

    #[test]
    fn numeric_and_named_generation_types_keep_wire_layout() {
        let doc = build_schema_from_dumpcs_str(LAYOUT).unwrap();

        assert_eq!(doc.enums, vec!["SampleKind".to_string()]);
        assert_eq!(doc.classes.len(), 2);

        let sample = &doc.classes["Sample"];
        assert_eq!(sample.gen, "VersionTolerant");
        assert_eq!(
            sample.fields,
            vec![
                ["displayName".to_string(), "string".to_string()],
                ["kind".to_string(), "SampleKind".to_string()],
                ["plain".to_string(), "int".to_string()],
            ]
        );

        let sample_list = &doc.classes["SampleList"];
        assert_eq!(sample_list.gen, "Object");
        assert_eq!(
            sample_list.fields,
            vec![["items".to_string(), "Sample[]".to_string()]]
        );

        let rendered = render_schema_json(&doc).unwrap();
        assert_eq!(
            rendered,
            "{\"classes\":{\"Sample\":{\"gen\":\"VersionTolerant\",\"fields\":[[\"displayName\",\"string\"],[\"kind\",\"SampleKind\"],[\"plain\",\"int\"]]},\"SampleList\":{\"gen\":\"Object\",\"fields\":[[\"items\",\"Sample[]\"]]}},\"enums\":[\"SampleKind\"]}\n"
        );
    }

    #[test]
    fn sealed_class_empty_json_property_qualified_gen_and_newlines() {
        let dump = "\
// Namespace: FlatbufferNative\r\n\
public enum Zebra { Z }\r\n\
public enum Alpha { A }\r\n\
public enum Alpha { A }\r\n\
// Namespace: FlatbufferNative\r\
[MemoryPackable(  MemoryPack.GenerateType.VersionTolerant )]\r\
public sealed class SealedSample\r\
{\r\
    [JsonProperty(\"\")]\r\
    public readonly int Blank;\r\
    public readonly System.Int32[][] Matrix;\r\
    public readonly int ID;\r\
}\r\n";
        let doc = build_schema_from_dumpcs_str(dump).unwrap();
        assert_eq!(doc.enums, vec!["Alpha".to_string(), "Zebra".to_string()]);
        let cls = &doc.classes["SealedSample"];
        assert_eq!(cls.gen, "VersionTolerant");
        assert_eq!(
            cls.fields,
            vec![
                ["".to_string(), "int".to_string()],
                ["matrix".to_string(), "System.Int32[][]".to_string()],
                ["iD".to_string(), "int".to_string()],
            ]
        );
    }

    #[test]
    fn unsupported_or_unreadable_layout_is_refused() {
        for arg in ["2", "GenerateType.CircularReference", "/* unreadable */", ""] {
            let text = format!(
                "// Namespace: FlatbufferNative\n[MemoryPackable({arg})]\npublic class Sample {{ }}"
            );
            let err = build_schema_from_dumpcs_str(&text).unwrap_err();
            assert_eq!(err.code, AssetErrorCode::InvalidArgument);
            assert!(
                err.message
                    .contains("Unreadable or unsupported MemoryPackable layout: Sample"),
                "unexpected error for arg {arg:?}: {}",
                err.message
            );
        }

        let bare = "// Namespace: FlatbufferNative\n[MemoryPackable]\npublic class Sample { }";
        let err = build_schema_from_dumpcs_str(bare).unwrap_err();
        assert_eq!(err.code, AssetErrorCode::InvalidArgument);
        assert!(err
            .message
            .contains("Unreadable or unsupported MemoryPackable layout: Sample"));
    }

    #[test]
    fn same_name_collision_is_refused() {
        let text = "// Namespace: FlatbufferNative\n[MemoryPackable(0)]\npublic class Sample { }\n\
                    // Namespace: FlatbufferNative\n[MemoryPackable(0)]\npublic class Sample { }\n";
        let err = build_schema_from_dumpcs_str(text).unwrap_err();
        assert_eq!(err.code, AssetErrorCode::InvalidArgument);
        assert!(err
            .message
            .contains("Duplicate MemoryPackable class: Sample"));
    }

    #[test]
    fn dump_without_classes_is_refused() {
        let text = "// Namespace: Other\npublic class Dummy { }\n";
        let err = build_schema_from_dumpcs_str(text).unwrap_err();
        assert_eq!(err.code, AssetErrorCode::InvalidArgument);
        assert!(err
            .message
            .contains("No FlatbufferNative MemoryPackable classes found in the supplied dump"));

        let err_empty = build_schema_from_dumpcs_str("").unwrap_err();
        assert_eq!(err_empty.code, AssetErrorCode::InvalidArgument);
        assert!(err_empty
            .message
            .contains("No FlatbufferNative MemoryPackable classes"));
    }

    #[test]
    fn utf8_bom_before_first_flatbuffernative_block_is_accepted() {
        let first = "// Namespace: FlatbufferNative\n[MemoryPackable(0)]\n\
                     public class First { public readonly int A; }\n";
        let text = format!("{first}{LAYOUT}");

        let tmp = TempDir::new("bom");
        let plain_path = tmp.path().join("plain.cs");
        let bom_path = tmp.path().join("bom.cs");
        fs::write(&plain_path, text.as_bytes()).unwrap();
        let mut bom_bytes = vec![0xEF, 0xBB, 0xBF];
        bom_bytes.extend_from_slice(text.as_bytes());
        fs::write(&bom_path, &bom_bytes).unwrap();

        let plain = build_schema_from_dumpcs(&plain_path).unwrap();
        let bom = build_schema_from_dumpcs(&bom_path).unwrap();
        assert_eq!(bom, plain);
        assert!(bom.classes.contains_key("First"));
        assert_eq!(
            bom.classes["First"].fields,
            vec![["a".to_string(), "int".to_string()]]
        );

        let bom_str = format!("\u{FEFF}{text}");
        assert_eq!(build_schema_from_dumpcs_str(&bom_str).unwrap(), plain);
    }

    #[test]
    fn invalid_utf8_and_missing_dump_are_refused() {
        let tmp = TempDir::new("bad_input");
        let bad_utf8 = tmp.path().join("bad.cs");
        fs::write(&bad_utf8, [0xFFu8, 0xFE, 0x00]).unwrap();
        let err = build_schema_from_dumpcs(&bad_utf8).unwrap_err();
        assert_eq!(err.code, AssetErrorCode::InvalidArgument);

        let missing = tmp.path().join("none.cs");
        let err = build_schema_from_dumpcs(&missing).unwrap_err();
        assert_eq!(err.code, AssetErrorCode::IoError);
    }

    #[test]
    fn block_order_does_not_change_the_document() {
        let first = render_schema_json(&build_schema_from_dumpcs_str(LAYOUT).unwrap()).unwrap();
        let blocks: Vec<&str> = LAYOUT.split("// Namespace: ").skip(1).collect();
        let mut reordered = String::new();
        for block in blocks.into_iter().rev() {
            reordered.push_str("// Namespace: ");
            reordered.push_str(block);
        }
        let second =
            render_schema_json(&build_schema_from_dumpcs_str(&reordered).unwrap()).unwrap();
        assert_eq!(second, first);
    }

    #[test]
    fn write_and_platform_bytes_agree_with_sha256_on_disk() {
        let tmp = TempDir::new("platform_bytes");
        let doc = build_schema_from_dumpcs_str(LAYOUT).unwrap();
        let out = tmp.path().join("schema.json");

        let returned = write_schema_atomic(&doc, &out).unwrap();
        let expected_bytes = platform_schema_bytes(&doc).unwrap();
        let disk_bytes = fs::read(&out).unwrap();

        assert_eq!(disk_bytes, expected_bytes);
        assert_eq!(returned, format!("{:x}", Sha256::digest(&expected_bytes)));
        assert_eq!(returned, format!("{:x}", Sha256::digest(&disk_bytes)));

        let lf_bytes = render_schema_json(&doc).unwrap().into_bytes();
        let lf_digest = format!("{:x}", Sha256::digest(&lf_bytes));
        // Pinned digests computed directly by Python hbrip/schema.py on LAYOUT.
        assert_eq!(
            lf_digest,
            "745abaaed985d852776f0c4b407da9b9f9aef75bd9729eb2c8364774dfe12e66"
        );

        #[cfg(windows)]
        {
            assert!(disk_bytes.ends_with(b"\r\n"));
            assert_ne!(returned, lf_digest);
            assert_eq!(
                returned,
                "3f057b2dfb376126eb7b19faf332603d8de1d176a472cfe1e9193587dc427f04"
            );
        }
        #[cfg(not(windows))]
        {
            assert!(disk_bytes.ends_with(b"\n"));
            assert!(!disk_bytes.ends_with(b"\r\n"));
            assert_eq!(returned, lf_digest);
        }
    }

    #[test]
    fn non_ascii_json_property_and_namespace_spacing_match_python() {
        let dump = "\
preamble ignored\n\
// Namespace:FlatbufferNative\n\
[MemoryPackable(0)]\n\
public class Localized\n\
{\n\
    [JsonProperty(\"表示名\")]\n\
    public readonly string Label;\n\
}\n\
// Namespace:   FlatbufferNative   \n\
[MemoryPackable(VersionTolerant)]\n\
public class Extra { public readonly int Val; }\n";
        let doc = build_schema_from_dumpcs_str(dump).unwrap();
        let rendered = render_schema_json(&doc).unwrap();
        assert_eq!(
            rendered,
            "{\"classes\":{\"Extra\":{\"gen\":\"VersionTolerant\",\"fields\":[[\"val\",\"int\"]]},\"Localized\":{\"gen\":\"Object\",\"fields\":[[\"表示名\",\"string\"]]}},\"enums\":[]}\n"
        );
    }

    #[test]
    fn write_never_overwrites_preexisting_part_tmp_sibling() {
        let tmp = TempDir::new("preserve_existing_tmp");
        let out = tmp.path().join("schema.json");
        let pid = std::process::id();
        let base_nonce = SCHEMA_PART_NONCE.load(Ordering::Relaxed);
        let mut preexisting = Vec::new();
        for offset in 0..16u64 {
            let p = tmp
                .path()
                .join(format!("schema.json.part.{pid}.{}.tmp", base_nonce + offset));
            fs::write(&p, b"keep-me").unwrap();
            preexisting.push(p);
        }

        let doc = build_schema_from_dumpcs_str(LAYOUT).unwrap();
        write_schema_atomic(&doc, &out).unwrap();

        for p in &preexisting {
            assert_eq!(fs::read(p).unwrap(), b"keep-me");
        }
        assert!(out.is_file());
    }

    #[test]
    fn write_leaves_no_temporary_behind_and_replaces_existing_file() {
        let tmp = TempDir::new("atomic_clean");
        let out_dir = tmp.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let out = out_dir.join("schema.json");
        fs::write(&out, b"original").unwrap();

        let doc = build_schema_from_dumpcs_str(LAYOUT).unwrap();
        let digest = write_schema_atomic(&doc, &out).unwrap();

        let mut entries: Vec<String> = fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["schema.json".to_string()]);
        assert_eq!(
            format!("{:x}", Sha256::digest(fs::read(&out).unwrap())),
            digest
        );
    }

    #[test]
    fn bad_dump_keeps_existing_destination_bytes_and_writes_nothing() {
        let tmp = TempDir::new("refusal_keeps_dest");
        let dump = tmp.path().join("dump.cs");
        fs::write(&dump, "// Namespace: Other\npublic class Dummy { }\n").unwrap();
        let dest = tmp.path().join("schema.json");
        fs::write(&dest, b"original").unwrap();

        let res = build_schema_from_dumpcs(&dump).and_then(|doc| write_schema_atomic(&doc, &dest));
        assert!(res.is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"original");

        // Also test refusal when destination does not exist yet
        let tmp2 = TempDir::new("refusal_writes_nothing");
        let dump2 = tmp2.path().join("dump.cs");
        fs::write(&dump2, "[MemoryPackable(2)]\npublic class Sample { }").unwrap();
        let absent = tmp2.path().join("absent.json");
        let res2 =
            build_schema_from_dumpcs(&dump2).and_then(|doc| write_schema_atomic(&doc, &absent));
        assert!(res2.is_err());
        assert!(!absent.exists());
        let entries: Vec<String> = fs::read_dir(tmp2.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["dump.cs".to_string()]);
    }

    #[test]
    fn write_never_creates_missing_parent_and_cleans_up_on_replace_error() {
        let tmp = TempDir::new("write_errors");
        let doc = build_schema_from_dumpcs_str(LAYOUT).unwrap();

        let missing_parent = tmp.path().join("does_not_exist");
        let dest_in_missing = missing_parent.join("schema.json");
        assert!(write_schema_atomic(&doc, &dest_in_missing).is_err());
        assert!(!missing_parent.exists());

        // Destination is an existing directory -> atomic replace fails & removes temp file.
        let dir_dest = tmp.path().join("existing_dir");
        fs::create_dir_all(&dir_dest).unwrap();
        assert!(write_schema_atomic(&doc, &dir_dest).is_err());

        let entries: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["existing_dir".to_string()]);
    }

    #[test]
    fn read_and_validate_schema_file_validates_and_freezes_snapshot() {
        let tmp = TempDir::new("validate_schema");

        // Empty path rejected
        let err = read_and_validate_schema_file(Path::new("")).unwrap_err();
        assert_eq!(err.code, AssetErrorCode::InvalidArgument);
        assert!(err.message.to_lowercase().contains("schema"));

        // Missing file rejected
        let err = read_and_validate_schema_file(&tmp.path().join("missing.json")).unwrap_err();
        assert_eq!(err.code, AssetErrorCode::IoError);
        assert!(err.message.to_lowercase().contains("schema"));

        // Invalid JSON rejected
        let bad_json = tmp.path().join("bad.json");
        fs::write(&bad_json, b"{not json").unwrap();
        let err = read_and_validate_schema_file(&bad_json).unwrap_err();
        assert_eq!(err.code, AssetErrorCode::InvalidArgument);

        // Non-object JSON rejected
        let arr_json = tmp.path().join("arr.json");
        fs::write(&arr_json, b"[]").unwrap();
        let err = read_and_validate_schema_file(&arr_json).unwrap_err();
        assert_eq!(err.code, AssetErrorCode::InvalidArgument);

        // Missing or wrong-typed classes / enums rejected
        for (name, body) in [
            ("no_classes.json", b"{\"enums\":[]}".as_slice()),
            ("no_enums.json", b"{\"classes\":{}}".as_slice()),
            ("bad_classes.json", b"{\"classes\":[],\"enums\":[]}".as_slice()),
            ("bad_enums.json", b"{\"classes\":{},\"enums\":{}}".as_slice()),
        ] {
            let p = tmp.path().join(name);
            fs::write(&p, body).unwrap();
            let err = read_and_validate_schema_file(&p).unwrap_err();
            assert_eq!(err.code, AssetErrorCode::InvalidArgument, "case {name}");
        }

        // Valid schema freezes bytes and digest against later edits
        let schema_path = tmp.path().join("schema.json");
        let original =
            br#"{"classes":{"FrozenList":{"gen":"Object","fields":[["items","int[]"]]}},"enums":[]}"#;
        fs::write(&schema_path, original).unwrap();

        let (frozen, digest) = read_and_validate_schema_file(&schema_path).unwrap();
        fs::write(&schema_path, br#"{"classes":{},"enums":[]}"#).unwrap();

        let expected_digest = format!("{:x}", Sha256::digest(original));
        assert_eq!(digest, expected_digest);
        assert_eq!(frozen.sha256, expected_digest);
        assert!(frozen.has_table("Frozen"));
    }

    #[test]
    fn bundled_masterbin_schema_roundtrips_byte_for_byte() {
        let schema_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("..")
            .join("hbrip")
            .join("masterbin_schema.json");
        if !schema_path.is_file() {
            return;
        }
        let raw = fs::read(&schema_path).unwrap();
        let (validated, digest) = read_and_validate_schema_file(&schema_path).unwrap();
        assert_eq!(digest, format!("{:x}", Sha256::digest(&raw)));
        assert!(!validated.classes.is_empty());

        let generated: GeneratedSchema = serde_json::from_slice(&raw).unwrap();
        let rendered_lf = render_schema_json(&generated).unwrap();
        let raw_lf = String::from_utf8(raw).unwrap().replace("\r\n", "\n");
        assert_eq!(rendered_lf, raw_lf);
    }
}
