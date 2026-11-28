use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use anistream_core::{
    ActiveTracker, AnimeTracker, AppConfig, AppLanguage, DEFAULT_SHIKIMORI_API_URL,
    DesktopProcessPlayer, DownloadEpisodeRequest, DownloadLiveStats, DownloadManager,
    DownloadRequest, EnsureWatchingOutcome, EpisodeFile, EpisodeSyncOutcome, ExternalTrack,
    HistoryStore, HttpClient, LibraryEntry, LibraryEpisode, LibraryStore, LoadedTorrent,
    MalAccountClient, MetadataResolver, PieceBucketState, PlaybackSnapshot, PlayerBackend,
    PlayerKind, PlayerLaunchOptions, PlayerSession, ProgressUpdate, RateStatus, RateUpsertOutcome,
    ResolvedPlayerKind, RussianTitleCache, SHIKIMORI_RU_BATCH_SIZE, SearchClient, SearchConfig,
    SearchOptions, ShikimoriAccountClient, ShikimoriTokens, SourceReport, StreamHandle,
    StreamStats, TorrentEngine, TorrentEngineConfig, TorrentResult, TrackKind, TrackerProvider,
    TrackerSource, UserAnimeRate, WatchEntry, build_shared_http_client_with_proxy,
    chunk_anime_ids_for_batch, detect_player, detect_season_marker,
    fetch_shikimori_russian_titles_batch, format_oauth_error, format_score_label,
    generate_ipc_path, resolve_guarded_tracker_target, should_trigger_auto_watching,
    sync_or_queue_completed_episode, whole_episode_number,
};
use eframe::egui;
use tokio::sync::mpsc;

const TELEMETRY_INTERVAL: Duration = Duration::from_millis(500);
const AUTOSAVE_INTERVAL: Duration = Duration::from_secs(12);
const LIBRARY_SYNC_INTERVAL: Duration = Duration::from_secs(1);

/// Episode and matched external tracks for GUI display.
#[derive(Debug, Clone)]
pub struct EpisodeEntry {
    pub episode: EpisodeFile,
    pub audio_tracks: Vec<ExternalTrack>,
    pub subtitle_tracks: Vec<ExternalTrack>,
}

/// Commands sent from the GUI thread to the async `tokio` worker.
pub enum BackendCommand {
    Init,
    LoadHistory,
    LoadLibrary,
    Search {
        query: String,
        raw: bool,
        include_single_episodes: bool,
    },
    OpenTorrent {
        title: String,
        source_uri: String,
        anime_id: Option<u64>,
        total_episodes: Option<u32>,
        bound_season: Option<u32>,
    },
    CancelOpenTorrent,
    BindTorrentAnime {
        info_hash: String,
        anime_id: u64,
        total_episodes: Option<u32>,
    },
    TrackerSaveKeys {
        provider: TrackerProvider,
        client_id: String,
        client_secret: String,
    },
    TrackerConnect {
        provider: TrackerProvider,
        client_id: String,
        client_secret: String,
        code: String,
        code_verifier: Option<String>,
        redirect_uri: Option<String>,
    },
    TrackerLogout {
        provider: TrackerProvider,
    },
    TrackerFetchRates {
        status: Option<RateStatus>,
    },
    ResolveMalRussianTitles(Vec<u64>),
    TrackerSetEpisodes {
        anime_id: u64,
        episodes: u32,
        total_episodes: Option<u32>,
    },
    TrackerSetStatus {
        anime_id: u64,
        status: RateStatus,
        episodes: u32,
        total_episodes: Option<u32>,
    },
    TrackerSetScore {
        anime_id: u64,
        score: u8,
        previous_score: u8,
    },
    ResetEpisodeProgress {
        info_hash: String,
        file_id: usize,
        file_name: String,
    },
    StartPlayback {
        episode: EpisodeFile,
        extra_file_ids: Vec<usize>,
        audio_label: Option<String>,
        sub_label: Option<String>,
        start_at_secs: Option<f64>,
        player_kind: PlayerKind,
    },
    StartOfflinePlayback {
        entry: LibraryEntry,
        episode: LibraryEpisode,
        start_at_secs: Option<f64>,
        player_kind: PlayerKind,
    },
    StopPlayback,
    DownloadEpisodes {
        episodes: Vec<DownloadEpisodeRequest>,
    },
    PauseDownload {
        info_hash: String,
    },
    ResumeDownload {
        info_hash: String,
    },
    DeleteLibraryEntry {
        info_hash: String,
        delete_files: bool,
    },
    DeleteLibraryEpisode {
        info_hash: String,
        file_id: usize,
        delete_files: bool,
    },
    SaveConfig(AppConfig),
    Shutdown(tokio::sync::oneshot::Sender<()>),
}

/// Events emitted from the `tokio` worker to the GUI.
pub enum BackendEvent {
    Initialized {
        config: Box<AppConfig>,
        detected_player: Option<ResolvedPlayerKind>,
        history: Vec<WatchEntry>,
        library: Vec<LibraryEntry>,
        library_live: BTreeMap<String, DownloadLiveStats>,
        shikimori_tokens: Option<ShikimoriTokens>,
        mal_tokens: Option<ShikimoriTokens>,
        ru_titles: BTreeMap<u64, String>,
    },
    ConfigSaved {
        config: AppConfig,
        detected_player: Option<ResolvedPlayerKind>,
    },
    ConfigSaveFailed(String),
    HistoryLoaded(Vec<WatchEntry>),
    LibraryUpdated {
        entries: Vec<LibraryEntry>,
        live: BTreeMap<String, DownloadLiveStats>,
    },
    DownloadQueued {
        title: String,
        episode_count: usize,
    },
    TrackerResolved {
        anime_id: Option<u64>,
        total_episodes: Option<u32>,
        target_season: Option<u32>,
        romaji: Option<String>,
        russian: Option<String>,
        english: Option<String>,
        provider: TrackerProvider,
    },
    TrackerAuthChanged {
        provider: TrackerProvider,
        tokens: Option<ShikimoriTokens>,
        message: String,
    },
    TrackerAuthFailed(String),
    TrackerRatesLoaded {
        status: Option<RateStatus>,
        rates: Vec<UserAnimeRate>,
    },
    MalRussianTitlesResolved(Vec<(u64, String)>),
    TrackerRateUpdated(UserAnimeRate),
    TrackerScoreUpdated {
        anime_id: u64,
        score: u8,
    },
    TrackerScoreFailed {
        anime_id: u64,
        previous_score: u8,
        error: String,
    },
    TrackerAutoWatching(EnsureWatchingOutcome),
    TrackerSyncNotice(String),
    EpisodeProgressReset {
        info_hash: String,
        entry: Option<WatchEntry>,
    },
    SearchCompleted {
        query: String,
        results: Vec<TorrentResult>,
        warnings: Vec<String>,
        source_reports: Vec<SourceReport>,
    },
    SearchFailed(String),
    TorrentOpened {
        torrent_title: String,
        episodes: Vec<EpisodeEntry>,
        history_entry: Option<WatchEntry>,
    },
    TorrentOpenFailed(String),
    TorrentOpenCancelled,
    StreamStarted {
        file_name: String,
        url: String,
        player_name: String,
    },
    StreamTelemetry {
        stats: StreamStats,
        playback: Option<PlaybackSnapshot>,
        piece_map: Vec<PieceBucketState>,
    },
    StreamWarning(String),
    StreamStopped {
        saved_entry: Option<WatchEntry>,
        message: String,
        player_exited: bool,
    },
    Error(String),
}

enum PlaybackSource {
    Stream(StreamHandle),
    Offline,
}

struct ActivePlaybackSession {
    source: PlaybackSource,
    info_hash: String,
    torrent_title: String,
    magnet: String,
    anime_id: Option<u64>,
    total_episodes: Option<u32>,
    bound_season: Option<u32>,
    anime_id_rx: tokio::sync::watch::Receiver<Option<u64>>,
    total_episodes_rx: tokio::sync::watch::Receiver<Option<u32>>,
    bound_season_rx: tokio::sync::watch::Receiver<Option<u32>>,
    watching_synced: bool,
    torrent_video_episodes: Vec<u32>,
    episode: EpisodeFile,
    audio_label: Option<String>,
    sub_label: Option<String>,
    player: Option<Box<dyn PlayerSession>>,
    printed_ipc_warn: bool,
    last_ipc_track_status: Option<String>,
}

struct BackendState {
    config: AppConfig,
    search_config: SearchConfig,
    engine_disable_upload: bool,
    http_client: HttpClient,
    history_store: Option<HistoryStore>,
    library_store: Option<LibraryStore>,
    download_manager: Option<DownloadManager>,
    has_active_downloads: bool,
    player_backend: DesktopProcessPlayer,
    shiki_account: Arc<ShikimoriAccountClient>,
    mal_account: Arc<MalAccountClient>,
    active_engine: Option<TorrentEngine>,
    active_torrent: Option<LoadedTorrent>,
    active_torrent_meta: Option<(String, String)>,
    active_torrent_anime: Option<(u64, Option<u32>)>,
    active_torrent_bound_season: Option<u32>,
    active_stream: Option<ActivePlaybackSession>,
    next_open_request_id: u64,
    active_open_task: Option<(u64, tokio::task::AbortHandle)>,
    active_search_task: Option<tokio::task::AbortHandle>,
    ru_title_cache: Arc<tokio::sync::Mutex<RussianTitleCache>>,
    ru_resolve_seq: Arc<AtomicU64>,
}

struct OpenTorrentOutcome {
    request_id: u64,
    title: String,
    source_uri: String,
    anime_id: Option<u64>,
    total_episodes: Option<u32>,
    bound_season: Option<u32>,
    result: std::result::Result<(TorrentEngine, LoadedTorrent), String>,
}

