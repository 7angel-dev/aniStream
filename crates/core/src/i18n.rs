use serde::{Deserialize, Serialize};

/// Supported UI languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppLanguage {
    Ru,
    En,
}

impl AppLanguage {
    pub fn code(self) -> &'static str {
        match self {
            Self::Ru => "ru",
            Self::En => "en",
        }
    }

    pub fn pill_label(self) -> &'static str {
        match self {
            Self::Ru => "RU",
            Self::En => "EN",
        }
    }

    pub fn from_lang_tag(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if lower == "ru" || lower.starts_with("ru_") || lower.starts_with("ru-") {
            Self::Ru
        } else {
            Self::En
        }
    }

    /// Detects the initial language from `LC_ALL` / `LC_MESSAGES` / `LANG`.
    pub fn detect_from_env() -> Self {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("C") {
                    return Self::from_lang_tag(trimmed);
                }
            }
        }
        Self::En
    }

    pub fn texts(self) -> &'static Texts {
        texts_for(self)
    }
}

impl Default for AppLanguage {
    fn default() -> Self {
        Self::detect_from_env()
    }
}

/// Static dictionary of all user-facing strings (GUI + CLI).
#[derive(Debug, Clone, Copy)]
pub struct Texts {
    // Top bar and navigation
    pub tab_search: &'static str,
    pub tab_history: &'static str,
    pub tab_library: &'static str,
    pub tab_settings: &'static str,
    pub settings_tooltip: &'static str,
    pub search_hint: &'static str,
    pub btn_search: &'static str,
    pub raw_tooltip: &'static str,
    pub single_ep_tooltip: &'static str,
    pub player_badge_prefix: &'static str,
    pub player_toggle_tooltip: &'static str,
    pub ready_suffix: &'static str,
    pub initial_shortcuts_hint: &'static str,

    // Panel and table headers
    pub hdr_torrents: &'static str,
    pub hdr_history: &'static str,
    pub hdr_library: &'static str,
    pub hdr_episodes_tracks: &'static str,
    pub hdr_offline_episodes: &'static str,
    pub hdr_list_suffix: &'static str,
    pub col_src: &'static str,
    pub col_seeds: &'static str,
    pub col_size: &'static str,
    pub col_tags: &'static str,
    pub col_title: &'static str,
    pub col_state: &'static str,
    pub col_ep: &'static str,
    pub col_scr: &'static str,
    pub col_status_actions: &'static str,
    pub col_status_title_ep: &'static str,

    // Empty states and loading progress
    pub empty_searching: &'static str,
    pub empty_enter_query: &'static str,
    pub empty_history: &'static str,
    pub empty_library: &'static str,
    pub empty_loading_meta: &'static str,
    pub empty_select_torrent: &'static str,
    pub empty_select_library: &'static str,
    pub empty_no_episodes_in_entry: &'static str,
    pub empty_tracker_loading: &'static str,
    pub empty_tracker_list: &'static str,
    pub tracker_not_connected_banner: &'static str,
    pub btn_open_tracker_settings: &'static str,

    // Episode and library controls
    pub audio_label: &'static str,
    pub subs_label: &'static str,
    pub builtin_audio_only: &'static str,
    pub no_external_subs: &'static str,
    pub btn_resume: &'static str,
    pub btn_from_zero: &'static str,
    pub btn_play_next: &'static str,
    pub btn_play: &'static str,
    pub btn_download_ep: &'static str,
    pub btn_download_ep_tip: &'static str,
    pub btn_download_all: &'static str,
    pub btn_download_all_tip: &'static str,
    pub btn_refresh: &'static str,
    pub btn_loading: &'static str,
    pub btn_find_torrent: &'static str,
    pub btn_plus_one_ep: &'static str,
    pub btn_minus_one_ep: &'static str,
    pub btn_reset_ep: &'static str,
    pub btn_bind: &'static str,
    pub btn_pause: &'static str,
    pub btn_resume_dl: &'static str,
    pub btn_delete: &'static str,
    pub btn_cancel: &'static str,
    pub offline_waiting_file: &'static str,
    pub offline_ready_badge: &'static str,
    pub offline_dl_badge: &'static str,

    // Bottom telemetry dock
    pub dock_offline: &'static str,
    pub dock_stream: &'static str,
    pub dock_stop: &'static str,
    pub dock_copy_path: &'static str,
    pub dock_copy_url: &'static str,
    pub dock_ipc_waiting: &'static str,
    pub dock_local_playback: &'static str,
    pub dock_pieces: &'static str,
    pub msg_copied_local_path: &'static str,
    pub msg_copied_stream_url: &'static str,

    // Tracker anime list statuses
    pub status_watching: &'static str,
    pub status_planned: &'static str,
    pub status_completed: &'static str,
    pub status_on_hold: &'static str,
    pub status_dropped: &'static str,
    pub status_rewatching: &'static str,
    pub status_all: &'static str,

