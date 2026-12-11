//! Native Rust implementations of all plain extraction commands (`unpack`, `scripts`,
//! `translation`, `images`, `models`, `text`, `fonts`, `prefabs`, `data`, `audio`, `movies`),
//! `advanced` batch commands (`catalog --out/--resource-locations/--bundle-dependencies/--bundle-sources`,
//! `extract`, `gamedata`, `make-langpack`, `masterbin-schema`, flag-based `index`/`media`),
//! and bare `<game> <out>` full extraction — eliminating all Python CLI delegation.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use hbr_asset_core::batch::{
    check_media_tools, extract_bundles_batch, extract_media_batch, find_game_root,
    parse_byte_size, read_catalog_hash, run_all_batch, BatchBundleExtractRequest,
    BatchMediaRequest, GamePaths, RunAllRequest,
};
use hbr_asset_core::presets::{
    fnmatch_ci, run_preset, PresetRunRequest, SUPPORTED_EXPORTER_TYPES,
};
use hbr_asset_core::{AssetCore, AssetCoreConfig, IndexBuildRequest, OpenCatalogRequest};
use hbr_asset_index::{AssetIndexDb, L1ScanOptions};
use hbr_asset_types::{AssetError, AssetResult, AssetState};
use hbr_catalog::{
    discover_cache_roots_with_options, load_local_assets_list, preflight_refusal,
    read_steam_build_id, read_windows_playerprefs_state, resolve_bundle_sources_with_sound,
    select_effective_catalog, stable_installation_id, write_bundle_dependencies,
    write_bundle_sources_report, write_manifest, write_resource_locations, Catalog, CatalogKey,
    LocalAssetsListResult,
};
use hbr_masterdata::{build_schema_from_dumpcs, write_schema_atomic};
use hbr_media::DEFAULT_HCA_KEYCODE;
use hbr_story_data::{build_langpack, LangpackBuildRequest};
use hbr_unity_backend::UnityWorkerClient;
use hbr_unity_meta::discovery::discover_bundles_with_options;

use crate::{build_core, emit_err, has_flag, storage_from_global, take_opt, GlobalOpts};

pub const PLAIN_COMMANDS: &[&str] = &[
    "unpack",
    "scripts",
    "translation",
    "images",
    "models",
    "text",
    "fonts",
    "prefabs",
    "data",
    "audio",
    "movies",
];

const LEGACY_OVERLAP_FLAGS: &[&str] = &[
    "--aa",
    "--game",
    "--resolve-only",
    "--unity-version",
    "--sound",
    "--ledger",
    "--audio-format",
    "--vgmstream",
    "--ffmpeg",
    "--out",
    "--keycode",
];

pub fn has_legacy_overlap_flags(args: &[String]) -> bool {
    args.iter().any(|a| {
        LEGACY_OVERLAP_FLAGS.iter().any(|f| {
            a == f || a.starts_with(&format!("{f}="))
        }) || a.starts_with("--keycode")
    })
}

pub fn print_advanced_help() {
    println!(
        r#"usage: hbrip advanced <subcommand> [options]

subcommands:
  index             build/update layered L0/L1/media asset index
  extract           selective bundle extraction with resume ledger
  catalog           select effective catalog, ingest L0 index, and emit manifests/projections
  browse            keyset-paginated L0/L1/media query over asset_index.sqlite
  diff              compare two indexed catalog versions (L0 + optional L1)
  gamedata          extract Lua scripts and MasterBin tables via preset
  translation       extract base + localized translation assets via preset
  make-langpack     assemble a cross-build language pack (text, images, fonts)
  masterbin-schema  regenerate the MasterBin schema JSON from an explicit dump.cs
  media             batch decode Sound/ CRIWARE audio/USM (or `info`/`scan`)
  audio             backward-compatible alias for `media`"#
    );
}

fn cli_search_roots(global: &GlobalOpts) -> Vec<PathBuf> {
    let storage = storage_from_global(global);
    let mut roots = vec![storage.components_dir.clone()];
    if let Ok(cwd) = env::current_dir() {
        roots.push(cwd.clone());
        if let Some(p) = cwd.parent() {
            roots.push(p.to_path_buf());
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
            if let Some(p) = dir.parent() {
                roots.push(p.to_path_buf());
            }
        }
    }
    roots
}

fn split_flag_val(args: &[String], i: &mut usize, flag: &str) -> AssetResult<String> {
    let cur = args[*i].as_str();
    let eq_prefix = format!("{flag}=");
    if let Some(v) = cur.strip_prefix(&eq_prefix) {
        return Ok(v.to_string());
    }
    take_opt(args, i, flag)
}

fn matches_flag(arg: &str, flag: &str) -> bool {
    arg == flag || arg.starts_with(&format!("{flag}="))
}

fn parse_optional_size(s: Option<String>) -> AssetResult<Option<u64>> {
    match s {
        Some(v) => Ok(Some(parse_byte_size(&v)?)),
        None => Ok(None),
    }
}

fn build_ephemeral_core(global: &GlobalOpts, out_dir: &Path) -> AssetResult<Arc<AssetCore>> {
    let mut storage = storage_from_global(global);
    let worker_config = UnityWorkerClient::discover(&storage.components_dir, &[]);
    if global.data_dir.is_none() && global.db_path.is_none() {
        storage.temp_dir = out_dir.join(".hbrip").join("tmp");
    }
    AssetCore::new(AssetCoreConfig {
        storage,
        read_only_db: false,
        worker_config,
        ..Default::default()
    })
}

fn print_plain_command_help(cmd: &str) {
    match cmd {
        "unpack" => println!(
            "usage: hbrip unpack [game] out [--format {{opus,vorbis,flac,wav}}] [--mesh {{glb,obj,both}}]\n\n\
             everything: assets, audio, and movies\n\n\
             options:\n  \
             --format {{opus,vorbis,flac,wav}}  audio format (default: opus)\n  \
             --mesh {{glb,obj,both}}            mesh format (default: glb)"
        ),
        "scripts" => println!(
            "usage: hbrip scripts [game] out [--base-lang {{ja,en,zhCN}}] [--schema PATH]\n\n\
             Lua scripts and master data\n\n\
             options:\n  \
             --base-lang {{ja,en,zhCN}}  base language folder (default: ja)\n  \
             --schema PATH               MasterBin schema JSON for this run"
        ),
        "translation" => println!(
            "usage: hbrip translation [game] out [--base-lang {{ja,en,zhCN}}] [--schema PATH] [--roots ROOTS]\n\n\
             localization files, grouped by language\n\n\
             options:\n  \
             --base-lang {{ja,en,zhCN}}  base language folder (default: ja)\n  \
             --schema PATH               MasterBin schema JSON for this run\n  \
             --roots ROOTS               comma-separated subset of lua,master,ui,contents"
        ),
        "audio" => println!(
            "usage: hbrip audio [game] out [--format {{opus,vorbis,flac,wav}}]\n\n\
             cue-named audio, no movies\n\n\
             options:\n  \
             --format {{opus,vorbis,flac,wav}}  audio format (default: opus)"
        ),
        "movies" => println!(
            "usage: hbrip movies [game] out\n\n\
             movies only, no audio"
        ),
        "images" => println!(
            "usage: hbrip images [game] out\n\n\
             textures and sprites as PNG (scans every bundle once first)"
        ),
        "models" => println!(
            "usage: hbrip models [game] out\n\n\
             meshes (scans every bundle once first)"
        ),
        "text" => println!(
            "usage: hbrip text [game] out\n\n\
             every text asset, not just scripts (scans every bundle once first)"
        ),
        "fonts" => println!(
            "usage: hbrip fonts [game] out\n\n\
             fonts (scans every bundle once first)"
        ),
        "prefabs" => println!(
            "usage: hbrip prefabs [game] out\n\n\
             prefab hierarchies with their components (scans every bundle once first)"
        ),
        "data" => println!(
            "usage: hbrip data [game] out\n\n\
             configs and other asset data (scans every bundle once first)"
        ),
        _ => {}
    }
}

