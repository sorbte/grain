//! Recursive file watching, drift classification/evidence/restoration and
//! reconciliation (`docs/architecture.md` §6.3).
//!
//! OS watch events are hints only: startup and periodic reconciliation scans
//! are authoritative, so missed events never silently drop an external change.
//! When the platform watch limit is hit the watcher degrades to a `PollWatcher`
//! plus periodic full scans and records the degradation instead of dropping
//! events.

pub(crate) mod drift;

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use notify::{Config, EventKindMask, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::json;

use crate::config::Settings;
use crate::engine::Engine;
use crate::error::{GrainError, Result};
use crate::layout::DataDir;

/// How often a native (event-driven) watcher still runs a full reconciliation
/// scan as the "missed events" safety net (§5.9: 启动/定期快扫对账兜底).
const FULL_SCAN_INTERVAL_SECS: u64 = 600;
/// Hourly drift/trash retention maintenance (§5.9).
const MAINTENANCE_INTERVAL_SECS: u64 = 3600;

/// Counters returned by one reconciliation pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub checked: usize,
    pub unchanged: usize,
    pub restored: usize,
    pub missing_restored: usize,
    pub unregistered: Vec<String>,
    pub corrupt: Vec<String>,
    pub failed: Vec<String>,
}

/// Running watcher. Stops cooperatively when dropped or stopped.
pub struct WatchHandle {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    polling: Arc<AtomicBool>,
}

impl std::fmt::Debug for WatchHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchHandle")
            .field("polling", &self.is_polling())
            .finish()
    }
}

impl WatchHandle {
    /// True when the watcher runs in the documented polling fallback mode.
    pub fn is_polling(&self) -> bool {
        self.polling.load(Ordering::Relaxed)
    }

