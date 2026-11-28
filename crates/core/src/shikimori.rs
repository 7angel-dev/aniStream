use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use directories::ProjectDirs;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use reqwest::{Client, Method, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::config::AppConfig;
use crate::error::{CoreError, Result};
use crate::i18n::{AppLanguage, TEXTS_RU, Texts};
use crate::logger::{LogCategory, format_error_chain};
use crate::metadata::build_shared_http_client;
use crate::models::PendingShikimoriSync;
use crate::store::HistoryStore;
use crate::tracker::{AnimeTracker, BoxFuture, validate_score};

pub const DEFAULT_SHIKIMORI_BASE_URL: &str = "https://shikimori.one";
pub const SHIKIMORI_NEW_APP_URL: &str = "https://shikimori.one/oauth/applications/new";
pub const SHIKIMORI_OAUTH_REDIRECT_URI: &str = "urn:ietf:wg:oauth:2.0:oob";
pub const SHIKIMORI_OAUTH_SCOPE: &str = "user_rates";
const TOKENS_FILE_NAME: &str = "tokens.json";
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(260);

static TOKENS_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Anime rate status in user's tracker list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateStatus {
    Watching,
    Planned,
    Completed,
    OnHold,
    Dropped,
    Rewatching,
}

impl RateStatus {
    pub fn as_api_str(self) -> &'static str {
        match self {
            Self::Watching => "watching",
            Self::Planned => "planned",
            Self::Completed => "completed",
            Self::OnHold => "on_hold",
            Self::Dropped => "dropped",
            Self::Rewatching => "rewatching",
        }
    }

    pub fn display_ru(self) -> &'static str {
        self.display_localized(&TEXTS_RU)
    }

    pub fn display_short(self) -> &'static str {
        match self {
            Self::Watching => "WATCHING",
            Self::Planned => "PLANNED",
            Self::Completed => "COMPLETED",
            Self::OnHold => "ON HOLD",
            Self::Dropped => "DROPPED",
            Self::Rewatching => "REWATCH",
        }
    }

    pub fn display_localized(self, texts: &Texts) -> &'static str {
        match self {
            Self::Watching => texts.status_watching,
            Self::Planned => texts.status_planned,
            Self::Completed => texts.status_completed,
            Self::OnHold => texts.status_on_hold,
            Self::Dropped => texts.status_dropped,
            Self::Rewatching => texts.status_rewatching,
        }
    }
}

/// User Shikimori OAuth2 tokens (`tokens.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShikimoriTokens {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub token_type: String,
    #[serde(default)]
    pub expires_in: u64,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub user_id: Option<u64>,
    #[serde(default)]
    pub nickname: Option<String>,
}

/// Authenticated user profile (`/api/users/whoami`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShikimoriUser {
    pub id: u64,
    pub nickname: String,
}

/// Unified user anime list entry shared by Shikimori and MyAnimeList.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAnimeRate {
    pub rate_id: u64,
    pub anime_id: u64,
    pub name: String,
    #[serde(default)]
    pub russian: Option<String>,
    #[serde(default)]
    pub english: Option<String>,
    pub status: RateStatus,
    pub episodes: u32,
    pub total_episodes: u32,
    pub score: u8,
}

impl UserAnimeRate {
    /// Formatted title for UI/CLI display (`RU / Romaji` or `Romaji / EN`).
    pub fn display_title(&self) -> String {
        if let Some(ru) = self
            .russian
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return if !ru.eq_ignore_ascii_case(self.name.trim()) {
                format!("{ru} / {}", self.name)
            } else {
                ru.to_owned()
            };
        }

        if let Some(en) = self
            .english
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !en.eq_ignore_ascii_case(self.name.trim())
        {
            return format!("{} / {en}", self.name);
        }

        self.name.clone()
    }

    /// Returns a title matching the selected UI language (`EN` -> English or romaji; `RU` -> Russian or romaji).
    pub fn localized_title(&self, lang: AppLanguage) -> String {
        match lang {
            AppLanguage::En => self
                .english
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| self.name.clone()),
            AppLanguage::Ru => self
                .russian
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| self.name.clone()),
        }
    }

    /// Short title used to seed torrent searches.
    pub fn best_search_title(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.trim().to_owned();
        }
        self.russian
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_owned()
    }
}

/// Outcome of updating episode progress on Shikimori.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateUpsertOutcome {
    Upserted(UserAnimeRate),
    SkippedNoRegression {
        current_episodes: u32,
        requested_episodes: u32,
    },
}

/// Pure planned rate update for business logic and unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RatePlan {
    SkipNoProgress {
        current_episodes: u32,
        requested_episodes: u32,
    },
    Apply {
        status: RateStatus,
        episodes: u32,
        score: Option<u8>,
    },
}

/// Raw entry from `GET /api/v2/user_rates`.
#[derive(Debug, Clone, Deserialize)]
pub struct RawV2UserRate {
    pub id: u64,
    pub target_id: u64,
    #[serde(default)]
    pub score: u8,
    pub status: RateStatus,
    #[serde(default)]
    pub episodes: u32,
}

/// Brief anime metadata from `/api/animes`.
#[derive(Debug, Clone, Deserialize)]
pub struct ShikimoriAnimeBrief {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub russian: Option<String>,
    #[serde(default)]
    pub episodes: u32,
}

/// Atomic local OAuth2 token store in `ProjectDirs::config_dir()/tokens.json`.
#[derive(Debug, Clone)]
pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    pub fn open_default() -> Self {
        Self::open_for(TOKENS_FILE_NAME)
    }

    pub fn open_for(file_name: &str) -> Self {
        let base_dir = ProjectDirs::from("io", "anistream", "anistream")
            .map(|dirs| dirs.config_dir().to_path_buf())
            .unwrap_or_else(|| std::env::temp_dir().join("anistream-config"));
        Self {
            path: base_dir.join(file_name),
        }
    }

    pub fn with_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn load(&self) -> Result<Option<ShikimoriTokens>> {
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(CoreError::Io(err)),
        };

        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(None);
        }

        match serde_json::from_slice::<ShikimoriTokens>(&bytes) {
            Ok(parsed) => Ok(Some(parsed)),
            Err(err) => {
                eprintln!(
                    "[tokens] warning: corrupted {}: {err}; tokens reset",
                    self.path.display()
                );
                Ok(None)
            }
        }
    }

    pub async fn save_atomic(&self, tokens: &ShikimoriTokens) -> Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(CoreError::Io)?;

        let json_bytes = serde_json::to_vec_pretty(tokens).map_err(CoreError::TokensJson)?;

        let seq = TOKENS_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_path = parent.join(format!(".tokens.{pid}.{seq}.tmp"));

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

    pub async fn clear(&self) -> Result<()> {
        match tokio::fs::remove_file(&self.path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(CoreError::Io(err)),
        }
    }
}

