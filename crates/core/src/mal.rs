use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use directories::ProjectDirs;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use reqwest::{Client, Method, StatusCode, Url};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::config::{AppConfig, TrackerProvider};
use crate::error::{CoreError, Result};
use crate::i18n::contains_cyrillic;
use crate::logger::{LogCategory, format_error_chain};
use crate::metadata::{
    DEFAULT_SHIKIMORI_API_URL, MalAlternativeTitles, ShikimoriAnime, build_shared_http_client,
};
use crate::shikimori::{
    EnsureWatchingDecision, EnsureWatchingOutcome, RatePlan, RateStatus, RateUpsertOutcome,
    ShikimoriTokens, ShikimoriUser, TokenStore, UserAnimeRate, plan_ensure_watching,
    plan_rate_upsert,
};
use crate::store::HistoryStore;
use crate::tracker::{AnimeTracker, BoxFuture, validate_score};

pub const DEFAULT_MAL_AUTH_BASE_URL: &str = "https://myanimelist.net";
pub const DEFAULT_MAL_API_BASE_URL: &str = "https://api.myanimelist.net/v2";
pub const MAL_API_CONFIG_URL: &str = "https://myanimelist.net/apiconfig";
pub const DEFAULT_MAL_REDIRECT_URI: &str = "http://localhost";

const MAL_TOKENS_FILE_NAME: &str = "mal_tokens.json";
const RU_TITLES_CACHE_FILE_NAME: &str = "ru_titles_cache.json";
pub const SHIKIMORI_RU_BATCH_SIZE: usize = 50;
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(200);
const PKCE_CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
static PKCE_COUNTER: AtomicU64 = AtomicU64::new(1);
static RU_CACHE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Deserialize)]
struct MalUserResponse {
    id: u64,
    name: String,
}

#[derive(Debug, Deserialize)]
struct MalListStatus {
    #[serde(default)]
    status: String,
    #[serde(default)]
    score: u8,
    #[serde(default)]
    num_episodes_watched: u32,
    #[serde(default)]
    is_rewatching: bool,
}

#[derive(Debug, Deserialize)]
struct MalListAnimeNode {
    id: u64,
    title: String,
    #[serde(default)]
    num_episodes: u32,
    #[serde(default)]
    alternative_titles: Option<MalAlternativeTitles>,
    #[serde(default)]
    my_list_status: Option<MalListStatus>,
}

#[derive(Debug, Deserialize)]
struct MalUserListItem {
    node: MalListAnimeNode,
    list_status: MalListStatus,
}

#[derive(Debug, Deserialize)]
struct MalPaging {
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MalUserListResponse {
    #[serde(default)]
    data: Vec<MalUserListItem>,
    #[serde(default)]
    paging: Option<MalPaging>,
}

/// Generates a cryptographically random (or entropy-mixed fallback) `code_verifier`
/// of length 64-128 from `[A-Za-z0-9-._~]` for OAuth2 PKCE (`plain`).
pub fn generate_pkce_verifier(len: usize) -> String {
    let target_len = len.clamp(64, 128);
    let mut raw_bytes = vec![0u8; target_len];

    let filled_os = read_os_random(&mut raw_bytes);
    if !filled_os {
        let mut seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15)
            ^ ((std::process::id() as u64) << 32)
            ^ PKCE_COUNTER.fetch_add(1, Ordering::Relaxed)
            ^ ((&raw_bytes as *const Vec<u8> as usize) as u64);
        for byte in &mut raw_bytes {
            seed = splitmix64(seed);
            *byte = (seed & 0xff) as u8;
        }
    }

    raw_bytes
        .into_iter()
        .map(|b| PKCE_CHARSET[(b as usize) % PKCE_CHARSET.len()] as char)
        .collect()
}

fn read_os_random(buf: &mut [u8]) -> bool {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom")
            && f.read_exact(buf).is_ok()
        {
            return true;
        }
    }
    let _ = buf;
    false
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Builds the MyAnimeList OAuth2 PKCE (`plain`) authorization URL.
pub fn build_mal_authorize_url(
    client_id: &str,
    code_verifier: &str,
    redirect_uri: Option<&str>,
) -> Result<String> {
    let trimmed_id = client_id.trim();
    if trimmed_id.is_empty() {
        return Err(CoreError::MalAuth(
            "mal_client_id is not configured in settings".to_owned(),
        ));
    }
    let trimmed_verifier = code_verifier.trim();
    if trimmed_verifier.len() < 43 {
        return Err(CoreError::MalAuth(
            "invalid PKCE code_verifier length".to_owned(),
        ));
    }

    let endpoint = format!("{DEFAULT_MAL_AUTH_BASE_URL}/v1/oauth2/authorize");
    let mut url = Url::parse(&endpoint).map_err(|e| CoreError::MalAuth(e.to_string()))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("response_type", "code")
            .append_pair("client_id", trimmed_id)
            .append_pair("code_challenge", trimmed_verifier)
            .append_pair("code_challenge_method", "plain");
        if let Some(redir) = redirect_uri.map(str::trim).filter(|s| !s.is_empty()) {
            pairs.append_pair("redirect_uri", redir);
        }
    }
    Ok(url.into())
}

