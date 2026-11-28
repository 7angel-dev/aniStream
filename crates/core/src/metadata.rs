use std::time::Duration;

use reqwest::Client;
use reqwest::header::AUTHORIZATION;
use serde::Deserialize;

use crate::config::{AppConfig, TrackerProvider};
use crate::error::{CoreError, Result};
use crate::i18n::{
    RU_GENERIC_TITLE_WORDS, RU_MOVIE_MARKER, RU_ORDINAL_SUFFIXES, RU_PART_WORD,
    RU_QUERY_MODIFIER_TOKENS, RU_SEASON_WORD, RU_TV_PREFIXES,
};

pub const DEFAULT_SHIKIMORI_API_URL: &str = "https://shikimori.one/api/animes";
pub const DEFAULT_MAL_ANIME_API_URL: &str = "https://api.myanimelist.net/v2/anime";
const DEFAULT_LIMIT: usize = 8;
const MAX_SEARCH_QUERIES: usize = 3;
const SHIKIMORI_ENRICH_TIMEOUT: Duration = Duration::from_secs(3);

const QUERY_MODIFIER_TOKENS: &[&str] = &[
    "rus",
    "ru",
    "eng",
    "en",
    "jpn",
    "jap",
    "sub",
    "subs",
    "dub",
    "bdrip",
    "webrip",
    "web-dl",
    "1080p",
    "720p",
    "480p",
    "hevc",
    "avc",
    "x264",
    "x265",
    "10bit",
];

const GENERIC_CAPITALIZED_WORDS: &[&str] = &[];

/// Anime candidate returned by the Shikimori API.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ShikimoriAnime {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub russian: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub score: Option<String>,
    #[serde(default)]
    pub episodes: u32,
}

/// Anime candidate returned by the MyAnimeList API v2 (`/v2/anime`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MalAnimeNode {
    pub id: u64,
    pub title: String,
    #[serde(default)]
    pub alternative_titles: Option<MalAlternativeTitles>,
    #[serde(default)]
    pub num_episodes: u32,
    #[serde(default)]
    pub media_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct MalAlternativeTitles {
    #[serde(default)]
    pub synonyms: Vec<String>,
    #[serde(default)]
    pub en: String,
    #[serde(default)]
    pub ja: String,
}

#[derive(Debug, Deserialize)]
struct MalAnimeSearchResponse {
    #[serde(default)]
    data: Vec<MalAnimeSearchItem>,
}

#[derive(Debug, Deserialize)]
struct MalAnimeSearchItem {
    node: MalAnimeNode,
}

/// Resolved search titles from Shikimori or MyAnimeList.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTitles {
    pub sanitized_query: String,
    pub anime_id: Option<u64>,
    pub total_episodes: Option<u32>,
    pub target_season: Option<u32>,
    pub romaji: Option<String>,
    pub russian: Option<String>,
    pub english: Option<String>,
    pub provider: TrackerProvider,
    pub queries: Vec<String>,
}

impl ResolvedTitles {
    /// Returns optional single-word fallback keywords extracted from multi-word titles that were
    /// omitted from primary [`Self::queries`] so trackers are only queried with them if primary
    /// queries return zero relevant torrents.
    pub fn fallback_queries(&self) -> Vec<String> {
        let mut raw = Vec::new();
        for src in self
            .russian
            .as_deref()
            .into_iter()
            .chain(std::iter::once(self.sanitized_query.as_str()))
        {
            if src.split_whitespace().count() >= 2 {
                for kw in extract_short_russian_variants(src) {
                    if kw.split_whitespace().count() == 1 {
                        raw.push(kw);
                    }
                }
            }
        }
        deduplicate_queries(&raw)
            .into_iter()
            .filter(|kw| !self.queries.iter().any(|q| q.eq_ignore_ascii_case(kw)))
            .collect()
    }
}

/// Lightweight Shikimori public API client for resolving romaji and Russian titles.
#[derive(Debug, Clone)]
pub struct ShikimoriClient {
    http: Client,
    api_url: String,
}

/// Builds a reusable HTTP client with connection pooling, system proxy, and `User-Agent`.
pub fn build_shared_http_client(timeout: Duration, connect_timeout: Duration) -> Result<Client> {
    build_shared_http_client_with_proxy(timeout, connect_timeout, None)
}

/// Builds a reusable HTTP client with an optional HTTP/SOCKS5 proxy
/// (falls back to OS system proxy settings when `proxy_url` is empty/`None`).
pub fn build_shared_http_client_with_proxy(
    timeout: Duration,
    connect_timeout: Duration,
    proxy_url: Option<&str>,
) -> Result<Client> {
    let user_agent = format!("anistream/{}", env!("CARGO_PKG_VERSION"));
    let mut builder = Client::builder()
        .user_agent(user_agent)
        .timeout(timeout)
        .connect_timeout(connect_timeout)
        .pool_max_idle_per_host(8);

    if let Some(raw_proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let proxy = reqwest::Proxy::all(raw_proxy).map_err(CoreError::HttpInit)?;
        builder = builder.proxy(proxy);
    }

    builder.build().map_err(CoreError::HttpInit)
}

impl ShikimoriClient {
    pub fn with_defaults() -> Result<Self> {
        Self::new(DEFAULT_SHIKIMORI_API_URL, Duration::from_secs(5))
    }

    pub fn new(api_url: impl Into<String>, timeout: Duration) -> Result<Self> {
        let http = build_shared_http_client(timeout, Duration::from_secs(4))?;
        Ok(Self::with_client(http, api_url))
    }

    pub fn with_client(http: Client, api_url: impl Into<String>) -> Self {
        Self {
            http,
            api_url: api_url.into(),
        }
    }

    /// Sanitizes the query, looks up candidates on Shikimori, and returns deduplicated titles.
    /// Silently falls back to the sanitized query on errors.
    pub async fn resolve_titles_or_fallback(&self, raw_query: &str) -> ResolvedTitles {
        let sanitized = sanitize_search_query(raw_query);
        if sanitized.is_empty() {
            return ResolvedTitles {
                sanitized_query: String::new(),
                anime_id: None,
                total_episodes: None,
                target_season: None,
                romaji: None,
                russian: None,
                english: None,
                provider: TrackerProvider::Shikimori,
                queries: Vec::new(),
            };
        }

        match self.fetch_animes(&sanitized).await {
            Ok(items) => build_resolved_titles(&sanitized, &items),
            Err(_) => ResolvedTitles {
                sanitized_query: sanitized.clone(),
                anime_id: None,
                total_episodes: None,
                target_season: None,
                romaji: None,
                russian: None,
                english: None,
                provider: TrackerProvider::Shikimori,
                queries: vec![sanitized],
            },
        }
    }

