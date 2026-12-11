//! Declarative extraction presets (`gamedata`, `scripts`, `translation`) and pure
//! output relocation ported 1:1 from `hbrip/presets.py`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use hbr_asset_index::{AssetIndexDb, L1ScanOptions};
use hbr_asset_types::{AssetError, AssetErrorCode, AssetResult, AssetState};
use hbr_catalog::{
    discover_cache_roots_with_options, resolve_bundle_sources_with_sound,
    select_effective_catalog, stable_installation_id, Catalog,
};
use hbr_unity_meta::discovery::{bundle_id, discover_bundles_with_options};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::batch::{plan_max_bundles, read_catalog_hash, resolve_memory_budget};
use crate::report::to_json_indent_1;
use crate::{canonicalize_strip_verbatim, coarse_bundle_root, AssetCore};

/// All 10 Unity object types supported by the UnityPy Worker exporters.
pub const SUPPORTED_EXPORTER_TYPES: &[&str] = &[
    "AnimationClip",
    "Font",
    "GameObject",
    "Material",
    "Mesh",
    "MonoBehaviour",
    "ScriptableObject",
    "Sprite",
    "TextAsset",
    "Texture2D",
];

pub const TRANSLATION_ROOTS: &[&str] = &["lua", "master", "ui", "contents"];

#[derive(Debug, Clone, Copy)]
pub struct PresetRule {
    pub include: &'static str,
    pub excludes: &'static [&'static str],
}

const LUA_BASE: PresetRule = PresetRule {
    include: "assets/lua/*.bytes",
    excludes: &["assets/lua/localize/*"],
};
const MASTER_BASE: PresetRule = PresetRule {
    include: "assets/excel/masterbin/*.bytes",
    excludes: &[],
};
const LUA_OVERLAY: PresetRule = PresetRule {
    include: "assets/lua/localize/luatolocalizebin/*",
    excludes: &[],
};
const MASTER_OVERLAY: PresetRule = PresetRule {
    include: "assets/excel/localize/*",
    excludes: &[],
};
const UI_OVERLAY: PresetRule = PresetRule {
    include: "assets/ui/localize/*",
    excludes: &[],
};
const CONTENTS_OVERLAY: PresetRule = PresetRule {
    include: "assets/contents/localize/*",
    excludes: &[],
};

/// Return `(include_glob, exclude_globs)` rules for `"gamedata"` or `"translation"`.
pub fn preset_rules(preset: &str, roots: Option<&[String]>) -> AssetResult<Vec<PresetRule>> {
    match preset {
        "gamedata" => Ok(vec![LUA_BASE, MASTER_BASE]),
        "translation" => {
            let selected: BTreeSet<String> = match roots {
                Some(rs) => rs.iter().map(|s| s.trim().to_string()).collect(),
                None => TRANSLATION_ROOTS.iter().map(|s| (*s).to_string()).collect(),
            };
            let mut rules = Vec::new();
            if selected.contains("lua") {
                rules.push(LUA_BASE);
                rules.push(LUA_OVERLAY);
            }
            if selected.contains("master") {
                rules.push(MASTER_BASE);
                rules.push(MASTER_OVERLAY);
            }
            if selected.contains("ui") {
                rules.push(UI_OVERLAY);
            }
            if selected.contains("contents") {
                rules.push(CONTENTS_OVERLAY);
            }
            Ok(rules)
        }
        other => Err(AssetError::invalid_argument(format!(
            "unknown preset '{other}'"
        ))),
    }
}

/// Case-insensitive `fnmatch` matching Python `fnmatch.fnmatch` (`*`, `?`).
pub fn fnmatch_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.replace('\\', "/").to_ascii_lowercase().chars().collect();
    fn rec(p: &[char], t: &[char], pi: usize, ti: usize) -> bool {
        let mut pi = pi;
        let mut ti = ti;
        while pi < p.len() {
            match p[pi] {
                '*' => {
                    while pi < p.len() && p[pi] == '*' {
                        pi += 1;
                    }
                    if pi == p.len() {
                        return true;
                    }
                    for k in ti..=t.len() {
                        if rec(p, t, pi, k) {
                            return true;
                        }
                    }
                    return false;
                }
                '?' => {
                    if ti >= t.len() {
                        return false;
                    }
                    pi += 1;
                    ti += 1;
                }
                c => {
                    if ti >= t.len() || t[ti] != c {
                        return false;
                    }
                    pi += 1;
                    ti += 1;
                }
            }
        }
        ti == t.len()
    }
    rec(&p, &t, 0, 0)
}