    // Settings sections and fields
    pub hdr_settings: &'static str,
    pub btn_close_settings: &'static str,
    pub btn_save_apply: &'static str,
    pub btn_saving: &'static str,
    pub btn_reset_defaults: &'static str,
    pub sec_appearance: &'static str,
    pub lbl_theme: &'static str,
    pub lbl_language: &'static str,
    pub lbl_bg_art: &'static str,
    pub lbl_bg_art_none: &'static str,
    pub lbl_bg_art_tone: &'static str,
    pub lbl_bg_art_darker: &'static str,
    pub lbl_bg_art_lighter: &'static str,
    pub lbl_bg_art_strength: &'static str,
    pub lbl_bg_art_scale: &'static str,
    pub btn_open_folder: &'static str,
    pub hdr_add_art: &'static str,
    pub lbl_art_name: &'static str,
    pub hint_art_paste: &'static str,
    pub btn_save_art: &'static str,
    pub msg_art_saved: &'static str,
    pub msg_art_empty: &'static str,
    pub sec_playback: &'static str,
    pub lbl_player: &'static str,
    pub lbl_audio_lang: &'static str,
    pub lbl_sub_lang: &'static str,
    pub lbl_library_dir: &'static str,
    pub btn_default: &'static str,
    pub chk_disable_upload: &'static str,
    pub sec_sources: &'static str,
    pub chk_enable_nyaa: &'static str,
    pub chk_enable_anilibria: &'static str,
    pub lbl_jacred_url: &'static str,
    pub lbl_jacred_key: &'static str,
    pub lbl_nyaa_url: &'static str,
    pub lbl_proxy_url: &'static str,
    pub sec_tracker: &'static str,
    pub lbl_active_tracker: &'static str,
    pub badge_connected: &'static str,
    pub badge_not_connected: &'static str,
    pub btn_logout: &'static str,

    // Shikimori onboarding wizard
    pub shiki_builtin_keys_hint: &'static str,
    pub shiki_btn_create_app: &'static str,
    pub shiki_step1_hint: &'static str,
    pub shiki_step2_redirect: &'static str,
    pub shiki_step2_scope: &'static str,
    pub shiki_hint_builtin_id: &'static str,
    pub shiki_hint_custom_id: &'static str,
    pub shiki_hint_builtin_secret: &'static str,
    pub shiki_hint_custom_secret: &'static str,

    // MyAnimeList (PKCE) onboarding wizard
    pub mal_builtin_keys_hint: &'static str,
    pub mal_btn_create_app: &'static str,
    pub mal_step1_hint: &'static str,
    pub mal_hint_builtin_id: &'static str,
    pub mal_hint_custom_id: &'static str,
    pub mal_toggle_secret: &'static str,
    pub mal_lbl_client_secret_opt: &'static str,
    pub mal_hint_secret: &'static str,
    pub mal_step3_hint: &'static str,
    pub mal_step4_hint: &'static str,
    pub mal_auth_success_open: &'static str,

    // Shared OAuth wizard controls
    pub btn_copy_uri: &'static str,
    pub btn_copied: &'static str,
    pub btn_get_auth_code: &'static str,
    pub shiki_step3_hint: &'static str,
    pub lbl_auth_code: &'static str,
    pub shiki_code_hint: &'static str,
    pub btn_connect: &'static str,
    pub btn_connecting: &'static str,
    pub shiki_auth_success_open: &'static str,

    // Delete confirmation modal
    pub modal_confirm_delete: &'static str,
    pub modal_delete_entry: &'static str,
    pub modal_delete_episode: &'static str,
    pub modal_delete_entry_files: &'static str,
    pub modal_delete_ep_files: &'static str,

    // GUI/Backend status and error messages
    pub msg_config_saved: &'static str,
    pub msg_reset_defaults: &'static str,
    pub msg_invalid_anime_id: &'static str,
    pub msg_bind_id_ok: &'static str,
    pub msg_enter_search_query: &'static str,
    pub msg_no_open_torrent: &'static str,
    pub msg_added_to_library: &'static str,
    pub msg_playback_stopped: &'static str,
    pub msg_connecting_torrent: &'static str,
    pub msg_connect_tracker_in_settings: &'static str,
    pub msg_tracker_not_connected: &'static str,
    pub msg_tracker_no_regression: &'static str,
    pub msg_tracker_queued_offline: &'static str,
    pub msg_tracker_synced: &'static str,
    pub msg_tracker_sync_error: &'static str,
    pub msg_tracker_logged_out: &'static str,
    pub msg_tracker_connected: &'static str,
    pub msg_score_updated: &'static str,
    pub msg_invalid_score: &'static str,
    pub hint_open_on_mal: &'static str,
    pub hint_open_on_shiki: &'static str,

    // OAuth error messages (Shikimori / MAL)
    pub err_oauth_redirect_shiki: &'static str,
    pub err_oauth_scope_shiki: &'static str,
    pub err_oauth_expired: &'static str,
    pub err_oauth_invalid_client: &'static str,
    pub err_oauth_forbidden: &'static str,
    pub err_oauth_missing_shiki_keys: &'static str,
    pub err_oauth_missing_mal_id: &'static str,
    pub err_oauth_missing_code: &'static str,
    pub err_oauth_mal_access_denied: &'static str,
    pub err_oauth_prefix: &'static str,

    // CLI prompts and status labels
    pub cli_search_prompt: &'static str,
    pub cli_loading_list: &'static str,
    pub cli_empty_list: &'static str,
    pub cli_select_from_list: &'static str,
    pub cli_history_empty: &'static str,
    pub cli_continue_prompt: &'static str,
    pub cli_select_torrent: &'static str,
    pub cli_select_episode: &'static str,
    pub cli_select_audio: &'static str,
    pub cli_select_subs: &'static str,
    pub cli_nothing_found: &'static str,
    pub cli_connecting_torrent: &'static str,
    pub cli_saved_to: &'static str,
    pub cli_cache_cleaned: &'static str,
    pub cli_auth_not_connected: &'static str,
    pub cli_auth_quick_3_steps: &'static str,
    pub cli_auth_done: &'static str,
    pub cli_auth_next_list: &'static str,
}