    pub async fn fetch_animes(&self, query: &str) -> Result<Vec<ShikimoriAnime>> {
        let limit_str = DEFAULT_LIMIT.to_string();
        let started = std::time::Instant::now();
        crate::log_net!("SHIKIMORI", "GET {}?search={query}&limit={limit_str}", self.api_url);
        let resp = self
            .http
            .get(&self.api_url)
            .query(&[("search", query), ("limit", limit_str.as_str())])
            .send()
            .await
            .map_err(|err| {
                crate::log_warn!(
                    crate::logger::LogCategory::Tracker,
                    "SHIKIMORI",
                    "metadata request failed ({} ms): {}",
                    started.elapsed().as_millis(),
                    crate::logger::format_error_chain(&err)
                );
                CoreError::HttpInit(err)
            })?;
        let status = resp.status();
        let ms = started.elapsed().as_millis();
        if let Err(err) = resp.error_for_status_ref() {
            let preview = resp.text().await.unwrap_or_default();
            crate::log_warn!(
                crate::logger::LogCategory::Tracker,
                "SHIKIMORI",
                "HTTP {status} ({ms} ms) searching '{query}': {}",
                crate::logger::snippet_for_log(&preview, 180)
            );
            return Err(CoreError::HttpInit(err));
        }
        let body = resp.text().await.map_err(CoreError::HttpInit)?;
        let parsed = parse_shikimori_animes_json(&body)?;
        crate::log_info!(
            crate::logger::LogCategory::Tracker,
            "SHIKIMORI",
            "HTTP {status} ({ms} ms): found {} candidates for '{query}'",
            parsed.len()
        );
        Ok(parsed)
    }

    pub async fn fetch_anime_by_id(&self, anime_id: u64) -> Result<ShikimoriAnime> {
        let base = self.api_url.trim().trim_end_matches('/');
        let url = format!("{base}/{anime_id}");
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(CoreError::HttpInit)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(CoreError::ShikimoriApi(format!(
                "HTTP {} fetching {url}",
                status.as_u16()
            )));
        }
        let body = resp.text().await.map_err(CoreError::HttpInit)?;
        serde_json::from_str(&body)
            .map_err(|e| CoreError::ConfigToml(format!("invalid Shikimori JSON: {e}")))
    }
}

/// Unified metadata resolver (Shikimori / MyAnimeList with automatic cross-fallback).
#[derive(Debug, Clone)]
pub struct MetadataResolver {
    http: Client,
    shikimori_api_url: String,
    mal_api_url: String,
}

impl MetadataResolver {
    pub fn with_client(http: Client) -> Self {
        Self {
            http,
            shikimori_api_url: DEFAULT_SHIKIMORI_API_URL.to_owned(),
            mal_api_url: DEFAULT_MAL_ANIME_API_URL.to_owned(),
        }
    }

    /// Resolves titles via `config.active_tracker`, falling back to the secondary tracker on error.
    pub async fn resolve_for_config(
        &self,
        raw_query: &str,
        config: &AppConfig,
        mal_access_token: Option<&str>,
    ) -> ResolvedTitles {
        let (target_season, base_query) = extract_target_season_and_clean_query(raw_query);
        if base_query.is_empty() {
            return ResolvedTitles {
                sanitized_query: String::new(),
                anime_id: None,
                total_episodes: None,
                target_season: None,
                romaji: None,
                russian: None,
                english: None,
                provider: config.active_tracker,
                queries: Vec::new(),
            };
        }

        let mal_client_id = config.resolved_mal_client_id();
        let has_mal_auth =
            mal_access_token.is_some_and(|t| !t.trim().is_empty()) || mal_client_id.is_some();

        let mut resolved = match config.active_tracker {
            TrackerProvider::MyAnimeList => {
                let mut picked = None;
                if has_mal_auth
                    && let Ok(nodes) = self
                        .fetch_mal_animes(&base_query, mal_client_id, mal_access_token)
                        .await
                {
                    let r = build_resolved_titles_from_mal_with_season(
                        &base_query,
                        &nodes,
                        target_season,
                    );
                    if r.anime_id.is_some() {
                        picked = Some(r);
                    }
                }
                if picked.is_none()
                    && let Ok(shiki_items) = self.fetch_shikimori_animes(&base_query).await
                {
                    let r =
                        build_resolved_titles_with_season(&base_query, &shiki_items, target_season);
                    if r.anime_id.is_some() {
                        picked = Some(r);
                    }
                }
                picked.unwrap_or_else(|| {
                    empty_resolved_titles(base_query.clone(), config.active_tracker)
                })
            }
            TrackerProvider::Shikimori => {
                if let Ok(shiki_items) = self.fetch_shikimori_animes(&base_query).await {
                    build_resolved_titles_with_season(&base_query, &shiki_items, target_season)
                } else if has_mal_auth
                    && let Ok(nodes) = self
                        .fetch_mal_animes(&base_query, mal_client_id, mal_access_token)
                        .await
                {
                    build_resolved_titles_from_mal_with_season(&base_query, &nodes, target_season)
                } else {
                    empty_resolved_titles(base_query.clone(), config.active_tracker)
                }
            }
        };

        // When MyAnimeList is active (no Russian titles returned), enrich `russian` via Shikimori within 3s.
        if resolved.russian.is_none()
            && let Some(anime_id) = resolved.anime_id
            && let Some(ru) = self
                .fetch_shikimori_russian(anime_id, resolved.romaji.as_deref())
                .await
        {
            resolved.russian = Some(ru);
        }

        enrich_resolved_queries(&mut resolved, target_season);

        if let Some(id) = resolved.anime_id {
            let label = resolved
                .romaji
                .as_deref()
                .or(resolved.russian.as_deref())
                .or(resolved.english.as_deref())
                .unwrap_or(&resolved.sanitized_query);
            crate::log_info!(
                crate::logger::LogCategory::Tracker,
                resolved.provider.short_upper(),
                "selected title: '{label}' (ID: {id}), rus={:?}, queries={:?}",
                resolved.russian,
                resolved.queries
            );
        }

        resolved
    }

    async fn fetch_shikimori_russian(&self, anime_id: u64, romaji: Option<&str>) -> Option<String> {
        let base = self.shikimori_api_url.trim_end_matches('/');
        let by_id_url = format!("{base}/{anime_id}");

        let fut = async {
            if let Ok(resp) = self.http.get(&by_id_url).send().await
                && resp.status().is_success()
                && let Ok(body) = resp.text().await
                && let Ok(single) = serde_json::from_str::<ShikimoriAnime>(&body)
                && let Some(ru) = single.russian.as_deref().and_then(clean_non_empty)
            {
                return Some(ru);
            }

            if let Some(r_title) = romaji
                && let Ok(items) = self.fetch_shikimori_animes(r_title).await
            {
                if let Some(exact) = items.iter().find(|a| a.id == anime_id)
                    && let Some(ru) = exact.russian.as_deref().and_then(clean_non_empty)
                {
                    return Some(ru);
                }
                if let Some(first_ru) = items
                    .first()
                    .and_then(|a| a.russian.as_deref())
                    .and_then(clean_non_empty)
                {
                    return Some(first_ru);
                }
            }
            None
        };

        tokio::time::timeout(SHIKIMORI_ENRICH_TIMEOUT, fut)
            .await
            .unwrap_or(None)
    }

    async fn fetch_shikimori_animes(&self, query: &str) -> Result<Vec<ShikimoriAnime>> {
        ShikimoriClient::with_client(self.http.clone(), &self.shikimori_api_url)
            .fetch_animes(query)
            .await
    }

