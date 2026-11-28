use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::models::{PlaybackSnapshot, TrackKind};

const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const POLL_REPLY_TIMEOUT: Duration = Duration::from_millis(900);
const MEDIA_READY_TIMEOUT: Duration = Duration::from_secs(15);
const MEDIA_READY_POLL_INTERVAL: Duration = Duration::from_millis(200);
const TRACK_ADD_REPLY_TIMEOUT: Duration = Duration::from_secs(4);
const TRACK_ADD_RETRY_DELAY: Duration = Duration::from_millis(500);
const TRACK_ADD_MAX_RETRIES: usize = 5;
const TRACK_ADD_MAX_ATTEMPTS: usize = 1 + TRACK_ADD_MAX_RETRIES;

static IPC_COUNTER: AtomicU64 = AtomicU64::new(0);

pub const AUTO_WATCHING_MIN_POS_SECS: f64 = 5.0;
const AUTO_WATCHING_SHORT_CLIP_SECS: f64 = 15.0;

/// Returns `true` once playback is confirmed active (`duration > 0` and either
/// `position_secs >= 5.0` or a short clip under `15s` has started).
pub fn should_trigger_auto_watching(snap: PlaybackSnapshot) -> bool {
    if snap.duration_secs <= 0.0 || !snap.duration_secs.is_finite() {
        return false;
    }
    snap.position_secs >= AUTO_WATCHING_MIN_POS_SECS
        || snap.duration_secs < AUTO_WATCHING_SHORT_CLIP_SECS
}

/// Generates a unique IPC socket / Named Pipe path for a playback session.
pub fn generate_ipc_path() -> String {
    let pid = std::process::id();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = IPC_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!("anistream-ipc-{pid}-{ts}-{seq}");

    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("{name}.sock"))
            .to_string_lossy()
            .into_owned()
    }

    #[cfg(windows)]
    {
        format!(r"\\.\pipe\{name}")
    }
}

/// Background JSON IPC client polling playback progress from `mpv` / `IINA`.
pub struct IpcMonitor {
    ipc_path: String,
    snapshot: Arc<Mutex<Option<PlaybackSnapshot>>>,
    warning: Arc<Mutex<Option<String>>>,
    track_status: Arc<Mutex<Option<String>>>,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl IpcMonitor {
    /// Spawns background IPC socket polling every 2 seconds.
    pub fn spawn(ipc_path: impl Into<String>) -> Self {
        Self::spawn_with_tracks(ipc_path, Vec::new())
    }

    /// Spawns an IPC monitor that also attaches external audio/subtitle tracks via `audio-add` / `sub-add`.
    pub fn spawn_with_tracks(
        ipc_path: impl Into<String>,
        external_tracks: Vec<(TrackKind, String)>,
    ) -> Self {
        let ipc_path = ipc_path.into();
        let snapshot = Arc::new(Mutex::new(None));
        let warning = Arc::new(Mutex::new(None));
        let track_status = Arc::new(Mutex::new(None));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let task = tokio::spawn(run_ipc_loop(
            ipc_path.clone(),
            external_tracks,
            Arc::clone(&snapshot),
            Arc::clone(&warning),
            Arc::clone(&track_status),
            shutdown_rx,
        ));

        Self {
            ipc_path,
            snapshot,
            warning,
            track_status,
            shutdown_tx,
            task: Some(task),
        }
    }

    /// Returns the latest valid playback position snapshot if available.
    pub async fn latest_snapshot(&self) -> Option<PlaybackSnapshot> {
        *self.snapshot.lock().await
    }

    /// Returns any IPC warning if the socket could not be opened or exited with an error.
    pub async fn warning(&self) -> Option<String> {
        self.warning.lock().await.clone()
    }

    /// Returns the IPC external track attachment status for logs and telemetry.
    pub async fn track_status(&self) -> Option<String> {
        self.track_status.lock().await.clone()
    }

    /// Stops background polling, removes the Unix socket file, and returns the final snapshot.
    pub async fn stop(mut self) -> (Option<PlaybackSnapshot>, Option<String>) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
        }
        cleanup_unix_socket(&self.ipc_path);
        let snap = *self.snapshot.lock().await;
        let warn = self.warning.lock().await.clone();
        (snap, warn)
    }
}

impl Drop for IpcMonitor {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        cleanup_unix_socket(&self.ipc_path);
    }
}