pub fn texts_for(lang: AppLanguage) -> &'static Texts {
    match lang {
        AppLanguage::Ru => &TEXTS_RU,
        AppLanguage::En => &TEXTS_EN,
    }
}

pub const TEXTS_RU: Texts = Texts {
    tab_search: "ПОИСК",
    tab_history: "ИСТОРИЯ (-c)",
    tab_library: "БИБЛИОТЕКА",
    tab_settings: "НАСТРОЙКИ",
    settings_tooltip: "Настройки (Ctrl+, / Cmd+,)",
    search_hint: "Поиск аниме (Ctrl+F / '/')...",
    btn_search: "НАЙТИ",
    raw_tooltip: "Без резолвера метаданных",
    single_ep_tooltip: "Показывать одиночные серии",
    player_badge_prefix: "ПЛЕЕР",
    player_toggle_tooltip: "Нажмите для переключения плеера",
    ready_suffix: "ГОТОВ",
    initial_shortcuts_hint: "Ctrl+F / '/' поиск • ↑↓ навигация • Tab смена панели • Ctrl+, настройки",

    hdr_torrents: "// РАЗДАЧИ",
    hdr_history: "// ИСТОРИЯ ПРОСМОТРА",
    hdr_library: "// ОФЛАЙН-БИБЛИОТЕКА",
    hdr_episodes_tracks: "// СЕРИИ И ДОРОЖКИ",
    hdr_offline_episodes: "// СЕРИИ В БИБЛИОТЕКЕ",
    hdr_list_suffix: "СПИСОК",
    col_src: "ИСТ",
    col_seeds: "СИДЫ",
    col_size: "РАЗМЕР",
    col_tags: "ТЕГИ",
    col_title: "НАЗВАНИЕ",
    col_state: "СТАТУС",
    col_ep: "СЕР",
    col_scr: "ОЦН",
    col_status_actions: "  СТАТУС / ДЕЙСТВИЯ",
    col_status_title_ep: "СТАТУС       НАЗВАНИЕ — ПОСЛЕДНЯЯ СЕРИЯ",

    empty_searching: "[ ПОИСК ПО ТРЕКЕРАМ... ]",
    empty_enter_query: "[ ВВЕДИТЕ ЗАПРОС ДЛЯ ПОИСКА ]",
    empty_history: "[ ИСТОРИЯ ПРОСМОТРА ПУСТА ]",
    empty_library: "[ БИБЛИОТЕКА ПУСТА — НАЖМИТЕ '⬇ СЕРИЮ' ИЛИ '⬇ ВСЁ' ]",
    empty_loading_meta: "[ ЗАГРУЗКА МЕТАДАННЫХ ТОРРЕНТА... ]",
    empty_select_torrent: "[ ВЫБЕРИТЕ РАЗДАЧУ В СПИСКЕ СЛЕВА ]",
    empty_select_library: "[ ВЫБЕРИТЕ ТАЙТЛ В БИБЛИОТЕКЕ ]",
    empty_no_episodes_in_entry: "[ НЕТ СЕРИЙ В ЗАПИСИ ]",
    empty_tracker_loading: "[ ЗАГРУЗКА СПИСКА... ]",
    empty_tracker_list: "[ В ЭТОМ СПИСКЕ ПУСТО ]",
    tracker_not_connected_banner: "АККАУНТ НЕ ПОДКЛЮЧЁН",
    btn_open_tracker_settings: "ОТКРЫТЬ НАСТРОЙКИ ТРЕКЕРА",

    audio_label: "ЗВУК:",
    subs_label: "СУБТ:",
    builtin_audio_only: "Только встроенные MKV",
    no_external_subs: "Без внешних субтитров",
    btn_resume: "▶ ПРОДОЛЖИТЬ",
    btn_from_zero: "С 0:00",
    btn_play_next: "▶ СЛЕДУЮЩАЯ",
    btn_play: "▶ СМОТРЕТЬ",
    btn_download_ep: "⬇ СЕРИЮ",
    btn_download_ep_tip: "Скачать выбранную серию + выбранные дорожки в БИБЛИОТЕКУ",
    btn_download_all: "⬇ ВСЁ",
    btn_download_all_tip: "Скачать все серии раздачи в БИБЛИОТЕКУ",
    btn_refresh: "ОБНОВИТЬ",
    btn_loading: "ЗАГРУЗКА...",
    btn_find_torrent: "НАЙТИ РАЗДАЧУ",
    btn_plus_one_ep: "+1 СЕР",
    btn_minus_one_ep: "-1 СЕР",
    btn_reset_ep: "СБРОС EP",
    btn_bind: "ПРИВЯЗАТЬ",
    btn_pause: "ПАУЗА",
    btn_resume_dl: "ВОЗОБНОВИТЬ",
    btn_delete: "УДАЛИТЬ",
    btn_cancel: "ОТМЕНА",
    offline_waiting_file: "Серия ещё скачивается. Дождитесь загрузки или выберите готовую.",
    offline_ready_badge: "ГОТОВО",
    offline_dl_badge: "КАЧАЕТСЯ",

    dock_offline: "// ОФЛАЙН",
    dock_stream: "// СТРИМ",
    dock_stop: "СТОП",
    dock_copy_path: "КОП. ПУТЬ",
    dock_copy_url: "КОП. URL",
    dock_ipc_waiting: "IPC: ОЖИДАНИЕ...",
    dock_local_playback: "ЛОКАЛЬНОЕ ВОСПРОИЗВЕДЕНИЕ",
    dock_pieces: "ЧАСТИ:",
    msg_copied_local_path: "Путь к локальному файлу скопирован",
    msg_copied_stream_url: "URL стрима скопирован",

    status_watching: "СМОТРЮ",
    status_planned: "В ПЛАНАХ",
    status_completed: "ПРОСМОТРЕНО",
    status_on_hold: "ОТЛОЖЕНО",
    status_dropped: "БРОШЕНО",
    status_rewatching: "ПЕРЕСМАТРИВАЮ",
    status_all: "ВСЕ",

    hdr_settings: "// НАСТРОЙКИ",
    btn_close_settings: "ЗАКРЫТЬ [Ctrl+,]",
    btn_save_apply: "СОХРАНИТЬ",
    btn_saving: "СОХРАНЕНИЕ...",
    btn_reset_defaults: "СБРОСИТЬ",
    sec_appearance: "// ВНЕШНИЙ ВИД",
    lbl_theme: "ТЕМА:           ",
    lbl_language: "ЯЗЫК (LANG):    ",
    lbl_bg_art: "ФОНОВЫЙ АРТ:    ",
    lbl_bg_art_none: "(не выбран)",
    lbl_bg_art_tone: "ТОН:            ",
    lbl_bg_art_darker: "ТЕМНЕЕ",
    lbl_bg_art_lighter: "СВЕТЛЕЕ",
    lbl_bg_art_strength: "ПЛОТНОСТЬ",
    lbl_bg_art_scale: "МАСШТАБ",
    btn_open_folder: "ПАПКА",
    hdr_add_art: "+ ДОБАВИТЬ АРТ",
    lbl_art_name: "ИМЯ:",
    hint_art_paste: "Вставьте ASCII или Unicode Braille арт (.txt)...",
    btn_save_art: "СОХРАНИТЬ АРТ",
    msg_art_saved: "Арт сохранён",
    msg_art_empty: "Вставьте текст арта перед сохранением.",
    sec_playback: "// ПЛЕЕР И ТОРРЕНТ",
    lbl_player: "ПЛЕЕР:          ",
    lbl_audio_lang: "ЯЗЫК ОЗВУЧКИ:   ",
    lbl_sub_lang: "ЯЗЫК СУБТИТРОВ: ",
    lbl_library_dir: "ПАПКА БИБЛ.:    ",
    btn_default: "ПО УМОЛЧ.",
    chk_disable_upload: "Отключить раздачу (no-seed)",
    sec_sources: "// ИСТОЧНИКИ РАЗДАЧ",
    chk_enable_nyaa: "Включить Nyaa",
    chk_enable_anilibria: "Включить AniLibria",
    lbl_jacred_url: "JACRED URL:     ",
    lbl_jacred_key: "JACRED API KEY: ",
    lbl_nyaa_url:   "NYAA URL:       ",
    lbl_proxy_url:  "ПРОКСИ URL:     ",
    sec_tracker: "// ТРЕКЕР",
    lbl_active_tracker: "АКТИВНЫЙ ТРЕКЕР:",
    badge_connected: "ПОДКЛЮЧЁН",
    badge_not_connected: "НЕ ПОДКЛЮЧЁН",
    btn_logout: "ВЫЙТИ",

    shiki_builtin_keys_hint: "★ В сборку вшиты ключи по умолчанию — можно сразу нажать «2. ПОЛУЧИТЬ КОД».",
    shiki_btn_create_app: "1. СОЗДАТЬ ПРИЛОЖЕНИЕ SHIKIMORI",
    shiki_step1_hint: "Создайте приложение на Shikimori (любое название).",
    shiki_step2_redirect: "Redirect URI:",
    shiki_step2_scope: "+ отметьте галочку «user_rates»",
    shiki_hint_builtin_id: "(используется встроенный ключ сборки)",
    shiki_hint_custom_id: "Application ID из Shikimori",
    shiki_hint_builtin_secret: "(встроенный секрет сборки)",
    shiki_hint_custom_secret: "Client Secret из Shikimori",

    mal_builtin_keys_hint: "★ В сборку вшит Client ID по умолчанию — можно сразу нажать «3. ПОЛУЧИТЬ КОД».",
    mal_btn_create_app: "1. СОЗДАТЬ ПРИЛОЖЕНИЕ MAL",
    mal_step1_hint: "Нажмите Create ID: App Type = Other, App Redirect URL = http://localhost",
    mal_hint_builtin_id: "(используется встроенный Client ID сборки)",
    mal_hint_custom_id: "Client ID из MyAnimeList API",
    mal_toggle_secret: "Client Secret (необязательно для App Type = Other)",
    mal_lbl_client_secret_opt: "CLIENT SECRET: ",
    mal_hint_secret: "Оставьте пустым для типа приложения Other",
    mal_step3_hint: "Автосохранит конфиг и откроет PKCE-страницу входа MAL.",
    mal_step4_hint: "Вставьте код или полную ссылку вида http://localhost/?code=...",
    mal_auth_success_open: "Конфиг сохранён. Разрешите доступ и вставьте код или URL редиректа ниже.",

    btn_copy_uri: "КОПИРОВАТЬ",
    btn_copied: "СКОПИРОВАНО!",
    btn_get_auth_code: "ПОЛУЧИТЬ КОД",
    shiki_step3_hint: "Автосохранит ключи и откроет страницу выдачи кода.",
    lbl_auth_code: "4. КОД / URL:  ",
    shiki_code_hint: "Вставьте одноразовый код...",
    btn_connect: "ПОДКЛЮЧИТЬ",
    btn_connecting: "ПОДКЛЮЧЕНИЕ...",
    shiki_auth_success_open: "Ключи сохранены. Подтвердите доступ в браузере и вставьте код ниже.",

    modal_confirm_delete: "ПОДТВЕРЖДЕНИЕ УДАЛЕНИЯ",
    modal_delete_entry: "Удалить тайтл из БИБЛИОТЕКИ?",
    modal_delete_episode: "Удалить серию из БИБЛИОТЕКИ?",
    modal_delete_entry_files: "Удалить скачанные файлы с диска",
    modal_delete_ep_files: "Удалить файл серии и дорожки с диска",

    msg_config_saved: "НАСТРОЙКИ СОХРАНЕНЫ",
    msg_reset_defaults: "Сброшено к значениям по умолчанию (нажмите СОХРАНИТЬ)",
    msg_invalid_anime_id: "Укажите числовой Anime ID (Shikimori / MAL)",
    msg_bind_id_ok: "Привязан Anime ID",
    msg_enter_search_query: "Введите поисковый запрос.",
    msg_no_open_torrent: "Нет открытой раздачи.",
    msg_added_to_library: "Добавлено в БИБЛИОТЕКУ",
    msg_playback_stopped: "Воспроизведение остановлено.",
    msg_connecting_torrent: "Подключение к раздаче...",
    msg_connect_tracker_in_settings: "Подключите аккаунт трекера в НАСТРОЙКАХ.",
    msg_tracker_not_connected: "Аккаунт трекера не подключён.",
    msg_tracker_no_regression: "откат серии пропущен (текущая серия",
    msg_tracker_queued_offline: "офлайн: серия сохранена в очередь pending_sync",
    msg_tracker_synced: "синхронизирован",
    msg_tracker_sync_error: "Ошибка синхронизации трекера",
    msg_tracker_logged_out: "Выход из аккаунта выполнен",
    msg_tracker_connected: "Аккаунт подключён",
    msg_score_updated: "Оценка обновлена",
    msg_invalid_score: "Оценка должна быть в диапазоне 0..=10 (0 = сбросить).",
    hint_open_on_mal: "Нажмите, чтобы открыть на MyAnimeList",
    hint_open_on_shiki: "Нажмите, чтобы открыть на Shikimori",

    err_oauth_redirect_shiki: "Неверный Redirect URI в настройках приложения Shikimori.",
    err_oauth_scope_shiki: "Недостаточно прав доступа: отметьте галочку «user_rates» в настройках приложения Shikimori и получите код заново.",
    err_oauth_expired: "Код подтверждения неверный или просрочен. Получите новый код и подключитесь сразу.",
    err_oauth_invalid_client: "Неверный Client ID или Client Secret. Проверьте ключи приложения.",
    err_oauth_forbidden: "Доступ отклонён (HTTP 403). Проверьте права доступа и ключи приложения.",
    err_oauth_missing_shiki_keys: "Укажите Client ID и Client Secret (или соберите бинарник с ANISTREAM_SHIKIMORI_CLIENT_ID / SECRET).",
    err_oauth_missing_mal_id: "Укажите MyAnimeList Client ID в настройках.",
    err_oauth_missing_code: "Вставьте код авторизации или полную ссылку редиректа (http://localhost/?code=...).",
    err_oauth_mal_access_denied: "Авторизация отклонена пользователем.",
    err_oauth_prefix: "Ошибка авторизации",

    cli_search_prompt: "Поиск аниме:",
    cli_loading_list: "Загрузка списка",
    cli_empty_list: "Список пуст.",
    cli_select_from_list: "Выберите тайтл для поиска раздач (Esc для выхода):",
    cli_history_empty: "История просмотров пуста.",
    cli_continue_prompt: "Продолжить просмотр:",
    cli_select_torrent: "Выберите раздачу:",
    cli_select_episode: "Выберите серию:",
    cli_select_audio: "Выберите внешнюю аудиодорожку:",
    cli_select_subs: "Выберите внешние субтитры:",
    cli_nothing_found: "Ничего не найдено по запросу:",
    cli_connecting_torrent: "Подключение к раздаче и получение списка файлов...",
    cli_saved_to: "Файлы сохранены в:",
    cli_cache_cleaned: "Временный кэш очищен.",
    cli_auth_not_connected: "Аккаунт трекера не подключён:",
    cli_auth_quick_3_steps: "Быстрая привязка за 3 шага:",
    cli_auth_done: "Аккаунт успешно подключён:",
    cli_auth_next_list: "Теперь можно запускать: anistream list",
};

