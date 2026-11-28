use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Client, header};
use roxmltree::{Document, Node};
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use crate::config::{AppConfig, DEFAULT_JACRED_API_KEY, DEFAULT_JACRED_BASE_URL};
use crate::error::{CoreError, Result};
use crate::i18n::{RU_ANIME_MARKER, RU_PACK_MARKERS};
use crate::logger::{LogCategory, format_error_chain, snippet_for_log};
use crate::metadata::{
    build_shared_http_client_with_proxy, deduplicate_queries, detect_season_marker,
    extract_episode_range_bounds, sanitize_search_query,
};
use crate::models::{SearchOptions, SearchReport, SourceReport, TorrentResult, TrackerSource};

pub const DEFAULT_JACRED_TORZNAB_URL: &str = "https://api.jacred.su/torznab/api";
pub const DEFAULT_NYAA_RSS_URL: &str = "https://nyaa.si/";
pub const DEFAULT_ANILIBRIA_URL: &str = "https://anilibria.top";

const ANILIBRIA_MAX_RELEASES: usize = 5;

const RUSSIAN_TRACKERS: &[&str] = &[
    "rutracker",
    "anilibria",
    "rutor",
    "kinozal",
    "nnmclub",
    "bitru",
];

const RUSSIAN_TITLE_TOKENS: &[&str] = &["rus", "ru", "dub", "sub"];

const RELEVANCE_STOPWORDS: &[&str] = &[
    // English & release tags (>= 3 chars)
    "the",
    "and",
    "for",
    "with",
    "from",
    "into",
    "that",
    "this",
    "there",
    "also",
    "even",
    "has",
    "have",
    "can",
    "not",
    "out",
    "all",
    "are",
    "was",
    "part",
    "season",
    "cour",
    "movie",
    "ova",
    "ona",
    "special",
    "specials",
    "webrip",
    "bdrip",
    "hevc",
    "h264",
    "x264",
    "x265",
    "1080p",
    "720p",
    "480p",
    "anilibria",
    "aniliberty",
    "top",
    "sub",
    "dub",
    "rus",
    "eng",
    "raw",
    "tv",
    "mkv",
    "mp4",
    "avi",
    "webm",
    "mka",
    "ass",
    "srt",
    "flac",
    "aac",
    "dts",
    // Japanese / romaji common particles & auxiliaries (>= 3 chars)
    "desu",
    "kara",
    "made",
    "tame",
    "nado",
    "yori",
    "aru",
    "nai",
    "iru",
    "suru",
    "naraba",
    // Russian stopwords (>= 3 chars) encoded as Unicode escapes
    "\u{0434}\u{043b}\u{044f}", // dlya
    "\u{0447}\u{0442}\u{043e}", // chto
    "\u{043a}\u{0430}\u{043a}", // kak
    "\u{043f}\u{0440}\u{0438}", // pri
    "\u{043f}\u{043e}\u{0434}", // pod
    "\u{043d}\u{0430}\u{0434}", // nad
    "\u{043f}\u{0440}\u{043e}", // pro
    "\u{0431}\u{0435}\u{0437}", // bez
    "\u{0438}\u{043b}\u{0438}", // ili
    "\u{0435}\u{0433}\u{043e}", // ego
    "\u{043e}\u{043d}\u{0430}", // ona
    "\u{043e}\u{043d}\u{0438}", // oni
    "\u{044d}\u{0442}\u{043e}", // eto
    "\u{0432}\u{043e}\u{0442}", // vot
    "\u{0435}\u{0449}\u{0435}", // eshe
    "\u{0435}\u{0449}\u{0451}", // eshyo
    "\u{0443}\u{0436}\u{0435}", // uzhe
    "\u{043d}\u{0435}\u{0442}", // net
    "\u{0434}\u{0430}\u{0436}\u{0435}", // dazhe
    "\u{0435}\u{0441}\u{0442}\u{044c}", // est
    "\u{0431}\u{044b}\u{0442}\u{044c}", // byt
    "\u{0441}\u{0435}\u{0437}\u{043e}\u{043d}", // sezon
    "\u{0447}\u{0430}\u{0441}\u{0442}\u{044c}", // chast
];

const RELEVANCE_SHORT_PREPOSITIONS: &[&str] = &[
    "a", "an", "of", "in", "on", "at", "to", "no", "wa", "ga", "ni", "wo", "de", "he", "mo",
    "ka", "ya",
    "\u{0443}", // u
    "\u{0432}", // v
    "\u{0438}", // i
    "\u{0441}", // s
    "\u{043a}", // k
    "\u{043e}", // o
    "\u{0430}", // a
    "\u{044f}", // ya
    "\u{043d}\u{0430}", // na
    "\u{043f}\u{043e}", // po
    "\u{0437}\u{0430}", // za
    "\u{0438}\u{0437}", // iz
    "\u{043e}\u{0442}", // ot
    "\u{0434}\u{043e}", // do
    "\u{043e}\u{0431}", // ob
    "\u{0441}\u{043e}", // so
    "\u{0432}\u{043e}", // vo
    "\u{043d}\u{0435}", // ne
    "\u{043d}\u{0438}", // ni
    "\u{0431}\u{044b}", // by
    "\u{043b}\u{0438}", // li
    "\u{0436}\u{0435}", // zhe
    "\u{0434}\u{0430}", // da
    "\u{043d}\u{043e}", // no
];

const DEFAULT_PUBLIC_TRACKERS: &[&str] = &[
    "http://nyaa.tracker.wf:7777/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.torrent.eu.org:451/announce",
];

/// Search client configuration.
#[derive(Debug, Clone)]
pub struct SearchConfig {
    pub jacred_url: String,
    pub jacred_api_key: Option<String>,
    pub nyaa_url: String,
    /// Nyaa category (`1_2` — Anime English-translated).
    pub nyaa_category: String,
    pub anilibria_url: String,
    pub proxy_url: Option<String>,
    pub timeout: Duration,
    /// JacRed JSON API timeout (aggregates multiple trackers on the fly).
    pub jacred_timeout: Duration,
    /// Shorter timeout for Nyaa in regions where the main domain may be blocked.
    pub nyaa_timeout: Duration,
    pub connect_timeout: Duration,
    pub user_agent: String,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            jacred_url: DEFAULT_JACRED_BASE_URL.to_owned(),
            jacred_api_key: Some(DEFAULT_JACRED_API_KEY.to_owned()),
            nyaa_url: DEFAULT_NYAA_RSS_URL.to_owned(),
            nyaa_category: "1_2".to_owned(),
            anilibria_url: DEFAULT_ANILIBRIA_URL.to_owned(),
            proxy_url: None,
            timeout: Duration::from_secs(15),
            jacred_timeout: Duration::from_secs(10),
            nyaa_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(10),
            user_agent: format!("anistream/{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

impl SearchConfig {
    pub fn from_app_config(cfg: &AppConfig) -> Self {
        let mut out = Self::default();
        if !cfg.jacred_url.trim().is_empty() {
            out.jacred_url = cfg.jacred_url.trim().to_owned();
        }
        let key = cfg.jacred_api_key.trim();
        out.jacred_api_key = (!key.is_empty()).then(|| key.to_owned());
        if !cfg.nyaa_url.trim().is_empty() {
            out.nyaa_url = cfg.nyaa_url.trim().to_owned();
        }
        let proxy = cfg.proxy_url.trim();
        out.proxy_url = (!proxy.is_empty()).then(|| proxy.to_owned());
        out
    }
}

#[derive(Default)]
struct SearchAccumulator {
    per_source_ok: HashMap<TrackerSource, usize>,
    per_source_items: HashMap<TrackerSource, Vec<TorrentResult>>,
    per_source_ms: HashMap<TrackerSource, u64>,
    per_source_err: HashMap<TrackerSource, String>,
    raw_results: Vec<TorrentResult>,
    warnings: Vec<String>,
    succeeded_tasks: usize,
}

fn partition_primary_and_fallback_queries(
    unique_queries: &[String],
    raw_query: &str,
    resolved_titles: &[String],
    explicit_fallbacks: &[String],
) -> (Vec<String>, Vec<String>) {
    let sanitized_user = sanitize_search_query(raw_query);
    let has_resolved_context = !resolved_titles.is_empty();

    let mut primary = Vec::with_capacity(unique_queries.len());
    let mut deferred = Vec::new();

    for q in unique_queries {
        let is_single_word = q.split_whitespace().count() == 1;
        let matches_user_whole = !sanitized_user.is_empty()
            && q.trim().eq_ignore_ascii_case(sanitized_user.trim());
        let matches_resolved_whole = resolved_titles
            .iter()
            .any(|t| t.trim().eq_ignore_ascii_case(q.trim()));

        if unique_queries.len() > 1
            && has_resolved_context
            && is_single_word
            && !matches_user_whole
            && !matches_resolved_whole
        {
            deferred.push(q.clone());
        } else {
            primary.push(q.clone());
        }
    }

    if primary.is_empty() {
        primary = std::mem::take(&mut deferred);
    }

    for fb in deduplicate_queries(explicit_fallbacks) {
        if !primary.iter().any(|p| p.eq_ignore_ascii_case(&fb))
            && !deferred.iter().any(|d| d.eq_ignore_ascii_case(&fb))
        {
            deferred.push(fb);
        }
    }

    (primary, deferred)
}

/// Async search client for JacRed (Torznab + JSON fallback), Nyaa RSS, and AniLibria.
#[derive(Debug, Clone)]
pub struct SearchClient {
    http: Client,
    config: SearchConfig,
    jacred_semaphore: Arc<Semaphore>,
}

impl SearchClient {
    pub fn new(config: SearchConfig) -> Result<Self> {
        let http = build_shared_http_client_with_proxy(
            config.timeout,
            config.connect_timeout,
            config.proxy_url.as_deref(),
        )?;

        Ok(Self {
            http,
            config,
            jacred_semaphore: Arc::new(Semaphore::new(2)),
        })
    }

    pub fn with_client(http: Client, config: SearchConfig) -> Self {
        Self {
            http,
            config,
            jacred_semaphore: Arc::new(Semaphore::new(2)),
        }
    }

    pub fn with_defaults() -> Result<Self> {
        Self::new(SearchConfig::default())
    }

    /// Runs a concurrent search for a single query.
    pub async fn search(&self, options: &SearchOptions) -> Result<SearchReport> {
        self.search_queries(std::slice::from_ref(&options.query), options)
            .await
    }

    /// Searches multiple deduplicated title variants across selected sources in parallel,
    /// deferring cut single-word fallback queries until primary queries return no results,
    /// then deduplicates, ranks, and truncates by `limit`.
    pub async fn search_queries(
        &self,
        queries: &[String],
        options: &SearchOptions,
    ) -> Result<SearchReport> {
        let unique_queries = deduplicate_queries(queries);
        if unique_queries.is_empty() {
            return Err(CoreError::EmptyQuery);
        }

        let sources = if options.sources.is_empty() {
            TrackerSource::all()
        } else {
            options.sources.clone()
        };

        let (primary_queries, fallback_pool) = partition_primary_and_fallback_queries(
            &unique_queries,
            &options.query,
            &options.resolved_titles,
            &options.fallback_queries,
        );

        let mut acc = SearchAccumulator::default();
        self.execute_query_batch(&primary_queries, &sources, &mut acc)
            .await;

        let primary_relevant = rank_and_filter_results(acc.raw_results.clone(), options);
        if primary_relevant.is_empty() && !fallback_pool.is_empty() {
            crate::log_info!(
                LogCategory::Search,
                "SEARCH/FALLBACK",
                "Primary queries yielded 0 relevant torrents; trying {} fallback keyword(s)",
                fallback_pool.len()
            );
            self.execute_query_batch(&fallback_pool, &sources, &mut acc)
                .await;
        }

        let mut source_reports = Vec::with_capacity(sources.len());
        for &source in &sources {
            let ok_cnt = acc.per_source_ok.get(&source).copied().unwrap_or(0);
            let duration_ms = acc.per_source_ms.get(&source).copied().unwrap_or(0);
            let items_for_source = acc.per_source_items.remove(&source).unwrap_or_default();
            let count = deduplicate_results(items_for_source).len();
            let maybe_err = acc.per_source_err.remove(&source);
            let error = if ok_cnt > 0 { None } else { maybe_err.clone() };

            let src_tag = source_short_tag(source);
            if let Some(ref err_msg) = error {
                crate::log_error!(
                    LogCategory::Search,
                    src_tag,
                    "search failed in {duration_ms} ms: {err_msg}"
                );
            } else if let Some(ref partial_err) = maybe_err {
                crate::log_warn!(
                    LogCategory::Search,
                    src_tag,
                    "collected {count} unique torrents in {duration_ms} ms (partial failures: {partial_err})"
                );
            } else {
                crate::log_info!(
                    LogCategory::Search,
                    src_tag,
                    "found {count} unique torrents in {duration_ms} ms"
                );
            }

            source_reports.push(SourceReport {
                name: src_tag.to_owned(),
                count,
                duration_ms,
                error,
            });
        }

        if acc.succeeded_tasks == 0 {
            return Err(CoreError::AllSourcesFailed {
                details: acc.warnings.join("\n"),
            });
        }

        let results = rank_and_filter_results(acc.raw_results, options);
        Ok(SearchReport {
            results,
            warnings: acc.warnings,
            sources: source_reports,
        })
    }

    async fn execute_query_batch(
        &self,
        batch_queries: &[String],
        sources: &[TrackerSource],
        acc: &mut SearchAccumulator,
    ) {
        if batch_queries.is_empty() {
            return;
        }

        let mut join_set = JoinSet::new();
        for &source in sources {
            let source_queries = queries_for_source(source, batch_queries);
            for (idx, q) in source_queries.into_iter().enumerate() {
                let client = self.clone();
                join_set.spawn(async move {
                    if source == TrackerSource::JacRed {
                        if idx > 0 {
                            tokio::time::sleep(Duration::from_millis(150 * idx as u64)).await;
                        }
                        let _permit = client.jacred_semaphore.acquire().await.ok();
                        let started = Instant::now();
                        let res = client.search_jacred(&q).await;
                        let elapsed_ms = started.elapsed().as_millis() as u64;
                        return (source, q, elapsed_ms, res);
                    }

                    let started = Instant::now();
                    let res = match source {
                        TrackerSource::JacRed => unreachable!(),
                        TrackerSource::Nyaa => client.search_nyaa(&q).await,
                        TrackerSource::AniLibria => client.search_anilibria(&q).await,
                    };
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    (source, q, elapsed_ms, res)
                });
            }
        }

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((source, _q, elapsed_ms, Ok(items))) => {
                    acc.succeeded_tasks += 1;
                    *acc.per_source_ok.entry(source).or_insert(0) += 1;
                    let max_ms = acc.per_source_ms.entry(source).or_insert(0);
                    *max_ms = (*max_ms).max(elapsed_ms);
                    acc.per_source_items
                        .entry(source)
                        .or_default()
                        .extend(items.iter().cloned());
                    acc.raw_results.extend(items);
                }
                Ok((source, q, elapsed_ms, Err(err))) => {
                    let err_str = format_error_chain(&err);
                    let max_ms = acc.per_source_ms.entry(source).or_insert(0);
                    *max_ms = (*max_ms).max(elapsed_ms);
                    acc.per_source_err
                        .entry(source)
                        .or_insert_with(|| err_str.clone());
                    acc.warnings.push(format!("{source} ({q}): {err_str}"));
                }
                Err(join_err) => {
                    acc.warnings
                        .push(format!("internal search task error: {join_err}"));
                }
            }
        }
    }

