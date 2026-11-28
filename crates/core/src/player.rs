use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};

use tokio::process::{Child, Command};

use crate::error::{CoreError, Result};
use crate::ipc::IpcMonitor;
use crate::models::{PlaybackSnapshot, PlayerKind, TrackKind};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const MACOS_IINA_APP_CLI: &str = "/Applications/IINA.app/Contents/MacOS/iina-cli";
const MIN_RESUME_SECS: f64 = 5.0;

/// Concrete player binary type chosen for playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedPlayerKind {
    Iina,
    Mpv,
}

impl ResolvedPlayerKind {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Iina => "IINA",
            Self::Mpv => "mpv",
        }
    }
}

/// Parameters for launching an external media player.
#[derive(Debug, Clone, Default)]
pub struct PlayerLaunchOptions<'a> {
    pub video_url: &'a str,
    pub audio_urls: &'a [&'a str],
    pub subtitle_urls: &'a [&'a str],
    pub media_title: Option<&'a str>,
    pub ipc_path: Option<&'a str>,
    pub start_at_secs: Option<f64>,
    pub audio_lang: Option<&'a str>,
    pub sub_lang: Option<&'a str>,
}

/// Resolved external player executable path and launch arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerLaunchSpec {
    pub kind: ResolvedPlayerKind,
    pub executable: PathBuf,
    pub args: Vec<String>,
}

/// Player session termination result (exit status + final IPC snapshot).
#[derive(Debug, Clone, Default)]
pub struct PlayerExitReport {
    pub exit_success: bool,
    pub exit_code: Option<i32>,
    pub snapshot: Option<PlaybackSnapshot>,
    pub ipc_warning: Option<String>,
}

/// Active player session abstraction for progress tracking and lifecycle control.
pub trait PlayerSession: Send + Sync {
    fn display_name(&self) -> &str;
    fn latest_snapshot(&self) -> BoxFuture<'_, Option<PlaybackSnapshot>>;
    fn ipc_warning(&self) -> BoxFuture<'_, Option<String>>;
    fn has_ipc(&self) -> bool {
        false
    }
    fn ipc_track_status(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { None })
    }
    /// Waits for natural player exit (cancel-safe for `tokio::select!`).
    fn wait_exit(&mut self) -> BoxFuture<'_, Result<Option<i32>>>;
    /// Terminates the player if still running, stops IPC monitor, and returns final report.
    fn stop(self: Box<Self>) -> BoxFuture<'static, Result<PlayerExitReport>>;
}

/// Player launcher abstraction (desktop child process with IPC; extensible to native mobile players).
pub trait PlayerBackend: Send + Sync {
    fn launch(
        &self,
        kind: PlayerKind,
        options: &PlayerLaunchOptions<'_>,
    ) -> BoxFuture<'static, Result<Option<Box<dyn PlayerSession>>>>;
}

/// Desktop player backend spawning `mpv` / `iina-cli` with JSON IPC.
#[derive(Debug, Clone, Copy, Default)]
pub struct DesktopProcessPlayer;

impl DesktopProcessPlayer {
    pub fn new() -> Self {
        Self
    }
}

struct DesktopPlayerSession {
    name: String,
    child: Child,
    exit_status: Option<ExitStatus>,
    ipc_monitor: Option<IpcMonitor>,
}

impl PlayerSession for DesktopPlayerSession {
    fn display_name(&self) -> &str {
        &self.name
    }

    fn has_ipc(&self) -> bool {
        self.ipc_monitor.is_some()
    }

