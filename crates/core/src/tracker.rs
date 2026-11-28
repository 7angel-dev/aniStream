use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use reqwest::Client;

use crate::config::{AppConfig, TrackerProvider};
use crate::error::Result;
use crate::logger::LogCategory;
use crate::mal::MalAccountClient;
use crate::metadata::{
    DEFAULT_SHIKIMORI_API_URL, MetadataResolver, ShikimoriClient, clean_torrent_title_for_metadata,
    detect_season_marker,
};
use crate::shikimori::{
    EnsureWatchingOutcome, RateStatus, RateUpsertOutcome, ShikimoriAccountClient, ShikimoriTokens,
    ShikimoriUser, UserAnimeRate,
};
use crate::store::HistoryStore;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Unified anime tracker interface (Shikimori / MyAnimeList).
pub trait AnimeTracker: Send + Sync {
    fn provider(&self) -> TrackerProvider;

    fn load_tokens(&self) -> BoxFuture<'_, Result<Option<ShikimoriTokens>>>;

    fn whoami(&self) -> BoxFuture<'_, Result<ShikimoriUser>>;

    fn logout(&self) -> BoxFuture<'_, Result<()>>;

    fn fetch_list(&self, status: Option<RateStatus>) -> BoxFuture<'_, Result<Vec<UserAnimeRate>>>;

    fn update_progress(
        &self,
        anime_id: u64,
        status: Option<RateStatus>,
        episodes_watched: Option<u32>,
        score: Option<u8>,
        total_episodes_hint: Option<u32>,
        allow_rollback: bool,
    ) -> BoxFuture<'_, Result<RateUpsertOutcome>>;

    fn ensure_watching(&self, anime_id: u64) -> BoxFuture<'_, Result<EnsureWatchingOutcome>>;

    fn set_score(&self, anime_id: u64, score: u8) -> BoxFuture<'_, Result<()>>;

    fn set_manual_progress(
        &self,
        anime_id: u64,
        status: Option<RateStatus>,
        episodes_watched: Option<u32>,
        total_episodes_hint: Option<u32>,
    ) -> BoxFuture<'_, Result<RateUpsertOutcome>> {
        self.update_progress(
            anime_id,
            status,
            episodes_watched,
            None,
            total_episodes_hint,
            true,
        )
    }

    fn sync_completed_episode(
        &self,
        anime_id: u64,
        episode_number: u32,
        total_episodes_hint: Option<u32>,
    ) -> BoxFuture<'_, Result<RateUpsertOutcome>> {
        self.update_progress(
            anime_id,
            None,
            Some(episode_number),
            None,
            total_episodes_hint,
            false,
        )
    }

    fn flush_pending_sync<'a>(&'a self, history_store: &'a HistoryStore) -> BoxFuture<'a, usize>;
}

/// Active tracker dispatcher without dynamic client-level dispatch overhead.
#[derive(Clone)]
pub enum ActiveTracker {
    Shikimori(Arc<ShikimoriAccountClient>),
    MyAnimeList(Arc<MalAccountClient>),
}

impl ActiveTracker {
    pub fn from_config_with_client(
        http: Client,
        config: &AppConfig,
        provider_override: Option<TrackerProvider>,
    ) -> Self {
        match provider_override.unwrap_or(config.active_tracker) {
            TrackerProvider::Shikimori => Self::Shikimori(Arc::new(
                ShikimoriAccountClient::from_config_with_client(http, config),
            )),
            TrackerProvider::MyAnimeList => Self::MyAnimeList(Arc::new(
                MalAccountClient::from_config_with_client(http, config),
            )),
        }
    }

    pub fn from_clients(
        provider: TrackerProvider,
        shiki: Arc<ShikimoriAccountClient>,
        mal: Arc<MalAccountClient>,
    ) -> Self {
        match provider {
            TrackerProvider::Shikimori => Self::Shikimori(shiki),
            TrackerProvider::MyAnimeList => Self::MyAnimeList(mal),
        }
    }
}

impl AnimeTracker for ActiveTracker {
    fn provider(&self) -> TrackerProvider {
        match self {
            Self::Shikimori(_) => TrackerProvider::Shikimori,
            Self::MyAnimeList(_) => TrackerProvider::MyAnimeList,
        }
    }