impl BackendState {
    fn new() -> Self {
        let config = AppConfig::default();
        let search_config = SearchConfig::from_app_config(&config);
        let engine_disable_upload = config.disable_upload;
        let http_client = build_shared_http_client_with_proxy(
            Duration::from_secs(15),
            Duration::from_secs(10),
            None,
        )
        .unwrap_or_else(|_| HttpClient::new());
        let shiki_account = Arc::new(ShikimoriAccountClient::from_config_with_client(
            http_client.clone(),
            &config,
        ));
        let mal_account = Arc::new(MalAccountClient::from_config_with_client(
            http_client.clone(),
            &config,
        ));
        Self {
            config,
            search_config,
            engine_disable_upload,
            http_client,
            history_store: HistoryStore::open_default().ok(),
            library_store: LibraryStore::open_default().ok(),
            download_manager: None,
            has_active_downloads: false,
            player_backend: DesktopProcessPlayer::new(),
            shiki_account,
            mal_account,
            active_engine: None,
            active_torrent: None,
            active_torrent_meta: None,
            active_torrent_anime: None,
            active_torrent_bound_season: None,
            active_stream: None,
            next_open_request_id: 0,
            active_open_task: None,
            active_search_task: None,
            ru_title_cache: Arc::new(tokio::sync::Mutex::new(RussianTitleCache::default())),
            ru_resolve_seq: Arc::new(AtomicU64::new(0)),
        }
    }

    fn active_tracker(&self) -> ActiveTracker {
        ActiveTracker::from_clients(
            self.config.active_tracker,
            self.shiki_account.clone(),
            self.mal_account.clone(),
        )
    }
}

/// Spawns the async `tokio` actor for search, torrent engine, streaming, offline downloads, and IPC.
pub fn spawn_backend(
    handle: &tokio::runtime::Handle,
    egui_ctx: egui::Context,
) -> (
    mpsc::UnboundedSender<BackendCommand>,
    std_mpsc::Receiver<BackendEvent>,
) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (evt_tx, evt_rx) = std_mpsc::channel();

    handle.spawn(run_backend(cmd_rx, evt_tx, egui_ctx));
    (cmd_tx, evt_rx)
}

const REPAINT_ACTIVE_INTERVAL: Duration = Duration::from_millis(250);

fn emit(evt_tx: &std_mpsc::Sender<BackendEvent>, ctx: &egui::Context, event: BackendEvent) {
    ctx.request_repaint();
    let _ = evt_tx.send(event);
    ctx.request_repaint();
}

fn emit_periodic(
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
    event: BackendEvent,
) {
    let _ = evt_tx.send(event);
    ctx.request_repaint_after(REPAINT_ACTIVE_INTERVAL);
}

async fn run_backend(
    mut cmd_rx: mpsc::UnboundedReceiver<BackendCommand>,
    evt_tx: std_mpsc::Sender<BackendEvent>,
    ctx: egui::Context,
) {
    let mut state = BackendState::new();
    let (meta_tx, mut meta_rx) = mpsc::unbounded_channel::<OpenTorrentOutcome>();
    let mut telemetry_tick = tokio::time::interval(TELEMETRY_INTERVAL);
    telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut autosave_tick = tokio::time::interval(AUTOSAVE_INTERVAL);
    autosave_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut library_tick = tokio::time::interval(LIBRARY_SYNC_INTERVAL);
    library_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    shutdown_all(&mut state).await;
                    break;
                };

                match cmd {
                    BackendCommand::Init => {
                        init_backend_cmd(&mut state, &evt_tx, &ctx).await;
                    }
                    BackendCommand::LoadHistory => {
                        let history = load_history_list(&state.history_store).await;
                        emit(&evt_tx, &ctx, BackendEvent::HistoryLoaded(history));
                    }
                    BackendCommand::LoadLibrary => {
                        sync_and_emit_library(&mut state, &evt_tx, &ctx).await;
                    }
                    BackendCommand::Search { query, raw, include_single_episodes } => {
                        spawn_search_task(
                            &mut state,
                            query,
                            raw,
                            include_single_episodes,
                            &evt_tx,
                            &ctx,
                        );
                    }
                    BackendCommand::OpenTorrent {
                        title,
                        source_uri,
                        anime_id,
                        total_episodes,
                        bound_season,
                    } => {
                        stop_active_stream(&mut state, &evt_tx, &ctx, "...", false).await;
                        spawn_open_torrent_task(
                            &mut state,
                            title,
                            source_uri,
                            anime_id,
                            total_episodes,
                            bound_season,
                            &meta_tx,
                            &ctx,
                        );
                    }
                    BackendCommand::CancelOpenTorrent => {
                        if let Some((_, abort)) = state.active_open_task.take() {
                            abort.abort();
                        }
                        emit(&evt_tx, &ctx, BackendEvent::TorrentOpenCancelled);
                    }
                    BackendCommand::BindTorrentAnime {
                        info_hash,
                        anime_id,
                        total_episodes,
                    } => {
                        bind_anime_cmd(
                            &mut state,
                            &info_hash,
                            anime_id,
                            total_episodes,
                            &evt_tx,
                            &ctx,
                        )
                        .await;
                    }
                    BackendCommand::TrackerSaveKeys {
                        provider,
                        client_id,
                        client_secret,
                    } => {
                        match provider {
                            TrackerProvider::Shikimori => {
                                state.config.shikimori_client_id = client_id.trim().to_owned();
                                state.config.shikimori_client_secret = client_secret.trim().to_owned();
                            }
                            TrackerProvider::MyAnimeList => {
                                state.config.mal_client_id = client_id.trim().to_owned();
                                state.config.mal_client_secret = client_secret.trim().to_owned();
                            }
                        }
                        if let Err(err) = state.config.save().await {
                            emit(
                                &evt_tx,
                                &ctx,
                                BackendEvent::TrackerAuthFailed(format!(
                                    "config.toml: {err}"
                                )),
                            );
                        } else {
                            refresh_tracker_clients(&mut state);
                        }
                    }
                    BackendCommand::TrackerConnect {
                        provider,
                        client_id,
                        client_secret,
                        code,
                        code_verifier,
                        redirect_uri,
                    } => {
                        tracker_connect_cmd(
                            &mut state,
                            provider,
                            client_id,
                            client_secret,
                            code,
                            code_verifier,
                            redirect_uri,
                            &evt_tx,
                            &ctx,
                        )
                        .await;
                    }
                    BackendCommand::TrackerLogout { provider } => {
                        tracker_logout_cmd(&mut state, provider, &evt_tx, &ctx).await;
                    }
                    BackendCommand::TrackerFetchRates { status } => {
                        tracker_fetch_rates_cmd(&state, status, &evt_tx, &ctx);
                    }
                    BackendCommand::ResolveMalRussianTitles(ids) => {
                        resolve_mal_russian_titles_cmd(&state, ids, &evt_tx, &ctx);
                    }
                    BackendCommand::TrackerSetEpisodes {
                        anime_id,
                        episodes,
                        total_episodes,
                    } => {
                        tracker_manual_update_cmd(
                            &state,
                            anime_id,
                            None,
                            Some(episodes),
                            total_episodes,
                            &evt_tx,
                            &ctx,
                        );
                    }
                    BackendCommand::TrackerSetStatus {
                        anime_id,
                        status,
                        episodes,
                        total_episodes,
                    } => {
                        tracker_manual_update_cmd(
                            &state,
                            anime_id,
                            Some(status),
                            Some(episodes),
                            total_episodes,
                            &evt_tx,
                            &ctx,
                        );
                    }
                    BackendCommand::TrackerSetScore {
                        anime_id,
                        score,
                        previous_score,
                    } => {
                        tracker_set_score_cmd(
                            &state,
                            anime_id,
                            score,
                            previous_score,
                            &evt_tx,
                            &ctx,
                        );
                    }
                    BackendCommand::ResetEpisodeProgress {
                        info_hash,
                        file_id,
                        file_name,
                    } => {
                        reset_episode_progress_cmd(
                            &state,
                            &info_hash,
                            file_id,
                            &file_name,
                            &evt_tx,
                            &ctx,
                        )
                        .await;
                    }
                    BackendCommand::StartPlayback {
                        episode,
                        extra_file_ids,
                        audio_label,
                        sub_label,
                        start_at_secs,
                        player_kind,
                    } => {
                        stop_active_stream(&mut state, &evt_tx, &ctx, "Restarting stream...", false).await;
                        start_playback_cmd(
                            &mut state,
                            episode,
                            extra_file_ids,
                            audio_label,
                            sub_label,
                            start_at_secs,
                            player_kind,
                            &evt_tx,
                            &ctx,
                        ).await;
                    }
                    BackendCommand::StartOfflinePlayback {
                        entry,
                        episode,
                        start_at_secs,
                        player_kind,
                    } => {
                        stop_active_stream(&mut state, &evt_tx, &ctx, "Launching local file...", false).await;
                        start_offline_playback_cmd(
                            &mut state,
                            entry,
                            episode,
                            start_at_secs,
                            player_kind,
                            &evt_tx,
                            &ctx,
                        ).await;
                    }
                    BackendCommand::StopPlayback => {
                        stop_active_stream(&mut state, &evt_tx, &ctx, "Playback stopped.", false).await;
                        let history = load_history_list(&state.history_store).await;
                        emit(&evt_tx, &ctx, BackendEvent::HistoryLoaded(history));
                    }
                    BackendCommand::DownloadEpisodes { episodes } => {
                        enqueue_downloads_cmd(&mut state, episodes, &evt_tx, &ctx).await;
                    }
                    BackendCommand::PauseDownload { info_hash } => {
                        pause_download_cmd(&mut state, &info_hash, &evt_tx, &ctx).await;
                    }
                    BackendCommand::ResumeDownload { info_hash } => {
                        resume_download_cmd(&mut state, &info_hash, &evt_tx, &ctx).await;
                    }
                    BackendCommand::DeleteLibraryEntry { info_hash, delete_files } => {
                        delete_library_entry_cmd(&mut state, &info_hash, delete_files, &evt_tx, &ctx).await;
                    }
                    BackendCommand::DeleteLibraryEpisode { info_hash, file_id, delete_files } => {
                        delete_library_episode_cmd(&mut state, &info_hash, file_id, delete_files, &evt_tx, &ctx).await;
                    }
                    BackendCommand::SaveConfig(new_config) => {
                        save_config_cmd(&mut state, new_config, &meta_tx, &evt_tx, &ctx).await;
                    }
                    BackendCommand::Shutdown(ack) => {
                        shutdown_all(&mut state).await;
                        let _ = ack.send(());
                        break;
                    }
                }
            }
            Some(outcome) = meta_rx.recv() => {
                finish_open_torrent_task(&mut state, outcome, &evt_tx, &ctx).await;
            }
            player_res = wait_active_player(&mut state.active_stream) => {
                let exit_msg = match player_res {
                    Ok(Some(code)) => format!("Player exited (code {code})."),
                    Ok(None) => "Player exited.".to_owned(),
                    Err(err) => format!("Failed waiting for player: {err}."),
                };
                stop_active_stream(&mut state, &evt_tx, &ctx, &exit_msg, true).await;
                let history = load_history_list(&state.history_store).await;
                emit(&evt_tx, &ctx, BackendEvent::HistoryLoaded(history));
            }
            _ = telemetry_tick.tick(), if state.active_stream.is_some() => {
                emit_active_telemetry(&mut state, &evt_tx, &ctx).await;
            }
            _ = autosave_tick.tick(), if state.active_stream.is_some() => {
                save_current_progress(&state, true).await;
            }
            _ = library_tick.tick(), if state.has_active_downloads => {
                sync_and_emit_library(&mut state, &evt_tx, &ctx).await;
            }
        }
    }
}

