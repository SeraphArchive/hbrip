//! Human-readable catalog manifest writer mirroring `hbrip/catalog.py:write_manifest`.
//!
//! Writes the three default catalog manifest artifacts into `out_dir`:
//! * `catalog.json` — bundle-centric summary (ABRO metadata + dependency list, 1-space indent)
//! * `bundle_deps.json` — owner bundle -> dependency bundles map (1-space indent)
//! * `addresses.tsv` — sorted UTF-8 LF TSV (`address\tprovider\towner_bundles`)

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use hbr_asset_types::{AssetError, AssetResult};
use serde::ser::SerializeMap;
use serde::Serialize;
use serde_json::ser::PrettyFormatter;

use crate::parser::{Catalog, CatalogKey};

struct OrderedMap<'a, K, V>(&'a [(K, V)]);

impl<K: Serialize, V: Serialize> Serialize for OrderedMap<'_, K, V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

#[derive(Serialize)]
struct BundleManifestEntry<'a> {
    bundle_name: Option<&'a str>,
    hash: Option<&'a str>,
    crc: Option<u32>,
    size: Option<u64>,
    deps: &'a [String],
}

#[derive(Serialize)]
struct CatalogManifestDoc<'a> {
    locator_id: Option<&'a str>,
    build_result_hash: Option<&'a str>,
    address_count: usize,
    bundle_count: usize,
    bundles: OrderedMap<'a, String, BundleManifestEntry<'a>>,
}

fn to_pretty_json_1space<T: Serialize>(value: &T) -> AssetResult<Vec<u8>> {
    let mut buf = Vec::new();
    let formatter = PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    value
        .serialize(&mut ser)
        .map_err(|e| AssetError::internal(format!("failed to serialize catalog manifest: {e}")))?;
    Ok(buf)
}

/// Write `catalog.json`, `bundle_deps.json`, and `addresses.tsv` into `out_dir`.
pub fn write_manifest(cat: &Catalog, out_dir: &Path) -> AssetResult<PathBuf> {
    fs::create_dir_all(out_dir)?;

    let deps_ordered = cat.bundle_deps_ordered();
    let deps_lookup: HashMap<&str, &[String]> = deps_ordered
        .iter()
        .map(|(owner, deps)| (owner.as_str(), deps.as_slice()))
        .collect();

    let bundle_locs = cat.bundle_locations_ordered();
    let bundles_ordered: Vec<(String, BundleManifestEntry<'_>)> = bundle_locs
        .iter()
        .map(|(file, loc)| {
            let abro = loc.abro.as_ref();
            let entry = BundleManifestEntry {
                bundle_name: abro.and_then(|a| a.bundle_name.as_deref()),
                hash: abro.map(|a| a.hash.as_str()),
                crc: abro.map(|a| a.crc),
                size: abro.map(|a| a.bundle_size),
                deps: deps_lookup.get(file.as_str()).copied().unwrap_or(&[]),
            };
            (file.clone(), entry)
        })
        .collect();

    let address_count = cat
        .resources_last_wins()
        .iter()
        .filter(|(k, _)| matches!(k, CatalogKey::Str(_)))
        .count();

    let catalog_doc = CatalogManifestDoc {
        locator_id: cat.locator_id.as_deref(),
        build_result_hash: cat.build_result_hash.as_deref(),
        address_count,
        bundle_count: bundles_ordered.len(),
        bundles: OrderedMap(&bundles_ordered),
    };

    let catalog_bytes = to_pretty_json_1space(&catalog_doc)?;
    fs::write(out_dir.join("catalog.json"), catalog_bytes)?;

    let bundle_deps_bytes = to_pretty_json_1space(&OrderedMap(&deps_ordered))?;
    fs::write(out_dir.join("bundle_deps.json"), bundle_deps_bytes)?;

    let prov_type = cat.address_provider_types();
    let mut owners = cat.address_owner_bundles();
    owners.sort_by(|a, b| a.0.cmp(&b.0));

    let mut tsv = String::from("address\tprovider\towner_bundles\n");
    for (key, owner_list) in &owners {
        let prov = prov_type
            .get(key)
            .and_then(|(p, _)| p.as_deref())
            .unwrap_or("");
        let _ = writeln!(tsv, "{key}\t{prov}\t{}", owner_list.join(","));
    }
    fs::write(out_dir.join("addresses.tsv"), tsv.as_bytes())?;

    Ok(out_dir.to_path_buf())
}
