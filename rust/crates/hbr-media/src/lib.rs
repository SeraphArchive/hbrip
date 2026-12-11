//! Pure-Rust CRIWARE `@UTF` table reader, magic sniffing (`@UTF`/`AFS2`/`CRID`),
//! ACB/AWB `StreamAwbHash` <-> MD5 pairing, USM header metadata & de-masking/IVF demuxing,
//! and optional `vgmstream-cli`/`ffmpeg`/`ffprobe` discovery and on-demand transcoding.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use hbr_asset_types::{AssetError, AssetResult, ComponentStatus};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

/// Validated Heaven Burns Red CRIWARE HCA keycode (matching `hbrip/config.py` `HCA_KEYCODE`).
pub const DEFAULT_HCA_KEYCODE: u64 = 7_355_875_239_102_698_567;

const USM_SIGS: &[[u8; 4]] = &[
    *b"CRID", *b"@SFV", *b"@SFA", *b"@SBT", *b"@ALP", *b"@USR", *b"@SFC",
];
const USM_MAX_HEADER_PAYLOAD: usize = 4 * 1024 * 1024;
const USM_MAX_METADATA_CHUNKS: usize = 512;
const USM_MAX_DATA_CHUNKS_FOR_METADATA: usize = 32;

static TEMP_WORK_COUNTER: AtomicU64 = AtomicU64::new(0);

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsmMetadata {
    pub filename: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub total_frames: Option<u32>,
    pub has_audio: bool,
    pub has_video: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsmDemuxResult {
    pub metadata: UsmMetadata,
    pub ivf_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_path: Option<PathBuf>,
    pub video_chunks: usize,
    pub audio_chunks: usize,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usm: Option<UsmMetadata>,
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

const UTF_MAX_ROW_COUNT: usize = 1_000_000;

fn be_u16(d: &[u8], off: usize) -> AssetResult<u16> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| AssetError::unsupported("@UTF u16 offset overflow"))?;
    let s = d
        .get(off..end)
        .ok_or_else(|| AssetError::unsupported("@UTF unexpected EOF reading u16"))?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}

fn be_u32(d: &[u8], off: usize) -> AssetResult<u32> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| AssetError::unsupported("@UTF u32 offset overflow"))?;
    let s = d
        .get(off..end)
        .ok_or_else(|| AssetError::unsupported("@UTF unexpected EOF reading u32"))?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn be_u64(d: &[u8], off: usize) -> AssetResult<u64> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| AssetError::unsupported("@UTF u64 offset overflow"))?;
    let s = d
        .get(off..end)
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
        _ => Err(AssetError::unsupported(format!(
            "@UTF unknown column type {typ}"
        ))),
    }
}