/// Extracts the authorization code from a raw string or full redirect URL (`http://localhost/?code=...`).
pub fn extract_mal_auth_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let parsed = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Url::parse(trimmed).ok()
    } else if trimmed.starts_with('?') {
        Url::parse(&format!("http://localhost/{trimmed}")).ok()
    } else if trimmed.contains("code=") || trimmed.contains("error=") {
        Url::parse(&format!("http://{trimmed}")).ok()
    } else {
        None
    };

    if let Some(url) = parsed {
        for (k, v) in url.query_pairs() {
            if k == "code" {
                let clean = v.trim();
                return (!clean.is_empty()).then(|| clean.to_owned());
            }
        }
        return None;
    }

    Some(trimmed.to_owned())
}

/// Builds `POST /v1/oauth2/token` form parameters for exchanging `authorization_code`.
/// Includes `redirect_uri` (must match `/authorize`) and `client_secret` (only when non-empty).
pub fn build_mal_token_exchange_params<'a>(
    client_id: &'a str,
    client_secret: &'a str,
    code: &'a str,
    code_verifier: &'a str,
    redirect_uri: Option<&'a str>,
) -> Vec<(&'a str, &'a str)> {
    let mut params = vec![
        ("client_id", client_id.trim()),
        ("grant_type", "authorization_code"),
        ("code", code.trim()),
        ("code_verifier", code_verifier.trim()),
    ];
    if let Some(redir) = redirect_uri.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("redirect_uri", redir));
    }
    let clean_secret = client_secret.trim();
    if !clean_secret.is_empty() {
        params.push(("client_secret", clean_secret));
    }
    params
}

/// Maps MyAnimeList API v2 list statuses (`plan_to_watch`, ...) to/from `RateStatus`.
pub fn mal_status_to_rate_status(raw: &str, is_rewatching: bool) -> RateStatus {
    if is_rewatching && raw.trim().eq_ignore_ascii_case("watching") {
        return RateStatus::Rewatching;
    }
    match raw.trim().to_ascii_lowercase().as_str() {
        "watching" => RateStatus::Watching,
        "plan_to_watch" | "planned" => RateStatus::Planned,
        "completed" => RateStatus::Completed,
        "on_hold" => RateStatus::OnHold,
        "dropped" => RateStatus::Dropped,
        _ => RateStatus::Watching,
    }
}

pub fn rate_status_to_mal_str(status: RateStatus) -> &'static str {
    match status {
        RateStatus::Watching | RateStatus::Rewatching => "watching",
        RateStatus::Planned => "plan_to_watch",
        RateStatus::Completed => "completed",
        RateStatus::OnHold => "on_hold",
        RateStatus::Dropped => "dropped",
    }
}

fn extract_cyrillic_synonym(alt: Option<&MalAlternativeTitles>) -> Option<String> {
    alt?.synonyms
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty() && contains_cyrillic(s))
        .map(str::to_owned)
}

/// Parses `GET /users/@me/animelist` JSON into a normalized `UserAnimeRate` list.
pub fn parse_mal_animelist_json(json: &str) -> Result<(Vec<UserAnimeRate>, Option<String>)> {
    let parsed: MalUserListResponse = serde_json::from_str(json)
        .map_err(|e| CoreError::MalApi(format!("animelist JSON: {e}")))?;

    let items = parsed
        .data
        .into_iter()
        .map(|row| {
            let russian = extract_cyrillic_synonym(row.node.alternative_titles.as_ref());
            let english = row
                .node
                .alternative_titles
                .as_ref()
                .map(|a| a.en.trim().to_owned())
                .filter(|s| !s.is_empty());
            UserAnimeRate {
                rate_id: row.node.id,
                anime_id: row.node.id,
                name: row.node.title,
                russian,
                english,
                status: mal_status_to_rate_status(
                    &row.list_status.status,
                    row.list_status.is_rewatching,
                ),
                episodes: row.list_status.num_episodes_watched,
                total_episodes: row.node.num_episodes,
                score: row.list_status.score,
            }
        })
        .collect();

    let next_url = parsed
        .paging
        .and_then(|p| p.next)
        .filter(|s| !s.trim().is_empty());
    Ok((items, next_url))
}

