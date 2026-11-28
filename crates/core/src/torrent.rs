use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use directories::{ProjectDirs, UserDirs};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, DhtSessionConfig, ManagedTorrent,
    Session, SessionOptions,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::error::{CoreError, Result};
use crate::i18n::{RU_AUDIO_LANG_TOKENS, RU_VOICEOVER_KEYWORDS};
use crate::models::{
    EpisodeFile, ExternalTrack, PieceBucketState, StreamStats, StreamTrack, TorrentEngineConfig,
    TrackKind,
};

const VIDEO_EXTENSIONS: &[&str] = &["mkv", "mp4", "webm", "avi", "mov", "m4v"];
const AUDIO_EXTENSIONS: &[&str] = &["mka", "ac3", "dts", "aac", "flac", "ogg", "opus", "mp3", "m4a"];
const SUBTITLE_EXTENSIONS: &[&str] = &["ass", "ssa", "srt", "vtt"];
const STREAM_CHUNK_SIZE: usize = 64 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEADER_LINES: usize = 64;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const STALE_SESSION_FALLBACK_AGE_MS: u128 = 24 * 60 * 60 * 1000;
const METADATA_HARD_TIMEOUT: Duration = Duration::from_secs(20);
const FALLBACK_MAGNET_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
];

/// Enriches a magnet URI with fallback public trackers if fewer than 2 `tr=` params exist.
pub fn enrich_magnet_with_trackers(uri: &str) -> String {
    let trimmed = uri.trim();
    if !is_magnet_uri(trimmed) {
        return uri.to_owned();
    }
    let query = trimmed.get(8..).unwrap_or("");
    let mut existing_trackers: Vec<String> = Vec::new();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k.eq_ignore_ascii_case("tr") && !v.trim().is_empty() {
            existing_trackers.push(v.trim().to_ascii_lowercase());
        }
    }
    if existing_trackers.len() >= 2 {
        return trimmed.to_owned();
    }

    let mut out = trimmed.to_owned();
    for tracker in FALLBACK_MAGNET_TRACKERS {
        let lower = tracker.to_ascii_lowercase();
        if existing_trackers.contains(&lower) {
            continue;
        }
        if !out.ends_with('&') && !out.ends_with('?') {
            out.push('&');
        }
        let encoded: String = url::form_urlencoded::byte_serialize(tracker.as_bytes()).collect();
        out.push_str("tr=");
        out.push_str(&encoded);
        existing_trackers.push(lower);
    }
    out
}

/// Returns true if the string starts with `magnet:?` (case-insensitive, whitespace-trimmed).
pub fn is_magnet_uri(uri: &str) -> bool {
    let trimmed = uri.trim();
    trimmed
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:?"))
}

/// Extracts the display name (`dn=`) from a magnet URI if present.
pub fn extract_magnet_display_name(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if !is_magnet_uri(trimmed) {
        return None;
    }
    let query = trimmed.get(8..)?;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k.eq_ignore_ascii_case("dn") {
            let clean = v.trim();
            if !clean.is_empty() {
                return Some(clean.to_owned());
            }
        }
    }
    None
}

/// Extracts a normalized 40-char hex `info_hash` from a magnet URI if present.
pub fn extract_magnet_info_hash(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if !is_magnet_uri(trimmed) {
        return None;
    }
    let query = trimmed.get(8..)?;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if !k.eq_ignore_ascii_case("xt") {
            continue;
        }
        let val = v.trim();
        let Some(rest) = val
            .strip_prefix("urn:btih:")
            .or_else(|| val.strip_prefix("URN:BTIH:"))
        else {
            continue;
        };
        let clean = rest.trim();
        if clean.len() == 40 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(clean.to_ascii_lowercase());
        }
        if clean.len() == 32
            && let Some(bytes) = decode_base32_20(clean)
        {
            let mut hex = String::with_capacity(40);
            for b in bytes {
                use std::fmt::Write;
                let _ = write!(&mut hex, "{b:02x}");
            }
            return Some(hex);
        }
    }
    None
}

fn decode_base32_20(input: &str) -> Option<[u8; 20]> {
    let mut buffer: u32 = 0;
    let mut bits_left: u8 = 0;
    let mut out = [0u8; 20];
    let mut idx = 0usize;

    for ch in input.bytes() {
        let val = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a',
            b'2'..=b'7' => ch - b'2' + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | u32::from(val);
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            if idx >= 20 {
                return None;
            }
            out[idx] = ((buffer >> bits_left) & 0xff) as u8;
            idx += 1;
        }
    }

    (idx == 20).then_some(out)
}

/// BitTorrent `librqbit` session manager with temporary cache lifecycle management.
pub struct TorrentEngine {
    session: Arc<Session>,
    work_dir: PathBuf,
    is_temp_dir: bool,
    keep_files: bool,
    metadata_timeout: Duration,
    managed_ids: Vec<usize>,
}

impl TorrentEngine {
    /// Creates a new `librqbit` session in the OS cache directory (or explicit download dir).
    pub async fn new(config: TorrentEngineConfig) -> Result<Self> {
        let (work_dir, is_temp_dir) = resolve_work_dir(&config)?;
        if is_temp_dir && let Some(base_cache) = work_dir.parent() {
            cleanup_stale_session_dirs(base_cache).await;
        }
        tokio::fs::create_dir_all(&work_dir)
            .await
            .map_err(CoreError::Io)?;

        let session_opts = SessionOptions {
            dht: Some(DhtSessionConfig {
                persistence: None,
                ..Default::default()
            }),
            fastresume: config.keep_files,
            persistence: None,
            disable_upload: config.disable_upload,
            ..Default::default()
        };

        let session = Session::new_with_opts(work_dir.clone(), session_opts)
            .await
            .map_err(|e| CoreError::TorrentSessionInit(e.to_string()))?;

        Ok(Self {
            session,
            work_dir,
            is_temp_dir,
            keep_files: config.keep_files,
            metadata_timeout: config.metadata_timeout,
            managed_ids: Vec::new(),
        })
    }

    /// Path to the session working directory (temporary cache or download folder).
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    /// Loads torrent metadata from a magnet URI or `.torrent` URL without downloading payloads,
    /// returning sorted episode video files.
    pub async fn open_torrent(&mut self, source_uri: &str) -> Result<LoadedTorrent> {
        self.open_torrent_with_cached_bytes(source_uri, None).await
    }

    /// Variant of `open_torrent` that can reuse `.torrent` bytes cached by `DownloadManager`.
    pub async fn open_torrent_with_cached_bytes(
        &mut self,
        source_uri: &str,
        cached_torrent_bytes: Option<&[u8]>,
    ) -> Result<LoadedTorrent> {
        let effective_uri = enrich_magnet_with_trackers(source_uri);
        let timeout = self.metadata_timeout.min(METADATA_HARD_TIMEOUT);
        let target_hash = extract_magnet_info_hash(&effective_uri);
        let started = std::time::Instant::now();
        crate::log_info!(
            crate::logger::LogCategory::Torrent,
            "RQBIT",
            "opening torrent (cached_bytes={}, hash={}, timeout={}s)",
            cached_torrent_bytes.is_some_and(|b| !b.is_empty()),
            target_hash.as_deref().unwrap_or("unknown"),
            timeout.as_secs()
        );

        // 1. Check whether this torrent is already present in the active session by `info_hash`.
        let existing_in_session = target_hash.as_deref().and_then(|hash| {
            self.session.with_torrents(|iter| {
                for (id, handle) in iter {
                    let h = handle.info_hash().as_string().to_ascii_lowercase();
                    if h == hash {
                        return Some((id, handle.clone()));
                    }
                }
                None
            })
        });

        let (torrent_id, handle, added_by_this_call) =
            if let Some((id, handle)) = existing_in_session {
                let already_initialized = handle.with_metadata(|_| ()).is_ok();
                if !already_initialized {
                    let _ = self.session.unpause(&handle).await;
                }
                (id, handle, false)
            } else {
                let add_opts = AddTorrentOptions {
                    paused: false,
                    list_only: false,
                    only_files: Some(Vec::new()),
                    overwrite: true,
                    ..Default::default()
                };

                let add_source = match cached_torrent_bytes {
                    Some(bytes) if !bytes.is_empty() => AddTorrent::from_bytes(bytes.to_vec()),
                    _ => AddTorrent::from_url(&effective_uri),
                };

                let add_future = self.session.add_torrent(add_source, Some(add_opts));

                let response = tokio::time::timeout(timeout, add_future)
                    .await
                    .map_err(|_| CoreError::TorrentMetadataTimeout {
                        timeout_secs: timeout.as_secs(),
                    })?
                    .map_err(|e| CoreError::TorrentAdd(e.to_string()))?;

                match response {
                    AddTorrentResponse::Added(id, handle) => (id, handle, true),
                    AddTorrentResponse::AlreadyManaged(id, handle) => (id, handle, false),
                    AddTorrentResponse::ListOnly(_) => {
                        return Err(CoreError::TorrentAdd(
                            "engine returned ListOnly instead of an active torrent handle".to_owned(),
                        ));
                    }
                }
            };

        if !self.managed_ids.contains(&torrent_id) {
            self.managed_ids.push(torrent_id);
        }

        // Wait for metadata initialization so `update_only_files` and `stream` are immediately ready.
        if handle.with_metadata(|_| ()).is_err() {
            let wait_res = tokio::time::timeout(timeout, handle.wait_until_initialized()).await;
            match wait_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    crate::log_error!(
                        crate::logger::LogCategory::Torrent,
                        "RQBIT",
                        "wait_until_initialized error ({} ms): {e}",
                        started.elapsed().as_millis()
                    );
                    if added_by_this_call {
                        let _ = self.session.delete(torrent_id.into(), false).await;
                        self.managed_ids.retain(|&id| id != torrent_id);
                    }
                    return Err(CoreError::TorrentOperation(e.to_string()));
                }
                Err(_) => {
                    let peers = handle
                        .stats()
                        .live
                        .as_ref()
                        .map(|l| l.snapshot.peer_stats.live)
                        .unwrap_or(0);
                    crate::log_error!(
                        crate::logger::LogCategory::Torrent,
                        "RQBIT",
                        "metadata timeout after {}s (peers={peers})",
                        timeout.as_secs()
                    );
                    if added_by_this_call {
                        let _ = self.session.delete(torrent_id.into(), false).await;
                        self.managed_ids.retain(|&id| id != torrent_id);
                    }
                    return Err(CoreError::TorrentMetadataTimeout {
                        timeout_secs: timeout.as_secs(),
                    });
                }
            }
        }

        let info_hash = handle.info_hash().as_string();
        let (episodes, external_tracks) = match extract_torrent_media(&handle) {
            Ok(media) => media,
            Err(err) => {
                if added_by_this_call {
                    let _ = self.session.delete(torrent_id.into(), false).await;
                    self.managed_ids.retain(|&id| id != torrent_id);
                }
                return Err(err);
            }
        };

        if episodes.is_empty() {
            if added_by_this_call {
                let _ = self.session.delete(torrent_id.into(), false).await;
                self.managed_ids.retain(|&id| id != torrent_id);
            }
            return Err(CoreError::NoVideoFiles);
        }

        let peers = handle
            .stats()
            .live
            .as_ref()
            .map(|l| l.snapshot.peer_stats.live)
            .unwrap_or(0);
        crate::log_info!(
            crate::logger::LogCategory::Torrent,
            "RQBIT",
            "metadata ready in {} ms: hash={info_hash}, episodes={}, tracks={}, peers={peers}",
            started.elapsed().as_millis(),
            episodes.len(),
            external_tracks.len()
        );

        Ok(LoadedTorrent {
            session: Arc::clone(&self.session),
            handle,
            torrent_id,
            info_hash,
            episodes,
            external_tracks,
        })
    }

    /// Cleanly stops the BitTorrent session and removes temporary cache unless `keep_files` is set.
    pub async fn shutdown(self) -> Result<()> {
        let delete_files = !self.keep_files;
        for id in self.managed_ids {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                self.session.delete(id.into(), delete_files),
            )
            .await;
        }

        let _ = tokio::time::timeout(Duration::from_secs(2), self.session.stop()).await;

        if delete_files && self.is_temp_dir {
            let _ = tokio::fs::remove_dir_all(&self.work_dir).await;
        }

        Ok(())
    }
}

#[derive(Debug, Clone)]
struct RawExternalTrack {
    file_id: usize,
    kind: TrackKind,
    name: String,
    size_bytes: u64,
    episode_number: Option<f32>,
}

/// Loaded torrent with parsed metadata and sorted video episodes.
pub struct LoadedTorrent {
    session: Arc<Session>,
    handle: Arc<ManagedTorrent>,
    torrent_id: usize,
    info_hash: String,
    episodes: Vec<EpisodeFile>,
    external_tracks: Vec<RawExternalTrack>,
}

impl LoadedTorrent {
    pub fn torrent_id(&self) -> usize {
        self.torrent_id
    }

    pub fn info_hash(&self) -> &str {
        &self.info_hash
    }

    pub fn episodes(&self) -> &[EpisodeFile] {
        &self.episodes
    }

