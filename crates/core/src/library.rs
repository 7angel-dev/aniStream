use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::error::{CoreError, Result};

const LIBRARY_FILE_NAME: &str = "library.json";
const LIBRARY_SCHEMA_VERSION: u32 = 1;

static LIBRARY_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LibraryFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, LibraryEntry>,
}

impl Default for LibraryFile {
    fn default() -> Self {
        Self {
            version: LIBRARY_SCHEMA_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

fn default_version() -> u32 {
    LIBRARY_SCHEMA_VERSION
}

/// Local episode entry stored inside `library.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryEpisode {
    pub file_id: usize,
    pub file_name: String,
    pub episode_number: Option<f32>,
    pub local_path: PathBuf,
    pub size_bytes: u64,
    #[serde(default)]
    pub downloaded_bytes: u64,
    #[serde(default)]
    pub is_downloaded: bool,
    #[serde(default)]
    pub external_audio_paths: Vec<PathBuf>,
    #[serde(default)]
    pub external_sub_paths: Vec<PathBuf>,
    #[serde(default)]
    pub external_file_ids: Vec<usize>,
}

impl LibraryEpisode {
    /// Episode download ratio from `0.0` to `1.0`.
    pub fn progress_ratio(&self) -> f32 {
        if self.is_downloaded {
            return 1.0;
        }
        if self.size_bytes == 0 {
            return 0.0;
        }
        (self.downloaded_bytes as f64 / self.size_bytes as f64).clamp(0.0, 1.0) as f32
    }

    /// All torrent file IDs associated with this episode (video + external tracks).
    pub fn all_file_ids(&self) -> Vec<usize> {
        let mut ids = Vec::with_capacity(1 + self.external_file_ids.len());
        ids.push(self.file_id);
        for &id in &self.external_file_ids {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }
}

/// Offline library title entry stored in `library.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub info_hash: String,
    pub magnet: String,
    pub title: String,
    #[serde(default, alias = "shikimori_id")]
    pub anime_id: Option<u64>,
    #[serde(default)]
    pub total_episodes: Option<u32>,
    pub install_dir: PathBuf,
    pub added_at: u64,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub episodes: Vec<LibraryEpisode>,
}

impl LibraryEntry {
    /// Total size of selected episodes in bytes.
    pub fn total_bytes(&self) -> u64 {
        self.episodes.iter().map(|e| e.size_bytes).sum()
    }

    /// Total downloaded bytes across selected episodes.
    pub fn downloaded_bytes(&self) -> u64 {
        self.episodes
            .iter()
            .map(|e| {
                if e.is_downloaded {
                    e.size_bytes
                } else {
                    e.downloaded_bytes.min(e.size_bytes)
                }
            })
            .sum()
    }

    /// Overall download progress from `0.0` to `1.0`.
    pub fn progress_ratio(&self) -> f32 {
        let total = self.total_bytes();
        if total == 0 {
            if !self.episodes.is_empty() && self.episodes.iter().all(|e| e.is_downloaded) {
                return 1.0;
            }
            return 0.0;
        }
        (self.downloaded_bytes() as f64 / total as f64).clamp(0.0, 1.0) as f32
    }

    /// Returns true once all selected episodes have completed downloading.
    pub fn is_completed(&self) -> bool {
        !self.episodes.is_empty() && self.episodes.iter().all(|e| e.is_downloaded)
    }

    /// Set of all `file_id`s (video + selected external tracks) that should stay active in the torrent.
    pub fn wanted_file_ids(&self) -> HashSet<usize> {
        let mut set = HashSet::new();
        for ep in &self.episodes {
            set.insert(ep.file_id);
            for &extra_id in &ep.external_file_ids {
                set.insert(extra_id);
            }
        }
        set
    }
}

/// Live telemetry for an active background torrent download (not persisted to disk).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadLiveStats {
    pub info_hash: String,
    pub download_mbps: f64,
    pub peers: usize,
    pub state_label: String,
}

/// Local library store (`library.json`) with atomic writes.
#[derive(Debug, Clone)]
pub struct LibraryStore {
    path: PathBuf,
}

impl LibraryStore {
    /// Opens the library manifest at `data_local_dir()/library.json`.
    pub fn open_default() -> Result<Self> {
        let base_dir = ProjectDirs::from("io", "anistream", "anistream")
            .map(|dirs| dirs.data_local_dir().to_path_buf())
            .unwrap_or_else(|| std::env::temp_dir().join("anistream-data"));

        Ok(Self {
            path: base_dir.join(LIBRARY_FILE_NAME),
        })
    }