fn cleanup_unix_socket(ipc_path: &str) {
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(ipc_path);
    }
    #[cfg(not(unix))]
    {
        let _ = ipc_path;
    }
}

#[derive(Debug, Default)]
struct PollAccumulator {
    last_position_secs: Option<f64>,
    last_duration_secs: Option<f64>,
    last_eof_reached: bool,
}

impl PollAccumulator {
    fn apply(&mut self, prop: IpcPropertyKind, reply: &IpcPropertyReply) -> Option<PlaybackSnapshot> {
        if reply.error != "success" {
            return None;
        }
        let data = reply.data.as_ref()?;

        match prop {
            IpcPropertyKind::TimePos => {
                if let Some(pos) = data.as_f64()
                    && pos.is_finite()
                    && pos >= 0.0
                {
                    self.last_position_secs = Some(pos);
                }
            }
            IpcPropertyKind::Duration => {
                if let Some(dur) = data.as_f64()
                    && dur.is_finite()
                    && dur > 0.0
                {
                    self.last_duration_secs = Some(dur);
                }
            }
            IpcPropertyKind::EofReached => {
                if let Some(eof) = data.as_bool() {
                    self.last_eof_reached = eof;
                }
            }
        }

        self.snapshot()
    }

    fn snapshot(&self) -> Option<PlaybackSnapshot> {
        let dur = self.last_duration_secs.unwrap_or(0.0);
        let pos = self.last_position_secs?;
        Some(PlaybackSnapshot {
            position_secs: pos,
            duration_secs: dur,
            eof_reached: self.last_eof_reached,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IpcPropertyKind {
    TimePos,
    Duration,
    EofReached,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct IpcPropertyReply {
    request_id: u64,
    error: String,
    #[serde(default)]
    data: Option<serde_json::Value>,
}

fn build_get_property_cmd(property: &str, request_id: u64) -> String {
    format!("{{\"command\":[\"get_property\",\"{property}\"],\"request_id\":{request_id}}}\n")
}

/// Builds a JSON IPC `audio-add` / `sub-add` command in `"select"` mode.
pub fn build_track_add_cmd(kind: TrackKind, target: &str, request_id: u64) -> String {
    let cmd = match kind {
        TrackKind::Audio => "audio-add",
        TrackKind::Subtitle => "sub-add",
    };
    let payload = serde_json::json!({
        "command": [cmd, target, "select"],
        "request_id": request_id,
    });
    format!("{payload}\n")
}

fn parse_ipc_response_line(line: &str) -> Option<IpcPropertyReply> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str::<IpcPropertyReply>(trimmed).ok()
}

async fn run_ipc_loop(
    ipc_path: String,
    external_tracks: Vec<(TrackKind, String)>,
    snapshot: Arc<Mutex<Option<PlaybackSnapshot>>>,
    warning: Arc<Mutex<Option<String>>>,
    track_status: Arc<Mutex<Option<String>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let stream = match connect_with_retry(&ipc_path, &mut shutdown_rx).await {
        ConnectOutcome::Connected(s) => {
            crate::log_info!(
                crate::logger::LogCategory::Ipc,
                "IPC",
                "connected to IPC socket {ipc_path}"
            );
            s
        }
        ConnectOutcome::Cancelled => return,
        ConnectOutcome::TimedOut(reason) => {
            let msg = format!(
                "failed to connect to player IPC ({reason}); playback progress for this session will not be saved"
            );
            crate::log_error!(crate::logger::LogCategory::Ipc, "IPC", "{msg}");
            *warning.lock().await = Some(msg);
            return;
        }
    };

    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut next_req_id: u64 = 1;

    if !external_tracks.is_empty() {
        *track_status.lock().await = Some("IPC: waiting for video stream initialization...".to_owned());
        match wait_for_media_ready(&mut reader, &mut write_half, &mut next_req_id, &mut shutdown_rx)
            .await
        {
            WaitMediaOutcome::Ready => {
                crate::log_info!(
                    crate::logger::LogCategory::Ipc,
                    "IPC",
                    "player ready (duration/time-pos valid), sending {} external tracks",
                    external_tracks.len()
                );
            }
            WaitMediaOutcome::TimedOut => {
                crate::log_warn!(
                    crate::logger::LogCategory::Ipc,
                    "IPC",
                    "duration/time-pos not ready within 15s, trying to attach external track anyway"
                );
                *track_status.lock().await = Some(
                    "IPC: duration timeout (15s), trying to attach external track..."
                        .to_owned(),
                );
            }
            WaitMediaOutcome::CancelledOrClosed => return,
        }

        match attach_external_tracks_via_ipc(
            &mut reader,
            &mut write_half,
            &external_tracks,
            &mut next_req_id,
            &mut shutdown_rx,
        )
        .await
        {
            Ok(ok_status) => {
                crate::log_info!(crate::logger::LogCategory::Ipc, "IPC", "{ok_status}");
                *track_status.lock().await = Some(ok_status);
            }
            Err(track_err) => {
                crate::log_error!(crate::logger::LogCategory::Ipc, "IPC", "{track_err}");
                *track_status.lock().await = Some(track_err.clone());
                *warning.lock().await = Some(track_err);
            }
        }
    }

    poll_connected_stream(reader, write_half, next_req_id, snapshot, shutdown_rx).await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitMediaOutcome {
    Ready,
    TimedOut,
    CancelledOrClosed,
}

fn reply_has_valid_number(reply: &IpcPropertyReply, require_positive: bool) -> bool {
    if reply.error != "success" {
        return false;
    }
    let Some(val) = reply.data.as_ref().and_then(|d| d.as_f64()) else {
        return false;
    };
    if !val.is_finite() {
        return false;
    }
    if require_positive {
        val > 0.0
    } else {
        val >= 0.0
    }
}

async fn wait_for_media_ready<R, W>(
    reader: &mut BufReader<R>,
    write_half: &mut W,
    next_req_id: &mut u64,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> WaitMediaOutcome
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let deadline = tokio::time::Instant::now() + MEDIA_READY_TIMEOUT;
    let mut line = String::new();

    loop {
        if *shutdown_rx.borrow() {
            return WaitMediaOutcome::CancelledOrClosed;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return WaitMediaOutcome::TimedOut;
        }

        let id_dur = *next_req_id;
        let id_pos = next_req_id.wrapping_add(1);
        *next_req_id = next_req_id.wrapping_add(2);

        let batch = format!(
            "{}{}",
            build_get_property_cmd("duration", id_dur),
            build_get_property_cmd("time-pos", id_pos),
        );
        if write_half.write_all(batch.as_bytes()).await.is_err()
            || write_half.flush().await.is_err()
        {
            return WaitMediaOutcome::CancelledOrClosed;
        }

        let reply_deadline = (tokio::time::Instant::now() + POLL_REPLY_TIMEOUT).min(deadline);
        let mut seen_dur = false;
        let mut seen_pos = false;

        while !(seen_dur && seen_pos) {
            let now_inner = tokio::time::Instant::now();
            if now_inner >= reply_deadline {
                break;
            }
            line.clear();
            let read_res = tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return WaitMediaOutcome::CancelledOrClosed;
                    }
                    continue;
                }
                res = tokio::time::timeout(reply_deadline - now_inner, reader.read_line(&mut line)) => res,
            };

            match read_res {
                Ok(Ok(0)) | Ok(Err(_)) => return WaitMediaOutcome::CancelledOrClosed,
                Ok(Ok(_)) => {
                    let Some(reply) = parse_ipc_response_line(&line) else {
                        continue;
                    };
                    if reply.request_id == id_dur {
                        seen_dur = true;
                        if reply_has_valid_number(&reply, true) {
                            return WaitMediaOutcome::Ready;
                        }
                    } else if reply.request_id == id_pos {
                        seen_pos = true;
                        if reply_has_valid_number(&reply, false) {
                            return WaitMediaOutcome::Ready;
                        }
                    }
                }
                Err(_) => break,
            }
        }

        let sleep_for = MEDIA_READY_POLL_INTERVAL.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        if sleep_for.is_zero() {
            return WaitMediaOutcome::TimedOut;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return WaitMediaOutcome::CancelledOrClosed;
                }
            }
            _ = tokio::time::sleep(sleep_for) => {}
        }
    }
}