    fn load_tokens(&self) -> BoxFuture<'_, Result<Option<ShikimoriTokens>>> {
        match self {
            Self::Shikimori(c) => Box::pin(c.load_tokens()),
            Self::MyAnimeList(c) => Box::pin(c.load_tokens()),
        }
    }

    fn whoami(&self) -> BoxFuture<'_, Result<ShikimoriUser>> {
        match self {
            Self::Shikimori(c) => Box::pin(c.whoami()),
            Self::MyAnimeList(c) => Box::pin(c.whoami()),
        }
    }

    fn logout(&self) -> BoxFuture<'_, Result<()>> {
        match self {
            Self::Shikimori(c) => Box::pin(c.logout()),
            Self::MyAnimeList(c) => Box::pin(c.logout()),
        }
    }

    fn fetch_list(&self, status: Option<RateStatus>) -> BoxFuture<'_, Result<Vec<UserAnimeRate>>> {
        match self {
            Self::Shikimori(c) => Box::pin(c.fetch_user_rates(status)),
            Self::MyAnimeList(c) => Box::pin(c.fetch_user_rates(status)),
        }
    }

    fn update_progress(
        &self,
        anime_id: u64,
        status: Option<RateStatus>,
        episodes_watched: Option<u32>,
        score: Option<u8>,
        total_episodes_hint: Option<u32>,
        allow_rollback: bool,
    ) -> BoxFuture<'_, Result<RateUpsertOutcome>> {
        match self {
            Self::Shikimori(c) => Box::pin(c.upsert_anime_rate(
                anime_id,
                status,
                episodes_watched,
                score,
                total_episodes_hint,
                allow_rollback,
            )),
            Self::MyAnimeList(c) => Box::pin(c.upsert_anime_rate(
                anime_id,
                status,
                episodes_watched,
                score,
                total_episodes_hint,
                allow_rollback,
            )),
        }
    }

    fn ensure_watching(&self, anime_id: u64) -> BoxFuture<'_, Result<EnsureWatchingOutcome>> {
        match self {
            Self::Shikimori(c) => Box::pin(c.ensure_watching(anime_id)),
            Self::MyAnimeList(c) => Box::pin(c.ensure_watching(anime_id)),
        }
    }

    fn set_score(&self, anime_id: u64, score: u8) -> BoxFuture<'_, Result<()>> {
        match self {
            Self::Shikimori(c) => Box::pin(c.set_score(anime_id, score)),
            Self::MyAnimeList(c) => Box::pin(c.set_score(anime_id, score)),
        }
    }

    fn flush_pending_sync<'a>(&'a self, history_store: &'a HistoryStore) -> BoxFuture<'a, usize> {
        match self {
            Self::Shikimori(c) => Box::pin(c.flush_pending_sync(history_store)),
            Self::MyAnimeList(c) => Box::pin(c.flush_pending_sync(history_store)),
        }
    }
}

/// Decision returned by [`evaluate_tracker_season_guard`] before mutating a remote tracker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackerGuardDecision {
    /// Torrent season is compatible with the bound tracker season (or no conflict detected).
    Allow,
    /// Torrent season conflicts with the bound tracker season; re-resolution or skip is required.
    Mismatch {
        bound_season: u32,
        torrent_season: Option<u32>,
        fallback_query: String,
    },
}

/// Evaluates whether `torrent_title` is safe to sync against an anime entry whose season is
/// `bound_season`.
///
/// Blocks Season 1 / unmarked torrents from syncing into Season >= 2 tracker entries, as well as
/// Season >= 2 torrents from syncing into Season 1 tracker entries.
pub fn evaluate_tracker_season_guard(
    bound_season: Option<u32>,
    torrent_title: &str,
) -> TrackerGuardDecision {
    let torrent_season = detect_season_marker(torrent_title);
    let fallback_query = clean_torrent_title_for_metadata(torrent_title);

    match bound_season {
        Some(bound) if bound >= 2 => {
            if torrent_season == Some(bound) {
                TrackerGuardDecision::Allow
            } else {
                TrackerGuardDecision::Mismatch {
                    bound_season: bound,
                    torrent_season,
                    fallback_query,
                }
            }
        }
        Some(1) => match torrent_season {
            Some(ts) if ts >= 2 => TrackerGuardDecision::Mismatch {
                bound_season: 1,
                torrent_season,
                fallback_query,
            },
            _ => TrackerGuardDecision::Allow,
        },
        _ => TrackerGuardDecision::Allow,
    }
}

async fn infer_bound_season_for_anime_id(http: &Client, anime_id: u64) -> Option<u32> {
    let shiki_client = ShikimoriClient::with_client(http.clone(), DEFAULT_SHIKIMORI_API_URL);
    let anime = shiki_client.fetch_anime_by_id(anime_id).await.ok()?;
    let combined = match anime.russian.as_deref() {
        Some(ru) if !ru.is_empty() => format!("{} / {}", anime.name, ru),
        _ => anime.name,
    };
    Some(detect_season_marker(&combined).unwrap_or(1))
}