    /// Creates a store at an explicit path (for tests and custom setups).
    pub fn with_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns all library entries (newest first).
    pub async fn list_entries(&self) -> Result<Vec<LibraryEntry>> {
        let data = self.load_file().await?;
        let mut list: Vec<LibraryEntry> = data.entries.into_values().collect();
        list.sort_by(|a, b| {
            b.added_at
                .cmp(&a.added_at)
                .then_with(|| a.title.cmp(&b.title))
        });
        Ok(list)
    }

    /// Returns a library entry by `info_hash`.
    pub async fn get_entry(&self, info_hash: &str) -> Result<Option<LibraryEntry>> {
        let key = normalize_hash_key(info_hash);
        if key.is_empty() {
            return Ok(None);
        }
        let data = self.load_file().await?;
        Ok(data.entries.get(&key).cloned())
    }

    /// Adds a new title entry or merges selected episodes into an existing entry.
    pub async fn upsert_entry(&self, mut incoming: LibraryEntry) -> Result<LibraryEntry> {
        let key = normalize_hash_key(&incoming.info_hash);
        incoming.info_hash = key.clone();
        if incoming.added_at == 0 {
            incoming.added_at = current_unix_secs();
        }

        let mut data = self.load_file().await?;
        let entry = match data.entries.get_mut(&key) {
            Some(existing) => {
                if !incoming.magnet.trim().is_empty() {
                    existing.magnet = incoming.magnet;
                }
                if !incoming.title.trim().is_empty() {
                    existing.title = incoming.title;
                }
                if incoming.anime_id.is_some() {
                    existing.anime_id = incoming.anime_id;
                }
                if incoming.total_episodes.is_some() {
                    existing.total_episodes = incoming.total_episodes;
                }
                existing.paused = incoming.paused;

                for ep in incoming.episodes {
                    if let Some(pos) = existing
                        .episodes
                        .iter()
                        .position(|item| item.file_id == ep.file_id)
                    {
                        merge_episode(&mut existing.episodes[pos], ep);
                    } else {
                        existing.episodes.push(ep);
                    }
                }
                sort_episodes(&mut existing.episodes);
                existing.clone()
            }
            None => {
                sort_episodes(&mut incoming.episodes);
                data.entries.insert(key, incoming.clone());
                incoming
            }
        };

        self.save_file_atomic(&data).await?;
        Ok(entry)
    }

    /// Toggles the pause flag on an entry.
    pub async fn set_paused(&self, info_hash: &str, paused: bool) -> Result<Option<LibraryEntry>> {
        let key = normalize_hash_key(info_hash);
        let mut data = self.load_file().await?;
        let Some(entry) = data.entries.get_mut(&key) else {
            return Ok(None);
        };
        if entry.paused == paused {
            return Ok(Some(entry.clone()));
        }
        entry.paused = paused;
        let updated = entry.clone();
        self.save_file_atomic(&data).await?;
        Ok(Some(updated))
    }

    /// Binds `anime_id` (Shikimori / MyAnimeList) and total episode count to an existing library entry.
    pub async fn bind_anime(
        &self,
        info_hash: &str,
        anime_id: u64,
        total_episodes: Option<u32>,
    ) -> Result<Option<LibraryEntry>> {
        let key = normalize_hash_key(info_hash);
        if key.is_empty() {
            return Ok(None);
        }
        let mut data = self.load_file().await?;
        let Some(entry) = data.entries.get_mut(&key) else {
            return Ok(None);
        };
        entry.anime_id = Some(anime_id);
        if total_episodes.is_some() {
            entry.total_episodes = total_episodes;
        }
        let updated = entry.clone();
        self.save_file_atomic(&data).await?;
        Ok(Some(updated))
    }

