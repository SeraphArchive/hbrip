//! Pure-Rust L0 Addressables v2 binary catalog parser, effective catalog
//! selector, installation/cache discovery, and bundle source availability
//! resolver.

pub mod discovery;
pub mod local_assets;
pub mod manifest;
pub mod parser;
pub mod projections;
pub mod sources;

pub use discovery::{
    discover_installations, find_asset_bundle_cache, find_game_from_start,
    normalize_installation_path, read_steam_build_id, read_windows_playerprefs_state,
    stable_installation_id,
};
pub use local_assets::{
    decrypt_local_assets_bytes, decrypt_local_assets_bytes_with_key, diff_routing_vs_disk,
    encrypt_local_assets_json, load_local_assets_list, load_local_assets_list_with_key,
    sound_file_hash_name, LocalAssetsListResult, RoutingDiscrepancy,
};
pub use manifest::write_manifest;
pub use parser::{
    internal_id_basename, AbroInfo, Catalog, CatalogBundleEntry, CatalogKey, CatalogLocation,
    DecodedAddress,
};
pub use projections::{
    collision_refusal, dependency_edges, encode_key, preflight_refusal, write_bundle_dependencies,
    write_bundle_sources_report, write_resource_locations, DependencyEdge,
    BUNDLE_DEPENDENCIES_FORMAT, BUNDLE_DEPENDENCIES_SCHEMA_VERSION, BUNDLE_SOURCES_FORMAT,
    BUNDLE_SOURCES_SCHEMA_VERSION, NOT_A_BUNDLE, RESOURCE_LOCATIONS_FORMAT,
    RESOURCE_LOCATIONS_SCHEMA_VERSION, SHA256_BASIS, UNRESOLVED_BUNDLE_FILE,
};
pub use sources::{
    compute_bundle_identity, discover_cache_roots, discover_cache_roots_with_options,
    is_sound_backed_relative_path, read_settings_catalog_info, resolve_bundle_sources,
    resolve_bundle_sources_with_sound, select_effective_catalog, BundleResolutionReport,
    BundleSourceRecord, CacheRoots, EffectiveCatalogSelection,
};