    async fn fetch_mal_animes(
        &self,
        query: &str,
        mal_client_id: Option<&str>,
        mal_access_token: Option<&str>,
    ) -> Result<Vec<MalAnimeNode>> {
        let limit_str = DEFAULT_LIMIT.to_string();
        let mut req = self.http.get(&self.mal_api_url).query(&[
            ("q", query),
            ("limit", limit_str.as_str()),
            ("fields", "id,title,alternative_titles,num_episodes,media_type"),
        ]);

        if let Some(tok) = mal_access_token.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
        }
        if let Some(cid) = mal_client_id.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.header("X-MAL-CLIENT-ID", cid);
        }

        let started = std::time::Instant::now();
        crate::log_net!("MAL", "GET {}?q={query}&limit={limit_str}", self.mal_api_url);
        let resp = req.send().await.map_err(|err| {
            crate::log_warn!(
                crate::logger::LogCategory::Tracker,
                "MAL",
                "metadata request failed ({} ms): {}",
                started.elapsed().as_millis(),
                crate::logger::format_error_chain(&err)
            );
            CoreError::HttpInit(err)
        })?;
        let status = resp.status();
        let ms = started.elapsed().as_millis();
        if let Err(err) = resp.error_for_status_ref() {
            let preview = resp.text().await.unwrap_or_default();
            crate::log_warn!(
                crate::logger::LogCategory::Tracker,
                "MAL",
                "HTTP {status} ({ms} ms) searching '{query}': {}",
                crate::logger::snippet_for_log(&preview, 180)
            );
            return Err(CoreError::HttpInit(err));
        }
        let body = resp.text().await.map_err(CoreError::HttpInit)?;
        let parsed = parse_mal_animes_json(&body)?;
        crate::log_info!(
            crate::logger::LogCategory::Tracker,
            "MAL",
            "HTTP {status} ({ms} ms): found {} candidates for '{query}'",
            parsed.len()
        );
        Ok(parsed)
    }
}

/// Strips language and quality modifier tokens (`rus`, `ru`, `eng`, `sub`, `dub`, `1080p`, etc.) from a query.
pub fn sanitize_search_query(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let kept: Vec<&str> = trimmed
        .split_whitespace()
        .filter(|token| {
            let clean = token
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
                .to_lowercase();
            if clean.is_empty() {
                return false;
            }
            !QUERY_MODIFIER_TOKENS.contains(&clean.as_str())
                && !RU_QUERY_MODIFIER_TOKENS.contains(&clean.as_str())
        })
        .collect();

    if kept.is_empty() {
        trimmed.to_owned()
    } else {
        kept.join(" ")
    }
}

/// Parses the JSON array returned by `https://shikimori.one/api/animes`.
pub fn parse_shikimori_animes_json(json: &str) -> Result<Vec<ShikimoriAnime>> {
    serde_json::from_str::<Vec<ShikimoriAnime>>(json)
        .map_err(|e| CoreError::ConfigToml(format!("invalid Shikimori JSON: {e}")))
}

/// Parses the JSON response returned by `https://api.myanimelist.net/v2/anime`.
pub fn parse_mal_animes_json(json: &str) -> Result<Vec<MalAnimeNode>> {
    let resp: MalAnimeSearchResponse = serde_json::from_str(json)
        .map_err(|e| CoreError::MalApi(format!("invalid MyAnimeList JSON: {e}")))?;
    Ok(resp.data.into_iter().map(|item| item.node).collect())
}

fn empty_resolved_titles(sanitized: String, provider: TrackerProvider) -> ResolvedTitles {
    let queries = if sanitized.is_empty() {
        Vec::new()
    } else {
        vec![sanitized.clone()]
    };
    ResolvedTitles {
        sanitized_query: sanitized,
        anime_id: None,
        total_episodes: None,
        target_season: None,
        romaji: None,
        russian: None,
        english: None,
        provider,
        queries,
    }
}

/// Target season extracted from the user search query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetSeason {
    Unspecified,
    Number(u32),
}

/// Extracts a target season from the user's query and strips explicit season tokens
/// (`season 1`, `s1`, `2nd season`, etc.) to improve tracker candidate lookup.
pub fn extract_target_season_and_clean_query(raw: &str) -> (TargetSeason, String) {
    let sanitized = sanitize_search_query(raw);
    if sanitized.is_empty() {
        return (TargetSeason::Unspecified, String::new());
    }

    let tokens: Vec<&str> = sanitized.split_whitespace().collect();
    let mut kept: Vec<&str> = Vec::with_capacity(tokens.len());
    let mut season: Option<u32> = None;
    let mut i = 0;

    while i < tokens.len() {
        let low = tokens[i]
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
            .to_lowercase();

        // Pairs like "season 1", "part 2", "cour 2", or localized season/part words.
        if i + 1 < tokens.len()
            && (matches!(low.as_str(), "season" | "part" | "cour")
                || low == RU_SEASON_WORD
                || low == RU_PART_WORD)
        {
            let next_low = tokens[i + 1]
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase();
            if let Ok(num) = next_low.parse::<u32>()
                && (1..=20).contains(&num)
            {
                season = Some(num);
                i += 2;
                continue;
            }
        }

        // Pairs like "1st season", "2nd season", "2 part".
        if i + 1 < tokens.len() {
            let next_low = tokens[i + 1]
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase();
            if (matches!(next_low.as_str(), "season" | "part" | "cour")
                || next_low == RU_SEASON_WORD
                || next_low == RU_PART_WORD)
                && let Some(num) = parse_ordinal_or_small_season(&low)
            {
                season = Some(num);
                i += 2;
                continue;
            }
        }

        // Single compact tokens like "s1", "s02", "tv-1", "tv-2".
        if let Some(num) = parse_compact_season_token(&low) {
            season = Some(num);
            i += 1;
            continue;
        }

        kept.push(tokens[i]);
        i += 1;
    }

    let clean = if kept.is_empty() {
        sanitized
    } else {
        kept.join(" ")
    };
    let target = match season {
        Some(n) => TargetSeason::Number(n),
        None => TargetSeason::Unspecified,
    };
    (target, clean)
}

fn parse_ordinal_or_small_season(token: &str) -> Option<u32> {
    let mut trimmed = token
        .trim_end_matches("st")
        .trim_end_matches("nd")
        .trim_end_matches("rd")
        .trim_end_matches("th");
    for suf in RU_ORDINAL_SUFFIXES {
        if let Some(stripped) = trimmed.strip_suffix(suf) {
            trimmed = stripped;
            break;
        }
    }
    let num = trimmed.parse::<u32>().ok()?;
    (1..=20).contains(&num).then_some(num)
}

fn parse_compact_season_token(token: &str) -> Option<u32> {
    for prefix in ["tv-", "tv", "season", "part", "cour", "s"]
        .into_iter()
        .chain(RU_TV_PREFIXES.iter().copied())
    {
        if let Some(rest) = token.strip_prefix(prefix) {
            // Support S02E05 / S2E12 as season 2.
            let num_part = if prefix == "s" {
                match rest.find('e') {
                    Some(pos) => {
                        let ep_part = rest.get(pos + 1..).unwrap_or("");
                        if !ep_part.is_empty() && ep_part.bytes().all(|b| b.is_ascii_digit()) {
                            rest.get(..pos).unwrap_or(rest)
                        } else {
                            rest
                        }
                    }
                    None => rest,
                }
            } else {
                rest
            };
            if !num_part.is_empty()
                && num_part.len() <= 2
                && num_part.bytes().all(|b| b.is_ascii_digit())
                && let Ok(num) = num_part.parse::<u32>()
                && (1..=20).contains(&num)
            {
                return Some(num);
            }
        }
    }
    None
}

fn parse_roman_season(raw_token: &str) -> Option<u32> {
    match raw_token.trim_matches(|c: char| !c.is_alphanumeric()) {
        "II" => Some(2),
        "III" => Some(3),
        "IV" => Some(4),
        _ => None,
    }
}