    async fn search_jacred(&self, query: &str) -> Result<Vec<TorrentResult>> {
        if !should_use_jacred_torznab(self.config.jacred_api_key.as_deref()) {
            crate::log_net!(
                "JACRED",
                "skipping Torznab (default/empty API key), querying JSON API directly"
            );
            return self.search_jacred_json(query).await;
        }

        let torznab_url = build_jacred_torznab_url(
            &self.config.jacred_url,
            query,
            self.config.jacred_api_key.as_deref(),
        )
        .map_err(|e| CoreError::AllSourcesFailed {
            details: format!("invalid JacRed URL: {e}"),
        })?;

        crate::log_net!("JACRED", "GET {torznab_url}");
        let started = Instant::now();
        let response = match self
            .http
            .get(torznab_url)
            .header(header::USER_AGENT, &self.config.user_agent)
            .header(
                header::ACCEPT,
                "application/xml, application/rss+xml, text/xml, */*;q=0.8",
            )
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                let ms = started.elapsed().as_millis();
                crate::log_warn!(
                    LogCategory::Search,
                    "JACRED",
                    "Torznab network error ({ms} ms): {} -> fallback JSON API",
                    format_error_chain(&err)
                );
                return self.search_jacred_json(query).await;
            }
        };

        let status = response.status();
        let ms = started.elapsed().as_millis();
        if !status.is_success() {
            let body_preview = response.text().await.unwrap_or_default();
            crate::log_warn!(
                LogCategory::Search,
                "JACRED",
                "Torznab HTTP {status} ({ms} ms): {} -> fallback JSON API",
                snippet_for_log(&body_preview, 180)
            );
            return self.search_jacred_json(query).await;
        }

        let xml = response
            .text()
            .await
            .map_err(|source| CoreError::Network {
                source_name: TrackerSource::JacRed,
                source,
            })?;

        if xml.contains("<error ") {
            crate::log_warn!(
                LogCategory::Search,
                "JACRED",
                "Torznab returned <error> ({ms} ms): {} -> fallback JSON API",
                snippet_for_log(&xml, 180)
            );
            return self.search_jacred_json(query).await;
        }

        match parse_torznab_xml(&xml) {
            Ok(items) if !items.is_empty() => {
                crate::log_info!(
                    LogCategory::Search,
                    "JACRED",
                    "Torznab HTTP {status} ({ms} ms): parsed {} torrents (q={query})",
                    items.len()
                );
                Ok(items)
            }
            Ok(_) => {
                crate::log_info!(
                    LogCategory::Search,
                    "JACRED",
                    "Torznab HTTP {status} ({ms} ms): 0 torrents (q={query}) -> fallback JSON API"
                );
                match self.search_jacred_json(query).await {
                    Ok(json_items) => Ok(json_items),
                    Err(err) => {
                        crate::log_warn!(
                            LogCategory::Search,
                            "JACRED",
                            "JSON fallback after empty Torznab failed: {}",
                            format_error_chain(&err)
                        );
                        Ok(Vec::new())
                    }
                }
            }
            Err(err) => {
                crate::log_warn!(
                    LogCategory::Search,
                    "JACRED",
                    "Torznab XML parse error ({ms} ms): {err}; body='{}' -> fallback JSON API",
                    snippet_for_log(&xml, 180)
                );
                self.search_jacred_json(query).await
            }
        }
    }

    async fn search_jacred_json(&self, query: &str) -> Result<Vec<TorrentResult>> {
        let (_, json_endpoint) = resolve_jacred_endpoints(&self.config.jacred_url);
        let effective_timeout = self.config.jacred_timeout.min(self.config.timeout);
        let mut req = self
            .http
            .get(&json_endpoint)
            .timeout(effective_timeout)
            .header(header::USER_AGENT, &self.config.user_agent)
            .header(header::ACCEPT, "application/json, */*;q=0.8")
            .query(&[("search", query)]);
        if let Some(ref key) = self.config.jacred_api_key
            && !key.trim().is_empty()
        {
            req = req.query(&[("apikey", key.trim())]);
        }

        crate::log_net!(
            "JACRED",
            "GET {json_endpoint}?search={query} (timeout={}s)",
            effective_timeout.as_secs()
        );
        let started = Instant::now();
        let response = req.send().await.map_err(|source| {
            crate::log_error!(
                LogCategory::Net,
                "JACRED",
                "JSON API network error ({} ms): {}",
                started.elapsed().as_millis(),
                format_error_chain(&source)
            );
            CoreError::Network {
                source_name: TrackerSource::JacRed,
                source,
            }
        })?;

        let status = response.status();
        let ms = started.elapsed().as_millis();
        if let Err(err) = response.error_for_status_ref() {
            let body = response.text().await.unwrap_or_default();
            crate::log_error!(
                LogCategory::Net,
                "JACRED",
                "JSON API HTTP {status} ({ms} ms): {}",
                snippet_for_log(&body, 200)
            );
            return Err(CoreError::Network {
                source_name: TrackerSource::JacRed,
                source: err,
            });
        }

        let json = response.text().await.map_err(|source| CoreError::Network {
            source_name: TrackerSource::JacRed,
            source,
        })?;

        match parse_jacred_json(&json) {
            Ok(items) => {
                crate::log_info!(
                    LogCategory::Search,
                    "JACRED",
                    "JSON API HTTP {status} ({ms} ms): parsed {} torrents (q={query})",
                    items.len()
                );
                Ok(items)
            }
            Err(err) => {
                crate::log_error!(
                    LogCategory::Search,
                    "JACRED",
                    "JSON API parse error ({ms} ms): {err}; body='{}'",
                    snippet_for_log(&json, 200)
                );
                Err(err)
            }
        }
    }

    async fn search_nyaa(&self, query: &str) -> Result<Vec<TorrentResult>> {
        let params = [
            ("page", "rss"),
            ("c", self.config.nyaa_category.as_str()),
            ("q", query),
        ];

        let effective_timeout = self.config.nyaa_timeout.min(self.config.timeout);
        crate::log_net!(
            "NYAA",
            "GET {}?page=rss&c={}&q={} (timeout={}s)",
            self.config.nyaa_url,
            self.config.nyaa_category,
            query,
            effective_timeout.as_secs()
        );
        let started = Instant::now();
        let response = self
            .http
            .get(&self.config.nyaa_url)
            .timeout(effective_timeout)
            .header(header::USER_AGENT, &self.config.user_agent)
            .header(
                header::ACCEPT,
                "application/rss+xml, application/xml, text/xml;q=0.9, */*;q=0.8",
            )
            .query(&params)
            .send()
            .await
            .map_err(|source| {
                crate::log_error!(
                    LogCategory::Net,
                    "NYAA",
                    "network error ({} ms): {}",
                    started.elapsed().as_millis(),
                    format_error_chain(&source)
                );
                CoreError::Network {
                    source_name: TrackerSource::Nyaa,
                    source,
                }
            })?;

        let status = response.status();
        let ms = started.elapsed().as_millis();
        if let Err(err) = response.error_for_status_ref() {
            let body = response.text().await.unwrap_or_default();
            crate::log_error!(
                LogCategory::Net,
                "NYAA",
                "HTTP {status} ({ms} ms): {}",
                snippet_for_log(&body, 200)
            );
            return Err(CoreError::Network {
                source_name: TrackerSource::Nyaa,
                source: err,
            });
        }

        let xml = response.text().await.map_err(|source| CoreError::Network {
            source_name: TrackerSource::Nyaa,
            source,
        })?;

        match parse_nyaa_rss_xml(&xml) {
            Ok(items) => {
                crate::log_info!(
                    LogCategory::Search,
                    "NYAA",
                    "HTTP {status} ({ms} ms): parsed {} torrents (q={query})",
                    items.len()
                );
                Ok(items)
            }
            Err(err) => {
                crate::log_error!(
                    LogCategory::Search,
                    "NYAA",
                    "RSS parse error ({ms} ms): {err}; body='{}'",
                    snippet_for_log(&xml, 200)
                );
                Err(err)
            }
        }
    }

    async fn search_anilibria(&self, query: &str) -> Result<Vec<TorrentResult>> {
        let base = self.config.anilibria_url.trim_end_matches('/');
        let search_url = format!("{base}/api/v1/app/search/releases");

        crate::log_net!("ANILIBRIA", "GET {search_url}?query={query}");
        let started = Instant::now();
        let response = self
            .http
            .get(&search_url)
            .header(header::USER_AGENT, &self.config.user_agent)
            .query(&[("query", query)])
            .send()
            .await
            .map_err(|source| {
                crate::log_error!(
                    LogCategory::Net,
                    "ANILIBRIA",
                    "network error ({} ms): {}",
                    started.elapsed().as_millis(),
                    format_error_chain(&source)
                );
                CoreError::Network {
                    source_name: TrackerSource::AniLibria,
                    source,
                }
            })?;

        let status = response.status();
        let ms = started.elapsed().as_millis();
        if let Err(err) = response.error_for_status_ref() {
            let body = response.text().await.unwrap_or_default();
            crate::log_error!(
                LogCategory::Net,
                "ANILIBRIA",
                "HTTP {status} ({ms} ms): {}",
                snippet_for_log(&body, 200)
            );
            return Err(CoreError::Network {
                source_name: TrackerSource::AniLibria,
                source: err,
            });
        }

        let releases_json = response.text().await.map_err(|source| CoreError::Network {
            source_name: TrackerSource::AniLibria,
            source,
        })?;

        let releases: Vec<AniLibriaReleaseStub> =
            serde_json::from_str(&releases_json).map_err(|source| {
                crate::log_error!(
                    LogCategory::Search,
                    "ANILIBRIA",
                    "releases JSON parse error ({ms} ms): {source}; body='{}'",
                    snippet_for_log(&releases_json, 180)
                );
                CoreError::JsonParse {
                    source_name: TrackerSource::AniLibria,
                    source,
                }
            })?;

        if releases.is_empty() {
            crate::log_info!(
                LogCategory::Search,
                "ANILIBRIA",
                "HTTP {status} ({ms} ms): 0 releases (q={query})"
            );
            return Ok(Vec::new());
        }

        let mut join_set = JoinSet::new();
        for release in releases.into_iter().take(ANILIBRIA_MAX_RELEASES) {
            let http = self.http.clone();
            let ua = self.config.user_agent.clone();
            let torrents_url = format!("{base}/api/v1/anime/torrents/release/{}", release.id);
            let release_alt_titles = collect_anilibria_alt_titles(release.name.as_ref());
            join_set.spawn(async move {
                let body = http
                    .get(&torrents_url)
                    .header(header::USER_AGENT, &ua)
                    .send()
                    .await
                    .and_then(|r| r.error_for_status())
                    .map_err(|source| CoreError::Network {
                        source_name: TrackerSource::AniLibria,
                        source,
                    })?
                    .text()
                    .await
                    .map_err(|source| CoreError::Network {
                        source_name: TrackerSource::AniLibria,
                        source,
                    })?;
                let mut items = parse_anilibria_torrents_json(&body)?;
                for item in &mut items {
                    merge_alt_titles(&mut item.alt_titles, &release_alt_titles);
                }
                Ok(items)
            });
        }

        let mut results = Vec::new();
        let mut last_err: Option<CoreError> = None;
        let mut any_ok = false;

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok(mut items)) => {
                    any_ok = true;
                    results.append(&mut items);
                }
                Ok(Err(err)) => {
                    last_err = Some(err);
                }
                Err(_) => {}
            }
        }

        if !any_ok && let Some(err) = last_err {
            crate::log_warn!(
                LogCategory::Search,
                "ANILIBRIA",
                "failed to fetch release torrents: {}",
                format_error_chain(&err)
            );
            return Err(err);
        }

        crate::log_info!(
            LogCategory::Search,
            "ANILIBRIA",
            "HTTP {status} ({} ms): parsed {} torrents (q={query})",
            started.elapsed().as_millis(),
            results.len()
        );
        Ok(results)
    }
}

