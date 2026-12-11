//! Pure-Rust 1:1 port of the `hbrip/langpack/` package
//! (`strings.py`, `mapper.py`, `text.py`, `assets.py`, `build.py`).
//!
//! Builds localized text overlays, image/font asset packs, `mapper.json`, and
//! `_langpack_report.json` by aligning base Lua story scripts between a global
//! build and a source build.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use hbr_asset_types::{AssetError, AssetResult};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};

use crate::localization_md5_key;
use crate::zh_convert::to_simplified_chinese;

/// Hardcoded template languages included in `mapper.json["text"]`
/// (matching `hbrip/langpack/build.py::_TEMPLATE_LANGS`).
const TEMPLATE_LANGS: &[&str] = &["ko", "zhTW"];

/// Extension priority when resolving localized or base font/material assets
/// (matching `hbrip/langpack/assets.py::resolve_source_font`).
const FONT_EXTENSIONS: &[&str] = &[".asset.json", ".asset", ".mat", ".mat.json"];

/// Entry in `LoadLocalizeImageConfig.asset.json` / `LoadLocalizeImageConfig.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LangpackImageEntry {
    #[serde(rename = "imageName")]
    pub image_name: String,
    #[serde(default)]
    pub path: String,
    #[serde(rename = "localizeImageName", default)]
    pub localize_image_name: String,
    #[serde(rename = "type", default)]
    pub asset_type: i64,
}

/// Entry in `LoadLocalizeFontConfig.asset.json` / `LoadLocalizeFontConfig.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LangpackFontEntry {
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(rename = "type", default)]
    pub asset_type: i64,
}

/// Pairing statistics returned by [`build_pair_map`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LangpackPairStats {
    pub files_total: usize,
    pub files_paired: usize,
    pub drift_files: usize,
}

/// Text fill report with the exact 8 keys emitted by `hbrip/langpack/text.py::fill_text`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LangpackTextReport {
    pub labels_total: usize,
    pub filled_primary: usize,
    pub filled_fallback: usize,
    pub map_pairs: usize,
    pub files_total: usize,
    pub files_paired: usize,
    pub drift_files: usize,
    pub omitted: usize,
}

/// Image or font copy report (`total`, `resolved`, `missing`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LangpackAssetReport {
    pub total: usize,
    pub resolved: usize,
    pub missing: usize,
}

/// Full request specification for [`build_langpack`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LangpackBuildRequest {
    pub global_root: PathBuf,
    pub source_root: PathBuf,
    pub target: String,
    pub out_dir: PathBuf,
    #[serde(default = "default_ref_lang")]
    pub ref_lang: String,
    #[serde(default = "default_base_lang")]
    pub base_lang: String,
    #[serde(default)]
    pub fallback: Option<String>,
    #[serde(default)]
    pub do_images: bool,
    #[serde(default)]
    pub do_fonts: bool,
}

fn default_ref_lang() -> String {
    "ko".to_string()
}

fn default_base_lang() -> String {
    "ja".to_string()
}

impl LangpackBuildRequest {
    /// Create a build request with the standard defaults (`ref_lang = "ko"`,
    /// `base_lang = "ja"`, `fallback = None`, `do_images = false`, `do_fonts = false`).
    pub fn new(
        global_root: impl Into<PathBuf>,
        source_root: impl Into<PathBuf>,
        target: impl Into<String>,
        out_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            global_root: global_root.into(),
            source_root: source_root.into(),
            target: target.into(),
            out_dir: out_dir.into(),
            ref_lang: default_ref_lang(),
            base_lang: default_base_lang(),
            fallback: None,
            do_images: false,
            do_fonts: false,
        }
    }

    pub fn with_ref_lang(mut self, ref_lang: impl Into<String>) -> Self {
        self.ref_lang = ref_lang.into();
        self
    }

    pub fn with_base_lang(mut self, base_lang: impl Into<String>) -> Self {
        self.base_lang = base_lang.into();
        self
    }

    pub fn with_fallback(mut self, fallback: impl Into<String>) -> Self {
        self.fallback = Some(fallback.into());
        self
    }

    pub fn with_images(mut self, do_images: bool) -> Self {
        self.do_images = do_images;
        self
    }

    pub fn with_fonts(mut self, do_fonts: bool) -> Self {
        self.do_fonts = do_fonts;
        self
    }
}

/// Summary written to `langpack/<target>/_langpack_report.json` and returned by
/// [`build_langpack`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LangpackBuildSummary {
    pub target: String,
    pub text: LangpackTextReport,
    pub images: LangpackAssetReport,
    pub fonts: LangpackAssetReport,
}

// ---------------------------------------------------------------------------
// strings.py port
// ---------------------------------------------------------------------------

fn emit_token(out: &mut Vec<String>, s: String) {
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

/// Pure tokenizer matching `hbrip/langpack/strings.py::extract` 1:1.
///
/// Intentional behavioral differences from `crate::extract_lua_strings`:
/// - Does **not** skip Lua `--` comments.
/// - Recognizes level-0 `[[...]]` long strings only; if `]]` is unclosed, the
///   scan terminates immediately (`break`).
/// - Quoted `"..."` / `'...'` strings decode `\n`, `\t`, `\r`, `\"`, `\'`, `\\`
///   (and pass through any other escaped character), stop at `\n` without
///   consuming `\n`, and always emit the accumulated token.
/// - Strings containing `|` emit the full string followed by each non-empty
///   `|`-delimited part.
pub fn extract_langpack_lua_strings(src: &str) -> Vec<String> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < n {
        let b = bytes[i];
        if b == b'[' && i + 1 < n && bytes[i + 1] == b'[' {
            match src[i + 2..].find("]]") {
                Some(rel_end) => {
                    let end = i + 2 + rel_end;
                    emit_token(&mut out, src[i + 2..end].to_string());
                    i = end + 2;
                    continue;
                }
                None => break,
            }
        }
        if b == b'"' || b == b'\'' {
            let quote = b;
            i += 1;
            let mut buf = String::new();
            while i < n {
                let ch_byte = bytes[i];
                if ch_byte == b'\\' && i + 1 < n {
                    if let Some(next_ch) = src[i + 1..].chars().next() {
                        let mapped = match next_ch {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            '"' => '"',
                            '\'' => '\'',
                            '\\' => '\\',
                            other => other,
                        };
                        buf.push(mapped);
                        i += 1 + next_ch.len_utf8();
                        continue;
                    }
                }
                if ch_byte == quote {
                    i += 1;
                    break;
                }
                if ch_byte == b'\n' {
                    // Unterminated quoted string; bail this token without consuming '\n'.
                    break;
                }
                let ch = src[i..].chars().next().expect("valid UTF-8 boundary");
                buf.push(ch);
                i += ch.len_utf8();
            }
            emit_token(&mut out, buf);
            continue;
        }
        let ch = src[i..].chars().next().expect("valid UTF-8 boundary");
        i += ch.len_utf8();
    }

    out
}

// ---------------------------------------------------------------------------
// Internal I/O & JSON helpers
// ---------------------------------------------------------------------------