/// Dispatch one of the 11 plain commands (`hbrip/simple.py` 1:1).
pub fn run_plain_command(global: &GlobalOpts, cmd: &str, args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_plain_command_help(cmd);
        return ExitCode::SUCCESS;
    }

    let mut positionals: Vec<String> = Vec::new();
    let mut format = "opus".to_string();
    let mut mesh = "glb".to_string();
    let mut base_lang = "ja".to_string();
    let mut schema: Option<String> = None;
    let mut roots: Option<Vec<String>> = None;
    let mut workers: Option<usize> = None;
    let mut memory_budget: Option<String> = None;

    let allow_format = matches!(cmd, "unpack" | "audio");
    let allow_mesh = cmd == "unpack";
    let allow_base_lang = matches!(cmd, "scripts" | "translation");
    let allow_schema = matches!(cmd, "scripts" | "translation");
    let allow_roots = cmd == "translation";

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if matches_flag(a, "--workers") {
            match split_flag_val(args, &mut i, "--workers").and_then(|v| {
                v.parse::<usize>()
                    .map_err(|_| AssetError::invalid_argument("invalid --workers"))
            }) {
                Ok(n) => workers = Some(n),
                Err(e) => return emit_err(&e, global.json),
            }
        } else if matches_flag(a, "--memory-budget") {
            match split_flag_val(args, &mut i, "--memory-budget") {
                Ok(v) => memory_budget = Some(v),
                Err(e) => return emit_err(&e, global.json),
            }
        } else if allow_format && matches_flag(a, "--format") {
            match split_flag_val(args, &mut i, "--format") {
                Ok(v) if matches!(v.as_str(), "opus" | "vorbis" | "flac" | "wav") => format = v,
                Ok(v) => {
                    eprintln!("hbrip {cmd}: invalid --format '{v}' (choose from opus, vorbis, flac, wav)");
                    return ExitCode::from(2);
                }
                Err(e) => return emit_err(&e, global.json),
            }
        } else if allow_mesh && matches_flag(a, "--mesh") {
            match split_flag_val(args, &mut i, "--mesh") {
                Ok(v) if matches!(v.as_str(), "glb" | "obj" | "both") => mesh = v,
                Ok(v) => {
                    eprintln!("hbrip {cmd}: invalid --mesh '{v}' (choose from glb, obj, both)");
                    return ExitCode::from(2);
                }
                Err(e) => return emit_err(&e, global.json),
            }
        } else if allow_base_lang && matches_flag(a, "--base-lang") {
            match split_flag_val(args, &mut i, "--base-lang") {
                Ok(v) if matches!(v.as_str(), "ja" | "en" | "zhCN") => base_lang = v,
                Ok(v) => {
                    eprintln!("hbrip {cmd}: invalid --base-lang '{v}' (choose from ja, en, zhCN)");
                    return ExitCode::from(2);
                }
                Err(e) => return emit_err(&e, global.json),
            }
        } else if allow_schema && matches_flag(a, "--schema") {
            match split_flag_val(args, &mut i, "--schema") {
                Ok(v) => schema = Some(v),
                Err(e) => return emit_err(&e, global.json),
            }
        } else if allow_roots && matches_flag(a, "--roots") {
            match split_flag_val(args, &mut i, "--roots") {
                Ok(v) => {
                    roots = Some(
                        v.split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect(),
                    );
                }
                Err(e) => return emit_err(&e, global.json),
            }
        } else if a.starts_with('-') {
            eprintln!("hbrip {cmd}: unrecognized argument: {a}");
            return ExitCode::from(2);
        } else {
            positionals.push(a.to_string());
        }
        i += 1;
    }

    let (explicit_game, out_str) = match positionals.len() {
        1 => (None, positionals[0].clone()),
        2 => (Some(PathBuf::from(&positionals[0])), positionals[1].clone()),
        0 => {
            eprintln!("hbrip {cmd}: missing output folder");
            return ExitCode::from(2);
        }
        _ => {
            eprintln!("hbrip: give an output folder, or a game folder and an output folder");
            return ExitCode::from(1);
        }
    };

    let game_root = match find_game_root(explicit_game.as_deref()) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let out_dir = PathBuf::from(out_str);
    let budget_bytes = match parse_optional_size(memory_budget) {
        Ok(b) => b,
        Err(e) => return emit_err(&e, global.json),
    };
    let search_roots = cli_search_roots(global);

    match cmd {
        "unpack" => {
            let core = match build_ephemeral_core(global, &out_dir) {
                Ok(c) => c,
                Err(e) => return emit_err(&e, global.json),
            };
            match run_all_batch(
                &core,
                &RunAllRequest {
                    game_root,
                    out_dir,
                    workers,
                    memory_budget_bytes: budget_bytes,
                    mesh_format: mesh,
                    audio_format: format,
                    search_roots,
                },
            ) {
                Ok(s) => {
                    if let (Some(a), Some(b)) = (s.catalog_addresses, s.catalog_bundles) {
                        println!("catalog: {a} addresses, {b} bundles");
                    }
                    if s.sound_skipped {
                        println!("note: sound dir not found; skipping media extraction");
                    } else {
                        println!("decoded {} AWB bank(s)", s.decoded_banks);
                    }
                    println!("report: {}", s.report_path.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{}", e.message);
                    ExitCode::from(1)
                }
            }
        }
        "scripts" | "translation" => {
            let gp = GamePaths::detect(&game_root);
            let preset = if cmd == "scripts" {
                "gamedata"
            } else {
                "translation"
            };
            let core = match build_ephemeral_core(global, &out_dir) {
                Ok(c) => c,
                Err(e) => return emit_err(&e, global.json),
            };
            match run_preset(
                &core,
                &PresetRunRequest {
                    preset: preset.to_string(),
                    aa_dir: gp.catalog_dir,
                    out_dir: out_dir.clone(),
                    base_lang,
                    roots,
                    resolve_only: false,
                    workers,
                    memory_budget_bytes: budget_bytes,
                    unity_version: None,
                    schema_path: schema,
                },
            ) {
                Ok(sum) => {
                    let pdir = out_dir.join(&sum.preset);
                    if let Some(rp) = &sum.report_path {
                        println!(
                            "{}: {} files -> {}  (report: {})",
                            sum.preset,
                            sum.relocated_files,
                            pdir.display(),
                            rp.display()
                        );
                    }
                    if !sum.schema_digest.is_empty() {
                        println!("schema: {}", sum.schema_digest);
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("hbrip: {}", e.message);
                    ExitCode::from(1)
                }
            }
        }
        "audio" | "movies" => {
            let gp = GamePaths::detect(&game_root);
            let is_audio = cmd == "audio";
            let cats: &[&str] = if is_audio { &["audio"] } else { &["video"] };
            let encode = is_audio && !format.eq_ignore_ascii_case("wav");
            if let Err(msg) = check_media_tools(cats, None, None, encode, &search_roots) {
                eprintln!("{msg}");
                return ExitCode::from(1);
            }
            if !gp.sound_dir.is_dir() {
                eprintln!("hbrip: no Sound folder at {}", gp.sound_dir.display());
                return ExitCode::from(1);
            }
            let meta = out_dir.join(".hbrip");
            match extract_media_batch(&BatchMediaRequest {
                sound_dir: gp.sound_dir,
                out_dir: out_dir.join("media"),
                ledger_path: meta.join("media.sqlite"),
                audio: is_audio,
                video: !is_audio,
                audio_format: format,
                keycode: DEFAULT_HCA_KEYCODE,
                vgmstream: None,
                ffmpeg: None,
                workers,
                search_roots,
            }) {
                Ok(sum) => {
                    if is_audio {
                        println!("decoded {} AWB bank(s)", sum.decoded_banks);
                    } else {
                        println!("decoded {} movie(s)", sum.decoded_movies);
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => emit_err(&e, global.json),
            }
        }
        "images" | "models" | "text" | "fonts" | "prefabs" | "data" => {
            let types: Vec<String> = match cmd {
                "images" => vec!["Texture2D".into(), "Sprite".into()],
                "models" => vec!["Mesh".into()],
                "text" => vec!["TextAsset".into()],
                "fonts" => vec!["Font".into()],
                "prefabs" => vec!["GameObject".into()],
                "data" => data_command_types(),
                _ => unreachable!(),
            };
            if types.is_empty() {
                return ExitCode::SUCCESS;
            }
            let gp = GamePaths::detect(&game_root);
            let meta = out_dir.join(".hbrip");
            let index_db_path = meta.join("index.sqlite");
            let ledger_name = format!("extract_{}.sqlite", types.join("+"));
            let ledger_path = meta.join(ledger_name);

            let core = match build_ephemeral_core(global, &out_dir) {
                Ok(c) => c,
                Err(e) => return emit_err(&e, global.json),
            };
            let bundles = discover_bundles_with_options(&gp.catalog_dir, &[], false, None);
            let inst_id = stable_installation_id(&gp.root);
            let scan_res = (|| -> AssetResult<Vec<PathBuf>> {
                let mut db = AssetIndexDb::open_rw(&index_db_path)?;
                let _ = db.register_standalone_bundles(
                    &inst_id,
                    &bundles,
                    gp.catalog_hash.as_deref(),
                )?;
                let opts = L1ScanOptions {
                    standalone_only: true,
                    workers: workers.unwrap_or(2).max(1),
                    ..Default::default()
                };
                let mut fb = worker_scan_fallback(&core);
                let _ = db.scan_l1_pending_advanced(&opts, Some(&mut fb));
                db.local_bundles_for_types_or_glob(Some(&types), None)
            })();
            let targets = match scan_res {
                Ok(t) => t,
                Err(e) => return emit_err(&e, global.json),
            };
            match extract_bundles_batch(
                &core,
                &BatchBundleExtractRequest {
                    targets,
                    index_db_path,
                    out_dir: out_dir.join("assets"),
                    ledger_path,
                    types: Some(types),
                    path_glob: None,
                    mesh_format: "glb".to_string(),
                    force: false,
                    memory_budget_bytes: budget_bytes,
                },
            ) {
                Ok(_) => ExitCode::SUCCESS,
                Err(e) => emit_err(&e, global.json),
            }
        }
        _ => ExitCode::from(2),
    }
}

/// Bare 2-positional legacy invocation: `hbrip <game> <out> [--workers N] [--memory-budget S] [--mesh-format ...] [--audio-format ...]`.
pub fn run_legacy_all_mode(global: &GlobalOpts, args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip <game folder> <output folder> \
             [--workers N] [--memory-budget SIZE] [--mesh-format {{glb,obj,both}}] \
             [--audio-format {{opus,vorbis,flac,wav}}]"
        );
        return ExitCode::SUCCESS;
    }
    let mut positionals: Vec<String> = Vec::new();
    let mut workers: Option<usize> = None;
    let mut memory_budget: Option<String> = None;
    let mut mesh_format = "glb".to_string();
    let mut audio_format = "opus".to_string();

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if matches_flag(a, "--workers") {
            match split_flag_val(args, &mut i, "--workers").and_then(|v| {
                v.parse::<usize>()
                    .map_err(|_| AssetError::invalid_argument("invalid --workers"))
            }) {
                Ok(n) => workers = Some(n),
                Err(e) => return emit_err(&e, global.json),
            }
        } else if matches_flag(a, "--memory-budget") {
            match split_flag_val(args, &mut i, "--memory-budget") {
                Ok(v) => memory_budget = Some(v),
                Err(e) => return emit_err(&e, global.json),
            }
        } else if matches_flag(a, "--mesh-format") {
            match split_flag_val(args, &mut i, "--mesh-format") {
                Ok(v) if matches!(v.as_str(), "glb" | "obj" | "both") => mesh_format = v,
                Ok(v) => {
                    eprintln!("hbrip: invalid --mesh-format '{v}'");
                    return ExitCode::from(2);
                }
                Err(e) => return emit_err(&e, global.json),
            }
        } else if matches_flag(a, "--audio-format") {
            match split_flag_val(args, &mut i, "--audio-format") {
                Ok(v) if matches!(v.as_str(), "opus" | "vorbis" | "flac" | "wav") => {
                    audio_format = v
                }
                Ok(v) => {
                    eprintln!("hbrip: invalid --audio-format '{v}'");
                    return ExitCode::from(2);
                }
                Err(e) => return emit_err(&e, global.json),
            }
        } else if a.starts_with('-') {
            eprintln!("hbrip: unrecognized argument: {a}");
            return ExitCode::from(2);
        } else {
            positionals.push(a.to_string());
        }
        i += 1;
    }

    if positionals.len() != 2 {
        eprintln!("hbrip: expected <game> <out>");
        return ExitCode::from(2);
    }
    let game_root = PathBuf::from(&positionals[0]);
    let out_dir = PathBuf::from(&positionals[1]);
    let budget_bytes = match parse_optional_size(memory_budget) {
        Ok(b) => b,
        Err(e) => return emit_err(&e, global.json),
    };
    let core = match build_ephemeral_core(global, &out_dir) {
        Ok(c) => c,
        Err(e) => return emit_err(&e, global.json),
    };
    match run_all_batch(
        &core,
        &RunAllRequest {
            game_root,
            out_dir,
            workers,
            memory_budget_bytes: budget_bytes,
            mesh_format,
            audio_format,
            search_roots: cli_search_roots(global),
        },
    ) {
        Ok(s) => {
            if let (Some(a), Some(b)) = (s.catalog_addresses, s.catalog_bundles) {
                println!("catalog: {a} addresses, {b} bundles");
            }
            if s.sound_skipped {
                println!("note: sound dir not found; skipping media extraction");
            } else {
                println!("decoded {} AWB bank(s)", s.decoded_banks);
            }
            println!("report: {}", s.report_path.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{}", e.message);
            ExitCode::from(1)
        }
    }
}

/// Native `hbrip catalog --out <dir>` with optional `--bundle-sources`, `--resource-locations`,
/// and `--bundle-dependencies` (exact parity with `hbrip/cli.py:cmd_catalog`).
pub fn cmd_catalog_manifest_mode(args: &[String]) -> ExitCode {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip advanced catalog --out DIR [--game DIR | --aa DIR | --catalog FILE] \
             [--asset-hash HEX] [--asset-version VER] [--channel NAME] \
             [--remote-catalog-dir DIR]... [--cache-dir DIR]... [--fetched-cache-dir DIR] \
             [--no-auto-cache] [--read-playerprefs] [--no-local-list] \
             [--bundle-sources] [--resource-locations] [--bundle-dependencies]"
        );
        return ExitCode::SUCCESS;
    }
    let mut game: Option<PathBuf> = None;
    let mut aa: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut explicit_catalog: Option<PathBuf> = None;
    let mut asset_hash: Option<String> = None;
    let mut asset_version: Option<String> = None;
    let mut channel = "global".to_string();
    let mut remote_catalog_dirs: Vec<PathBuf> = Vec::new();
    let mut cache_dirs: Vec<PathBuf> = Vec::new();
    let mut fetched_cache_dir: Option<PathBuf> = None;
    let mut no_auto_cache = false;
    let mut read_playerprefs = false;
    let mut no_local_list = false;
    let mut bundle_sources = false;
    let mut resource_locations = false;
    let mut bundle_dependencies = false;

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let res = (|| -> AssetResult<()> {
            if matches_flag(a, "--game") {
                game = Some(PathBuf::from(split_flag_val(args, &mut i, "--game")?));
            } else if matches_flag(a, "--aa") {
                aa = Some(PathBuf::from(split_flag_val(args, &mut i, "--aa")?));
            } else if matches_flag(a, "--out") {
                out = Some(PathBuf::from(split_flag_val(args, &mut i, "--out")?));
            } else if matches_flag(a, "--catalog") {
                explicit_catalog = Some(PathBuf::from(split_flag_val(args, &mut i, "--catalog")?));
            } else if matches_flag(a, "--asset-hash") {
                asset_hash = Some(split_flag_val(args, &mut i, "--asset-hash")?);
            } else if matches_flag(a, "--asset-version") {
                asset_version = Some(split_flag_val(args, &mut i, "--asset-version")?);
            } else if matches_flag(a, "--channel") {
                channel = split_flag_val(args, &mut i, "--channel")?;
            } else if matches_flag(a, "--remote-catalog-dir") {
                remote_catalog_dirs.push(PathBuf::from(split_flag_val(
                    args,
                    &mut i,
                    "--remote-catalog-dir",
                )?));
            } else if matches_flag(a, "--cache-dir") {
                cache_dirs.push(PathBuf::from(split_flag_val(args, &mut i, "--cache-dir")?));
            } else if matches_flag(a, "--fetched-cache-dir") {
                fetched_cache_dir = Some(PathBuf::from(split_flag_val(
                    args,
                    &mut i,
                    "--fetched-cache-dir",
                )?));
            } else if a == "--no-auto-cache" {
                no_auto_cache = true;
            } else if a == "--read-playerprefs" {
                read_playerprefs = true;
            } else if a == "--no-local-list" {
                no_local_list = true;
            } else if a == "--bundle-sources" {
                bundle_sources = true;
            } else if a == "--resource-locations" {
                resource_locations = true;
            } else if a == "--bundle-dependencies" {
                bundle_dependencies = true;
            } else {
                return Err(AssetError::invalid_argument(format!(
                    "unknown catalog option: {a}"
                )));
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("hbrip catalog: {}", e.message);
            return ExitCode::from(2);
        }
        i += 1;
    }

    let Some(out_dir) = out else {
        eprintln!("hbrip catalog: --out <dir> is required for manifest/projection output");
        return ExitCode::from(2);
    };

    let mut game_root = game;
    let aa_dir: Option<PathBuf> = if let Some(aa_p) = aa {
        if game_root.is_none() {
            // Infer game_root from .../HeavenBurnsRed_Data/StreamingAssets/aa (matches _infer_game_root)
            if aa_p
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("aa"))
            {
                if let Some(sa) = aa_p.parent().filter(|p| {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("StreamingAssets"))
                }) {
                    if let Some(data) = sa.parent() {
                        if let Some(root) = data.parent() {
                            if data
                                .file_name()
                                .and_then(|s| s.to_str())
                                .is_some_and(|n| n.eq_ignore_ascii_case("HeavenBurnsRed_Data"))
                                || root.join("HeavenBurnsRed_Data").is_dir()
                            {
                                game_root = Some(root.to_path_buf());
                            }
                        }
                    }
                }
            }
        }
        Some(aa_p)
    } else if let Some(gr) = &game_root {
        Some(GamePaths::detect(gr).catalog_dir)
    } else if explicit_catalog.is_some() {
        None
    } else {
        eprintln!(
            "hbrip catalog: pass --aa <aa-dir>, --game <install-dir>, or --catalog <file>"
        );
        return ExitCode::from(1);
    };

    let mut state = AssetState {
        channel,
        local_asset_hash: asset_hash,
        local_asset_version: asset_version,
        ..Default::default()
    };
    if read_playerprefs {
        let pp = read_windows_playerprefs_state(&state.channel);
        if state.local_asset_hash.is_none() {
            state.local_asset_hash = pp.local_asset_hash;
        }
        if state.local_asset_version.is_none() {
            state.local_asset_version = pp.local_asset_version;
        }
        if state.local_unity_version.is_none() {
            state.local_unity_version = pp.local_unity_version;
        }
    }

    let roots = discover_cache_roots_with_options(
        game_root.as_deref().or(aa_dir.as_deref()),
        &cache_dirs,
        &remote_catalog_dirs,
        fetched_cache_dir.as_deref(),
        &[],
        !no_auto_cache,
        None,
    );
    let bid = game_root.as_deref().and_then(read_steam_build_id);
    let selection = match select_effective_catalog(
        aa_dir.as_deref(),
        explicit_catalog.as_deref(),
        &state,
        &roots,
        bid.as_deref(),
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("hbrip catalog: {}", e.message);
            return ExitCode::from(1);
        }
    };

    let (cat, raw_bytes) = match Catalog::read_file(&selection.catalog_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("hbrip catalog: {}", e.message);
            return ExitCode::from(1);
        }
    };

    // Early refusal gate BEFORE creating <out> or writing any files (matching Python CLI contract!)
    if resource_locations || bundle_dependencies {
        if let Some(reason) = preflight_refusal(&cat) {
            eprintln!("hbrip catalog: {reason}");
            return ExitCode::from(1);
        }
    }

    let bundles_dir = aa_dir.as_ref().map(|a| a.join("StandaloneWindows64"));
    let sound_dir = game_root.as_ref().map(|g| GamePaths::detect(g).sound_dir);
    let local_list = if !no_local_list {
        game_root.as_ref().map(|g| {
            let ra = GamePaths::detect(g).resources_assets;
            load_local_assets_list(Some(g), ra.is_file().then_some(ra.as_path()), None)
        })
    } else {
        Some(LocalAssetsListResult {
            error: Some("local_assets_list not supplied".to_string()),
            ..Default::default()
        })
    };

    let resolution = resolve_bundle_sources_with_sound(
        &cat,
        bundles_dir.as_deref(),
        &roots,
        local_list.as_ref(),
        sound_dir.as_deref().filter(|p| p.is_dir()),
        &selection.channel,
    );

    let idx_db_path = out_dir.join(".hbrip").join("asset_index.sqlite");
    if let Some(par) = idx_db_path.parent() {
        if let Err(e) = fs::create_dir_all(par) {
            eprintln!("hbrip catalog: {e}");
            return ExitCode::from(1);
        }
    }
    let inst_anchor = game_root
        .as_deref()
        .or(aa_dir.as_deref())
        .or_else(|| selection.catalog_path.parent())
        .unwrap_or_else(|| Path::new("."));
    let inst_id = stable_installation_id(inst_anchor);
    let l0_summary = match AssetIndexDb::open_rw(&idx_db_path).and_then(|mut db| {
        db.ingest_l0(&cat, &selection, &resolution, &inst_id, Some(&raw_bytes))
    }) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("hbrip catalog: {}", e.message);
            return ExitCode::from(1);
        }
    };

    let cat_out_dir = out_dir.join("catalog");
    let mdir = match write_manifest(&cat, &cat_out_dir) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("hbrip catalog: {}", e.message);
            return ExitCode::from(1);
        }
    };

    let last_wins = cat.resources_last_wins();
    let naddr = last_wins
        .iter()
        .filter(|(k, _)| matches!(k, CatalogKey::Str(_)))
        .count();
    let stale_note = if selection.possibly_stale {
        format!(
            " [possibly_stale: {}]",
            selection.stale_reason.as_deref().unwrap_or("")
        )
    } else {
        String::new()
    };
    println!(
        "catalog ({}{}): {} addresses, {} bundles (v{}) -> {}",
        selection.catalog_source.as_str(),
        stale_note,
        naddr,
        resolution.bundles.len(),
        l0_summary.version_id,
        mdir.display()
    );

    if bundle_sources {
        match write_bundle_sources_report(
            &selection,
            &resolution,
            &cat_out_dir.join("bundle_sources.json"),
        ) {
            Ok(sp) => println!(
                "bundle sources ({}): {:?} discrepancies={} -> {}",
                resolution.routing_mode,
                resolution.counts_by_availability,
                resolution.discrepancies.len(),
                sp.display()
            ),
            Err(e) => {
                eprintln!("hbrip catalog: {}", e.message);
                return ExitCode::from(1);
            }
        }
    }
    if resource_locations {
        match write_resource_locations(&cat, &cat_out_dir.join("resource_locations.json")) {
            Ok(lp) => println!("resource locations: {} keys -> {}", last_wins.len(), lp.display()),
            Err(e) => {
                eprintln!("hbrip catalog: {}", e.message);
                return ExitCode::from(1);
            }
        }
    }
    if bundle_dependencies {
        match write_bundle_dependencies(&cat, &cat_out_dir.join("bundle_dependencies.json")) {
            Ok(dp) => println!("bundle dependencies: {} keys -> {}", last_wins.len(), dp.display()),
            Err(e) => {
                eprintln!("hbrip catalog: {}", e.message);
                return ExitCode::from(1);
            }
        }
    }

    ExitCode::SUCCESS
}