async fn attach_external_tracks_via_ipc<R, W>(
    reader: &mut BufReader<R>,
    write_half: &mut W,
    tracks: &[(TrackKind, String)],
    next_req_id: &mut u64,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> std::result::Result<String, String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut errors = Vec::new();
    let mut attached_labels = Vec::new();

    for (kind, target) in tracks {
        let mut last_err: Option<String> = None;
        let mut attached = false;
        let label = match kind {
            TrackKind::Audio => "audio-add",
            TrackKind::Subtitle => "sub-add",
        };

        for attempt in 0..TRACK_ADD_MAX_ATTEMPTS {
            if *shutdown_rx.borrow() {
                return Ok("IPC: interrupted on shutdown".to_owned());
            }

            let req_id = *next_req_id;
            *next_req_id = next_req_id.wrapping_add(1);
            let cmd = build_track_add_cmd(*kind, target, req_id);
            crate::log_info!(
                crate::logger::LogCategory::Ipc,
                "IPC",
                "sending {label} (attempt {}/{}): {target}",
                attempt + 1,
                TRACK_ADD_MAX_ATTEMPTS
            );

            if write_half.write_all(cmd.as_bytes()).await.is_err()
                || write_half.flush().await.is_err()
            {
                return Err("IPC connection closed while attaching external track".to_owned());
            }

            match read_single_command_reply(reader, req_id, TRACK_ADD_REPLY_TIMEOUT, shutdown_rx)
                .await
            {
                CommandReplyOutcome::Success => {
                    crate::log_info!(
                        crate::logger::LogCategory::Ipc,
                        "IPC",
                        "reply {label}: error=\"success\""
                    );
                    attached = true;
                    attached_labels.push(format!("{label} (attempt {})", attempt + 1));
                    break;
                }
                CommandReplyOutcome::Error(err) => {
                    crate::log_warn!(
                        crate::logger::LogCategory::Ipc,
                        "IPC",
                        "reply {label} (attempt {}): error=\"{err}\"",
                        attempt + 1
                    );
                    last_err = Some(err);
                }
                CommandReplyOutcome::TimedOut => {
                    crate::log_warn!(
                        crate::logger::LogCategory::Ipc,
                        "IPC",
                        "reply timeout for {label} (attempt {})",
                        attempt + 1
                    );
                    last_err = Some("timeout".to_owned());
                }
                CommandReplyOutcome::Closed | CommandReplyOutcome::Cancelled => {
                    return Ok("IPC: connection closed".to_owned());
                }
            }

            if attempt + 1 < TRACK_ADD_MAX_ATTEMPTS {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return Ok("IPC: interrupted on shutdown".to_owned());
                        }
                    }
                    _ = tokio::time::sleep(TRACK_ADD_RETRY_DELAY) => {}
                }
            }
        }

        if !attached && let Some(err) = last_err {
            errors.push(format!(
                "{label} failed after {TRACK_ADD_MAX_ATTEMPTS} attempts: {err}"
            ));
        }
    }

    if errors.is_empty() {
        Ok(format!(
            "IPC: attached external tracks [{}]",
            attached_labels.join(", ")
        ))
    } else {
        Err(format!(
            "failed to attach external track via IPC ({})",
            errors.join("; ")
        ))
    }
}