fn source_short_tag(source: TrackerSource) -> &'static str {
    match source {
        TrackerSource::JacRed => "JACRED",
        TrackerSource::Nyaa => "NYAA",
        TrackerSource::AniLibria => "ANILIBRIA",
    }
}

fn has_cyrillic(text: &str) -> bool {
    text.chars().any(|c| matches!(c, '\u{0400}'..='\u{04FF}'))
}

/// Returns `true` only when a custom JacRed API key (`!= "1"`) is configured.
/// With an empty or default `"1"` key, skips Torznab and queries JSON API `/api/v1.0/torrents` directly.
pub fn should_use_jacred_torznab(api_key: Option<&str>) -> bool {
    let trimmed = api_key.map(str::trim).unwrap_or("");
    !trimmed.is_empty() && trimmed != DEFAULT_JACRED_API_KEY
}

/// Keeps only Latin/romaji queries for `Nyaa` to avoid wasted Cyrillic requests.
pub fn queries_for_source(source: TrackerSource, unique_queries: &[String]) -> Vec<String> {
    match source {
        TrackerSource::Nyaa => {
            let latin: Vec<String> = unique_queries
                .iter()
                .filter(|q| !has_cyrillic(q))
                .take(2)
                .cloned()
                .collect();
            if latin.is_empty() {
                unique_queries.iter().take(1).cloned().collect()
            } else {
                latin
            }
        }
        TrackerSource::JacRed | TrackerSource::AniLibria => unique_queries.to_vec(),
    }
}

/// Strips quality/dubbing/release group tags inside `[...]` and `(...)` for title coverage checks.
fn strip_bracketed_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut square_depth = 0usize;
    let mut round_depth = 0usize;
    for ch in input.chars() {
        match ch {
            '[' => square_depth += 1,
            ']' => {
                if square_depth > 0 {
                    square_depth -= 1;
                    if square_depth == 0 && round_depth == 0 {
                        out.push(' ');
                    }
                }
            }
            '(' => round_depth += 1,
            ')' => {
                if round_depth > 0 {
                    round_depth -= 1;
                    if square_depth == 0 && round_depth == 0 {
                        out.push(' ');
                    }
                }
            }
            _ if square_depth == 0 && round_depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Normalizes text into lowercase alphanumeric words, preserving word order and duplicates.
fn normalized_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter_map(|raw| {
            let lower = raw.to_lowercase();
            (!lower.is_empty()).then_some(lower)
        })
        .collect()
}

fn is_short_phrase_connector(word: &str) -> bool {
    RELEVANCE_SHORT_PREPOSITIONS.contains(&word)
        || (word.chars().all(|c| c.is_alphabetic()) && word.chars().count() <= 2)
}

fn contains_word_phrase(haystack_words: &[String], phrase_words: &[String]) -> bool {
    !phrase_words.is_empty()
        && haystack_words.len() >= phrase_words.len()
        && haystack_words
            .windows(phrase_words.len())
            .any(|window| window == phrase_words)
}

/// Extracts unique normalized significant tokens (`>= 3` chars, excluding stopwords).
fn tokenize_relevance(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for lower in normalized_words(text) {
        if lower.chars().count() >= 3
            && !RELEVANCE_STOPWORDS.contains(&lower.as_str())
            && !tokens.contains(&lower)
        {
            tokens.push(lower);
        }
    }
    tokens
}

/// Extracts short (`< 3` chars) fallback tokens for queries/titles without `>= 3` char words
/// (e.g. `"86"` in `"86: Eighty Six"`).
fn extract_short_fallback_tokens(texts: &[&str]) -> Vec<String> {
    let mut all = Vec::new();
    for text in texts {
        for lower in normalized_words(text) {
            let char_len = lower.chars().count();
            if (1..3).contains(&char_len)
                && !RELEVANCE_SHORT_PREPOSITIONS.contains(&lower.as_str())
                && !all.contains(&lower)
            {
                all.push(lower);
            }
        }
    }

    let has_non_single_digit = all
        .iter()
        .any(|t| !(t.len() == 1 && t.chars().all(|c| c.is_ascii_digit())));
    if has_non_single_digit {
        all.retain(|t| !(t.len() == 1 && t.chars().all(|c| c.is_ascii_digit())));
    }
    all
}

fn collect_all_words(texts: &[&str]) -> Vec<String> {
    let mut words = Vec::new();
    for text in texts {
        for lower in normalized_words(text) {
            if !words.contains(&lower) {
                words.push(lower);
            }
        }
    }
    words
}

/// Strict whole-word equality (no substring or prefix partial matches).
#[inline]
fn tokens_match_relevance(target: &str, candidate: &str) -> bool {
    target == candidate
}

/// Checks whether a candidate matches the user's raw query:
/// - For multi-word queries containing short words/prepositions (e.g. `"Made in Abyss"` or `"U studcoveta"`),
///   checks for the normalized phrase as a contiguous sequence on word boundaries.
/// - Otherwise checks strict whole-word equality for significant tokens (or short tokens like `"86"`).
pub fn matches_query_phrase(candidate_texts: &[&str], query: &str) -> bool {
    let q_words = normalized_words(query);
    if q_words.is_empty() {
        return true;
    }

    if q_words.len() >= 2 && q_words.iter().any(|w| is_short_phrase_connector(w)) {
        return candidate_texts
            .iter()
            .any(|cand| contains_word_phrase(&normalized_words(cand), &q_words));
    }

    let all_cand_words = collect_all_words(candidate_texts);
    let q_sig = tokenize_relevance(query);
    if !q_sig.is_empty() {
        return q_sig
            .iter()
            .any(|target| all_cand_words.iter().any(|cand| cand == target));
    }

    let short = extract_short_fallback_tokens(&[query]);
    if short.is_empty() {
        return true;
    }
    short
        .iter()
        .any(|target| all_cand_words.iter().any(|cand| cand == target))
}

/// Checks whether candidate torrent metadata strongly matches at least one resolved title from
/// `resolved_titles`:
/// 1. `>= 2` significant tokens (`>= 3` chars, non-stopword) of one resolved title match strictly; OR
/// 2. That resolved title itself has only 1 significant token and it matches strictly; OR
/// 3. In a cleaned candidate title (stripped of `[...]` / `(...)` tags), 1 significant token from
///    a resolved title matches and covers `>= 50%` of the cleaned candidate's significant words
///    (preserving short releases like `Frieren [1080p]` and `86 [1080p]`).
pub fn matches_resolved_titles(candidate_texts: &[&str], resolved_titles: &[String]) -> bool {
    if resolved_titles.is_empty() {
        return false;
    }

    let all_cand_words = collect_all_words(candidate_texts);
    let cleaned_texts: Vec<String> = candidate_texts
        .iter()
        .map(|t| strip_bracketed_tags(t))
        .collect();
    let cleaned_sig_sets: Vec<Vec<String>> = cleaned_texts
        .iter()
        .map(|c| tokenize_relevance(c))
        .filter(|s| !s.is_empty())
        .collect();

    for res_title in resolved_titles {
        let res_sig = tokenize_relevance(res_title);
        let res_short = extract_short_fallback_tokens(&[res_title.as_str()]);

        if !res_sig.is_empty() {
            let total_matched = res_sig
                .iter()
                .filter(|target| {
                    all_cand_words
                        .iter()
                        .any(|cand| tokens_match_relevance(target, cand))
                })
                .count();

            if total_matched >= 2 || (res_sig.len() == 1 && total_matched == 1) {
                return true;
            }

            if cleaned_sig_sets.iter().any(|cand_sig| {
                let cand_matched = cand_sig
                    .iter()
                    .filter(|cand| res_sig.iter().any(|target| tokens_match_relevance(target, cand)))
                    .count();
                cand_matched >= 1 && cand_matched * 2 >= cand_sig.len()
            }) {
                return true;
            }

            // Support short numeric/code releases like "86 [1080p]" against "86: Eighty Six".
            if !res_short.is_empty() {
                for cleaned in &cleaned_texts {
                    let mut clean_meaningful = tokenize_relevance(cleaned);
                    clean_meaningful.extend(extract_short_fallback_tokens(&[cleaned.as_str()]));
                    if !clean_meaningful.is_empty()
                        && clean_meaningful.iter().all(|w| {
                            res_short.iter().any(|s| s == w) || res_sig.iter().any(|t| t == w)
                        })
                    {
                        return true;
                    }
                }
            }
        } else if !res_short.is_empty()
            && res_short
                .iter()
                .any(|target| all_cand_words.iter().any(|cand| cand == target))
        {
            return true;
        }
    }

    false
}

/// Counts matched significant/short whole-word tokens across `query` and `resolved_titles`
/// for sorting tie-breaks.
pub fn relevance_match_score(
    candidate_texts: &[&str],
    query: &str,
    resolved_titles: &[String],
) -> usize {
    let mut significant = Vec::new();
    for src in resolved_titles.iter().map(String::as_str).chain(std::iter::once(query)) {
        for tok in tokenize_relevance(src) {
            if !significant.contains(&tok) {
                significant.push(tok);
            }
        }
    }

    let candidate_words = collect_all_words(candidate_texts);
    if !significant.is_empty() {
        return significant
            .iter()
            .filter(|target| {
                candidate_words
                    .iter()
                    .any(|cand| tokens_match_relevance(target, cand))
            })
            .count();
    }

    let sources: Vec<&str> = resolved_titles
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(query))
        .collect();
    extract_short_fallback_tokens(&sources)
        .iter()
        .filter(|target| candidate_words.iter().any(|cand| cand == *target))
        .count()
}

