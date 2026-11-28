use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use anistream_core::{
    ActiveTracker, AnimeTracker, AppConfig, AppLanguage, DEFAULT_MAL_REDIRECT_URI,
    DEFAULT_SHIKIMORI_BASE_URL, DesktopProcessPlayer, EnsureWatchingOutcome, EpisodeFile,
    EpisodeProgress, EpisodeSyncOutcome, ExternalTrack, HistoryStore, LoadedTorrent,
    MAL_API_CONFIG_URL, MalAccountClient, MetadataResolver, PlaybackSnapshot, PlayerBackend,
    PlayerKind, PlayerLaunchOptions, ProgressUpdate, RateStatus, SHIKIMORI_NEW_APP_URL,
    SHIKIMORI_OAUTH_REDIRECT_URI, SearchClient, SearchConfig, SearchOptions,
    ShikimoriAccountClient, Texts, TorrentEngine, TorrentEngineConfig, TorrentResult, TrackKind,
    TrackerProvider, TrackerSource, UserAnimeRate, WatchEntry, auto_select_external_audio,
    build_authorize_url, build_shared_http_client_with_proxy, detect_season_marker,
    extract_magnet_display_name, extract_track_signature, format_bytes, format_duration,
    format_oauth_error, format_score_label, generate_ipc_path, is_magnet_uri,
    match_preferred_track, resolve_guarded_tracker_target, resume_position_for_episode,
    should_trigger_auto_watching, sync_or_queue_completed_episode, validate_score,
    whole_episode_number,
};
use anyhow::{Context, Result, anyhow};
use clap::{Args, Parser, Subcommand, ValueEnum};
use inquire::{InquireError, Select, Text};

const PERIODIC_SAVE_INTERVAL: Duration = Duration::from_secs(12);
const RESUME_THRESHOLD_SECS: f64 = 5.0;

#[derive(Debug, Parser)]
#[command(
    name = "anistream",
    version = concat!(env!("CARGO_PKG_VERSION"), " (dev: 7angel)"),
    about = "Search and stream anime over BitTorrent",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Search query (prompted interactively if omitted)
    query: Vec<String>,

    /// Continue watching from local history
    #[arg(short = 'c', long = "continue")]
    continue_watching: bool,

    /// Search strictly using the raw query without Shikimori/MAL title resolution
    #[arg(long)]
    raw: bool,

    /// Torrent search source
    #[arg(short, long, value_enum, default_value_t = SourceArg::All)]
    source: SourceArg,

    /// Maximum number of results to list
    #[arg(short, long, default_value_t = 25)]
    limit: usize,

    /// Show single episodes even when full seasons/packs are found
    #[arg(long)]
    all_episodes: bool,

    /// Minimum number of seeders
    #[arg(long, default_value_t = 0)]
    min_seeders: u32,

    /// Override JacRed base or Torznab URL
    #[arg(long)]
    jacred_url: Option<String>,

    /// JacRed Torznab API key (also read from ANISTREAM_JACRED_API_KEY and config.toml)
    #[arg(long)]
    jacred_api_key: Option<String>,

    /// Enable uploading/seeding to peers while downloading
    #[arg(long)]
    seed: bool,

    /// External player to auto-launch
    #[arg(short, long, value_enum, default_value_t = PlayerArg::Auto)]
    player: PlayerArg,

    /// Keep downloaded files after exit (do not clean temporary cache)
    #[arg(short, long)]
    keep: bool,

    /// Directory for saving/caching downloaded files
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Timeout in seconds when fetching magnet metadata
    #[arg(long, default_value_t = 60)]
    metadata_timeout: u64,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TrackerArg {
    Shikimori,
    Mal,
}

impl From<TrackerArg> for TrackerProvider {
    fn from(value: TrackerArg) -> Self {
        match value {
            TrackerArg::Shikimori => Self::Shikimori,
            TrackerArg::Mal => Self::MyAnimeList,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Show the anime list from the active tracker account and select a title to search
    List(ListArgs),
    /// Link a Shikimori or MyAnimeList account via OAuth2 (headless)
    Auth(AuthArgs),
    /// Set or clear an anime score (0..=10, where 0 clears the rating)
    Rate(RateArgs),
}

#[derive(Debug, Args)]
struct RateArgs {
    /// Anime ID on the active tracker (Shikimori / MyAnimeList)
    anime_id: u64,

    /// Score from 0 to 10 (0 = unrated / reset)
    #[arg(value_parser = clap::value_parser!(u8))]
    score: u8,

    /// Override tracker (shikimori or mal)
    #[arg(long, value_enum)]
    tracker: Option<TrackerArg>,
}

#[derive(Debug, Args)]
struct AuthArgs {
    /// Tracker to authorize (defaults to active_tracker in config.toml)
    #[arg(long, value_enum)]
    tracker: Option<TrackerArg>,

    /// One-time authorization code (or full redirect URL http://localhost/?code=... for MAL)
    #[arg(long)]
    code: Option<String>,

    /// Tracker application Client ID (saved to config.toml)
    #[arg(long)]
    client_id: Option<String>,

    /// Tracker application Client Secret (saved to config.toml, optional for MAL)
    #[arg(long)]
    client_secret: Option<String>,
}

#[derive(Debug, Args)]
struct ListArgs {
    /// List filter (watching, planned, completed, on-hold, dropped, all)
    #[arg(long, value_enum, default_value_t = ListStatusArg::Watching)]
    status: ListStatusArg,

    /// Override tracker (shikimori or mal)
    #[arg(long, value_enum)]
    tracker: Option<TrackerArg>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ListStatusArg {
    Watching,
    Planned,
    Completed,
    OnHold,
    Dropped,
    All,
}

impl ListStatusArg {
    fn to_rate_status(self) -> Option<RateStatus> {
        match self {
            Self::Watching => Some(RateStatus::Watching),
            Self::Planned => Some(RateStatus::Planned),
            Self::Completed => Some(RateStatus::Completed),
            Self::OnHold => Some(RateStatus::OnHold),
            Self::Dropped => Some(RateStatus::Dropped),
            Self::All => None,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SourceArg {
    All,
    Jacred,
    Nyaa,
    Anilibria,
}

impl SourceArg {
    fn to_sources(self, cfg: &AppConfig) -> Vec<TrackerSource> {
        match self {
            Self::All => {
                let mut list = vec![TrackerSource::JacRed];
                if cfg.enable_nyaa {
                    list.push(TrackerSource::Nyaa);
                }
                if cfg.enable_anilibria {
                    list.push(TrackerSource::AniLibria);
                }
                list
            }
            Self::Jacred => vec![TrackerSource::JacRed],
            Self::Nyaa => vec![TrackerSource::Nyaa],
            Self::Anilibria => vec![TrackerSource::AniLibria],
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PlayerArg {
    Auto,
    Iina,
    Mpv,
    None,
}

impl From<PlayerArg> for PlayerKind {
    fn from(value: PlayerArg) -> Self {
        match value {
            PlayerArg::Auto => Self::Auto,
            PlayerArg::Iina => Self::Iina,
            PlayerArg::Mpv => Self::Mpv,
            PlayerArg::None => Self::None,
        }
    }
}

struct TorrentOption(TorrentResult);

impl fmt::Display for TorrentOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = &self.0;
        let size = r.formatted_size();
        let tracker = truncate_chars(&r.tracker, 12);
        let title = truncate_chars(&r.title, 76);
        write!(
            f,
            "[S:{:>4}] [{:>9}] [{:<12}] {}",
            r.seeders, size, tracker, title
        )
    }
}

struct HistoryOption(WatchEntry);

impl fmt::Display for HistoryOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entry = &self.0;
        let status = match entry.episodes.get(&entry.last_file_name) {
            Some(ep) => format_progress_badge(ep),
            None => "[ new ]".to_owned(),
        };
        let title = truncate_chars(&entry.torrent_title, 48);
        let ep_name = truncate_chars(basename(&entry.last_file_name), 36);
        write!(f, "{status:<16} {title} — {ep_name}")
    }
}

struct EpisodeOption {
    episode: EpisodeFile,
    progress: Option<EpisodeProgress>,
}

impl fmt::Display for EpisodeOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ep = &self.episode;
        let ep_tag = format_episode_tag(ep);
        let status = match &self.progress {
            Some(p) => format!("{:<15}", format_progress_badge(p)),
            None => " ".repeat(15),
        };
        let size = ep.formatted_size();
        let name = truncate_chars(&ep.name, 66);
        write!(f, "[{ep_tag}] {status} [{size:>9}] {name}")
    }
}

enum TrackOption {
    BuiltInOnly(String),
    External {
        track: ExternalTrack,
        preferred: bool,
    },
}

impl fmt::Display for TrackOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BuiltInOnly(label) => write!(f, "{label}"),
            Self::External { track, preferred } => {
                let size = track.formatted_size();
                let label = truncate_chars(&track.label, 68);
                if *preferred {
                    write!(f, "[{size:>9}] ★ {label} (previously selected)")
                } else {
                    write!(f, "[{size:>9}] {label}")
                }
            }
        }
    }
}

