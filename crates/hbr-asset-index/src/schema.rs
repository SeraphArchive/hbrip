//! SQLite schema v2 matching `hbrip/index_db.py` so Python and Rust readers
//! share one unified database format.

pub const SCHEMA_VERSION: u32 = 2;
pub const L0_PARSER_REVISION: i64 = 1;
pub const L1_PARSER_REVISION: i64 = 1;
pub const L2_PARSER_REVISION: i64 = 1;

pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS type_dict (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT UNIQUE NOT NULL,
    class_id INTEGER
);

CREATE TABLE IF NOT EXISTS version (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source TEXT NOT NULL,
    asset_hash TEXT,
    asset_version TEXT,
    catalog_source TEXT NOT NULL,
    catalog_digest TEXT NOT NULL,
    build_id TEXT,
    possibly_stale INTEGER NOT NULL DEFAULT 0,
    stale_reason TEXT,
    locator_id TEXT,
    build_result_hash TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS bundle (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    identity BLOB UNIQUE NOT NULL,
    bundle_name TEXT,
    content_hash TEXT,
    size INTEGER NOT NULL DEFAULT 0,
    crc INTEGER NOT NULL DEFAULT 0,
    parser_revision INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK(status IN ('pending','indexing','indexed','failed','unavailable','stale')),
    updated_at TEXT
);

CREATE TABLE IF NOT EXISTS version_bundle (
    version_id INTEGER NOT NULL REFERENCES version(id) ON DELETE CASCADE,
    bundle_id INTEGER NOT NULL REFERENCES bundle(id),
    logical_name TEXT NOT NULL,
    bundle_file TEXT NOT NULL,
    internal_id TEXT,
    availability TEXT NOT NULL
        CHECK(availability IN ('installed','cached','fetched','remote_only','load_failed','missing')),
    listed_local INTEGER,
    PRIMARY KEY (version_id, bundle_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS local_file (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    installation_id TEXT NOT NULL,
    bundle_id INTEGER NOT NULL REFERENCES bundle(id),
    source TEXT NOT NULL CHECK(source IN ('install','cache','fetched')),
    relative_path TEXT NOT NULL,
    abs_path TEXT NOT NULL,
    size INTEGER,
    mtime_ns INTEGER,
    verified_digest BLOB,
    UNIQUE (installation_id, bundle_id, source)
);

CREATE TABLE IF NOT EXISTS serialized_file (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bundle_id INTEGER NOT NULL REFERENCES bundle(id) ON DELETE CASCADE,
    internal_name TEXT NOT NULL,
    format_version INTEGER,
    unity_version TEXT,
    target_platform INTEGER,
    UNIQUE (bundle_id, internal_name)
);

CREATE TABLE IF NOT EXISTS object (
    file_id INTEGER NOT NULL REFERENCES serialized_file(id) ON DELETE CASCADE,
    path_id INTEGER NOT NULL,
    class_id INTEGER NOT NULL,
    byte_offset INTEGER NOT NULL DEFAULT 0,
    byte_size INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (file_id, path_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS external_ref (
    file_id INTEGER NOT NULL REFERENCES serialized_file(id) ON DELETE CASCADE,
    ref_index INTEGER NOT NULL,
    cab TEXT,
    path TEXT,
    guid TEXT,
    PRIMARY KEY (file_id, ref_index)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS asset_address (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    version_id INTEGER NOT NULL REFERENCES version(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    internal_id TEXT,
    type_id INTEGER REFERENCES type_dict(id),
    owner_bundle_id INTEGER REFERENCES bundle(id),
    location_ordinal INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS container_mapping (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES serialized_file(id) ON DELETE CASCADE,
    container_path TEXT NOT NULL,
    target_file_ref INTEGER NOT NULL DEFAULT 0,
    target_path_id INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS dependency (
    version_id INTEGER NOT NULL REFERENCES version(id) ON DELETE CASCADE,
    owner_bundle_id INTEGER NOT NULL REFERENCES bundle(id),
    dep_bundle_id INTEGER NOT NULL REFERENCES bundle(id),
    PRIMARY KEY (version_id, owner_bundle_id, dep_bundle_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS index_error (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bundle_id INTEGER NOT NULL REFERENCES bundle(id) ON DELETE CASCADE,
    stage TEXT NOT NULL,
    revision INTEGER NOT NULL,
    error_code TEXT NOT NULL,
    message TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 1,
    last_error_at TEXT NOT NULL,
    UNIQUE (bundle_id, stage, revision)
);

CREATE TABLE IF NOT EXISTS derived_cache (
    cache_key TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    revision INTEGER NOT NULL,
    dep_fingerprint TEXT,
    location TEXT,
    size INTEGER NOT NULL DEFAULT 0,
    last_access TEXT NOT NULL,
    metadata_json TEXT
);

CREATE TABLE IF NOT EXISTS media_file (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    installation_id TEXT NOT NULL,
    source TEXT NOT NULL,
    relative_path TEXT NOT NULL,
    abs_path TEXT NOT NULL,
    magic TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    bank_name TEXT,
    cue_names_json TEXT,
    linked_awb_path TEXT,
    catalog_address TEXT,
    content_md5 TEXT,
    stream_awb_md5 TEXT,
    UNIQUE (installation_id, source, relative_path)
);

CREATE TABLE IF NOT EXISTS catalog_snapshot (
    version_id INTEGER PRIMARY KEY REFERENCES version(id) ON DELETE CASCADE,
    catalog_digest TEXT NOT NULL,
    compression TEXT NOT NULL DEFAULT 'zlib',
    raw_size INTEGER,
    raw_blob BLOB NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_version_lookup ON version(source, catalog_digest, catalog_source);
CREATE INDEX IF NOT EXISTS idx_version_asset_hash ON version(asset_hash);
CREATE INDEX IF NOT EXISTS idx_bundle_status ON bundle(status, parser_revision);
CREATE INDEX IF NOT EXISTS idx_version_bundle_file ON version_bundle(version_id, bundle_file);
CREATE INDEX IF NOT EXISTS idx_version_bundle_avail ON version_bundle(version_id, availability);
CREATE INDEX IF NOT EXISTS idx_local_file_bundle ON local_file(bundle_id);
CREATE INDEX IF NOT EXISTS idx_local_file_abs ON local_file(abs_path);
CREATE INDEX IF NOT EXISTS idx_serialized_file_name ON serialized_file(internal_name);
CREATE INDEX IF NOT EXISTS idx_serialized_file_name_nocase ON serialized_file(internal_name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_serialized_file_bundle ON serialized_file(bundle_id);
CREATE INDEX IF NOT EXISTS idx_asset_address_ver_key ON asset_address(version_id, key, id);
CREATE INDEX IF NOT EXISTS idx_asset_address_ver_iid ON asset_address(version_id, internal_id);
CREATE INDEX IF NOT EXISTS idx_asset_address_ver_owner ON asset_address(version_id, owner_bundle_id);
CREATE INDEX IF NOT EXISTS idx_asset_address_ver_type ON asset_address(version_id, type_id, id);
CREATE INDEX IF NOT EXISTS idx_object_class_file ON object(class_id, file_id);
CREATE INDEX IF NOT EXISTS idx_container_path ON container_mapping(container_path);
CREATE INDEX IF NOT EXISTS idx_container_file_target ON container_mapping(file_id, target_file_ref, target_path_id);
CREATE INDEX IF NOT EXISTS idx_container_target_pid ON container_mapping(target_path_id);
CREATE INDEX IF NOT EXISTS idx_dependency_owner ON dependency(version_id, owner_bundle_id);
CREATE INDEX IF NOT EXISTS idx_ext_cab ON external_ref(cab);
CREATE INDEX IF NOT EXISTS idx_media_bank ON media_file(installation_id, bank_name);
CREATE INDEX IF NOT EXISTS idx_media_md5 ON media_file(installation_id, content_md5);
CREATE INDEX IF NOT EXISTS idx_derived_kind_access ON derived_cache(kind, last_access);
"#;

pub const STANDARD_UNITY_CLASSES: &[(i32, &str)] = &[
    (1, "GameObject"),
    (2, "Component"),
    (4, "Transform"),
    (20, "Camera"),
    (21, "Material"),
    (23, "MeshRenderer"),
    (28, "Texture2D"),
    (33, "MeshFilter"),
    (43, "Mesh"),
    (48, "Shader"),
    (49, "TextAsset"),
    (74, "AnimationClip"),
    (82, "AudioSource"),
    (83, "AudioClip"),
    (90, "Avatar"),
    (91, "AnimatorController"),
    (95, "Animator"),
    (108, "Light"),
    (114, "MonoBehaviour"),
    (115, "MonoScript"),
    (128, "Font"),
    (137, "SkinnedMeshRenderer"),
    (142, "AssetBundle"),
    (150, "PreloadData"),
    (198, "ParticleSystem"),
    (199, "ParticleSystemRenderer"),
    (210, "SortingGroup"),
    (212, "SpriteRenderer"),
    (213, "Sprite"),
    (222, "CanvasRenderer"),
    (223, "Canvas"),
    (224, "RectTransform"),
    (225, "CanvasGroup"),
    (328, "VideoPlayer"),
    (329, "VideoClip"),
    (687078895, "SpriteAtlas"),
];

pub fn class_id_to_name(class_id: i32) -> &'static str {
    match class_id {
        1 => "GameObject",
        2 => "Component",
        4 => "Transform",
        20 => "Camera",
        21 => "Material",
        23 => "MeshRenderer",
        28 => "Texture2D",
        33 => "MeshFilter",
        43 => "Mesh",
        48 => "Shader",
        49 => "TextAsset",
        74 => "AnimationClip",
        82 => "AudioSource",
        83 => "AudioClip",
        90 => "Avatar",
        91 => "AnimatorController",
        95 => "Animator",
        108 => "Light",
        114 => "MonoBehaviour",
        115 => "MonoScript",
        128 => "Font",
        137 => "SkinnedMeshRenderer",
        142 => "AssetBundle",
        150 => "PreloadData",
        198 => "ParticleSystem",
        199 => "ParticleSystemRenderer",
        210 => "SortingGroup",
        212 => "SpriteRenderer",
        213 => "Sprite",
        222 => "CanvasRenderer",
        223 => "Canvas",
        224 => "RectTransform",
        225 => "CanvasGroup",
        328 => "VideoPlayer",
        329 => "VideoClip",
        687078895 => "SpriteAtlas",
        _ => "Unknown",
    }
}

pub fn class_name_to_id(name: &str) -> Option<i32> {
    match name {
        "GameObject" => Some(1),
        "Component" => Some(2),
        "Transform" => Some(4),
        "Camera" => Some(20),
        "Material" => Some(21),
        "MeshRenderer" => Some(23),
        "Texture2D" => Some(28),
        "MeshFilter" => Some(33),
        "Mesh" => Some(43),
        "Shader" => Some(48),
        "TextAsset" => Some(49),
        "AnimationClip" => Some(74),
        "AudioSource" => Some(82),
        "AudioClip" => Some(83),
        "Avatar" => Some(90),
        "AnimatorController" => Some(91),
        "Animator" => Some(95),
        "Light" => Some(108),
        "MonoBehaviour" => Some(114),
        "ScriptableObject" => Some(114),
        "MonoScript" => Some(115),
        "Font" => Some(128),
        "SkinnedMeshRenderer" => Some(137),
        "AssetBundle" => Some(142),
        "PreloadData" => Some(150),
        "ParticleSystem" => Some(198),
        "ParticleSystemRenderer" => Some(199),
        "SortingGroup" => Some(210),
        "SpriteRenderer" => Some(212),
        "Sprite" => Some(213),
        "CanvasRenderer" => Some(222),
        "Canvas" => Some(223),
        "RectTransform" => Some(224),
        "CanvasGroup" => Some(225),
        "VideoPlayer" => Some(328),
        "VideoClip" => Some(329),
        "SpriteAtlas" => Some(687078895),
        _ => None,
    }
}