/// Builds an OAuth2 authorization URL for copying or opening in a browser (`urn:ietf:wg:oauth:2.0:oob`).
pub fn build_authorize_url(base_url: &str, client_id: &str) -> Result<String> {
    let trimmed_id = client_id.trim();
    if trimmed_id.is_empty() {
        return Err(CoreError::ShikimoriAuth(
            "shikimori_client_id is not configured in settings".to_owned(),
        ));
    }
    let endpoint = format!("{}/oauth/authorize", base_url.trim_end_matches('/'));
    let mut url =
        Url::parse(&endpoint).map_err(|e| CoreError::ShikimoriAuth(e.to_string()))?;
    url.query_pairs_mut()
        .append_pair("client_id", trimmed_id)
        .append_pair("redirect_uri", SHIKIMORI_OAUTH_REDIRECT_URI)
        .append_pair("response_type", "code")
        .append_pair("scope", SHIKIMORI_OAUTH_SCOPE);
    Ok(url.into())
}

/// Plans a `user_rate` change: regression protection and auto-completion apply only during
/// automatic sync (`allow_rollback = false`). When `allow_rollback = true`, manual edits
/// allow lowering episode count (`0..=total_episodes`) and reopening `Completed` titles.
pub fn plan_rate_upsert(
    existing: Option<&UserAnimeRate>,
    requested_status: Option<RateStatus>,
    requested_episodes: Option<u32>,
    total_episodes_hint: Option<u32>,
    score: Option<u8>,
    allow_rollback: bool,
) -> RatePlan {
    let current_ep = existing.map(|e| e.episodes).unwrap_or(0);

    if !allow_rollback
        && let Some(new_ep) = requested_episodes
        && let Some(prev) = existing
        && new_ep <= prev.episodes
        && requested_status.is_none_or(|s| s == prev.status)
    {
        return RatePlan::SkipNoProgress {
            current_episodes: prev.episodes,
            requested_episodes: new_ep,
        };
    }

    let total_ep = existing
        .map(|e| e.total_episodes)
        .filter(|&t| t > 0)
        .or_else(|| total_episodes_hint.filter(|&t| t > 0));

    let raw_target_ep = requested_episodes.unwrap_or(current_ep);
    let guarded_ep = if allow_rollback {
        if let Some(total) = total_ep {
            raw_target_ep.min(total)
        } else {
            raw_target_ep
        }
    } else {
        raw_target_ep.max(current_ep)
    };

    let (final_ep, final_status) = if !allow_rollback
        && let Some(total) = total_ep
        && guarded_ep >= total
        && requested_status != Some(RateStatus::Dropped)
    {
        (total, RateStatus::Completed)
    } else {
        let status = requested_status.unwrap_or_else(|| {
            existing
                .map(|e| e.status)
                .unwrap_or(RateStatus::Watching)
        });
        (guarded_ep, status)
    };

    RatePlan::Apply {
        status: final_status,
        episodes: final_ep,
        score,
    }
}

/// Decision for auto-adding/promoting an anime to `Watching` on playback start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnsureWatchingDecision {
    /// Entry does not exist in user's list -> create with `Watching`, `0` episodes.
    CreateWatchingZero,
    /// Entry exists in `Planned` -> promote status to `Watching`, preserving existing episodes.
    PromoteFromPlanned,
    /// Entry already has `Watching`, `Completed`, `OnHold`, `Dropped`, or `Rewatching` -> keep untouched.
    KeepExisting(RateStatus),
}

/// Result of `AnimeTracker::ensure_watching`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureWatchingOutcome {
    Added(UserAnimeRate),
    PromotedFromPlanned(UserAnimeRate),
    AlreadyTracked(RateStatus),
    NotAuthenticated,
}

/// Evaluates whether playback start should create, promote, or preserve the tracker rate status.
pub fn plan_ensure_watching(existing_status: Option<RateStatus>) -> EnsureWatchingDecision {
    match existing_status {
        None => EnsureWatchingDecision::CreateWatchingZero,
        Some(RateStatus::Planned) => EnsureWatchingDecision::PromoteFromPlanned,
        Some(other) => EnsureWatchingDecision::KeepExisting(other),
    }
}

/// Merges `GET /api/v2/user_rates` records with anime metadata (`/api/animes?ids=...`).
pub fn merge_v2_rates_with_animes(
    raw_rates: &[RawV2UserRate],
    animes: &[ShikimoriAnimeBrief],
) -> Vec<UserAnimeRate> {
    let meta_map: HashMap<u64, &ShikimoriAnimeBrief> =
        animes.iter().map(|a| (a.id, a)).collect();

    raw_rates
        .iter()
        .map(|raw| {
            let meta = meta_map.get(&raw.target_id).copied();
            UserAnimeRate {
                rate_id: raw.id,
                anime_id: raw.target_id,
                name: meta
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| format!("Anime #{}", raw.target_id)),
                russian: meta.and_then(|m| m.russian.clone()),
                english: None,
                status: raw.status,
                episodes: raw.episodes,
                total_episodes: meta.map(|m| m.episodes).unwrap_or(0),
                score: raw.score,
            }
        })
        .collect()
}

/// Returns true if the error should be treated as transient/offline (eligible for `pending_sync`).
pub fn is_offline_or_transient_error(err: &CoreError) -> bool {
    match err {
        CoreError::HttpInit(_) => true,
        CoreError::ShikimoriApi(msg) | CoreError::MalApi(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("timeout")
                || lower.contains("timed out")
                || lower.contains("connect")
                || lower.contains("dns")
                || lower.contains("network")
                || lower.contains("429")
                || lower.contains("500")
                || lower.contains("502")
                || lower.contains("503")
                || lower.contains("504")
        }
        _ => false,
    }
}

/// Extracts an integer episode number for tracker sync (ignores fractional OVAs/recaps like `5.5`).
pub fn whole_episode_number(episode_number: Option<f32>) -> Option<u32> {
    let ep = episode_number?;
    if !ep.is_finite() || ep < 1.0 {
        return None;
    }
    if ep.fract().abs() > 0.05 && (1.0 - ep.fract()).abs() > 0.05 {
        return None;
    }
    Some(ep.round() as u32)
}