/// Scans `lower` for compact episode ranges like `1-11`, `12-23`, `01~28`, `E01-E24`,
/// returning `(start_ep, end_ep)` for the first valid episode range found.
pub fn extract_episode_range_bounds(lower: &str) -> Option<(u32, u32)> {
    let bytes = lower.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i].is_ascii_digit() {
            let boundary_ok = i == 0
                || !bytes[i - 1].is_ascii_alphanumeric()
                || (bytes[i - 1] == b'e'
                    && (i == 1 || !bytes[i - 2].is_ascii_alphanumeric()));
            let start_pos = i;
            let mut j = i;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if boundary_ok
                && let Some(first_slice) = lower.get(start_pos..j)
                && let Ok(first_num) = first_slice.parse::<u32>()
            {
                let dash_len = if j < len && matches!(bytes[j], b'-' | b'~') {
                    1
                } else if lower.get(j..).is_some_and(|s| s.starts_with('\u{2013}')) {
                    '\u{2013}'.len_utf8()
                } else {
                    0
                };
                if dash_len > 0 {
                    let mut m = j + dash_len;
                    if m < len && bytes[m] == b'e' {
                        m += 1;
                    }
                    let sec_start = m;
                    while m < len && bytes[m].is_ascii_digit() {
                        m += 1;
                    }
                    let end_boundary_ok = m >= len || !bytes[m].is_ascii_alphanumeric();
                    if end_boundary_ok
                        && m > sec_start
                        && let Some(sec_slice) = lower.get(sec_start..m)
                        && let Ok(second_num) = sec_slice.parse::<u32>()
                    {
                        let is_year_range = (1900..=2100).contains(&first_num)
                            && (1900..=2100).contains(&second_num);
                        if !is_year_range && first_num < second_num && second_num <= 1500 {
                            return Some((first_num, second_num));
                        }
                    }
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }

    None
}

/// Detects an explicit season or cour/part number in a torrent or anime title.
/// Prioritizes sequel/part markers (`>= 2`, e.g., `Part 2`, `2nd Season`, `II`) over `TV-1` / `Part 1`,
/// and treats continuous second-cour ranges (`[12-23]`, `[13-24]`) as `Some(2)` unless `Season 1`/`Part 1` is explicit.
pub fn detect_season_marker(title: &str) -> Option<u32> {
    let raw_tokens: Vec<&str> = title
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|t| !t.is_empty())
        .collect();

    let mut explicit_gt1: Option<u32> = None;
    let mut explicit_1 = false;

    let mut record = |num: u32| {
        if num >= 2 {
            if explicit_gt1.is_none_or(|prev| num > prev) {
                explicit_gt1 = Some(num);
            }
        } else if num == 1 {
            explicit_1 = true;
        }
    };

    let mut i = 0;
    while i < raw_tokens.len() {
        let raw = raw_tokens[i];
        let low = raw.to_lowercase();

        if let Some(num) = parse_roman_season(raw) {
            record(num);
        }

        if i + 1 < raw_tokens.len() {
            let next_raw = raw_tokens[i + 1];
            let next_low = next_raw.to_lowercase();
            let is_prefix = matches!(low.as_str(), "season" | "part" | "cour" | "tv")
                || low == RU_SEASON_WORD
                || low == RU_PART_WORD
                || RU_TV_PREFIXES.iter().any(|p| low == p.trim_end_matches('-'));

            if is_prefix {
                if let Ok(num) = next_low.parse::<u32>()
                    && (1..=20).contains(&num)
                {
                    record(num);
                    i += 2;
                    continue;
                }
                if let Some(num) = parse_roman_season(next_raw) {
                    record(num);
                    i += 2;
                    continue;
                }
            }

            if (matches!(next_low.as_str(), "season" | "part" | "cour")
                || next_low == RU_SEASON_WORD
                || next_low == RU_PART_WORD)
                && let Some(num) = parse_ordinal_or_small_season(&low)
            {
                record(num);
                i += 2;
                continue;
            }
        }

        if let Some(num) = parse_compact_season_token(&low) {
            record(num);
        }

        i += 1;
    }

    if explicit_gt1.is_some() {
        return explicit_gt1;
    }
    if explicit_1 {
        return Some(1);
    }

    let lower = title.to_lowercase();
    if let Some((start_ep, _)) = extract_episode_range_bounds(&lower)
        && start_ep >= 12
    {
        return Some(2);
    }

    None
}

/// Cleans release/technical tags and group suffixes from a torrent title for metadata re-lookup.
pub fn clean_torrent_title_for_metadata(raw_title: &str) -> String {
    let mut stripped = String::with_capacity(raw_title.len());
    let mut square_depth = 0usize;
    let mut paren_depth = 0usize;
    for ch in raw_title.chars() {
        match ch {
            '[' => square_depth += 1,
            ']' => square_depth = square_depth.saturating_sub(1),
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            _ if square_depth == 0 && paren_depth == 0 => stripped.push(ch),
            _ => {}
        }
    }

    let primary = stripped
        .split(" / ")
        .next()
        .unwrap_or(&stripped)
        .trim();
    let without_group = if let Some((head, tail)) = primary.rsplit_once(" - ") {
        let tail_low = tail.trim().to_ascii_lowercase();
        let is_group_suffix = tail_low.contains('.')
            || tail_low.contains("anilib")
            || tail_low.contains("studio")
            || tail_low.contains("subs")
            || tail_low.contains("dub")
            || tail_low.contains("rip")
            || tail_low.chars().all(|c| c.is_ascii_digit());
        if is_group_suffix && head.trim().chars().count() >= 2 {
            head.trim()
        } else {
            primary
        }
    } else {
        primary
    };

    let (_, clean) = extract_target_season_and_clean_query(without_group);
    clean
}

/// Picks the best matching Shikimori candidate and builds a deduplicated query list.
pub fn build_resolved_titles(raw_query: &str, candidates: &[ShikimoriAnime]) -> ResolvedTitles {
    let (target_season, clean_query) = extract_target_season_and_clean_query(raw_query);
    build_resolved_titles_with_season(&clean_query, candidates, target_season)
}

fn build_resolved_titles_with_season(
    clean_query: &str,
    candidates: &[ShikimoriAnime],
    target_season: TargetSeason,
) -> ResolvedTitles {
    let sanitized = clean_query.to_owned();
    if candidates.is_empty() {
        return empty_resolved_titles(sanitized, TrackerProvider::Shikimori);
    }

    let Some(idx) = pick_best_index(
        &sanitized,
        target_season,
        candidates.len(),
        |i| {
            let c = &candidates[i];
            let mut titles = vec![c.name.as_str()];
            if let Some(ref ru) = c.russian {
                titles.push(ru.as_str());
            }
            (titles, c.kind.as_deref())
        },
    ) else {
        return empty_resolved_titles(sanitized, TrackerProvider::Shikimori);
    };
    let best = &candidates[idx];

    let romaji = clean_non_empty(&best.name);
    let russian = best.russian.as_deref().and_then(clean_non_empty);
    let total_episodes = (best.episodes > 0).then_some(best.episodes);

    let mut raw_queries = Vec::new();
    if let Some(ref r) = romaji {
        raw_queries.push(r.clone());
    }
    if let Some(ref ru) = russian {
        raw_queries.push(ru.clone());
        raw_queries.extend(extract_short_russian_variants(ru));
    }
    if raw_queries.is_empty() && !sanitized.is_empty() {
        raw_queries.push(sanitized.clone());
    }

    let mut queries = deduplicate_queries(&raw_queries);
    queries.truncate(MAX_SEARCH_QUERIES);
    ResolvedTitles {
        sanitized_query: sanitized,
        anime_id: Some(best.id),
        total_episodes,
        target_season: match target_season {
            TargetSeason::Number(n) => Some(n),
            TargetSeason::Unspecified => {
                let mut t = vec![best.name.as_str()];
                if let Some(ref ru) = best.russian {
                    t.push(ru.as_str());
                }
                detect_candidate_season(&t).or(Some(1))
            }
        },
        romaji,
        russian,
        english: None,
        provider: TrackerProvider::Shikimori,
        queries,
    }
}

