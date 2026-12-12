//! Native Rust batch extraction pipelines replacing `hbrip/simple.py`, `hbrip/media.py`,
//! `hbrip/cli.py:run_all`, `cmd_extract`, and `cmd_media`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use hbr_asset_index::{AssetIndexDb, L1ScanOptions};
use hbr_asset_types::{AssetError, AssetErrorCode, AssetResult, AssetState};
use hbr_catalog::{
    discover_cache_roots_with_options, load_local_assets_list, read_steam_build_id,
    resolve_bundle_sources_with_sound, select_effective_catalog, stable_installation_id,
    write_manifest, Catalog,
};
use hbr_media::mediacat::{category_for_bank, category_for_movie};
use hbr_media::{
    decode_cri_audio_to_wavs, demux_usm_to_ivf_and_audio, find_external_tool, parse_acb_metadata,
    parse_usm_metadata, remux_usm_to_mp4, sniff_magic, transcode_wav_with_ffmpeg, CriKind,
    DEFAULT_HCA_KEYCODE,
};
use hbr_unity_meta::discovery::discover_bundles_with_options;
use md5::{Digest, Md5};
use serde_json::{json, Value};

use crate::ledger::ResumeLedger;
use crate::report::{
    append_skipped_log, truncate_skipped_log, write_full_report, ReportAccumulator,
};
use crate::{canonicalize_strip_verbatim, coarse_bundle_root, next_nonce, AssetCore};

pub const GAME_NOT_FOUND_MESSAGE: &str =
    "hbrip: could not find a Heaven Burns Red install. Looked for HeavenBurnsRed_Data and StreamingAssets\\aa in the folder given and its parent folders.";

#[derive(Debug, Clone)]
pub struct GamePaths {
    pub root: PathBuf,
    pub data_dir: PathBuf,
    pub bundles_dir: PathBuf,
    pub catalog_dir: PathBuf,
    pub sound_dir: PathBuf,
    pub resources_assets: PathBuf,
    pub catalog_hash: Option<String>,
}

impl GamePaths {
    pub fn detect(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        let data_dir = root.join("HeavenBurnsRed_Data");
        let catalog_dir = data_dir.join("StreamingAssets").join("aa");
        let bundles_dir = catalog_dir.join("StandaloneWindows64");
        let sound_dir = data_dir.join("StreamingAssets").join("Sound");
        let resources_assets = data_dir.join("resources.assets");
        let catalog_hash = read_catalog_hash(&catalog_dir);
        Self {
            root,
            data_dir,
            bundles_dir,
            catalog_dir,
            sound_dir,
            resources_assets,
            catalog_hash,
        }
    }
}

/// Read `catalog.hash` (UTF-8 trimmed) or streaming MD5 hex of `catalog.bin` (matching `hbrip/config.py`).
pub fn read_catalog_hash(aa_dir: &Path) -> Option<String> {
    let hash_file = aa_dir.join("catalog.hash");
    if hash_file.is_file() {
        if let Ok(bytes) = fs::read(&hash_file) {
            return Some(String::from_utf8_lossy(&bytes).trim().to_string());
        }
    }
    let cat_bin = aa_dir.join("catalog.bin");
    if cat_bin.is_file() {
        if let Ok(mut fh) = File::open(&cat_bin) {
            let mut hasher = Md5::new();
            let mut buf = vec![0u8; 1 << 20];
            loop {
                match fh.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => hasher.update(&buf[..n]),
                    Err(_) => return None,
                }
            }
            let digest = hasher.finalize();
            let mut hex = String::with_capacity(32);
            for b in digest {
                use std::fmt::Write;
                let _ = write!(&mut hex, "{b:02x}");
            }
            return Some(hex);
        }
    }
    None
}

