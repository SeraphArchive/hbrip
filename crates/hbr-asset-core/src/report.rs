//! Batch run report (`_report.json`) and `_skipped.log` writers matching `hbrip/report.py`
//! and `hbrip/extract.py` / `hbrip/cli.py`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use hbr_asset_types::{AssetError, AssetResult};
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use serde_json::ser::PrettyFormatter;

#[derive(Debug, Default, Clone)]
pub struct ReportAccumulator {
    pub exported_files: u64,
    pub skipped_types: BTreeMap<String, u64>,
    pub truncated_bundles: u64,
}

impl ReportAccumulator {
    pub fn merge_into(
        &mut self,
        skipped_types: &BTreeMap<String, u64>,
        truncated: u64,
        exported: u64,
    ) {
        self.exported_files = self.exported_files.saturating_add(exported);
        self.truncated_bundles = self.truncated_bundles.saturating_add(truncated);
        for (ty, cnt) in skipped_types {
            *self.skipped_types.entry(ty.clone()).or_insert(0) += *cnt;
        }
    }
}

struct OrderedPairs(Vec<(String, u64)>);

impl Serialize for OrderedPairs {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

#[derive(Serialize)]
struct DirSize {
    files: u64,
    bytes: u64,
}

struct OrderedSizes(Vec<(&'static str, DirSize)>);

impl Serialize for OrderedSizes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

#[derive(Serialize)]
struct CatalogSummaryOut {
    addresses: usize,
    bundles: usize,
}

enum CatalogSection {
    Empty,
    Summary(CatalogSummaryOut),
}

impl Serialize for CatalogSection {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Empty => {
                let map = serializer.serialize_map(Some(0))?;
                map.end()
            }
            Self::Summary(s) => s.serialize(serializer),
        }
    }
}

#[derive(Serialize)]
struct FullReportDoc {
    exported_files: u64,
    skipped_types: OrderedPairs,
    truncated_bundles: u64,
    unnamed: BTreeMap<String, u64>,
    sizes: OrderedSizes,
    catalog: CatalogSection,
}

fn dir_stats(root: &Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                files += 1;
                if let Ok(m) = entry.metadata() {
                    bytes = bytes.saturating_add(m.len());
                }
            }
        }
    }
    (files, bytes)
}

fn scan_unnamed_counts(out_dir: &Path) -> BTreeMap<String, u64> {
    let mut unnamed = BTreeMap::new();
    let root = out_dir.join("assets").join("_unnamed");
    let Ok(rd) = fs::read_dir(&root) else {
        return unnamed;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let (cnt, _) = dir_stats(&p);
            unnamed.insert(name, cnt);
        }
    }
    unnamed
}

/// Serialize `value` with 1-space indentation matching Python `json.dumps(..., indent=1)`.
pub fn to_json_indent_1<T: Serialize>(value: &T) -> AssetResult<String> {
    let mut buf = Vec::new();
    let fmt = PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
    value
        .serialize(&mut ser)
        .map_err(|e| AssetError::internal(format!("JSON serialization failed: {e}")))?;
    String::from_utf8(buf).map_err(|e| AssetError::internal(format!("UTF-8 error: {e}")))
}

/// Write `<out_dir>/_report.json` matching `hbrip/report.py:write_report`.
pub fn write_full_report(
    out_dir: &Path,
    acc: &ReportAccumulator,
    catalog_summary: Option<(usize, usize)>,
) -> AssetResult<PathBuf> {
    fs::create_dir_all(out_dir)?;

    let mut skipped_vec: Vec<(String, u64)> = acc
        .skipped_types
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    skipped_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut sizes = Vec::new();
    for key in ["assets", "media", "catalog"] {
        let sub = out_dir.join(key);
        if sub.is_dir() {
            let (files, bytes) = dir_stats(&sub);
            sizes.push((key, DirSize { files, bytes }));
        }
    }

    let doc = FullReportDoc {
        exported_files: acc.exported_files,
        skipped_types: OrderedPairs(skipped_vec),
        truncated_bundles: acc.truncated_bundles,
        unnamed: scan_unnamed_counts(out_dir),
        sizes: OrderedSizes(sizes),
        catalog: match catalog_summary {
            Some((addresses, bundles)) => CatalogSection::Summary(CatalogSummaryOut {
                addresses,
                bundles,
            }),
            None => CatalogSection::Empty,
        },
    };

    let dst = out_dir.join("_report.json");
    let json_text = to_json_indent_1(&doc)?;
    fs::write(&dst, json_text.as_bytes())?;
    Ok(dst)
}

/// Remove a stale `_skipped.log` at the start of a fresh (non-resume) run.
pub fn truncate_skipped_log(assets_out: &Path, fresh: bool) {
    if !fresh {
        return;
    }
    let log = assets_out.join("_skipped.log");
    let _ = fs::remove_file(log);
}

/// Append 3-column TSV entries `<type>\t<container_or_target>\t<message>\n` to `_skipped.log`.
pub fn append_skipped_log(assets_out: &Path, records: &[(String, String, String)]) -> AssetResult<()> {
    if records.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(assets_out)?;
    let log = assets_out.join("_skipped.log");
    let mut fh = OpenOptions::new().create(true).append(true).open(log)?;
    for (ty, path, msg) in records {
        writeln!(fh, "{ty}\t{path}\t{msg}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_writer_matches_python_schema_and_ordering() {
        let dir = std::env::temp_dir().join(format!("hbr_report_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("assets").join("_unnamed").join("Texture2D")).unwrap();
        fs::write(
            dir.join("assets").join("_unnamed").join("Texture2D").join("a.png"),
            b"1234",
        )
        .unwrap();
        fs::create_dir_all(dir.join("media")).unwrap();
        fs::write(dir.join("media").join("b.opus"), b"123456").unwrap();

        let mut acc = ReportAccumulator::default();
        let mut st = BTreeMap::new();
        st.insert("Shader".to_string(), 5);
        st.insert("AudioClip".to_string(), 12);
        st.insert("AlphaType".to_string(), 5);
        acc.merge_into(&st, 1, 42);

        let rp = write_full_report(&dir, &acc, Some((100, 10))).unwrap();
        let raw = fs::read_to_string(&rp).unwrap();
        // Verify skipped_types key order: AudioClip (12), AlphaType (5), Shader (5)
        let pos_audio = raw.find("\"AudioClip\"").unwrap();
        let pos_alpha = raw.find("\"AlphaType\"").unwrap();
        let pos_shader = raw.find("\"Shader\"").unwrap();
        assert!(pos_audio < pos_alpha && pos_alpha < pos_shader);

        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(doc["exported_files"], 42);
        assert_eq!(doc["truncated_bundles"], 1);
        assert_eq!(doc["unnamed"]["Texture2D"], 1);
        assert_eq!(doc["sizes"]["assets"]["files"], 1);
        assert_eq!(doc["sizes"]["assets"]["bytes"], 4);
        assert_eq!(doc["sizes"]["media"]["files"], 1);
        assert_eq!(doc["sizes"]["media"]["bytes"], 6);
        assert!(doc["sizes"].get("catalog").is_none());
        assert_eq!(doc["catalog"]["addresses"], 100);
        assert_eq!(doc["catalog"]["bundles"], 10);

        let _ = fs::remove_dir_all(&dir);
    }
}
