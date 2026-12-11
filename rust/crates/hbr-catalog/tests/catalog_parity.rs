//! Comprehensive parity tests for `hbr-catalog` mirroring:
//! * `tests/test_catalog.py`
//! * `tests/test_catalog_locations.py`
//! * `tests/test_catalog_dependencies.py`
//! * `tests/test_asset_index_l0.py` (`write_bundle_sources_report`)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hbr_asset_types::{Availability, CatalogSource};
use hbr_catalog::{
    collision_refusal, encode_key, encrypt_local_assets_json, internal_id_basename,
    load_local_assets_list, preflight_refusal, resolve_bundle_sources_with_sound,
    select_effective_catalog, sound_file_hash_name, write_bundle_dependencies,
    write_bundle_sources_report, write_manifest, write_resource_locations, AbroInfo,
    BundleResolutionReport, BundleSourceRecord, CacheRoots, Catalog, CatalogKey, CatalogLocation,
    EffectiveCatalogSelection, LocalAssetsListResult, RoutingDiscrepancy,
    BUNDLE_DEPENDENCIES_FORMAT, BUNDLE_SOURCES_FORMAT, NOT_A_BUNDLE, RESOURCE_LOCATIONS_FORMAT,
    SHA256_BASIS, UNRESOLVED_BUNDLE_FILE,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

const U32_MAX: u32 = 0xFFFF_FFFF;
const ABP: &str = "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleProvider";
const BAP: &str = "UnityEngine.ResourceManagement.ResourceProviders.BundledAssetProvider";
const SCENE_PROVIDER: &str = "UnityEngine.ResourceManagement.ResourceProviders.SceneProvider";

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hbr_catalog_parity_{prefix}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Minimal format-valid Addressables v2 `catalog.bin` builder matching Python `_Builder`.
struct CatBuilder {
    buf: Vec<u8>,
}

impl CatBuilder {
    fn new() -> Self {
        Self { buf: vec![0u8; 32] }
    }

    fn s(&mut self, text: &str) -> u32 {
        let enc = text.as_bytes();
        self.buf.extend_from_slice(&(enc.len() as i32).to_le_bytes());
        let off = self.buf.len() as u32;
        self.buf.extend_from_slice(enc);
        off
    }

    fn s_unicode(&mut self, text: &str) -> u32 {
        let mut enc = Vec::new();
        for u in text.encode_utf16() {
            enc.extend_from_slice(&u.to_le_bytes());
        }
        self.buf.extend_from_slice(&(enc.len() as i32).to_le_bytes());
        let off = self.buf.len() as u32;
        self.buf.extend_from_slice(&enc);
        off | 0x8000_0000
    }

    fn u32arr(&mut self, vals: &[u32]) -> u32 {
        self.buf
            .extend_from_slice(&((vals.len() * 4) as i32).to_le_bytes());
        let off = self.buf.len() as u32;
        for &v in vals {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
        off
    }

    fn raw(&mut self, bytes: &[u8]) -> u32 {
        let off = self.buf.len() as u32;
        self.buf.extend_from_slice(bytes);
        off
    }

    fn type_rec(&mut self, asm: &str, cls: &str) -> u32 {
        let a = self.s(asm);
        let c = self.s(cls);
        let mut b = [0u8; 8];
        b[0..4].copy_from_slice(&a.to_le_bytes());
        b[4..8].copy_from_slice(&c.to_le_bytes());
        self.raw(&b)
    }

    fn string_key(&mut self, text: &str) -> u32 {
        let t = self.type_rec("mscorlib, Version=4.0.0.0", "System.String");
        let v = self.s(text);
        let mut obj = [0u8; 6];
        obj[0..4].copy_from_slice(&v.to_le_bytes());
        obj[4..6].copy_from_slice(&(b'/' as u16).to_le_bytes());
        let obj_off = self.raw(&obj);
        self.pair_u32(t, obj_off)
    }

    fn default_string_key(&mut self) -> u32 {
        let t = self.type_rec("mscorlib, Version=4.0.0.0", "System.String");
        self.pair_u32(t, U32_MAX)
    }

    fn null_encoded_string_key(&mut self) -> u32 {
        let t = self.type_rec("mscorlib, Version=4.0.0.0", "System.String");
        let mut obj = [0u8; 6];
        obj[0..4].copy_from_slice(&U32_MAX.to_le_bytes());
        obj[4..6].copy_from_slice(&(b'/' as u16).to_le_bytes());
        let obj_off = self.raw(&obj);
        self.pair_u32(t, obj_off)
    }

    fn int_key(&mut self, val: i32) -> u32 {
        let t = self.type_rec("mscorlib, Version=4.0.0.0", "System.Int32");
        let obj = self.raw(&val.to_le_bytes());
        self.pair_u32(t, obj)
    }

    fn long_key(&mut self, val: i64) -> u32 {
        let t = self.type_rec("mscorlib, Version=4.0.0.0", "System.Int64");
        let obj = self.raw(&val.to_le_bytes());
        self.pair_u32(t, obj)
    }

    fn bool_key(&mut self, val: bool) -> u32 {
        let t = self.type_rec("mscorlib, Version=4.0.0.0", "System.Boolean");
        let obj = self.raw(&[u8::from(val)]);
        self.pair_u32(t, obj)
    }

    fn hash128_key(&mut self, words: [u32; 4]) -> u32 {
        let t = self.type_rec("UnityEngine.CoreModule, Version=0.0.0.0", "UnityEngine.Hash128");
        let mut bytes = [0u8; 16];
        for (i, w) in words.iter().enumerate() {
            bytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        let obj = self.raw(&bytes);
        self.pair_u32(t, obj)
    }

    fn pair_u32(&mut self, a: u32, b: u32) -> u32 {
        let mut out = [0u8; 8];
        out[0..4].copy_from_slice(&a.to_le_bytes());
        out[4..8].copy_from_slice(&b.to_le_bytes());
        self.raw(&out)
    }

    fn abro(&mut self, bundle_name: &str, hash_words: [u32; 4], crc: u32, size: u32) -> u32 {
        let mut hbytes = [0u8; 16];
        for (i, w) in hash_words.iter().enumerate() {
            hbytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        let h = self.raw(&hbytes);
        let bn = self.s(bundle_name);
        let mut st = [0u8; 20];
        st[0..4].copy_from_slice(&h.to_le_bytes());
        st[4..8].copy_from_slice(&bn.to_le_bytes());
        st[8..12].copy_from_slice(&crc.to_le_bytes());
        st[12..16].copy_from_slice(&size.to_le_bytes());
        st[16..20].copy_from_slice(&U32_MAX.to_le_bytes());
        let st_off = self.raw(&st);
        let t = self.type_rec(
            "Unity.ResourceManager, Version=0.0.0.0",
            "UnityEngine.ResourceManagement.ResourceProviders.AssetBundleRequestOptions",
        );
        self.pair_u32(t, st_off)
    }

    fn location(
        &mut self,
        primary: &str,
        internal: &str,
        provider: &str,
        deps_off: u32,
        data_off: u32,
        type_off: u32,
    ) -> u32 {
        let pk = self.s(primary);
        let iid = self.s(internal);
        let pid = self.s(provider);
        self.location_raw(pk, iid, pid, deps_off, data_off, type_off)
    }

    fn location_raw(
        &mut self,
        pk: u32,
        iid: u32,
        pid: u32,
        deps_off: u32,
        data_off: u32,
        type_off: u32,
    ) -> u32 {
        let mut out = [0u8; 28];
        out[0..4].copy_from_slice(&pk.to_le_bytes());
        out[4..8].copy_from_slice(&iid.to_le_bytes());
        out[8..12].copy_from_slice(&pid.to_le_bytes());
        out[12..16].copy_from_slice(&deps_off.to_le_bytes());
        out[16..20].copy_from_slice(&0i32.to_le_bytes());
        out[20..24].copy_from_slice(&data_off.to_le_bytes());
        out[24..28].copy_from_slice(&type_off.to_le_bytes());
        self.raw(&out)
    }

    fn bundle(&mut self, internal_id: &str, bundle_name: &str) -> u32 {
        let abro = self.abro(bundle_name, [1, 2, 3, 4], 0, 0);
        let t = self.type_rec("mscorlib, Version=4.0.0.0", "UnityEngine.GameObject");
        self.location(bundle_name, internal_id, ABP, U32_MAX, abro, t)
    }

    fn asset(&mut self, primary: &str, internal: &str, deps: &[u32], type_cls: &str) -> u32 {
        let deps_off = if deps.is_empty() {
            U32_MAX
        } else {
            self.u32arr(deps)
        };
        let t = self.type_rec("mscorlib, Version=4.0.0.0", type_cls);
        self.location(primary, internal, BAP, deps_off, U32_MAX, t)
    }

    fn finish_raw(
        &mut self,
        entries: &[(u32, Vec<u32>)],
        locator: Option<&str>,
        build_hash: Option<&str>,
    ) -> Vec<u8> {
        let mut karr = Vec::with_capacity(entries.len() * 2);
        for (key_off, locs) in entries {
            let loc_off = self.u32arr(locs);
            karr.push(*key_off);
            karr.push(loc_off);
        }
        let keys_off = self.u32arr(&karr);
        let id_off = locator.map(|s| self.s(s)).unwrap_or(U32_MAX);
        let bhash_off = build_hash.map(|s| self.s(s)).unwrap_or(U32_MAX);

        self.buf[0..4].copy_from_slice(&0x0DE38942i32.to_le_bytes());
        self.buf[4..8].copy_from_slice(&2i32.to_le_bytes());
        self.buf[8..12].copy_from_slice(&keys_off.to_le_bytes());
        self.buf[12..16].copy_from_slice(&id_off.to_le_bytes());
        self.buf[16..20].copy_from_slice(&U32_MAX.to_le_bytes());
        self.buf[20..24].copy_from_slice(&U32_MAX.to_le_bytes());
        self.buf[24..28].copy_from_slice(&U32_MAX.to_le_bytes());
        self.buf[28..32].copy_from_slice(&bhash_off.to_le_bytes());
        self.buf.clone()
    }

    fn finish_strings(
        &mut self,
        entries: &[(Option<&str>, Vec<u32>)],
        locator: Option<&str>,
        build_hash: Option<&str>,
    ) -> Vec<u8> {
        let raw_entries: Vec<(u32, Vec<u32>)> = entries
            .iter()
            .map(|(k, locs)| {
                let koff = match k {
                    Some(text) => self.string_key(text),
                    None => U32_MAX,
                };
                (koff, locs.clone())
            })
            .collect();
        self.finish_raw(&raw_entries, locator, build_hash)
    }
}

fn build_minimal_catalog() -> Vec<u8> {
    let mut b = CatBuilder::new();
    let abro = b.abro("abc.bundle", [1, 2, 3, 4], 0, 0);
    let t = b.type_rec("UnityEngine.CoreModule, Version=0.0.0.0", "UnityEngine.GameObject");
    let bundle_loc = b.location(
        "abc.bundle",
        "{RT}/StandaloneWindows64/abc.bundle",
        ABP,
        U32_MAX,
        abro,
        t,
    );
    let deps = b.u32arr(&[bundle_loc]);
    let asset_loc = b.location("Assets/X.prefab", "0#/x.bundle", BAP, deps, U32_MAX, t);
    b.finish_strings(
        &[(Some("Assets/X.prefab"), vec![asset_loc])],
        Some("catalog"),
        Some("buildhash"),
    )
}

fn build_two_bundle_catalog() -> Vec<u8> {
    let mut b = CatBuilder::new();
    let t = b.type_rec("UnityEngine.CoreModule, Version=0.0.0.0", "UnityEngine.GameObject");
    let bundle_a = b.location("a", "{RT}/StandaloneWindows64/a.bundle", ABP, U32_MAX, U32_MAX, t);
    let bundle_b = b.location("b", "{RT}/StandaloneWindows64/b.bundle", ABP, U32_MAX, U32_MAX, t);
    let deps = b.u32arr(&[bundle_a, bundle_b]);
    let asset = b.location(
        "Assets/Y.prefab",
        "Assets/Y.prefab",
        BAP,
        deps,
        U32_MAX,
        t,
    );
    b.finish_strings(
        &[(Some("Assets/Y.prefab"), vec![asset])],
        Some("catalog"),
        None,
    )
}

fn build_duplicate_key_catalog() -> Vec<u8> {
    let mut b = CatBuilder::new();
    let owner_a = b.bundle("{CAB-a}/bundle_a", "bundle_a");
    let owner_b = b.bundle("{CAB-b}/bundle_b", "bundle_b");
    let first = b.asset("Assets/Same.prefab", "0#/first", &[owner_a], "UnityEngine.GameObject");
    let second = b.asset("Assets/Same.prefab", "0#/second", &[owner_b], "UnityEngine.GameObject");
    b.finish_strings(
        &[
            (Some("Assets/Same.prefab"), vec![first]),
            (Some("Assets/Same.prefab"), vec![second]),
        ],
        Some("catalog"),
        Some("buildhash"),
    )
}

fn by_key(doc: &Value) -> BTreeMap<String, Value> {
    doc["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["key"].to_string(), r.clone()))
        .collect()
}

// =========================================================================
// Parser parity tests (test_catalog.py)
// =========================================================================

#[test]
fn internal_id_basename_and_bundle_file_rules() {
    assert_eq!(
        internal_id_basename("{RT}/StandaloneWindows64/abc.bundle"),
        "abc.bundle"
    );
    assert_eq!(internal_id_basename("a/b/c.bundle?v=1"), "c.bundle");
    assert_eq!(internal_id_basename("plain.bundle"), "plain.bundle");
    assert_eq!(internal_id_basename(r"a\b\d.bundle"), "d.bundle");
    assert_eq!(internal_id_basename("foo/"), "");

    let abro = Some(AbroInfo {
        hash: "0102030405060708090a0b0c0d0e0f10".into(),
        bundle_name: Some("fallback_name".into()),
        crc: 1,
        bundle_size: 2,
    });
    let mk = |iid: Option<&str>, abro: Option<AbroInfo>| CatalogLocation {
        offset: 0,
        primary_key: None,
        internal_id: iid.map(str::to_string),
        provider: Some(ABP.to_string()),
        dep_offsets: vec![],
        dep_hash: 0,
        abro,
        type_name: None,
    };

    // Non-empty internal_id ending in `/` MUST NOT fall back to abro.bundle_name!
    assert_eq!(mk(Some("foo/"), abro.clone()).bundle_file(), None);
    assert_eq!(mk(Some("foo/?q=1"), abro.clone()).bundle_file(), None);

    // Empty or None internal_id falls back to non-empty abro.bundle_name.
    assert_eq!(
        mk(Some(""), abro.clone()).bundle_file().as_deref(),
        Some("fallback_name")
    );
    assert_eq!(
        mk(None, abro).bundle_file().as_deref(),
        Some("fallback_name")
    );

    // Empty abro.bundle_name returns None.
    let empty_abro = Some(AbroInfo {
        hash: "00".repeat(16),
        bundle_name: Some(String::new()),
        crc: 0,
        bundle_size: 0,
    });
    assert_eq!(mk(Some(""), empty_abro).bundle_file(), None);
    assert_eq!(mk(None, None).bundle_file(), None);
}

#[test]
fn decode_keys_all_types_including_default_string_null_and_hash128() {
    let mut b = CatBuilder::new();
    let owner = b.bundle("{CAB}/bundle_k", "bundle_k");
    let loc_s = b.asset("s", "0#/s", &[owner], "UnityEngine.GameObject");
    let loc_i = b.asset("i", "0#/i", &[owner], "UnityEngine.GameObject");
    let loc_l = b.asset("l", "0#/l", &[owner], "UnityEngine.GameObject");
    let loc_b = b.asset("b", "0#/b", &[owner], "UnityEngine.GameObject");
    let loc_h = b.asset("h", "0#/h", &[owner], "UnityEngine.GameObject");
    let loc_ds = b.asset("ds", "0#/ds", &[owner], "UnityEngine.GameObject");
    let loc_ns = b.asset("ns", "0#/ns", &[owner], "UnityEngine.GameObject");

    // Unicode primary key check too
    let uni_pk = b.s_unicode("ハロー");
    let uni_iid = b.s("0#/u");
    let uni_pid = b.s(BAP);
    let uni_deps = b.u32arr(&[owner]);
    let uni_type = b.type_rec("mscorlib, Version=4.0.0.0", "UnityEngine.GameObject");
    let loc_u = b.location_raw(uni_pk, uni_iid, uni_pid, uni_deps, U32_MAX, uni_type);

    let k_str = b.string_key("hello");
    let k_int = b.int_key(42);
    let k_long = b.long_key(1_000_000_000_000);
    let k_bool = b.bool_key(true);
    let k_hash = b.hash128_key([1, 2, 3, 4]);
    let k_def_str = b.default_string_key();
    let k_null_str = b.null_encoded_string_key();
    let k_uni = b.string_key("uni");

    let bytes = b.finish_raw(
        &[
            (k_str, vec![loc_s]),
            (k_int, vec![loc_i]),
            (k_long, vec![loc_l]),
            (k_bool, vec![loc_b]),
            (k_hash, vec![loc_h]),
            (k_def_str, vec![loc_ds]),
            (k_null_str, vec![loc_ns]),
            (k_uni, vec![loc_u]),
        ],
        Some("catalog"),
        Some("bh"),
    );

    let cat = Catalog::read_bytes(&bytes).unwrap();
    assert!(cat.sha256_measured);
    assert!(cat.catalog_sha256().is_some());
    assert_eq!(cat.key_entries[0].0, CatalogKey::Str("hello".into()));
    assert_eq!(cat.key_entries[1].0, CatalogKey::Int(42));
    assert_eq!(cat.key_entries[2].0, CatalogKey::Int(1_000_000_000_000));
    assert_eq!(cat.key_entries[3].0, CatalogKey::Bool(true));
    assert_eq!(cat.key_entries[4].0, CatalogKey::Hash128([1, 2, 3, 4]));
    // Both default string and U32_MAX string offset decode to Null!
    assert_eq!(cat.key_entries[5].0, CatalogKey::Null);
    assert_eq!(cat.key_entries[6].0, CatalogKey::Null);
    // Second Null collides with first Null
    assert_eq!(cat.key_collisions, vec![CatalogKey::Null]);
    // Unicode primary key decoded properly
    assert_eq!(
        cat.locations[&loc_u].primary_key.as_deref(),
        Some("ハロー")
    );
    // Hash128 helpers
    assert_eq!(
        cat.key_entries[4].0.hash128_hex().as_deref(),
        Some("01000000020000000300000004000000")
    );
    assert_eq!(cat.key_entries[4].0.to_index_key(), "[1, 2, 3, 4]");
}

#[test]
fn derived_views_minimal_and_two_bundle() {
    let cat1 = Catalog::read_bytes(&build_minimal_catalog()).unwrap();
    assert_eq!(cat1.locator_id.as_deref(), Some("catalog"));
    assert_eq!(cat1.build_result_hash.as_deref(), Some("buildhash"));
    assert_eq!(
        cat1.bundle_deps_ordered(),
        vec![("abc.bundle".to_string(), vec![])]
    );
    assert_eq!(
        cat1.address_to_bundles(),
        vec![("Assets/X.prefab".to_string(), vec!["abc.bundle".to_string()])]
    );
    let bl1: Vec<String> = cat1
        .bundle_locations_ordered()
        .into_iter()
        .map(|(f, _)| f)
        .collect();
    assert_eq!(bl1, vec!["abc.bundle"]);

    let cat2 = Catalog::read_bytes(&build_two_bundle_catalog()).unwrap();
    assert_eq!(
        cat2.bundle_deps_ordered(),
        vec![("a.bundle".to_string(), vec!["b.bundle".to_string()])]
    );
    assert_eq!(
        cat2.address_to_bundles(),
        vec![(
            "Assets/Y.prefab".to_string(),
            vec!["a.bundle".to_string(), "b.bundle".to_string()]
        )]
    );
    assert_eq!(
        cat2.address_owner_bundles(),
        vec![("Assets/Y.prefab".to_string(), vec!["a.bundle".to_string()])]
    );
    let bl2: Vec<String> = cat2
        .bundle_locations_ordered()
        .into_iter()
        .map(|(f, _)| f)
        .collect();
    assert_eq!(bl2, vec!["a.bundle", "b.bundle"]);

    let al2 = cat2.asset_locations();
    assert_eq!(al2.len(), 1);
    assert_eq!(al2[0].0, "Assets/Y.prefab");
    assert_eq!(
        al2[0].1.as_deref(),
        Some("UnityEngine.CoreModule; UnityEngine.GameObject")
    );
    assert_eq!(al2[0].2, "a.bundle");

    let pt2 = cat2.address_provider_types();
    assert_eq!(
        pt2.get("Assets/Y.prefab").unwrap().0.as_deref(),
        Some(BAP)
    );
}

#[test]
fn asset_locations_skips_ownerless_first_occurrence_and_keeps_later_owned() {
    let mut b = CatBuilder::new();
    let owner = b.bundle("{CAB}/bundle_ok", "bundle_ok");
    let loose = b.asset("k1", "Assets/Shared.prefab", &[], "UnityEngine.GameObject");
    let owned = b.asset(
        "k2",
        "Assets/Shared.prefab",
        &[owner],
        "UnityEngine.Texture2D",
    );
    let cat = Catalog::read_bytes(&b.finish_strings(
        &[(Some("k1"), vec![loose]), (Some("k2"), vec![owned])],
        Some("catalog"),
        None,
    ))
    .unwrap();
    let al = cat.asset_locations();
    assert_eq!(al.len(), 1);
    assert_eq!(al[0].0, "Assets/Shared.prefab");
    assert_eq!(al[0].1.as_deref(), Some("mscorlib; UnityEngine.Texture2D"));
    assert_eq!(al[0].2, "bundle_ok");
}

#[test]
fn write_manifest_parity_and_determinism() {
    let tmp = TempDirGuard::new("manifest");

    // 1. Minimal catalog (0-dep owner preserved as `[]` in bundle_deps.json)
    let cat_min = Catalog::read_bytes(&build_minimal_catalog()).unwrap();
    let m_min = tmp.path().join("min");
    write_manifest(&cat_min, &m_min).unwrap();
    let bd_min_raw = fs::read_to_string(m_min.join("bundle_deps.json")).unwrap();
    assert_eq!(bd_min_raw, "{\n \"abc.bundle\": []\n}");
    let cj_min_raw = fs::read_to_string(m_min.join("catalog.json")).unwrap();
    assert!(cj_min_raw.contains("\n \"locator_id\": \"catalog\""));
    let cj_min: Value = serde_json::from_str(&cj_min_raw).unwrap();
    assert_eq!(cj_min["address_count"], 1);
    assert_eq!(cj_min["bundle_count"], 1);
    assert_eq!(cj_min["bundles"]["abc.bundle"]["bundle_name"], "abc.bundle");
    assert_eq!(cj_min["bundles"]["abc.bundle"]["crc"], 0);
    assert_eq!(cj_min["bundles"]["abc.bundle"]["size"], 0);
    assert_eq!(cj_min["bundles"]["abc.bundle"]["deps"], serde_json::json!([]));

    // 2. Two-bundle catalog (ABRO absent -> null fields in catalog.json, LF TSV)
    let cat_two = Catalog::read_bytes(&build_two_bundle_catalog()).unwrap();
    let m1 = tmp.path().join("m1");
    let m2 = tmp.path().join("m2");
    write_manifest(&cat_two, &m1).unwrap();
    write_manifest(&cat_two, &m2).unwrap();

    for name in ["catalog.json", "bundle_deps.json", "addresses.tsv"] {
        assert_eq!(fs::read(m1.join(name)).unwrap(), fs::read(m2.join(name)).unwrap());
    }
    let cj: Value = serde_json::from_str(&fs::read_to_string(m1.join("catalog.json")).unwrap()).unwrap();
    assert_eq!(cj["locator_id"], "catalog");
    assert!(cj["build_result_hash"].is_null());
    assert!(cj["bundles"]["a.bundle"]["bundle_name"].is_null());
    assert!(cj["bundles"]["a.bundle"]["hash"].is_null());
    assert!(cj["bundles"]["a.bundle"]["crc"].is_null());
    assert!(cj["bundles"]["a.bundle"]["size"].is_null());
    assert_eq!(cj["bundles"]["a.bundle"]["deps"], serde_json::json!(["b.bundle"]));
    assert_eq!(cj["bundles"]["b.bundle"]["deps"], serde_json::json!([]));

    let bd: Value =
        serde_json::from_str(&fs::read_to_string(m1.join("bundle_deps.json")).unwrap()).unwrap();
    assert_eq!(bd["a.bundle"], serde_json::json!(["b.bundle"]));

    let tsv = fs::read_to_string(m1.join("addresses.tsv")).unwrap();
    assert!(!tsv.contains('\r'), "addresses.tsv must use LF line endings");
    assert_eq!(
        tsv,
        format!("address\tprovider\towner_bundles\nAssets/Y.prefab\t{BAP}\ta.bundle\n")
    );
}

// =========================================================================
// Resource-locations v1 projection tests (test_catalog_locations.py)
// =========================================================================

#[test]
fn resource_locations_format_marker_and_measured_digest() {
    let tmp = TempDirGuard::new("rl_digest");
    let mut b = CatBuilder::new();
    let owner = b.bundle("{CAB-owner}/bundle_x", "bundle_x");
    let loc = b.asset("Assets/A.prefab", "0#/0", &[owner], "UnityEngine.GameObject");
    let bytes = b.finish_strings(
        &[(Some("Assets/A.prefab"), vec![loc])],
        Some("catalog"),
        Some("buildhash"),
    );
    let expected_sha = format!("{:x}", Sha256::digest(&bytes));
    let cat = Catalog::read_bytes(&bytes).unwrap();

    let dst = tmp.path().join("proj.json");
    write_resource_locations(&cat, &dst).unwrap();
    let raw = fs::read_to_string(&dst).unwrap();
    assert!(raw.ends_with('\n') && !raw.ends_with("\n\n"));

    let doc: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(doc["format"], RESOURCE_LOCATIONS_FORMAT);
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["catalog"]["locatorId"], "catalog");
    assert_eq!(doc["catalog"]["buildResultHash"], "buildhash");
    assert_eq!(doc["catalog"]["sha256"], expected_sha);
    assert_eq!(doc["catalog"]["sha256Basis"], SHA256_BASIS);
    assert_eq!(doc["catalog"]["keyCount"], 1);
    assert_eq!(doc["catalog"]["locationCount"], 1);
}

#[test]
fn resource_locations_refuses_unmeasured_digest_without_creating_parent_dir() {
    let tmp = TempDirGuard::new("rl_unmeasured");
    let cat = Catalog {
        locator_id: Some("catalog".into()),
        build_result_hash: Some("hash".into()),
        ..Default::default()
    };
    assert!(cat.catalog_sha256().is_none());
    let reason = preflight_refusal(&cat).unwrap();
    assert!(reason.contains("digest of the parsed bytes"));

    let dst = tmp.path().join("made").join("deeper").join("x.json");
    let err = write_resource_locations(&cat, &dst).unwrap_err();
    assert!(err.message.contains("digest of the parsed bytes"));
    assert!(!tmp.path().join("made").exists());
}

#[test]
fn resource_locations_preserves_distinct_keys_opaque_type_null_owner_and_competing_locs() {
    let tmp = TempDirGuard::new("rl_semantic");
    let mut b = CatBuilder::new();
    let shared = b.bundle("{CAB-shared}/bundle_shared", "bundle_shared");
    let owner_a = b.bundle("{CAB-a}/bundle_a", "bundle_a");
    let owner_b = b.bundle("{CAB-b}/bundle_b", "bundle_b");

    let tex = b.asset("Assets/Tex.png", "0#/1", &[shared], "UnityEngine.Texture2D");
    let mesh = b.asset("Assets/Mesh.obj", "0#/2", &[shared], "UnityEngine.Mesh");

    // Opaque location with U32_MAX type_off -> type: null
    let deps_shared = b.u32arr(&[shared]);
    let opaque = b.location(
        "{OPAQUE}",
        "d41d8cd98f00b204e9800998ecf8427e#0000",
        BAP,
        deps_shared,
        U32_MAX,
        U32_MAX,
    );

    // Ownerless location -> ownerBundle: null
    let loose = b.asset("Assets/Loose.prefab", "0#/9", &[], "UnityEngine.GameObject");

    // Competing locations for one key
    let loc_a = b.asset("Assets/Dup.prefab", "0#/a", &[owner_a], "UnityEngine.GameObject");
    let deps_b = b.u32arr(&[owner_b]);
    let t_scene = b.type_rec("mscorlib, Version=4.0.0.0", "UnityEngine.SceneManagement.Scene");
    let loc_b = b.location("Assets/Dup.prefab", "0#/b", SCENE_PROVIDER, deps_b, U32_MAX, t_scene);

    let bytes = b.finish_strings(
        &[
            (Some("Assets/Tex.png"), vec![tex]),
            (Some("Assets/Mesh.obj"), vec![mesh]),
            (Some("{OPAQUE}"), vec![opaque]),
            (Some("Assets/Loose.prefab"), vec![loose]),
            (Some("Assets/Dup.prefab"), vec![loc_a, loc_b]),
            (None, vec![loose]),
        ],
        Some("catalog"),
        Some("bh"),
    );
    let cat = Catalog::read_bytes(&bytes).unwrap();
    let dst = tmp.path().join("proj.json");
    write_resource_locations(&cat, &dst).unwrap();
    let doc: Value = serde_json::from_str(&fs::read_to_string(&dst).unwrap()).unwrap();
    assert_eq!(doc["catalog"]["keyCount"], 6);
    assert_eq!(doc["catalog"]["locationCount"], 7);

    let map = by_key(&doc);
    let tex_rec = &map[&encode_key(&CatalogKey::Str("Assets/Tex.png".into())).to_string()];
    let mesh_rec = &map[&encode_key(&CatalogKey::Str("Assets/Mesh.obj".into())).to_string()];
    assert_eq!(tex_rec["locations"][0]["type"], "mscorlib; UnityEngine.Texture2D");
    assert_eq!(mesh_rec["locations"][0]["type"], "mscorlib; UnityEngine.Mesh");
    assert_eq!(tex_rec["locations"][0]["ownerBundle"], "bundle_shared");
    assert_eq!(mesh_rec["locations"][0]["ownerBundle"], "bundle_shared");

    let opq_rec = &map[&encode_key(&CatalogKey::Str("{OPAQUE}".into())).to_string()];
    assert!(opq_rec["locations"][0]["type"].is_null());
    assert_eq!(opq_rec["locations"][0]["ownerBundle"], "bundle_shared");

    let loose_rec = &map[&encode_key(&CatalogKey::Str("Assets/Loose.prefab".into())).to_string()];
    assert!(loose_rec["locations"][0]["ownerBundle"].is_null());

    let dup_rec = &map[&encode_key(&CatalogKey::Str("Assets/Dup.prefab".into())).to_string()];
    let dup_locs = dup_rec["locations"].as_array().unwrap();
    assert_eq!(dup_locs.len(), 2);
    assert_eq!(dup_locs[0]["ownerBundle"], "bundle_a");
    assert_eq!(dup_locs[1]["ownerBundle"], "bundle_b");
    assert!(dup_locs[0]["provider"].as_str().unwrap().ends_with("BundledAssetProvider"));
    assert!(dup_locs[1]["provider"].as_str().unwrap().ends_with("SceneProvider"));

    let null_rec = &map[&encode_key(&CatalogKey::Null).to_string()];
    assert_eq!(null_rec["key"], serde_json::json!({"kind": "null", "value": null}));
}

#[test]
fn encode_key_covers_all_v1_tagged_variants() {
    assert_eq!(
        encode_key(&CatalogKey::Null),
        serde_json::json!({"kind": "null", "value": null})
    );
    assert_eq!(
        encode_key(&CatalogKey::Bool(true)),
        serde_json::json!({"kind": "boolean", "value": true})
    );
    assert_eq!(
        encode_key(&CatalogKey::Bool(false)),
        serde_json::json!({"kind": "boolean", "value": false})
    );
    assert_eq!(
        encode_key(&CatalogKey::Int(7)),
        serde_json::json!({"kind": "integer", "value": 7})
    );
    assert_eq!(
        encode_key(&CatalogKey::Str("abc".into())),
        serde_json::json!({"kind": "string", "value": "abc"})
    );
    assert_eq!(
        encode_key(&CatalogKey::Hash128([1, 2, 3, 4])),
        serde_json::json!({"kind": "hash128", "value": [1, 2, 3, 4]})
    );
}

#[test]
fn repeated_decoded_string_key_and_python_equal_bool_int_collisions() {
    let tmp = TempDirGuard::new("rl_collisions");

    // 1. Duplicate string key
    let cat_dup = Catalog::read_bytes(&build_duplicate_key_catalog()).unwrap();
    let lw = cat_dup.resources_last_wins();
    assert_eq!(lw.len(), 1);
    assert_eq!(
        cat_dup.locations[&lw[0].1[0]].internal_id.as_deref(),
        Some("0#/second")
    );
    assert_eq!(
        cat_dup.key_collisions,
        vec![CatalogKey::Str("Assets/Same.prefab".into())]
    );
    let reason = collision_refusal(&cat_dup).unwrap();
    assert!(reason.contains("1 repeated decoded key(s), first 'Assets/Same.prefab'"));
    let dst = tmp.path().join("dup_dir").join("proj.json");
    let err = write_resource_locations(&cat_dup, &dst).unwrap_err();
    assert_eq!(err.message, reason);
    assert!(!tmp.path().join("dup_dir").exists());

    // 2. Int(1) followed by Bool(true) -> collides, recording Bool(true)
    let mut b = CatBuilder::new();
    let owner_a = b.bundle("{CAB-a}/bundle_ba", "bundle_ba");
    let owner_b = b.bundle("{CAB-b}/bundle_bb", "bundle_bb");
    let int_loc = b.asset("Assets/I.prefab", "0#/i", &[owner_a], "UnityEngine.GameObject");
    let bool_loc = b.asset("Assets/B.prefab", "0#/b", &[owner_b], "UnityEngine.GameObject");
    let k1 = b.int_key(1);
    let kt = b.bool_key(true);
    let cat_bi = Catalog::read_bytes(&b.finish_raw(
        &[(k1, vec![int_loc]), (kt, vec![bool_loc])],
        Some("catalog"),
        Some("bh"),
    ))
    .unwrap();
    assert_eq!(cat_bi.resources_last_wins().len(), 1);
    assert_eq!(
        cat_bi.locations[&cat_bi.resources_last_wins()[0].1[0]]
            .internal_id
            .as_deref(),
        Some("0#/b")
    );
    assert_eq!(cat_bi.key_collisions, vec![CatalogKey::Bool(true)]);
    let reason_bi = collision_refusal(&cat_bi).unwrap();
    assert!(reason_bi.contains("1 repeated decoded key(s), first True;"));
    assert!(write_resource_locations(&cat_bi, &tmp.path().join("bi_rl.json")).is_err());
    assert!(write_bundle_dependencies(&cat_bi, &tmp.path().join("bi_bd.json")).is_err());

    // 3. Int(0) followed by Bool(false) -> collides, recording Bool(false)
    let mut b0 = CatBuilder::new();
    let owner_0 = b0.bundle("{CAB-0}/bundle_0", "bundle_0");
    let loc0 = b0.asset("Assets/Z.prefab", "0#/0", &[owner_0], "UnityEngine.GameObject");
    let k0 = b0.int_key(0);
    let kf = b0.bool_key(false);
    let k2 = b0.int_key(2);
    let kt2 = b0.bool_key(true);
    let cat_zero = Catalog::read_bytes(&b0.finish_raw(
        &[
            (k0, vec![loc0]),
            (kf, vec![loc0]),
            (k2, vec![loc0]),
            (kt2, vec![loc0]),
        ],
        Some("catalog"),
        Some("bh"),
    ))
    .unwrap();
    // Int(2) and Bool(true) do NOT collide; only Int(0) & Bool(false) collide.
    assert_eq!(cat_zero.key_collisions, vec![CatalogKey::Bool(false)]);
    assert_eq!(cat_zero.resources_last_wins().len(), 3);
    assert!(collision_refusal(&cat_zero)
        .unwrap()
        .contains("first False;"));

    // 4. Hash128 duplicate repr matches Python tuple format `(1, 2, 3, 4)`
    let mut bh = CatBuilder::new();
    let owner_h = bh.bundle("{CAB-h}/bundle_h", "bundle_h");
    let loch = bh.asset("Assets/H.prefab", "0#/h", &[owner_h], "UnityEngine.GameObject");
    let kh1 = bh.hash128_key([1, 2, 3, 4]);
    let kh2 = bh.hash128_key([1, 2, 3, 4]);
    let cat_h = Catalog::read_bytes(&bh.finish_raw(
        &[(kh1, vec![loch]), (kh2, vec![loch])],
        Some("catalog"),
        Some("bh"),
    ))
    .unwrap();
    assert!(collision_refusal(&cat_h)
        .unwrap()
        .contains("first (1, 2, 3, 4);"));

    // 5. Preflight checks collision BEFORE unmeasured digest
    let mut cat_both = cat_bi.clone();
    cat_both.sha256_measured = false;
    assert!(preflight_refusal(&cat_both)
        .unwrap()
        .contains("repeated decoded key"));
}

#[test]
fn projections_do_not_clobber_preexisting_impostor_tmp_files() {
    let tmp = TempDirGuard::new("impostor_tmp");
    let mut b = CatBuilder::new();
    let owner = b.bundle("{CAB}/bundle_t", "bundle_t");
    let loc = b.asset("Assets/T2.prefab", "0#/t", &[owner], "UnityEngine.GameObject");
    let cat = Catalog::read_bytes(&b.finish_strings(
        &[(Some("Assets/T2.prefab"), vec![loc])],
        Some("catalog"),
        Some("bh"),
    ))
    .unwrap();

    let rl_impostor = tmp.path().join("proj.json.tmp");
    fs::write(&rl_impostor, "not mine rl").unwrap();
    write_resource_locations(&cat, &tmp.path().join("proj.json")).unwrap();
    assert_eq!(fs::read_to_string(&rl_impostor).unwrap(), "not mine rl");

    let bd_impostor = tmp.path().join("deps.json.tmp");
    fs::write(&bd_impostor, "not mine bd").unwrap();
    write_bundle_dependencies(&cat, &tmp.path().join("deps.json")).unwrap();
    assert_eq!(fs::read_to_string(&bd_impostor).unwrap(), "not mine bd");
}

// =========================================================================
// Bundle-dependencies v1 projection tests (test_catalog_dependencies.py)
// =========================================================================

#[test]
fn bundle_dependencies_format_digest_refusal_and_determinism() {
    let tmp = TempDirGuard::new("bd_basic");
    let mut b = CatBuilder::new();
    let owner = b.bundle("{CAB-owner}/bundle_det", "bundle_det");
    let dep = b.bundle("{CAB-dep}/bundle_dep", "bundle_dep");
    let asset = b.asset("Assets/Det.prefab", "0#/d", &[owner, dep], "UnityEngine.GameObject");
    let bytes = b.finish_strings(
        &[(Some("Assets/Det.prefab"), vec![asset])],
        Some("catalog"),
        Some("buildhash"),
    );
    let expected_sha = format!("{:x}", Sha256::digest(&bytes));
    let cat = Catalog::read_bytes(&bytes).unwrap();

    let one = tmp.path().join("one.json");
    let two = tmp.path().join("two.json");
    write_bundle_dependencies(&cat, &one).unwrap();
    write_bundle_dependencies(&cat, &two).unwrap();
    assert_eq!(fs::read(&one).unwrap(), fs::read(&two).unwrap());

    let raw = fs::read_to_string(&one).unwrap();
    assert!(raw.ends_with('\n') && !raw.ends_with("\n\n"));
    let doc: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(doc["format"], BUNDLE_DEPENDENCIES_FORMAT);
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["catalog"]["sha256"], expected_sha);
    assert_eq!(doc["catalog"]["sha256Basis"], SHA256_BASIS);

    // Unmeasured refusal leaves parent dir absent
    let unmeasured = Catalog {
        locator_id: Some("catalog".into()),
        build_result_hash: Some("hash".into()),
        ..Default::default()
    };
    let absent = tmp.path().join("unmade").join("deps.json");
    assert!(write_bundle_dependencies(&unmeasured, &absent)
        .unwrap_err()
        .message
        .contains("digest of the parsed bytes"));
    assert!(!tmp.path().join("unmade").exists());
}

#[test]
fn bundle_dependencies_all_edge_cases_and_owner_sources() {
    let tmp = TempDirGuard::new("bd_edges");
    let mut b = CatBuilder::new();
    let t_scene = b.type_rec("mscorlib, Version=4.0.0.0", "UnityEngine.SceneManagement.Scene");
    let t_go = b.type_rec("mscorlib, Version=4.0.0.0", "UnityEngine.GameObject");

    let owner = b.bundle("{CAB-owner}/bundle_owner", "bundle_owner");
    let dep_b = b.bundle("{CAB-b}/bundle_b", "bundle_b");
    let dep_c = b.bundle("{CAB-c}/bundle_c", "bundle_c");
    let bundle_self = b.bundle("{CAB-self}/bundle_self", "bundle_self");
    let scene = b.location("Assets/Scene.unity", "0#/s", SCENE_PROVIDER, U32_MAX, U32_MAX, t_scene);
    // Bundle location with empty internal_id and no ABRO -> bundle-filename-unresolved
    let unresolved = b.location("primary", "", ABP, U32_MAX, U32_MAX, t_go);
    // Bundle location with non-empty internal_id ending in '/' AND valid ABRO -> still unresolved!
    let abro_ignored = b.abro("ignored_fallback", [1, 2, 3, 4], 0, 0);
    let unresolved_slash = b.location("slash", "dir/", ABP, U32_MAX, abro_ignored, t_go);

    // Bundle location declaring a non-bundle dep -> ownerSource "self-bundle", ownerOrdinal null, incomplete
    let abro_ws = b.abro("bundle_with_scene", [1, 2, 3, 4], 0, 0);
    let deps_scene = b.u32arr(&[scene]);
    let bundle_with_scene = b.location(
        "bundle_with_scene",
        "{CAB-self}/bundle_with_scene",
        ABP,
        deps_scene,
        abro_ws,
        t_go,
    );

    // 1. Two competing locations under one key with different dep orders
    let multi_0 = b.asset("Assets/Multi.prefab", "0#/x", &[owner, dep_c, dep_b], "UnityEngine.GameObject");
    let multi_1 = b.asset("Assets/Multi.prefab", "0#/y", &[owner, dep_b], "UnityEngine.GameObject");

    // 2. Owner ordinal after unknown edge: [scene, owner, dep_b]
    let late = b.asset("Assets/Late.prefab", "0#/l", &[scene, owner, dep_b], "UnityEngine.GameObject");

    // 3. Mixed known + unknown edges: [owner, unresolved, unresolved_slash, dep_c, scene]
    let mixed = b.asset(
        "Assets/Mixed.prefab",
        "0#/m",
        &[owner, unresolved, unresolved_slash, dep_c, scene],
        "UnityEngine.GameObject",
    );

    // 4. Duplicate bundle edges preserved: [owner, owner]
    let repeated = b.asset("Assets/Rep.prefab", "0#/r", &[owner, owner], "UnityEngine.GameObject");

    // 5. Asset without dependencies (complete & ownerless)
    let loose = b.asset("Assets/Loose.prefab", "0#/9", &[], "UnityEngine.GameObject");

    // 6. Asset with only non-bundle dependency (incomplete & ownerless)
    let only_scene = b.asset("Assets/OnlyScene.prefab", "0#/o", &[scene], "UnityEngine.GameObject");

    let bytes = b.finish_strings(
        &[
            (Some("Assets/Multi.prefab"), vec![multi_0, multi_1]),
            (Some("bundle_self"), vec![bundle_self]),
            (Some("bundle_with_scene"), vec![bundle_with_scene]),
            (Some("Assets/Late.prefab"), vec![late]),
            (Some("Assets/Mixed.prefab"), vec![mixed]),
            (Some("Assets/Rep.prefab"), vec![repeated]),
            (Some("Assets/Loose.prefab"), vec![loose]),
            (Some("Assets/OnlyScene.prefab"), vec![only_scene]),
            (None, vec![loose]),
        ],
        Some("catalog"),
        Some("buildhash"),
    );

    let cat = Catalog::read_bytes(&bytes).unwrap();
    let dst = tmp.path().join("deps.json");
    write_bundle_dependencies(&cat, &dst).unwrap();
    let doc: Value = serde_json::from_str(&fs::read_to_string(&dst).unwrap()).unwrap();
    let map = by_key(&doc);

    // Multi
    let multi_locs = map[&encode_key(&CatalogKey::Str("Assets/Multi.prefab".into())).to_string()]
        ["locations"]
        .as_array()
        .unwrap();
    assert_eq!(multi_locs[0]["ordinal"], 0);
    assert_eq!(multi_locs[1]["ordinal"], 1);
    assert_eq!(
        multi_locs[0]["remainingDependencies"],
        serde_json::json!(["bundle_c", "bundle_b"])
    );
    assert_eq!(
        multi_locs[1]["remainingDependencies"],
        serde_json::json!(["bundle_b"])
    );

    // Self-bundle without deps
    let self_loc = &map[&encode_key(&CatalogKey::Str("bundle_self".into())).to_string()]["locations"][0];
    assert_eq!(self_loc["owner"], "bundle_self");
    assert_eq!(self_loc["ownerSource"], "self-bundle");
    assert!(self_loc["ownerOrdinal"].is_null());
    assert_eq!(self_loc["remainingDependencies"], serde_json::json!([]));
    assert_eq!(self_loc["dependencies"], serde_json::json!([]));
    assert_eq!(self_loc["dependenciesComplete"], true);

    // Self-bundle WITH non-bundle dep
    let bws_loc =
        &map[&encode_key(&CatalogKey::Str("bundle_with_scene".into())).to_string()]["locations"][0];
    assert_eq!(bws_loc["owner"], "bundle_with_scene");
    assert_eq!(bws_loc["ownerSource"], "self-bundle");
    assert!(bws_loc["ownerOrdinal"].is_null());
    assert_eq!(bws_loc["remainingDependencies"], serde_json::json!([]));
    assert_eq!(bws_loc["dependenciesComplete"], false);
    assert_eq!(
        bws_loc["dependencies"],
        serde_json::json!([{"ordinal": 0, "kind": "unknown", "reason": NOT_A_BUNDLE}])
    );

    // ownerOrdinal after unknown edge
    let late_loc =
        &map[&encode_key(&CatalogKey::Str("Assets/Late.prefab".into())).to_string()]["locations"][0];
    assert_eq!(late_loc["owner"], "bundle_owner");
    assert_eq!(late_loc["ownerSource"], "dependency");
    assert_eq!(late_loc["ownerOrdinal"], 1);
    assert_eq!(
        late_loc["remainingDependencies"],
        serde_json::json!(["bundle_b"])
    );
    assert_eq!(late_loc["dependenciesComplete"], false);

    // Mixed known + both unknown reasons (including trailing-slash non-fallback!)
    let mixed_loc =
        &map[&encode_key(&CatalogKey::Str("Assets/Mixed.prefab".into())).to_string()]["locations"][0];
    assert_eq!(mixed_loc["owner"], "bundle_owner");
    assert_eq!(mixed_loc["ownerOrdinal"], 0);
    assert_eq!(
        mixed_loc["remainingDependencies"],
        serde_json::json!(["bundle_c"])
    );
    assert_eq!(mixed_loc["dependenciesComplete"], false);
    assert_eq!(
        mixed_loc["dependencies"],
        serde_json::json!([
            {"ordinal": 0, "kind": "bundle", "bundle": "bundle_owner"},
            {"ordinal": 1, "kind": "unknown", "reason": UNRESOLVED_BUNDLE_FILE},
            {"ordinal": 2, "kind": "unknown", "reason": UNRESOLVED_BUNDLE_FILE},
            {"ordinal": 3, "kind": "bundle", "bundle": "bundle_c"},
            {"ordinal": 4, "kind": "unknown", "reason": NOT_A_BUNDLE}
        ])
    );

    // Duplicate bundle dep edges preserved
    let rep_loc =
        &map[&encode_key(&CatalogKey::Str("Assets/Rep.prefab".into())).to_string()]["locations"][0];
    assert_eq!(rep_loc["owner"], "bundle_owner");
    assert_eq!(rep_loc["ownerOrdinal"], 0);
    assert_eq!(
        rep_loc["remainingDependencies"],
        serde_json::json!(["bundle_owner"])
    );
    assert_eq!(
        rep_loc["dependencies"],
        serde_json::json!([
            {"ordinal": 0, "kind": "bundle", "bundle": "bundle_owner"},
            {"ordinal": 1, "kind": "bundle", "bundle": "bundle_owner"}
        ])
    );
    assert_eq!(rep_loc["dependenciesComplete"], true);

    // Loose (ownerless & complete)
    let loose_loc =
        &map[&encode_key(&CatalogKey::Str("Assets/Loose.prefab".into())).to_string()]["locations"][0];
    assert!(loose_loc["owner"].is_null());
    assert!(loose_loc["ownerSource"].is_null());
    assert!(loose_loc["ownerOrdinal"].is_null());
    assert_eq!(loose_loc["dependenciesComplete"], true);

    // OnlyScene (ownerless & incomplete)
    let only_scene_loc =
        &map[&encode_key(&CatalogKey::Str("Assets/OnlyScene.prefab".into())).to_string()]
            ["locations"][0];
    assert!(only_scene_loc["owner"].is_null());
    assert!(only_scene_loc["ownerSource"].is_null());
    assert!(only_scene_loc["ownerOrdinal"].is_null());
    assert_eq!(only_scene_loc["dependenciesComplete"], false);
    assert_eq!(only_scene_loc["dependencies"][0]["reason"], NOT_A_BUNDLE);

    // Null key preserved
    let null_rec = &map[&encode_key(&CatalogKey::Null).to_string()];
    assert_eq!(null_rec["key"], serde_json::json!({"kind": "null", "value": null}));
}

// =========================================================================
// bundle_sources.json v1 report tests (test_asset_index_l0.py)
// =========================================================================

#[test]
fn write_bundle_sources_report_full_schema_explicit_nulls_and_sorting() {
    let tmp = TempDirGuard::new("bundle_sources");

    // 1. End-to-end with real parser + resolve_bundle_sources_with_sound
    let mut b = CatBuilder::new();
    let t = b.type_rec("UnityEngine.CoreModule, Version=0.0.0.0", "UnityEngine.TextAsset");
    let abro_inst = b.abro("bn_inst", [0xaa; 4], 10, 100);
    let b_inst = b.location(
        "inst",
        "https://assets/6.13.5/StandaloneWindows64/inst.bundle",
        ABP,
        U32_MAX,
        abro_inst,
        t,
    );
    let abro_rem = b.abro("bn_rem", [0xdd; 4], 40, 400);
    let b_rem = b.location(
        "rem",
        "https://assets/6.13.5/StandaloneWindows64/rem.bundle",
        ABP,
        U32_MAX,
        abro_rem,
        t,
    );
    let abro_snd = b.abro("bn_snd", [0xee; 4], 50, 500);
    let b_snd = b.location(
        "snd",
        "https://assets/6.13.5/StandaloneWindows64/snd.bundle",
        ABP,
        U32_MAX,
        abro_snd,
        t,
    );
    let a_inst = b.asset("Assets/Inst.bytes", "Assets/Inst.bytes", &[b_inst], "UnityEngine.TextAsset");
    let a_rem = b.asset("Assets/Rem.bytes", "Assets/Rem.bytes", &[b_rem], "UnityEngine.TextAsset");
    let a_snd = b.asset("Sound/SV0055.acb", "Sound/SV0055.acb", &[b_snd], "UnityEngine.TextAsset");
    let cat_bytes = b.finish_strings(
        &[
            (Some("Assets/Inst.bytes"), vec![a_inst]),
            (Some("Assets/Rem.bytes"), vec![a_rem]),
            (Some("Sound/SV0055.acb"), vec![a_snd]),
        ],
        Some("AddressablesMainContentCatalog"),
        Some("bhash-1"),
    );
    let cat_path = tmp.path().join("catalog.bin");
    fs::write(&cat_path, &cat_bytes).unwrap();
    let cat = Catalog::read_bytes(&cat_bytes).unwrap();

    let sw = tmp.path().join("StandaloneWindows64");
    fs::create_dir_all(&sw).unwrap();
    fs::write(sw.join("inst.bundle"), b"UnityFS-inst").unwrap();

    let sound_dir = tmp.path().join("Sound");
    fs::create_dir_all(&sound_dir).unwrap();
    fs::write(sound_dir.join(sound_file_hash_name("Sound/SV0055.acb")), b"@UTF").unwrap();

    let enc = encrypt_local_assets_json(
        &["inst.bundle".to_string(), "snd.bundle".to_string()],
        false,
    );
    let list_file = tmp.path().join("local_list.enc");
    fs::write(&list_file, &enc).unwrap();
    let la = load_local_assets_list(None, None, Some(&list_file));

    let sel = select_effective_catalog(
        None,
        Some(&cat_path),
        &Default::default(),
        &CacheRoots::default(),
        None,
    )
    .unwrap();
    let rep = resolve_bundle_sources_with_sound(
        &cat,
        Some(&sw),
        &CacheRoots::default(),
        Some(&la),
        Some(&sound_dir),
        "global",
    );

    let impostor = tmp.path().join("bundle_sources.json.tmp");
    fs::write(&impostor, "untouched").unwrap();
    let out_path = tmp.path().join("sub").join("bundle_sources.json");
    write_bundle_sources_report(&sel, &rep, &out_path).unwrap();
    assert_eq!(fs::read_to_string(&impostor).unwrap(), "untouched");

    let raw = fs::read_to_string(&out_path).unwrap();
    assert!(raw.ends_with('\n') && !raw.ends_with("\n\n"));
    assert!(raw.contains("\n \"format\": \"hbrip.catalog.bundle-sources\","));

    let doc: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(doc["format"], BUNDLE_SOURCES_FORMAT);
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["catalog"]["source"], "user");
    assert_eq!(doc["routing"]["discrepancyCount"], 1);
    assert_eq!(doc["routing"]["discrepancySummary"]["listedLocalNotOnDisk"], 1);
    assert_eq!(
        doc["routing"]["discrepancySummary"]["listedLocalMatchedSoundFile"],
        1
    );
    assert_eq!(doc["routing"]["discrepancySummary"]["onDiskNotListed"], 0);

    // 2. Explicit null verification for ALL nullable fields + sorting of discrepancies/bundles/counts
    let sel_nulls = EffectiveCatalogSelection {
        catalog_path: PathBuf::from("catalog.bin"),
        catalog_source: CatalogSource::Installed,
        asset_hash: None,
        installed_asset_hash: None,
        asset_version: None,
        catalog_digest: "deadbeef".repeat(8),
        possibly_stale: true,
        stale_reason: None,
        channel: "global".into(),
        build_id: None,
    };
    let mut bundles = BTreeMap::new();
    for name in ["z.bundle", "a.bundle"] {
        bundles.insert(
            name.to_string(),
            BundleSourceRecord {
                bundle_file: name.to_string(),
                logical_name: name.to_string(),
                internal_id: None,
                is_remote_internal_id: true,
                catalog_hash: None,
                catalog_crc: 0,
                catalog_size: 0,
                identity: [0u8; 32],
                availability: Availability::RemoteOnly,
                source_kind: None,
                local_path: None,
                relative_path: None,
                file_size: None,
                mtime_ns: None,
                listed_local: None,
            },
        );
    }
    let mut counts = BTreeMap::new();
    counts.insert("remote_only".to_string(), 2usize);
    counts.insert("installed".to_string(), 0usize);

    let rep_nulls = BundleResolutionReport {
        bundles,
        local_assets: LocalAssetsListResult {
            available: false,
            files: BTreeSet::new(),
            source_path: None,
            raw_sha256: None,
            plain_sha256: None,
            error: None,
        },
        discrepancies: vec![
            RoutingDiscrepancy {
                bundle_file: "z.bundle".into(),
                kind: "on_disk_not_listed".into(),
                has_sound_file: false,
                sound_address: None,
            },
            RoutingDiscrepancy {
                bundle_file: "a.bundle".into(),
                kind: "listed_local_not_on_disk".into(),
                has_sound_file: false,
                sound_address: None,
            },
        ],
        routing_mode: "file_existence_approx".into(),
        counts_by_availability: counts,
    };

    let null_out = tmp.path().join("nulls.json");
    write_bundle_sources_report(&sel_nulls, &rep_nulls, &null_out).unwrap();
    let null_raw = fs::read_to_string(&null_out).unwrap();
    let ndoc: Value = serde_json::from_str(&null_raw).unwrap();

    // Every nullable field MUST be present with value null
    let cat_obj = ndoc["catalog"].as_object().unwrap();
    for key in [
        "assetHash",
        "installedAssetHash",
        "assetVersion",
        "staleReason",
        "buildId",
    ] {
        assert!(cat_obj.contains_key(key), "missing catalog.{key}");
        assert!(cat_obj[key].is_null(), "catalog.{key} must be null");
    }
    let routing_obj = ndoc["routing"].as_object().unwrap();
    for key in ["localAssetsListSha256", "localAssetsListError"] {
        assert!(routing_obj.contains_key(key), "missing routing.{key}");
        assert!(routing_obj[key].is_null(), "routing.{key} must be null");
    }

    // Discrepancies sorted by bundle name and soundAddress explicitly null
    let discs = ndoc["discrepancies"].as_array().unwrap();
    assert_eq!(discs[0]["bundle"], "a.bundle");
    assert_eq!(discs[1]["bundle"], "z.bundle");
    assert!(discs[0].as_object().unwrap().contains_key("soundAddress"));
    assert!(discs[0]["soundAddress"].is_null());

    // Bundles sorted by bundleFile and all nullable fields explicitly null
    let bnds = ndoc["bundles"].as_array().unwrap();
    assert_eq!(bnds[0]["bundleFile"], "a.bundle");
    assert_eq!(bnds[1]["bundleFile"], "z.bundle");
    let b0 = bnds[0].as_object().unwrap();
    for key in [
        "internalId",
        "hash",
        "source",
        "relativePath",
        "fileSize",
        "listedLocal",
    ] {
        assert!(b0.contains_key(key), "missing bundles[0].{key}");
        assert!(b0[key].is_null(), "bundles[0].{key} must be null");
    }

    // countsByAvailability sorted alphabetically ("installed" before "remote_only")
    let idx_installed = null_raw.find("\"installed\"").unwrap();
    let idx_remote = null_raw.find("\"remote_only\"").unwrap();
    assert!(idx_installed < idx_remote);
}