/// Walk up at most 5 parents (6 directories total) looking for BOTH `HeavenBurnsRed_Data`
/// AND `HeavenBurnsRed_Data/StreamingAssets/aa` (matching `hbrip/simple.py:find_game`).
pub fn find_game_root(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let start = match explicit {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir().map_err(|_| GAME_NOT_FOUND_MESSAGE.to_string())?,
    };
    let start = if start.is_file() {
        start.parent().map(Path::to_path_buf).unwrap_or(start)
    } else {
        start
    };
    let mut cur: Option<&Path> = Some(start.as_path());
    for _ in 0..=5 {
        let Some(dir) = cur else {
            break;
        };
        let data_dir = dir.join("HeavenBurnsRed_Data");
        let aa_dir = data_dir.join("StreamingAssets").join("aa");
        if data_dir.is_dir() && aa_dir.is_dir() {
            return Ok(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    Err(GAME_NOT_FOUND_MESSAGE.to_string())
}

/// Parse IEC byte size strings like `"4G"`, `"512M"`, `"1024K"`, `"2.5G"`, or raw bytes.
pub fn parse_byte_size(s: &str) -> AssetResult<u64> {
    let t = s.trim().to_ascii_uppercase();
    if t.is_empty() {
        return Err(AssetError::invalid_argument("empty byte size"));
    }
    let (num_str, mult) = if let Some(v) = t.strip_suffix('G') {
        (v, (1u64 << 30) as f64)
    } else if let Some(v) = t.strip_suffix('M') {
        (v, (1u64 << 20) as f64)
    } else if let Some(v) = t.strip_suffix('K') {
        (v, (1u64 << 10) as f64)
    } else {
        return t
            .parse::<u64>()
            .map_err(|_| AssetError::invalid_argument(format!("invalid byte size '{s}'")));
    };
    let val: f64 = num_str
        .trim()
        .parse()
        .map_err(|_| AssetError::invalid_argument(format!("invalid byte size '{s}'")))?;
    if !val.is_finite() || val < 0.0 {
        return Err(AssetError::invalid_argument(format!(
            "invalid byte size '{s}'"
        )));
    }
    Ok((val * mult) as u64)
}

pub fn resolve_memory_budget(explicit: Option<u64>) -> u64 {
    explicit.unwrap_or(4u64 * (1 << 30))
}

/// Scale dependency closure bundle cap between 128 and 4096 matching `hbrip/scheduler.py`.
pub fn plan_max_bundles(budget_bytes: u64) -> usize {
    let gb = (budget_bytes as f64) / ((1u64 << 30) as f64);
    let est = (gb * 256.0) as usize;
    est.clamp(128, 4096)
}

/// Preflight check for `vgmstream-cli` and `ffmpeg` matching `hbrip/cli.py:_require_tools`.
pub fn check_media_tools(
    categories: &[&str],
    vgmstream_override: Option<&Path>,
    ffmpeg_override: Option<&Path>,
    encode: bool,
    search_roots: &[PathBuf],
) -> Result<(Option<PathBuf>, Option<PathBuf>), String> {
    let need_audio = categories.contains(&"audio");
    let need_video = categories.contains(&"video");
    let need_ffmpeg = need_video || encode;

    let vg = if need_audio {
        find_external_tool("vgmstream-cli", vgmstream_override, search_roots, Some("vgmstream"))
    } else {
        None
    };
    let ff = if need_ffmpeg {
        find_external_tool("ffmpeg", ffmpeg_override, search_roots, Some("ffmpeg"))
    } else {
        None
    };

    let mut missing = Vec::new();
    if need_audio && vg.is_none() {
        missing.push("vgmstream-cli (audio): place in tools/vgmstream/ or on PATH");
    }
    if need_ffmpeg && ff.is_none() {
        missing.push("ffmpeg (audio encoding / USM video): install it or add it to PATH");
    }
    if !missing.is_empty() {
        return Err(format!(
            "hbrip: missing required external tool(s):\n  - {}",
            missing.join("\n  - ")
        ));
    }
    Ok((vg, ff))
}

#[derive(Debug, Clone)]
pub struct BatchMediaRequest {
    pub sound_dir: PathBuf,
    pub out_dir: PathBuf,
    pub ledger_path: PathBuf,
    pub audio: bool,
    pub video: bool,
    pub audio_format: String,
    pub keycode: u64,
    pub vgmstream: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
    pub workers: Option<usize>,
    pub search_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct BatchMediaSummary {
    pub decoded_banks: usize,
    pub decoded_movies: usize,
    pub failed: usize,
}

fn md5_hex_file(path: &Path) -> AssetResult<String> {
    let mut fh = File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = fh.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn walk_sorted_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn rec(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                rec(&p, out);
            } else if p.is_file() {
                out.push(p);
            }
        }
    }
    rec(root, &mut out);
    out.sort();
    out
}

fn strip_usm_suffixes(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .trim()
        .to_string();
    let mut cur = base;
    loop {
        let low = cur.to_ascii_lowercase();
        let next = if low.ends_with(".usm") {
            Some(cur[..cur.len() - 4].to_string())
        } else if low.ends_with(".bytes") {
            Some(cur[..cur.len() - 6].to_string())
        } else if low.ends_with(".ivf") {
            Some(cur[..cur.len() - 4].to_string())
        } else {
            None
        };
        match next {
            Some(n) if !n.is_empty() => cur = n,
            _ => break,
        }
    }
    if cur.is_empty() {
        "movie".to_string()
    } else {
        cur
    }
}

enum MediaTask {
    Acb {
        acb_path: PathBuf,
        awb_path: PathBuf,
        bank_name: String,
    },
    OrphanAwb {
        awb_path: PathBuf,
        bank_name: String,
    },
    Usm {
        usm_path: PathBuf,
    },
}

impl MediaTask {
    fn ledger_path(&self) -> &Path {
        match self {
            Self::Acb { acb_path, .. } => acb_path,
            Self::OrphanAwb { awb_path, .. } => awb_path,
            Self::Usm { usm_path } => usm_path,
        }
    }

    fn is_audio(&self) -> bool {
        matches!(self, Self::Acb { .. } | Self::OrphanAwb { .. })
    }
}

/// Pure-Rust batch CRIWARE media extraction mirroring `hbrip/media.py:extract_media`.
pub fn extract_media_batch(req: &BatchMediaRequest) -> AssetResult<BatchMediaSummary> {
    let fmt = req.audio_format.trim().to_ascii_lowercase();
    let vg = if req.audio {
        find_external_tool(
            "vgmstream-cli",
            req.vgmstream.as_deref(),
            &req.search_roots,
            Some("vgmstream"),
        )
    } else {
        None
    };
    let ff = if req.video || (req.audio && fmt != "wav") {
        find_external_tool(
            "ffmpeg",
            req.ffmpeg.as_deref(),
            &req.search_roots,
            Some("ffmpeg"),
        )
    } else {
        None
    };

    fs::create_dir_all(&req.out_dir)?;
    let mut ledger = ResumeLedger::open(&req.ledger_path)?;

    let all_files = walk_sorted_files(&req.sound_dir);
    let mut kinds: Vec<(PathBuf, CriKind)> = Vec::with_capacity(all_files.len());
    let mut awb_by_md5: HashMap<String, PathBuf> = HashMap::new();

    for p in all_files {
        let kind = sniff_magic(&p).unwrap_or(CriKind::Unknown);
        if kind == CriKind::Awb {
            if let Ok(md5) = md5_hex_file(&p) {
                awb_by_md5.entry(md5).or_insert_with(|| p.clone());
            }
        }
        kinds.push((p, kind));
    }

    // Pair ACBs with AWBs across ALL files before ledger filtering so orphan AWB
    // classification is invariant across interrupted/resumed runs.
    let mut acb_pairs: HashMap<PathBuf, (String, PathBuf)> = HashMap::new();
    let mut paired_awbs: HashSet<PathBuf> = HashSet::new();
    for (p, kind) in &kinds {
        if *kind == CriKind::Acb {
            if let Ok(bytes) = fs::read(p) {
                if let Ok(meta) = parse_acb_metadata(&bytes) {
                    if let (Some(bname), Some(md5)) = (meta.bank_name, meta.stream_awb_md5) {
                        if !bname.is_empty() {
                            if let Some(awb_p) = awb_by_md5.get(&md5) {
                                paired_awbs.insert(awb_p.clone());
                                acb_pairs.insert(p.clone(), (bname, awb_p.clone()));
                            }
                        }
                    }
                }
            }
        }
    }

    let mut tasks: Vec<MediaTask> = Vec::new();
    for (p, kind) in &kinds {
        if ledger.is_done(p) {
            continue;
        }
        if !req.audio && *kind != CriKind::Usm {
            let _ = ledger.record(p, "done", 0);
            continue;
        }
        match kind {
            CriKind::Acb => {
                if let Some((bank_name, awb_path)) = acb_pairs.get(p) {
                    if vg.is_some() {
                        tasks.push(MediaTask::Acb {
                            acb_path: p.clone(),
                            awb_path: awb_path.clone(),
                            bank_name: bank_name.clone(),
                        });
                    } else {
                        let _ = ledger.record(p, "done", 0);
                    }
                } else {
                    let _ = ledger.record(p, "done", 0);
                }
            }
            CriKind::Awb => {
                if !paired_awbs.contains(p) && vg.is_some() {
                    let bank_name = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("awb")
                        .to_string();
                    tasks.push(MediaTask::OrphanAwb {
                        awb_path: p.clone(),
                        bank_name,
                    });
                } else {
                    let _ = ledger.record(p, "done", 0);
                }
            }
            CriKind::Usm => {
                if req.video && ff.is_some() {
                    tasks.push(MediaTask::Usm {
                        usm_path: p.clone(),
                    });
                } else {
                    let _ = ledger.record(p, "done", 0);
                }
            }
            CriKind::Unknown => {
                let _ = ledger.record(p, "done", 0);
            }
        }
    }

    if tasks.is_empty() {
        return Ok(BatchMediaSummary {
            decoded_banks: 0,
            decoded_movies: 0,
            failed: 0,
        });
    }

    let workers = req
        .workers
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().min(4))
                .unwrap_or(2)
        })
        .clamp(1, tasks.len());

    let next_idx = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<AssetResult<usize>>>> =
        (0..tasks.len()).map(|_| Mutex::new(None)).collect();

    std::thread::scope(|s| {
        for _ in 0..workers {
            let tasks_ref = &tasks;
            let next_ref = &next_idx;
            let res_ref = &results;
            let vg_ref = vg.as_deref();
            let ff_ref = ff.as_deref();
            let out_ref = req.out_dir.as_path();
            let fmt_ref = fmt.as_str();
            let keycode = req.keycode;
            s.spawn(move || loop {
                let i = next_ref.fetch_add(1, Ordering::Relaxed);
                if i >= tasks_ref.len() {
                    break;
                }
                let r = run_single_media_task(
                    &tasks_ref[i],
                    out_ref,
                    fmt_ref,
                    keycode,
                    vg_ref,
                    ff_ref,
                );
                if let Ok(mut slot) = res_ref[i].lock() {
                    *slot = Some(r);
                }
            });
        }
    });

    let mut decoded_banks = 0usize;
    let mut decoded_movies = 0usize;
    let mut failed = 0usize;
    for (task, slot) in tasks.iter().zip(results.into_iter()) {
        let res = slot
            .into_inner()
            .ok()
            .flatten()
            .unwrap_or_else(|| Err(AssetError::internal("media task missing result")));
        match res {
            Ok(n) => {
                ledger.record(task.ledger_path(), "done", n)?;
                if task.is_audio() {
                    if n > 0 {
                        decoded_banks += 1;
                    }
                } else if n > 0 {
                    decoded_movies += 1;
                }
            }
            Err(_) => {
                ledger.record(task.ledger_path(), "failed", 0)?;
                failed += 1;
            }
        }
    }

    Ok(BatchMediaSummary {
        decoded_banks,
        decoded_movies,
        failed,
    })
}