pub const TEXTS_EN: Texts = Texts {
    tab_search: "SEARCH",
    tab_history: "HISTORY (-c)",
    tab_library: "LIBRARY",
    tab_settings: "SETTINGS",
    settings_tooltip: "Settings (Ctrl+, / Cmd+,)",
    search_hint: "Search anime (Ctrl+F / '/')...",
    btn_search: "SEARCH",
    raw_tooltip: "Skip metadata title resolver",
    single_ep_tooltip: "Include single-episode releases",
    player_badge_prefix: "PLAYER",
    player_toggle_tooltip: "Click to cycle external player",
    ready_suffix: "READY",
    initial_shortcuts_hint: "Ctrl+F / '/' search • ↑↓ navigate • Tab switch pane • Ctrl+, settings",

    hdr_torrents: "// TORRENTS",
    hdr_history: "// WATCH HISTORY",
    hdr_library: "// OFFLINE LIBRARY",
    hdr_episodes_tracks: "// EPISODES & TRACKS",
    hdr_offline_episodes: "// OFFLINE EPISODES",
    hdr_list_suffix: "LIST",
    col_src: "SRC",
    col_seeds: "SEEDS",
    col_size: "SIZE",
    col_tags: "TAGS",
    col_title: "TITLE",
    col_state: "STATE",
    col_ep: "EP",
    col_scr: "SCR",
    col_status_actions: "  STATUS / ACTIONS",
    col_status_title_ep: "STATE        TITLE — LAST EPISODE",

    empty_searching: "[ SEARCHING TRACKERS... ]",
    empty_enter_query: "[ ENTER QUERY TO SEARCH ]",
    empty_history: "[ WATCH HISTORY IS EMPTY ]",
    empty_library: "[ LIBRARY EMPTY — USE '⬇ EP' OR '⬇ ALL' TO CACHE ]",
    empty_loading_meta: "[ FETCHING TORRENT METADATA... ]",
    empty_select_torrent: "[ SELECT A TORRENT ON THE LEFT ]",
    empty_select_library: "[ SELECT AN ENTRY IN LIBRARY ]",
    empty_no_episodes_in_entry: "[ NO EPISODES IN ENTRY ]",
    empty_tracker_loading: "[ LOADING LIST... ]",
    empty_tracker_list: "[ LIST IS EMPTY ]",
    tracker_not_connected_banner: "ACCOUNT NOT CONNECTED",
    btn_open_tracker_settings: "OPEN TRACKER SETTINGS",

    audio_label: "AUDIO:",
    subs_label: "SUBS: ",
    builtin_audio_only: "Built-in MKV tracks only",
    no_external_subs: "No external subtitles",
    btn_resume: "▶ RESUME",
    btn_from_zero: "FROM 0:00",
    btn_play_next: "▶ PLAY NEXT",
    btn_play: "▶ PLAY",
    btn_download_ep: "⬇ DOWNLOAD EP",
    btn_download_ep_tip: "Download selected episode + selected tracks to LIBRARY",
    btn_download_all: "⬇ DOWNLOAD ALL",
    btn_download_all_tip: "Download all episodes in this torrent to LIBRARY",
    btn_refresh: "REFRESH",
    btn_loading: "LOADING...",
    btn_find_torrent: "FIND TORRENT",
    btn_plus_one_ep: "+1 EP",
    btn_minus_one_ep: "-1 EP",
    btn_reset_ep: "RESET EP",
    btn_bind: "BIND",
    btn_pause: "PAUSE",
    btn_resume_dl: "RESUME",
    btn_delete: "DELETE",
    btn_cancel: "CANCEL",
    offline_waiting_file: "Episode is still downloading. Wait or pick a completed one.",
    offline_ready_badge: "READY",
    offline_dl_badge: "DOWNLOADING",

    dock_offline: "// OFFLINE",
    dock_stream: "// STREAM",
    dock_stop: "STOP",
    dock_copy_path: "COPY PATH",
    dock_copy_url: "COPY URL",
    dock_ipc_waiting: "IPC: WAITING...",
    dock_local_playback: "LOCAL PLAYBACK",
    dock_pieces: "PIECES:",
    msg_copied_local_path: "Local file path copied",
    msg_copied_stream_url: "Stream URL copied",

    status_watching: "WATCHING",
    status_planned: "PLANNED",
    status_completed: "COMPLETED",
    status_on_hold: "ON HOLD",
    status_dropped: "DROPPED",
    status_rewatching: "REWATCH",
    status_all: "ALL",

    hdr_settings: "// SETTINGS",
    btn_close_settings: "CLOSE [Ctrl+,]",
    btn_save_apply: "SAVE & APPLY",
    btn_saving: "SAVING...",
    btn_reset_defaults: "RESET DEFAULTS",
    sec_appearance: "// APPEARANCE",
    lbl_theme: "THEME:          ",
    lbl_language: "LANGUAGE:       ",
    lbl_bg_art: "BACKGROUND ART: ",
    lbl_bg_art_none: "(none)",
    lbl_bg_art_tone: "TONE:           ",
    lbl_bg_art_darker: "DARKER",
    lbl_bg_art_lighter: "LIGHTER",
    lbl_bg_art_strength: "STRENGTH",
    lbl_bg_art_scale: "SCALE",
    btn_open_folder: "OPEN FOLDER",
    hdr_add_art: "+ ADD ART",
    lbl_art_name: "NAME:",
    hint_art_paste: "Paste ASCII or Unicode Braille art (.txt)...",
    btn_save_art: "SAVE ART",
    msg_art_saved: "Art saved",
    msg_art_empty: "Paste art content before saving.",
    sec_playback: "// PLAYBACK & TORRENT",
    lbl_player: "PLAYER:         ",
    lbl_audio_lang: "AUDIO LANG:     ",
    lbl_sub_lang: "SUBTITLE LANG:  ",
    lbl_library_dir: "LIBRARY DIR:    ",
    btn_default: "DEFAULT",
    chk_disable_upload: "Disable upload (no-seed)",
    sec_sources: "// TRACKERS & API",
    chk_enable_nyaa: "Enable Nyaa",
    chk_enable_anilibria: "Enable AniLibria",
    lbl_jacred_url: "JACRED URL:     ",
    lbl_jacred_key: "JACRED API KEY: ",
    lbl_nyaa_url:   "NYAA URL:       ",
    lbl_proxy_url:  "PROXY URL:      ",
    sec_tracker: "// TRACKER",
    lbl_active_tracker: "ACTIVE TRACKER: ",
    badge_connected: "CONNECTED",
    badge_not_connected: "NOT CONNECTED",
    btn_logout: "LOGOUT",

    shiki_builtin_keys_hint: "★ Built-in OAuth keys found — you can jump straight to 'GET AUTH CODE'.",
    shiki_btn_create_app: "1. CREATE SHIKIMORI APP",
    shiki_step1_hint: "Create an app on Shikimori (any name).",
    shiki_step2_redirect: "Redirect URI:",
    shiki_step2_scope: "+ check 'user_rates' permission",
    shiki_hint_builtin_id: "(using built-in Client ID)",
    shiki_hint_custom_id: "Application ID from Shikimori",
    shiki_hint_builtin_secret: "(using built-in Client Secret)",
    shiki_hint_custom_secret: "Client Secret from Shikimori",

    mal_builtin_keys_hint: "★ Built-in MAL Client ID found — you can click 'GET AUTH CODE' right away.",
    mal_btn_create_app: "1. CREATE MAL APP",
    mal_step1_hint: "Click Create ID: App Type = Other, App Redirect URL = http://localhost",
    mal_hint_builtin_id: "(using built-in MAL Client ID)",
    mal_hint_custom_id: "Client ID from MyAnimeList API",
    mal_toggle_secret: "Client Secret (optional for App Type = Other)",
    mal_lbl_client_secret_opt: "CLIENT SECRET: ",
    mal_hint_secret: "Leave empty when App Type is Other",
    mal_step3_hint: "Auto-saves config and opens MAL PKCE authorization URL.",
    mal_step4_hint: "Paste code or full redirect URL (http://localhost/?code=...)",
    mal_auth_success_open: "Config saved. Authorize in browser and paste the code or redirect URL below.",

    btn_copy_uri: "COPY URI",
    btn_copied: "COPIED!",
    btn_get_auth_code: "GET AUTH CODE",
    shiki_step3_hint: "Auto-saves keys and opens the authorization code page.",
    lbl_auth_code: "4. AUTH CODE:  ",
    shiki_code_hint: "Paste one-time authorization code...",
    btn_connect: "CONNECT",
    btn_connecting: "CONNECTING...",
    shiki_auth_success_open: "Keys saved. Approve access in browser and paste the code below.",

    modal_confirm_delete: "CONFIRM DELETE",
    modal_delete_entry: "Remove title from LIBRARY?",
    modal_delete_episode: "Remove episode from LIBRARY?",
    modal_delete_entry_files: "Delete downloaded files from disk",
    modal_delete_ep_files: "Delete episode and track files from disk",

    msg_config_saved: "CONFIG SAVED",
    msg_reset_defaults: "Reset to defaults (click SAVE & APPLY to persist)",
    msg_invalid_anime_id: "Enter a numeric Anime ID (Shikimori / MAL)",
    msg_bind_id_ok: "Bound Anime ID",
    msg_enter_search_query: "Enter a search query.",
    msg_no_open_torrent: "No torrent is currently open.",
    msg_added_to_library: "Added to LIBRARY",
    msg_playback_stopped: "Playback stopped.",
    msg_connecting_torrent: "Connecting to torrent...",
    msg_connect_tracker_in_settings: "Connect your tracker account in SETTINGS.",
    msg_tracker_not_connected: "Tracker account is not connected.",
    msg_tracker_no_regression: "episode rollback skipped (current episode",
    msg_tracker_queued_offline: "offline: episode queued in pending_sync",
    msg_tracker_synced: "synced",
    msg_tracker_sync_error: "Tracker sync error",
    msg_tracker_logged_out: "Logged out of tracker account",
    msg_tracker_connected: "Tracker account connected",
    msg_score_updated: "Score updated",
    msg_invalid_score: "Score must be between 0 and 10 (0 = unrated).",
    hint_open_on_mal: "Click to open on MyAnimeList",
    hint_open_on_shiki: "Click to open on Shikimori",

    err_oauth_redirect_shiki: "Invalid Redirect URI in your Shikimori app settings.",
    err_oauth_scope_shiki: "Missing 'user_rates' scope: enable 'user_rates' in Shikimori app settings and get a new code.",
    err_oauth_expired: "Authorization code is invalid or expired. Request a new code and connect immediately.",
    err_oauth_invalid_client: "Invalid Client ID or Client Secret. Check your app credentials.",
    err_oauth_forbidden: "Access denied (HTTP 403). Check scopes and app credentials.",
    err_oauth_missing_shiki_keys: "Enter Client ID and Client Secret (or build with ANISTREAM_SHIKIMORI_CLIENT_ID / SECRET).",
    err_oauth_missing_mal_id: "Enter MyAnimeList Client ID in settings.",
    err_oauth_missing_code: "Paste an authorization code or redirect URL (http://localhost/?code=...).",
    err_oauth_mal_access_denied: "Authorization was denied by user.",
    err_oauth_prefix: "Authorization error",

    cli_search_prompt: "Search anime:",
    cli_loading_list: "Loading list from",
    cli_empty_list: "List is empty.",
    cli_select_from_list: "Select a title to search torrents (Esc to exit):",
    cli_history_empty: "Watch history is empty.",
    cli_continue_prompt: "Continue watching:",
    cli_select_torrent: "Select torrent:",
    cli_select_episode: "Select episode:",
    cli_select_audio: "Select external audio track:",
    cli_select_subs: "Select external subtitles:",
    cli_nothing_found: "Nothing found for:",
    cli_connecting_torrent: "Connecting to torrent and fetching file list...",
    cli_saved_to: "Files saved to:",
    cli_cache_cleaned: "Temporary cache cleaned.",
    cli_auth_not_connected: "Tracker account is not connected:",
    cli_auth_quick_3_steps: "Quick 3-step setup:",
    cli_auth_done: "Successfully connected:",
    cli_auth_next_list: "You can now run: anistream list",
};