    fn latest_snapshot(&self) -> BoxFuture<'_, Option<PlaybackSnapshot>> {
        Box::pin(async move {
            match self.ipc_monitor {
                Some(ref mon) => mon.latest_snapshot().await,
                None => None,
            }
        })
    }

    fn ipc_warning(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            match self.ipc_monitor {
                Some(ref mon) => mon.warning().await,
                None => None,
            }
        })
    }

    fn ipc_track_status(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            match self.ipc_monitor {
                Some(ref mon) => mon.track_status().await,
                None => None,
            }
        })
    }

    fn wait_exit(&mut self) -> BoxFuture<'_, Result<Option<i32>>> {
        Box::pin(async move {
            if let Some(status) = self.exit_status {
                return Ok(status.code());
            }
            let status = self.child.wait().await.map_err(CoreError::Io)?;
            self.exit_status = Some(status);
            Ok(status.code())
        })
    }

    fn stop(mut self: Box<Self>) -> BoxFuture<'static, Result<PlayerExitReport>> {
        Box::pin(async move {
            if self.exit_status.is_none() {
                let _ = self.child.kill().await;
                if let Ok(status) = self.child.wait().await {
                    self.exit_status = Some(status);
                }
            }

            let (snapshot, ipc_warning) = match self.ipc_monitor.take() {
                Some(mon) => mon.stop().await,
                None => (None, None),
            };

            Ok(PlayerExitReport {
                exit_success: self.exit_status.is_some_and(|s| s.success()),
                exit_code: self.exit_status.and_then(|s| s.code()),
                snapshot,
                ipc_warning,
            })
        })
    }
}

impl PlayerBackend for DesktopProcessPlayer {
    fn launch(
        &self,
        kind: PlayerKind,
        options: &PlayerLaunchOptions<'_>,
    ) -> BoxFuture<'static, Result<Option<Box<dyn PlayerSession>>>> {
        let spec_result = build_player_launch_spec(kind, options);
        let ipc_path = options
            .ipc_path
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned);
        let mut ipc_tracks =
            Vec::with_capacity(options.audio_urls.len() + options.subtitle_urls.len());
        for &url in options.audio_urls {
            ipc_tracks.push((TrackKind::Audio, url.to_owned()));
        }
        for &url in options.subtitle_urls {
            ipc_tracks.push((TrackKind::Subtitle, url.to_owned()));
        }

        Box::pin(async move {
            let Some(spec) = spec_result? else {
                return Ok(None);
            };

            let mut cmd = Command::new(&spec.executable);
            cmd.args(&spec.args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);

            crate::log_info!(
                crate::logger::LogCategory::Ipc,
                "PLAYER",
                "launching {} ({:?}), ipc={:?}",
                spec.executable.display(),
                spec.args,
                ipc_path
            );

            let child = cmd.spawn().map_err(|err| {
                crate::log_error!(
                    crate::logger::LogCategory::Ipc,
                    "PLAYER",
                    "failed to launch {}: {err}",
                    spec.executable.display()
                );
                CoreError::PlayerLaunch {
                    player: spec.executable.display().to_string(),
                    source: err,
                }
            })?;

            let ipc_monitor = ipc_path.map(|path| IpcMonitor::spawn_with_tracks(path, ipc_tracks));
            let session: Box<dyn PlayerSession> = Box::new(DesktopPlayerSession {
                name: spec.kind.display_name().to_owned(),
                child,
                exit_status: None,
                ipc_monitor,
            });
            Ok(Some(session))
        })
    }
}

/// Detects an available player without building launch arguments.
pub fn detect_player(kind: PlayerKind) -> Option<ResolvedPlayerKind> {
    resolve_player(kind)
        .ok()
        .flatten()
        .map(|(resolved_kind, _)| resolved_kind)
}

/// Resolves an available player binary and builds its launch command-line arguments.
/// Returns `Ok(None)` when `PlayerKind::None` is selected or when `PlayerKind::Auto`
/// finds no supported player.
pub fn build_player_launch_spec(
    kind: PlayerKind,
    options: &PlayerLaunchOptions<'_>,
) -> Result<Option<PlayerLaunchSpec>> {
    let Some((resolved_kind, executable)) = resolve_player(kind)? else {
        return Ok(None);
    };

    let args = build_args_for_kind(resolved_kind, options);

    Ok(Some(PlayerLaunchSpec {
        kind: resolved_kind,
        executable,
        args,
    }))
}

