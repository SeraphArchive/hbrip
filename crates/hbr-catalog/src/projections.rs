//! Versioned machine-readable catalog projections mirroring:
//! * `hbrip/catalog_locations.py` (`hbrip.catalog.resource-locations` v1)
//! * `hbrip/catalog_dependencies.py` (`hbrip.catalog.bundle-dependencies` v1)
//! * `hbrip/sources.py:write_bundle_sources_report` (`hbrip.catalog.bundle-sources` v1)

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use hbr_asset_types::{AssetError, AssetResult};
use serde::ser::SerializeStruct;
use serde::Serialize;
use serde_json::ser::PrettyFormatter;

use crate::parser::{Catalog, CatalogKey, CatalogLocation};
use crate::sources::{BundleResolutionReport, EffectiveCatalogSelection};

pub const RESOURCE_LOCATIONS_FORMAT: &str = "hbrip.catalog.resource-locations";
pub const RESOURCE_LOCATIONS_SCHEMA_VERSION: u32 = 1;

pub const BUNDLE_DEPENDENCIES_FORMAT: &str = "hbrip.catalog.bundle-dependencies";
pub const BUNDLE_DEPENDENCIES_SCHEMA_VERSION: u32 = 1;

pub const BUNDLE_SOURCES_FORMAT: &str = "hbrip.catalog.bundle-sources";
pub const BUNDLE_SOURCES_SCHEMA_VERSION: u32 = 1;

pub const NOT_A_BUNDLE: &str = "not-a-bundle-location";
pub const UNRESOLVED_BUNDLE_FILE: &str = "bundle-filename-unresolved";

pub const SHA256_BASIS: &str = "catalog.bin bytes parsed";

const UNMEASURED_DIGEST_REFUSAL: &str =
    "catalog projection needs a digest of the parsed bytes; load the catalog with Catalog.read_binary/read_bytes";

static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

/// Encode a decoded catalog key into its v1 tagged JSON representation without
/// collapsing distinct types (`boolean` vs `integer`, `hash128`, `null`, `string`).
pub fn encode_key(key: &CatalogKey) -> serde_json::Value {
    match key {
        CatalogKey::Null => serde_json::json!({ "kind": "null", "value": serde_json::Value::Null }),
        CatalogKey::Bool(b) => serde_json::json!({ "kind": "boolean", "value": b }),
        CatalogKey::Int(n) => serde_json::json!({ "kind": "integer", "value": n }),
        CatalogKey::Str(s) => serde_json::json!({ "kind": "string", "value": s }),
        CatalogKey::Hash128(words) => serde_json::json!({ "kind": "hash128", "value": words }),
    }
}

struct EncodedKeyRef<'a>(&'a CatalogKey);

impl Serialize for EncodedKeyRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut st = serializer.serialize_struct("EncodedKey", 2)?;
        match self.0 {
            CatalogKey::Null => {
                st.serialize_field("kind", "null")?;
                st.serialize_field("value", &None::<()>)?;
            }
            CatalogKey::Bool(b) => {
                st.serialize_field("kind", "boolean")?;
                st.serialize_field("value", b)?;
            }
            CatalogKey::Int(n) => {
                st.serialize_field("kind", "integer")?;
                st.serialize_field("value", n)?;
            }
            CatalogKey::Str(s) => {
                st.serialize_field("kind", "string")?;
                st.serialize_field("value", s)?;
            }
            CatalogKey::Hash128(words) => {
                st.serialize_field("kind", "hash128")?;
                st.serialize_field("value", words)?;
            }
        }
        st.end()
    }
}

/// Reason a projection must be refused due to duplicate decoded keys, or `None`
/// when `cat` has no key collisions.
pub fn collision_refusal(cat: &Catalog) -> Option<String> {
    let first = cat.key_collisions.first()?;
    Some(format!(
        "catalog projection refused: the key list contains {} repeated decoded key(s), first {}; Catalog.resources keeps only the last occurrence, so earlier locations cannot be projected without loss",
        cat.key_collisions.len(),
        first.py_repr(),
    ))
}

/// Reason any opt-in projection of `cat` must be refused, or `None`.
///
/// Checks `collision_refusal` first and then whether `cat` carries a measured
/// SHA-256 digest of parsed bytes. Performs zero filesystem I/O.
pub fn preflight_refusal(cat: &Catalog) -> Option<String> {
    if let Some(reason) = collision_refusal(cat) {
        return Some(reason);
    }
    if cat.catalog_sha256().is_none() {
        return Some(UNMEASURED_DIGEST_REFUSAL.to_string());
    }
    None
}