// Russian domain keywords for tracker torrent/track matching isolated inside i18n.rs.
pub const RU_QUERY_MODIFIER_TOKENS: &[&str] = &["озвучка", "субтитры"];
pub const RU_GENERIC_TITLE_WORDS: &[&str] = &[
    "фильм",
    "сезон",
    "часть",
    "история",
    "хроники",
    "легенда",
    "возвращение",
    "начало",
    "финал",
    "спешл",
    "ова",
];
pub const RU_SEASON_WORD: &str = "сезон";
pub const RU_PART_WORD: &str = "часть";
pub const RU_ORDINAL_SUFFIXES: &[&str] = &["-й", "-я", "й", "я"];
pub const RU_TV_PREFIXES: &[&str] = &["тв-", "тв"];
pub const RU_TV2_MARKER: &str = "тв-2";
pub const RU_TV3_MARKER: &str = "тв-3";
pub const RU_MOVIE_MARKER: &str = "фильм";
pub const RU_PACK_MARKERS: &[&str] = &[" из ", "полный сезон", "весь сезон"];
pub const RU_ANIME_MARKER: &str = "аниме";
pub const RU_AUDIO_LANG_TOKENS: &[&str] = &["рус", "русский"];
pub const RU_VOICEOVER_KEYWORDS: &[&str] = &["озвучка", "дубляж"];
pub const RU_SUB_KEYWORD: &str = "суб";
pub const RU_CODE_ERR_KEYWORD: &str = "код";