    /// Signal the watcher to stop and wait for it (bounded by the poll loop).
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Ignore rules and managed scope (§6.3)
// ---------------------------------------------------------------------------

/// Ignore rules from §6.3: `.git/`, `.grain/`, temporary/editor files, hidden
/// files, non-Markdown and (`secrets/.vault/**`).
///
/// The rule is purely lexical; callers additionally skip symlinks after a
/// `symlink_metadata` check.
pub fn should_ignore(relative: &str) -> bool {
    if relative.is_empty() {
        return true;
    }
    let normalized = relative.replace('\\', "/");
    let normalized = normalized.trim_matches('/');
    if normalized.is_empty() {
        return true;
    }
    for component in normalized.split('/') {
        if component == ".git" || component == ".grain" {
            return true;
        }
    }
    let name = normalized.rsplit('/').next().unwrap_or_default();
    if name.is_empty() || name == ".DS_Store" {
        return true;
    }
    // Editor/atomic-write leftovers and other hidden entries.
    if name.starts_with('.') {
        return true;
    }
    if name.starts_with("~$") {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tmp")
        || lower.ends_with(".swp")
        || lower.ends_with(".swo")
        || lower.ends_with(".bak")
        || lower.ends_with(".crdownload")
    {
        return true;
    }
    if !lower.ends_with(".md") {
        return true;
    }
    // `secrets/` only manages top-level `secrets/*.md`; `.vault/**` is out of
    // scope (§5.4 收录范围).
    if let Some(rest) = normalized.strip_prefix("secrets/") {
        if rest.is_empty() || rest.contains('/') || rest.starts_with('.') {
            return true;
        }
    }
    false
}

/// Ignore rules for directories while scanning: `.git`, `.grain`, hidden,
/// temporary and (below `secrets/`) any subdirectory are out of scope.
fn should_ignore_dir(relative: &str) -> bool {
    let normalized = relative.replace('\\', "/");
    let normalized = normalized.trim_matches('/');
    if normalized.is_empty() {
        return true;
    }
    for component in normalized.split('/') {
        if component == ".git" || component == ".grain" {
            return true;
        }
        if component.starts_with('.') {
            return true;
        }
        let lower = component.to_ascii_lowercase();
        if lower.ends_with(".tmp") || lower.ends_with(".swp") || lower.ends_with(".swo") {
            return true;
        }
    }
    // `secrets/` has no managed subdirectories (`secrets/.vault/**` excluded).
    normalized.starts_with("secrets/")
}

/// True when `relative` is a managed Markdown file (`notes/**/*.md`,
/// `secrets/*.md`) that takes part in drift classification.
pub(crate) fn is_managed_file(relative: &str) -> bool {
    if should_ignore(relative) {
        return false;
    }
    relative.starts_with("notes/") || relative.starts_with("secrets/")
}

/// True when `relative` is `notes`, `secrets` or lies below one of them. Used to
/// expand directory events into the files they contain.
pub(crate) fn is_managed_prefix(relative: &str) -> bool {
    let normalized = relative.replace('\\', "/");
    let normalized = normalized.trim_end_matches('/');
    if normalized.is_empty() {
        return false;
    }
    if normalized
        .split('/')
        .any(|part| part == ".grain" || part == ".git")
    {
        return false;
    }
    normalized == "notes"
        || normalized == "secrets"
        || normalized.starts_with("notes/")
        || normalized.starts_with("secrets/")
}

/// Recursively collect managed Markdown files below `relative` (a data-dir
/// relative path such as `notes` or `notes/project`). Symlinks are skipped.
pub(crate) fn scan_managed_under(data_dir: &DataDir, relative: &str) -> Result<Vec<String>> {
    let normalized = relative.replace('\\', "/");
    let normalized = normalized.trim_end_matches('/');
    if !is_managed_prefix(normalized) {
        return Ok(Vec::new());
    }
    let root = data_dir.absolute(normalized);
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    if normalized == "secrets" {
        collect_secrets(&root, &mut out)?;
    } else {
        collect_markdown(&root, normalized, &mut out)?;
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// All managed Markdown files currently present under `notes/` and `secrets/`.
pub(crate) fn scan_managed_files(data_dir: &DataDir) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let notes = data_dir.notes_dir();
    if notes.is_dir() {
        collect_markdown(&notes, "notes", &mut out)?;
    }
    let secrets = data_dir.secrets_dir();
    if secrets.is_dir() {
        collect_secrets(&secrets, &mut out)?;
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn collect_markdown(dir: &Path, relative: &str, out: &mut Vec<String>) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|error| {
        GrainError::io_reason(
            "watch_scan",
            format!("读取目录失败 {}: {error}", dir.display()),
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            GrainError::io_reason("watch_scan", format!("读取目录条目失败: {error}"))
        })?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            GrainError::io_reason(
                "watch_scan",
                format!("读取文件属性失败 {}: {error}", path.display()),
            )
        })?;
        let file_type = metadata.file_type();
        // Ignore symlinks entirely (§6.3) — do not follow, do not count.
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let child_relative = format!("{relative}/{name}");
        if file_type.is_dir() {
            if !should_ignore_dir(&child_relative) {
                collect_markdown(&path, &child_relative, out)?;
            }
            continue;
        }
        if file_type.is_file() && is_managed_file(&child_relative) {
            out.push(child_relative);
        }
    }
    Ok(())
}

fn collect_secrets(dir: &Path, out: &mut Vec<String>) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|error| {
        GrainError::io_reason(
            "watch_scan",
            format!("读取 secrets 目录失败 {}: {error}", dir.display()),
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            GrainError::io_reason("watch_scan", format!("读取目录条目失败: {error}"))
        })?;
        let name = entry.file_name().to_string_lossy().to_string();
        let relative = format!("secrets/{name}");
        if !is_managed_file(&relative) {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            GrainError::io_reason(
                "watch_scan",
                format!("读取文件属性失败 {}: {error}", path.display()),
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            continue;
        }
        out.push(relative);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Daemon log events (no note content, no secrets — §8.7/§6.13)
// ---------------------------------------------------------------------------

/// Append one JSON event to `daemon.log`.
///
/// Delegates to [`Engine::emit_log_line`] so a daemon process uses its rotating
/// `Logger` (honouring `daemon.logMaxBytes`/`daemon.logKeepFiles`) instead of
/// bypassing rotation with a direct append (`§5.11`/§5.7).
pub(crate) fn log_event(engine: &Engine, event: &str, fields: serde_json::Value) {
    let mut object = serde_json::Map::new();
    object.insert("v".to_string(), json!(1));
    object.insert("ts".to_string(), json!(crate::layout::now_rfc3339()));
    object.insert("event".to_string(), json!(event));
    if let serde_json::Value::Object(map) = fields {
        for (key, value) in map {
            object.insert(key, value);
        }
    }
    let line = serde_json::Value::Object(object).to_string();
    engine.emit_log_line(&line);
}

/// One `intent.failed` event recovered from `daemon.log` (doctor surface).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IntentFailure {
    pub(crate) ts: Option<String>,
    pub(crate) kind: String,
    pub(crate) path: String,
    pub(crate) reason: String,
}

/// Read recent `intent.failed` events from the tail of `daemon.log`.
///
/// Only the last 256 KiB of the log are read and events older than `lookback`
/// are dropped so doctor reports stay bounded and never leak note content.
pub(crate) fn recent_intent_failures(engine: &Engine, lookback: Duration) -> Vec<IntentFailure> {
    const TAIL_BYTES: u64 = 256 * 1024;
    let path = engine.data_dir().daemon_log_path();
    let mut file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    let length = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    if length > TAIL_BYTES {
        use std::io::{Seek, SeekFrom};
        if file.seek(SeekFrom::End(-(TAIL_BYTES as i64))).is_err() {
            return Vec::new();
        }
    }
    let mut text = String::new();
    {
        use std::io::Read;
        if file.read_to_string(&mut text).is_err() {
            return Vec::new();
        }
    }
    let mut failures = Vec::new();
    let now = SystemTime::now();
    for line in text.lines() {
        if !line.contains("intent.failed") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("event").and_then(|event| event.as_str()) != Some("intent.failed") {
            continue;
        }
        let ts = value
            .get("ts")
            .and_then(|ts| ts.as_str())
            .map(|ts| ts.to_string());
        if let Some(stamp) = ts.as_deref() {
            if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(stamp) {
                let age = now
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64
                    - parsed.timestamp();
                if age > lookback.as_secs() as i64 {
                    continue;
                }
            }
        }
        failures.push(IntentFailure {
            ts,
            kind: value
                .get("kind")
                .and_then(|kind| kind.as_str())
                .unwrap_or("unknown")
                .to_string(),
            path: value
                .get("path")
                .and_then(|path| path.as_str())
                .unwrap_or_default()
                .to_string(),
            reason: value
                .get("reason")
                .and_then(|reason| reason.as_str())
                .unwrap_or_default()
                .to_string(),
        });
    }
    failures
}

// ---------------------------------------------------------------------------
// Watcher
// ---------------------------------------------------------------------------

enum Backend {
    Native(RecommendedWatcher),
    Poll(PollWatcher),
}

impl Backend {
    fn watch_dir(&mut self, path: &Path) -> notify::Result<()> {
        match self {
            Backend::Native(watcher) => watcher.watch(path, RecursiveMode::Recursive),
            Backend::Poll(watcher) => watcher.watch(path, RecursiveMode::Recursive),
        }
    }
}

fn watcher_dirs(engine: &Engine) -> Vec<PathBuf> {
    vec![
        engine.data_dir().notes_dir(),
        engine.data_dir().secrets_dir(),
    ]
}

/// True when a notify error means the platform watch limit was exceeded (or the
/// OS refuses new watches); the caller must degrade to polling (§6.3).
fn is_watch_limit_error(error: &notify::Error) -> bool {
    match &error.kind {
        notify::ErrorKind::MaxFilesWatch => true,
        notify::ErrorKind::WatchStartFailed => true,
        notify::ErrorKind::Io(io) => matches!(
            io.raw_os_error(),
            // ENOSPC / EMFILE / ENFILE (Linux inotify limits).
            Some(28) | Some(24) | Some(23)
        ),
        _ => false,
    }
}

fn describe_notify_error(error: &notify::Error) -> String {
    format!("{:?}: {error}", error.kind)
}

/// Why the watcher must switch to the polling backend (`§6.3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FallbackReason {
    /// The platform watch limit was hit (inotify `MaxFilesWatch`/ENOSPC, ...).
    WatchLimit,
}