    /// Updates download progress from a `file_id -> downloaded_bytes` map.
    pub async fn update_progress(
        &self,
        info_hash: &str,
        file_progress: &BTreeMap<usize, u64>,
        torrent_finished: bool,
    ) -> Result<Option<LibraryEntry>> {
        let key = normalize_hash_key(info_hash);
        let mut data = self.load_file().await?;
        let Some(entry) = data.entries.get_mut(&key) else {
            return Ok(None);
        };

        let mut changed = false;
        for ep in &mut entry.episodes {
            if let Some(&raw_downloaded) = file_progress.get(&ep.file_id) {
                let downloaded = if ep.size_bytes > 0 {
                    raw_downloaded.min(ep.size_bytes)
                } else {
                    raw_downloaded
                };
                let is_done =
                    torrent_finished || (ep.size_bytes > 0 && downloaded >= ep.size_bytes);
                let final_downloaded = if is_done && ep.size_bytes > 0 {
                    ep.size_bytes
                } else {
                    downloaded
                };
                if ep.downloaded_bytes != final_downloaded || ep.is_downloaded != is_done {
                    ep.downloaded_bytes = final_downloaded;
                    ep.is_downloaded = is_done;
                    changed = true;
                }
            }
        }

        let updated = entry.clone();
        if changed {
            self.save_file_atomic(&data).await?;
        }
        Ok(Some(updated))
    }

    /// Removes a single episode from the library (and deletes its disk files when `delete_files = true`).
    /// Returns the updated entry, or `None` if no episodes remain.
    pub async fn remove_episode(
        &self,
        info_hash: &str,
        file_id: usize,
        delete_files: bool,
    ) -> Result<(Option<LibraryEntry>, bool)> {
        let key = normalize_hash_key(info_hash);
        let mut data = self.load_file().await?;
        let Some(entry) = data.entries.get_mut(&key) else {
            return Ok((None, false));
        };

        let Some(pos) = entry.episodes.iter().position(|e| e.file_id == file_id) else {
            return Ok((Some(entry.clone()), false));
        };

        let removed_ep = entry.episodes.remove(pos);

        if delete_files {
            // Delete video and external tracks only if not referenced by remaining episodes.
            let still_used: HashSet<PathBuf> = entry
                .episodes
                .iter()
                .flat_map(|ep| {
                    ep.external_audio_paths
                        .iter()
                        .chain(ep.external_sub_paths.iter())
                        .cloned()
                })
                .collect();

            remove_file_if_exists(&removed_ep.local_path).await?;
            for path in removed_ep
                .external_audio_paths
                .iter()
                .chain(removed_ep.external_sub_paths.iter())
            {
                if !still_used.contains(path) {
                    remove_file_if_exists(path).await?;
                }
            }
        }

        if entry.episodes.is_empty() {
            let removed_entry = data.entries.remove(&key);
            if delete_files && let Some(ref e) = removed_entry {
                remove_dir_if_exists(&e.install_dir).await?;
            }
            self.save_file_atomic(&data).await?;
            return Ok((None, true));
        }

        let updated = entry.clone();
        self.save_file_atomic(&data).await?;
        Ok((Some(updated), false))
    }

    /// Removes an entire title entry from the library (and its folder when `delete_files = true`).
    pub async fn remove_entry(
        &self,
        info_hash: &str,
        delete_files: bool,
    ) -> Result<Option<LibraryEntry>> {
        let key = normalize_hash_key(info_hash);
        let mut data = self.load_file().await?;
        let Some(removed) = data.entries.remove(&key) else {
            return Ok(None);
        };

        if delete_files {
            for ep in &removed.episodes {
                remove_file_if_exists(&ep.local_path).await?;
                for path in ep
                    .external_audio_paths
                    .iter()
                    .chain(ep.external_sub_paths.iter())
                {
                    remove_file_if_exists(path).await?;
                }
            }
            remove_dir_if_exists(&removed.install_dir).await?;
        }

        self.save_file_atomic(&data).await?;
        Ok(Some(removed))
    }