/// Returns `true` when `candidate_texts` strongly matches `resolved_titles` OR (when no
/// `resolved_titles` match) passes the exact-phrase/whole-word query check.
pub fn is_relevant_torrent(
    candidate_texts: &[&str],
    query: &str,
    resolved_titles: &[String],
) -> bool {
    if resolved_titles.is_empty() {
        return matches_query_phrase(candidate_texts, query);
    }
    matches_resolved_titles(candidate_texts, resolved_titles)
        || matches_query_phrase(candidate_texts, query)
}

fn torrent_candidate_texts(result: &TorrentResult) -> Vec<&str> {
    let mut texts = Vec::with_capacity(1 + result.alt_titles.len());
    texts.push(result.title.as_str());
    for alt in &result.alt_titles {
        texts.push(alt.as_str());
    }
    texts
}

/// Deduplicates, filters, sorts by language/pack/relevance/seeder priority, and applies `limit`.
pub fn rank_and_filter_results(
    raw_results: Vec<TorrentResult>,
    options: &SearchOptions,
) -> Vec<TorrentResult> {
    let mut results = deduplicate_results(raw_results);
    results.retain(|r| r.seeders >= options.min_seeders && r.best_source_uri().is_some());

    let before_relevance = results.len();
    if !options.resolved_titles.is_empty() {
        let resolved_hits: Vec<bool> = results
            .iter()
            .map(|r| {
                let candidates = torrent_candidate_texts(r);
                matches_resolved_titles(&candidates, &options.resolved_titles)
            })
            .collect();

        if resolved_hits.iter().any(|&matched| matched) {
            let mut flags = resolved_hits.into_iter();
            results.retain(|_| flags.next().unwrap_or(false));
        } else {
            results.retain(|r| {
                let candidates = torrent_candidate_texts(r);
                matches_query_phrase(&candidates, &options.query)
            });
        }
    } else {
        results.retain(|r| {
            let candidates = torrent_candidate_texts(r);
            matches_query_phrase(&candidates, &options.query)
        });
    }
    let dropped_count = before_relevance.saturating_sub(results.len());
    if dropped_count > 0 {
        crate::log_info!(
            LogCategory::Search,
            "SEARCH/FILTER",
            "Dropped {dropped_count} irrelevant torrents"
        );
    }

    if let Some(target_season) = options.target_season {
        let before_count = results.len();
        if target_season >= 2 {
            results.retain(|r| detect_season_marker(&r.title) == Some(target_season));
        } else if target_season == 1 {
            results.retain(|r| !matches!(detect_season_marker(&r.title), Some(n) if n >= 2));
        }
        let filtered_count = before_count.saturating_sub(results.len());
        if filtered_count > 0 {
            crate::log_info!(
                LogCategory::Search,
                "SEARCH/SEASON",
                "Filtered {filtered_count} torrent(s) mismatched with target_season={target_season}"
            );
        }
    }

    if !options.include_single_episodes && results.iter().any(|r| !r.is_single_episode) {
        results.retain(|r| !r.is_single_episode);
    }

    results.sort_by(|a, b| {
        let a_rel = relevance_match_score(
            &torrent_candidate_texts(a),
            &options.query,
            &options.resolved_titles,
        );
        let b_rel = relevance_match_score(
            &torrent_candidate_texts(b),
            &options.query,
            &options.resolved_titles,
        );
        if options.prefer_russian {
            b.has_russian
                .cmp(&a.has_russian)
                .then_with(|| (!b.is_single_episode).cmp(&(!a.is_single_episode)))
                .then_with(|| b_rel.cmp(&a_rel))
                .then_with(|| b.seeders.cmp(&a.seeders))
                .then_with(|| b.size_bytes.cmp(&a.size_bytes))
                .then_with(|| a.title.cmp(&b.title))
        } else {
            (!b.is_single_episode)
                .cmp(&(!a.is_single_episode))
                .then_with(|| b_rel.cmp(&a_rel))
                .then_with(|| b.seeders.cmp(&a.seeders))
                .then_with(|| b.size_bytes.cmp(&a.size_bytes))
                .then_with(|| a.title.cmp(&b.title))
        }
    });

    if options.limit > 0 && results.len() > options.limit {
        results.truncate(options.limit);
    }

    results
}

/// Returns true when the torrent contains Russian audio/subtitles or comes from a Russian tracker.
pub fn detect_has_russian(tracker: &str, title: &str) -> bool {
    let tracker_lower = tracker.to_ascii_lowercase();
    if RUSSIAN_TRACKERS
        .iter()
        .any(|known| tracker_lower.contains(known))
    {
        return true;
    }

    if title.chars().any(|c| matches!(c, '\u{0400}'..='\u{04FF}')) {
        return true;
    }

    title
        .split(|c: char| !c.is_alphanumeric())
        .any(|token| {
            let lower = token.to_ascii_lowercase();
            RUSSIAN_TITLE_TOKENS.contains(&lower.as_str())
        })
}

/// Returns true for single-episode releases (` - 08 `, `S02E09`, `E08`, `[08]`)
/// as opposed to season packs (`01-28`, `1-28`, `Season 02`).
pub fn detect_is_single_episode(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();

    if contains_pack_indicator(&lower) {
        return false;
    }

    has_single_episode_marker(title, &lower)
}

fn contains_pack_indicator(lower: &str) -> bool {
    if lower.contains(" of ")
        || lower.contains("complete")
        || lower.contains("batch")
        || RU_PACK_MARKERS.iter().any(|m| lower.contains(m))
    {
        return true;
    }

    extract_episode_range_bounds(lower).is_some()
}

fn has_single_episode_marker(original: &str, lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let len = bytes.len();

    // 1. SxxExx / E08 / EP08
    let mut i = 0;
    while i < len {
        let is_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if is_boundary && bytes[i] == b's' {
            let mut j = i + 1;
            let s_start = j;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > s_start
                && j < len
                && bytes[j] == b'e'
                && lower
                    .get(j + 1..)
                    .is_some_and(is_single_ep_digits_at)
            {
                return true;
            }
        }
        if is_boundary
            && bytes[i] == b'e'
            && let Some(slice) = lower.get(i..)
        {
            let after = if let Some(r) = slice.strip_prefix("ep") {
                Some(r.trim_start_matches(['.', ' ', '_']))
            } else if let Some(r) = slice.strip_prefix('e')
                && r.as_bytes().first().is_some_and(u8::is_ascii_digit)
            {
                Some(r)
            } else {
                None
            };
            if let Some(rest) = after
                && is_single_ep_digits_at(rest)
            {
                return true;
            }
        }
        i += 1;
    }

    // 2. Classic anime episode marker: ` - 08 `, ` - 09v2 `, ` - 37 [1080p]`
    let mut search_end = original.len();
    while let Some(prefix) = original.get(..search_end)
        && let Some(pos) = prefix.rfind(" - ")
    {
        let after = original.get(pos + 3..).unwrap_or("").trim_start();
        if is_single_ep_digits_at(&after.to_ascii_lowercase()) {
            return true;
        }
        search_end = pos;
    }

    // 3. Single bracketed episode number: `[08]` or `[08v2]`
    let mut rest = original;
    while let Some(open) = rest.find('[') {
        let Some(after_open) = rest.get(open + 1..) else {
            break;
        };
        let Some(close) = after_open.find(']') else {
            break;
        };
        let inside = after_open
            .get(..close)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !inside.is_empty() && inside.len() <= 6 {
            let num_part = inside.split('v').next().unwrap_or(&inside);
            if !num_part.is_empty()
                && num_part.bytes().all(|b| b.is_ascii_digit())
                && let Ok(val) = num_part.parse::<u32>()
                && (1..=1500).contains(&val)
                && !matches!(val, 240 | 360 | 480 | 576 | 720 | 1080)
            {
                return true;
            }
        }
        rest = after_open.get(close + 1..).unwrap_or("");
    }

    false
}

fn is_single_ep_digits_at(lower_rest: &str) -> bool {
    let bytes = lower_rest.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return false;
    }
    let mut end = 0;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == 0 || end > 4 {
        return false;
    }
    let Some(val) = lower_rest.get(..end).and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    if val == 0 || val > 1500 {
        return false;
    }

    let trailing = lower_rest.get(end..).unwrap_or("");
    if trailing.starts_with('p')
        || trailing.starts_with("bit")
        || trailing.starts_with("fps")
        || trailing.starts_with('k')
        || trailing.starts_with('x')
    {
        return false;
    }

    match trailing.chars().next() {
        None => true,
        Some('v') => trailing.as_bytes().get(1).is_some_and(u8::is_ascii_digit),
        Some(c) => matches!(c, ' ' | '.' | '_' | '[' | ']' | '(' | ')' | '|' | '~'),
    }
}

/// Returns `(torznab_url, json_torrents_url)` for a base or explicit JacRed URL.
pub fn resolve_jacred_endpoints(configured_url: &str) -> (String, String) {
    let trimmed = configured_url.trim().trim_end_matches('/');
    if let Some(base) = trimmed.strip_suffix("/torznab/api") {
        let base = base.trim_end_matches('/');
        return (trimmed.to_owned(), format!("{base}/api/v1.0/torrents"));
    }
    if let Some(base) = trimmed.strip_suffix("/api/v1.0/torrents") {
        let base = base.trim_end_matches('/');
        return (format!("{base}/torznab/api"), trimmed.to_owned());
    }
    (
        format!("{trimmed}/torznab/api"),
        format!("{trimmed}/api/v1.0/torrents"),
    )
}

/// Builds a Torznab search URL with `t=search`, `q=...`, `cat=5070` (Anime), and optional `apikey`.
pub fn build_jacred_torznab_url(
    configured_url: &str,
    query: &str,
    api_key: Option<&str>,
) -> std::result::Result<Url, url::ParseError> {
    let (torznab_endpoint, _) = resolve_jacred_endpoints(configured_url);
    let mut url = Url::parse(&torznab_endpoint)?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("t", "search");
        pairs.append_pair("cat", "5070");
        pairs.append_pair("q", query);
        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            pairs.append_pair("apikey", key);
        }
    }
    Ok(url)
}