/// Native `hbrip [advanced] masterbin-schema --dump <path> --out <path>`.
pub fn cmd_masterbin_schema(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip advanced masterbin-schema --dump DUMP --out OUT\n\n\
             regenerate the MasterBin schema from an explicit dump.cs"
        );
        return ExitCode::SUCCESS;
    }
    let mut dump: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if matches_flag(a, "--dump") {
            match split_flag_val(args, &mut i, "--dump") {
                Ok(v) => dump = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("hbrip masterbin-schema: {}", e.message);
                    return ExitCode::from(2);
                }
            }
        } else if matches_flag(a, "--out") {
            match split_flag_val(args, &mut i, "--out") {
                Ok(v) => out = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("hbrip masterbin-schema: {}", e.message);
                    return ExitCode::from(2);
                }
            }
        } else {
            eprintln!("hbrip masterbin-schema: unrecognized argument: {a}");
            return ExitCode::from(2);
        }
        i += 1;
    }
    let (Some(dump_p), Some(out_p)) = (dump, out) else {
        eprintln!("hbrip masterbin-schema: --dump and --out are required");
        return ExitCode::from(2);
    };

    let doc = match build_schema_from_dumpcs(&dump_p) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("hbrip masterbin-schema: {}", e.message);
            return ExitCode::from(1);
        }
    };
    let digest = match write_schema_atomic(&doc, &out_p) {
        Ok(dig) => dig,
        Err(e) => {
            eprintln!(
                "hbrip masterbin-schema: cannot write {}: {}",
                out_p.display(),
                e.message
            );
            return ExitCode::from(1);
        }
    };
    println!(
        "wrote {}: {} classes, {} enums, sha256 {digest}",
        out_p.display(),
        doc.classes.len(),
        doc.enums.len()
    );
    ExitCode::SUCCESS
}

