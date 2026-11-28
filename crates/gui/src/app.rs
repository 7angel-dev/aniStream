use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use anistream_core::{
    AppConfig, AppLanguage, BgArtTone, DEFAULT_MAL_REDIRECT_URI, DEFAULT_SHIKIMORI_BASE_URL,
    DownloadEpisodeRequest, DownloadLiveStats, EnsureWatchingOutcome, EpisodeProgress,
    ExternalTrack, LibraryEntry, LibraryEpisode, LogCategory, LogLevel, MAL_API_CONFIG_URL,
    PieceBucketState, PlaybackSnapshot, PlayerKind, RateStatus, ResolvedPlayerKind,
    SHIKIMORI_NEW_APP_URL, SHIKIMORI_OAUTH_REDIRECT_URI, ShikimoriTokens, SourceReport, StreamStats,
    Texts, TorrentResult, TrackerProvider, UserAnimeRate, WatchEntry, anime_page_url, arts_dir,
    build_authorize_url, build_mal_authorize_url, clear_global_logs, decode_braille_mask,
    default_library_dir, delete_bg_art, detect_player, extract_mal_auth_code,
    extract_track_signature, format_bytes, format_duration, format_global_logs,
    format_oauth_error, format_score_label, generate_pkce_verifier, global_logs_filtered,
    global_warn_err_counts, is_braille_art, list_bg_arts, load_bg_art, match_preferred_track,
    normalize_hash_key, preferred_track_ids_for_episode, resume_position_for_episode, save_bg_art,
};
use eframe::egui::{
    self, Align, Color32, CornerRadius, Key, Layout, Modifiers, RichText, Sense, Vec2,
};
use tokio::sync::mpsc;