async fn init_backend_cmd(
    state: &mut BackendState,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    state.config = AppConfig::load_or_create_default().await.unwrap_or_default();
    let loaded_ru_cache = RussianTitleCache::load_default().await;
    let initial_ru_titles = loaded_ru_cache.entries_map().clone();
    *state.ru_title_cache.lock().await = loaded_ru_cache;
    if !state.config.proxy_url.trim().is_empty() {
        match build_shared_http_client_with_proxy(
            Duration::from_secs(15),
            Duration::from_secs(10),
            Some(&state.config.proxy_url),
        ) {
            Ok(client) => state.http_client = client,
            Err(err) => {
                anistream_core::log_warn!(
                    anistream_core::LogCategory::Net,
                    "PROXY",
                    "invalid proxy_url '{}': {err}",
                    state.config.proxy_url
                );
            }
        }
    }
    state.search_config = SearchConfig::from_app_config(&state.config);
    refresh_tracker_clients(state);
    let shikimori_tokens = state.shiki_account.load_tokens().await.ok().flatten();
    let mal_tokens = state.mal_account.load_tokens().await.ok().flatten();

    let detected_player = detect_player(state.config.player_kind());
    let history = load_history_list(&state.history_store).await;

    init_download_manager(state, evt_tx, ctx).await;
    let (library, library_live, has_active) = collect_library_snapshot(state).await;
    state.has_active_downloads = has_active;

    emit(
        evt_tx,
        ctx,
        BackendEvent::Initialized {
            config: Box::new(state.config.clone()),
            detected_player,
            history,
            library,
            library_live,
            shikimori_tokens: shikimori_tokens.clone(),
            mal_tokens: mal_tokens.clone(),
            ru_titles: initial_ru_titles,
        },
    );

    let active_has_tokens = match state.config.active_tracker {
        TrackerProvider::Shikimori => shikimori_tokens.is_some(),
        TrackerProvider::MyAnimeList => mal_tokens.is_some(),
    };
    if active_has_tokens && let Some(store) = state.history_store.clone() {
        let tracker = state.active_tracker();
        let provider_name = tracker.provider().display_name();
        let tx = evt_tx.clone();
        let ui_ctx = ctx.clone();
        tokio::spawn(async move {
            let flushed = tracker.flush_pending_sync(&store).await;
            if flushed > 0 {
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::TrackerSyncNotice(format!(
                        "{provider_name}: pending_sync ({flushed})"
                    )),
                );
            }
        });
    }
}

fn refresh_tracker_clients(state: &mut BackendState) {
    state.shiki_account = Arc::new(ShikimoriAccountClient::from_config_with_client(
        state.http_client.clone(),
        &state.config,
    ));
    state.mal_account = Arc::new(MalAccountClient::from_config_with_client(
        state.http_client.clone(),
        &state.config,
    ));
}

async fn init_download_manager(
    state: &mut BackendState,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let Some(store) = state.library_store.clone() else {
        return;
    };
    match DownloadManager::new(
        state.config.library_dir.clone(),
        state.config.disable_upload,
        store,
    )
    .await
    {
        Ok(manager) => {
            state.download_manager = Some(manager);
        }
        Err(err) => {
            emit(
                evt_tx,
                ctx,
                BackendEvent::StreamWarning(format!(
                    "Offline download manager is unavailable: {err}"
                )),
            );
        }
    }
}

async fn collect_library_snapshot(
    state: &BackendState,
) -> (Vec<LibraryEntry>, BTreeMap<String, DownloadLiveStats>, bool) {
    if let Some(ref manager) = state.download_manager
        && let Ok(snap) = manager.sync_progress().await
    {
        return (snap.entries, snap.live, snap.has_active);
    }
    let entries = match state.library_store {
        Some(ref store) => store.list_entries().await.unwrap_or_default(),
        None => Vec::new(),
    };
    (entries, BTreeMap::new(), false)
}

async fn sync_and_emit_library(
    state: &mut BackendState,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let (entries, live, has_active) = collect_library_snapshot(state).await;
    state.has_active_downloads = has_active;
    emit_periodic(evt_tx, ctx, BackendEvent::LibraryUpdated { entries, live });
}

async fn wait_active_player(
    active_stream: &mut Option<ActivePlaybackSession>,
) -> anistream_core::Result<Option<i32>> {
    match active_stream.as_mut().and_then(|s| s.player.as_mut()) {
        Some(player) => player.wait_exit().await,
        None => std::future::pending().await,
    }
}

async fn emit_active_telemetry(
    state: &mut BackendState,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let mut trigger_ensure_watching: Option<(u64, Option<u32>, String)> = None;
    let (stats, piece_map, playback) = {
        let Some(ref mut session) = state.active_stream else {
            return;
        };

        if session.anime_id.is_none() {
            session.anime_id = *session.anime_id_rx.borrow();
        }
        if session.total_episodes.is_none() {
            session.total_episodes = *session.total_episodes_rx.borrow();
        }
        if session.bound_season.is_none() {
            session.bound_season = *session.bound_season_rx.borrow();
        }

        let (stats, piece_map) = match (&session.source, state.active_torrent.as_ref()) {
            (PlaybackSource::Stream(handle), Some(loaded)) => (loaded.stats(), handle.piece_map(64)),
            _ => (StreamStats::default(), Vec::new()),
        };

        let playback = match session.player {
            Some(ref player) => player.latest_snapshot().await,
            None => None,
        };

        if !session.printed_ipc_warn
            && let Some(ref player) = session.player
            && let Some(warn) = player.ipc_warning().await
        {
            session.printed_ipc_warn = true;
            emit(evt_tx, ctx, BackendEvent::StreamWarning(warn));
        }

        if let Some(ref player) = session.player
            && let Some(track_status) = player.ipc_track_status().await
            && session.last_ipc_track_status.as_deref() != Some(track_status.as_str())
        {
            session.last_ipc_track_status = Some(track_status.clone());
            emit(evt_tx, ctx, BackendEvent::TrackerSyncNotice(track_status));
        }

        if !session.watching_synced
            && let Some(aid) = session.anime_id
            && let Some(ref player) = session.player
        {
            let ipc_unavailable = !player.has_ipc() || player.ipc_warning().await.is_some();
            let playback_confirmed = playback.is_some_and(should_trigger_auto_watching);
            if playback_confirmed || ipc_unavailable {
                session.watching_synced = true;
                trigger_ensure_watching =
                    Some((aid, session.bound_season, session.torrent_title.clone()));
            }
        }

        (stats, piece_map, playback)
    };

    if let Some((aid, bound_season, torrent_title)) = trigger_ensure_watching {
        spawn_auto_ensure_watching(state, aid, bound_season, torrent_title, evt_tx, ctx);
    }

    emit_periodic(
        evt_tx,
        ctx,
        BackendEvent::StreamTelemetry {
            stats,
            playback,
            piece_map,
        },
    );
}

async fn load_history_list(store: &Option<HistoryStore>) -> Vec<WatchEntry> {
    let Some(store) = store else {
        return Vec::new();
    };
    store.list_recent().await.unwrap_or_default()
}

async fn save_config_cmd(
    state: &mut BackendState,
    new_config: AppConfig,
    meta_tx: &mpsc::UnboundedSender<OpenTorrentOutcome>,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let source_net_changed = state.config.proxy_url != new_config.proxy_url
        || state.config.nyaa_url != new_config.nyaa_url
        || state.config.jacred_url != new_config.jacred_url;

    let rebuilt_http = if source_net_changed {
        match build_shared_http_client_with_proxy(
            Duration::from_secs(15),
            Duration::from_secs(10),
            Some(&new_config.proxy_url),
        ) {
            Ok(client) => Some(client),
            Err(err) => {
                emit(
                    evt_tx,
                    ctx,
                    BackendEvent::ConfigSaveFailed(format!("Invalid proxy_url: {err}")),
                );
                return;
            }
        }
    } else {
        None
    };

    if let Err(err) = new_config.save().await {
        emit(
            evt_tx,
            ctx,
            BackendEvent::ConfigSaveFailed(format!("Failed to save config.toml: {err}")),
        );
        return;
    }

    if let Some(client) = rebuilt_http {
        state.http_client = client;
    }

    let upload_changed = state.engine_disable_upload != new_config.disable_upload;
    let library_dir_changed = state.config.library_dir != new_config.library_dir;
    let tracker_keys_changed = state.config.shikimori_client_id != new_config.shikimori_client_id
        || state.config.shikimori_client_secret != new_config.shikimori_client_secret
        || state.config.mal_client_id != new_config.mal_client_id
        || state.config.mal_client_secret != new_config.mal_client_secret
        || state.config.active_tracker != new_config.active_tracker;
    state.config = new_config.clone();
    state.search_config = SearchConfig::from_app_config(&state.config);
    if tracker_keys_changed || source_net_changed {
        refresh_tracker_clients(state);
        if tracker_keys_changed {
            let _ = state.shiki_account.load_tokens().await;
            let _ = state.mal_account.load_tokens().await;
        }
    }

    // Recreate TorrentEngine when `disable_upload` changes and no stream is active.
    if upload_changed && state.active_stream.is_none() && state.active_engine.is_some() {
        let meta = state.active_torrent_meta.clone();
        let anime_meta = state.active_torrent_anime;
        let bound_season = state.active_torrent_bound_season;
        if let Some((title, source_uri)) = meta {
            spawn_open_torrent_task(
                state,
                title,
                source_uri,
                anime_meta.map(|(id, _)| id),
                anime_meta.and_then(|(_, total)| total),
                bound_season,
                meta_tx,
                ctx,
            );
        } else {
            shutdown_engine(state).await;
        }
    }

    if upload_changed || library_dir_changed {
        if let Some(manager) = state.download_manager.take() {
            manager.shutdown().await;
        }
        init_download_manager(state, evt_tx, ctx).await;
        sync_and_emit_library(state, evt_tx, ctx).await;
    }

    let detected_player = detect_player(state.config.player_kind());
    emit(
        evt_tx,
        ctx,
        BackendEvent::ConfigSaved {
            config: state.config.clone(),
            detected_player,
        },
    );
}