impl<'a> UtfTable<'a> {
    pub fn parse(data: &'a [u8]) -> AssetResult<Self> {
        if data.len() < 32 || !data.starts_with(b"@UTF") {
            return Err(AssetError::unsupported("not a CRIWARE @UTF table"));
        }
        let off = 8usize;
        let rows_offset = (be_u16(data, off + 2)? as usize)
            .checked_add(off)
            .ok_or_else(|| AssetError::unsupported("@UTF rows_offset overflow"))?;
        let string_offset = (be_u32(data, off + 4)? as usize)
            .checked_add(off)
            .ok_or_else(|| AssetError::unsupported("@UTF string_offset overflow"))?;
        let data_offset = (be_u32(data, off + 8)? as usize)
            .checked_add(off)
            .ok_or_else(|| AssetError::unsupported("@UTF data_offset overflow"))?;
        let name_offset = be_u32(data, off + 12)? as usize;
        let column_count = be_u16(data, off + 16)? as usize;
        let row_width = be_u16(data, off + 18)? as usize;
        let row_count = be_u32(data, off + 20)? as usize;
        if row_count > UTF_MAX_ROW_COUNT {
            return Err(AssetError::unsupported(format!(
                "@UTF row_count {row_count} exceeds safety cap {UTF_MAX_ROW_COUNT}"
            )));
        }
        let rows_bytes = row_count
            .checked_mul(row_width)
            .ok_or_else(|| AssetError::unsupported("@UTF rows size overflow"))?;
        let rows_end = rows_offset
            .checked_add(rows_bytes)
            .ok_or_else(|| AssetError::unsupported("@UTF rows end overflow"))?;
        if rows_end > data.len() {
            return Err(AssetError::unsupported(format!(
                "@UTF row data [{rows_offset}..{rows_end}) exceeds buffer len {}",
                data.len()
            )));
        }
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
            0 => Ok((
                UtfRawVal::U8(*d.get(p).ok_or_else(|| AssetError::unsupported("eof"))?),
                p + 1,
            )),
            1 => Ok((
                UtfRawVal::I8(*d.get(p).ok_or_else(|| AssetError::unsupported("eof"))? as i8),
                p + 1,
            )),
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
            _ => Err(AssetError::unsupported(format!(
                "@UTF unsupported type {typ}"
            ))),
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
                let p = row
                    .checked_mul(self.row_width)
                    .and_then(|v| self.rows_offset.checked_add(v))
                    .and_then(|v| v.checked_add(col.row_offset))
                    .ok_or_else(|| AssetError::unsupported("@UTF cell offset overflow"))?;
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

fn utf_value_as_u32(val: &UtfValue) -> Option<u32> {
    match val {
        UtfValue::UInt(v) => u32::try_from(*v).ok(),
        UtfValue::Int(v) if *v >= 0 => u32::try_from(*v).ok(),
        _ => None,
    }
}

/// Extract bank name, `StreamAwbHash` (16-byte MD5 hex), and cue names from ACB bytes.
/// Falls back to `StreamAwbHash`'s `"Name"` column when top-level `"Name"` is empty or absent.
pub fn parse_acb_metadata(acb_bytes: &[u8]) -> AssetResult<AcbMetadata> {
    let table = UtfTable::parse(acb_bytes)?;
    let mut bank_name = match table.get_cell(0, "Name")? {
        Some(UtfValue::Str(s)) if !s.is_empty() => Some(s),
        _ => None,
    };

    let mut stream_awb_md5 = None;
    if let Some(UtfValue::Bytes(blob)) = table.get_cell(0, "StreamAwbHash")? {
        if blob.starts_with(b"@UTF") {
            if let Ok(sub) = UtfTable::parse(&blob) {
                if bank_name.is_none() {
                    if let Ok(Some(UtfValue::Str(sname))) = sub.get_cell(0, "Name") {
                        if !sname.is_empty() {
                            bank_name = Some(sname);
                        }
                    }
                }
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
        use std::fmt::Write as _;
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

// ---------------------------------------------------------------------------
// Pure-Rust CRIWARE USM (Sofdec2) metadata, de-masking, IVF demuxing & remux
// ---------------------------------------------------------------------------

struct UsmChunkHeader {
    sig: [u8; 4],
    chno: u8,
    payload_type: u32,
    payload_offset: u64,
    payload_len: usize,
    next_offset: u64,
}

fn read_usm_chunk_header<R: Read + Seek>(
    reader: &mut R,
    chunk_offset: u64,
    file_len: u64,
) -> AssetResult<Option<UsmChunkHeader>> {
    if chunk_offset.saturating_add(16) > file_len {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(chunk_offset))?;
    let mut hdr = [0u8; 16];
    reader.read_exact(&mut hdr)?;
    let sig: [u8; 4] = [hdr[0], hdr[1], hdr[2], hdr[3]];
    if !USM_SIGS.contains(&sig) {
        return Ok(None);
    }
    let size = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
    let hsz = hdr[9] as u64;
    let fsz = u16::from_be_bytes([hdr[10], hdr[11]]) as u64;
    let chno = hdr[12];
    let payload_type = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) & 0xFF;

    let Some(next_offset) = chunk_offset.checked_add(8).and_then(|v| v.checked_add(size)) else {
        return Ok(None);
    };
    if size < hsz.saturating_add(fsz) || next_offset > file_len {
        return Ok(None);
    }
    let payload_offset = chunk_offset + 8 + hsz;
    let payload_len_u64 = size - hsz - fsz;
    let Ok(payload_len) = usize::try_from(payload_len_u64) else {
        return Ok(None);
    };
    Ok(Some(UsmChunkHeader {
        sig,
        chno,
        payload_type,
        payload_offset,
        payload_len,
        next_offset,
    }))
}

fn clean_usm_filename(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    if base.is_empty() {
        return None;
    }
    let mut stem = base.to_string();
    loop {
        let low = stem.to_ascii_lowercase();
        let stripped = if low.ends_with(".usm") {
            Some(stem.len() - 4)
        } else if low.ends_with(".bytes") {
            Some(stem.len() - 6)
        } else if low.ends_with(".ivf") {
            Some(stem.len() - 4)
        } else {
            None
        };
        if let Some(new_len) = stripped {
            stem.truncate(new_len);
        } else {
            break;
        }
    }
    if stem.is_empty() {
        None
    } else {
        Some(stem)
    }
}

#[derive(Default)]
struct UsmParsedState {
    filename: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    total_frames: Option<u32>,
    framerate_n: Option<u32>,
    framerate_d: Option<u32>,
    audio_codec: Option<u32>,
    has_video: bool,
    has_audio: bool,
}

impl UsmParsedState {
    fn absorb_header_chunk(&mut self, sig: &[u8; 4], payload: &[u8]) {
        if sig == b"@SFV" {
            self.has_video = true;
        } else if sig == b"@SFA" {
            self.has_audio = true;
        }
        let Ok(table) = UtfTable::parse(payload) else {
            return;
        };

        if self.filename.is_none() {
            for r in 0..table.row_count {
                if let Ok(Some(UtfValue::Str(fn_str))) = table.get_cell(r, "filename") {
                    if let Some(clean) = clean_usm_filename(&fn_str) {
                        self.filename = Some(clean);
                        break;
                    }
                }
            }
        }

        if sig == b"CRID" {
            for r in 0..table.row_count {
                if let Ok(Some(val)) = table.get_cell(r, "stmid") {
                    if let Some(stmid) = utf_value_as_u32(&val) {
                        if stmid == u32::from_be_bytes(*b"@SFV") {
                            self.has_video = true;
                        } else if stmid == u32::from_be_bytes(*b"@SFA") {
                            self.has_audio = true;
                        }
                    }
                }
            }
        }

        if sig == b"@SFV" {
            if let Ok(Some(v)) = table.get_cell(0, "width") {
                if let Some(n) = utf_value_as_u32(&v).filter(|&x| x > 0) {
                    self.width = Some(n);
                }
            }
            if let Ok(Some(v)) = table.get_cell(0, "height") {
                if let Some(n) = utf_value_as_u32(&v).filter(|&x| x > 0) {
                    self.height = Some(n);
                }
            }
            if let Ok(Some(v)) = table.get_cell(0, "total_frames") {
                if let Some(n) = utf_value_as_u32(&v).filter(|&x| x > 0) {
                    self.total_frames = Some(n);
                }
            }
            if let Ok(Some(v)) = table.get_cell(0, "framerate_n") {
                if let Some(n) = utf_value_as_u32(&v).filter(|&x| x > 0) {
                    self.framerate_n = Some(n);
                }
            }
            if let Ok(Some(v)) = table.get_cell(0, "framerate_d") {
                if let Some(n) = utf_value_as_u32(&v).filter(|&x| x > 0) {
                    self.framerate_d = Some(n);
                }
            }
        }

        if sig == b"@SFA" {
            if let Ok(Some(v)) = table.get_cell(0, "audio_codec") {
                if let Some(n) = utf_value_as_u32(&v) {
                    self.audio_codec = Some(n);
                }
            }
        }
    }

    fn into_metadata(self) -> UsmMetadata {
        let fps = match (self.framerate_n, self.framerate_d) {
            (Some(n), Some(d)) if n > 0 && d > 0 => Some(n as f64 / d as f64),
            (Some(n), None) if n > 0 => Some(n as f64 / 1001.0),
            _ => None,
        };
        UsmMetadata {
            filename: self.filename,
            width: self.width,
            height: self.height,
            fps,
            total_frames: self.total_frames,
            has_audio: self.has_audio,
            has_video: self.has_video,
        }
    }
}

/// Parse CRIWARE USM (`CRID`/`@SFV`/`@SFA`) metadata using bounded chunk-header reads.
/// Never loads multi-GB stream payloads into RAM.
pub fn parse_usm_metadata(path: &Path) -> AssetResult<UsmMetadata> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut reader = BufReader::new(file);

    let mut magic = [0u8; 4];
    if file_len < 16 {
        return Err(AssetError::unsupported("file too short for CRIWARE USM"));
    }
    reader.read_exact(&mut magic)?;
    if &magic != b"CRID" {
        return Err(AssetError::unsupported(
            "not a CRIWARE USM (CRID) container",
        ));
    }

    let mut state = UsmParsedState::default();
    let mut offset = 0u64;
    let mut chunks_seen = 0usize;
    let mut data_chunks_seen = 0usize;
    let mut header_buf = Vec::new();

    while chunks_seen < USM_MAX_METADATA_CHUNKS
        && data_chunks_seen < USM_MAX_DATA_CHUNKS_FOR_METADATA
    {
        let Some(chunk) = read_usm_chunk_header(&mut reader, offset, file_len)? else {
            break;
        };
        chunks_seen += 1;

        if &chunk.sig == b"@SFV" {
            state.has_video = true;
        } else if &chunk.sig == b"@SFA" {
            state.has_audio = true;
        }

        if chunk.payload_type == 1
            && chunk.payload_len > 0
            && chunk.payload_len <= USM_MAX_HEADER_PAYLOAD
        {
            reader.seek(SeekFrom::Start(chunk.payload_offset))?;
            header_buf.resize(chunk.payload_len, 0);
            reader.read_exact(&mut header_buf)?;
            state.absorb_header_chunk(&chunk.sig, &header_buf);
        } else if chunk.payload_type == 0 {
            data_chunks_seen += 1;
        }

        if chunk.next_offset <= offset {
            break;
        }
        offset = chunk.next_offset;
    }

    Ok(state.into_metadata())
}

fn derive_usm_base_key(keycode: u64) -> [u8; 0x20] {
    let cipher_key = keycode.to_le_bytes();
    let mut key = [0u8; 0x20];
    key[0x00] = cipher_key[0];
    key[0x01] = cipher_key[1];
    key[0x02] = cipher_key[2];
    key[0x03] = cipher_key[3].wrapping_sub(0x34);
    key[0x04] = cipher_key[4].wrapping_add(0xF9);
    key[0x05] = cipher_key[5] ^ 0x13;
    key[0x06] = cipher_key[6].wrapping_add(0x61);
    key[0x07] = key[0x00] ^ 0xFF;
    key[0x08] = key[0x01].wrapping_add(key[0x02]);
    key[0x09] = key[0x01].wrapping_sub(key[0x07]);
    key[0x0A] = key[0x02] ^ 0xFF;
    key[0x0B] = key[0x01] ^ 0xFF;
    key[0x0C] = key[0x0B].wrapping_add(key[0x09]);
    key[0x0D] = key[0x08].wrapping_sub(key[0x03]);
    key[0x0E] = key[0x0D] ^ 0xFF;
    key[0x0F] = key[0x0A].wrapping_sub(key[0x0B]);
    key[0x10] = key[0x08].wrapping_sub(key[0x0F]);
    key[0x11] = key[0x10] ^ key[0x07];
    key[0x12] = key[0x0F] ^ 0xFF;
    key[0x13] = key[0x03] ^ 0x10;
    key[0x14] = key[0x04].wrapping_sub(0x32);
    key[0x15] = key[0x05].wrapping_add(0xED);
    key[0x16] = key[0x06] ^ 0xF3;
    key[0x17] = key[0x13].wrapping_sub(key[0x0F]);
    key[0x18] = key[0x15].wrapping_add(key[0x07]);
    key[0x19] = 0x21u8.wrapping_sub(key[0x13]);
    key[0x1A] = key[0x14] ^ key[0x17];
    key[0x1B] = key[0x16].wrapping_add(key[0x16]);
    key[0x1C] = key[0x17].wrapping_add(0x44);
    key[0x1D] = key[0x03].wrapping_add(key[0x04]);
    key[0x1E] = key[0x05].wrapping_sub(key[0x16]);
    key[0x1F] = key[0x1D] ^ key[0x13];
    key
}

/// Derive the 0x40-byte CRIWARE Sofdec2 video XOR mask from the 64-bit keycode
/// (exact port of `hbrip/usm.py` `_generate_video_key`).
pub fn build_usm_video_mask(keycode: u64) -> [u8; 0x40] {
    let key = derive_usm_base_key(keycode);
    let mut video_key = [0u8; 0x40];
    for i in 0..0x20 {
        video_key[i] = key[i];
        video_key[0x20 + i] = key[i] ^ 0xFF;
    }
    video_key
}

/// Derive the 0x20-byte CRIWARE Sofdec2 audio XOR mask from the 64-bit keycode.
pub fn build_usm_audio_mask(keycode: u64) -> [u8; 0x20] {
    const TABLE: &[u8; 4] = b"URUC";
    let key = derive_usm_base_key(keycode);
    let mut audio_key = [0u8; 0x20];
    for i in 0..0x20 {
        if (i & 1) == 1 {
            audio_key[i] = TABLE[(i >> 1) & 3];
        } else {
            audio_key[i] = key[i] ^ 0xFF;
        }
    }
    audio_key
}

/// De-mask one `@SFV` data payload in-place using the CRIWARE Sofdec2 video cipher
/// (exact port of `hbrip/usm.py` `decrypt_video`).
pub fn decrypt_usm_video_packet(data: &mut [u8], video_key: &[u8; 0x40]) {
    if data.len() < 0x240 {
        return;
    }
    let encrypted_part_size = data.len() - 0x40;
    let mut rolling = *video_key;
    for i in 0x100..encrypted_part_size {
        let idx = 0x20 + (i & 0x1F);
        data[0x40 + i] ^= rolling[idx];
        rolling[idx] = data[0x40 + i] ^ video_key[idx];
    }
    for i in 0..0x100 {
        let idx = i & 0x1F;
        rolling[idx] ^= data[0x140 + i];
        data[0x40 + i] ^= rolling[idx];
    }
}

/// De-mask one non-HCA `@SFA` audio payload in-place using the CRIWARE Sofdec2 audio cipher.
pub fn decrypt_usm_audio_packet(data: &mut [u8], audio_key: &[u8; 0x20]) {
    if data.len() <= 0x140 {
        return;
    }
    for (i, byte) in data.iter_mut().enumerate().skip(0x140) {
        *byte ^= audio_key[i & 0x1F];
    }
}

fn build_ivf_header(width: u16, height: u16, fps_n: u32, fps_d: u32, frame_count: u32) -> [u8; 32] {
    let mut hdr = [0u8; 32];
    hdr[0..4].copy_from_slice(b"DKIF");
    hdr[4..6].copy_from_slice(&0u16.to_le_bytes());
    hdr[6..8].copy_from_slice(&32u16.to_le_bytes());
    hdr[8..12].copy_from_slice(b"VP90");
    hdr[12..14].copy_from_slice(&width.to_le_bytes());
    hdr[14..16].copy_from_slice(&height.to_le_bytes());
    hdr[16..20].copy_from_slice(&fps_n.to_le_bytes());
    hdr[20..24].copy_from_slice(&fps_d.to_le_bytes());
    hdr[24..28].copy_from_slice(&frame_count.to_le_bytes());
    hdr[28..32].copy_from_slice(&0u32.to_le_bytes());
    hdr
}

/// Stream-demux a CRIWARE USM (`CRID`) movie into a VP9 `.ivf` video file and an optional
/// `.hca`/`.adx` audio file, applying the exact CRIWARE XOR de-masking when `keycode != 0`.
pub fn demux_usm_to_ivf_and_audio(
    path: &Path,
    out_dir: &Path,
    base_name: &str,
    keycode: u64,
) -> AssetResult<UsmDemuxResult> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len < 16 {
        return Err(AssetError::unsupported("file too short for CRIWARE USM"));
    }
    let mut reader = BufReader::new(file);
    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic)?;
    if &magic != b"CRID" {
        return Err(AssetError::unsupported(
            "not a CRIWARE USM (CRID) container",
        ));
    }

    fs::create_dir_all(out_dir)?;

    let video_key = (keycode != 0).then(|| build_usm_video_mask(keycode));
    let audio_key = (keycode != 0).then(|| build_usm_audio_mask(keycode));

    let mut state = UsmParsedState::default();
    let mut offset = 0u64;
    let mut payload_buf = Vec::new();

    let mut resolved_stem: Option<String> = None;
    let mut ivf_path: Option<PathBuf> = None;
    let mut ivf_writer: Option<BufWriter<File>> = None;
    let mut embedded_ivf = false;
    let mut video_chunks = 0usize;

    let mut audio_path: Option<PathBuf> = None;
    let mut audio_writer: Option<BufWriter<File>> = None;
    let mut audio_is_hca = false;
    let mut audio_chunks = 0usize;

    while let Some(chunk) = read_usm_chunk_header(&mut reader, offset, file_len)? {
        if &chunk.sig == b"@SFV" {
            state.has_video = true;
        } else if &chunk.sig == b"@SFA" {
            state.has_audio = true;
        }

        if chunk.payload_type == 1
            && chunk.payload_len > 0
            && chunk.payload_len <= USM_MAX_HEADER_PAYLOAD
        {
            reader.seek(SeekFrom::Start(chunk.payload_offset))?;
            payload_buf.resize(chunk.payload_len, 0);
            reader.read_exact(&mut payload_buf)?;
            state.absorb_header_chunk(&chunk.sig, &payload_buf);
        } else if chunk.payload_type == 0 && chunk.chno == 0 && chunk.payload_len > 0 {
            if &chunk.sig == b"@SFV" {
                reader.seek(SeekFrom::Start(chunk.payload_offset))?;
                payload_buf.resize(chunk.payload_len, 0);
                reader.read_exact(&mut payload_buf)?;
                if let Some(ref vk) = video_key {
                    decrypt_usm_video_packet(&mut payload_buf, vk);
                }

                if ivf_writer.is_none() {
                    let stem = resolved_stem
                        .get_or_insert_with(|| resolve_usm_stem(base_name, state.filename.as_deref()))
                        .clone();
                    let p = out_dir.join(format!("{stem}.ivf"));
                    let f = File::create(&p)?;
                    let mut w = BufWriter::new(f);
                    embedded_ivf = payload_buf.starts_with(b"DKIF");
                    if !embedded_ivf {
                        w.write_all(&[0u8; 32])?;
                    }
                    ivf_path = Some(p);
                    ivf_writer = Some(w);
                }

                if let Some(w) = ivf_writer.as_mut() {
                    if embedded_ivf {
                        w.write_all(&payload_buf)?;
                    } else {
                        let frame_len = u32::try_from(payload_buf.len()).map_err(|_| {
                            AssetError::unsupported("USM video frame exceeds 4 GiB")
                        })?;
                        w.write_all(&frame_len.to_le_bytes())?;
                        w.write_all(&(video_chunks as u64).to_le_bytes())?;
                        w.write_all(&payload_buf)?;
                    }
                    video_chunks += 1;
                }
            } else if &chunk.sig == b"@SFA" {
                reader.seek(SeekFrom::Start(chunk.payload_offset))?;
                payload_buf.resize(chunk.payload_len, 0);
                reader.read_exact(&mut payload_buf)?;

                if audio_writer.is_none() {
                    audio_is_hca = state.audio_codec == Some(4)
                        || payload_buf.starts_with(b"HCA\0")
                        || payload_buf.starts_with(&[0xC8, 0xC3, 0xC1, 0x00]);
                    let ext = if audio_is_hca { "hca" } else { "adx" };
                    let stem = resolved_stem
                        .get_or_insert_with(|| resolve_usm_stem(base_name, state.filename.as_deref()))
                        .clone();
                    let p = out_dir.join(format!("{stem}.{ext}"));
                    let f = File::create(&p)?;
                    audio_path = Some(p);
                    audio_writer = Some(BufWriter::new(f));
                }

                if !audio_is_hca {
                    if let Some(ref ak) = audio_key {
                        decrypt_usm_audio_packet(&mut payload_buf, ak);
                    }
                }

                if let Some(w) = audio_writer.as_mut() {
                    w.write_all(&payload_buf)?;
                    audio_chunks += 1;
                }
            }
        }

        if chunk.next_offset <= offset {
            break;
        }
        offset = chunk.next_offset;
    }

    if let Some(mut w) = audio_writer {
        w.flush()?;
    }

    let Some(mut w) = ivf_writer else {
        if let Some(ap) = &audio_path {
            let _ = fs::remove_file(ap);
        }
        return Err(AssetError::unsupported(format!(
            "USM file contains no @SFV video stream data: {}",
            path.display()
        )));
    };
    w.flush()?;
    if !embedded_ivf {
        let mut f = w.into_inner().map_err(|e| AssetError::io(e.to_string()))?;
        let hdr = build_ivf_header(
            state.width.unwrap_or(1920).min(u16::MAX as u32) as u16,
            state.height.unwrap_or(1080).min(u16::MAX as u32) as u16,
            state.framerate_n.unwrap_or(30000),
            state.framerate_d.unwrap_or(1001),
            u32::try_from(video_chunks).unwrap_or(u32::MAX),
        );
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&hdr)?;
        f.flush()?;
    }

    Ok(UsmDemuxResult {
        metadata: state.into_metadata(),
        ivf_path: ivf_path.unwrap(),
        audio_path,
        video_chunks,
        audio_chunks,
    })
}

fn resolve_usm_stem(base_name: &str, meta_filename: Option<&str>) -> String {
    let trimmed = base_name.trim();
    if !trimmed.is_empty() {
        return sanitize_media_filename(trimmed);
    }
    if let Some(mf) = meta_filename {
        if !mf.trim().is_empty() {
            return sanitize_media_filename(mf);
        }
    }
    "movie".to_string()
}

/// Lossless remux of a demuxed `.ivf` VP9 stream (and optional audio track) into `.mp4`.
/// Always captures stdout/stderr via `.output()` so CLI `--json` / JSON-RPC stdout is never corrupted.
pub fn remux_usm_to_mp4(
    ffmpeg: &Path,
    ivf_path: &Path,
    audio_path: Option<&Path>,
    out_mp4: &Path,
) -> AssetResult<()> {
    if let Some(parent) = out_mp4.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-loglevel", "error", "-i"])
        .arg(ivf_path);
    if let Some(audio) = audio_path {
        cmd.arg("-i")
            .arg(audio)
            .args(["-c:v", "copy", "-c:a", "aac", "-b:a", "192k", "-shortest"]);
    } else {
        cmd.args(["-c:v", "copy"]);
    }
    cmd.arg(out_mp4).stdin(Stdio::null());

    let output = cmd.output()?;
    if !output.status.success() || !out_mp4.is_file() {
        let detail = format_process_error(&output);
        return Err(AssetError::unsupported(format!(
            "ffmpeg remux failed for {}: {detail}",
            ivf_path.display()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Inspection & recursive / multi-directory ACB<->AWB pairing
// ---------------------------------------------------------------------------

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
    let usm = if kind == CriKind::Usm {
        parse_usm_metadata(path).ok()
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
        usm,
    })
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let p = entry.path();
        if ft.is_dir() {
            collect_files_recursive(&p, out);
        } else if ft.is_file() {
            out.push(p);
        }
    }
}

/// Recursively scan and pair ACB and AWB files across one or more `Sound/` directories
/// by `StreamAwbHash` <-> AWB MD5 (supporting cross-directory pairing, e.g.,
/// `StreamingAssets/Sound` + `persistentDataPath/Sound`).
pub fn scan_and_pair_sound_dirs(dirs: &[&Path]) -> AssetResult<Vec<MediaFileInfo>> {
    let mut paths = Vec::new();
    for dir in dirs {
        if dir.is_dir() {
            collect_files_recursive(dir, &mut paths);
        }
    }

    let mut files = Vec::new();
    let mut awb_by_md5: HashMap<String, String> = HashMap::new();

    for p in paths {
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

/// Recursively scan and pair ACB and AWB files in a `Sound/` directory by `StreamAwbHash` <-> AWB MD5.
pub fn scan_and_pair_sound_dir(sound_dir: &Path) -> AssetResult<Vec<MediaFileInfo>> {
    if !sound_dir.is_dir() {
        return Err(AssetError::not_found(format!(
            "sound directory not found: {}",
            sound_dir.display()
        )));
    }
    scan_and_pair_sound_dirs(&[sound_dir])
}

// ---------------------------------------------------------------------------
// Filename sanitization & external tool discovery
// ---------------------------------------------------------------------------

/// Sanitize a cue or media stem into a safe cross-platform / Windows filename.
/// Replaces illegal characters (`<>:"/\|?*` and control bytes), strips trailing dots/spaces,
/// and prefixes Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`).
pub fn sanitize_media_filename(name: &str) -> String {
    let mut cleaned = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed.chars().all(|c| c == '.') {
        return "unnamed".to_string();
    }

    let mut out: String = trimmed.chars().take(200).collect();
    out = out.trim_end_matches(['.', ' ']).to_string();
    if out.is_empty() || out.chars().all(|c| c == '.') {
        return "unnamed".to_string();
    }

    let stem = out.split('.').next().unwrap_or(&out).trim_end();
    if is_windows_reserved_name(stem) {
        out.insert(0, '_');
    }
    out
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let up = stem.to_ascii_uppercase();
    matches!(
        up.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn safe_rel_join(base: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return None;
    }
    let mut out = base.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn filename_matches_any(path: &Path, names: &[String]) -> bool {
    let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    names.iter().any(|n| {
        if cfg!(windows) {
            fname.eq_ignore_ascii_case(n)
        } else {
            fname == n
        }
    })
}

fn probe_component_dir(
    comp_dir: &Path,
    tool_name: &str,
    subdir: &str,
    names: &[String],
) -> Option<PathBuf> {
    if !comp_dir.is_dir() {
        return None;
    }
    // 1. Check `<comp_dir>/component.json` entrypoint first (installed via `hbrip components install`)
    let manifest_path = comp_dir.join("component.json");
    if manifest_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&manifest_path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(ep) = val.get("entrypoint").and_then(|v| v.as_str()) {
                    if let Some(ep_path) = safe_rel_join(comp_dir, ep) {
                        if ep_path.is_file() {
                            if filename_matches_any(&ep_path, names) {
                                return Some(ep_path);
                            }
                            // Check sibling binary next to entrypoint (e.g. `bin/ffprobe.exe` next to `bin/ffmpeg.exe`)
                            if let Some(ep_parent) = ep_path.parent() {
                                for n in names {
                                    let sib = ep_parent.join(n);
                                    if sib.is_file() {
                                        return Some(sib);
                                    }
                                }
                            }
                            // Allow custom-named entrypoint only when requested tool matches component subdir
                            let tool_low = tool_name.to_ascii_lowercase();
                            let sd_low = subdir.to_ascii_lowercase();
                            if tool_low.starts_with(&sd_low) {
                                return Some(ep_path);
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Check direct `<comp_dir>/<exe>` and `<comp_dir>/bin/<exe>`
    for n in names {
        let direct = comp_dir.join(n);
        if direct.is_file() {
            return Some(direct);
        }
        let in_bin = comp_dir.join("bin").join(n);
        if in_bin.is_file() {
            return Some(in_bin);
        }
    }
    None
}

/// Discover optional external binary (`vgmstream-cli`, `ffmpeg`, `ffprobe`).
/// Searches explicit path, `<root>/<exe>`, `<root>/<subdir>/component.json` (`entrypoint`),
/// `<root>/<subdir>/<exe>`, `<root>/tools/<subdir>/<exe>`, `<root>/components/<subdir>/...`, and `PATH`.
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
        }
        if let Some(sd) = subdir {
            if let Some(found) = probe_component_dir(&root.join(sd), name, sd, &names) {
                return Some(found);
            }
            if let Some(found) = probe_component_dir(&root.join("tools").join(sd), name, sd, &names)
            {
                return Some(found);
            }
            if let Some(found) =
                probe_component_dir(&root.join("components").join(sd), name, sd, &names)
            {
                return Some(found);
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

/// Convenience helper to discover `ffprobe` alongside `ffmpeg` installations or on `PATH`.
pub fn find_ffprobe(explicit: Option<&Path>, search_roots: &[PathBuf]) -> Option<PathBuf> {
    find_external_tool("ffprobe", explicit, search_roots, Some("ffmpeg"))
}

pub fn probe_media_components(search_roots: &[PathBuf]) -> Vec<ComponentStatus> {
    let vg = find_external_tool("vgmstream-cli", None, search_roots, Some("vgmstream"));
    let ff = find_external_tool("ffmpeg", None, search_roots, Some("ffmpeg"));
    let fp = find_ffprobe(None, search_roots);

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
            version: ff
                .as_ref()
                .and_then(|p| probe_version_line(p, &["-version"])),
            path: ff.map(|p| p.to_string_lossy().into_owned()),
            license: Some("LGPL/GPL (optional external binary)".to_string()),
            note: Some("Required for non-WAV audio encoding and USM video remuxing".to_string()),
        },
        ComponentStatus {
            name: "ffprobe".to_string(),
            available: fp.is_some(),
            version: fp
                .as_ref()
                .and_then(|p| probe_version_line(p, &["-version"])),
            path: fp.map(|p| p.to_string_lossy().into_owned()),
            license: Some("LGPL/GPL (optional external binary)".to_string()),
            note: Some("Optional media stream probe bundled with ffmpeg".to_string()),
        },
    ]
}

fn probe_version_line(exe: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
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

// ---------------------------------------------------------------------------
// Subprocess-isolated vgmstream-cli & ffmpeg audio helpers
// ---------------------------------------------------------------------------

struct TempWorkDir(PathBuf);

impl TempWorkDir {
    fn new(prefix: &str) -> AssetResult<Self> {
        let pid = std::process::id();
        let seq = TEMP_WORK_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("hbrip-{prefix}-{pid}-{seq}"));
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn format_process_error(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    let tail: String = text
        .chars()
        .rev()
        .take(400)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if tail.is_empty() {
        format!("exit code {:?}", output.status.code())
    } else {
        tail
    }
}

fn parse_vgmstream_stream_count(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    let needle = "stream count:";
    let mut search_start = 0usize;
    while let Some(pos) = lower[search_start..].find(needle) {
        let after = &text[search_start + pos + needle.len()..];
        let trimmed = after.trim_start();
        let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            if let Ok(n) = digits.parse::<usize>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
        search_start += pos + needle.len();
    }
    None
}

/// Probe the number of subsongs in an ACB/AWB bank using `vgmstream-cli -m <path>`.
/// Captures stdout/stderr cleanly and defaults to `1` if `stream count: N` is absent.
pub fn probe_vgmstream_subsong_count(vgmstream: &Path, media_path: &Path) -> usize {
    let Ok(output) = Command::new(vgmstream)
        .arg("-m")
        .arg(media_path)
        .stdin(Stdio::null())
        .output()
    else {
        return 1;
    };
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.stderr.is_empty() {
        combined.push('\n');
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    parse_vgmstream_stream_count(&combined).unwrap_or(1)
}

fn move_file_replace(src: &Path, dst: &Path) -> AssetResult<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst)?;
    let _ = fs::remove_file(src);
    Ok(())
}

fn unique_wav_path(out_dir: &Path, base_stem: &str, index: usize, used: &mut HashSet<String>) -> PathBuf {
    let safe = sanitize_media_filename(base_stem);
    let mut candidate = safe.clone();
    let mut key = candidate.to_ascii_lowercase();
    if !used.insert(key.clone()) {
        candidate = format!("{safe}_{index:04}");
        key = candidate.to_ascii_lowercase();
        let mut suffix = 2usize;
        while !used.insert(key.clone()) {
            candidate = format!("{safe}_{index:04}_{suffix}");
            key = candidate.to_ascii_lowercase();
            suffix += 1;
        }
    }
    out_dir.join(format!("{candidate}.wav"))
}

fn extract_subsongs_individually(
    vgmstream: &Path,
    staged_target: &Path,
    out_dir: &Path,
    cue_names: Option<&[String]>,
) -> AssetResult<(Vec<PathBuf>, String)> {
    let count = probe_vgmstream_subsong_count(vgmstream, staged_target);
    let mut produced = Vec::new();
    let mut used = HashSet::new();
    let mut last_err = String::new();

    for s in 1..=count {
        let stem = cue_names
            .and_then(|cues| cues.get(s - 1))
            .map(String::as_str)
            .filter(|c| !c.trim().is_empty())
            .map(sanitize_media_filename)
            .unwrap_or_else(|| format!("{s:04}"));
        let wav_path = unique_wav_path(out_dir, &stem, s, &mut used);
        let output = Command::new(vgmstream)
            .args(["-s", &s.to_string(), "-o"])
            .arg(&wav_path)
            .arg(staged_target)
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() && wav_path.is_file() {
            produced.push(wav_path);
        } else {
            last_err = format_process_error(&output);
        }
    }
    produced.sort();
    Ok((produced, last_err))
}

fn try_batch_decode_named(
    vgmstream: &Path,
    staged_target: &Path,
    stage_out: &Path,
    out_dir: &Path,
) -> AssetResult<(Vec<PathBuf>, String)> {
    if stage_out.exists() {
        let _ = fs::remove_dir_all(stage_out);
    }
    fs::create_dir_all(stage_out)?;
    let pattern = stage_out.join("?n.wav");
    let output = Command::new(vgmstream)
        .args(["-S", "0", "-o"])
        .arg(&pattern)
        .arg(staged_target)
        .stdin(Stdio::null())
        .output()?;

    let mut raw_wavs = Vec::new();
    if let Ok(rd) = fs::read_dir(stage_out) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("wav"))
                    .unwrap_or(false)
            {
                raw_wavs.push(p);
            }
        }
    }
    raw_wavs.sort();

    if raw_wavs.is_empty() {
        return Ok((Vec::new(), format_process_error(&output)));
    }

    let mut produced = Vec::new();
    let mut used = HashSet::new();
    for (idx, src_wav) in raw_wavs.into_iter().enumerate() {
        let stem = src_wav
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("track");
        let dst = unique_wav_path(out_dir, stem, idx + 1, &mut used);
        move_file_replace(&src_wav, &dst)?;
        produced.push(dst);
    }
    produced.sort();
    Ok((produced, String::new()))
}

/// Decode all subsongs of a CRIWARE ACB or AWB bank to WAV files in `out_dir`,
/// mirroring `hbrip/media.py` (`_decode_named` + `extract_one`):
/// - Paired ACB (`@UTF`) + `linked_awb_path` (`AFS2`): stages `bank.acb`, `bank.awb`,
///   `bank.acb.hcakey`, and `bank.awb.hcakey` in a unique temp directory, then extracts
///   cue-named WAVs via `-S 0` (with safe per-subsong fallback using sanitized `cue_names`).
/// - Memory-AWB ACB (no external `linked_awb_path`): stages `bank.acb` + `bank.acb.hcakey`
///   (never `bank.awb`) and extracts all subsongs `1..=count`.
/// - Standalone AWB (`AFS2`): stages `bank.awb` + `bank.awb.hcakey` and extracts all
///   subsongs `1..=count` as `0001.wav`, `0002.wav`, ...
pub fn decode_cri_audio_to_wavs(
    vgmstream: &Path,
    primary_path: &Path,
    linked_awb_path: Option<&Path>,
    out_dir: &Path,
    keycode: u64,
) -> AssetResult<Vec<PathBuf>> {
    if !primary_path.is_file() {
        return Err(AssetError::not_found(format!(
            "CRIWARE audio file not found: {}",
            primary_path.display()
        )));
    }
    fs::create_dir_all(out_dir)?;

    let work = TempWorkDir::new("vgm")?;
    let key_bytes = keycode.to_be_bytes();
    let primary_kind = sniff_magic(primary_path)?;

    match primary_kind {
        CriKind::Acb => {
            let cue_names = fs::read(primary_path)
                .ok()
                .and_then(|b| parse_acb_metadata(&b).ok())
                .map(|m| m.cue_names)
                .unwrap_or_default();

            let staged_acb = work.path().join("bank.acb");
            fs::copy(primary_path, &staged_acb)?;
            fs::write(work.path().join("bank.acb.hcakey"), key_bytes)?;

            if let Some(awb_src) = linked_awb_path {
                if !awb_src.is_file() {
                    return Err(AssetError::not_found(format!(
                        "linked AWB file not found: {}",
                        awb_src.display()
                    )));
                }
                let staged_awb = work.path().join("bank.awb");
                fs::copy(awb_src, &staged_awb)?;
                fs::write(work.path().join("bank.awb.hcakey"), key_bytes)?;

                let stage_out = work.path().join("batch_out");
                // Open bank.awb first with sibling bank.acb so vgmstream reads streaming AWB
                // subsongs with cue names from bank.acb (matching hbrip/media.py and avoiding
                // dropping external streaming streams on hybrid memory+stream ACBs).
                let (wavs, mut last_err) =
                    try_batch_decode_named(vgmstream, &staged_awb, &stage_out, out_dir)?;
                if !wavs.is_empty() {
                    return Ok(wavs);
                }

                let (wavs, err2) = extract_subsongs_individually(
                    vgmstream,
                    &staged_awb,
                    out_dir,
                    Some(&cue_names),
                )?;
                if !wavs.is_empty() {
                    return Ok(wavs);
                }
                if !err2.is_empty() {
                    last_err = err2;
                }

                // Fallback: open bank.acb directly (e.g. if stream AWB is empty/unused)
                let (wavs, err3) =
                    try_batch_decode_named(vgmstream, &staged_acb, &stage_out, out_dir)?;
                if !wavs.is_empty() {
                    return Ok(wavs);
                }
                if !err3.is_empty() {
                    last_err = err3;
                }

                let (wavs, err4) = extract_subsongs_individually(
                    vgmstream,
                    &staged_acb,
                    out_dir,
                    Some(&cue_names),
                )?;
                if !wavs.is_empty() {
                    return Ok(wavs);
                }
                if !err4.is_empty() {
                    last_err = err4;
                }

                Err(AssetError::unsupported(format!(
                    "vgmstream-cli produced no WAVs for paired ACB {} + AWB {}: {last_err}",
                    primary_path.display(),
                    awb_src.display()
                )))
            } else {
                // Memory-AWB ACB: stage ONLY bank.acb + bank.acb.hcakey (never bank.awb!)
                // Prefer single-invocation `-S 0 -o ?n.wav` so vgmstream resolves exact cue names.
                let stage_out = work.path().join("batch_out_mem");
                let (wavs, mut last_err) =
                    try_batch_decode_named(vgmstream, &staged_acb, &stage_out, out_dir)?;
                if !wavs.is_empty() {
                    return Ok(wavs);
                }
                let (wavs, err2) = extract_subsongs_individually(
                    vgmstream,
                    &staged_acb,
                    out_dir,
                    Some(&cue_names),
                )?;
                if !wavs.is_empty() {
                    return Ok(wavs);
                }
                if !err2.is_empty() {
                    last_err = err2;
                }
                Err(AssetError::unsupported(format!(
                    "vgmstream-cli produced no WAVs for memory-AWB ACB {}: {last_err}",
                    primary_path.display()
                )))
            }
        }
        CriKind::Awb => {
            let staged_awb = work.path().join("bank.awb");
            fs::copy(primary_path, &staged_awb)?;
            fs::write(work.path().join("bank.awb.hcakey"), key_bytes)?;

            let (wavs, last_err) =
                extract_subsongs_individually(vgmstream, &staged_awb, out_dir, None)?;
            if !wavs.is_empty() {
                return Ok(wavs);
            }
            Err(AssetError::unsupported(format!(
                "vgmstream-cli produced no WAVs for AWB {}: {last_err}",
                primary_path.display()
            )))
        }
        other => Err(AssetError::unsupported(format!(
            "expected CRIWARE ACB (@UTF) or AWB (AFS2), got {} for {}",
            other.magic_label(),
            primary_path.display()
        ))),
    }
}

/// Transcode a decoded WAV file to the requested HBR audio format using `ffmpeg`,
/// always capturing stdout/stderr via `.output()`.
pub fn transcode_wav_with_ffmpeg(
    ffmpeg: &Path,
    wav_path: &Path,
    out_path: &Path,
    audio_format: &str,
) -> AssetResult<()> {
    let fmt = audio_format.trim().to_ascii_lowercase();
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if fmt == "wav" {
        if wav_path != out_path {
            fs::copy(wav_path, out_path)?;
        }
        return Ok(());
    }

    let codec_args: &[&str] = match fmt.as_str() {
        "ogg" | "vorbis" => &["-c:a", "libvorbis", "-q:a", "5"],
        "opus" => &["-c:a", "libopus", "-b:a", "96k", "-vbr", "on"],
        "flac" => &["-c:a", "flac"],
        "mp3" => &["-c:a", "libmp3lame", "-q:a", "2"],
        _ => {
            return Err(AssetError::invalid_argument(format!(
                "unsupported audio format '{audio_format}' (choose from wav, opus, ogg/vorbis, flac, mp3)"
            )));
        }
    };

    let output = Command::new(ffmpeg)
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(wav_path)
        .arg("-vn")
        .args(codec_args)
        .arg(out_path)
        .stdin(Stdio::null())
        .output()?;

    if !output.status.success() || !out_path.is_file() {
        let detail = format_process_error(&output);
        return Err(AssetError::unsupported(format!(
            "ffmpeg failed encoding {} -> {fmt}: {detail}",
            wav_path.display()
        )));
    }
    Ok(())
}

/// Decode one subsong (1-based) of an AWB/ACB bank to WAV using `vgmstream-cli`.
/// Captures stdout/stderr via `.output()` so parent stdout is never polluted.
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
    let kind = sniff_magic(src_path).unwrap_or(CriKind::Awb);
    let (staged_name, key_name) = if kind == CriKind::Acb {
        ("bank.acb", "bank.acb.hcakey")
    } else {
        ("bank.awb", "bank.awb.hcakey")
    };
    let staged = work_dir.join(staged_name);
    fs::copy(src_path, &staged)?;
    let key = keycode.unwrap_or(DEFAULT_HCA_KEYCODE);
    fs::write(work_dir.join(key_name), key.to_be_bytes())?;

    let output = Command::new(vgmstream)
        .args(["-s", &subsong.to_string(), "-o"])
        .arg(out_wav)
        .arg(&staged)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() || !out_wav.is_file() {
        let detail = format_process_error(&output);
        return Err(AssetError::unsupported(format!(
            "vgmstream-cli failed decoding subsong {subsong} of {}: {detail}",
            src_path.display()
        )));
    }
    Ok(out_wav.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_utf_table(table_name: &str, cols: &[(&str, u8, UtfTestVal)]) -> Vec<u8> {
        let mut strings = Vec::new();
        let mut add_str = |s: &str| -> u32 {
            let off = strings.len() as u32;
            strings.extend_from_slice(s.as_bytes());
            strings.push(0);
            off
        };
        let mut data_blob = Vec::new();
        let mut add_data = |b: &[u8]| -> (u32, u32) {
            let off = data_blob.len() as u32;
            data_blob.extend_from_slice(b);
            (off, b.len() as u32)
        };

        let table_name_off = add_str(table_name);
        let mut col_defs = Vec::new();
        let mut row_bytes = Vec::new();

        for (name, typ, val) in cols {
            let name_off = add_str(name);
            col_defs.push(0x50 | (*typ & 0x0F));
            col_defs.extend_from_slice(&name_off.to_be_bytes());
            match val {
                UtfTestVal::U32(v) => row_bytes.extend_from_slice(&v.to_be_bytes()),
                UtfTestVal::Str(s) => {
                    let soff = add_str(s);
                    row_bytes.extend_from_slice(&soff.to_be_bytes());
                }
                UtfTestVal::Bytes(b) => {
                    let (doff, dsz) = add_data(b);
                    row_bytes.extend_from_slice(&doff.to_be_bytes());
                    row_bytes.extend_from_slice(&dsz.to_be_bytes());
                }
            }
        }

        let rows_offset_rel = 24u16 + col_defs.len() as u16;
        let string_offset_rel = rows_offset_rel as u32 + row_bytes.len() as u32;
        let data_offset_rel = string_offset_rel + strings.len() as u32;
        let table_size = data_offset_rel + data_blob.len() as u32;

        let mut out = Vec::new();
        out.extend_from_slice(b"@UTF");
        out.extend_from_slice(&table_size.to_be_bytes());
        out.extend_from_slice(&[0u8, 1u8]); // version, utf8 encoding
        out.extend_from_slice(&rows_offset_rel.to_be_bytes());
        out.extend_from_slice(&string_offset_rel.to_be_bytes());
        out.extend_from_slice(&data_offset_rel.to_be_bytes());
        out.extend_from_slice(&table_name_off.to_be_bytes());
        out.extend_from_slice(&(cols.len() as u16).to_be_bytes());
        out.extend_from_slice(&(row_bytes.len() as u16).to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes()); // row_count = 1
        out.extend_from_slice(&col_defs);
        out.extend_from_slice(&row_bytes);
        out.extend_from_slice(&strings);
        out.extend_from_slice(&data_blob);
        out
    }

    enum UtfTestVal<'a> {
        U32(u32),
        Str(&'a str),
        Bytes(&'a [u8]),
    }

    fn build_usm_chunk(sig: &[u8; 4], ptype: u32, payload: &[u8], footer: &[u8]) -> Vec<u8> {
        let hsz = 0x18u8;
        let size = (hsz as usize + payload.len() + footer.len()) as u32;
        let mut h = vec![0u8; 8 + hsz as usize];
        h[0..4].copy_from_slice(sig);
        h[4..8].copy_from_slice(&size.to_be_bytes());
        h[9] = hsz;
        h[10..12].copy_from_slice(&(footer.len() as u16).to_be_bytes());
        h[12..16].copy_from_slice(&ptype.to_be_bytes());
        h.extend_from_slice(payload);
        h.extend_from_slice(footer);
        h
    }

    fn encrypt_usm_video_packet_for_test(plain: &[u8], video_key: &[u8; 0x40]) -> Vec<u8> {
        let mut data = plain.to_vec();
        if data.len() >= 0x240 {
            let encrypted_part_size = data.len() - 0x40;
            let mut rolling = *video_key;
            for i in 0..0x100 {
                let idx = i & 0x1F;
                rolling[idx] ^= data[0x140 + i];
                data[0x40 + i] ^= rolling[idx];
            }
            for i in 0x100..encrypted_part_size {
                let idx = 0x20 + (i & 0x1F);
                let plainbyte = data[0x40 + i];
                data[0x40 + i] ^= rolling[idx];
                rolling[idx] = plainbyte ^ video_key[idx];
            }
        }
        data
    }

    #[test]
    fn classify_cri_magics() {
        assert_eq!(classify_magic(b"@UTFxxxx"), CriKind::Acb);
        assert_eq!(classify_magic(b"AFS2xxxx"), CriKind::Awb);
        assert_eq!(classify_magic(b"CRIDxxxx"), CriKind::Usm);
        assert_eq!(classify_magic(b"PNG\0"), CriKind::Unknown);
        assert_eq!(DEFAULT_HCA_KEYCODE, 7_355_875_239_102_698_567u64);
    }

    #[test]
    fn usm_video_mask_matches_pinned_hbr_vector_and_roundtrips() {
        let key = build_usm_video_mask(DEFAULT_HCA_KEYCODE);
        assert_eq!(
            hex_lower(&key),
            "47d4ce5a874276b8a21c312b4748b7069c24f94a552f8544e7d7110a88e1bdab\
             b82b31a578bd89475de3ced4b8b748f963db06b5aad07abb1828eef5771e4254"
        );
        for i in 0..0x20 {
            assert_eq!(key[0x20 + i], key[i] ^ 0xFF);
        }

        let plain: Vec<u8> = (0..0x400).map(|i| (i & 0xFF) as u8).collect();
        let mut enc = encrypt_usm_video_packet_for_test(&plain, &key);
        assert_ne!(enc, plain);
        assert_eq!(&enc[..0x40], &plain[..0x40]);
        decrypt_usm_video_packet(&mut enc, &key);
        assert_eq!(enc, plain);

        let small: Vec<u8> = (0..0x100).map(|i| i as u8).collect();
        let mut small_copy = small.clone();
        decrypt_usm_video_packet(&mut small_copy, &key);
        assert_eq!(small_copy, small);
    }

    #[test]
    fn usm_metadata_and_demux_roundtrip() {
        let work = TempWorkDir::new("usm-test").unwrap();
        let crid_utf = build_utf_table(
            "CRIUSF_DIR_STREAM",
            &[("filename", 0xA, UtfTestVal::Str("dir/MdAngelis07.1080p.usm.bytes.usm"))],
        );
        let sfv_utf = build_utf_table(
            "VIDEO_HDRINFO",
            &[
                ("width", 4, UtfTestVal::U32(1920)),
                ("height", 4, UtfTestVal::U32(1080)),
                ("total_frames", 4, UtfTestVal::U32(2)),
                ("framerate_n", 4, UtfTestVal::U32(30000)),
                ("framerate_d", 4, UtfTestVal::U32(1001)),
            ],
        );

        let key = build_usm_video_mask(DEFAULT_HCA_KEYCODE);
        let mut ivf_plain = build_ivf_header(1920, 1080, 30000, 1001, 1).to_vec();
        let frame_body = vec![0xABu8; 0x300];
        ivf_plain.extend_from_slice(&(frame_body.len() as u32).to_le_bytes());
        ivf_plain.extend_from_slice(&0u64.to_le_bytes());
        ivf_plain.extend_from_slice(&frame_body);
        let masked_video = encrypt_usm_video_packet_for_test(&ivf_plain, &key);

        let mut adx_plain = vec![0x80u8, 0x00u8];
        adx_plain.extend(std::iter::repeat_n(0x55u8, 0x200));
        let audio_key = build_usm_audio_mask(DEFAULT_HCA_KEYCODE);
        let mut masked_audio = adx_plain.clone();
        decrypt_usm_audio_packet(&mut masked_audio, &audio_key); // XOR is its own inverse

        let mut usm_bytes = Vec::new();
        usm_bytes.extend_from_slice(&build_usm_chunk(b"CRID", 1, &crid_utf, b""));
        usm_bytes.extend_from_slice(&build_usm_chunk(b"@SFV", 1, &sfv_utf, b""));
        usm_bytes.extend_from_slice(&build_usm_chunk(b"@SFV", 0, &masked_video, b"PAD!"));
        usm_bytes.extend_from_slice(&build_usm_chunk(b"@SFA", 0, &masked_audio, b""));
        usm_bytes.extend_from_slice(&build_usm_chunk(b"@SFV", 2, b"", b""));

        let usm_path = work.path().join("sample.usm");
        fs::write(&usm_path, &usm_bytes).unwrap();

        let meta = parse_usm_metadata(&usm_path).unwrap();
        assert_eq!(meta.filename.as_deref(), Some("MdAngelis07.1080p"));
        assert_eq!(meta.width, Some(1920));
        assert_eq!(meta.height, Some(1080));
        assert_eq!(meta.total_frames, Some(2));
        assert!((meta.fps.unwrap() - (30000.0 / 1001.0)).abs() < 1e-6);
        assert!(meta.has_video);
        assert!(meta.has_audio);

        let info = inspect_media_file(&usm_path, false).unwrap();
        assert_eq!(info.kind, CriKind::Usm);
        assert_eq!(info.usm, Some(meta));

        let out_dir = work.path().join("demux");
        let res = demux_usm_to_ivf_and_audio(&usm_path, &out_dir, "", DEFAULT_HCA_KEYCODE).unwrap();
        assert_eq!(res.video_chunks, 1);
        assert_eq!(res.audio_chunks, 1);
        assert_eq!(fs::read(&res.ivf_path).unwrap(), ivf_plain);
        assert_eq!(fs::read(res.audio_path.as_ref().unwrap()).unwrap(), adx_plain);
    }

    #[test]
    fn acb_bank_name_falls_back_to_stream_awb_hash_and_pairs_recursively_across_dirs() {
        let work = TempWorkDir::new("pair-test").unwrap();
        let dir_a = work.path().join("streaming_sound").join("sub");
        let dir_b = work.path().join("persistent_sound").join("nested");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let awb_bytes = b"AFS2_fake_stream_payload_12345";
        let awb_path = dir_b.join("AWB_HASH_FILE");
        fs::write(&awb_path, awb_bytes).unwrap();
        let awb_hash = Md5::digest(awb_bytes);

        let stream_awb_sub = build_utf_table(
            "StreamAwb",
            &[
                ("Name", 0xA, UtfTestVal::Str("VC_AC01_001")),
                ("Hash", 0xB, UtfTestVal::Bytes(&awb_hash[..])),
            ],
        );
        let acb_bytes = build_utf_table(
            "Header",
            &[
                ("Name", 0xA, UtfTestVal::Str("")),
                ("StreamAwbHash", 0xB, UtfTestVal::Bytes(&stream_awb_sub)),
            ],
        );
        let acb_path = dir_a.join("ACB_HASH_FILE");
        fs::write(&acb_path, &acb_bytes).unwrap();

        let parsed = parse_acb_metadata(&acb_bytes).unwrap();
        assert_eq!(parsed.bank_name.as_deref(), Some("VC_AC01_001"));
        assert_eq!(parsed.stream_awb_md5.as_deref(), Some(hex_lower(&awb_hash).as_str()));

        let scanned = scan_and_pair_sound_dirs(&[
            work.path().join("streaming_sound").as_path(),
            work.path().join("persistent_sound").as_path(),
        ])
        .unwrap();
        let acb_entry = scanned
            .iter()
            .find(|i| i.kind == CriKind::Acb)
            .expect("ACB entry");
        assert_eq!(
            acb_entry.paired_awb.as_deref(),
            Some(awb_path.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn find_external_tool_discovers_component_json_entrypoint_and_sibling_ffprobe() {
        let work = TempWorkDir::new("comp-test").unwrap();
        let comp_root = work.path();

        let vgm_dir = comp_root.join("vgmstream");
        fs::create_dir_all(vgm_dir.join("bin")).unwrap();
        let vgm_exe_name = if cfg!(windows) {
            "vgmstream-cli.exe"
        } else {
            "vgmstream-cli"
        };
        let vgm_bin = vgm_dir.join("bin").join(vgm_exe_name);
        fs::write(&vgm_bin, b"fake").unwrap();
        fs::write(
            vgm_dir.join("component.json"),
            serde_json::json!({
                "name": "vgmstream",
                "version": "r1900",
                "platform": "windows-x86_64",
                "entrypoint": format!("bin/{vgm_exe_name}"),
                "files": {}
            })
            .to_string(),
        )
        .unwrap();

        let ff_dir = comp_root.join("ffmpeg");
        fs::create_dir_all(ff_dir.join("bin")).unwrap();
        let ff_exe_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        let fp_exe_name = if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        };
        let ff_bin = ff_dir.join("bin").join(ff_exe_name);
        let fp_bin = ff_dir.join("bin").join(fp_exe_name);
        fs::write(&ff_bin, b"fake").unwrap();
        fs::write(&fp_bin, b"fake").unwrap();
        fs::write(
            ff_dir.join("component.json"),
            serde_json::json!({
                "name": "ffmpeg",
                "version": "7.0",
                "platform": "windows-x86_64",
                "entrypoint": format!("bin/{ff_exe_name}"),
                "files": {}
            })
            .to_string(),
        )
        .unwrap();

        let roots = vec![comp_root.to_path_buf()];
        assert_eq!(
            find_external_tool("vgmstream-cli", None, &roots, Some("vgmstream")),
            Some(vgm_bin)
        );
        assert_eq!(
            find_external_tool("ffmpeg", None, &roots, Some("ffmpeg")),
            Some(ff_bin)
        );
        assert_eq!(find_ffprobe(None, &roots), Some(fp_bin));
    }

    #[test]
    fn sanitize_filename_handles_windows_reserved_and_illegal_chars() {
        assert_eq!(sanitize_media_filename("VC_AC01_001"), "VC_AC01_001");
        assert_eq!(sanitize_media_filename("a<b>c:d\"e/f\\g|h?i*j"), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(sanitize_media_filename("CON"), "_CON");
        assert_eq!(sanitize_media_filename("nul.wav"), "_nul.wav");
        assert_eq!(sanitize_media_filename("COM9"), "_COM9");
        assert_eq!(sanitize_media_filename("lpt1"), "_lpt1");
        assert_eq!(sanitize_media_filename("  trailing...  "), "trailing");
        assert_eq!(sanitize_media_filename("..."), "unnamed");
        assert_eq!(sanitize_media_filename(""), "unnamed");
    }

    #[test]
    fn parse_vgmstream_stream_count_parses_case_insensitively() {
        assert_eq!(
            parse_vgmstream_stream_count("metadata:\n  Stream Count: 17\nchannels: 2\n"),
            Some(17)
        );
        assert_eq!(
            parse_vgmstream_stream_count("stream count:   3 (CRI HCA)"),
            Some(3)
        );
        assert_eq!(parse_vgmstream_stream_count("channels: 2\nsample rate: 48000"), None);
    }

    #[test]
    fn usm_demux_wraps_bare_vp9_frames_in_ivf() {
        let work = TempWorkDir::new("usm-bare-vp9").unwrap();
        let sfv_utf = build_utf_table(
            "VIDEO_HDRINFO",
            &[
                ("width", 4, UtfTestVal::U32(640)),
                ("height", 4, UtfTestVal::U32(360)),
                ("total_frames", 4, UtfTestVal::U32(2)),
                ("framerate_n", 4, UtfTestVal::U32(60)),
                ("framerate_d", 4, UtfTestVal::U32(1)),
            ],
        );
        let mut usm_bytes = Vec::new();
        usm_bytes.extend_from_slice(&build_usm_chunk(b"CRID", 1, b"", b""));
        usm_bytes.extend_from_slice(&build_usm_chunk(b"@SFV", 1, &sfv_utf, b""));
        usm_bytes.extend_from_slice(&build_usm_chunk(b"@SFV", 0, b"\x82abc", b""));
        usm_bytes.extend_from_slice(&build_usm_chunk(b"@SFV", 0, b"\x00def", b""));

        let usm_path = work.path().join("bare.usm");
        fs::write(&usm_path, &usm_bytes).unwrap();
        let out_dir = work.path().join("out");
        let res = demux_usm_to_ivf_and_audio(&usm_path, &out_dir, "clip", 0).unwrap();
        assert_eq!(res.video_chunks, 2);
        assert!(res.audio_path.is_none());
        let ivf = fs::read(&res.ivf_path).unwrap();
        assert_eq!(&ivf[0..4], b"DKIF");
        assert_eq!(&ivf[8..12], b"VP90");
        assert_eq!(u16::from_le_bytes([ivf[12], ivf[13]]), 640);
        assert_eq!(u16::from_le_bytes([ivf[14], ivf[15]]), 360);
        assert_eq!(u32::from_le_bytes([ivf[24], ivf[25], ivf[26], ivf[27]]), 2);
        assert_eq!(u32::from_le_bytes([ivf[32], ivf[33], ivf[34], ivf[35]]), 4);
        assert_eq!(&ivf[44..48], b"\x82abc");
    }

    #[test]
    fn transcode_wav_handles_wav_copy_and_rejects_unknown_format() {
        let work = TempWorkDir::new("transcode-test").unwrap();
        let src = work.path().join("in.wav");
        let dst = work.path().join("nested").join("out.wav");
        fs::write(&src, b"RIFF_TEST_WAV").unwrap();

        transcode_wav_with_ffmpeg(Path::new("nonexistent-ffmpeg"), &src, &dst, "wav").unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"RIFF_TEST_WAV");

        let err = transcode_wav_with_ffmpeg(
            Path::new("nonexistent-ffmpeg"),
            &src,
            &work.path().join("bad.xyz"),
            "xyz",
        )
        .unwrap_err();
        assert!(err.message.contains("unsupported audio format"));
    }

    #[cfg(windows)]
    #[test]
    fn mock_vgmstream_and_ffmpeg_stage_correctly_and_capture_stdout() {
        let work = TempWorkDir::new("mock-tools").unwrap();
        let log_file = work.path().join("calls.log");

        // Mock vgmstream-cli.cmd that logs staged files + args and writes dummy WAVs
        let vg_cmd = work.path().join("vgmstream-cli.cmd");
        let vg_script = format!(
            "@echo off\r\n\
setlocal enabledelayedexpansion\r\n\
echo NOISY_STDOUT_MUST_NOT_LEAK\r\n\
if \"%~1\"==\"-m\" (\r\n\
  echo stream count: 2\r\n\
  exit /b 0\r\n\
)\r\n\
if \"%~1\"==\"-S\" (\r\n\
  set \"OUTPAT=%~4\"\r\n\
  set \"INFILE=%~5\"\r\n\
  for %%F in (\"!INFILE!\") do set \"INDIR=%%~dpF\"\r\n\
  echo BATCH !INFILE! HAS_ACB=!INDIR!bank.acb HAS_AWB=!INDIR!bank.awb>>\"{}\"\r\n\
  if not exist \"!INDIR!bank.acb.hcakey\" exit /b 9\r\n\
  if not exist \"!INDIR!bank.awb.hcakey\" exit /b 9\r\n\
  set \"OUTDIR=!OUTPAT:?n.wav=!\"\r\n\
  echo RIFF>\"!OUTDIR!Cue_Alpha.wav\"\r\n\
  echo RIFF>\"!OUTDIR!Cue_Beta.wav\"\r\n\
  exit /b 0\r\n\
)\r\n\
if \"%~1\"==\"-s\" (\r\n\
  set \"SUB=%~2\"\r\n\
  set \"OUTWAV=%~4\"\r\n\
  set \"INFILE=%~5\"\r\n\
  for %%F in (\"!INFILE!\") do (\r\n\
    set \"INDIR=%%~dpF\"\r\n\
    set \"INNAME=%%~nxF\"\r\n\
  )\r\n\
  set \"AWB_EXISTS=0\"\r\n\
  if exist \"!INDIR!bank.awb\" set \"AWB_EXISTS=1\"\r\n\
  echo SUB !SUB! !INNAME! AWB_EXISTS=!AWB_EXISTS!>>\"{}\"\r\n\
  echo RIFF>\"!OUTWAV!\"\r\n\
  exit /b 0\r\n\
)\r\n\
exit /b 1\r\n",
            log_file.display(),
            log_file.display()
        );
        fs::write(&vg_cmd, vg_script).unwrap();

        // 1. Paired ACB + AWB: stages both + hcakeys and sanitizes reserved cue name CON.wav -> _CON.wav
        let acb_path = work.path().join("bank_src.acb");
        let awb_path = work.path().join("bank_src.awb");
        fs::write(&acb_path, b"@UTF_dummy_acb_header_bytes_00000000").unwrap();
        fs::write(&awb_path, b"AFS2_dummy_awb_bytes").unwrap();

        let paired_out = work.path().join("out_paired");
        let wavs = decode_cri_audio_to_wavs(
            &vg_cmd,
            &acb_path,
            Some(&awb_path),
            &paired_out,
            DEFAULT_HCA_KEYCODE,
        )
        .unwrap();
        assert_eq!(wavs.len(), 2);
        let names: Vec<String> = wavs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"Cue_Alpha.wav".to_string()));
        assert!(names.contains(&"Cue_Beta.wav".to_string()));

        // 2. Memory-AWB ACB (linked_awb_path = None): must stage bank.acb + bank.acb.hcakey, NOT bank.awb!
        let mem_out = work.path().join("out_mem");
        let mem_wavs = decode_cri_audio_to_wavs(
            &vg_cmd,
            &acb_path,
            None,
            &mem_out,
            DEFAULT_HCA_KEYCODE,
        )
        .unwrap();
        assert_eq!(mem_wavs.len(), 2);

        // 3. Standalone AWB: extracts 0001.wav and 0002.wav
        let awb_out = work.path().join("out_awb");
        let awb_wavs = decode_cri_audio_to_wavs(
            &vg_cmd,
            &awb_path,
            None,
            &awb_out,
            DEFAULT_HCA_KEYCODE,
        )
        .unwrap();
        assert_eq!(awb_wavs.len(), 2);
        assert!(awb_out.join("0001.wav").is_file());
        assert!(awb_out.join("0002.wav").is_file());

        let log = fs::read_to_string(&log_file).unwrap();
        assert!(log.contains("SUB 1 bank.acb AWB_EXISTS=0"));
        assert!(log.contains("SUB 2 bank.acb AWB_EXISTS=0"));
        assert!(log.contains("SUB 1 bank.awb AWB_EXISTS=1"));

        // 4. Mock ffmpeg.cmd verifies codec args & remux args
        let ff_log = work.path().join("ffmpeg.log");
        let ff_cmd = work.path().join("ffmpeg.cmd");
        let ff_script = format!(
            "@echo off\r\n\
echo FFMPEG_ARGS=%*>>\"{}\"\r\n\
for %%A in (%*) do set \"LAST=%%~A\"\r\n\
echo ENC>\"%LAST%\"\r\n\
exit /b 0\r\n",
            ff_log.display()
        );
        fs::write(&ff_cmd, ff_script).unwrap();

        let src_wav = awb_out.join("0001.wav");
        transcode_wav_with_ffmpeg(&ff_cmd, &src_wav, &work.path().join("a.opus"), "opus").unwrap();
        transcode_wav_with_ffmpeg(&ff_cmd, &src_wav, &work.path().join("a.ogg"), "vorbis")
            .unwrap();
        transcode_wav_with_ffmpeg(&ff_cmd, &src_wav, &work.path().join("a.flac"), "flac").unwrap();
        transcode_wav_with_ffmpeg(&ff_cmd, &src_wav, &work.path().join("a.mp3"), "mp3").unwrap();

        let dummy_ivf = work.path().join("v.ivf");
        fs::write(&dummy_ivf, b"DKIF").unwrap();
        remux_usm_to_mp4(&ff_cmd, &dummy_ivf, None, &work.path().join("v.mp4")).unwrap();

        let flog = fs::read_to_string(&ff_log).unwrap();
        assert!(flog.contains("-c:a libopus -b:a 96k"));
        assert!(flog.contains("-c:a libvorbis -q:a 5"));
        assert!(flog.contains("-c:a flac"));
        assert!(flog.contains("-c:a libmp3lame -q:a 2"));
        assert!(flog.contains("-c:v copy"));
    }

    #[test]
    fn utf_table_rejects_huge_row_count_dos() {
        let mut raw = vec![0u8; 48];
        raw[0..4].copy_from_slice(b"@UTF");
        raw[4..8].copy_from_slice(&40u32.to_be_bytes());
        // off = 8; rows_offset=24, string_offset=32, data_offset=40, name_offset=0, cols=0, row_width=4, row_count=0xFFFF_FFFF
        raw[10..12].copy_from_slice(&24u16.to_be_bytes());
        raw[12..16].copy_from_slice(&32u32.to_be_bytes());
        raw[16..20].copy_from_slice(&40u32.to_be_bytes());
        raw[26..28].copy_from_slice(&4u16.to_be_bytes());
        raw[28..32].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        let err = UtfTable::parse(&raw).err().expect("must reject huge row_count");
        assert!(err.message.contains("row_count"));
    }
}
