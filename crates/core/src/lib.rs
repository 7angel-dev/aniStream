pub mod bg_art;
pub mod config;
pub mod error;
pub mod i18n;
pub mod ipc;
pub mod library;
pub mod logger;
pub mod mal;
pub mod metadata;
pub mod models;
pub mod player;
pub mod search;
pub mod shikimori;
pub mod store;
pub mod torrent;
pub mod tracker;

pub use reqwest::Client as HttpClient;

pub use bg_art::{
    arts_dir, decode_braille_dots, decode_braille_mask, delete_bg_art, is_braille_art,
    list_bg_arts, load_bg_art, save_bg_art,
};
pub use config::{
    AppConfig, AppLanguage, BgArtTone, DEFAULT_BG_ART_SCALE, DEFAULT_BG_ART_STRENGTH,
    DEFAULT_JACRED_API_KEY, DEFAULT_JACRED_BASE_URL, DEFAULT_PLAYER, DEFAULT_THEME, Texts,
    TrackerKind, TrackerProvider, anime_page_url, default_library_dir, expand_lang_codes,
};
pub use error::{CoreError, Result};
pub use i18n::{
    RU_SUB_KEYWORD, RU_VOICEOVER_KEYWORDS, TEXTS_EN, TEXTS_RU, contains_cyrillic, texts_for,
};
pub use ipc::{IpcMonitor, generate_ipc_path, should_trigger_auto_watching};
pub use library::{
    DownloadLiveStats, LibraryEntry, LibraryEpisode, LibraryStore, current_unix_secs,
    normalize_hash_key,
};
pub use logger::{
    DebugLogBuffer, LogCategory, LogEntry, LogLevel, clear_global_logs, crash_log_path,
    format_error_chain, format_global_logs, global_logs_filtered, global_logs_snapshot,
    global_warn_err_counts, install_panic_hook, push_log, truncate_utf8,
};
pub use mal::{
    DEFAULT_MAL_API_BASE_URL, DEFAULT_MAL_AUTH_BASE_URL, DEFAULT_MAL_REDIRECT_URI,
    MAL_API_CONFIG_URL, MalAccountClient, RussianTitleCache, SHIKIMORI_RU_BATCH_SIZE,
    build_mal_authorize_url, build_mal_score_form, build_mal_token_exchange_params,
    chunk_anime_ids_for_batch, extract_mal_auth_code, fetch_shikimori_russian_titles_batch,
    generate_pkce_verifier, mal_status_to_rate_status, parse_mal_animelist_json,
    parse_shikimori_russian_batch_json, rate_status_to_mal_str,
};
pub use metadata::{
    DEFAULT_MAL_ANIME_API_URL, DEFAULT_SHIKIMORI_API_URL, MalAlternativeTitles, MalAnimeNode,
    MetadataResolver, ResolvedTitles, ShikimoriAnime, ShikimoriClient, TargetSeason,
    build_resolved_titles, build_resolved_titles_from_mal, build_shared_http_client,
    build_shared_http_client_with_proxy, clean_torrent_title_for_metadata, deduplicate_queries,
    detect_season_marker, enrich_resolved_queries, extract_short_russian_variants,
    extract_target_season_and_clean_query, parse_mal_animes_json, parse_shikimori_animes_json,
    sanitize_search_query,
};
pub use models::{
    EpisodeFile, EpisodeProgress, ExternalTrack, PendingShikimoriSync, PieceBucketState,
    PlaybackSnapshot, PlayerKind, SearchOptions, SearchReport, SourceReport, StreamStats,
    StreamTrack, TorrentEngineConfig, TorrentResult, TrackKind, TrackerSource, WatchEntry,
    format_bytes, format_duration,
};
pub use player::{
    BoxFuture, DesktopProcessPlayer, PlayerBackend, PlayerExitReport, PlayerLaunchOptions,
    PlayerLaunchSpec, PlayerSession, ResolvedPlayerKind, build_args_for_kind,
    build_player_launch_spec, detect_player,
};
pub use search::{
    SearchClient, SearchConfig, build_jacred_torznab_url, detect_has_russian,
    detect_is_single_episode, is_relevant_torrent, matches_query_phrase,
    matches_resolved_titles, parse_anilibria_torrents_json, parse_jacred_json,
    queries_for_source, rank_and_filter_results, resolve_jacred_endpoints,
    should_use_jacred_torznab,
};
pub use shikimori::{
    DEFAULT_SHIKIMORI_BASE_URL, EnsureWatchingDecision, EnsureWatchingOutcome, EpisodeSyncOutcome,
    RatePlan, RateStatus, RateUpsertOutcome, SHIKIMORI_NEW_APP_URL, SHIKIMORI_OAUTH_REDIRECT_URI,
    ShikimoriAccountClient, ShikimoriTokens, ShikimoriUser, TokenStore, UserAnimeRate,
    build_authorize_url, build_shikimori_score_payload, format_oauth_error,
    format_shikimori_oauth_error_ru, is_offline_or_transient_error, merge_v2_rates_with_animes,
    normalize_episode_for_tracker, plan_ensure_watching, plan_rate_upsert,
    sync_or_queue_completed_episode, whole_episode_number,
};
pub use store::{HistoryStore, ProgressUpdate};
pub use torrent::{
    DownloadEpisodeRequest, DownloadManager, DownloadRequest, DownloadSyncSnapshot, LoadedTorrent,
    StreamHandle, TorrentEngine, auto_select_external_audio, bucketize_pieces,
    cleanup_current_pid_session_caches, enrich_magnet_with_trackers, extract_magnet_display_name,
    extract_magnet_info_hash, extract_track_signature, is_magnet_uri, match_preferred_track,
    preferred_track_ids_for_episode, resume_position_for_episode, sanitize_path_component,
};
pub use tracker::{
    ActiveTracker, AnimeTracker, TrackerGuardDecision, evaluate_tracker_season_guard,
    format_score_label, resolve_guarded_tracker_target, validate_score,
};