fn spawn_search_task(
    state: &mut BackendState,
    query: String,
    raw: bool,
    include_single_episodes: bool,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    if let Some(prev_abort) = state.active_search_task.take() {
        prev_abort.abort();
    }
    let http_client = state.http_client.clone();
    let search_config = state.search_config.clone();
    let config = state.config.clone();
    let mal_account = state.mal_account.clone();
    let evt_tx = evt_tx.clone();
    let ctx = ctx.clone();

    let join = tokio::spawn(async move {
        run_search_cmd(
            http_client,
            search_config,
            config,
            mal_account,
            &query,
            raw,
            include_single_episodes,
            &evt_tx,
            &ctx,
        )
        .await;
    });
    state.active_search_task = Some(join.abort_handle());
}

#[allow(clippy::too_many_arguments)]
async fn run_search_cmd(
    http_client: HttpClient,
    search_config: SearchConfig,
    config: AppConfig,
    mal_account: Arc<MalAccountClient>,
    query: &str,
    raw: bool,
    include_single_episodes: bool,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        emit(
            evt_tx,
            ctx,
            BackendEvent::SearchFailed(config.texts().msg_enter_search_query.to_owned()),
        );
        return;
    }

    let client = SearchClient::with_client(http_client.clone(), search_config);

    let (queries, target_season, resolved_titles, fallback_queries) = if raw {
        (
            vec![trimmed.to_owned()],
            detect_season_marker(trimmed),
            Vec::new(),
            Vec::new(),
        )
    } else {
        let mal_token = if config.active_tracker == TrackerProvider::MyAnimeList {
            mal_account
                .load_tokens()
                .await
                .ok()
                .flatten()
                .map(|t| t.access_token)
        } else {
            None
        };
        let resolver = MetadataResolver::with_client(http_client);
        let resolved = resolver
            .resolve_for_config(trimmed, &config, mal_token.as_deref())
            .await;
        let fallback_queries = resolved.fallback_queries();
        let resolved_titles: Vec<String> = [
            resolved.romaji.as_deref(),
            resolved.english.as_deref(),
            resolved.russian.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::to_owned)
        .collect();
        if resolved.romaji.is_some()
            || resolved.russian.is_some()
            || resolved.english.is_some()
            || resolved.anime_id.is_some()
        {
            emit(
                evt_tx,
                ctx,
                BackendEvent::TrackerResolved {
                    anime_id: resolved.anime_id,
                    total_episodes: resolved.total_episodes,
                    target_season: resolved.target_season,
                    romaji: resolved.romaji,
                    russian: resolved.russian,
                    english: resolved.english,
                    provider: resolved.provider,
                },
            );
        }
        (resolved.queries, resolved.target_season, resolved_titles, fallback_queries)
    };

    let mut sources = vec![TrackerSource::JacRed];
    if config.enable_nyaa {
        sources.push(TrackerSource::Nyaa);
    }
    if config.enable_anilibria {
        sources.push(TrackerSource::AniLibria);
    }

    let prefer_russian = is_russian_lang(&config.preferred_audio_lang)
        || is_russian_lang(&config.preferred_sub_lang);

    let options = SearchOptions {
        query: trimmed.to_owned(),
        sources,
        limit: 100,
        min_seeders: 0,
        prefer_russian,
        include_single_episodes,
        target_season,
        resolved_titles,
        fallback_queries,
    };

    match client.search_queries(&queries, &options).await {
        Ok(report) => {
            emit(
                evt_tx,
                ctx,
                BackendEvent::SearchCompleted {
                    query: trimmed.to_owned(),
                    results: report.results,
                    warnings: report.warnings,
                    source_reports: report.sources,
                },
            );
        }
        Err(err) => {
            anistream_core::log_error!(
                anistream_core::LogCategory::Search,
                "SEARCH",
                "search for \"{trimmed}\" failed across all sources: {err}"
            );
            emit(evt_tx, ctx, BackendEvent::SearchFailed(err.to_string()));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_open_torrent_task(
    state: &mut BackendState,
    title: String,
    source_uri: String,
    anime_id: Option<u64>,
    total_episodes: Option<u32>,
    bound_season: Option<u32>,
    meta_tx: &mpsc::UnboundedSender<OpenTorrentOutcome>,
    ctx: &egui::Context,
) {
    if let Some((_, prev_abort)) = state.active_open_task.take() {
        prev_abort.abort();
    }

    state.active_torrent = None;
    state.active_torrent_meta = None;
    state.active_torrent_anime = None;
    state.active_torrent_bound_season = None;
    let prev_engine = state.active_engine.take();

    state.next_open_request_id = state.next_open_request_id.wrapping_add(1);
    let request_id = state.next_open_request_id;
    let disable_upload = state.config.disable_upload;
    state.engine_disable_upload = disable_upload;
    let cached_bytes = state
        .download_manager
        .as_ref()
        .and_then(|dm| dm.cached_torrent_bytes_for_uri(&source_uri));
    let tx = meta_tx.clone();
    let ui_ctx = ctx.clone();

    let join = tokio::spawn(async move {
        if let Some(engine) = prev_engine {
            let _ = engine.shutdown().await;
        }

        let engine_config = TorrentEngineConfig {
            disable_upload,
            ..Default::default()
        };
        let result = match TorrentEngine::new(engine_config).await {
            Ok(mut engine) => {
                match engine
                    .open_torrent_with_cached_bytes(&source_uri, cached_bytes.as_deref())
                    .await
                {
                    Ok(loaded) => Ok((engine, loaded)),
                    Err(err) => {
                        let _ = engine.shutdown().await;
                        Err(format!("Failed to fetch metadata: {err}"))
                    }
                }
            }
            Err(err) => Err(format!("Failed to start engine: {err}")),
        };

        ui_ctx.request_repaint();
        let _ = tx.send(OpenTorrentOutcome {
            request_id,
            title,
            source_uri,
            anime_id,
            total_episodes,
            bound_season,
            result,
        });
    });

    state.active_open_task = Some((request_id, join.abort_handle()));
}

async fn finish_open_torrent_task(
    state: &mut BackendState,
    outcome: OpenTorrentOutcome,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let is_current = state
        .active_open_task
        .as_ref()
        .is_some_and(|(id, _)| *id == outcome.request_id);
    if !is_current {
        if let Ok((engine, _)) = outcome.result {
            tokio::spawn(async move {
                let _ = engine.shutdown().await;
            });
        }
        return;
    }
    state.active_open_task = None;

    let (engine, loaded) = match outcome.result {
        Ok(pair) => pair,
        Err(err) => {
            ctx.request_repaint();
            emit(evt_tx, ctx, BackendEvent::TorrentOpenFailed(err));
            return;
        }
    };

    let info_hash = loaded.info_hash().to_owned();
    let mut history_entry = match state.history_store {
        Some(ref store) => store.get_entry(&info_hash).await.unwrap_or(None),
        None => None,
    };

    let resolved_anime_id = outcome
        .anime_id
        .or_else(|| history_entry.as_ref().and_then(|h| h.anime_id));
    let resolved_total_eps = outcome
        .total_episodes
        .or_else(|| history_entry.as_ref().and_then(|h| h.total_episodes));
    if let Some(id) = resolved_anime_id {
        if let Some(ref store) = state.history_store
            && history_entry.as_ref().is_some_and(|h| h.anime_id != Some(id))
            && let Ok(Some(bound)) = store.bind_anime(&info_hash, id, resolved_total_eps).await
        {
            history_entry = Some(bound);
        }
        if let Some(ref lib_store) = state.library_store
            && let Ok(Some(_)) = lib_store.bind_anime(&info_hash, id, resolved_total_eps).await
        {
            sync_and_emit_library(state, evt_tx, ctx).await;
        }
    }

    let mut episodes = Vec::with_capacity(loaded.episodes().len());
    for ep in loaded.episodes() {
        let matched = loaded.tracks_for_episode(ep.file_id).unwrap_or_default();
        let audio_tracks = matched
            .iter()
            .filter(|t| t.kind == TrackKind::Audio)
            .cloned()
            .collect();
        let subtitle_tracks = matched
            .iter()
            .filter(|t| t.kind == TrackKind::Subtitle)
            .cloned()
            .collect();
        episodes.push(EpisodeEntry {
            episode: ep.clone(),
            audio_tracks,
            subtitle_tracks,
        });
    }

    state.active_engine = Some(engine);
    state.active_torrent = Some(loaded);
    state.active_torrent_meta = Some((outcome.title.clone(), outcome.source_uri));
    state.active_torrent_anime = resolved_anime_id.map(|id| (id, resolved_total_eps));
    state.active_torrent_bound_season = outcome.bound_season;

    ctx.request_repaint();
    emit(
        evt_tx,
        ctx,
        BackendEvent::TorrentOpened {
            torrent_title: outcome.title,
            episodes,
            history_entry,
        },
    );
}

#[allow(clippy::too_many_arguments)]
async fn start_playback_cmd(
    state: &mut BackendState,
    episode: EpisodeFile,
    extra_file_ids: Vec<usize>,
    audio_label: Option<String>,
    sub_label: Option<String>,
    start_at_secs: Option<f64>,
    player_kind: PlayerKind,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let Some(ref loaded) = state.active_torrent else {
        emit(
            evt_tx,
            ctx,
            BackendEvent::Error("No torrent is currently open.".to_owned()),
        );
        return;
    };
    let info_hash = loaded.info_hash().to_owned();
    let (torrent_title, magnet) = state
        .active_torrent_meta
        .clone()
        .unwrap_or_else(|| (episode.name.clone(), String::new()));

    let stream_handle = match loaded.start_stream(episode.file_id, &extra_file_ids).await {
        Ok(h) => h,
        Err(err) => {
            emit(
                evt_tx,
                ctx,
                BackendEvent::Error(format!("Failed to start HTTP stream: {err}")),
            );
            return;
        }
    };

    let audio_urls: Vec<&str> = stream_handle
        .audio_tracks()
        .iter()
        .map(|t| t.url.as_str())
        .collect();
    let sub_urls: Vec<&str> = stream_handle
        .subtitle_tracks()
        .iter()
        .map(|t| t.url.as_str())
        .collect();

    let ipc_path = generate_ipc_path();
    let alang = state.config.audio_lang_list();
    let slang = state.config.sub_lang_list();

    let player_session = match state
        .player_backend
        .launch(
            player_kind,
            &PlayerLaunchOptions {
                video_url: stream_handle.url(),
                audio_urls: &audio_urls,
                subtitle_urls: &sub_urls,
                media_title: Some(&episode.name),
                ipc_path: Some(&ipc_path),
                start_at_secs,
                audio_lang: alang.as_deref(),
                sub_lang: slang.as_deref(),
            },
        )
        .await
    {
        Ok(session) => session,
        Err(err) => {
            stream_handle.stop().await;
            emit(evt_tx, ctx, BackendEvent::Error(err.to_string()));
            return;
        }
    };

    let stream_url = stream_handle.url().to_owned();
    let player_name = player_session
        .as_ref()
        .map(|p| p.display_name().to_owned())
        .unwrap_or_else(|| "HTTP ONLY".to_owned());

    let (anime_id, total_episodes) = match state.active_torrent_anime {
        Some((id, total)) => (Some(id), total),
        None => (None, None),
    };
    let bound_season = state.active_torrent_bound_season;
    let (anime_id_rx, total_episodes_rx, bound_season_rx) = spawn_playback_anime_id_resolver(
        state,
        anime_id,
        total_episodes,
        bound_season,
        &torrent_title,
        &episode.name,
    );

    let torrent_video_episodes: Vec<u32> = loaded
        .episodes()
        .iter()
        .filter_map(|e| whole_episode_number(e.episode_number))
        .collect();

    let immediate_no_ipc_aid = if player_session.as_ref().is_some_and(|p| !p.has_ipc()) {
        anime_id
    } else {
        None
    };

    let file_name = episode.name.clone();
    let ensure_title = torrent_title.clone();
    state.active_stream = Some(ActivePlaybackSession {
        source: PlaybackSource::Stream(stream_handle),
        info_hash,
        torrent_title,
        magnet,
        anime_id,
        total_episodes,
        bound_season,
        anime_id_rx,
        total_episodes_rx,
        bound_season_rx,
        watching_synced: immediate_no_ipc_aid.is_some(),
        torrent_video_episodes,
        episode,
        audio_label,
        sub_label,
        player: player_session,
        printed_ipc_warn: false,
        last_ipc_track_status: None,
    });

    if let Some(aid) = immediate_no_ipc_aid {
        spawn_auto_ensure_watching(state, aid, bound_season, ensure_title, evt_tx, ctx);
    }

    emit(
        evt_tx,
        ctx,
        BackendEvent::StreamStarted {
            file_name,
            url: stream_url,
            player_name,
        },
    );
}

async fn start_offline_playback_cmd(
    state: &mut BackendState,
    entry: LibraryEntry,
    episode: LibraryEpisode,
    start_at_secs: Option<f64>,
    player_kind: PlayerKind,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    if !episode.local_path.exists() {
        emit(
            evt_tx,
            ctx,
            BackendEvent::Error(format!(
                "Local file is not downloaded yet or missing: {}",
                episode.local_path.display()
            )),
        );
        return;
    }

    let video_str = episode.local_path.to_string_lossy().into_owned();
    let audio_owned: Vec<String> = episode
        .external_audio_paths
        .iter()
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let sub_owned: Vec<String> = episode
        .external_sub_paths
        .iter()
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let audio_refs: Vec<&str> = audio_owned.iter().map(String::as_str).collect();
    let sub_refs: Vec<&str> = sub_owned.iter().map(String::as_str).collect();

    let ipc_path = generate_ipc_path();
    let alang = state.config.audio_lang_list();
    let slang = state.config.sub_lang_list();

    let player_session = match state
        .player_backend
        .launch(
            player_kind,
            &PlayerLaunchOptions {
                video_url: &video_str,
                audio_urls: &audio_refs,
                subtitle_urls: &sub_refs,
                media_title: Some(&episode.file_name),
                ipc_path: Some(&ipc_path),
                start_at_secs,
                audio_lang: alang.as_deref(),
                sub_lang: slang.as_deref(),
            },
        )
        .await
    {
        Ok(Some(session)) => session,
        Ok(None) => {
            emit(
                evt_tx,
                ctx,
                BackendEvent::Error(
                    "External player (mpv/IINA) not found for offline playback.".to_owned(),
                ),
            );
            return;
        }
        Err(err) => {
            emit(evt_tx, ctx, BackendEvent::Error(err.to_string()));
            return;
        }
    };

    let player_name = format!("{} [OFFLINE]", player_session.display_name());
    let file_name = episode.file_name.clone();
    let url_display = video_str;
    let torrent_video_episodes: Vec<u32> = entry
        .episodes
        .iter()
        .filter_map(|e| whole_episode_number(e.episode_number))
        .collect();

    let (anime_id_rx, total_episodes_rx, bound_season_rx) = spawn_playback_anime_id_resolver(
        state,
        entry.anime_id,
        entry.total_episodes,
        None,
        &entry.title,
        &episode.file_name,
    );
    let immediate_no_ipc_aid = if !player_session.has_ipc() {
        entry.anime_id
    } else {
        None
    };

    let ensure_title = entry.title.clone();
    state.active_stream = Some(ActivePlaybackSession {
        source: PlaybackSource::Offline,
        info_hash: entry.info_hash,
        torrent_title: entry.title,
        magnet: entry.magnet,
        anime_id: entry.anime_id,
        total_episodes: entry.total_episodes,
        bound_season: None,
        anime_id_rx,
        total_episodes_rx,
        bound_season_rx,
        watching_synced: immediate_no_ipc_aid.is_some(),
        torrent_video_episodes,
        episode: EpisodeFile {
            file_id: episode.file_id,
            name: episode.file_name,
            size_bytes: episode.size_bytes,
            episode_number: episode.episode_number,
        },
        audio_label: None,
        sub_label: None,
        player: Some(player_session),
        printed_ipc_warn: false,
        last_ipc_track_status: None,
    });

    if let Some(aid) = immediate_no_ipc_aid {
        spawn_auto_ensure_watching(state, aid, None, ensure_title, evt_tx, ctx);
    }

    emit(
        evt_tx,
        ctx,
        BackendEvent::StreamStarted {
            file_name,
            url: url_display,
            player_name,
        },
    );
}

async fn enqueue_downloads_cmd(
    state: &mut BackendState,
    episodes: Vec<DownloadEpisodeRequest>,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let Some(info_hash) = state
        .active_torrent
        .as_ref()
        .map(|loaded| loaded.info_hash().to_owned())
    else {
        emit(
            evt_tx,
            ctx,
            BackendEvent::Error("No torrent open for download.".to_owned()),
        );
        return;
    };
    let Some((title, magnet)) = state.active_torrent_meta.clone() else {
        emit(
            evt_tx,
            ctx,
            BackendEvent::Error("Missing torrent URI for background download.".to_owned()),
        );
        return;
    };

    if state.download_manager.is_none() {
        init_download_manager(state, evt_tx, ctx).await;
    }
    let Some(ref manager) = state.download_manager else {
        emit(
            evt_tx,
            ctx,
            BackendEvent::Error("Download manager is not initialized.".to_owned()),
        );
        return;
    };

    let count = episodes.len();
    let (anime_id, total_episodes) = match state.active_torrent_anime {
        Some((id, total)) => (Some(id), total),
        None => (None, None),
    };
    let req = DownloadRequest {
        info_hash,
        title: title.clone(),
        magnet,
        anime_id,
        total_episodes,
        episodes,
    };

    match manager.enqueue(req).await {
        Ok(_) => {
            sync_and_emit_library(state, evt_tx, ctx).await;
            emit(
                evt_tx,
                ctx,
                BackendEvent::DownloadQueued {
                    title,
                    episode_count: count,
                },
            );
        }
        Err(err) => {
            emit(
                evt_tx,
                ctx,
                BackendEvent::Error(format!("Failed to queue download: {err}")),
            );
        }
    }
}

async fn pause_download_cmd(
    state: &mut BackendState,
    info_hash: &str,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let res = if let Some(ref manager) = state.download_manager {
        manager.pause(info_hash).await
    } else if let Some(ref store) = state.library_store {
        store.set_paused(info_hash, true).await
    } else {
        return;
    };

    if let Err(err) = res {
        emit(
            evt_tx,
            ctx,
            BackendEvent::Error(format!("Failed to pause download: {err}")),
        );
    }
    sync_and_emit_library(state, evt_tx, ctx).await;
}

async fn resume_download_cmd(
    state: &mut BackendState,
    info_hash: &str,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    if state.download_manager.is_none() {
        init_download_manager(state, evt_tx, ctx).await;
    }
    let Some(ref manager) = state.download_manager else {
        return;
    };

    if let Err(err) = manager.resume(info_hash).await {
        emit(
            evt_tx,
            ctx,
            BackendEvent::Error(format!("Failed to resume download: {err}")),
        );
    }
    sync_and_emit_library(state, evt_tx, ctx).await;
}

async fn delete_library_entry_cmd(
    state: &mut BackendState,
    info_hash: &str,
    delete_files: bool,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let res = if let Some(ref manager) = state.download_manager {
        manager.remove_entry(info_hash, delete_files).await
    } else if let Some(ref store) = state.library_store {
        store.remove_entry(info_hash, delete_files).await
    } else {
        return;
    };

    if let Err(err) = res {
        emit(
            evt_tx,
            ctx,
            BackendEvent::Error(format!("Failed to remove from library: {err}")),
        );
    }
    sync_and_emit_library(state, evt_tx, ctx).await;
}

async fn delete_library_episode_cmd(
    state: &mut BackendState,
    info_hash: &str,
    file_id: usize,
    delete_files: bool,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let res = if let Some(ref manager) = state.download_manager {
        manager
            .remove_episode(info_hash, file_id, delete_files)
            .await
    } else if let Some(ref store) = state.library_store {
        store.remove_episode(info_hash, file_id, delete_files).await
    } else {
        return;
    };

    if let Err(err) = res {
        emit(
            evt_tx,
            ctx,
            BackendEvent::Error(format!("Failed to remove episode: {err}")),
        );
    }
    sync_and_emit_library(state, evt_tx, ctx).await;
}

async fn save_current_progress(
    state: &BackendState,
    only_if_snapshot: bool,
) -> Option<WatchEntry> {
    let store = state.history_store.as_ref()?;
    let session = state.active_stream.as_ref()?;

    let playback = match session.player {
        Some(ref player) => player.latest_snapshot().await,
        None => None,
    };

    if only_if_snapshot
        && !playback.is_some_and(|s| s.position_secs > 0.0 || s.eof_reached)
    {
        return None;
    }

    let update = ProgressUpdate {
        info_hash: session.info_hash.clone(),
        torrent_title: session.torrent_title.clone(),
        magnet: session.magnet.clone(),
        anime_id: session.anime_id.or(*session.anime_id_rx.borrow()),
        total_episodes: session.total_episodes.or(*session.total_episodes_rx.borrow()),
        file_id: session.episode.file_id,
        file_name: session.episode.name.clone(),
        episode_number: session.episode.episode_number,
        preferred_audio_label: session.audio_label.clone(),
        preferred_sub_label: session.sub_label.clone(),
        playback,
    };

    store.record_progress(update).await.ok()
}

async fn stop_active_stream(
    state: &mut BackendState,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
    reason: &str,
    player_exited: bool,
) {
    let Some(mut session) = state.active_stream.take() else {
        return;
    };

    let (final_snap, final_warn) = match session.player.take() {
        Some(player) => match player.stop().await {
            Ok(report) => (report.snapshot, report.ipc_warning),
            Err(_) => (None, None),
        },
        None => (None, None),
    };

    if !session.printed_ipc_warn && let Some(warn) = final_warn {
        emit(evt_tx, ctx, BackendEvent::StreamWarning(warn));
    }

    let ep_name_for_sync = session.episode.name.clone();
    let ep_num_for_sync = session.episode.episode_number;
    let anime_id_for_sync = session.anime_id.or(*session.anime_id_rx.borrow());
    let total_eps_for_sync = session.total_episodes.or(*session.total_episodes_rx.borrow());
    let bound_season_for_sync = session.bound_season.or(*session.bound_season_rx.borrow());
    let torrent_title_for_sync = session.torrent_title.clone();
    let video_eps_for_sync = session.torrent_video_episodes;

    let saved_entry = if let Some(ref store) = state.history_store {
        let update = ProgressUpdate {
            info_hash: session.info_hash,
            torrent_title: session.torrent_title,
            magnet: session.magnet,
            anime_id: anime_id_for_sync,
            total_episodes: total_eps_for_sync,
            file_id: session.episode.file_id,
            file_name: session.episode.name,
            episode_number: session.episode.episode_number,
            preferred_audio_label: session.audio_label,
            preferred_sub_label: session.sub_label,
            playback: final_snap,
        };
        store.record_progress(update).await.ok()
    } else {
        None
    };

    if let PlaybackSource::Stream(handle) = session.source {
        handle.stop().await;
    }

    let episode_completed = saved_entry
        .as_ref()
        .and_then(|e| e.episodes.get(&ep_name_for_sync))
        .is_some_and(|p| p.completed);

    if episode_completed
        && let Some(anime_id) = anime_id_for_sync.or_else(|| saved_entry.as_ref().and_then(|e| e.anime_id))
    {
        let total_hint = total_eps_for_sync.or_else(|| saved_entry.as_ref().and_then(|e| e.total_episodes));
        spawn_auto_sync_completed_episode(
            state,
            anime_id,
            bound_season_for_sync,
            torrent_title_for_sync,
            ep_num_for_sync,
            total_hint,
            video_eps_for_sync,
            evt_tx,
            ctx,
        );
    }

    emit(
        evt_tx,
        ctx,
        BackendEvent::StreamStopped {
            saved_entry,
            message: reason.to_owned(),
            player_exited,
        },
    );
}

async fn shutdown_engine(state: &mut BackendState) {
    state.active_torrent = None;
    state.active_torrent_meta = None;
    state.active_torrent_anime = None;
    state.active_torrent_bound_season = None;
    if let Some(engine) = state.active_engine.take() {
        let _ = tokio::time::timeout(Duration::from_millis(750), engine.shutdown()).await;
    }
}

async fn shutdown_all(state: &mut BackendState) {
    if let Some(abort) = state.active_search_task.take() {
        abort.abort();
    }
    if let Some((_, abort)) = state.active_open_task.take() {
        abort.abort();
    }
    if let Some(mut session) = state.active_stream.take() {
        let pre_snap = match session.player {
            Some(ref player) => {
                tokio::time::timeout(Duration::from_millis(150), player.latest_snapshot())
                    .await
                    .ok()
                    .flatten()
            }
            None => None,
        };
        let stop_snap = match session.player.take() {
            Some(player) => tokio::time::timeout(Duration::from_millis(700), player.stop())
                .await
                .ok()
                .and_then(|r| r.ok())
                .and_then(|r| r.snapshot),
            None => None,
        };
        let final_snap = stop_snap.or(pre_snap);
        if let Some(ref store) = state.history_store {
            let update = ProgressUpdate {
                info_hash: session.info_hash,
                torrent_title: session.torrent_title,
                magnet: session.magnet,
                anime_id: session.anime_id,
                total_episodes: session.total_episodes,
                file_id: session.episode.file_id,
                file_name: session.episode.name,
                episode_number: session.episode.episode_number,
                preferred_audio_label: session.audio_label,
                preferred_sub_label: session.sub_label,
                playback: final_snap,
            };
            let _ =
                tokio::time::timeout(Duration::from_millis(500), store.record_progress(update))
                    .await;
        }
        if let PlaybackSource::Stream(handle) = session.source {
            let _ = tokio::time::timeout(Duration::from_millis(250), handle.stop()).await;
        }
    }
    shutdown_engine(state).await;
    anistream_core::cleanup_current_pid_session_caches().await;
    if let Some(manager) = state.download_manager.take() {
        let _ = tokio::time::timeout(Duration::from_millis(500), manager.shutdown()).await;
    }
}

async fn bind_anime_cmd(
    state: &mut BackendState,
    info_hash: &str,
    anime_id: u64,
    total_episodes: Option<u32>,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let target_hash = if info_hash.trim().is_empty() {
        state
            .active_torrent
            .as_ref()
            .map(|t| t.info_hash().to_owned())
            .unwrap_or_default()
    } else {
        info_hash.to_owned()
    };

    if state
        .active_torrent
        .as_ref()
        .is_some_and(|t| t.info_hash().eq_ignore_ascii_case(&target_hash))
    {
        state.active_torrent_anime = Some((anime_id, total_episodes));
        state.active_torrent_bound_season = None;
    }

    if let Some(ref store) = state.history_store
        && !target_hash.is_empty()
    {
        let _ = store.bind_anime(&target_hash, anime_id, total_episodes).await;
        let history = load_history_list(&state.history_store).await;
        emit(evt_tx, ctx, BackendEvent::HistoryLoaded(history));
    }

    if let Some(ref lib_store) = state.library_store
        && !target_hash.is_empty()
    {
        let _ = lib_store
            .bind_anime(&target_hash, anime_id, total_episodes)
            .await;
        sync_and_emit_library(state, evt_tx, ctx).await;
    }

    emit(
        evt_tx,
        ctx,
        BackendEvent::TrackerSyncNotice(format!(
            "{} #{anime_id}",
            state.config.texts().msg_bind_id_ok
        )),
    );
}

#[allow(clippy::too_many_arguments)]
async fn tracker_connect_cmd(
    state: &mut BackendState,
    provider: TrackerProvider,
    client_id: String,
    client_secret: String,
    code: String,
    code_verifier: Option<String>,
    redirect_uri: Option<String>,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    match provider {
        TrackerProvider::Shikimori => {
            state.config.shikimori_client_id = client_id.trim().to_owned();
            state.config.shikimori_client_secret = client_secret.trim().to_owned();
        }
        TrackerProvider::MyAnimeList => {
            state.config.mal_client_id = client_id.trim().to_owned();
            state.config.mal_client_secret = client_secret.trim().to_owned();
        }
    }
    if let Err(err) = state.config.save().await {
        emit(
            evt_tx,
            ctx,
            BackendEvent::TrackerAuthFailed(format!("config.toml: {err}")),
        );
        return;
    }
    refresh_tracker_clients(state);

    let texts = state.config.texts();
    let is_mal = provider == TrackerProvider::MyAnimeList;
    let res = match provider {
        TrackerProvider::Shikimori => state.shiki_account.exchange_code(&code).await,
        TrackerProvider::MyAnimeList => {
            state
                .mal_account
                .exchange_code(
                    &code,
                    code_verifier.as_deref(),
                    redirect_uri
                        .as_deref()
                        .or(Some(anistream_core::DEFAULT_MAL_REDIRECT_URI)),
                )
                .await
        }
    };

    match res {
        Ok(tokens) => {
            let nick = tokens
                .nickname
                .clone()
                .unwrap_or_else(|| "Connected".to_owned());
            emit(
                evt_tx,
                ctx,
                BackendEvent::TrackerAuthChanged {
                    provider,
                    tokens: Some(tokens),
                    message: format!("{} {}: {nick}", texts.msg_tracker_connected, provider.display_name()),
                },
            );
            if let Some(ref store) = state.history_store {
                let flushed = match provider {
                    TrackerProvider::Shikimori => state.shiki_account.flush_pending_sync(store).await,
                    TrackerProvider::MyAnimeList => state.mal_account.flush_pending_sync(store).await,
                };
                if flushed > 0 {
                    emit(
                        evt_tx,
                        ctx,
                        BackendEvent::TrackerSyncNotice(format!(
                            "{}: pending_sync ({flushed})",
                            provider.display_name()
                        )),
                    );
                }
            }
        }
        Err(err) => {
            emit(
                evt_tx,
                ctx,
                BackendEvent::TrackerAuthFailed(format_oauth_error(
                    &err.to_string(),
                    texts,
                    is_mal,
                )),
            );
        }
    }
}

async fn tracker_logout_cmd(
    state: &mut BackendState,
    provider: TrackerProvider,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let res = match provider {
        TrackerProvider::Shikimori => state.shiki_account.logout().await,
        TrackerProvider::MyAnimeList => state.mal_account.logout().await,
    };
    if let Err(err) = res {
        emit(
            evt_tx,
            ctx,
            BackendEvent::TrackerAuthFailed(err.to_string()),
        );
        return;
    }
    emit(
        evt_tx,
        ctx,
        BackendEvent::TrackerAuthChanged {
            provider,
            tokens: None,
            message: format!(
                "{} ({})",
                state.config.texts().msg_tracker_logged_out,
                provider.display_name()
            ),
        },
    );
}

fn spawn_mal_russian_title_background(
    http: HttpClient,
    ru_cache: Arc<tokio::sync::Mutex<RussianTitleCache>>,
    resolve_seq: Arc<AtomicU64>,
    my_seq: u64,
    missing_ids: Vec<u64>,
    tx: std_mpsc::Sender<BackendEvent>,
    ui_ctx: egui::Context,
) {
    if missing_ids.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let mut uncached_ids = Vec::with_capacity(missing_ids.len());
        let mut cached_hits = Vec::new();
        {
            let guard = ru_cache.lock().await;
            for id in missing_ids {
                if let Some(title) = guard.get(id) {
                    cached_hits.push((id, title.to_owned()));
                } else {
                    uncached_ids.push(id);
                }
            }
        }
        if !cached_hits.is_empty() {
            emit(
                &tx,
                &ui_ctx,
                BackendEvent::MalRussianTitlesResolved(cached_hits),
            );
        }

        let batches = chunk_anime_ids_for_batch(&uncached_ids, SHIKIMORI_RU_BATCH_SIZE);
        let total_batches = batches.len();
        if total_batches == 0 {
            return;
        }

        for (idx, chunk) in batches.into_iter().enumerate() {
            if resolve_seq.load(Ordering::Relaxed) != my_seq {
                break;
            }
            anistream_core::log_info!(
                anistream_core::LogCategory::Tracker,
                "TRACKER/I18N",
                "Fetching Shikimori Russian titles batch {}/{} ({} IDs)...",
                idx + 1,
                total_batches,
                chunk.len()
            );

            match fetch_shikimori_russian_titles_batch(&http, DEFAULT_SHIKIMORI_API_URL, &chunk)
                .await
            {
                Ok(pairs) => {
                    anistream_core::log_info!(
                        anistream_core::LogCategory::Tracker,
                        "TRACKER/I18N",
                        "Batch {}/{} returned {} Russian titles",
                        idx + 1,
                        total_batches,
                        pairs.len()
                    );
                    if !pairs.is_empty() {
                        let mut changed = false;
                        let snapshot = {
                            let mut guard = ru_cache.lock().await;
                            for (anime_id, ru_title) in &pairs {
                                if guard.insert(*anime_id, ru_title.clone()) {
                                    changed = true;
                                }
                            }
                            changed.then(|| guard.clone())
                        };
                        if let Some(snap) = snapshot
                            && let Err(err) = snap.save_atomic().await
                        {
                            anistream_core::log_warn!(
                                anistream_core::LogCategory::Tracker,
                                "TRACKER/I18N",
                                "Failed to persist ru_titles_cache.json: {}",
                                anistream_core::format_error_chain(&err)
                            );
                        }
                        emit(&tx, &ui_ctx, BackendEvent::MalRussianTitlesResolved(pairs));
                    }
                }
                Err(err) => {
                    anistream_core::log_warn!(
                        anistream_core::LogCategory::Tracker,
                        "TRACKER/I18N",
                        "Shikimori RU batch {}/{} failed: {}",
                        idx + 1,
                        total_batches,
                        anistream_core::format_error_chain(&err)
                    );
                }
            }

            if idx + 1 < total_batches {
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
        }
    });
}

fn resolve_mal_russian_titles_cmd(
    state: &BackendState,
    ids: Vec<u64>,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    if ids.is_empty() {
        return;
    }
    let my_seq = state.ru_resolve_seq.fetch_add(1, Ordering::SeqCst) + 1;
    spawn_mal_russian_title_background(
        state.http_client.clone(),
        state.ru_title_cache.clone(),
        state.ru_resolve_seq.clone(),
        my_seq,
        ids,
        evt_tx.clone(),
        ctx.clone(),
    );
}

fn tracker_fetch_rates_cmd(
    state: &BackendState,
    status: Option<RateStatus>,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let tracker = state.active_tracker();
    let texts = state.config.texts();
    let lang = state.config.language;
    let http = state.http_client.clone();
    let ru_cache = state.ru_title_cache.clone();
    let resolve_seq = state.ru_resolve_seq.clone();
    let my_seq = resolve_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let tx = evt_tx.clone();
    let ui_ctx = ctx.clone();
    tokio::spawn(async move {
        if tracker.load_tokens().await.ok().flatten().is_none() {
            emit(
                &tx,
                &ui_ctx,
                BackendEvent::Error(texts.msg_connect_tracker_in_settings.to_owned()),
            );
            return;
        }
        match tracker.fetch_list(status).await {
            Ok(mut rates) => {
                let mut missing_ids = Vec::new();
                if tracker.provider() == TrackerProvider::MyAnimeList {
                    let mut cache_guard = ru_cache.lock().await;
                    let mut cache_updated = false;
                    for rate in &mut rates {
                        if let Some(ref ru) = rate.russian {
                            if cache_guard.insert(rate.anime_id, ru.clone()) {
                                cache_updated = true;
                            }
                        } else if let Some(cached) = cache_guard.get(rate.anime_id) {
                            rate.russian = Some(cached.to_owned());
                        } else if lang == AppLanguage::Ru {
                            missing_ids.push(rate.anime_id);
                        }
                    }
                    if cache_updated {
                        let snapshot = cache_guard.clone();
                        drop(cache_guard);
                        let _ = snapshot.save_atomic().await;
                    }
                }
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::TrackerRatesLoaded { status, rates },
                );
                if tracker.provider() == TrackerProvider::MyAnimeList && lang == AppLanguage::Ru {
                    spawn_mal_russian_title_background(
                        http,
                        ru_cache,
                        resolve_seq,
                        my_seq,
                        missing_ids,
                        tx,
                        ui_ctx,
                    );
                }
            }
            Err(err) => emit(
                &tx,
                &ui_ctx,
                BackendEvent::Error(format!("{}: {err}", tracker.provider().display_name())),
            ),
        }
    });
}

