use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::error::{CoreError, Result};
pub use crate::i18n::{AppLanguage, Texts};
use crate::models::PlayerKind;

pub const DEFAULT_JACRED_BASE_URL: &str = "https://api.jacred.su";
pub const DEFAULT_JACRED_API_KEY: &str = "1";
pub const DEFAULT_NYAA_URL: &str = "https://nyaa.si";
pub const DEFAULT_THEME: &str = "modular";
pub const DEFAULT_PLAYER: &str = "auto";
pub const DEFAULT_BG_ART_STRENGTH: f32 = 0.18;
pub const DEFAULT_BG_ART_SCALE: f32 = 1.0;
const CONFIG_FILE_NAME: &str = "config.toml";

/// Visual tint direction used when rendering background ASCII / Braille art.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BgArtTone {
    #[default]
    Darker,
    Lighter,
}

fn default_bg_art_strength() -> f32 {
    DEFAULT_BG_ART_STRENGTH
}

fn default_bg_art_scale() -> f32 {
    DEFAULT_BG_ART_SCALE
}

/// Active anime list and metadata tracker provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackerProvider {
    #[default]
    Shikimori,
    #[serde(alias = "mal", alias = "my_anime_list")]
    MyAnimeList,
}

/// Alias matching tracker kind references across API helpers.
pub type TrackerKind = TrackerProvider;

impl TrackerProvider {
    pub fn all() -> [Self; 2] {
        [Self::Shikimori, Self::MyAnimeList]
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Shikimori => "Shikimori",
            Self::MyAnimeList => "MyAnimeList",
        }
    }

    pub fn short_upper(self) -> &'static str {
        match self {
            Self::Shikimori => "SHIKIMORI",
            Self::MyAnimeList => "MYANIMELIST",
        }
    }

    pub fn short_link_label(self) -> &'static str {
        match self {
            Self::Shikimori => "SHIKI ↗",
            Self::MyAnimeList => "MAL ↗",
        }
    }

    pub fn anime_page_url(self, anime_id: u64) -> String {
        anime_page_url(self, anime_id)
    }

    pub fn from_cli_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "shikimori" | "shiki" => Some(Self::Shikimori),
            "mal" | "myanimelist" | "my_anime_list" | "my-anime-list" => Some(Self::MyAnimeList),
            _ => None,
        }
    }
}

/// Builds the public web page URL for `anime_id` on the specified tracker.
pub fn anime_page_url(tracker: TrackerProvider, anime_id: u64) -> String {
    match tracker {
        TrackerProvider::MyAnimeList => format!("https://myanimelist.net/anime/{anime_id}"),
        TrackerProvider::Shikimori => format!("https://shikimori.one/animes/{anime_id}"),
    }
}

static CONFIG_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Default Nyaa RSS URL.
pub fn default_nyaa_url() -> String {
    DEFAULT_NYAA_URL.to_owned()
}

/// Default directory for offline library downloads (`library_dir`).
pub fn default_library_dir() -> PathBuf {
    if let Some(user_dirs) = UserDirs::new()
        && let Some(video_dir) = user_dirs.video_dir()
    {
        return video_dir.join("AniStream");
    }

    ProjectDirs::from("io", "anistream", "anistream")
        .map(|dirs| dirs.data_local_dir().join("library"))
        .unwrap_or_else(|| std::env::temp_dir().join("anistream-library"))
}

