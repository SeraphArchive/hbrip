//! Native Rust CLI for `hbrip` (03 §7).
//!
//! * `--help`, `discover`, `catalog`, `search`, `metadata`, `index`, `versions`,
//!   `media`, `cdn`, `components`, and `server` run natively without starting Python.
//! * `preview`, `export`, and catalog-backed `masterdata query` start the persistent
//!   Python UnityPy Worker lazily on demand.
//! * Legacy plain commands (`unpack`, `scripts`, `translation`, `images`, `models`,
//!   `text`, `fonts`, `prefabs`, `data`, `audio`, `movies`), `advanced ...`, and
//!   legacy `<game> <out>` delegate cleanly to the Python `hbrip` pipeline.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;

use hbr_asset_core::{
    AssetCore, AssetCoreConfig, AssetRepository, CdnFetchBundlesRequest, IndexBuildRequest,
    MasterdataQueryRequest, OpenCatalogRequest,
};
use hbr_asset_server::ipc::{call_ipc, default_ipc_endpoint, serve_ipc};
use hbr_asset_server::serve_stdio;
use hbr_asset_types::{
    AssetError, AssetErrorCode, AssetQuery, AssetRef, AssetResult, AssetState, Availability,
    ConflictPolicy, ExportRequest, ObjectKey, PreviewRequest, QueryKind, SortOrder, StoragePaths,
};
use hbr_masterdata::MasterSchema;
use hbr_media::{inspect_media_file, scan_and_pair_sound_dir, DEFAULT_HCA_KEYCODE};
use hbr_unity_backend::{discover_python, UnityWorkerClient};