/// One declared direct dependency edge of a catalog location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DependencyEdge {
    Bundle {
        ordinal: usize,
        bundle: String,
    },
    Unknown {
        ordinal: usize,
        reason: &'static str,
    },
}

impl Serialize for DependencyEdge {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut st = serializer.serialize_struct("DependencyEdge", 3)?;
        match self {
            Self::Bundle { ordinal, bundle } => {
                st.serialize_field("ordinal", ordinal)?;
                st.serialize_field("kind", "bundle")?;
                st.serialize_field("bundle", bundle)?;
            }
            Self::Unknown { ordinal, reason } => {
                st.serialize_field("ordinal", ordinal)?;
                st.serialize_field("kind", "unknown")?;
                st.serialize_field("reason", reason)?;
            }
        }
        st.end()
    }
}

/// Classify every declared direct dependency of `loc`, in declared order.
pub fn dependency_edges(cat: &Catalog, loc: &CatalogLocation) -> Vec<DependencyEdge> {
    let mut edges = Vec::with_capacity(loc.dep_offsets.len());
    for (ordinal, &dep_off) in loc.dep_offsets.iter().enumerate() {
        let Some(dep) = cat.locations.get(&dep_off) else {
            edges.push(DependencyEdge::Unknown {
                ordinal,
                reason: NOT_A_BUNDLE,
            });
            continue;
        };
        if !dep.is_bundle() {
            edges.push(DependencyEdge::Unknown {
                ordinal,
                reason: NOT_A_BUNDLE,
            });
            continue;
        }
        match dep.bundle_file() {
            Some(name) => edges.push(DependencyEdge::Bundle {
                ordinal,
                bundle: name,
            }),
            None => edges.push(DependencyEdge::Unknown {
                ordinal,
                reason: UNRESOLVED_BUNDLE_FILE,
            }),
        }
    }
    edges
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectionCatalogHeader<'a> {
    locator_id: Option<&'a str>,
    build_result_hash: Option<&'a str>,
    sha256: &'a str,
    sha256_basis: &'static str,
    key_count: usize,
    location_count: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceLocationRecord<'a> {
    provider: Option<&'a str>,
    #[serde(rename = "type")]
    type_name: Option<&'a str>,
    owner_bundle: Option<String>,
}

#[derive(Serialize)]
struct ResourceLocationsEntry<'a> {
    key: EncodedKeyRef<'a>,
    locations: Vec<ResourceLocationRecord<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BundleDepLocationRecord<'a> {
    ordinal: usize,
    owner: Option<String>,
    owner_source: Option<&'static str>,
    owner_ordinal: Option<usize>,
    remaining_dependencies: Vec<&'a str>,
    dependencies_complete: bool,
    dependencies: &'a [DependencyEdge],
}

#[derive(Serialize)]
struct BundleDepsEntry<'a> {
    key: EncodedKeyRef<'a>,
    locations: Vec<BundleDepLocationRecord<'a>>,
}

fn next_temp_nonce() -> u64 {
    let seq = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ pid.rotate_left(32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn create_exclusive_temp(dst: &Path) -> AssetResult<(File, PathBuf)> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let fname = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "projection".to_string());

    for _ in 0..128 {
        let nonce = next_temp_nonce();
        let candidate = parent.join(format!(".{fname}.{nonce:x}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(AssetError::from(err)),
        }
    }
    Err(AssetError::io(format!(
        "failed to create unique temporary file beside {}",
        dst.display()
    )))
}

fn replace_file_safely(tmp: &Path, dst: &Path) -> AssetResult<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src_w: Vec<u16> = tmp
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = dst
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_file(tmp);
        Err(AssetError::io(format!(
            "failed to replace {}: {err}",
            dst.display()
        )))
    }
    #[cfg(not(windows))]
    {
        if let Err(err) = fs::rename(tmp, dst) {
            let _ = fs::remove_file(tmp);
            return Err(AssetError::io(format!(
                "failed to replace {}: {err}",
                dst.display()
            )));
        }
        Ok(())
    }
}

fn write_atomic_with<F>(dst: &Path, write_fn: F) -> AssetResult<PathBuf>
where
    F: FnOnce(&mut BufWriter<File>) -> AssetResult<()>,
{
    let (file, tmp_path) = create_exclusive_temp(dst)?;
    let write_result = {
        let mut writer = BufWriter::new(file);
        let res = write_fn(&mut writer);
        match res {
            Ok(()) => writer.flush().map_err(AssetError::from),
            Err(err) => Err(err),
        }
    };
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    replace_file_safely(&tmp_path, dst)?;
    Ok(dst.to_path_buf())
}