    /// Returns external audio and subtitle tracks matched to the given episode.
    pub fn tracks_for_episode(&self, file_id: usize) -> Result<Vec<ExternalTrack>> {
        let episode = self
            .episodes
            .iter()
            .find(|ep| ep.file_id == file_id)
            .ok_or(CoreError::InvalidFileId(file_id))?;

        Ok(match_tracks_for_episode(
            episode,
            self.episodes.len(),
            &self.external_tracks,
        ))
    }

    /// Selects a specific episode and optional external tracks for sequential streaming,
    /// starting a local HTTP/1.1 `Range` server on `127.0.0.1:0`.
    pub async fn start_stream(
        &self,
        file_id: usize,
        extra_file_ids: &[usize],
    ) -> Result<StreamHandle> {
        let episode = self
            .episodes
            .iter()
            .find(|ep| ep.file_id == file_id)
            .cloned()
            .ok_or(CoreError::InvalidFileId(file_id))?;

        let matched_tracks = self.tracks_for_episode(file_id)?;

        let mut selected = HashSet::with_capacity(1 + extra_file_ids.len());
        selected.insert(file_id);

        let mut selected_extras: Vec<ExternalTrack> = Vec::with_capacity(extra_file_ids.len());
        for &extra_id in extra_file_ids {
            if !selected.insert(extra_id) {
                continue;
            }
            if let Some(track) = matched_tracks.iter().find(|t| t.file_id == extra_id) {
                selected_extras.push(track.clone());
            } else if let Some(raw) = self
                .external_tracks
                .iter()
                .find(|t| t.file_id == extra_id)
            {
                selected_extras.push(ExternalTrack {
                    file_id: raw.file_id,
                    kind: raw.kind,
                    name: raw.name.clone(),
                    label: format_track_label(&raw.name, &episode.name),
                    size_bytes: raw.size_bytes,
                    episode_number: raw.episode_number,
                });
            } else {
                return Err(CoreError::InvalidFileId(extra_id));
            }
        }

        self.session
            .update_only_files(&self.handle, &selected)
            .await
            .map_err(|e| CoreError::TorrentOperation(e.to_string()))?;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(CoreError::StreamServerBind)?;
        let local_addr = listener.local_addr().map_err(CoreError::StreamServerBind)?;

        let mut files_map: HashMap<usize, StreamFileMeta> =
            HashMap::with_capacity(1 + selected_extras.len());
        files_map.insert(
            file_id,
            StreamFileMeta {
                total_len: episode.size_bytes,
                mime_type: mime_type_for_filename(&episode.name),
            },
        );

        let stream_url = build_stream_url(local_addr, file_id, &episode.name, "video.mkv");

        let mut audio_tracks = Vec::new();
        let mut subtitle_tracks = Vec::new();
        for track in selected_extras {
            files_map.insert(
                track.file_id,
                StreamFileMeta {
                    total_len: track.size_bytes,
                    mime_type: mime_type_for_filename(&track.name),
                },
            );
            let fallback = match track.kind {
                TrackKind::Audio => "audio.mka",
                TrackKind::Subtitle => "subtitle.ass",
            };
            let url = build_stream_url(local_addr, track.file_id, &track.name, fallback);
            let stream_track = StreamTrack { track, url };
            match stream_track.track.kind {
                TrackKind::Audio => audio_tracks.push(stream_track),
                TrackKind::Subtitle => subtitle_tracks.push(stream_track),
            }
        }

        // Pre-warm Matroska header and trailing Cues for selected external audio tracks
        // so mpv/IINA detect them promptly over HTTP.
        warm_up_external_audio_tracks(&self.handle, &audio_tracks).await;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = Arc::clone(&self.handle);
        let files_map = Arc::new(files_map);
        let file_piece_range = self
            .handle
            .with_metadata(|meta| meta.file_infos.get(file_id).map(|fi| fi.piece_range.clone()))
            .ok()
            .flatten();
        let api = Api::new(Arc::clone(&self.session), None);

        let server_task = tokio::spawn(run_http_server(
            listener,
            handle,
            files_map,
            shutdown_rx,
        ));

        Ok(StreamHandle {
            url: stream_url,
            episode,
            audio_tracks,
            subtitle_tracks,
            api,
            torrent_id: self.torrent_id,
            file_piece_range,
            shutdown_tx,
            server_task,
        })
    }

    /// Returns a live download statistics snapshot for selected files.
    pub fn stats(&self) -> StreamStats {
        let raw = self.handle.stats();
        let (download_speed_bps, connected_peers) = match raw.live {
            Some(live) => {
                // librqbit reports download_speed in MiB/s.
                let bps = (live.download_speed.mbps * 1_048_576.0).max(0.0) as u64;
                let peers = live.snapshot.peer_stats.live as usize;
                (bps, peers)
            }
            None => (0, 0),
        };

        StreamStats {
            downloaded_bytes: raw.progress_bytes,
            total_bytes: raw.total_bytes,
            download_speed_bps,
            connected_peers,
            finished: raw.finished,
        }
    }
}

/// Active local HTTP stream handle for the selected episode and external tracks.
pub struct StreamHandle {
    url: String,
    episode: EpisodeFile,
    audio_tracks: Vec<StreamTrack>,
    subtitle_tracks: Vec<StreamTrack>,
    api: Api,
    torrent_id: usize,
    file_piece_range: Option<std::ops::Range<u32>>,
    shutdown_tx: watch::Sender<bool>,
    server_task: JoinHandle<()>,
}

impl StreamHandle {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn episode(&self) -> &EpisodeFile {
        &self.episode
    }

    pub fn audio_tracks(&self) -> &[StreamTrack] {
        &self.audio_tracks
    }

    pub fn subtitle_tracks(&self) -> &[StreamTrack] {
        &self.subtitle_tracks
    }

    /// Returns a compact bucketed piece availability map for the active video file.
    pub fn piece_map(&self, buckets: usize) -> Vec<PieceBucketState> {
        if buckets == 0 {
            return Vec::new();
        }
        let Ok((bf, total_pieces)) = self.api.api_dump_haves(self.torrent_id.into()) else {
            return vec![PieceBucketState::Empty; buckets];
        };
        let total = total_pieces as usize;
        let (start, end) = match self.file_piece_range {
            Some(ref r) => ((r.start as usize).min(total), (r.end as usize).min(total)),
            None => (0, total),
        };
        if start >= end {
            return vec![PieceBucketState::Empty; buckets];
        }
        let have: Vec<bool> = (start..end)
            .map(|idx| bf.get(idx).map(|b| *b).unwrap_or(false))
            .collect();
        bucketize_pieces(&have, buckets)
    }

    /// Stops the local HTTP server and closes active streaming readers.
    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.server_task).await;
    }
}

/// Aggregates a boolean piece-have vector into `buckets` summary segments.
pub fn bucketize_pieces(have: &[bool], buckets: usize) -> Vec<PieceBucketState> {
    if buckets == 0 {
        return Vec::new();
    }
    if have.is_empty() {
        return vec![PieceBucketState::Empty; buckets];
    }

    let len = have.len();
    let mut out = Vec::with_capacity(buckets);
    for b in 0..buckets {
        let (start, end) = if len >= buckets {
            ((b * len) / buckets, ((b + 1) * len) / buckets)
        } else {
            let idx = (b * len) / buckets;
            (idx, (idx + 1).min(len))
        };
        let total = end.saturating_sub(start).max(1);
        let downloaded = have[start..end].iter().filter(|&&h| h).count();
        let state = if downloaded == 0 {
            PieceBucketState::Empty
        } else if downloaded >= total {
            PieceBucketState::Downloaded
        } else {
            PieceBucketState::Partial
        };
        out.push(state);
    }
    out
}

fn resolve_work_dir(config: &TorrentEngineConfig) -> Result<(PathBuf, bool)> {
    if let Some(ref custom) = config.download_dir {
        return Ok((custom.clone(), false));
    }

    if config.keep_files {
        if let Some(user_dirs) = UserDirs::new()
            && let Some(downloads) = user_dirs.download_dir()
        {
            return Ok((downloads.join("anistream"), false));
        }
        if let Some(project_dirs) = ProjectDirs::from("io", "anistream", "anistream") {
            return Ok((project_dirs.data_local_dir().join("downloads"), false));
        }
        return Ok((std::env::temp_dir().join("anistream-downloads"), false));
    }

    let base_cache = default_cache_base_dir();

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let pid = std::process::id();

    Ok((base_cache.join(format!("session-{pid}-{ts}")), true))
}

fn default_cache_base_dir() -> PathBuf {
    ProjectDirs::from("io", "anistream", "anistream")
        .map(|dirs| dirs.cache_dir().to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir().join("anistream-cache"))
}

