//! Shared domain identifiers, structured error taxonomy, query/response models,
//! job state types, and storage/CDN configuration for `hbrip`.
//!
//! Design invariants:
//! * Signed 64-bit Unity `path_id` values are serialized as decimal strings in
//!   JSON/RPC payloads so JavaScript / Theia consumers never lose precision.
//! * Availability (`installed`, `cached`, `fetched`, `remote_only`,
//!   `load_failed`, `missing`) is reported explicitly and independently from
//!   index coverage so `remote_only` is never confused with `not_found`.
//! * Error codes cover every protocol-level condition required by CLI, Dencho,
//!   and HbrStory Editor (`not_found`, `unavailable`, `index_incomplete`,
//!   `unsupported_format`, `component_missing`, `cancelled`, `version_changed`,
//!   `protocol_mismatch`).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const PROTOCOL_VERSION: &str = "1.0";
pub const INDEX_SCHEMA_VERSION: u32 = 2;
pub const DEFAULT_GLOBAL_CDN_BASE: &str = "https://heaven-burns-red-assets-ap.akamaized.net/prod/assets";

/// Serialize signed 64-bit integers as decimal strings for JS/JSON-RPC safety.
pub mod i64_as_string {
    use super::*;

    pub fn serialize<S>(value: &i64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<i64, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Helper {
            Str(String),
            Num(i64),
        }
        match Helper::deserialize(deserializer)? {
            Helper::Str(s) => s.parse::<i64>().map_err(serde::de::Error::custom),
            Helper::Num(n) => Ok(n),
        }
    }
}

/// Serialize `Option<i64>` as optional decimal string.
pub mod opt_i64_as_string {
    use super::*;

    pub fn serialize<S>(value: &Option<i64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(v) => serializer.serialize_some(&v.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Helper {
            Str(String),
            Num(i64),
        }
        let opt = Option::<Helper>::deserialize(deserializer)?;
        match opt {
            None => Ok(None),
            Some(Helper::Str(s)) => s.parse::<i64>().map(Some).map_err(serde::de::Error::custom),
            Some(Helper::Num(n)) => Ok(Some(n)),
        }
    }
}

/// Standardized error codes shared across Rust API, CLI `--json`, Worker, and JSON-RPC 2.0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetErrorCode {
    NotFound,
    Unavailable,
    IndexIncomplete,
    UnsupportedFormat,
    ComponentMissing,
    Cancelled,
    VersionChanged,
    ProtocolMismatch,
    InvalidArgument,
    Conflict,
    IntegrityError,
    IoError,
    Internal,
}

impl AssetErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Unavailable => "unavailable",
            Self::IndexIncomplete => "index_incomplete",
            Self::UnsupportedFormat => "unsupported_format",
            Self::ComponentMissing => "component_missing",
            Self::Cancelled => "cancelled",
            Self::VersionChanged => "version_changed",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::InvalidArgument => "invalid_argument",
            Self::Conflict => "conflict",
            Self::IntegrityError => "integrity_error",
            Self::IoError => "io_error",
            Self::Internal => "internal",
        }
    }

    /// JSON-RPC 2.0 numeric application error code mapping.
    pub fn rpc_code(&self) -> i32 {
        match self {
            Self::InvalidArgument => -32602,
            Self::NotFound => -32001,
            Self::Unavailable => -32002,
            Self::IndexIncomplete => -32003,
            Self::UnsupportedFormat => -32004,
            Self::ComponentMissing => -32005,
            Self::Cancelled => -32006,
            Self::VersionChanged => -32007,
            Self::ProtocolMismatch => -32008,
            Self::Conflict => -32009,
            Self::IntegrityError => -32010,
            Self::IoError => -32011,
            Self::Internal => -32603,
        }
    }
}

impl fmt::Display for AssetErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Description of one missing/unavailable bundle inside a dependency closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingDependency {
    pub bundle_file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    pub availability: Availability,
    pub bundle_size: u64,
    pub crc: u32,
    pub fetchable_via_cdn: bool,
}

/// Structured error returned by every layer of `hbrip`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetError {
    pub code: AssetErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<MissingDependency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl AssetError {
    pub fn new(code: AssetErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            missing: Vec::new(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::NotFound, msg)
    }

    pub fn unavailable(msg: impl Into<String>, missing: Vec<MissingDependency>) -> Self {
        let has_remote = missing.iter().any(|m| m.fetchable_via_cdn);
        let hint = if has_remote {
            Some("One or more bundles are remote_only; download in-game or explicitly enable CDN fetch.".to_string())
        } else {
            None
        };
        Self {
            code: AssetErrorCode::Unavailable,
            message: msg.into(),
            missing,
            hint,
        }
    }

    pub fn index_incomplete(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::IndexIncomplete, msg)
    }

    pub fn unsupported(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::UnsupportedFormat, msg)
    }

    pub fn component_missing(component: &str, msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::ComponentMissing, msg)
            .with_hint(format!("Install or configure optional component '{component}'."))
    }

    pub fn cancelled(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::Cancelled, msg)
    }

    pub fn version_changed(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::VersionChanged, msg)
    }

    pub fn protocol_mismatch(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::ProtocolMismatch, msg)
    }

    pub fn invalid_argument(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::InvalidArgument, msg)
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::Conflict, msg)
    }

    pub fn integrity(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::IntegrityError, msg)
    }

    pub fn io(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::IoError, msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(AssetErrorCode::Internal, msg)
    }
}