/// Async MyAnimeList API v2 account client (OAuth2 PKCE `plain`, 401 refresh, lists & progress).
pub struct MalAccountClient {
    http: Client,
    auth_base_url: String,
    api_base_url: String,
    client_id: String,
    client_secret: String,
    token_store: TokenStore,
    tokens: Mutex<Option<ShikimoriTokens>>,
    pending_verifier: Mutex<Option<String>>,
    pending_redirect_uri: Mutex<Option<String>>,
    refresh_lock: Mutex<()>,
    rate_limit_lock: Mutex<Option<Instant>>,
}

impl MalAccountClient {
    pub fn from_config(config: &AppConfig) -> Result<Self> {
        let http = build_shared_http_client(Duration::from_secs(12), Duration::from_secs(5))?;
        Ok(Self::from_config_with_client(http, config))
    }

    pub fn from_config_with_client(http: Client, config: &AppConfig) -> Self {
        Self::with_client_and_store(
            http,
            DEFAULT_MAL_AUTH_BASE_URL,
            DEFAULT_MAL_API_BASE_URL,
            config.resolved_mal_client_id().unwrap_or(""),
            config.resolved_mal_client_secret().unwrap_or(""),
            TokenStore::open_for(MAL_TOKENS_FILE_NAME),
        )
    }

    pub fn with_client_and_store(
        http: Client,
        auth_base_url: impl Into<String>,
        api_base_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        token_store: TokenStore,
    ) -> Self {
        Self {
            http,
            auth_base_url: auth_base_url.into().trim_end_matches('/').to_owned(),
            api_base_url: api_base_url.into().trim_end_matches('/').to_owned(),
            client_id: client_id.into().trim().to_owned(),
            client_secret: client_secret.into().trim().to_owned(),
            token_store,
            tokens: Mutex::new(None),
            pending_verifier: Mutex::new(None),
            pending_redirect_uri: Mutex::new(None),
            refresh_lock: Mutex::new(()),
            rate_limit_lock: Mutex::new(None),
        }
    }

    /// Generates a new PKCE `code_verifier`, stores it in memory, and returns `(verifier, authorize_url)`.
    pub async fn begin_authorize(&self, redirect_uri: Option<&str>) -> Result<(String, String)> {
        let verifier = generate_pkce_verifier(96);
        let clean_redirect = redirect_uri
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let url = build_mal_authorize_url(&self.client_id, &verifier, clean_redirect.as_deref())?;
        *self.pending_verifier.lock().await = Some(verifier.clone());
        *self.pending_redirect_uri.lock().await = clean_redirect;
        Ok((verifier, url))
    }

    pub async fn load_tokens(&self) -> Result<Option<ShikimoriTokens>> {
        let loaded = self.token_store.load().await?;
        *self.tokens.lock().await = loaded.clone();
        Ok(loaded)
    }

    /// Exchanges an auth code (or full redirect URL) + PKCE `code_verifier` for tokens and saves `mal_tokens.json`.
    pub async fn exchange_code(
        &self,
        raw_code_or_url: &str,
        code_verifier_override: Option<&str>,
        redirect_uri_override: Option<&str>,
    ) -> Result<ShikimoriTokens> {
        let clean_code = extract_mal_auth_code(raw_code_or_url).ok_or_else(|| {
            CoreError::MalAuth(
                "enter the MyAnimeList authorization code or full redirect URL (http://localhost/?code=...)"
                    .to_owned(),
            )
        })?;
        if self.client_id.is_empty() {
            return Err(CoreError::MalAuth(
                "mal_client_id is not configured in settings".to_owned(),
            ));
        }

        let stored_verifier = self.pending_verifier.lock().await.clone();
        let verifier = code_verifier_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or(stored_verifier)
            .ok_or_else(|| {
                CoreError::MalAuth(
                    "missing PKCE code_verifier — click GET AUTH CODE first".to_owned(),
                )
            })?;

        let stored_redirect = self.pending_redirect_uri.lock().await.clone();
        let redirect_uri = redirect_uri_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or(stored_redirect);

        let params = build_mal_token_exchange_params(
            &self.client_id,
            &self.client_secret,
            &clean_code,
            &verifier,
            redirect_uri.as_deref(),
        );

        let mut tokens = self.post_token_form(&params).await?;
        *self.tokens.lock().await = Some(tokens.clone());

        let user = self.whoami().await?;
        tokens.user_id = Some(user.id);
        tokens.nickname = Some(user.nickname);

        self.token_store.save_atomic(&tokens).await?;
        *self.tokens.lock().await = Some(tokens.clone());
        Ok(tokens)
    }