/// Returns `true` if the string contains any Cyrillic character.
pub fn contains_cyrillic(s: &str) -> bool {
    s.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_ru_and_en_dictionaries_and_parses_env_tags() {
        assert_eq!(AppLanguage::from_lang_tag("ru_RU.UTF-8"), AppLanguage::Ru);
        assert_eq!(AppLanguage::from_lang_tag("RU"), AppLanguage::Ru);
        assert_eq!(AppLanguage::from_lang_tag("en_US.UTF-8"), AppLanguage::En);
        assert_eq!(AppLanguage::from_lang_tag("C.UTF-8"), AppLanguage::En);

        let ru = AppLanguage::Ru.texts();
        let en = AppLanguage::En.texts();
        assert_eq!(ru.tab_search, "ПОИСК");
        assert_eq!(en.tab_search, "SEARCH");
        assert_eq!(ru.status_planned, "В ПЛАНАХ");
        assert_eq!(en.status_planned, "PLANNED");
        assert_ne!(ru.btn_connect, en.btn_connect);
    }

    #[test]
    fn matches_russian_domain_titles_tracks_and_oauth_messages() {
        let variants = crate::metadata::extract_short_russian_variants(
            "Провожающая в последний путь Фрирен 2",
        );
        assert!(variants.iter().any(|v| v == "Фрирен"));

        assert!(crate::search::detect_has_russian(
            "rutracker",
            "Sousou no Frieren [BDRip 1080p]"
        ));
        assert!(crate::search::detect_has_russian(
            "nyaa.si",
            "Frieren [Озвучка AniLibria]"
        ));

        let tracks = vec![
            crate::models::ExternalTrack {
                file_id: 1,
                kind: crate::models::TrackKind::Audio,
                name: "Jap/ep01.mka".to_owned(),
                label: "Original Japanese (.mka)".to_owned(),
                size_bytes: 100,
                episode_number: Some(1.0),
            },
            crate::models::ExternalTrack {
                file_id: 2,
                kind: crate::models::TrackKind::Audio,
                name: "Rus/ep01.mka".to_owned(),
                label: "Озвучка AniLibria (.mka)".to_owned(),
                size_bytes: 120,
                episode_number: Some(1.0),
            },
        ];
        let picked = crate::torrent::auto_select_external_audio(&tracks, "ru").unwrap();
        assert_eq!(picked.file_id, 2);

        let err_msg = crate::shikimori::format_oauth_error(
            "HTTP 400: {\"error\":\"invalid_grant\"}",
            &TEXTS_RU,
            false,
        );
        assert!(err_msg.contains("Код подтверждения"));

        let mal_json = r#"{
          "data": [
            {
              "node": {
                "id": 52991,
                "title": "Sousou no Frieren",
                "num_episodes": 28,
                "alternative_titles": {
                  "synonyms": ["Frieren", "Провожающая в последний путь Фрирен"],
                  "en": "Frieren: Beyond Journey's End",
                  "ja": "Frieren"
                }
              },
              "list_status": {
                "status": "watching",
                "score": 9,
                "num_episodes_watched": 12,
                "is_rewatching": false
              }
            }
          ],
          "paging": {}
        }"#;
        let (rates, _) = crate::mal::parse_mal_animelist_json(mal_json).unwrap();
        assert_eq!(
            rates[0].russian.as_deref(),
            Some("Провожающая в последний путь Фрирен")
        );
        assert_eq!(
            rates[0].localized_title(AppLanguage::Ru),
            "Провожающая в последний путь Фрирен"
        );
        assert_eq!(
            rates[0].localized_title(AppLanguage::En),
            "Frieren: Beyond Journey's End"
        );

        assert_eq!(
            crate::metadata::detect_season_marker(
                "Восемьдесят шесть (ТВ-1, часть 2) / 86 Part 2 / Eighty Six 2nd Season"
            ),
            Some(2)
        );
        assert_eq!(
            crate::metadata::detect_season_marker("Тайтл 2 часть [1080p]"),
            Some(2)
        );
        assert_eq!(
            crate::metadata::detect_season_marker("Тайтл (ТВ-1) [1-11]"),
            Some(1)
        );
    }
}