impl fmt::Display for AssetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for AssetError {}

impl From<std::io::Error> for AssetError {
    fn from(err: std::io::Error) -> Self {
        Self::io(err.to_string())
    }
}

pub type AssetResult<T> = Result<T, AssetError>;

/// Resource availability classification per 02 §3.1 and 03 §4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Installed,
    Cached,
    Fetched,
    RemoteOnly,
    LoadFailed,
    Missing,
}

impl Availability {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Cached => "cached",
            Self::Fetched => "fetched",
            Self::RemoteOnly => "remote_only",
            Self::LoadFailed => "load_failed",
            Self::Missing => "missing",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "installed" => Some(Self::Installed),
            "cached" => Some(Self::Cached),
            "fetched" => Some(Self::Fetched),
            "remote_only" => Some(Self::RemoteOnly),
            "load_failed" => Some(Self::LoadFailed),
            "missing" => Some(Self::Missing),
            _ => None,
        }
    }

    pub fn is_locally_readable(&self) -> bool {
        matches!(self, Self::Installed | Self::Cached | Self::Fetched)
    }
}

impl fmt::Display for Availability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Source of the effective Addressables catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    CachedRemote,
    Installed,
    User,
}

impl CatalogSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CachedRemote => "cached_remote",
            Self::Installed => "installed",
            Self::User => "user",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cached_remote" => Some(Self::CachedRemote),
            "installed" => Some(Self::Installed),
            "user" => Some(Self::User),
            _ => None,
        }
    }
}

/// Read-only runtime asset version state supplied by caller, CLI, or Runtime Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_asset_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_asset_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_unity_version: Option<String>,
    #[serde(default = "default_channel")]
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
}

impl Default for AssetState {
    fn default() -> Self {
        Self {
            local_asset_hash: None,
            local_asset_version: None,
            local_unity_version: None,
            channel: default_channel(),
            build_id: None,
        }
    }
}

fn default_channel() -> String {
    "global".to_string()
}

/// Version metadata for an indexed content snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentVersion {
    pub version_id: i64,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_version: Option<String>,
    pub catalog_source: CatalogSource,
    pub catalog_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    pub possibly_stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locator_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_result_hash: Option<String>,
    pub created_at: String,
}

/// Object-level locator within a Unity SerializedFile.
/// `path_id` is serialized as a decimal string across JSON/RPC.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ObjectKey {
    pub bundle_file: String,
    pub serialized_file: String,
    #[serde(with = "i64_as_string")]
    pub path_id: i64,
}

/// Reference to a logical asset address, sub-object, or Sound/ media entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetRef {
    #[serde(default = "default_channel")]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<ObjectKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_ordinal: Option<usize>,
}

impl AssetRef {
    pub fn by_key(key: impl Into<String>) -> Self {
        Self {
            source: default_channel(),
            version_id: None,
            key: Some(key.into()),
            bundle_file: None,
            object: None,
            media_path: None,
            internal_id: None,
            location_ordinal: None,
        }
    }

    pub fn by_bundle(bundle_file: impl Into<String>) -> Self {
        Self {
            source: default_channel(),
            version_id: None,
            key: None,
            bundle_file: Some(bundle_file.into()),
            object: None,
            media_path: None,
            internal_id: None,
            location_ordinal: None,
        }
    }

    pub fn by_object(object: ObjectKey) -> Self {
        Self {
            source: default_channel(),
            version_id: None,
            key: None,
            bundle_file: Some(object.bundle_file.clone()),
            object: Some(object),
            media_path: None,
            internal_id: None,
            location_ordinal: None,
        }
    }

    pub fn by_media(media_path: impl Into<String>) -> Self {
        Self {
            source: default_channel(),
            version_id: None,
            key: None,
            bundle_file: None,
            object: None,
            media_path: Some(media_path.into()),
            internal_id: None,
            location_ordinal: None,
        }
    }
}

/// Search scope for `AssetQuery`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryKind {
    #[default]
    Addresses,
    Bundles,
    Objects,
    Media,
}