fn run_single_media_task(
    task: &MediaTask,
    out_dir: &Path,
    audio_fmt: &str,
    keycode: u64,
    vgmstream: Option<&Path>,
    ffmpeg: Option<&Path>,
) -> AssetResult<usize> {
    match task {
        MediaTask::Acb {
            acb_path,
            awb_path,
            bank_name,
        } => {
            let vg = vgmstream.ok_or_else(|| {
                AssetError::component_missing("vgmstream-cli", "vgmstream-cli required")
            })?;
            let cat = category_for_bank(bank_name);
            let bank_dir = out_dir.join("Sound").join(cat).join(bank_name);
            let wavs =
                decode_cri_audio_to_wavs(vg, acb_path, Some(awb_path), &bank_dir, keycode)?;
            encode_decoded_wavs(wavs, audio_fmt, ffmpeg)
        }
        MediaTask::OrphanAwb {
            awb_path,
            bank_name,
        } => {
            let vg = vgmstream.ok_or_else(|| {
                AssetError::component_missing("vgmstream-cli", "vgmstream-cli required")
            })?;
            let cat = category_for_bank(bank_name);
            let bank_dir = out_dir.join("Sound").join(cat).join(bank_name);
            let wavs = decode_cri_audio_to_wavs(vg, awb_path, None, &bank_dir, keycode)?;
            encode_decoded_wavs(wavs, audio_fmt, ffmpeg)
        }
        MediaTask::Usm { usm_path } => {
            let ff = ffmpeg
                .ok_or_else(|| AssetError::component_missing("ffmpeg", "ffmpeg required"))?;
            let raw_name = parse_usm_metadata(usm_path)
                .ok()
                .and_then(|m| m.filename)
                .unwrap_or_else(|| "movie".to_string());
            let stem = strip_usm_suffixes(&raw_name);
            let cat = category_for_movie(&stem);
            let movie_dir = out_dir.join("Movie").join(cat);
            fs::create_dir_all(&movie_dir)?;
            let tmp_dir = std::env::temp_dir().join(format!(
                "hbr_usm_batch_{}_{}",
                std::process::id(),
                next_nonce()
            ));
            fs::create_dir_all(&tmp_dir)?;
            let res = (|| -> AssetResult<usize> {
                let demux = demux_usm_to_ivf_and_audio(usm_path, &tmp_dir, &stem, keycode)?;
                let dst_mp4 = movie_dir.join(format!("{stem}.mp4"));
                remux_usm_to_mp4(ff, &demux.ivf_path, demux.audio_path.as_deref(), &dst_mp4)?;
                Ok(1)
            })();
            let _ = fs::remove_dir_all(&tmp_dir);
            res
        }
    }
}