/// Removes temporary `session-<pid>-*` streaming cache directories created by this process.
/// Leaves the persistent `library_dir` and sessions of other PIDs untouched.
pub async fn cleanup_current_pid_session_caches() {
    let base_cache = default_cache_base_dir();
    let Ok(mut entries) = tokio::fs::read_dir(&base_cache).await else {
        return;
    };

    let current_pid = std::process::id();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some((pid, _)) = parse_session_dir_name(name_str)
            && pid == current_pid
        {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

async fn cleanup_stale_session_dirs(base_cache: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(base_cache).await else {
        return;
    };

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let current_pid = std::process::id();

    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some((pid, ts_ms)) = parse_session_dir_name(name_str) else {
            continue;
        };
        if pid == current_pid {
            continue;
        }

        let should_remove = match is_process_alive(pid).await {
            Some(false) => true,
            Some(true) => false,
            None => now_ms.saturating_sub(ts_ms) > STALE_SESSION_FALLBACK_AGE_MS,
        };

        if should_remove {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

fn parse_session_dir_name(name: &str) -> Option<(u32, u128)> {
    let rest = name.strip_prefix("session-")?;
    let (pid_str, ts_str) = rest.split_once('-')?;
    let pid = pid_str.parse::<u32>().ok()?;
    let ts_ms = ts_str.parse::<u128>().ok()?;
    Some((pid, ts_ms))
}

async fn is_process_alive(pid: u32) -> Option<bool> {
    if pid == 0 {
        return Some(false);
    }

    #[cfg(target_os = "linux")]
    {
        return Some(Path::new(&format!("/proc/{pid}")).exists());
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let pid_str = pid.to_string();
        let res = tokio::task::spawn_blocking(move || {
            std::process::Command::new("/bin/kill")
                .args(["-0", &pid_str])
                .output()
        })
        .await
        .ok()?
        .ok()?;

        if res.status.success() {
            return Some(true);
        }
        let stderr = String::from_utf8_lossy(&res.stderr).to_ascii_lowercase();
        if stderr.contains("no such process") {
            return Some(false);
        }
        if stderr.contains("operation not permitted") {
            return Some(true);
        }
        None
    }

    #[cfg(windows)]
    {
        let filter = format!("PID eq {pid}");
        let res = tokio::task::spawn_blocking(move || {
            std::process::Command::new("tasklist")
                .args(["/FI", &filter, "/NH", "/FO", "CSV"])
                .output()
        })
        .await
        .ok()?
        .ok()?;

        if !res.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&res.stdout);
        let needle = format!("\"{pid}\"");
        if stdout.contains(&needle) {
            Some(true)
        } else {
            Some(false)
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

fn build_stream_url(
    local_addr: std::net::SocketAddr,
    file_id: usize,
    file_path: &str,
    fallback_name: &str,
) -> String {
    let file_name_only = Path::new(file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback_name);
    let encoded_name = percent_encode_path_segment(file_name_only);
    format!("http://{local_addr}/stream/{file_id}/{encoded_name}")
}

fn percent_encode_path_segment(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let is_unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

fn extract_torrent_media(
    handle: &ManagedTorrent,
) -> Result<(Vec<EpisodeFile>, Vec<RawExternalTrack>)> {
    let (mut episodes, tracks) = handle
        .with_metadata(|meta| {
            let mut ep_list = Vec::new();
            let mut track_list = Vec::new();
            for (file_id, file_info) in meta.file_infos.iter().enumerate() {
                if file_info.attrs.padding {
                    continue;
                }
                let path = &file_info.relative_filename;
                let name = path.to_string_lossy().replace('\\', "/");

                if is_video_path(path) {
                    let episode_number = extract_episode_number(&name);
                    ep_list.push(EpisodeFile {
                        file_id,
                        name,
                        size_bytes: file_info.len,
                        episode_number,
                    });
                } else if let Some(kind) = classify_external_track_path(path) {
                    let episode_number = extract_track_episode_number(&name);
                    track_list.push(RawExternalTrack {
                        file_id,
                        kind,
                        name,
                        size_bytes: file_info.len,
                        episode_number,
                    });
                }
            }
            (ep_list, track_list)
        })
        .map_err(|e| CoreError::TorrentOperation(e.to_string()))?;

    episodes.sort_by(|a, b| natural_cmp(&a.name, &b.name).then_with(|| a.file_id.cmp(&b.file_id)));

    Ok((episodes, tracks))
}

fn match_tracks_for_episode(
    episode: &EpisodeFile,
    all_episodes_count: usize,
    raw_tracks: &[RawExternalTrack],
) -> Vec<ExternalTrack> {
    let video_stem = file_stem_lower(&episode.name);
    let video_season = extract_season_number(&episode.name);

    let mut matched = Vec::new();
    for track in raw_tracks {
        if let (Some(vs), Some(ts)) = (video_season, extract_season_number(&track.name))
            && vs != ts
        {
            continue;
        }

        let episode_match = match (episode.episode_number, track.episode_number) {
            (Some(ev), Some(et)) => (ev - et).abs() < 0.01,
            _ => false,
        };

        let track_stem = file_stem_lower(&track.name);
        let stem_match = !video_stem.is_empty() && stems_match(&video_stem, &track_stem);

        let single_video_fallback = all_episodes_count == 1
            && episode.episode_number.is_none()
            && track.episode_number.is_none();

        if episode_match || stem_match || single_video_fallback {
            matched.push(ExternalTrack {
                file_id: track.file_id,
                kind: track.kind,
                name: track.name.clone(),
                label: format_track_label(&track.name, &episode.name),
                size_bytes: track.size_bytes,
                episode_number: track.episode_number,
            });
        }
    }

    matched.sort_by(|a, b| {
        track_kind_rank(a.kind)
            .cmp(&track_kind_rank(b.kind))
            .then_with(|| natural_cmp(&a.label, &b.label))
            .then_with(|| natural_cmp(&a.name, &b.name))
            .then_with(|| a.file_id.cmp(&b.file_id))
    });

    matched
}

fn track_kind_rank(kind: TrackKind) -> u8 {
    match kind {
        TrackKind::Audio => 0,
        TrackKind::Subtitle => 1,
    }
}

fn file_stem_lower(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn stems_match(video_stem: &str, track_stem: &str) -> bool {
    if track_stem == video_stem {
        return true;
    }
    let Some(rest) = track_stem.strip_prefix(video_stem) else {
        return false;
    };
    rest.starts_with('.') || rest.starts_with('_') || rest.starts_with(' ') || rest.starts_with('-')
}

fn format_track_label(track_path: &str, video_path: &str) -> String {
    let ext = Path::new(track_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let ext_suffix = ext
        .as_deref()
        .map(|e| format!(" (.{e})"))
        .unwrap_or_default();

    let track_dirs: Vec<&str> = track_path
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let video_dirs: Vec<&str> = video_path
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();

    let common_prefix = track_dirs
        .iter()
        .zip(video_dirs.iter())
        .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
        .count();

    let relative_track_dirs = &track_dirs[common_prefix..];
    if !relative_track_dirs.is_empty() {
        return format!("{}{}", relative_track_dirs.join(" / "), ext_suffix);
    }

    let track_stem = Path::new(track_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(track_path)
        .trim();
    let video_stem = Path::new(video_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();

    if !video_stem.is_empty()
        && track_stem.len() > video_stem.len()
        && track_stem
            .get(..video_stem.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(video_stem))
        && let Some(raw_tail) = track_stem.get(video_stem.len()..)
    {
        let tail = raw_tail.trim_start_matches(['.', '_', ' ', '-']);
        if !tail.is_empty() {
            return format!("{tail}{ext_suffix}");
        }
    }

    format!("{track_stem}{ext_suffix}")
}

const TRACK_KEYWORD_STOPWORDS: &[&str] = &[
    "sound",
    "audio",
    "sub",
    "subs",
    "subtitles",
    "subtitle",
    "video",
    "season",
    "ep",
    "episode",
    "mkv",
    "mka",
    "ac3",
    "dts",
    "aac",
    "flac",
    "ogg",
    "mp3",
    "ass",
    "ssa",
    "srt",
    "vtt",
    "1080p",
    "720p",
    "480p",
    "10bit",
    "hevc",
    "x264",
    "x265",
];

/// Extracts a stable group/folder/studio signature for a track, stripped of episode numbers,
/// so tracks can be matched across episode 1, 2, and subsequent episodes.
pub fn extract_track_signature(track: &ExternalTrack) -> String {
    signature_from_name_and_label(&track.name, &track.label)
}

fn signature_from_name_and_label(name: &str, label: &str) -> String {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let ext_suffix = ext
        .as_deref()
        .map(|e| format!(" (.{e})"))
        .unwrap_or_default();

    // Strip episode numbers from parent folder names when studio directories exist.
    if let Some(dir) = cleaned_parent_dir(name) {
        return format!("{dir}{ext_suffix}");
    }

    let cleaned_label = strip_episode_tokens(label);
    if !cleaned_label.is_empty() {
        return cleaned_label;
    }

    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let cleaned_stem = strip_episode_tokens(stem);
    if cleaned_stem.is_empty() {
        label.to_owned()
    } else {
        format!("{cleaned_stem}{ext_suffix}")
    }
}

/// Selects the best track for an episode using the saved label/signature:
/// 1) exact match on `label` or normalized signature/folder;
/// 2) studio/language keyword overlap + extension match.
pub fn match_preferred_track<'a>(
    tracks: &'a [ExternalTrack],
    preferred: &str,
) -> Option<&'a ExternalTrack> {
    let pref_trimmed = preferred.trim();
    if pref_trimmed.is_empty() || tracks.is_empty() {
        return None;
    }

    let pref_sig = strip_episode_tokens(pref_trimmed);
    let pref_ext = extract_ext_from_label_or_path(pref_trimmed);
    let pref_keywords = extract_track_keywords(pref_trimmed);

    let mut best: Option<(usize, &'a ExternalTrack)> = None;

    for track in tracks {
        let track_sig = extract_track_signature(track);
        let mut score: usize = 0;

        if track.label.eq_ignore_ascii_case(pref_trimmed) {
            score = 10_000;
        } else if !pref_sig.is_empty() && track_sig.eq_ignore_ascii_case(&pref_sig) {
            score = 8_000;
        } else if let Some(track_dir) = cleaned_parent_dir(&track.name)
            && track_dir.eq_ignore_ascii_case(pref_sig.trim_end_matches([')', '(']))
        {
            score = 6_000;
        } else if !pref_keywords.is_empty() {
            let candidate_haystack = format!("{} {}", track.name, track.label);
            let cand_keywords = extract_track_keywords(&candidate_haystack);
            let overlap = pref_keywords
                .iter()
                .filter(|kw| cand_keywords.contains(*kw))
                .count();
            if overlap > 0 {
                let ratio_bonus = (overlap * 100) / pref_keywords.len().max(1);
                let track_ext = Path::new(&track.name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                let ext_bonus = if pref_ext.is_some() && pref_ext == track_ext {
                    20
                } else {
                    0
                };
                score = overlap * 100 + ratio_bonus + ext_bonus;
            }
        }

        if score > 0 && best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, track));
        }
    }

    best.map(|(_, track)| track)
}

fn cleaned_parent_dir(path: &str) -> Option<String> {
    let (dir, _) = path.rsplit_once('/')?;
    let cleaned_parts: Vec<String> = dir
        .split('/')
        .map(strip_episode_tokens)
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned_parts.is_empty() {
        None
    } else {
        Some(cleaned_parts.join(" / "))
    }
}

fn strip_episode_tokens(raw: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    for part in raw.split_whitespace() {
        let trimmed = part.trim();
        if trimmed.is_empty() || trimmed == "-" || trimmed == "—" {
            continue;
        }
        // Keep trailing extension markers such as `(.mka)`.
        if trimmed.starts_with("(. ") || (trimmed.starts_with("(.") && trimmed.ends_with(')')) {
            tokens.push(trimmed.to_owned());
            continue;
        }
        let inner = trimmed.trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')'));
        if is_episode_token(inner) {
            continue;
        }
        // Strip leading episode prefixes like `01_full` -> `full`.
        let cleaned_inner = strip_leading_episode_prefix(inner);
        if cleaned_inner.is_empty() {
            continue;
        }
        let rebuilt = if trimmed.starts_with('[') && trimmed.ends_with(']') {
            format!("[{cleaned_inner}]")
        } else if trimmed.starts_with('(') && trimmed.ends_with(')') {
            format!("({cleaned_inner})")
        } else {
            cleaned_inner
        };
        tokens.push(rebuilt);
    }
    tokens.join(" ")
}

fn is_episode_token(token: &str) -> bool {
    let lower = token.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower == "ep" || lower == "episode" {
        return true;
    }
    // `S01E05`, `E05`, `EP05`, `05`, `05v2`, `12.5`
    if let Some(after_s) = lower.strip_prefix('s') {
        let digits_s: String = after_s.chars().take_while(char::is_ascii_digit).collect();
        if !digits_s.is_empty() {
            let rest = &after_s[digits_s.len()..];
            if let Some(after_e) = rest.strip_prefix('e')
                && is_pure_ep_num_or_ver(after_e)
            {
                return true;
            }
        }
    }
    if let Some(after_ep) = lower.strip_prefix("ep").or_else(|| lower.strip_prefix('e'))
        && is_pure_ep_num_or_ver(after_ep.trim_start_matches('.'))
    {
        return true;
    }
    is_pure_ep_num_or_ver(&lower)
}

fn is_pure_ep_num_or_ver(s: &str) -> bool {
    let base = s.split('v').next().unwrap_or(s);
    if base.is_empty() || base.len() > 5 {
        return false;
    }
    if !base.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return false;
    }
    let Ok(val) = base.parse::<f32>() else {
        return false;
    };
    (0.0..=1500.0).contains(&val)
}

fn strip_leading_episode_prefix(token: &str) -> String {
    let lower = token.to_ascii_lowercase();
    if let Some((head, tail)) = lower.split_once(['_', '.'])
        && is_episode_token(head)
        && !tail.is_empty()
        && let Some(stripped) = token.get(head.len() + 1..)
    {
        return stripped.to_owned();
    }
    token.to_owned()
}

fn extract_ext_from_label_or_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(open) = trimmed.rfind("(.")
        && let Some(after_open) = trimmed.get(open + 2..)
        && let Some(close) = after_open.find(')')
    {
        let ext = after_open
            .get(..close)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !ext.is_empty() {
            return Some(ext);
        }
    }
    Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
}

fn extract_track_keywords(raw: &str) -> HashSet<String> {
    raw.split(|c: char| !c.is_alphanumeric())
        .filter_map(|part| {
            let lower = part.trim().to_lowercase();
            if lower.chars().count() < 2 {
                return None;
            }
            if lower.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            if is_episode_token(&lower) || TRACK_KEYWORD_STOPWORDS.contains(&lower.as_str()) {
                return None;
            }
            Some(lower)
        })
        .collect()
}

fn extract_season_number(path: &str) -> Option<u32> {
    let lower = path.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let len = bytes.len();

    let mut i = 0;
    while i < len {
        let is_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if is_boundary && bytes[i] == b's' {
            let mut j = i + 1;
            let start = j;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start
                && j < len
                && bytes[j] == b'e'
                && let Some(season_slice) = lower.get(start..j)
                && let Ok(season) = season_slice.parse::<u32>()
            {
                return Some(season);
            }
        }
        if is_boundary
            && bytes[i] == b's'
            && let Some(after_season) = lower.get(i..).and_then(|s| s.strip_prefix("season"))
        {
            let after = after_season.trim_start_matches([' ', '.', '_', '-']);
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty()
                && let Ok(season) = digits.parse::<u32>()
            {
                return Some(season);
            }
        }
        i += 1;
    }

    None
}

fn extract_track_episode_number(path: &str) -> Option<f32> {
    if let Some(ep) = extract_episode_number(path) {
        return Some(ep);
    }

    let file_name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path);
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name)
        .trim();

    let num = parse_leading_episode_number(stem)?;
    // Do not treat 4-digit years (e.g. `2023.mka`) as episode numbers.
    if (1900.0..=2100.0).contains(&num) && num.fract() == 0.0 {
        return None;
    }
    Some(num)
}

fn is_video_path(path: &Path) -> bool {
    has_extension(path, VIDEO_EXTENSIONS)
}

fn classify_external_track_path(path: &Path) -> Option<TrackKind> {
    if has_extension(path, AUDIO_EXTENSIONS) {
        Some(TrackKind::Audio)
    } else if has_extension(path, SUBTITLE_EXTENSIONS) {
        Some(TrackKind::Subtitle)
    } else {
        None
    }
}

fn has_extension(path: &Path, allowed: &[&str]) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    allowed.iter().any(|item| ext.eq_ignore_ascii_case(item))
}

fn mime_type_for_filename(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    match ext.as_deref() {
        Some("mkv") => "video/x-matroska",
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("avi") => "video/x-msvideo",
        Some("mov") => "video/quicktime",
        Some("mka") => "audio/x-matroska",
        Some("ac3") => "audio/ac3",
        Some("dts") => "audio/vnd.dts",
        Some("aac") => "audio/aac",
        Some("flac") => "audio/flac",
        Some("ogg" | "opus") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("ass" | "ssa") => "text/x-ssa; charset=utf-8",
        Some("srt") => "application/x-subrip; charset=utf-8",
        Some("vtt") => "text/vtt; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[derive(Debug, Clone, Copy)]
struct StreamFileMeta {
    total_len: u64,
    mime_type: &'static str,
}

async fn run_http_server(
    listener: TcpListener,
    handle: Arc<ManagedTorrent>,
    files_map: Arc<HashMap<usize, StreamFileMeta>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accept_res = listener.accept() => {
                let Ok((stream, _peer)) = accept_res else {
                    break;
                };
                let _ = stream.set_nodelay(true);
                let handle = Arc::clone(&handle);
                let files_map = Arc::clone(&files_map);
                let conn_shutdown = shutdown_rx.clone();

                tokio::spawn(async move {
                    let _ = handle_http_connection(
                        stream,
                        handle,
                        files_map,
                        conn_shutdown,
                    ).await;
                });
            }
        }
    }
}

enum HttpMethod {
    Get,
    Head,
}

#[derive(Debug, PartialEq, Eq)]
enum RangeSpec {
    Full,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

fn parse_stream_file_id(path: &str) -> Option<usize> {
    let rest = path.strip_prefix("/stream/")?;
    let id_segment = rest.split('/').next().unwrap_or("");
    if id_segment.is_empty() {
        return None;
    }
    id_segment.parse::<usize>().ok()
}

async fn handle_http_connection(
    mut stream: TcpStream,
    handle: Arc<ManagedTorrent>,
    files_map: Arc<HashMap<usize, StreamFileMeta>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let parsed_req =
        match tokio::time::timeout(HEADER_READ_TIMEOUT, read_http_request(&mut stream)).await {
            Ok(Ok(Some(req))) => req,
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(_)) | Err(_) => {
                let _ = write_simple_response(&mut stream, "400 Bad Request", &[]).await;
                return Ok(());
            }
        };

    let (method, path, range_header) = parsed_req;

    let method = match method.as_str() {
        "GET" => HttpMethod::Get,
        "HEAD" => HttpMethod::Head,
        _ => {
            write_simple_response(
                &mut stream,
                "405 Method Not Allowed",
                &[("Allow", "GET, HEAD")],
            )
            .await?;
            return Ok(());
        }
    };

    let Some(file_id) = parse_stream_file_id(&path) else {
        write_simple_response(&mut stream, "404 Not Found", &[]).await?;
        return Ok(());
    };

    let Some(&file_meta) = files_map.get(&file_id) else {
        write_simple_response(&mut stream, "404 Not Found", &[]).await?;
        return Ok(());
    };

    let total_len = file_meta.total_len;
    let mime_type = file_meta.mime_type;

    let range_spec = match range_header.as_deref() {
        Some(hdr) => parse_range_header(hdr, total_len),
        None => RangeSpec::Full,
    };

    let (start, end, is_partial) = match range_spec {
        RangeSpec::Full => {
            if total_len == 0 {
                let header = format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Type: {mime_type}\r\n\
                     Accept-Ranges: bytes\r\n\
                     Content-Length: 0\r\n\
                     Connection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes()).await?;
                stream.flush().await?;
                return Ok(());
            }
            (0, total_len - 1, false)
        }
        RangeSpec::Partial { start, end } => (start, end, true),
        RangeSpec::Unsatisfiable => {
            let cr = format!("bytes */{total_len}");
            write_simple_response(
                &mut stream,
                "416 Range Not Satisfiable",
                &[("Content-Range", cr.as_str())],
            )
            .await?;
            return Ok(());
        }
    };

    let content_len = end - start + 1;
    let headers = if is_partial {
        format!(
            "HTTP/1.1 206 Partial Content\r\n\
             Content-Type: {mime_type}\r\n\
             Accept-Ranges: bytes\r\n\
             Content-Range: bytes {start}-{end}/{total_len}\r\n\
             Content-Length: {content_len}\r\n\
             Connection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: {mime_type}\r\n\
             Accept-Ranges: bytes\r\n\
             Content-Length: {content_len}\r\n\
             Connection: close\r\n\r\n"
        )
    };

    stream.write_all(headers.as_bytes()).await?;

    if matches!(method, HttpMethod::Head) {
        stream.flush().await?;
        return Ok(());
    }

    let Ok(mut file_stream) = handle.stream(file_id).await else {
        return Ok(());
    };

    if start > 0 && file_stream.seek(SeekFrom::Start(start)).await.is_err() {
        return Ok(());
    }

    let mut buf = vec![0u8; STREAM_CHUNK_SIZE];
    let mut remaining = content_len;

    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let read_res = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = file_stream.read(&mut buf[..to_read]) => res,
        };

        let n = match read_res {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };

        if stream.write_all(&buf[..n]).await.is_err() {
            // Player closed connection (normal behavior during seek).
            break;
        }
        remaining -= n as u64;
    }

    let _ = stream.flush().await;
    Ok(())
}

