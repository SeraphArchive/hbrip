//! Pure-Rust CRIWARE `@UTF` table reader, magic sniffing (`@UTF`/`AFS2`/`CRID`),
//! ACB/AWB `StreamAwbHash` <-> MD5 pairing, USM header metadata, and optional
//! `vgmstream-cli`/`ffmpeg`/`ffprobe` discovery and on-demand transcoding.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use hbr_asset_types::{AssetError, AssetResult, ComponentStatus};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

/// Validated Heaven Burns Red CRIWARE HCA keycode (matching `hbrip/config.py` `HCA_KEYCODE`).
pub const DEFAULT_HCA_KEYCODE: u64 = 7_355_875_239_102_698_567;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriKind {
    Acb,
    Awb,
    Usm,
    Unknown,
}

impl CriKind {
    pub fn magic_label(&self) -> &'static str {
        match self {
            Self::Acb => "@UTF",
            Self::Awb => "AFS2",
            Self::Usm => "CRID",
            Self::Unknown => "UNKNOWN",
        }
    }
}

pub fn classify_magic(head: &[u8]) -> CriKind {
    if head.starts_with(b"@UTF") {
        CriKind::Acb
    } else if head.starts_with(b"AFS2") {
        CriKind::Awb
    } else if head.starts_with(b"CRID") {
        CriKind::Usm
    } else {
        CriKind::Unknown
    }
}