#[derive(Debug, Deserialize)]
struct JacRedTorrentItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    tracker: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    sid: Option<u32>,
    #[serde(default)]
    pir: Option<u32>,
    #[serde(default)]
    magnet: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, rename = "createTime")]
    create_time: Option<String>,
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    category: Option<String>,
}

/// Parses native JacRed JSON response (`/api/v1.0/torrents`).
/// Supports arrays, empty `{}` objects, and `{"results": [...]}` / `{"torrents": [...]}` wrappers.
pub fn parse_jacred_json(json: &str) -> Result<Vec<TorrentResult>> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|source| CoreError::JsonParse {
            source_name: TrackerSource::JacRed,
            source,
        })?;

    let raw_items: Vec<JacRedTorrentItem> = match value {
        serde_json::Value::Null => return Ok(Vec::new()),
        serde_json::Value::Array(arr) => {
            serde_json::from_value(serde_json::Value::Array(arr)).map_err(|source| {
                CoreError::JsonParse {
                    source_name: TrackerSource::JacRed,
                    source,
                }
            })?
        }
        serde_json::Value::Object(ref map) => {
            if map.is_empty() {
                return Ok(Vec::new());
            }
            let maybe_list = map
                .get("results")
                .or_else(|| map.get("torrents"))
                .cloned();
            match maybe_list {
                Some(serde_json::Value::Array(arr)) => {
                    serde_json::from_value(serde_json::Value::Array(arr)).map_err(|source| {
                        CoreError::JsonParse {
                            source_name: TrackerSource::JacRed,
                            source,
                        }
                    })?
                }
                _ => return Ok(Vec::new()),
            }
        }
        other => {
            match serde_json::from_value::<Vec<JacRedTorrentItem>>(other) {
                Ok(v) => v,
                Err(source) => {
                    return Err(CoreError::JsonParse {
                        source_name: TrackerSource::JacRed,
                        source,
                    });
                }
            }
        }
    };

    let mut results = Vec::with_capacity(raw_items.len());
    for item in raw_items {
        if !is_anime_jacred_item(&item) {
            continue;
        }
        let title = item.title.trim().to_owned();
        if title.is_empty() {
            continue;
        }
        let magnet_uri = item
            .magnet
            .map(|s| s.trim().to_owned())
            .filter(|s| s.starts_with("magnet:"));
        let info_hash = magnet_uri
            .as_deref()
            .and_then(extract_info_hash_from_magnet);
        let torrent_url = item
            .url
            .map(|s| s.trim().to_owned())
            .filter(|s| is_http_url(s) && s.to_ascii_lowercase().ends_with(".torrent"));
        let tracker = item
            .tracker
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "jacred".to_owned());

        let has_russian = detect_has_russian(&tracker, &title);
        let is_single_episode = detect_is_single_episode(&title);

        results.push(TorrentResult {
            title,
            size_bytes: item.size.unwrap_or(0),
            seeders: item.sid.unwrap_or(0),
            leechers: item.pir,
            tracker,
            source: TrackerSource::JacRed,
            info_hash,
            magnet_uri,
            torrent_url,
            publish_date: item.create_time,
            has_russian,
            is_single_episode,
            alt_titles: Vec::new(),
        });
    }

    Ok(results)
}

fn is_anime_jacred_item(item: &JacRedTorrentItem) -> bool {
    if !item.types.is_empty() {
        return item
            .types
            .iter()
            .any(|t| t.eq_ignore_ascii_case("anime") || t.eq_ignore_ascii_case("mult"));
    }
    if let Some(ref cat) = item.category {
        let lower = cat.to_ascii_lowercase();
        if !lower.is_empty() && !lower.contains("anime") && !lower.contains(RU_ANIME_MARKER) {
            return false;
        }
    }
    true
}

#[derive(Debug, Deserialize)]
struct AniLibriaReleaseStub {
    id: u64,
    #[serde(default)]
    name: Option<AniLibriaReleaseName>,
}

#[derive(Debug, Deserialize)]
struct AniLibriaReleaseName {
    #[serde(default)]
    main: Option<String>,
    #[serde(default)]
    english: Option<String>,
}

fn collect_anilibria_alt_titles(name: Option<&AniLibriaReleaseName>) -> Vec<String> {
    let Some(name) = name else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in [name.main.as_deref(), name.english.as_deref()]
        .into_iter()
        .flatten()
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn merge_alt_titles(target: &mut Vec<String>, extra: &[String]) {
    for raw in extra {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !target.iter().any(|existing| existing == trimmed) {
            target.push(trimmed.to_owned());
        }
    }
}

#[derive(Debug, Deserialize)]
struct AniLibriaTorrentItem {
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    magnet: Option<String>,
    #[serde(default)]
    seeders: Option<u32>,
    #[serde(default)]
    leechers: Option<u32>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    release: Option<AniLibriaReleaseStub>,
}

/// Parses AniLibria v1 API response (`/api/v1/anime/torrents/release/{id}`).
pub fn parse_anilibria_torrents_json(json: &str) -> Result<Vec<TorrentResult>> {
    let items: Vec<AniLibriaTorrentItem> =
        serde_json::from_str(json).map_err(|source| CoreError::JsonParse {
            source_name: TrackerSource::AniLibria,
            source,
        })?;

    let mut results = Vec::with_capacity(items.len());
    for item in items {
        let title = item
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                item.filename
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|f| f.strip_suffix(".torrent").unwrap_or(f).to_owned())
            })
            .or_else(|| {
                let rel_name = item.release.as_ref().and_then(|r| {
                    r.name.as_ref().and_then(|n| {
                        n.main
                            .as_deref()
                            .or(n.english.as_deref())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                })?;
                let ep_desc = item
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                Some(match ep_desc {
                    Some(ep) => format!("{rel_name} [{ep}]"),
                    None => rel_name.to_owned(),
                })
            });

        let Some(title) = title else {
            continue;
        };

        let mut magnet_uri = item
            .magnet
            .map(|s| s.trim().to_owned())
            .filter(|s| s.starts_with("magnet:"));
        let info_hash = item
            .hash
            .as_deref()
            .and_then(normalize_info_hash)
            .or_else(|| {
                magnet_uri
                    .as_deref()
                    .and_then(extract_info_hash_from_magnet)
            });

        if magnet_uri.is_none()
            && let Some(ref hash) = info_hash
        {
            magnet_uri = Some(build_magnet_uri(hash, &title));
        }

        let tracker = "[anilibria]".to_owned();
        let has_russian = detect_has_russian(&tracker, &title);
        let is_single_episode = detect_is_single_episode(&title);
        let alt_titles =
            collect_anilibria_alt_titles(item.release.as_ref().and_then(|r| r.name.as_ref()));

        results.push(TorrentResult {
            title,
            size_bytes: item.size.unwrap_or(0),
            seeders: item.seeders.unwrap_or(0),
            leechers: item.leechers,
            tracker,
            source: TrackerSource::AniLibria,
            info_hash,
            magnet_uri,
            torrent_url: None,
            publish_date: item.created_at,
            has_russian,
            is_single_episode,
            alt_titles,
        });
    }

    Ok(results)
}

/// Parses Torznab XML response (JacRed / Jackett / Prowlarr).
pub fn parse_torznab_xml(xml: &str) -> Result<Vec<TorrentResult>> {
    let doc = Document::parse(xml.trim_start()).map_err(|source| CoreError::XmlParse {
        source_name: TrackerSource::JacRed,
        source,
    })?;

    let mut results = Vec::new();
    for item in doc.descendants().filter(|n| n.has_tag_name("item")) {
        if let Some(parsed) = parse_torznab_item(item) {
            results.push(parsed);
        }
    }

    Ok(results)
}