use crate::backend::{BackendCommand, BackendEvent, EpisodeEntry};
use crate::theme::{
    AppPalette, ThemePreset, apply_modular_theme, border_stroke, module_frame,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Search,
    History,
    Library,
    Tracker,
    Settings,
    Debug,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DebugLogFilter {
    All,
    WarnErr,
    Net,
    Torrent,
    Ipc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivePane {
    SearchInput,
    TorrentsList,
    HistoryList,
    EpisodesList,
    LibraryList,
    LibraryEpisodes,
    TrackerList,
}

#[derive(Debug, Clone)]
enum PendingDeleteTarget {
    Entry {
        info_hash: String,
        title: String,
        delete_files: bool,
    },
    Episode {
        info_hash: String,
        file_id: usize,
        file_name: String,
        delete_files: bool,
    },
}

struct ActiveStreamView {
    file_name: String,
    url: String,
    player_name: String,
    is_offline: bool,
    stats: StreamStats,
    playback: Option<PlaybackSnapshot>,
    piece_map: Vec<PieceBucketState>,
}

pub struct AnistreamGuiApp {
    cmd_tx: mpsc::UnboundedSender<BackendCommand>,
    evt_rx: std_mpsc::Receiver<BackendEvent>,

    // Configuration, theme, and player
    config: AppConfig,
    draft_config: AppConfig,
    draft_library_dir: String,
    theme_preset: ThemePreset,
    palette: AppPalette,
    player_kind: PlayerKind,
    detected_player: Option<ResolvedPlayerKind>,

    // Top bar and view mode
    mode: ViewMode,
    previous_mode: ViewMode,
    active_pane: ActivePane,
    search_input: String,
    raw_search: bool,
    include_single_episodes: bool,
    searching: bool,
    shikimori_status: String,
    status_message: String,
    status_is_error: bool,
    settings_saving: bool,
    settings_status: Option<(String, bool)>,

    // Left pane: search results / watch history / offline library
    results: Vec<TorrentResult>,
    source_reports: Vec<SourceReport>,
    selected_result_idx: Option<usize>,
    history: Vec<WatchEntry>,
    selected_history_idx: Option<usize>,
    library: Vec<LibraryEntry>,
    library_live: BTreeMap<String, DownloadLiveStats>,
    selected_library_idx: Option<usize>,
    selected_library_episode_idx: Option<usize>,
    pending_delete_target: Option<PendingDeleteTarget>,

    // Right pane: opened torrent, episodes, and tracks
    opening_torrent: bool,
    opened_title: String,
    opened_anime_id: Option<u64>,
    episodes: Vec<EpisodeEntry>,
    history_entry: Option<WatchEntry>,
    selected_episode_idx: Option<usize>,
    auto_next_episode_idx: Option<usize>,
    selected_audio_file_id: Option<usize>,
    selected_sub_file_id: Option<usize>,
    manual_bind_anime_id: String,

    // Tracker accounts and anime lists (Shikimori / MyAnimeList)
    shikimori_tokens: Option<ShikimoriTokens>,
    mal_tokens: Option<ShikimoriTokens>,
    shiki_auth_code: String,
    mal_auth_code: String,
    mal_pkce_verifier: Option<String>,
    mal_show_secret: bool,
    tracker_connecting: bool,
    shiki_uri_copied: bool,
    tracker_auth_error: Option<String>,
    tracker_filter: Option<RateStatus>,
    tracker_rates: Vec<UserAnimeRate>,
    ru_title_cache: BTreeMap<u64, String>,
    scores_cache: BTreeMap<u64, u8>,
    tracker_loading: bool,
    last_search_anime: Option<(u64, Option<u32>, Option<u32>)>,

    // Bottom telemetry dock and DEBUG tab
    rt_handle: tokio::runtime::Handle,
    active_stream: Option<ActiveStreamView>,
    scroll_to_selection: bool,
    debug_seen_warns: usize,
    debug_seen_errors: usize,
    debug_filter: DebugLogFilter,
    debug_search_text: String,

    // Background ASCII / Braille art
    bg_art_list: Vec<String>,
    bg_art_cache: Option<CachedBgArt>,
    bg_art_new_name: String,
    bg_art_new_content: String,
    bg_art_add_open: bool,
}

enum BgArtKind {
    Braille {
        texture: egui::TextureHandle,
        base_size: Vec2,
    },
    Ascii {
        trimmed: String,
    },
}

struct CachedBgArt {
    name: String,
    kind: BgArtKind,
}

impl AnistreamGuiApp {
    pub fn new(
        cmd_tx: mpsc::UnboundedSender<BackendCommand>,
        evt_rx: std_mpsc::Receiver<BackendEvent>,
        initial_config: AppConfig,
        rt_handle: tokio::runtime::Handle,
    ) -> Self {
        let _ = cmd_tx.send(BackendCommand::Init);
        let theme_preset = ThemePreset::from_id(&initial_config.theme);
        let palette = theme_preset.palette();
        let player_kind = initial_config.player_kind();
        let detected_player = detect_player(player_kind);

        let draft_library_dir = initial_config.library_dir.to_string_lossy().into_owned();
        let init_texts = initial_config.texts();
        let initial_tracker_status = format!(
            "{}: {}",
            initial_config.active_tracker.short_upper(),
            init_texts.ready_suffix
        );
        let initial_hint = init_texts.initial_shortcuts_hint.to_owned();
        let bg_art_list = list_bg_arts(&arts_dir());
        Self {
            cmd_tx,
            evt_rx,
            draft_config: initial_config.clone(),
            draft_library_dir,
            config: initial_config,
            theme_preset,
            palette,
            player_kind,
            detected_player,
            mode: ViewMode::Search,
            previous_mode: ViewMode::Search,
            active_pane: ActivePane::TorrentsList,
            search_input: String::new(),
            raw_search: false,
            include_single_episodes: false,
            searching: false,
            shikimori_status: initial_tracker_status,
            status_message: initial_hint,
            status_is_error: false,
            settings_saving: false,
            settings_status: None,
            results: Vec::new(),
            source_reports: Vec::new(),
            selected_result_idx: None,
            history: Vec::new(),
            selected_history_idx: None,
            library: Vec::new(),
            library_live: BTreeMap::new(),
            selected_library_idx: None,
            selected_library_episode_idx: None,
            pending_delete_target: None,
            opening_torrent: false,
            opened_title: String::new(),
            opened_anime_id: None,
            episodes: Vec::new(),
            history_entry: None,
            selected_episode_idx: None,
            auto_next_episode_idx: None,
            selected_audio_file_id: None,
            selected_sub_file_id: None,
            manual_bind_anime_id: String::new(),
            shikimori_tokens: None,
            mal_tokens: None,
            shiki_auth_code: String::new(),
            mal_auth_code: String::new(),
            mal_pkce_verifier: None,
            mal_show_secret: false,
            tracker_connecting: false,
            shiki_uri_copied: false,
            tracker_auth_error: None,
            tracker_filter: Some(RateStatus::Watching),
            tracker_rates: Vec::new(),
            ru_title_cache: BTreeMap::new(),
            scores_cache: BTreeMap::new(),
            tracker_loading: false,
            last_search_anime: None,
            rt_handle,
            active_stream: None,
            scroll_to_selection: false,
            debug_seen_warns: 0,
            debug_seen_errors: 0,
            debug_filter: DebugLogFilter::All,
            debug_search_text: String::new(),
            bg_art_list,
            bg_art_cache: None,
            bg_art_new_name: String::new(),
            bg_art_new_content: String::new(),
            bg_art_add_open: false,
        }
    }

    fn texts(&self) -> &'static Texts {
        self.config.texts()
    }

    fn request_missing_mal_ru_titles(&self) {
        if self.config.language != AppLanguage::Ru
            || self.config.active_tracker != TrackerProvider::MyAnimeList
        {
            return;
        }
        let missing_ids: Vec<u64> = self
            .tracker_rates
            .iter()
            .filter(|r| {
                r.russian.is_none() && !self.ru_title_cache.contains_key(&r.anime_id)
            })
            .map(|r| r.anime_id)
            .collect();
        if !missing_ids.is_empty() {
            let _ = self
                .cmd_tx
                .send(BackendCommand::ResolveMalRussianTitles(missing_ids));
        }
    }

    fn active_tracker_connected(&self) -> bool {
        self.tokens_for_provider(self.config.active_tracker).is_some()
    }

    fn current_score_for(&self, anime_id: u64) -> u8 {
        self.scores_cache
            .get(&anime_id)
            .copied()
            .or_else(|| {
                self.tracker_rates
                    .iter()
                    .find(|r| r.anime_id == anime_id)
                    .map(|r| r.score)
            })
            .unwrap_or(0)
    }

    fn apply_optimistic_score(&mut self, anime_id: u64, new_score: u8, previous_score: u8) {
        self.scores_cache.insert(anime_id, new_score);
        if let Some(rate) = self
            .tracker_rates
            .iter_mut()
            .find(|r| r.anime_id == anime_id)
        {
            rate.score = new_score;
        }
        let _ = self.cmd_tx.send(BackendCommand::TrackerSetScore {
            anime_id,
            score: new_score,
            previous_score,
        });
    }

    fn render_episodes_header_actions(
        ui: &mut egui::Ui,
        palette: &AppPalette,
        t: &Texts,
        active_tracker: TrackerProvider,
        link_anime_id: Option<u64>,
        quick_score_ctx: Option<(u64, u8)>,
        id_prefix: &str,
    ) -> (Option<u64>, Option<(u64, u8, u8)>) {
        if link_anime_id.is_none() && quick_score_ctx.is_none() {
            return (None, None);
        }
        let open_hint = Self::open_tracker_hint(t, active_tracker);
        let mut open_anime_page = None;
        let mut quick_score_change = None;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if let Some(aid) = link_anime_id {
                let link_btn = egui::Button::new(
                    RichText::new(active_tracker.short_link_label())
                        .color(palette.accent_cyan)
                        .small()
                        .strong(),
                )
                .fill(palette.bg_recessed)
                .stroke(border_stroke(palette.accent_cyan))
                .corner_radius(CornerRadius::ZERO);
                if ui
                    .add(link_btn)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(open_hint)
                    .clicked()
                {
                    open_anime_page = Some(aid);
                }
            }
            if let Some((aid, cur_score)) = quick_score_ctx {
                if let Some(new_score) = Self::render_score_selector(
                    ui,
                    palette,
                    format!("{id_prefix}_{aid}"),
                    cur_score,
                    54.0,
                ) {
                    quick_score_change = Some((aid, new_score, cur_score));
                }
                ui.label(
                    RichText::new(format!("{}:", t.col_scr))
                        .color(palette.text_muted)
                        .small(),
                );
            }
        });
        (open_anime_page, quick_score_change)
    }

    fn render_score_selector(
        ui: &mut egui::Ui,
        palette: &AppPalette,
        id_salt: impl std::hash::Hash,
        current_score: u8,
        width: f32,
    ) -> Option<u8> {
        let mut chosen = current_score;
        let selected_label = format_score_label(current_score);
        let selected_text = if current_score == 0 {
            RichText::new(selected_label)
                .color(palette.text_muted)
                .small()
        } else {
            RichText::new(selected_label)
                .color(palette.accent_amber)
                .small()
                .strong()
        };
        egui::ComboBox::from_id_salt(id_salt)
            .selected_text(selected_text)
            .width(width)
            .show_ui(ui, |ui| {
                for sc in [0u8, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1] {
                    let item_text = if sc == 0 {
                        RichText::new(format_score_label(sc))
                            .color(palette.text_muted)
                            .small()
                    } else {
                        RichText::new(format_score_label(sc))
                            .color(palette.accent_amber)
                            .small()
                    };
                    ui.selectable_value(&mut chosen, sc, item_text);
                }
            });
        (chosen != current_score).then_some(chosen)
    }

    fn open_anime_page_in_browser(ctx: &egui::Context, tracker: TrackerProvider, anime_id: u64) {
        let url = anime_page_url(tracker, anime_id);
        anistream_core::log_info!(
            LogCategory::System,
            "UI/LINK",
            "Opening {} page in browser: {}",
            tracker.display_name(),
            url
        );
        ctx.open_url(egui::OpenUrl::new_tab(url));
    }

    fn open_tracker_hint(t: &Texts, tracker: TrackerProvider) -> &'static str {
        match tracker {
            TrackerProvider::MyAnimeList => t.hint_open_on_mal,
            TrackerProvider::Shikimori => t.hint_open_on_shiki,
        }
    }

    fn refresh_bg_art_list(&mut self) {
        self.bg_art_list = list_bg_arts(&arts_dir());
    }

    fn ensure_bg_art_loaded(&mut self, ctx: &egui::Context, name: &str) {
        if self
            .bg_art_cache
            .as_ref()
            .is_some_and(|cached| cached.name == name)
        {
            return;
        }
        let dir = arts_dir();
        let kind = match load_bg_art(&dir, name) {
            Ok(raw) => {
                if is_braille_art(&raw) {
                    match Self::build_braille_texture(ctx, name, &raw) {
                        Some((texture, base_size)) => BgArtKind::Braille { texture, base_size },
                        None => BgArtKind::Ascii {
                            trimmed: String::new(),
                        },
                    }
                } else {
                    BgArtKind::Ascii {
                        trimmed: Self::trim_ascii_art(&raw),
                    }
                }
            }
            Err(err) => {
                anistream_core::log_warn!(
                    LogCategory::System,
                    "UI/ART",
                    "Failed to load background art \"{name}\": {err}"
                );
                BgArtKind::Ascii {
                    trimmed: String::new(),
                }
            }
        };
        self.bg_art_cache = Some(CachedBgArt {
            name: name.to_owned(),
            kind,
        });
    }

    fn build_braille_texture(
        ctx: &egui::Context,
        name: &str,
        text: &str,
    ) -> Option<(egui::TextureHandle, Vec2)> {
        let lines: Vec<Vec<char>> = text.lines().map(|l| l.chars().collect()).collect();
        let mut min_row = usize::MAX;
        let mut max_row = 0usize;
        let mut min_col = usize::MAX;
        let mut max_col = 0usize;

        for (r, row) in lines.iter().enumerate() {
            for (c, &ch) in row.iter().enumerate() {
                if let Some(mask) = decode_braille_mask(ch)
                    && mask.iter().flatten().any(|&dot| dot)
                {
                    min_row = min_row.min(r);
                    max_row = max_row.max(r);
                    min_col = min_col.min(c);
                    max_col = max_col.max(c);
                }
            }
        }
        if min_row > max_row || min_col > max_col {
            return None;
        }

        let char_cols = max_col - min_col + 1;
        let char_rows = max_row - min_row + 1;
        let img_w = (char_cols * 4).saturating_sub(1).max(1);
        let img_h = (char_rows * 8).saturating_sub(1).max(1);
        let mut rgba = vec![0u8; img_w * img_h * 4];

        for (r, row) in lines.iter().enumerate().take(max_row + 1).skip(min_row) {
            let end_col = row.len().min(max_col + 1);
            for (c, &ch) in row.iter().enumerate().take(end_col).skip(min_col) {
                let Some(mask) = decode_braille_mask(ch) else {
                    continue;
                };
                let base_x = (c - min_col) * 4;
                let base_y = (r - min_row) * 8;
                for (dy, dot_row) in mask.iter().enumerate() {
                    for (dx, &active) in dot_row.iter().enumerate() {
                        if !active {
                            continue;
                        }
                        let px = base_x + dx * 2;
                        let py = base_y + dy * 2;
                        if px < img_w && py < img_h {
                            let idx = (py * img_w + px) * 4;
                            rgba[idx] = 255;
                            rgba[idx + 1] = 255;
                            rgba[idx + 2] = 255;
                            rgba[idx + 3] = 255;
                        }
                    }
                }
            }
        }

        let color_img = egui::ColorImage::from_rgba_unmultiplied([img_w, img_h], &rgba);
        let texture = ctx.load_texture(
            format!("bg_art_{name}"),
            color_img,
            egui::TextureOptions::NEAREST,
        );
        Some((texture, Vec2::new(img_w as f32, img_h as f32)))
    }

    fn trim_ascii_art(raw: &str) -> String {
        let normalized = raw.replace("\r\n", "\n");
        let lines: Vec<&str> = normalized.lines().map(str::trim_end).collect();
        let Some(first_non_empty) = lines.iter().position(|l| !l.trim().is_empty()) else {
            return String::new();
        };
        let last_non_empty = lines
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .unwrap_or(first_non_empty);
        let slice = &lines[first_non_empty..=last_non_empty];
        let common_indent = slice
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.bytes().take_while(|b| *b == b' ').count())
            .min()
            .unwrap_or(0);
        slice
            .iter()
            .map(|l| {
                if l.trim().is_empty() {
                    ""
                } else {
                    l.get(common_indent..).unwrap_or("")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn render_central_background_art(&mut self, ctx: &egui::Context, ui: &egui::Ui) {
        let (enabled, selected, strength, scale, tone) = if self.mode == ViewMode::Settings {
            (
                self.draft_config.bg_art_enabled,
                self.draft_config.bg_art_selected.clone(),
                self.draft_config.bg_art_strength,
                self.draft_config.bg_art_scale,
                self.draft_config.bg_art_tone,
            )
        } else {
            (
                self.config.bg_art_enabled,
                self.config.bg_art_selected.clone(),
                self.config.bg_art_strength,
                self.config.bg_art_scale,
                self.config.bg_art_tone,
            )
        };

        if !enabled {
            return;
        }
        let Some(name) = selected.filter(|s| !s.trim().is_empty()) else {
            return;
        };

        self.ensure_bg_art_loaded(ctx, &name);
        let Some(ref cached) = self.bg_art_cache else {
            return;
        };

        let alpha = (strength.clamp(0.03, 0.45) * 255.0).round() as u8;
        let tint = match tone {
            BgArtTone::Darker => Color32::from_rgba_unmultiplied(0, 0, 0, alpha),
            BgArtTone::Lighter => Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
        };
        let clamped_scale = scale.clamp(0.5, 2.5);
        let panel_rect = ui.max_rect();
        let anchor = panel_rect.left_bottom() + Vec2::new(12.0, -12.0);
        let painter = ui.painter().with_clip_rect(panel_rect);

        match &cached.kind {
            BgArtKind::Braille { texture, base_size } => {
                let draw_size = *base_size * clamped_scale;
                let dest_rect = egui::Rect::from_min_size(
                    egui::pos2(anchor.x, anchor.y - draw_size.y),
                    draw_size,
                );
                let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                painter.image(texture.id(), dest_rect, uv, tint);
            }
            BgArtKind::Ascii { trimmed } => {
                if trimmed.is_empty() {
                    return;
                }
                let font = egui::FontId::new(11.0 * clamped_scale, egui::FontFamily::Monospace);
                let galley = painter.layout_no_wrap(trimmed.clone(), font, tint);
                let pos = egui::pos2(anchor.x, anchor.y - galley.size().y);
                painter.galley(pos, galley, tint);
            }
        }
    }

    fn open_directory_in_file_manager(dir: &std::path::Path) {
        if let Err(err) = std::fs::create_dir_all(dir) {
            anistream_core::log_warn!(
                LogCategory::System,
                "UI/ART",
                "Failed to create arts directory {}: {err}",
                dir.display()
            );
            return;
        }
        anistream_core::log_info!(
            LogCategory::System,
            "UI/ART",
            "Opening arts folder: {}",
            dir.display()
        );
        #[cfg(target_os = "macos")]
        let spawn_res = std::process::Command::new("open").arg(dir).spawn();
        #[cfg(target_os = "windows")]
        let spawn_res = std::process::Command::new("explorer").arg(dir).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let spawn_res = std::process::Command::new("xdg-open").arg(dir).spawn();

        if let Err(err) = spawn_res {
            anistream_core::log_warn!(
                LogCategory::System,
                "UI/ART",
                "Failed to launch file manager for {}: {err}",
                dir.display()
            );
        }
    }

    fn tokens_for_provider(&self, provider: TrackerProvider) -> Option<&ShikimoriTokens> {
        match provider {
            TrackerProvider::Shikimori => self.shikimori_tokens.as_ref(),
            TrackerProvider::MyAnimeList => self.mal_tokens.as_ref(),
        }
    }

    fn apply_theme_preset(&mut self, ctx: &egui::Context, preset: ThemePreset) {
        if self.theme_preset != preset {
            self.theme_preset = preset;
            self.palette = preset.palette();
            apply_modular_theme(ctx, &self.palette);
        }
    }

    fn toggle_settings_mode(&mut self) {
        if self.mode == ViewMode::Settings {
            self.mode = self.previous_mode;
        } else {
            if !matches!(self.mode, ViewMode::Settings | ViewMode::Debug) {
                self.previous_mode = self.mode;
            }
            self.draft_config = self.config.clone();
            self.refresh_bg_art_list();
            self.settings_status = None;
            self.mode = ViewMode::Settings;
        }
    }

    fn toggle_debug_mode(&mut self) {
        if self.mode == ViewMode::Debug {
            self.mode = self.previous_mode;
        } else {
            if !matches!(self.mode, ViewMode::Settings | ViewMode::Debug) {
                self.previous_mode = self.mode;
            }
            let (w, e) = global_warn_err_counts();
            self.debug_seen_warns = w;
            self.debug_seen_errors = e;
            self.mode = ViewMode::Debug;
        }
    }

    fn surrender_widget_focus(ctx: &egui::Context) {
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
    }

    fn activate_left_pane(&mut self, ctx: Option<&egui::Context>) {
        if let Some(ctx) = ctx {
            Self::surrender_widget_focus(ctx);
        }
        self.active_pane = match self.mode {
            ViewMode::Search => ActivePane::TorrentsList,
            ViewMode::History => ActivePane::HistoryList,
            ViewMode::Library => ActivePane::LibraryList,
            ViewMode::Tracker => ActivePane::TrackerList,
            ViewMode::Settings | ViewMode::Debug => self.active_pane,
        };
    }

    fn activate_episodes_pane(&mut self, ctx: Option<&egui::Context>) {
        if let Some(ctx) = ctx {
            Self::surrender_widget_focus(ctx);
        }
        self.active_pane = match self.mode {
            ViewMode::Library => ActivePane::LibraryEpisodes,
            _ => ActivePane::EpisodesList,
        };
    }

    fn left_pane_active(&self) -> bool {
        matches!(
            self.active_pane,
            ActivePane::TorrentsList | ActivePane::HistoryList | ActivePane::LibraryList
        )
    }

    fn episodes_pane_active(&self) -> bool {
        matches!(
            self.active_pane,
            ActivePane::EpisodesList | ActivePane::LibraryEpisodes
        )
    }

    fn poll_backend_events(&mut self, ctx: &egui::Context) {
        loop {
            let event = match self.evt_rx.try_recv() {
                Ok(event) => event,
                Err(std_mpsc::TryRecvError::Empty) => break,
                Err(std_mpsc::TryRecvError::Disconnected) => {
                    self.opening_torrent = false;
                    self.searching = false;
                    self.tracker_loading = false;
                    self.tracker_connecting = false;
                    self.status_is_error = true;
                    self.status_message = "Backend event channel disconnected".to_owned();
                    break;
                }
            };
            match event {
                BackendEvent::Initialized {
                    config,
                    detected_player,
                    history,
                    library,
                    library_live,
                    shikimori_tokens,
                    mal_tokens,
                    ru_titles,
                } => {
                    let config = *config;
                    let preset = ThemePreset::from_id(&config.theme);
                    self.apply_theme_preset(ctx, preset);
                    self.player_kind = config.player_kind();
                    self.draft_library_dir = config.library_dir.to_string_lossy().into_owned();
                    let t = config.texts();
                    self.shikimori_status = format!(
                        "{}: {}",
                        config.active_tracker.short_upper(),
                        t.ready_suffix
                    );
                    self.status_message = t.initial_shortcuts_hint.to_owned();
                    self.config = config.clone();
                    self.draft_config = config;
                    self.refresh_bg_art_list();
                    self.bg_art_cache = None;
                    self.detected_player = detected_player;
                    self.history = history;
                    if !self.history.is_empty() && self.selected_history_idx.is_none() {
                        self.selected_history_idx = Some(0);
                    }
                    self.library = library;
                    self.library_live = library_live;
                    if !self.library.is_empty() && self.selected_library_idx.is_none() {
                        self.selected_library_idx = Some(0);
                        self.selected_library_episode_idx =
                            (!self.library[0].episodes.is_empty()).then_some(0);
                    }
                    self.shikimori_tokens = shikimori_tokens;
                    self.mal_tokens = mal_tokens;
                    self.ru_title_cache = ru_titles;
                }
                BackendEvent::ConfigSaved {
                    config,
                    detected_player,
                } => {
                    self.settings_saving = false;
                    let preset = ThemePreset::from_id(&config.theme);
                    self.apply_theme_preset(ctx, preset);
                    self.player_kind = config.player_kind();
                    self.draft_library_dir = config.library_dir.to_string_lossy().into_owned();
                    let msg = config.texts().msg_config_saved.to_owned();
                    self.config = config.clone();
                    self.draft_config = config;
                    self.refresh_bg_art_list();
                    self.bg_art_cache = None;
                    self.detected_player = detected_player;
                    self.settings_status = Some((msg.clone(), false));
                    self.status_is_error = false;
                    self.status_message = msg;
                    if self.config.language == AppLanguage::Ru
                        && self.config.active_tracker == TrackerProvider::MyAnimeList
                    {
                        self.request_missing_mal_ru_titles();
                    }
                }
                BackendEvent::ConfigSaveFailed(err) => {
                    self.settings_saving = false;
                    self.settings_status = Some((err.clone(), true));
                    self.status_is_error = true;
                    self.status_message = err;
                }
                BackendEvent::HistoryLoaded(history) => {
                    self.history = history;
                    if self.history.is_empty() {
                        self.selected_history_idx = None;
                    } else if let Some(idx) = self.selected_history_idx
                        && idx >= self.history.len()
                    {
                        self.selected_history_idx = Some(self.history.len() - 1);
                    }
                }
                BackendEvent::LibraryUpdated { entries, live } => {
                    self.library = entries;
                    self.library_live = live;
                    if self.library.is_empty() {
                        self.selected_library_idx = None;
                        self.selected_library_episode_idx = None;
                    } else {
                        let lib_idx = match self.selected_library_idx {
                            Some(i) if i < self.library.len() => i,
                            _ => 0,
                        };
                        self.selected_library_idx = Some(lib_idx);
                        let ep_len = self.library[lib_idx].episodes.len();
                        if ep_len == 0 {
                            self.selected_library_episode_idx = None;
                        } else if self
                            .selected_library_episode_idx
                            .is_none_or(|i| i >= ep_len)
                        {
                            self.selected_library_episode_idx = Some(0);
                        }
                    }
                }
                BackendEvent::DownloadQueued {
                    title,
                    episode_count,
                } => {
                    self.status_is_error = false;
                    self.status_message = format!(
                        "Added to LIBRARY ({episode_count} ep.): {title}"
                    );
                }
                BackendEvent::TrackerResolved {
                    anime_id,
                    total_episodes,
                    target_season,
                    romaji,
                    russian,
                    english,
                    provider,
                } => {
                    if let Some(id) = anime_id {
                        self.last_search_anime = Some((id, total_episodes, target_season));
                    }
                    let alt = russian.as_deref().or(english.as_deref());
                    let tag = provider.short_upper();
                    self.shikimori_status = match (&romaji, alt) {
                        (Some(r), Some(a)) if !r.eq_ignore_ascii_case(a) => format!("{tag}: {r} / {a}"),
                        (Some(r), _) => format!("{tag}: {r}"),
                        (None, Some(a)) => format!("{tag}: {a}"),
                        (None, None) => format!("{tag}: -"),
                    };
                }
                BackendEvent::TrackerAuthChanged {
                    provider,
                    tokens,
                    message,
                } => {
                    self.tracker_connecting = false;
                    self.tracker_auth_error = None;
                    let logged_out = tokens.is_none();
                    match provider {
                        TrackerProvider::Shikimori => {
                            self.shiki_auth_code.clear();
                            self.shikimori_tokens = tokens;
                        }
                        TrackerProvider::MyAnimeList => {
                            self.mal_auth_code.clear();
                            self.mal_pkce_verifier = None;
                            self.mal_tokens = tokens;
                        }
                    }
                    if logged_out && provider == self.config.active_tracker {
                        self.scores_cache.clear();
                    }
                    self.settings_status = Some((message.clone(), false));
                    self.status_is_error = false;
                    self.status_message = message;
                }
                BackendEvent::TrackerAuthFailed(err) => {
                    self.tracker_connecting = false;
                    self.tracker_auth_error = Some(err.clone());
                    self.settings_status = Some((err.clone(), true));
                    self.status_is_error = true;
                    self.status_message = err;
                }
                BackendEvent::TrackerRatesLoaded { status, mut rates } => {
                    self.tracker_loading = false;
                    for rate in &rates {
                        self.scores_cache.insert(rate.anime_id, rate.score);
                    }
                    if status == self.tracker_filter {
                        for rate in &mut rates {
                            if let Some(ref ru) = rate.russian {
                                self.ru_title_cache.insert(rate.anime_id, ru.clone());
                            } else if let Some(cached) = self.ru_title_cache.get(&rate.anime_id) {
                                rate.russian = Some(cached.clone());
                            }
                        }
                        self.tracker_rates = rates;
                        self.request_missing_mal_ru_titles();
                    }
                }
                BackendEvent::MalRussianTitlesResolved(updates) => {
                    for (anime_id, ru_title) in updates {
                        self.ru_title_cache.insert(anime_id, ru_title.clone());
                        if let Some(rate) = self
                            .tracker_rates
                            .iter_mut()
                            .find(|r| r.anime_id == anime_id)
                        {
                            rate.russian = Some(ru_title);
                        }
                    }
                    ctx.request_repaint();
                }
                BackendEvent::TrackerRateUpdated(mut updated) => {
                    self.scores_cache.insert(updated.anime_id, updated.score);
                    if let Some(existing) = self
                        .tracker_rates
                        .iter_mut()
                        .find(|r| r.anime_id == updated.anime_id)
                    {
                        if updated.russian.is_none() {
                            updated.russian = existing.russian.clone();
                        }
                        *existing = updated;
                    }
                    if let Some(filter) = self.tracker_filter {
                        self.tracker_rates.retain(|r| r.status == filter);
                    }
                }
                BackendEvent::TrackerScoreUpdated { anime_id, score } => {
                    self.scores_cache.insert(anime_id, score);
                    if let Some(rate) = self
                        .tracker_rates
                        .iter_mut()
                        .find(|r| r.anime_id == anime_id)
                    {
                        rate.score = score;
                    }
                    ctx.request_repaint();
                }
                BackendEvent::TrackerScoreFailed {
                    anime_id,
                    previous_score,
                    error,
                } => {
                    self.scores_cache.insert(anime_id, previous_score);
                    if let Some(rate) = self
                        .tracker_rates
                        .iter_mut()
                        .find(|r| r.anime_id == anime_id)
                    {
                        rate.score = previous_score;
                    }
                    self.status_is_error = true;
                    self.status_message = error;
                    ctx.request_repaint();
                }
                BackendEvent::TrackerAutoWatching(outcome) => {
                    match outcome {
                        EnsureWatchingOutcome::Added(mut rate)
                        | EnsureWatchingOutcome::PromotedFromPlanned(mut rate) => {
                            self.scores_cache.insert(rate.anime_id, rate.score);
                            if let Some(ref ru) = rate.russian {
                                self.ru_title_cache.insert(rate.anime_id, ru.clone());
                            } else if let Some(cached) = self.ru_title_cache.get(&rate.anime_id) {
                                rate.russian = Some(cached.clone());
                            }

                            let matches_filter = self.tracker_filter.is_none()
                                || self.tracker_filter == Some(RateStatus::Watching);
                            if matches_filter {
                                if let Some(existing) = self
                                    .tracker_rates
                                    .iter_mut()
                                    .find(|r| r.anime_id == rate.anime_id)
                                {
                                    *existing = rate;
                                } else {
                                    self.tracker_rates.push(rate);
                                    self.tracker_rates.sort_by_key(UserAnimeRate::display_title);
                                }
                                self.request_missing_mal_ru_titles();
                            } else if self.tracker_filter == Some(RateStatus::Planned) {
                                self.tracker_rates.retain(|r| r.anime_id != rate.anime_id);
                            }
                            ctx.request_repaint();
                        }
                        EnsureWatchingOutcome::AlreadyTracked(_)
                        | EnsureWatchingOutcome::NotAuthenticated => {}
                    }
                }
                BackendEvent::TrackerSyncNotice(msg) => {
                    self.status_is_error = false;
                    self.status_message = msg;
                }
                BackendEvent::EpisodeProgressReset { info_hash, entry } => {
                    if let Some(updated) = entry
                        && self
                            .history_entry
                            .as_ref()
                            .is_some_and(|e| e.info_hash.eq_ignore_ascii_case(&info_hash))
                    {
                        self.history_entry = Some(updated);
                    }
                    self.status_is_error = false;
                    self.status_message = format!("{} (0:00)", self.texts().btn_reset_ep);
                }
                BackendEvent::SearchCompleted {
                    query,
                    results,
                    warnings,
                    source_reports,
                } => {
                    self.searching = false;
                    self.results = results;
                    self.source_reports = source_reports;
                    self.selected_result_idx = (!self.results.is_empty()).then_some(0);
                    self.activate_left_pane(Some(ctx));
                    self.status_is_error = false;
                    self.status_message = if warnings.is_empty() {
                        format!("Found {} torrents for \"{query}\"", self.results.len())
                    } else {
                        format!(
                            "Found {} torrents (warnings: {})",
                            self.results.len(),
                            warnings.join("; ")
                        )
                    };
                }
                BackendEvent::SearchFailed(err) => {
                    self.searching = false;
                    self.source_reports.clear();
                    self.status_is_error = true;
                    self.status_message = format!("Search failed: {err}");
                }
                BackendEvent::TorrentOpened {
                    torrent_title,
                    episodes,
                    history_entry,
                } => {
                    self.opening_torrent = false;
                    self.opened_title = torrent_title;
                    self.episodes = episodes;
                    self.opened_anime_id = history_entry
                        .as_ref()
                        .and_then(|h| h.anime_id)
                        .or(self.opened_anime_id);
                    self.history_entry = history_entry;
                    self.auto_next_episode_idx = None;
                    self.select_default_episode_from_history();
                    self.apply_preferred_tracks_for_selected_episode();
                    self.activate_episodes_pane(Some(ctx));
                    self.status_is_error = false;
                    self.status_message =
                        format!("Torrent opened: {} episodes", self.episodes.len());
                }
                BackendEvent::TorrentOpenFailed(err) => {
                    self.opening_torrent = false;
                    self.status_is_error = true;
                    self.status_message = err;
                }
                BackendEvent::TorrentOpenCancelled => {
                    self.opening_torrent = false;
                    self.status_is_error = false;
                    self.status_message = self.texts().btn_cancel.to_owned();
                }
                BackendEvent::StreamStarted {
                    file_name,
                    url,
                    player_name,
                } => {
                    let is_offline = player_name.contains("[OFFLINE]");
                    self.auto_next_episode_idx = None;
                    self.active_stream = Some(ActiveStreamView {
                        file_name,
                        url,
                        player_name: player_name.clone(),
                        is_offline,
                        stats: StreamStats::default(),
                        playback: None,
                        piece_map: if is_offline {
                            Vec::new()
                        } else {
                            vec![PieceBucketState::Empty; 64]
                        },
                    });
                    self.status_is_error = false;
                    self.status_message = if is_offline {
                        format!("Offline playback ({player_name})")
                    } else {
                        format!("Stream started ({player_name})")
                    };
                }
                BackendEvent::StreamTelemetry {
                    stats,
                    playback,
                    piece_map,
                } => {
                    if let Some(ref mut stream) = self.active_stream {
                        stream.stats = stats;
                        if playback.is_some() {
                            stream.playback = playback;
                        }
                        if !piece_map.is_empty() {
                            stream.piece_map = piece_map;
                        }
                    }
                }
                BackendEvent::StreamWarning(warn) => {
                    self.status_is_error = false;
                    self.status_message = format!("Warning: {warn}");
                }
                BackendEvent::StreamStopped {
                    saved_entry,
                    message,
                    player_exited,
                } => {
                    let finished_file_name = self.active_stream.as_ref().map(|s| s.file_name.clone());
                    self.active_stream = None;
                    if let Some(entry) = saved_entry {
                        self.opened_anime_id = entry.anime_id.or(self.opened_anime_id);
                        self.history_entry = Some(entry);
                    }
                    self.status_is_error = false;
                    self.status_message = message;

                    if player_exited
                        && let Some(ref file_name) = finished_file_name
                        && let Some(ref entry) = self.history_entry
                        && entry.episodes.get(file_name).is_some_and(|p| p.completed)
                        && let Some(cur_idx) = self
                            .episodes
                            .iter()
                            .position(|ep| ep.episode.name == *file_name)
                        && cur_idx + 1 < self.episodes.len()
                    {
                        let next_idx = cur_idx + 1;
                        self.selected_episode_idx = Some(next_idx);
                        self.auto_next_episode_idx = Some(next_idx);
                        self.scroll_to_selection = true;
                        self.activate_episodes_pane(Some(ctx));
                        self.apply_preferred_tracks_for_selected_episode();
                        self.status_message =
                            "Episode completed [✓] — selected next episode".to_owned();
                    }
                }
                BackendEvent::Error(err) => {
                    self.opening_torrent = false;
                    self.status_is_error = true;
                    self.status_message = err;
                }
            }
        }
    }

    fn select_default_episode_from_history(&mut self) {
        if self.episodes.is_empty() {
            self.selected_episode_idx = None;
            return;
        }

        let Some(ref entry) = self.history_entry else {
            self.selected_episode_idx = Some(0);
            return;
        };

        let last_idx = self
            .episodes
            .iter()
            .position(|ep| ep.episode.name == entry.last_file_name)
            .or_else(|| {
                self.episodes
                    .iter()
                    .position(|ep| ep.episode.file_id == entry.last_file_id)
            });

        if let Some(idx) = last_idx {
            let completed = entry
                .episodes
                .get(&self.episodes[idx].episode.name)
                .is_some_and(|p| p.completed);
            if completed && idx + 1 < self.episodes.len() {
                self.selected_episode_idx = Some(idx + 1);
            } else {
                self.selected_episode_idx = Some(idx);
            }
        } else {
            self.selected_episode_idx = Some(0);
        }
    }

    fn apply_preferred_tracks_for_selected_episode(&mut self) {
        let Some(idx) = self.selected_episode_idx else {
            self.selected_audio_file_id = None;
            self.selected_sub_file_id = None;
            return;
        };
        let Some(ep) = self.episodes.get(idx) else {
            return;
        };

        let (audio_id, sub_id) = preferred_track_ids_for_episode(
            &ep.audio_tracks,
            &ep.subtitle_tracks,
            self.history_entry.as_ref(),
            &self.config.preferred_audio_lang,
        );
        self.selected_audio_file_id = audio_id;
        self.selected_sub_file_id = sub_id;
    }

    fn trigger_search(&mut self) {
        self.trigger_search_with_anime_hint(None);
    }

    fn trigger_search_with_anime_hint(
        &mut self,
        anime_hint: Option<(u64, Option<u32>, Option<u32>)>,
    ) {
        let query = self.search_input.trim().to_owned();
        if query.is_empty() {
            return;
        }
        if anistream_core::is_magnet_uri(&query) {
            self.mode = ViewMode::Search;
            self.previous_mode = ViewMode::Search;
            self.active_pane = ActivePane::EpisodesList;
            self.searching = false;
            self.source_reports.clear();
            self.last_search_anime = anime_hint;
            self.shikimori_status = "MAGNET: DIRECT".to_owned();
            let title = anistream_core::extract_magnet_display_name(&query)
                .unwrap_or_else(|| "Magnet Torrent".to_owned());
            self.start_opening_torrent(
                title,
                query,
                anime_hint.map(|h| h.0),
                anime_hint.and_then(|h| h.1),
                anime_hint.and_then(|h| h.2),
            );
            return;
        }
        self.mode = ViewMode::Search;
        self.previous_mode = ViewMode::Search;
        self.searching = true;
        self.source_reports.clear();
        self.last_search_anime = anime_hint;
        let tracker_tag = self.config.active_tracker.short_upper();
        self.shikimori_status = if self.raw_search {
            format!("{tracker_tag}: SKIPPED (--raw)")
        } else {
            format!("{tracker_tag}: RESOLVING...")
        };
        self.status_is_error = false;
        self.status_message = format!("{} «{query}»...", self.texts().btn_search);
        let _ = self.cmd_tx.send(BackendCommand::Search {
            query,
            raw: self.raw_search,
            include_single_episodes: self.include_single_episodes,
        });
    }

    fn open_selected_search_torrent(&mut self, idx: usize) {
        let Some(item) = self.results.get(idx) else {
            return;
        };
        let Some(uri) = item.best_source_uri() else {
            self.status_is_error = true;
            self.status_message = "Missing magnet/.torrent URI".to_owned();
            return;
        };
        self.selected_result_idx = Some(idx);
        let (anime_id, total_eps, bound_season) = match self.last_search_anime {
            Some((id, total, season)) => (Some(id), total, season),
            None => (None, None, None),
        };
        self.start_opening_torrent(
            item.title.clone(),
            uri.to_owned(),
            anime_id,
            total_eps,
            bound_season,
        );
    }

    fn open_selected_history_entry(&mut self, idx: usize) {
        let Some(entry) = self.history.get(idx) else {
            return;
        };
        self.selected_history_idx = Some(idx);
        self.start_opening_torrent(
            entry.torrent_title.clone(),
            entry.magnet.clone(),
            entry.anime_id,
            entry.total_episodes,
            None,
        );
    }

    fn start_opening_torrent(
        &mut self,
        title: String,
        source_uri: String,
        anime_id: Option<u64>,
        total_episodes: Option<u32>,
        bound_season: Option<u32>,
    ) {
        self.opening_torrent = true;
        self.opened_title = title.clone();
        self.opened_anime_id = anime_id;
        self.episodes.clear();
        self.selected_episode_idx = None;
        self.selected_audio_file_id = None;
        self.selected_sub_file_id = None;
        self.manual_bind_anime_id = anime_id.map(|id| id.to_string()).unwrap_or_default();
        self.status_is_error = false;
        self.status_message = format!("{} {title}", self.texts().msg_connecting_torrent);
        let _ = self.cmd_tx.send(BackendCommand::OpenTorrent {
            title,
            source_uri,
            anime_id,
            total_episodes,
            bound_season,
        });
    }

    fn cancel_opening_torrent(&mut self, ctx: Option<&egui::Context>) {
        if !self.opening_torrent {
            return;
        }
        self.opening_torrent = false;
        self.status_is_error = false;
        self.status_message = self.texts().btn_cancel.to_owned();
        let _ = self.cmd_tx.send(BackendCommand::CancelOpenTorrent);
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }

    fn start_selected_episode(&mut self, start_at_secs: Option<f64>) {
        let Some(idx) = self.selected_episode_idx else {
            return;
        };
        let Some(ep_entry) = self.episodes.get(idx) else {
            return;
        };

        let mut extra_file_ids = Vec::new();
        let audio_label = self.selected_audio_file_id.and_then(|id| {
            extra_file_ids.push(id);
            ep_entry
                .audio_tracks
                .iter()
                .find(|t| t.file_id == id)
                .map(extract_track_signature)
        });
        let sub_label = self.selected_sub_file_id.and_then(|id| {
            extra_file_ids.push(id);
            ep_entry
                .subtitle_tracks
                .iter()
                .find(|t| t.file_id == id)
                .map(extract_track_signature)
        });

        self.auto_next_episode_idx = None;
        let _ = self.cmd_tx.send(BackendCommand::StartPlayback {
            episode: ep_entry.episode.clone(),
            extra_file_ids,
            audio_label,
            sub_label,
            start_at_secs,
            player_kind: self.player_kind,
        });
    }

    fn start_selected_library_episode(&mut self, start_at_secs: Option<f64>) {
        let Some(lib_idx) = self.selected_library_idx else {
            return;
        };
        let Some(entry) = self.library.get(lib_idx).cloned() else {
            return;
        };
        let Some(ep_idx) = self.selected_library_episode_idx else {
            return;
        };
        let Some(episode) = entry.episodes.get(ep_idx).cloned() else {
            return;
        };

        self.status_is_error = false;
        self.status_message = format!("Playing offline: {}", episode.file_name);
        let _ = self.cmd_tx.send(BackendCommand::StartOfflinePlayback {
            entry,
            episode,
            start_at_secs,
            player_kind: self.player_kind,
        });
    }

    fn enqueue_selected_episode_download(&mut self) {
        let Some(idx) = self.selected_episode_idx else {
            return;
        };
        let Some(ep_entry) = self.episodes.get(idx) else {
            return;
        };
        let audio_ids = self.selected_audio_file_id.into_iter().collect();
        let sub_ids = self.selected_sub_file_id.into_iter().collect();

        self.status_is_error = false;
        self.status_message = format!("Queueing: {}", ep_entry.episode.name);
        let _ = self.cmd_tx.send(BackendCommand::DownloadEpisodes {
            episodes: vec![DownloadEpisodeRequest {
                episode: ep_entry.episode.clone(),
                external_audio_ids: audio_ids,
                external_sub_ids: sub_ids,
            }],
        });
    }

    fn enqueue_all_episodes_download(&mut self) {
        if self.episodes.is_empty() {
            return;
        }
        let selected_ep = self
            .selected_episode_idx
            .and_then(|idx| self.episodes.get(idx));
        let audio_sig = selected_ep
            .and_then(|ep| {
                self.selected_audio_file_id
                    .and_then(|id| ep.audio_tracks.iter().find(|t| t.file_id == id))
            })
            .map(extract_track_signature);
        let sub_sig = selected_ep
            .and_then(|ep| {
                self.selected_sub_file_id
                    .and_then(|id| ep.subtitle_tracks.iter().find(|t| t.file_id == id))
            })
            .map(extract_track_signature);

        let mut requests = Vec::with_capacity(self.episodes.len());
        for ep_entry in &self.episodes {
            let mut external_audio_ids = Vec::new();
            if let Some(ref sig) = audio_sig
                && let Some(track) = match_preferred_track(&ep_entry.audio_tracks, sig)
            {
                external_audio_ids.push(track.file_id);
            }
            let mut external_sub_ids = Vec::new();
            if let Some(ref sig) = sub_sig
                && let Some(track) = match_preferred_track(&ep_entry.subtitle_tracks, sig)
            {
                external_sub_ids.push(track.file_id);
            }

            requests.push(DownloadEpisodeRequest {
                episode: ep_entry.episode.clone(),
                external_audio_ids,
                external_sub_ids,
            });
        }

        self.status_is_error = false;
        self.status_message = format!(
            "Queueing full season ({} ep.)...",
            requests.len()
        );
        let _ = self
            .cmd_tx
            .send(BackendCommand::DownloadEpisodes { episodes: requests });
    }

    fn history_progress_for_library(
        &self,
        info_hash: &str,
        file_name: &str,
    ) -> Option<&EpisodeProgress> {
        let key = normalize_hash_key(info_hash);
        self.history
            .iter()
            .find(|h| normalize_hash_key(&h.info_hash) == key)
            .and_then(|h| h.episodes.get(file_name))
    }

    fn selected_library_episode_resume_secs(&self) -> Option<f64> {
        let lib_idx = self.selected_library_idx?;
        let entry = self.library.get(lib_idx)?;
        let ep_idx = self.selected_library_episode_idx?;
        let ep = entry.episodes.get(ep_idx)?;
        let prog = self.history_progress_for_library(&entry.info_hash, &ep.file_name)?;
        if !prog.completed && prog.position_secs > 5.0 {
            Some(prog.position_secs)
        } else {
            None
        }
    }

    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| {
            i.consume_key(Modifiers::NONE, Key::F12)
                || i.consume_key(Modifiers::CTRL, Key::D)
                || i.consume_key(Modifiers::COMMAND, Key::D)
        }) {
            self.toggle_debug_mode();
            return;
        }
        if ctx.input_mut(|i| {
            i.consume_key(Modifiers::COMMAND, Key::Comma)
                || i.consume_key(Modifiers::CTRL, Key::Comma)
        }) {
            self.toggle_settings_mode();
            return;
        }

        let search_id = egui::Id::new("search_input");
        let search_focused = ctx.memory(|m| m.has_focus(search_id));
        let wants_kbd = ctx.wants_keyboard_input();
        let popup_open = egui::Popup::is_any_open(ctx);

        let focus_search_pressed = ctx.input_mut(|i| {
            i.consume_key(Modifiers::COMMAND, Key::F)
                || i.consume_key(Modifiers::CTRL, Key::F)
                || (!search_focused
                    && !matches!(self.mode, ViewMode::Settings | ViewMode::Debug)
                    && !wants_kbd
                    && !popup_open
                    && i.consume_key(Modifiers::NONE, Key::Slash))
        });
        if focus_search_pressed {
            if matches!(self.mode, ViewMode::Settings | ViewMode::Debug) {
                self.mode = ViewMode::Search;
            }
            self.active_pane = ActivePane::SearchInput;
            ctx.memory_mut(|m| m.request_focus(search_id));
            return;
        }

        if search_focused {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                self.trigger_search();
                self.activate_left_pane(Some(ctx));
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                self.activate_left_pane(Some(ctx));
            }
            return;
        }

        if matches!(self.mode, ViewMode::Settings | ViewMode::Debug)
            || self.pending_delete_target.is_some()
            || popup_open
            || ctx.wants_keyboard_input()
        {
            return;
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.opening_torrent {
                self.cancel_opening_torrent(Some(ctx));
            } else {
                self.activate_left_pane(Some(ctx));
            }
            return;
        }

        if self.episodes_pane_active()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowLeft))
        {
            self.activate_left_pane(Some(ctx));
            return;
        }

        let has_right_episodes = match self.mode {
            ViewMode::Library => self
                .selected_library_idx
                .and_then(|i| self.library.get(i))
                .is_some_and(|e| !e.episodes.is_empty()),
            _ => !self.episodes.is_empty(),
        };

        if self.left_pane_active()
            && has_right_episodes
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowRight))
        {
            self.activate_episodes_pane(Some(ctx));
            return;
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab)) && has_right_episodes {
            if self.left_pane_active() {
                self.activate_episodes_pane(Some(ctx));
            } else {
                self.activate_left_pane(Some(ctx));
            }
        }

        let move_delta: isize = ctx.input_mut(|i| {
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                1
            } else if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                -1
            } else {
                0
            }
        });

        if move_delta != 0 {
            self.scroll_to_selection = true;
            Self::surrender_widget_focus(ctx);
            if self.active_pane == ActivePane::SearchInput {
                self.activate_left_pane(None);
            }
            match self.active_pane {
                ActivePane::TorrentsList => {
                    self.selected_result_idx =
                        step_index(self.selected_result_idx, self.results.len(), move_delta);
                }
                ActivePane::HistoryList => {
                    self.selected_history_idx =
                        step_index(self.selected_history_idx, self.history.len(), move_delta);
                }
                ActivePane::LibraryList => {
                    let prev = self.selected_library_idx;
                    self.selected_library_idx =
                        step_index(self.selected_library_idx, self.library.len(), move_delta);
                    if self.selected_library_idx != prev {
                        self.selected_library_episode_idx = self
                            .selected_library_idx
                            .and_then(|i| self.library.get(i))
                            .and_then(|e| (!e.episodes.is_empty()).then_some(0));
                    }
                }
                ActivePane::EpisodesList => {
                    let prev = self.selected_episode_idx;
                    self.selected_episode_idx =
                        step_index(self.selected_episode_idx, self.episodes.len(), move_delta);
                    if self.selected_episode_idx != prev {
                        self.auto_next_episode_idx = None;
                        self.apply_preferred_tracks_for_selected_episode();
                    }
                }
                ActivePane::LibraryEpisodes => {
                    let ep_len = self
                        .selected_library_idx
                        .and_then(|i| self.library.get(i))
                        .map(|e| e.episodes.len())
                        .unwrap_or(0);
                    self.selected_library_episode_idx =
                        step_index(self.selected_library_episode_idx, ep_len, move_delta);
                }
                ActivePane::SearchInput | ActivePane::TrackerList => {}
            }
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            match self.active_pane {
                ActivePane::TorrentsList => {
                    if let Some(idx) = self.selected_result_idx {
                        self.open_selected_search_torrent(idx);
                    }
                }
                ActivePane::HistoryList => {
                    if let Some(idx) = self.selected_history_idx {
                        self.open_selected_history_entry(idx);
                    }
                }
                ActivePane::LibraryList => {
                    self.activate_episodes_pane(Some(ctx));
                }
                ActivePane::EpisodesList => {
                    let resume_secs = self.selected_episode_resume_secs();
                    self.start_selected_episode(resume_secs);
                }
                ActivePane::LibraryEpisodes => {
                    let resume_secs = self.selected_library_episode_resume_secs();
                    self.start_selected_library_episode(resume_secs);
                }
                ActivePane::SearchInput | ActivePane::TrackerList => {}
            }
        }
    }

    fn selected_episode_resume_secs(&self) -> Option<f64> {
        let idx = self.selected_episode_idx?;
        let ep = self.episodes.get(idx)?;
        resume_position_for_episode(self.history_entry.as_ref(), &ep.episode.name)
    }

    fn player_badge_label(&self) -> String {
        match self.player_kind {
            PlayerKind::Auto => match self.detected_player {
                Some(kind) => format!("AUTO: {}", kind.display_name()),
                None => "AUTO: NONE".to_owned(),
            },
            PlayerKind::Iina => "IINA".to_owned(),
            PlayerKind::Mpv => "MPV".to_owned(),
            PlayerKind::None => "HTTP ONLY".to_owned(),
        }
    }

    fn cycle_player_kind(&mut self) {
        self.player_kind = match self.player_kind {
            PlayerKind::Auto => {
                if cfg!(target_os = "macos") {
                    PlayerKind::Iina
                } else {
                    PlayerKind::Mpv
                }
            }
            PlayerKind::Iina => PlayerKind::Mpv,
            PlayerKind::Mpv => PlayerKind::None,
            PlayerKind::None => PlayerKind::Auto,
        };
        self.detected_player = detect_player(self.player_kind);
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        let palette = self.palette;
        let t = self.texts();
        let active_tracker_tab = self.config.active_tracker.short_upper();
        egui::TopBottomPanel::top("command_bar")
            .frame(module_frame(&palette))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if mode_button(ui, &palette, t.tab_search, self.mode == ViewMode::Search)
                        .clicked()
                    {
                        self.mode = ViewMode::Search;
                        self.previous_mode = ViewMode::Search;
                        self.activate_left_pane(Some(ctx));
                    }
                    if mode_button(ui, &palette, t.tab_history, self.mode == ViewMode::History)
                        .clicked()
                    {
                        self.mode = ViewMode::History;
                        self.previous_mode = ViewMode::History;
                        self.activate_left_pane(Some(ctx));
                        let _ = self.cmd_tx.send(BackendCommand::LoadHistory);
                    }
                    let library_label = if self.library.is_empty() {
                        t.tab_library.to_owned()
                    } else {
                        format!("{} [{}]", t.tab_library, self.library.len())
                    };
                    if mode_button(ui, &palette, &library_label, self.mode == ViewMode::Library)
                        .clicked()
                    {
                        self.mode = ViewMode::Library;
                        self.previous_mode = ViewMode::Library;
                        self.activate_left_pane(Some(ctx));
                        let _ = self.cmd_tx.send(BackendCommand::LoadLibrary);
                        let _ = self.cmd_tx.send(BackendCommand::LoadHistory);
                    }
                    if mode_button(
                        ui,
                        &palette,
                        active_tracker_tab,
                        self.mode == ViewMode::Tracker,
                    )
                    .clicked()
                    {
                        self.mode = ViewMode::Tracker;
                        self.previous_mode = ViewMode::Tracker;
                        self.active_pane = ActivePane::TrackerList;
                        Self::surrender_widget_focus(ctx);
                        if self.active_tracker_connected() {
                            self.tracker_loading = true;
                            let _ = self.cmd_tx.send(BackendCommand::TrackerFetchRates {
                                status: self.tracker_filter,
                            });
                        }
                    }
                    if mode_button(ui, &palette, t.tab_settings, self.mode == ViewMode::Settings)
                        .on_hover_text(t.settings_tooltip)
                        .clicked()
                    {
                        self.toggle_settings_mode();
                    }

                    let (total_warns, total_errs) = global_warn_err_counts();
                    if self.mode == ViewMode::Debug {
                        self.debug_seen_warns = total_warns;
                        self.debug_seen_errors = total_errs;
                    }
                    let unread_errs = total_errs.saturating_sub(self.debug_seen_errors);
                    let unread_warns = total_warns.saturating_sub(self.debug_seen_warns);
                    let (dbg_label, dbg_accent) = if unread_errs > 0 {
                        (format!("DEBUG [{unread_errs} ERR]"), Some(palette.accent_red))
                    } else if unread_warns > 0 {
                        (format!("DEBUG [{unread_warns} WARN]"), Some(palette.accent_amber))
                    } else {
                        ("DEBUG".to_owned(), None)
                    };
                    let dbg_active = self.mode == ViewMode::Debug;
                    let (dbg_bg, dbg_fg, dbg_border) = if dbg_active {
                        (palette.accent_amber, palette.text_on_accent, palette.accent_amber)
                    } else if let Some(accent) = dbg_accent {
                        (palette.bg_recessed, accent, accent)
                    } else {
                        (palette.bg_recessed, palette.text_primary, palette.border)
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(dbg_label).color(dbg_fg).strong())
                                .fill(dbg_bg)
                                .stroke(border_stroke(dbg_border))
                                .corner_radius(CornerRadius::ZERO)
                                .min_size(Vec2::new(66.0, 22.0)),
                        )
                        .on_hover_text("DEBUG LOG [F12 / Ctrl+D]")
                        .clicked()
                    {
                        self.toggle_debug_mode();
                    }

                    ui.separator();

                    let search_btn_width = 72.0;
                    let toggles_width = 112.0;
                    let input_width =
                        (ui.available_width() - search_btn_width - toggles_width - 20.0).max(60.0);

                    let edit = egui::TextEdit::singleline(&mut self.search_input)
                        .id(egui::Id::new("search_input"))
                        .hint_text(t.search_hint)
                        .desired_width(input_width);
                    let search_resp = ui.add(edit);
                    if search_resp.gained_focus() || search_resp.has_focus() {
                        self.active_pane = ActivePane::SearchInput;
                    }

                    let search_btn = egui::Button::new(
                        RichText::new(if self.searching { "..." } else { t.btn_search })
                            .color(palette.text_on_accent)
                            .strong(),
                    )
                    .fill(palette.accent_amber)
                    .stroke(border_stroke(palette.accent_amber))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(search_btn_width, 22.0));

                    if ui.add_enabled(!self.searching, search_btn).clicked() {
                        self.trigger_search();
                        self.activate_left_pane(Some(ctx));
                    }

                    toggle_pill(ui, &palette, "RAW", &mut self.raw_search, t.raw_tooltip);
                    toggle_pill(
                        ui,
                        &palette,
                        "+1EP",
                        &mut self.include_single_episodes,
                        t.single_ep_tooltip,
                    );
                });

                ui.add_space(3.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&self.shikimori_status)
                            .color(palette.accent_cyan)
                            .small(),
                    );
                    ui.separator();
                    let msg_color = if self.status_is_error {
                        palette.accent_red
                    } else {
                        palette.text_muted
                    };
                    ui.label(RichText::new(&self.status_message).color(msg_color).small());

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let player_color = match self.player_kind {
                            PlayerKind::None => palette.text_muted,
                            PlayerKind::Auto if self.detected_player.is_none() => {
                                palette.accent_red
                            }
                            _ => palette.accent_green,
                        };
                        let player_btn = egui::Button::new(
                            RichText::new(format!(
                                "{}: {}",
                                t.player_badge_prefix,
                                self.player_badge_label()
                            ))
                            .color(player_color)
                            .small(),
                        )
                        .fill(palette.bg_recessed)
                        .stroke(border_stroke(palette.border))
                        .corner_radius(CornerRadius::ZERO);
                        if ui
                            .add(player_btn)
                            .on_hover_text(t.player_toggle_tooltip)
                            .clicked()
                        {
                            self.cycle_player_kind();
                        }
                    });
                });

                if self.mode == ViewMode::Search && !self.source_reports.is_empty() {
                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        for src in &self.source_reports {
                            let (chip_text, chip_color, hover_text) = if let Some(ref err) = src.error {
                                let short_err = short_error_badge(err);
                                (
                                    format!("[{}: {short_err}]", src.name),
                                    palette.accent_red,
                                    format!("{} — error ({} ms):\n{err}", src.name, src.duration_ms),
                                )
                            } else if src.count > 0 {
                                (
                                    format!("[{}: {}]", src.name, src.count),
                                    palette.accent_green,
                                    format!(
                                        "{}: found {} torrents ({} ms)",
                                        src.name, src.count, src.duration_ms
                                    ),
                                )
                            } else {
                                (
                                    format!("[{}: 0]", src.name),
                                    palette.accent_amber,
                                    format!("{}: 0 torrents ({} ms)", src.name, src.duration_ms),
                                )
                            };

                            ui.add(
                                egui::Button::new(
                                    RichText::new(chip_text).color(chip_color).small().strong(),
                                )
                                .fill(palette.bg_recessed)
                                .stroke(border_stroke(chip_color))
                                .corner_radius(CornerRadius::ZERO)
                                .sense(Sense::hover()),
                            )
                            .on_hover_text(hover_text);
                        }
                    });
                }
            });
    }

    fn render_bottom_telemetry_dock(&mut self, ctx: &egui::Context) {
        let Some(ref stream) = self.active_stream else {
            return;
        };

        let t = self.texts();
        let palette = self.palette;
        let is_offline = stream.is_offline;
        let stats = stream.stats;
        let playback = stream.playback;
        let mut stop_clicked = false;
        let mut copy_clicked = false;

        egui::TopBottomPanel::bottom("telemetry_dock")
            .frame(module_frame(&palette))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if is_offline { t.dock_offline } else { t.dock_stream })
                            .color(palette.accent_amber)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(truncate_chars(basename(&stream.file_name), 56))
                            .color(palette.text_primary),
                    );
                    ui.separator();
                    ui.label(
                        RichText::new(format!("PLR:{}", stream.player_name))
                            .color(palette.accent_cyan),
                    );
                    if !is_offline {
                        ui.separator();
                        ui.label(
                            RichText::new(format!(
                                "SPD:{}/s",
                                format_bytes(stats.download_speed_bps)
                            ))
                            .color(palette.accent_green),
                        );
                        ui.separator();
                        ui.label(
                            RichText::new(format!("PEERS:{:>2}", stats.connected_peers))
                                .color(palette.text_primary),
                        );
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let stop_btn = egui::Button::new(
                            RichText::new(t.dock_stop).color(palette.accent_red).strong(),
                        )
                        .fill(palette.bg_recessed)
                        .stroke(border_stroke(palette.accent_red))
                        .corner_radius(CornerRadius::ZERO);
                        if ui.add(stop_btn).clicked() {
                            stop_clicked = true;
                        }

                        let copy_label = if is_offline {
                            t.dock_copy_path
                        } else {
                            t.dock_copy_url
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(copy_label).small())
                                    .fill(palette.bg_recessed)
                                    .stroke(border_stroke(palette.border))
                                    .corner_radius(CornerRadius::ZERO),
                            )
                            .clicked()
                        {
                            ui.ctx().copy_text(stream.url.clone());
                            copy_clicked = true;
                        }
                    });
                });

                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    let ipc_text = match playback {
                        Some(p) if p.duration_secs > 0.0 => format!(
                            "IPC: {} / {}",
                            format_duration(p.position_secs),
                            format_duration(p.duration_secs)
                        ),
                        Some(p) => format!("IPC: {}", format_duration(p.position_secs)),
                        None => t.dock_ipc_waiting.to_owned(),
                    };

                    let (pct, dl_label) = if is_offline {
                        let ratio = match playback {
                            Some(p) if p.duration_secs > 0.0 => {
                                (p.position_secs / p.duration_secs).clamp(0.0, 1.0) as f32
                            }
                            _ => 0.0,
                        };
                        (ratio, format!("{} ({:.0}%)", t.dock_local_playback, ratio * 100.0))
                    } else {
                        let pct = (stats.progress_percent() / 100.0) as f32;
                        let lbl = format!(
                            "{} / {} ({:.1}%)",
                            format_bytes(stats.downloaded_bytes),
                            format_bytes(stats.total_bytes),
                            stats.progress_percent()
                        );
                        (pct, lbl)
                    };

                    let bar_width = (ui.available_width() - 180.0).max(160.0);
                    draw_progress_bar(ui, &palette, bar_width, 16.0, pct, &dl_label);
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(ipc_text)
                            .color(palette.accent_cyan)
                            .strong(),
                    );
                });

                if !is_offline && !stream.piece_map.is_empty() {
                    ui.add_space(3.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.dock_pieces).color(palette.text_muted).small());
                        let map_width = (ui.available_width() - 6.0).max(160.0);
                        draw_piece_map(
                            ui,
                            &palette,
                            map_width,
                            14.0,
                            &stream.piece_map,
                            playback,
                        );
                    });
                }
            });

        if stop_clicked {
            let _ = self.cmd_tx.send(BackendCommand::StopPlayback);
        } else if copy_clicked {
            self.status_is_error = false;
            self.status_message = if is_offline {
                t.msg_copied_local_path.to_owned()
            } else {
                t.msg_copied_stream_url.to_owned()
            };
        }
    }

    fn render_episodes_panel(&mut self, ctx: &egui::Context) {
        if matches!(self.mode, ViewMode::Settings | ViewMode::Tracker | ViewMode::Debug) {
            return;
        }
        let palette = self.palette;
        let rect = ctx.content_rect();
        let narrow_layout = rect.width() < 720.0;
        let frame = active_module_frame(&palette, self.episodes_pane_active());

        if narrow_layout {
            egui::TopBottomPanel::bottom("episodes_panel_narrow")
                .resizable(true)
                .default_height((rect.height() * 0.44).max(200.0))
                .min_height(160.0)
                .frame(frame)
                .show(ctx, |ui| {
                    if self.mode == ViewMode::Library {
                        self.render_library_episodes_inner(ctx, ui);
                    } else {
                        self.render_torrent_episodes_inner(ctx, ui);
                    }
                });
        } else {
            egui::SidePanel::right("episodes_panel")
                .resizable(true)
                .default_width(480.0)
                .min_width(340.0)
                .frame(frame)
                .show(ctx, |ui| {
                    if self.mode == ViewMode::Library {
                        self.render_library_episodes_inner(ctx, ui);
                    } else {
                        self.render_torrent_episodes_inner(ctx, ui);
                    }
                });
        }
    }

    fn render_torrent_episodes_inner(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let palette = self.palette;
        let t = self.texts();
        let is_active = self.episodes_pane_active();
        let border_color = if is_active {
            palette.accent_amber
        } else {
            palette.border
        };

        let active_anime_id = self
            .history_entry
            .as_ref()
            .and_then(|e| e.anime_id)
            .or(self.opened_anime_id);
        let link_anime_id = active_anime_id.or_else(|| self.last_search_anime.map(|h| h.0));
        let quick_score_ctx = if self.active_tracker_connected() {
            active_anime_id.map(|aid| (aid, self.current_score_for(aid)))
        } else {
            None
        };
        let active_tracker = self.config.active_tracker;
        let mut quick_score_change: Option<(u64, u8, u8)> = None;
        let mut open_anime_page: Option<u64> = None;

        let header_clicked = ui
            .horizontal(|ui| {
                let clicked = ui
                    .add(
                        egui::Label::new(
                            RichText::new(t.hdr_episodes_tracks)
                                .color(border_color)
                                .strong(),
                        )
                        .sense(Sense::click()),
                    )
                    .clicked();
                let (open_aid, score_chg) = Self::render_episodes_header_actions(
                    ui,
                    &palette,
                    t,
                    active_tracker,
                    link_anime_id,
                    quick_score_ctx,
                    "ep_quick_score",
                );
                open_anime_page = open_aid;
                quick_score_change = score_chg;
                clicked
            })
            .inner;
        if let Some(aid) = open_anime_page {
            Self::open_anime_page_in_browser(ctx, active_tracker, aid);
        }
        if let Some((aid, new_score, previous_score)) = quick_score_change {
            self.apply_optimistic_score(aid, new_score, previous_score);
        }
        if header_clicked {
            self.activate_episodes_pane(Some(ctx));
        }
        if !self.opened_title.is_empty() {
            ui.add(
                egui::Label::new(
                    RichText::new(&self.opened_title)
                        .color(palette.text_primary)
                        .small(),
                )
                .wrap(),
            );
        }
        if let Some(ref entry) = self.history_entry {
            let mut bind_clicked = false;
            ui.horizontal(|ui| {
                if let Some(id) = entry.anime_id {
                    let ep_info = entry
                        .total_episodes
                        .map(|n| format!(" ({n}ep)"))
                        .unwrap_or_default();
                    ui.label(
                        RichText::new(format!("ID:#{id}{ep_info}"))
                            .color(palette.accent_cyan)
                            .small(),
                    );
                } else {
                    ui.label(RichText::new("ANIME ID:").color(palette.text_muted).small());
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.manual_bind_anime_id)
                        .desired_width(68.0)
                        .hint_text("52991"),
                );
                if ui
                    .add(
                        egui::Button::new(RichText::new(t.btn_bind).small())
                            .fill(palette.bg_recessed)
                            .stroke(border_stroke(palette.border))
                            .corner_radius(CornerRadius::ZERO),
                    )
                    .clicked()
                {
                    bind_clicked = true;
                }
            });
            if bind_clicked {
                if let Ok(anime_id) = self.manual_bind_anime_id.trim().parse::<u64>() {
                    let known_total = entry.total_episodes.or_else(|| {
                        self.tracker_rates
                            .iter()
                            .find(|r| r.anime_id == anime_id && r.total_episodes > 0)
                            .map(|r| r.total_episodes)
                    });
                    self.opened_anime_id = Some(anime_id);
                    let _ = self.cmd_tx.send(BackendCommand::BindTorrentAnime {
                        info_hash: entry.info_hash.clone(),
                        anime_id,
                        total_episodes: known_total,
                    });
                } else {
                    self.status_is_error = true;
                    self.status_message = t.msg_invalid_anime_id.to_owned();
                }
            }
        }
        draw_hline(ui, palette.border);

        if self.opening_torrent {
            let mut cancel_clicked = false;
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(16.0);
                    ui.label(RichText::new(t.empty_loading_meta).color(palette.accent_amber));
                    ui.add_space(8.0);
                    let cancel_btn = egui::Button::new(
                        RichText::new(t.btn_cancel)
                            .color(palette.accent_red)
                            .strong(),
                    )
                    .fill(palette.bg_panel)
                    .stroke(border_stroke(palette.accent_red))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(96.0, 26.0));
                    if ui.add(cancel_btn).clicked() {
                        cancel_clicked = true;
                    }
                });
            });
            if cancel_clicked {
                self.cancel_opening_torrent(Some(ctx));
            }
            return;
        }

        if self.episodes.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(t.empty_select_torrent).color(palette.text_muted));
            });
            return;
        }

        let mut start_action: Option<Option<f64>> = None;
        let mut download_ep_clicked = false;
        let mut download_all_clicked = false;
        let mut reset_ep_clicked = false;

        let resume_secs = self.selected_episode_resume_secs();
        let mut next_audio_id = self.selected_audio_file_id;
        let mut next_sub_id = self.selected_sub_file_id;

        egui::TopBottomPanel::bottom("episode_controls_footer")
            .frame(
                egui::Frame::new()
                    .fill(palette.bg_recessed)
                    .stroke(border_stroke(palette.border))
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(egui::Margin::same(6)),
            )
            .show_inside(ui, |ui| {
                if let Some(ep_idx) = self.selected_episode_idx
                    && let Some(ep_entry) = self.episodes.get(ep_idx)
                {
                    let pref_audio = self
                        .history_entry
                        .as_ref()
                        .and_then(|e| e.preferred_audio_label.as_deref());
                    let pref_sub = self
                        .history_entry
                        .as_ref()
                        .and_then(|e| e.preferred_sub_label.as_deref());

                    render_track_selector(
                        ui,
                        &palette,
                        t.audio_label,
                        "audio_combo",
                        t.builtin_audio_only,
                        &ep_entry.audio_tracks,
                        pref_audio,
                        &mut next_audio_id,
                    );
                    render_track_selector(
                        ui,
                        &palette,
                        t.subs_label,
                        "subs_combo",
                        t.no_external_subs,
                        &ep_entry.subtitle_tracks,
                        pref_sub,
                        &mut next_sub_id,
                    );

                    ui.add_space(4.0);

                    let is_auto_next = self.auto_next_episode_idx == Some(ep_idx);
                    ui.horizontal_wrapped(|ui| {
                        if let Some(secs) = resume_secs {
                            let resume_btn = egui::Button::new(
                                RichText::new(format!("{} {}", t.btn_resume, format_duration(secs)))
                                    .color(palette.text_on_accent)
                                    .strong(),
                            )
                            .fill(palette.accent_amber)
                            .stroke(border_stroke(palette.accent_amber))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(130.0, 26.0));
                            if ui.add(resume_btn).clicked() {
                                start_action = Some(Some(secs));
                            }

                            let zero_btn = egui::Button::new(
                                RichText::new(t.btn_from_zero).color(palette.text_primary),
                            )
                            .fill(palette.bg_panel)
                            .stroke(border_stroke(palette.border_active))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(82.0, 26.0));
                            if ui.add(zero_btn).clicked() {
                                start_action = Some(None);
                            }
                        } else if is_auto_next {
                            let ep_tag = format_short_ep_tag(&ep_entry.episode);
                            let next_btn = egui::Button::new(
                                RichText::new(format!("{} [{ep_tag}]", t.btn_play_next))
                                    .color(palette.text_on_accent)
                                    .strong(),
                            )
                            .fill(palette.accent_amber)
                            .stroke(border_stroke(palette.accent_amber))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(150.0, 26.0));
                            if ui.add(next_btn).clicked() {
                                start_action = Some(None);
                            }
                        } else {
                            let play_btn = egui::Button::new(
                                RichText::new(t.btn_play)
                                    .color(palette.text_on_accent)
                                    .strong(),
                            )
                            .fill(palette.accent_green)
                            .stroke(border_stroke(palette.accent_green))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(100.0, 26.0));
                            if ui.add(play_btn).clicked() {
                                start_action = Some(None);
                            }
                        }

                        let dl_ep_btn = egui::Button::new(
                            RichText::new(t.btn_download_ep)
                                .color(palette.accent_cyan)
                                .strong(),
                        )
                        .fill(palette.bg_panel)
                        .stroke(border_stroke(palette.accent_cyan))
                        .corner_radius(CornerRadius::ZERO)
                        .min_size(Vec2::new(108.0, 26.0));
                        if ui
                            .add(dl_ep_btn)
                            .on_hover_text(t.btn_download_ep_tip)
                            .clicked()
                        {
                            download_ep_clicked = true;
                        }

                        let dl_all_btn = egui::Button::new(
                            RichText::new(t.btn_download_all)
                                .color(palette.accent_amber)
                                .strong(),
                        )
                        .fill(palette.bg_panel)
                        .stroke(border_stroke(palette.accent_amber))
                        .corner_radius(CornerRadius::ZERO)
                        .min_size(Vec2::new(114.0, 26.0));
                        if ui
                            .add(dl_all_btn)
                            .on_hover_text(t.btn_download_all_tip)
                            .clicked()
                        {
                            download_all_clicked = true;
                        }

                        let has_ep_progress = self
                            .history_entry
                            .as_ref()
                            .and_then(|e| e.episodes.get(&ep_entry.episode.name))
                            .is_some_and(|p| p.completed || p.position_secs > 0.0);
                        if has_ep_progress {
                            let reset_btn = egui::Button::new(
                                RichText::new(t.btn_reset_ep)
                                    .color(palette.accent_red)
                                    .small()
                                    .strong(),
                            )
                            .fill(palette.bg_panel)
                            .stroke(border_stroke(palette.accent_red))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(82.0, 26.0));
                            if ui.add(reset_btn).clicked() {
                                reset_ep_clicked = true;
                            }
                        }
                    });
                }
            });

        self.selected_audio_file_id = next_audio_id;
        self.selected_sub_file_id = next_sub_id;

        let mut clicked_ep: Option<usize> = None;
        let mut double_clicked_ep: Option<usize> = None;

        egui::ScrollArea::vertical()
            .id_salt("episodes_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (idx, ep_entry) in self.episodes.iter().enumerate() {
                    let is_selected = self.selected_episode_idx == Some(idx);
                    let ep = &ep_entry.episode;
                    let progress = self
                        .history_entry
                        .as_ref()
                        .and_then(|e| e.episodes.get(&ep.name));

                    let row_resp =
                        draw_episode_row(ui, &palette, idx, ep, progress, is_selected);
                    if is_selected && self.scroll_to_selection {
                        row_resp.scroll_to_me(Some(egui::Align::Center));
                    }
                    if row_resp.clicked() {
                        clicked_ep = Some(idx);
                    }
                    if row_resp.double_clicked() {
                        double_clicked_ep = Some(idx);
                    }
                }
            });

        if clicked_ep.is_some() || double_clicked_ep.is_some() {
            self.activate_episodes_pane(Some(ctx));
        }

        if let Some(idx) = clicked_ep
            && self.selected_episode_idx != Some(idx)
        {
            self.selected_episode_idx = Some(idx);
            self.auto_next_episode_idx = None;
            self.apply_preferred_tracks_for_selected_episode();
        }

        if let Some(idx) = double_clicked_ep {
            self.selected_episode_idx = Some(idx);
            self.apply_preferred_tracks_for_selected_episode();
            let resume = self.selected_episode_resume_secs();
            self.start_selected_episode(resume);
        } else if let Some(start_at) = start_action {
            self.start_selected_episode(start_at);
        } else if download_ep_clicked {
            self.enqueue_selected_episode_download();
        } else if download_all_clicked {
            self.enqueue_all_episodes_download();
        } else if reset_ep_clicked
            && let Some(idx) = self.selected_episode_idx
            && let Some(ep_entry) = self.episodes.get(idx)
            && let Some(ref entry) = self.history_entry
        {
            let _ = self.cmd_tx.send(BackendCommand::ResetEpisodeProgress {
                info_hash: entry.info_hash.clone(),
                file_id: ep_entry.episode.file_id,
                file_name: ep_entry.episode.name.clone(),
            });
        }
    }

    fn render_library_episodes_inner(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let palette = self.palette;
        let t = self.texts();
        let border_color = if self.episodes_pane_active() {
            palette.accent_amber
        } else {
            palette.border
        };

        let selected_entry = self
            .selected_library_idx
            .and_then(|i| self.library.get(i))
            .cloned();

        let active_anime_id = selected_entry
            .as_ref()
            .and_then(|e| e.anime_id)
            .or_else(|| self.history_entry.as_ref().and_then(|h| h.anime_id))
            .or(self.opened_anime_id);
        let quick_score_ctx = if self.active_tracker_connected() {
            active_anime_id.map(|aid| (aid, self.current_score_for(aid)))
        } else {
            None
        };
        let active_tracker = self.config.active_tracker;
        let mut quick_score_change: Option<(u64, u8, u8)> = None;
        let mut open_anime_page: Option<u64> = None;

        let header_clicked = ui
            .horizontal(|ui| {
                let lbl = ui.add(
                    egui::Label::new(
                        RichText::new(t.hdr_offline_episodes)
                            .color(border_color)
                            .strong(),
                    )
                    .sense(Sense::click()),
                );
                if active_anime_id.is_some() || quick_score_ctx.is_some() {
                    let (open_aid, score_chg) = Self::render_episodes_header_actions(
                        ui,
                        &palette,
                        t,
                        active_tracker,
                        active_anime_id,
                        quick_score_ctx,
                        "lib_quick_score",
                    );
                    open_anime_page = open_aid;
                    quick_score_change = score_chg;
                } else if let Some(ref entry) = selected_entry {
                    ui.label(
                        RichText::new(truncate_chars(&entry.title, 34))
                            .color(palette.text_muted)
                            .small(),
                    );
                }
                lbl.clicked()
            })
            .inner;
        if let Some(aid) = open_anime_page {
            Self::open_anime_page_in_browser(ctx, active_tracker, aid);
        }
        if let Some((aid, new_score, previous_score)) = quick_score_change {
            self.apply_optimistic_score(aid, new_score, previous_score);
        }
        if header_clicked {
            self.activate_episodes_pane(Some(ctx));
        }
        if let Some(ref entry) = self.history_entry {
            let mut bind_clicked = false;
            ui.horizontal(|ui| {
                if let Some(id) = entry.anime_id {
                    let ep_info = entry
                        .total_episodes
                        .map(|n| format!(" ({n}ep)"))
                        .unwrap_or_default();
                    ui.label(
                        RichText::new(format!("ID:#{id}{ep_info}"))
                            .color(palette.accent_cyan)
                            .small(),
                    );
                } else {
                    ui.label(RichText::new("ANIME ID:").color(palette.text_muted).small());
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.manual_bind_anime_id)
                        .desired_width(68.0)
                        .hint_text("52991"),
                );
                if ui
                    .add(
                        egui::Button::new(RichText::new(t.btn_bind).small())
                            .fill(palette.bg_recessed)
                            .stroke(border_stroke(palette.border))
                            .corner_radius(CornerRadius::ZERO),
                    )
                    .clicked()
                {
                    bind_clicked = true;
                }
            });
            if bind_clicked {
                if let Ok(anime_id) = self.manual_bind_anime_id.trim().parse::<u64>() {
                    let known_total = entry.total_episodes.or_else(|| {
                        self.tracker_rates
                            .iter()
                            .find(|r| r.anime_id == anime_id && r.total_episodes > 0)
                            .map(|r| r.total_episodes)
                    });
                    self.opened_anime_id = Some(anime_id);
                    let _ = self.cmd_tx.send(BackendCommand::BindTorrentAnime {
                        info_hash: entry.info_hash.clone(),
                        anime_id,
                        total_episodes: known_total,
                    });
                } else {
                    self.status_is_error = true;
                    self.status_message = t.msg_invalid_anime_id.to_owned();
                }
            }
        }
        draw_hline(ui, palette.border);

        let Some(entry) = selected_entry else {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(t.empty_select_library).color(palette.text_muted));
            });
            return;
        };

        if entry.episodes.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(t.empty_no_episodes_in_entry).color(palette.text_muted));
            });
            return;
        }

        let mut start_offline_action: Option<Option<f64>> = None;
        let mut request_delete_ep: Option<LibraryEpisode> = None;
        let mut reset_lib_ep: Option<LibraryEpisode> = None;

        egui::TopBottomPanel::bottom("library_episode_controls_footer")
            .frame(
                egui::Frame::new()
                    .fill(palette.bg_recessed)
                    .stroke(border_stroke(palette.border))
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(egui::Margin::same(6)),
            )
            .show_inside(ui, |ui| {
                if let Some(ep_idx) = self.selected_library_episode_idx
                    && let Some(ep) = entry.episodes.get(ep_idx).cloned()
                {
                    let ready = ep.is_downloaded || ep.local_path.exists();
                    ui.label(
                        RichText::new(format!(
                            "{} • {} {} AUD / {} SUB",
                            truncate_chars(&ep.local_path.to_string_lossy(), 44),
                            if ready {
                                t.offline_ready_badge
                            } else {
                                t.offline_dl_badge
                            },
                            ep.external_audio_paths.len(),
                            ep.external_sub_paths.len(),
                        ))
                        .color(palette.text_muted)
                        .small(),
                    );
                    ui.add_space(4.0);

                    let resume_secs = self.selected_library_episode_resume_secs();
                    ui.horizontal_wrapped(|ui| {
                        if let Some(secs) = resume_secs {
                            let resume_btn = egui::Button::new(
                                RichText::new(format!(
                                    "{} {}",
                                    t.btn_resume,
                                    format_duration(secs)
                                ))
                                .color(palette.text_on_accent)
                                .strong(),
                            )
                            .fill(palette.accent_amber)
                            .stroke(border_stroke(palette.accent_amber))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(150.0, 26.0));
                            if ui.add_enabled(ready, resume_btn).clicked() {
                                start_offline_action = Some(Some(secs));
                            }

                            let zero_btn = egui::Button::new(
                                RichText::new(t.btn_from_zero).color(palette.text_primary),
                            )
                            .fill(palette.bg_panel)
                            .stroke(border_stroke(palette.border_active))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(82.0, 26.0));
                            if ui.add_enabled(ready, zero_btn).clicked() {
                                start_offline_action = Some(None);
                            }
                        } else {
                            let play_btn = egui::Button::new(
                                RichText::new(t.btn_play)
                                    .color(palette.text_on_accent)
                                    .strong(),
                            )
                            .fill(palette.accent_green)
                            .stroke(border_stroke(palette.accent_green))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(130.0, 26.0));
                            if ui.add_enabled(ready, play_btn).clicked() {
                                start_offline_action = Some(None);
                            }
                        }

                        let del_ep_btn = egui::Button::new(
                            RichText::new(t.btn_delete)
                                .color(palette.accent_red)
                                .strong(),
                        )
                        .fill(palette.bg_panel)
                        .stroke(border_stroke(palette.accent_red))
                        .corner_radius(CornerRadius::ZERO)
                        .min_size(Vec2::new(96.0, 26.0));
                        if ui.add(del_ep_btn).clicked() {
                            request_delete_ep = Some(ep.clone());
                        }

                        let has_lib_progress = self
                            .history_progress_for_library(&entry.info_hash, &ep.file_name)
                            .is_some_and(|p| p.completed || p.position_secs > 0.0);
                        if has_lib_progress {
                            let reset_btn = egui::Button::new(
                                RichText::new(t.btn_reset_ep)
                                    .color(palette.accent_amber)
                                    .small()
                                    .strong(),
                            )
                            .fill(palette.bg_panel)
                            .stroke(border_stroke(palette.accent_amber))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(82.0, 26.0));
                            if ui.add(reset_btn).clicked() {
                                reset_lib_ep = Some(ep);
                            }
                        }
                    });
                }
            });

        let mut clicked_ep: Option<usize> = None;
        let mut double_clicked_ep: Option<usize> = None;

        egui::ScrollArea::vertical()
            .id_salt("library_episodes_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (idx, ep) in entry.episodes.iter().enumerate() {
                    let is_selected = self.selected_library_episode_idx == Some(idx);
                    let watch_prog =
                        self.history_progress_for_library(&entry.info_hash, &ep.file_name);
                    let row_resp =
                        draw_library_episode_row(ui, &palette, idx, ep, watch_prog, is_selected);
                    if is_selected && self.scroll_to_selection {
                        row_resp.scroll_to_me(Some(egui::Align::Center));
                    }
                    if row_resp.clicked() {
                        clicked_ep = Some(idx);
                    }
                    if row_resp.double_clicked() {
                        double_clicked_ep = Some(idx);
                    }
                }
            });

        if clicked_ep.is_some() || double_clicked_ep.is_some() {
            self.activate_episodes_pane(Some(ctx));
        }

        if let Some(idx) = clicked_ep {
            self.selected_library_episode_idx = Some(idx);
        }

        if let Some(idx) = double_clicked_ep {
            self.selected_library_episode_idx = Some(idx);
            let resume = self.selected_library_episode_resume_secs();
            self.start_selected_library_episode(resume);
        } else if let Some(start_at) = start_offline_action {
            self.start_selected_library_episode(start_at);
        } else if let Some(ep) = request_delete_ep {
            self.pending_delete_target = Some(PendingDeleteTarget::Episode {
                info_hash: entry.info_hash,
                file_id: ep.file_id,
                file_name: ep.file_name,
                delete_files: true,
            });
        } else if let Some(ep) = reset_lib_ep {
            let _ = self.cmd_tx.send(BackendCommand::ResetEpisodeProgress {
                info_hash: entry.info_hash,
                file_id: ep.file_id,
                file_name: ep.file_name,
            });
        }
    }

    fn render_main_list_panel(&mut self, ctx: &egui::Context) {
        let palette = self.palette;
        let is_left_active = self.left_pane_active();
        let frame = if matches!(self.mode, ViewMode::Settings | ViewMode::Debug) {
            module_frame(&palette)
        } else {
            active_module_frame(&palette, is_left_active)
        };

        egui::CentralPanel::default()
            .frame(frame)
            .show(ctx, |ui| {
                self.render_central_background_art(ctx, ui);
                let active_color = if is_left_active {
                    palette.accent_amber
                } else {
                    palette.border_active
                };

                if !matches!(self.mode, ViewMode::Settings | ViewMode::Debug)
                    && ui.rect_contains_pointer(ui.max_rect())
                    && ui.input(|i| i.pointer.primary_clicked())
                {
                    self.activate_left_pane(Some(ctx));
                }

                match self.mode {
                    ViewMode::Search => {
                        let t = self.texts();
                        let header_clicked = ui
                            .horizontal(|ui| {
                                let lbl = ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{} [{}]",
                                            t.hdr_torrents,
                                            self.results.len()
                                        ))
                                        .color(active_color)
                                        .strong(),
                                    )
                                    .sense(Sense::click()),
                                );
                                if self.searching {
                                    ui.label(
                                        RichText::new(format!(" {}", t.btn_loading))
                                            .color(palette.accent_amber)
                                            .small(),
                                    );
                                }
                                lbl.clicked()
                            })
                            .inner;
                        if header_clicked {
                            self.activate_left_pane(Some(ctx));
                        }
                        draw_hline(ui, palette.border);

                        if self.results.is_empty() {
                            ui.centered_and_justified(|ui| {
                                let hint = if self.searching {
                                    t.empty_searching
                                } else {
                                    t.empty_enter_query
                                };
                                ui.label(RichText::new(hint).color(palette.text_muted));
                            });
                            return;
                        }

                        draw_torrents_header(ui, &palette, t);
                        draw_hline(ui, palette.border);

                        let mut clicked_idx = None;
                        egui::ScrollArea::vertical()
                            .id_salt("torrents_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for (idx, item) in self.results.iter().enumerate() {
                                    let selected = self.selected_result_idx == Some(idx);
                                    let resp = draw_torrent_row(ui, &palette, idx, item, selected);
                                    if selected && self.scroll_to_selection {
                                        resp.scroll_to_me(Some(egui::Align::Center));
                                    }
                                    if resp.clicked() {
                                        clicked_idx = Some(idx);
                                    }
                                }
                            });

                        if let Some(idx) = clicked_idx {
                            self.activate_left_pane(Some(ctx));
                            self.open_selected_search_torrent(idx);
                        }
                    }
                    ViewMode::History => {
                        let t = self.texts();
                        let header_clicked = ui
                            .horizontal(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{} [{}]",
                                            t.hdr_history,
                                            self.history.len()
                                        ))
                                        .color(active_color)
                                        .strong(),
                                    )
                                    .sense(Sense::click()),
                                )
                                .clicked()
                            })
                            .inner;
                        if header_clicked {
                            self.activate_left_pane(Some(ctx));
                        }
                        draw_hline(ui, palette.border);

                        if self.history.is_empty() {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    RichText::new(t.empty_history).color(palette.text_muted),
                                );
                            });
                            return;
                        }

                        let active_tracker = self.config.active_tracker;
                        let open_hint = Self::open_tracker_hint(t, active_tracker);
                        let mut clicked_idx = None;
                        let mut open_anime_page: Option<u64> = None;
                        egui::ScrollArea::vertical()
                            .id_salt("history_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for (idx, entry) in self.history.iter().enumerate() {
                                    let selected = self.selected_history_idx == Some(idx);
                                    let out = draw_history_row(
                                        ui, &palette, idx, entry, selected, open_hint,
                                    );
                                    if selected && self.scroll_to_selection {
                                        out.row_response.scroll_to_me(Some(egui::Align::Center));
                                    }
                                    if let Some(aid) = out.open_anime_id {
                                        open_anime_page = Some(aid);
                                    } else if out.row_response.clicked() {
                                        clicked_idx = Some(idx);
                                    }
                                }
                            });

                        if let Some(aid) = open_anime_page {
                            Self::open_anime_page_in_browser(ctx, active_tracker, aid);
                        }
                        if let Some(idx) = clicked_idx {
                            self.activate_left_pane(Some(ctx));
                            self.open_selected_history_entry(idx);
                        }
                    }
                    ViewMode::Library => {
                        let t = self.texts();
                        let total_disk_bytes: u64 =
                            self.library.iter().map(LibraryEntry::total_bytes).sum();
                        let header_clicked = ui
                            .horizontal(|ui| {
                                let lbl = ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{} [{}]",
                                            t.hdr_library,
                                            self.library.len()
                                        ))
                                        .color(active_color)
                                        .strong(),
                                    )
                                    .sense(Sense::click()),
                                );
                                if total_disk_bytes > 0 {
                                    ui.label(
                                        RichText::new(format!(
                                            "TOTAL: {}",
                                            format_bytes(total_disk_bytes)
                                        ))
                                        .color(palette.text_muted)
                                        .small(),
                                    );
                                }
                                lbl.clicked()
                            })
                            .inner;
                        if header_clicked {
                            self.activate_left_pane(Some(ctx));
                        }
                        draw_hline(ui, palette.border);

                        if self.library.is_empty() {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    RichText::new(t.empty_library).color(palette.text_muted),
                                );
                            });
                            return;
                        }

                        let active_tracker = self.config.active_tracker;
                        let open_hint = Self::open_tracker_hint(t, active_tracker);
                        let mut clicked_idx = None;
                        let mut open_anime_page: Option<u64> = None;
                        let mut toggle_pause: Option<(usize, String, bool)> = None;
                        let mut request_delete: Option<(String, String)> = None;

                        egui::ScrollArea::vertical()
                            .id_salt("library_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for (idx, entry) in self.library.iter().enumerate() {
                                    let selected = self.selected_library_idx == Some(idx);
                                    let live = self
                                        .library_live
                                        .get(&normalize_hash_key(&entry.info_hash));
                                    let out = draw_library_entry_row(
                                        ui, &palette, idx, entry, live, selected, open_hint,
                                    );
                                    if selected && self.scroll_to_selection {
                                        out.row_response.scroll_to_me(Some(egui::Align::Center));
                                    }
                                    if let Some(aid) = out.open_anime_id {
                                        open_anime_page = Some(aid);
                                    } else if out.row_response.clicked() {
                                        clicked_idx = Some(idx);
                                    }
                                    if let Some(pause_target) = out.pause_resume {
                                        toggle_pause =
                                            Some((idx, entry.info_hash.clone(), pause_target));
                                    }
                                    if out.delete_clicked {
                                        request_delete =
                                            Some((entry.info_hash.clone(), entry.title.clone()));
                                    }
                                    ui.add_space(3.0);
                                }
                            });

                        if let Some(aid) = open_anime_page {
                            Self::open_anime_page_in_browser(ctx, active_tracker, aid);
                        }
                        if clicked_idx.is_some() || toggle_pause.is_some() {
                            self.activate_left_pane(Some(ctx));
                        }
                        if let Some(idx) = clicked_idx
                            && self.selected_library_idx != Some(idx)
                        {
                            self.selected_library_idx = Some(idx);
                            self.selected_library_episode_idx = self
                                .library
                                .get(idx)
                                .and_then(|e| (!e.episodes.is_empty()).then_some(0));
                        }
                        if let Some((idx, hash, pause_now)) = toggle_pause {
                            if let Some(entry) = self.library.get_mut(idx) {
                                entry.paused = pause_now;
                            }
                            let norm_key = normalize_hash_key(&hash);
                            let live_entry = self.library_live.entry(norm_key).or_default();
                            live_entry.info_hash = hash.clone();
                            live_entry.state_label = if pause_now {
                                "PAUSED".to_owned()
                            } else {
                                "DOWNLOADING".to_owned()
                            };
                            if pause_now {
                                live_entry.download_mbps = 0.0;
                                live_entry.peers = 0;
                            }

                            if pause_now {
                                let _ = self
                                    .cmd_tx
                                    .send(BackendCommand::PauseDownload { info_hash: hash });
                            } else {
                                let _ = self
                                    .cmd_tx
                                    .send(BackendCommand::ResumeDownload { info_hash: hash });
                            }
                        }
                        if let Some((info_hash, title)) = request_delete {
                            self.pending_delete_target = Some(PendingDeleteTarget::Entry {
                                info_hash,
                                title,
                                delete_files: true,
                            });
                        }
                    }
                    ViewMode::Tracker => {
                        self.render_tracker_body(ctx, ui);
                    }
                    ViewMode::Settings => {
                        self.render_settings_body(ctx, ui);
                    }
                    ViewMode::Debug => {
                        self.render_debug_body(ctx, ui);
                    }
                }
            });
    }

    fn render_tracker_body(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let palette = self.palette;
        let t = self.texts();
        let active_provider = self.config.active_tracker;
        let active_tokens = self.tokens_for_provider(active_provider);
        let is_connected = active_tokens.is_some();
        let nick_badge = active_tokens
            .and_then(|tok| tok.nickname.as_deref())
            .map(|n| format!(" [{n}]"))
            .unwrap_or_else(|| format!(" [{}]", t.badge_not_connected));

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "// {} {}{nick_badge}",
                    active_provider.short_upper(),
                    t.hdr_list_suffix
                ))
                .color(palette.accent_amber)
                .strong(),
            );

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if is_connected {
                    let refresh_btn = egui::Button::new(
                        RichText::new(if self.tracker_loading {
                            t.btn_loading
                        } else {
                            t.btn_refresh
                        })
                        .small(),
                    )
                    .fill(palette.bg_recessed)
                    .stroke(border_stroke(palette.border))
                    .corner_radius(CornerRadius::ZERO);
                    if ui.add_enabled(!self.tracker_loading, refresh_btn).clicked() {
                        self.tracker_loading = true;
                        let _ = self.cmd_tx.send(BackendCommand::TrackerFetchRates {
                            status: self.tracker_filter,
                        });
                    }
                }
            });
        });
        draw_hline(ui, palette.border);
        ui.add_space(4.0);

        let mut filter_changed_to: Option<Option<RateStatus>> = None;
        ui.horizontal_wrapped(|ui| {
            for (filter_val, label) in [
                (Some(RateStatus::Watching), t.status_watching),
                (Some(RateStatus::Planned), t.status_planned),
                (Some(RateStatus::Completed), t.status_completed),
                (Some(RateStatus::OnHold), t.status_on_hold),
                (Some(RateStatus::Dropped), t.status_dropped),
                (None, t.status_all),
            ] {
                let active = self.tracker_filter == filter_val;
                if option_pill(ui, &palette, label, active).clicked() && !active {
                    filter_changed_to = Some(filter_val);
                }
            }
        });
        if let Some(next_filter) = filter_changed_to {
            self.tracker_filter = next_filter;
            if is_connected {
                self.tracker_loading = true;
                let _ = self.cmd_tx.send(BackendCommand::TrackerFetchRates {
                    status: self.tracker_filter,
                });
            }
        }

        draw_hline(ui, palette.border);

        if !is_connected {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "[ {}: {} ]",
                            active_provider.short_upper(),
                            t.tracker_not_connected_banner
                        ))
                        .color(palette.accent_amber)
                        .strong(),
                    );
                    ui.add_space(6.0);
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(t.btn_open_tracker_settings)
                                    .color(palette.text_on_accent)
                                    .strong(),
                            )
                            .fill(palette.accent_cyan)
                            .stroke(border_stroke(palette.accent_cyan))
                            .corner_radius(CornerRadius::ZERO),
                        )
                        .clicked()
                    {
                        self.toggle_settings_mode();
                    }
                });
            });
            return;
        }

        if self.tracker_loading && self.tracker_rates.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(t.empty_tracker_loading).color(palette.accent_amber));
            });
            return;
        }

        if self.tracker_rates.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(t.empty_tracker_list).color(palette.text_muted));
            });
            return;
        }

        const TRACKER_HEADER_H: f32 = 22.0;
        const TRACKER_ROW_H: f32 = 28.0;
        const TRACKER_COL_ACTION_W: f32 = 120.0;
        const TRACKER_COL_STATUS_W: f32 = 128.0;
        const TRACKER_COL_STEPPER_W: f32 = 118.0;
        const TRACKER_COL_SCORE_W: f32 = 68.0;
        const TRACKER_COL_EPS_W: f32 = 80.0;

        let hdr_font = egui::FontId::new(11.5, egui::FontFamily::Monospace);
        let sb_pad = ui.style().spacing.scroll.bar_width + ui.style().spacing.scroll.bar_inner_margin;
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), TRACKER_HEADER_H),
            Layout::right_to_left(Align::Center),
            |ui| {
                let hdr_rect = ui.max_rect();
                ui.add_space(6.0 + sb_pad);
                let gap = ui.spacing().item_spacing.x;
                let actions_w =
                    TRACKER_COL_ACTION_W + TRACKER_COL_STATUS_W + TRACKER_COL_STEPPER_W + gap * 2.0;
                ui.allocate_ui_with_layout(
                    Vec2::new(actions_w, TRACKER_HEADER_H),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new(t.col_status_actions.trim_start())
                                .font(hdr_font.clone())
                                .color(palette.text_muted),
                        );
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(TRACKER_COL_SCORE_W, TRACKER_HEADER_H),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new(t.col_scr)
                                .font(hdr_font.clone())
                                .color(palette.text_muted),
                        );
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(TRACKER_COL_EPS_W, TRACKER_HEADER_H),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new(t.col_ep)
                                .font(hdr_font.clone())
                                .color(palette.text_muted),
                        );
                    },
                );
                let title_w = ui.available_width().max(40.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(title_w, TRACKER_HEADER_H),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(t.col_title)
                                .font(hdr_font.clone())
                                .color(palette.text_muted),
                        );
                    },
                );
                ui.painter().hline(
                    hdr_rect.x_range(),
                    hdr_rect.bottom(),
                    border_stroke(palette.border),
                );
            },
        );

        let active_tracker = self.config.active_tracker;
        let open_hint = Self::open_tracker_hint(t, active_tracker);
        let mut inc_ep: Option<(u64, u32, Option<u32>)> = None;
        let mut set_status: Option<(u64, RateStatus, u32, Option<u32>)> = None;
        let mut set_score: Option<(u64, u8, u8)> = None;
        let mut find_torrent_idx: Option<usize> = None;
        let mut open_anime_id: Option<u64> = None;

        egui::ScrollArea::vertical()
            .id_salt("tracker_rates_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for (idx, rate) in self.tracker_rates.iter().enumerate() {
                    let total_str = if rate.total_episodes > 0 {
                        format!("{:>2}", rate.total_episodes)
                    } else {
                        " ?".to_owned()
                    };
                    let ep_str = format!("{:>2}/{total_str}", rate.episodes);

                    let row_fill = row_bg(&palette, idx, false, false);
                    let full_title = match self.config.language {
                        AppLanguage::Ru => rate
                            .russian
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                self.ru_title_cache
                                    .get(&rate.anime_id)
                                    .map(String::as_str)
                            })
                            .map(str::to_owned)
                            .unwrap_or_else(|| rate.name.clone()),
                        AppLanguage::En => rate.localized_title(AppLanguage::En),
                    };
                    let hover_title = if !rate.name.trim().is_empty()
                        && !full_title.eq_ignore_ascii_case(rate.name.trim())
                    {
                        format!("{full_title}\n{}", rate.name)
                    } else {
                        full_title.clone()
                    };

                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width(), TRACKER_ROW_H),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            let row_rect = ui.max_rect();
                            ui.painter().rect_filled(row_rect, CornerRadius::ZERO, row_fill);
                            ui.add_space(6.0);

                            // 1. Action button (rightmost column)
                            let find_btn = egui::Button::new(
                                RichText::new(t.btn_find_torrent)
                                    .color(palette.text_on_accent)
                                    .small()
                                    .strong(),
                            )
                            .fill(palette.accent_amber)
                            .stroke(border_stroke(palette.accent_amber))
                            .corner_radius(CornerRadius::ZERO);
                            if ui
                                .add_sized([TRACKER_COL_ACTION_W, 22.0], find_btn)
                                .clicked()
                            {
                                find_torrent_idx = Some(idx);
                            }

                            // 2. Status selector
                            ui.allocate_ui_with_layout(
                                Vec2::new(TRACKER_COL_STATUS_W, TRACKER_ROW_H),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    let mut chosen_status = rate.status;
                                    egui::ComboBox::from_id_salt(("tracker_status", rate.anime_id))
                                        .selected_text(rate.status.display_localized(t))
                                        .width(TRACKER_COL_STATUS_W)
                                        .show_ui(ui, |ui| {
                                            for st in [
                                                RateStatus::Watching,
                                                RateStatus::Completed,
                                                RateStatus::OnHold,
                                                RateStatus::Dropped,
                                                RateStatus::Planned,
                                            ] {
                                                ui.selectable_value(
                                                    &mut chosen_status,
                                                    st,
                                                    st.display_localized(t),
                                                );
                                            }
                                        });
                                    if chosen_status != rate.status {
                                        let next_episodes = if rate.status == RateStatus::Completed
                                            && chosen_status == RateStatus::Watching
                                            && rate.total_episodes > 0
                                            && rate.episodes >= rate.total_episodes
                                        {
                                            rate.total_episodes.saturating_sub(1)
                                        } else {
                                            rate.episodes
                                        };
                                        set_status = Some((
                                            rate.anime_id,
                                            chosen_status,
                                            next_episodes,
                                            (rate.total_episodes > 0)
                                                .then_some(rate.total_episodes),
                                        ));
                                    }
                                },
                            );

                            // 3. Episode stepper: add +1 before -1 inside right_to_left so visually it reads [-1] [+1].
                            ui.allocate_ui_with_layout(
                                Vec2::new(TRACKER_COL_STEPPER_W, TRACKER_ROW_H),
                                Layout::right_to_left(Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let btn_w = (TRACKER_COL_STEPPER_W - 4.0) * 0.5;
                                    let plus_btn = egui::Button::new(
                                        RichText::new(t.btn_plus_one_ep)
                                            .color(palette.accent_green)
                                            .small()
                                            .strong(),
                                    )
                                    .fill(palette.bg_recessed)
                                    .stroke(border_stroke(palette.accent_green))
                                    .corner_radius(CornerRadius::ZERO);
                                    if ui.add_sized([btn_w, 22.0], plus_btn).clicked() {
                                        inc_ep = Some((
                                            rate.anime_id,
                                            rate.episodes.saturating_add(1),
                                            (rate.total_episodes > 0)
                                                .then_some(rate.total_episodes),
                                        ));
                                    }

                                    let minus_btn = egui::Button::new(
                                        RichText::new(t.btn_minus_one_ep)
                                            .color(if rate.episodes > 0 {
                                                palette.accent_amber
                                            } else {
                                                palette.text_muted
                                            })
                                            .small()
                                            .strong(),
                                    )
                                    .fill(palette.bg_recessed)
                                    .stroke(border_stroke(if rate.episodes > 0 {
                                        palette.accent_amber
                                    } else {
                                        palette.border
                                    }))
                                    .corner_radius(CornerRadius::ZERO);
                                    if ui
                                        .add_enabled_ui(rate.episodes > 0, |ui| {
                                            ui.add_sized([btn_w, 22.0], minus_btn)
                                        })
                                        .inner
                                        .clicked()
                                    {
                                        inc_ep = Some((
                                            rate.anime_id,
                                            rate.episodes.saturating_sub(1),
                                            (rate.total_episodes > 0)
                                                .then_some(rate.total_episodes),
                                        ));
                                    }
                                },
                            );

                            // 4. Score column
                            ui.allocate_ui_with_layout(
                                Vec2::new(TRACKER_COL_SCORE_W, TRACKER_ROW_H),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    if let Some(new_score) = Self::render_score_selector(
                                        ui,
                                        &palette,
                                        format!("score_{}", rate.anime_id),
                                        rate.score,
                                        TRACKER_COL_SCORE_W,
                                    ) {
                                        set_score = Some((rate.anime_id, new_score, rate.score));
                                    }
                                },
                            );

                            // 5. Episodes column
                            ui.allocate_ui_with_layout(
                                Vec2::new(TRACKER_COL_EPS_W, TRACKER_ROW_H),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(ep_str)
                                            .color(palette.accent_cyan)
                                            .small()
                                            .strong(),
                                    );
                                },
                            );

                            // 6. Remaining width on the left: clickable truncated title with hover tooltip.
                            let title_w = ui.available_width().max(40.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(title_w, TRACKER_ROW_H),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.add_space(6.0);
                                    let is_hovered =
                                        ui.rect_contains_pointer(ui.available_rect_before_wrap());
                                    let title_rich = if is_hovered {
                                        RichText::new(&full_title)
                                            .color(palette.accent_cyan)
                                            .underline()
                                    } else {
                                        RichText::new(&full_title).color(palette.text_primary)
                                    };
                                    let tooltip = format!("{hover_title}\n\n{open_hint}");
                                    let title_resp = ui
                                        .add(
                                            egui::Label::new(title_rich)
                                                .truncate()
                                                .selectable(false)
                                                .sense(Sense::click()),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(tooltip);
                                    if title_resp.clicked() {
                                        open_anime_id = Some(rate.anime_id);
                                    }
                                },
                            );

                            ui.painter().hline(
                                row_rect.x_range(),
                                row_rect.bottom(),
                                border_stroke(palette.border),
                            );
                        },
                    );
                }
            });

        if let Some(aid) = open_anime_id {
            Self::open_anime_page_in_browser(ctx, active_tracker, aid);
        }
        if let Some((anime_id, episodes, total_episodes)) = inc_ep {
            let _ = self.cmd_tx.send(BackendCommand::TrackerSetEpisodes {
                anime_id,
                episodes,
                total_episodes,
            });
        }
        if let Some((anime_id, status, episodes, total_episodes)) = set_status {
            let _ = self.cmd_tx.send(BackendCommand::TrackerSetStatus {
                anime_id,
                status,
                episodes,
                total_episodes,
            });
        }
        if let Some((anime_id, new_score, previous_score)) = set_score {
            self.apply_optimistic_score(anime_id, new_score, previous_score);
        }
        if let Some(idx) = find_torrent_idx
            && let Some(rate) = self.tracker_rates.get(idx)
        {
            self.search_input = rate.best_search_title();
            let hint = (
                rate.anime_id,
                (rate.total_episodes > 0).then_some(rate.total_episodes),
                anistream_core::detect_season_marker(&rate.best_search_title()),
            );
            self.trigger_search_with_anime_hint(Some(hint));
            self.activate_left_pane(Some(ctx));
        }
    }

    fn render_debug_body(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let palette = self.palette;

        let (total_warns, total_errs) = global_warn_err_counts();
        self.debug_seen_warns = total_warns;
        self.debug_seen_errors = total_errs;

        let (only_warn_err, cat_filter) = match self.debug_filter {
            DebugLogFilter::All => (false, None),
            DebugLogFilter::WarnErr => (true, None),
            DebugLogFilter::Net => (false, Some(LogCategory::Net)),
            DebugLogFilter::Torrent => (false, Some(LogCategory::Torrent)),
            DebugLogFilter::Ipc => (false, Some(LogCategory::Ipc)),
        };
        let entries = global_logs_filtered(only_warn_err, cat_filter, &self.debug_search_text);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("// DEBUG LOG [{}]", entries.len()))
                    .color(palette.accent_amber)
                    .strong(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let clear_btn = egui::Button::new(
                    RichText::new("CLEAR").color(palette.accent_red).small(),
                )
                .fill(palette.bg_recessed)
                .stroke(border_stroke(palette.accent_red))
                .corner_radius(CornerRadius::ZERO);
                if ui.add(clear_btn).clicked() {
                    clear_global_logs();
                    self.status_is_error = false;
                    self.status_message = "Debug log cleared".to_owned();
                }

                let copy_btn = egui::Button::new(
                    RichText::new("COPY LOGS")
                        .color(palette.accent_cyan)
                        .small()
                        .strong(),
                )
                .fill(palette.bg_recessed)
                .stroke(border_stroke(palette.accent_cyan))
                .corner_radius(CornerRadius::ZERO);
                if ui.add(copy_btn).clicked() {
                    ctx.copy_text(format_global_logs());
                    self.status_is_error = false;
                    self.status_message = "Logs copied to clipboard".to_owned();
                }

                let close_btn = egui::Button::new(
                    RichText::new("CLOSE [F12]").color(palette.text_muted).small(),
                )
                .fill(palette.bg_recessed)
                .stroke(border_stroke(palette.border))
                .corner_radius(CornerRadius::ZERO);
                if ui.add(close_btn).clicked() {
                    self.mode = self.previous_mode;
                }
            });
        });

        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            for (kind, label) in [
                (DebugLogFilter::All, "ALL"),
                (DebugLogFilter::WarnErr, "WARN/ERR"),
                (DebugLogFilter::Net, "NET"),
                (DebugLogFilter::Torrent, "TORRENT"),
                (DebugLogFilter::Ipc, "IPC"),
            ] {
                if option_pill(ui, &palette, label, self.debug_filter == kind).clicked() {
                    self.debug_filter = kind;
                }
            }
            ui.separator();
            let filter_w = (ui.available_width() - 8.0).clamp(100.0, 260.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.debug_search_text)
                    .hint_text("filter logs...")
                    .desired_width(filter_w),
            );
        });

        draw_hline(ui, palette.border);
        ui.add_space(2.0);

        if entries.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("[ NO LOG ENTRIES MATCH FILTER ]").color(palette.text_muted));
            });
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt("debug_log_scroll")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                let mono = egui::FontId::new(11.5, egui::FontFamily::Monospace);
                for (idx, entry) in entries.iter().enumerate() {
                    let level_color = match entry.level {
                        LogLevel::Error => palette.accent_red,
                        LogLevel::Warn => palette.accent_amber,
                        LogLevel::Info => palette.text_primary,
                    };
                    let row_fill = row_bg(&palette, idx, false, false);
                    egui::Frame::new()
                        .fill(row_fill)
                        .corner_radius(CornerRadius::ZERO)
                        .inner_margin(egui::Margin::symmetric(6, 3))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(entry.format_line())
                                        .font(mono.clone())
                                        .color(level_color),
                                )
                                .wrap(),
                            );
                        });
                }
            });
    }

    fn render_settings_body(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let palette = self.palette;
        let t = self.texts();

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(t.hdr_settings)
                    .color(palette.accent_amber)
                    .strong(),
            );
            ui.label(
                RichText::new(format!(" [{}]", AppConfig::default_path().display()))
                    .color(palette.text_muted)
                    .small(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new(t.btn_close_settings).small())
                            .fill(palette.bg_recessed)
                            .stroke(border_stroke(palette.border))
                            .corner_radius(CornerRadius::ZERO),
                    )
                    .clicked()
                {
                    self.mode = self.previous_mode;
                }
            });
        });
        draw_hline(ui, palette.border);

        let mut selected_theme_preview: Option<ThemePreset> = None;
        let mut selected_lang_preview: Option<AppLanguage> = None;
        let mut trigger_save = false;
        let mut trigger_reset = false;

        egui::TopBottomPanel::bottom("settings_actions_footer")
            .frame(
                egui::Frame::new()
                    .fill(palette.bg_recessed)
                    .stroke(border_stroke(palette.border))
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(egui::Margin::same(8)),
            )
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    let save_btn = egui::Button::new(
                        RichText::new(if self.settings_saving {
                            t.btn_saving
                        } else {
                            t.btn_save_apply
                        })
                        .color(palette.text_on_accent)
                        .strong(),
                    )
                    .fill(palette.accent_amber)
                    .stroke(border_stroke(palette.accent_amber))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(140.0, 26.0));
                    if ui.add_enabled(!self.settings_saving, save_btn).clicked() {
                        trigger_save = true;
                    }

                    let reset_btn = egui::Button::new(
                        RichText::new(t.btn_reset_defaults).color(palette.text_primary),
                    )
                    .fill(palette.bg_panel)
                    .stroke(border_stroke(palette.border_active))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(140.0, 26.0));
                    if ui.add(reset_btn).clicked() {
                        trigger_reset = true;
                    }

                    if let Some((ref msg, is_err)) = self.settings_status {
                        ui.add_space(10.0);
                        let color = if is_err {
                            palette.accent_red
                        } else {
                            palette.accent_green
                        };
                        ui.label(RichText::new(msg).color(color).strong());
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("v{} // dev: 7angel", env!("CARGO_PKG_VERSION")))
                                .color(palette.text_muted)
                                .small(),
                        );
                    });
                });
            });

        egui::ScrollArea::vertical()
            .id_salt("settings_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(4.0);

                // Section 1: APPEARANCE (Themes + Language RU/EN)
                settings_section_frame(&palette).show(ui, |ui| {
                    ui.label(
                        RichText::new(t.sec_appearance)
                            .color(palette.accent_cyan)
                            .strong(),
                    );
                    draw_hline(ui, palette.border);
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_language).color(palette.text_muted));
                        for lang in [AppLanguage::Ru, AppLanguage::En] {
                            let active = self.draft_config.language == lang;
                            if option_pill(ui, &palette, lang.pill_label(), active).clicked()
                                && !active
                            {
                                selected_lang_preview = Some(lang);
                            }
                        }
                    });

                    ui.add_space(6.0);

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                        ui.label(RichText::new(t.lbl_theme).color(palette.text_muted));
                        let font_id = egui::FontId::new(12.5, egui::FontFamily::Monospace);

                        for preset in ThemePreset::all() {
                            let active = self.draft_config.theme.eq_ignore_ascii_case(preset.id());
                            let p = preset.palette();
                            let border_c = if active {
                                palette.accent_amber
                            } else {
                                palette.border
                            };
                            let bg_c = if active {
                                palette.bg_row_selected
                            } else {
                                palette.bg_panel
                            };
                            let text_c = if active {
                                palette.accent_amber
                            } else {
                                palette.text_primary
                            };

                            let galley = ui.painter().layout_no_wrap(
                                preset.display_name().to_owned(),
                                font_id.clone(),
                                text_c,
                            );
                            let card_width = (galley.size().x + 50.0).max(176.0);
                            let (rect, resp) =
                                ui.allocate_exact_size(Vec2::new(card_width, 28.0), Sense::click());

                            let effective_border = if resp.hovered() && !active {
                                palette.border_active
                            } else {
                                border_c
                            };
                            let painter = ui.painter();
                            painter.rect_filled(rect, CornerRadius::ZERO, bg_c);
                            painter.rect_stroke(
                                rect,
                                CornerRadius::ZERO,
                                border_stroke(effective_border),
                                egui::StrokeKind::Inside,
                            );

                            let left_swatch = egui::Rect::from_min_size(
                                egui::pos2(rect.left() + 8.0, rect.center().y - 5.0),
                                Vec2::new(10.0, 10.0),
                            );
                            painter.rect_filled(left_swatch, CornerRadius::ZERO, p.accent_cyan);

                            let text_pos = egui::pos2(
                                rect.left() + 24.0,
                                rect.center().y - galley.size().y * 0.5,
                            );
                            painter.galley(text_pos, galley, text_c);

                            let right_swatch = egui::Rect::from_min_size(
                                egui::pos2(rect.right() - 18.0, rect.center().y - 5.0),
                                Vec2::new(10.0, 10.0),
                            );
                            painter.rect_filled(right_swatch, CornerRadius::ZERO, p.accent_amber);
                            painter.rect_stroke(
                                right_swatch,
                                CornerRadius::ZERO,
                                border_stroke(p.border_active),
                                egui::StrokeKind::Inside,
                            );

                            if resp.clicked() {
                                self.draft_config.theme = preset.id().to_owned();
                                selected_theme_preview = Some(preset);
                            }
                        }
                    });

                    ui.add_space(6.0);
                    draw_hline(ui, palette.border);
                    ui.add_space(6.0);
                    self.render_settings_bg_art_block(ui, &palette, t);
                });

                ui.add_space(6.0);

                // Section 2: PLAYBACK & TORRENT
                settings_section_frame(&palette).show(ui, |ui| {
                    ui.label(
                        RichText::new(t.sec_playback)
                            .color(palette.accent_cyan)
                            .strong(),
                    );
                    draw_hline(ui, palette.border);
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_player).color(palette.text_muted));
                        for (id, label) in [
                            ("auto", "AUTO"),
                            ("iina", "IINA"),
                            ("mpv", "MPV"),
                            ("none", "NONE"),
                        ] {
                            let active = self.draft_config.player.eq_ignore_ascii_case(id);
                            if option_pill(ui, &palette, label, active).clicked() {
                                self.draft_config.player = id.to_owned();
                            }
                        }
                    });

                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_audio_lang).color(palette.text_muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft_config.preferred_audio_lang)
                                .desired_width(120.0),
                        );
                        for preset in ["rus", "jpn", "eng"] {
                            let active = self
                                .draft_config
                                .preferred_audio_lang
                                .eq_ignore_ascii_case(preset);
                            if option_pill(ui, &palette, preset, active).clicked() {
                                self.draft_config.preferred_audio_lang = preset.to_owned();
                            }
                        }
                    });

                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_sub_lang).color(palette.text_muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft_config.preferred_sub_lang)
                                .desired_width(120.0),
                        );
                        for preset in ["rus", "eng", "off"] {
                            let active = self
                                .draft_config
                                .preferred_sub_lang
                                .eq_ignore_ascii_case(preset);
                            if option_pill(ui, &palette, preset, active).clicked() {
                                self.draft_config.preferred_sub_lang = preset.to_owned();
                            }
                        }
                    });

                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_library_dir).color(palette.text_muted));
                        let path_w = (ui.available_width() - 88.0).max(80.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft_library_dir)
                                .desired_width(path_w),
                        );
                        if ui
                            .add(
                                egui::Button::new(RichText::new(t.btn_default).small())
                                    .fill(palette.bg_recessed)
                                    .stroke(border_stroke(palette.border))
                                    .corner_radius(CornerRadius::ZERO),
                            )
                            .clicked()
                        {
                            self.draft_library_dir =
                                default_library_dir().to_string_lossy().into_owned();
                        }
                    });

                    ui.add_space(6.0);

                    ui.checkbox(
                        &mut self.draft_config.disable_upload,
                        RichText::new(t.chk_disable_upload).color(palette.text_primary),
                    );
                });

                ui.add_space(6.0);

                // Section 3: TRACKERS & API
                settings_section_frame(&palette).show(ui, |ui| {
                    ui.label(
                        RichText::new(t.sec_sources)
                            .color(palette.accent_cyan)
                            .strong(),
                    );
                    draw_hline(ui, palette.border);
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut self.draft_config.enable_nyaa,
                            RichText::new(t.chk_enable_nyaa).color(palette.text_primary),
                        );
                        ui.add_space(16.0);
                        ui.checkbox(
                            &mut self.draft_config.enable_anilibria,
                            RichText::new(t.chk_enable_anilibria).color(palette.text_primary),
                        );
                    });

                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_jacred_url).color(palette.text_muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft_config.jacred_url)
                                .desired_width((ui.available_width() - 8.0).max(80.0)),
                        );
                    });

                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_jacred_key).color(palette.text_muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft_config.jacred_api_key)
                                .desired_width((ui.available_width() - 8.0).clamp(80.0, 260.0)),
                        );
                    });

                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_nyaa_url).color(palette.text_muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft_config.nyaa_url)
                                .hint_text("https://nyaa.si")
                                .desired_width((ui.available_width() - 8.0).max(80.0)),
                        );
                    });

                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_proxy_url).color(palette.text_muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft_config.proxy_url)
                                .hint_text("http://127.0.0.1:7890 | socks5://127.0.0.1:1080")
                                .desired_width((ui.available_width() - 8.0).max(80.0)),
                        );
                    });
                });

                ui.add_space(6.0);

                // Section 4: TRACKER (Shikimori / MyAnimeList selector + connection wizard)
                self.render_settings_tracker_section(ctx, ui, &palette, t);
            });

        if let Some(lang) = selected_lang_preview {
            self.draft_config.language = lang;
            self.config.language = lang;
            let new_t = lang.texts();
            self.shikimori_status = format!(
                "{}: {}",
                self.config.active_tracker.short_upper(),
                new_t.ready_suffix
            );
            self.settings_status = None;
            if lang == AppLanguage::Ru {
                self.request_missing_mal_ru_titles();
            }
        }

        if let Some(preset) = selected_theme_preview {
            self.apply_theme_preset(ctx, preset);
            self.settings_status = None;
        }

        if trigger_reset {
            self.draft_config = AppConfig::default();
            self.config.language = self.draft_config.language;
            self.draft_library_dir = self
                .draft_config
                .library_dir
                .to_string_lossy()
                .into_owned();
            let preset = ThemePreset::from_id(&self.draft_config.theme);
            self.apply_theme_preset(ctx, preset);
            self.settings_status = Some((self.texts().msg_reset_defaults.to_owned(), false));
        }

        if trigger_save {
            let trimmed_dir = self.draft_library_dir.trim();
            self.draft_config.library_dir = if trimmed_dir.is_empty() {
                default_library_dir()
            } else {
                PathBuf::from(trimmed_dir)
            };
            self.settings_saving = true;
            self.settings_status = None;
            let _ = self
                .cmd_tx
                .send(BackendCommand::SaveConfig(self.draft_config.clone()));
        }
    }

    fn render_settings_tracker_section(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        palette: &AppPalette,
        t: &'static Texts,
    ) {
        let selected_provider = self.draft_config.active_tracker;
        let provider_tokens = self.tokens_for_provider(selected_provider).cloned();

        settings_section_frame(palette).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} [{}]",
                        t.sec_tracker,
                        selected_provider.short_upper()
                    ))
                    .color(palette.accent_cyan)
                    .strong(),
                );
                if let Some(ref tok) = provider_tokens {
                    let nick = tok.nickname.as_deref().unwrap_or("Authenticated");
                    ui.label(
                        RichText::new(format!("[{}: {nick}]", t.badge_connected))
                            .color(palette.accent_green)
                            .strong(),
                    );
                } else {
                    ui.label(
                        RichText::new(format!("[{}]", t.badge_not_connected))
                            .color(palette.text_muted)
                            .small(),
                    );
                }

                if provider_tokens.is_some() {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(t.btn_logout)
                                        .color(palette.accent_red)
                                        .small()
                                        .strong(),
                                )
                                .fill(palette.bg_recessed)
                                .stroke(border_stroke(palette.accent_red))
                                .corner_radius(CornerRadius::ZERO),
                            )
                            .clicked()
                        {
                            let _ = self.cmd_tx.send(BackendCommand::TrackerLogout {
                                provider: selected_provider,
                            });
                        }
                    });
                }
            });
            draw_hline(ui, palette.border);
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new(t.lbl_active_tracker).color(palette.text_muted));
                for provider in TrackerProvider::all() {
                    let active = self.draft_config.active_tracker == provider;
                    if option_pill(ui, palette, provider.short_upper(), active).clicked() && !active
                    {
                        self.draft_config.active_tracker = provider;
                        self.config.active_tracker = provider;
                        self.tracker_auth_error = None;
                        self.tracker_rates.clear();
                        self.shikimori_status =
                            format!("{}: {}", provider.short_upper(), t.ready_suffix);
                    }
                }
            });

            ui.add_space(6.0);

            match selected_provider {
                TrackerProvider::Shikimori => {
                    self.render_shikimori_wizard(ctx, ui, palette, t);
                }
                TrackerProvider::MyAnimeList => {
                    self.render_mal_wizard(ctx, ui, palette, t);
                }
            }
        });
    }

    fn render_shikimori_wizard(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        palette: &AppPalette,
        t: &'static Texts,
    ) {
        if AppConfig::has_builtin_shikimori_oauth_keys()
            && self.draft_config.shikimori_client_id.trim().is_empty()
        {
            ui.label(
                RichText::new(t.shiki_builtin_keys_hint)
                    .color(palette.accent_green)
                    .small(),
            );
            ui.add_space(4.0);
        }

        // Step 1
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("1.").color(palette.accent_amber).strong());
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(t.shiki_btn_create_app)
                            .color(palette.accent_amber)
                            .small()
                            .strong(),
                    )
                    .fill(palette.bg_panel)
                    .stroke(border_stroke(palette.accent_amber))
                    .corner_radius(CornerRadius::ZERO),
                )
                .clicked()
            {
                ctx.open_url(egui::OpenUrl::new_tab(SHIKIMORI_NEW_APP_URL));
            }
            ui.label(RichText::new(t.shiki_step1_hint).color(palette.text_muted).small());
        });

        ui.add_space(3.0);

        // Step 2
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("2.").color(palette.accent_amber).strong());
            ui.label(RichText::new(t.shiki_step2_redirect).color(palette.text_muted).small());
            ui.label(
                RichText::new(SHIKIMORI_OAUTH_REDIRECT_URI)
                    .color(palette.accent_cyan)
                    .small()
                    .strong(),
            );
            let copy_label = if self.shiki_uri_copied {
                t.btn_copied
            } else {
                t.btn_copy_uri
            };
            let copy_color = if self.shiki_uri_copied {
                palette.accent_green
            } else {
                palette.text_primary
            };
            if ui
                .add(
                    egui::Button::new(RichText::new(copy_label).color(copy_color).small())
                        .fill(palette.bg_panel)
                        .stroke(border_stroke(copy_color))
                        .corner_radius(CornerRadius::ZERO),
                )
                .clicked()
            {
                ctx.copy_text(SHIKIMORI_OAUTH_REDIRECT_URI.to_owned());
                self.shiki_uri_copied = true;
            }
            ui.label(
                RichText::new(t.shiki_step2_scope)
                    .color(palette.accent_green)
                    .small(),
            );
        });

        ui.add_space(5.0);

        // Step 3: client credentials + GET AUTH CODE
        ui.horizontal(|ui| {
            ui.label(RichText::new("CLIENT ID:     ").color(palette.text_muted));
            ui.add(
                egui::TextEdit::singleline(&mut self.draft_config.shikimori_client_id)
                    .hint_text(if AppConfig::has_builtin_shikimori_oauth_keys() {
                        t.shiki_hint_builtin_id
                    } else {
                        t.shiki_hint_custom_id
                    })
                    .desired_width((ui.available_width() - 8.0).max(80.0)),
            );
        });

        ui.add_space(4.0);

        ui.horizontal(|ui| {
            ui.label(RichText::new("CLIENT SECRET: ").color(palette.text_muted));
            ui.add(
                egui::TextEdit::singleline(&mut self.draft_config.shikimori_client_secret)
                    .password(true)
                    .hint_text(if AppConfig::has_builtin_shikimori_oauth_keys() {
                        t.shiki_hint_builtin_secret
                    } else {
                        t.shiki_hint_custom_secret
                    })
                    .desired_width((ui.available_width() - 8.0).max(80.0)),
            );
        });

        ui.add_space(5.0);

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("3.").color(palette.accent_amber).strong());
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(format!("2. {}", t.btn_get_auth_code))
                            .color(palette.accent_cyan)
                            .strong(),
                    )
                    .fill(palette.bg_panel)
                    .stroke(border_stroke(palette.accent_cyan))
                    .corner_radius(CornerRadius::ZERO),
                )
                .clicked()
            {
                self.tracker_auth_error = None;
                let _ = self.cmd_tx.send(BackendCommand::TrackerSaveKeys {
                    provider: TrackerProvider::Shikimori,
                    client_id: self.draft_config.shikimori_client_id.clone(),
                    client_secret: self.draft_config.shikimori_client_secret.clone(),
                });

                let effective_id = self
                    .draft_config
                    .resolved_shikimori_client_id()
                    .unwrap_or("");
                match build_authorize_url(DEFAULT_SHIKIMORI_BASE_URL, effective_id) {
                    Ok(auth_url) => {
                        ctx.copy_text(auth_url.clone());
                        ctx.open_url(egui::OpenUrl::new_tab(auth_url));
                        self.settings_status = Some((t.shiki_auth_success_open.to_owned(), false));
                    }
                    Err(err) => {
                        self.tracker_auth_error =
                            Some(format_oauth_error(&err.to_string(), t, false));
                    }
                }
            }
            ui.label(
                RichText::new(t.shiki_step3_hint)
                    .color(palette.text_muted)
                    .small(),
            );
        });

        ui.add_space(5.0);

        // Step 4: authorization code + CONNECT
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(t.lbl_auth_code)
                    .color(palette.accent_amber)
                    .strong(),
            );
            let code_w = (ui.available_width() - 96.0).max(80.0);
            let code_resp = ui.add(
                egui::TextEdit::singleline(&mut self.shiki_auth_code)
                    .hint_text(t.shiki_code_hint)
                    .desired_width(code_w),
            );
            if code_resp.changed() {
                let trimmed = self.shiki_auth_code.trim();
                if trimmed.len() != self.shiki_auth_code.len() {
                    self.shiki_auth_code = trimmed.to_owned();
                }
            }

            let connect_btn = egui::Button::new(
                RichText::new(if self.tracker_connecting {
                    t.btn_connecting
                } else {
                    t.btn_connect
                })
                .color(palette.text_on_accent)
                .strong(),
            )
            .fill(palette.accent_green)
            .stroke(border_stroke(palette.accent_green))
            .corner_radius(CornerRadius::ZERO);
            if ui.add_enabled(!self.tracker_connecting, connect_btn).clicked() {
                self.shiki_auth_code = self.shiki_auth_code.trim().to_owned();
                self.tracker_connecting = true;
                self.tracker_auth_error = None;
                self.settings_status = None;
                let _ = self.cmd_tx.send(BackendCommand::TrackerConnect {
                    provider: TrackerProvider::Shikimori,
                    client_id: self.draft_config.shikimori_client_id.clone(),
                    client_secret: self.draft_config.shikimori_client_secret.clone(),
                    code: self.shiki_auth_code.clone(),
                    code_verifier: None,
                    redirect_uri: None,
                });
            }
        });

        if let Some(ref err_msg) = self.tracker_auth_error {
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!("✖ {err_msg}"))
                    .color(palette.accent_red)
                    .small(),
            );
        }
    }

    fn render_mal_wizard(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        palette: &AppPalette,
        t: &'static Texts,
    ) {
        if AppConfig::has_builtin_mal_oauth_keys()
            && self.draft_config.mal_client_id.trim().is_empty()
        {
            ui.label(
                RichText::new(t.mal_builtin_keys_hint)
                    .color(palette.accent_green)
                    .small(),
            );
            ui.add_space(4.0);
        }

        // Step 1: Create ID on MAL API Config
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("1.").color(palette.accent_amber).strong());
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(t.mal_btn_create_app)
                            .color(palette.accent_amber)
                            .small()
                            .strong(),
                    )
                    .fill(palette.bg_panel)
                    .stroke(border_stroke(palette.accent_amber))
                    .corner_radius(CornerRadius::ZERO),
                )
                .clicked()
            {
                ctx.open_url(egui::OpenUrl::new_tab(MAL_API_CONFIG_URL));
            }
            ui.label(RichText::new(t.mal_step1_hint).color(palette.text_muted).small());
        });

        ui.add_space(5.0);

        // Step 2: Client ID + collapsible optional Client Secret
        ui.horizontal(|ui| {
            ui.label(RichText::new("2. CLIENT ID:  ").color(palette.text_muted));
            ui.add(
                egui::TextEdit::singleline(&mut self.draft_config.mal_client_id)
                    .hint_text(if AppConfig::has_builtin_mal_oauth_keys() {
                        t.mal_hint_builtin_id
                    } else {
                        t.mal_hint_custom_id
                    })
                    .desired_width((ui.available_width() - 8.0).max(80.0)),
            );
        });

        ui.add_space(3.0);
        let toggle_icon = if self.mal_show_secret { "▼" } else { "▶" };
        if ui
            .add(
                egui::Button::new(
                    RichText::new(format!("{toggle_icon} {}", t.mal_toggle_secret))
                        .color(palette.text_muted)
                        .small(),
                )
                .fill(palette.bg_recessed)
                .stroke(border_stroke(palette.border))
                .corner_radius(CornerRadius::ZERO),
            )
            .clicked()
        {
            self.mal_show_secret = !self.mal_show_secret;
        }
        if self.mal_show_secret {
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.mal_lbl_client_secret_opt).color(palette.text_muted));
                ui.add(
                    egui::TextEdit::singleline(&mut self.draft_config.mal_client_secret)
                        .password(true)
                        .hint_text(t.mal_hint_secret)
                        .desired_width((ui.available_width() - 8.0).max(80.0)),
                );
            });
        }

        ui.add_space(5.0);

        // Step 3: GET AUTH CODE (PKCE plain + auto-save config)
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("3.").color(palette.accent_amber).strong());
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(format!("3. {}", t.btn_get_auth_code))
                            .color(palette.accent_cyan)
                            .strong(),
                    )
                    .fill(palette.bg_panel)
                    .stroke(border_stroke(palette.accent_cyan))
                    .corner_radius(CornerRadius::ZERO),
                )
                .clicked()
            {
                self.tracker_auth_error = None;
                let _ = self.cmd_tx.send(BackendCommand::TrackerSaveKeys {
                    provider: TrackerProvider::MyAnimeList,
                    client_id: self.draft_config.mal_client_id.clone(),
                    client_secret: self.draft_config.mal_client_secret.clone(),
                });

                let effective_id = self.draft_config.resolved_mal_client_id().unwrap_or("");
                let verifier = generate_pkce_verifier(96);
                match build_mal_authorize_url(
                    effective_id,
                    &verifier,
                    Some(DEFAULT_MAL_REDIRECT_URI),
                ) {
                    Ok(auth_url) => {
                        self.mal_pkce_verifier = Some(verifier);
                        ctx.copy_text(auth_url.clone());
                        ctx.open_url(egui::OpenUrl::new_tab(auth_url));
                        self.settings_status = Some((t.mal_auth_success_open.to_owned(), false));
                    }
                    Err(err) => {
                        self.tracker_auth_error =
                            Some(format_oauth_error(&err.to_string(), t, true));
                    }
                }
            }
            ui.label(
                RichText::new(t.mal_step3_hint)
                    .color(palette.text_muted)
                    .small(),
            );
        });

        ui.add_space(5.0);

        // Step 4: paste code or redirect URL + CONNECT
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(t.lbl_auth_code)
                    .color(palette.accent_amber)
                    .strong(),
            );
            let code_w = (ui.available_width() - 96.0).max(80.0);
            let code_resp = ui.add(
                egui::TextEdit::singleline(&mut self.mal_auth_code)
                    .hint_text(t.mal_step4_hint)
                    .desired_width(code_w),
            );
            if code_resp.changed() {
                let trimmed = self.mal_auth_code.trim();
                if trimmed.len() != self.mal_auth_code.len() {
                    self.mal_auth_code = trimmed.to_owned();
                }
            }

            let connect_btn = egui::Button::new(
                RichText::new(if self.tracker_connecting {
                    t.btn_connecting
                } else {
                    t.btn_connect
                })
                .color(palette.text_on_accent)
                .strong(),
            )
            .fill(palette.accent_green)
            .stroke(border_stroke(palette.accent_green))
            .corner_radius(CornerRadius::ZERO);
            if ui.add_enabled(!self.tracker_connecting, connect_btn).clicked() {
                let cleaned = extract_mal_auth_code(&self.mal_auth_code)
                    .unwrap_or_else(|| self.mal_auth_code.trim().to_owned());
                self.mal_auth_code = cleaned.clone();
                self.tracker_connecting = true;
                self.tracker_auth_error = None;
                self.settings_status = None;
                let _ = self.cmd_tx.send(BackendCommand::TrackerConnect {
                    provider: TrackerProvider::MyAnimeList,
                    client_id: self.draft_config.mal_client_id.clone(),
                    client_secret: self.draft_config.mal_client_secret.clone(),
                    code: cleaned,
                    code_verifier: self.mal_pkce_verifier.clone(),
                    redirect_uri: Some(DEFAULT_MAL_REDIRECT_URI.to_owned()),
                });
            }
        });

        if let Some(ref err_msg) = self.tracker_auth_error {
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!("✖ {err_msg}"))
                    .color(palette.accent_red)
                    .small(),
            );
        }
    }

    fn render_delete_confirmation_modal(&mut self, ctx: &egui::Context) {
        let palette = self.palette;
        let t = self.texts();
        let Some(ref mut pending) = self.pending_delete_target else {
            return;
        };

        let mut confirm = false;
        let mut cancel = false;

        egui::Window::new(t.modal_confirm_delete)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(module_frame(&palette))
            .show(ctx, |ui| {
                ui.set_min_width(340.0);
                match pending {
                    PendingDeleteTarget::Entry {
                        title,
                        delete_files,
                        ..
                    } => {
                        ui.label(
                            RichText::new(t.modal_delete_entry)
                                .color(palette.accent_amber)
                                .strong(),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(truncate_chars(title, 54)).color(palette.text_primary),
                        );
                        ui.add_space(6.0);
                        ui.checkbox(
                            delete_files,
                            RichText::new(t.modal_delete_entry_files).color(palette.accent_red),
                        );
                    }
                    PendingDeleteTarget::Episode {
                        file_name,
                        delete_files,
                        ..
                    } => {
                        ui.label(
                            RichText::new(t.modal_delete_episode)
                                .color(palette.accent_amber)
                                .strong(),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(truncate_chars(basename(file_name), 54))
                                .color(palette.text_primary),
                        );
                        ui.add_space(6.0);
                        ui.checkbox(
                            delete_files,
                            RichText::new(t.modal_delete_ep_files).color(palette.accent_red),
                        );
                    }
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let yes_btn = egui::Button::new(
                        RichText::new(t.btn_delete)
                            .color(palette.text_on_accent)
                            .strong(),
                    )
                    .fill(palette.accent_red)
                    .stroke(border_stroke(palette.accent_red))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(110.0, 26.0));
                    if ui.add(yes_btn).clicked() {
                        confirm = true;
                    }

                    let no_btn = egui::Button::new(
                        RichText::new(t.btn_cancel).color(palette.text_primary),
                    )
                    .fill(palette.bg_recessed)
                    .stroke(border_stroke(palette.border))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(100.0, 26.0));
                    if ui.add(no_btn).clicked() {
                        cancel = true;
                    }
                });
            });

        if confirm {
            if let Some(target) = self.pending_delete_target.take() {
                match target {
                    PendingDeleteTarget::Entry {
                        info_hash,
                        delete_files,
                        ..
                    } => {
                        let _ = self.cmd_tx.send(BackendCommand::DeleteLibraryEntry {
                            info_hash,
                            delete_files,
                        });
                    }
                    PendingDeleteTarget::Episode {
                        info_hash,
                        file_id,
                        delete_files,
                        ..
                    } => {
                        let _ = self.cmd_tx.send(BackendCommand::DeleteLibraryEpisode {
                            info_hash,
                            file_id,
                            delete_files,
                        });
                    }
                }
            }
        } else if cancel {
            self.pending_delete_target = None;
        }
    }

    fn render_settings_bg_art_block(
        &mut self,
        ui: &mut egui::Ui,
        palette: &AppPalette,
        t: &'static Texts,
    ) {
        let mut delete_target: Option<String> = None;

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(t.lbl_bg_art).color(palette.text_muted));
            if option_pill(ui, palette, "OFF", !self.draft_config.bg_art_enabled).clicked() {
                self.draft_config.bg_art_enabled = false;
            }
            if option_pill(ui, palette, "ON", self.draft_config.bg_art_enabled).clicked() {
                self.draft_config.bg_art_enabled = true;
                if self.draft_config.bg_art_selected.is_none()
                    && let Some(first) = self.bg_art_list.first().cloned()
                {
                    self.draft_config.bg_art_selected = Some(first);
                }
            }

            let selected_label = self
                .draft_config
                .bg_art_selected
                .as_deref()
                .unwrap_or(t.lbl_bg_art_none)
                .to_owned();
            let mut chosen = self.draft_config.bg_art_selected.clone();
            egui::ComboBox::from_id_salt("bg_art_selector")
                .selected_text(selected_label)
                .width(160.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut chosen, None, t.lbl_bg_art_none);
                    for name in &self.bg_art_list {
                        ui.selectable_value(&mut chosen, Some(name.clone()), name);
                    }
                });
            if chosen != self.draft_config.bg_art_selected {
                self.draft_config.bg_art_selected = chosen;
                self.bg_art_cache = None;
            }

            let has_selected = self
                .draft_config
                .bg_art_selected
                .as_ref()
                .is_some_and(|s| !s.trim().is_empty());
            let del_btn = egui::Button::new(
                RichText::new(t.btn_delete)
                    .color(if has_selected {
                        palette.accent_red
                    } else {
                        palette.text_muted
                    })
                    .small(),
            )
            .fill(palette.bg_panel)
            .stroke(border_stroke(if has_selected {
                palette.accent_red
            } else {
                palette.border
            }))
            .corner_radius(CornerRadius::ZERO);
            if ui.add_enabled(has_selected, del_btn).clicked() {
                delete_target = self.draft_config.bg_art_selected.clone();
            }

            let folder_btn = egui::Button::new(
                RichText::new(t.btn_open_folder)
                    .color(palette.accent_cyan)
                    .small(),
            )
            .fill(palette.bg_panel)
            .stroke(border_stroke(palette.accent_cyan))
            .corner_radius(CornerRadius::ZERO);
            if ui.add(folder_btn).clicked() {
                Self::open_directory_in_file_manager(&arts_dir());
                self.refresh_bg_art_list();
            }
        });

        if let Some(name) = delete_target {
            match delete_bg_art(&arts_dir(), &name) {
                Ok(()) => {
                    anistream_core::log_info!(
                        LogCategory::System,
                        "UI/ART",
                        "Deleted background art \"{name}\""
                    );
                    self.refresh_bg_art_list();
                    self.bg_art_cache = None;
                    self.draft_config.bg_art_selected = None;
                    self.draft_config.bg_art_enabled = false;
                    self.config.bg_art_selected = None;
                    self.config.bg_art_enabled = false;
                    let _ = self
                        .cmd_tx
                        .send(BackendCommand::SaveConfig(self.draft_config.clone()));
                }
                Err(err) => {
                    anistream_core::log_warn!(
                        LogCategory::System,
                        "UI/ART",
                        "Failed to delete background art \"{name}\": {err}"
                    );
                    self.settings_status = Some((err.to_string(), true));
                }
            }
        }

        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(t.lbl_bg_art_tone).color(palette.text_muted));
            if option_pill(
                ui,
                palette,
                t.lbl_bg_art_darker,
                self.draft_config.bg_art_tone == BgArtTone::Darker,
            )
            .clicked()
            {
                self.draft_config.bg_art_tone = BgArtTone::Darker;
            }
            if option_pill(
                ui,
                palette,
                t.lbl_bg_art_lighter,
                self.draft_config.bg_art_tone == BgArtTone::Lighter,
            )
            .clicked()
            {
                self.draft_config.bg_art_tone = BgArtTone::Lighter;
            }

            ui.add_space(8.0);
            ui.label(
                RichText::new(t.lbl_bg_art_strength)
                    .color(palette.text_muted)
                    .small(),
            );
            ui.add(
                egui::Slider::new(&mut self.draft_config.bg_art_strength, 0.03..=0.45)
                    .fixed_decimals(2),
            );

            ui.add_space(8.0);
            ui.label(
                RichText::new(t.lbl_bg_art_scale)
                    .color(palette.text_muted)
                    .small(),
            );
            ui.add(
                egui::Slider::new(&mut self.draft_config.bg_art_scale, 0.5..=2.5).fixed_decimals(2),
            );
        });

        ui.add_space(4.0);

        ui.horizontal(|ui| {
            if option_pill(ui, palette, t.hdr_add_art, self.bg_art_add_open).clicked() {
                self.bg_art_add_open = !self.bg_art_add_open;
            }
        });

        if self.bg_art_add_open {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(palette.bg_panel)
                .stroke(border_stroke(palette.border))
                .corner_radius(CornerRadius::ZERO)
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    let mut trigger_save_art = false;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.lbl_art_name).color(palette.text_muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.bg_art_new_name)
                                .hint_text("frieren")
                                .desired_width(180.0),
                        );
                        let save_btn = egui::Button::new(
                            RichText::new(t.btn_save_art)
                                .color(palette.text_on_accent)
                                .small()
                                .strong(),
                        )
                        .fill(palette.accent_green)
                        .stroke(border_stroke(palette.accent_green))
                        .corner_radius(CornerRadius::ZERO);
                        if ui.add(save_btn).clicked() {
                            trigger_save_art = true;
                        }
                    });

                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .id_salt("bg_art_add_scroll")
                        .max_height(100.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut self.bg_art_new_content)
                                    .font(egui::FontId::new(11.0, egui::FontFamily::Monospace))
                                    .hint_text(t.hint_art_paste)
                                    .desired_rows(5)
                                    .desired_width(f32::INFINITY),
                            );
                        });

                    if trigger_save_art {
                        if self.bg_art_new_content.trim().is_empty() {
                            self.settings_status = Some((t.msg_art_empty.to_owned(), true));
                        } else {
                            let raw_name = if self.bg_art_new_name.trim().is_empty() {
                                "custom_art"
                            } else {
                                self.bg_art_new_name.trim()
                            };
                            match save_bg_art(&arts_dir(), raw_name, &self.bg_art_new_content) {
                                Ok(saved_name) => {
                                    anistream_core::log_info!(
                                        LogCategory::System,
                                        "UI/ART",
                                        "Saved background art \"{saved_name}\""
                                    );
                                    self.refresh_bg_art_list();
                                    self.bg_art_cache = None;
                                    self.draft_config.bg_art_selected = Some(saved_name.clone());
                                    self.draft_config.bg_art_enabled = true;
                                    self.config.bg_art_selected = Some(saved_name.clone());
                                    self.config.bg_art_enabled = true;
                                    self.bg_art_new_name.clear();
                                    self.bg_art_new_content.clear();
                                    self.bg_art_add_open = false;
                                    self.settings_status =
                                        Some((format!("{}: {saved_name}", t.msg_art_saved), false));
                                    let _ = self.cmd_tx.send(BackendCommand::SaveConfig(
                                        self.draft_config.clone(),
                                    ));
                                }
                                Err(err) => {
                                    anistream_core::log_warn!(
                                        LogCategory::System,
                                        "UI/ART",
                                        "Failed to save background art: {err}"
                                    );
                                    self.settings_status = Some((err.to_string(), true));
                                }
                            }
                        }
                    }
                });
        }
    }
}