fn read_text_lossy(path: &Path) -> AssetResult<String> {
    let raw = fs::read(path)?;
    Ok(match String::from_utf8(raw) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

/// Read a file if it exists, normalizing `\r\n` and `\r` to `\n` to match
/// Python's universal-newline `Path.read_text(encoding="utf-8", errors="surrogatepass")`.
fn read_optional_normalized_text(path: &Path) -> AssetResult<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let text = read_text_lossy(path)?;
    Ok(Some(normalize_newlines(&text)))
}

fn normalize_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

fn path_to_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn join_posix(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in rel.split('/') {
        if !part.is_empty() {
            out.push(part);
        }
    }
    out
}

/// Deterministic recursive file walk sorted by path components.
/// Returns an empty list if `dir` does not exist.
fn walk_files_sorted(dir: &Path) -> AssetResult<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut entries: Vec<fs::DirEntry> = Vec::new();
        for entry in fs::read_dir(&current)? {
            entries.push(entry?);
        }
        entries.sort_by_key(|e| e.file_name());

        let mut subdirs = Vec::new();
        for entry in entries {
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                subdirs.push(path);
            } else if ft.is_file() {
                files.push(path);
            }
        }
        // Push subdirs in reverse so popping processes them in ascending name order.
        for subdir in subdirs.into_iter().rev() {
            stack.push(subdir);
        }
    }
    Ok(files)
}

/// Serialize `value` using 1-space pretty JSON, matching Python's
/// `json.dumps(value, ensure_ascii=False, indent=1)`.
fn to_json_pretty_1space<T: Serialize>(value: &T) -> AssetResult<String> {
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    value
        .serialize(&mut ser)
        .map_err(|e| AssetError::internal(format!("failed to serialize langpack JSON: {e}")))?;
    String::from_utf8(buf)
        .map_err(|e| AssetError::internal(format!("non-UTF-8 JSON output: {e}")))
}

fn write_json_1space<T: Serialize>(path: &Path, value: &T) -> AssetResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = to_json_pretty_1space(value)?;
    fs::write(path, text.as_bytes())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// mapper.py port
// ---------------------------------------------------------------------------

/// Read `(label, text)` pairs from an overlay JSON file (`{"items": [...]}`).
pub fn read_overlay(path: &Path) -> AssetResult<Vec<(String, String)>> {
    let raw = read_text_lossy(path)?;
    let data: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
        AssetError::unsupported(format!(
            "failed to parse overlay JSON {}: {e}",
            path.display()
        ))
    })?;
    let Some(items) = data.get("items").and_then(serde_json::Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let label = item
            .get("label")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                AssetError::unsupported(format!(
                    "overlay item missing string 'label' in {}",
                    path.display()
                ))
            })?
            .to_string();
        let text = item
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push((label, text));
    }
    Ok(out)
}

/// Map POSIX relative stem -> path for every `*_<lang>.json` under
/// `<root>/translation/<lang>/lua/`.
pub fn overlay_files(root: &Path, lang: &str) -> AssetResult<BTreeMap<String, PathBuf>> {
    let base = root.join("translation").join(lang).join("lua");
    let suffix = format!("_{lang}.json");
    let mut out = BTreeMap::new();
    if !base.exists() {
        return Ok(out);
    }
    for path in walk_files_sorted(&base)? {
        let rel_path = path.strip_prefix(&base).map_err(|e| {
            AssetError::internal(format!("failed to compute relative overlay path: {e}"))
        })?;
        let rel = path_to_posix(rel_path);
        if let Some(stem) = rel.strip_suffix(&suffix) {
            out.insert(stem.to_string(), path);
        }
    }
    Ok(out)
}

/// Construct `<root>/translation/<base_lang>/lua/<rel>.lua`.
pub fn base_lua_path(root: &Path, base_lang: &str, rel: &str) -> PathBuf {
    let base = root.join("translation").join(base_lang).join("lua");
    join_posix(&base, &format!("{rel}.lua"))
}

/// Map POSIX relative stem -> path for every `*.lua` under
/// `<root>/translation/<base_lang>/lua/`.
pub fn base_lua_files(root: &Path, base_lang: &str) -> AssetResult<BTreeMap<String, PathBuf>> {
    let base = root.join("translation").join(base_lang).join("lua");
    let mut out = BTreeMap::new();
    if !base.exists() {
        return Ok(out);
    }
    for path in walk_files_sorted(&base)? {
        let rel_path = path.strip_prefix(&base).map_err(|e| {
            AssetError::internal(format!("failed to compute relative lua path: {e}"))
        })?;
        let rel = path_to_posix(rel_path);
        if let Some(stem) = rel.strip_suffix(".lua") {
            out.insert(stem.to_string(), path);
        }
    }
    Ok(out)
}