fn parse_torznab_item(item: Node<'_, '_>) -> Option<TorrentResult> {
    let title = child_text(item, "title")?.trim().to_owned();
    if title.is_empty() {
        return None;
    }

    let link = child_text(item, "link").map(|s| s.trim().to_owned());
    let guid = child_text(item, "guid").map(|s| s.trim().to_owned());
    let publish_date = child_text(item, "pubDate").map(|s| s.trim().to_owned());

    let tracker = child_text(item, "jackettindexer")
        .or_else(|| child_text(item, "tracker"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "jacred".to_owned());

    let mut size_bytes = child_text(item, "size")
        .map(parse_human_size)
        .unwrap_or(0);
    let mut seeders: u32 = 0;
    let mut peers: Option<u32> = None;
    let mut leechers: Option<u32> = None;
    let mut info_hash: Option<String> = None;
    let mut magnet_uri: Option<String> = None;
    let mut torrent_url: Option<String> = None;

    for child in item.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "enclosure" => {
                if let Some(url) = child.attribute("url").map(str::trim) {
                    if url.starts_with("magnet:") && magnet_uri.is_none() {
                        magnet_uri = Some(url.to_owned());
                    } else if is_http_url(url) && torrent_url.is_none() {
                        torrent_url = Some(url.to_owned());
                    }
                }
                if size_bytes == 0
                    && let Some(len) = child.attribute("length")
                {
                    size_bytes = parse_human_size(len);
                }
            }
            "attr" => {
                let Some(name) = child.attribute("name") else {
                    continue;
                };
                let Some(value) = child.attribute("value").map(str::trim) else {
                    continue;
                };
                if value.is_empty() {
                    continue;
                }

                match name {
                    "seeders" => {
                        if let Ok(v) = value.parse::<u32>() {
                            seeders = v;
                        }
                    }
                    "leechers" => {
                        if let Ok(v) = value.parse::<u32>() {
                            leechers = Some(v);
                        }
                    }
                    "peers" => {
                        if let Ok(v) = value.parse::<u32>() {
                            peers = Some(v);
                        }
                    }
                    "size" => {
                        let parsed = parse_human_size(value);
                        if parsed > 0 {
                            size_bytes = parsed;
                        }
                    }
                    "infohash" => {
                        info_hash = normalize_info_hash(value);
                    }
                    "magneturl" if value.starts_with("magnet:") => {
                        magnet_uri = Some(value.to_owned());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if magnet_uri.is_none() {
        if let Some(ref l) = link
            && l.starts_with("magnet:")
        {
            magnet_uri = Some(l.clone());
        } else if let Some(ref g) = guid
            && g.starts_with("magnet:")
        {
            magnet_uri = Some(g.clone());
        }
    }

    if torrent_url.is_none()
        && let Some(ref l) = link
        && is_http_url(l)
    {
        torrent_url = Some(l.clone());
    }

    if info_hash.is_none()
        && let Some(ref magnet) = magnet_uri
    {
        info_hash = extract_info_hash_from_magnet(magnet);
    }

    if magnet_uri.is_none()
        && let Some(ref hash) = info_hash
    {
        magnet_uri = Some(build_magnet_uri(hash, &title));
    }

    if leechers.is_none()
        && let Some(p) = peers
    {
        leechers = Some(p.saturating_sub(seeders));
    }

    let has_russian = detect_has_russian(&tracker, &title);
    let is_single_episode = detect_is_single_episode(&title);

    Some(TorrentResult {
        title,
        size_bytes,
        seeders,
        leechers,
        tracker,
        source: TrackerSource::JacRed,
        info_hash,
        magnet_uri,
        torrent_url,
        publish_date,
        has_russian,
        is_single_episode,
        alt_titles: Vec::new(),
    })
}

/// Parses Nyaa RSS XML feed (`https://nyaa.si/?page=rss&c=1_2&q=...`).
pub fn parse_nyaa_rss_xml(xml: &str) -> Result<Vec<TorrentResult>> {
    let doc = Document::parse(xml.trim_start()).map_err(|source| CoreError::XmlParse {
        source_name: TrackerSource::Nyaa,
        source,
    })?;

    let mut results = Vec::new();
    for item in doc.descendants().filter(|n| n.has_tag_name("item")) {
        if let Some(parsed) = parse_nyaa_item(item) {
            results.push(parsed);
        }
    }

    Ok(results)
}

fn parse_nyaa_item(item: Node<'_, '_>) -> Option<TorrentResult> {
    let title = child_text(item, "title")?.trim().to_owned();
    if title.is_empty() {
        return None;
    }

    let torrent_url = child_text(item, "link")
        .map(|s| s.trim().to_owned())
        .filter(|s| is_http_url(s));
    let publish_date = child_text(item, "pubDate").map(|s| s.trim().to_owned());

    let seeders = child_text(item, "seeders")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let leechers = child_text(item, "leechers").and_then(|s| s.trim().parse::<u32>().ok());
    let size_bytes = child_text(item, "size")
        .map(parse_human_size)
        .unwrap_or(0);
    let info_hash = child_text(item, "infoHash").and_then(normalize_info_hash);

    let magnet_uri = info_hash
        .as_deref()
        .map(|hash| build_magnet_uri(hash, &title));

    let tracker = "nyaa.si".to_owned();
    let has_russian = detect_has_russian(&tracker, &title);
    let is_single_episode = detect_is_single_episode(&title);

    Some(TorrentResult {
        title,
        size_bytes,
        seeders,
        leechers,
        tracker,
        source: TrackerSource::Nyaa,
        info_hash,
        magnet_uri,
        torrent_url,
        publish_date,
        has_russian,
        is_single_episode,
        alt_titles: Vec::new(),
    })
}

fn child_text<'a>(node: Node<'a, 'a>, local_name: &str) -> Option<&'a str> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == local_name)
        .and_then(|n| n.text())
}

fn is_http_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

fn normalize_info_hash(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let is_valid_hex = trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit());
    let is_valid_base32 = trimmed.len() == 32
        && trimmed
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7'));

    if is_valid_hex || is_valid_base32 {
        Some(trimmed)
    } else {
        None
    }
}

/// Extracts InfoHash from a magnet URI (`xt=urn:btih:...`).
pub fn extract_info_hash_from_magnet(magnet: &str) -> Option<String> {
    let lower = magnet.to_ascii_lowercase();
    let marker = "xt=urn:btih:";
    let start = lower.find(marker)? + marker.len();
    let rest = lower.get(start..)?;
    let hash_part = rest.split('&').next().unwrap_or(rest);
    normalize_info_hash(hash_part)
}

/// Builds a magnet URI from InfoHash and release title with public trackers.
pub fn build_magnet_uri(info_hash: &str, title: &str) -> String {
    let encoded_name: String = url::form_urlencoded::byte_serialize(title.as_bytes()).collect();
    let mut uri = format!("magnet:?xt=urn:btih:{info_hash}&dn={encoded_name}");

    for tracker in DEFAULT_PUBLIC_TRACKERS {
        let encoded_tr: String = url::form_urlencoded::byte_serialize(tracker.as_bytes()).collect();
        uri.push_str("&tr=");
        uri.push_str(&encoded_tr);
    }

    uri
}

/// Parses a size from byte count (`"1460985071"`) or human-readable string (`"1.4 GiB"`, `"350 MB"`).
pub fn parse_human_size(raw: &str) -> u64 {
    let cleaned = raw.trim().replace(',', "");
    if cleaned.is_empty() {
        return 0;
    }

    if let Ok(plain) = cleaned.parse::<u64>() {
        return plain;
    }

    let mut parts = cleaned.split_whitespace();
    let Some(num_str) = parts.next() else {
        return 0;
    };
    let Ok(value) = num_str.parse::<f64>() else {
        return 0;
    };
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }

    let unit = parts.next().unwrap_or("b").to_ascii_lowercase();
    let multiplier: f64 = match unit.as_str() {
        "b" | "byte" | "bytes" => 1.0,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "kb" => 1_000.0,
        "mb" => 1_000_000.0,
        "gb" => 1_000_000_000.0,
        "tb" => 1_000_000_000_000.0,
        _ => 1.0,
    };

    (value * multiplier).round() as u64
}

fn deduplicate_results(items: Vec<TorrentResult>) -> Vec<TorrentResult> {
    let mut merged: Vec<TorrentResult> = Vec::with_capacity(items.len());
    let mut by_hash: HashMap<String, usize> = HashMap::new();

    for item in items {
        let Some(ref hash) = item.info_hash else {
            merged.push(item);
            continue;
        };

        if let Some(&idx) = by_hash.get(hash) {
            let existing = &mut merged[idx];
            let prefer_incoming = item.seeders > existing.seeders
                || (item.seeders == existing.seeders
                    && item.source == TrackerSource::AniLibria
                    && existing.source != TrackerSource::AniLibria);

            if prefer_incoming {
                let fallback_magnet = existing.magnet_uri.take();
                let fallback_torrent = existing.torrent_url.take();
                let prev_alt_titles = std::mem::take(&mut existing.alt_titles);
                let prev_rus = existing.has_russian;
                *existing = item;
                existing.has_russian = existing.has_russian || prev_rus;
                merge_alt_titles(&mut existing.alt_titles, &prev_alt_titles);
                if existing.magnet_uri.is_none() {
                    existing.magnet_uri = fallback_magnet;
                }
                if existing.torrent_url.is_none() {
                    existing.torrent_url = fallback_torrent;
                }
            } else {
                existing.has_russian = existing.has_russian || item.has_russian;
                merge_alt_titles(&mut existing.alt_titles, &item.alt_titles);
                if existing.magnet_uri.is_none() {
                    existing.magnet_uri = item.magnet_uri;
                }
                if existing.torrent_url.is_none() {
                    existing.torrent_url = item.torrent_url;
                }
            }
        } else {
            let idx = merged.len();
            by_hash.insert(hash.clone(), idx);
            merged.push(item);
        }
    }

    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_human_sizes() {
        assert_eq!(parse_human_size("1460985071"), 1_460_985_071);
        assert_eq!(parse_human_size("1.5 GiB"), 1_610_612_736);
        assert_eq!(parse_human_size("350.0 MiB"), 367_001_600);
        assert_eq!(parse_human_size("2 GB"), 2_000_000_000);
        assert_eq!(parse_human_size("512 KiB"), 524_288);
        assert_eq!(parse_human_size("120 Bytes"), 120);
        assert_eq!(parse_human_size("invalid"), 0);
    }

    #[test]
    fn builds_jacred_torznab_url_with_apikey_and_resolves_json_fallback() {
        let url = build_jacred_torznab_url("https://api.jacred.su", "Frieren", Some("1")).unwrap();
        assert_eq!(
            url.as_str(),
            "https://api.jacred.su/torznab/api?t=search&cat=5070&q=Frieren&apikey=1"
        );

        let url_from_full = build_jacred_torznab_url(
            "https://api.jacred.su/torznab/api",
            "Sousou no Frieren",
            Some("my-key"),
        )
        .unwrap();
        assert!(url_from_full.as_str().contains("apikey=my-key"));

        let (torznab, json) = resolve_jacred_endpoints("https://api.jacred.su/torznab/api");
        assert_eq!(torznab, "https://api.jacred.su/torznab/api");
        assert_eq!(json, "https://api.jacred.su/api/v1.0/torrents");
    }

    #[test]
    fn parses_jacred_json_empty_object_and_filters_non_anime() {
        assert!(parse_jacred_json("{}").unwrap().is_empty());
        assert!(parse_jacred_json("[]").unwrap().is_empty());
        assert!(parse_jacred_json(r#"{"results":[]}"#).unwrap().is_empty());

        let json = r#"[
          {
            "tracker": "rutor",
            "title": "Home Alone (1990)",
            "size": 7000000000,
            "sid": 99,
            "pir": 2,
            "magnet": "magnet:?xt=urn:btih:1111111111111111111111111111111111111111",
            "types": ["movie"]
          },
          {
            "tracker": "rutracker",
            "url": "https://rutracker.org/forum/viewtopic.php?t=6475583",
            "title": "Sousou no Frieren [1-28] [RUS(int), ENG, JAP+Sub]",
            "size": 11940009082,
            "createTime": "2024-01-23T21:28:00",
            "sid": 22,
            "pir": 1,
            "magnet": "magnet:?xt=urn:btih:97CD8222D8C223D195E2D2FA3E4542135820FFA3&tr=http%3A%2F%2Fbt.t-ru.org%2Fann%3Fmagnet",
            "types": ["anime"]
          }
        ]"#;

        let items = parse_jacred_json(json).unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.tracker, "rutracker");
        assert!(item.has_russian);
        assert!(!item.is_single_episode);
        assert_eq!(item.seeders, 22);
    }

    #[test]
    fn classifies_russian_and_single_episode_accurately() {
        assert!(detect_has_russian("rutracker", "Sousou no Frieren"));
        assert!(detect_has_russian("[anilibria]", "Sousou no Frieren"));
        assert!(detect_has_russian("knaben", "Frieren [RUS(int), JAP+Sub]"));
        assert!(!detect_has_russian("nyaa.si", "[SubsPlease] Naruto - 08 (1080p).mkv"));

        // Single episodes
        assert!(detect_is_single_episode(
            "[Erai-raws] Sousou no Frieren 2nd Season - 08 [1080p][Multi-Sub]"
        ));
        assert!(detect_is_single_episode(
            "[SubsPlease] Sousou no Frieren S2 - 09v2 (1080p)"
        ));
        assert!(detect_is_single_episode("Steins;Gate 0 - 08 (1080p).mkv"));
        assert!(detect_is_single_episode(
            "[Judas] Sousou no Frieren - S02E09 [1080p]"
        ));
        assert!(detect_is_single_episode("Frieren E08 [1080p]"));
        assert!(detect_is_single_episode("[AniLibria] Frieren [08] [1080p]"));
        assert!(detect_is_single_episode(
            "Sousou no Frieren - 08 [1080p]"
        ));

        // Seasons and batch packs
        assert!(!detect_is_single_episode(
            "Sousou no Frieren - AniLiberty.TOP [WEBRip 1080p][HEVC][1-28]"
        ));
        assert!(!detect_is_single_episode(
            "Frieren (TV-1) [28+11 of 28+11] [RUS(int)]"
        ));
        assert!(!detect_is_single_episode(
            "Frieren [1-4 of 28] [RUS]"
        ));
        assert!(!detect_is_single_episode(
            "[AUTISM] Sousou no Frieren - S01v2 (BD Remux 1080p)"
        ));
        assert!(!detect_is_single_episode(
            "[Judas] Sousou no Frieren (Season 02) [1080p]"
        ));
    }

    #[test]
    fn ranks_russian_packs_above_high_seeder_nyaa_single_episodes() {
        let single_nyaa = TorrentResult {
            title: "[SubsPlease] Sousou no Frieren S2 - 08 (1080p).mkv".to_owned(),
            size_bytes: 1_400_000_000,
            seeders: 5000,
            leechers: Some(20),
            tracker: "nyaa.si".to_owned(),
            source: TrackerSource::Nyaa,
            info_hash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
            magnet_uri: Some("magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
            torrent_url: None,
            publish_date: None,
            has_russian: false,
            is_single_episode: true,
            alt_titles: Vec::new(),
        };
        let eng_pack = TorrentResult {
            title: "[Judas] Sousou no Frieren (Season 02) [1080p]".to_owned(),
            size_bytes: 5_500_000_000,
            seeders: 400,
            leechers: Some(10),
            tracker: "nyaa.si".to_owned(),
            source: TrackerSource::Nyaa,
            info_hash: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned()),
            magnet_uri: Some("magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned()),
            torrent_url: None,
            publish_date: None,
            has_russian: false,
            is_single_episode: false,
            alt_titles: Vec::new(),
        };
        let rus_pack = TorrentResult {
            title: "Sousou no Frieren [28 of 28] [RUS]".to_owned(),
            size_bytes: 12_000_000_000,
            seeders: 40,
            leechers: Some(3),
            tracker: "rutracker".to_owned(),
            source: TrackerSource::JacRed,
            info_hash: Some("cccccccccccccccccccccccccccccccccccccccc".to_owned()),
            magnet_uri: Some("magnet:?xt=urn:btih:cccccccccccccccccccccccccccccccccccccccc".to_owned()),
            torrent_url: None,
            publish_date: None,
            has_russian: true,
            is_single_episode: false,
            alt_titles: Vec::new(),
        };

        let mut opts = SearchOptions::new("Frieren");
        opts.prefer_russian = true;
        opts.include_single_episodes = true;

        let ranked_all = rank_and_filter_results(
            vec![single_nyaa.clone(), eng_pack.clone(), rus_pack.clone()],
            &opts,
        );
        assert_eq!(ranked_all[0].tracker, "rutracker");
        assert_eq!(ranked_all[1].info_hash, eng_pack.info_hash);
        assert_eq!(ranked_all[2].info_hash, single_nyaa.info_hash);

        opts.include_single_episodes = false;
        let ranked_packs_only = rank_and_filter_results(
            vec![single_nyaa, eng_pack, rus_pack],
            &opts,
        );
        assert_eq!(ranked_packs_only.len(), 2);
        assert_eq!(ranked_packs_only[0].tracker, "rutracker");
    }

    #[test]
    fn parses_anilibria_torrents_json() {
        let json = r#"[
          {
            "id": 28083,
            "hash": "2f8f88eb64310eb6c72a2193a068514428583927",
            "size": 8314190487,
            "label": "Sousou no Frieren - AniLiberty.TOP [WEBRip 1080p][HEVC][1-28]",
            "magnet": "magnet:?xt=urn:btih:2f8f88eb64310eb6c72a2193a068514428583927&dn=Frieren",
            "seeders": 118,
            "leechers": 5,
            "created_at": "2023-10-01T09:04:31+00:00"
          }
        ]"#;

        let items = parse_anilibria_torrents_json(json).unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.tracker, "[anilibria]");
        assert_eq!(item.source, TrackerSource::AniLibria);
        assert!(item.has_russian);
        assert!(!item.is_single_episode);
        assert_eq!(item.seeders, 118);
    }

    #[test]
    fn parses_nyaa_rss() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0">
  <channel>
    <title>Nyaa - Home - Torrent File RSS</title>
    <item>
      <title>[SubsPlease] Sousou no Frieren - 01 (1080p).mkv</title>
      <link>https://nyaa.si/download/1723456.torrent</link>
      <guid isPermaLink="true">https://nyaa.si/view/1723456</guid>
      <pubDate>Fri, 29 Sep 2023 15:30:00 -0000</pubDate>
      <nyaa:seeders>412</nyaa:seeders>
      <nyaa:leechers>19</nyaa:leechers>
      <nyaa:infoHash>0123456789abcdef0123456789abcdef01234567</nyaa:infoHash>
      <nyaa:size>1.4 GiB</nyaa:size>
    </item>
  </channel>