enum CommandReplyOutcome {
    Success,
    Error(String),
    TimedOut,
    Closed,
    Cancelled,
}

async fn read_single_command_reply<R>(
    reader: &mut BufReader<R>,
    expected_req_id: u64,
    timeout: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> CommandReplyOutcome
where
    R: AsyncRead + Unpin,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut line = String::new();

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return CommandReplyOutcome::TimedOut;
        }
        line.clear();

        let read_res = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return CommandReplyOutcome::Cancelled;
                }
                continue;
            }
            res = tokio::time::timeout(deadline - now, reader.read_line(&mut line)) => res,
        };

        match read_res {
            Ok(Ok(0)) => return CommandReplyOutcome::Closed,
            Ok(Ok(_)) => {
                let Some(reply) = parse_ipc_response_line(&line) else {
                    continue;
                };
                if reply.request_id != expected_req_id {
                    continue;
                }
                if reply.error == "success" {
                    return CommandReplyOutcome::Success;
                }
                return CommandReplyOutcome::Error(reply.error);
            }
            Ok(Err(_)) => return CommandReplyOutcome::Closed,
            Err(_) => return CommandReplyOutcome::TimedOut,
        }
    }
}

#[cfg(unix)]
type PlatformIpcStream = tokio::net::UnixStream;
#[cfg(windows)]
type PlatformIpcStream = tokio::net::windows::named_pipe::NamedPipeClient;