/// Native `hbrip [advanced] make-langpack ...`.
pub fn cmd_make_langpack(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip advanced make-langpack --target TARGET --global-dir DIR \
             --source-dir DIR --out DIR [--ref-lang LANG] [--fallback LANG] \
             [--base-lang LANG] [--text-only]"
        );
        return ExitCode::SUCCESS;
    }
    let mut target: Option<String> = None;
    let mut global_dir: Option<PathBuf> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut ref_lang = "ko".to_string();
    let mut fallback: Option<String> = None;
    let mut base_lang = "ja".to_string();
    let mut text_only = false;

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let res = (|| -> AssetResult<()> {
            if matches_flag(a, "--target") {
                target = Some(split_flag_val(args, &mut i, "--target")?);
            } else if matches_flag(a, "--global-dir") {
                global_dir = Some(PathBuf::from(split_flag_val(args, &mut i, "--global-dir")?));
            } else if matches_flag(a, "--source-dir") {
                source_dir = Some(PathBuf::from(split_flag_val(args, &mut i, "--source-dir")?));
            } else if matches_flag(a, "--out") {
                out_dir = Some(PathBuf::from(split_flag_val(args, &mut i, "--out")?));
            } else if matches_flag(a, "--ref-lang") {
                ref_lang = split_flag_val(args, &mut i, "--ref-lang")?;
            } else if matches_flag(a, "--fallback") {
                fallback = Some(split_flag_val(args, &mut i, "--fallback")?);
            } else if matches_flag(a, "--base-lang") {
                base_lang = split_flag_val(args, &mut i, "--base-lang")?;
            } else if a == "--text-only" {
                text_only = true;
            } else {
                return Err(AssetError::invalid_argument(format!(
                    "unrecognized argument: {a}"
                )));
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("hbrip make-langpack: {}", e.message);
            return ExitCode::from(2);
        }
        i += 1;
    }

    let (Some(target), Some(global_root), Some(source_root), Some(out)) =
        (target, global_dir, source_dir, out_dir)
    else {
        eprintln!(
            "hbrip make-langpack: --target, --global-dir, --source-dir, and --out are required"
        );
        return ExitCode::from(2);
    };

    let req = LangpackBuildRequest {
        global_root,
        source_root,
        target,
        out_dir: out,
        ref_lang,
        fallback,
        base_lang,
        do_images: !text_only,
        do_fonts: !text_only,
    };
    match build_langpack(&req) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hbrip make-langpack: {}", e.message);
            ExitCode::from(1)
        }
    }
}