</rss>"#;

        let items = parse_nyaa_rss_xml(xml).expect("valid Nyaa RSS");
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.tracker, "nyaa.si");
        assert!(item.is_single_episode);
        assert!(!item.has_russian);
    }

    #[test]
    fn parses_torznab_xml() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Sousou no Frieren [01-28] [1080p]</title>
      <jackettindexer id="rutracker">RuTracker</jackettindexer>
      <pubDate>Sat, 23 Mar 2024 12:00:00 +0000</pubDate>
      <size>38654705664</size>
      <enclosure url="magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01&amp;dn=Frieren" length="38654705664" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="250" />
      <torznab:attr name="peers" value="270" />
    </item>
  </channel>
</rss>"#;

        let items = parse_torznab_xml(xml).expect("valid Torznab XML");
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.tracker, "RuTracker");
        assert!(item.has_russian);
        assert!(!item.is_single_episode);
    }

    #[test]
    fn deduplicates_by_info_hash_keeping_higher_seeders() {
        let hash = "0123456789abcdef0123456789abcdef01234567".to_owned();
        let a = TorrentResult {
            title: "Frieren".to_owned(),
            size_bytes: 1_000,
            seeders: 10,
            leechers: Some(2),
            tracker: "jacred".to_owned(),
            source: TrackerSource::JacRed,
            info_hash: Some(hash.clone()),
            magnet_uri: Some(format!("magnet:?xt=urn:btih:{hash}")),
            torrent_url: None,
            publish_date: None,
            has_russian: true,
            is_single_episode: false,
            alt_titles: Vec::new(),
        };
        let b = TorrentResult {
            title: "Frieren".to_owned(),
            size_bytes: 1_000,
            seeders: 95,
            leechers: Some(5),
            tracker: "nyaa.si".to_owned(),
            source: TrackerSource::Nyaa,
            info_hash: Some(hash),
            magnet_uri: None,
            torrent_url: Some("https://nyaa.si/download/1.torrent".to_owned()),
            publish_date: None,
            has_russian: false,
            is_single_episode: false,
            alt_titles: Vec::new(),
        };

        let merged = deduplicate_results(vec![a, b]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].seeders, 95);
        assert!(merged[0].has_russian);
        assert!(merged[0].magnet_uri.is_some());
        assert!(merged[0].torrent_url.is_some());
    }

    #[test]
    fn filters_cyrillic_queries_from_nyaa_while_keeping_all_for_jacred() {
        let queries = vec![
            "Sousou no Frieren".to_owned(),
            "\u{041f}\u{0440}\u{043e}\u{0432}\u{043e}\u{0436}\u{0430}\u{044e}\u{0449}\u{0430}\u{044f} \u{0424}\u{0440}\u{0438}\u{0440}\u{0435}\u{043d}".to_owned(),
            "\u{0424}\u{0440}\u{0438}\u{0440}\u{0435}\u{043d}".to_owned(),
            "frieren".to_owned(),
        ];

        let nyaa_q = queries_for_source(TrackerSource::Nyaa, &queries);
        assert_eq!(
            nyaa_q,
            vec!["Sousou no Frieren".to_owned(), "frieren".to_owned()]
        );

        let jacred_q = queries_for_source(TrackerSource::JacRed, &queries);
        assert_eq!(jacred_q.len(), 4);
    }

    #[tokio::test]
    async fn builds_source_reports_on_mixed_success_and_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Local mock server serving Torznab XML for JacRed.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Sousou no Frieren [01-28] [1080p]</title>
      <jackettindexer>RuTracker</jackettindexer>
      <enclosure url="magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01" length="1000" />
      <torznab:attr name="seeders" value="42" />
    </item>
  </channel>