const LEGACY_PLAIN_COMMANDS: &[&str] = &[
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

const NATIVE_COMMANDS: &[&str] = &[
    "discover",
    "catalog",
    "search",
    "metadata",
    "index",
    "preview",
    "export",
    "versions",
    "masterdata",
    "media",
    "cdn",
    "server",
    "components",
];

fn print_help() {
    println!(
        r#"usage: hbrip [--data-dir <dir>] [--db <sqlite>] [--json] <command> [options]

native asset-core commands (no Python required unless Unity decoding is needed):
  discover      discover Heaven Burns Red installations
  catalog       open effective Catalog (L0), resolve bundle sources, and update index
  search        keyset-paginated search across addresses, bundles, objects, or media
  metadata      inspect asset/bundle/object/media metadata and dependency availability
  index         manage layered index: `status`, `build`, `gc`
  preview       generate or fetch cached preview / thumbnail (uses UnityPy worker if needed)
  export        selectively export asset(s) with strict dependency closure check & staging
  versions      inspect indexed versions: `list`, `diff`
  masterdata    MasterBin schema, table query (JSON/CSV), and semantic diff
  media         inspect or scan Sound/ CRIWARE ACB/AWB/USM files
  cdn           opt-in CDN fetch (§4.1, disabled by default): `fetch`, `fetch-catalog`
  server        run JSON-RPC 2.0 server (`--stdio`, `--listen [endpoint]`, or `--ping [endpoint]`)
  components    inspect optional components (`status`) or install offline archive (`install`)

legacy batch commands (delegated to Python hbrip runtime for full backward compatibility):
  unpack, scripts, translation, images, models, text, fonts, prefabs, data, audio, movies
  advanced <subcommand> ...
  hbrip <game folder> <output folder>"#
    );
}

#[derive(Default)]
struct GlobalOpts {
    data_dir: Option<PathBuf>,
    db_path: Option<PathBuf>,
    json: bool,
    read_only: bool,
}

fn build_core(global: &GlobalOpts) -> AssetResult<Arc<AssetCore>> {
    let mut storage = match &global.data_dir {
        Some(d) => StoragePaths::from_root(d),
        None => StoragePaths::default_os_paths(),
    };
    if let Some(db) = &global.db_path {
        storage.index_db = db.clone();
    }
    let worker_config = UnityWorkerClient::discover(&storage.components_dir, &[]);
    let cfg = AssetCoreConfig {
        storage,
        read_only_db: global.read_only,
        worker_config,
        ..Default::default()
    };
    AssetCore::new(cfg)
}

fn emit_err(err: &AssetError, json_mode: bool) -> ExitCode {
    if json_mode {
        if let Ok(s) = serde_json::to_string_pretty(&serde_json::json!({
            "error": {
                "code": err.code.as_str(),
                "message": err.message,
                "missing": err.missing,
                "hint": err.hint,
            }
        })) {
            println!("{s}");
        }
    } else {
        eprintln!("hbrip: [{}] {}", err.code, err.message);
        if !err.missing.is_empty() {
            eprintln!("missing dependencies ({}):", err.missing.len());
            for m in &err.missing {
                eprintln!(
                    "  - {} ({}, {} bytes, cdn_fetchable={})",
                    m.bundle_file, m.availability, m.bundle_size, m.fetchable_via_cdn
                );
            }
        }
        if let Some(h) = &err.hint {
            eprintln!("hint: {h}");
        }
    }
    match err.code {
        AssetErrorCode::InvalidArgument => ExitCode::from(2),
        _ => ExitCode::from(1),
    }
}

fn take_opt(args: &[String], i: &mut usize, flag: &str) -> AssetResult<String> {
    if *i + 1 >= args.len() {
        return Err(AssetError::invalid_argument(format!(
            "option {flag} requires a value"
        )));
    }
    *i += 1;
    Ok(args[*i].clone())
}

fn delegate_legacy_python(full_argv: &[String], storage: &StoragePaths) -> ExitCode {
    let mut search_roots = vec![storage.components_dir.join("unitypy")];
    if let Ok(cwd) = env::current_dir() {
        search_roots.push(cwd.clone());
        if let Some(p) = cwd.parent() {
            search_roots.push(p.to_path_buf());
        }
    }
    if let Ok(exe) = env::current_exe() {
        let mut cur = exe.parent().map(Path::to_path_buf);
        for _ in 0..6 {
            if let Some(d) = cur {
                search_roots.push(d.clone());
                cur = d.parent().map(Path::to_path_buf);
            }
        }
    }

    // Prefer installed directory-based UnityPy Worker component (`--legacy-cli`)
    let comp_worker = storage.components_dir.join("unitypy").join(if cfg!(windows) {
        "hbrip-unitypy-worker.exe"
    } else {
        "hbrip-unitypy-worker"
    });
    if comp_worker.is_file() {
        match Command::new(&comp_worker)
            .arg("--legacy-cli")
            .args(full_argv)
            .status()
        {
            Ok(st) => return ExitCode::from(st.code().unwrap_or(1) as u8),
            Err(e) => {
                eprintln!("hbrip: failed to run {}: {e}", comp_worker.display());
                return ExitCode::from(1);
            }
        }
    }

    let Some(python) = discover_python(&search_roots) else {
        return emit_err(
            &AssetError::component_missing(
                "unitypy-worker",
                "Python runtime not found for legacy batch command",
            ),
            false,
        );
    };

    let mut cmd = Command::new(&python);
    cmd.arg("-m").arg("hbrip.cli").args(full_argv);
    // Ensure repo root is on PYTHONPATH if running from rust/target/...
    for r in &search_roots {
        if r.join("hbrip").join("cli.py").is_file() {
            cmd.env("PYTHONPATH", r);
            break;
        }
    }
    match cmd.status() {
        Ok(st) => ExitCode::from(st.code().unwrap_or(1) as u8),
        Err(e) => {
            eprintln!("hbrip: failed to invoke Python CLI ({}): {e}", python.display());
            ExitCode::from(1)
        }
    }
}

fn should_delegate_legacy(raw_args: &[String]) -> bool {
    let Some(first) = raw_args.first().map(String::as_str) else {
        return false;
    };
    if first == "advanced" || LEGACY_PLAIN_COMMANDS.contains(&first) {
        return true;
    }
    if !first.starts_with('-') && !NATIVE_COMMANDS.contains(&first) {
        // Legacy 2-folder invocation: `hbrip <game> <out>`
        return true;
    }
    // `hbrip catalog --out <dir>` or `hbrip media --sound ... --out ... --ledger ...`
    // are legacy advanced commands if `--out` or `--ledger` is passed!
    if first == "catalog"
        && raw_args
            .iter()
            .any(|a| matches!(a.as_str(), "--out" | "--resource-locations" | "--bundle-dependencies" | "--bundle-sources"))
    {
        return true;
    }
    if first == "media" && raw_args.iter().any(|a| a == "--ledger") {
        return true;
    }
    if first == "index" && raw_args.iter().any(|a| a == "--bundles") {
        return true;
    }
    false
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    if raw_args.is_empty() || raw_args[0] == "-h" || raw_args[0] == "--help" {
        print_help();
        return ExitCode::SUCCESS;
    }
    if raw_args[0] == "--version" || raw_args[0] == "-V" {
        println!("hbrip {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if raw_args.iter().any(|a| a == "--self-check") {
        let json_mode = raw_args.iter().any(|a| a == "--json");
        match run_native_self_check() {
            Ok(val) => {
                if json_mode {
                    println!("{}", serde_json::to_string_pretty(&val).unwrap());
                } else {
                    println!("Native asset-core, crypto, and MasterBin schema self-check passed.");
                }
                return ExitCode::SUCCESS;
            }
            Err(e) => return emit_err(&e, json_mode),
        }
    }

    if should_delegate_legacy(&raw_args) {
        let storage = StoragePaths::default_os_paths();
        return delegate_legacy_python(&raw_args, &storage);
    }

    let mut global = GlobalOpts::default();
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--data-dir" => match take_opt(&raw_args, &mut i, "--data-dir") {
                Ok(v) => global.data_dir = Some(PathBuf::from(v)),
                Err(e) => return emit_err(&e, global.json),
            },
            "--db" => match take_opt(&raw_args, &mut i, "--db") {
                Ok(v) => global.db_path = Some(PathBuf::from(v)),
                Err(e) => return emit_err(&e, global.json),
            },
            "--json" => global.json = true,
            "--read-only" => global.read_only = true,
            other => rest.push(other.to_string()),
        }
        i += 1;
    }

    if rest.is_empty() || rest[0] == "-h" || rest[0] == "--help" {
        print_help();
        return ExitCode::SUCCESS;
    }

    let cmd = rest[0].as_str();
    let sub_args = &rest[1..];
    let res = match cmd {
        "discover" => cmd_discover(&global, sub_args),
        "catalog" => cmd_catalog(&global, sub_args),
        "search" => cmd_search(&global, sub_args),
        "metadata" => cmd_metadata(&global, sub_args),
        "index" => cmd_index(&global, sub_args),
        "preview" => cmd_preview(&global, sub_args),
        "export" => cmd_export(&global, sub_args),
        "versions" => cmd_versions(&global, sub_args),
        "masterdata" => cmd_masterdata(&global, sub_args),
        "media" => cmd_media(&global, sub_args),
        "cdn" => cmd_cdn(&global, sub_args),
        "server" => cmd_server(&global, sub_args),
        "components" => cmd_components(&global, sub_args),
        other => Err(AssetError::invalid_argument(format!(
            "unknown command '{other}' (run `hbrip --help`)"
        ))),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => emit_err(&e, global.json),
    }
}