/// Native `hbrip [advanced] gamedata|translation` flag-based preset command.
pub fn cmd_preset_flags(global: &GlobalOpts, preset: &str, args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        let extra = if preset == "translation" {
            " [--roots ROOTS]"
        } else {
            ""
        };
        println!(
            "usage: hbrip advanced {preset} (--game DIR | --aa DIR) --out DIR \
             [--base-lang LANG] [--resolve-only] [--workers N] [--memory-budget SIZE] \
             [--unity-version VER] [--schema PATH]{extra}"
        );
        return ExitCode::SUCCESS;
    }
    let mut game: Option<PathBuf> = None;
    let mut aa: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut base_lang = "ja".to_string();
    let mut resolve_only = false;
    let mut workers: Option<usize> = None;
    let mut memory_budget: Option<String> = None;
    let mut unity_version: Option<String> = None;
    let mut schema: Option<String> = None;
    let mut roots: Option<Vec<String>> = None;

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let res = (|| -> AssetResult<()> {
            if matches_flag(a, "--game") {
                game = Some(PathBuf::from(split_flag_val(args, &mut i, "--game")?));
            } else if matches_flag(a, "--aa") {
                aa = Some(PathBuf::from(split_flag_val(args, &mut i, "--aa")?));
            } else if matches_flag(a, "--out") {
                out = Some(PathBuf::from(split_flag_val(args, &mut i, "--out")?));
            } else if matches_flag(a, "--base-lang") {
                base_lang = split_flag_val(args, &mut i, "--base-lang")?;
            } else if a == "--resolve-only" {
                resolve_only = true;
            } else if matches_flag(a, "--workers") {
                workers = Some(
                    split_flag_val(args, &mut i, "--workers")?
                        .parse()
                        .map_err(|_| AssetError::invalid_argument("invalid --workers"))?,
                );
            } else if matches_flag(a, "--memory-budget") {
                memory_budget = Some(split_flag_val(args, &mut i, "--memory-budget")?);
            } else if matches_flag(a, "--unity-version") {
                unity_version = Some(split_flag_val(args, &mut i, "--unity-version")?);
            } else if matches_flag(a, "--schema") {
                schema = Some(split_flag_val(args, &mut i, "--schema")?);
            } else if preset == "translation" && matches_flag(a, "--roots") {
                let v = split_flag_val(args, &mut i, "--roots")?;
                roots = Some(
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                );
            } else {
                return Err(AssetError::invalid_argument(format!(
                    "unrecognized argument: {a}"
                )));
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("hbrip {preset}: {}", e.message);
            return ExitCode::from(2);
        }
        i += 1;
    }

    let Some(out_dir) = out else {
        eprintln!("hbrip {preset}: --out is required");
        return ExitCode::from(2);
    };
    let aa_dir = if let Some(a) = aa {
        a
    } else if let Some(g) = game {
        GamePaths::detect(g).catalog_dir
    } else {
        eprintln!("pass --aa <aa-dir> or --game <install-dir>");
        return ExitCode::from(1);
    };
    let budget_bytes = match parse_optional_size(memory_budget) {
        Ok(b) => b,
        Err(e) => return emit_err(&e, global.json),
    };
    let core = match build_ephemeral_core(global, &out_dir) {
        Ok(c) => c,
        Err(e) => return emit_err(&e, global.json),
    };
    match run_preset(
        &core,
        &PresetRunRequest {
            preset: preset.to_string(),
            aa_dir,
            out_dir: out_dir.clone(),
            base_lang,
            roots,
            resolve_only,
            workers,
            memory_budget_bytes: budget_bytes,
            unity_version,
            schema_path: schema,
        },
    ) {
        Ok(sum) => {
            let pdir = out_dir.join(&sum.preset);
            if resolve_only {
                println!(
                    "{}: {} assets in {} bundles -> {}",
                    sum.preset,
                    sum.assets,
                    sum.bundles,
                    sum.bundles_manifest_path.display()
                );
            } else if let Some(rp) = &sum.report_path {
                println!(
                    "{}: {} files -> {}  (report: {})",
                    sum.preset,
                    sum.relocated_files,
                    pdir.display(),
                    rp.display()
                );
                if !sum.schema_digest.is_empty() {
                    println!("schema: {}", sum.schema_digest);
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("hbrip: {}", e.message);
            ExitCode::from(1)
        }
    }
}

/// Native `hbrip [advanced] media|audio --sound DIR --out DIR --ledger FILE ...`.
pub fn cmd_media_batch_flags(global: &GlobalOpts, args: &[String]) -> ExitCode {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip advanced media --sound DIR --out DIR --ledger FILE \
             [--keycode N] [--vgmstream PATH] [--ffmpeg PATH] \
             [--audio-format {{opus,vorbis,flac,wav}}] [--workers N] [--memory-budget SIZE]"
        );
        return ExitCode::SUCCESS;
    }
    let mut sound: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut ledger: Option<PathBuf> = None;
    let mut keycode: u64 = DEFAULT_HCA_KEYCODE;
    let mut vgmstream: Option<PathBuf> = None;
    let mut ffmpeg: Option<PathBuf> = None;
    let mut audio_format = "opus".to_string();
    let mut workers: Option<usize> = None;

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let res = (|| -> AssetResult<()> {
            if matches_flag(a, "--sound") {
                sound = Some(PathBuf::from(split_flag_val(args, &mut i, "--sound")?));
            } else if matches_flag(a, "--out") {
                out = Some(PathBuf::from(split_flag_val(args, &mut i, "--out")?));
            } else if matches_flag(a, "--ledger") {
                ledger = Some(PathBuf::from(split_flag_val(args, &mut i, "--ledger")?));
            } else if matches_flag(a, "--keycode") {
                keycode = split_flag_val(args, &mut i, "--keycode")?
                    .parse()
                    .map_err(|_| AssetError::invalid_argument("invalid --keycode"))?;
            } else if matches_flag(a, "--vgmstream") {
                vgmstream = Some(PathBuf::from(split_flag_val(args, &mut i, "--vgmstream")?));
            } else if matches_flag(a, "--ffmpeg") {
                ffmpeg = Some(PathBuf::from(split_flag_val(args, &mut i, "--ffmpeg")?));
            } else if matches_flag(a, "--audio-format") {
                let v = split_flag_val(args, &mut i, "--audio-format")?;
                if !matches!(v.as_str(), "opus" | "vorbis" | "flac" | "wav") {
                    return Err(AssetError::invalid_argument(format!(
                        "invalid --audio-format '{v}'"
                    )));
                }
                audio_format = v;
            } else if matches_flag(a, "--workers") {
                let n: usize = split_flag_val(args, &mut i, "--workers")?
                    .parse()
                    .map_err(|_| AssetError::invalid_argument("invalid --workers"))?;
                if n == 0 {
                    return Err(AssetError::invalid_argument("--workers must be >= 1"));
                }
                workers = Some(n);
            } else if matches_flag(a, "--memory-budget") {
                let raw = split_flag_val(args, &mut i, "--memory-budget")?;
                let _ = parse_optional_size(Some(raw))?;
            } else {
                return Err(AssetError::invalid_argument(format!(
                    "unrecognized argument: {a}"
                )));
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("hbrip media: {}", e.message);
            return ExitCode::from(2);
        }
        i += 1;
    }

    let (Some(sound_dir), Some(out_dir), Some(ledger_path)) = (sound, out, ledger) else {
        eprintln!("hbrip media: --sound, --out, and --ledger are required");
        return ExitCode::from(2);
    };

    let search_roots = cli_search_roots(global);
    let encode = !audio_format.eq_ignore_ascii_case("wav");
    if let Err(msg) = check_media_tools(
        &["audio", "video"],
        vgmstream.as_deref(),
        ffmpeg.as_deref(),
        encode,
        &search_roots,
    ) {
        eprintln!("{msg}");
        return ExitCode::from(1);
    }

    match extract_media_batch(&BatchMediaRequest {
        sound_dir,
        out_dir,
        ledger_path,
        audio: true,
        video: true,
        audio_format,
        keycode,
        vgmstream,
        ffmpeg,
        workers,
        search_roots,
    }) {
        Ok(sum) => {
            println!("decoded {} AWB bank(s)", sum.decoded_banks);
            ExitCode::SUCCESS
        }
        Err(e) => emit_err(&e, global.json),
    }
}

/// Native `hbrip [advanced] extract --bundles DIR --db FILE --out DIR --ledger FILE ...`.
pub fn cmd_extract_flags(global: &GlobalOpts, args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip advanced extract --bundles DIR --db FILE --out DIR --ledger FILE \
             [--types CSV] [--path GLOB] [--bundle NAME] [--address KEY]... \
             [--address-glob GLOB] [--label L]... [--workers N] [--memory-budget SIZE] \
             [--force] [--mesh-format {{glb,obj,both}}]"
        );
        return ExitCode::SUCCESS;
    }
    let mut bundles_dir: Option<PathBuf> = None;
    let mut db_path: Option<PathBuf> = global.db_path.clone();
    let mut out_dir: Option<PathBuf> = None;
    let mut ledger_path: Option<PathBuf> = None;
    let mut types: Option<Vec<String>> = None;
    let mut path_glob: Option<String> = None;
    let mut bundle_filter: Option<String> = None;
    let mut addresses: Vec<String> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut address_glob: Option<String> = None;
    let mut memory_budget: Option<String> = None;
    let mut force = false;
    let mut mesh_format = "glb".to_string();

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let res = (|| -> AssetResult<()> {
            if matches_flag(a, "--bundles") {
                bundles_dir = Some(PathBuf::from(split_flag_val(args, &mut i, "--bundles")?));
            } else if matches_flag(a, "--db") {
                db_path = Some(PathBuf::from(split_flag_val(args, &mut i, "--db")?));
            } else if matches_flag(a, "--out") {
                out_dir = Some(PathBuf::from(split_flag_val(args, &mut i, "--out")?));
            } else if matches_flag(a, "--ledger") {
                ledger_path = Some(PathBuf::from(split_flag_val(args, &mut i, "--ledger")?));
            } else if matches_flag(a, "--types") {
                let v = split_flag_val(args, &mut i, "--types")?;
                types = Some(
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                );
            } else if matches_flag(a, "--path") {
                path_glob = Some(split_flag_val(args, &mut i, "--path")?);
            } else if matches_flag(a, "--bundle") {
                bundle_filter = Some(split_flag_val(args, &mut i, "--bundle")?);
            } else if matches_flag(a, "--address") {
                addresses.push(split_flag_val(args, &mut i, "--address")?);
            } else if matches_flag(a, "--label") {
                labels.push(split_flag_val(args, &mut i, "--label")?);
            } else if matches_flag(a, "--address-glob") {
                address_glob = Some(split_flag_val(args, &mut i, "--address-glob")?);
            } else if matches_flag(a, "--workers") {
                let n: usize = split_flag_val(args, &mut i, "--workers")?
                    .parse()
                    .map_err(|_| AssetError::invalid_argument("invalid --workers"))?;
                if n == 0 {
                    return Err(AssetError::invalid_argument("--workers must be >= 1"));
                }
            } else if matches_flag(a, "--memory-budget") {
                memory_budget = Some(split_flag_val(args, &mut i, "--memory-budget")?);
            } else if a == "--force" {
                force = true;
            } else if matches_flag(a, "--mesh-format") {
                let v = split_flag_val(args, &mut i, "--mesh-format")?;
                if !matches!(v.as_str(), "glb" | "obj" | "both") {
                    return Err(AssetError::invalid_argument(format!(
                        "invalid --mesh-format '{v}'"
                    )));
                }
                mesh_format = v;
            } else {
                return Err(AssetError::invalid_argument(format!(
                    "unrecognized argument: {a}"
                )));
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("hbrip extract: {}", e.message);
            return ExitCode::from(2);
        }
        i += 1;
    }

    let (Some(bundles_dir), Some(db_path), Some(out_dir), Some(ledger_path)) =
        (bundles_dir, db_path, out_dir, ledger_path)
    else {
        eprintln!("hbrip extract: --bundles, --db, --out, and --ledger are required");
        return ExitCode::from(2);
    };
    let budget_bytes = match parse_optional_size(memory_budget) {
        Ok(b) => b,
        Err(e) => return emit_err(&e, global.json),
    };

    let targets_res = (|| -> AssetResult<Vec<PathBuf>> {
        let db = AssetIndexDb::open_ro(&db_path)?;
        if !addresses.is_empty() || !labels.is_empty() || address_glob.is_some() {
            if db.latest_version_id()?.is_none() {
                return Err(AssetError::index_incomplete(
                    "hbrip extract --address/--address-glob/--label requires L0 catalog data in --db (run 'hbrip catalog' or 'hbrip index --game' first)",
                ));
            }
            let mut keys = addresses;
            keys.extend(labels);
            let k_opt = (!keys.is_empty()).then_some(keys.as_slice());
            return db.local_bundles_for_addresses(k_opt, address_glob.as_deref());
        }
        if let Some(bf) = &bundle_filter {
            let all = discover_bundles_with_options(&bundles_dir, &[], false, None);
            let pat = bf.replace('\\', "/").to_ascii_lowercase();
            return Ok(all
                .into_iter()
                .filter(|p| {
                    let fname = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    let full = p.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
                    fname == pat || fnmatch_ci(&pat, &fname) || fnmatch_ci(&pat, &full)
                })
                .collect());
        }
        if types.is_some() || path_glob.is_some() {
            return db.local_bundles_for_types_or_glob(types.as_deref(), path_glob.as_deref());
        }
        Ok(discover_bundles_with_options(&bundles_dir, &[], false, None))
    })();

    let targets = match targets_res {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{}", e.message);
            return ExitCode::from(1);
        }
    };

    let core = match build_ephemeral_core(global, &out_dir) {
        Ok(c) => c,
        Err(e) => return emit_err(&e, global.json),
    };
    match extract_bundles_batch(
        &core,
        &BatchBundleExtractRequest {
            targets,
            index_db_path: db_path,
            out_dir,
            ledger_path,
            types,
            path_glob,
            mesh_format,
            force,
            memory_budget_bytes: budget_bytes,
        },
    ) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => emit_err(&e, global.json),
    }
}