impl eframe::App for AnistreamGuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_backend_events(ctx);
        self.handle_keyboard_shortcuts(ctx);

        self.render_top_bar(ctx);
        self.render_bottom_telemetry_dock(ctx);
        self.render_episodes_panel(ctx);
        self.render_main_list_panel(ctx);
        self.render_delete_confirmation_modal(ctx);
        self.scroll_to_selection = false;

        // When idle, UI avoids scheduling repaints (~0% CPU); during active work, cap at 4 Hz.
        let has_active_dl = self
            .library
            .iter()
            .any(|e| !e.paused && !e.is_completed());
        if self.active_stream.is_some()
            || has_active_dl
            || self.searching
            || self.opening_torrent
            || self.tracker_loading
            || self.tracker_connecting
            || self.mode == ViewMode::Debug
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let sent = self.cmd_tx.send(BackendCommand::Shutdown(ack_tx)).is_ok();
        self.rt_handle.block_on(async move {
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                if sent {
                    let _ = ack_rx.await;
                }
                anistream_core::cleanup_current_pid_session_caches().await;
            })
            .await;
        });
    }
}

fn settings_section_frame(palette: &AppPalette) -> egui::Frame {
    let r = palette.bg_recessed;
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(r.r(), r.g(), r.b(), 195))
        .stroke(border_stroke(palette.border))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(egui::Margin::same(8))
}