fn cmd_discover(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("usage: hbrip discover [<hint-dir>...] [--json]");
        return Ok(());
    }
    let core = build_core(&GlobalOpts {
        read_only: true,
        ..GlobalOpts {
            data_dir: global.data_dir.clone(),
            db_path: global.db_path.clone(),
            json: global.json,
            read_only: true,
        }
    })?;
    let hints: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
    let list = core.discover_installations(&hints);
    if global.json {
        println!("{}", serde_json::to_string_pretty(&list).unwrap());
    } else if list.is_empty() {
        println!("no Heaven Burns Red installations found");
    } else {
        for inst in &list {
            println!(
                "{} | build={} | asset={} | complete={} | {}",
                inst.installation_id,
                inst.build_id.as_deref().unwrap_or("?"),
                inst.installed_asset_version.as_deref().unwrap_or("?"),
                inst.complete,
                inst.game_root
            );
        }
    }
    Ok(())
}

fn cmd_catalog(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip catalog [--game <dir>] [--aa <dir>] [--catalog <file>] \
             [--asset-hash <hex>] [--asset-version <ver>] [--channel <ch>] \
             [--read-playerprefs] [--cache-dir <dir>] [--remote-catalog-dir <dir>] \
             [--no-auto-cache] [--index-media] [--json]"
        );
        return Ok(());
    }
    let mut req = OpenCatalogRequest {
        auto_detect_windows_cache: true,
        asset_state: AssetState {
            channel: "global".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--game" => req.game_root = Some(take_opt(args, &mut i, "--game")?),
            "--aa" => req.aa_dir = Some(take_opt(args, &mut i, "--aa")?),
            "--catalog" => req.explicit_catalog = Some(take_opt(args, &mut i, "--catalog")?),
            "--asset-hash" => {
                req.asset_state.local_asset_hash = Some(take_opt(args, &mut i, "--asset-hash")?)
            }
            "--asset-version" => {
                req.asset_state.local_asset_version =
                    Some(take_opt(args, &mut i, "--asset-version")?)
            }
            "--channel" => req.asset_state.channel = take_opt(args, &mut i, "--channel")?,
            "--read-playerprefs" => req.read_playerprefs = true,
            "--cache-dir" => req.unity_cache_dirs.push(take_opt(args, &mut i, "--cache-dir")?),
            "--remote-catalog-dir" => req
                .remote_catalog_dirs
                .push(take_opt(args, &mut i, "--remote-catalog-dir")?),
            "--no-auto-cache" => req.auto_detect_windows_cache = false,
            "--index-media" => req.index_media = true,
            other => {
                return Err(AssetError::invalid_argument(format!(
                    "unknown catalog option: {other}"
                )))
            }
        }
        i += 1;
    }

    let core = build_core(global)?;
    let out = core.open_catalog(&req)?;
    if global.json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        let stale = if out.l0.possibly_stale {
            " [possibly_stale]"
        } else {
            ""
        };
        println!(
            "catalog v{} ({}{}): {} addresses, {} bundles (new={}, reused={}) avail={:?}",
            out.l0.version_id,
            out.l0.catalog_source,
            stale,
            out.l0.addresses_count,
            out.l0.total_bundles,
            out.l0.new_bundles,
            out.l0.reused_indexed_bundles,
            out.l0.availability_counts
        );
    }
    Ok(())
}

fn cmd_search(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip search [--kind addresses|bundles|objects|media] [--prefix <p>] \
             [--glob <g>] [--text <q>] [--type <t>] [--label <l>] [--lang <l>] \
             [--availability <a|remote_only|installed|cached|fetched|load_failed|missing>] \
             [--status <s>] [--bundle-id <id>] [--version-id <id>] [--sort id|key|key_desc] \
             [--cursor <c>] [--limit <n>] [--json]"
        );
        return Ok(());
    }
    let mut q = AssetQuery {
        limit: 50,
        ..Default::default()
    };
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--kind" => {
                let v = take_opt(args, &mut i, "--kind")?;
                q.kind = match v.as_str() {
                    "addresses" => QueryKind::Addresses,
                    "bundles" => QueryKind::Bundles,
                    "objects" => QueryKind::Objects,
                    "media" => QueryKind::Media,
                    _ => return Err(AssetError::invalid_argument(format!("invalid --kind '{v}'"))),
                };
            }
            "--prefix" => q.prefix = Some(take_opt(args, &mut i, "--prefix")?),
            "--glob" => q.glob = Some(take_opt(args, &mut i, "--glob")?),
            "--text" => q.text = Some(take_opt(args, &mut i, "--text")?),
            "--type" => q.asset_type = Some(take_opt(args, &mut i, "--type")?),
            "--label" => q.label = Some(take_opt(args, &mut i, "--label")?),
            "--lang" => q.language = Some(take_opt(args, &mut i, "--lang")?),
            "--availability" => {
                let v = take_opt(args, &mut i, "--availability")?;
                q.availability = Some(Availability::parse(&v).ok_or_else(|| {
                    AssetError::invalid_argument(format!("invalid --availability '{v}'"))
                })?);
            }
            "--status" => q.status = Some(take_opt(args, &mut i, "--status")?),
            "--bundle-id" => {
                q.bundle_id = Some(
                    take_opt(args, &mut i, "--bundle-id")?
                        .parse()
                        .map_err(|_| AssetError::invalid_argument("invalid --bundle-id"))?,
                )
            }
            "--version-id" => {
                q.version_id = Some(
                    take_opt(args, &mut i, "--version-id")?
                        .parse()
                        .map_err(|_| AssetError::invalid_argument("invalid --version-id"))?,
                )
            }
            "--sort" => {
                let v = take_opt(args, &mut i, "--sort")?;
                q.sort = match v.as_str() {
                    "id" => SortOrder::IdAsc,
                    "key" => SortOrder::KeyAsc,
                    "key_desc" => SortOrder::KeyDesc,
                    _ => return Err(AssetError::invalid_argument(format!("invalid --sort '{v}'"))),
                };
            }
            "--cursor" => q.cursor = Some(take_opt(args, &mut i, "--cursor")?),
            "--limit" => {
                q.limit = take_opt(args, &mut i, "--limit")?
                    .parse()
                    .map_err(|_| AssetError::invalid_argument("invalid --limit"))?
            }
            other if !other.starts_with('-') && q.text.is_none() => q.text = Some(other.to_string()),
            other => {
                return Err(AssetError::invalid_argument(format!(
                    "unknown search option: {other}"
                )))
            }
        }
        i += 1;
    }

    let core = build_core(&GlobalOpts {
        data_dir: global.data_dir.clone(),
        db_path: global.db_path.clone(),
        json: global.json,
        read_only: true,
    })?;
    let page = core.query(q)?;
    if global.json {
        println!("{}", serde_json::to_string_pretty(&page).unwrap());
    } else {
        for item in &page.items {
            println!(
                "[{}] {} | type={} | avail={} | bundle={}",
                item.id,
                item.key,
                item.asset_type.as_deref().unwrap_or("-"),
                item.availability
                    .map(|a| a.as_str())
                    .unwrap_or("-"),
                item.bundle_file.as_deref().unwrap_or("-"),
            );
        }
        if let Some(nc) = &page.next_cursor {
            println!("# next_cursor={nc}");
        }
    }
    Ok(())
}