pub fn matches_preset_rules(path: &str, rules: &[PresetRule]) -> bool {
    let norm = path.replace('\\', "/");
    for rule in rules {
        if fnmatch_ci(rule.include, &norm)
            && !rule.excludes.iter().any(|ex| fnmatch_ci(ex, &norm))
        {
            return true;
        }
    }
    false
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if text.len() < prefix.len() || !text.is_char_boundary(prefix.len()) {
        return None;
    }
    if text[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

/// Map a staging `Assets/...` path to `<preset>/...` or `None` if out of scope.
/// Preserves original casing of `<lang>` and `<rel>`; matching is case-insensitive.
pub fn relocate_preset_path(preset: &str, base_lang: &str, path: &str) -> AssetResult<Option<String>> {
    let norm = path.replace('\\', "/");
    let p = norm.as_str();
    match preset {
        "gamedata" => {
            if strip_prefix_ci(p, "Assets/Lua/Localize/").is_some() {
                return Ok(None);
            }
            if let Some(rel) = strip_prefix_ci(p, "Assets/Excel/MasterBin/") {
                if !rel.is_empty() {
                    return Ok(Some(format!("gamedata/master/{rel}")));
                }
            }
            if let Some(rel) = strip_prefix_ci(p, "Assets/Lua/") {
                if !rel.is_empty() {
                    return Ok(Some(format!("gamedata/lua/{rel}")));
                }
            }
            Ok(None)
        }
        "translation" => {
            if let Some(rest) = strip_prefix_ci(p, "Assets/Lua/Localize/LuaToLocaLizeBin/") {
                if let Some((lang, rel)) = rest.split_once('/') {
                    if !lang.is_empty() && !rel.is_empty() {
                        return Ok(Some(format!("translation/{lang}/lua/{rel}")));
                    }
                }
            }
            if let Some(rest) = strip_prefix_ci(p, "Assets/Excel/Localize/") {
                if let Some((lang, after_lang)) = rest.split_once('/') {
                    if !lang.is_empty() {
                        if let Some(rel) = strip_prefix_ci(after_lang, "MasterBin/") {
                            if !rel.is_empty() {
                                return Ok(Some(format!("translation/{lang}/master/{rel}")));
                            }
                        }
                    }
                }
            }
            if let Some(rest) = strip_prefix_ci(p, "Assets/UI/Localize/") {
                if let Some((lang, rel)) = rest.split_once('/') {
                    if !lang.is_empty() && !rel.is_empty() {
                        return Ok(Some(format!("translation/{lang}/ui/{rel}")));
                    }
                }
            }
            if let Some(rest) = strip_prefix_ci(p, "Assets/Contents/Localize/") {
                if let Some((lang, rel)) = rest.split_once('/') {
                    if !lang.is_empty() && !rel.is_empty() {
                        return Ok(Some(format!("translation/{lang}/contents/{rel}")));
                    }
                }
            }
            if strip_prefix_ci(p, "Assets/Lua/Localize/").is_some() {
                return Ok(None);
            }
            if let Some(rel) = strip_prefix_ci(p, "Assets/Excel/MasterBin/") {
                if !rel.is_empty() {
                    return Ok(Some(format!("translation/{base_lang}/master/{rel}")));
                }
            }
            if let Some(rel) = strip_prefix_ci(p, "Assets/Lua/") {
                if !rel.is_empty() {
                    return Ok(Some(format!("translation/{base_lang}/lua/{rel}")));
                }
            }
            Ok(None)
        }
        other => Err(AssetError::invalid_argument(format!(
            "unknown preset '{other}'"
        ))),
    }
}

/// Read and freeze an explicit `--schema` JSON file once, returning `(parsed_json, sha256_hex)`.
/// Rejects empty paths, unreadable files, non-JSON, non-object JSON, or missing `classes`/`enums`.
pub fn read_frozen_schema(path_str: &str) -> AssetResult<(Value, String)> {
    if path_str.trim().is_empty() {
        return Err(AssetError::invalid_argument(
            "master schema not readable: empty path",
        ));
    }
    let path = Path::new(path_str);
    let raw = fs::read(path).map_err(|e| {
        AssetError::invalid_argument(format!("master schema not readable: {path_str}: {e}"))
    })?;
    let loaded: Value = serde_json::from_slice(&raw).map_err(|e| {
        AssetError::invalid_argument(format!("master schema is not JSON: {path_str}: {e}"))
    })?;
    let Some(obj) = loaded.as_object() else {
        return Err(AssetError::invalid_argument(format!(
            "master schema must be a JSON object: {path_str}"
        )));
    };
    let classes_ok = obj.get("classes").is_some_and(Value::is_object);
    let enums_ok = obj.get("enums").is_some_and(Value::is_array);
    if !classes_ok || !enums_ok {
        return Err(AssetError::invalid_argument(format!(
            "{path_str} is not a master schema (needs classes and enums)"
        )));
    }
    let digest = format!("{:x}", Sha256::digest(&raw));
    Ok((loaded, digest))
}

#[derive(Debug, Clone)]
pub struct PresetRunRequest {
    pub preset: String,
    pub aa_dir: PathBuf,
    pub out_dir: PathBuf,
    pub base_lang: String,
    pub roots: Option<Vec<String>>,
    pub resolve_only: bool,
    pub workers: Option<usize>,
    pub memory_budget_bytes: Option<u64>,
    pub unity_version: Option<String>,
    pub schema_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PresetRunSummary {
    pub preset: String,
    pub base_lang: String,
    pub assets: usize,
    pub bundles: usize,
    pub extracted_files: usize,
    pub relocated_files: usize,
    pub failed_bundles: usize,
    pub langs: BTreeMap<String, usize>,
    #[serde(rename = "schemaDigest")]
    pub schema_digest: String,
    #[serde(skip)]
    pub bundles_manifest_path: PathBuf,
    #[serde(skip)]
    pub report_path: Option<PathBuf>,
}

fn resolve_preset_targets(
    core: &AssetCore,
    aa_dir: &Path,
    out_dir: &Path,
    rules: &[PresetRule],
    workers: Option<usize>,
) -> AssetResult<(BTreeSet<String>, Vec<PathBuf>, PathBuf)> {
    let meta_dir = out_dir.join(".hbrip");
    fs::create_dir_all(&meta_dir)?;
    let index_db_path = meta_dir.join("index.sqlite");
    let cat_bin = aa_dir.join("catalog.bin");
    let sw_dir = aa_dir.join("StandaloneWindows64");

    // 1. Prefer catalog.bin L0 resolution when parseable
    if cat_bin.is_file() {
        if let Ok((cat, raw_bytes)) = Catalog::read_file(&cat_bin) {
            let state = AssetState::default();
            let roots = discover_cache_roots_with_options(
                Some(aa_dir),
                &[],
                &[],
                None,
                &[],
                false,
                None,
            );
            let sel = select_effective_catalog(Some(aa_dir), None, &state, &roots, None)
                .or_else(|_| {
                    select_effective_catalog(Some(aa_dir), Some(&cat_bin), &state, &roots, None)
                });
            let (sel_opt, res) = match sel {
                Ok(s) => {
                    let r = resolve_bundle_sources_with_sound(
                        &cat,
                        Some(&sw_dir),
                        &roots,
                        None,
                        None,
                        &s.channel,
                    );
                    (Some(s), r)
                }
                Err(_) => {
                    let r = resolve_bundle_sources_with_sound(
                        &cat,
                        Some(&sw_dir),
                        &roots,
                        None,
                        None,
                        &state.channel,
                    );
                    (None, r)
                }
            };

            let mut targets = BTreeSet::new();
            let mut wanted_bundle_files = BTreeSet::new();
            for (asset_path, _ty, owner_file) in cat.asset_locations() {
                if !matches_preset_rules(&asset_path, rules) {
                    continue;
                }
                let norm_asset = asset_path.replace('\\', "/");
                targets.insert(norm_asset);
                wanted_bundle_files.insert(owner_file);
            }

            // Include transitive catalog bundle_deps closure in selected bundles (matches hbrip/presets.py)
            let deps_map: BTreeMap<String, Vec<String>> =
                cat.bundle_deps_ordered().into_iter().collect();
            let mut queue: VecDeque<String> = wanted_bundle_files.iter().cloned().collect();
            while let Some(bf) = queue.pop_front() {
                if let Some(deps) = deps_map.get(&bf) {
                    for d in deps {
                        if wanted_bundle_files.insert(d.clone()) {
                            queue.push_back(d.clone());
                        }
                    }
                }
            }

            let mut bundles_set = BTreeSet::new();
            for bf in &wanted_bundle_files {
                if let Some(lp) = res.bundles.get(bf).and_then(|r| r.local_path.as_ref()) {
                    if lp.is_file() {
                        bundles_set.insert(lp.clone());
                        continue;
                    }
                }
                let direct = sw_dir.join(bf);
                if direct.is_file() {
                    bundles_set.insert(direct);
                }
            }

            // Ingest L0 into index.sqlite so dependency closures are available during extraction
            if let Some(s) = sel_opt {
                if let Ok(mut db) = AssetIndexDb::open_rw(&index_db_path) {
                    let inst_id = stable_installation_id(aa_dir);
                    let _ = db.ingest_l0(&cat, &s, &res, &inst_id, Some(&raw_bytes));
                }
            }
            return Ok((targets, bundles_set.into_iter().collect(), index_db_path));
        }
    }

    // 2. Fallback: incremental L1 index over discovered bundles (standalone, no synthetic version)
    let discovered = discover_bundles_with_options(aa_dir, &[], false, None);
    let inst_id = stable_installation_id(aa_dir);
    let cat_hash = read_catalog_hash(aa_dir);
    let mut db = AssetIndexDb::open_rw(&index_db_path)?;
    let _ = db.register_standalone_bundles(&inst_id, &discovered, cat_hash.as_deref())?;
    let opts = L1ScanOptions {
        standalone_only: true,
        workers: workers.unwrap_or(2).max(1),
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
    let _ = db.scan_l1_pending_advanced(&opts, Some(&mut fb));

    let mut targets = BTreeSet::new();
    let mut bundles_set = BTreeSet::new();
    for (cpath, bpath) in db.local_containers_by_bundle()? {
        if matches_preset_rules(&cpath, rules) {
            targets.insert(cpath.replace('\\', "/"));
            bundles_set.insert(bpath);
        }
    }
    Ok((targets, bundles_set.into_iter().collect(), index_db_path))
}

fn walk_files_recursive(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            walk_files_recursive(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

fn replace_file(src: &Path, dst: &Path) -> AssetResult<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(windows)]
    {
        if dst.exists() {
            let _ = fs::remove_file(dst);
        }
    }
    if fs::rename(src, dst).is_err() {
        fs::copy(src, dst)?;
        let _ = fs::remove_file(src);
    }
    Ok(())
}

/// Execute a preset (`"gamedata"` or `"translation"`), matching `hbrip/presets.py:run_preset`.
pub fn run_preset(core: &AssetCore, req: &PresetRunRequest) -> AssetResult<PresetRunSummary> {
    if let Some(u) = req.unity_version.as_deref() {
        if !u.trim().is_empty() {
            // Note: also forwarded to worker per export call
            std::env::set_var("HBRIP_UNITY_VERSION", u.trim());
        }
    }
    let (frozen_schema, schema_digest) = match req.schema_path.as_deref() {
        Some(sp) => {
            let (val, dig) = read_frozen_schema(sp)?;
            (Some(val), dig)
        }
        None => {
            let dig = core
                .resolve_master_schema_path(None)
                .ok()
                .and_then(|p| fs::read(p).ok())
                .map(|bytes| {
                    let mut out = String::with_capacity(64);
                    for b in Sha256::digest(&bytes) {
                        out.push_str(&format!("{b:02x}"));
                    }
                    out
                })
                .unwrap_or_default();
            (None, dig)
        }
    };

    let rules = preset_rules(&req.preset, req.roots.as_deref())?;
    let pdir = req.out_dir.join(&req.preset);
    fs::create_dir_all(&pdir)?;

    let (targets, bundles, index_db_path) =
        resolve_preset_targets(core, &req.aa_dir, &req.out_dir, &rules, req.workers)?;

    let names: Vec<String> = bundles
        .iter()
        .map(|b| bundle_id(b))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let manifest_path = pdir.join("_bundles.txt");
    let manifest_text = if names.is_empty() {
        String::new()
    } else {
        format!("{}\n", names.join("\n"))
    };
    fs::write(&manifest_path, manifest_text.as_bytes())?;

    if req.resolve_only {
        return Ok(PresetRunSummary {
            preset: req.preset.clone(),
            base_lang: req.base_lang.clone(),
            assets: targets.len(),
            bundles: names.len(),
            extracted_files: 0,
            relocated_files: 0,
            failed_bundles: 0,
            langs: BTreeMap::new(),
            schema_digest,
            bundles_manifest_path: manifest_path,
            report_path: None,
        });
    }

    let staging_raw = req
        .out_dir
        .join(".hbrip")
        .join(format!("staging_{}", req.preset));
    let _ = fs::remove_dir_all(&staging_raw);
    fs::create_dir_all(&staging_raw)?;
    let staging = canonicalize_strip_verbatim(&staging_raw);
    core.worker.add_allowed_root(staging.clone());
    core.worker.add_writable_root(staging.clone());

    let db = AssetIndexDb::open_ro(&index_db_path)?;
    let max_bundles = plan_max_bundles(resolve_memory_budget(req.memory_budget_bytes));
    let path_set_vec: Vec<String> = targets.iter().cloned().collect();

    let mut extracted_files = 0usize;
    let mut failed_bundles = 0usize;

    for target_bundle in &bundles {
        if let Some(root) = coarse_bundle_root(target_bundle) {
            core.worker.add_allowed_root(root);
        }
        let (dep_paths, _trunc) = db
            .resolve_local_bundle_closure(target_bundle, max_bundles)
            .unwrap_or_default();
        for dp in &dep_paths {
            if let Some(root) = coarse_bundle_root(dp) {
                core.worker.add_allowed_root(root);
            }
        }
        let dep_strs: Vec<String> = dep_paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let mut params = json!({
            "target_bundle": target_bundle.to_string_lossy(),
            "dep_bundles": dep_strs,
            "staging_dir": staging.to_string_lossy(),
            "types": Value::Null,
            "path_set": path_set_vec,
            "mesh_format": "glb",
            "raw_only": false,
            "allow_raw_fallback": false,
        });
        if let Some(sch) = &frozen_schema {
            params["schema"] = sch.clone();
        }
        if let Some(uv) = &req.unity_version {
            params["unity_version"] = Value::String(uv.clone());
        }
        match core.worker.call("export", params, None, None) {
            Ok(resp) => {
                let n = resp
                    .get("exported_rel_files")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                extracted_files += n;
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
                failed_bundles += 1;
            }
        }
    }

    // Relocate staging -> <out_dir>/<preset>/...
    let mut staged_files = Vec::new();
    walk_files_recursive(&staging, &mut staged_files);
    staged_files.sort();

    let mut relocated_files = 0usize;
    let mut langs: BTreeMap<String, usize> = BTreeMap::new();
    for src in staged_files {
        let Ok(rel_p) = src.strip_prefix(&staging) else {
            continue;
        };
        let rel = rel_p.to_string_lossy().replace('\\', "/");
        let Some(dst_rel) = relocate_preset_path(&req.preset, &req.base_lang, &rel)? else {
            continue;
        };
        let dst = req.out_dir.join(&dst_rel);
        replace_file(&src, &dst)?;
        relocated_files += 1;
        if req.preset == "translation" {
            if let Some(lang_seg) = dst_rel.split('/').nth(1) {
                *langs.entry(lang_seg.to_string()).or_insert(0) += 1;
            }
        }
    }
    let _ = fs::remove_dir_all(&staging);

    let report_path = pdir.join("_report.json");
    let summary = PresetRunSummary {
        preset: req.preset.clone(),
        base_lang: req.base_lang.clone(),
        assets: targets.len(),
        bundles: names.len(),
        extracted_files,
        relocated_files,
        failed_bundles,
        langs,
        schema_digest,
        bundles_manifest_path: manifest_path,
        report_path: Some(report_path.clone()),
    };
    let json_text = to_json_indent_1(&summary)?;
    fs::write(&report_path, json_text.as_bytes())?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relocate_matches_python_preset_rules() {
        assert_eq!(
            relocate_preset_path("gamedata", "ja", "Assets/Lua/Scenario/Ch1.lua").unwrap(),
            Some("gamedata/lua/Scenario/Ch1.lua".to_string())
        );
        assert_eq!(
            relocate_preset_path("gamedata", "ja", "Assets/Excel/MasterBin/MasterFoo.json").unwrap(),
            Some("gamedata/master/MasterFoo.json".to_string())
        );
        assert_eq!(
            relocate_preset_path(
                "gamedata",
                "ja",
                "Assets/Lua/Localize/LuaToLocaLizeBin/ko/Ch1_ko.json"
            )
            .unwrap(),
            None
        );
        assert_eq!(
            relocate_preset_path(
                "translation",
                "ja",
                "Assets/Lua/Localize/LuaToLocaLizeBin/zhTW/Ch1_zhTW.json"
            )
            .unwrap(),
            Some("translation/zhTW/lua/Ch1_zhTW.json".to_string())
        );
        assert_eq!(
            relocate_preset_path(
                "translation",
                "ja",
                "Assets/Excel/Localize/ko/MasterBin/MasterFoo.json"
            )
            .unwrap(),
            Some("translation/ko/master/MasterFoo.json".to_string())
        );
        assert_eq!(
            relocate_preset_path("translation", "ja", "Assets/UI/Localize/en/Title.png").unwrap(),
            Some("translation/en/ui/Title.png".to_string())
        );
        assert_eq!(
            relocate_preset_path(
                "translation",
                "ja",
                "Assets/Contents/Localize/zhCN/Banner.png"
            )
            .unwrap(),
            Some("translation/zhCN/contents/Banner.png".to_string())
        );
        assert_eq!(
            relocate_preset_path("translation", "en", "Assets/Lua/Main.lua").unwrap(),
            Some("translation/en/lua/Main.lua".to_string())
        );
        assert_eq!(
            relocate_preset_path("translation", "ja", "Assets/Lua/Localize/Other/foo.bytes")
                .unwrap(),
            None
        );
    }

    #[test]
    fn preset_rule_filtering_excludes_lua_localize_from_gamedata() {
        let gd = preset_rules("gamedata", None).unwrap();
        assert!(matches_preset_rules("Assets/Lua/Scenario/Ch1.bytes", &gd));
        assert!(matches_preset_rules(
            "Assets/Excel/MasterBin/MasterCard.bytes",
            &gd
        ));
        assert!(!matches_preset_rules(
            "Assets/Lua/Localize/LuaToLocaLizeBin/ko/Ch1.bytes",
            &gd
        ));

        let tr_ui = preset_rules("translation", Some(&["ui".to_string()])).unwrap();
        assert!(matches_preset_rules("Assets/UI/Localize/en/Foo.png", &tr_ui));
        assert!(!matches_preset_rules("Assets/Lua/Scenario/Ch1.bytes", &tr_ui));
    }

    #[test]
    fn read_frozen_schema_rejects_empty_and_invalid_docs() {
        assert!(read_frozen_schema("").is_err());
        let dir = std::env::temp_dir().join(format!("hbr_schema_freeze_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let bad = dir.join("bad.json");
        fs::write(&bad, b"{\"classes\":{}}").unwrap();
        let err = read_frozen_schema(&bad.to_string_lossy()).unwrap_err();
        assert!(err.message.contains("needs classes and enums"));

        let good = dir.join("good.json");
        fs::write(&good, b"{\"classes\":{},\"enums\":[]}").unwrap();
        let (doc, dig) = read_frozen_schema(&good.to_string_lossy()).unwrap();
        assert!(doc["classes"].is_object());
        assert_eq!(dig.len(), 64);

        let _ = fs::remove_dir_all(&dir);
    }
}