    /// Fetches current user profile (`GET /users/@me`).
    pub async fn whoami(&self) -> Result<ShikimoriUser> {
        let url = format!("{}/users/@me", self.api_base_url);
        let body = self.send_authed(Method::GET, &url, None).await?;
        let user: MalUserResponse = serde_json::from_str(&body)
            .map_err(|e| CoreError::MalApi(format!("users/@me JSON: {e}")))?;

        let mapped = ShikimoriUser {
            id: user.id,
            nickname: user.name,
        };

        let mut guard = self.tokens.lock().await;
        if let Some(ref mut tok) = *guard {
            let changed = tok.user_id != Some(mapped.id)
                || tok.nickname.as_deref() != Some(mapped.nickname.as_str());
            if changed {
                tok.user_id = Some(mapped.id);
                tok.nickname = Some(mapped.nickname.clone());
                let _ = self.token_store.save_atomic(tok).await;
            }
        }

        Ok(mapped)
    }

    pub async fn logout(&self) -> Result<()> {
        *self.tokens.lock().await = None;
        *self.pending_verifier.lock().await = None;
        *self.pending_redirect_uri.lock().await = None;
        self.token_store.clear().await
    }

    /// Fetches user's anime list (`GET /users/@me/animelist`).
    pub async fn fetch_user_rates(
        &self,
        status: Option<RateStatus>,
    ) -> Result<Vec<UserAnimeRate>> {
        let mut url = Url::parse(&format!("{}/users/@me/animelist", self.api_base_url))
            .map_err(|e| CoreError::MalApi(e.to_string()))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs
                .append_pair("fields", "list_status,num_episodes,alternative_titles")
                .append_pair("limit", "100");
            if let Some(st) = status {
                pairs.append_pair("status", rate_status_to_mal_str(st));
            }
        }

        let mut next_url: Option<String> = Some(url.into());
        let mut all = Vec::new();
        let mut pages = 0usize;

        while let Some(page_url) = next_url {
            let body = self.send_authed(Method::GET, &page_url, None).await?;
            let (mut chunk, following) = parse_mal_animelist_json(&body)?;
            if status == Some(RateStatus::Rewatching) {
                chunk.retain(|item| item.status == RateStatus::Rewatching);
            }
            all.extend(chunk);
            pages += 1;
            if pages >= 10 {
                break;
            }
            next_url = following;
        }

