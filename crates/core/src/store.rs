use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::error::{CoreError, Result};
use crate::models::{EpisodeProgress, PendingShikimoriSync, PlaybackSnapshot, WatchEntry};

const HISTORY_FILE_NAME: &str = "history.json";
const HISTORY_SCHEMA_VERSION: u32 = 1;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, WatchEntry>,
    #[serde(default)]
    pending_sync: Vec<PendingShikimoriSync>,
}

impl Default for HistoryFile {
    fn default() -> Self {
        Self {
            version: HISTORY_SCHEMA_VERSION,
            entries: BTreeMap::new(),
            pending_sync: Vec::new(),
        }
    }
}

fn default_version() -> u32 {
    HISTORY_SCHEMA_VERSION
}

/// Payload for updating title and episode watch progress.
#[derive(Debug, Clone)]
pub struct ProgressUpdate {
    pub info_hash: String,
    pub torrent_title: String,
    pub magnet: String,
    pub anime_id: Option<u64>,
    pub total_episodes: Option<u32>,
    pub file_id: usize,
    pub file_name: String,
    pub episode_number: Option<f32>,
    pub preferred_audio_label: Option<String>,
    pub preferred_sub_label: Option<String>,
    /// Snapshot from player IPC; if `None`, previously saved position is kept.
    pub playback: Option<PlaybackSnapshot>,
}

/// Local JSON watch history store with atomic writes.
#[derive(Debug, Clone)]
pub struct HistoryStore {
    path: PathBuf,
}

impl HistoryStore {
    /// Opens history store at `data_local_dir()/history.json` via `directories::ProjectDirs`.
    pub fn open_default() -> Result<Self> {
        let base_dir = ProjectDirs::from("io", "anistream", "anistream")
            .map(|dirs| dirs.data_local_dir().to_path_buf())
            .unwrap_or_else(|| std::env::temp_dir().join("anistream-data"));

        Ok(Self {
            path: base_dir.join(HISTORY_FILE_NAME),
        })
    }

    /// Creates a store at an explicit path (useful for tests and custom setups).
    pub fn with_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns a history entry by `info_hash` (case-insensitive).
    pub async fn get_entry(&self, info_hash: &str) -> Result<Option<WatchEntry>> {
        let key = normalize_hash_key(info_hash);
        if key.is_empty() {
            return Ok(None);
        }
        let data = self.load_file().await?;
        Ok(data.entries.get(&key).cloned())
    }

    /// Returns recently watched titles sorted by `last_watched_at` (newest first).
    pub async fn list_recent(&self) -> Result<Vec<WatchEntry>> {
        let data = self.load_file().await?;
        let mut list: Vec<WatchEntry> = data.entries.into_values().collect();
        list.sort_by(|a, b| {
            b.last_watched_at
                .cmp(&a.last_watched_at)
                .then_with(|| a.torrent_title.cmp(&b.torrent_title))
        });
        Ok(list)
    }

    /// Updates episode progress and track preferences, saving `history.json` atomically.
    pub async fn record_progress(&self, update: ProgressUpdate) -> Result<WatchEntry> {
        let key = normalize_hash_key(&update.info_hash);
        let now = current_unix_secs();

        let mut data = self.load_file().await?;
        let entry = data.entries.entry(key.clone()).or_insert_with(|| WatchEntry {
            info_hash: key.clone(),
            torrent_title: update.torrent_title.clone(),
            magnet: update.magnet.clone(),
            anime_id: update.anime_id,
            total_episodes: update.total_episodes,
            last_file_id: update.file_id,
            last_file_name: update.file_name.clone(),
            preferred_audio_label: update.preferred_audio_label.clone(),
            preferred_sub_label: update.preferred_sub_label.clone(),
            episodes: BTreeMap::new(),
            last_watched_at: now,
        });

        if !update.torrent_title.trim().is_empty() {
            entry.torrent_title = update.torrent_title;
        }
        if !update.magnet.trim().is_empty() {
            entry.magnet = update.magnet;
        }
        if update.anime_id.is_some() {
            entry.anime_id = update.anime_id;
        }
        if update.total_episodes.is_some() {
            entry.total_episodes = update.total_episodes;
        }
        entry.last_file_id = update.file_id;
        entry.last_file_name = update.file_name.clone();
        entry.preferred_audio_label = update.preferred_audio_label;
        entry.preferred_sub_label = update.preferred_sub_label;
        entry.last_watched_at = now;

        if let Some(snap) = update.playback {
            let pos = if snap.position_secs.is_finite() && snap.position_secs >= 0.0 {
                snap.position_secs
            } else {
                0.0
            };
            let dur = if snap.duration_secs.is_finite() && snap.duration_secs >= 0.0 {
                snap.duration_secs
            } else {
                0.0
            };
            let completed = EpisodeProgress::is_completed_for(pos, dur, snap.eof_reached);

            entry.episodes.insert(
                update.file_name.clone(),
                EpisodeProgress {
                    file_id: update.file_id,
                    file_name: update.file_name,
                    episode_number: update.episode_number,
                    position_secs: pos,
                    duration_secs: dur,
                    completed,
                    updated_at: now,
                },
            );
        }

        let updated_entry = entry.clone();
        self.save_file_atomic(&data).await?;
        Ok(updated_entry)
    }