/// Native flag-based `hbrip [advanced] index --db FILE [--bundles DIR | --game DIR | --aa DIR] ...`.
pub fn cmd_index_flags(global: &GlobalOpts, args: &[String]) -> ExitCode {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip advanced index --db FILE [--bundles DIR | --game DIR | --aa DIR | --catalog FILE] \
             [--mode background|balanced|performance] [--on-demand FILE]... [--limit N] \
             [--l0-only] [--media] [--status] [--gc] [--workers N] [--json]"
        );
        return ExitCode::SUCCESS;
    }

    let mut db_path = global.db_path.clone();
    let mut json_out = global.json;
    let mut bundles_dir: Option<PathBuf> = None;
    let mut game_root: Option<String> = None;
    let mut aa_dir: Option<String> = None;
    let mut explicit_catalog: Option<String> = None;
    let mut asset_hash: Option<String> = None;
    let mut asset_version: Option<String> = None;
    let mut channel = "global".to_string();
    let mut remote_catalog_dirs: Vec<String> = Vec::new();
    let mut cache_dirs: Vec<String> = Vec::new();
    let mut fetched_cache_dir: Option<String> = None;
    let mut no_auto_cache = false;
    let mut read_playerprefs = false;
    let mut no_local_list = false;
    let mut mode: Option<String> = None;
    let mut on_demand: Vec<String> = Vec::new();
    let mut limit: Option<usize> = None;
    let mut l0_only = false;
    let mut index_media = false;
    let mut status_only = false;
    let mut do_gc = false;
    let mut workers: Option<usize> = None;

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let res = (|| -> AssetResult<()> {
            if matches_flag(a, "--db") {
                db_path = Some(PathBuf::from(split_flag_val(args, &mut i, "--db")?));
            } else if a == "--json" {
                json_out = true;
            } else if matches_flag(a, "--bundles") {
                bundles_dir = Some(PathBuf::from(split_flag_val(args, &mut i, "--bundles")?));
            } else if matches_flag(a, "--game") {
                game_root = Some(split_flag_val(args, &mut i, "--game")?);
            } else if matches_flag(a, "--aa") {
                aa_dir = Some(split_flag_val(args, &mut i, "--aa")?);
            } else if matches_flag(a, "--catalog") {
                explicit_catalog = Some(split_flag_val(args, &mut i, "--catalog")?);
            } else if matches_flag(a, "--asset-hash") {
                asset_hash = Some(split_flag_val(args, &mut i, "--asset-hash")?);
            } else if matches_flag(a, "--asset-version") {
                asset_version = Some(split_flag_val(args, &mut i, "--asset-version")?);
            } else if matches_flag(a, "--channel") {
                channel = split_flag_val(args, &mut i, "--channel")?;
            } else if matches_flag(a, "--remote-catalog-dir") {
                remote_catalog_dirs.push(split_flag_val(args, &mut i, "--remote-catalog-dir")?);
            } else if matches_flag(a, "--cache-dir") {
                cache_dirs.push(split_flag_val(args, &mut i, "--cache-dir")?);
            } else if matches_flag(a, "--fetched-cache-dir") {
                fetched_cache_dir = Some(split_flag_val(args, &mut i, "--fetched-cache-dir")?);
            } else if a == "--no-auto-cache" {
                no_auto_cache = true;
            } else if a == "--read-playerprefs" {
                read_playerprefs = true;
            } else if a == "--no-local-list" {
                no_local_list = true;
            } else if matches_flag(a, "--mode") {
                let v = split_flag_val(args, &mut i, "--mode")?;
                if !matches!(v.as_str(), "background" | "balanced" | "performance") {
                    return Err(AssetError::invalid_argument(format!(
                        "invalid --mode '{v}' (expected background|balanced|performance)"
                    )));
                }
                mode = Some(v);
            } else if matches_flag(a, "--backend") {
                let v = split_flag_val(args, &mut i, "--backend")?;
                if !matches!(v.as_str(), "auto" | "rust" | "unitypy") {
                    return Err(AssetError::invalid_argument(format!(
                        "invalid --backend '{v}' (expected auto|rust|unitypy)"
                    )));
                }
            } else if matches_flag(a, "--on-demand") {
                on_demand.push(split_flag_val(args, &mut i, "--on-demand")?);
            } else if matches_flag(a, "--limit") {
                limit = Some(
                    split_flag_val(args, &mut i, "--limit")?
                        .parse()
                        .map_err(|_| AssetError::invalid_argument("invalid --limit"))?,
                );
            } else if a == "--l0-only" {
                l0_only = true;
            } else if a == "--media" {
                index_media = true;
            } else if a == "--status" {
                status_only = true;
            } else if a == "--gc" {
                do_gc = true;
            } else if matches_flag(a, "--workers") {
                let n: usize = split_flag_val(args, &mut i, "--workers")?
                    .parse()
                    .map_err(|_| AssetError::invalid_argument("invalid --workers"))?;
                if n == 0 {
                    return Err(AssetError::invalid_argument("--workers must be >= 1"));
                }
                workers = Some(n);
            } else if matches_flag(a, "--memory-budget") {
                let raw = split_flag_val(args, &mut i, "--memory-budget")?;
                let _ = parse_optional_size(Some(raw))?;
            } else {
                return Err(AssetError::invalid_argument(format!(
                    "unknown index option: {a}"
                )));
            }
            Ok(())
        })();
        if let Err(e) = res {
            return emit_err(&e, json_out);
        }
        i += 1;
    }

    let eff_global = GlobalOpts {
        db_path: db_path.clone(),
        json: json_out,
        read_only: status_only && !do_gc,
        ..global.clone()
    };

    if status_only {
        let core = match build_core(&eff_global) {
            Ok(c) => c,
            Err(e) => return emit_err(&e, json_out),
        };
        match core.index_status_for_version(None) {
            Ok(st) => {
                if json_out {
                    println!("{}", serde_json::to_string_pretty(&st).unwrap());
                } else {
                    println!(
                        "schema=v{} version={:?} addresses={} bundles={} objects={} media={} errors={}",
                        st.schema_version,
                        st.version_id,
                        st.address_count,
                        st.bundle_count,
                        st.object_count,
                        st.media_file_count,
                        st.error_count
                    );
                }
                return ExitCode::SUCCESS;
            }
            Err(e) => return emit_err(&e, json_out),
        }
    }

    if do_gc {
        let core = match build_core(&eff_global) {
            Ok(c) => c,
            Err(e) => return emit_err(&e, json_out),
        };
        let gc_res = (|| -> AssetResult<_> {
            let removed = core.gc_unreachable()?;
            let vacuumed = core.vacuum_if_safe(0)?;
            let space = core.space_stats()?;
            Ok((removed, vacuumed, space))
        })();
        match gc_res {
            Ok((removed, vacuumed, space)) => {
                if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "gc_removed_bundles": removed,
                            "vacuumed": vacuumed,
                            "space": space,
                        }))
                        .unwrap()
                    );
                } else {
                    println!(
                        "gc removed {removed} unreachable bundle(s) (vacuumed={vacuumed}, size={} bytes)",
                        space.total_bytes
                    );
                }
                return ExitCode::SUCCESS;
            }
            Err(e) => return emit_err(&e, json_out),
        }
    }

    if let Some(bdir) = bundles_dir {
        let Some(dbp) = db_path else {
            eprintln!("hbrip index --bundles requires --db <sqlite>");
            return ExitCode::from(2);
        };
        let bundles = discover_bundles_with_options(&bdir, &[], false, None);
        let inst_id = stable_installation_id(&bdir);
        let cat_hash = read_catalog_hash(&bdir)
            .or_else(|| bdir.parent().and_then(read_catalog_hash));
        let core = match build_core(&eff_global) {
            Ok(c) => c,
            Err(e) => return emit_err(&e, json_out),
        };
        let res = (|| -> AssetResult<_> {
            let mut db = AssetIndexDb::open_rw(&dbp)?;
            let _ = db.register_standalone_bundles(&inst_id, &bundles, cat_hash.as_deref())?;
            let opts = L1ScanOptions {
                standalone_only: true,
                limit,
                workers: workers.unwrap_or(2).max(1),
                ..Default::default()
            };
            let mut fb = worker_scan_fallback(&core);
            db.scan_l1_pending_advanced(&opts, Some(&mut fb))
        })();
        return match res {
            Ok(sum) => {
                if json_out {
                    println!("{}", serde_json::to_string_pretty(&sum).unwrap());
                } else {
                    println!(
                        "indexed {} bundle(s) (failed={}, unsupported={})",
                        sum.scanned, sum.failed, sum.unsupported
                    );
                }
                ExitCode::SUCCESS
            }
            Err(e) => emit_err(&e, json_out),
        };
    }

    let has_catalog_source =
        game_root.is_some() || aa_dir.is_some() || explicit_catalog.is_some();
    if !has_catalog_source && on_demand.is_empty() && limit.is_none() && mode.is_none() {
        eprintln!(
            "hbrip index: pass --bundles <dir>, --game <dir>, --aa <dir>, --status, or --gc"
        );
        return ExitCode::from(2);
    }

    let core = match build_core(&eff_global) {
        Ok(c) => c,
        Err(e) => return emit_err(&e, json_out),
    };
    let mut vid = None;
    let mut open_doc: Option<serde_json::Value> = None;
    if has_catalog_source {
        let open_req = OpenCatalogRequest {
            game_root,
            aa_dir,
            explicit_catalog,
            asset_state: AssetState {
                channel,
                local_asset_hash: asset_hash,
                local_asset_version: asset_version,
                ..Default::default()
            },
            read_playerprefs,
            remote_catalog_dirs,
            unity_cache_dirs: cache_dirs,
            persistent_sound_dirs: Vec::new(),
            fetched_cache_dir,
            auto_detect_windows_cache: !no_auto_cache,
            locallow_override: None,
            load_local_list: !no_local_list,
            index_media,
        };
        match core.open_catalog(&open_req) {
            Ok(o) => {
                vid = Some(o.l0.version_id);
                if l0_only {
                    if json_out {
                        println!("{}", serde_json::to_string_pretty(&o).unwrap());
                    } else {
                        println!(
                            "L0 indexed v{}: {} addresses, {} bundles",
                            o.l0.version_id, o.l0.addresses_count, o.l0.total_bundles
                        );
                    }
                    return ExitCode::SUCCESS;
                }
                open_doc = serde_json::to_value(&o).ok();
            }
            Err(e) => return emit_err(&e, json_out),
        }
    }

    if l0_only {
        eprintln!(
            "hbrip index --l0-only: pass --game <dir>, --aa <dir>, or --catalog <file>"
        );
        return ExitCode::from(2);
    }

    let build_req = IndexBuildRequest {
        version_id: vid,
        bundle_files: on_demand,
        limit,
        mode,
        workers,
        ..Default::default()
    };
    match core.build_index_sync(&build_req, None) {
        Ok(sum) => {
            if json_out {
                if let Some(mut doc) = open_doc {
                    if let Some(obj) = doc.as_object_mut() {
                        obj.insert(
                            "l1".to_string(),
                            serde_json::to_value(&sum).unwrap_or(serde_json::Value::Null),
                        );
                    }
                    println!("{}", serde_json::to_string_pretty(&doc).unwrap());
                } else {
                    println!("{}", serde_json::to_string_pretty(&sum).unwrap());
                }
            } else {
                println!(
                    "L1 scan: scanned={} failed={} unsupported={} pending_remaining={}",
                    sum.scanned, sum.failed, sum.unsupported, sum.pending_remaining
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => emit_err(&e, json_out),
    }
}

fn worker_scan_fallback<'a>(
    core: &'a AssetCore,
) -> impl FnMut(&Path) -> AssetResult<hbr_unity_meta::BundleScanOutput> + 'a {
    move |bundle_path: &Path| core.scan_bundle_via_worker(bundle_path)
}