/// Picks the best matching MyAnimeList `/v2/anime` candidate and builds search queries.
pub fn build_resolved_titles_from_mal(
    raw_query: &str,
    candidates: &[MalAnimeNode],
) -> ResolvedTitles {
    let (target_season, clean_query) = extract_target_season_and_clean_query(raw_query);
    build_resolved_titles_from_mal_with_season(&clean_query, candidates, target_season)
}

fn build_resolved_titles_from_mal_with_season(
    clean_query: &str,
    candidates: &[MalAnimeNode],
    target_season: TargetSeason,
) -> ResolvedTitles {
    let sanitized = clean_query.to_owned();
    if candidates.is_empty() {
        return empty_resolved_titles(sanitized, TrackerProvider::MyAnimeList);
    }

    let Some(idx) = pick_best_index(
        &sanitized,
        target_season,
        candidates.len(),
        |i| {
            let c = &candidates[i];
            let mut titles = vec![c.title.as_str()];
            if let Some(ref alt) = c.alternative_titles {
                if !alt.en.trim().is_empty() {
                    titles.push(alt.en.as_str());
                }
                for syn in &alt.synonyms {
                    if !syn.trim().is_empty() {
                        titles.push(syn.as_str());
                    }
                }
            }
            (titles, c.media_type.as_deref())
        },
    ) else {
        return empty_resolved_titles(sanitized, TrackerProvider::MyAnimeList);
    };
    let best = &candidates[idx];

    let romaji = clean_non_empty(&best.title);
    let english = best
        .alternative_titles
        .as_ref()
        .and_then(|alt| clean_non_empty(&alt.en));
    let total_episodes = (best.num_episodes > 0).then_some(best.num_episodes);

    // Never include `alternative_titles.synonyms` in tracker queries — they often contain rare noise.
    let mut raw_queries = Vec::new();
    if let Some(ref r) = romaji {
        raw_queries.push(r.clone());
    } else if let Some(ref en) = english {
        raw_queries.push(en.clone());
    }
    if !sanitized.is_empty() {
        raw_queries.push(sanitized.clone());
    }
    if let Some(ref en) = english {
        if let Some((head, _)) = en.split_once(':') {
            let head = head.trim();
            if head.chars().count() >= 3 {
                raw_queries.push(head.to_owned());
            }
        } else {
            raw_queries.push(en.clone());
        }
    }

    let mut queries = deduplicate_queries(&raw_queries);
    queries.truncate(MAX_SEARCH_QUERIES);
    ResolvedTitles {
        sanitized_query: sanitized,
        anime_id: Some(best.id),
        total_episodes,
        target_season: match target_season {
            TargetSeason::Number(n) => Some(n),
            TargetSeason::Unspecified => {
                let mut t = vec![best.title.as_str()];
                if let Some(ref en) = english {
                    t.push(en.as_str());
                }
                detect_candidate_season(&t).or(Some(1))
            }
        },
        romaji,
        russian: None,
        english,
        provider: TrackerProvider::MyAnimeList,
        queries,
    }
}

fn is_short_or_preposition_token(token_lower: &str) -> bool {
    if token_lower.chars().count() <= 2 {
        return true;
    }
    matches!(
        token_lower,
        "the"
            | "and"
            | "for"
            | "with"
            | "from"
            | "this"
            | "that"
            | "into"
            | "over"
            | "desu"
            | "san"
            | "kun"
            | "chan"
            | "sama"
            | "\u{0434}\u{043B}\u{044F}" // "dlya"
            | "\u{043F}\u{0440}\u{0438}" // "pri"
            | "\u{043F}\u{0440}\u{043E}" // "pro"
            | "\u{0431}\u{0435}\u{0437}" // "bez"
            | "\u{043F}\u{043E}\u{0434}" // "pod"
            | "\u{043D}\u{0430}\u{0434}" // "nad"
            | "\u{0438}\u{043B}\u{0438}" // "ili"
            | "\u{043A}\u{0430}\u{043A}" // "kak"
            | "\u{0447}\u{0442}\u{043E}" // "chto"
            | "\u{044D}\u{0442}\u{043E}" // "eto"
            | "\u{0442}\u{0430}\u{043A}" // "tak"
            | "\u{0443}\u{0436}\u{0435}" // "uzhe"
            | "\u{0435}\u{0449}\u{0435}" // "esche"
            | "\u{0435}\u{0451}" // "ee"
            | "\u{0435}\u{0435}" // "ee"
            | "\u{0435}\u{0433}\u{043E}" // "ego"
            | "\u{0434}\u{0430}\u{0436}\u{0435}" // "dazhe"
            | "\u{0442}\u{043E}\u{0436}\u{0435}" // "tozhe"
            | "\u{0435}\u{0441}\u{0442}\u{044C}" // "est"
            | "\u{0431}\u{044B}\u{0442}\u{044C}" // "byt"
            | "\u{043C}\u{0435}\u{043D}\u{044F}" // "menya"
            | "\u{0442}\u{0435}\u{0431}\u{044F}" // "tebya"
            | "\u{043E}\u{0447}\u{0435}\u{043D}\u{044C}" // "ochen"
    )
}

fn has_significant_word(phrase: &str) -> bool {
    phrase.split_whitespace().any(|w| {
        let clean = w.trim_matches(|c: char| !c.is_alphanumeric());
        let low = clean.to_lowercase();
        clean.chars().count() >= 3
            && !is_short_or_preposition_token(&low)
            && !RU_GENERIC_TITLE_WORDS.contains(&low.as_str())
    })
}

