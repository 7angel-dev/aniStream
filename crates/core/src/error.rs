use thiserror::Error;

use crate::models::TrackerSource;

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("search query cannot be empty")]
    EmptyQuery,

    #[error("HTTP client initialization error: {0}")]
    HttpInit(#[source] reqwest::Error),

    #[error("network error while querying {source_name}: {source}")]
    Network {
        source_name: TrackerSource,
        #[source]
        source: reqwest::Error,
    },

    #[error("failed to parse XML response from {source_name}: {source}")]
    XmlParse {
        source_name: TrackerSource,
        #[source]
        source: roxmltree::Error,
    },

    #[error("failed to parse JSON response from {source_name}: {source}")]
    JsonParse {
        source_name: TrackerSource,
        #[source]
        source: serde_json::Error,
    },

    #[error("TOML configuration error: {0}")]
    ConfigToml(String),

    #[error("all search sources failed:\n{details}")]
    AllSourcesFailed { details: String },

    #[error("BitTorrent session initialization failed: {0}")]
    TorrentSessionInit(String),

    #[error("failed to add torrent: {0}")]
    TorrentAdd(String),

    #[error("torrent metadata timeout ({timeout_secs}s)")]
    TorrentMetadataTimeout { timeout_secs: u64 },

    #[error("no video files found in torrent (.mkv, .mp4, .webm, .avi, .mov, .m4v)")]
    NoVideoFiles,

    #[error("file index {0} not found in torrent")]
    InvalidFileId(usize),

    #[error("BitTorrent engine error: {0}")]
    TorrentOperation(String),

    #[error("failed to bind local HTTP streaming server: {0}")]
    StreamServerBind(#[source] std::io::Error),

    #[error("player {player} was not found on this system")]
    PlayerNotFound { player: String },

    #[error("player is not supported on this OS: {0}")]
    PlayerUnsupported(String),

    #[error("failed to launch player ({player}): {source}")]
    PlayerLaunch {
        player: String,
        #[source]
        source: std::io::Error,
    },

    #[error("history JSON serialization error: {0}")]
    HistoryJson(#[source] serde_json::Error),

    #[error("library JSON serialization error: {0}")]
    LibraryJson(#[source] serde_json::Error),

    #[error("tracker tokens JSON serialization error: {0}")]
    TokensJson(#[source] serde_json::Error),

    #[error("Shikimori OAuth error: {0}")]
    ShikimoriAuth(String),

    #[error("Shikimori API error: {0}")]
    ShikimoriApi(String),

    #[error("MyAnimeList OAuth error: {0}")]
    MalAuth(String),

    #[error("MyAnimeList API error: {0}")]
    MalApi(String),

    #[error("invalid anime score {0}: expected value in 0..=10")]
    InvalidScore(u8),

    #[error("I/O error: {0}")]
    Io(#[source] std::io::Error),
}