fn tracker_manual_update_cmd(
    state: &BackendState,
    anime_id: u64,
    status: Option<RateStatus>,
    episodes: Option<u32>,
    total_episodes: Option<u32>,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let tracker = state.active_tracker();
    let texts = state.config.texts();
    let lang = state.config.language;
    let ru_cache = state.ru_title_cache.clone();
    let tx = evt_tx.clone();
    let ui_ctx = ctx.clone();
    tokio::spawn(async move {
        if tracker.load_tokens().await.ok().flatten().is_none() {
            emit(
                &tx,
                &ui_ctx,
                BackendEvent::Error(texts.msg_tracker_not_connected.to_owned()),
            );
            return;
        }
        match tracker
            .update_progress(anime_id, status, episodes, None, total_episodes, true)
            .await
        {
            Ok(RateUpsertOutcome::Upserted(mut rate)) => {
                if rate.russian.is_none()
                    && let Some(cached) = ru_cache.lock().await.get(rate.anime_id)
                {
                    rate.russian = Some(cached.to_owned());
                }
                let msg = format!(
                    "{}: {} — {} ({} / {})",
                    tracker.provider().display_name(),
                    rate.localized_title(lang),
                    rate.status.display_localized(texts),
                    rate.episodes,
                    rate.total_episodes
                );
                emit(&tx, &ui_ctx, BackendEvent::TrackerRateUpdated(rate));
                emit(&tx, &ui_ctx, BackendEvent::TrackerSyncNotice(msg));
            }
            Ok(RateUpsertOutcome::SkippedNoRegression { .. }) => {}
            Err(err) => emit(
                &tx,
                &ui_ctx,
                BackendEvent::Error(format!("{}: {err}", texts.msg_tracker_sync_error)),
            ),
        }
    });
}