/// Builds a compact pool of at most 3 high-signal search queries:
/// 1. Primary romaji title (with season suffix when > 1 and not already present);
/// 2. Russian title (or its distinctive short keyword for RuTracker);
/// 3. Short sanitized user query (when distinct from the first two).
pub fn enrich_resolved_queries(resolved: &mut ResolvedTitles, target_season: TargetSeason) {
    let selected_season = match target_season {
        TargetSeason::Number(n) if n >= 2 => Some(n),
        _ => resolved
            .romaji
            .as_deref()
            .and_then(|r| detect_candidate_season(&[r]))
            .filter(|&n| n >= 2),
    };
    resolved.target_season = match selected_season {
        Some(n) => Some(n),
        None => match target_season {
            TargetSeason::Number(n) => Some(n),
            TargetSeason::Unspecified => resolved.anime_id.map(|_| 1),
        },
    };

    let mut prioritized = Vec::with_capacity(4);

    // 1. Primary romaji title (with season suffix when > 1).
    if let Some(ref r) = resolved.romaji {
        let primary = if let Some(n) = selected_season
            && detect_candidate_season(&[r]).is_none()
        {
            format!("{r} Season {n}")
        } else {
            r.clone()
        };
        prioritized.push(primary);
    } else if let Some(ref en) = resolved.english {
        prioritized.push(en.clone());
    }

    // 2. Russian title (use structured colon/capitalized variant only when applicable;
    //    keep full multi-word phrases intact instead of cutting out isolated keywords).
    if let Some(ref ru) = resolved.russian {
        let ru_query = extract_structured_short_variants(ru)
            .into_iter()
            .next()
            .unwrap_or_else(|| ru.clone());
        prioritized.push(ru_query);
    }

    // 3. Sanitized user query kept intact (never cut a multi-word phrase into a single word);
    //    single words or valid multi-word phrases stay whole, isolated prepositions dropped below.
    if !resolved.sanitized_query.is_empty() {
        let q_words: Vec<&str> = resolved.sanitized_query.split_whitespace().collect();
        if q_words.len() == 1 || has_significant_word(&resolved.sanitized_query) {
            prioritized.push(resolved.sanitized_query.clone());
        }
    }
    if deduplicate_queries(&prioritized).len() < MAX_SEARCH_QUERIES {
        for source in [resolved.romaji.as_deref(), resolved.english.as_deref()]
            .into_iter()
            .flatten()
        {
            if let Some((head, _)) = source.split_once(':') {
                let head = head.trim();
                if head.chars().count() >= 3 && has_significant_word(head) {
                    prioritized.push(head.to_owned());
                }
            }
        }
    }

    let is_whole_short_query = resolved.sanitized_query.split_whitespace().count() == 1
        && !resolved.sanitized_query.is_empty();
    let mut deduped: Vec<String> = deduplicate_queries(&prioritized)
        .into_iter()
        .filter(|q| {
            if is_whole_short_query && q.eq_ignore_ascii_case(&resolved.sanitized_query) {
                return true;
            }
            let single_word = q.split_whitespace().count() == 1;
            if single_word {
                let clean = q.trim_matches(|c: char| !c.is_alphanumeric());
                let low = clean.to_lowercase();
                return clean.chars().count() >= 3 && !is_short_or_preposition_token(&low);
            }
            has_significant_word(q)
        })
        .collect();
    if deduped.is_empty() && !resolved.sanitized_query.is_empty() {
        deduped.push(resolved.sanitized_query.clone());
    }
    deduped.truncate(MAX_SEARCH_QUERIES);
    resolved.queries = deduped;
}

/// Extracts structured short variants from titles (prefix before `,`/`:` or distinctive
/// capitalized middle keyword on `>= 4`-word titles) without stripping lowercase words from
/// plain multi-word titles.
fn extract_structured_short_variants(title: &str) -> Vec<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() == 1 {
        let clean = words[0].trim_matches(|c: char| !c.is_alphanumeric());
        let low = clean.to_lowercase();
        if clean.chars().count() >= 3 && !is_short_or_preposition_token(&low) {
            return vec![clean.to_owned()];
        }
        return Vec::new();
    }

    let mut variants = Vec::new();

    // 1. Substring before `,` or `:`.
    if let Some((head, _)) = trimmed.split_once([':', ',']) {
        let head = head.trim();
        if head.chars().count() >= 4
            && has_significant_word(head)
            && !head.eq_ignore_ascii_case(trimmed)
        {
            variants.push(head.to_owned());
        }
    }

    // 2. Distinctive capitalized middle keyword (`>= 4` chars, not generic/preposition).
    if words.len() >= 4 {
        for &word in words.iter().skip(1) {
            let clean = word.trim_matches(|c: char| !c.is_alphabetic());
            let mut chars = clean.chars();
            let Some(first) = chars.next() else {
                continue;
            };
            let low = clean.to_lowercase();
            if first.is_uppercase()
                && clean.chars().count() >= 4
                && !is_short_or_preposition_token(&low)
                && !GENERIC_CAPITALIZED_WORDS.contains(&low.as_str())
                && !RU_GENERIC_TITLE_WORDS.contains(&low.as_str())
            {
                variants.push(clean.to_owned());
            }
        }
    }

    variants
}

/// Extracts shorter query variants from multi-word non-Latin/Russian titles
/// (prefix before `,`/`:`, distinctive capitalized middle word, or longest significant `>= 4`-char word).
/// Never returns isolated 1–2-character words or prepositions.
pub fn extract_short_russian_variants(russian: &str) -> Vec<String> {
    let trimmed = russian.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut variants = extract_structured_short_variants(trimmed);
    let words: Vec<&str> = trimmed.split_whitespace().collect();

    // 3. Longest significant word (`>= 4` chars) when steps 1–2 found nothing on a long
    //    or preposition-containing phrase (never emit isolated prepositions like "U").
    let has_alpha_preposition = words.iter().any(|word| {
        let low = word
            .trim_matches(|c: char| !c.is_alphabetic())
            .to_lowercase();
        !low.is_empty() && is_short_or_preposition_token(&low)
    });
    if variants.is_empty() && (words.len() >= 4 || has_alpha_preposition) {
        let mut best_word: Option<(usize, usize, String)> = None;
        for (idx, &word) in words.iter().enumerate() {
            let clean = word.trim_matches(|c: char| !c.is_alphanumeric());
            let char_len = clean.chars().count();
            if char_len < 4 {
                continue;
            }
            let low = clean.to_lowercase();
            if is_short_or_preposition_token(&low)
                || GENERIC_CAPITALIZED_WORDS.contains(&low.as_str())
                || RU_GENERIC_TITLE_WORDS.contains(&low.as_str())
                || QUERY_MODIFIER_TOKENS.contains(&low.as_str())
                || RU_QUERY_MODIFIER_TOKENS.contains(&low.as_str())
            {
                continue;
            }
            let non_leading_bonus = usize::from(idx > 0);
            let candidate = (char_len, non_leading_bonus);
            if best_word
                .as_ref()
                .is_none_or(|(best_len, best_bonus, _)| candidate > (*best_len, *best_bonus))
            {
                best_word = Some((char_len, non_leading_bonus, clean.to_owned()));
            }
        }
        if let Some((_, _, kw)) = best_word {
            variants.push(kw);
        }
    }

    deduplicate_queries(&variants)
}

/// Deduplicates search queries case-insensitively while normalizing whitespace and preserving order.
pub fn deduplicate_queries(queries: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(queries.len());
    for q in queries {
        let normalized_ws: String = q.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized_ws.is_empty() {
            continue;
        }
        let already_exists = out
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&normalized_ws));
        if !already_exists {
            out.push(normalized_ws);
        }
    }
    out
}

fn detect_candidate_season(titles: &[&str]) -> Option<u32> {
    let mut explicit_1 = false;
    for raw in titles {
        if let Some(n) = detect_season_marker(raw) {
            if n >= 2 {
                return Some(n);
            }
            if n == 1 {
                explicit_1 = true;
            }
        }
    }
    explicit_1.then_some(1)
}

fn has_spinoff_marker(titles: &[&str], kind: Option<&str>) -> bool {
    if matches!(
        kind.map(str::to_ascii_lowercase).as_deref(),
        Some("movie" | "ova" | "ona" | "special" | "music" | "cm" | "pv")
    ) {
        return true;
    }
    for raw in titles {
        let low = raw.to_ascii_lowercase();
        for marker in ["movie", "ova", "special", "recap", "picture drama"] {
            if low.split(|c: char| !c.is_alphanumeric()).any(|w| w == marker) {
                return true;
            }
        }
    }
    false
}