/// Sort direction / key for paginated asset queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    #[default]
    IdAsc,
    KeyAsc,
    KeyDesc,
}

/// Paginated search query across L0 addresses, bundles, L1 objects, or Sound/ media.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssetQuery {
    #[serde(default)]
    pub kind: QueryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<Availability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<i64>,
    #[serde(default)]
    pub sort: SortOrder,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_limit() -> usize {
    50
}

/// One paginated item returned by `AssetRepository::query`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetSummary {
    pub kind: QueryKind,
    pub id: String,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub internal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability: Option<Availability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_i64_as_string")]
    pub path_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Coverage snapshot returned alongside query/metadata responses.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexCoverage {
    pub version_id: Option<i64>,
    pub l0_ready: bool,
    pub l1_indexed_bundles: u64,
    pub l1_total_bundles: u64,
    pub media_indexed: u64,
    pub possibly_stale: bool,
}

/// Paginated response envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetPage {
    pub kind: QueryKind,
    pub items: Vec<AssetSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    pub limit: usize,
    pub coverage: IndexCoverage,
}

/// Detailed metadata for one resolved asset/bundle/object/media reference.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetMetadata {
    pub asset_ref: AssetRef,
    pub availability: Availability,
    pub index_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub internal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    pub bundle_size: u64,
    pub crc: u32,
    pub dependencies: Vec<DependencyStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<ObjectMetaSummary>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, serde_json::Value>,
    pub coverage: IndexCoverage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DependencyStatus {
    pub bundle_file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    pub availability: Availability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    pub bundle_size: u64,
    pub crc: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectMetaSummary {
    pub serialized_file: String,
    #[serde(with = "i64_as_string")]
    pub path_id: i64,
    pub class_id: i32,
    pub class_name: String,
    pub byte_offset: u64,
    pub byte_size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_path: Option<String>,
}

/// Conflict policy when writing exported files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    Error,
    Overwrite,
    Skip,
    Rename,
}

/// Preview request options.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewRequest {
    pub asset: AssetRef,
    #[serde(default = "default_thumb_size")]
    pub max_dimension: u32,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub allow_raw_fallback: bool,
}

fn default_thumb_size() -> u32 {
    512
}

/// Preview output (large binary data written to managed cache/temp path, not base64).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewResult {
    pub asset: AssetRef,
    pub kind: String,
    pub mime_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json_preview: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_alpha: Option<bool>,
    pub from_cache: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// Export request options.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRequest {
    pub assets: Vec<AssetRef>,
    pub output_dir: String,
    #[serde(default)]
    pub conflict: ConflictPolicy,
    #[serde(default)]
    pub mesh_format: Option<String>,
    #[serde(default)]
    pub audio_format: Option<String>,
    #[serde(default)]
    pub raw_only: bool,
    #[serde(default)]
    pub types: Vec<String>,
}

/// Result of an export job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportResult {
    pub output_dir: String,
    pub exported_files: Vec<String>,
    pub skipped_files: Vec<String>,
    pub bundles_processed: usize,
}

/// Async job identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobId(pub String);

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Lifecycle states for asynchronous preview/export/index/fetch jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

/// Progress snapshot inside a `JobRecord`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobProgress {
    pub stage: String,
    pub completed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    pub bytes_processed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Observable state of a managed background job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: JobId,
    pub kind: String,
    pub status: JobStatus,
    pub progress: JobProgress,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<AssetError>,
    pub created_at: String,
    pub updated_at: String,
}

/// CDN configuration per §4.1 (disabled by default; explicit opt-in required).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdnConfig {
    /// Disabled by default per 03 §4.1; user must explicitly enable.
    pub enabled: bool,
    /// Map of release channel ("global", "jp", ...) -> CDN base URL.
    pub base_urls: BTreeMap<String, String>,
    /// Optional explicit user override for base URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_base_url: Option<String>,
    /// Maximum parallel downloads.
    pub max_concurrency: usize,
    /// Optional bandwidth limit in bytes/sec (0 = unlimited).
    pub max_bytes_per_sec: u64,
    /// Maximum total bytes allowed for a single fetch operation without re-confirmation.
    pub max_total_bytes: u64,
    /// Request timeout in seconds.
    pub timeout_secs: u64,
}

impl Default for CdnConfig {
    fn default() -> Self {
        let mut base_urls = BTreeMap::new();
        base_urls.insert("global".to_string(), DEFAULT_GLOBAL_CDN_BASE.to_string());
        Self {
            enabled: false,
            base_urls,
            override_base_url: None,
            max_concurrency: 4,
            max_bytes_per_sec: 0,
            max_total_bytes: 512 * 1024 * 1024, // 512 MiB default safety cap
            timeout_secs: 60,
        }
    }
}

