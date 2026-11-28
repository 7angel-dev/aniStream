use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Supported torrent search sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackerSource {
    JacRed,
    Nyaa,
    AniLibria,
}

impl TrackerSource {
    pub fn all() -> Vec<Self> {
        vec![Self::JacRed, Self::Nyaa, Self::AniLibria]
    }
}

impl fmt::Display for TrackerSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::JacRed => write!(f, "JacRed"),
            Self::Nyaa => write!(f, "Nyaa"),
            Self::AniLibria => write!(f, "AniLibria"),
        }
    }
}

/// Unified torrent search result model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentResult {
    pub title: String,
    pub size_bytes: u64,
    pub seeders: u32,
    pub leechers: Option<u32>,
    /// Specific tracker tag (e.g., `rutracker`, `[anilibria]`, `nyaa.si`).
    pub tracker: String,
    /// Aggregator source.
    pub source: TrackerSource,
    /// Normalized lowercase hex InfoHash if extracted.
    pub info_hash: Option<String>,
    /// Magnet URI passed directly to the BitTorrent engine.
    pub magnet_uri: Option<String>,
    /// Direct `.torrent` URL fallback.
    pub torrent_url: Option<String>,
    /// Publication timestamp in original feed format.
    pub publish_date: Option<String>,
    /// Whether the release has Russian audio/subtitles or comes from a Russian tracker.
    #[serde(default)]
    pub has_russian: bool,
    /// Whether the release is a single episode rather than a season pack.
    #[serde(default)]
    pub is_single_episode: bool,
    /// Alternative titles from upstream release metadata (e.g., AniLibria main/english names).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alt_titles: Vec<String>,
}

impl TorrentResult {
    /// Returns the preferred download URI (`magnet:` first, otherwise `.torrent`).
    pub fn best_source_uri(&self) -> Option<&str> {
        self.magnet_uri.as_deref().or(self.torrent_url.as_deref())
    }

    /// Human-readable torrent size (IEC: KiB / MiB / GiB).
    pub fn formatted_size(&self) -> String {
        format_bytes(self.size_bytes)
    }
}

/// Search query parameters and filters.
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub query: String,
    pub sources: Vec<TrackerSource>,
    pub limit: usize,
    pub min_seeders: u32,
    pub prefer_russian: bool,
    pub include_single_episodes: bool,
    pub target_season: Option<u32>,
    pub resolved_titles: Vec<String>,
    pub fallback_queries: Vec<String>,
}

impl SearchOptions {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            sources: TrackerSource::all(),
            limit: 25,
            min_seeders: 0,
            prefer_russian: false,
            include_single_episodes: true,
            target_season: None,
            resolved_titles: Vec::new(),
            fallback_queries: Vec::new(),
        }
    }
}

/// Status report of an individual search source for UI display and logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReport {
    pub name: String,
    pub count: usize,
    pub duration_ms: u64,
    pub error: Option<String>,
}

/// Aggregated search report.
/// Non-fatal tracker errors are returned in `warnings` and `sources`
/// so the core crate remains decoupled from terminal output.
#[derive(Debug, Clone, Default)]
pub struct SearchReport {
    pub results: Vec<TorrentResult>,
    pub warnings: Vec<String>,
    pub sources: Vec<SourceReport>,
}

/// BitTorrent engine and cache configuration.
#[derive(Debug, Clone)]
pub struct TorrentEngineConfig {
    /// Explicit download/cache directory; if `None`, resolved automatically via `directories`.
    pub download_dir: Option<PathBuf>,
    /// Whether to keep downloaded files after closing (`false` cleans up temporary cache).
    pub keep_files: bool,
    /// Whether to disable peer upload/seeding during the session.
    pub disable_upload: bool,
    /// Metadata fetch timeout for magnet links.
    pub metadata_timeout: Duration,
}

impl Default for TorrentEngineConfig {
    fn default() -> Self {
        Self {
            download_dir: None,
            keep_files: false,
            disable_upload: true,
            metadata_timeout: Duration::from_secs(20),
        }
    }
}