async fn read_http_request(
    stream: &mut TcpStream,
) -> std::io::Result<Option<(String, String, Option<String>)>> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();

    let n = reader.read_line(&mut request_line).await?;
    if n == 0 {
        return Ok(None);
    }
    if request_line.len() > MAX_HEADER_LINE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "request line too long",
        ));
    }

    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing HTTP method",
        ));
    };
    let Some(raw_target) = parts.next() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing HTTP target",
        ));
    };
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_owned();

    let mut range_header = None;
    let mut line = String::new();

    for _ in 0..MAX_HEADER_LINES {
        line.clear();
        let read = reader.read_line(&mut line).await?;
        if read == 0 {
            break;
        }
        if line.len() > MAX_HEADER_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "header line too long",
            ));
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }

        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("range")
        {
            range_header = Some(value.trim().to_owned());
        }
    }

    Ok(Some((method.to_owned(), path, range_header)))
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: &str,
    extra_headers: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        resp.push_str(k);
        resp.push_str(": ");
        resp.push_str(v);
        resp.push_str("\r\n");
    }
    resp.push_str("\r\n");
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await
}

/// Parses RFC 7233 `Range: bytes=...` header.
fn parse_range_header(header: &str, total_len: u64) -> RangeSpec {
    if total_len == 0 {
        return RangeSpec::Unsatisfiable;
    }

    let trimmed = header.trim();
    let Some(spec) = trimmed
        .strip_prefix("bytes=")
        .or_else(|| trimmed.strip_prefix("BYTES="))
    else {
        return RangeSpec::Full;
    };

    // Take the first range (media players do not request multipart ranges).
    let first_range = spec.split(',').next().unwrap_or("").trim();
    let Some((start_str, end_str)) = first_range.split_once('-') else {
        return RangeSpec::Unsatisfiable;
    };

    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if start_str.is_empty() {
        // Suffix byte range: `bytes=-500` (last 500 bytes).
        let Ok(suffix) = end_str.parse::<u64>() else {
            return RangeSpec::Unsatisfiable;
        };
        if suffix == 0 {
            return RangeSpec::Unsatisfiable;
        }
        let start = total_len.saturating_sub(suffix);
        return RangeSpec::Partial {
            start,
            end: total_len - 1,
        };
    }

    let Ok(start) = start_str.parse::<u64>() else {
        return RangeSpec::Unsatisfiable;
    };
    if start >= total_len {
        return RangeSpec::Unsatisfiable;
    }

    if end_str.is_empty() {
        return RangeSpec::Partial {
            start,
            end: total_len - 1,
        };
    }

    let Ok(raw_end) = end_str.parse::<u64>() else {
        return RangeSpec::Unsatisfiable;
    };
    if raw_end < start {
        return RangeSpec::Unsatisfiable;
    }

    RangeSpec::Partial {
        start,
        end: raw_end.min(total_len - 1),
    }
}

/// Natural string comparison (numeric runs compared as integers, text case-insensitively).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut a_bytes = a.chars().peekable();
    let mut b_bytes = b.chars().peekable();

    loop {
        match (a_bytes.peek().copied(), b_bytes.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ac), Some(bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut a_num_str = String::new();
                while let Some(&c) = a_bytes.peek() {
                    if c.is_ascii_digit() {
                        a_num_str.push(c);
                        a_bytes.next();
                    } else {
                        break;
                    }
                }

                let mut b_num_str = String::new();
                while let Some(&c) = b_bytes.peek() {
                    if c.is_ascii_digit() {
                        b_num_str.push(c);
                        b_bytes.next();
                    } else {
                        break;
                    }
                }

                let a_val = a_num_str.trim_start_matches('0');
                let b_val = b_num_str.trim_start_matches('0');

                let ord = a_val
                    .len()
                    .cmp(&b_val.len())
                    .then_with(|| a_val.cmp(b_val))
                    .then_with(|| a_num_str.len().cmp(&b_num_str.len()));

                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(ac), Some(bc)) => {
                a_bytes.next();
                b_bytes.next();
                let ord = ac
                    .to_lowercase()
                    .cmp(bc.to_lowercase())
                    .then_with(|| ac.cmp(&bc));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Attempts to extract an episode number from a video filename without regex dependencies.
pub fn extract_episode_number(path: &str) -> Option<f32> {
    let file_name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path);
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);

    let lower = stem.to_ascii_lowercase();

    // 1. S01E05 / E05 / EP05 / Ep. 05 / Episode 05
    if let Some(ep) = extract_after_episode_marker(&lower) {
        return Some(ep);
    }

    // 2. Classic anime dash format: `Title - 01 (1080p)`, `Title - 12v2`, `Title - 12.5`
    if let Some(ep) = extract_after_dash(stem) {
        return Some(ep);
    }

    // 3. Bracketed episode number: `[03]` (skipping CRC32/resolutions/years)
    if let Some(ep) = extract_bracketed_episode(stem) {
        return Some(ep);
    }

    None
}

fn extract_after_episode_marker(lower: &str) -> Option<f32> {
    let bytes = lower.as_bytes();
    let len = bytes.len();

    let mut i = 0;
    while i < len {
        // SxxExx
        if bytes[i] == b's' && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut j = i + 1;
            let s_start = j;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > s_start
                && j < len
                && bytes[j] == b'e'
                && let Some(tail) = lower.get(j + 1..)
                && let Some(num) = parse_leading_episode_number(tail)
            {
                return Some(num);
            }
        }

        // `episode`, `ep.`, `ep `, `e01`
        let is_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if is_boundary
            && bytes[i] == b'e'
            && let Some(rest) = lower.get(i..)
        {
            let after_marker = if let Some(r) = rest.strip_prefix("episode") {
                Some(r)
            } else if let Some(r) = rest.strip_prefix("ep") {
                Some(r)
            } else if let Some(r) = rest.strip_prefix('e')
                && r.as_bytes().first().is_some_and(u8::is_ascii_digit)
            {
                Some(r)
            } else {
                None
            };

            if let Some(after) = after_marker {
                let trimmed = after.trim_start_matches([' ', '.', '_', '-']);
                if let Some(num) = parse_leading_episode_number(trimmed) {
                    return Some(num);
                }
            }
        }

        i += 1;
    }

    None
}

fn extract_after_dash(stem: &str) -> Option<f32> {
    // Scan " - " separators right-to-left since titles themselves can contain dashes.
    let mut search_end = stem.len();
    while let Some(prefix) = stem.get(..search_end)
        && let Some(pos) = prefix.rfind(" - ")
    {
        let after = stem.get(pos + 3..).unwrap_or("").trim_start();
        if let Some(num) = parse_leading_episode_number(after) {
            return Some(num);
        }
        search_end = pos;
    }
    None
}

fn is_technical_bracket_tag(inside: &str) -> bool {
    let trimmed = inside.trim();
    if trimmed.is_empty() {
        return true;
    }
    // 8-char CRC32 hex hash (e.g. [C8B6130B])
    if trimmed.len() == 8 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "480" | "720" | "1080" | "2160" | "480p" | "720p" | "1080p" | "2160p" | "10bit" | "x264" | "x265"
    ) || lower.contains("1080p")
        || lower.contains("720p")
        || lower.contains("480p")
        || lower.contains("2160p")
        || lower.contains("ma10p")
        || lower.contains("10bit")
        || lower.contains("x264")
        || lower.contains("x265")
}

fn extract_bracketed_episode(stem: &str) -> Option<f32> {
    let mut rest = stem;
    while let Some(open) = rest.find('[') {
        let Some(after_open) = rest.get(open + 1..) else {
            break;
        };
        let Some(close) = after_open.find(']') else {
            break;
        };
        let inside = after_open.get(..close).unwrap_or("").trim();
        if !is_technical_bracket_tag(inside)
            && let Some(num) = parse_exact_episode_token(inside)
        {
            return Some(num);
        }
        rest = after_open.get(close + 1..).unwrap_or("");
    }
    None
}