/// Application configuration (`config.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub jacred_url: String,
    pub jacred_api_key: String,
    #[serde(default = "default_nyaa_url")]
    pub nyaa_url: String,
    #[serde(default)]
    pub proxy_url: String,
    pub enable_nyaa: bool,
    pub enable_anilibria: bool,
    pub preferred_audio_lang: String,
    pub preferred_sub_lang: String,
    pub theme: String,
    pub player: String,
    pub disable_upload: bool,
    #[serde(default = "default_library_dir")]
    pub library_dir: PathBuf,
    #[serde(default)]
    pub shikimori_client_id: String,
    #[serde(default)]
    pub shikimori_client_secret: String,
    #[serde(default)]
    pub active_tracker: TrackerProvider,
    #[serde(default)]
    pub language: AppLanguage,
    #[serde(default)]
    pub mal_client_id: String,
    #[serde(default)]
    pub mal_client_secret: String,
    #[serde(default)]
    pub bg_art_enabled: bool,
    #[serde(default)]
    pub bg_art_selected: Option<String>,
    #[serde(default = "default_bg_art_strength")]
    pub bg_art_strength: f32,
    #[serde(default = "default_bg_art_scale")]
    pub bg_art_scale: f32,
    #[serde(default)]
    pub bg_art_tone: BgArtTone,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            jacred_url: DEFAULT_JACRED_BASE_URL.to_owned(),
            jacred_api_key: DEFAULT_JACRED_API_KEY.to_owned(),
            nyaa_url: default_nyaa_url(),
            proxy_url: String::new(),
            enable_nyaa: true,
            enable_anilibria: true,
            preferred_audio_lang: "rus".to_owned(),
            preferred_sub_lang: "rus".to_owned(),
            theme: DEFAULT_THEME.to_owned(),
            player: DEFAULT_PLAYER.to_owned(),
            disable_upload: true,
            library_dir: default_library_dir(),
            shikimori_client_id: String::new(),
            shikimori_client_secret: String::new(),
            active_tracker: TrackerProvider::default(),
            language: AppLanguage::default(),
            mal_client_id: String::new(),
            mal_client_secret: String::new(),
            bg_art_enabled: false,
            bg_art_selected: None,
            bg_art_strength: DEFAULT_BG_ART_STRENGTH,
            bg_art_scale: DEFAULT_BG_ART_SCALE,
            bg_art_tone: BgArtTone::default(),
        }
    }
}

impl AppConfig {
    /// Returns the default `config.toml` path via `directories::ProjectDirs`.
    pub fn default_path() -> PathBuf {
        ProjectDirs::from("io", "anistream", "anistream")
            .map(|dirs| dirs.config_dir().join(CONFIG_FILE_NAME))
            .unwrap_or_else(|| std::env::temp_dir().join("anistream-config").join(CONFIG_FILE_NAME))
    }

    /// Loads configuration from the default path or creates a default file if missing.
    pub async fn load_or_create_default() -> Result<Self> {
        Self::load_or_create_at(&Self::default_path()).await
    }