/// Video file (episode) inside a torrent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeFile {
    pub file_id: usize,
    pub name: String,
    pub size_bytes: u64,
    pub episode_number: Option<f32>,
}

impl EpisodeFile {
    pub fn formatted_size(&self) -> String {
        format_bytes(self.size_bytes)
    }
}

/// External media track kind inside a torrent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackKind {
    Audio,
    Subtitle,
}

/// External audio track or subtitle file matched to an episode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalTrack {
    pub file_id: usize,
    pub kind: TrackKind,
    pub name: String,
    /// Readable track label (e.g., `RUS Sound / AniLibria (.mka)`).
    pub label: String,
    pub size_bytes: u64,
    pub episode_number: Option<f32>,
}

impl ExternalTrack {
    pub fn formatted_size(&self) -> String {
        format_bytes(self.size_bytes)
    }
}

/// External track bound to a local HTTP stream URL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamTrack {
    pub track: ExternalTrack,
    pub url: String,
}

/// External media player selection mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayerKind {
    #[default]
    Auto,
    Iina,
    Mpv,
    None,
}

/// Download progress state of a file piece bucket in the telemetry map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceBucketState {
    Empty,
    Partial,
    Downloaded,
}

/// Live download statistics snapshot for UI rendering.
#[derive(Debug, Clone, Copy, Default)]
pub struct StreamStats {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub download_speed_bps: u64,
    pub connected_peers: usize,
    pub finished: bool,
}

impl StreamStats {
    pub fn progress_percent(&self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        ((self.downloaded_bytes as f64 / self.total_bytes as f64) * 100.0).clamp(0.0, 100.0)
    }
}

/// Watch progress of a single episode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeProgress {
    #[serde(default)]
    pub file_id: usize,
    pub file_name: String,
    #[serde(default)]
    pub episode_number: Option<f32>,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub completed: bool,
    /// Last update Unix timestamp in seconds.
    pub updated_at: u64,
}

impl EpisodeProgress {
    pub const WATCHED_THRESHOLD: f64 = 0.85;

    pub fn is_completed_for(position_secs: f64, duration_secs: f64, eof_reached: bool) -> bool {
        eof_reached
            || (duration_secs > 0.0
                && position_secs.is_finite()
                && duration_secs.is_finite()
                && (position_secs / duration_secs) >= Self::WATCHED_THRESHOLD)
    }

    pub fn progress_ratio(&self) -> f64 {
        if self.duration_secs <= 0.0 {
            return 0.0;
        }
        (self.position_secs / self.duration_secs).clamp(0.0, 1.0)
    }

    pub fn progress_percent(&self) -> f64 {
        self.progress_ratio() * 100.0
    }
}

/// Queued offline episode progress sync item for the active tracker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingShikimoriSync {
    pub anime_id: u64,
    pub episodes: u32,
    #[serde(default)]
    pub total_episodes: Option<u32>,
    #[serde(default)]
    pub manual: bool,
    #[serde(default)]
    pub queued_at: u64,
}

/// Title watch history entry used for resume playback and `anistream -c`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchEntry {
    pub info_hash: String,
    pub torrent_title: String,
    pub magnet: String,
    #[serde(default, alias = "shikimori_id")]
    pub anime_id: Option<u64>,
    #[serde(default)]
    pub total_episodes: Option<u32>,
    #[serde(default)]
    pub last_file_id: usize,
    pub last_file_name: String,
    #[serde(default)]
    pub preferred_audio_label: Option<String>,
    #[serde(default)]
    pub preferred_sub_label: Option<String>,
    #[serde(default)]
    pub episodes: BTreeMap<String, EpisodeProgress>,
    /// Last watch Unix timestamp in seconds.
    pub last_watched_at: u64,
}

/// Current playback position snapshot received from player JSON IPC.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackSnapshot {
    pub position_secs: f64,
    pub duration_secs: f64,
    pub eof_reached: bool,
}

/// Formats seconds into `MM:SS` or `H:MM:SS`.
pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".to_owned();
    }
    let total = secs.floor() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let s = total % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{s:02}")
    } else {
        format!("{mins}:{s:02}")
    }
}

/// Formats a byte count into a human-readable IEC string.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