    /// Resets watch progress for the selected episode to `0:00` (`completed = false`) in `history.json`.
    pub async fn reset_episode_progress(
        &self,
        info_hash: &str,
        file_id: usize,
        file_name: &str,
    ) -> Result<Option<WatchEntry>> {
        let key = normalize_hash_key(info_hash);
        if key.is_empty() {
            return Ok(None);
        }
        let mut data = self.load_file().await?;
        let Some(entry) = data.entries.get_mut(&key) else {
            return Ok(None);
        };

        let now = current_unix_secs();
        let mut changed = false;
        if let Some(ep) = entry.episodes.get_mut(file_name) {
            ep.position_secs = 0.0;
            ep.completed = false;
            ep.updated_at = now;
            changed = true;
        } else {
            for ep in entry.episodes.values_mut() {
                if ep.file_id == file_id || ep.file_name == file_name {
                    ep.position_secs = 0.0;
                    ep.completed = false;
                    ep.updated_at = now;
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

    /// Binds `anime_id` (Shikimori / MyAnimeList) and optional `total_episodes` to an existing history entry.
    pub async fn bind_anime(
        &self,
        info_hash: &str,
        anime_id: u64,
        total_episodes: Option<u32>,
    ) -> Result<Option<WatchEntry>> {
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

    /// Enqueues or updates a pending episode sync entry inside `history.json`.
    pub async fn queue_pending_sync(&self, item: PendingShikimoriSync) -> Result<()> {
        let mut data = self.load_file().await?;
        if let Some(existing) = data
            .pending_sync
            .iter_mut()
            .find(|p| p.anime_id == item.anime_id)
        {
            if item.manual {
                existing.episodes = item.episodes;
                existing.manual = true;
            } else if item.episodes > existing.episodes {
                existing.episodes = item.episodes;
            }
            if item.total_episodes.is_some() {
                existing.total_episodes = item.total_episodes;
            }
            existing.queued_at = if item.queued_at > 0 {
                item.queued_at
            } else {
                current_unix_secs()
            };
        } else {
            let mut to_push = item;
            if to_push.queued_at == 0 {
                to_push.queued_at = current_unix_secs();
            }
            data.pending_sync.push(to_push);
        }
        self.save_file_atomic(&data).await
    }

    /// Returns all entries queued in `pending_sync`.
    pub async fn list_pending_sync(&self) -> Result<Vec<PendingShikimoriSync>> {
        let data = self.load_file().await?;
        Ok(data.pending_sync)
    }

    /// Removes a queued `pending_sync` entry when `synced_episodes >= queued.episodes`.
    pub async fn remove_pending_sync(&self, anime_id: u64, synced_episodes: u32) -> Result<()> {
        let mut data = self.load_file().await?;
        let before = data.pending_sync.len();
        data.pending_sync
            .retain(|p| !(p.anime_id == anime_id && p.episodes <= synced_episodes));
        if data.pending_sync.len() != before {
            self.save_file_atomic(&data).await?;
        }
        Ok(())
    }

    async fn load_file(&self) -> Result<HistoryFile> {
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(HistoryFile::default()),
            Err(err) => return Err(CoreError::Io(err)),
        };

        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(HistoryFile::default());
        }

        match serde_json::from_slice(&bytes) {
            Ok(data) => Ok(data),
            Err(err) => {
                eprintln!(
                    "[history] warning: corrupted {}: {err}; using empty history",
                    self.path.display()
                );
                Ok(HistoryFile::default())
            }
        }
    }

    async fn save_file_atomic(&self, data: &HistoryFile) -> Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(CoreError::Io)?;

        let json_bytes = serde_json::to_vec_pretty(data).map_err(CoreError::HistoryJson)?;

        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_name = format!(".history.{pid}.{seq}.tmp");
        let tmp_path = parent.join(tmp_name);

        let write_result = async {
            let mut file = tokio::fs::File::create(&tmp_path).await?;
            file.write_all(&json_bytes).await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&tmp_path, &self.path).await?;
            Ok::<(), std::io::Error>(())
        }
        .await;

        if let Err(err) = write_result {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(CoreError::Io(err));
        }

        Ok(())
    }
}

fn normalize_hash_key(info_hash: &str) -> String {
    info_hash.trim().to_ascii_lowercase()
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_history_path(tag: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        std::env::temp_dir().join(format!("anistream-test-{tag}-{pid}-{ts}/history.json"))
    }

    #[tokio::test]
    async fn atomically_writes_reads_and_marks_completed_at_85_percent() {
        let path = temp_history_path("store");
        let parent = path.parent().unwrap().to_path_buf();
        let store = HistoryStore::with_path(path.clone());

        assert!(store.list_recent().await.unwrap().is_empty());

        // 50% -> completed = false
        let entry1 = store
            .record_progress(ProgressUpdate {
                info_hash: "ABCDEF0123456789ABCDEF0123456789ABCDEF01".to_owned(),
                torrent_title: "Frieren [1080p]".to_owned(),
                magnet: "magnet:?xt=urn:btih:abcdef".to_owned(),
                anime_id: Some(52991),
                total_episodes: Some(28),
                file_id: 0,
                file_name: "Frieren - 01.mkv".to_owned(),
                episode_number: Some(1.0),
                preferred_audio_label: Some("RUS Sound / AniLibria (.mka)".to_owned()),
                preferred_sub_label: Some("Subtitles / Russian (.ass)".to_owned()),
                playback: Some(PlaybackSnapshot {
                    position_secs: 720.0,
                    duration_secs: 1440.0,
                    eof_reached: false,
                }),
            })
            .await
            .unwrap();

        assert_eq!(entry1.info_hash, "abcdef0123456789abcdef0123456789abcdef01");
        let ep1 = entry1.episodes.get("Frieren - 01.mkv").unwrap();
        assert!(!ep1.completed);
        assert_eq!(ep1.position_secs, 720.0);

        // 85% -> completed = true
        let entry2 = store
            .record_progress(ProgressUpdate {
                info_hash: "abcdef0123456789abcdef0123456789abcdef01".to_owned(),
                torrent_title: "Frieren [1080p]".to_owned(),
                magnet: "magnet:?xt=urn:btih:abcdef".to_owned(),
                anime_id: Some(52991),
                total_episodes: Some(28),
                file_id: 0,
                file_name: "Frieren - 01.mkv".to_owned(),
                episode_number: Some(1.0),
                preferred_audio_label: Some("RUS Sound / AniLibria (.mka)".to_owned()),
                preferred_sub_label: None,
                playback: Some(PlaybackSnapshot {
                    position_secs: 1224.0,
                    duration_secs: 1440.0,
                    eof_reached: false,
                }),
            })
            .await
            .unwrap();

        let ep1_updated = entry2.episodes.get("Frieren - 01.mkv").unwrap();
        assert!(ep1_updated.completed);
        assert_eq!(entry2.preferred_sub_label, None);

        // Another title to test sorting and disk reload.
        store
            .record_progress(ProgressUpdate {
                info_hash: "1111111111111111111111111111111111111111".to_owned(),
                torrent_title: "Dungeon Meshi".to_owned(),
                magnet: "magnet:?xt=urn:btih:111111".to_owned(),
                anime_id: None,
                total_episodes: None,
                file_id: 3,
                file_name: "Dungeon Meshi - 04.mkv".to_owned(),
                episode_number: Some(4.0),
                preferred_audio_label: None,
                preferred_sub_label: None,
                playback: Some(PlaybackSnapshot {
                    position_secs: 100.0,
                    duration_secs: 1400.0,
                    eof_reached: true,
                }),
            })
            .await
            .unwrap();

        let loaded = store
            .get_entry("ABCDEF0123456789ABCDEF0123456789ABCDEF01")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.torrent_title, "Frieren [1080p]");
        assert!(loaded.episodes["Frieren - 01.mkv"].completed);

        let recent = store.list_recent().await.unwrap();
        assert_eq!(recent.len(), 2);

        // Verify no leftover temporary files remain.
        let entries_in_dir: Vec<String> = std::fs::read_dir(&parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert_eq!(entries_in_dir, vec!["history.json".to_owned()]);

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn queues_deduplicates_and_removes_pending_shikimori_sync() {
        let path = temp_history_path("pending-sync");
        let parent = path.parent().unwrap().to_path_buf();
        let store = HistoryStore::with_path(path.clone());

        store
            .queue_pending_sync(PendingShikimoriSync {
                anime_id: 52991,
                episodes: 5,
                total_episodes: Some(28),
                manual: false,
                queued_at: 100,
            })
            .await
            .unwrap();

        // Re-queuing a lower episode must not roll back the queue target.
        store
            .queue_pending_sync(PendingShikimoriSync {
                anime_id: 52991,
                episodes: 3,
                total_episodes: Some(28),
                manual: false,
                queued_at: 110,
            })
            .await
            .unwrap();

        let pending = store.list_pending_sync().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].episodes, 5);

        // Higher episode advances the queued target.
        store
            .queue_pending_sync(PendingShikimoriSync {
                anime_id: 52991,
                episodes: 7,
                total_episodes: Some(28),
                manual: false,
                queued_at: 120,
            })
            .await
            .unwrap();

        let reopened = HistoryStore::with_path(path);
        let pending = reopened.list_pending_sync().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].episodes, 7);

        // Removed from the queue after syncing.
        reopened.remove_pending_sync(52991, 7).await.unwrap();
        assert!(reopened.list_pending_sync().await.unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn resets_episode_progress_to_zero_and_incomplete() {
        let path = temp_history_path("reset-ep");
        let parent = path.parent().unwrap().to_path_buf();
        let store = HistoryStore::with_path(path);

        store
            .record_progress(ProgressUpdate {
                info_hash: "DEF456".to_owned(),
                torrent_title: "EIGHTY SIX".to_owned(),
                magnet: "magnet:?xt=urn:btih:def456".to_owned(),
                anime_id: Some(48569),
                total_episodes: Some(12),
                file_id: 2,
                file_name: "EIGHTY SIX [12].mkv".to_owned(),
                episode_number: Some(12.0),
                preferred_audio_label: None,
                preferred_sub_label: None,
                playback: Some(PlaybackSnapshot {
                    position_secs: 1300.0,
                    duration_secs: 1420.0,
                    eof_reached: true,
                }),
            })
            .await
            .unwrap();

        let reset = store
            .reset_episode_progress("def456", 2, "EIGHTY SIX [12].mkv")
            .await
            .unwrap()
            .expect("entry should exist");
        let ep = reset.episodes.get("EIGHTY SIX [12].mkv").unwrap();
        assert!(!ep.completed);
        assert_eq!(ep.position_secs, 0.0);

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn recovers_gracefully_from_corrupted_history_json() {
        let path = temp_history_path("corrupt");
        let parent = path.parent().unwrap().to_path_buf();
        tokio::fs::create_dir_all(&parent).await.unwrap();
        tokio::fs::write(&path, "{broken json").await.unwrap();

        let store = HistoryStore::with_path(path);
        assert!(store.list_recent().await.unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&parent);
    }
}