fn option_pill(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    label: &str,
    active: bool,
) -> egui::Response {
    let (bg, fg, border) = if active {
        (
            palette.bg_row_selected,
            palette.accent_amber,
            palette.accent_amber,
        )
    } else {
        (palette.bg_panel, palette.text_muted, palette.border)
    };
    ui.add(
        egui::Button::new(RichText::new(label).color(fg).small())
            .fill(bg)
            .stroke(border_stroke(border))
            .corner_radius(CornerRadius::ZERO)
            .min_size(Vec2::new(56.0, 22.0)),
    )
}

fn step_index(current: Option<usize>, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let cur = current.unwrap_or(0) as isize;
    let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
    Some(next)
}

fn mode_button(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    label: &str,
    active: bool,
) -> egui::Response {
    let (bg, fg, border) = if active {
        (
            palette.bg_row_selected,
            palette.accent_amber,
            palette.accent_amber,
        )
    } else {
        (palette.bg_recessed, palette.text_muted, palette.border)
    };
    ui.add(
        egui::Button::new(RichText::new(label).color(fg).strong())
            .fill(bg)
            .stroke(border_stroke(border))
            .corner_radius(CornerRadius::ZERO)
            .min_size(Vec2::new(82.0, 22.0)),
    )
}

fn toggle_pill(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    label: &str,
    value: &mut bool,
    tooltip: &str,
) {
    let (bg, fg, border) = if *value {
        (
            palette.bg_row_selected,
            palette.accent_cyan,
            palette.accent_cyan,
        )
    } else {
        (palette.bg_recessed, palette.text_muted, palette.border)
    };
    let resp = ui
        .add(
            egui::Button::new(RichText::new(label).color(fg).small())
                .fill(bg)
                .stroke(border_stroke(border))
                .corner_radius(CornerRadius::ZERO)
                .min_size(Vec2::new(46.0, 22.0)),
        )
        .on_hover_text(tooltip);
    if resp.clicked() {
        *value = !*value;
    }
}

