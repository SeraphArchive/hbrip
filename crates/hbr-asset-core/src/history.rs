//! Abstract Steam Depot historical provider interface (03 §6).
//!
//! Historical resources split into two paths:
//! * CDN bundles/catalogs -> fetched via `crate::cdn` (§4.1) when enabled.
//! * Steam Depot bundles -> optional selective provider interface; never auto-runs,
//!   never modifies the active Steam installation, and never stores Steam credentials.

use std::path::PathBuf;

use hbr_asset_types::{AssetError, AssetResult};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteamHistoryRequest {
    pub app_id: u32,
    pub depot_id: u32,
    pub manifest_id: String,
    pub relative_path: String,
    pub expected_sha256: Option<String>,
    pub destination_cache_dir: PathBuf,
}

pub trait SteamHistoryProvider: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn is_available(&self) -> bool;
    fn fetch_historical_file(&self, req: &SteamHistoryRequest) -> AssetResult<PathBuf>;
}

/// Default provider when no external authorized Steam history downloader is configured.
pub struct UnconfiguredSteamHistoryProvider;

impl SteamHistoryProvider for UnconfiguredSteamHistoryProvider {
    fn provider_name(&self) -> &'static str {
        "none"
    }

    fn is_available(&self) -> bool {
        false
    }

    fn fetch_historical_file(&self, req: &SteamHistoryRequest) -> AssetResult<PathBuf> {
        Err(AssetError::unavailable(
            format!(
                "Steam historical depot fetch for manifest {} ('{}') is not configured; \
                 historical metadata remains queryable, and CDN-hosted versions can be fetched via §4.1",
                req.manifest_id, req.relative_path
            ),
            Vec::new(),
        )
        .with_hint(
            "Configure an external authorized Steam selective-download provider or use CDN historical fetch.",
        ))
    }
}