fn map_json_err(err: serde_json::Error) -> AssetError {
    AssetError::internal(format!("failed to serialize catalog projection JSON: {err}"))
}

/// Write `hbrip.catalog.resource-locations` v1 atomically to `dst`.
///
/// Refuses duplicate decoded keys and unmeasured digests BEFORE creating any
/// destination directory or temporary file.
pub fn write_resource_locations(cat: &Catalog, dst: &Path) -> AssetResult<PathBuf> {
    if let Some(reason) = preflight_refusal(cat) {
        return Err(AssetError::invalid_argument(reason));
    }
    let sha256 = cat
        .catalog_sha256()
        .ok_or_else(|| AssetError::invalid_argument(UNMEASURED_DIGEST_REFUSAL))?;
    let last_wins = cat.resources_last_wins();
    let location_count: usize = last_wins
        .iter()
        .map(|(_, offs)| {
            offs.iter()
                .filter(|off| cat.locations.contains_key(off))
                .count()
        })
        .sum();
    let header = ProjectionCatalogHeader {
        locator_id: cat.locator_id.as_deref(),
        build_result_hash: cat.build_result_hash.as_deref(),
        sha256,
        sha256_basis: SHA256_BASIS,
        key_count: last_wins.len(),
        location_count,
    };

    write_atomic_with(dst, |w| {
        w.write_all(b"{\"format\":")?;
        serde_json::to_writer(&mut *w, RESOURCE_LOCATIONS_FORMAT).map_err(map_json_err)?;
        write!(
            w,
            ",\"version\":{RESOURCE_LOCATIONS_SCHEMA_VERSION},\"catalog\":"
        )?;
        serde_json::to_writer(&mut *w, &header).map_err(map_json_err)?;
        w.write_all(b",\"resources\":[")?;
        for (i, (key, loc_offs)) in last_wins.iter().enumerate() {
            if i > 0 {
                w.write_all(b",")?;
            }
            let mut locations = Vec::with_capacity(loc_offs.len());
            for &lo in *loc_offs {
                let Some(loc) = cat.locations.get(&lo) else {
                    continue;
                };
                locations.push(ResourceLocationRecord {
                    provider: loc.provider.as_deref(),
                    type_name: loc.type_name.as_deref(),
                    owner_bundle: cat.owner_bundle(loc),
                });
            }
            let rec = ResourceLocationsEntry {
                key: EncodedKeyRef(key),
                locations,
            };
            serde_json::to_writer(&mut *w, &rec).map_err(map_json_err)?;
        }
        w.write_all(b"]}\n")?;
        Ok(())
    })
}