fn draw_hline(ui: &mut egui::Ui, color: Color32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 2.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, border_stroke(color));
}

#[derive(Clone, Copy)]
enum BadgeTone {
    Amber,
    Cyan,
    Green,
    Muted,
}

impl BadgeTone {
    fn color(self, palette: &AppPalette) -> Color32 {
        match self {
            Self::Amber => palette.accent_amber,
            Self::Cyan => palette.accent_cyan,
            Self::Green => palette.accent_green,
            Self::Muted => palette.text_muted,
        }
    }
}

fn extract_torrent_badges(item: &TorrentResult) -> Vec<(&'static str, BadgeTone)> {
    let lower = item.title.to_ascii_lowercase();
    let mut badges = Vec::with_capacity(4);

    if item.has_russian
        || lower.contains("rus")
        || anistream_core::RU_VOICEOVER_KEYWORDS
            .iter()
            .any(|kw| lower.contains(kw))
    {
        badges.push(("RUS", BadgeTone::Amber));
    } else if lower.contains("sub") || lower.contains(anistream_core::RU_SUB_KEYWORD) {
        badges.push(("SUB", BadgeTone::Cyan));
    } else if lower.contains("jap")
        || lower.contains("jpn")
        || lower.contains("bdmv")
        || lower.contains("raw")
    {
        badges.push(("JAP", BadgeTone::Muted));
    }

    if lower.contains("2160p") || lower.contains("4k") {
        badges.push(("2160p", BadgeTone::Green));
    } else if lower.contains("1080p") {
        badges.push(("1080p", BadgeTone::Cyan));
    } else if lower.contains("720p") {
        badges.push(("720p", BadgeTone::Muted));
    }

    if lower.contains("hevc")
        || lower.contains("x265")
        || lower.contains("h265")
        || lower.contains("h.265")
    {
        badges.push(("HEVC", BadgeTone::Green));
    } else if lower.contains("10bit")
        || lower.contains("10-bit")
        || lower.contains("ma10p")
        || lower.contains("hi10p")
    {
        badges.push(("10bit", BadgeTone::Amber));
    }

    badges.push(if item.is_single_episode {
        ("1EP", BadgeTone::Muted)
    } else {
        ("PACK", BadgeTone::Cyan)
    });

    badges
}