/// Normalizes absolute episode numbering to season-relative numbering (`[12]..[23]` -> `1..12`)
/// and prevents false `Completed` transitions when `raw_ep > total`.
pub fn normalize_episode_for_tracker(
    raw_ep: u32,
    torrent_video_episodes: &[u32],
    tracker_total_episodes: Option<u32>,
) -> u32 {
    if raw_ep == 0 {
        return 0;
    }
    let Some(total) = tracker_total_episodes.filter(|&t| t > 0) else {
        return raw_ep;
    };

    let valid_eps: Vec<u32> = torrent_video_episodes
        .iter()
        .copied()
        .filter(|&ep| ep > 0)
        .collect();
    let min_ep = valid_eps.iter().copied().min().unwrap_or(raw_ep);
    let max_ep = valid_eps.iter().copied().max().unwrap_or(raw_ep);
    let episode_count = valid_eps.len() as u32;

    // Case A: shifted absolute season numbering (e.g. [12]..[23] for total = 12).
    if min_ep > 1 && max_ep > total && episode_count > 0 && episode_count <= total {
        let normalized = if raw_ep >= min_ep {
            raw_ep - min_ep + 1
        } else {
            raw_ep
        };
        return normalized.clamp(1, total);
    }

    // Case B: single file / ongoing / multi-cour batch with absolute numbering (raw_ep > total).
    if raw_ep > total {
        let shifted = if min_ep > total && raw_ep >= min_ep {
            raw_ep - min_ep + 1
        } else {
            raw_ep
        };
        if episode_count <= 1 || raw_ep < max_ep {
            return shifted.min(total.saturating_sub(1).max(1));
        }
        return shifted.min(total);
    }

    raw_ep
}

/// Human-friendly Russian OAuth2 error formatter (backward compatibility helper).
pub fn format_shikimori_oauth_error_ru(raw_err: &str) -> String {
    format_oauth_error(raw_err, &TEXTS_RU, false)
}

/// Localized OAuth2 error message formatter for Shikimori and MyAnimeList.
pub fn format_oauth_error(raw_err: &str, texts: &Texts, is_mal: bool) -> String {
    let lower = raw_err.to_ascii_lowercase();
    if lower.contains("redirect_uri") || lower.contains("invalid_redirect") {
        return if is_mal {
            format!("{}: {raw_err}", texts.err_oauth_prefix)
        } else {
            format!("{} {SHIKIMORI_OAUTH_REDIRECT_URI}", texts.err_oauth_redirect_shiki)
        };
    }
    if lower.contains("access_denied") && is_mal {
        return texts.err_oauth_mal_access_denied.to_owned();
    }
    if lower.contains("invalid_scope")
        || lower.contains("access_denied")
        || (lower.contains("user_rates") && lower.contains("403"))
    {
        return texts.err_oauth_scope_shiki.to_owned();
    }
    if lower.contains("invalid_grant")
        || lower.contains("expired")
        || lower.contains("authorization code")
    {
        return texts.err_oauth_expired.to_owned();
    }
    if lower.contains("invalid_client") || lower.contains("unauthorized_client") {
        return texts.err_oauth_invalid_client.to_owned();
    }
    if lower.contains("http 403") || lower.contains("forbidden") {
        return texts.err_oauth_forbidden.to_owned();
    }
    if is_mal && lower.contains("mal_client_id") {
        return texts.err_oauth_missing_mal_id.to_owned();
    }
    if !is_mal && lower.contains("client_id") && lower.contains("client_secret") {
        return texts.err_oauth_missing_shiki_keys.to_owned();
    }
    if lower.contains(crate::i18n::RU_CODE_ERR_KEYWORD)
        || lower.contains("code") && lower.contains("empty")
    {
        return texts.err_oauth_missing_code.to_owned();
    }
    format!("{}: {raw_err}", texts.err_oauth_prefix)
}

/// Outcome of background episode sync (shared helper for CLI and GUI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EpisodeSyncOutcome {
    Synced(UserAnimeRate),
    SkippedNoRegression { current_episodes: u32 },
    QueuedOffline { episode: u32 },
    NotConnected,
    SkippedInvalidEpisode,
    Error(String),
}

/// Syncs a completed episode with the active tracker (normalizing absolute numbering),
/// or enqueues it into `pending_sync` on transient/offline failures.
pub async fn sync_or_queue_completed_episode<T: AnimeTracker + ?Sized>(
    account: &T,
    history_store: &HistoryStore,
    anime_id: u64,
    episode_number: Option<f32>,
    total_episodes: Option<u32>,
    torrent_video_episodes: &[u32],
) -> EpisodeSyncOutcome {
    let Some(raw_ep_u32) = whole_episode_number(episode_number) else {
        return EpisodeSyncOutcome::SkippedInvalidEpisode;
    };
    let ep_u32 = normalize_episode_for_tracker(raw_ep_u32, torrent_video_episodes, total_episodes);
    if account.load_tokens().await.ok().flatten().is_none() {
        return EpisodeSyncOutcome::NotConnected;
    }

    match account
        .sync_completed_episode(anime_id, ep_u32, total_episodes)
        .await
    {
        Ok(RateUpsertOutcome::Upserted(rate)) => EpisodeSyncOutcome::Synced(rate),
        Ok(RateUpsertOutcome::SkippedNoRegression {
            current_episodes, ..
        }) => EpisodeSyncOutcome::SkippedNoRegression { current_episodes },
        Err(err) if is_offline_or_transient_error(&err) => {
            let _ = history_store
                .queue_pending_sync(PendingShikimoriSync {
                    anime_id,
                    episodes: ep_u32,
                    total_episodes,
                    manual: false,
                    queued_at: 0,
                })
                .await;
            EpisodeSyncOutcome::QueuedOffline { episode: ep_u32 }
        }
        Err(err) => EpisodeSyncOutcome::Error(err.to_string()),
    }
}

/// Async Shikimori account client (OAuth2 OOB, 401 refresh, anime lists and progress).
pub struct ShikimoriAccountClient {
    http: Client,
    user_agent: String,
    base_url: String,
    client_id: String,
    client_secret: String,
    token_store: TokenStore,
    tokens: Mutex<Option<ShikimoriTokens>>,
    refresh_lock: Mutex<()>,
    rate_limit_lock: Mutex<Option<Instant>>,
}

impl ShikimoriAccountClient {
    pub fn from_config(config: &AppConfig) -> Result<Self> {
        let http = build_shared_http_client(Duration::from_secs(12), Duration::from_secs(5))?;
        Ok(Self::from_config_with_client(http, config))
    }

    pub fn from_config_with_client(http: Client, config: &AppConfig) -> Self {
        Self::with_client_and_store(
            http,
            DEFAULT_SHIKIMORI_BASE_URL,
            config.resolved_shikimori_client_id().unwrap_or(""),
            config.resolved_shikimori_client_secret().unwrap_or(""),
            TokenStore::open_default(),
        )
    }

    pub fn with_token_store(
        base_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        token_store: TokenStore,
    ) -> Result<Self> {
        let http = build_shared_http_client(Duration::from_secs(12), Duration::from_secs(5))?;
        Ok(Self::with_client_and_store(
            http,
            base_url,
            client_id,
            client_secret,
            token_store,
        ))
    }

    pub fn with_client_and_store(
        http: Client,
        base_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        token_store: TokenStore,
    ) -> Self {
        let user_agent = format!("anistream/{}", env!("CARGO_PKG_VERSION"));
        Self {
            http,
            user_agent,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            client_id: client_id.into().trim().to_owned(),
            client_secret: client_secret.into().trim().to_owned(),
            token_store,
            tokens: Mutex::new(None),
            refresh_lock: Mutex::new(()),
            rate_limit_lock: Mutex::new(None),
        }
    }