    /// Loads configuration from the specified path or creates a default file if missing.
    pub async fn load_or_create_at(path: &Path) -> Result<Self> {
        match tokio::fs::read_to_string(path).await {
            Ok(content) => {
                if content.trim().is_empty() {
                    let cfg = Self::default();
                    cfg.save_to(path).await?;
                    return Ok(cfg);
                }
                match toml::from_str::<Self>(&content) {
                    Ok(cfg) => Ok(cfg),
                    Err(err) => {
                        eprintln!(
                            "[config] warning: corrupted {}: {err}; falling back to defaults",
                            path.display()
                        );
                        Ok(Self::default())
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let cfg = Self::default();
                cfg.save_to(path).await?;
                Ok(cfg)
            }
            Err(err) => Err(CoreError::Io(err)),
        }
    }

    /// Atomically writes configuration to the default `config.toml`.
    pub async fn save(&self) -> Result<()> {
        self.save_to(&Self::default_path()).await
    }

    /// Atomically writes configuration to the target TOML file (temp file + `rename`).
    pub async fn save_to(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(CoreError::Io)?;

        let body =
            toml::to_string_pretty(self).map_err(|e| CoreError::ConfigToml(e.to_string()))?;

        let seq = CONFIG_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_path = parent.join(format!(".config.{pid}.{seq}.tmp"));

        let write_result = async {
            let mut file = tokio::fs::File::create(&tmp_path).await?;
            file.write_all(body.as_bytes()).await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&tmp_path, path).await?;
            Ok::<(), std::io::Error>(())
        }
        .await;

        if let Err(err) = write_result {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(CoreError::Io(err));
        }

        Ok(())
    }

    /// Resolves `PlayerKind` from the `player` field.
    pub fn player_kind(&self) -> PlayerKind {
        match self.player.trim().to_ascii_lowercase().as_str() {
            "iina" => PlayerKind::Iina,
            "mpv" => PlayerKind::Mpv,
            "none" => PlayerKind::None,
            _ => PlayerKind::Auto,
        }
    }

    /// Builds `--alang` / `--mpv-alang` value from `preferred_audio_lang`.
    pub fn audio_lang_list(&self) -> Option<String> {
        expand_lang_codes(&self.preferred_audio_lang)
    }

    /// Builds `--slang` / `--mpv-slang` value from `preferred_sub_lang`.
    pub fn sub_lang_list(&self) -> Option<String> {
        expand_lang_codes(&self.preferred_sub_lang)
    }

    /// Returns Shikimori `client_id`: from `config.toml` first, else `option_env!("ANISTREAM_SHIKIMORI_CLIENT_ID")`.
    pub fn resolved_shikimori_client_id(&self) -> Option<&str> {
        resolve_oauth_key(
            &self.shikimori_client_id,
            option_env!("ANISTREAM_SHIKIMORI_CLIENT_ID"),
        )
    }

    /// Returns Shikimori `client_secret`: from `config.toml` first, else `option_env!("ANISTREAM_SHIKIMORI_CLIENT_SECRET")`.
    pub fn resolved_shikimori_client_secret(&self) -> Option<&str> {
        resolve_oauth_key(
            &self.shikimori_client_secret,
            option_env!("ANISTREAM_SHIKIMORI_CLIENT_SECRET"),
        )
    }

    /// Checks whether default Shikimori OAuth keys were embedded at compile time.
    pub fn has_builtin_shikimori_oauth_keys() -> bool {
        option_env!("ANISTREAM_SHIKIMORI_CLIENT_ID")
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            && option_env!("ANISTREAM_SHIKIMORI_CLIENT_SECRET")
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
    }

    /// Returns MyAnimeList `client_id`: from `config.toml` first, else `option_env!("ANISTREAM_MAL_CLIENT_ID")`.
    pub fn resolved_mal_client_id(&self) -> Option<&str> {
        resolve_oauth_key(
            &self.mal_client_id,
            option_env!("ANISTREAM_MAL_CLIENT_ID"),
        )
    }

    /// Returns optional MyAnimeList `client_secret`: from `config.toml` first, else `option_env!("ANISTREAM_MAL_CLIENT_SECRET")`.
    pub fn resolved_mal_client_secret(&self) -> Option<&str> {
        resolve_oauth_key(
            &self.mal_client_secret,
            option_env!("ANISTREAM_MAL_CLIENT_SECRET"),
        )
    }

    /// Checks whether a default MyAnimeList Client ID was embedded at compile time.
    pub fn has_builtin_mal_oauth_keys() -> bool {
        option_env!("ANISTREAM_MAL_CLIENT_ID")
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    }

    /// Returns the localization dictionary for the selected UI language.
    pub fn texts(&self) -> &'static Texts {
        self.language.texts()
    }
}

fn resolve_oauth_key<'a>(configured: &'a str, compile_time: Option<&'a str>) -> Option<&'a str> {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        return Some(trimmed);
    }
    compile_time.map(str::trim).filter(|s| !s.is_empty())
}