impl FallbackReason {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            FallbackReason::WatchLimit => "watch_limit",
        }
    }
}

/// Pure fallback decision (`§6.3` "watch limit -> periodic polling fallback").
///
/// Kept free of I/O so both the error path and unit tests share one rule:
/// a watch-limit error on a native backend requests a fallback; an already
/// polling backend never downgrades twice and unrelated errors do not switch.
pub(crate) fn plan_fallback(limit_error: bool, already_polling: bool) -> Option<FallbackReason> {
    if already_polling || !limit_error {
        None
    } else {
        Some(FallbackReason::WatchLimit)
    }
}

fn poll_interval(settings: &Settings) -> Duration {
    Duration::from_secs(settings.watch_poll_fallback_secs().clamp(5, 3600))
}

fn start_poll_backend(
    tx: &Sender<notify::Result<notify::Event>>,
    interval: Duration,
) -> Result<Backend> {
    let tx = tx.clone();
    let handler = move |result: notify::Result<notify::Event>| {
        if let Ok(event) = &result {
            if is_ignorable_access_event(event) {
                return;
            }
        }
        let _ = tx.send(result);
    };
    PollWatcher::new(
        handler,
        Config::default()
            .with_poll_interval(interval)
            .with_event_kinds(EventKindMask::CORE),
    )
    .map(Backend::Poll)
    .map_err(|error| GrainError::io_reason("watch_init", format!("创建轮询监听失败: {error}")))
}