        all.sort_by_key(UserAnimeRate::display_title);
        Ok(all)
    }

    /// Updates title list status/episodes (`PATCH /anime/{anime_id}/my_list_status`) with optional rollback protection.
    pub async fn upsert_anime_rate(
        &self,
        anime_id: u64,
        status: Option<RateStatus>,
        episodes_watched: Option<u32>,
        score: Option<u8>,
        total_episodes_hint: Option<u32>,
        allow_rollback: bool,
    ) -> Result<RateUpsertOutcome> {
        let details = self.fetch_single_anime(anime_id).await.ok();
        let existing = details.as_ref().and_then(|d| {
            let ls = d.my_list_status.as_ref()?;
            Some(UserAnimeRate {
                rate_id: d.id,
                anime_id: d.id,
                name: d.title.clone(),
                russian: extract_cyrillic_synonym(d.alternative_titles.as_ref()),
                english: d
                    .alternative_titles
                    .as_ref()
                    .map(|a| a.en.trim().to_owned())
                    .filter(|s| !s.is_empty()),
                status: mal_status_to_rate_status(&ls.status, ls.is_rewatching),
                episodes: ls.num_episodes_watched,
                total_episodes: d.num_episodes,
                score: ls.score,
            })
        });

        let resolved_total = details
            .as_ref()
            .map(|d| d.num_episodes)
            .filter(|&t| t > 0)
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

        let patch_url = format!("{}/anime/{anime_id}/my_list_status", self.api_base_url);
        let ep_str = final_episodes.to_string();
        let score_str = final_score.map(|s| s.min(10).to_string());
        let mut form_pairs: Vec<(&str, &str)> = vec![
            ("status", rate_status_to_mal_str(final_status)),
            ("num_watched_episodes", ep_str.as_str()),
        ];
        if final_status == RateStatus::Rewatching {
            form_pairs.push(("is_rewatching", "true"));
        }
        if let Some(ref sc) = score_str {
            form_pairs.push(("score", sc.as_str()));
        }

        let body = self
            .send_authed(Method::PATCH, &patch_url, Some(&form_pairs))
            .await?;
        let updated_status: MalListStatus = serde_json::from_str(&body)
            .map_err(|e| CoreError::MalApi(format!("PATCH my_list_status JSON: {e}")))?;

        let result_rate = UserAnimeRate {
            rate_id: anime_id,
            anime_id,
            name: details
                .as_ref()
                .map(|d| d.title.clone())
                .or_else(|| existing.as_ref().map(|e| e.name.clone()))
                .unwrap_or_else(|| format!("Anime #{anime_id}")),
            russian: details
                .as_ref()
                .and_then(|d| extract_cyrillic_synonym(d.alternative_titles.as_ref()))
                .or_else(|| existing.as_ref().and_then(|e| e.russian.clone())),
            english: details
                .as_ref()
                .and_then(|d| d.alternative_titles.as_ref())
                .map(|a| a.en.trim().to_owned())
                .filter(|s| !s.is_empty()),
            status: mal_status_to_rate_status(&updated_status.status, updated_status.is_rewatching),
            episodes: updated_status.num_episodes_watched,
            total_episodes: resolved_total.unwrap_or(0),
            score: updated_status.score,
        };

        Ok(RateUpsertOutcome::Upserted(result_rate))
    }

    /// Automatically sets a title to `Watching` on playback start if missing or `plan_to_watch`.
    /// Existing `watching`, `completed`, `on_hold`, `dropped`, or `rewatching` entries remain untouched.
    pub async fn ensure_watching(&self, anime_id: u64) -> Result<EnsureWatchingOutcome> {
        if self.load_tokens().await.ok().flatten().is_none() {
            return Ok(EnsureWatchingOutcome::NotAuthenticated);
        }

        let details = self.fetch_single_anime(anime_id).await?;
        let existing_status = details
            .my_list_status
            .as_ref()
            .map(|ls| mal_status_to_rate_status(&ls.status, ls.is_rewatching));

        let decision = plan_ensure_watching(existing_status);
        let patch_pairs: Vec<(&str, &str)> = match decision {
            EnsureWatchingDecision::KeepExisting(status) => {
                return Ok(EnsureWatchingOutcome::AlreadyTracked(status));
            }
            EnsureWatchingDecision::CreateWatchingZero => {
                vec![("status", "watching"), ("num_watched_episodes", "0")]
            }
            EnsureWatchingDecision::PromoteFromPlanned => {
                vec![("status", "watching")]
            }
        };

        let patch_url = format!("{}/anime/{anime_id}/my_list_status", self.api_base_url);
        let body = self
            .send_authed(Method::PATCH, &patch_url, Some(&patch_pairs))
            .await?;
        let updated_status: MalListStatus = serde_json::from_str(&body)
            .map_err(|e| CoreError::MalApi(format!("PATCH my_list_status JSON: {e}")))?;

        let rate = UserAnimeRate {
            rate_id: anime_id,
            anime_id,
            name: details.title,
            russian: extract_cyrillic_synonym(details.alternative_titles.as_ref()),
            english: details
                .alternative_titles
                .as_ref()
                .map(|a| a.en.trim().to_owned())
                .filter(|s| !s.is_empty()),
            status: mal_status_to_rate_status(&updated_status.status, updated_status.is_rewatching),
            episodes: updated_status.num_episodes_watched,
            total_episodes: details.num_episodes,
            score: updated_status.score,
        };

        Ok(match decision {
            EnsureWatchingDecision::CreateWatchingZero => EnsureWatchingOutcome::Added(rate),
            EnsureWatchingDecision::PromoteFromPlanned => {
                EnsureWatchingOutcome::PromotedFromPlanned(rate)
            }
            EnsureWatchingDecision::KeepExisting(status) => {
                EnsureWatchingOutcome::AlreadyTracked(status)
            }
        })
    }

    /// Updates only the score (`0..=10`, where `0` clears the rating) without touching status or episodes.
    pub async fn set_score(&self, anime_id: u64, score: u8) -> Result<()> {
        let validated = validate_score(score)?;
        let form = build_mal_score_form(validated)?;
        let form_pairs: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let patch_url = format!("{}/anime/{anime_id}/my_list_status", self.api_base_url);

        match self
            .send_authed(Method::PATCH, &patch_url, Some(&form_pairs))
            .await
        {
            Ok(_) => {
                crate::log_info!(
                    LogCategory::Tracker,
                    "TRACKER/SCORE",
                    "MAL updated score anime_id={anime_id} score={validated}"
                );
                Ok(())
            }
            Err(err) => {
                crate::log_warn!(
                    LogCategory::Tracker,
                    "TRACKER/SCORE",
                    "MAL failed to update score anime_id={anime_id} score={validated}: {}",
                    format_error_chain(&err)
                );
                Err(err)
            }
        }
    }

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

    async fn fetch_single_anime(&self, anime_id: u64) -> Result<MalListAnimeNode> {
        let mut url = Url::parse(&format!("{}/anime/{anime_id}", self.api_base_url))
            .map_err(|e| CoreError::MalApi(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("fields", "id,title,num_episodes,alternative_titles,my_list_status");
        let body = self.send_authed(Method::GET, url.as_str(), None).await?;
        serde_json::from_str(&body)
            .map_err(|e| CoreError::MalApi(format!("anime node JSON: {e}")))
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
        let url = format!("{}/v1/oauth2/token", self.auth_base_url);
        let form_body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params.iter().copied())
            .finish();

        let resp = self
            .http
            .post(&url)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form_body)
            .send()
            .await
            .map_err(CoreError::HttpInit)?;

        let status = resp.status();
        let body = resp.text().await.map_err(CoreError::HttpInit)?;
        if !status.is_success() {
            return Err(CoreError::MalAuth(format!(
                "HTTP {}: {}",
                status.as_u16(),
                body.trim()
            )));
        }

        let mut tokens: ShikimoriTokens = serde_json::from_str(&body)
            .map_err(|e| CoreError::MalAuth(format!("token JSON: {e}")))?;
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
        if self.client_id.is_empty() {
            return Err(CoreError::MalAuth(
                "mal_client_id is missing for token refresh".to_owned(),
            ));
        }

        let current = self.tokens.lock().await.clone().ok_or_else(|| {
            CoreError::MalAuth("MyAnimeList account is not connected".to_owned())
        })?;

        if current.refresh_token.trim().is_empty() {
            return Err(CoreError::MalAuth(
                "missing refresh_token; please sign in again".to_owned(),
            ));
        }

        let mut params = vec![
            ("grant_type", "refresh_token"),
            ("client_id", self.client_id.as_str()),
            ("refresh_token", current.refresh_token.as_str()),
        ];
        if !self.client_secret.is_empty() {
            params.push(("client_secret", self.client_secret.as_str()));
        }

        let mut refreshed = self.post_token_form(&params).await?;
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
        form_params: Option<&[(&str, &str)]>,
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
                .ok_or_else(|| CoreError::MalAuth("MyAnimeList account is not connected".to_owned()))?;

            self.pace_request().await;

            let mut req = self
                .http
                .request(method.clone(), url)
                .header(AUTHORIZATION, format!("Bearer {access_token}"));

            if let Some(params) = form_params {
                let form_body = url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(params.iter().copied())
                    .finish();
                req = req
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(form_body);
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
                return Err(CoreError::MalApi(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    body.trim()
                )));
            }

            return Ok(body);
        }
    }
}