struct ShikimoriRateOption(UserAnimeRate, AppLanguage);

impl fmt::Display for ShikimoriRateOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = &self.0;
        let total = if r.total_episodes > 0 {
            format!("{:>2}", r.total_episodes)
        } else {
            " ?".to_owned()
        };
        let score = if r.score > 0 {
            format!("★{}", r.score)
        } else {
            "★-".to_owned()
        };
        let title = truncate_chars(&r.localized_title(self.1), 64);
        write!(
            f,
            "[{:>2}/{total}] [{score}] [{}] {title}",
            r.episodes,
            r.status.display_short()
        )
    }
}

enum ResumeAction {
    PlayEpisode {
        episode: EpisodeFile,
        start_at_secs: Option<f64>,
    },
    ChooseFromList {
        starting_cursor: usize,
    },
}

struct ResumeMenuOption {
    label: String,
    action: ResumeAction,
}

impl fmt::Display for ResumeMenuOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.label)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut app_config = match AppConfig::load_or_create_default().await {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("[warning] failed to load config.toml ({err}), using defaults");
            AppConfig::default()
        }
    };
    let shared_http = build_shared_http_client_with_proxy(
        Duration::from_secs(15),
        Duration::from_secs(10),
        Some(&app_config.proxy_url),
    )
    .context("failed to initialize HTTP client")?;
    let history_store = HistoryStore::open_default().context("failed to open history store path")?;

    if let Some(Commands::Auth(auth_args)) = &cli.command {
        return run_cli_auth(&mut app_config, auth_args, shared_http).await;
    }

    let texts = app_config.texts();
    let tracker_override = match &cli.command {
        Some(Commands::List(list_args)) => list_args.tracker.map(Into::into),
        Some(Commands::Rate(rate_args)) => rate_args.tracker.map(Into::into),
        _ => None,
    };
    let active_tracker =
        ActiveTracker::from_config_with_client(shared_http.clone(), &app_config, tracker_override);
    let active_tracker_name = active_tracker.provider().display_name();
    let tracker_tokens = active_tracker.load_tokens().await.ok().flatten();

    if let Some(Commands::Rate(rate_args)) = &cli.command {
        if validate_score(rate_args.score).is_err() {
            return Err(anyhow!("{}", texts.msg_invalid_score));
        }
        if tracker_tokens.is_none() {
            print_cli_auth_guide(&app_config, active_tracker.provider(), texts);
            return Ok(());
        }
        active_tracker
            .set_score(rate_args.anime_id, rate_args.score)
            .await
            .with_context(|| format!("failed to set score on {active_tracker_name}"))?;
        println!(
            "{active_tracker_name} {}: #{} -> {}",
            texts.msg_score_updated,
            rate_args.anime_id,
            format_score_label(rate_args.score)
        );
        return Ok(());
    }

    if tracker_tokens.is_some() {
        let flushed = active_tracker.flush_pending_sync(&history_store).await;
        if flushed > 0 {
            eprintln!("{active_tracker_name}: pending_sync flushed ({flushed}).");
        }
    }

    struct TrackerListSelection {
        query: String,
        anime_id: Option<u64>,
        total_episodes: Option<u32>,
        bound_season: Option<u32>,
    }

    let mut list_selected_query: Option<TrackerListSelection> = None;
    if let Some(Commands::List(list_args)) = &cli.command {
        if tracker_tokens.is_none() {
            print_cli_auth_guide(&app_config, active_tracker.provider(), texts);
            return Ok(());
        }

        let target_status = list_args.status.to_rate_status();
        eprintln!(
            "{} {active_tracker_name} ({})...",
            texts.cli_loading_list,
            target_status
                .map(|s| s.display_localized(texts))
                .unwrap_or(texts.status_all)
        );
        let rates = active_tracker
            .fetch_list(target_status)
            .await
            .with_context(|| format!("failed to fetch {active_tracker_name} list"))?;
        if rates.is_empty() {
            println!("{}", texts.cli_empty_list);
            return Ok(());
        }

        for (i, r) in rates.iter().enumerate() {
            println!(
                "{:>2}. {}",
                i + 1,
                ShikimoriRateOption(r.clone(), app_config.language)
            );
        }
        println!();

        let options: Vec<ShikimoriRateOption> = rates
            .into_iter()
            .map(|r| ShikimoriRateOption(r, app_config.language))
            .collect();
        let chosen = match Select::new(texts.cli_select_from_list, options)
            .with_page_size(15)
            .prompt()
        {
            Ok(ShikimoriRateOption(r, _)) => r,
            Err(err) if is_inquire_abort(&err) => return Ok(()),
            Err(err) => return Err(err.into()),
        };

        let search_name = chosen.best_search_title();
        let total = (chosen.total_episodes > 0).then_some(chosen.total_episodes);
        let bound_season = detect_season_marker(&search_name);
        list_selected_query = Some(TrackerListSelection {
            query: search_name,
            anime_id: Some(chosen.anime_id),
            total_episodes: total,
            bound_season,
        });
    }

    let (
        torrent_title,
        source_uri,
        preloaded_entry,
        resolved_anime_id,
        resolved_total_eps,
        resolved_bound_season,
    ) = if cli.continue_watching {
        let recent = history_store
            .list_recent()
            .await
            .context("failed to read watch history")?;
        if recent.is_empty() {
            println!("{}", texts.cli_history_empty);
            return Ok(());
        }

        let options: Vec<HistoryOption> = recent.into_iter().map(HistoryOption).collect();
        let chosen = match Select::new(texts.cli_continue_prompt, options)
            .with_page_size(15)
            .prompt()
        {
            Ok(HistoryOption(entry)) => entry,
            Err(err) if is_inquire_abort(&err) => return Ok(()),
            Err(err) => return Err(err.into()),
        };

        let anime_id = chosen.anime_id;
        let total_eps = chosen.total_episodes;
        (
            chosen.torrent_title.clone(),
            chosen.magnet.clone(),
            Some(chosen),
            anime_id,
            total_eps,
            None,
        )
    } else {
        let (query, mut anime_id_hint, mut total_eps_hint, mut bound_season_hint) =
            if let Some(sel) = list_selected_query {
                (sel.query, sel.anime_id, sel.total_episodes, sel.bound_season)
            } else if cli.query.is_empty() {
                match prompt_query(texts)? {
                    Some(q) => (q, None, None, None),
                    None => return Ok(()),
                }
            } else {
                (cli.query.join(" "), None, None, None)
            };

        let trimmed_query = query.trim();
        if is_magnet_uri(trimmed_query) {
            let title = extract_magnet_display_name(trimmed_query)
                .unwrap_or_else(|| "Magnet Torrent".to_owned());
            (
                title,
                trimmed_query.to_owned(),
                None,
                anime_id_hint,
                total_eps_hint,
                bound_season_hint,
            )
        } else {
            let mut search_config = SearchConfig::from_app_config(&app_config);
            if let Some(ref url) = cli.jacred_url {
                search_config.jacred_url = url.clone();
            }
            if let Some(key) = cli
                .jacred_api_key
                .clone()
                .or_else(|| std::env::var("ANISTREAM_JACRED_API_KEY").ok())
            {
                search_config.jacred_api_key = (!key.trim().is_empty()).then_some(key);
            }

            let client = SearchClient::with_client(shared_http.clone(), search_config);
            let prefer_russian = is_russian_lang(&app_config.preferred_audio_lang)
                || is_russian_lang(&app_config.preferred_sub_lang);

            let (search_queries, resolved_target_season, resolved_titles, fallback_queries) = if cli.raw {
                (
                    vec![query.clone()],
                    detect_season_marker(trimmed_query),
                    Vec::new(),
                    Vec::new(),
                )
            } else {
                let mal_token = match &active_tracker {
                    ActiveTracker::MyAnimeList(_) => {
                        tracker_tokens.as_ref().map(|t| t.access_token.as_str())
                    }
                    ActiveTracker::Shikimori(_) => None,
                };
                let resolver = MetadataResolver::with_client(shared_http.clone());
                let resolved = resolver
                    .resolve_for_config(&query, &app_config, mal_token)
                    .await;
                if resolved.romaji.is_some()
                    || resolved.russian.is_some()
                    || resolved.english.is_some()
                {
                    let alt = resolved.russian.as_deref().or(resolved.english.as_deref());
                    let label = match (&resolved.romaji, alt) {
                        (Some(r), Some(a)) if !r.eq_ignore_ascii_case(a) => format!("{r} / {a}"),
                        (Some(r), _) => r.clone(),
                        (None, Some(a)) => a.to_owned(),
                        (None, None) => query.clone(),
                    };
                    eprintln!("{}: {label}", resolved.provider.display_name());
                }
                if anime_id_hint.is_none() {
                    anime_id_hint = resolved.anime_id;
                }
                if total_eps_hint.is_none() {
                    total_eps_hint = resolved.total_episodes;
                }
                if resolved.target_season.is_some() {
                    bound_season_hint = resolved.target_season;
                }
                let fallback_queries = resolved.fallback_queries();
                let resolved_titles = [resolved.romaji, resolved.english, resolved.russian]
                    .into_iter()
                    .flatten()
                    .collect();
                (
                    resolved.queries,
                    resolved.target_season,
                    resolved_titles,
                    fallback_queries,
                )
            };

            let options = SearchOptions {
                query: query.clone(),
                sources: cli.source.to_sources(&app_config),
                limit: cli.limit,
                min_seeders: cli.min_seeders,
                prefer_russian,
                include_single_episodes: cli.all_episodes,
                target_season: resolved_target_season,
                resolved_titles,
                fallback_queries,
            };

            eprintln!("{} \"{query}\"...", texts.btn_search);
            let report = client
                .search_queries(&search_queries, &options)
                .await
                .context("torrent search failed")?;

            for warning in &report.warnings {
                eprintln!("[!] {warning}");
            }

            if report.results.is_empty() {
                println!("{} \"{query}\"", texts.cli_nothing_found);
                return Ok(());
            }

            let torrent_options: Vec<TorrentOption> =
                report.results.into_iter().map(TorrentOption).collect();

            let selected_torrent = match Select::new(texts.cli_select_torrent, torrent_options)
                .with_page_size(15)
                .prompt()
            {
                Ok(TorrentOption(t)) => t,
                Err(err) if is_inquire_abort(&err) => return Ok(()),
                Err(err) => return Err(err.into()),
            };

            let uri = selected_torrent
                .best_source_uri()
                .ok_or_else(|| anyhow!("missing magnet or .torrent URI"))?
                .to_owned();

            (
                selected_torrent.title,
                uri,
                None,
                anime_id_hint,
                total_eps_hint,
                bound_season_hint,
            )
        }
    };

    let keep_files = cli.keep || cli.output.is_some();
    let engine_config = TorrentEngineConfig {
        download_dir: cli.output,
        keep_files,
        disable_upload: !cli.seed && app_config.disable_upload,
        metadata_timeout: Duration::from_secs(cli.metadata_timeout),
    };

    eprintln!("{}", texts.cli_connecting_torrent);
    let mut engine = TorrentEngine::new(engine_config)
        .await
        .context("failed to start BitTorrent engine")?;

    let loaded = tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\nCancelling connection...");
            let _ = engine.shutdown().await;
            return Ok(());
        }
        res = engine.open_torrent(&source_uri) => match res {
            Ok(loaded) => loaded,
            Err(err) => {
                let _ = engine.shutdown().await;
                return Err(err).context("failed to fetch torrent metadata");
            }
        }
    };

    let history_entry = match preloaded_entry {
        Some(entry) => Some(entry),
        None => match history_store.get_entry(loaded.info_hash()).await {
            Ok(entry) => entry,
            Err(err) => {
                eprintln!("[warning] failed to read history: {err}");
                None
            }
        },
    };

    let selection = match choose_episode_and_resume(&loaded, history_entry.as_ref(), cli.continue_watching, texts)
    {
        Ok(Some(sel)) => sel,
        Ok(None) => {
            let _ = engine.shutdown().await;
            return Ok(());
        }
        Err(err) => {
            let _ = engine.shutdown().await;
            return Err(err);
        }
    };

    let (selected_episode, start_at_secs) = selection;

    let matched_tracks = match loaded.tracks_for_episode(selected_episode.file_id) {
        Ok(tracks) => tracks,
        Err(err) => {
            let _ = engine.shutdown().await;
            return Err(err.into());
        }
    };

    let audio_candidates: Vec<ExternalTrack> = matched_tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Audio)
        .cloned()
        .collect();
    let subtitle_candidates: Vec<ExternalTrack> = matched_tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Subtitle)
        .cloned()
        .collect();

    let user_chose_audio = history_entry
        .as_ref()
        .is_some_and(|e| e.preferred_audio_label.is_some() || !e.episodes.is_empty());
    let preferred_audio_owned = history_entry
        .as_ref()
        .and_then(|e| e.preferred_audio_label.clone())
        .or_else(|| {
            (!user_chose_audio).then(|| {
                auto_select_external_audio(&audio_candidates, &app_config.preferred_audio_lang)
                    .map(extract_track_signature)
            })?
        });
    let preferred_sub = history_entry
        .as_ref()
        .and_then(|e| e.preferred_sub_label.as_deref());

    let mut extra_file_ids = Vec::new();
    let chosen_audio = match prompt_track_choice(
        texts.cli_select_audio,
        texts.builtin_audio_only,
        audio_candidates,
        preferred_audio_owned.as_deref(),
    ) {
        Ok(opt) => opt,
        Err(err) if is_inquire_abort(&err) => {
            let _ = engine.shutdown().await;
            return Ok(());
        }
        Err(err) => {
            let _ = engine.shutdown().await;
            return Err(err.into());
        }
    };
    if let Some(ref track) = chosen_audio {
        extra_file_ids.push(track.file_id);
    }

    let chosen_sub = match prompt_track_choice(
        texts.cli_select_subs,
        texts.no_external_subs,
        subtitle_candidates,
        preferred_sub,
    ) {
        Ok(opt) => opt,
        Err(err) if is_inquire_abort(&err) => {
            let _ = engine.shutdown().await;
            return Ok(());
        }
        Err(err) => {
            let _ = engine.shutdown().await;
            return Err(err.into());
        }
    };
    if let Some(ref track) = chosen_sub {
        extra_file_ids.push(track.file_id);
    }

    let chosen_audio_label = chosen_audio.as_ref().map(extract_track_signature);
    let chosen_sub_label = chosen_sub.as_ref().map(extract_track_signature);

    let stream_handle = match loaded
        .start_stream(selected_episode.file_id, &extra_file_ids)
        .await
    {
        Ok(handle) => handle,
        Err(err) => {
            let _ = engine.shutdown().await;
            return Err(err).context("failed to start local HTTP stream");
        }
    };

    let audio_urls: Vec<&str> = stream_handle
        .audio_tracks()
        .iter()
        .map(|t| t.url.as_str())
        .collect();
    let subtitle_urls: Vec<&str> = stream_handle
        .subtitle_tracks()
        .iter()
        .map(|t| t.url.as_str())
        .collect();

    let player_kind: PlayerKind = match cli.player {
        PlayerArg::Auto => app_config.player_kind(),
        other => other.into(),
    };
    let ipc_path = generate_ipc_path();
    let audio_lang = app_config.audio_lang_list();
    let sub_lang = app_config.sub_lang_list();
    println!("\nStream ready:");
    println!("  File:  {}", stream_handle.episode().name);
    if let Some(secs) = start_at_secs.filter(|s| *s > RESUME_THRESHOLD_SECS) {
        println!("  Start: {}", format_duration(secs));
    }
    println!("  URL:   {}", stream_handle.url());
    for track in stream_handle.audio_tracks() {
        println!("  Audio: {} -> {}", track.track.label, track.url);
    }
    for track in stream_handle.subtitle_tracks() {
        println!("  Subs:  {} -> {}", track.track.label, track.url);
    }
    println!("  Cache: {}", engine.work_dir().display());

    let player_backend = DesktopProcessPlayer::new();
    let launch_opts = PlayerLaunchOptions {
        video_url: stream_handle.url(),
        audio_urls: &audio_urls,
        subtitle_urls: &subtitle_urls,
        media_title: Some(&stream_handle.episode().name),
        ipc_path: Some(&ipc_path),
        start_at_secs,
        audio_lang: audio_lang.as_deref(),
        sub_lang: sub_lang.as_deref(),
    };

    let launched = match player_backend.launch(player_kind, &launch_opts).await {
        Ok(session) => session,
        Err(err) => {
            stream_handle.stop().await;
            let _ = engine.shutdown().await;
            return Err(err).context("failed to launch external player");
        }
    };

    match launched {
        Some(mut player_session) => {
            println!("Launching player: {}", player_session.display_name());
            println!("Close the player or press Ctrl+C to stop...\n");

            let (anime_id_tx, anime_id_rx) = tokio::sync::watch::channel(resolved_anime_id);
            let (total_eps_tx, total_eps_rx) = tokio::sync::watch::channel(resolved_total_eps);
            let (bound_season_tx, bound_season_rx) =
                tokio::sync::watch::channel(resolved_bound_season);
            if resolved_anime_id.is_none() {
                let query = {
                    let trimmed = torrent_title.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("Magnet Torrent") {
                        selected_episode.name.trim().to_owned()
                    } else {
                        trimmed.to_owned()
                    }
                };
                if !query.is_empty() {
                    let http = shared_http.clone();
                    let cfg = app_config.clone();
                    let mal_tok = match &active_tracker {
                        ActiveTracker::MyAnimeList(_) => {
                            tracker_tokens.as_ref().map(|t| t.access_token.clone())
                        }
                        ActiveTracker::Shikimori(_) => None,
                    };
                    tokio::spawn(async move {
                        let resolved = MetadataResolver::with_client(http)
                            .resolve_for_config(&query, &cfg, mal_tok.as_deref())
                            .await;
                        if let Some(id) = resolved.anime_id {
                            let _ = anime_id_tx.send(Some(id));
                            if let Some(tot) = resolved.total_episodes {
                                let _ = total_eps_tx.send(Some(tot));
                            }
                            if let Some(season) = resolved.target_season.or(Some(1)) {
                                let _ = bound_season_tx.send(Some(season));
                            }
                        }
                    });
                }
            }

            let mut watching_synced = false;
            if !player_session.has_ipc()
                && let Some(aid) = *anime_id_rx.borrow()
            {
                watching_synced = true;
                spawn_cli_ensure_watching(
                    shared_http.clone(),
                    app_config.clone(),
                    tracker_tokens.as_ref().map(|t| t.access_token.clone()),
                    active_tracker.clone(),
                    aid,
                    resolved_bound_season.or(*bound_season_rx.borrow()),
                    torrent_title.clone(),
                );
            }

            let mut stats_ticker = tokio::time::interval(Duration::from_secs(1));
            let mut save_ticker = tokio::time::interval(PERIODIC_SAVE_INTERVAL);
            save_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            save_ticker.tick().await;

            let mut printed_ipc_warning = false;

            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        eprintln!("\nStopping stream and player...");
                        break;
                    }
                    status = player_session.wait_exit() => {
                        match status {
                            Ok(Some(code)) => eprintln!("\nPlayer exited (code {code}). Stopping stream..."),
                            Ok(None) => eprintln!("\nPlayer exited. Stopping stream..."),
                            Err(err) => eprintln!("\nFailed waiting for player: {err}. Stopping stream..."),
                        }
                        break;
                    }
                    _ = save_ticker.tick() => {
                        let cur_anime_id = resolved_anime_id.or(*anime_id_rx.borrow());
                        let cur_total_eps = resolved_total_eps.or(*total_eps_rx.borrow());
                        if let Some(snap) = player_session.latest_snapshot().await
                            && (snap.position_secs > 0.0 || snap.eof_reached)
                        {
                            let update = build_progress_update(
                                &loaded,
                                &torrent_title,
                                &source_uri,
                                cur_anime_id,
                                cur_total_eps,
                                &selected_episode,
                                &chosen_audio_label,
                                &chosen_sub_label,
                                Some(snap),
                            );
                            if let Err(err) = history_store.record_progress(update).await {
                                eprintln!("\n[warning] failed to save progress: {err}");
                            }
                        } else if !printed_ipc_warning
                            && let Some(warn) = player_session.ipc_warning().await
                        {
                            printed_ipc_warning = true;
                            eprintln!("\n[warning] {warn}");
                        }
                    }
                    _ = stats_ticker.tick() => {
                        print_stats(&loaded);
                        if !watching_synced
                            && let Some(aid) = *anime_id_rx.borrow()
                        {
                            let snap = player_session.latest_snapshot().await;
                            let ipc_unavailable = !player_session.has_ipc()
                                || player_session.ipc_warning().await.is_some();
                            if ipc_unavailable || snap.is_some_and(should_trigger_auto_watching) {
                                watching_synced = true;
                                spawn_cli_ensure_watching(
                                    shared_http.clone(),
                                    app_config.clone(),
                                    tracker_tokens.as_ref().map(|t| t.access_token.clone()),
                                    active_tracker.clone(),
                                    aid,
                                    resolved_bound_season.or(*bound_season_rx.borrow()),
                                    torrent_title.clone(),
                                );
                            }
                        }
                    }
                }
            }

            let resolved_anime_id = resolved_anime_id.or(*anime_id_rx.borrow());
            let resolved_total_eps = resolved_total_eps.or(*total_eps_rx.borrow());
            let effective_bound_season = resolved_bound_season.or(*bound_season_rx.borrow());

            let (final_snap, final_warn) = match player_session.stop().await {
                Ok(report) => (report.snapshot, report.ipc_warning),
                Err(_) => (None, None),
            };
            if !printed_ipc_warning && let Some(warn) = final_warn {
                eprintln!("[warning] {warn}");
            }

            let update = build_progress_update(
                &loaded,
                &torrent_title,
                &source_uri,
                resolved_anime_id,
                resolved_total_eps,
                &selected_episode,
                &chosen_audio_label,
                &chosen_sub_label,
                final_snap,
            );
            match history_store.record_progress(update).await {
                Ok(saved_entry) => {
                    if let Some(ep) = saved_entry.episodes.get(&selected_episode.name) {
                        if ep.completed {
                            eprintln!("Progress saved: [✓].");
                            if let Some(anime_id) = resolved_anime_id.or(saved_entry.anime_id) {
                                let total_hint = resolved_total_eps.or(saved_entry.total_episodes);
                                let mal_token = match &active_tracker {
                                    ActiveTracker::MyAnimeList(_) => {
                                        tracker_tokens.as_ref().map(|t| t.access_token.as_str())
                                    }
                                    ActiveTracker::Shikimori(_) => None,
                                };
                                if let Some((guarded_anime_id, guarded_total_eps)) =
                                    resolve_guarded_tracker_target(
                                        &shared_http,
                                        &app_config,
                                        mal_token,
                                        Some(anime_id),
                                        effective_bound_season,
                                        &torrent_title,
                                    )
                                    .await
                                {
                                    let effective_total_hint = if guarded_anime_id == anime_id {
                                        total_hint.or(guarded_total_eps)
                                    } else {
                                        guarded_total_eps
                                    };
                                    let torrent_video_episodes: Vec<u32> = loaded
                                        .episodes()
                                        .iter()
                                        .filter_map(|e| whole_episode_number(e.episode_number))
                                        .collect();
                                    match sync_or_queue_completed_episode(
                                        &active_tracker,
                                        &history_store,
                                        guarded_anime_id,
                                        ep.episode_number,
                                        effective_total_hint,
                                        &torrent_video_episodes,
                                    )
                                    .await
                                    {
                                    EpisodeSyncOutcome::Synced(rate) => eprintln!(
                                        "{active_tracker_name} {}: {} ({}/{})",
                                        texts.msg_tracker_synced,
                                        rate.localized_title(app_config.language),
                                        rate.episodes,
                                        rate.total_episodes
                                    ),
                                    EpisodeSyncOutcome::SkippedNoRegression { current_episodes } => {
                                        eprintln!(
                                            "{active_tracker_name}: {} #{current_episodes}).",
                                            texts.msg_tracker_no_regression
                                        );
                                    }
                                    EpisodeSyncOutcome::QueuedOffline { episode } => eprintln!(
                                        "{active_tracker_name} {}: #{episode}",
                                        texts.msg_tracker_queued_offline
                                    ),
                                    EpisodeSyncOutcome::Error(err) => eprintln!(
                                        "[!] {}: {err}",
                                        texts.msg_tracker_sync_error
                                    ),
                                    EpisodeSyncOutcome::NotConnected
                                    | EpisodeSyncOutcome::SkippedInvalidEpisode => {}
                                    }
                                }
                            }
                        } else if final_snap.is_some() {
                            eprintln!(
                                "Progress: {} / {}",
                                format_duration(ep.position_secs),
                                format_duration(ep.duration_secs)
                            );
                        }
                    }
                }
                Err(err) => {
                    eprintln!("[!] {err}");
                }
            }
        }
        None => {
            if player_kind == PlayerKind::Auto {
                eprintln!(
                    "[warning] Neither iina-cli nor mpv was found — open the URL manually."
                );
            }
            println!("\nOpen manually in your player:");
            println!("  mpv \"{}\"", stream_handle.url());
            println!("Press Ctrl+C to stop...\n");

            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        eprintln!("\nStopping stream...");
                        break;
                    }
                    _ = ticker.tick() => {
                        print_stats(&loaded);
                    }
                }
            }
        }
    }

    stream_handle.stop().await;
    let saved_path = engine.work_dir().to_path_buf();
    engine
        .shutdown()
        .await
        .context("failed to shut down BitTorrent session")?;

    if keep_files {
        eprintln!("{} {}", texts.cli_saved_to, saved_path.display());
    } else {
        eprintln!("{}", texts.cli_cache_cleaned);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_progress_update(
    loaded: &LoadedTorrent,
    torrent_title: &str,
    source_uri: &str,
    anime_id: Option<u64>,
    total_episodes: Option<u32>,
    episode: &EpisodeFile,
    preferred_audio_label: &Option<String>,
    preferred_sub_label: &Option<String>,
    playback: Option<PlaybackSnapshot>,
) -> ProgressUpdate {
    ProgressUpdate {
        info_hash: loaded.info_hash().to_owned(),
        torrent_title: torrent_title.to_owned(),
        magnet: source_uri.to_owned(),
        anime_id,
        total_episodes,
        file_id: episode.file_id,
        file_name: episode.name.clone(),
        episode_number: episode.episode_number,
        preferred_audio_label: preferred_audio_label.clone(),
        preferred_sub_label: preferred_sub_label.clone(),
        playback,
    }
}

fn choose_episode_and_resume(
    loaded: &LoadedTorrent,
    history_entry: Option<&WatchEntry>,
    continue_mode: bool,
    texts: &Texts,
) -> Result<Option<(EpisodeFile, Option<f64>)>> {
    let episodes = loaded.episodes();
    if episodes.is_empty() {
        return Ok(None);
    }

    if continue_mode && let Some(entry) = history_entry {
        let last_idx = episodes
            .iter()
            .position(|ep| ep.name == entry.last_file_name)
            .or_else(|| episodes.iter().position(|ep| ep.file_id == entry.last_file_id));

        if let Some(idx) = last_idx {
            let last_ep = &episodes[idx];
            let last_prog = entry.episodes.get(&last_ep.name);
            let is_completed = last_prog.is_some_and(|p| p.completed);

            if is_completed {
                if let Some(next_ep) = episodes.get(idx + 1) {
                    let next_label = format_episode_tag(next_ep);
                    let menu = vec![
                        ResumeMenuOption {
                            label: format!(
                                "Next episode [{next_label}] (from 0:00) — {}",
                                basename(&next_ep.name)
                            ),
                            action: ResumeAction::PlayEpisode {
                                episode: next_ep.clone(),
                                start_at_secs: None,
                            },
                        },
                        ResumeMenuOption {
                            label: "Choose an episode from the full list".to_owned(),
                            action: ResumeAction::ChooseFromList {
                                starting_cursor: idx + 1,
                            },
                        },
                    ];

                    match Select::new("Previous episode completed:", menu).prompt() {
                        Ok(choice) => match choice.action {
                            ResumeAction::PlayEpisode {
                                episode,
                                start_at_secs,
                            } => return Ok(Some((episode, start_at_secs))),
                            ResumeAction::ChooseFromList { starting_cursor } => {
                                return select_episode_from_list(
                                    episodes,
                                    history_entry,
                                    starting_cursor,
                                    texts,
                                );
                            }
                        },
                        Err(err) if is_inquire_abort(&err) => return Ok(None),
                        Err(err) => return Err(err.into()),
                    }
                } else {
                    return select_episode_from_list(episodes, history_entry, idx, texts);
                }
            } else {
                let saved_pos = last_prog.map(|p| p.position_secs).unwrap_or(0.0);
                let ep_label = format_episode_tag(last_ep);
                let mut menu = Vec::new();
                if saved_pos > RESUME_THRESHOLD_SECS {
                    menu.push(ResumeMenuOption {
                        label: format!(
                            "Resume [{ep_label}] from {} — {}",
                            format_duration(saved_pos),
                            basename(&last_ep.name)
                        ),
                        action: ResumeAction::PlayEpisode {
                            episode: last_ep.clone(),
                            start_at_secs: Some(saved_pos),
                        },
                    });
                    menu.push(ResumeMenuOption {
                        label: format!("Start [{ep_label}] from the beginning (0:00)"),
                        action: ResumeAction::PlayEpisode {
                            episode: last_ep.clone(),
                            start_at_secs: None,
                        },
                    });
                } else {
                    menu.push(ResumeMenuOption {
                        label: format!(
                            "Watch [{ep_label}] from the beginning — {}",
                            basename(&last_ep.name)
                        ),
                        action: ResumeAction::PlayEpisode {
                            episode: last_ep.clone(),
                            start_at_secs: None,
                        },
                    });
                }
                menu.push(ResumeMenuOption {
                    label: "Choose another episode from the list".to_owned(),
                    action: ResumeAction::ChooseFromList {
                        starting_cursor: idx,
                    },
                });

                match Select::new("Resume episode:", menu).prompt() {
                    Ok(choice) => match choice.action {
                        ResumeAction::PlayEpisode {
                            episode,
                            start_at_secs,
                        } => return Ok(Some((episode, start_at_secs))),
                        ResumeAction::ChooseFromList { starting_cursor } => {
                            return select_episode_from_list(
                                episodes,
                                history_entry,
                                starting_cursor,
                                texts,
                            );
                        }
                    },
                    Err(err) if is_inquire_abort(&err) => return Ok(None),
                    Err(err) => return Err(err.into()),
                }
            }
        }
    }

    let starting_cursor = history_entry
        .and_then(|entry| {
            episodes
                .iter()
                .position(|ep| ep.name == entry.last_file_name)
                .map(|idx| {
                    let completed = entry
                        .episodes
                        .get(&episodes[idx].name)
                        .is_some_and(|p| p.completed);
                    if completed && idx + 1 < episodes.len() {
                        idx + 1
                    } else {
                        idx
                    }
                })
        })
        .unwrap_or(0);

    select_episode_from_list(episodes, history_entry, starting_cursor, texts)
}

fn select_episode_from_list(
    episodes: &[EpisodeFile],
    history_entry: Option<&WatchEntry>,
    starting_cursor: usize,
    texts: &Texts,
) -> Result<Option<(EpisodeFile, Option<f64>)>> {
    let selected_episode = if episodes.len() == 1 {
        episodes[0].clone()
    } else {
        let options: Vec<EpisodeOption> = episodes
            .iter()
            .map(|ep| EpisodeOption {
                episode: ep.clone(),
                progress: history_entry.and_then(|e| e.episodes.get(&ep.name).cloned()),
            })
            .collect();

        let cursor = starting_cursor.min(options.len().saturating_sub(1));
        match Select::new(texts.cli_select_episode, options)
            .with_page_size(15)
            .with_starting_cursor(cursor)
            .prompt()
        {
            Ok(opt) => opt.episode,
            Err(err) if is_inquire_abort(&err) => return Ok(None),
            Err(err) => return Err(err.into()),
        }
    };

    let Some(start_at_secs) = prompt_resume_if_started(&selected_episode, history_entry)? else {
        return Ok(None);
    };
    Ok(Some((selected_episode, start_at_secs)))
}

fn prompt_resume_if_started(
    episode: &EpisodeFile,
    history_entry: Option<&WatchEntry>,
) -> Result<Option<Option<f64>>> {
    let Some(resume_secs) = resume_position_for_episode(history_entry, &episode.name) else {
        return Ok(Some(None));
    };
    let progress = history_entry
        .and_then(|e| e.episodes.get(&episode.name))
        .expect("resume_position_for_episode verified episode exists");

    let pos_str = format_duration(resume_secs);
    let dur_str = if progress.duration_secs > 0.0 {
        format!(" / {}", format_duration(progress.duration_secs))
    } else {
        String::new()
    };

    let menu = vec![
        ResumeMenuOption {
            label: format!("Resume from {pos_str}{dur_str}"),
            action: ResumeAction::PlayEpisode {
                episode: episode.clone(),
                start_at_secs: Some(progress.position_secs),
            },
        },
        ResumeMenuOption {
            label: "Start from the beginning (0:00)".to_owned(),
            action: ResumeAction::PlayEpisode {
                episode: episode.clone(),
                start_at_secs: None,
            },
        },
    ];

    match Select::new("Saved progress found:", menu).prompt() {
        Ok(choice) => match choice.action {
            ResumeAction::PlayEpisode { start_at_secs, .. } => Ok(Some(start_at_secs)),
            ResumeAction::ChooseFromList { .. } => Ok(Some(None)),
        },
        Err(err) if is_inquire_abort(&err) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn print_stats(loaded: &LoadedTorrent) {
    let stats = loaded.stats();
    let mut stderr = io::stderr().lock();
    let _ = write!(
        stderr,
        "\rDownloaded: {:>9} / {:>9} ({:>5.1}%) | Speed: {:>9}/s | Peers: {:>3}   ",
        format_bytes(stats.downloaded_bytes),
        format_bytes(stats.total_bytes),
        stats.progress_percent(),
        format_bytes(stats.download_speed_bps),
        stats.connected_peers,
    );
    let _ = stderr.flush();
}

fn prompt_track_choice(
    prompt_title: &str,
    none_label: &str,
    tracks: Vec<ExternalTrack>,
    preferred_label: Option<&str>,
) -> std::result::Result<Option<ExternalTrack>, InquireError> {
    if tracks.is_empty() {
        return Ok(None);
    }

    let preferred_idx = preferred_label.and_then(|pref| {
        let matched = match_preferred_track(&tracks, pref)?;
        tracks.iter().position(|t| t.file_id == matched.file_id)
    });

    let mut options = Vec::with_capacity(tracks.len() + 1);
    if let Some(idx) = preferred_idx {
        let mut tracks = tracks;
        let favored = tracks.remove(idx);
        options.push(TrackOption::External {
            track: favored,
            preferred: true,
        });
        options.push(TrackOption::BuiltInOnly(none_label.to_owned()));
        options.extend(tracks.into_iter().map(|track| TrackOption::External {
            track,
            preferred: false,
        }));
    } else {
        options.push(TrackOption::BuiltInOnly(none_label.to_owned()));
        options.extend(tracks.into_iter().map(|track| TrackOption::External {
            track,
            preferred: false,
        }));
    }

    match Select::new(prompt_title, options)
        .with_page_size(12)
        .prompt()?
    {
        TrackOption::BuiltInOnly(_) => Ok(None),
        TrackOption::External { track, .. } => Ok(Some(track)),
    }
}

fn format_episode_tag(ep: &EpisodeFile) -> String {
    match ep.episode_number {
        Some(n) if (n.fract()).abs() < f32::EPSILON => format!("Ep {:>3}", n as u32),
        Some(n) => format!("Ep {:>4.1}", n),
        None => "Video ".to_owned(),
    }
}

fn format_progress_badge(p: &EpisodeProgress) -> String {
    if p.completed {
        "[✓]".to_owned()
    } else if p.position_secs > 0.0 {
        let pos = format_duration(p.position_secs);
        if p.duration_secs > 0.0 {
            format!("[{pos} / {}]", format_duration(p.duration_secs))
        } else {
            format!("[{pos}]")
        }
    } else {
        String::new()
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_russian_lang(raw: &str) -> bool {
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .any(|lang| matches!(lang.as_str(), "rus" | "ru"))
}

fn is_inquire_abort(err: &InquireError) -> bool {
    matches!(
        err,
        InquireError::OperationCanceled | InquireError::OperationInterrupted
    )
}

fn prompt_query(texts: &Texts) -> Result<Option<String>> {
    match Text::new(texts.cli_search_prompt).prompt() {
        Ok(input) => {
            let trimmed = input.trim().to_owned();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed))
            }
        }
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut shortened: String = collected
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        shortened.push('…');
        shortened
    } else {
        collected
    }
}

fn print_cli_auth_guide(config: &AppConfig, provider: TrackerProvider, texts: &Texts) {
    println!("{} {}", texts.cli_auth_not_connected, provider.display_name());
    println!();
    println!("{}", texts.cli_auth_quick_3_steps);
    match provider {
        TrackerProvider::Shikimori => {
            if let Some(client_id) = config.resolved_shikimori_client_id() {
                if let Ok(auth_url) = build_authorize_url(DEFAULT_SHIKIMORI_BASE_URL, client_id) {
                    println!("  1. {auth_url}");
                }
                println!("  2. {}", texts.shiki_step2_scope);
                println!("  3. anistream auth --tracker shikimori --code <CODE>");
            } else {
                println!(
                    "  1. {SHIKIMORI_NEW_APP_URL}\n     (Redirect URI: {SHIKIMORI_OAUTH_REDIRECT_URI}, scope: user_rates)"
                );
                println!("  2. anistream auth --tracker shikimori");
                println!("  3. anistream auth --tracker shikimori --client-id <ID> --client-secret <SECRET> --code <CODE>");
            }
        }
        TrackerProvider::MyAnimeList => {
            println!("  1. {MAL_API_CONFIG_URL}\n     (App Type: Other, Redirect URL: {DEFAULT_MAL_REDIRECT_URI})");
            println!("  2. anistream auth --tracker mal");
            println!("  3. anistream auth --tracker mal --client-id <ID> --code \"http://localhost/?code=...\"");
        }
    }
}

async fn run_cli_auth(
    app_config: &mut AppConfig,
    args: &AuthArgs,
    shared_http: anistream_core::HttpClient,
) -> Result<()> {
    let provider = args.tracker.map(Into::into).unwrap_or(app_config.active_tracker);
    let texts = app_config.texts();

    match provider {
        TrackerProvider::Shikimori => run_cli_auth_shikimori(app_config, args, shared_http, texts).await,
        TrackerProvider::MyAnimeList => run_cli_auth_mal(app_config, args, shared_http, texts).await,
    }
}

async fn run_cli_auth_shikimori(
    app_config: &mut AppConfig,
    args: &AuthArgs,
    shared_http: anistream_core::HttpClient,
    texts: &Texts,
) -> Result<()> {
    let mut dirty = false;
    if let Some(ref id) = args.client_id {
        app_config.shikimori_client_id = id.trim().to_owned();
        dirty = true;
    } else if app_config.resolved_shikimori_client_id().is_none() {
        println!(
            "1. {SHIKIMORI_NEW_APP_URL}\n   Redirect URI: {SHIKIMORI_OAUTH_REDIRECT_URI}\n   Scopes: user_rates\n"
        );
        let id = Text::new("Client ID:").prompt()?;
        app_config.shikimori_client_id = id.trim().to_owned();
        dirty = true;
    }

    if let Some(ref secret) = args.client_secret {
        app_config.shikimori_client_secret = secret.trim().to_owned();
        dirty = true;
    } else if app_config.resolved_shikimori_client_secret().is_none() {
        let secret = Text::new("Client Secret:").prompt()?;
        app_config.shikimori_client_secret = secret.trim().to_owned();
        dirty = true;
    }

    if dirty {
        app_config
            .save()
            .await
            .context("failed to save keys to config.toml")?;
    }

    let client_id = app_config
        .resolved_shikimori_client_id()
        .ok_or_else(|| anyhow!("{}", texts.err_oauth_missing_shiki_keys))?;
    let auth_url = build_authorize_url(DEFAULT_SHIKIMORI_BASE_URL, client_id)?;

    let raw_code = if let Some(ref code) = args.code {
        code.trim().to_owned()
    } else {
        println!("\n2. {auth_url}\n");
        Text::new(texts.lbl_auth_code)
            .prompt()?
            .trim()
            .to_owned()
    };

    let account = ShikimoriAccountClient::from_config_with_client(shared_http, app_config);
    match account.exchange_code(&raw_code).await {
        Ok(tokens) => {
            let nick = tokens.nickname.as_deref().unwrap_or("user");
            println!("{} Shikimori ({nick})", texts.cli_auth_done);
            println!("{}", texts.cli_auth_next_list);
            Ok(())
        }
        Err(err) => Err(anyhow!("{}", format_oauth_error(&err.to_string(), texts, false))),
    }
}

async fn run_cli_auth_mal(
    app_config: &mut AppConfig,
    args: &AuthArgs,
    shared_http: anistream_core::HttpClient,
    texts: &Texts,
) -> Result<()> {
    let mut dirty = false;
    if let Some(ref id) = args.client_id {
        app_config.mal_client_id = id.trim().to_owned();
        dirty = true;
    } else if app_config.resolved_mal_client_id().is_none() {
        println!(
            "1. {MAL_API_CONFIG_URL}\n   App Type: Other | Redirect URL: {DEFAULT_MAL_REDIRECT_URI}\n"
        );
        let id = Text::new("MAL Client ID:").prompt()?;
        app_config.mal_client_id = id.trim().to_owned();
        dirty = true;
    }

    if let Some(ref secret) = args.client_secret {
        app_config.mal_client_secret = secret.trim().to_owned();
        dirty = true;
    }

    if dirty {
        app_config
            .save()
            .await
            .context("failed to save keys to config.toml")?;
    }

    if app_config.resolved_mal_client_id().is_none() {
        return Err(anyhow!("{}", texts.err_oauth_missing_mal_id));
    }

    let account = MalAccountClient::from_config_with_client(shared_http, app_config);
    let (verifier, auth_url) = account.begin_authorize(Some(DEFAULT_MAL_REDIRECT_URI)).await?;

    let raw_code = if let Some(ref code) = args.code {
        code.trim().to_owned()
    } else {
        println!("\n2. {auth_url}\n");
        println!("   {}", texts.mal_step4_hint);
        Text::new(texts.lbl_auth_code)
            .prompt()?
            .trim()
            .to_owned()
    };

    match account
        .exchange_code(&raw_code, Some(&verifier), Some(DEFAULT_MAL_REDIRECT_URI))
        .await
    {
        Ok(tokens) => {
            let nick = tokens.nickname.as_deref().unwrap_or("user");
            println!("{} MyAnimeList ({nick})", texts.cli_auth_done);
            println!("{}", texts.cli_auth_next_list);
            Ok(())
        }
        Err(err) => Err(anyhow!("{}", format_oauth_error(&err.to_string(), texts, true))),
    }
}

fn spawn_cli_ensure_watching(
    http: anistream_core::HttpClient,
    config: AppConfig,
    mal_token: Option<String>,
    tracker: ActiveTracker,
    anime_id: u64,
    bound_season: Option<u32>,
    torrent_title: String,
) {
    tokio::spawn(async move {
        let Some((guarded_anime_id, _)) = resolve_guarded_tracker_target(
            &http,
            &config,
            mal_token.as_deref(),
            Some(anime_id),
            bound_season,
            &torrent_title,
        )
        .await
        else {
            return;
        };

        let provider_name = tracker.provider().display_name();
        match tracker.ensure_watching(guarded_anime_id).await {
            Ok(EnsureWatchingOutcome::Added(rate)) => {
                anistream_core::log_info!(
                    anistream_core::LogCategory::Tracker,
                    "TRACKER/AUTO",
                    "Auto-added anime_id={} to Watching ({})",
                    rate.anime_id,
                    provider_name
                );
            }
            Ok(EnsureWatchingOutcome::PromotedFromPlanned(rate)) => {
                anistream_core::log_info!(
                    anistream_core::LogCategory::Tracker,
                    "TRACKER/AUTO",
                    "Auto-promoted anime_id={} from Planned to Watching ({})",
                    rate.anime_id,
                    provider_name
                );
            }
            Ok(EnsureWatchingOutcome::AlreadyTracked(status)) => {
                anistream_core::log_info!(
                    anistream_core::LogCategory::Tracker,
                    "TRACKER/AUTO",
                    "Auto-watching skipped for anime_id={guarded_anime_id} ({provider_name}): already {:?}",
                    status
                );
            }
            Ok(EnsureWatchingOutcome::NotAuthenticated) => {
                anistream_core::log_info!(
                    anistream_core::LogCategory::Tracker,
                    "TRACKER/AUTO",
                    "Auto-watching skipped for anime_id={guarded_anime_id}: tracker account not connected"
                );
            }
            Err(err) => {
                anistream_core::log_warn!(
                    anistream_core::LogCategory::Tracker,
                    "TRACKER/AUTO",
                    "Auto-watching failed for anime_id={guarded_anime_id} ({provider_name}): {}",
                    anistream_core::format_error_chain(&err)
                );
            }
        }
    });
}