    pub fn authorize_url(&self) -> Result<String> {
        build_authorize_url(&self.base_url, &self.client_id)
    }

    /// Loads saved tokens from `tokens.json` into memory.
    pub async fn load_tokens(&self) -> Result<Option<ShikimoriTokens>> {
        let loaded = self.token_store.load().await?;
        *self.tokens.lock().await = loaded.clone();
        Ok(loaded)
    }

    pub async fn cached_tokens(&self) -> Option<ShikimoriTokens> {
        self.tokens.lock().await.clone()
    }

    /// Exchanges OAuth2 `code` for `access_token` + `refresh_token`, fetches `whoami`, and saves `tokens.json`.
    pub async fn exchange_code(&self, code: &str) -> Result<ShikimoriTokens> {
        let clean_code = code.trim();
        if clean_code.is_empty() {
            return Err(CoreError::ShikimoriAuth(
                "enter the Shikimori authorization code".to_owned(),
            ));
        }
        if self.client_id.is_empty() || self.client_secret.is_empty() {
            return Err(CoreError::ShikimoriAuth(
                "client_id and client_secret must be set in settings".to_owned(),
            ));
        }

        let mut tokens = self
            .post_token_form(&[
                ("grant_type", "authorization_code"),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("code", clean_code),
                ("redirect_uri", SHIKIMORI_OAUTH_REDIRECT_URI),
            ])
            .await?;

        *self.tokens.lock().await = Some(tokens.clone());

        let user = self.whoami().await?;
        tokens.user_id = Some(user.id);
        tokens.nickname = Some(user.nickname);

        self.token_store.save_atomic(&tokens).await?;
        *self.tokens.lock().await = Some(tokens.clone());
        Ok(tokens)
    }

    /// Fetches current user profile (`GET /api/users/whoami`).
    pub async fn whoami(&self) -> Result<ShikimoriUser> {
        let url = format!("{}/api/users/whoami", self.base_url);
        let body = self.send_authed(Method::GET, &url, None).await?;
        let user: ShikimoriUser = serde_json::from_str(&body)
            .map_err(|e| CoreError::ShikimoriApi(format!("whoami JSON: {e}")))?;

        let mut guard = self.tokens.lock().await;
        if let Some(ref mut tok) = *guard {
            let changed = tok.user_id != Some(user.id)
                || tok.nickname.as_deref() != Some(user.nickname.as_str());
            if changed {
                tok.user_id = Some(user.id);
                tok.nickname = Some(user.nickname.clone());
                let _ = self.token_store.save_atomic(tok).await;
            }
        }

        Ok(user)
    }

    /// Removes tokens from memory and disk (`tokens.json`).
    pub async fn logout(&self) -> Result<()> {
        *self.tokens.lock().await = None;
        self.token_store.clear().await
    }

    /// Fetches user's anime list by status (`GET /api/v2/user_rates`) with title & episode metadata.
    pub async fn fetch_user_rates(
        &self,
        status: Option<RateStatus>,
    ) -> Result<Vec<UserAnimeRate>> {
        let user_id = self.ensure_user_id().await?;
        let mut raw_rates = Vec::new();
        let mut page = 1usize;

        loop {
            let mut url = Url::parse(&format!("{}/api/v2/user_rates", self.base_url))
                .map_err(|e| CoreError::ShikimoriApi(e.to_string()))?;
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair("user_id", &user_id.to_string());
                pairs.append_pair("target_type", "Anime");
                pairs.append_pair("limit", "100");
                pairs.append_pair("page", &page.to_string());
                if let Some(st) = status {
                    pairs.append_pair("status", st.as_api_str());
                }
            }

            let body = self.send_authed(Method::GET, url.as_str(), None).await?;
            let chunk: Vec<RawV2UserRate> = serde_json::from_str(&body)
                .map_err(|e| CoreError::ShikimoriApi(format!("user_rates JSON: {e}")))?;
            let count = chunk.len();
            raw_rates.extend(chunk);

            if count < 100 || page >= 10 {
                break;
            }
            page += 1;
        }

        if raw_rates.is_empty() {
            return Ok(Vec::new());
        }

        let unique_ids: Vec<u64> = {
            let mut set = BTreeMap::new();
            for r in &raw_rates {
                set.insert(r.target_id, ());
            }
            set.into_keys().collect()
        };

        let mut all_animes = Vec::with_capacity(unique_ids.len());
        for ids_chunk in unique_ids.chunks(50) {
            let ids_csv = ids_chunk
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let mut url = Url::parse(&format!("{}/api/animes", self.base_url))
                .map_err(|e| CoreError::ShikimoriApi(e.to_string()))?;
            url.query_pairs_mut()
                .append_pair("ids", &ids_csv)
                .append_pair("limit", &ids_chunk.len().to_string());

            let body = self.send_authed(Method::GET, url.as_str(), None).await?;
            let briefs: Vec<ShikimoriAnimeBrief> = serde_json::from_str(&body)
                .map_err(|e| CoreError::ShikimoriApi(format!("animes batch JSON: {e}")))?;
            all_animes.extend(briefs);
        }