fn parse_leading_episode_number(s: &str) -> Option<f32> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return None;
    }

    let mut end = 0;
    let mut seen_dot = false;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_digit() {
            end += 1;
        } else if b == b'.'
            && !seen_dot
            && bytes.get(end + 1).is_some_and(u8::is_ascii_digit)
            && !bytes.get(end + 2).is_some_and(u8::is_ascii_digit)
        {
            // Single-digit fractional episode (e.g. `12.5`) so `.1080p`/`.2023` don't merge.
            seen_dot = true;
            end += 1;
        } else {
            break;
        }
    }

    let token = s.get(..end)?;
    let trailing = s.get(end..).unwrap_or("");

    // Reject technical suffixes such as `1080p`, `10bit`, `265`, `x264`, `fps`.
    let trailing_lower = trailing.to_ascii_lowercase();
    if trailing_lower.starts_with('p')
        || trailing_lower.starts_with("bit")
        || trailing_lower.starts_with("fps")
        || trailing_lower.starts_with('k')
        || trailing_lower.starts_with('x')
    {
        return None;
    }

    // Allow version suffix (`12v2`) or clean separator boundary.
    if let Some(first_after) = trailing.chars().next() {
        let is_version = matches!(first_after, 'v' | 'V')
            && trailing.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
        let is_sep = matches!(
            first_after,
            ' ' | '.' | '_' | '-' | '[' | ']' | '(' | ')' | '~'
        );
        if !is_version && !is_sep {
            return None;
        }
    }

    let val: f32 = token.parse().ok()?;
    if !(0.0..=1900.0).contains(&val) {
        return None;
    }
    Some(val)
}

fn parse_exact_episode_token(token: &str) -> Option<f32> {
    if token.is_empty() || token.len() > 6 {
        return None;
    }
    let clean = token.split(['v', 'V']).next().unwrap_or(token).trim();
    if clean.is_empty()
        || matches!(clean, "480" | "720" | "1080" | "2160")
        || !clean.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return None;
    }
    let val: f32 = clean.parse().ok()?;
    if (1.0..=1500.0).contains(&val) {
        Some(val)
    } else {
        None
    }
}

/// Returns resume timestamp (secs) when the episode is incomplete and > 5s watched.
pub fn resume_position_for_episode(
    history: Option<&crate::models::WatchEntry>,
    episode_name: &str,
) -> Option<f64> {
    let prog = history?.episodes.get(episode_name)?;
    if !prog.completed && prog.position_secs > 5.0 {
        Some(prog.position_secs)
    } else {
        None
    }
}

const EXTERNAL_AUDIO_WARMUP_MAX_BYTES: u64 = 200 * 1024 * 1024;
const EXTERNAL_AUDIO_WARMUP_HEAD_BYTES: usize = 128 * 1024;
const EXTERNAL_AUDIO_WARMUP_TAIL_BYTES: usize = 64 * 1024;
const EXTERNAL_AUDIO_WARMUP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(3500);

async fn warm_up_external_audio_tracks(
    handle: &Arc<librqbit::ManagedTorrent>,
    audio_tracks: &[StreamTrack],
) {
    for stream_track in audio_tracks {
        let size = stream_track.track.size_bytes;
        if size == 0 || size > EXTERNAL_AUDIO_WARMUP_MAX_BYTES {
            continue;
        }
        let file_id = stream_track.track.file_id;
        let started = std::time::Instant::now();
        match tokio::time::timeout(
            EXTERNAL_AUDIO_WARMUP_TIMEOUT,
            warm_up_single_file_head_tail(handle, file_id, size),
        )
        .await
        {
            Ok(Ok(())) => {
                crate::log_info!(
                    crate::logger::LogCategory::Torrent,
                    "RQBIT",
                    "warmed up external audio file_id={file_id} ({} bytes) in {} ms",
                    size,
                    started.elapsed().as_millis()
                );
            }
            Ok(Err(())) => {
                crate::log_warn!(
                    crate::logger::LogCategory::Torrent,
                    "RQBIT",
                    "failed to warm up external audio file_id={file_id}"
                );
            }
            Err(_) => {
                crate::log_warn!(
                    crate::logger::LogCategory::Torrent,
                    "RQBIT",
                    "external audio warmup timeout file_id={file_id} ({} ms)",
                    started.elapsed().as_millis()
                );
            }
        }
    }
}

async fn warm_up_single_file_head_tail(
    handle: &Arc<librqbit::ManagedTorrent>,
    file_id: usize,
    size_bytes: u64,
) -> std::result::Result<(), ()> {
    use tokio::io::AsyncSeekExt;

    let mut stream = handle.clone().stream(file_id).await.map_err(|_| ())?;
    let head_len = (size_bytes as usize).min(EXTERNAL_AUDIO_WARMUP_HEAD_BYTES);
    read_up_to(&mut stream, head_len).await;

    if size_bytes > EXTERNAL_AUDIO_WARMUP_HEAD_BYTES as u64 {
        let tail_start = size_bytes.saturating_sub(EXTERNAL_AUDIO_WARMUP_TAIL_BYTES as u64);
        if stream
            .seek(std::io::SeekFrom::Start(tail_start))
            .await
            .is_ok()
        {
            let tail_len = (size_bytes - tail_start) as usize;
            read_up_to(&mut stream, tail_len).await;
        }
    }
    Ok(())
}

async fn read_up_to<R: tokio::io::AsyncRead + Unpin>(reader: &mut R, target_bytes: usize) {
    use tokio::io::AsyncReadExt;

    let mut remaining = target_bytes;
    let mut buf = [0u8; 16 * 1024];
    while remaining > 0 {
        let chunk = remaining.min(buf.len());
        match reader.read(&mut buf[..chunk]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => remaining = remaining.saturating_sub(n),
        }
    }
}

fn prefers_russian_audio_lang(preferred_audio_lang: &str) -> bool {
    let lower = preferred_audio_lang.trim().to_lowercase();
    matches!(lower.as_str(), "rus" | "ru" | "russian")
        || RU_AUDIO_LANG_TOKENS.contains(&lower.as_str())
}

fn russian_audio_score(track: &ExternalTrack) -> u32 {
    let name_lower = track.name.to_lowercase();
    let label_lower = track.label.to_lowercase();
    let combined = format!("{name_lower} {label_lower}");
    let tokens: Vec<&str> = combined
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();

    let mut score = 0u32;
    if tokens
        .iter()
        .any(|t| matches!(*t, "rus" | "russian") || RU_AUDIO_LANG_TOKENS.contains(t))
        || RU_VOICEOVER_KEYWORDS.iter().any(|kw| combined.contains(kw))
    {
        score += 10;
    } else if tokens.contains(&"ru") {
        score += 8;
    }
    if tokens.iter().any(|t| matches!(*t, "sound" | "dub" | "dubbing")) {
        score += 6;
    }
    if name_lower.ends_with(".mka") {
        score += 3;
    }
    score
}

/// Automatically selects a Russian external audio track when preferred language is `rus`/`ru`,
/// based on folder/filename markers (`rus`, `sound`, `dub`, `.mka`).
pub fn auto_select_external_audio<'a>(
    audio_tracks: &'a [ExternalTrack],
    preferred_audio_lang: &str,
) -> Option<&'a ExternalTrack> {
    if audio_tracks.is_empty() || !prefers_russian_audio_lang(preferred_audio_lang) {
        return None;
    }
    audio_tracks
        .iter()
        .filter_map(|track| {
            let score = russian_audio_score(track);
            (score > 0).then_some((score, track))
        })
        .max_by(|(a_score, a_track), (b_score, b_track)| {
            a_score
                .cmp(b_score)
                .then_with(|| b_track.file_id.cmp(&a_track.file_id))
        })
        .map(|(_, track)| track)
}

/// Resolves saved or auto-selected external audio/subtitle `file_id`s for the selected episode.
pub fn preferred_track_ids_for_episode(
    audio_tracks: &[ExternalTrack],
    subtitle_tracks: &[ExternalTrack],
    history: Option<&crate::models::WatchEntry>,
    preferred_audio_lang: &str,
) -> (Option<usize>, Option<usize>) {
    let pref_audio = history.and_then(|e| e.preferred_audio_label.as_deref());
    let pref_sub = history.and_then(|e| e.preferred_sub_label.as_deref());
    let user_already_chose_audio = history
        .map(|e| e.preferred_audio_label.is_some() || !e.episodes.is_empty())
        .unwrap_or(false);

    let audio_id = if let Some(pref) = pref_audio {
        match_preferred_track(audio_tracks, pref).map(|t| t.file_id)
    } else if !user_already_chose_audio {
        auto_select_external_audio(audio_tracks, preferred_audio_lang).map(|t| t.file_id)
    } else {
        None
    };
    let sub_id = pref_sub
        .and_then(|pref| match_preferred_track(subtitle_tracks, pref))
        .map(|t| t.file_id);

    (audio_id, sub_id)
}

mod download_manager {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use directories::ProjectDirs;
    use librqbit::api::TorrentIdOrHash;
    use librqbit::{
        AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ManagedTorrent,
        Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState,
    };
    use tokio::sync::Mutex;

    use crate::error::{CoreError, Result};
    use crate::library::{
        DownloadLiveStats, LibraryEntry, LibraryEpisode, LibraryStore, current_unix_secs,
        normalize_hash_key,
    };
    use crate::models::EpisodeFile;

    const DOWNLOAD_METADATA_TIMEOUT_SECS: u64 = 45;

    /// Request to queue a single episode (with selected external tracks) for offline download.
    #[derive(Debug, Clone)]
    pub struct DownloadEpisodeRequest {
        pub episode: EpisodeFile,
        pub external_audio_ids: Vec<usize>,
        pub external_sub_ids: Vec<usize>,
    }

    /// Request to queue an episode or full season for background downloading.
    #[derive(Debug, Clone)]
    pub struct DownloadRequest {
        pub info_hash: String,
        pub title: String,
        pub magnet: String,
        pub anime_id: Option<u64>,
        pub total_episodes: Option<u32>,
        pub episodes: Vec<DownloadEpisodeRequest>,
    }

    /// Snapshot of library state and live background download telemetry.
    #[derive(Debug, Clone, Default)]
    pub struct DownloadSyncSnapshot {
        pub entries: Vec<LibraryEntry>,
        pub live: BTreeMap<String, DownloadLiveStats>,
        pub has_active: bool,
    }

    /// Persistent background torrent download manager (isolated from temporary streaming cache).
    pub struct DownloadManager {
        session: Arc<Session>,
        library_dir: PathBuf,
        library_store: LibraryStore,
        handles: Mutex<HashMap<String, Arc<ManagedTorrent>>>,
    }

    impl DownloadManager {
        /// Starts or restores the persistent download BitTorrent session inside `library_dir`.
        pub async fn new(
            library_dir: PathBuf,
            disable_upload: bool,
            library_store: LibraryStore,
        ) -> Result<Self> {
            Self::new_with_session_dir(
                library_dir,
                default_download_session_dir(),
                disable_upload,
                library_store,
            )
            .await
        }

        /// Variant of `DownloadManager::new` with an explicit persistent `librqbit` state dir.
        pub async fn new_with_session_dir(
            library_dir: PathBuf,
            session_dir: PathBuf,
            disable_upload: bool,
            library_store: LibraryStore,
        ) -> Result<Self> {
            tokio::fs::create_dir_all(&library_dir)
                .await
                .map_err(CoreError::Io)?;

            tokio::fs::create_dir_all(&session_dir)
                .await
                .map_err(CoreError::Io)?;

            let opts = SessionOptions {
                dht: Some(DhtSessionConfig {
                    persistence: None,
                    ..Default::default()
                }),
                fastresume: true,
                persistence: Some(SessionPersistenceConfig::Json {
                    folder: Some(session_dir),
                }),
                concurrent_init_limit: Some(4),
                disable_upload,
                ..Default::default()
            };

            let session = Session::new_with_opts(library_dir.clone(), opts)
                .await
                .map_err(|e| CoreError::TorrentSessionInit(e.to_string()))?;

            let restored = session.with_torrents(|iter| {
                iter.map(|(_, handle)| {
                    (
                        normalize_hash_key(&handle.info_hash().as_string()),
                        handle.clone(),
                    )
                })
                .collect::<HashMap<String, Arc<ManagedTorrent>>>()
            });

            // Sync paused state of restored torrents with library.json.
            if let Ok(entries) = library_store.list_entries().await {
                for entry in entries {
                    let key = normalize_hash_key(&entry.info_hash);
                    if let Some(handle) = restored.get(&key)
                        && entry.paused
                        && !matches!(handle.stats().state, TorrentStatsState::Paused)
                    {
                        let _ = session.pause(handle).await;
                    }
                }
            }

            Ok(Self {
                session,
                library_dir,
                library_store,
                handles: Mutex::new(restored),
            })
        }

        pub fn library_dir(&self) -> &Path {
            &self.library_dir
        }

        /// Returns cached `.torrent` bytes from the library session if a torrent with `info_hash` is already initialized.
        pub fn cached_torrent_bytes_for_uri(&self, source_uri: &str) -> Option<Vec<u8>> {
            let hash = super::extract_magnet_info_hash(source_uri)?;
            self.session.with_torrents(|iter| {
                for (_, handle) in iter {
                    let h = normalize_hash_key(&handle.info_hash().as_string());
                    if h != hash {
                        continue;
                    }
                    if let Ok(Some(bytes)) = handle.with_metadata(|meta| {
                        (!meta.torrent_bytes.is_empty()).then(|| meta.torrent_bytes.to_vec())
                    }) {
                        return Some(bytes);
                    }
                }
                None
            })
        }