/// Builds launch arguments for a specific resolved player kind (OS-independent).
pub fn build_args_for_kind(
    kind: ResolvedPlayerKind,
    options: &PlayerLaunchOptions<'_>,
) -> Vec<String> {
    let mut args = Vec::new();
    let resume_secs = options
        .start_at_secs
        .filter(|s| s.is_finite() && *s > MIN_RESUME_SECS)
        .map(|s| s.floor() as u64);

    let has_ipc = options.ipc_path.is_some_and(|p| !p.trim().is_empty());

    match kind {
        ResolvedPlayerKind::Iina => {
            args.push("--keep-running".to_owned());
            args.push("--no-stdin".to_owned());
            if let Some(title) = options.media_title.filter(|t| !t.trim().is_empty()) {
                args.push(format!("--mpv-force-media-title={title}"));
            }
            if let Some(ipc) = options.ipc_path.filter(|p| !p.trim().is_empty()) {
                args.push(format!("--mpv-input-ipc-server={ipc}"));
            }
            if let Some(secs) = resume_secs {
                args.push(format!("--mpv-start=+{secs}"));
            }
            if let Some(alang) = options.audio_lang.filter(|l| !l.trim().is_empty()) {
                args.push(format!("--mpv-alang={alang}"));
            }
            if let Some(slang) = options.sub_lang.filter(|l| !l.trim().is_empty()) {
                args.push(format!("--mpv-slang={slang}"));
            }
            // In IINA, external tracks are attached via JSON IPC (`audio-add` / `sub-add`),
            // because `--mpv-audio-file` splits URLs on `:` inside mpv_set_option_string.
            if !has_ipc {
                for url in options.audio_urls {
                    if !url.contains("://") {
                        args.push(format!("--mpv-audio-file={url}"));
                    }
                }
                for url in options.subtitle_urls {
                    if !url.contains("://") {
                        args.push(format!("--mpv-sub-file={url}"));
                    }
                }
            }
        }
        ResolvedPlayerKind::Mpv => {
            args.push("--no-terminal".to_owned());
            args.push("--force-window=immediate".to_owned());
            if let Some(title) = options.media_title.filter(|t| !t.trim().is_empty()) {
                args.push(format!("--force-media-title={title}"));
            }
            if let Some(ipc) = options.ipc_path.filter(|p| !p.trim().is_empty()) {
                args.push(format!("--input-ipc-server={ipc}"));
            }
            if let Some(secs) = resume_secs {
                args.push(format!("--start=+{secs}"));
            }
            if let Some(alang) = options.audio_lang.filter(|l| !l.trim().is_empty()) {
                args.push(format!("--alang={alang}"));
            }
            if let Some(slang) = options.sub_lang.filter(|l| !l.trim().is_empty()) {
                args.push(format!("--slang={slang}"));
            }
            if !has_ipc {
                for url in options.audio_urls {
                    args.push(format!("--audio-file={url}"));
                }
                for url in options.subtitle_urls {
                    args.push(format!("--sub-file={url}"));
                }
            }
        }
    }

    args.push(options.video_url.to_owned());
    args
}

fn resolve_player(kind: PlayerKind) -> Result<Option<(ResolvedPlayerKind, PathBuf)>> {
    match kind {
        PlayerKind::None => Ok(None),
        PlayerKind::Iina => {
            if !cfg!(target_os = "macos") {
                return Err(CoreError::PlayerUnsupported(
                    "IINA is supported on macOS only".to_owned(),
                ));
            }
            let path = find_iina_cli().ok_or_else(|| CoreError::PlayerNotFound {
                player: "iina-cli".to_owned(),
            })?;
            Ok(Some((ResolvedPlayerKind::Iina, path)))
        }
        PlayerKind::Mpv => {
            let path = find_mpv().ok_or_else(|| CoreError::PlayerNotFound {
                player: "mpv".to_owned(),
            })?;
            Ok(Some((ResolvedPlayerKind::Mpv, path)))
        }
        PlayerKind::Auto => {
            #[cfg(target_os = "macos")]
            if let Some(iina) = find_iina_cli() {
                return Ok(Some((ResolvedPlayerKind::Iina, iina)));
            }

            if let Some(mpv) = find_mpv() {
                return Ok(Some((ResolvedPlayerKind::Mpv, mpv)));
            }

            Ok(None)
        }
    }
}