/// Union template overlays across `langs` into `label -> { lang -> text }`,
/// preserving first-seen values (`setdefault` semantics).
pub fn build_text_template(
    global_root: &Path,
    langs: &[&str],
) -> AssetResult<BTreeMap<String, BTreeMap<String, String>>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for &lang in langs {
        for path in overlay_files(global_root, lang)?.values() {
            for (label, text) in read_overlay(path)? {
                out.entry(label)
                    .or_default()
                    .entry(lang.to_string())
                    .or_insert(text);
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
struct ImageConfigFile {
    #[serde(rename = "localizeImageDataList", default)]
    localize_image_data_list: Vec<LangpackImageEntry>,
}

/// Read `localizeImageDataList` from a `LoadLocalizeImageConfig.asset.json` file.
pub fn read_image_config(path: &Path) -> AssetResult<Vec<LangpackImageEntry>> {
    let raw = read_text_lossy(path)?;
    let parsed: ImageConfigFile = serde_json::from_str(&raw).map_err(|e| {
        AssetError::unsupported(format!(
            "failed to parse image config {}: {e}",
            path.display()
        ))
    })?;
    Ok(parsed.localize_image_data_list)
}

/// Locate the first `LoadLocalizeImageConfig.asset.json` under `root` whose
/// POSIX path contains `/Localize/<lang>/`.
pub fn find_image_config(root: &Path, lang: &str) -> AssetResult<Option<PathBuf>> {
    let needle = format!("/Localize/{lang}/");
    for path in walk_files_sorted(root)? {
        if path.file_name().and_then(|n| n.to_str()) == Some("LoadLocalizeImageConfig.asset.json")
            && path_to_posix(&path).contains(&needle)
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

#[derive(Debug, Deserialize)]
struct FontConfigFile {
    #[serde(rename = "localizeFontDataList", default)]
    localize_font_data_list: Vec<LangpackFontEntry>,
}

/// Read `localizeFontDataList` from a `LoadLocalizeFontConfig.asset.json` file.
pub fn read_font_config(path: &Path) -> AssetResult<Vec<LangpackFontEntry>> {
    let raw = read_text_lossy(path)?;
    let parsed: FontConfigFile = serde_json::from_str(&raw).map_err(|e| {
        AssetError::unsupported(format!(
            "failed to parse font config {}: {e}",
            path.display()
        ))
    })?;
    Ok(parsed.localize_font_data_list)
}

/// Locate the first `LoadLocalizeFontConfig.asset.json` under `root` whose
/// POSIX path contains `/Localize/<lang>/`.
pub fn find_font_config(root: &Path, lang: &str) -> AssetResult<Option<PathBuf>> {
    let needle = format!("/Localize/{lang}/");
    for path in walk_files_sorted(root)? {
        if path.file_name().and_then(|n| n.to_str()) == Some("LoadLocalizeFontConfig.asset.json")
            && path_to_posix(&path).contains(&needle)
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// text.py port (including exact difflib.SequenceMatcher(None, ja, en, autojunk=False))
// ---------------------------------------------------------------------------

fn find_longest_match(
    a: &[String],
    b: &[String],
    b2j: &HashMap<&str, Vec<usize>>,
    alo: usize,
    ahi: usize,
    blo: usize,
    bhi: usize,
) -> (usize, usize, usize) {
    let mut best_i = alo;
    let mut best_j = blo;
    let mut best_size = 0usize;

    let mut j2len: HashMap<usize, usize> = HashMap::new();
    for (i, token) in a.iter().enumerate().take(ahi).skip(alo) {
        let mut new_j2len: HashMap<usize, usize> = HashMap::new();
        if let Some(js) = b2j.get(token.as_str()) {
            for &j in js {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = if j > 0 {
                    j2len.get(&(j - 1)).copied().unwrap_or(0) + 1
                } else {
                    1
                };
                new_j2len.insert(j, k);
                if k > best_size {
                    best_i = i + 1 - k;
                    best_j = j + 1 - k;
                    best_size = k;
                }
            }
        }
        j2len = new_j2len;
    }

    // Mirror CPython difflib non-junk boundary extension (no-op with autojunk=False,
    // kept for exact structural equivalence).
    while best_i > alo && best_j > blo && a[best_i - 1] == b[best_j - 1] {
        best_i -= 1;
        best_j -= 1;
        best_size += 1;
    }
    while best_i + best_size < ahi
        && best_j + best_size < bhi
        && a[best_i + best_size] == b[best_j + best_size]
    {
        best_size += 1;
    }

    (best_i, best_j, best_size)
}

/// Align extracted Lua string token sequences `(ja, en)` into `(i, j)` index pairs.
///
/// Matches `hbrip/langpack/text.py::_align` 1:1:
/// - Fast path: if `ja.len() == en.len()`, pairs positionally `(0, 0), (1, 1), ...`.
/// - Otherwise runs `difflib.SequenceMatcher(None, ja, en, autojunk=False)` and
///   emits ONLY `equal` blocks and equal-length `replace` spans.
pub fn align_lua_tokens(ja: &[String], en: &[String]) -> Vec<(usize, usize)> {
    if ja.len() == en.len() {
        return (0..ja.len()).map(|i| (i, i)).collect();
    }

    let la = ja.len();
    let lb = en.len();
    let mut b2j: HashMap<&str, Vec<usize>> = HashMap::new();
    for (j, elt) in en.iter().enumerate() {
        b2j.entry(elt.as_str()).or_default().push(j);
    }

    let mut queue: Vec<(usize, usize, usize, usize)> = vec![(0, la, 0, lb)];
    let mut matching_blocks: Vec<(usize, usize, usize)> = Vec::new();
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(ja, en, &b2j, alo, ahi, blo, bhi);
        if k > 0 {
            matching_blocks.push((i, j, k));
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    matching_blocks.sort_unstable();

    // Collapse adjacent matching blocks exactly as CPython difflib does.
    let mut i1 = 0usize;
    let mut j1 = 0usize;
    let mut k1 = 0usize;
    let mut non_adjacent: Vec<(usize, usize, usize)> = Vec::new();
    for (i2, j2, k2) in matching_blocks {
        if i1 + k1 == i2 && j1 + k1 == j2 {
            k1 += k2;
        } else {
            if k1 > 0 {
                non_adjacent.push((i1, j1, k1));
            }
            i1 = i2;
            j1 = j2;
            k1 = k2;
        }
    }
    if k1 > 0 {
        non_adjacent.push((i1, j1, k1));
    }
    non_adjacent.push((la, lb, 0));

    // Walk opcodes and collect `equal` and equal-length `replace` index pairs.
    let mut pairs = Vec::new();
    let mut i = 0usize;
    let mut j = 0usize;
    for (ai, bj, size) in non_adjacent {
        if i < ai && j < bj && (ai - i) == (bj - j) {
            for k in 0..(ai - i) {
                pairs.push((i + k, j + k));
            }
        }
        i = ai + size;
        j = bj + size;
        if size > 0 {
            for k in 0..size {
                pairs.push((ai + k, bj + k));
            }
        }
    }

    pairs
}

/// Build the global `MD5(ja_string) -> target_string` map across every base
/// Lua file present in both `global_root` and `source_root`.
pub fn build_pair_map(
    global_root: &Path,
    source_root: &Path,
    target: &str,
    base_lang: &str,
) -> AssetResult<(BTreeMap<String, String>, LangpackPairStats)> {
    let mut gmap: BTreeMap<String, String> = BTreeMap::new();
    let mut stats = LangpackPairStats::default();

    for (rel, jap) in base_lua_files(global_root, base_lang)? {
        stats.files_total += 1;
        let Some(en_txt) = read_optional_normalized_text(&base_lua_path(source_root, target, &rel))?
        else {
            continue;
        };
        let ja_txt = read_optional_normalized_text(&jap)?.unwrap_or_default();
        let ja = extract_langpack_lua_strings(&ja_txt);
        let en = extract_langpack_lua_strings(&en_txt);
        stats.files_paired += 1;
        if ja.len() != en.len() {
            stats.drift_files += 1;
        }
        for (i, j) in align_lua_tokens(&ja, &en) {
            if j < en.len() {
                gmap.entry(localization_md5_key(&ja[i]))
                    .or_insert_with(|| en[j].clone());
            }
        }
    }

    Ok((gmap, stats))
}

/// Fill the target language's overlay map (`label -> target_text`) and report,
/// matching `hbrip/langpack/text.py::fill_text` 1:1.
pub fn fill_text(
    global_root: &Path,
    source_root: &Path,
    target: &str,
    ref_lang: &str,
    base_lang: &str,
    fallback: Option<&str>,
    fallback_texts: Option<&BTreeMap<String, String>>,
) -> AssetResult<(BTreeMap<String, String>, LangpackTextReport)> {
    let (gmap, stats) = build_pair_map(global_root, source_root, target, base_lang)?;

    let mut labels: BTreeSet<String> = BTreeSet::new();
    for ov_path in overlay_files(global_root, ref_lang)?.values() {
        for (lbl, _) in read_overlay(ov_path)? {
            labels.insert(lbl);
        }
    }

    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for lbl in &labels {
        if let Some(val) = gmap.get(lbl) {
            out.insert(lbl.clone(), val.clone());
        }
    }

    let mut report = LangpackTextReport {
        labels_total: labels.len(),
        filled_primary: out.len(),
        filled_fallback: 0,
        map_pairs: gmap.len(),
        files_total: stats.files_total,
        files_paired: stats.files_paired,
        drift_files: stats.drift_files,
        omitted: 0,
    };

    if let Some(fb_lang) = fallback.filter(|s| !s.is_empty()) {
        let tmpl = build_text_template(global_root, &[fb_lang])?;
        for lbl in &labels {
            if out.contains_key(lbl) {
                continue;
            }
            // Exact match to Python: `fallback_texts.get(lbl) or tmpl.get(lbl, {}).get(fallback)`
            let src = fallback_texts
                .and_then(|m| m.get(lbl))
                .filter(|s| !s.is_empty())
                .or_else(|| tmpl.get(lbl).and_then(|m| m.get(fb_lang)));
            if let Some(src_text) = src {
                out.insert(lbl.clone(), to_simplified_chinese(src_text));
                report.filled_fallback += 1;
            }
        }
    }

    report.omitted = report.labels_total - out.len();
    Ok((out, report))
}

// ---------------------------------------------------------------------------
// assets.py port
// ---------------------------------------------------------------------------

fn ref_lang_of(rel_localized_path: &str) -> &str {
    match rel_localized_path.split_once("/Localize/") {
        Some((_, rest)) => rest.split_once('/').map_or(rest, |(lang, _)| lang),
        None => "",
    }
}

/// Resolve a localized image asset from `source_root`.
///
/// Checks the localized variant under `<source_root>/assets/<rel>` (with
/// `/Localize/<ref_lang>/` rewritten to `/Localize/<target>/`) first, then
/// falls back to the first `<base_key>.png` found recursively under
/// `<source_root>/assets/`.
pub fn resolve_source_asset(
    source_root: &Path,
    target: &str,
    rel_localized_path: &str,
    base_key: &str,
) -> Option<PathBuf> {
    let assets_dir = source_root.join("assets");
    let ref_lang = ref_lang_of(rel_localized_path);
    let localized = rel_localized_path.replace(
        &format!("/Localize/{ref_lang}/"),
        &format!("/Localize/{target}/"),
    );
    if !localized.is_empty() {
        let cand = join_posix(&assets_dir, &localized);
        if cand.is_file() {
            return Some(cand);
        }
    }

    let wanted = format!("{base_key}.png");
    let files = walk_files_sorted(&assets_dir).ok()?;
    files
        .into_iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(wanted.as_str()))
}

/// Resolve a localized font/material asset from `source_root`.
///
/// Checks localized variants first using extension priority
/// `[".asset.json", ".asset", ".mat", ".mat.json"]`, then recursively searches
/// `<source_root>/assets/` with the outer loop over that same extension priority.
pub fn resolve_source_font(
    source_root: &Path,
    target: &str,
    rel_localized_path: &str,
    base_key: &str,
) -> Option<PathBuf> {
    let assets_dir = source_root.join("assets");
    let ref_lang = ref_lang_of(rel_localized_path);
    let localized = rel_localized_path.replace(
        &format!("/Localize/{ref_lang}/"),
        &format!("/Localize/{target}/"),
    );
    let stem = localized
        .rsplit_once('.')
        .map_or(localized.as_str(), |(prefix, _)| prefix);
    if !stem.is_empty() {
        for ext in FONT_EXTENSIONS {
            let cand = join_posix(&assets_dir, &format!("{stem}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    let files = walk_files_sorted(&assets_dir).ok()?;
    for ext in FONT_EXTENSIONS {
        let wanted = format!("{base_key}{ext}");
        if let Some(found) = files
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(wanted.as_str()))
        {
            return Some(found.clone());
        }
    }
    None
}

/// Copy a source asset file to `dst`, creating parent directories as needed.
pub fn copy_asset(src: &Path, dst: &Path) -> AssetResult<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(src, dst)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// build.py port
// ---------------------------------------------------------------------------

struct MapperImageRow {
    image_name: String,
    asset_type: i64,
    target: String,
    rel_path: Option<String>,
}

impl Serialize for MapperImageRow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("imageName", &self.image_name)?;
        map.serialize_entry("type", &self.asset_type)?;
        map.serialize_entry(&self.target, &self.rel_path)?;
        map.end()
    }
}

struct MapperFontRow {
    name: String,
    asset_type: i64,
    target: String,
    rel_path: Option<String>,
}

impl Serialize for MapperFontRow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("name", &self.name)?;
        map.serialize_entry("type", &self.asset_type)?;
        map.serialize_entry(&self.target, &self.rel_path)?;
        map.end()
    }
}

#[derive(Serialize)]
struct OutImageConfig {
    #[serde(rename = "localizeImageDataList")]
    localize_image_data_list: Vec<LangpackImageEntry>,
}

#[derive(Serialize)]
struct OutFontConfig {
    #[serde(rename = "localizeFontDataList")]
    localize_font_data_list: Vec<LangpackFontEntry>,
}

#[derive(Serialize)]
struct MapperDocument {
    text: BTreeMap<String, BTreeMap<String, String>>,
    images: Vec<MapperImageRow>,
    fonts: Vec<MapperFontRow>,
}

/// Orchestrate mapper build + per-language text fill + optional image/font copy
/// + langpack output emission, matching `hbrip/langpack/build.py::build_langpack` 1:1.
pub fn build_langpack(req: &LangpackBuildRequest) -> AssetResult<LangpackBuildSummary> {
    let lp = req.out_dir.join("langpack").join(&req.target);
    fs::create_dir_all(lp.join("text"))?;

    let mut text_tmpl = build_text_template(&req.global_root, TEMPLATE_LANGS)?;
    let (fills, text_rep) = fill_text(
        &req.global_root,
        &req.source_root,
        &req.target,
        &req.ref_lang,
        &req.base_lang,
        req.fallback.as_deref(),
        None,
    )?;
    for (label, t) in &fills {
        text_tmpl
            .entry(label.clone())
            .or_default()
            .insert(req.target.clone(), t.clone());
    }

    write_json_1space(&lp.join("text").join("overlay.json"), &fills)?;

    let mut image_rows = Vec::new();
    let mut image_rep = LangpackAssetReport::default();
    if req.do_images {
        let cfg_path = find_image_config(&req.global_root, &req.ref_lang)?;
        let entries = match cfg_path {
            Some(p) => read_image_config(&p)?,
            None => Vec::new(),
        };
        let images_dir = lp.join("images");
        fs::create_dir_all(&images_dir)?;
        let mut out_entries = Vec::new();
        for e in entries {
            image_rep.total += 1;
            let target_name = format!("{}_{}", e.image_name, req.target);
            let src = resolve_source_asset(&req.source_root, &req.target, &e.path, &e.image_name);
            let rel_out = format!("images/{target_name}.png");
            if let Some(src_path) = src {
                copy_asset(&src_path, &images_dir.join(format!("{target_name}.png")))?;
                image_rep.resolved += 1;
                out_entries.push(LangpackImageEntry {
                    image_name: e.image_name.clone(),
                    path: rel_out.clone(),
                    localize_image_name: target_name,
                    asset_type: e.asset_type,
                });
                image_rows.push(MapperImageRow {
                    image_name: e.image_name,
                    asset_type: e.asset_type,
                    target: req.target.clone(),
                    rel_path: Some(rel_out),
                });
            } else {
                image_rep.missing += 1;
                image_rows.push(MapperImageRow {
                    image_name: e.image_name,
                    asset_type: e.asset_type,
                    target: req.target.clone(),
                    rel_path: None,
                });
            }
        }
        write_json_1space(
            &images_dir.join("LoadLocalizeImageConfig.json"),
            &OutImageConfig {
                localize_image_data_list: out_entries,
            },
        )?;
    }

    let mut font_rows = Vec::new();
    let mut font_rep = LangpackAssetReport::default();
    if req.do_fonts {
        let cfg_path = find_font_config(&req.global_root, &req.ref_lang)?;
        let entries = match cfg_path {
            Some(p) => read_font_config(&p)?,
            None => Vec::new(),
        };
        let fonts_dir = lp.join("fonts");
        fs::create_dir_all(&fonts_dir)?;
        let mut out_entries = Vec::new();
        for e in entries {
            font_rep.total += 1;
            let src = resolve_source_font(&req.source_root, &req.target, &e.path, &e.name);
            if let Some(src_path) = src {
                let dst_name = src_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| {
                        AssetError::invalid_argument(format!(
                            "resolved font path has no valid UTF-8 filename: {}",
                            src_path.display()
                        ))
                    })?
                    .to_string();
                copy_asset(&src_path, &fonts_dir.join(&dst_name))?;
                let rel_out = format!("fonts/{dst_name}");
                font_rep.resolved += 1;
                out_entries.push(LangpackFontEntry {
                    name: e.name.clone(),
                    path: rel_out.clone(),
                    asset_type: e.asset_type,
                });
                font_rows.push(MapperFontRow {
                    name: e.name,
                    asset_type: e.asset_type,
                    target: req.target.clone(),
                    rel_path: Some(rel_out),
                });
            } else {
                font_rep.missing += 1;
                font_rows.push(MapperFontRow {
                    name: e.name,
                    asset_type: e.asset_type,
                    target: req.target.clone(),
                    rel_path: None,
                });
            }
        }
        write_json_1space(
            &fonts_dir.join("LoadLocalizeFontConfig.json"),
            &OutFontConfig {
                localize_font_data_list: out_entries,
            },
        )?;
    }

    let mapper_doc = MapperDocument {
        text: text_tmpl,
        images: image_rows,
        fonts: font_rows,
    };
    write_json_1space(&req.out_dir.join("mapper.json"), &mapper_doc)?;

    let summary = LangpackBuildSummary {
        target: req.target.clone(),
        text: text_rep,
        images: image_rep,
        fonts: font_rep,
    };
    write_json_1space(&lp.join("_langpack_report.json"), &summary)?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("hbr_story_data_{label}_{pid}_{id}"));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_overlay_file(path: &Path, items: &[(&str, &str)]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let payload = json!({
            "items": items
                .iter()
                .map(|(l, t)| json!({"label": l, "text": t}))
                .collect::<Vec<_>>()
        });
        fs::write(path, serde_json::to_string(&payload).unwrap()).unwrap();
    }

    fn write_lua_file(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn write_json_value(path: &Path, value: &serde_json::Value) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, serde_json::to_string(value).unwrap()).unwrap();
    }

    // -----------------------------------------------------------------------
    // test_langpack_strings.py parity tests
    // -----------------------------------------------------------------------

    #[test]
    fn extract_long_and_quoted_in_order() {
        let src = "a=[[hello]] b(\"mid\") c='q' d=[[multi\nline]]";
        assert_eq!(
            extract_langpack_lua_strings(src),
            vec!["hello", "mid", "q", "multi\nline"]
        );
    }

    #[test]
    fn extract_quoted_escapes_decoded() {
        assert_eq!(
            extract_langpack_lua_strings(r#"x("a\"b\n")"#),
            vec!["a\"b\n"]
        );
        assert_eq!(
            extract_langpack_lua_strings(r#"x('a\'b\t\r\\z')"#),
            vec!["a'b\t\r\\z"]
        );
    }

    #[test]
    fn extract_ignores_brackets_inside_long() {
        assert_eq!(
            extract_langpack_lua_strings(r#"[[say "hi"]]"#),
            vec![r#"say "hi""#]
        );
    }

    #[test]
    fn extract_splits_pipe_choice_lists() {
        assert_eq!(
            extract_langpack_lua_strings(r#"Adv.question("p",[[入る|入らない]])"#),
            vec!["p", "入る|入らない", "入る", "入らない"]
        );
    }

    #[test]
    fn extract_no_pipe_unchanged_and_empty_parts_dropped() {
        assert_eq!(extract_langpack_lua_strings("[[plain]]"), vec!["plain"]);
        assert_eq!(
            extract_langpack_lua_strings("[[a||b]]"),
            vec!["a||b", "a", "b"]
        );
    }

    #[test]
    fn extract_strings_edge_cases_match_python_exactly() {
        // Does NOT skip Lua `--` comments
        assert_eq!(
            extract_langpack_lua_strings("-- \"in_comment\"\n\"after\""),
            vec!["in_comment", "after"]
        );
        // Unclosed `[[` terminates the entire scan loop
        assert_eq!(
            extract_langpack_lua_strings(r#""before" [[unclosed "ignored""#),
            vec!["before"]
        );
        // Unterminated quoted string stops at `\n` without consuming `\n` and still emits
        assert_eq!(
            extract_langpack_lua_strings("x(\"unterminated\ny(\"ok\")"),
            vec!["unterminated", "ok"]
        );
        // Level-1 `[=[...]=]` is NOT treated as a long bracket (level-0 `[[...]]` only)
        assert_eq!(
            extract_langpack_lua_strings(r#"[=["inside"]=]"#),
            vec!["inside"]
        );
    }

    // -----------------------------------------------------------------------
    // test_langpack_mapper.py parity tests
    // -----------------------------------------------------------------------

    #[test]
    fn read_overlay_parses_label_and_text() {
        let tmp = TempDir::new("read_overlay");
        let p = tmp.path().join("x_ko.json");
        write_overlay_file(&p, &[("AAA", "안녕"), ("BBB", "world")]);
        assert_eq!(
            read_overlay(&p).unwrap(),
            vec![
                ("AAA".to_string(), "안녕".to_string()),
                ("BBB".to_string(), "world".to_string())
            ]
        );
    }

    #[test]
    fn overlay_files_and_base_lua_path_parity() {
        let tmp = TempDir::new("overlay_files");
        let root = tmp.path();
        write_overlay_file(
            &root.join("translation/ko/lua/Story/S1/S1_00_ko.json"),
            &[("A", "x")],
        );
        let files = overlay_files(root, "ko").unwrap();
        assert_eq!(files.len(), 1);
        assert!(files.contains_key("Story/S1/S1_00"));
        assert_eq!(
            files["Story/S1/S1_00"]
                .file_name()
                .and_then(|n| n.to_str()),
            Some("S1_00_ko.json")
        );
        let lua_p = base_lua_path(root, "ja", "Story/S1/S1_00");
        assert!(path_to_posix(&lua_p).ends_with("translation/ja/lua/Story/S1/S1_00.lua"));
    }

    #[test]
    fn build_text_template_unions_langs() {
        let tmp = TempDir::new("text_template");
        let root = tmp.path();
        write_overlay_file(
            &root.join("translation/ko/lua/F/core_ko.json"),
            &[("A", "ko-a"), ("B", "ko-b")],
        );
        write_overlay_file(
            &root.join("translation/zhTW/lua/F/core_zhTW.json"),
            &[("A", "tw-a"), ("C", "tw-c")],
        );
        let tmpl = build_text_template(root, &["ko", "zhTW"]).unwrap();
        assert_eq!(
            tmpl["A"],
            BTreeMap::from([
                ("ko".to_string(), "ko-a".to_string()),
                ("zhTW".to_string(), "tw-a".to_string()),
            ])
        );
        assert_eq!(
            tmpl["B"],
            BTreeMap::from([("ko".to_string(), "ko-b".to_string())])
        );
        assert_eq!(
            tmpl["C"],
            BTreeMap::from([("zhTW".to_string(), "tw-c".to_string())])
        );
    }

    // -----------------------------------------------------------------------
    // test_langpack_text.py parity tests
    // -----------------------------------------------------------------------

    #[test]
    fn fill_text_pairs_positionally() {
        let tmp = TempDir::new("fill_pos");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let (ja0, ja1) = ("あ", "い");
        let (k0, k1) = (localization_md5_key(ja0), localization_md5_key(ja1));
        write_lua_file(
            &g.join("translation/ja/lua/F/x.lua"),
            &format!("a=[[{ja0}]] b=[[{ja1}]]"),
        );
        write_overlay_file(
            &g.join("translation/ko/lua/F/x_ko.json"),
            &[(&k0, "ko0"), (&k1, "ko1")],
        );
        write_lua_file(&s.join("translation/en/lua/F/x.lua"), "a=[[EN0]] b=[[EN1]]");

        let (out, rep) = fill_text(&g, &s, "en", "ko", "ja", None, None).unwrap();
        assert_eq!(
            out,
            BTreeMap::from([(k0, "EN0".to_string()), (k1, "EN1".to_string())])
        );
        assert_eq!(rep.filled_primary, 2);
        assert_eq!(rep.omitted, 0);
        assert_eq!(rep.files_total, 1);
        assert_eq!(rep.files_paired, 1);
        assert_eq!(rep.drift_files, 0);
    }

    #[test]
    fn fuzzy_alignment_recovers_drift_via_anchors() {
        let tmp = TempDir::new("fill_drift");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let (ka, kb) = (localization_md5_key("あ"), localization_md5_key("い"));
        write_lua_file(
            &g.join("translation/ja/lua/F/x.lua"),
            r#"Talk([[あ]],"VC_x") Talk([[い]],"VC_y")"#,
        );
        write_lua_file(
            &s.join("translation/en/lua/F/x.lua"),
            r#"Talk([[EN_A]],"VC_x") Talk([[EN_B]],"VC_y") Note([[added]])"#,
        );
        write_overlay_file(
            &g.join("translation/ko/lua/F/x_ko.json"),
            &[(&ka, "ko0"), (&kb, "ko1")],
        );

        let (out, rep) = fill_text(&g, &s, "en", "ko", "ja", None, None).unwrap();
        assert_eq!(
            out,
            BTreeMap::from([(ka, "EN_A".to_string()), (kb, "EN_B".to_string())])
        );
        assert_eq!(rep.drift_files, 1);
    }

    #[test]
    fn cross_file_label_filled_from_other_file() {
        let tmp = TempDir::new("fill_cross");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let k_shared = localization_md5_key("shared");
        write_lua_file(&g.join("translation/ja/lua/X.lua"), "a=[[onlyX]]");
        write_lua_file(&g.join("translation/ja/lua/Y.lua"), "a=[[shared]]");
        write_lua_file(&s.join("translation/en/lua/X.lua"), "a=[[ONLYX]]");
        write_lua_file(&s.join("translation/en/lua/Y.lua"), "a=[[SHARED]]");
        write_overlay_file(
            &g.join("translation/ko/lua/X_ko.json"),
            &[(&k_shared, "ko-shared")],
        );

        let (out, _rep) = fill_text(&g, &s, "en", "ko", "ja", None, None).unwrap();
        assert_eq!(out.get(&k_shared).map(String::as_str), Some("SHARED"));
    }

    #[test]
    fn fill_unequal_no_anchor_is_conservative() {
        let tmp = TempDir::new("fill_unequal");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let ka = localization_md5_key("あ");
        write_lua_file(&g.join("translation/ja/lua/F/x.lua"), "a=[[あ]] b=[[い]]");
        write_overlay_file(&g.join("translation/ko/lua/F/x_ko.json"), &[(&ka, "ko0")]);
        write_lua_file(&s.join("translation/en/lua/F/x.lua"), "a=[[EN0]]");

        let (out, rep) = fill_text(&g, &s, "en", "ko", "ja", None, None).unwrap();
        assert!(out.is_empty());
        assert_eq!(rep.omitted, 1);
    }

    #[test]
    fn fill_zhcn_fallback_converts_traditional_to_simplified() {
        let tmp = TempDir::new("fill_zhcn_fb");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let lab = localization_md5_key("あ");
        write_lua_file(&g.join("translation/ja/lua/F/x.lua"), "a=[[あ]]");
        write_overlay_file(&g.join("translation/ko/lua/F/x_ko.json"), &[(&lab, "ko0")]);
        let fb_texts = BTreeMap::from([(lab.clone(), "顏色".to_string())]);

        let (out, rep) =
            fill_text(&g, &s, "zhCN", "ko", "ja", Some("zhTW"), Some(&fb_texts)).unwrap();
        assert_eq!(out.get(&lab).map(String::as_str), Some("颜色"));
        assert_eq!(rep.filled_fallback, 1);
        assert_eq!(rep.omitted, 0);
    }

    #[test]
    fn fill_zhcn_fallback_reads_global_template_when_fallback_texts_absent() {
        let tmp = TempDir::new("fill_zhcn_tmpl");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let lab = localization_md5_key("あ");
        write_lua_file(&g.join("translation/ja/lua/F/x.lua"), "a=[[あ]]");
        write_overlay_file(&g.join("translation/ko/lua/F/x_ko.json"), &[(&lab, "ko0")]);
        write_overlay_file(
            &g.join("translation/zhTW/lua/F/x_zhTW.json"),
            &[(&lab, "後台記憶體")],
        );

        let (out, rep) = fill_text(&g, &s, "zhCN", "ko", "ja", Some("zhTW"), None).unwrap();
        assert_eq!(out.get(&lab).map(String::as_str), Some("后台内存"));
        assert_eq!(rep.filled_fallback, 1);
    }

    #[test]
    fn crlf_lua_files_normalize_newlines_like_python() {
        let tmp = TempDir::new("crlf_lua");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let key = localization_md5_key("line1\nline2");
        write_lua_file(
            &g.join("translation/ja/lua/F/x.lua"),
            "a=[[line1\r\nline2]]\r\n",
        );
        write_overlay_file(&g.join("translation/ko/lua/F/x_ko.json"), &[(&key, "ko0")]);
        write_lua_file(
            &s.join("translation/en/lua/F/x.lua"),
            "a=[[EN1\r\nEN2]]\r\n",
        );

        let (out, _rep) = fill_text(&g, &s, "en", "ko", "ja", None, None).unwrap();
        assert_eq!(out.get(&key).map(String::as_str), Some("EN1\nEN2"));
    }

    // -----------------------------------------------------------------------
    // test_langpack_images.py parity tests
    // -----------------------------------------------------------------------

    #[test]
    fn read_image_config_and_resolve_base_and_copy() {
        let tmp = TempDir::new("images_mod");
        let cfg = tmp.path().join("LoadLocalizeImageConfig.asset.json");
        write_json_value(
            &cfg,
            &json!({
                "localizeImageDataList": [{
                    "imageName": "Foo",
                    "path": "Assets/UI/Localize/ko/T/Foo_ko.png",
                    "localizeImageName": "Foo_ko",
                    "type": 0
                }]
            }),
        );
        let rows = read_image_config(&cfg).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].image_name, "Foo");
        assert_eq!(rows[0].asset_type, 0);

        let s = tmp.path().join("s");
        let base = s.join("assets/Assets/Contents/Image/Cards/Foo.png");
        fs::create_dir_all(base.parent().unwrap()).unwrap();
        fs::write(&base, b"ENPNG").unwrap();
        let got =
            resolve_source_asset(&s, "en", "Assets/UI/Localize/ko/T/Foo_ko.png", "Foo").unwrap();
        assert_eq!(fs::read(got).unwrap(), b"ENPNG");

        let src = tmp.path().join("a.png");
        fs::write(&src, b"X").unwrap();
        let dst = tmp.path().join("out/sub/a.png");
        copy_asset(&src, &dst).unwrap();
        assert_eq!(fs::read(dst).unwrap(), b"X");
    }

    // -----------------------------------------------------------------------
    // test_langpack_build.py & test_cli_langpack.py parity tests
    // -----------------------------------------------------------------------

    #[test]
    fn build_langpack_text_only_parity() {
        let tmp = TempDir::new("build_text");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let out = tmp.path().join("out");
        let ka = localization_md5_key("あ");

        write_lua_file(&g.join("translation/ja/lua/F/x.lua"), "a=[[あ]]");
        write_overlay_file(&g.join("translation/ko/lua/F/x_ko.json"), &[(&ka, "ko0")]);
        write_lua_file(&s.join("translation/en/lua/F/x.lua"), "a=[[EN0]]");

        let req = LangpackBuildRequest::new(&g, &s, "en", &out).with_ref_lang("ko");
        let summary = build_langpack(&req).unwrap();

        let overlay_raw = fs::read_to_string(out.join("langpack/en/text/overlay.json")).unwrap();
        // Verify 1-space pretty JSON formatting
        assert!(overlay_raw.contains("\n \""));
        let overlay: serde_json::Value = serde_json::from_str(&overlay_raw).unwrap();
        assert_eq!(overlay, json!({ ka.clone(): "EN0" }));

        let mp: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(out.join("mapper.json")).unwrap()).unwrap();
        assert_eq!(mp["text"][&ka]["ko"], "ko0");
        assert_eq!(mp["text"][&ka]["en"], "EN0");
        assert_eq!(mp["images"], json!([]));
        assert_eq!(mp["fonts"], json!([]));

        let rep_path = out.join("langpack/en/_langpack_report.json");
        assert!(rep_path.exists());
        let rep_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&rep_path).unwrap()).unwrap();
        assert_eq!(rep_json["target"], "en");
        assert_eq!(rep_json["text"]["filled_primary"], 1);
        assert_eq!(rep_json["text"].as_object().unwrap().len(), 8);
        assert_eq!(summary.text.filled_primary, 1);
        assert!(!out.join("langpack/en/images").exists());
        assert!(!out.join("langpack/en/fonts").exists());
    }

    // -----------------------------------------------------------------------
    // test_langpack_build_images.py parity tests
    // -----------------------------------------------------------------------

    #[test]
    fn build_langpack_images_and_missing_entry_handling() {
        let tmp = TempDir::new("build_images");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let out = tmp.path().join("out");

        write_json_value(
            &g.join("assets/Assets/UI/Localize/ko/LoadLocalizeImageConfig.asset.json"),
            &json!({
                "localizeImageDataList": [
                    {
                        "imageName": "Foo",
                        "path": "Assets/UI/Localize/ko/T/Foo_ko.png",
                        "localizeImageName": "Foo_ko",
                        "type": 0
                    },
                    {
                        "imageName": "MissingArt",
                        "path": "Assets/UI/Localize/ko/T/MissingArt_ko.png",
                        "localizeImageName": "MissingArt_ko",
                        "type": 1
                    }
                ]
            }),
        );
        fs::create_dir_all(g.join("translation/ko/lua")).unwrap();
        let base = s.join("assets/Assets/Contents/Image/Foo.png");
        fs::create_dir_all(base.parent().unwrap()).unwrap();
        fs::write(&base, b"ENPNG").unwrap();

        let req = LangpackBuildRequest::new(&g, &s, "en", &out)
            .with_ref_lang("ko")
            .with_images(true);
        let summary = build_langpack(&req).unwrap();

        let img = out.join("langpack/en/images/Foo_en.png");
        assert_eq!(fs::read(img).unwrap(), b"ENPNG");

        let cfg: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(out.join("langpack/en/images/LoadLocalizeImageConfig.json"))
                .unwrap(),
        )
        .unwrap();
        let list = cfg["localizeImageDataList"].as_array().unwrap();
        assert_eq!(list.len(), 1); // MissingArt omitted from config JSON
        assert_eq!(list[0]["imageName"], "Foo");
        assert_eq!(list[0]["localizeImageName"], "Foo_en");
        assert_eq!(list[0]["path"], "images/Foo_en.png");

        let mp: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(out.join("mapper.json")).unwrap()).unwrap();
        assert_eq!(mp["images"][0]["imageName"], "Foo");
        assert_eq!(mp["images"][0]["en"], "images/Foo_en.png");
        assert_eq!(mp["images"][1]["imageName"], "MissingArt");
        assert!(mp["images"][1]["en"].is_null());

        assert_eq!(summary.images.total, 2);
        assert_eq!(summary.images.resolved, 1);
        assert_eq!(summary.images.missing, 1);
    }

    // -----------------------------------------------------------------------
    // test_langpack_build_fonts.py parity tests
    // -----------------------------------------------------------------------

    #[test]
    fn read_font_config_and_build_fonts_with_extension_priority() {
        let tmp = TempDir::new("build_fonts");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let out = tmp.path().join("out");

        let standalone_cfg = tmp.path().join("LoadLocalizeFontConfig.asset.json");
        write_json_value(
            &standalone_cfg,
            &json!({
                "localizeFontDataList": [{
                    "name": "UI",
                    "path": "Assets/UI/Localize/ko/Font/ko_UI.asset",
                    "type": 0
                }]
            }),
        );
        assert_eq!(read_font_config(&standalone_cfg).unwrap()[0].name, "UI");

        fs::create_dir_all(g.join("translation/ko/lua")).unwrap();
        // Put BOTH `.mat` (in an alphabetically earlier subdir `A/`) and `.asset.json` (in `Z/`)
        // to prove outer-loop extension priority prefers `.asset.json` over `.mat`!
        let lower_prio = s.join("assets/Assets/A/zhCN_UI.mat");
        fs::create_dir_all(lower_prio.parent().unwrap()).unwrap();
        fs::write(&lower_prio, "mat").unwrap();
        let higher_prio = s.join("assets/Assets/Z/zhCN_UI.asset.json");
        fs::create_dir_all(higher_prio.parent().unwrap()).unwrap();
        fs::write(&higher_prio, "{}").unwrap();

        write_json_value(
            &g.join("assets/Assets/UI/Localize/ko/LoadLocalizeFontConfig.asset.json"),
            &json!({
                "localizeFontDataList": [
                    {
                        "name": "zhCN_UI",
                        "path": "Assets/UI/Localize/ko/Font/ko_UI.asset",
                        "type": 0
                    },
                    {
                        "name": "MissingFont",
                        "path": "Assets/UI/Localize/ko/Font/ko_Missing.asset",
                        "type": 1
                    }
                ]
            }),
        );

        let req = LangpackBuildRequest::new(&g, &s, "zhCN", &out)
            .with_ref_lang("ko")
            .with_fonts(true);
        let summary = build_langpack(&req).unwrap();

        assert!(out.join("langpack/zhCN/fonts/zhCN_UI.asset.json").exists());
        let cfg: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(out.join("langpack/zhCN/fonts/LoadLocalizeFontConfig.json"))
                .unwrap(),
        )
        .unwrap();
        let list = cfg["localizeFontDataList"].as_array().unwrap();
        assert_eq!(list.len(), 1); // MissingFont omitted
        assert_eq!(list[0]["name"], "zhCN_UI");
        assert_eq!(list[0]["path"], "fonts/zhCN_UI.asset.json");

        let mp: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(out.join("mapper.json")).unwrap()).unwrap();
        assert_eq!(mp["fonts"][0]["name"], "zhCN_UI");
        assert_eq!(mp["fonts"][0]["zhCN"], "fonts/zhCN_UI.asset.json");
        assert_eq!(mp["fonts"][1]["name"], "MissingFont");
        assert!(mp["fonts"][1]["zhCN"].is_null());

        let rep: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(out.join("langpack/zhCN/_langpack_report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(rep["fonts"]["resolved"], 1);
        assert_eq!(rep["fonts"]["missing"], 1);
        assert_eq!(summary.fonts.resolved, 1);
        assert_eq!(summary.fonts.missing, 1);
    }

    #[test]
    fn align_lua_tokens_matches_difflib_sequence_matcher_semantics() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();

        // Equal length fast-path pairs every index positionally even with no identical tokens
        assert_eq!(
            align_lua_tokens(&s(&["a", "b"]), &s(&["x", "y"])),
            vec![(0, 0), (1, 1)]
        );

        // Unequal lengths with anchors: equal blocks + equal-length replace paired; unequal replace & insert skipped
        assert_eq!(
            align_lua_tokens(
                &s(&["ja1", "ANCHOR1", "ja2", "ja3", "ANCHOR2", "ja4", "ANCHOR3"]),
                &s(&["en1", "ANCHOR1", "en2_only", "ANCHOR2", "en4", "ANCHOR3", "extra", "extra2"])
            ),
            vec![(0, 0), (1, 1), (4, 3), (5, 4), (6, 5)]
        );

        // Empty slices produce empty alignment
        assert!(align_lua_tokens(&[], &s(&["x"])).is_empty());
        assert!(align_lua_tokens(&s(&["x"]), &[]).is_empty());
    }

    #[test]
    fn find_configs_and_resolve_localized_variants_preferred_over_base() {
        let tmp = TempDir::new("resolve_localized");
        let root = tmp.path();

        // Image and font configs under two different langs
        let ko_img_cfg = root.join("assets/Assets/UI/Localize/ko/LoadLocalizeImageConfig.asset.json");
        let tw_img_cfg = root.join("assets/Assets/UI/Localize/zhTW/LoadLocalizeImageConfig.asset.json");
        write_json_value(&ko_img_cfg, &json!({"localizeImageDataList": []}));
        write_json_value(&tw_img_cfg, &json!({"localizeImageDataList": []}));
        assert_eq!(find_image_config(root, "ko").unwrap(), Some(ko_img_cfg));
        assert_eq!(find_image_config(root, "zhTW").unwrap(), Some(tw_img_cfg));
        assert_eq!(find_image_config(root, "en").unwrap(), None);

        let ko_font_cfg = root.join("assets/Assets/UI/Localize/ko/LoadLocalizeFontConfig.asset.json");
        write_json_value(&ko_font_cfg, &json!({"localizeFontDataList": []}));
        assert_eq!(find_font_config(root, "ko").unwrap(), Some(ko_font_cfg));
        assert_eq!(find_font_config(root, "en").unwrap(), None);

        // Localized image takes priority over base image
        let src = root.join("src");
        let base_png = src.join("assets/Assets/Base/Banner.png");
        let loc_png = src.join("assets/Assets/UI/Localize/en/T/Banner_ko.png");
        fs::create_dir_all(base_png.parent().unwrap()).unwrap();
        fs::create_dir_all(loc_png.parent().unwrap()).unwrap();
        fs::write(&base_png, b"BASE").unwrap();
        fs::write(&loc_png, b"LOCALIZED").unwrap();
        let resolved_img = resolve_source_asset(
            &src,
            "en",
            "Assets/UI/Localize/ko/T/Banner_ko.png",
            "Banner",
        )
        .unwrap();
        assert_eq!(fs::read(resolved_img).unwrap(), b"LOCALIZED");

        // Localized font takes priority over base font and respects extension order (.asset.json > .asset)
        let loc_asset = src.join("assets/Assets/UI/Localize/zhCN/Font/ko_UI.asset");
        let loc_json = src.join("assets/Assets/UI/Localize/zhCN/Font/ko_UI.asset.json");
        fs::create_dir_all(loc_asset.parent().unwrap()).unwrap();
        fs::write(&loc_asset, b"ASSET").unwrap();
        fs::write(&loc_json, b"JSON").unwrap();
        let resolved_font = resolve_source_font(
            &src,
            "zhCN",
            "Assets/UI/Localize/ko/Font/ko_UI.asset",
            "UI",
        )
        .unwrap();
        assert_eq!(fs::read(resolved_font).unwrap(), b"JSON");
    }

    #[test]
    fn base_lua_files_and_build_pair_map_stats_and_fallback_precedence() {
        let tmp = TempDir::new("pair_stats_fb");
        let g = tmp.path().join("g");
        let s = tmp.path().join("s");
        let ka = localization_md5_key("あ");
        let kb = localization_md5_key("い");

        write_lua_file(&g.join("translation/ja/lua/A.lua"), "a=[[あ]]");
        write_lua_file(&g.join("translation/ja/lua/B.lua"), "a=[[い]]");
        write_lua_file(&s.join("translation/zhCN/lua/A.lua"), "a=[[CN_A]]");
        // B.lua intentionally absent in source_root

        let lua_files = base_lua_files(&g, "ja").unwrap();
        assert_eq!(lua_files.len(), 2);
        assert!(lua_files.contains_key("A"));
        assert!(lua_files.contains_key("B"));

        let (gmap, stats) = build_pair_map(&g, &s, "zhCN", "ja").unwrap();
        assert_eq!(stats.files_total, 2);
        assert_eq!(stats.files_paired, 1);
        assert_eq!(stats.drift_files, 0);
        assert_eq!(gmap.get(&ka).map(String::as_str), Some("CN_A"));
        assert!(!gmap.contains_key(&kb));

        write_overlay_file(
            &g.join("translation/ko/lua/A_ko.json"),
            &[(&ka, "ko-a"), (&kb, "ko-b")],
        );
        write_overlay_file(
            &g.join("translation/zhTW/lua/A_zhTW.json"),
            &[(&kb, "記憶體")],
        );
        // Empty string in fallback_texts falls through to zhTW template (`"" or "記憶體"`)
        let fb = BTreeMap::from([(kb.clone(), String::new())]);
        let (out, rep) =
            fill_text(&g, &s, "zhCN", "ko", "ja", Some("zhTW"), Some(&fb)).unwrap();
        assert_eq!(out.get(&ka).map(String::as_str), Some("CN_A"));
        assert_eq!(out.get(&kb).map(String::as_str), Some("内存"));
        assert_eq!(rep.labels_total, 2);
        assert_eq!(rep.filled_primary, 1);
        assert_eq!(rep.filled_fallback, 1);
        assert_eq!(rep.omitted, 0);
    }
}