fn tracker_set_score_cmd(
    state: &BackendState,
    anime_id: u64,
    score: u8,
    previous_score: u8,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let tracker = state.active_tracker();
    let texts = state.config.texts();
    let provider_name = tracker.provider().display_name();
    let tx = evt_tx.clone();
    let ui_ctx = ctx.clone();

    tokio::spawn(async move {
        if tracker.load_tokens().await.ok().flatten().is_none() {
            anistream_core::log_warn!(
                anistream_core::LogCategory::Tracker,
                "TRACKER/SCORE",
                "Score update rejected for anime_id={anime_id} score={score}: tracker account is not connected"
            );
            emit(
                &tx,
                &ui_ctx,
                BackendEvent::TrackerScoreFailed {
                    anime_id,
                    previous_score,
                    error: texts.msg_tracker_not_connected.to_owned(),
                },
            );
            return;
        }

        match tracker.set_score(anime_id, score).await {
            Ok(()) => {
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::TrackerScoreUpdated { anime_id, score },
                );
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::TrackerSyncNotice(format!(
                        "{provider_name} {}: #{anime_id} -> {}",
                        texts.msg_score_updated,
                        format_score_label(score)
                    )),
                );
            }
            Err(err) => {
                anistream_core::log_warn!(
                    anistream_core::LogCategory::Tracker,
                    "TRACKER/SCORE",
                    "Failed to update score anime_id={anime_id} score={score} ({provider_name}): {}",
                    anistream_core::format_error_chain(&err)
                );
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::TrackerScoreFailed {
                        anime_id,
                        previous_score,
                        error: format!("{}: {err}", texts.msg_tracker_sync_error),
                    },
                );
            }
        }
    });
}