        /// Queues a single episode or the full episode list (continues running across GUI tab switches).
        pub async fn enqueue(&self, req: DownloadRequest) -> Result<LibraryEntry> {
            if req.episodes.is_empty() {
                return Err(CoreError::TorrentOperation(
                    "no episodes selected for download".to_owned(),
                ));
            }

            let req_hash = normalize_hash_key(&req.info_hash);
            let existing = if !req_hash.is_empty() {
                self.library_store.get_entry(&req_hash).await?
            } else {
                None
            };

            let install_dir = existing
                .as_ref()
                .map(|e| e.install_dir.clone())
                .unwrap_or_else(|| self.library_dir.join(safe_folder_name(&req.title, &req_hash)));

            tokio::fs::create_dir_all(&install_dir)
                .await
                .map_err(CoreError::Io)?;

            let mut wanted_set: HashSet<usize> = existing
                .as_ref()
                .map(LibraryEntry::wanted_file_ids)
                .unwrap_or_default();
            for ep_req in &req.episodes {
                wanted_set.insert(ep_req.episode.file_id);
                wanted_set.extend(&ep_req.external_audio_ids);
                wanted_set.extend(&ep_req.external_sub_ids);
            }

            let handle = self
                .obtain_or_add_handle(&req_hash, &req.magnet, &install_dir, &wanted_set)
                .await?;
            let actual_hash = normalize_hash_key(&handle.info_hash().as_string());

            let (file_paths, file_sizes) = handle
                .with_metadata(|meta| {
                    let mut paths = HashMap::new();
                    let mut sizes = HashMap::new();
                    for (id, fi) in meta.file_infos.iter().enumerate() {
                        paths.insert(id, install_dir.join(&fi.relative_filename));
                        sizes.insert(id, fi.len);
                    }
                    (paths, sizes)
                })
                .map_err(|e| CoreError::TorrentOperation(e.to_string()))?;

            let stats = handle.stats();
            let mut new_episodes = Vec::with_capacity(req.episodes.len());
            for ep_req in req.episodes {
                let file_id = ep_req.episode.file_id;
                let local_path = file_paths
                    .get(&file_id)
                    .cloned()
                    .unwrap_or_else(|| install_dir.join(&ep_req.episode.name));
                let size_bytes = file_sizes
                    .get(&file_id)
                    .copied()
                    .unwrap_or(ep_req.episode.size_bytes);
                let downloaded_raw = stats.file_progress.get(file_id).copied().unwrap_or(0);
                let downloaded_bytes = if size_bytes > 0 {
                    downloaded_raw.min(size_bytes)
                } else {
                    downloaded_raw
                };
                let is_downloaded =
                    stats.finished || (size_bytes > 0 && downloaded_bytes >= size_bytes);

                let external_audio_paths = ep_req
                    .external_audio_ids
                    .iter()
                    .filter_map(|id| file_paths.get(id).cloned())
                    .collect();
                let external_sub_paths = ep_req
                    .external_sub_ids
                    .iter()
                    .filter_map(|id| file_paths.get(id).cloned())
                    .collect();

                let mut external_file_ids = Vec::with_capacity(
                    ep_req.external_audio_ids.len() + ep_req.external_sub_ids.len(),
                );
                for id in ep_req
                    .external_audio_ids
                    .iter()
                    .chain(ep_req.external_sub_ids.iter())
                {
                    if !external_file_ids.contains(id) {
                        external_file_ids.push(*id);
                    }
                }

                new_episodes.push(LibraryEpisode {
                    file_id,
                    file_name: ep_req.episode.name,
                    episode_number: ep_req.episode.episode_number,
                    local_path,
                    size_bytes,
                    downloaded_bytes,
                    is_downloaded,
                    external_audio_paths,
                    external_sub_paths,
                    external_file_ids,
                });
            }

            let entry = LibraryEntry {
                info_hash: actual_hash,
                magnet: req.magnet,
                title: req.title,
                anime_id: req.anime_id,
                total_episodes: req.total_episodes,
                install_dir,
                added_at: existing
                    .as_ref()
                    .map(|e| e.added_at)
                    .unwrap_or_else(current_unix_secs),
                paused: false,
                episodes: new_episodes,
            };

            self.library_store.upsert_entry(entry).await
        }

        /// Pauses an active title download.
        pub async fn pause(&self, info_hash: &str) -> Result<Option<LibraryEntry>> {
            let key = normalize_hash_key(info_hash);
            crate::log_info!(crate::logger::LogCategory::Torrent, "RQBIT", "pausing download {key}");
            let handle = self.handles.lock().await.get(&key).cloned();
            if let Some(handle) = handle {
                let stats = handle.stats();
                if !matches!(
                    stats.state,
                    TorrentStatsState::Paused | TorrentStatsState::Initializing { paused: true }
                ) && let Err(err) = self.session.pause(&handle).await
                {
                    let msg = err.to_string().to_ascii_lowercase();
                    if !msg.contains("already paused") {
                        return Err(CoreError::TorrentOperation(err.to_string()));
                    }
                }
            }
            self.library_store.set_paused(&key, true).await
        }

        /// Resumes a paused title download (re-adding the magnet to the session if needed).
        pub async fn resume(&self, info_hash: &str) -> Result<Option<LibraryEntry>> {
            let key = normalize_hash_key(info_hash);
            crate::log_info!(crate::logger::LogCategory::Torrent, "RQBIT", "resuming download {key}");
            let Some(entry) = self.library_store.get_entry(&key).await? else {
                return Ok(None);
            };

            let wanted = entry.wanted_file_ids();
            let handle = self
                .obtain_or_add_handle(&key, &entry.magnet, &entry.install_dir, &wanted)
                .await?;

            if !matches!(handle.stats().state, TorrentStatsState::Live)
                && let Err(err) = self.session.unpause(&handle).await
            {
                // Ignore if already live.
                let msg = err.to_string().to_ascii_lowercase();
                if !msg.contains("already") && !msg.contains("live") {
                    return Err(CoreError::TorrentOperation(err.to_string()));
                }
            }

            self.library_store.set_paused(&key, false).await
        }

        /// Removes an episode from the queue/library and deletes its files when `delete_files = true`.
        pub async fn remove_episode(
            &self,
            info_hash: &str,
            file_id: usize,
            delete_files: bool,
        ) -> Result<(Option<LibraryEntry>, bool)> {
            let key = normalize_hash_key(info_hash);
            let (updated, removed_all) = self
                .library_store
                .remove_episode(&key, file_id, delete_files)
                .await?;

            let handle = {
                let mut map = self.handles.lock().await;
                if removed_all {
                    map.remove(&key)
                } else {
                    map.get(&key).cloned()
                }
            };

            if let Some(handle) = handle {
                if removed_all {
                    let _ = self
                        .session
                        .delete(TorrentIdOrHash::Id(handle.id()), false)
                        .await;
                } else if let Some(ref entry) = updated {
                    let wanted = entry.wanted_file_ids();
                    let _ = self.session.update_only_files(&handle, &wanted).await;
                }
            }

            Ok((updated, removed_all))
        }

        /// Removes a title entry from the torrent session and `library.json` (optionally deleting disk files).
        pub async fn remove_entry(
            &self,
            info_hash: &str,
            delete_files: bool,
        ) -> Result<Option<LibraryEntry>> {
            let key = normalize_hash_key(info_hash);
            let handle = self.handles.lock().await.remove(&key);
            if let Some(handle) = handle {
                // Release librqbit file descriptors before removing disk files.
                let _ = self
                    .session
                    .delete(TorrentIdOrHash::Id(handle.id()), false)
                    .await;
            }
            self.library_store.remove_entry(&key, delete_files).await
        }

        /// Syncs file download progress and live telemetry (speed, peers) with `library.json`.
        pub async fn sync_progress(&self) -> Result<DownloadSyncSnapshot> {
            let entries = self.library_store.list_entries().await?;
            let handles_snapshot: HashMap<String, Arc<ManagedTorrent>> =
                self.handles.lock().await.clone();

            let mut updated_entries = Vec::with_capacity(entries.len());
            let mut live_map = BTreeMap::new();
            let mut has_active = false;

            for entry in entries {
                let key = normalize_hash_key(&entry.info_hash);
                let current_entry = if let Some(handle) = handles_snapshot.get(&key) {
                    let mut stats = handle.stats();
                    if entry.paused
                        && !stats.finished
                        && !matches!(
                            stats.state,
                            TorrentStatsState::Paused
                                | TorrentStatsState::Initializing { paused: true }
                        )
                    {
                        let _ = self.session.pause(handle).await;
                        stats = handle.stats();
                    }

                    let mut file_progress = BTreeMap::new();
                    for ep in &entry.episodes {
                        if let Some(&bytes) = stats.file_progress.get(ep.file_id) {
                            file_progress.insert(ep.file_id, bytes);
                        }
                    }

                    let refreshed = self
                        .library_store
                        .update_progress(&key, &file_progress, stats.finished)
                        .await?
                        .unwrap_or(entry);

                    let is_paused = refreshed.paused
                        || matches!(
                            stats.state,
                            TorrentStatsState::Paused
                                | TorrentStatsState::Initializing { paused: true }
                        );

                    let (download_mbps, peers) = if is_paused || refreshed.is_completed() {
                        (0.0, 0)
                    } else {
                        (
                            stats
                                .live
                                .as_ref()
                                .map(|live| live.download_speed.mbps)
                                .unwrap_or(0.0),
                            stats
                                .live
                                .as_ref()
                                .map(|live| live.snapshot.peer_stats.live as usize)
                                .unwrap_or(0),
                        )
                    };

                    let state_label = if refreshed.is_completed() {
                        "DONE".to_owned()
                    } else if is_paused {
                        "PAUSED".to_owned()
                    } else {
                        match stats.state {
                            TorrentStatsState::Initializing { paused: false } => "INIT".to_owned(),
                            TorrentStatsState::Initializing { paused: true }
                            | TorrentStatsState::Paused => "PAUSED".to_owned(),
                            TorrentStatsState::Live => "DOWNLOADING".to_owned(),
                            TorrentStatsState::Error => "ERR".to_owned(),
                        }
                    };

                    live_map.insert(
                        key,
                        DownloadLiveStats {
                            info_hash: refreshed.info_hash.clone(),
                            download_mbps,
                            peers,
                            state_label,
                        },
                    );

                    refreshed
                } else {
                    let state_label = if entry.is_completed() {
                        "DONE".to_owned()
                    } else if entry.paused {
                        "PAUSED".to_owned()
                    } else {
                        "QUEUED".to_owned()
                    };
                    live_map.insert(
                        key,
                        DownloadLiveStats {
                            info_hash: entry.info_hash.clone(),
                            download_mbps: 0.0,
                            peers: 0,
                            state_label,
                        },
                    );
                    entry
                };

                if !current_entry.paused && !current_entry.is_completed() {
                    has_active = true;
                }
                updated_entries.push(current_entry);
            }

            Ok(DownloadSyncSnapshot {
                entries: updated_entries,
                live: live_map,
                has_active,
            })
        }

        /// Gracefully stops the background download session (files on disk remain untouched).
        pub async fn shutdown(self) {
            self.handles.lock().await.clear();
            self.session.stop().await;
        }

        async fn obtain_or_add_handle(
            &self,
            key: &str,
            magnet: &str,
            install_dir: &Path,
            wanted_set: &HashSet<usize>,
        ) -> Result<Arc<ManagedTorrent>> {
            let existing_handle = if key.is_empty() {
                None
            } else {
                self.handles.lock().await.get(key).cloned()
            };

            if let Some(handle) = existing_handle {
                if !wanted_set.is_empty() {
                    self.session
                        .update_only_files(&handle, wanted_set)
                        .await
                        .map_err(|e| CoreError::TorrentOperation(e.to_string()))?;
                }
                if matches!(
                    handle.stats().state,
                    TorrentStatsState::Paused | TorrentStatsState::Initializing { paused: true }
                ) {
                    let _ = self.session.unpause(&handle).await;
                }
                return Ok(handle);
            }

            let only_files = if wanted_set.is_empty() {
                None
            } else {
                Some(wanted_set.iter().copied().collect())
            };

            let effective_magnet = super::enrich_magnet_with_trackers(magnet);
            let add_opts = AddTorrentOptions {
                overwrite: true,
                paused: false,
                list_only: false,
                only_files,
                output_folder: Some(install_dir.to_string_lossy().into_owned()),
                ..Default::default()
            };

            let response = tokio::time::timeout(
                Duration::from_secs(DOWNLOAD_METADATA_TIMEOUT_SECS),
                self.session
                    .add_torrent(AddTorrent::from_url(&effective_magnet), Some(add_opts)),
            )
            .await
            .map_err(|_| CoreError::TorrentMetadataTimeout {
                timeout_secs: DOWNLOAD_METADATA_TIMEOUT_SECS,
            })?
            .map_err(|e| CoreError::TorrentAdd(e.to_string()))?;

            let (handle, added_by_this_call) = match response {
                AddTorrentResponse::Added(_, handle) => (handle, true),
                AddTorrentResponse::AlreadyManaged(_, handle) => {
                    if !wanted_set.is_empty() {
                        self.session
                            .update_only_files(&handle, wanted_set)
                            .await
                            .map_err(|e| CoreError::TorrentOperation(e.to_string()))?;
                    }
                    if matches!(handle.stats().state, TorrentStatsState::Paused) {
                        let _ = self.session.unpause(&handle).await;
                    }
                    (handle, false)
                }
                AddTorrentResponse::ListOnly(_) => {
                    return Err(CoreError::TorrentAdd(
                        "expected active torrent download, got ListOnly mode".to_owned(),
                    ));
                }
            };

            if handle.with_metadata(|_| ()).is_err() {
                let wait_res = tokio::time::timeout(
                    Duration::from_secs(DOWNLOAD_METADATA_TIMEOUT_SECS),
                    handle.wait_until_initialized(),
                )
                .await;
                match wait_res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        if added_by_this_call {
                            let _ = self
                                .session
                                .delete(TorrentIdOrHash::Id(handle.id()), false)
                                .await;
                        }
                        return Err(CoreError::TorrentOperation(e.to_string()));
                    }
                    Err(_) => {
                        if added_by_this_call {
                            let _ = self
                                .session
                                .delete(TorrentIdOrHash::Id(handle.id()), false)
                                .await;
                        }
                        return Err(CoreError::TorrentMetadataTimeout {
                            timeout_secs: DOWNLOAD_METADATA_TIMEOUT_SECS,
                        });
                    }
                }
            }