#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn macos_iina_fallback_candidates(home: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = vec![
        PathBuf::from("/opt/homebrew/bin/iina-cli"),
        PathBuf::from("/usr/local/bin/iina-cli"),
        PathBuf::from(MACOS_IINA_APP_CLI),
    ];
    if let Some(home_dir) = home {
        candidates.push(home_dir.join("Applications/IINA.app/Contents/MacOS/iina-cli"));
    }
    candidates
}

#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn macos_mpv_fallback_candidates() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/opt/homebrew/bin/mpv"),
        PathBuf::from("/usr/local/bin/mpv"),
    ]
}

#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
fn windows_mpv_fallback_candidates(current_exe: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(exe_path) = current_exe
        && let Some(dir) = exe_path.parent()
    {
        candidates.push(dir.join("mpv.exe"));
    }
    candidates.push(PathBuf::from(r"C:\Program Files\mpv\mpv.exe"));
    candidates.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin\mpv.exe"));
    candidates
}

#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
fn linux_mpv_fallback_candidates() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/usr/bin/mpv"),
        PathBuf::from("/usr/local/bin/mpv"),
    ]
}

fn first_executable_candidate(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| is_executable_file(p)).cloned()
}

fn find_iina_cli() -> Option<PathBuf> {
    if let Some(in_path) = find_executable_in_path("iina-cli") {
        return Some(in_path);
    }

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let candidates = macos_iina_fallback_candidates(home.as_deref());
    first_executable_candidate(&candidates)
}