fn pick_best_index<'a, F>(
    clean_query: &str,
    target_season: TargetSeason,
    len: usize,
    get: F,
) -> Option<usize>
where
    F: Fn(usize) -> (Vec<&'a str>, Option<&'a str>),
{
    if len == 0 {
        return None;
    }

    let query_lower = clean_query.to_lowercase();
    let query_words: Vec<&str> = query_lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .collect();
    let query_mentions_spinoff = query_words
        .iter()
        .any(|w| matches!(*w, "movie" | "ova" | "special") || *w == RU_MOVIE_MARKER);

    let mut best: Option<(usize, (i32, usize, bool, i32))> = None;

    for i in 0..len {
        let (titles, kind) = get(i);
        let haystack = titles.join(" ").to_lowercase();
        let hits = if query_words.is_empty() {
            0
        } else {
            query_words
                .iter()
                .filter(|&&w| haystack.contains(w))
                .count()
        };
        if !query_words.is_empty() && hits == 0 {
            continue;
        }

        let exact_match = titles
            .iter()
            .any(|t| t.trim().to_lowercase() == query_lower);

        let is_clip = matches!(
            kind.map(str::to_ascii_lowercase).as_deref(),
            Some("music" | "cm" | "pv")
        );
        let is_spinoff = !query_mentions_spinoff && has_spinoff_marker(&titles, kind);
        let candidate_season = detect_candidate_season(&titles);

        let season_score: i32 = if is_clip {
            -200
        } else {
            match target_season {
                TargetSeason::Unspecified | TargetSeason::Number(1) => {
                    if candidate_season.is_some_and(|n| n >= 2) {
                        -100
                    } else if is_spinoff {
                        -80
                    } else {
                        100
                    }
                }
                TargetSeason::Number(wanted) => {
                    if candidate_season == Some(wanted) {
                        120
                    } else if candidate_season.is_none() && !is_spinoff {
                        0
                    } else {
                        -80
                    }
                }
            }
        };

        let kind_score: i32 = match kind.map(str::to_ascii_lowercase).as_deref() {
            Some("tv") | None => 20,
            Some("movie" | "ova" | "ona") => 5,
            _ => -10,
        };

        let score = (season_score, hits, exact_match, kind_score);
        let is_better = match best {
            None => true,
            Some((_, prev_score)) => score > prev_score,
        };
        if is_better {
            best = Some((i, score));
        }
    }

    if let Some((idx, _)) = best {
        return Some(idx);
    }

    // 3. Cross-language fallback: pick the first non-clip matching the target season.
    for i in 0..len {
        let (titles, kind) = get(i);
        if !matches!(kind, Some("music" | "cm" | "pv"))
            && !matches!(target_season, TargetSeason::Unspecified | TargetSeason::Number(1) if detect_candidate_season(&titles).is_some_and(|n| n >= 2))
        {
            return Some(i);
        }
    }
    Some(0)
}