fn parse_asset_ref(args: &[String]) -> AssetResult<AssetRef> {
    let mut key = None;
    let mut bundle_file = None;
    let mut media_path = None;
    let mut sf = None;
    let mut path_id: Option<i64> = None;
    let mut version_id: Option<i64> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--key" => key = Some(take_opt(args, &mut i, "--key")?),
            "--bundle" => bundle_file = Some(take_opt(args, &mut i, "--bundle")?),
            "--media" => media_path = Some(take_opt(args, &mut i, "--media")?),
            "--sf" => sf = Some(take_opt(args, &mut i, "--sf")?),
            "--path-id" => {
                path_id = Some(
                    take_opt(args, &mut i, "--path-id")?
                        .parse()
                        .map_err(|_| AssetError::invalid_argument("invalid --path-id"))?,
                )
            }
            "--version-id" => {
                version_id = Some(
                    take_opt(args, &mut i, "--version-id")?
                        .parse()
                        .map_err(|_| AssetError::invalid_argument("invalid --version-id"))?,
                )
            }
            other if !other.starts_with('-') && key.is_none() => key = Some(other.to_string()),
            other => {
                return Err(AssetError::invalid_argument(format!(
                    "unknown asset selector option: {other}"
                )))
            }
        }
        i += 1;
    }

    let object = match (&bundle_file, sf, path_id) {
        (Some(bf), Some(s), Some(pid)) => Some(ObjectKey {
            bundle_file: bf.clone(),
            serialized_file: s,
            path_id: pid,
        }),
        _ => None,
    };

    Ok(AssetRef {
        source: "global".to_string(),
        version_id,
        key,
        bundle_file,
        object,
        media_path,
    })
}

fn cmd_metadata(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip metadata [<asset-key>] [--key <k>] [--bundle <file>] \
             [--media <path>] [--sf <cab> --path-id <i64>] [--version-id <id>] [--json]"
        );
        return Ok(());
    }
    let aref = parse_asset_ref(args)?;
    let core = build_core(&GlobalOpts {
        data_dir: global.data_dir.clone(),
        db_path: global.db_path.clone(),
        json: global.json,
        read_only: true,
    })?;
    let meta = core.metadata(aref)?;
    if global.json {
        println!("{}", serde_json::to_string_pretty(&meta).unwrap());
    } else {
        println!(
            "availability={} status={} type={} bundle={} size={} crc=0x{:08x} deps={} objects={}",
            meta.availability,
            meta.index_status,
            meta.asset_type.as_deref().unwrap_or("-"),
            meta.bundle_file.as_deref().unwrap_or("-"),
            meta.bundle_size,
            meta.crc,
            meta.dependencies.len(),
            meta.objects.len()
        );
        if let Some(lp) = &meta.local_path {
            println!("local_path={lp}");
        }
    }
    Ok(())
}

fn cmd_index(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!(
            "usage:\n  hbrip index status [--json]\n  \
             hbrip index build [--version-id <id>] [--bundle <file>...] [--limit <n>] \
             [--mode background|balanced|performance] [--workers <n>] \
             [--pause-when-game-running] [--sound <dir>] [--json]\n  \
             hbrip index gc [--json]"
        );
        return Ok(());
    }
    match args[0].as_str() {
        "status" => {
            let core = build_core(&GlobalOpts {
                data_dir: global.data_dir.clone(),
                db_path: global.db_path.clone(),
                json: global.json,
                read_only: true,
            })?;
            let st = core.index_status()?;
            if global.json {
                println!("{}", serde_json::to_string_pretty(&st).unwrap());
            } else {
                println!(
                    "schema=v{} version={:?} addresses={} bundles={} objects={} media={} errors={} status={:?} avail={:?}",
                    st.schema_version,
                    st.version_id,
                    st.address_count,
                    st.bundle_count,
                    st.object_count,
                    st.media_file_count,
                    st.error_count,
                    st.bundles_by_status,
                    st.bundles_by_availability
                );
            }
            Ok(())
        }
        "build" => {
            let mut req = IndexBuildRequest::default();
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--version-id" => {
                        req.version_id = Some(
                            take_opt(args, &mut i, "--version-id")?
                                .parse()
                                .map_err(|_| AssetError::invalid_argument("invalid --version-id"))?,
                        )
                    }
                    "--bundle" => req.bundle_files.push(take_opt(args, &mut i, "--bundle")?),
                    "--limit" => {
                        req.limit = Some(
                            take_opt(args, &mut i, "--limit")?
                                .parse()
                                .map_err(|_| AssetError::invalid_argument("invalid --limit"))?,
                        )
                    }
                    "--sound" => req.sound_dir = Some(take_opt(args, &mut i, "--sound")?),
                    "--mode" => req.mode = Some(take_opt(args, &mut i, "--mode")?),
                    "--workers" => {
                        req.workers = Some(
                            take_opt(args, &mut i, "--workers")?
                                .parse()
                                .map_err(|_| AssetError::invalid_argument("invalid --workers"))?,
                        )
                    }
                    "--pause-when-game-running" => req.pause_when_game_running = true,
                    other => {
                        return Err(AssetError::invalid_argument(format!(
                            "unknown index build option: {other}"
                        )))
                    }
                }
                i += 1;
            }
            let core = build_core(global)?;
            let summary = core.build_index_sync(&req, None)?;
            if global.json {
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
            } else {
                println!(
                    "L1 scan: scanned={} failed={} unsupported={} pending_remaining={}",
                    summary.scanned, summary.failed, summary.unsupported, summary.pending_remaining
                );
            }
            Ok(())
        }
        "gc" => {
            let core = build_core(global)?;
            let removed = core.gc_unreachable()?;
            if global.json {
                println!("{}", serde_json::json!({ "gc_removed_bundles": removed }));
            } else {
                println!("gc removed {removed} unreachable bundle(s)");
            }
            Ok(())
        }
        other => Err(AssetError::invalid_argument(format!(
            "unknown index subcommand '{other}'"
        ))),
    }
}