fn find_mpv() -> Option<PathBuf> {
    if let Some(in_path) = find_executable_in_path("mpv") {
        return Some(in_path);
    }

    #[cfg(target_os = "macos")]
    {
        let candidates = macos_mpv_fallback_candidates();
        first_executable_candidate(&candidates)
    }

    #[cfg(target_os = "windows")]
    {
        let current_exe = std::env::current_exe().ok();
        let candidates = windows_mpv_fallback_candidates(current_exe.as_deref());
        first_executable_candidate(&candidates)
    }

    #[cfg(target_os = "linux")]
    {
        let candidates = linux_mpv_fallback_candidates();
        first_executable_candidate(&candidates)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    None
}

fn find_executable_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;

    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }

        #[cfg(windows)]
        {
            let exts = std::env::var_os("PATHEXT")
                .map(|v| {
                    v.to_string_lossy()
                        .split(';')
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| vec![".EXE".to_owned(), ".CMD".to_owned(), ".BAT".to_owned()]);

            for ext in exts {
                let with_ext = dir.join(format!("{name}{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
    }

    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_iina_args_with_ipc_and_defers_external_tracks_to_ipc() {
        let args = build_args_for_kind(
            ResolvedPlayerKind::Iina,
            &PlayerLaunchOptions {
                video_url: "http://127.0.0.1:5000/stream/0/Frieren%20-%2001.mkv",
                audio_urls: &["http://127.0.0.1:5000/stream/1/01.mka"],
                subtitle_urls: &["http://127.0.0.1:5000/stream/2/01.ass"],
                media_title: Some("Frieren - 01"),
                ipc_path: Some("/tmp/anistream-ipc-1.sock"),
                start_at_secs: Some(325.8),
                audio_lang: Some("rus,ru"),
                sub_lang: Some("rus,ru"),
            },
        );

        assert_eq!(
            args,
            vec![
                "--keep-running",
                "--no-stdin",
                "--mpv-force-media-title=Frieren - 01",
                "--mpv-input-ipc-server=/tmp/anistream-ipc-1.sock",
                "--mpv-start=+325",
                "--mpv-alang=rus,ru",
                "--mpv-slang=rus,ru",
                "http://127.0.0.1:5000/stream/0/Frieren%20-%2001.mkv",
            ]
        );
    }

    #[test]
    fn builds_mpv_args_with_fallback_track_flags_when_ipc_disabled() {
        let args_with_ipc = build_args_for_kind(
            ResolvedPlayerKind::Mpv,
            &PlayerLaunchOptions {
                video_url: "http://127.0.0.1:5000/stream/0/video.mkv",
                audio_urls: &["http://127.0.0.1:5000/stream/1/a1.mka"],
                subtitle_urls: &["http://127.0.0.1:5000/stream/3/sub.ass"],
                media_title: None,
                ipc_path: Some(r"\\.\pipe\anistream-ipc-42"),
                start_at_secs: Some(4.9),
                audio_lang: Some("rus,ru"),
                sub_lang: Some("rus,ru"),
            },
        );
        assert_eq!(
            args_with_ipc,
            vec![
                "--no-terminal",
                "--force-window=immediate",
                r"--input-ipc-server=\\.\pipe\anistream-ipc-42",
                "--alang=rus,ru",
                "--slang=rus,ru",
                "http://127.0.0.1:5000/stream/0/video.mkv",
            ]
        );

        let args_no_ipc = build_args_for_kind(
            ResolvedPlayerKind::Mpv,
            &PlayerLaunchOptions {
                video_url: "http://127.0.0.1:5000/stream/0/video.mkv",
                audio_urls: &[
                    "http://127.0.0.1:5000/stream/1/a1.mka",
                    "http://127.0.0.1:5000/stream/2/a2.ac3",
                ],
                subtitle_urls: &["http://127.0.0.1:5000/stream/3/sub.ass"],
                media_title: None,
                ipc_path: None,
                start_at_secs: Some(4.9),
                audio_lang: Some("rus,ru"),
                sub_lang: Some("rus,ru"),
            },
        );
        assert_eq!(
            args_no_ipc,
            vec![
                "--no-terminal",
                "--force-window=immediate",
                "--alang=rus,ru",
                "--slang=rus,ru",
                "--audio-file=http://127.0.0.1:5000/stream/1/a1.mka",
                "--audio-file=http://127.0.0.1:5000/stream/2/a2.ac3",
                "--sub-file=http://127.0.0.1:5000/stream/3/sub.ass",
                "http://127.0.0.1:5000/stream/0/video.mkv",
            ]
        );
    }

    #[test]
    fn builds_mpv_args_with_start_flag_above_five_seconds() {
        let args = build_args_for_kind(
            ResolvedPlayerKind::Mpv,
            &PlayerLaunchOptions {
                video_url: "http://127.0.0.1:5000/stream/0/video.mkv",
                audio_urls: &[],
                subtitle_urls: &[],
                media_title: Some("Ep 1"),
                ipc_path: Some("/tmp/ipc.sock"),
                start_at_secs: Some(120.0),
                audio_lang: None,
                sub_lang: None,
            },
        );

        assert!(args.contains(&"--input-ipc-server=/tmp/ipc.sock".to_owned()));
        assert!(args.contains(&"--start=+120".to_owned()));
    }

    #[test]
    fn includes_standard_non_path_player_candidates_for_all_platforms() {
        let iina = macos_iina_fallback_candidates(Some(Path::new("/Users/tester")));
        assert!(iina.contains(&PathBuf::from("/opt/homebrew/bin/iina-cli")));
        assert!(iina.contains(&PathBuf::from("/usr/local/bin/iina-cli")));
        assert!(iina.contains(&PathBuf::from(MACOS_IINA_APP_CLI)));
        assert!(iina.contains(&PathBuf::from(
            "/Users/tester/Applications/IINA.app/Contents/MacOS/iina-cli"
        )));

        let mac_mpv = macos_mpv_fallback_candidates();
        assert_eq!(
            mac_mpv,
            vec![
                PathBuf::from("/opt/homebrew/bin/mpv"),
                PathBuf::from("/usr/local/bin/mpv"),
            ]
        );

        let win_mpv = windows_mpv_fallback_candidates(Some(Path::new("/apps/anistream/anistream.exe")));
        assert_eq!(
            win_mpv,
            vec![
                PathBuf::from("/apps/anistream/mpv.exe"),
                PathBuf::from(r"C:\Program Files\mpv\mpv.exe"),
                PathBuf::from(r"C:\ProgramData\chocolatey\bin\mpv.exe"),
            ]
        );

        let linux_mpv = linux_mpv_fallback_candidates();
        assert_eq!(
            linux_mpv,
            vec![
                PathBuf::from("/usr/bin/mpv"),
                PathBuf::from("/usr/local/bin/mpv"),
            ]
        );
    }
}