fn draw_torrents_header(ui: &mut egui::Ui, palette: &AppPalette, t: &Texts) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!(
                "{:<10} {:>5}  {:>8}  {:<21} {}",
                t.col_src, t.col_seeds, t.col_size, t.col_tags, t.col_title
            ))
            .color(palette.text_muted)
            .small(),
        );
    });
}

fn draw_torrent_row(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    idx: usize,
    item: &TorrentResult,
    selected: bool,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::click());
    let bg = row_bg(palette, idx, selected, resp.hovered());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, bg);
    if selected {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::ZERO,
            border_stroke(palette.accent_amber),
            egui::StrokeKind::Inside,
        );
    }

    let font = egui::FontId::new(12.5, egui::FontFamily::Monospace);
    let badge_font = egui::FontId::new(10.5, egui::FontFamily::Monospace);
    let src_clean = truncate_chars(item.tracker.trim_matches(['[', ']']), 10);
    let seeds_str = format!("{:>5}", item.seeders);
    let size_str = format!("{:>8}", item.formatted_size());
    let badges = extract_torrent_badges(item);

    let seeds_color = if item.seeders >= 50 {
        palette.accent_green
    } else if item.seeders >= 5 {
        palette.accent_amber
    } else {
        palette.text_muted
    };

    let mut x = rect.left() + 6.0;
    let y = rect.center().y;
    let painter = ui.painter();

    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        format!("{src_clean:<10}"),
        font.clone(),
        palette.accent_cyan,
    );
    x += 82.0;

    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        seeds_str,
        font.clone(),
        seeds_color,
    );
    x += 46.0;

    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        size_str,
        font,
        palette.text_muted,
    );
    x += 72.0;

    let badges_end = (x + 172.0).min(rect.right() - 80.0);
    let mut bx = x;
    for (badge_text, tone) in badges {
        let pill_w = badge_text.chars().count() as f32 * 6.5 + 8.0;
        if bx + pill_w > badges_end {
            break;
        }
        let badge_rect = egui::Rect::from_min_size(
            egui::pos2(bx, y - 7.5),
            Vec2::new(pill_w, 15.0),
        );
        let badge_color = tone.color(palette);
        painter.rect_filled(badge_rect, CornerRadius::ZERO, palette.bg_recessed);
        painter.rect_stroke(
            badge_rect,
            CornerRadius::ZERO,
            border_stroke(badge_color),
            egui::StrokeKind::Inside,
        );
        painter.text(
            badge_rect.center(),
            egui::Align2::CENTER_CENTER,
            badge_text,
            badge_font.clone(),
            badge_color,
        );
        bx += pill_w + 4.0;
    }

    let title_left = badges_end.max(bx) + 6.0;
    let title_resp = if rect.right() - title_left > 24.0 {
        let title_rect = egui::Rect::from_min_max(
            egui::pos2(title_left, rect.top() + 2.0),
            egui::pos2(rect.right() - 6.0, rect.bottom() - 2.0),
        );
        Some(
            ui.put(
                title_rect,
                egui::Label::new(RichText::new(&item.title).color(palette.text_primary))
                    .truncate()
                    .selectable(false)
                    .sense(Sense::click()),
            ),
        )
    } else {
        None
    };

    let combined = match title_resp {
        Some(tr) => resp.union(tr),
        None => resp,
    };
    combined.on_hover_text(&item.title)
}