fn encode_decoded_wavs(
    wavs: Vec<PathBuf>,
    audio_fmt: &str,
    ffmpeg: Option<&Path>,
) -> AssetResult<usize> {
    if audio_fmt == "wav" {
        return Ok(wavs.len());
    }
    let ff = ffmpeg.ok_or_else(|| {
        AssetError::component_missing("ffmpeg", "ffmpeg required for audio encoding")
    })?;
    let ext = match audio_fmt {
        "opus" => "opus",
        "vorbis" | "ogg" => "ogg",
        "flac" => "flac",
        other => other,
    };
    let mut count = 0usize;
    for wav in wavs {
        let dst = wav.with_extension(ext);
        transcode_wav_with_ffmpeg(ff, &wav, &dst, audio_fmt)?;
        let _ = fs::remove_file(&wav);
        count += 1;
    }
    Ok(count)
}

#[derive(Debug, Clone)]
pub struct BatchBundleExtractRequest {
    pub targets: Vec<PathBuf>,
    pub index_db_path: PathBuf,
    pub out_dir: PathBuf,
    pub ledger_path: PathBuf,
    pub types: Option<Vec<String>>,
    pub path_glob: Option<String>,
    pub mesh_format: String,
    pub force: bool,
    pub memory_budget_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct BatchBundleExtractSummary {
    pub bundles_done: usize,
    pub bundles_failed: usize,
    pub bundles_skipped_ledger: usize,
    pub accumulator: ReportAccumulator,
}

fn export_fingerprint(req: &BatchBundleExtractRequest, target: &Path, deps: &[PathBuf]) -> AssetResult<String> {
    let mut hash = sha2::Sha256::new();
    hash.update(b"hbrip:export:v1");
    hash.update(json!([req.types, req.path_glob, req.mesh_format]).to_string().as_bytes());
    for path in std::iter::once(target).chain(deps.iter().map(PathBuf::as_path)) {
        let meta = fs::metadata(path)?;
        let mtime = meta.modified()?.duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_nanos();
        let name = path.as_os_str().as_encoded_bytes();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name);
        hash.update(meta.len().to_le_bytes());
        hash.update(mtime.to_le_bytes());
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Extract a list of Unity bundle files into `out_dir` using persistent UnityPy worker,
/// resume ledger, dependency closure, and `_skipped.log`.
pub fn extract_bundles_batch(
    core: &AssetCore,
    req: &BatchBundleExtractRequest,
) -> AssetResult<BatchBundleExtractSummary> {
    fs::create_dir_all(&req.out_dir)?;
    let out_canon = canonicalize_strip_verbatim(&req.out_dir);
    core.worker.add_allowed_root(out_canon.clone());
    core.worker.add_writable_root(out_canon.clone());

    let mut ledger = ResumeLedger::open(&req.ledger_path)?;
    let db = AssetIndexDb::open_ro(&req.index_db_path)?;
    let mut skipped_ledger = 0usize;
    let max_bundles = plan_max_bundles(resolve_memory_budget(req.memory_budget_bytes));
    let mut acc = ReportAccumulator::default();
    let mut bundles_done = 0usize;
    let mut bundles_failed = 0usize;

    let mut fresh = true;
    for target in &req.targets {
        let (mut dep_paths, truncated) = db.resolve_local_bundle_closure(target, max_bundles)?;
        dep_paths.sort();
        let fingerprint = export_fingerprint(req, target, &dep_paths)?;
        if !req.force && !truncated && ledger.export_done(target, &fingerprint, &out_canon) {
            skipped_ledger += 1;
            continue;
        }
        if fresh {
            truncate_skipped_log(&req.out_dir, req.force || !ledger.has_entries()?);
            fresh = false;
        }
        if let Some(root) = coarse_bundle_root(target) {
            core.worker.add_allowed_root(root);
        }
        for dp in &dep_paths {
            if let Some(root) = coarse_bundle_root(dp) {
                core.worker.add_allowed_root(root);
            }
        }
        let dep_strs: Vec<String> = dep_paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        let params = json!({
            "target_bundle": target.to_string_lossy(),
            "dep_bundles": dep_strs,
            "staging_dir": out_canon.to_string_lossy(),
            "types": req.types,
            "path_glob": req.path_glob,
            "mesh_format": req.mesh_format,
            "raw_only": false,
            "allow_raw_fallback": false,
        });

        match core.worker.call("export", params, None, None) {
            Ok(resp) => {
                let nfiles = resp
                    .get("exported_rel_files")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                let mut skip_types: BTreeMap<String, u64> = BTreeMap::new();
                if let Some(obj) = resp.get("skipped_types").and_then(Value::as_object) {
                    for (k, v) in obj {
                        if let Some(c) = v.as_u64() {
                            skip_types.insert(k.clone(), c);
                        }
                    }
                }
                let mut skip_recs: Vec<(String, String, String)> = Vec::new();
                if truncated {
                    skip_recs.push((
                        "(closure)".to_string(),
                        target.to_string_lossy().into_owned(),
                        "dependency closure incomplete (missing file or bundle cap); some hierarchy nodes may be incomplete or land in _unnamed".to_string(),
                    ));
                }
                if let Some(arr) = resp.get("skipped_records").and_then(Value::as_array) {
                    for entry in arr {
                        if let Some(parts) = entry.as_array() {
                            if parts.len() >= 3 {
                                skip_recs.push((
                                    parts[0].as_str().unwrap_or("").to_string(),
                                    parts[1].as_str().unwrap_or("").to_string(),
                                    parts[2].as_str().unwrap_or("").to_string(),
                                ));
                            }
                        }
                    }
                }
                append_skipped_log(&req.out_dir, &skip_recs)?;
                acc.merge_into(&skip_types, u64::from(truncated), nfiles as u64);
                let outputs: Vec<String> = serde_json::from_value(resp["exported_rel_files"].clone())
                    .map_err(|e| AssetError::protocol_mismatch(format!("invalid export manifest: {e}")))?;
                if !skip_recs.is_empty() || resp["skipped_files"].as_array().is_some_and(|v| !v.is_empty())
                    || export_fingerprint(req, target, &dep_paths)? != fingerprint
                {
                    ledger.record(target, "partial", nfiles)?;
                    bundles_failed += 1;
                } else {
                    ledger.record_export(target, &fingerprint, &outputs)?;
                    bundles_done += 1;
                }
            }
            Err(e) => {
                if matches!(
                    e.code,
                    AssetErrorCode::ComponentMissing
                        | AssetErrorCode::ProtocolMismatch
                        | AssetErrorCode::Cancelled
                ) {
                    return Err(e);
                }
                let _ = append_skipped_log(
                    &req.out_dir,
                    &[(
                        "(bundle)".to_string(),
                        target.to_string_lossy().into_owned(),
                        e.message.clone(),
                    )],
                );
                ledger.record(target, "failed", 0)?;
                bundles_failed += 1;
            }
        }
    }

    Ok(BatchBundleExtractSummary {
        bundles_done,
        bundles_failed,
        bundles_skipped_ledger: skipped_ledger,
        accumulator: acc,
    })
}

#[derive(Debug, Clone)]
pub struct RunAllRequest {
    pub game_root: PathBuf,
    pub out_dir: PathBuf,
    pub workers: Option<usize>,
    pub memory_budget_bytes: Option<u64>,
    pub mesh_format: String,
    pub audio_format: String,
    pub search_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct RunAllSummary {
    pub catalog_addresses: Option<usize>,
    pub catalog_bundles: Option<usize>,
    pub decoded_banks: usize,
    pub sound_skipped: bool,
    pub report_path: PathBuf,
}

/// Full extraction pipeline (`unpack` / `hbrip <game> <out>`), mirroring `hbrip/cli.py:run_all`.
pub fn run_all_batch(core: &AssetCore, req: &RunAllRequest) -> AssetResult<RunAllSummary> {
    let gp = GamePaths::detect(&req.game_root);
    let encode = !req.audio_format.eq_ignore_ascii_case("wav");
    if let Err(msg) = check_media_tools(
        &["audio", "video"],
        None,
        None,
        encode,
        &req.search_roots,
    ) {
        return Err(AssetError::component_missing("media-tools", msg));
    }

    let meta_dir = req.out_dir.join(".hbrip");
    fs::create_dir_all(&meta_dir)?;
    let index_db_path = meta_dir.join("asset_index.sqlite");

    let cat_bin = gp.catalog_dir.join("catalog.bin");
    let mut catalog_summary: Option<(usize, usize)> = None;
    let bundles: Vec<PathBuf>;

    if cat_bin.is_file() {
        let state = AssetState::default();
        let roots = discover_cache_roots_with_options(
            Some(&gp.root),
            &[],
            &[],
            None,
            &[],
            true,
            None,
        );
        let build_id = read_steam_build_id(&gp.root);
        let sel = select_effective_catalog(
            Some(&gp.catalog_dir),
            None,
            &state,
            &roots,
            build_id.as_deref(),
        )?;
        let (cat, raw_bytes) = Catalog::read_file(&sel.catalog_path)?;
        let local_list = if gp.resources_assets.is_file() {
            Some(load_local_assets_list(
                Some(&gp.root),
                Some(&gp.resources_assets),
                None,
            ))
        } else {
            None
        };
        let res = resolve_bundle_sources_with_sound(
            &cat,
            Some(&gp.bundles_dir),
            &roots,
            local_list.as_ref(),
            gp.sound_dir.is_dir().then_some(gp.sound_dir.as_path()),
            &sel.channel,
        );
        let inst_id = stable_installation_id(&gp.root);
        let mut db = AssetIndexDb::open_rw(&index_db_path)?;
        let l0 = db.ingest_l0(&cat, &sel, &res, &inst_id, Some(&raw_bytes))?;
        let opts = L1ScanOptions {
            version_id: Some(l0.version_id),
            workers: req.workers.unwrap_or(2).max(1),
            ..Default::default()
        };
        let mut fb = |bundle_path: &Path| -> AssetResult<hbr_unity_meta::BundleScanOutput> {
            if let Some(root) = coarse_bundle_root(bundle_path) {
                core.worker.add_allowed_root(root);
            }
            let val = core.worker.call(
                "scan_bundle",
                json!({ "path": bundle_path.to_string_lossy() }),
                None,
                None,
            )?;
            let scan_val = val.get("scan").cloned().ok_or_else(|| {
                AssetError::protocol_mismatch("worker scan_bundle missing 'scan'")
            })?;
            serde_json::from_value(scan_val).map_err(|e| {
                AssetError::protocol_mismatch(format!("invalid worker scan_bundle payload: {e}"))
            })
        };
        db.scan_l1_pending_advanced(&opts, Some(&mut fb))?;
        drop(db);

        let _ = write_manifest(&cat, &req.out_dir.join("catalog"))?;
        let naddr = cat
            .resources_last_wins()
            .iter()
            .filter(|(k, _)| matches!(k, hbr_catalog::CatalogKey::Str(_)))
            .count();
        catalog_summary = Some((naddr, l0.total_bundles));

        let mut seen = HashSet::new();
        let mut list = Vec::new();
        for rec in res.bundles.values() {
            if let Some(lp) = &rec.local_path {
                let is_sound = rec
                    .relative_path
                    .as_deref()
                    .map(|r| r.starts_with("Sound/") || r.starts_with("persistent/Sound/"))
                    .unwrap_or(false);
                if !is_sound && lp.is_file() && seen.insert(lp.clone()) {
                    list.push(lp.clone());
                }
            }
        }
        bundles = list;
    } else {
        bundles = discover_bundles_with_options(&gp.catalog_dir, &[], true, None);
        let inst_id = stable_installation_id(&gp.root);
        let mut db = AssetIndexDb::open_rw(&index_db_path)?;
        let _ = db.register_standalone_bundles(&inst_id, &bundles, gp.catalog_hash.as_deref())?;
        let opts = L1ScanOptions {
            standalone_only: true,
            workers: req.workers.unwrap_or(2).max(1),
            ..Default::default()
        };
        let mut fb = |bundle_path: &Path| -> AssetResult<hbr_unity_meta::BundleScanOutput> {
            if let Some(root) = coarse_bundle_root(bundle_path) {
                core.worker.add_allowed_root(root);
            }
            let val = core.worker.call(
                "scan_bundle",
                json!({ "path": bundle_path.to_string_lossy() }),
                None,
                None,
            )?;
            let scan_val = val.get("scan").cloned().ok_or_else(|| {
                AssetError::protocol_mismatch("worker scan_bundle missing 'scan'")
            })?;
            serde_json::from_value(scan_val).map_err(|e| {
                AssetError::protocol_mismatch(format!("invalid worker scan_bundle payload: {e}"))
            })
        };
        db.scan_l1_pending_advanced(&opts, Some(&mut fb))?;
    }

    let ext_sum = extract_bundles_batch(
        core,
        &BatchBundleExtractRequest {
            targets: bundles,
            index_db_path,
            out_dir: req.out_dir.join("assets"),
            ledger_path: meta_dir.join("extract.sqlite"),
            types: None,
            path_glob: None,
            mesh_format: req.mesh_format.clone(),
            force: false,
            memory_budget_bytes: req.memory_budget_bytes,
        },
    )?;

    let (decoded_banks, sound_skipped) = if !gp.sound_dir.is_dir() {
        (0, true)
    } else {
        let ms = extract_media_batch(&BatchMediaRequest {
            sound_dir: gp.sound_dir,
            out_dir: req.out_dir.join("media"),
            ledger_path: meta_dir.join("media.sqlite"),
            audio: true,
            video: true,
            audio_format: req.audio_format.clone(),
            keycode: DEFAULT_HCA_KEYCODE,
            vgmstream: None,
            ffmpeg: None,
            workers: req.workers,
            search_roots: req.search_roots.clone(),
        })?;
        (ms.decoded_banks, false)
    };

    let report_path = write_full_report(&req.out_dir, &ext_sum.accumulator, catalog_summary)?;
    Ok(RunAllSummary {
        catalog_addresses: catalog_summary.map(|(a, _)| a),
        catalog_bundles: catalog_summary.map(|(_, b)| b),
        decoded_banks,
        sound_skipped,
        report_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_game_root_walks_up_five_parents_and_checks_both_landmarks() {
        let base = std::env::temp_dir().join(format!("hbr_find_game_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let aa = base
            .join("HeavenBurnsRed_Data")
            .join("StreamingAssets")
            .join("aa");
        fs::create_dir_all(&aa).unwrap();

        let deep5 = base.join("a").join("b").join("c").join("d").join("e");
        fs::create_dir_all(&deep5).unwrap();
        assert_eq!(find_game_root(Some(&deep5)).unwrap(), base);

        let deep6 = deep5.join("f");
        fs::create_dir_all(&deep6).unwrap();
        let err = find_game_root(Some(&deep6)).unwrap_err();
        assert_eq!(err, GAME_NOT_FOUND_MESSAGE);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resume_tracks_dependencies_and_options() {
        let dir = std::env::temp_dir().join(format!("hbr_resume_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        let dep = dir.join("dep");
        fs::write(&target, b"data").unwrap();
        fs::write(&dep, b"dep").unwrap();
        let mut req = BatchBundleExtractRequest {
            targets: vec![target.clone()], index_db_path: dir.join("index"), out_dir: dir.clone(),
            ledger_path: dir.join("ledger"), types: None, path_glob: None, mesh_format: "glb".into(),
            force: false, memory_budget_bytes: None,
        };
        let fingerprint = |r: &BatchBundleExtractRequest| {
            export_fingerprint(r, &target, std::slice::from_ref(&dep)).unwrap()
        };
        let initial = fingerprint(&req);
        assert_ne!(initial, export_fingerprint(&req, &target, &[]).unwrap());
        fs::write(&dep, b"new dep").unwrap();
        let updated = fingerprint(&req);
        assert_ne!(initial, updated);
        req.mesh_format = "obj".into();
        assert_ne!(updated, fingerprint(&req));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_byte_size_handles_iec_suffixes() {
        assert_eq!(parse_byte_size("4G").unwrap(), 4 * (1 << 30));
        assert_eq!(parse_byte_size("512M").unwrap(), 512 * (1 << 20));
        assert_eq!(parse_byte_size("10k").unwrap(), 10 * (1 << 10));
        assert_eq!(parse_byte_size("4096").unwrap(), 4096);
    }
}