enum ConnectOutcome {
    Connected(PlatformIpcStream),
    Cancelled,
    TimedOut(String),
}

async fn connect_with_retry(
    ipc_path: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> ConnectOutcome {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;

    loop {
        if *shutdown_rx.borrow() {
            return ConnectOutcome::Cancelled;
        }

        let last_err = match try_connect_once(ipc_path).await {
            Ok(stream) => return ConnectOutcome::Connected(stream),
            Err(err) => err.to_string(),
        };

        let now = tokio::time::Instant::now();
        if now >= deadline {
            return ConnectOutcome::TimedOut(last_err);
        }

        let sleep_for = CONNECT_RETRY_INTERVAL.min(deadline - now);
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return ConnectOutcome::Cancelled;
                }
            }
            _ = tokio::time::sleep(sleep_for) => {}
        }
    }
}

async fn try_connect_once(ipc_path: &str) -> std::io::Result<PlatformIpcStream> {
    #[cfg(unix)]
    {
        tokio::net::UnixStream::connect(ipc_path).await
    }

    #[cfg(windows)]
    {
        tokio::net::windows::named_pipe::ClientOptions::new().open(ipc_path)
    }
}

async fn poll_connected_stream<R, W>(
    mut reader: BufReader<R>,
    mut write_half: W,
    mut next_req_id: u64,
    snapshot: Arc<Mutex<Option<PlaybackSnapshot>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut acc = PollAccumulator::default();
    let mut ticker = tokio::time::interval(POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = ticker.tick() => {
                let id_pos = next_req_id;
                let id_dur = next_req_id + 1;
                let id_eof = next_req_id + 2;
                next_req_id = next_req_id.wrapping_add(3);

                let batch = format!(
                    "{}{}{}",
                    build_get_property_cmd("time-pos", id_pos),
                    build_get_property_cmd("duration", id_dur),
                    build_get_property_cmd("eof-reached", id_eof),
                );

                if write_half.write_all(batch.as_bytes()).await.is_err()
                    || write_half.flush().await.is_err()
                {
                    break;
                }

                let poll_ok = read_poll_replies(
                    &mut reader,
                    id_pos,
                    id_dur,
                    id_eof,
                    &mut acc,
                    &snapshot,
                    &mut shutdown_rx,
                )
                .await;

                if !poll_ok {
                    break;
                }
            }
        }
    }
}