/// Validates (and if needed re-resolves) `(anime_id, total_episodes)` against `torrent_title`
/// before calling `ensure_watching` or `sync_or_queue_completed_episode`.
///
/// Returns `None` when syncing should be skipped due to an unresolvable season conflict.
pub async fn resolve_guarded_tracker_target(
    http: &Client,
    config: &AppConfig,
    mal_token: Option<&str>,
    bound_anime_id: Option<u64>,
    bound_season: Option<u32>,
    torrent_title: &str,
) -> Option<(u64, Option<u32>)> {
    let mut effective_season = bound_season;
    if let (None, Some(aid)) = (effective_season, bound_anime_id) {
        effective_season = infer_bound_season_for_anime_id(http, aid).await;
    }

    match evaluate_tracker_season_guard(effective_season, torrent_title) {
        TrackerGuardDecision::Allow => {
            if let Some(aid) = bound_anime_id {
                return Some((aid, None));
            }
            let fallback_query = clean_torrent_title_for_metadata(torrent_title);
            if fallback_query.is_empty() {
                return None;
            }
            let resolver = MetadataResolver::with_client(http.clone());
            let resolved = resolver
                .resolve_for_config(&fallback_query, config, mal_token)
                .await;
            resolved.anime_id.map(|id| (id, resolved.total_episodes))
        }
        TrackerGuardDecision::Mismatch {
            bound_season: bound,
            torrent_season,
            fallback_query,
        } => {
            crate::log_warn!(
                LogCategory::Tracker,
                "TRACKER/GUARD",
                "Season mismatch for \"{}\" (bound season {}, torrent season {:?}, fallback query \"{}\")",
                torrent_title,
                bound,
                torrent_season,
                fallback_query
            );
            if !fallback_query.is_empty() {
                let resolver = MetadataResolver::with_client(http.clone());
                let resolved = resolver
                    .resolve_for_config(&fallback_query, config, mal_token)
                    .await;
                if let Some(new_id) = resolved.anime_id {
                    let recheck_season = resolved.target_season.or(Some(1));
                    if matches!(
                        evaluate_tracker_season_guard(recheck_season, torrent_title),
                        TrackerGuardDecision::Allow
                    ) {
                        crate::log_info!(
                            LogCategory::Tracker,
                            "TRACKER/GUARD",
                            "Re-resolved tracker target to anime_id={} (season {:?}) for \"{}\"",
                            new_id,
                            recheck_season,
                            torrent_title
                        );
                        return Some((new_id, resolved.total_episodes));
                    }
                }
            }
            crate::log_warn!(
                LogCategory::Tracker,
                "TRACKER/GUARD",
                "Skipping tracker sync due to season mismatch: \"{}\" (bound season {}, torrent season {:?})",
                torrent_title,
                bound,
                torrent_season
            );
            None
        }
    }
}

/// Validates that a user score falls within `0..=10` (`0` clears the rating).
pub fn validate_score(score: u8) -> Result<u8> {
    if score <= 10 {
        Ok(score)
    } else {
        Err(crate::error::CoreError::InvalidScore(score))
    }
}

/// Formats an anime score for UI/CLI display (`0` -> `"-"`, `1..=10` -> number).
pub fn format_score_label(score: u8) -> String {
    if score == 0 {
        "-".to_owned()
    } else {
        score.min(10).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_guard_blocks_season1_torrent_from_part2_anime_id() {
        let torrent = "86 EIGHTY-SIX - AniLiberty.TOP [WEBRip 1080p][HEVC][1-11]";
        let decision = evaluate_tracker_season_guard(Some(2), torrent);
        match decision {
            TrackerGuardDecision::Mismatch {
                bound_season,
                torrent_season,
                fallback_query,
            } => {
                assert_eq!(bound_season, 2);
                assert_eq!(torrent_season, None);
                assert_eq!(fallback_query, "86 EIGHTY-SIX");
            }
            TrackerGuardDecision::Allow => {
                panic!("season 1/unmarked torrent must be blocked from Part 2 anime_id");
            }
        }

        let part2_torrent = "86 Eighty-Six Part 2 [WEBRip 1080p][12-23]";
        assert_eq!(
            evaluate_tracker_season_guard(Some(2), part2_torrent),
            TrackerGuardDecision::Allow
        );

        assert!(matches!(
            evaluate_tracker_season_guard(Some(1), part2_torrent),
            TrackerGuardDecision::Mismatch {
                bound_season: 1,
                torrent_season: Some(2),
                ..
            }
        ));
    }

    #[test]
    fn validates_score_range_and_formats_display_label() {
        for valid in 0u8..=10 {
            assert_eq!(validate_score(valid).unwrap(), valid);
        }
        assert!(matches!(
            validate_score(11),
            Err(crate::error::CoreError::InvalidScore(11))
        ));
        assert!(matches!(
            validate_score(255),
            Err(crate::error::CoreError::InvalidScore(255))
        ));

        assert_eq!(format_score_label(0), "-");
        assert_eq!(format_score_label(1), "1");
        assert_eq!(format_score_label(8), "8");
        assert_eq!(format_score_label(10), "10");
    }
}