fn clean_non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_modifier_tokens_before_shikimori() {
        assert_eq!(sanitize_search_query("Frieren rus"), "Frieren");
        assert_eq!(
            sanitize_search_query("Frieren [1080p] dub subs bdrip"),
            "Frieren"
        );
        assert_eq!(sanitize_search_query("Attack on Titan eng 720p"), "Attack on Titan");
        // Substring "rus" inside a normal word must not strip the whole word.
        assert_eq!(sanitize_search_query("Crusader rus"), "Crusader");
    }

    #[test]
    fn extracts_short_russian_variants_for_long_titles() {
        assert_eq!(
            extract_short_russian_variants("Frieren beyond journey end Frieren"),
            vec!["Frieren".to_owned()]
        );
        assert_eq!(
            extract_short_russian_variants("Fullmetal Alchemist: Brotherhood"),
            vec!["Fullmetal Alchemist".to_owned()]
        );
        assert_eq!(extract_short_russian_variants("Attack Titan"), Vec::<String>::new());
    }

    #[test]
    fn parses_shikimori_json_and_builds_dual_plus_short_queries() {
        let json = r#"[
          {
            "id": 52991,
            "name": "Sousou no Frieren",
            "russian": "Frieren: Beyond Journey End",
            "kind": "tv",
            "score": "9.25"
          },
          {
            "id": 59978,
            "name": "Sousou no Frieren 2nd Season",
            "russian": "Frieren Season 2",
            "kind": "tv",
            "score": "8.83"
          }
        ]"#;

        let parsed = parse_shikimori_animes_json(json).unwrap();
        assert_eq!(parsed.len(), 2);

        let resolved = build_resolved_titles("Frieren rus", &parsed);
        assert_eq!(resolved.sanitized_query, "Frieren");
        assert_eq!(resolved.romaji.as_deref(), Some("Sousou no Frieren"));
        assert_eq!(
            resolved.russian.as_deref(),
            Some("Frieren: Beyond Journey End")
        );
        assert_eq!(
            resolved.queries,
            vec![
                "Sousou no Frieren".to_owned(),
                "Frieren: Beyond Journey End".to_owned(),
                "Frieren".to_owned(),
            ]
        );
    }

    #[test]
    fn deduplicates_queries_case_insensitively() {
        let deduped = deduplicate_queries(&[
            "  Sousou   no Frieren ".to_owned(),
            "sousou no frieren".to_owned(),
            "".to_owned(),
            "Frieren Beyond".to_owned(),
            "Frieren Beyond".to_owned(),
        ]);

        assert_eq!(
            deduped,
            vec![
                "Sousou no Frieren".to_owned(),
                "Frieren Beyond".to_owned(),
            ]
        );
    }

    #[test]
    fn falls_back_to_sanitized_query_when_shikimori_returns_empty() {
        let resolved = build_resolved_titles("Unknown Anime rus", &[]);
        assert_eq!(resolved.romaji, None);
        assert_eq!(resolved.russian, None);
        assert_eq!(resolved.queries, vec!["Unknown Anime".to_owned()]);
    }

    #[test]
    fn parses_mal_anime_search_json_and_builds_queries() {
        let json = r#"{
          "data": [
            {
              "node": {
                "id": 52991,
                "title": "Sousou no Frieren",
                "alternative_titles": {
                  "synonyms": ["Frieren at the Funeral"],
                  "en": "Frieren: Beyond Journey's End",
                  "ja": "Sousou no Frieren JP"
                },
                "num_episodes": 28,
                "media_type": "tv"
              }
            }
          ]
        }"#;

        let parsed = parse_mal_animes_json(json).unwrap();
        assert_eq!(parsed.len(), 1);
        let resolved = build_resolved_titles_from_mal("Frieren rus", &parsed);
        assert_eq!(resolved.anime_id, Some(52991));
        assert_eq!(resolved.total_episodes, Some(28));
        assert_eq!(resolved.romaji.as_deref(), Some("Sousou no Frieren"));
        assert_eq!(
            resolved.english.as_deref(),
            Some("Frieren: Beyond Journey's End")
        );
        // MAL synonyms like "Frieren at the Funeral" must be excluded from search queries.
        assert!(!resolved.queries.iter().any(|q| q == "Frieren at the Funeral"));
        assert_eq!(
            resolved.queries,
            vec!["Sousou no Frieren".to_owned(), "Frieren".to_owned()]
        );
    }

    #[test]
    fn limits_search_queries_to_three_relevant_variants_and_drops_mal_synonyms() {
        let candidates = vec![MalAnimeNode {
            id: 52991,
            title: "Sousou no Frieren".to_owned(),
            alternative_titles: Some(MalAlternativeTitles {
                synonyms: vec![
                    "Frieren at the Funeral".to_owned(),
                    "Frieren The Slayer".to_owned(),
                    "Sousou no Frieren Alt".to_owned(),
                ],
                en: "Frieren: Beyond Journey's End".to_owned(),
                ja: "Sousou no Frieren JP".to_owned(),
            }),
            num_episodes: 28,
            media_type: Some("tv".to_owned()),
        }];

        let mut resolved = build_resolved_titles_from_mal("frieren", &candidates);
        resolved.russian = Some("Frieren: Beyond Journey End".to_owned());
        enrich_resolved_queries(&mut resolved, TargetSeason::Unspecified);

        assert!(resolved.queries.len() <= 3, "got: {:?}", resolved.queries);
        assert_eq!(
            resolved.queries,
            vec![
                "Sousou no Frieren".to_owned(),
                "Frieren".to_owned(),
            ]
        );
        for junk in [
            "Frieren at the Funeral",
            "Frieren The Slayer",
            "Sousou no Frieren Alt",
        ] {
            assert!(!resolved.queries.iter().any(|q| q == junk));
        }
    }

    #[test]
    fn picks_first_season_from_mal_when_sequel_comes_first() {
        let candidates = vec![
            MalAnimeNode {
                id: 59978,
                title: "Sousou no Frieren 2nd Season".to_owned(),
                alternative_titles: Some(MalAlternativeTitles {
                    synonyms: vec![],
                    en: "Frieren: Beyond Journey's End Season 2".to_owned(),
                    ja: String::new(),
                }),
                num_episodes: 10,
                media_type: Some("tv".to_owned()),
            },
            MalAnimeNode {
                id: 52991,
                title: "Sousou no Frieren".to_owned(),
                alternative_titles: Some(MalAlternativeTitles {
                    synonyms: vec![],
                    en: "Frieren: Beyond Journey's End".to_owned(),
                    ja: String::new(),
                }),
                num_episodes: 28,
                media_type: Some("tv".to_owned()),
            },
        ];

        for q in ["frieren", "frieren season 1"] {
            let resolved = build_resolved_titles_from_mal(q, &candidates);
            assert_eq!(resolved.anime_id, Some(52991), "query={q}");
            assert_eq!(resolved.romaji.as_deref(), Some("Sousou no Frieren"));
        }

        let s2 = build_resolved_titles_from_mal("frieren season 2", &candidates);
        assert_eq!(s2.anime_id, Some(59978));
    }

    #[test]
    fn enriches_queries_with_max_three_relevant_variants_including_season_and_rus() {
        let mut s1 = ResolvedTitles {
            sanitized_query: "frieren".to_owned(),
            anime_id: Some(52991),
            total_episodes: Some(28),
            target_season: Some(1),
            romaji: Some("Sousou no Frieren".to_owned()),
            russian: Some("Frieren: Beyond Journey End".to_owned()),
            english: Some("Frieren: Beyond Journey's End".to_owned()),
            provider: TrackerProvider::MyAnimeList,
            queries: vec![
                "Sousou no Frieren".to_owned(),
                "Frieren: Beyond Journey's End".to_owned(),
            ],
        };
        enrich_resolved_queries(&mut s1, TargetSeason::Number(1));
        assert_eq!(
            s1.queries,
            vec![
                "Sousou no Frieren".to_owned(),
                "Frieren".to_owned(),
            ]
        );

        let mut s2 = ResolvedTitles {
            sanitized_query: "frieren".to_owned(),
            anime_id: Some(59978),
            total_episodes: Some(10),
            target_season: Some(2),
            romaji: Some("Sousou no Frieren".to_owned()),
            russian: Some("Frieren Beyond 2".to_owned()),
            english: Some("Frieren: Beyond Journey's End Season 2".to_owned()),
            provider: TrackerProvider::MyAnimeList,
            queries: vec!["Sousou no Frieren".to_owned()],
        };
        enrich_resolved_queries(&mut s2, TargetSeason::Number(2));
        assert_eq!(
            s2.queries,
            vec![
                "Sousou no Frieren Season 2".to_owned(),
                "Frieren Beyond 2".to_owned(),
                "frieren".to_owned(),
            ]
        );
    }

    #[test]
    fn detects_season_markers_with_part2_priority_and_continuous_ranges() {
        // Season 1 release without part-2 marker must NOT match Part 2.
        assert_eq!(
            detect_season_marker("86 EIGHTY-SIX - AniLiberty.TOP [WEBRip 1080p][HEVC][1-11]"),
            None
        );
        assert_eq!(
            detect_season_marker("86 Part 2 / Eighty Six 2nd Season [12-23]"),
            Some(2)
        );
        assert_eq!(
            detect_season_marker("Eighty Six (TV-1, Part 2) / 86 Part 2"),
            Some(2)
        );
        assert_eq!(detect_season_marker("Title [12-23][1080p]"), Some(2));
        assert_eq!(detect_season_marker("Title Season 1 [12-23]"), Some(1));
        assert_eq!(detect_season_marker("Overlord IV [BDRip 1080p]"), Some(4));
        assert_eq!(
            clean_torrent_title_for_metadata("86 EIGHTY-SIX - AniLiberty.TOP [WEBRip 1080p][HEVC][1-11]"),
            "86 EIGHTY-SIX"
        );
    }

    #[test]
    fn skips_prepositions_when_extracting_short_queries_and_preserves_short_titles() {
        let user_query = "\u{0423} \u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043E}\u{0432}\u{0435}\u{0442}\u{0430}";
        let ru_full = "\u{0414}\u{0430}\u{0436}\u{0435} \u{0443} \u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043E}\u{0432}\u{0435}\u{0442}\u{0430} \u{0435}\u{0441}\u{0442}\u{044C} \u{043A}\u{043E}\u{0441}\u{044F}\u{043A}\u{0438}!";
        let expected_kw = "\u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043E}\u{0432}\u{0435}\u{0442}\u{0430}";

        let variants = extract_short_russian_variants(ru_full);
        assert_eq!(variants, vec![expected_kw.to_owned()]);
        assert!(!variants.iter().any(|v| v == "\u{0423}" || v == "\u{0443}"));
        assert_eq!(
            extract_short_russian_variants(user_query),
            vec![expected_kw.to_owned()]
        );

        let mut resolved = ResolvedTitles {
            sanitized_query: user_query.to_owned(),
            anime_id: Some(59001),
            total_episodes: Some(12),
            target_season: Some(1),
            romaji: Some("Seitokai ni mo Ana wa Aru!".to_owned()),
            russian: Some(ru_full.to_owned()),
            english: None,
            provider: TrackerProvider::Shikimori,
            queries: Vec::new(),
        };
        enrich_resolved_queries(&mut resolved, TargetSeason::Unspecified);
        // Primary queries keep full titles/phrases and avoid blasting bare cut single words.
        assert_eq!(
            resolved.queries,
            vec![
                "Seitokai ni mo Ana wa Aru!".to_owned(),
                ru_full.to_owned(),
                user_query.to_owned(),
            ]
        );
        assert_eq!(resolved.fallback_queries(), vec![expected_kw.to_owned()]);
        assert!(!resolved.queries.iter().any(|q| q == "\u{0423}" || q == "\u{0443}"));

        // Short whole user queries like "86" and "BNA" must be preserved intact.
        for short in ["86", "BNA"] {
            let empty = empty_resolved_titles(short.to_owned(), TrackerProvider::Shikimori);
            assert_eq!(empty.queries, vec![short.to_owned()]);
        }
    }
}