impl AnimeTracker for MalAccountClient {
    fn provider(&self) -> TrackerProvider {
        TrackerProvider::MyAnimeList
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

/// Builds the form-encoded payload for `PATCH /v2/anime/{anime_id}/my_list_status` updating
/// only `score` (`0..=10`) without overwriting `status` or `num_watched_episodes`.
pub fn build_mal_score_form(score: u8) -> Result<Vec<(&'static str, String)>> {
    let validated = validate_score(score)?;
    Ok(vec![("score", validated.to_string())])
}

/// Deduplicates `ids` preserving first-seen order and splits them into batches of at most `chunk_size`.
pub fn chunk_anime_ids_for_batch(ids: &[u64], chunk_size: usize) -> Vec<Vec<u64>> {
    let step = chunk_size.max(1);
    let mut seen = HashSet::with_capacity(ids.len());
    let mut unique = Vec::with_capacity(ids.len());
    for &id in ids {
        if id > 0 && seen.insert(id) {
            unique.push(id);
        }
    }
    unique.chunks(step).map(<[u64]>::to_vec).collect()
}

/// Parses `(anime_id, russian)` pairs from Shikimori `GET /api/animes?ids=...&limit=...` JSON.
pub fn parse_shikimori_russian_batch_json(json: &str) -> Result<Vec<(u64, String)>> {
    let items: Vec<ShikimoriAnime> = serde_json::from_str(json)
        .map_err(|e| CoreError::ShikimoriApi(format!("animes batch JSON: {e}")))?;
    let pairs = items
        .into_iter()
        .filter_map(|item| {
            let ru = item.russian?.trim().to_owned();
            (!ru.is_empty()).then_some((item.id, ru))
        })
        .collect();
    Ok(pairs)
}

/// Fetches localized Russian titles for a batch of MAL/Shikimori IDs via `GET /api/animes?ids=...&limit=...`.
pub async fn fetch_shikimori_russian_titles_batch(
    http: &Client,
    api_base: &str,
    ids: &[u64],
) -> Result<Vec<(u64, String)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let base = api_base.trim().trim_end_matches('/');
    let endpoint = if base.is_empty() {
        DEFAULT_SHIKIMORI_API_URL
    } else {
        base
    };
    let ids_csv = ids
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let limit_str = ids.len().to_string();

    let mut url = Url::parse(endpoint).map_err(|e| CoreError::ShikimoriApi(e.to_string()))?;
    url.query_pairs_mut()
        .append_pair("ids", &ids_csv)
        .append_pair("limit", &limit_str);

    let user_agent = format!("anistream/{}", env!("CARGO_PKG_VERSION"));
    let resp = http
        .get(url)
        .header(USER_AGENT, user_agent)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(CoreError::HttpInit)?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let snippet = crate::logger::snippet_for_log(&body, 180);
        return Err(CoreError::ShikimoriApi(format!(
            "HTTP {} {} on /api/animes?ids=...: {snippet}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        )));
    }

    let body = resp.text().await.map_err(CoreError::HttpInit)?;
    parse_shikimori_russian_batch_json(&body)
}

/// Persistent local cache mapping numeric MAL/Shikimori `anime_id` to its Russian title.
#[derive(Debug, Clone)]
pub struct RussianTitleCache {
    path: PathBuf,
    entries: BTreeMap<u64, String>,
}

impl Default for RussianTitleCache {
    fn default() -> Self {
        Self {
            path: Self::default_path(),
            entries: BTreeMap::new(),
        }
    }
}

impl RussianTitleCache {
    pub fn default_path() -> PathBuf {
        if let Some(proj) = ProjectDirs::from("io", "anistream", "anistream") {
            return proj.data_local_dir().join(RU_TITLES_CACHE_FILE_NAME);
        }
        std::env::temp_dir()
            .join("anistream")
            .join(RU_TITLES_CACHE_FILE_NAME)
    }

    pub async fn load_default() -> Self {
        Self::load_at(Self::default_path()).await
    }

    pub async fn load_at(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = match tokio::fs::read_to_string(&path).await {
            Ok(raw) => serde_json::from_str::<BTreeMap<u64, String>>(&raw).unwrap_or_default(),
            Err(err) if err.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(_) => BTreeMap::new(),
        };
        Self { path, entries }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn entries_map(&self) -> &BTreeMap<u64, String> {
        &self.entries
    }

    pub fn get(&self, anime_id: u64) -> Option<&str> {
        self.entries.get(&anime_id).map(String::as_str)
    }

    pub fn insert(&mut self, anime_id: u64, title: String) -> bool {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.entries.get(&anime_id).map(String::as_str) == Some(trimmed) {
            return false;
        }
        self.entries.insert(anime_id, trimmed.to_owned());
        true
    }

    pub async fn save_atomic(&self) -> Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(CoreError::Io)?;
        }
        let payload = serde_json::to_string_pretty(&self.entries)
            .map_err(|e| CoreError::ConfigToml(format!("serialize ru cache JSON: {e}")))?;
        let seq = RU_CACHE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".{RU_TITLES_CACHE_FILE_NAME}.{}.{seq}.tmp",
            std::process::id()
        );
        let tmp_path = self
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(tmp_name);
        let mut file = tokio::fs::File::create(&tmp_path)
            .await
            .map_err(CoreError::Io)?;
        file.write_all(payload.as_bytes())
            .await
            .map_err(CoreError::Io)?;
        file.sync_all().await.map_err(CoreError::Io)?;
        drop(file);
        if let Err(err) = tokio::fs::rename(&tmp_path, &self.path).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(CoreError::Io(err));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_pkce_url_with_plain_method_and_valid_verifier() {
        let verifier = generate_pkce_verifier(96);
        assert_eq!(verifier.len(), 96);
        assert!(verifier.bytes().all(|b| PKCE_CHARSET.contains(&b)));

        let url =
            build_mal_authorize_url("mal-cid-123", &verifier, Some("http://localhost")).unwrap();
        assert!(url.starts_with("https://myanimelist.net/v1/oauth2/authorize?"));
        let parsed = Url::parse(&url).unwrap();
        let params: std::collections::HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(params.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(params.get("client_id").map(String::as_str), Some("mal-cid-123"));
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some(verifier.as_str())
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("plain")
        );
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some("http://localhost")
        );
    }

    #[test]
    fn extracts_auth_code_from_raw_string_and_redirect_url() {
        assert_eq!(extract_mal_auth_code("  raw-code-xyz  ").as_deref(), Some("raw-code-xyz"));
        assert_eq!(
            extract_mal_auth_code("http://localhost/?code=abc&state=1").as_deref(),
            Some("abc")
        );
        assert_eq!(
            extract_mal_auth_code("http://localhost:8080/cb?state=1&code=def456").as_deref(),
            Some("def456")
        );
        assert_eq!(
            extract_mal_auth_code("http://localhost/?error=access_denied"),
            None
        );
        assert_eq!(extract_mal_auth_code("   "), None);
    }

    #[test]
    fn maps_plan_to_watch_and_parses_mal_animelist_json() {
        assert_eq!(mal_status_to_rate_status("plan_to_watch", false), RateStatus::Planned);
        assert_eq!(rate_status_to_mal_str(RateStatus::Planned), "plan_to_watch");
        assert_eq!(mal_status_to_rate_status("watching", true), RateStatus::Rewatching);

        let json = r#"{
          "data": [
            {
              "node": {
                "id": 52991,
                "title": "Sousou no Frieren",
                "num_episodes": 28,
                "alternative_titles": {
                  "synonyms": [],
                  "en": "Frieren: Beyond Journey's End",
                  "ja": "葬送のフリーレン"
                }
              },
              "list_status": {
                "status": "plan_to_watch",
                "score": 0,
                "num_episodes_watched": 0,
                "is_rewatching": false
              }
            }
          ],
          "paging": {}
        }"#;

        let (rates, next) = parse_mal_animelist_json(json).unwrap();
        assert!(next.is_none());
        assert_eq!(rates.len(), 1);
        assert_eq!(rates[0].anime_id, 52991);
        assert_eq!(rates[0].status, RateStatus::Planned);
        assert_eq!(rates[0].total_episodes, 28);
        assert_eq!(
            rates[0].display_title(),
            "Sousou no Frieren / Frieren: Beyond Journey's End"
        );
    }