/// Detect if `hbrip catalog ...` should use manifest/projection mode (`--out` or opt-in flags).
pub fn is_catalog_manifest_mode(args: &[String]) -> bool {
    has_flag(args, "--out")
        || has_flag(args, "--resource-locations")
        || has_flag(args, "--bundle-dependencies")
        || has_flag(args, "--bundle-sources")
}

fn first_non_global_token(args: &[String]) -> Option<&str> {
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--data-dir" || a == "--db" {
            i += 2;
            continue;
        }
        if a.starts_with("--data-dir=")
            || a.starts_with("--db=")
            || a == "--json"
            || a == "--read-only"
        {
            i += 1;
            continue;
        }
        return Some(a);
    }
    None
}

/// Detect if `hbrip index ...` uses legacy flag mode instead of `status|build|gc|vacuum`.
pub fn is_index_flag_mode(args: &[String]) -> bool {
    if has_flag(args, "--bundles") {
        return true;
    }
    match first_non_global_token(args) {
        Some("status" | "build" | "gc" | "vacuum" | "-h" | "--help") => false,
        Some(_) => true,
        None => has_flag(args, "--db"),
    }
}

/// Detect if `hbrip media ...` uses legacy batch flag mode instead of `info|scan`.
pub fn is_media_batch_mode(args: &[String]) -> bool {
    if has_flag(args, "--sound") || has_flag(args, "--out") || has_flag(args, "--ledger") {
        return true;
    }
    !matches!(
        first_non_global_token(args),
        None | Some("info" | "scan" | "-h" | "--help")
    )
}

/// Ensure `data` command's dynamically computed remainder types exclude the 6 explicit plain commands.
pub fn data_command_types() -> Vec<String> {
    let covered: BTreeSet<&str> = [
        "Texture2D",
        "Sprite",
        "Mesh",
        "TextAsset",
        "Font",
        "GameObject",
    ]
    .into_iter()
    .collect();
    SUPPORTED_EXPORTER_TYPES
        .iter()
        .filter(|t| !covered.contains(*t))
        .map(|t| (*t).to_string())
        .collect()
}