        let mut merged = merge_v2_rates_with_animes(&raw_rates, &all_animes);
        merged.sort_by_key(UserAnimeRate::display_title);
        Ok(merged)
    }

    /// Creates or updates an anime rate entry (`POST`/`PATCH /api/v2/user_rates`).
    pub async fn upsert_anime_rate(
        &self,
        anime_id: u64,
        status: Option<RateStatus>,
        episodes_watched: Option<u32>,
        score: Option<u8>,
        total_episodes_hint: Option<u32>,
        allow_rollback: bool,
    ) -> Result<RateUpsertOutcome> {
        let user_id = self.ensure_user_id().await?;
        let existing = self.fetch_single_anime_rate(user_id, anime_id).await?;

        let meta_brief = if existing
            .as_ref()
            .is_none_or(|e| e.total_episodes == 0)
        {
            self.fetch_single_anime_brief(anime_id).await.ok()
        } else {
            None
        };

        let resolved_total = existing
            .as_ref()
            .map(|e| e.total_episodes)
            .filter(|&t| t > 0)
            .or_else(|| meta_brief.as_ref().map(|m| m.episodes).filter(|&t| t > 0))
            .or_else(|| total_episodes_hint.filter(|&t| t > 0));

        let plan = plan_rate_upsert(
            existing.as_ref(),
            status,
            episodes_watched,
            resolved_total,
            score,
            allow_rollback,
        );

        let (final_status, final_episodes, final_score) = match plan {
            RatePlan::SkipNoProgress {
                current_episodes,
                requested_episodes,
            } => {
                return Ok(RateUpsertOutcome::SkippedNoRegression {
                    current_episodes,
                    requested_episodes,
                });
            }
            RatePlan::Apply {
                status,
                episodes,
                score,
            } => (status, episodes, score),
        };

        let raw_updated: RawV2UserRate = if let Some(ref prev) = existing {
            let url = format!("{}/api/v2/user_rates/{}", self.base_url, prev.rate_id);
            let mut inner = serde_json::Map::new();
            inner.insert(
                "status".to_owned(),
                serde_json::Value::String(final_status.as_api_str().to_owned()),
            );
            inner.insert(
                "episodes".to_owned(),
                serde_json::Value::Number(final_episodes.into()),
            );
            if let Some(sc) = final_score {
                inner.insert("score".to_owned(), serde_json::Value::Number(sc.into()));
            }
            let payload = serde_json::json!({ "user_rate": inner });
            let body = self.send_authed(Method::PATCH, &url, Some(payload)).await?;
            serde_json::from_str(&body)
                .map_err(|e| CoreError::ShikimoriApi(format!("PATCH user_rate JSON: {e}")))?
        } else {
            let url = format!("{}/api/v2/user_rates", self.base_url);
            let mut inner = serde_json::Map::new();
            inner.insert(
                "user_id".to_owned(),
                serde_json::Value::Number(user_id.into()),
            );
            inner.insert(
                "target_id".to_owned(),
                serde_json::Value::Number(anime_id.into()),
            );
            inner.insert(
                "target_type".to_owned(),
                serde_json::Value::String("Anime".to_owned()),
            );
            inner.insert(
                "status".to_owned(),
                serde_json::Value::String(final_status.as_api_str().to_owned()),
            );
            inner.insert(
                "episodes".to_owned(),
                serde_json::Value::Number(final_episodes.into()),
            );
            if let Some(sc) = final_score {
                inner.insert("score".to_owned(), serde_json::Value::Number(sc.into()));
            }
            let payload = serde_json::json!({ "user_rate": inner });
            let body = self.send_authed(Method::POST, &url, Some(payload)).await?;
            serde_json::from_str(&body)
                .map_err(|e| CoreError::ShikimoriApi(format!("POST user_rate JSON: {e}")))?
        };

        let result_rate = UserAnimeRate {
            rate_id: raw_updated.id,
            anime_id,
            name: existing
                .as_ref()
                .map(|e| e.name.clone())
                .or_else(|| meta_brief.as_ref().map(|m| m.name.clone()))
                .unwrap_or_else(|| format!("Anime #{anime_id}")),
            russian: existing
                .as_ref()
                .and_then(|e| e.russian.clone())
                .or_else(|| meta_brief.as_ref().and_then(|m| m.russian.clone())),
            english: existing.as_ref().and_then(|e| e.english.clone()),
            status: raw_updated.status,
            episodes: raw_updated.episodes,
            total_episodes: resolved_total.unwrap_or(0),
            score: raw_updated.score,
        };

        Ok(RateUpsertOutcome::Upserted(result_rate))
    }

    /// Automatically sets a title to `Watching` on playback start if missing or `Planned`.
    /// Existing `Watching`, `Completed`, `OnHold`, `Dropped`, or `Rewatching` entries remain untouched.
    pub async fn ensure_watching(&self, anime_id: u64) -> Result<EnsureWatchingOutcome> {
        if self.load_tokens().await.ok().flatten().is_none() {
            return Ok(EnsureWatchingOutcome::NotAuthenticated);
        }

        let user_id = self.ensure_user_id().await?;
        let existing = self.fetch_single_anime_rate(user_id, anime_id).await?;

        match plan_ensure_watching(existing.as_ref().map(|e| e.status)) {
            EnsureWatchingDecision::KeepExisting(status) => {
                Ok(EnsureWatchingOutcome::AlreadyTracked(status))
            }
            EnsureWatchingDecision::CreateWatchingZero => {
                let meta_brief = self.fetch_single_anime_brief(anime_id).await.ok();
                let url = format!("{}/api/v2/user_rates", self.base_url);
                let payload = serde_json::json!({
                    "user_rate": {
                        "user_id": user_id,
                        "target_id": anime_id,
                        "target_type": "Anime",
                        "status": RateStatus::Watching.as_api_str(),
                        "episodes": 0
                    }
                });
                let body = self.send_authed(Method::POST, &url, Some(payload)).await?;
                let raw_created: RawV2UserRate = serde_json::from_str(&body)
                    .map_err(|e| CoreError::ShikimoriApi(format!("POST user_rate JSON: {e}")))?;

                let rate = UserAnimeRate {
                    rate_id: raw_created.id,
                    anime_id,
                    name: meta_brief
                        .as_ref()
                        .map(|m| m.name.clone())
                        .unwrap_or_else(|| format!("Anime #{anime_id}")),
                    russian: meta_brief.as_ref().and_then(|m| m.russian.clone()),
                    english: None,
                    status: raw_created.status,
                    episodes: raw_created.episodes,
                    total_episodes: meta_brief.as_ref().map(|m| m.episodes).unwrap_or(0),
                    score: raw_created.score,
                };
                Ok(EnsureWatchingOutcome::Added(rate))
            }
            EnsureWatchingDecision::PromoteFromPlanned => {
                let prev = existing.expect("existing rate verified for PromoteFromPlanned");
                let url = format!("{}/api/v2/user_rates/{}", self.base_url, prev.rate_id);
                let payload = serde_json::json!({
                    "user_rate": {
                        "status": RateStatus::Watching.as_api_str()
                    }
                });
                let body = self.send_authed(Method::PATCH, &url, Some(payload)).await?;
                let raw_updated: RawV2UserRate = serde_json::from_str(&body)
                    .map_err(|e| CoreError::ShikimoriApi(format!("PATCH user_rate JSON: {e}")))?;

                let rate = UserAnimeRate {
                    rate_id: raw_updated.id,
                    anime_id,
                    name: prev.name,
                    russian: prev.russian,
                    english: prev.english,
                    status: raw_updated.status,
                    episodes: raw_updated.episodes,
                    total_episodes: prev.total_episodes,
                    score: raw_updated.score,
                };
                Ok(EnsureWatchingOutcome::PromotedFromPlanned(rate))
            }
        }
    }

    /// Updates only the score (`0..=10`, where `0` clears the rating) without overwriting status or episodes.
    pub async fn set_score(&self, anime_id: u64, score: u8) -> Result<()> {
        let validated = validate_score(score)?;
        let res = async {
            let user_id = self.ensure_user_id().await?;
            if let Some(rate_id) = self.fetch_single_rate_id(user_id, anime_id).await? {
                let url = format!("{}/api/v2/user_rates/{rate_id}", self.base_url);
                let payload = build_shikimori_score_payload(validated)?;
                self.send_authed(Method::PATCH, &url, Some(payload)).await?;
            } else {
                let url = format!("{}/api/v2/user_rates", self.base_url);
                let payload = serde_json::json!({
                    "user_rate": {
                        "user_id": user_id,
                        "target_id": anime_id,
                        "target_type": "Anime",
                        "status": RateStatus::Watching.as_api_str(),
                        "score": validated
                    }
                });
                self.send_authed(Method::POST, &url, Some(payload)).await?;
            }
            Ok::<(), CoreError>(())
        }
        .await;

        match res {
            Ok(()) => {
                crate::log_info!(
                    LogCategory::Tracker,
                    "TRACKER/SCORE",
                    "Shikimori updated score anime_id={anime_id} score={validated}"
                );
                Ok(())
            }
            Err(err) => {
                crate::log_warn!(
                    LogCategory::Tracker,
                    "TRACKER/SCORE",
                    "Shikimori failed to update score anime_id={anime_id} score={validated}: {}",
                    format_error_chain(&err)
                );
                Err(err)
            }
        }
    }

    async fn fetch_single_rate_id(&self, user_id: u64, anime_id: u64) -> Result<Option<u64>> {
        let mut url = Url::parse(&format!("{}/api/v2/user_rates", self.base_url))
            .map_err(|e| CoreError::ShikimoriApi(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("user_id", &user_id.to_string())
            .append_pair("target_id", &anime_id.to_string())
            .append_pair("target_type", "Anime");

        let body = self.send_authed(Method::GET, url.as_str(), None).await?;
        let list: Vec<RawV2UserRate> = serde_json::from_str(&body)
            .map_err(|e| CoreError::ShikimoriApi(format!("single user_rate JSON: {e}")))?;
        Ok(list.into_iter().next().map(|r| r.id))
    }

    /// Automatically syncs a completed episode (with rollback protection and auto-completion).
    pub async fn sync_completed_episode(
        &self,
        anime_id: u64,
        episode_number: u32,
        total_episodes_hint: Option<u32>,
    ) -> Result<RateUpsertOutcome> {
        self.upsert_anime_rate(
            anime_id,
            None,
            Some(episode_number),
            None,
            total_episodes_hint,
            false,
        )
        .await
    }

    /// Flushes queued `pending_sync` entries from `history.json`.
    pub async fn flush_pending_sync(&self, history_store: &HistoryStore) -> usize {
        if self.load_tokens().await.ok().flatten().is_none() {
            return 0;
        }
        let pending = match history_store.list_pending_sync().await {
            Ok(list) => list,
            Err(_) => return 0,
        };
        let mut flushed = 0usize;
        for item in pending {
            let res = self
                .upsert_anime_rate(
                    item.anime_id,
                    None,
                    Some(item.episodes),
                    None,
                    item.total_episodes,
                    item.manual,
                )
                .await;
            if res.is_ok() {
                let _ = history_store
                    .remove_pending_sync(item.anime_id, item.episodes)
                    .await;
                flushed += 1;
            }
        }
        flushed
    }

    async fn fetch_single_anime_rate(
        &self,
        user_id: u64,
        anime_id: u64,
    ) -> Result<Option<UserAnimeRate>> {
        let mut url = Url::parse(&format!("{}/api/v2/user_rates", self.base_url))
            .map_err(|e| CoreError::ShikimoriApi(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("user_id", &user_id.to_string())
            .append_pair("target_id", &anime_id.to_string())
            .append_pair("target_type", "Anime");

        let body = self.send_authed(Method::GET, url.as_str(), None).await?;
        let list: Vec<RawV2UserRate> = serde_json::from_str(&body)
            .map_err(|e| CoreError::ShikimoriApi(format!("single user_rate JSON: {e}")))?;

        let Some(raw) = list.into_iter().next() else {
            return Ok(None);
        };

        let brief = self.fetch_single_anime_brief(anime_id).await.ok();
        let merged = merge_v2_rates_with_animes(&[raw], &brief.into_iter().collect::<Vec<_>>());
        Ok(merged.into_iter().next())
    }

    async fn fetch_single_anime_brief(&self, anime_id: u64) -> Result<ShikimoriAnimeBrief> {
        let url = format!("{}/api/animes/{anime_id}", self.base_url);
        let body = self.send_authed(Method::GET, &url, None).await?;
        serde_json::from_str(&body)
            .map_err(|e| CoreError::ShikimoriApi(format!("anime brief JSON: {e}")))
    }

    async fn ensure_user_id(&self) -> Result<u64> {
        if let Some(id) = self.tokens.lock().await.as_ref().and_then(|t| t.user_id) {
            return Ok(id);
        }
        let user = self.whoami().await?;
        Ok(user.id)
    }

    async fn pace_request(&self) {
        let mut guard = self.rate_limit_lock.lock().await;
        if let Some(prev) = *guard {
            let elapsed = prev.elapsed();
            if elapsed < MIN_REQUEST_INTERVAL {
                tokio::time::sleep(MIN_REQUEST_INTERVAL - elapsed).await;
            }
        }
        *guard = Some(Instant::now());
    }

    async fn post_token_form(&self, params: &[(&str, &str)]) -> Result<ShikimoriTokens> {
        self.pace_request().await;
        let url = format!("{}/oauth/token", self.base_url);
        let form_body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params.iter().copied())
            .finish();
        let resp = self
            .http
            .post(&url)
            .header(USER_AGENT, &self.user_agent)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form_body)
            .send()
            .await
            .map_err(CoreError::HttpInit)?;

        let status = resp.status();
        let body = resp.text().await.map_err(CoreError::HttpInit)?;
        if !status.is_success() {
            return Err(CoreError::ShikimoriAuth(format!(
                "HTTP {}: {}",
                status.as_u16(),
                body.trim()
            )));
        }

        let mut tokens: ShikimoriTokens = serde_json::from_str(&body)
            .map_err(|e| CoreError::ShikimoriAuth(format!("token JSON: {e}")))?;
        if tokens.created_at == 0 {
            tokens.created_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
        }
        Ok(tokens)
    }

    async fn refresh_access_token(&self) -> Result<ShikimoriTokens> {
        let _refresh_guard = self.refresh_lock.lock().await;
        if self.client_id.is_empty() || self.client_secret.is_empty() {
            return Err(CoreError::ShikimoriAuth(
                "client_id/client_secret are missing for token refresh".to_owned(),
            ));
        }

        let current = self.tokens.lock().await.clone().ok_or_else(|| {
            CoreError::ShikimoriAuth("Shikimori account is not connected".to_owned())
        })?;

        if current.refresh_token.trim().is_empty() {
            return Err(CoreError::ShikimoriAuth(
                "missing refresh_token; please sign in again".to_owned(),
            ));
        }

        let mut refreshed = self
            .post_token_form(&[
                ("grant_type", "refresh_token"),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("refresh_token", current.refresh_token.as_str()),
            ])
            .await?;

        if refreshed.user_id.is_none() {
            refreshed.user_id = current.user_id;
        }
        if refreshed.nickname.is_none() {
            refreshed.nickname = current.nickname;
        }

        self.token_store.save_atomic(&refreshed).await?;
        *self.tokens.lock().await = Some(refreshed.clone());
        Ok(refreshed)
    }

    async fn send_authed(
        &self,
        method: Method,
        url: &str,
        json_body: Option<serde_json::Value>,
    ) -> Result<String> {
        let mut refreshed_once = false;
        let mut retried_rate_limit = false;

        loop {
            let access_token = self
                .tokens
                .lock()
                .await
                .as_ref()
                .map(|t| t.access_token.clone())
                .ok_or_else(|| {
                    CoreError::ShikimoriAuth("Shikimori account is not connected".to_owned())
                })?;

            self.pace_request().await;

            let mut req = self
                .http
                .request(method.clone(), url)
                .header(USER_AGENT, &self.user_agent)
                .header(AUTHORIZATION, format!("Bearer {access_token}"));

            if let Some(ref payload) = json_body {
                let bytes = serde_json::to_vec(payload)
                    .map_err(|e| CoreError::ShikimoriApi(e.to_string()))?;
                req = req
                    .header(CONTENT_TYPE, "application/json")
                    .body(bytes);
            }

            let resp = req.send().await.map_err(CoreError::HttpInit)?;
            let status = resp.status();

            if status == StatusCode::UNAUTHORIZED && !refreshed_once {
                refreshed_once = true;
                self.refresh_access_token().await?;
                continue;
            }

            if status == StatusCode::TOO_MANY_REQUESTS && !retried_rate_limit {
                retried_rate_limit = true;
                tokio::time::sleep(Duration::from_millis(1100)).await;
                continue;
            }

            let body = resp.text().await.map_err(CoreError::HttpInit)?;
            if !status.is_success() {
                return Err(CoreError::ShikimoriApi(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    body.trim()
                )));
            }

            return Ok(body);
        }
    }
}