fn cmd_preview(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip preview [<asset-key>] [--key <k>] [--bundle <file>] [--media <path>] \
             [--max-dim <px>] [--raw-fallback] [--json]"
        );
        return Ok(());
    }
    let mut max_dim = 512u32;
    let mut allow_raw = false;
    let mut ref_args = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--max-dim" => {
                max_dim = take_opt(args, &mut i, "--max-dim")?
                    .parse()
                    .map_err(|_| AssetError::invalid_argument("invalid --max-dim"))?
            }
            "--raw-fallback" => allow_raw = true,
            other => ref_args.push(other.to_string()),
        }
        i += 1;
    }
    let asset = parse_asset_ref(&ref_args)?;
    let core = build_core(global)?;
    let res = core.preview_sync(
        &PreviewRequest {
            asset,
            max_dimension: max_dim,
            format: None,
            allow_raw_fallback: allow_raw,
        },
        None,
        None,
    )?;
    if global.json {
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
    } else {
        println!(
            "preview kind={} mime={} cached={} file={}",
            res.kind,
            res.mime_type,
            res.from_cache,
            res.file_path.as_deref().unwrap_or("-")
        );
        if let Some(txt) = &res.text_preview {
            println!("--- text preview ---\n{}", &txt[..txt.len().min(600)]);
        }
    }
    Ok(())
}

fn cmd_export(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: hbrip export (--key <k>... | --bundle <file>... | --media <path>...) --out <dir> \
             [--conflict error|overwrite|skip|rename] [--mesh glb|obj|both] \
             [--audio-format wav|opus|vorbis|flac] [--raw] [--types <csv>] [--json]"
        );
        return Ok(());
    }
    let mut assets = Vec::new();
    let mut output_dir: Option<String> = None;
    let mut conflict = ConflictPolicy::Error;
    let mut mesh_format = None;
    let mut audio_format = None;
    let mut raw_only = false;
    let mut types = Vec::new();

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--key" => assets.push(AssetRef::by_key(take_opt(args, &mut i, "--key")?)),
            "--bundle" => assets.push(AssetRef::by_bundle(take_opt(args, &mut i, "--bundle")?)),
            "--media" => assets.push(AssetRef {
                source: "global".to_string(),
                version_id: None,
                key: None,
                bundle_file: None,
                object: None,
                media_path: Some(take_opt(args, &mut i, "--media")?),
            }),
            "--out" => output_dir = Some(take_opt(args, &mut i, "--out")?),
            "--conflict" => {
                let v = take_opt(args, &mut i, "--conflict")?;
                conflict = match v.as_str() {
                    "error" => ConflictPolicy::Error,
                    "overwrite" => ConflictPolicy::Overwrite,
                    "skip" => ConflictPolicy::Skip,
                    "rename" => ConflictPolicy::Rename,
                    _ => return Err(AssetError::invalid_argument(format!("invalid --conflict '{v}'"))),
                };
            }
            "--mesh" => mesh_format = Some(take_opt(args, &mut i, "--mesh")?),
            "--audio-format" => audio_format = Some(take_opt(args, &mut i, "--audio-format")?),
            "--raw" => raw_only = true,
            "--types" => {
                let v = take_opt(args, &mut i, "--types")?;
                types.extend(v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
            }
            other => {
                return Err(AssetError::invalid_argument(format!(
                    "unknown export option: {other}"
                )))
            }
        }
        i += 1;
    }

    let out = output_dir
        .ok_or_else(|| AssetError::invalid_argument("hbrip export requires --out <dir>"))?;
    let core = build_core(global)?;
    let res = core.export_sync(
        &ExportRequest {
            assets,
            output_dir: out,
            conflict,
            mesh_format,
            audio_format,
            raw_only,
            types,
        },
        None,
        None,
    )?;
    if global.json {
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
    } else {
        println!(
            "exported {} file(s) from {} bundle(s) -> {} (skipped={})",
            res.exported_files.len(),
            res.bundles_processed,
            res.output_dir,
            res.skipped_files.len()
        );
    }
    Ok(())
}