fn relative_from_absolute(engine: &Engine, path: &Path) -> Option<String> {
    let root = engine.data_dir().root();
    let stripped = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in stripped.components() {
        match component {
            std::path::Component::Normal(part) => {
                parts.push(part.to_string_lossy().to_string());
            }
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// True when a notify event is a pure access notification (open/close/other).
///
/// `notify` 9's default mask is `CORE | ACCESS_OPEN | ACCESS_CLOSE`; recursive
/// registration and the reconciliation reads themselves generate access events.
/// Delivering them feeds a self-sustaining loop (open -> reconcile -> open ...)
/// that flooded `daemon.log` and memory on Linux/inotify. Both backends now ask
/// for `EventKindMask::CORE`, and the handlers drop any surviving access event
/// as defense in depth (`§6.3`).
fn is_ignorable_access_event(event: &notify::Event) -> bool {
    matches!(event.kind, notify::EventKind::Access(_))
}

/// Spawn the notify-based recursive watcher (with polling fallback on watch
/// limit errors). Debouncing uses `watch.debounceMs`.
pub fn spawn_watch(engine: Arc<Engine>, settings: Settings) -> Result<WatchHandle> {
    spawn_watch_inner(engine, settings, false, None)
}

/// Test-only entry point that starts directly in the documented polling
/// fallback with an injectable (sub-second) poll interval, so the degraded path
/// can be exercised end to end (`§6.3` watch-limit fallback).
#[cfg(test)]
pub(crate) fn spawn_watch_polling(
    engine: Arc<Engine>,
    settings: Settings,
    interval: Duration,
) -> Result<WatchHandle> {
    spawn_watch_inner(engine, settings, true, Some(interval))
}

fn spawn_watch_inner(
    engine: Arc<Engine>,
    settings: Settings,
    force_poll: bool,
    poll_override: Option<Duration>,
) -> Result<WatchHandle> {
    let stop = Arc::new(AtomicBool::new(false));
    let polling = Arc::new(AtomicBool::new(false));
    // `watch.pollFallbackSeconds` has a 5 s production minimum; tests can inject
    // a shorter interval through `spawn_watch_polling`.
    let poll_every = poll_override.unwrap_or_else(|| poll_interval(&settings));

    let (tx, rx) = std::sync::mpsc::channel::<notify::Result<notify::Event>>();
    let handler_tx = tx.clone();
    let handler = move |result: notify::Result<notify::Event>| {
        if let Ok(event) = &result {
            if is_ignorable_access_event(event) {
                return;
            }
        }
        let _ = handler_tx.send(result);
    };

    // `EventKindMask::CORE` keeps create/remove/modify but excludes access
    // events; without it reconciliation reads keep re-triggering the watcher.
    let native_config = Config::default().with_event_kinds(EventKindMask::CORE);
    let mut backend = if force_poll {
        polling.store(true, Ordering::SeqCst);
        log_event(
            &engine,
            "watch.degraded",
            json!({ "mode": "poll", "forced": true, "intervalMs": poll_every.as_millis() }),
        );
        start_poll_backend(&tx, poll_every)?
    } else {
        match RecommendedWatcher::new(handler, native_config) {
            Ok(watcher) => Backend::Native(watcher),
            Err(error) => {
                log_event(
                    &engine,
                    "watch.fallback",
                    json!({
                        "reason": describe_notify_error(&error),
                        "mode": "poll",
                        "intervalMs": poll_every.as_millis(),
                    }),
                );
                polling.store(true, Ordering::SeqCst);
                start_poll_backend(&tx, poll_every)?
            }
        }
    };

    let dirs = watcher_dirs(&engine);
    let mut watched: HashSet<PathBuf> = HashSet::new();
    let mut need_fallback = false;
    let mut fallback_reason = String::new();
    for dir in &dirs {
        if !dir.is_dir() {
            // Created by the first write; the watcher thread adds it later.
            continue;
        }
        match backend.watch_dir(dir) {
            Ok(()) => {
                watched.insert(dir.clone());
            }
            Err(error) => {
                fallback_reason = describe_notify_error(&error);
                need_fallback = true;
                break;
            }
        }
    }

    if need_fallback && !polling.load(Ordering::Relaxed) {
        backend = start_poll_backend(&tx, poll_every)?;
        polling.store(true, Ordering::SeqCst);
        watched.clear();
        for dir in &dirs {
            if !dir.is_dir() {
                continue;
            }
            match backend.watch_dir(dir) {
                Ok(()) => {
                    watched.insert(dir.clone());
                }
                Err(error) => {
                    // Polling itself could not register the directory: the
                    // periodic full scan below is still authoritative, so keep
                    // going but make the condition visible.
                    log_event(
                        &engine,
                        "watch.error",
                        json!({
                            "reason": describe_notify_error(&error),
                            "path": dir.display().to_string(),
                        }),
                    );
                }
            }
        }
        log_event(
            &engine,
            "watch.fallback",
            json!({
                "reason": fallback_reason,
                "mode": "poll",
                "intervalMs": poll_every.as_millis(),
            }),
        );
    }

    let thread_engine = Arc::clone(&engine);
    let thread_stop = Arc::clone(&stop);
    let thread_polling = Arc::clone(&polling);
    let join = std::thread::Builder::new()
        .name("grain-watch".to_string())
        .spawn(move || {
            watcher_loop(
                thread_engine,
                thread_stop,
                thread_polling,
                backend,
                watched,
                settings,
                poll_every,
                rx,
                tx,
            );
        })
        .map_err(|error| {
            GrainError::io_reason("watch_thread", format!("启动监听线程失败: {error}"))
        })?;

    Ok(WatchHandle {
        stop,
        join: Some(join),
        polling,
    })
}

#[allow(clippy::too_many_arguments)]
fn watcher_loop(
    engine: Arc<Engine>,
    stop: Arc<AtomicBool>,
    polling: Arc<AtomicBool>,
    mut backend: Backend,
    mut watched: HashSet<PathBuf>,
    settings: Settings,
    poll_every: Duration,
    rx: Receiver<notify::Result<notify::Event>>,
    tx: Sender<notify::Result<notify::Event>>,
) {
    let debounce = Duration::from_millis(settings.watch_debounce_ms().clamp(50, 10_000));
    let pending_cap = settings.get_usize("watch.maxPendingPaths").max(100);

    let mut pending: BTreeSet<String> = BTreeSet::new();
    let mut batch_first: Option<Instant> = None;
    let mut batch_deadline: Option<Instant> = None;
    let mut recheck: Option<(Instant, Vec<String>)> = None;
    let mut force_full_scan = false;
    let mut fallback_requested: Option<FallbackReason> = None;
    let mut next_full_scan = Instant::now();
    let mut next_watch_retry = Instant::now();
    let mut next_maintenance = Instant::now() + Duration::from_secs(MAINTENANCE_INTERVAL_SECS);

    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        let mut wake = now + Duration::from_millis(250);
        if let Some(deadline) = batch_deadline {
            wake = wake.min(deadline);
        }
        if let Some((at, _)) = &recheck {
            wake = wake.min(*at);
        }
        wake = wake
            .min(next_full_scan)
            .min(next_watch_retry)
            .min(next_maintenance);
        let timeout = wake
            .saturating_duration_since(now)
            .max(Duration::from_millis(10));

        match rx.recv_timeout(timeout) {
            // Defense in depth: the handlers already drop access events, and the
            // backends filter them via `EventKindMask::CORE`.
            Ok(Ok(event)) if !is_ignorable_access_event(&event) => {
                for path in &event.paths {
                    if let Some(relative) = relative_from_absolute(&engine, path) {
                        pending.insert(relative);
                    }
                }
                if pending.len() > pending_cap {
                    // Never silently drop: forget the batch and rescan everything.
                    pending.clear();
                    batch_first = None;
                    batch_deadline = None;
                    force_full_scan = true;
                    log_event(&engine, "watch.overflow", json!({ "cap": pending_cap }));
                } else if !pending.is_empty() {
                    let first = *batch_first.get_or_insert_with(Instant::now);
                    let extended = Instant::now() + debounce;
                    // Cap the batch so a continuous writer cannot starve it.
                    let hard_deadline = first + debounce * 4;
                    batch_deadline = Some(extended.min(hard_deadline));
                }
            }
            // Access-only notifications carry no content change: ignore them
            // instead of scheduling a reconcile (self-sustaining feedback loop).
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                let limit = is_watch_limit_error(&error);
                log_event(
                    &engine,
                    "watch.error",
                    json!({
                        "reason": describe_notify_error(&error),
                        "watchLimit": limit,
                    }),
                );
                if limit {
                    // A watch-limit error delivered as an event still means the
                    // native backend cannot be trusted any more (§6.3).
                    if let Some(reason) = plan_fallback(limit, polling.load(Ordering::Relaxed)) {
                        fallback_requested = Some(reason);
                    }
                    force_full_scan = true;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        if let Some(reason) = fallback_requested.take() {
            if switch_to_poll(&engine, &mut backend, &mut watched, &tx, poll_every) {
                polling.store(true, Ordering::SeqCst);
                log_event(
                    &engine,
                    "watch.fallback",
                    json!({
                        "reason": reason.as_str(),
                        "mode": "poll",
                        "intervalMs": poll_every.as_millis(),
                    }),
                );
            }
            force_full_scan = true;
        }
        if force_full_scan {
            force_full_scan = false;
            pending.clear();
            batch_first = None;
            batch_deadline = None;
            run_full_scan(&engine);
            next_full_scan = now
                + if polling.load(Ordering::Relaxed) {
                    poll_every
                } else {
                    Duration::from_secs(FULL_SCAN_INTERVAL_SECS)
                };
        }

        if let Some(deadline) = batch_deadline {
            if now >= deadline {
                let paths: Vec<String> = pending.iter().cloned().collect();
                pending.clear();
                batch_first = None;
                batch_deadline = None;
                if !paths.is_empty() {
                    match engine.reconcile_paths(&paths) {
                        Ok(report) => {
                            log_reconcile(&engine, &report);
                            // Re-hash once after the self-write window (§6.3:
                            // 自写抑制窗口结束 MUST 复核一次字节哈希).
                            recheck = Some((
                                Instant::now() + debounce.max(Duration::from_millis(1000)),
                                paths,
                            ));
                        }
                        Err(error) => {
                            log_event(
                                &engine,
                                "reconcile.failed",
                                json!({ "reason": short_reason(&error) }),
                            );
                            engine.mark_degraded(format!(
                                "reconcile_failed:{}",
                                short_reason(&error)
                            ));
                            force_full_scan = true;
                        }
                    }
                }
            }
        }

        if let Some((at, paths)) = recheck.take() {
            if Instant::now() >= at {
                match engine.reconcile_paths(&paths) {
                    Ok(report) => log_reconcile(&engine, &report),
                    Err(error) => log_event(
                        &engine,
                        "reconcile.failed",
                        json!({ "reason": short_reason(&error) }),
                    ),
                }
            } else {
                recheck = Some((at, paths));
            }
        }

        if Instant::now() >= next_watch_retry {
            next_watch_retry = Instant::now() + Duration::from_secs(5);
            let watched_before = watched.len();
            if let Some(reason) = ensure_watches(&engine, &mut backend, &mut watched) {
                log_event(
                    &engine,
                    "watch.error",
                    json!({ "reason": reason.clone(), "retry": true }),
                );
                if !polling.load(Ordering::Relaxed)
                    && switch_to_poll(&engine, &mut backend, &mut watched, &tx, poll_every)
                {
                    polling.store(true, Ordering::SeqCst);
                    log_event(
                        &engine,
                        "watch.fallback",
                        json!({
                            "reason": reason,
                            "mode": "poll",
                            "intervalMs": poll_every.as_millis(),
                        }),
                    );
                }
                force_full_scan = true;
            }
            if watched.len() > watched_before {
                // A directory appeared after startup: catch changes that
                // happened before the watch was registered.
                force_full_scan = true;
            }
        }

        if Instant::now() >= next_full_scan {
            run_full_scan(&engine);
            next_full_scan = Instant::now()
                + if polling.load(Ordering::Relaxed) {
                    poll_every
                } else {
                    Duration::from_secs(FULL_SCAN_INTERVAL_SECS)
                };
        }

        if Instant::now() >= next_maintenance {
            next_maintenance = Instant::now() + Duration::from_secs(MAINTENANCE_INTERVAL_SECS);
            run_periodic_maintenance(&engine);
        }
    }
}

/// Add watches for directories created after startup (new `notes/` skeleton).
fn ensure_watches(
    engine: &Engine,
    backend: &mut Backend,
    watched: &mut HashSet<PathBuf>,
) -> Option<String> {
    for dir in watcher_dirs(engine) {
        if !dir.is_dir() || watched.contains(&dir) {
            continue;
        }
        match backend.watch_dir(&dir) {
            Ok(()) => {
                watched.insert(dir);
            }
            Err(error) => {
                return Some(format!(
                    "{}: {}",
                    dir.display(),
                    describe_notify_error(&error)
                ));
            }
        }
    }
    None
}

/// Replace the native backend with the polling fallback. Returns `true` when
/// the switch succeeded (the caller flips the public `polling` flag).
fn switch_to_poll(
    engine: &Engine,
    backend: &mut Backend,
    watched: &mut HashSet<PathBuf>,
    tx: &Sender<notify::Result<notify::Event>>,
    interval: Duration,
) -> bool {
    match start_poll_backend(tx, interval) {
        Ok(fallback) => {
            *backend = fallback;
            watched.clear();
            for dir in watcher_dirs(engine) {
                if dir.is_dir() && backend.watch_dir(&dir).is_ok() {
                    watched.insert(dir);
                }
            }
            log_event(
                engine,
                "watch.degraded",
                json!({
                    "mode": "poll",
                    "intervalMs": interval.as_millis(),
                }),
            );
            true
        }
        Err(error) => {
            engine.mark_degraded("watch_fallback_failed");
            log_event(
                engine,
                "watch.fallback_failed",
                json!({ "reason": short_reason(&error) }),
            );
            false
        }
    }
}

fn run_full_scan(engine: &Engine) {
    // Verify C1: a backup import owns the working tree for its whole window; a
    // full scan would classify the moved-in package bytes / removed old files as
    // external drift and `drift.restore` the old objects over the new tree.
    if engine.maintenance_active() || engine.import_active() || engine.replace_move_window_active()
    {
        return;
    }
    match engine.startup_reconcile() {
        Ok(report) => log_reconcile(engine, &report),
        Err(error) => {
            log_event(
                engine,
                "reconcile.failed",
                json!({ "reason": short_reason(&error), "fullScan": true }),
            );
            engine.mark_degraded(format!("reconcile_failed:{}", short_reason(&error)));
        }
    }
}

fn run_periodic_maintenance(engine: &Engine) {
    // §5.9: hourly drift/trash retention. Only deletes; never touches
    // authority rows or the index beyond the evidence/trash tables.
    if let Ok(result) = engine.drift_purge(None) {
        if result.removed > 0 {
            log_event(engine, "drift.purge", json!({ "removed": result.removed }));
        }
    }
    if let Ok(result) = engine.trash_purge(None) {
        if result.removed > 0 {
            log_event(engine, "trash.purge", json!({ "removed": result.removed }));
        }
    }
}

fn log_reconcile(engine: &Engine, report: &ReconcileReport) {
    if report.restored == 0
        && report.missing_restored == 0
        && report.unregistered.is_empty()
        && report.corrupt.is_empty()
        && report.failed.is_empty()
    {
        return;
    }
    log_event(
        engine,
        "reconcile.completed",
        json!({
            "checked": report.checked,
            "restored": report.restored,
            "missingRestored": report.missing_restored,
            "unregistered": report.unregistered.len(),
            "corrupt": report.corrupt.len(),
            "failed": report.failed.len(),
        }),
    );
}

pub(crate) fn short_reason(error: &GrainError) -> String {
    if let Some(reason) = error.reason() {
        return reason.to_string();
    }
    let mut message = error.message.clone();
    const MAX: usize = 160;
    if message.chars().count() > MAX {
        message = message.chars().take(MAX).collect();
    }
    message
}

/// Run one reconciliation scan (startup fast scan or periodic poll fallback).
pub fn reconcile(engine: &Engine, full_scan: bool) -> Result<ReconcileReport> {
    let _ = full_scan;
    engine.startup_reconcile()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn access_events_are_ignored_by_the_watcher() {
        // notify 9 includes access events by default; reconciliation reads and
        // recursive registration generate them, which used to feed a
        // self-sustaining reconcile loop on Linux.
        use notify::event::{AccessKind, AccessMode, CreateKind, DataChange, ModifyKind};
        for kind in [
            notify::EventKind::Access(AccessKind::Open(AccessMode::Read)),
            notify::EventKind::Access(AccessKind::Close(AccessMode::Write)),
            notify::EventKind::Access(AccessKind::Any),
        ] {
            assert!(is_ignorable_access_event(&notify::Event::new(kind)));
        }
        // Content-changing events stay delivered.
        assert!(!is_ignorable_access_event(&notify::Event::new(
            notify::EventKind::Modify(ModifyKind::Data(DataChange::Any))
        )));
        assert!(!is_ignorable_access_event(&notify::Event::new(
            notify::EventKind::Create(CreateKind::File)
        )));
    }

    #[test]
    fn ignore_rules_match_architecture() {
        for ignored in [
            ".git/config",
            "notes/.grain/x.md",
            "notes/a.tmp",
            "notes/a.md.tmp",
            "notes/~$a.md",
            "notes/a.swp",
            "notes/.DS_Store",
            "notes/a.txt",
            "notes/image.png",
            "notes/.hidden.md",
            "notes/grain/.hidden.md",
            "secrets/.vault/dek",
            "secrets/sub/x.md",
            "notes/.git/config",
            "notes/grain/a.md~",
        ] {
            assert!(should_ignore(ignored), "expected ignored: {ignored}");
        }
        for managed in [
            "notes/a.md",
            "notes/grain/b.md",
            "notes/grain/sub/c.md",
            "notes/中文/笔记.md",
            "secrets/entry.md",
            "notes/with space/name.md",
        ] {
            assert!(!should_ignore(managed), "expected managed: {managed}");
        }
        assert!(is_managed_file("notes/a.md"));
        assert!(is_managed_file("secrets/entry.md"));
        assert!(!is_managed_file("secrets/.vault/dek"));
        assert!(!is_managed_file("notes/a.png"));
        assert!(!is_managed_file(".git/a.md"));
        assert!(is_managed_prefix("notes"));
        assert!(is_managed_prefix("notes/grain"));
        assert!(is_managed_prefix("secrets"));
        assert!(!is_managed_prefix(".grain/authority"));
    }

    #[test]
    fn scan_ignores_editor_files_and_symlinks() {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let notes = data.notes_dir();
        fs::create_dir_all(notes.join("grain/sub")).unwrap();
        fs::write(notes.join("grain/a.md"), b"a").unwrap();
        fs::write(notes.join("grain/sub/b.md"), b"b").unwrap();
        fs::write(notes.join("grain/note.tmp"), b"tmp").unwrap();
        fs::write(notes.join("grain/image.png"), b"png").unwrap();
        fs::write(notes.join("grain/.hidden.md"), b"hidden").unwrap();
        fs::write(data.secrets_dir().join("entry.md"), b"secret").unwrap();
        fs::write(data.secrets_dir().join(".vault"), b"not a dir").unwrap();

        let files = scan_managed_files(&data).unwrap();
        assert_eq!(
            files,
            vec![
                "notes/grain/a.md".to_string(),
                "notes/grain/sub/b.md".to_string(),
                "secrets/entry.md".to_string(),
            ]
        );
        assert_eq!(
            scan_managed_under(&data, "notes/grain").unwrap(),
            vec![
                "notes/grain/a.md".to_string(),
                "notes/grain/sub/b.md".to_string()
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_note_is_ignored() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let outside = dir.path().join("outside.md");
        fs::write(&outside, b"outside").unwrap();
        if symlink(&outside, data.notes_dir().join("link.md")).is_err() {
            return; // platform does not allow symlink creation in this environment
        }
        let files = scan_managed_files(&data).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn intent_failure_log_tail_is_parsed_without_content() {
        use std::io::Write;
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        let engine = crate::engine::Engine::open(data.clone()).unwrap();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(data.daemon_log_path())
            .unwrap();
        writeln!(
            file,
            "{}",
            json!({"v":1,"ts":crate::layout::now_rfc3339(),"event":"intent.failed","kind":"write","path":"notes/a.md","reason":"sharing_violation"})
        )
        .unwrap();
        writeln!(
            file,
            "{}",
            json!({"v":1,"ts":crate::layout::now_rfc3339(),"event":"other"})
        )
        .unwrap();
        let failures = recent_intent_failures(&engine, Duration::from_secs(7 * 86400));
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].kind, "write");
        assert_eq!(failures[0].path, "notes/a.md");
        assert_eq!(failures[0].reason, "sharing_violation");
    }

    // ------------------------------------------------------------------
    // End-to-end watcher test: a real OS event must end in reconciliation.
    // ------------------------------------------------------------------

    fn harness() -> (tempfile::TempDir, Arc<Engine>) {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data.ensure_user_skeleton().unwrap();
        let engine = Engine::open(data).unwrap();
        crate::recovery::repair_index(&engine).expect("build empty index generation");
        (dir, engine.into_arc())
    }

    fn register(engine: &Engine, relative: &str, bytes: &[u8]) {
        let sha = engine.objects().put(bytes).unwrap();
        engine
            .authority()
            .upsert_file(&crate::authority::FileRecord {
                path: relative.to_string(),
                domain: if relative.starts_with("secrets/") {
                    crate::types::Domain::Secrets
                } else {
                    crate::types::Domain::Notes
                },
                sha256: sha,
                size: bytes.len() as u64,
                written_by: "ai".to_string(),
                written_at: crate::layout::now_rfc3339(),
            })
            .unwrap();
        let path = engine.data_dir().absolute(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, bytes).unwrap();
    }

    #[test]
    fn watcher_restores_external_modification_and_evidences_it() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/watch.md", b"authoritative");
        let settings = Settings::new();
        let mut handle = spawn_watch(Arc::clone(&engine), settings).unwrap();
        assert!(!handle.is_polling());

        let path = engine.data_dir().absolute("notes/grain/watch.md");
        fs::write(&path, b"external version").unwrap();

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut restored = false;
        while Instant::now() < deadline {
            if fs::read(&path).unwrap_or_default() == b"authoritative" {
                restored = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        handle.stop();
        assert!(
            restored,
            "watcher did not restore the authoritative bytes in time"
        );
        let evidence = drift::scan_evidence(engine.data_dir());
        assert!(
            evidence.total_paths() >= 1,
            "external version was not evidenced"
        );
    }

    #[test]
    fn watch_handle_stop_is_idempotent_and_polling_flag_is_stable() {
        let (_dir, engine) = harness();
        let mut handle = spawn_watch(Arc::clone(&engine), Settings::new()).unwrap();
        assert!(!handle.is_polling());
        handle.stop();
        handle.stop();
    }

    #[test]
    fn watch_limit_errors_select_the_polling_fallback() {
        let max_files = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
        assert!(is_watch_limit_error(&max_files));
        let enospc = notify::Error::io(std::io::Error::from_raw_os_error(28));
        assert!(is_watch_limit_error(&enospc));
        let other = notify::Error::generic("unrelated");
        assert!(!is_watch_limit_error(&other));
        assert!(describe_notify_error(&max_files).contains("MaxFilesWatch"));
    }

    #[test]
    fn fallback_plan_only_switches_a_native_backend_on_limit_errors() {
        // Pure edge matrix for the §6.3 degradation decision.
        assert_eq!(plan_fallback(true, false), Some(FallbackReason::WatchLimit));
        assert_eq!(plan_fallback(true, true), None);
        assert_eq!(plan_fallback(false, false), None);
        assert_eq!(plan_fallback(false, true), None);
        assert_eq!(FallbackReason::WatchLimit.as_str(), "watch_limit");
    }

    // ------------------------------------------------------------------
    // Real OS-event coverage for the recursive watcher (`§6.3`/task 5.1).
    // Every test is bounded by an explicit timeout so a missed notification
    // fails deterministically instead of hanging.
    // ------------------------------------------------------------------

    const NOTE_A: &str = "---\ntitle: A\nproject: grain\nkeywords:\n  - demo\ncreated: 2026-12-05\nupdated: 2026-12-05\n---\n\nbody a\n";

    fn settings_with_debounce(debounce_ms: u64) -> Settings {
        let mut settings = Settings::new();
        settings
            .set("watch.debounceMs", json!(debounce_ms))
            .expect("valid debounce");
        settings
    }

    fn settle() {
        // Let the startup full scan (scheduled immediately) finish so a test's
        // own file operations are definitely event-driven.
        std::thread::sleep(Duration::from_millis(400));
    }

    fn wait_until(label: &str, timeout: Duration, mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if check() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out after {timeout:?} waiting for {label}");
    }

    fn log_events(engine: &Engine, event: &str) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(engine.data_dir().daemon_log_path()).unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|value| value.get("event").and_then(|name| name.as_str()) == Some(event))
            .collect()
    }

    fn read_worktree(engine: &Engine, relative: &str) -> Vec<u8> {
        fs::read(engine.data_dir().absolute(relative)).unwrap_or_default()
    }

    #[test]
    fn watcher_detects_new_subdirectory_and_markdown_file() {
        let (_dir, engine) = harness();
        let settings = settings_with_debounce(150);
        let mut handle = spawn_watch(Arc::clone(&engine), settings).unwrap();
        assert!(!handle.is_polling());
        settle();

        let created = engine
            .data_dir()
            .notes_dir()
            .join("newproj")
            .join("deep")
            .join("created.md");
        fs::create_dir_all(created.parent().unwrap()).unwrap();
        fs::write(&created, NOTE_A.as_bytes()).unwrap();

        wait_until(
            "recursive-create event to be reconciled as unregistered",
            Duration::from_secs(10),
            || {
                let health = engine.index().health();
                health.unindexed_count >= 1
                    && health
                        .unindexed
                        .iter()
                        .any(|path| path == "notes/newproj/deep/created.md")
            },
        );
        handle.stop();

        // New directories are watched and new files are reported, never adopted.
        assert!(engine
            .authority()
            .file("notes/newproj/deep/created.md")
            .unwrap()
            .is_none());
    }

    #[test]
    fn watcher_restores_renamed_registered_file_and_does_not_adopt_target() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/old.md", NOTE_A.as_bytes());
        let settings = settings_with_debounce(150);
        let mut handle = spawn_watch(Arc::clone(&engine), settings).unwrap();
        settle();

        let old = engine.data_dir().absolute("notes/grain/old.md");
        let new = engine.data_dir().absolute("notes/grain/new.md");
        fs::rename(&old, &new).unwrap();

        wait_until(
            "rename: old path restored, new path reported unregistered",
            Duration::from_secs(10),
            || {
                fs::read(&old).unwrap_or_default() == NOTE_A.as_bytes()
                    && fs::read(&new).unwrap_or_default() == NOTE_A.as_bytes()
                    && engine
                        .index()
                        .health()
                        .unindexed
                        .iter()
                        .any(|path| path == "notes/grain/new.md")
            },
        );
        handle.stop();

        // The authoritative row/file name is unchanged; the renamed path is not
        // adopted without an explicit `index rebuild --accept-external`.
        assert!(engine
            .authority()
            .file("notes/grain/old.md")
            .unwrap()
            .is_some());
        assert!(engine
            .authority()
            .file("notes/grain/new.md")
            .unwrap()
            .is_none());
    }

    #[test]
    fn watcher_restores_deleted_registered_file() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/deleted.md", NOTE_A.as_bytes());
        let settings = settings_with_debounce(150);
        let mut handle = spawn_watch(Arc::clone(&engine), settings).unwrap();
        settle();

        fs::remove_file(engine.data_dir().absolute("notes/grain/deleted.md")).unwrap();
        wait_until(
            "delete: missing note restored from the authoritative object",
            Duration::from_secs(10),
            || read_worktree(&engine, "notes/grain/deleted.md") == NOTE_A.as_bytes(),
        );
        handle.stop();
        assert!(engine
            .authority()
            .file("notes/grain/deleted.md")
            .unwrap()
            .is_some());
    }

    #[test]
    fn rapid_writes_to_the_same_path_are_debounced_into_one_reconcile() {
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/burst.md", NOTE_A.as_bytes());
        let settings = settings_with_debounce(400);
        let mut handle = spawn_watch(Arc::clone(&engine), settings).unwrap();
        settle();

        let absolute = engine.data_dir().absolute("notes/grain/burst.md");
        for index in 0..8u32 {
            fs::write(&absolute, format!("external burst {index}")).unwrap();
        }

        wait_until(
            "burst: authoritative bytes restored",
            Duration::from_secs(10),
            || read_worktree(&engine, "notes/grain/burst.md") == NOTE_A.as_bytes(),
        );
        // Give the post-restore recheck (and any self-generated event) time to
        // run before counting restore events.
        std::thread::sleep(Duration::from_millis(600));
        handle.stop();

        let restored = log_events(&engine, "drift.restored");
        assert_eq!(
            restored.len(),
            1,
            "8 rapid writes to one path must coalesce into one debounced restore: {restored:?}"
        );
    }

    #[test]
    fn polling_backend_detects_and_restores_external_changes() {
        // `§6.3` watch-limit fallback: after degrading to the PollWatcher backend
        // (here forced with an injectable short interval) external changes must
        // still be detected and reconciled — never silently dropped.
        let (_dir, engine) = harness();
        register(&engine, "notes/grain/polling.md", NOTE_A.as_bytes());
        let settings = settings_with_debounce(100);
        let mut handle =
            spawn_watch_polling(Arc::clone(&engine), settings, Duration::from_millis(120)).unwrap();
        assert!(handle.is_polling());
        settle();

        fs::write(
            engine.data_dir().absolute("notes/grain/polling.md"),
            b"external while polling",
        )
        .unwrap();
        wait_until(
            "polling backend to restore the authoritative bytes",
            Duration::from_secs(10),
            || read_worktree(&engine, "notes/grain/polling.md") == NOTE_A.as_bytes(),
        );
        handle.stop();

        assert!(
            !log_events(&engine, "watch.degraded").is_empty(),
            "degradation to the polling backend must be recorded in daemon.log"
        );
    }
}