    async fn load_file(&self) -> Result<LibraryFile> {
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(LibraryFile::default()),
            Err(err) => return Err(CoreError::Io(err)),
        };

        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(LibraryFile::default());
        }

        match serde_json::from_slice(&bytes) {
            Ok(data) => Ok(data),
            Err(err) => {
                eprintln!(
                    "[library] warning: corrupted {}: {err}; using empty library",
                    self.path.display()
                );
                Ok(LibraryFile::default())
            }
        }
    }

    async fn save_file_atomic(&self, data: &LibraryFile) -> Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(CoreError::Io)?;

        let json_bytes = serde_json::to_vec_pretty(data).map_err(CoreError::LibraryJson)?;

        let seq = LIBRARY_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_name = format!(".library.{pid}.{seq}.tmp");
        let tmp_path = parent.join(tmp_name);

        let write_result = async {
            let mut file = tokio::fs::File::create(&tmp_path).await?;
            file.write_all(&json_bytes).await?;
            file.sync_all().await?;
            Ok::<(), std::io::Error>(())
        }
        .await;

        if let Err(err) = write_result {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(CoreError::Io(err));
        }

        tokio::fs::rename(&tmp_path, &self.path)
            .await
            .map_err(CoreError::Io)
    }
}

fn merge_episode(existing: &mut LibraryEpisode, incoming: LibraryEpisode) {
    existing.file_name = incoming.file_name;
    existing.episode_number = incoming.episode_number;
    existing.local_path = incoming.local_path;
    if incoming.size_bytes > 0 {
        existing.size_bytes = incoming.size_bytes;
    }
    if incoming.downloaded_bytes > existing.downloaded_bytes {
        existing.downloaded_bytes = incoming.downloaded_bytes;
    }
    existing.is_downloaded |= incoming.is_downloaded;

    for path in incoming.external_audio_paths {
        if !existing.external_audio_paths.contains(&path) {
            existing.external_audio_paths.push(path);
        }
    }
    for path in incoming.external_sub_paths {
        if !existing.external_sub_paths.contains(&path) {
            existing.external_sub_paths.push(path);
        }
    }
    for id in incoming.external_file_ids {
        if !existing.external_file_ids.contains(&id) {
            existing.external_file_ids.push(id);
        }
    }
}

fn sort_episodes(episodes: &mut [LibraryEpisode]) {
    episodes.sort_by(|a, b| {
        let ep_cmp = match (a.episode_number, b.episode_number) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        ep_cmp.then_with(|| a.file_id.cmp(&b.file_id))
    });
}

async fn remove_file_if_exists(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CoreError::Io(err)),
    }
}

async fn remove_dir_if_exists(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CoreError::Io(err)),
    }
}

pub fn normalize_hash_key(info_hash: &str) -> String {
    info_hash.trim().to_ascii_lowercase()
}

pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_library_dir(tag: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("anistream-lib-{tag}-{}-{ts}", std::process::id()))
    }

    #[tokio::test]
    async fn serializes_roundtrip_and_calculates_progress() {
        let dir = temp_library_dir("roundtrip");
        let manifest_path = dir.join("library.json");
        let install_dir = dir.join("Frieren");
        let store = LibraryStore::with_path(manifest_path.clone());

        let entry = LibraryEntry {
            info_hash: "ABCDEF1234".to_owned(),
            magnet: "magnet:?xt=urn:btih:abcdef1234".to_owned(),
            title: "Frieren: Beyond Journey's End".to_owned(),
            anime_id: Some(52991),
            total_episodes: Some(28),
            install_dir: install_dir.clone(),
            added_at: 1_700_000_000,
            paused: false,
            episodes: vec![
                LibraryEpisode {
                    file_id: 2,
                    file_name: "Frieren - 02.mkv".to_owned(),
                    episode_number: Some(2.0),
                    local_path: install_dir.join("Frieren - 02.mkv"),
                    size_bytes: 1_000,
                    downloaded_bytes: 0,
                    is_downloaded: false,
                    external_audio_paths: vec![],
                    external_sub_paths: vec![install_dir.join("subs/02.ass")],
                    external_file_ids: vec![12],
                },
                LibraryEpisode {
                    file_id: 1,
                    file_name: "Frieren - 01.mkv".to_owned(),
                    episode_number: Some(1.0),
                    local_path: install_dir.join("Frieren - 01.mkv"),
                    size_bytes: 1_000,
                    downloaded_bytes: 500,
                    is_downloaded: false,
                    external_audio_paths: vec![install_dir.join("rus/01.mka")],
                    external_sub_paths: vec![],
                    external_file_ids: vec![11],
                },
            ],
        };

        let saved = store.upsert_entry(entry).await.unwrap();
        assert_eq!(saved.info_hash, "abcdef1234");
        assert_eq!(saved.episodes[0].file_id, 1);
        assert_eq!(saved.episodes[1].file_id, 2);
        assert_eq!(saved.total_bytes(), 2_000);
        assert_eq!(saved.downloaded_bytes(), 500);
        assert!((saved.progress_ratio() - 0.25).abs() < 1e-5);
        assert!(!saved.is_completed());

        // Progress updates and reaches 100%, clamped at size_bytes.
        let mut progress_map = BTreeMap::new();
        progress_map.insert(1, 1_500);
        progress_map.insert(2, 1_000);
        let updated = store
            .update_progress("ABCDEF1234", &progress_map, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.downloaded_bytes(), 2_000);
        assert!((updated.progress_ratio() - 1.0).abs() < 1e-5);
        assert!(updated.is_completed());
        assert!(updated.episodes.iter().all(|e| e.is_downloaded));

        let reloaded = store.get_entry("abcdef1234").await.unwrap().unwrap();
        assert_eq!(reloaded, updated);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn deletes_episode_and_entire_entry_including_disk_files() {
        let dir = temp_library_dir("delete");
        let store = LibraryStore::with_path(dir.join("library.json"));
        let install_dir = dir.join("TitleFolder");
        let subs_dir = install_dir.join("subs");
        tokio::fs::create_dir_all(&subs_dir).await.unwrap();

        let ep1_path = install_dir.join("01.mkv");
        let ep1_sub = subs_dir.join("01.ass");
        let ep2_path = install_dir.join("02.mkv");
        tokio::fs::write(&ep1_path, b"video1").await.unwrap();
        tokio::fs::write(&ep1_sub, b"sub1").await.unwrap();
        tokio::fs::write(&ep2_path, b"video2").await.unwrap();

        store
            .upsert_entry(LibraryEntry {
                info_hash: "11112222".to_owned(),
                magnet: "magnet:?xt=urn:btih:11112222".to_owned(),
                title: "Test Anime".to_owned(),
                anime_id: None,
                total_episodes: None,
                install_dir: install_dir.clone(),
                added_at: 100,
                paused: false,
                episodes: vec![
                    LibraryEpisode {
                        file_id: 0,
                        file_name: "01.mkv".to_owned(),
                        episode_number: Some(1.0),
                        local_path: ep1_path.clone(),
                        size_bytes: 6,
                        downloaded_bytes: 6,
                        is_downloaded: true,
                        external_audio_paths: vec![],
                        external_sub_paths: vec![ep1_sub.clone()],
                        external_file_ids: vec![2],
                    },
                    LibraryEpisode {
                        file_id: 1,
                        file_name: "02.mkv".to_owned(),
                        episode_number: Some(2.0),
                        local_path: ep2_path.clone(),
                        size_bytes: 6,
                        downloaded_bytes: 6,
                        is_downloaded: true,
                        external_audio_paths: vec![],
                        external_sub_paths: vec![],
                        external_file_ids: vec![],
                    },
                ],
            })
            .await
            .unwrap();

        // Delete only the first episode from disk.
        let (remaining, fully_removed) = store.remove_episode("11112222", 0, true).await.unwrap();
        assert!(!fully_removed);
        assert!(!ep1_path.exists());
        assert!(!ep1_sub.exists());
        assert!(ep2_path.exists());
        assert_eq!(remaining.unwrap().episodes.len(), 1);

        // Delete the remaining title entry and directory from disk.
        let removed = store.remove_entry("11112222", true).await.unwrap();
        assert!(removed.is_some());
        assert!(!install_dir.exists());
        assert!(store.list_entries().await.unwrap().is_empty());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn persists_and_restores_paused_state_across_reloads_and_progress_updates() {
        let dir = temp_library_dir("paused");
        let manifest_path = dir.join("library.json");
        let install_dir = dir.join("PausedAnime");

        let store = LibraryStore::with_path(manifest_path.clone());
        store
            .upsert_entry(LibraryEntry {
                info_hash: "ABCDEF99".to_owned(),
                magnet: "magnet:?xt=urn:btih:abcdef99".to_owned(),
                title: "Paused Anime".to_owned(),
                anime_id: None,
                total_episodes: None,
                install_dir: install_dir.clone(),
                added_at: 200,
                paused: false,
                episodes: vec![LibraryEpisode {
                    file_id: 3,
                    file_name: "01.mkv".to_owned(),
                    episode_number: Some(1.0),
                    local_path: install_dir.join("01.mkv"),
                    size_bytes: 10_000,
                    downloaded_bytes: 1_000,
                    is_downloaded: false,
                    external_audio_paths: vec![install_dir.join("rus/01.mka")],
                    external_sub_paths: vec![],
                    external_file_ids: vec![7],
                }],
            })
            .await
            .unwrap();

        let paused_entry = store.set_paused("ABCDEF99", true).await.unwrap().unwrap();
        assert!(paused_entry.paused);

        // Simulate app restart: reopen LibraryStore and update progress.
        let reopened = LibraryStore::with_path(manifest_path);
        let loaded = reopened.get_entry("abcdef99").await.unwrap().unwrap();
        assert!(loaded.paused);
        assert_eq!(loaded.wanted_file_ids(), HashSet::from([3, 7]));

        let mut progress_map = BTreeMap::new();
        progress_map.insert(3, 2_500);
        let after_sync = reopened
            .update_progress("abcdef99", &progress_map, false)
            .await
            .unwrap()
            .unwrap();
        assert!(
            after_sync.paused,
            "update_progress must preserve paused = true"
        );
        assert_eq!(after_sync.episodes[0].downloaded_bytes, 2_500);

        let resumed_entry = reopened.set_paused("abcdef99", false).await.unwrap().unwrap();
        assert!(!resumed_entry.paused);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn deserializes_legacy_shikimori_id_alias_into_anime_id() {
        let lib_json = r#"{
            "info_hash": "deadbeef",
            "magnet": "magnet:?xt=urn:btih:deadbeef",
            "title": "Frieren",
            "shikimori_id": 52991,
            "total_episodes": 28,
            "install_dir": "/tmp/frieren",
            "added_at": 1700000000
        }"#;
        let lib_entry: LibraryEntry = serde_json::from_str(lib_json).unwrap();
        assert_eq!(lib_entry.anime_id, Some(52991));

        let watch_json = r#"{
            "info_hash": "deadbeef",
            "torrent_title": "Frieren",
            "magnet": "magnet:?xt=urn:btih:deadbeef",
            "shikimori_id": 52991,
            "total_episodes": 28,
            "last_file_id": 0,
            "last_file_name": "01.mkv",
            "last_watched_at": 1700000000
        }"#;
        let watch_entry: crate::models::WatchEntry = serde_json::from_str(watch_json).unwrap();
        assert_eq!(watch_entry.anime_id, Some(52991));
    }
}