    #[test]
    fn builds_token_exchange_form_with_redirect_uri_and_optional_secret() {
        let params_no_secret = build_mal_token_exchange_params(
            "cid-1",
            "",
            "auth-code",
            "verifier-123",
            Some(DEFAULT_MAL_REDIRECT_URI),
        );
        assert!(params_no_secret.contains(&("redirect_uri", "http://localhost")));
        assert!(!params_no_secret.iter().any(|(k, _)| *k == "client_secret"));

        let params_with_secret = build_mal_token_exchange_params(
            "cid-1",
            "sec-2",
            "auth-code",
            "verifier-123",
            Some(DEFAULT_MAL_REDIRECT_URI),
        );
        assert!(params_with_secret.contains(&("redirect_uri", "http://localhost")));
        assert!(params_with_secret.contains(&("client_secret", "sec-2")));
    }

    #[tokio::test]
    async fn batches_ids_by_50_caches_ru_titles_and_selects_display_language() {
        let mut raw_ids: Vec<u64> = (1..=120).collect();
        // Inject duplicates and zero ID that should be filtered out.
        raw_ids.push(5);
        raw_ids.push(0);
        let batches = chunk_anime_ids_for_batch(&raw_ids, SHIKIMORI_RU_BATCH_SIZE);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 50);
        assert_eq!(batches[1].len(), 50);
        assert_eq!(batches[2].len(), 20);
        assert_eq!(batches[0][0], 1);
        assert_eq!(batches[2][19], 120);