            let actual_hash = normalize_hash_key(&handle.info_hash().as_string());
            self.handles
                .lock()
                .await
                .insert(actual_hash, handle.clone());

            Ok(handle)
        }
    }

    fn default_download_session_dir() -> PathBuf {
        ProjectDirs::from("io", "anistream", "anistream")
            .map(|dirs| dirs.data_local_dir().join("download-session"))
            .unwrap_or_else(|| std::env::temp_dir().join("anistream-download-session"))
    }

    pub(crate) fn safe_folder_name(title: &str, info_hash: &str) -> String {
        let sanitized = super::sanitize_path_component(title);
        let truncated: String = sanitized.chars().take(48).collect();
        let base = super::sanitize_path_component(&truncated);
        let prefix: String = info_hash.chars().take(8).collect();
        if prefix.is_empty() {
            base
        } else {
            format!("{base} [{prefix}]")
        }
    }
}

/// Replaces forbidden Windows/macOS/Linux path characters (`:`, `/`, `\`, `?`, `*`, `"`, `<`, `>`, `|`),
/// trims trailing dots/spaces, and avoids reserved Windows device names.
pub fn sanitize_path_component(name: &str) -> String {
    let mut clean = String::with_capacity(name.len());
    for ch in name.chars() {
        let forbidden = ch.is_control()
            || matches!(ch, ':' | '/' | '\\' | '?' | '*' | '"' | '<' | '>' | '|');
        clean.push(if forbidden { '_' } else { ch });
    }

    let trimmed = clean
        .trim_matches(|c: char| c.is_whitespace() || c == '.')
        .to_owned();
    if trimmed.is_empty() {
        return "anime".to_owned();
    }

    let stem_upper = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed.as_str())
        .to_ascii_uppercase();
    let is_windows_reserved = matches!(
        stem_upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_windows_reserved {
        format!("_{trimmed}")
    } else {
        trimmed
    }
}