fn cmd_versions(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!(
            "usage:\n  hbrip versions list [--json]\n  \
             hbrip versions diff --from <id> --to <id> [--limit <n>] [--json]"
        );
        return Ok(());
    }
    let core = build_core(&GlobalOpts {
        data_dir: global.data_dir.clone(),
        db_path: global.db_path.clone(),
        json: global.json,
        read_only: true,
    })?;
    match args[0].as_str() {
        "list" => {
            let list = core.versions_list()?;
            if global.json {
                println!("{}", serde_json::to_string_pretty(&list).unwrap());
            } else {
                for v in &list {
                    println!(
                        "v{} | {} | ver={} | hash={} | stale={} | {}",
                        v.version_id,
                        v.catalog_source.as_str(),
                        v.asset_version.as_deref().unwrap_or("-"),
                        v.asset_hash.as_deref().unwrap_or("-"),
                        v.possibly_stale,
                        v.created_at
                    );
                }
            }
            Ok(())
        }
        "diff" => {
            let mut from_v: Option<i64> = None;
            let mut to_v: Option<i64> = None;
            let mut limit = 100usize;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--from" => {
                        from_v = Some(
                            take_opt(args, &mut i, "--from")?
                                .parse()
                                .map_err(|_| AssetError::invalid_argument("invalid --from"))?,
                        )
                    }
                    "--to" => {
                        to_v = Some(
                            take_opt(args, &mut i, "--to")?
                                .parse()
                                .map_err(|_| AssetError::invalid_argument("invalid --to"))?,
                        )
                    }
                    "--limit" => {
                        limit = take_opt(args, &mut i, "--limit")?
                            .parse()
                            .map_err(|_| AssetError::invalid_argument("invalid --limit"))?
                    }
                    other => {
                        return Err(AssetError::invalid_argument(format!(
                            "unknown versions diff option: {other}"
                        )))
                    }
                }
                i += 1;
            }
            let fv = from_v.ok_or_else(|| AssetError::invalid_argument("missing --from"))?;
            let tv = to_v.ok_or_else(|| AssetError::invalid_argument("missing --to"))?;
            let diff = core.versions_diff(fv, tv, limit)?;
            if global.json {
                println!("{}", serde_json::to_string_pretty(&diff).unwrap());
            } else {
                println!(
                    "diff v{fv} -> v{tv}: bundles +{} -{} ~{} (={}); addresses +{} -{} ~{}",
                    diff.bundles_added.len(),
                    diff.bundles_removed.len(),
                    diff.bundles_changed.len(),
                    diff.bundles_unchanged,
                    diff.addresses_added,
                    diff.addresses_removed,
                    diff.addresses_changed
                );
            }
            Ok(())
        }
        other => Err(AssetError::invalid_argument(format!(
            "unknown versions subcommand '{other}'"
        ))),
    }
}

fn cmd_masterdata(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!(
            "usage:\n  hbrip masterdata schema [--schema <path>] [--json]\n  \
             hbrip masterdata tables [--schema <path>] [--json]\n  \
             hbrip masterdata query --table <name> [--raw-file <file>] [--field <f>] [--contains <q>] [--equals <v>] [--format json|csv] [--limit <n>] [--offset <n>] [--schema <path>] [--json]\n  \
             hbrip masterdata diff --table <name> --old <file> --new <file> [--id-field <f>] [--schema <path>] [--json]"
        );
        return Ok(());
    }
    let core = build_core(&GlobalOpts {
        data_dir: global.data_dir.clone(),
        db_path: global.db_path.clone(),
        json: global.json,
        read_only: true,
    })?;
    match args[0].as_str() {
        "schema" | "tables" => {
            let mut schema_opt = None;
            let mut i = 1usize;
            while i < args.len() {
                if args[i] == "--schema" {
                    schema_opt = Some(take_opt(args, &mut i, "--schema")?);
                }
                i += 1;
            }
            let sp = core.resolve_master_schema_path(schema_opt.as_deref())?;
            let sch = MasterSchema::from_file(&sp)?;
            if args[0] == "schema" {
                let st = sch.status();
                if global.json {
                    println!("{}", serde_json::to_string_pretty(&st).unwrap());
                } else {
                    println!(
                        "schema={} classes={} tables={} enums={} sha256={}",
                        sp.display(),
                        st.class_count,
                        st.table_count,
                        st.enum_count,
                        st.sha256
                    );
                }
            } else {
                let tables = sch.table_names();
                if global.json {
                    println!("{}", serde_json::to_string_pretty(&tables).unwrap());
                } else {
                    for t in tables {
                        println!("{t}");
                    }
                }
            }
            Ok(())
        }
        "query" => {
            let mut req = MasterdataQueryRequest {
                table: String::new(),
                version_id: None,
                field: None,
                contains: None,
                equals: None,
                offset: 0,
                limit: 50,
                format: None,
                schema_path: None,
                raw_file: None,
            };
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--table" => req.table = take_opt(args, &mut i, "--table")?,
                    "--raw-file" => req.raw_file = Some(take_opt(args, &mut i, "--raw-file")?),
                    "--field" => req.field = Some(take_opt(args, &mut i, "--field")?),
                    "--contains" => req.contains = Some(take_opt(args, &mut i, "--contains")?),
                    "--equals" => req.equals = Some(take_opt(args, &mut i, "--equals")?),
                    "--format" => req.format = Some(take_opt(args, &mut i, "--format")?),
                    "--schema" => req.schema_path = Some(take_opt(args, &mut i, "--schema")?),
                    "--limit" => {
                        req.limit = take_opt(args, &mut i, "--limit")?
                            .parse()
                            .map_err(|_| AssetError::invalid_argument("invalid --limit"))?
                    }
                    "--offset" => {
                        req.offset = take_opt(args, &mut i, "--offset")?
                            .parse()
                            .map_err(|_| AssetError::invalid_argument("invalid --offset"))?
                    }
                    other => {
                        return Err(AssetError::invalid_argument(format!(
                            "unknown masterdata query option: {other}"
                        )))
                    }
                }
                i += 1;
            }
            if req.table.is_empty() {
                return Err(AssetError::invalid_argument(
                    "masterdata query requires --table <name>",
                ));
            }
            let out = core.masterdata_query(&req)?;
            if req.format.as_deref() == Some("csv") && !global.json {
                if let Some(csv) = out.get("csv").and_then(|v| v.as_str()) {
                    print!("{csv}");
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&out).unwrap());
            }
            Ok(())
        }
        "diff" => {
            let mut table = String::new();
            let mut old_p = None;
            let mut new_p = None;
            let mut id_field = "id".to_string();
            let mut schema_p = None;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--table" => table = take_opt(args, &mut i, "--table")?,
                    "--old" => old_p = Some(PathBuf::from(take_opt(args, &mut i, "--old")?)),
                    "--new" => new_p = Some(PathBuf::from(take_opt(args, &mut i, "--new")?)),
                    "--id-field" => id_field = take_opt(args, &mut i, "--id-field")?,
                    "--schema" => schema_p = Some(take_opt(args, &mut i, "--schema")?),
                    other => {
                        return Err(AssetError::invalid_argument(format!(
                            "unknown masterdata diff option: {other}"
                        )))
                    }
                }
                i += 1;
            }
            let old_p = old_p.ok_or_else(|| AssetError::invalid_argument("missing --old"))?;
            let new_p = new_p.ok_or_else(|| AssetError::invalid_argument("missing --new"))?;
            if table.is_empty() {
                return Err(AssetError::invalid_argument("missing --table"));
            }
            let diff =
                core.masterdata_diff_files(&table, &old_p, &new_p, &id_field, schema_p.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&diff).unwrap());
            Ok(())
        }
        other => Err(AssetError::invalid_argument(format!(
            "unknown masterdata subcommand '{other}'"
        ))),
    }
}