struct HistoryRowOutput {
    row_response: egui::Response,
    open_anime_id: Option<u64>,
}

fn draw_history_row(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    idx: usize,
    entry: &WatchEntry,
    selected: bool,
    open_hint: &str,
) -> HistoryRowOutput {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::click());
    let bg = row_bg(palette, idx, selected, resp.hovered());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, bg);
    if selected {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::ZERO,
            border_stroke(palette.accent_amber),
            egui::StrokeKind::Inside,
        );
    }

    let (badge, badge_color) = match entry.episodes.get(&entry.last_file_name) {
        Some(p) if p.completed => ("[✓]".to_owned(), palette.accent_green),
        Some(p) if p.position_secs > 0.0 => {
            let txt = if p.duration_secs > 0.0 {
                format!(
                    "[{}/{}]",
                    format_duration(p.position_secs),
                    format_duration(p.duration_secs)
                )
            } else {
                format!("[{}]", format_duration(p.position_secs))
            };
            (txt, palette.accent_amber)
        }
        _ => ("[NEW]".to_owned(), palette.accent_cyan),
    };

    let font = egui::FontId::new(12.5, egui::FontFamily::Monospace);
    let mut x = rect.left() + 6.0;
    let y = rect.center().y;
    let painter = ui.painter();

    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        format!("{badge:<13}"),
        font,
        badge_color,
    );
    x += 110.0;

    let display_line = format!(
        "{} — {}",
        entry.torrent_title,
        basename(&entry.last_file_name)
    );
    let hover_full = format!("{}\n{}", entry.torrent_title, entry.last_file_name);
    let right_pad = if entry.anime_id.is_some() { 32.0 } else { 6.0 };

    let title_resp = if rect.right() - x > right_pad + 18.0 {
        let title_rect = egui::Rect::from_min_max(
            egui::pos2(x, rect.top() + 2.0),
            egui::pos2(rect.right() - right_pad, rect.bottom() - 2.0),
        );
        Some(
            ui.put(
                title_rect,
                egui::Label::new(RichText::new(display_line).color(palette.text_primary))
                    .truncate()
                    .selectable(false)
                    .sense(Sense::click()),
            ),
        )
    } else {
        None
    };

    let mut open_anime_id = None;
    if let Some(aid) = entry.anime_id
        && rect.right() - rect.left() > 40.0
    {
        let link_rect = egui::Rect::from_min_max(
            egui::pos2(rect.right() - 28.0, rect.top() + 2.0),
            egui::pos2(rect.right() - 4.0, rect.bottom() - 2.0),
        );
        let link_btn = egui::Button::new(
            RichText::new("↗")
                .color(palette.accent_cyan)
                .small()
                .strong(),
        )
        .fill(palette.bg_recessed)
        .stroke(border_stroke(palette.accent_cyan))
        .corner_radius(CornerRadius::ZERO);
        if ui
            .put(link_rect, link_btn)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(open_hint)
            .clicked()
        {
            open_anime_id = Some(aid);
        }
    }

    let combined = match title_resp {
        Some(tr) => resp.union(tr),
        None => resp,
    };
    HistoryRowOutput {
        row_response: combined.on_hover_text(hover_full),
        open_anime_id,
    }
}