async fn read_poll_replies<R>(
    reader: &mut BufReader<R>,
    id_pos: u64,
    id_dur: u64,
    id_eof: u64,
    acc: &mut PollAccumulator,
    snapshot: &Arc<Mutex<Option<PlaybackSnapshot>>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool
where
    R: AsyncRead + Unpin,
{
    let mut seen_pos = false;
    let mut seen_dur = false;
    let mut seen_eof = false;
    let deadline = tokio::time::Instant::now() + POLL_REPLY_TIMEOUT;
    let mut line = String::new();

    while !(seen_pos && seen_dur && seen_eof) {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        line.clear();

        let read_res = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return false;
                }
                continue;
            }
            res = tokio::time::timeout(deadline - now, reader.read_line(&mut line)) => res,
        };

        match read_res {
            Ok(Ok(0)) => return false, // Player closed IPC socket.
            Ok(Ok(_)) => {
                let Some(reply) = parse_ipc_response_line(&line) else {
                    // Ignore asynchronous events (`{"event": "..."}`).
                    continue;
                };

                let prop = if reply.request_id == id_pos {
                    seen_pos = true;
                    Some(IpcPropertyKind::TimePos)
                } else if reply.request_id == id_dur {
                    seen_dur = true;
                    Some(IpcPropertyKind::Duration)
                } else if reply.request_id == id_eof {
                    seen_eof = true;
                    Some(IpcPropertyKind::EofReached)
                } else {
                    None
                };

                if let Some(prop) = prop
                    && let Some(snap) = acc.apply(prop, &reply)
                {
                    *snapshot.lock().await = Some(snap);
                }
            }
            Ok(Err(_)) => return false,
            Err(_) => break,
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mpv_ipc_replies_and_ignores_async_events() {
        assert!(parse_ipc_response_line(r#"{"event":"file-loaded"}"#).is_none());
        assert!(parse_ipc_response_line("").is_none());

        let pos_reply =
            parse_ipc_response_line(r#"{"data":312.5,"request_id":1,"error":"success"}"#).unwrap();
        let dur_reply =
            parse_ipc_response_line(r#"{"data":1440.0,"request_id":2,"error":"success"}"#).unwrap();
        let eof_reply =
            parse_ipc_response_line(r#"{"data":false,"request_id":3,"error":"success"}"#).unwrap();
        let unavail_reply =
            parse_ipc_response_line(r#"{"request_id":4,"error":"property unavailable"}"#).unwrap();

        let mut acc = PollAccumulator::default();
        assert!(acc.apply(IpcPropertyKind::TimePos, &unavail_reply).is_none());
        assert_eq!(
            acc.apply(IpcPropertyKind::TimePos, &pos_reply),
            Some(PlaybackSnapshot {
                position_secs: 312.5,
                duration_secs: 0.0,
                eof_reached: false,
            })
        );
        assert_eq!(
            acc.apply(IpcPropertyKind::Duration, &dur_reply),
            Some(PlaybackSnapshot {
                position_secs: 312.5,
                duration_secs: 1440.0,
                eof_reached: false,
            })
        );
        assert_eq!(
            acc.apply(IpcPropertyKind::EofReached, &eof_reply),
            Some(PlaybackSnapshot {
                position_secs: 312.5,
                duration_secs: 1440.0,
                eof_reached: false,
            })
        );

        let eof_true =
            parse_ipc_response_line(r#"{"data":true,"request_id":6,"error":"success"}"#).unwrap();
        assert_eq!(
            acc.apply(IpcPropertyKind::EofReached, &eof_true),
            Some(PlaybackSnapshot {
                position_secs: 312.5,
                duration_secs: 1440.0,
                eof_reached: true,
            })
        );
    }

    #[test]
    fn generates_platform_ipc_path() {
        let path = generate_ipc_path();
        #[cfg(unix)]
        assert!(path.ends_with(".sock"));
        #[cfg(windows)]
        assert!(path.starts_with(r"\\.\pipe\anistream-ipc-"));
    }

    #[test]
    fn builds_ipc_track_add_commands_with_select() {
        let audio = build_track_add_cmd(
            TrackKind::Audio,
            "http://127.0.0.1:5000/stream/1/Rus%20sound.mka",
            7,
        );
        let v: serde_json::Value = serde_json::from_str(audio.trim()).unwrap();
        assert_eq!(v["request_id"], 7);
        assert_eq!(
            v["command"],
            serde_json::json!([
                "audio-add",
                "http://127.0.0.1:5000/stream/1/Rus%20sound.mka",
                "select"
            ])
        );

        let sub = build_track_add_cmd(TrackKind::Subtitle, "http://127.0.0.1:5000/stream/2/sub.ass", 8);
        let vs: serde_json::Value = serde_json::from_str(sub.trim()).unwrap();
        assert_eq!(
            vs["command"],
            serde_json::json!([
                "sub-add",
                "http://127.0.0.1:5000/stream/2/sub.ass",
                "select"
            ])
        );
    }

    #[tokio::test]
    async fn retries_ipc_audio_add_until_demuxer_returns_success() {
        let (client_stream, server_stream) = tokio::io::duplex(4096);
        let (client_r, mut client_w) = tokio::io::split(client_stream);
        let mut client_reader = BufReader::new(client_r);

        let server_task = tokio::spawn(async move {
            let (srv_r, mut srv_w) = tokio::io::split(server_stream);
            let mut srv_reader = BufReader::new(srv_r);
            let mut line = String::new();

            // Attempt 1 -> simulate demuxer still initializing
            srv_reader.read_line(&mut line).await.unwrap();
            let req1: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id1 = req1["request_id"].as_u64().unwrap();
            srv_w
                .write_all(b"{\"event\":\"file-loaded\"}\n")
                .await
                .unwrap();
            srv_w
                .write_all(format!("{{\"request_id\":{id1},\"error\":\"error running command\"}}\n").as_bytes())
                .await
                .unwrap();
            srv_w.flush().await.unwrap();

            // Attempt 2 -> success
            line.clear();
            srv_reader.read_line(&mut line).await.unwrap();
            let req2: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id2 = req2["request_id"].as_u64().unwrap();
            assert_eq!(req2["command"][0], "audio-add");
            assert_eq!(req2["command"][2], "select");
            srv_w
                .write_all(format!("{{\"request_id\":{id2},\"error\":\"success\"}}\n").as_bytes())
                .await
                .unwrap();
            srv_w.flush().await.unwrap();
        });

        let (_tx, mut shutdown_rx) = watch::channel(false);
        let mut next_id = 1u64;
        let res = attach_external_tracks_via_ipc(
            &mut client_reader,
            &mut client_w,
            &[(TrackKind::Audio, "http://127.0.0.1:5000/stream/1/track.mka".to_owned())],
            &mut next_id,
            &mut shutdown_rx,
        )
        .await;
        assert!(res.is_ok(), "expected retry to succeed: {res:?}");
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn waits_for_duration_before_sending_ipc_audio_add() {
        let (client_stream, server_stream) = tokio::io::duplex(4096);
        let (client_r, mut client_w) = tokio::io::split(client_stream);
        let mut client_reader = BufReader::new(client_r);

        let server_task = tokio::spawn(async move {
            let (srv_r, mut srv_w) = tokio::io::split(server_stream);
            let mut srv_reader = BufReader::new(srv_r);
            let mut line = String::new();

            // Round 1: duration and time-pos unavailable yet.
            for _ in 0..2 {
                line.clear();
                srv_reader.read_line(&mut line).await.unwrap();
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(req["command"][0], "get_property");
                let id = req["request_id"].as_u64().unwrap();
                srv_w
                    .write_all(
                        format!("{{\"request_id\":{id},\"error\":\"property unavailable\"}}\n")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            srv_w.flush().await.unwrap();

            // Round 2: duration returns a valid number while time-pos is still unavailable.
            line.clear();
            srv_reader.read_line(&mut line).await.unwrap();
            let req_dur: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req_dur["command"][0], "get_property");
            assert_eq!(req_dur["command"][1], "duration");
            let id_dur = req_dur["request_id"].as_u64().unwrap();

            line.clear();
            srv_reader.read_line(&mut line).await.unwrap();
            let req_pos: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id_pos = req_pos["request_id"].as_u64().unwrap();

            srv_w
                .write_all(
                    format!("{{\"data\":1420.5,\"request_id\":{id_dur},\"error\":\"success\"}}\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
            srv_w
                .write_all(
                    format!("{{\"request_id\":{id_pos},\"error\":\"property unavailable\"}}\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
            srv_w.flush().await.unwrap();

            // audio-add must only be sent after a valid duration is observed.
            line.clear();
            srv_reader.read_line(&mut line).await.unwrap();
            let req_add: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req_add["command"][0], "audio-add");
            assert_eq!(req_add["command"][2], "select");
            let id_add = req_add["request_id"].as_u64().unwrap();
            srv_w
                .write_all(format!("{{\"request_id\":{id_add},\"error\":\"success\"}}\n").as_bytes())
                .await
                .unwrap();
            srv_w.flush().await.unwrap();
        });

        let (_tx, mut shutdown_rx) = watch::channel(false);
        let mut next_id = 1u64;
        let ready = wait_for_media_ready(
            &mut client_reader,
            &mut client_w,
            &mut next_id,
            &mut shutdown_rx,
        )
        .await;
        assert_eq!(ready, WaitMediaOutcome::Ready);

        let res = attach_external_tracks_via_ipc(
            &mut client_reader,
            &mut client_w,
            &[(TrackKind::Audio, "http://127.0.0.1:5000/stream/1/track.mka".to_owned())],
            &mut next_id,
            &mut shutdown_rx,
        )
        .await;
        assert!(res.is_ok(), "expected audio-add after duration: {res:?}");
        server_task.await.unwrap();
    }

    #[test]
    fn triggers_auto_watching_after_threshold_or_immediately_for_short_clips() {
        assert!(!should_trigger_auto_watching(PlaybackSnapshot {
            position_secs: 10.0,
            duration_secs: 0.0,
            eof_reached: false,
        }));
        assert!(!should_trigger_auto_watching(PlaybackSnapshot {
            position_secs: 4.9,
            duration_secs: 1420.0,
            eof_reached: false,
        }));
        assert!(should_trigger_auto_watching(PlaybackSnapshot {
            position_secs: 5.0,
            duration_secs: 1420.0,
            eof_reached: false,
        }));
        assert!(should_trigger_auto_watching(PlaybackSnapshot {
            position_secs: 0.2,
            duration_secs: 12.0,
            eof_reached: false,
        }));
    }
}