fn cmd_media(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!(
            "usage:\n  hbrip media info <file> [--json]\n  \
             hbrip media scan <sound-dir> [--limit <n>] [--json]"
        );
        return Ok(());
    }
    match args[0].as_str() {
        "info" => {
            let p = args
                .get(1)
                .ok_or_else(|| AssetError::invalid_argument("media info requires <file>"))?;
            let info = inspect_media_file(Path::new(p), true)?;
            if global.json {
                println!("{}", serde_json::to_string_pretty(&info).unwrap());
            } else {
                println!(
                    "magic={} kind={:?} size={} bank={:?} cues={}",
                    info.magic,
                    info.kind,
                    info.size,
                    info.acb.as_ref().and_then(|a| a.bank_name.as_deref()),
                    info.acb.as_ref().map(|a| a.cue_names.len()).unwrap_or(0)
                );
            }
            Ok(())
        }
        "scan" => {
            let dir = args
                .get(1)
                .ok_or_else(|| AssetError::invalid_argument("media scan requires <sound-dir>"))?;
            let mut items = scan_and_pair_sound_dir(Path::new(dir))?;
            if let Some(pos) = args.iter().position(|a| a == "--limit") {
                if let Some(n) = args.get(pos + 1).and_then(|s| s.parse::<usize>().ok()) {
                    items.truncate(n);
                }
            }
            if global.json {
                println!("{}", serde_json::to_string_pretty(&items).unwrap());
            } else {
                println!("scanned {} media file(s)", items.len());
                for it in items.iter().take(20) {
                    println!(
                        "{} | {} bytes | bank={} | paired_awb={}",
                        it.magic,
                        it.size,
                        it.acb
                            .as_ref()
                            .and_then(|a| a.bank_name.as_deref())
                            .unwrap_or("-"),
                        it.paired_awb.as_deref().unwrap_or("-")
                    );
                }
            }
            Ok(())
        }
        other => Err(AssetError::invalid_argument(format!(
            "unknown media subcommand '{other}'"
        ))),
    }
}

fn cmd_cdn(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!(
            "usage:\n  hbrip cdn fetch (--key <k>... | --bundle <file>...) --allow-cdn \
             [--confirm-batch] [--version-id <id>] [--base-url <url>] [--json]\n  \
             hbrip cdn fetch-catalog --asset-version <ver> --asset-hash <hex> --allow-cdn \
             [--channel <ch>] [--base-url <url>] [--json]\n\
             note: CDN fetch directly accesses official CDN without game credentials and is disabled by default."
        );
        return Ok(());
    }
    let core = build_core(global)?;
    match args[0].as_str() {
        "fetch" => {
            let mut req = CdnFetchBundlesRequest {
                version_id: None,
                asset_keys: Vec::new(),
                bundle_files: Vec::new(),
                confirm_batch: false,
                enable_cdn: false,
                override_base_url: None,
            };
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--key" => req.asset_keys.push(take_opt(args, &mut i, "--key")?),
                    "--bundle" => req.bundle_files.push(take_opt(args, &mut i, "--bundle")?),
                    "--allow-cdn" => req.enable_cdn = true,
                    "--confirm-batch" => req.confirm_batch = true,
                    "--base-url" => req.override_base_url = Some(take_opt(args, &mut i, "--base-url")?),
                    "--version-id" => {
                        req.version_id = Some(
                            take_opt(args, &mut i, "--version-id")?
                                .parse()
                                .map_err(|_| AssetError::invalid_argument("invalid --version-id"))?,
                        )
                    }
                    other => {
                        return Err(AssetError::invalid_argument(format!(
                            "unknown cdn fetch option: {other}"
                        )))
                    }
                }
                i += 1;
            }
            let summary = core.cdn_fetch_sync(&req, None)?;
            if global.json {
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
            } else {
                println!(
                    "fetched {} bundle(s) ({} bytes) for version {}",
                    summary.fetched.len(),
                    summary.total_bytes,
                    summary.asset_version
                );
                for it in &summary.fetched {
                    println!(
                        "  {} -> {} ({} bytes, crc={:?}, cached={})",
                        it.bundle_file, it.saved_path, it.bytes, it.verified_crc, it.already_cached
                    );
                }
            }
            Ok(())
        }
        "fetch-catalog" => {
            let mut channel = "global".to_string();
            let mut ver = String::new();
            let mut hash = String::new();
            let mut enable_cdn = false;
            let mut base_url = None;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--channel" => channel = take_opt(args, &mut i, "--channel")?,
                    "--asset-version" => ver = take_opt(args, &mut i, "--asset-version")?,
                    "--asset-hash" => hash = take_opt(args, &mut i, "--asset-hash")?,
                    "--allow-cdn" => enable_cdn = true,
                    "--base-url" => base_url = Some(take_opt(args, &mut i, "--base-url")?),
                    other => {
                        return Err(AssetError::invalid_argument(format!(
                            "unknown cdn fetch-catalog option: {other}"
                        )))
                    }
                }
                i += 1;
            }
            if ver.is_empty() || hash.is_empty() {
                return Err(AssetError::invalid_argument(
                    "cdn fetch-catalog requires --asset-version and --asset-hash",
                ));
            }
            let path = core.fetch_historical_catalog_sync(
                &channel,
                &ver,
                &hash,
                enable_cdn,
                base_url.as_deref(),
            )?;
            if global.json {
                println!(
                    "{}",
                    serde_json::json!({ "catalog_path": path.to_string_lossy() })
                );
            } else {
                println!("fetched historical catalog -> {}", path.display());
            }
            Ok(())
        }
        other => Err(AssetError::invalid_argument(format!(
            "unknown cdn subcommand '{other}'"
        ))),
    }
}