impl AnimeTracker for ShikimoriAccountClient {
    fn provider(&self) -> crate::config::TrackerProvider {
        crate::config::TrackerProvider::Shikimori
    }

    fn load_tokens(&self) -> BoxFuture<'_, Result<Option<ShikimoriTokens>>> {
        Box::pin(Self::load_tokens(self))
    }

    fn whoami(&self) -> BoxFuture<'_, Result<ShikimoriUser>> {
        Box::pin(Self::whoami(self))
    }

    fn logout(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(Self::logout(self))
    }

    fn fetch_list(&self, status: Option<RateStatus>) -> BoxFuture<'_, Result<Vec<UserAnimeRate>>> {
        Box::pin(Self::fetch_user_rates(self, status))
    }

    fn update_progress(
        &self,
        anime_id: u64,
        status: Option<RateStatus>,
        episodes_watched: Option<u32>,
        score: Option<u8>,
        total_episodes_hint: Option<u32>,
        manual: bool,
    ) -> BoxFuture<'_, Result<RateUpsertOutcome>> {
        Box::pin(Self::upsert_anime_rate(
            self,
            anime_id,
            status,
            episodes_watched,
            score,
            total_episodes_hint,
            manual,
        ))
    }

    fn ensure_watching(&self, anime_id: u64) -> BoxFuture<'_, Result<EnsureWatchingOutcome>> {
        Box::pin(Self::ensure_watching(self, anime_id))
    }

    fn set_score(&self, anime_id: u64, score: u8) -> BoxFuture<'_, Result<()>> {
        Box::pin(Self::set_score(self, anime_id, score))
    }

    fn flush_pending_sync<'a>(&'a self, history_store: &'a HistoryStore) -> BoxFuture<'a, usize> {
        Box::pin(Self::flush_pending_sync(self, history_store))
    }
}