pub use download_manager::{
    DownloadEpisodeRequest, DownloadManager, DownloadRequest, DownloadSyncSnapshot,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_sorting_orders_episodes_correctly() {
        let mut names = vec![
            "[SubsPlease] Frieren - 10 (1080p).mkv",
            "[SubsPlease] Frieren - 2 (1080p).mkv",
            "[SubsPlease] Frieren - 1 (1080p).mkv",
            "[SubsPlease] Frieren - 03 (1080p).mkv",
            "[SubsPlease] Frieren - 12.5 (1080p).mkv",
            "[SubsPlease] Frieren - 12 (1080p).mkv",
        ];

        names.sort_by(|a, b| natural_cmp(a, b));

        assert_eq!(
            names,
            vec![
                "[SubsPlease] Frieren - 1 (1080p).mkv",
                "[SubsPlease] Frieren - 2 (1080p).mkv",
                "[SubsPlease] Frieren - 03 (1080p).mkv",
                "[SubsPlease] Frieren - 10 (1080p).mkv",
                "[SubsPlease] Frieren - 12 (1080p).mkv",
                "[SubsPlease] Frieren - 12.5 (1080p).mkv",
            ]
        );
    }

    #[test]
    fn extracts_episode_numbers_from_common_anime_names() {
        assert_eq!(
            extract_episode_number("[SubsPlease] Sousou no Frieren - 01 (1080p) [ABCDEF12].mkv"),
            Some(1.0)
        );
        assert_eq!(
            extract_episode_number("[SubsPlease] Sousou no Frieren - 12v2 (1080p).mkv"),
            Some(12.0)
        );
        assert_eq!(
            extract_episode_number("Sousou.no.Frieren.S01E05.1080p.WEB-DL.mkv"),
            Some(5.0)
        );
        assert_eq!(
            extract_episode_number("Sousou.no.Frieren.S01E05.5.1080p.WEB-DL.mkv"),
            Some(5.5)
        );
        assert_eq!(
            extract_episode_number("Season 1/Frieren - 12.5 [720p].mp4"),
            Some(12.5)
        );
        assert_eq!(
            extract_episode_number("[AniLibria] Frieren [03] [1080p].mkv"),
            Some(3.0)
        );
        assert_eq!(extract_episode_number("Episode 08.mkv"), Some(8.0));
        assert_eq!(
            extract_episode_number("Sousou no Frieren - 08.mkv"),
            Some(8.0)
        );
        assert_eq!(extract_episode_number("Movie (2023) [1080p].mkv"), None);
    }

    #[test]
    fn parses_http_byte_ranges() {
        assert_eq!(
            parse_range_header("bytes=0-1023", 5000),
            RangeSpec::Partial {
                start: 0,
                end: 1023
            }
        );
        assert_eq!(
            parse_range_header("bytes=1000-", 5000),
            RangeSpec::Partial {
                start: 1000,
                end: 4999
            }
        );
        assert_eq!(
            parse_range_header("bytes=-500", 5000),
            RangeSpec::Partial {
                start: 4500,
                end: 4999
            }
        );
        assert_eq!(
            parse_range_header("bytes=4000-99999", 5000),
            RangeSpec::Partial {
                start: 4000,
                end: 4999
            }
        );
        assert_eq!(
            parse_range_header("bytes=5000-5001", 5000),
            RangeSpec::Unsatisfiable
        );
        assert_eq!(
            parse_range_header("bytes=200-100", 5000),
            RangeSpec::Unsatisfiable
        );
    }

    #[test]
    fn encodes_path_segment_with_percent20_and_parses_stream_id() {
        assert_eq!(
            percent_encode_path_segment("Frieren - 01 [1080p].mkv"),
            "Frieren%20-%2001%20%5B1080p%5D.mkv"
        );
        assert_eq!(
            parse_stream_file_id("/stream/42/Frieren%20-%2001.mkv"),
            Some(42)
        );
        assert_eq!(parse_stream_file_id("/stream/7"), Some(7));
        assert_eq!(parse_stream_file_id("/stream/"), None);
        assert_eq!(parse_stream_file_id("/other/7/video.mkv"), None);
    }

    #[test]
    fn matches_rutracker_style_external_audio_and_subtitles() {
        let ep1 = EpisodeFile {
            file_id: 0,
            name: "Season 1/Frieren - 01 (1080p).mkv".to_owned(),
            size_bytes: 1_500_000_000,
            episode_number: extract_episode_number("Season 1/Frieren - 01 (1080p).mkv"),
        };

        let raw_tracks = vec![
            RawExternalTrack {
                file_id: 1,
                kind: TrackKind::Audio,
                name: "Season 1/RUS Sound/AniLibria/01.mka".to_owned(),
                size_bytes: 80_000_000,
                episode_number: extract_track_episode_number("Season 1/RUS Sound/AniLibria/01.mka"),
            },
            RawExternalTrack {
                file_id: 2,
                kind: TrackKind::Audio,
                name: "Season 1/RUS Sound/AniLibria/02.mka".to_owned(),
                size_bytes: 80_000_000,
                episode_number: extract_track_episode_number("Season 1/RUS Sound/AniLibria/02.mka"),
            },
            RawExternalTrack {
                file_id: 3,
                kind: TrackKind::Audio,
                name: "Season 1/RUS Sound/Studio Band/Frieren - 01.ac3".to_owned(),
                size_bytes: 90_000_000,
                episode_number: extract_track_episode_number(
                    "Season 1/RUS Sound/Studio Band/Frieren - 01.ac3",
                ),
            },
            RawExternalTrack {
                file_id: 4,
                kind: TrackKind::Audio,
                name: "Season 2/RUS Sound/AniLibria/01.mka".to_owned(),
                size_bytes: 80_000_000,
                episode_number: extract_track_episode_number("Season 2/RUS Sound/AniLibria/01.mka"),
            },
            RawExternalTrack {
                file_id: 5,
                kind: TrackKind::Subtitle,
                name: "Season 1/Subtitles/Russian/01_full.ass".to_owned(),
                size_bytes: 120_000,
                episode_number: extract_track_episode_number(
                    "Season 1/Subtitles/Russian/01_full.ass",
                ),
            },
            RawExternalTrack {
                file_id: 6,
                kind: TrackKind::Subtitle,
                name: "Season 1/Frieren - 01 (1080p).signs.srt".to_owned(),
                size_bytes: 30_000,
                episode_number: extract_track_episode_number(
                    "Season 1/Frieren - 01 (1080p).signs.srt",
                ),
            },
        ];

        let matched = match_tracks_for_episode(&ep1, 12, &raw_tracks);
        let ids: Vec<usize> = matched.iter().map(|t| t.file_id).collect();
        assert_eq!(ids, vec![1, 3, 5, 6]);
        assert_eq!(matched[0].label, "RUS Sound / AniLibria (.mka)");
        assert_eq!(matched[1].label, "RUS Sound / Studio Band (.ac3)");
        assert_eq!(matched[2].label, "Subtitles / Russian (.ass)");
        assert_eq!(matched[3].label, "signs (.srt)");
    }

    #[test]
    fn matches_single_movie_external_tracks_without_episode_numbers() {
        let movie = EpisodeFile {
            file_id: 0,
            name: "Movie (2023) [1080p].mkv".to_owned(),
            size_bytes: 4_000_000_000,
            episode_number: None,
        };
        let raw_tracks = vec![
            RawExternalTrack {
                file_id: 1,
                kind: TrackKind::Audio,
                name: "Sound/AniDub.mka".to_owned(),
                size_bytes: 200_000_000,
                episode_number: None,
            },
            RawExternalTrack {
                file_id: 2,
                kind: TrackKind::Subtitle,
                name: "Sub/Russian.ass".to_owned(),
                size_bytes: 150_000,
                episode_number: None,
            },
        ];

        let matched = match_tracks_for_episode(&movie, 1, &raw_tracks);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].label, "Sound (.mka)");
        assert_eq!(matched[1].label, "Sub (.ass)");
    }

    #[test]
    fn matches_preferred_tracks_across_episodes_by_folder_and_keywords() {
        let ep1_tracks = [
            ExternalTrack {
                file_id: 10,
                kind: TrackKind::Audio,
                name: "RUS Sound/AniLibria/Ep 01/01.mka".to_owned(),
                label: "RUS Sound / AniLibria / Ep 01 (.mka)".to_owned(),
                size_bytes: 80_000_000,
                episode_number: Some(1.0),
            },
            ExternalTrack {
                file_id: 11,
                kind: TrackKind::Audio,
                name: "RUS Sound/Studio Band/[01] Frieren.mka".to_owned(),
                label: "RUS Sound / Studio Band (.mka)".to_owned(),
                size_bytes: 85_000_000,
                episode_number: Some(1.0),
            },
            ExternalTrack {
                file_id: 12,
                kind: TrackKind::Subtitle,
                name: "[SubsPlease] Frieren - 01 [1080p].rus.ass".to_owned(),
                label: "[SubsPlease] Frieren - 01 [1080p].rus (.ass)".to_owned(),
                size_bytes: 90_000,
                episode_number: Some(1.0),
            },
        ];

        let ep2_tracks = vec![
            ExternalTrack {
                file_id: 20,
                kind: TrackKind::Audio,
                name: "RUS Sound/AniLibria/Ep 02/02.mka".to_owned(),
                label: "RUS Sound / AniLibria / Ep 02 (.mka)".to_owned(),
                size_bytes: 80_000_000,
                episode_number: Some(2.0),
            },
            ExternalTrack {
                file_id: 21,
                kind: TrackKind::Audio,
                name: "RUS Sound/Studio Band/[02] Frieren.mka".to_owned(),
                label: "RUS Sound / Studio Band (.mka)".to_owned(),
                size_bytes: 85_000_000,
                episode_number: Some(2.0),
            },
            ExternalTrack {
                file_id: 22,
                kind: TrackKind::Subtitle,
                name: "[SubsPlease] Frieren - 02 [1080p].rus.ass".to_owned(),
                label: "[SubsPlease] Frieren - 02 [1080p].rus (.ass)".to_owned(),
                size_bytes: 90_000,
                episode_number: Some(2.0),
            },
        ];

        // 1. Subfolder containing episode number ("Ep 01" -> "Ep 02")
        let sig_anilibria = extract_track_signature(&ep1_tracks[0]);
        assert_eq!(sig_anilibria, "RUS Sound / AniLibria (.mka)");
        let matched_ep2_audio = match_preferred_track(&ep2_tracks, &sig_anilibria).unwrap();
        assert_eq!(matched_ep2_audio.file_id, 20);

        // 2. Stable studio subfolder ("RUS Sound / Studio Band (.mka)")
        let sig_studio = extract_track_signature(&ep1_tracks[1]);
        let matched_ep2_studio = match_preferred_track(&ep2_tracks, &sig_studio).unwrap();
        assert_eq!(matched_ep2_studio.file_id, 21);

        // 3. Flat file with episode number in filename ("- 01" -> "- 02")
        let sig_sub = extract_track_signature(&ep1_tracks[2]);
        let matched_ep2_sub = match_preferred_track(&ep2_tracks, &sig_sub).unwrap();
        assert_eq!(matched_ep2_sub.file_id, 22);

        // 4. Keyword overlap fallback when folder layout changes
        let restructured = vec![ExternalTrack {
            file_id: 30,
            kind: TrackKind::Audio,
            name: "Audio_AniLibria_S01E02.ac3".to_owned(),
            label: "Audio_AniLibria_S01E02 (.ac3)".to_owned(),
            size_bytes: 70_000_000,
            episode_number: Some(2.0),
        }];
        let matched_kw = match_preferred_track(&restructured, &sig_anilibria).unwrap();
        assert_eq!(matched_kw.file_id, 30);
    }

    #[test]
    fn bucketizes_file_pieces_into_segments() {
        let have = vec![true, true, true, false, false, false, true, false];
        let buckets = bucketize_pieces(&have, 4);
        assert_eq!(
            buckets,
            vec![
                PieceBucketState::Downloaded,
                PieceBucketState::Partial,
                PieceBucketState::Empty,
                PieceBucketState::Partial,
            ]
        );
    }

    #[tokio::test]
    async fn coexisting_download_manager_and_streaming_engine_do_not_collide_on_dht() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("anistream-dht-test-{}-{ts}", std::process::id()));
        let lib_dir = root.join("library");
        let sess_dir = root.join("dl-session");
        let stream_dir = root.join("stream");
        let store = crate::library::LibraryStore::with_path(root.join("library.json"));

        let dm = DownloadManager::new_with_session_dir(lib_dir, sess_dir, true, store)
            .await
            .expect("DownloadManager should initialize without persistent DHT conflict");
        let engine = TorrentEngine::new(TorrentEngineConfig {
            download_dir: Some(stream_dir),
            keep_files: false,
            disable_upload: true,
            ..Default::default()
        })
        .await
        .expect("TorrentEngine should initialize alongside active DownloadManager");

        engine.shutdown().await.unwrap();
        dm.shutdown().await;
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[test]
    fn extracts_bracketed_episode_and_ignores_technical_tags_and_crc32() {
        assert_eq!(
            extract_episode_number("[UHA-WINGS&VCB-Studio] EIGHTY SIX [12][Ma10p_1080p][x265_flac_aac].mkv"),
            Some(12.0)
        );
        assert_eq!(
            extract_episode_number("Rus sound/[UHA-WINGS&VCB-Studio] EIGHTY SIX [12][Ma10p_1080p][x265_flac_aac].mka"),
            Some(12.0)
        );
        assert_eq!(
            extract_episode_number("[Group] Title [01][1080p][10bit][x265][C8B6130B].mkv"),
            Some(1.0)
        );
        assert_eq!(
            extract_episode_number("[Group] Title [1080][720p][480p][2160p][x264][C8B6130B].mkv"),
            None
        );
    }

    #[test]
    fn matches_subfolder_mka_and_ass_tracks_for_eighty_six_episode_12() {
        let ep = EpisodeFile {
            file_id: 11,
            name: "[UHA-WINGS&VCB-Studio] EIGHTY SIX [12][Ma10p_1080p][x265_flac_aac].mkv".to_owned(),
            size_bytes: 1_500_000_000,
            episode_number: Some(12.0),
        };
        let tracks = vec![
            RawExternalTrack {
                file_id: 101,
                kind: TrackKind::Audio,
                name: "Rus sound/[UHA-WINGS&VCB-Studio] EIGHTY SIX [12][Ma10p_1080p][x265_flac_aac].mka"
                    .to_owned(),
                size_bytes: 85_000_000,
                episode_number: extract_episode_number(
                    "Rus sound/[UHA-WINGS&VCB-Studio] EIGHTY SIX [12][Ma10p_1080p][x265_flac_aac].mka",
                ),
            },
            RawExternalTrack {
                file_id: 102,
                kind: TrackKind::Subtitle,
                name: "Rus subs/[UHA-WINGS&VCB-Studio] EIGHTY SIX [12][Ma10p_1080p][x265_flac_aac].ass"
                    .to_owned(),
                size_bytes: 120_000,
                episode_number: extract_episode_number(
                    "Rus subs/[UHA-WINGS&VCB-Studio] EIGHTY SIX [12][Ma10p_1080p][x265_flac_aac].ass",
                ),
            },
            // Even without an episode number in the track name, an exact file_stem match should succeed.
            RawExternalTrack {
                file_id: 103,
                kind: TrackKind::Audio,
                name: "Rus sound/[UHA-WINGS&VCB-Studio] EIGHTY SIX [12][Ma10p_1080p][x265_flac_aac].mka"
                    .to_owned(),
                size_bytes: 70_000_000,
                episode_number: None,
            },
        ];

        let matched = match_tracks_for_episode(&ep, 2, &tracks);
        let ids: Vec<usize> = matched.iter().map(|t| t.file_id).collect();
        assert_eq!(ids, vec![101, 103, 102]);
    }

    #[test]
    fn auto_selects_russian_external_audio_when_user_has_not_overridden_history() {
        use std::collections::BTreeMap;

        use crate::models::{EpisodeProgress, WatchEntry};

        let rus_mka = ExternalTrack {
            file_id: 101,
            kind: TrackKind::Audio,
            name: "Rus sound/[UHA-WINGS&VCB-Studio] EIGHTY SIX [12][Ma10p_1080p][x265_flac_aac].mka"
                .to_owned(),
            label: "Rus sound — .mka".to_owned(),
            size_bytes: 85_000_000,
            episode_number: Some(12.0),
        };
        let jp_commentary = ExternalTrack {
            file_id: 102,
            kind: TrackKind::Audio,
            name: "Commentary/Track 01.flac".to_owned(),
            label: "Commentary".to_owned(),
            size_bytes: 40_000_000,
            episode_number: Some(12.0),
        };
        let audio_tracks = vec![jp_commentary, rus_mka.clone()];

        // 1. Fresh torrent, preferred_audio_lang = "rus" -> auto-select Rus sound .mka
        let (audio_id, _) = preferred_track_ids_for_episode(&audio_tracks, &[], None, "rus");
        assert_eq!(audio_id, Some(101));

        // 2. User prefers Japanese audio -> do not force external Russian audio
        let (audio_id_jp, _) = preferred_track_ids_for_episode(&audio_tracks, &[], None, "jpn");
        assert_eq!(audio_id_jp, None);

        // 3. User previously watched an episode without external audio -> preserve choice (None)
        let mut episodes = BTreeMap::new();
        episodes.insert(
            "ep:1".to_owned(),
            EpisodeProgress {
                file_id: 1,
                file_name: "[UHA-WINGS&VCB-Studio] EIGHTY SIX [01].mkv".to_owned(),
                episode_number: Some(1.0),
                position_secs: 600.0,
                duration_secs: 1400.0,
                completed: false,
                updated_at: 1,
            },
        );
        let watched_builtin = WatchEntry {
            info_hash: "abc".to_owned(),
            torrent_title: "EIGHTY SIX".to_owned(),
            magnet: "magnet:?xt=urn:btih:abc".to_owned(),
            anime_id: None,
            total_episodes: Some(23),
            last_file_id: 1,
            last_file_name: "[UHA-WINGS&VCB-Studio] EIGHTY SIX [01].mkv".to_owned(),
            preferred_audio_label: None,
            preferred_sub_label: None,
            episodes,
            last_watched_at: 1,
        };
        let (audio_id_kept, _) =
            preferred_track_ids_for_episode(&audio_tracks, &[], Some(&watched_builtin), "rus");
        assert_eq!(audio_id_kept, None);
    }

    #[test]
    fn recognizes_all_supported_audio_extensions_and_mime_types() {
        for ext in ["mka", "ac3", "dts", "aac", "flac", "ogg", "opus", "mp3", "m4a"] {
            let path = format!("Rus sound/track.{ext}");
            assert_eq!(
                classify_external_track_path(Path::new(&path)),
                Some(TrackKind::Audio),
                "expected audio track classification for .{ext}"
            );
        }
        assert_eq!(mime_type_for_filename("track.mka"), "audio/x-matroska");
        assert_eq!(mime_type_for_filename("track.opus"), "audio/ogg");
        assert_eq!(mime_type_for_filename("track.m4a"), "audio/mp4");
    }

    #[test]
    fn enriches_magnet_with_fallback_trackers_only_when_needed() {
        let bare = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=EIGHTY%20SIX";
        let enriched = enrich_magnet_with_trackers(bare);
        assert!(enriched.contains("tracker.opentrackr.org"));
        assert!(enriched.contains("open.stealth.si"));
        assert!(enriched.contains("tracker.torrent.eu.org"));
        assert_eq!(
            extract_magnet_info_hash(&enriched).as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );

        let one_tr = format!(
            "{bare}&tr={}",
            url::form_urlencoded::byte_serialize(b"udp://tracker.opentrackr.org:1337/announce")
                .collect::<String>()
        );
        let enriched_one = enrich_magnet_with_trackers(&one_tr);
        assert_eq!(enriched_one.matches("tracker.opentrackr.org").count(), 1);
        assert!(enriched_one.contains("open.stealth.si"));
        assert!(enriched_one.contains("tracker.torrent.eu.org"));

        let two_trs = format!(
            "{bare}&tr=udp%3A%2F%2Fcustom1.example%3A1337&tr=udp%3A%2F%2Fcustom2.example%3A6969"
        );
        assert_eq!(enrich_magnet_with_trackers(&two_trs), two_trs);

        let http_url = "https://nyaa.si/download/12345.torrent";
        assert_eq!(enrich_magnet_with_trackers(http_url), http_url);
    }

    #[test]
    fn sanitizes_path_components_across_platforms() {
        let s = sanitize_path_component(r#" 86: Eighty/Six\?*"<>|... "#);
        for bad in [':', '/', '\\', '?', '*', '"', '<', '>', '|'] {
            assert!(!s.contains(bad), "unexpected forbidden char {bad} in {s}");
        }
        assert!(!s.ends_with('.'));
        assert!(!s.ends_with(' '));
        assert!(s.starts_with("86_ Eighty_Six"));

        assert_eq!(sanitize_path_component(""), "anime");
        assert_eq!(sanitize_path_component("   ...  "), "anime");
        assert_eq!(sanitize_path_component("CON"), "_CON");
    }

    #[test]
    fn detects_magnet_uri_and_extracts_display_name() {
        let m = "  MAGNET:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Sousou+no+Frieren+%5B1080p%5D  ";
        assert!(is_magnet_uri(m));
        assert_eq!(
            extract_magnet_display_name(m).as_deref(),
            Some("Sousou no Frieren [1080p]")
        );
        assert!(!is_magnet_uri("Sousou no Frieren"));
        assert!(!is_magnet_uri("https://example.com/file.torrent"));
        assert_eq!(
            extract_magnet_display_name("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"),
            None
        );
    }

    #[test]
    fn handles_multibyte_utf8_queries_across_byte_boundary_8_without_panicking() {
        // String where byte index 8 falls inside a 2-byte UTF-8 character (`U` + space + `studsoveta`).
        let cyrillic_query =
            "\u{0423} \u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043E}\u{0432}\u{0435}\u{0442}\u{0430}";
        assert!(!cyrillic_query.is_char_boundary(8));

        assert!(!is_magnet_uri(cyrillic_query));
        assert_eq!(enrich_magnet_with_trackers(cyrillic_query), cyrillic_query);
        assert_eq!(extract_magnet_display_name(cyrillic_query), None);
        assert_eq!(extract_magnet_info_hash(cyrillic_query), None);
        assert_eq!(extract_episode_number(cyrillic_query), None);
        assert!(!sanitize_path_component(cyrillic_query).is_empty());

        let track_with_multibyte_prefix = format!("{cyrillic_query} - 01.mkv");
        let audio_track = format!("{cyrillic_query} - 01.AniLibria.mka");
        let label = format_track_label(&audio_track, &track_with_multibyte_prefix);
        assert!(label.contains("AniLibria"));
    }
}