pub fn sniff_magic(path: &Path) -> AssetResult<CriKind> {
    let mut f = File::open(path)?;
    let mut buf = [0u8; 4];
    let n = f.read(&mut buf)?;
    Ok(classify_magic(&buf[..n]))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcbMetadata {
    pub bank_name: Option<String>,
    pub stream_awb_md5: Option<String>,
    pub cue_names: Vec<String>,
    pub has_memory_awb: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFileInfo {
    pub path: String,
    pub kind: CriKind,
    pub magic: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acb: Option<AcbMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub awb_md5: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_awb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_count: Option<u32>,
}

/// Minimal CRIWARE `@UTF` table parser matching `hbrip/utf.py`.
pub struct UtfTable<'a> {
    data: &'a [u8],
    rows_offset: usize,
    string_offset: usize,
    data_offset: usize,
    row_width: usize,
    pub row_count: usize,
    pub table_name: String,
    columns: Vec<UtfColumn>,
}

#[derive(Clone)]
enum UtfRawVal {
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U32(u32),
    I32(i32),
    U64(u64),
    I64(i64),
    F32(f32),
    F64(f64),
    Str(usize),
    Data(usize, usize),
}

#[derive(Debug, Clone)]
pub enum UtfValue {
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    Null,
}

struct UtfColumn {
    name: String,
    storage: u8,
    typ: u8,
    const_val: Option<UtfRawVal>,
    row_offset: usize,
}

fn be_u16(d: &[u8], off: usize) -> AssetResult<u16> {
    let s = d
        .get(off..off + 2)
        .ok_or_else(|| AssetError::unsupported("@UTF unexpected EOF reading u16"))?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}

fn be_u32(d: &[u8], off: usize) -> AssetResult<u32> {
    let s = d
        .get(off..off + 4)
        .ok_or_else(|| AssetError::unsupported("@UTF unexpected EOF reading u32"))?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn be_u64(d: &[u8], off: usize) -> AssetResult<u64> {
    let s = d
        .get(off..off + 8)
        .ok_or_else(|| AssetError::unsupported("@UTF unexpected EOF reading u64"))?;
    Ok(u64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_cstr(d: &[u8], off: usize) -> AssetResult<String> {
    if off >= d.len() {
        return Err(AssetError::unsupported("@UTF string offset out of bounds"));
    }
    let rel_end = d[off..]
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| AssetError::unsupported("@UTF unterminated string"))?;
    Ok(String::from_utf8_lossy(&d[off..off + rel_end]).into_owned())
}

fn type_size(typ: u8) -> AssetResult<usize> {
    match typ {
        0 | 1 => Ok(1),
        2 | 3 => Ok(2),
        4 | 5 | 8 | 0xA => Ok(4),
        6 | 7 | 9 | 0xB => Ok(8),
        _ => Err(AssetError::unsupported(format!("@UTF unknown column type {typ}"))),
    }
}

impl<'a> UtfTable<'a> {
    pub fn parse(data: &'a [u8]) -> AssetResult<Self> {
        if data.len() < 32 || !data.starts_with(b"@UTF") {
            return Err(AssetError::unsupported("not a CRIWARE @UTF table"));
        }
        let off = 8usize;
        let rows_offset = be_u16(data, off + 2)? as usize + off;
        let string_offset = be_u32(data, off + 4)? as usize + off;
        let data_offset = be_u32(data, off + 8)? as usize + off;
        let name_offset = be_u32(data, off + 12)? as usize;
        let column_count = be_u16(data, off + 16)? as usize;
        let row_width = be_u16(data, off + 18)? as usize;
        let row_count = be_u32(data, off + 20)? as usize;
        let table_name = read_cstr(data, string_offset.saturating_add(name_offset))?;

        let mut p = off + 24;
        let mut columns = Vec::with_capacity(column_count);
        let mut cur_row_off = 0usize;

        for _ in 0..column_count {
            let flags = *data
                .get(p)
                .ok_or_else(|| AssetError::unsupported("@UTF column EOF"))?;
            p += 1;
            let name_off = be_u32(data, p)? as usize;
            p += 4;
            let name = read_cstr(data, string_offset.saturating_add(name_off))?;
            let storage = flags & 0xF0;
            let typ = flags & 0x0F;
            let const_val = if storage == 0x30 {
                let (v, next_p) = Self::read_val(data, p, typ, string_offset, data_offset)?;
                p = next_p;
                Some(v)
            } else {
                None
            };
            let row_offset = if storage == 0x50 {
                let ro = cur_row_off;
                cur_row_off += type_size(typ)?;
                ro
            } else {
                0
            };
            columns.push(UtfColumn {
                name,
                storage,
                typ,
                const_val,
                row_offset,
            });
        }

        Ok(Self {
            data,
            rows_offset,
            string_offset,
            data_offset,
            row_width,
            row_count,
            table_name,
            columns,
        })
    }

    fn read_val(
        d: &[u8],
        p: usize,
        typ: u8,
        string_offset: usize,
        data_offset: usize,
    ) -> AssetResult<(UtfRawVal, usize)> {
        match typ {
            0 => Ok((UtfRawVal::U8(*d.get(p).ok_or_else(|| AssetError::unsupported("eof"))?), p + 1)),
            1 => Ok((UtfRawVal::I8(*d.get(p).ok_or_else(|| AssetError::unsupported("eof"))? as i8), p + 1)),
            2 => Ok((UtfRawVal::U16(be_u16(d, p)?), p + 2)),
            3 => Ok((UtfRawVal::I16(be_u16(d, p)? as i16), p + 2)),
            4 => Ok((UtfRawVal::U32(be_u32(d, p)?), p + 4)),
            5 => Ok((UtfRawVal::I32(be_u32(d, p)? as i32), p + 4)),
            6 => Ok((UtfRawVal::U64(be_u64(d, p)?), p + 8)),
            7 => Ok((UtfRawVal::I64(be_u64(d, p)? as i64), p + 8)),
            8 => Ok((UtfRawVal::F32(f32::from_bits(be_u32(d, p)?)), p + 4)),
            9 => Ok((UtfRawVal::F64(f64::from_bits(be_u64(d, p)?)), p + 8)),
            0xA => {
                let o = be_u32(d, p)? as usize;
                Ok((UtfRawVal::Str(string_offset.saturating_add(o)), p + 4))
            }
            0xB => {
                let o = be_u32(d, p)? as usize;
                let sz = be_u32(d, p + 4)? as usize;
                Ok((UtfRawVal::Data(data_offset.saturating_add(o), sz), p + 8))
            }
            _ => Err(AssetError::unsupported(format!("@UTF unsupported type {typ}"))),
        }
    }

    fn resolve(&self, val: &UtfRawVal) -> AssetResult<UtfValue> {
        Ok(match val {
            UtfRawVal::U8(v) => UtfValue::UInt(*v as u64),
            UtfRawVal::I8(v) => UtfValue::Int(*v as i64),
            UtfRawVal::U16(v) => UtfValue::UInt(*v as u64),
            UtfRawVal::I16(v) => UtfValue::Int(*v as i64),
            UtfRawVal::U32(v) => UtfValue::UInt(*v as u64),
            UtfRawVal::I32(v) => UtfValue::Int(*v as i64),
            UtfRawVal::U64(v) => UtfValue::UInt(*v),
            UtfRawVal::I64(v) => UtfValue::Int(*v),
            UtfRawVal::F32(v) => UtfValue::Float(*v as f64),
            UtfRawVal::F64(v) => UtfValue::Float(*v),
            UtfRawVal::Str(o) => UtfValue::Str(read_cstr(self.data, *o)?),
            UtfRawVal::Data(o, sz) => {
                let end = o
                    .checked_add(*sz)
                    .ok_or_else(|| AssetError::unsupported("@UTF data overflow"))?;
                let slice = self
                    .data
                    .get(*o..end)
                    .ok_or_else(|| AssetError::unsupported("@UTF data slice out of bounds"))?;
                UtfValue::Bytes(slice.to_vec())
            }
        })
    }

    pub fn get_cell(&self, row: usize, colname: &str) -> AssetResult<Option<UtfValue>> {
        if row >= self.row_count {
            return Ok(None);
        }
        let Some(col) = self.columns.iter().find(|c| c.name == colname) else {
            return Ok(None);
        };
        match col.storage {
            0x10 => Ok(Some(UtfValue::Int(0))),
            0x30 => match &col.const_val {
                Some(v) => Ok(Some(self.resolve(v)?)),
                None => Ok(Some(UtfValue::Null)),
            },
            0x50 => {
                let p = self.rows_offset + row * self.row_width + col.row_offset;
                let (v, _) = Self::read_val(
                    self.data,
                    p,
                    col.typ,
                    self.string_offset,
                    self.data_offset,
                )?;
                Ok(Some(self.resolve(&v)?))
            }
            _ => Ok(Some(UtfValue::Null)),
        }
    }
}

/// Extract bank name, `StreamAwbHash` (16-byte MD5 hex), and cue names from ACB bytes.
pub fn parse_acb_metadata(acb_bytes: &[u8]) -> AssetResult<AcbMetadata> {
    let table = UtfTable::parse(acb_bytes)?;
    let bank_name = match table.get_cell(0, "Name")? {
        Some(UtfValue::Str(s)) if !s.is_empty() => Some(s),
        _ => None,
    };

    let mut stream_awb_md5 = None;
    if let Some(UtfValue::Bytes(blob)) = table.get_cell(0, "StreamAwbHash")? {
        if blob.starts_with(b"@UTF") {
            if let Ok(sub) = UtfTable::parse(&blob) {
                if let Ok(Some(UtfValue::Bytes(h))) = sub.get_cell(0, "Hash") {
                    if h.len() == 16 {
                        stream_awb_md5 = Some(hex_lower(&h));
                    }
                }
            }
        } else if blob.len() == 16 {
            stream_awb_md5 = Some(hex_lower(&blob));
        }
    }

    let mut cue_names = Vec::new();
    if let Some(UtfValue::Bytes(cn_blob)) = table.get_cell(0, "CueNameTable")? {
        if cn_blob.starts_with(b"@UTF") {
            if let Ok(cn_tab) = UtfTable::parse(&cn_blob) {
                for r in 0..cn_tab.row_count {
                    if let Ok(Some(UtfValue::Str(s))) = cn_tab.get_cell(r, "CueName") {
                        if !s.is_empty() {
                            cue_names.push(s);
                        }
                    }
                }
            }
        }
    }

    let has_memory_awb = matches!(
        table.get_cell(0, "AwbFile")?,
        Some(UtfValue::Bytes(b)) if !b.is_empty()
    );

    Ok(AcbMetadata {
        bank_name,
        stream_awb_md5,
        cue_names,
        has_memory_awb,
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn file_md5_hex(path: &Path) -> AssetResult<String> {
    let mut f = File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Inspect one CRIWARE media file (`@UTF` ACB, `AFS2` AWB, or `CRID` USM).
pub fn inspect_media_file(path: &Path, compute_awb_md5: bool) -> AssetResult<MediaFileInfo> {
    let meta = fs::metadata(path)?;
    let kind = sniff_magic(path)?;
    let acb = if kind == CriKind::Acb && meta.len() <= 32 * 1024 * 1024 {
        let bytes = fs::read(path)?;
        parse_acb_metadata(&bytes).ok()
    } else {
        None
    };
    let awb_md5 = if kind == CriKind::Awb && compute_awb_md5 {
        file_md5_hex(path).ok()
    } else {
        None
    };

    Ok(MediaFileInfo {
        path: path.to_string_lossy().into_owned(),
        kind,
        magic: kind.magic_label().to_string(),
        size: meta.len(),
        acb,
        awb_md5,
        paired_awb: None,
        stream_count: None,
    })
}

/// Pair ACB and AWB files in a `Sound/` directory by `StreamAwbHash` <-> AWB MD5.
pub fn scan_and_pair_sound_dir(sound_dir: &Path) -> AssetResult<Vec<MediaFileInfo>> {
    let mut files = Vec::new();
    let mut awb_by_md5: HashMap<String, String> = HashMap::new();

    if !sound_dir.is_dir() {
        return Err(AssetError::not_found(format!(
            "sound directory not found: {}",
            sound_dir.display()
        )));
    }

    for entry in fs::read_dir(sound_dir)?.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        if let Ok(info) = inspect_media_file(&p, true) {
            if let Some(m) = &info.awb_md5 {
                awb_by_md5.insert(m.clone(), info.path.clone());
            }
            files.push(info);
        }
    }

    for item in &mut files {
        if let Some(acb) = &item.acb {
            if let Some(h) = &acb.stream_awb_md5 {
                if let Some(awb_path) = awb_by_md5.get(h) {
                    item.paired_awb = Some(awb_path.clone());
                }
            }
        }
    }
    Ok(files)
}

/// Discover optional external binary (`vgmstream-cli`, `ffmpeg`, `ffprobe`).
pub fn find_external_tool(
    name: &str,
    explicit: Option<&Path>,
    search_roots: &[PathBuf],
    subdir: Option<&str>,
) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    let names: Vec<String> = if cfg!(windows) && !name.ends_with(".exe") {
        vec![format!("{name}.exe"), name.to_string()]
    } else {
        vec![name.to_string()]
    };

    for root in search_roots {
        for n in &names {
            let direct = root.join(n);
            if direct.is_file() {
                return Some(direct);
            }
            if let Some(sd) = subdir {
                let nested = root.join("tools").join(sd).join(n);
                if nested.is_file() {
                    return Some(nested);
                }
            }
        }
    }

    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            for n in &names {
                let cand = dir.join(n);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

pub fn probe_media_components(search_roots: &[PathBuf]) -> Vec<ComponentStatus> {
    let vg = find_external_tool("vgmstream-cli", None, search_roots, Some("vgmstream"));
    let ff = find_external_tool("ffmpeg", None, search_roots, Some("ffmpeg"));

    vec![
        ComponentStatus {
            name: "vgmstream-cli".to_string(),
            available: vg.is_some(),
            version: vg.as_ref().and_then(|p| probe_version_line(p, &["-h"])),
            path: vg.map(|p| p.to_string_lossy().into_owned()),
            license: Some("ISC / MIT (optional external binary)".to_string()),
            note: Some("Required for CRIWARE HCA/ACB/AWB audio decoding".to_string()),
        },
        ComponentStatus {
            name: "ffmpeg".to_string(),
            available: ff.is_some(),
            version: ff.as_ref().and_then(|p| probe_version_line(p, &["-version"])),
            path: ff.map(|p| p.to_string_lossy().into_owned()),
            license: Some("LGPL/GPL (optional external binary)".to_string()),
            note: Some("Required for non-WAV audio encoding and USM video remuxing".to_string()),
        },
    ]
}

fn probe_version_line(exe: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(exe).args(args).output().ok()?;
    let text = if !out.stdout.is_empty() {
        String::from_utf8_lossy(&out.stdout)
    } else {
        String::from_utf8_lossy(&out.stderr)
    };
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|s| s.chars().take(120).collect())
}

/// Decode one subsong (1-based) of an AWB/ACB bank to WAV using `vgmstream-cli`.
pub fn decode_awb_subsong_to_wav(
    vgmstream: &Path,
    src_path: &Path,
    subsong: u32,
    out_wav: &Path,
    keycode: Option<u64>,
    work_dir: &Path,
) -> AssetResult<PathBuf> {
    fs::create_dir_all(work_dir)?;
    if let Some(parent) = out_wav.parent() {
        fs::create_dir_all(parent)?;
    }
    let staged = work_dir.join("bank.awb");
    fs::copy(src_path, &staged)?;
    let key = keycode.unwrap_or(DEFAULT_HCA_KEYCODE);
    fs::write(work_dir.join("bank.awb.hcakey"), key.to_be_bytes())?;

    let status = Command::new(vgmstream)
        .args([
            "-s",
            &subsong.to_string(),
            "-o",
            &out_wav.to_string_lossy(),
            &staged.to_string_lossy(),
        ])
        .status()?;
    if !status.success() || !out_wav.is_file() {
        return Err(AssetError::unsupported(format!(
            "vgmstream-cli failed decoding subsong {subsong} of {}",
            src_path.display()
        )));
    }
    Ok(out_wav.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_cri_magics() {
        assert_eq!(classify_magic(b"@UTFxxxx"), CriKind::Acb);
        assert_eq!(classify_magic(b"AFS2xxxx"), CriKind::Awb);
        assert_eq!(classify_magic(b"CRIDxxxx"), CriKind::Usm);
        assert_eq!(classify_magic(b"PNG\0"), CriKind::Unknown);
        assert_eq!(DEFAULT_HCA_KEYCODE, 7_355_875_239_102_698_567u64);
    }
}