/// Write `hbrip.catalog.bundle-dependencies` v1 atomically to `dst`.
///
/// Refuses duplicate decoded keys and unmeasured digests BEFORE creating any
/// destination directory or temporary file.
pub fn write_bundle_dependencies(cat: &Catalog, dst: &Path) -> AssetResult<PathBuf> {
    if let Some(reason) = preflight_refusal(cat) {
        return Err(AssetError::invalid_argument(reason));
    }
    let sha256 = cat
        .catalog_sha256()
        .ok_or_else(|| AssetError::invalid_argument(UNMEASURED_DIGEST_REFUSAL))?;
    let last_wins = cat.resources_last_wins();
    let location_count: usize = last_wins
        .iter()
        .map(|(_, offs)| {
            offs.iter()
                .filter(|off| cat.locations.contains_key(off))
                .count()
        })
        .sum();
    let header = ProjectionCatalogHeader {
        locator_id: cat.locator_id.as_deref(),
        build_result_hash: cat.build_result_hash.as_deref(),
        sha256,
        sha256_basis: SHA256_BASIS,
        key_count: last_wins.len(),
        location_count,
    };

    write_atomic_with(dst, |w| {
        w.write_all(b"{\"format\":")?;
        serde_json::to_writer(&mut *w, BUNDLE_DEPENDENCIES_FORMAT).map_err(map_json_err)?;
        write!(
            w,
            ",\"version\":{BUNDLE_DEPENDENCIES_SCHEMA_VERSION},\"catalog\":"
        )?;
        serde_json::to_writer(&mut *w, &header).map_err(map_json_err)?;
        w.write_all(b",\"resources\":[")?;
        for (i, (key, loc_offs)) in last_wins.iter().enumerate() {
            if i > 0 {
                w.write_all(b",")?;
            }
            let mut per_loc_edges: Vec<(usize, &CatalogLocation, Vec<DependencyEdge>)> =
                Vec::with_capacity(loc_offs.len());
            let mut ord = 0usize;
            for &lo in *loc_offs {
                let Some(loc) = cat.locations.get(&lo) else {
                    continue;
                };
                let edges = dependency_edges(cat, loc);
                per_loc_edges.push((ord, loc, edges));
                ord += 1;
            }
            let locations: Vec<BundleDepLocationRecord<'_>> = per_loc_edges
                .iter()
                .map(|(ordinal, loc, edges)| {
                    let owner = cat.owner_bundle(loc);
                    let owner_ordinal = edges.iter().find_map(|edge| match edge {
                        DependencyEdge::Bundle { ordinal, .. } => Some(*ordinal),
                        DependencyEdge::Unknown { .. } => None,
                    });
                    let owner_source = match (&owner, owner_ordinal) {
                        (None, _) => None,
                        (Some(_), Some(_)) => Some("dependency"),
                        (Some(_), None) => Some("self-bundle"),
                    };
                    let remaining_dependencies: Vec<&str> = edges
                        .iter()
                        .filter_map(|edge| match edge {
                            DependencyEdge::Bundle { ordinal, bundle }
                                if Some(*ordinal) != owner_ordinal =>
                            {
                                Some(bundle.as_str())
                            }
                            _ => None,
                        })
                        .collect();
                    let dependencies_complete = edges
                        .iter()
                        .all(|edge| !matches!(edge, DependencyEdge::Unknown { .. }));
                    BundleDepLocationRecord {
                        ordinal: *ordinal,
                        owner,
                        owner_source,
                        owner_ordinal,
                        remaining_dependencies,
                        dependencies_complete,
                        dependencies: edges.as_slice(),
                    }
                })
                .collect();
            let rec = BundleDepsEntry {
                key: EncodedKeyRef(key),
                locations,
            };
            serde_json::to_writer(&mut *w, &rec).map_err(map_json_err)?;
        }
        w.write_all(b"]}\n")?;
        Ok(())
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BundleSourcesCatalog<'a> {
    source: &'static str,
    path: String,
    asset_hash: Option<&'a str>,
    installed_asset_hash: Option<&'a str>,
    asset_version: Option<&'a str>,
    sha256: &'a str,
    possibly_stale: bool,
    stale_reason: Option<&'a str>,
    channel: &'a str,
    build_id: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscrepancySummary {
    listed_local_not_on_disk: usize,
    listed_local_matched_sound_file: usize,
    on_disk_not_listed: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BundleSourcesRouting<'a> {
    mode: &'a str,
    local_assets_list_available: bool,
    local_assets_list_count: usize,
    local_assets_list_sha256: Option<&'a str>,
    local_assets_list_error: Option<&'a str>,
    discrepancy_count: usize,
    discrepancy_summary: DiscrepancySummary,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BundleSourcesDiscrepancy<'a> {
    bundle: &'a str,
    kind: &'a str,
    has_sound_file: bool,
    sound_address: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BundleSourcesBundleEntry<'a> {
    bundle_file: &'a str,
    logical_name: &'a str,
    internal_id: Option<&'a str>,
    hash: Option<&'a str>,
    crc: u32,
    catalog_size: u64,
    availability: &'static str,
    source: Option<&'a str>,
    relative_path: Option<&'a str>,
    file_size: Option<u64>,
    listed_local: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BundleSourcesPayload<'a> {
    format: &'static str,
    version: u32,
    catalog: BundleSourcesCatalog<'a>,
    routing: BundleSourcesRouting<'a>,
    counts_by_availability: &'a BTreeMap<String, usize>,
    discrepancies: Vec<BundleSourcesDiscrepancy<'a>>,
    bundles: Vec<BundleSourcesBundleEntry<'a>>,
}

/// Atomically write `bundle_sources.json` (`hbrip.catalog.bundle-sources` v1,
/// 1-space indent + trailing `\n`, all nullable fields explicitly serialized as `null`).
pub fn write_bundle_sources_report(
    selection: &EffectiveCatalogSelection,
    resolution: &BundleResolutionReport,
    dst: &Path,
) -> AssetResult<PathBuf> {
    let listed_local_not_on_disk = resolution
        .discrepancies
        .iter()
        .filter(|d| d.kind == "listed_local_not_on_disk")
        .count();
    let listed_local_matched_sound_file = resolution
        .discrepancies
        .iter()
        .filter(|d| d.kind == "listed_local_not_on_disk" && d.has_sound_file)
        .count();
    let on_disk_not_listed = resolution
        .discrepancies
        .iter()
        .filter(|d| d.kind == "on_disk_not_listed")
        .count();

    let mut sorted_discrepancies: Vec<_> = resolution.discrepancies.iter().collect();
    sorted_discrepancies.sort_by(|a, b| {
        a.bundle_file
            .cmp(&b.bundle_file)
            .then_with(|| a.kind.cmp(&b.kind))
    });
    let discrepancies: Vec<BundleSourcesDiscrepancy<'_>> = sorted_discrepancies
        .into_iter()
        .map(|d| BundleSourcesDiscrepancy {
            bundle: d.bundle_file.as_str(),
            kind: d.kind.as_str(),
            has_sound_file: d.has_sound_file,
            sound_address: d.sound_address.as_deref(),
        })
        .collect();

    let bundles: Vec<BundleSourcesBundleEntry<'_>> = resolution
        .bundles
        .values()
        .map(|rec| BundleSourcesBundleEntry {
            bundle_file: rec.bundle_file.as_str(),
            logical_name: rec.logical_name.as_str(),
            internal_id: rec.internal_id.as_deref(),
            hash: rec.catalog_hash.as_deref(),
            crc: rec.catalog_crc,
            catalog_size: rec.catalog_size,
            availability: rec.availability.as_str(),
            source: rec.source_kind.as_deref(),
            relative_path: rec.relative_path.as_deref(),
            file_size: rec.file_size,
            listed_local: rec.listed_local,
        })
        .collect();

    let payload = BundleSourcesPayload {
        format: BUNDLE_SOURCES_FORMAT,
        version: BUNDLE_SOURCES_SCHEMA_VERSION,
        catalog: BundleSourcesCatalog {
            source: selection.catalog_source.as_str(),
            path: selection.catalog_path.to_string_lossy().into_owned(),
            asset_hash: selection.asset_hash.as_deref(),
            installed_asset_hash: selection.installed_asset_hash.as_deref(),
            asset_version: selection.asset_version.as_deref(),
            sha256: selection.catalog_digest.as_str(),
            possibly_stale: selection.possibly_stale,
            stale_reason: selection.stale_reason.as_deref(),
            channel: selection.channel.as_str(),
            build_id: selection.build_id.as_deref(),
        },
        routing: BundleSourcesRouting {
            mode: resolution.routing_mode.as_str(),
            local_assets_list_available: resolution.local_assets.available,
            local_assets_list_count: resolution.local_assets.files.len(),
            local_assets_list_sha256: resolution.local_assets.plain_sha256.as_deref(),
            local_assets_list_error: resolution.local_assets.error.as_deref(),
            discrepancy_count: resolution.discrepancies.len(),
            discrepancy_summary: DiscrepancySummary {
                listed_local_not_on_disk,
                listed_local_matched_sound_file,
                on_disk_not_listed,
            },
        },
        counts_by_availability: &resolution.counts_by_availability,
        discrepancies,
        bundles,
    };

    write_atomic_with(dst, |w| {
        let formatter = PrettyFormatter::with_indent(b" ");
        let mut ser = serde_json::Serializer::with_formatter(&mut *w, formatter);
        payload.serialize(&mut ser).map_err(map_json_err)?;
        w.write_all(b"\n")?;
        Ok(())
    })
}

#[cfg(test)]
mod atomic_tests {
    use super::*;

    #[test]
    fn atomic_write_rollback_leaves_previous_and_cleans_temp() {
        let dir = std::env::temp_dir().join(format!(
            "hbr_catalog_atomic_rb_{}_{}",
            std::process::id(),
            next_temp_nonce()
        ));
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("proj.json");
        let impostor = dir.join("proj.json.tmp");
        fs::write(&dst, "previous").unwrap();
        fs::write(&impostor, "not mine").unwrap();

        let err = write_atomic_with(&dst, |w| {
            w.write_all(b"partial")?;
            Err(AssetError::internal("injected"))
        })
        .unwrap_err();
        assert!(err.message.contains("injected"));
        assert_eq!(fs::read_to_string(&dst).unwrap(), "previous");
        assert_eq!(fs::read_to_string(&impostor).unwrap(), "not mine");

        let leftover_hidden_tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with('.') && n.ends_with(".tmp")
            })
            .collect();
        assert!(leftover_hidden_tmps.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