impl CdnConfig {
    pub fn resolve_base_url(&self, channel: &str) -> AssetResult<String> {
        if let Some(ov) = &self.override_base_url {
            let trimmed = ov.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
        self.base_urls
            .get(channel)
            .map(|s| s.trim_end_matches('/').to_string())
            .ok_or_else(|| {
                AssetError::invalid_argument(format!(
                    "no CDN base URL configured for channel '{channel}'"
                ))
            })
    }
}

/// OS user-data directory layout for hbrip (shared across CLI, Dencho, and HbrStory).
/// Game installation and game download caches are NEVER inside these writable dirs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoragePaths {
    pub data_dir: PathBuf,
    pub index_db: PathBuf,
    pub fetched_cache_dir: PathBuf,
    pub preview_cache_dir: PathBuf,
    pub temp_dir: PathBuf,
    pub components_dir: PathBuf,
}

impl StoragePaths {
    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        Self {
            index_db: root.join("asset_index.sqlite"),
            fetched_cache_dir: root.join("fetched"),
            preview_cache_dir: root.join("cache").join("preview"),
            temp_dir: root.join("cache").join("tmp"),
            components_dir: root.join("components"),
            data_dir: root,
        }
    }

    pub fn default_os_paths() -> Self {
        if let Ok(env_root) = std::env::var("HBRIP_DATA_DIR") {
            if !env_root.trim().is_empty() {
                return Self::from_root(env_root);
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                return Self::from_root(PathBuf::from(local).join("hbrip"));
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Ok(home) = std::env::var("HOME") {
                return Self::from_root(
                    PathBuf::from(home)
                        .join("Library")
                        .join("Application Support")
                        .join("hbrip"),
                );
            }
        }
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return Self::from_root(PathBuf::from(xdg).join("hbrip"));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return Self::from_root(PathBuf::from(home).join(".local").join("share").join("hbrip"));
        }
        Self::from_root(std::env::temp_dir().join("hbrip"))
    }

    pub fn ensure_dirs(&self) -> AssetResult<()> {
        for d in [
            &self.data_dir,
            &self.fetched_cache_dir,
            &self.preview_cache_dir,
            &self.temp_dir,
            &self.components_dir,
        ] {
            std::fs::create_dir_all(d)?;
        }
        Ok(())
    }
}

/// Discovered Heaven Burns Red installation record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredInstallation {
    pub installation_id: String,
    pub game_root: String,
    pub aa_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_asset_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_asset_version: Option<String>,
    pub channel: String,
    pub complete: bool,
}

/// Optional external/runtime component availability reported by `system/hello` and `components status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentStatus {
    pub name: String,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Current UTC timestamp formatted as RFC 3339 with millisecond precision (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn utc_now_iso() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format_unix_utc_millis(d.as_secs(), d.subsec_millis())
}

pub fn format_unix_utc_millis(secs: u64, millis: u32) -> String {
    let base = format_unix_utc(secs);
    let trimmed = base.strip_suffix('Z').unwrap_or(&base);
    format!("{trimmed}.{:03}Z", millis % 1000)
}

pub fn format_unix_utc(secs: u64) -> String {
    // Civil date from Unix timestamp (Howard Hinnant's algorithm)
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_key_serializes_path_id_as_string() {
        let key = ObjectKey {
            bundle_file: "abc.bundle".to_string(),
            serialized_file: "CAB-1234".to_string(),
            path_id: -9_007_199_254_740_993,
        };
        let json = serde_json::to_string(&key).unwrap();
        assert!(json.contains("\"-9007199254740993\""));
        let decoded: ObjectKey = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, key);
    }

    #[test]
    fn error_codes_have_distinct_rpc_codes() {
        let codes = [
            AssetErrorCode::NotFound,
            AssetErrorCode::Unavailable,
            AssetErrorCode::IndexIncomplete,
            AssetErrorCode::UnsupportedFormat,
            AssetErrorCode::ComponentMissing,
            AssetErrorCode::Cancelled,
            AssetErrorCode::VersionChanged,
            AssetErrorCode::ProtocolMismatch,
        ];
        let mut set = std::collections::HashSet::new();
        for c in codes {
            assert!(set.insert(c.rpc_code()), "duplicate rpc code for {c}");
        }
    }

    #[test]
    fn cdn_disabled_by_default() {
        let cfg = CdnConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(
            cfg.resolve_base_url("global").unwrap(),
            DEFAULT_GLOBAL_CDN_BASE
        );
    }

    #[test]
    fn unix_timestamp_formats_correctly() {
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(
            format_unix_utc_millis(1_700_000_000, 42),
            "2023-11-14T22:13:20.042Z"
        );
    }

    #[test]
    fn asset_state_default_uses_global_channel() {
        let st = AssetState::default();
        assert_eq!(st.channel, "global");
    }
}