</rss>"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                    xml.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = SearchConfig {
            jacred_url: format!("http://{addr}"),
            jacred_api_key: Some("custom-key".to_owned()),
            nyaa_url: "http://127.0.0.1:1/nyaa-down".to_owned(),
            timeout: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(1),
            ..Default::default()
        };
        let client = SearchClient::new(cfg).unwrap();
        let mut opts = SearchOptions::new("Frieren");
        opts.sources = vec![TrackerSource::JacRed, TrackerSource::Nyaa];

        let report = client.search(&opts).await.unwrap();
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.sources.len(), 2);

        let jr = report.sources.iter().find(|s| s.name == "JACRED").unwrap();
        assert_eq!(jr.count, 1);
        assert!(jr.error.is_none());

        let nyaa = report.sources.iter().find(|s| s.name == "NYAA").unwrap();
        assert_eq!(nyaa.count, 0);
        assert!(nyaa.error.is_some());
    }

    #[tokio::test]
    async fn skips_torznab_when_jacred_api_key_is_default_or_empty() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        assert!(!should_use_jacred_torznab(None));
        assert!(!should_use_jacred_torznab(Some("")));
        assert!(!should_use_jacred_torznab(Some("1")));
        assert!(!should_use_jacred_torznab(Some(" 1 ")));
        assert!(should_use_jacred_torznab(Some("my-secret-key")));

        let app_cfg = AppConfig {
            nyaa_url: "https://nyaa.iss.ink".to_owned(),
            proxy_url: "socks5://127.0.0.1:1080".to_owned(),
            ..Default::default()
        };
        let search_cfg = SearchConfig::from_app_config(&app_cfg);
        assert_eq!(search_cfg.nyaa_url, "https://nyaa.iss.ink");
        assert_eq!(search_cfg.nyaa_timeout, Duration::from_secs(5));
        assert_eq!(search_cfg.jacred_timeout, Duration::from_secs(10));
        assert_eq!(
            search_cfg.proxy_url.as_deref(),
            Some("socks5://127.0.0.1:1080")
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    req.starts_with("GET /api/v1.0/torrents"),
                    "expected direct JSON API request, got: {req}"
                );
                let body = r#"[{"title":"Sousou no Frieren [AniLibria] [1080p]","magnet":"magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567","sid":120,"size":1048576,"tracker":"RuTracker"}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = SearchConfig {
            jacred_url: format!("http://{addr}"),
            jacred_api_key: Some("1".to_owned()),
            timeout: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(1),
            ..Default::default()
        };
        let client = SearchClient::new(cfg).unwrap();
        let mut opts = SearchOptions::new("Frieren");
        opts.sources = vec![TrackerSource::JacRed];

        let report = client.search(&opts).await.unwrap();
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].seeders, 120);
    }

    #[tokio::test]
    async fn returns_partial_jacred_results_when_second_query_fails() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for i in 0..2 {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let resp = if i == 0 {
                        let body = r#"[{"title":"Sousou no Frieren [1080p]","magnet":"magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567","sid":88,"size":1048576,"tracker":"RuTracker"}]"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else {
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            }
        });

        let cfg = SearchConfig {
            jacred_url: format!("http://{addr}"),
            jacred_api_key: Some("1".to_owned()),
            timeout: Duration::from_secs(3),
            jacred_timeout: Duration::from_secs(3),
            connect_timeout: Duration::from_secs(1),
            ..Default::default()
        };
        let client = SearchClient::new(cfg).unwrap();
        let mut opts = SearchOptions::new("Sousou no Frieren");
        opts.sources = vec![TrackerSource::JacRed];

        let queries = vec!["Sousou no Frieren".to_owned(), "Frieren".to_owned()];
        let report = client.search_queries(&queries, &opts).await.unwrap();
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].seeders, 88);
        assert!(!report.warnings.is_empty());
        let jr = report.sources.iter().find(|s| s.name == "JACRED").unwrap();
        assert_eq!(jr.count, 1);
        assert!(jr.error.is_none());
    }

    #[test]
    fn filters_out_season1_torrents_when_target_season_is_2() {
        let s1 = TorrentResult {
            title: "86 EIGHTY-SIX - AniLiberty.TOP [WEBRip 1080p][HEVC][1-11]".to_owned(),
            size_bytes: 5_000_000_000,
            seeders: 120,
            leechers: Some(3),
            tracker: "anilibria".to_owned(),
            source: TrackerSource::AniLibria,
            info_hash: Some("1111111111111111111111111111111111111111".to_owned()),
            magnet_uri: Some("magnet:?xt=urn:btih:1111111111111111111111111111111111111111".to_owned()),
            torrent_url: None,
            publish_date: None,
            has_russian: true,
            is_single_episode: false,
            alt_titles: Vec::new(),
        };
        let s2 = TorrentResult {
            title: "86 Part 2 / Eighty Six 2nd Season [12-23][1080p]".to_owned(),
            size_bytes: 6_000_000_000,
            seeders: 40,
            leechers: Some(2),
            tracker: "rutracker".to_owned(),
            source: TrackerSource::JacRed,
            info_hash: Some("2222222222222222222222222222222222222222".to_owned()),
            magnet_uri: Some("magnet:?xt=urn:btih:2222222222222222222222222222222222222222".to_owned()),
            torrent_url: None,
            publish_date: None,
            has_russian: true,
            is_single_episode: false,
            alt_titles: Vec::new(),
        };

        let mut opts_s2 = SearchOptions::new("86 part 2");
        opts_s2.target_season = Some(2);
        let filtered_s2 = rank_and_filter_results(vec![s1.clone(), s2.clone()], &opts_s2);
        assert_eq!(filtered_s2.len(), 1);
        assert_eq!(filtered_s2[0].title, s2.title);

        let mut opts_s1 = SearchOptions::new("86");
        opts_s1.target_season = Some(1);
        let filtered_s1 = rank_and_filter_results(vec![s1.clone(), s2], &opts_s1);
        assert_eq!(filtered_s1.len(), 1);
        assert_eq!(filtered_s1[0].title, s1.title);
    }

    fn dummy_torrent(title: &str, seeders: u32, alt_titles: &[&str]) -> TorrentResult {
        TorrentResult {
            title: title.to_owned(),
            size_bytes: 2_000_000_000,
            seeders,
            leechers: Some(1),
            tracker: "[anilibria]".to_owned(),
            source: TrackerSource::AniLibria,
            info_hash: Some(format!("{seeders:040x}")),
            magnet_uri: Some(format!("magnet:?xt=urn:btih:{seeders:040x}")),
            torrent_url: None,
            publish_date: None,
            has_russian: true,
            is_single_episode: false,
            alt_titles: alt_titles.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn filters_unrelated_preposition_torrents_and_student_council_false_positives() {
        let query_ru = "\u{0423} \u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043e}\u{0432}\u{0435}\u{0442}\u{0430}";
        let ru_full = "\u{0414}\u{0430}\u{0436}\u{0435} \u{0443} \u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043e}\u{0432}\u{0435}\u{0442}\u{0430} \u{0435}\u{0441}\u{0442}\u{044c} \u{043a}\u{043e}\u{0441}\u{044f}\u{043a}\u{0438}!";
        let resolved_titles = vec![
            "Seitokai ni mo Ana wa Aru!".to_owned(),
            ru_full.to_owned(),
        ];

        let target_release = format!("Seitokai ni mo Ana wa Aru! / {ru_full} (1-7) [1080p]");
        let maid_sama = "\u{041f}\u{0440}\u{0435}\u{0437}\u{0438}\u{0434}\u{0435}\u{043d}\u{0442} \u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043e}\u{0432}\u{0435}\u{0442}\u{0430} - \u{0433}\u{043e}\u{0440}\u{043d}\u{0438}\u{0447}\u{043d}\u{0430}\u{044f}! / Kaichou wa Maid-sama! [1-26]";
        let okusama = "Okusama ga Seitokaichou! OVA / My Wife Is the Student Council President";

        assert!(is_relevant_torrent(&[&target_release], query_ru, &resolved_titles));
        assert!(matches_resolved_titles(&[&target_release], &resolved_titles));
        assert!(matches_query_phrase(&[&target_release], query_ru));

        assert!(!is_relevant_torrent(&[maid_sama], query_ru, &resolved_titles));
        assert!(!matches_resolved_titles(&[maid_sama], &resolved_titles));
        assert!(!matches_query_phrase(&[maid_sama], query_ru));

        assert!(!is_relevant_torrent(&[okusama], query_ru, &resolved_titles));
        assert!(!matches_resolved_titles(&[okusama], &resolved_titles));
        assert!(!matches_query_phrase(&[okusama], query_ru));

        // Unresolved fallback: phrase match requires contiguous "u studcoveta" on word boundaries.
        assert!(is_relevant_torrent(&[&format!("{ru_full} [1080p]")], query_ru, &[]));
        assert!(!is_relevant_torrent(&[maid_sama], query_ru, &[]));
        assert!(!is_relevant_torrent(
            &["\u{041d}\u{0443}\u{0443} \u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043e}\u{0432}\u{0435}\u{0442}\u{0430}"],
            query_ru,
            &[],
        ));

        // AniLibria-style short/noise titles plus earlier false positives are still handled cleanly.
        assert!(is_relevant_torrent(
            &["Release [1-12]", "Seitokai ni mo Ana wa Aru!"],
            query_ru,
            &resolved_titles,
        ));
        assert!(!is_relevant_torrent(
            &[
                "Komi-san wa, Comyushou desu. [1-12]",
                "\u{0423} \u{041a}\u{043e}\u{043c}\u{0438} \u{043f}\u{0440}\u{043e}\u{0431}\u{043b}\u{0435}\u{043c}\u{044b} \u{0441} \u{043e}\u{0431}\u{0449}\u{0435}\u{043d}\u{0438}\u{0435}\u{043c}",
            ],
            query_ru,
            &resolved_titles,
        ));
        assert!(!is_relevant_torrent(
            &["Uchi no Shishou wa Shippo ga Nai [1-12]"],
            query_ru,
            &resolved_titles,
        ));
        assert!(!is_relevant_torrent(
            &["Boku wa Tomodachi ga Sukunai [1-12]"],
            query_ru,
            &resolved_titles,
        ));

        let mut opts = SearchOptions::new(query_ru);
        opts.resolved_titles = resolved_titles;
        let ranked = rank_and_filter_results(
            vec![
                dummy_torrent(maid_sama, 800, &[]),
                dummy_torrent(okusama, 700, &[]),
                dummy_torrent("Komi-san wa, Comyushou desu. [1-12]", 500, &[]),
                dummy_torrent(&target_release, 120, &[]),
            ],
            &opts,
        );
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].title, target_release);
    }

    #[test]
    fn resolved_match_tier_drops_phrase_only_hits_when_resolved_hits_exist() {
        let mut opts = SearchOptions::new("Student Council");
        opts.resolved_titles = vec!["Seitokai ni mo Ana wa Aru!".to_owned()];

        let resolved_hit = dummy_torrent("Seitokai ni mo Ana wa Aru! [1080p]", 50, &[]);
        // Only contains the raw query phrase, zero resolved tokens.
        let raw_phrase_only = dummy_torrent("Student Council Diaries [1080p]", 900, &[]);

        let ranked = rank_and_filter_results(vec![raw_phrase_only, resolved_hit.clone()], &opts);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].title, resolved_hit.title);
    }

    #[test]
    fn preserves_short_frieren_and_eighty_six_and_bna_releases() {
        // Short release Frieren [1080p] must pass for Sousou no Frieren (>= 50% of cleaned title).
        assert!(matches_resolved_titles(
            &["Frieren [1080p]"],
            &["Sousou no Frieren".to_owned()],
        ));
        assert!(is_relevant_torrent(
            &["Frieren [1080p]"],
            "frieren",
            &["Sousou no Frieren".to_owned()],
        ));
        assert!(is_relevant_torrent(
            &["[SubsPlease] Sousou no Frieren S2 - 08 (1080p).mkv"],
            "frieren",
            &["Sousou no Frieren".to_owned()],
        ));

        // Short numeric "86" and acronym "BNA" releases must pass for "86: Eighty Six" / "BNA".
        assert!(matches_resolved_titles(
            &["86 [1080p]"],
            &["86: Eighty Six".to_owned()],
        ));
        assert!(is_relevant_torrent(
            &["86 [1080p]"],
            "86",
            &["86: Eighty Six".to_owned()],
        ));
        assert!(is_relevant_torrent(
            &["86 EIGHTY-SIX - AniLiberty.TOP [WEBRip 1080p][HEVC][1-11]"],
            "86",
            &["86: Eighty Six".to_owned()],
        ));
        assert!(!is_relevant_torrent(
            &["Naruto Shippuden [1986p][1-500]"],
            "86",
            &["86: Eighty Six".to_owned()],
        ));
        assert!(!matches_resolved_titles(
            &["Naruto 86 [1080p]"],
            &["86: Eighty Six".to_owned()],
        ));
        assert!(is_relevant_torrent(
            &["[Judas] BNA: Brand New Animal (1080p)"],
            "BNA",
            &["BNA".to_owned()],
        ));
        assert!(!is_relevant_torrent(
            &["Komi-san wa, Comyushou desu."],
            "BNA",
            &[],
        ));
    }

    #[test]
    fn prefers_higher_relevance_score_and_populates_anilibria_alt_titles() {
        let json = r#"[{
            "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "size": 1000,
            "label": "Seitokai Release [WEBRip 1080p]",
            "magnet": "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "seeders": 10,
            "release": {
                "id": 99,
                "name": {
                    "main": "Seitokai ni mo Ana wa Aru!",
                    "english": "There's Also a Hole in the Student Organization!"
                }
            }
        }]"#;
        let parsed = parse_anilibria_torrents_json(json).expect("parse anilibria");
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].alt_titles,
            vec![
                "Seitokai ni mo Ana wa Aru!",
                "There's Also a Hole in the Student Organization!"
            ]
        );

        let mut opts = SearchOptions::new("Seitokai");
        opts.resolved_titles = vec!["Seitokai ni mo Ana wa Aru!".to_owned()];
        let fewer_hits = dummy_torrent("Seitokai Yakuindomo [1-13]", 200, &[]);
        let exact_hits = dummy_torrent(
            "Seitokai Release [1-12]",
            20,
            &["Seitokai ni mo Ana wa Aru!"],
        );
        let ranked = rank_and_filter_results(vec![fewer_hits, exact_hits], &opts);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].title, "Seitokai Release [1-12]");
    }

    #[tokio::test]
    async fn skips_cut_single_word_fallback_when_primary_queries_succeed() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_requests);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first_line = req.lines().next().unwrap_or("").to_owned();
                seen_clone.lock().unwrap().push(first_line.clone());

                let body = if first_line.contains("Seitokai") {
                    r#"[{"title":"Seitokai ni mo Ana wa Aru! [1-12] [1080p]","magnet":"magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567","sid":42,"size":1048576,"tracker":"RuTracker"}]"#
                } else {
                    "[]"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = SearchConfig {
            jacred_url: format!("http://{addr}"),
            jacred_api_key: Some("1".to_owned()),
            timeout: Duration::from_secs(2),
            jacred_timeout: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(1),
            ..Default::default()
        };
        let client = SearchClient::new(cfg).unwrap();
        let query_ru = "\u{0423} \u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043e}\u{0432}\u{0435}\u{0442}\u{0430}";
        let cut_word = "\u{0441}\u{0442}\u{0443}\u{0434}\u{0441}\u{043e}\u{0432}\u{0435}\u{0442}\u{0430}";

        let mut opts = SearchOptions::new(query_ru);
        opts.sources = vec![TrackerSource::JacRed];
        opts.resolved_titles = vec!["Seitokai ni mo Ana wa Aru!".to_owned()];
        opts.fallback_queries = vec![cut_word.to_owned()];

        let queries = vec![
            "Seitokai ni mo Ana wa Aru!".to_owned(),
            query_ru.to_owned(),
            cut_word.to_owned(),
        ];
        let report = client.search_queries(&queries, &opts).await.unwrap();
        assert_eq!(report.results.len(), 1);

        let recorded = seen_requests.lock().unwrap();
        assert_eq!(recorded.len(), 2, "expected only 2 primary requests, got: {recorded:?}");
        // Bare cut single-word fallback must never be requested once primary queries succeeded.
        assert!(!recorded.iter().any(|r| r.contains("query=%D1%81%D1%82%D1%83%D0%B4")));
    }
}