fn cmd_server(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage:\n  hbrip server [--stdio]\n  \
             hbrip server --listen [<pipe-or-socket>]\n  \
             hbrip server --ping [<pipe-or-socket>]"
        );
        return Ok(());
    }
    if let Some(pos) = args.iter().position(|a| a == "--ping") {
        let ep = args
            .get(pos + 1)
            .filter(|s| !s.starts_with('-'))
            .cloned()
            .unwrap_or_else(default_ipc_endpoint);
        let resp = call_ipc(&ep, "system/hello", serde_json::Value::Null)?;
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return Ok(());
    }

    let core = build_core(global)?;
    if let Some(pos) = args.iter().position(|a| a == "--listen") {
        let ep = args
            .get(pos + 1)
            .filter(|s| !s.starts_with('-'))
            .cloned()
            .unwrap_or_else(default_ipc_endpoint);
        eprintln!("hbrip asset-server listening on {ep}");
        return serve_ipc(core, &ep);
    }
    serve_stdio(core)
}

fn cmd_components(global: &GlobalOpts, args: &[String]) -> AssetResult<()> {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!(
            "usage:\n  hbrip components status [--json]\n  \
             hbrip components install <component.zip> [--json]"
        );
        return Ok(());
    }
    match args[0].as_str() {
        "status" => {
            let core = build_core(&GlobalOpts {
                data_dir: global.data_dir.clone(),
                db_path: global.db_path.clone(),
                json: global.json,
                read_only: true,
            })?;
            let hello = core.system_hello();
            if global.json {
                println!("{}", serde_json::to_string_pretty(&hello).unwrap());
            } else {
                println!(
                    "service={} v{} protocol={} schema=v{}",
                    hello.service, hello.version, hello.protocol_version, hello.index_schema_version
                );
                for c in &hello.components {
                    println!(
                        "  {}: available={} path={} ({})",
                        c.name,
                        c.available,
                        c.path.as_deref().unwrap_or("-"),
                        c.note.as_deref().unwrap_or("")
                    );
                }
            }
            Ok(())
        }
        "install" => {
            let archive = args.get(1).ok_or_else(|| {
                AssetError::invalid_argument("components install requires <component.zip>")
            })?;
            let core = build_core(global)?;
            let rep = core.install_component(Path::new(archive))?;
            if global.json {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            } else {
                println!(
                    "installed component {} v{} ({} verified files) -> {}",
                    rep.name, rep.version, rep.verified_files, rep.installed_dir
                );
            }
            Ok(())
        }
        other => Err(AssetError::invalid_argument(format!(
            "unknown components subcommand '{other}'"
        ))),
    }
}

fn run_native_self_check() -> AssetResult<serde_json::Value> {
    use hbr_catalog::{decrypt_local_assets_bytes, encrypt_local_assets_json};

    let enc = encrypt_local_assets_json(&["check.bundle".to_string()], true);
    let (dec, _) = decrypt_local_assets_bytes(&enc)?;
    if !dec.contains("check.bundle") {
        return Err(AssetError::internal("AES-128-CBC local_assets self-check failed"));
    }
    if DEFAULT_HCA_KEYCODE != 7_355_875_239_102_698_567u64 {
        return Err(AssetError::internal("CRIWARE HCA keycode self-check failed"));
    }

    let tmp_dir = env::temp_dir().join(format!("hbrip-self-check-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let core = build_core(&GlobalOpts {
        data_dir: Some(tmp_dir.clone()),
        db_path: None,
        json: false,
        read_only: false,
    })?;
    let hello = core.system_hello();
    let schema_status = match core.resolve_master_schema_path(None) {
        Ok(sp) => {
            let sch = MasterSchema::from_file(&sp)?;
            let st = sch.status();
            if st.class_count == 0 || st.table_count == 0 {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return Err(AssetError::internal("MasterBin schema has zero tables/classes"));
            }
            Some(serde_json::json!({
                "classes": st.class_count,
                "tables": st.table_count,
                "sha256": st.sha256,
            }))
        }
        Err(_) => None,
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);

    Ok(serde_json::json!({
        "ok": true,
        "version": hello.version,
        "protocol_version": hello.protocol_version,
        "index_schema_version": hello.index_schema_version,
        "hca_keycode_ok": true,
        "aes_local_assets_ok": true,
        "masterbin_schema": schema_status,
    }))
}