/// Builds the JSON payload for `PATCH /api/v2/user_rates/{rate_id}` updating only `score`
/// (`0..=10`) without overwriting `status` or `episodes`.
pub fn build_shikimori_score_payload(score: u8) -> Result<serde_json::Value> {
    let validated = validate_score(score)?;
    Ok(serde_json::json!({
        "user_rate": {
            "score": validated
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::TEXTS_EN;

    fn temp_tokens_path(tag: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("anistream-tok-{tag}-{}-{ts}/tokens.json", std::process::id()))
    }

    #[tokio::test]
    async fn serializes_and_reloads_oauth_tokens_atomically() {
        let path = temp_tokens_path("oauth");
        let dir = path.parent().unwrap().to_path_buf();
        let store = TokenStore::with_path(path.clone());

        assert!(store.load().await.unwrap().is_none());

        let tokens = ShikimoriTokens {
            access_token: "acc-token-123".to_owned(),
            refresh_token: "ref-token-456".to_owned(),
            token_type: "Bearer".to_owned(),
            expires_in: 86_400,
            created_at: 1_700_000_123,
            user_id: Some(42),
            nickname: Some("Finikys".to_owned()),
        };

        store.save_atomic(&tokens).await.unwrap();
        let loaded = TokenStore::with_path(path).load().await.unwrap().unwrap();
        assert_eq!(loaded, tokens);

        let files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert_eq!(files, vec!["tokens.json".to_owned()]);

        store.clear().await.unwrap();
        assert!(store.load().await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_oob_oauth_authorize_url() {
        let url = build_authorize_url("https://shikimori.one", "my-client-id").unwrap();
        assert!(url.starts_with("https://shikimori.one/oauth/authorize?"));
        assert!(url.contains("client_id=my-client-id"));
        assert!(url.contains("redirect_uri=urn%3Aietf%3Awg%3Aoauth%3A2.0%3Aoob"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("scope=user_rates"));
    }

    #[test]
    fn prevents_episode_rollback_on_auto_sync_and_auto_completes_title() {
        let existing = UserAnimeRate {
            rate_id: 99,
            anime_id: 52991,
            name: "Sousou no Frieren".to_owned(),
            russian: None,
            english: Some("Frieren: Beyond Journey's End".to_owned()),
            status: RateStatus::Watching,
            episodes: 8,
            total_episodes: 12,
            score: 9,
        };

        // Rollback protection during auto-sync (rewatching episode 3 while at 8).
        let rollback_plan = plan_rate_upsert(Some(&existing), None, Some(3), None, None, false);
        assert_eq!(
            rollback_plan,
            RatePlan::SkipNoProgress {
                current_episodes: 8,
                requested_episodes: 3,
            }
        );

        // Rewatching the same episode 8 also skips redundant requests.
        let same_ep_plan = plan_rate_upsert(Some(&existing), None, Some(8), None, None, false);
        assert_eq!(
            same_ep_plan,
            RatePlan::SkipNoProgress {
                current_episodes: 8,
                requested_episodes: 8,
            }
        );

        // Manual edit allows rolling episode count backwards.
        let manual_rollback = plan_rate_upsert(Some(&existing), None, Some(3), None, None, true);
        assert_eq!(
            manual_rollback,
            RatePlan::Apply {
                status: RateStatus::Watching,
                episodes: 3,
                score: None,
            }
        );

        // Reaching total_episodes auto-transitions status to Completed.
        let complete_plan = plan_rate_upsert(Some(&existing), None, Some(12), None, None, false);
        assert_eq!(
            complete_plan,
            RatePlan::Apply {
                status: RateStatus::Completed,
                episodes: 12,
                score: None,
            }
        );

        // New 12-episode title watched straight at episode 12 -> Completed.
        let brand_new_complete = plan_rate_upsert(None, None, Some(15), Some(12), None, false);
        assert_eq!(
            brand_new_complete,
            RatePlan::Apply {
                status: RateStatus::Completed,
                episodes: 12,
                score: None,
            }
        );
    }

    #[test]
    fn merges_v2_user_rates_with_anime_metadata() {
        let rates_json = r#"[
          {"id": 1001, "target_id": 52991, "score": 10, "status": "watching", "episodes": 14},
          {"id": 1002, "target_id": 59978, "score": 0, "status": "planned", "episodes": 0}
        ]"#;
        let animes_json = r#"[
          {"id": 52991, "name": "Sousou no Frieren", "russian": "Frieren (RU)", "episodes": 28}
        ]"#;

        let raw: Vec<RawV2UserRate> = serde_json::from_str(rates_json).unwrap();
        let animes: Vec<ShikimoriAnimeBrief> = serde_json::from_str(animes_json).unwrap();
        let merged = merge_v2_rates_with_animes(&raw, &animes);

        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].rate_id, 1001);
        assert_eq!(merged[0].total_episodes, 28);
        assert_eq!(merged[0].display_title(), "Frieren (RU) / Sousou no Frieren");
        assert_eq!(merged[1].name, "Anime #59978");
        assert_eq!(merged[1].status, RateStatus::Planned);
    }

    #[test]
    fn formats_oauth_errors_and_validates_whole_episodes() {
        assert!(
            format_oauth_error("HTTP 400: {\"error\":\"invalid_grant\"}", &TEXTS_EN, false)
                .to_ascii_lowercase()
                .contains("expired")
        );
        assert!(
            format_oauth_error("HTTP 400: invalid redirect_uri", &TEXTS_EN, false)
                .contains(SHIKIMORI_OAUTH_REDIRECT_URI)
        );
        assert!(
            format_oauth_error("HTTP 401: invalid_client", &TEXTS_EN, false)
                .contains("Client ID")
        );
        // Manual edit allows reopening Completed -> Watching with episode rollback without auto-completing back.
        let completed_rate = UserAnimeRate {
            rate_id: 99,
            anime_id: 52991,
            name: "Sousou no Frieren".to_owned(),
            russian: None,
            english: None,
            status: RateStatus::Completed,
            episodes: 12,
            total_episodes: 12,
            score: 9,
        };
        let reopen_watching = plan_rate_upsert(
            Some(&completed_rate),
            Some(RateStatus::Watching),
            Some(11),
            None,
            None,
            true,
        );
        assert_eq!(
            reopen_watching,
            RatePlan::Apply {
                status: RateStatus::Watching,
                episodes: 11,
                score: None,
            }
        );

        // Even with episodes == total, manual status edits (allow_rollback = true) do not force Completed.
        let reopen_same_ep = plan_rate_upsert(
            Some(&completed_rate),
            Some(RateStatus::Watching),
            Some(12),
            None,
            None,
            true,
        );
        assert_eq!(
            reopen_same_ep,
            RatePlan::Apply {
                status: RateStatus::Watching,
                episodes: 12,
                score: None,
            }
        );

        // Manual edit clamps episode count to total_episodes.
        let clamped_manual = plan_rate_upsert(
            Some(&completed_rate),
            Some(RateStatus::Watching),
            Some(99),
            None,
            None,
            true,
        );
        assert_eq!(
            clamped_manual,
            RatePlan::Apply {
                status: RateStatus::Watching,
                episodes: 12,
                score: None,
            }
        );

        assert_eq!(whole_episode_number(Some(12.0)), Some(12));
        assert_eq!(whole_episode_number(Some(5.5)), None);
        assert_eq!(whole_episode_number(Some(0.0)), None);
    }

    #[test]
    fn normalizes_absolute_and_standard_episode_numbers_for_tracker() {
        let eighty_six_part2: Vec<u32> = (12..=23).collect();
        assert_eq!(
            normalize_episode_for_tracker(12, &eighty_six_part2, Some(12)),
            1
        );
        assert_eq!(
            normalize_episode_for_tracker(13, &eighty_six_part2, Some(12)),
            2
        );
        assert_eq!(
            normalize_episode_for_tracker(23, &eighty_six_part2, Some(12)),
            12
        );

        // Standard numbering [01]..[12] with total = 12 stays unchanged.
        let standard: Vec<u32> = (1..=12).collect();
        for ep in 1..=12 {
            assert_eq!(
                normalize_episode_for_tracker(ep, &standard, Some(12)),
                ep
            );
        }

        // Single ongoing/batched file with absolute numbering (raw_ep > total) must not trigger Completed.
        assert_eq!(
            normalize_episode_for_tracker(15, &[15], Some(12)),
            1
        );
        assert_eq!(
            normalize_episode_for_tracker(13, &(1..=24).collect::<Vec<_>>(), Some(12)),
            11
        );
        assert_eq!(
            normalize_episode_for_tracker(25, &(13..=26).collect::<Vec<_>>(), Some(12)),
            11
        );
        assert_eq!(
            normalize_episode_for_tracker(26, &(13..=26).collect::<Vec<_>>(), Some(12)),
            12
        );
        assert_eq!(
            normalize_episode_for_tracker(15, &[], Some(12)),
            1
        );
        assert_eq!(
            normalize_episode_for_tracker(15, &eighty_six_part2, None),
            15
        );
    }

    #[test]
    fn plans_ensure_watching_transitions_without_overwriting_existing_statuses() {
        assert_eq!(
            plan_ensure_watching(None),
            EnsureWatchingDecision::CreateWatchingZero
        );
        assert_eq!(
            plan_ensure_watching(Some(RateStatus::Planned)),
            EnsureWatchingDecision::PromoteFromPlanned
        );
        for protected in [
            RateStatus::Watching,
            RateStatus::Completed,
            RateStatus::OnHold,
            RateStatus::Dropped,
            RateStatus::Rewatching,
        ] {
            assert_eq!(
                plan_ensure_watching(Some(protected)),
                EnsureWatchingDecision::KeepExisting(protected)
            );
        }
    }

    #[test]
    fn builds_shikimori_score_payload_without_status_or_episodes() {
        for sc in [0u8, 1, 8, 10] {
            let payload =
                build_shikimori_score_payload(sc).expect("score in 0..=10 should be valid");
            let user_rate = payload.get("user_rate").and_then(|v| v.as_object()).unwrap();
            assert_eq!(user_rate.len(), 1);
            assert_eq!(user_rate.get("score").and_then(|v| v.as_u64()), Some(sc as u64));
        }
        assert!(matches!(
            build_shikimori_score_payload(11),
            Err(CoreError::InvalidScore(11))
        ));
    }
}