/// Expands a single language code (e.g. `"rus"` -> `"rus,ru"`) for `mpv`/`IINA`.
/// Returns `None` for `"off"` / `"none"`.
pub fn expand_lang_codes(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "off" | "none") {
        return None;
    }

    if trimmed.contains(',') {
        let normalized: Vec<&str> = trimmed
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        return (!normalized.is_empty()).then(|| normalized.join(","));
    }

    let expanded = match lower.as_str() {
        "rus" => "rus,ru".to_owned(),
        "ru" => "ru,rus".to_owned(),
        "eng" => "eng,en".to_owned(),
        "en" => "en,eng".to_owned(),
        "jpn" => "jpn,ja".to_owned(),
        "ja" => "ja,jpn".to_owned(),
        _ => trimmed.to_owned(),
    };
    Some(expanded)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_config_dir(tag: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("anistream-cfg-{tag}-{}-{ts}", std::process::id()))
    }

    #[tokio::test]
    async fn creates_default_config_and_reloads_partial_toml() {
        let dir = temp_config_dir("default");
        let path = dir.join("config.toml");

        let created = AppConfig::load_or_create_at(&path).await.unwrap();
        assert_eq!(created, AppConfig::default());
        assert!(path.exists());

        // Partial TOML must populate missing fields via #[serde(default)].
        tokio::fs::write(&path, "jacred_api_key = \"secret-key\"\nenable_nyaa = false\n")
            .await
            .unwrap();
        let reloaded = AppConfig::load_or_create_at(&path).await.unwrap();
        assert_eq!(reloaded.jacred_api_key, "secret-key");
        assert!(!reloaded.enable_nyaa);
        assert!(reloaded.enable_anilibria);
        assert_eq!(reloaded.jacred_url, DEFAULT_JACRED_BASE_URL);
        assert_eq!(reloaded.audio_lang_list().as_deref(), Some("rus,ru"));
        assert_eq!(expand_lang_codes("off"), None);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn deserializes_legacy_config_without_new_fields_and_saves_atomically() {
        let dir = temp_config_dir("legacy");
        let path = dir.join("config.toml");
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let legacy_toml = r#"
jacred_url = "https://api.jacred.su"
jacred_api_key = "1"
enable_nyaa = true
enable_anilibria = false
preferred_audio_lang = "jpn"
preferred_sub_lang = "eng"
"#;
        tokio::fs::write(&path, legacy_toml).await.unwrap();

        let loaded = AppConfig::load_or_create_at(&path).await.unwrap();
        assert_eq!(loaded.theme, "modular");
        assert_eq!(loaded.player, "auto");
        assert!(loaded.disable_upload);
        assert_eq!(loaded.library_dir, default_library_dir());
        assert!(!loaded.enable_anilibria);
        assert_eq!(loaded.preferred_audio_lang, "jpn");
        assert_eq!(loaded.audio_lang_list().as_deref(), Some("jpn,ja"));
        assert_eq!(loaded.sub_lang_list().as_deref(), Some("eng,en"));

        let mut updated = loaded.clone();
        updated.theme = "phosphor".to_owned();
        updated.player = "mpv".to_owned();
        updated.disable_upload = false;
        updated.save_to(&path).await.unwrap();

        let reloaded = AppConfig::load_or_create_at(&path).await.unwrap();
        assert_eq!(reloaded.theme, "phosphor");
        assert_eq!(reloaded.player_kind(), PlayerKind::Mpv);
        assert!(!reloaded.disable_upload);

        // No temporary files should remain after atomic save.
        let files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert_eq!(files, vec!["config.toml".to_owned()]);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn resolves_oauth_keys_with_compile_time_fallback() {
        assert_eq!(resolve_oauth_key("  ", Some("builtin-id")), Some("builtin-id"));
        assert_eq!(
            resolve_oauth_key("custom-id", Some("builtin-id")),
            Some("custom-id")
        );
        assert_eq!(resolve_oauth_key("", Some("  ")), None);
        assert_eq!(resolve_oauth_key("", None), None);
    }

    #[tokio::test]
    async fn falls_back_to_default_on_corrupted_toml() {
        let dir = temp_config_dir("corrupt");
        let path = dir.join("config.toml");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(&path, "not = [valid toml")
            .await
            .unwrap();

        let loaded = AppConfig::load_or_create_at(&path).await.unwrap();
        assert_eq!(loaded, AppConfig::default());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn builds_anime_page_urls_for_mal_and_shikimori() {
        assert_eq!(
            anime_page_url(TrackerKind::MyAnimeList, 52991),
            "https://myanimelist.net/anime/52991"
        );
        assert_eq!(
            anime_page_url(TrackerKind::Shikimori, 52991),
            "https://shikimori.one/animes/52991"
        );
        assert_eq!(
            TrackerProvider::MyAnimeList.anime_page_url(48569),
            "https://myanimelist.net/anime/48569"
        );
        assert_eq!(
            TrackerProvider::Shikimori.anime_page_url(48569),
            "https://shikimori.one/animes/48569"
        );
    }
}