        let dir = std::env::temp_dir().join(format!("anistream-ru-cache-{}", std::process::id()));
        let path = dir.join(RU_TITLES_CACHE_FILE_NAME);
        let mut cache = RussianTitleCache::load_at(&path).await;
        assert!(cache.get(52991).is_none());
        assert!(cache.insert(52991, "Frieren RU".to_owned()));
        cache.save_atomic().await.unwrap();

        let reloaded = RussianTitleCache::load_at(&path).await;
        assert_eq!(reloaded.get(52991), Some("Frieren RU"));
        let _ = std::fs::remove_dir_all(&dir);

        let batch_json = r#"[
          {"id": 52991, "name": "Sousou no Frieren", "russian": "Title RU"},
          {"id": 59978, "name": "Sousou no Frieren 2", "russian": "  "}
        ]"#;
        let parsed_batch = parse_shikimori_russian_batch_json(batch_json).unwrap();
        assert_eq!(parsed_batch, vec![(52991, "Title RU".to_owned())]);

        let rate_no_ru = UserAnimeRate {
            rate_id: 52991,
            anime_id: 52991,
            name: "Sousou no Frieren".to_owned(),
            russian: None,
            english: Some("Frieren: Beyond Journey's End".to_owned()),
            status: RateStatus::Watching,
            episodes: 5,
            total_episodes: 28,
            score: 9,
        };
        assert_eq!(
            rate_no_ru.localized_title(crate::config::AppLanguage::En),
            "Frieren: Beyond Journey's End"
        );
        // Falls back to base romaji title when Russian title is still missing/loading.
        assert_eq!(
            rate_no_ru.localized_title(crate::config::AppLanguage::Ru),
            "Sousou no Frieren"
        );

        let mut rate_with_ru = rate_no_ru.clone();
        rate_with_ru.russian = Some("Frieren RU".to_owned());
        assert_eq!(
            rate_with_ru.localized_title(crate::config::AppLanguage::Ru),
            "Frieren RU"
        );
        assert_eq!(
            rate_with_ru.localized_title(crate::config::AppLanguage::En),
            "Frieren: Beyond Journey's End"
        );
    }

    #[test]
    fn builds_mal_score_form_without_overwriting_status_or_episodes() {
        for sc in 0u8..=10 {
            let pairs = build_mal_score_form(sc).expect("score in 0..=10 should be valid");
            assert_eq!(pairs, vec![("score", sc.to_string())]);
            assert!(!pairs.iter().any(|(k, _)| *k == "status" || *k == "num_watched_episodes"));
        }
        assert!(matches!(build_mal_score_form(11), Err(CoreError::InvalidScore(11))));
    }
}