fn draw_episode_row(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    idx: usize,
    ep: &anistream_core::EpisodeFile,
    progress: Option<&EpisodeProgress>,
    selected: bool,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::click());
    let bg = row_bg(palette, idx, selected, resp.hovered());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, bg);
    if selected {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::ZERO,
            border_stroke(palette.accent_amber),
            egui::StrokeKind::Inside,
        );
    }

    let ep_tag = match ep.episode_number {
        Some(n) if (n.fract()).abs() < f32::EPSILON => format!("EP{:>02}", n as u32),
        Some(n) => format!("EP{:>4.1}", n),
        None => "VID ".to_owned(),
    };

    let (prog_str, prog_color) = match progress {
        Some(p) if p.completed => ("[✓]".to_owned(), palette.accent_green),
        Some(p) if p.position_secs > 0.0 => {
            let txt = if p.duration_secs > 0.0 {
                format!(
                    "[{}/{}]",
                    format_duration(p.position_secs),
                    format_duration(p.duration_secs)
                )
            } else {
                format!("[{}]", format_duration(p.position_secs))
            };
            (txt, palette.accent_amber)
        }
        _ => (String::new(), palette.text_muted),
    };

    let font = egui::FontId::new(12.5, egui::FontFamily::Monospace);
    let mut x = rect.left() + 6.0;
    let y = rect.center().y;
    let painter = ui.painter();

    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        ep_tag,
        font.clone(),
        palette.accent_cyan,
    );
    x += 46.0;

    if !prog_str.is_empty() {
        painter.text(
            egui::pos2(x, y),
            egui::Align2::LEFT_CENTER,
            format!("{prog_str:<13}"),
            font.clone(),
            prog_color,
        );
    }
    x += 108.0;

    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        format!("{:>8}", ep.formatted_size()),
        font,
        palette.text_muted,
    );
    x += 72.0;

    let title_resp = if rect.right() - x > 20.0 {
        let title_rect = egui::Rect::from_min_max(
            egui::pos2(x, rect.top() + 2.0),
            egui::pos2(rect.right() - 6.0, rect.bottom() - 2.0),
        );
        Some(
            ui.put(
                title_rect,
                egui::Label::new(
                    RichText::new(basename(&ep.name)).color(palette.text_primary),
                )
                .truncate()
                .selectable(false)
                .sense(Sense::click()),
            ),
        )
    } else {
        None
    };

    let combined = match title_resp {
        Some(tr) => resp.union(tr),
        None => resp,
    };
    combined.on_hover_text(&ep.name)
}

#[allow(clippy::too_many_arguments)]
fn render_track_selector(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    label: &str,
    combo_id: &str,
    builtin_label: &str,
    tracks: &[ExternalTrack],
    preferred_label: Option<&str>,
    selected_id: &mut Option<usize>,
) {
    let matched_pref_id = preferred_label
        .and_then(|pref| match_preferred_track(tracks, pref))
        .map(|t| t.file_id);

    ui.horizontal(|ui| {
        ui.label(RichText::new(label).color(palette.text_muted).small());
        let combo_w = (ui.available_width() - 6.0).max(80.0);
        let max_sel_chars = ((combo_w - 28.0) / 7.5).max(12.0) as usize;
        let (selected_text, hover_full) = match *selected_id {
            Some(id) => tracks
                .iter()
                .find(|t| t.file_id == id)
                .map(|t| (truncate_chars(&t.label, max_sel_chars), Some(t.name.as_str())))
                .unwrap_or_else(|| (truncate_chars(builtin_label, max_sel_chars), None)),
            None => (truncate_chars(builtin_label, max_sel_chars), None),
        };

        let combo_resp = egui::ComboBox::from_id_salt(combo_id)
            .selected_text(selected_text)
            .width(combo_w)
            .show_ui(ui, |ui| {
                ui.set_max_width(combo_w);
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                ui.selectable_value(selected_id, None, builtin_label);
                for track in tracks {
                    let is_pref = matched_pref_id == Some(track.file_id);
                    let item_text = if is_pref {
                        format!(
                            "★ {} [{}]",
                            truncate_chars(&track.label, max_sel_chars.saturating_sub(10).max(12)),
                            track.formatted_size()
                        )
                    } else {
                        format!(
                            "{} [{}]",
                            truncate_chars(&track.label, max_sel_chars.saturating_sub(8).max(12)),
                            track.formatted_size()
                        )
                    };
                    ui.selectable_value(selected_id, Some(track.file_id), item_text)
                        .on_hover_text(&track.name);
                }
            })
            .response;
        if let Some(full) = hover_full {
            combo_resp.on_hover_text(full);
        }
    });
}

fn format_short_ep_tag(ep: &anistream_core::EpisodeFile) -> String {
    match ep.episode_number {
        Some(n) if (n.fract()).abs() < f32::EPSILON => format!("Ep {:>02}", n as u32),
        Some(n) => format!("Ep {:.1}", n),
        None => "Video".to_owned(),
    }
}

fn draw_piece_map(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    width: f32,
    height: f32,
    piece_map: &[PieceBucketState],
    playback: Option<PlaybackSnapshot>,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::ZERO, palette.bg_deep);

    let count = piece_map.len().max(1);
    let inner_rect = rect.shrink(1.0);
    let cell_step = inner_rect.width() / count as f32;

    for (idx, state) in piece_map.iter().enumerate() {
        let x0 = inner_rect.left() + idx as f32 * cell_step;
        let x1 = inner_rect.left() + (idx + 1) as f32 * cell_step;
        let gap = if cell_step >= 4.0 { 1.0 } else { 0.0 };
        let cell_rect = egui::Rect::from_min_max(
            egui::pos2(x0, inner_rect.top()),
            egui::pos2((x1 - gap).max(x0 + 1.0), inner_rect.bottom()),
        );
        let fill = match state {
            PieceBucketState::Downloaded => palette.accent_green,
            PieceBucketState::Partial => palette.accent_amber,
            PieceBucketState::Empty => palette.bg_recessed,
        };
        painter.rect_filled(cell_rect, CornerRadius::ZERO, fill);
    }

    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        border_stroke(palette.border),
        egui::StrokeKind::Inside,
    );

    if let Some(snap) = playback
        && snap.duration_secs > 0.0
    {
        let ratio = (snap.position_secs / snap.duration_secs).clamp(0.0, 1.0) as f32;
        let px = inner_rect.left() + inner_rect.width() * ratio;
        painter.line_segment(
            [
                egui::pos2(px, rect.top() - 1.0),
                egui::pos2(px, rect.bottom() + 1.0),
            ],
            egui::Stroke::new(2.0_f32, palette.accent_cyan),
        );
    }
}

fn draw_progress_bar(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    width: f32,
    height: f32,
    fraction: f32,
    text: &str,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::ZERO, palette.bg_recessed);

    let clamped = fraction.clamp(0.0, 1.0);
    if clamped > 0.0 {
        let mut fill_rect = rect;
        fill_rect.set_width(rect.width() * clamped);
        painter.rect_filled(fill_rect, CornerRadius::ZERO, palette.progress_fill);
    }

    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        border_stroke(palette.border),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::new(11.5, egui::FontFamily::Monospace),
        palette.text_primary,
    );
}

struct LibraryRowOutput {
    row_response: egui::Response,
    open_anime_id: Option<u64>,
    pause_resume: Option<bool>,
    delete_clicked: bool,
}

fn active_module_frame(palette: &AppPalette, active: bool) -> egui::Frame {
    let mut frame = module_frame(palette);
    if active {
        frame.stroke = border_stroke(palette.accent_amber);
    }
    frame
}

fn draw_library_entry_row(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    idx: usize,
    entry: &LibraryEntry,
    live: Option<&DownloadLiveStats>,
    selected: bool,
    open_hint: &str,
) -> LibraryRowOutput {
    let mut open_anime_id = None;
    let mut pause_resume = None;
    let mut delete_clicked = false;
    let frame_bg = row_bg(palette, idx, selected, false);
    let border = if selected {
        palette.accent_amber
    } else {
        palette.border
    };

    let mut select_click_resp: Option<egui::Response> = None;

    let frame_resp = egui::Frame::new()
        .fill(frame_bg)
        .stroke(border_stroke(border))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(egui::Margin::same(6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let completed = entry.is_completed();
            let ratio = entry.progress_ratio();
            let downloaded = entry.downloaded_bytes();
            let total = entry.total_bytes();
            let state_label = if completed {
                "DONE"
            } else if entry.paused {
                "PAUSED"
            } else {
                live.map(|l| l.state_label.as_str()).unwrap_or("QUEUED")
            };
            let state_color = match state_label {
                "DONE" => palette.accent_green,
                "PAUSED" => palette.accent_amber,
                "ERR" => palette.accent_red,
                _ => palette.accent_cyan,
            };

            ui.horizontal(|ui| {
                let state_resp = ui.add(
                    egui::Label::new(
                        RichText::new(format!("[{state_label}]"))
                            .color(state_color)
                            .strong(),
                    )
                    .sense(Sense::click()),
                );
                let mut reserved_right = if completed { 72.0 } else { 142.0 };
                if entry.anime_id.is_some() {
                    reserved_right += 30.0;
                }
                let title_max_w = (ui.available_width() - reserved_right).max(60.0);
                let title_resp = ui
                    .allocate_ui_with_layout(
                        Vec2::new(title_max_w, 18.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&entry.title)
                                        .color(palette.text_primary)
                                        .strong(),
                                )
                                .truncate()
                                .selectable(false)
                                .sense(Sense::click()),
                            )
                            .on_hover_text(&entry.title)
                        },
                    )
                    .inner;

                select_click_resp = Some(state_resp.union(title_resp));

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let del_btn = egui::Button::new(
                        RichText::new("DELETE").color(palette.accent_red).small(),
                    )
                    .fill(palette.bg_recessed)
                    .stroke(border_stroke(palette.accent_red))
                    .corner_radius(CornerRadius::ZERO);
                    if ui.add(del_btn).clicked() {
                        delete_clicked = true;
                    }

                    if !completed {
                        let pause_target = !entry.paused;
                        let btn_text = if entry.paused { "RESUME" } else { "PAUSE" };
                        let btn_color = if entry.paused {
                            palette.accent_green
                        } else {
                            palette.accent_amber
                        };
                        let pr_btn = egui::Button::new(
                            RichText::new(btn_text).color(btn_color).small(),
                        )
                        .fill(palette.bg_recessed)
                        .stroke(border_stroke(btn_color))
                        .corner_radius(CornerRadius::ZERO);
                        if ui.add(pr_btn).clicked() {
                            pause_resume = Some(pause_target);
                        }
                    }

                    if let Some(aid) = entry.anime_id {
                        let link_btn = egui::Button::new(
                            RichText::new("↗")
                                .color(palette.accent_cyan)
                                .small()
                                .strong(),
                        )
                        .fill(palette.bg_recessed)
                        .stroke(border_stroke(palette.accent_cyan))
                        .corner_radius(CornerRadius::ZERO);
                        if ui
                            .add(link_btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(open_hint)
                            .clicked()
                        {
                            open_anime_id = Some(aid);
                        }
                    }
                });
            });

            ui.add_space(4.0);

            ui.horizontal(|ui| {
                let speed_info = if let Some(l) = live
                    && !completed
                    && !entry.paused
                {
                    let bps = (l.download_mbps.max(0.0) * 1_048_576.0) as u64;
                    format!("SPD:{}/s P:{}", format_bytes(bps), l.peers)
                } else {
                    format!("{} EP", entry.episodes.len())
                };
                let bar_label = format!(
                    "{} / {} ({:.1}%) • {}",
                    format_bytes(downloaded),
                    format_bytes(total),
                    ratio * 100.0,
                    speed_info
                );
                let bar_w = ui.available_width().max(120.0);
                draw_progress_bar(ui, palette, bar_w, 14.0, ratio, &bar_label);
            });
        })
        .response;

    LibraryRowOutput {
        row_response: select_click_resp.unwrap_or(frame_resp),
        open_anime_id,
        pause_resume,
        delete_clicked,
    }
}

fn draw_library_episode_row(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    idx: usize,
    ep: &LibraryEpisode,
    watch_progress: Option<&EpisodeProgress>,
    selected: bool,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::click());
    let bg = row_bg(palette, idx, selected, resp.hovered());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, bg);
    if selected {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::ZERO,
            border_stroke(palette.accent_amber),
            egui::StrokeKind::Inside,
        );
    }

    let ep_tag = match ep.episode_number {
        Some(n) if (n.fract()).abs() < f32::EPSILON => format!("EP{:>02}", n as u32),
        Some(n) => format!("EP{:>4.1}", n),
        None => "VID ".to_owned(),
    };

    let (dl_str, dl_color) = if ep.is_downloaded {
        ("[DL:100%]".to_owned(), palette.accent_green)
    } else {
        (
            format!("[DL:{:>3.0}%]", ep.progress_ratio() * 100.0),
            palette.accent_cyan,
        )
    };

    let (watch_str, watch_color) = match watch_progress {
        Some(p) if p.completed => ("[✓]".to_owned(), palette.accent_green),
        Some(p) if p.position_secs > 0.0 => (
            format!("[{}]", format_duration(p.position_secs)),
            palette.accent_amber,
        ),
        _ => (String::new(), palette.text_muted),
    };

    let font = egui::FontId::new(12.5, egui::FontFamily::Monospace);
    let mut x = rect.left() + 6.0;
    let y = rect.center().y;
    let painter = ui.painter();

    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        ep_tag,
        font.clone(),
        palette.accent_cyan,
    );
    x += 44.0;

    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        format!("{dl_str:<10}"),
        font.clone(),
        dl_color,
    );
    x += 80.0;

    if !watch_str.is_empty() {
        painter.text(
            egui::pos2(x, y),
            egui::Align2::LEFT_CENTER,
            format!("{watch_str:<8}"),
            font.clone(),
            watch_color,
        );
    }
    x += 66.0;

    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        format!("{:>8}", format_bytes(ep.size_bytes)),
        font,
        palette.text_muted,
    );
    x += 72.0;

    let title_resp = if rect.right() - x > 20.0 {
        let title_rect = egui::Rect::from_min_max(
            egui::pos2(x, rect.top() + 2.0),
            egui::pos2(rect.right() - 6.0, rect.bottom() - 2.0),
        );
        Some(
            ui.put(
                title_rect,
                egui::Label::new(
                    RichText::new(basename(&ep.file_name)).color(palette.text_primary),
                )
                .truncate()
                .selectable(false)
                .sense(Sense::click()),
            ),
        )
    } else {
        None
    };

    let combined = match title_resp {
        Some(tr) => resp.union(tr),
        None => resp,
    };
    combined.on_hover_text(&ep.file_name)
}

fn row_bg(palette: &AppPalette, idx: usize, selected: bool, hovered: bool) -> Color32 {
    if selected {
        palette.bg_row_selected
    } else if hovered {
        palette.bg_row_hover
    } else if idx % 2 == 1 {
        let c = palette.bg_row_alt;
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 155)
    } else {
        Color32::TRANSPARENT
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn short_error_badge(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    for code in ["401", "403", "404", "429", "500", "502", "503", "504"] {
        if lower.contains(code) {
            return format!("ERR {code}");
        }
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "TIMEOUT".to_owned();
    }
    "ERR".to_owned()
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