async fn reset_episode_progress_cmd(
    state: &BackendState,
    info_hash: &str,
    file_id: usize,
    file_name: &str,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let Some(ref store) = state.history_store else {
        return;
    };
    match store
        .reset_episode_progress(info_hash, file_id, file_name)
        .await
    {
        Ok(updated_entry) => {
            let history = load_history_list(&state.history_store).await;
            emit(evt_tx, ctx, BackendEvent::HistoryLoaded(history));
            emit(
                evt_tx,
                ctx,
                BackendEvent::EpisodeProgressReset {
                    info_hash: info_hash.to_owned(),
                    entry: updated_entry,
                },
            );
        }
        Err(err) => emit(
            evt_tx,
            ctx,
            BackendEvent::Error(format!("Failed to reset episode progress: {err}")),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_auto_sync_completed_episode(
    state: &BackendState,
    anime_id: u64,
    bound_season: Option<u32>,
    torrent_title: String,
    episode_number: Option<f32>,
    total_episodes: Option<u32>,
    torrent_video_episodes: Vec<u32>,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let Some(store) = state.history_store.clone() else {
        return;
    };
    let tracker = state.active_tracker();
    let http = state.http_client.clone();
    let config = state.config.clone();
    let mal_account = state.mal_account.clone();
    let texts = state.config.texts();
    let texts_lang = state.config.language;
    let ru_cache = state.ru_title_cache.clone();
    let provider_name = tracker.provider().display_name();
    let tx = evt_tx.clone();
    let ui_ctx = ctx.clone();

    tokio::spawn(async move {
        let mal_token = if config.active_tracker == TrackerProvider::MyAnimeList {
            mal_account
                .load_tokens()
                .await
                .ok()
                .flatten()
                .map(|t| t.access_token)
        } else {
            None
        };
        let Some((guarded_anime_id, guarded_total_eps)) = resolve_guarded_tracker_target(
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
        let effective_total_episodes = if guarded_anime_id == anime_id {
            total_episodes.or(guarded_total_eps)
        } else {
            guarded_total_eps
        };

        match sync_or_queue_completed_episode(
            &tracker,
            &store,
            guarded_anime_id,
            episode_number,
            effective_total_episodes,
            &torrent_video_episodes,
        )
        .await
        {
            EpisodeSyncOutcome::Synced(mut rate) => {
                if rate.russian.is_none()
                    && let Some(cached) = ru_cache.lock().await.get(rate.anime_id)
                {
                    rate.russian = Some(cached.to_owned());
                }
                let msg = format!(
                    "{provider_name} {}: {} ({}/{})",
                    texts.msg_tracker_synced,
                    rate.localized_title(texts_lang),
                    rate.episodes,
                    rate.total_episodes
                );
                emit(&tx, &ui_ctx, BackendEvent::TrackerRateUpdated(rate));
                emit(&tx, &ui_ctx, BackendEvent::TrackerSyncNotice(msg));
            }
            EpisodeSyncOutcome::SkippedNoRegression { current_episodes } => {
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::TrackerSyncNotice(format!(
                        "{provider_name}: {} #{current_episodes})",
                        texts.msg_tracker_no_regression
                    )),
                );
            }
            EpisodeSyncOutcome::QueuedOffline { episode } => {
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::TrackerSyncNotice(format!(
                        "{provider_name} {}: #{episode}",
                        texts.msg_tracker_queued_offline
                    )),
                );
            }
            EpisodeSyncOutcome::Error(err) => {
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::StreamWarning(format!(
                        "{}: {err}",
                        texts.msg_tracker_sync_error
                    )),
                );
            }
            EpisodeSyncOutcome::NotConnected | EpisodeSyncOutcome::SkippedInvalidEpisode => {}
        }
    });
}

type PlaybackAnimeWatchers = (
    tokio::sync::watch::Receiver<Option<u64>>,
    tokio::sync::watch::Receiver<Option<u32>>,
    tokio::sync::watch::Receiver<Option<u32>>,
);

fn spawn_playback_anime_id_resolver(
    state: &BackendState,
    initial_anime_id: Option<u64>,
    initial_total_episodes: Option<u32>,
    initial_bound_season: Option<u32>,
    torrent_title: &str,
    episode_name: &str,
) -> PlaybackAnimeWatchers {
    let (id_tx, id_rx) = tokio::sync::watch::channel(initial_anime_id);
    let (eps_tx, eps_rx) = tokio::sync::watch::channel(initial_total_episodes);
    let (season_tx, season_rx) = tokio::sync::watch::channel(initial_bound_season);
    if initial_anime_id.is_some() {
        return (id_rx, eps_rx, season_rx);
    }

    let query = {
        let trimmed = torrent_title.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("Magnet Torrent") {
            episode_name.trim().to_owned()
        } else {
            trimmed.to_owned()
        }
    };
    if query.is_empty() {
        return (id_rx, eps_rx, season_rx);
    }

    let http = state.http_client.clone();
    let config = state.config.clone();
    let mal_account = state.mal_account.clone();
    tokio::spawn(async move {
        let mal_token = if config.active_tracker == TrackerProvider::MyAnimeList {
            mal_account
                .load_tokens()
                .await
                .ok()
                .flatten()
                .map(|t| t.access_token)
        } else {
            None
        };
        let resolver = MetadataResolver::with_client(http);
        let resolved = resolver
            .resolve_for_config(&query, &config, mal_token.as_deref())
            .await;
        if let Some(id) = resolved.anime_id {
            anistream_core::log_info!(
                anistream_core::LogCategory::Tracker,
                "TRACKER/AUTO",
                "Background metadata lookup resolved anime_id={id} for \"{query}\""
            );
            let _ = id_tx.send(Some(id));
            if let Some(tot) = resolved.total_episodes {
                let _ = eps_tx.send(Some(tot));
            }
            if let Some(season) = resolved.target_season.or(Some(1)) {
                let _ = season_tx.send(Some(season));
            }
        } else {
            anistream_core::log_info!(
                anistream_core::LogCategory::Tracker,
                "TRACKER/AUTO",
                "Background metadata lookup found no anime_id for \"{query}\""
            );
        }
    });

    (id_rx, eps_rx, season_rx)
}

fn spawn_auto_ensure_watching(
    state: &BackendState,
    anime_id: u64,
    bound_season: Option<u32>,
    torrent_title: String,
    evt_tx: &std_mpsc::Sender<BackendEvent>,
    ctx: &egui::Context,
) {
    let tracker = state.active_tracker();
    let http = state.http_client.clone();
    let config = state.config.clone();
    let mal_account = state.mal_account.clone();
    let provider_name = tracker.provider().display_name();
    let texts_lang = state.config.language;
    let ru_cache = state.ru_title_cache.clone();
    let tx = evt_tx.clone();
    let ui_ctx = ctx.clone();

    tokio::spawn(async move {
        let mal_token = if config.active_tracker == TrackerProvider::MyAnimeList {
            mal_account
                .load_tokens()
                .await
                .ok()
                .flatten()
                .map(|t| t.access_token)
        } else {
            None
        };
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

        match tracker.ensure_watching(guarded_anime_id).await {
            Ok(EnsureWatchingOutcome::Added(mut rate)) => {
                if rate.russian.is_none()
                    && let Some(cached) = ru_cache.lock().await.get(rate.anime_id)
                {
                    rate.russian = Some(cached.to_owned());
                }
                anistream_core::log_info!(
                    anistream_core::LogCategory::Tracker,
                    "TRACKER/AUTO",
                    "Auto-added anime_id={} to Watching ({})",
                    rate.anime_id,
                    provider_name
                );
                let msg = format!(
                    "{provider_name}: +Watching — {}",
                    rate.localized_title(texts_lang)
                );
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::TrackerAutoWatching(EnsureWatchingOutcome::Added(rate)),
                );
                emit(&tx, &ui_ctx, BackendEvent::TrackerSyncNotice(msg));
            }
            Ok(EnsureWatchingOutcome::PromotedFromPlanned(mut rate)) => {
                if rate.russian.is_none()
                    && let Some(cached) = ru_cache.lock().await.get(rate.anime_id)
                {
                    rate.russian = Some(cached.to_owned());
                }
                anistream_core::log_info!(
                    anistream_core::LogCategory::Tracker,
                    "TRACKER/AUTO",
                    "Auto-promoted anime_id={} from Planned to Watching ({})",
                    rate.anime_id,
                    provider_name
                );
                let msg = format!(
                    "{provider_name}: Planned -> Watching — {}",
                    rate.localized_title(texts_lang)
                );
                emit(
                    &tx,
                    &ui_ctx,
                    BackendEvent::TrackerAutoWatching(EnsureWatchingOutcome::PromotedFromPlanned(
                        rate,
                    )),
                );
                emit(&tx, &ui_ctx, BackendEvent::TrackerSyncNotice(msg));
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
                    "Auto-watching skipped for anime_id={guarded_anime_id}: tracker account is not connected"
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

fn is_russian_lang(raw: &str) -> bool {
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .any(|lang| matches!(lang.as_str(), "rus" | "ru"))
}
