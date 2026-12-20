//! One press, end to end: resolve the app and class, snapshot its windows,
//! decide, dispatch. Returns a `RunOutcome` value and never touches the
//! `OpenDeck` `Instance`, so it is tested against a fake backend and launcher.

use crate::apps::{AppEntry, Launcher, build_launch_argv};
use crate::backend::{BackendError, WindowBackend, WindowClass, WindowId, WindowSnapshot};
use crate::decision::{Decision, Intent, decide, decide_close_all, step};
use crate::settings::{
    FocusOrLaunchSettings, find_app, id_fallback_class, non_empty, resolve_class,
};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
pub enum RunOutcome {
    NoAppSelected,
    AppNotFound(String),
    InvalidClass(String),
    BackendUnavailable(String),
    ListWindowsFailed(String),
    /// No window yet, but this app was launched moments ago: a repeat press
    /// during a cold start, not a request for a second instance.
    LaunchPending,
    Launched(Vec<String>),
    LaunchFailed(String),
    Activated(WindowId),
    ActivateFailed(WindowId, String),
    Minimized(WindowId),
    MinimizeFailed(WindowId, String),
    NoOp,
    ClosedAll(Vec<WindowId>),
    CloseFailed(Vec<(WindowId, String)>),
    /// No window backend fits this desktop session (see `select_backend`),
    /// so the press does nothing. Produced by the adapter, not by `run`.
    NoBackend,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warn,
    Error,
}

/// How an outcome is surfaced: log level, whether the key shows the alert
/// triangle, and the log line. Every failure alerts; nothing fails silently.
#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    pub severity: Severity,
    pub alert: bool,
    pub message: String,
}

pub fn report_for(outcome: &RunOutcome) -> Report {
    use RunOutcome as O;
    let (severity, message) = match outcome {
        O::NoAppSelected => (Severity::Warn, "no app selected for this key".to_string()),
        O::LaunchPending
        | O::Launched(_)
        | O::Activated(_)
        | O::Minimized(_)
        | O::NoOp
        | O::ClosedAll(_) => (Severity::Info, status_message(outcome)),
        O::AppNotFound(_)
        | O::InvalidClass(_)
        | O::BackendUnavailable(_)
        | O::ListWindowsFailed(_)
        | O::NoBackend => (Severity::Error, target_failure_message(outcome)),
        O::LaunchFailed(_) | O::ActivateFailed(..) | O::MinimizeFailed(..) | O::CloseFailed(_) => {
            (Severity::Error, action_failure_message(outcome))
        }
    };
    Report {
        severity,
        alert: severity == Severity::Error,
        message,
    }
}

/// The log line for an outcome that did what the press asked (or rightly
/// nothing). `report_for` sends only those outcomes here.
fn status_message(outcome: &RunOutcome) -> String {
    match outcome {
        RunOutcome::LaunchPending => "app is still starting; not launching it again".to_string(),
        // Only the program and a count: the arguments can hold user-typed
        // overrides (tokens, passwords), and the plugin log ends up in bug reports.
        RunOutcome::Launched(argv) => format!(
            "launched {:?} with {} argument(s)",
            argv.first().map(String::as_str).unwrap_or(""),
            argv.len().saturating_sub(1)
        ),
        RunOutcome::Activated(id) => format!("activated window {id}"),
        RunOutcome::Minimized(id) => format!("minimized window {id}"),
        RunOutcome::NoOp => "nothing to do".to_string(),
        RunOutcome::ClosedAll(ids) => format!("closed {} window(s) {ids:?}", ids.len()),
        // Not reached: the other outcomes have their own wording.
        other => format!("{other:?}"),
    }
}

/// The log line for a press that could not find its app, class or windows.
/// `report_for` sends only those outcomes here.
fn target_failure_message(outcome: &RunOutcome) -> String {
    match outcome {
        RunOutcome::AppNotFound(id) => {
            format!("the app selected for this key ({id:?}) is not installed")
        }
        RunOutcome::InvalidClass(msg) => format!("invalid window class: {msg}"),
        RunOutcome::BackendUnavailable(msg) => format!("window backend unavailable: {msg}"),
        RunOutcome::ListWindowsFailed(msg) => format!("could not list windows: {msg}"),
        RunOutcome::NoBackend => {
            "no supported window backend for this desktop session; taking no action".to_string()
        }
        // Not reached: the other outcomes have their own wording.
        other => format!("{other:?}"),
    }
}

/// The log line for a press whose launch, activate, minimize or close
/// failed. `report_for` sends only those outcomes here.
fn action_failure_message(outcome: &RunOutcome) -> String {
    match outcome {
        RunOutcome::LaunchFailed(msg) => format!("failed to launch app: {msg}"),
        RunOutcome::ActivateFailed(id, msg) => format!("failed to activate window {id}: {msg}"),
        RunOutcome::MinimizeFailed(id, msg) => format!("failed to minimize window {id}: {msg}"),
        RunOutcome::CloseFailed(failures) => format!(
            "failed to close {} window(s): {}",
            failures.len(),
            failures
                .iter()
                .map(|(id, msg)| format!("{id}: {msg}"))
                .collect::<Vec<_>>()
                .join("; ")
        ),
        // Not reached: the other outcomes have their own wording.
        other => format!("{other:?}"),
    }
}

/// How long after a launch an app with no window counts as "still
/// starting". Covers typical Electron/browser cold starts.
pub const LAUNCH_GRACE: Duration = Duration::from_secs(4);

/// Remembers recent launches per app id (shared by every key), so a second
/// press, or another key bound to the same app, during a cold start doesn't
/// launch a duplicate. Cleared as soon as the app's window shows up. A key
/// with a title filter is guarded under the app id plus its filter, so keys
/// for different windows of one app don't hold each other back.
pub struct LaunchGuard {
    grace: Duration,
    launched_at: Mutex<HashMap<String, Instant>>,
}

impl LaunchGuard {
    pub fn new(grace: Duration) -> Self {
        Self {
            grace,
            launched_at: Mutex::new(HashMap::new()),
        }
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.launched_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_pending(&self, app_id: &str, now: Instant) -> bool {
        self.map()
            .get(app_id)
            .is_some_and(|at| now.saturating_duration_since(*at) < self.grace)
    }

    fn record(&self, app_id: &str, now: Instant) {
        self.map().insert(app_id.to_string(), now);
    }

    fn clear(&self, app_id: &str) {
        self.map().remove(app_id);
    }
}

impl Default for LaunchGuard {
    fn default() -> Self {
        Self::new(LAUNCH_GRACE)
    }
}

/// Everything a press needs besides the settings and app list.
pub struct Context<'a> {
    pub backend: &'a dyn WindowBackend,
    pub launcher: &'a dyn Launcher,
    pub launches: &'a LaunchGuard,
}

fn backend_failure(e: BackendError) -> RunOutcome {
    match e {
        BackendError::Unavailable(msg) => RunOutcome::BackendUnavailable(msg),
        BackendError::CommandFailed(msg) => RunOutcome::ListWindowsFailed(msg),
    }
}

/// The key's target: its app, the windows that belong to the key, and the
/// launch-guard key (the app id, plus the title filter when one applied).
struct Target<'a> {
    entry: &'a AppEntry,
    snapshot: WindowSnapshot,
    guard_key: String,
}

/// Resolves the target app and class, then snapshots its windows, retrying
/// with the entry id (see `id_fallback_class`) when the app's own class
/// matches nothing, and finally narrows them by the title filter. A failed
/// retry or title read is reported, not taken as "no windows": launching on
/// an unknown state could open a duplicate.
async fn target_snapshot<'a>(
    backend: &dyn WindowBackend,
    settings: &FocusOrLaunchSettings,
    apps: &'a [AppEntry],
) -> Result<Target<'a>, RunOutcome> {
    let (entry, class) = target_class(settings, apps)?;
    let (mut snapshot, matched_class) =
        snapshot_with_fallback(backend, settings, entry, class).await?;
    log::info!(
        "{}: class {matched_class} matched {} window(s) {:?}, focused {:?}",
        entry.id,
        snapshot.windows.len(),
        snapshot.windows,
        snapshot.active
    );

    if settings.current_desktop_only {
        apply_desktop_scope(backend, &mut snapshot, &matched_class, &entry.id).await?;
    }

    let mut guard_key = entry.id.clone();
    if let Some(filter) = settings.title_filter()
        && apply_title_filter(backend, &mut snapshot, filter, &entry.id).await?
    {
        guard_key = format!("{}\u{0}{filter}", entry.id);
    }
    Ok(Target {
        entry,
        snapshot,
        guard_key,
    })
}

/// The key's app and the window class it resolves to.
fn target_class<'a>(
    settings: &FocusOrLaunchSettings,
    apps: &'a [AppEntry],
) -> Result<(&'a AppEntry, WindowClass), RunOutcome> {
    let Some(app_id) = settings.app_id() else {
        return Err(RunOutcome::NoAppSelected);
    };
    let entry =
        find_app(settings, apps).ok_or_else(|| RunOutcome::AppNotFound(app_id.to_string()))?;
    let class = WindowClass::parse(resolve_class(settings, entry))
        .map_err(|e| RunOutcome::InvalidClass(format!("{}: {e}", entry.id)))?;
    Ok((entry, class))
}

/// Snapshots `class`'s windows; when it has none, retries with the entry
/// id (see `id_fallback_class`) and keeps that result if it found any.
/// Returns the snapshot and the class that produced it.
async fn snapshot_with_fallback(
    backend: &dyn WindowBackend,
    settings: &FocusOrLaunchSettings,
    entry: &AppEntry,
    class: WindowClass,
) -> Result<(WindowSnapshot, WindowClass), RunOutcome> {
    let snapshot = backend.snapshot(&class).await.map_err(backend_failure)?;
    if !snapshot.windows.is_empty() {
        return Ok((snapshot, class));
    }
    let Some(fallback) = id_fallback_class(settings, entry) else {
        return Ok((snapshot, class));
    };
    let fallback = match WindowClass::parse(fallback) {
        Ok(fallback) => fallback,
        Err(e) => {
            log::debug!("{}: id fallback {fallback:?} skipped: {e}", entry.id);
            return Ok((snapshot, class));
        }
    };
    let retry = backend.snapshot(&fallback).await.map_err(|e| {
        log::warn!(
            "{}: retry with the desktop id {fallback} failed: {e}",
            entry.id
        );
        backend_failure(e)
    })?;
    if retry.windows.is_empty() {
        Ok((snapshot, class))
    } else {
        Ok((retry, fallback))
    }
}

/// Set once the "can't scope by desktop" warning has been logged.
static DESKTOP_SCOPE_UNSUPPORTED_LOGGED: AtomicBool = AtomicBool::new(false);

/// Keeps the windows on the current virtual desktop (or on every desktop).
/// A backend that can't tell desktops apart leaves the list as it is, with
/// one warning per run. A failed query is reported, not taken as "no
/// windows here": launching on an unknown state could open a duplicate.
async fn apply_desktop_scope(
    backend: &dyn WindowBackend,
    snapshot: &mut WindowSnapshot,
    class: &WindowClass,
    app_id: &str,
) -> Result<(), RunOutcome> {
    if snapshot.windows.is_empty() {
        return Ok(());
    }
    let here = backend.current_desktop_windows(class).await.map_err(|e| {
        log::warn!("{app_id}: could not read which windows are on this desktop: {e}");
        backend_failure(e)
    })?;
    match here {
        Some(here) => {
            snapshot.windows.retain(|w| here.contains(w));
            log::info!(
                "{app_id}: {} window(s) on the current desktop",
                snapshot.windows.len()
            );
        }
        None => {
            if !DESKTOP_SCOPE_UNSUPPORTED_LOGGED.swap(true, Ordering::Relaxed) {
                log::warn!(
                    "this window backend can't tell virtual desktops apart; ignoring \"Only windows on the current desktop\""
                );
            }
        }
    }
    Ok(())
}

/// Keeps the windows whose title contains `filter`, ignoring case. Returns
/// whether the filter applied: `false` when the backend can't read titles,
/// in which case the class match stands (logged). Titles are never logged.
async fn apply_title_filter(
    backend: &dyn WindowBackend,
    snapshot: &mut WindowSnapshot,
    filter: &str,
    app_id: &str,
) -> Result<bool, RunOutcome> {
    if snapshot.windows.is_empty() {
        return Ok(true);
    }
    let Some(titles) = backend
        .window_titles(&snapshot.windows)
        .await
        .map_err(backend_failure)?
    else {
        log::warn!(
            "{app_id}: this window backend can't read window titles; ignoring the title filter {filter:?}"
        );
        return Ok(false);
    };
    if titles.len() != snapshot.windows.len() {
        return Err(RunOutcome::ListWindowsFailed(format!(
            "asked for {} window title(s), got {}",
            snapshot.windows.len(),
            titles.len()
        )));
    }
    let needle = filter.to_lowercase();
    let windows = std::mem::take(&mut snapshot.windows);
    snapshot.windows = windows
        .into_iter()
        .zip(titles)
        .filter(|(_, title)| title.to_lowercase().contains(&needle))
        .map(|(id, _)| id)
        .collect();
    log::info!(
        "{app_id}: title filter {filter:?} kept {} window(s) {:?}",
        snapshot.windows.len(),
        snapshot.windows
    );
    Ok(true)
}

/// How many windows a press on this key would see right now (class
/// override, id fallback and title filter included), for the property
/// inspector. `Err` is the outcome a press would report instead.
pub async fn matching_window_count(
    backend: &dyn WindowBackend,
    settings: &FocusOrLaunchSettings,
    apps: &[AppEntry],
) -> Result<usize, RunOutcome> {
    target_snapshot(backend, settings, apps)
        .await
        .map(|target| target.snapshot.windows.len())
}

/// The window a dial's rotation shows: its id, its 1-based place among the
/// key's windows, and its title when the backend can read titles.
#[derive(Debug, PartialEq, Eq)]
pub struct DialPreview {
    pub id: WindowId,
    pub position: usize,
    pub count: usize,
    pub title: Option<String>,
}

/// Moves a dial's window cursor by `ticks` over the windows a press would
/// see, and reads the new window's title. Never activates anything. `Ok(None)`
/// when the app has no windows. `cursor` is the window shown before; one
/// that has gone counts as none (see `step`).
pub async fn dial_preview(
    backend: &dyn WindowBackend,
    settings: &FocusOrLaunchSettings,
    apps: &[AppEntry],
    cursor: Option<&WindowId>,
    ticks: i16,
) -> Result<Option<DialPreview>, RunOutcome> {
    let windows = target_snapshot(backend, settings, apps)
        .await?
        .snapshot
        .windows;
    let current = cursor.and_then(|c| windows.iter().position(|w| w == c));
    let Some(index) = step(windows.len(), current, ticks) else {
        return Ok(None);
    };
    let id = windows[index].clone();
    let title = match backend.window_titles(std::slice::from_ref(&id)).await {
        Ok(Some(mut titles)) if titles.len() == 1 => titles.pop(),
        Ok(_) => None,
        Err(e) => {
            log::warn!("could not read the title of window {id}: {e}");
            None
        }
    };
    Ok(Some(DialPreview {
        id,
        position: index + 1,
        count: windows.len(),
        title,
    }))
}

/// A tap after rotating a dial: activates the window the dial shows if it
/// still belongs to the key, else does a normal tap.
pub async fn activate_chosen(
    ctx: &Context<'_>,
    settings: &FocusOrLaunchSettings,
    apps: &[AppEntry],
    chosen: &WindowId,
) -> RunOutcome {
    let still_there = match target_snapshot(ctx.backend, settings, apps).await {
        Ok(target) => target.snapshot.windows.contains(chosen),
        Err(outcome) => return outcome,
    };
    if !still_there {
        log::info!("the window the dial showed ({chosen}) has gone; doing a normal tap");
        return run(ctx, Intent::FocusOrLaunch, settings, apps).await;
    }
    match ctx.backend.activate(chosen).await {
        Ok(()) => RunOutcome::Activated(chosen.clone()),
        Err(e) => RunOutcome::ActivateFailed(chosen.clone(), e.to_string()),
    }
}

/// Runs one press for `intent` and reports what happened.
pub async fn run(
    ctx: &Context<'_>,
    intent: Intent,
    settings: &FocusOrLaunchSettings,
    apps: &[AppEntry],
) -> RunOutcome {
    let Target {
        entry,
        snapshot,
        guard_key,
    } = match target_snapshot(ctx.backend, settings, apps).await {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    // A window means a cold start is over. Not for LaunchAnother, which
    // launches while windows exist: clearing there would let a double hold
    // open two windows.
    if !snapshot.windows.is_empty() && intent != Intent::LaunchAnother {
        ctx.launches.clear(&guard_key);
    }

    let decision = decide_for(intent, &snapshot, settings);
    dispatch(ctx, decision, settings, entry, &guard_key).await
}

/// What a press with `intent` should do about these windows.
fn decide_for(
    intent: Intent,
    snapshot: &WindowSnapshot,
    settings: &FocusOrLaunchSettings,
) -> Decision {
    match intent {
        Intent::FocusOrLaunch => decide(
            &snapshot.windows,
            snapshot.active.as_ref(),
            settings.cycle_windows,
            settings.minimize_when_focused,
        ),
        Intent::LaunchAnother => Decision::Launch,
        Intent::CloseAll => decide_close_all(&snapshot.windows),
    }
}

/// Carries out a decision and reports what happened.
async fn dispatch(
    ctx: &Context<'_>,
    decision: Decision,
    settings: &FocusOrLaunchSettings,
    entry: &AppEntry,
    guard_key: &str,
) -> RunOutcome {
    match decision {
        Decision::Launch => launch(ctx, settings, entry, guard_key).await,
        Decision::Activate(id) => match ctx.backend.activate(&id).await {
            Ok(()) => RunOutcome::Activated(id),
            Err(e) => RunOutcome::ActivateFailed(id, e.to_string()),
        },
        Decision::Minimize(id) => match ctx.backend.minimize(&id).await {
            Ok(()) => RunOutcome::Minimized(id),
            Err(e) => RunOutcome::MinimizeFailed(id, e.to_string()),
        },
        Decision::CloseAll(ids) => close_all(ctx.backend, ids).await,
        Decision::NoOp => RunOutcome::NoOp,
    }
}

async fn launch(
    ctx: &Context<'_>,
    settings: &FocusOrLaunchSettings,
    entry: &AppEntry,
    guard_key: &str,
) -> RunOutcome {
    let now = Instant::now();
    if ctx.launches.is_pending(guard_key, now) {
        return RunOutcome::LaunchPending;
    }
    let argv = match build_launch_argv(
        entry,
        non_empty(settings.exec_override.as_deref()),
        non_empty(settings.custom_args.as_deref()),
    ) {
        Ok(argv) => argv,
        Err(e) => return RunOutcome::LaunchFailed(format!("{}: {e}", entry.id)),
    };
    match ctx.launcher.launch(&argv).await {
        Ok(()) => {
            ctx.launches.record(guard_key, now);
            RunOutcome::Launched(argv)
        }
        Err(e) => RunOutcome::LaunchFailed(e.to_string()),
    }
}

/// Closes every window; a failure on one doesn't stop the rest.
async fn close_all(backend: &dyn WindowBackend, ids: Vec<WindowId>) -> RunOutcome {
    let mut failures = Vec::new();
    for id in &ids {
        if let Err(e) = backend.close(id).await {
            failures.push((id.clone(), e.to_string()));
        }
    }
    if failures.is_empty() {
        RunOutcome::ClosedAll(ids)
    } else {
        RunOutcome::CloseFailed(failures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_support::{app, settings};
    use async_trait::async_trait;

    fn id(s: &str) -> WindowId {
        WindowId::new(s)
    }

    fn ids(list: &[&str]) -> Vec<WindowId> {
        list.iter().map(|s| id(s)).collect()
    }

    /// Records every call and returns canned responses. Windows are keyed by
    /// the queried class, so tests also prove which class reached the
    /// backend; `windows_for_any_class` answers every query instead.
    #[derive(Default)]
    struct RecordingFakeBackend {
        windows_by_class: HashMap<String, Vec<WindowId>>,
        windows_for_any_class: Option<Vec<WindowId>>,
        active: Option<WindowId>,
        list_err: Option<BackendError>,
        /// Fail every `list_windows` call after the first.
        fail_after_first_list: Option<BackendError>,
        active_err: Option<BackendError>,
        list_calls: Mutex<Vec<String>>,
        activate_calls: Mutex<Vec<WindowId>>,
        minimize_calls: Mutex<Vec<WindowId>>,
        close_calls: Mutex<Vec<WindowId>>,
        close_fails_for: Vec<WindowId>,
        /// Window titles by id; `None` plays a backend that can't read them.
        titles: Option<HashMap<WindowId, String>>,
        titles_err: Option<BackendError>,
        /// Drop the last title, breaking the one-title-per-id contract.
        titles_short: bool,
        /// Answers one title too many.
        titles_long: bool,
        title_calls: Mutex<Vec<Vec<WindowId>>>,
        /// The windows on the current desktop; `None` plays a backend that
        /// can't tell desktops apart.
        desktop_windows: Option<Vec<WindowId>>,
        desktop_err: Option<BackendError>,
        desktop_calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl WindowBackend for RecordingFakeBackend {
        async fn list_windows(&self, class: &WindowClass) -> Result<Vec<WindowId>, BackendError> {
            let mut calls = self.list_calls.lock().unwrap();
            calls.push(class.as_str().to_string());
            if let Some(err) = &self.list_err {
                return Err(err.clone());
            }
            if calls.len() > 1
                && let Some(err) = &self.fail_after_first_list
            {
                return Err(err.clone());
            }
            if let Some(all) = &self.windows_for_any_class {
                return Ok(all.clone());
            }
            Ok(self
                .windows_by_class
                .get(class.as_str())
                .cloned()
                .unwrap_or_default())
        }

        async fn activate(&self, id: &WindowId) -> Result<(), BackendError> {
            self.activate_calls.lock().unwrap().push(id.clone());
            Ok(())
        }

        async fn minimize(&self, id: &WindowId) -> Result<(), BackendError> {
            self.minimize_calls.lock().unwrap().push(id.clone());
            Ok(())
        }

        async fn close(&self, id: &WindowId) -> Result<(), BackendError> {
            self.close_calls.lock().unwrap().push(id.clone());
            if self.close_fails_for.contains(id) {
                return Err(BackendError::CommandFailed(format!("could not close {id}")));
            }
            Ok(())
        }

        async fn active_window(&self) -> Result<Option<WindowId>, BackendError> {
            match &self.active_err {
                Some(err) => Err(err.clone()),
                None => Ok(self.active.clone()),
            }
        }

        async fn current_desktop_windows(
            &self,
            class: &WindowClass,
        ) -> Result<Option<Vec<WindowId>>, BackendError> {
            self.desktop_calls
                .lock()
                .unwrap()
                .push(class.as_str().to_string());
            if let Some(err) = &self.desktop_err {
                return Err(err.clone());
            }
            Ok(self.desktop_windows.clone())
        }

        async fn window_titles(
            &self,
            ids: &[WindowId],
        ) -> Result<Option<Vec<String>>, BackendError> {
            self.title_calls.lock().unwrap().push(ids.to_vec());
            if let Some(err) = &self.titles_err {
                return Err(err.clone());
            }
            Ok(self.titles.as_ref().map(|titles| {
                let mut out: Vec<String> = ids
                    .iter()
                    .map(|id| titles.get(id).cloned().unwrap_or_default())
                    .collect();
                if self.titles_short {
                    out.pop();
                }
                if self.titles_long {
                    out.push("an extra title".to_string());
                }
                out
            }))
        }
    }

    /// Firefox with one window per `(id, title)`.
    fn with_titled_windows(windows: &[(&str, &str)]) -> RecordingFakeBackend {
        let ids_only: Vec<&str> = windows.iter().map(|(w, _)| *w).collect();
        RecordingFakeBackend {
            titles: Some(
                windows
                    .iter()
                    .map(|(w, t)| (id(w), (*t).to_string()))
                    .collect(),
            ),
            ..with_windows("firefox", &ids_only)
        }
    }

    fn firefox_titled(filter: &str) -> FocusOrLaunchSettings {
        let mut s = firefox();
        s.title_filter = Some(filter.to_string());
        s
    }

    const GRAFANA_AND_GITHUB: &[(&str, &str)] = &[
        ("w1", "Grafana - Mozilla Firefox"),
        ("w2", "Pull requests · GitHub - Mozilla Firefox"),
        ("w3", "Issues · GitHub - Mozilla Firefox"),
    ];

    fn with_windows(class: &str, windows: &[&str]) -> RecordingFakeBackend {
        RecordingFakeBackend {
            windows_by_class: HashMap::from([(class.to_string(), ids(windows))]),
            ..Default::default()
        }
    }

    /// Records launches instead of spawning anything.
    #[derive(Default)]
    struct RecordingLauncher {
        launches: Mutex<Vec<Vec<String>>>,
        fail: bool,
    }

    #[async_trait]
    impl Launcher for RecordingLauncher {
        async fn launch(&self, argv: &[String]) -> std::io::Result<()> {
            if self.fail {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no such binary",
                ));
            }
            self.launches.lock().unwrap().push(argv.to_vec());
            Ok(())
        }
    }

    struct Harness {
        backend: RecordingFakeBackend,
        launcher: RecordingLauncher,
        launches: LaunchGuard,
    }

    impl Harness {
        fn new(backend: RecordingFakeBackend) -> Self {
            Self {
                backend,
                launcher: RecordingLauncher::default(),
                launches: LaunchGuard::default(),
            }
        }

        async fn press(
            &self,
            intent: Intent,
            settings: &FocusOrLaunchSettings,
            apps: &[AppEntry],
        ) -> RunOutcome {
            let ctx = Context {
                backend: &self.backend,
                launcher: &self.launcher,
                launches: &self.launches,
            };
            run(&ctx, intent, settings, apps).await
        }

        async fn tap(&self, settings: &FocusOrLaunchSettings, apps: &[AppEntry]) -> RunOutcome {
            self.press(Intent::FocusOrLaunch, settings, apps).await
        }

        fn launched(&self) -> Vec<Vec<String>> {
            self.launcher.launches.lock().unwrap().clone()
        }
    }

    fn firefox_apps() -> Vec<AppEntry> {
        vec![app("org.mozilla.firefox", "firefox")]
    }

    fn firefox() -> FocusOrLaunchSettings {
        settings("org.mozilla.firefox", true, true)
    }

    #[tokio::test]
    async fn launches_when_no_window_is_open_without_a_shell() {
        let h = Harness::new(RecordingFakeBackend::default());
        // The platform's own launch command: the entry's Exec= line, or
        // `open -b <bundle id>` on macOS.
        let argv: Vec<String> = if cfg!(target_os = "macos") {
            ["open", "-b", "org.mozilla.firefox"]
                .map(String::from)
                .to_vec()
        } else {
            vec!["org.mozilla.firefox-binary".to_string()]
        };
        let outcome = h.tap(&firefox(), &firefox_apps()).await;
        assert_eq!(outcome, RunOutcome::Launched(argv.clone()));
        assert_eq!(h.launched(), vec![argv]);
        assert!(h.backend.activate_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn exec_override_and_custom_args_reach_the_launcher_as_argv() {
        let h = Harness::new(RecordingFakeBackend::default());
        let mut s = firefox();
        s.exec_override = Some("firefox --private-window".to_string());
        s.custom_args = Some("'https://example.com/a b' $(id)".to_string());
        h.tap(&s, &firefox_apps()).await;
        assert_eq!(
            h.launched(),
            vec![vec![
                "firefox",
                "--private-window",
                "https://example.com/a b",
                "$(id)"
            ]]
        );
    }

    #[tokio::test]
    async fn a_launch_that_cannot_spawn_is_reported_as_failed() {
        let mut h = Harness::new(RecordingFakeBackend::default());
        h.launcher.fail = true;
        let outcome = h.tap(&firefox(), &firefox_apps()).await;
        assert!(
            matches!(outcome, RunOutcome::LaunchFailed(_)),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_launch_does_not_arm_the_launch_guard() {
        // A wrapper that exits non-zero (`open -b` with a removed bundle id)
        // fails the launch; the next press must try again and alert again,
        // not report a cold start in progress.
        let mut h = Harness::new(RecordingFakeBackend::default());
        h.launcher.fail = true;
        let apps = firefox_apps();
        for _ in 0..2 {
            let outcome = h.tap(&firefox(), &apps).await;
            assert!(
                matches!(outcome, RunOutcome::LaunchFailed(_)),
                "{outcome:?}"
            );
        }
        assert!(!h.launches.is_pending("org.mozilla.firefox", Instant::now()));
    }

    #[tokio::test]
    async fn an_unparseable_exec_is_reported_as_failed_without_launching() {
        let h = Harness::new(RecordingFakeBackend::default());
        let mut s = firefox();
        s.exec_override = Some("firefox 'unterminated".to_string());
        let outcome = h.tap(&s, &firefox_apps()).await;
        assert!(
            matches!(outcome, RunOutcome::LaunchFailed(_)),
            "{outcome:?}"
        );
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn a_second_press_during_a_cold_start_does_not_launch_a_duplicate() {
        let h = Harness::new(RecordingFakeBackend::default());
        let apps = firefox_apps();
        assert!(matches!(
            h.tap(&firefox(), &apps).await,
            RunOutcome::Launched(_)
        ));
        assert_eq!(h.tap(&firefox(), &apps).await, RunOutcome::LaunchPending);
        assert_eq!(h.launched().len(), 1);
    }

    #[tokio::test]
    async fn launch_another_launches_with_extra_arguments_while_windows_exist() {
        let h = Harness::new(with_windows("firefox", &["w1", "w2"]));
        let mut s = firefox();
        s.custom_args = Some("--new-window".to_string());
        let outcome = h.press(Intent::LaunchAnother, &s, &firefox_apps()).await;
        assert!(matches!(outcome, RunOutcome::Launched(_)), "{outcome:?}");
        let launched = h.launched();
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].last().map(String::as_str), Some("--new-window"));
        assert!(h.backend.activate_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_second_launch_another_inside_the_guard_is_pending() {
        // The app has windows, so the guard must survive them: a double hold
        // opens one more window, not two.
        let h = Harness::new(with_windows("firefox", &["w1"]));
        let apps = firefox_apps();
        assert!(matches!(
            h.press(Intent::LaunchAnother, &firefox(), &apps).await,
            RunOutcome::Launched(_)
        ));
        assert_eq!(
            h.press(Intent::LaunchAnother, &firefox(), &apps).await,
            RunOutcome::LaunchPending
        );
        assert_eq!(h.launched().len(), 1);
        // A tap still focuses, and clears the guard since windows exist.
        assert!(matches!(
            h.tap(&firefox(), &apps).await,
            RunOutcome::Activated(_) | RunOutcome::Minimized(_) | RunOutcome::NoOp
        ));
        assert!(!h.launches.is_pending("org.mozilla.firefox", Instant::now()));
    }

    #[tokio::test]
    async fn the_window_count_is_what_a_press_would_see() {
        let apps = firefox_apps();
        let backend = with_windows("firefox", &["w1", "w2"]);
        assert_eq!(
            matching_window_count(&backend, &firefox(), &apps).await,
            Ok(2)
        );
        assert_eq!(
            matching_window_count(&RecordingFakeBackend::default(), &firefox(), &apps).await,
            Ok(0)
        );
        // The title filter narrows the count as it narrows a press.
        assert_eq!(
            matching_window_count(
                &with_titled_windows(GRAFANA_AND_GITHUB),
                &firefox_titled("github"),
                &apps
            )
            .await,
            Ok(2)
        );
    }

    #[tokio::test]
    async fn the_window_count_follows_the_id_fallback() {
        // A Chrome PWA: its windows report the desktop id, not the declared class.
        let apps = vec![app("chrome-abc-Default", "crx_abc")];
        let backend = with_windows("chrome-abc-Default", &["w1"]);
        let s = settings("chrome-abc-Default", true, true);
        assert_eq!(matching_window_count(&backend, &s, &apps).await, Ok(1));
    }

    #[tokio::test]
    async fn the_window_count_reports_what_a_press_would_report() {
        let apps = firefox_apps();
        let backend = RecordingFakeBackend {
            list_err: Some(BackendError::Unavailable("kdotool not found".into())),
            ..Default::default()
        };
        assert_eq!(
            matching_window_count(&backend, &firefox(), &apps).await,
            Err(RunOutcome::BackendUnavailable("kdotool not found".into()))
        );
        assert_eq!(
            matching_window_count(&backend, &FocusOrLaunchSettings::default(), &apps).await,
            Err(RunOutcome::NoAppSelected)
        );
    }

    #[tokio::test]
    async fn rotating_previews_windows_with_titles_and_never_activates() {
        let h = Harness::new(with_titled_windows(GRAFANA_AND_GITHUB));
        let apps = firefox_apps();
        let first = dial_preview(&h.backend, &firefox(), &apps, None, 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.id, id("w1"));
        assert_eq!((first.position, first.count), (1, 3));
        assert_eq!(first.title.as_deref(), Some("Grafana - Mozilla Firefox"));
        let back = dial_preview(&h.backend, &firefox(), &apps, Some(&first.id), -1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(back.id, id("w3"));
        let gone = dial_preview(&h.backend, &firefox(), &apps, Some(&id("w9")), 2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gone.id, id("w2"));
        assert!(h.backend.activate_calls.lock().unwrap().is_empty());
        assert!(h.backend.minimize_calls.lock().unwrap().is_empty());
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn rotating_over_no_windows_shows_nothing_and_without_titles_no_title() {
        let apps = firefox_apps();
        let none = RecordingFakeBackend::default();
        assert_eq!(
            dial_preview(&none, &firefox(), &apps, None, 1).await,
            Ok(None)
        );
        let untitled = with_windows("firefox", &["w1", "w2"]);
        let preview = dial_preview(&untitled, &firefox(), &apps, None, -1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((preview.id, preview.title), (id("w2"), None));
    }

    #[tokio::test]
    async fn a_backend_answering_two_titles_for_one_window_gives_no_title() {
        let mut backend = with_titled_windows(GRAFANA_AND_GITHUB);
        backend.titles_long = true;
        let preview = dial_preview(&backend, &firefox(), &firefox_apps(), None, 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((preview.id, preview.title), (id("w1"), None));
    }

    #[tokio::test]
    async fn a_press_after_rotating_activates_the_window_shown() {
        let h = Harness::new(with_windows("firefox", &["w1", "w2", "w3"]));
        let apps = firefox_apps();
        let ctx = Context {
            backend: &h.backend,
            launcher: &h.launcher,
            launches: &h.launches,
        };
        assert_eq!(
            activate_chosen(&ctx, &firefox(), &apps, &id("w2")).await,
            RunOutcome::Activated(id("w2"))
        );
        assert_eq!(*h.backend.activate_calls.lock().unwrap(), vec![id("w2")]);
    }

    #[tokio::test]
    async fn a_press_after_the_shown_window_closed_is_a_normal_tap() {
        let h = Harness::new(with_windows("firefox", &["w1", "w3"]));
        let apps = firefox_apps();
        let ctx = Context {
            backend: &h.backend,
            launcher: &h.launcher,
            launches: &h.launches,
        };
        // Nothing focused: a normal tap brings up the oldest window.
        assert_eq!(
            activate_chosen(&ctx, &firefox(), &apps, &id("w2")).await,
            RunOutcome::Activated(id("w1"))
        );
    }

    #[tokio::test]
    async fn the_launch_guard_clears_once_the_window_appears() {
        // Launched, then the window showed up: a later press with no windows
        // (the user closed it) must be allowed to launch again.
        let h = Harness::new(with_windows("firefox", &["w1"]));
        h.launches.record("org.mozilla.firefox", Instant::now());
        h.tap(&firefox(), &firefox_apps()).await;
        assert!(!h.launches.is_pending("org.mozilla.firefox", Instant::now()));
    }

    #[test]
    fn the_launch_guard_expires_after_the_grace_period() {
        let guard = LaunchGuard::new(Duration::from_secs(4));
        let t0 = Instant::now();
        guard.record("a", t0);
        assert!(guard.is_pending("a", t0 + Duration::from_secs(3)));
        assert!(!guard.is_pending("a", t0 + Duration::from_secs(4)));
        assert!(!guard.is_pending("b", t0));
    }

    #[tokio::test]
    async fn activates_a_background_window() {
        let h = Harness::new(with_windows("firefox", &["w1"]));
        assert_eq!(
            h.tap(&firefox(), &firefox_apps()).await,
            RunOutcome::Activated(id("w1"))
        );
        assert_eq!(*h.backend.activate_calls.lock().unwrap(), ids(&["w1"]));
    }

    #[tokio::test]
    async fn cycles_to_next_window_when_focused_with_several_open() {
        let mut backend = with_windows("firefox", &["w1", "w2"]);
        backend.active = Some(id("w1"));
        let h = Harness::new(backend);
        assert_eq!(
            h.tap(&firefox(), &firefox_apps()).await,
            RunOutcome::Activated(id("w2"))
        );
    }

    #[tokio::test]
    async fn minimizes_a_focused_lone_window() {
        let mut backend = with_windows("firefox", &["w1"]);
        backend.active = Some(id("w1"));
        let h = Harness::new(backend);
        assert_eq!(
            h.tap(&firefox(), &firefox_apps()).await,
            RunOutcome::Minimized(id("w1"))
        );
        assert_eq!(*h.backend.minimize_calls.lock().unwrap(), ids(&["w1"]));
    }

    #[tokio::test]
    async fn a_failed_focused_window_query_still_brings_the_app_forward() {
        let mut backend = with_windows("firefox", &["w1"]);
        backend.active_err = Some(BackendError::CommandFailed("boom".into()));
        let h = Harness::new(backend);
        assert_eq!(
            h.tap(&firefox(), &firefox_apps()).await,
            RunOutcome::Activated(id("w1"))
        );
    }

    #[tokio::test]
    async fn reports_backend_unavailable_without_launching() {
        let h = Harness::new(RecordingFakeBackend {
            list_err: Some(BackendError::Unavailable("no wmctrl".to_string())),
            ..Default::default()
        });
        assert_eq!(
            h.tap(&firefox(), &firefox_apps()).await,
            RunOutcome::BackendUnavailable("no wmctrl".to_string())
        );
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn falls_back_to_entry_id_when_startup_wm_class_matches_nothing() {
        let h = Harness::new(with_windows("chrome-abc-Default", &["w1"]));
        let apps = vec![app("chrome-abc-Default", "crx_abc")];
        let outcome = h
            .tap(&settings("chrome-abc-Default", true, true), &apps)
            .await;
        assert_eq!(outcome, RunOutcome::Activated(id("w1")));
        assert_eq!(
            *h.backend.list_calls.lock().unwrap(),
            vec!["crx_abc", "chrome-abc-Default"]
        );
    }

    #[tokio::test]
    async fn launches_when_neither_class_nor_id_fallback_matches() {
        let h = Harness::new(RecordingFakeBackend::default());
        let apps = vec![app("chrome-abc-Default", "crx_abc")];
        let outcome = h
            .tap(&settings("chrome-abc-Default", true, true), &apps)
            .await;
        assert!(matches!(outcome, RunOutcome::Launched(_)));
    }

    #[tokio::test]
    async fn an_id_that_is_not_a_valid_class_skips_the_fallback_and_launches() {
        // `/` fails the class allowlist, so the id can't be retried as a class.
        let h = Harness::new(RecordingFakeBackend::default());
        let apps = vec![app("bad/id", "crx_abc")];
        let outcome = h.tap(&settings("bad/id", true, true), &apps).await;
        assert!(matches!(outcome, RunOutcome::Launched(_)));
        assert_eq!(h.launched().len(), 1);
        assert_eq!(*h.backend.list_calls.lock().unwrap(), vec!["crx_abc"]);
    }

    #[tokio::test]
    async fn a_failing_fallback_search_is_reported_and_does_not_launch() {
        let h = Harness::new(RecordingFakeBackend {
            fail_after_first_list: Some(BackendError::CommandFailed("boom".into())),
            ..Default::default()
        });
        let apps = vec![app("chrome-abc-Default", "crx_abc")];
        let outcome = h
            .tap(&settings("chrome-abc-Default", true, true), &apps)
            .await;
        assert_eq!(outcome, RunOutcome::ListWindowsFailed("boom".into()));
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn does_not_fall_back_when_class_was_explicitly_overridden() {
        // The override matches nothing, but the entry id would: the fallback
        // must not silently ignore the user's override.
        let h = Harness::new(with_windows("chrome-abc-Default", &["w1"]));
        let apps = vec![app("chrome-abc-Default", "crx_abc")];
        let mut s = settings("chrome-abc-Default", true, true);
        s.class_override = Some("some-typo".to_string());
        assert!(matches!(h.tap(&s, &apps).await, RunOutcome::Launched(_)));
        assert_eq!(*h.backend.list_calls.lock().unwrap(), vec!["some-typo"]);
    }

    #[tokio::test]
    async fn reports_no_app_selected() {
        let h = Harness::new(RecordingFakeBackend::default());
        let outcome = h
            .tap(&FocusOrLaunchSettings::default(), &firefox_apps())
            .await;
        assert_eq!(outcome, RunOutcome::NoAppSelected);
    }

    #[tokio::test]
    async fn reports_an_uninstalled_app() {
        let h = Harness::new(RecordingFakeBackend::default());
        let outcome = h
            .tap(&settings("gone.app", true, true), &firefox_apps())
            .await;
        assert_eq!(outcome, RunOutcome::AppNotFound("gone.app".to_string()));
        assert!(h.backend.list_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_invalid_class_override_never_reaches_the_backend() {
        let h = Harness::new(RecordingFakeBackend::default());
        let mut s = firefox();
        s.class_override = Some("x`${callDBus()}`".to_string());
        let outcome = h.tap(&s, &firefox_apps()).await;
        assert!(
            matches!(outcome, RunOutcome::InvalidClass(_)),
            "{outcome:?}"
        );
        assert!(h.backend.list_calls.lock().unwrap().is_empty());
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn close_all_closes_every_matching_window() {
        let h = Harness::new(with_windows("firefox", &["w1", "w2"]));
        let outcome = h.press(Intent::CloseAll, &firefox(), &firefox_apps()).await;
        assert_eq!(outcome, RunOutcome::ClosedAll(ids(&["w1", "w2"])));
        assert_eq!(*h.backend.close_calls.lock().unwrap(), ids(&["w1", "w2"]));
    }

    #[tokio::test]
    async fn close_all_with_a_blank_class_override_uses_the_apps_own_class() {
        // A blank override must not reach the backends as "" or "  ": they
        // would match it against every window on the desktop.
        for blank in ["", "  ", "\t"] {
            let h = Harness::new(with_windows("firefox", &["w1"]));
            let mut s = firefox();
            s.class_override = Some(blank.to_string());
            let outcome = h.press(Intent::CloseAll, &s, &firefox_apps()).await;
            assert_eq!(outcome, RunOutcome::ClosedAll(ids(&["w1"])));
            assert_eq!(*h.backend.list_calls.lock().unwrap(), vec!["firefox"]);
        }
    }

    #[tokio::test]
    async fn close_all_refuses_an_app_whose_class_is_empty() {
        let h = Harness::new(RecordingFakeBackend {
            windows_for_any_class: Some(ids(&["every", "window"])),
            ..Default::default()
        });
        let apps = vec![app("weird.app", "   ")];
        let outcome = h
            .press(Intent::CloseAll, &settings("weird.app", true, true), &apps)
            .await;
        assert!(
            matches!(outcome, RunOutcome::InvalidClass(_)),
            "{outcome:?}"
        );
        assert!(h.backend.close_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn close_all_is_a_no_op_when_nothing_is_open() {
        let h = Harness::new(RecordingFakeBackend::default());
        let outcome = h.press(Intent::CloseAll, &firefox(), &firefox_apps()).await;
        assert_eq!(outcome, RunOutcome::NoOp);
        assert!(h.backend.close_calls.lock().unwrap().is_empty());
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn close_all_reports_windows_that_failed_to_close_and_tries_the_rest() {
        let mut backend = with_windows("firefox", &["w1", "w2"]);
        backend.close_fails_for = ids(&["w1"]);
        let h = Harness::new(backend);
        let outcome = h.press(Intent::CloseAll, &firefox(), &firefox_apps()).await;
        assert_eq!(
            outcome,
            RunOutcome::CloseFailed(vec![(
                id("w1"),
                "backend command failed: could not close w1".to_string()
            )])
        );
        assert_eq!(*h.backend.close_calls.lock().unwrap(), ids(&["w1", "w2"]));
    }

    #[tokio::test]
    async fn close_all_falls_back_to_entry_id() {
        let h = Harness::new(with_windows("chrome-abc-Default", &["w1"]));
        let apps = vec![app("chrome-abc-Default", "crx_abc")];
        let outcome = h
            .press(
                Intent::CloseAll,
                &settings("chrome-abc-Default", true, true),
                &apps,
            )
            .await;
        assert_eq!(outcome, RunOutcome::ClosedAll(ids(&["w1"])));
    }

    fn firefox_here_only() -> FocusOrLaunchSettings {
        let mut s = firefox();
        s.current_desktop_only = true;
        s
    }

    #[tokio::test]
    async fn a_window_only_on_another_desktop_counts_as_absent_and_the_key_launches() {
        let h = Harness::new(RecordingFakeBackend {
            desktop_windows: Some(Vec::new()),
            ..with_windows("firefox", &["w1"])
        });
        let outcome = h.tap(&firefox_here_only(), &firefox_apps()).await;
        assert!(matches!(outcome, RunOutcome::Launched(_)), "{outcome:?}");
        assert_eq!(h.launched().len(), 1);
        assert!(h.backend.activate_calls.lock().unwrap().is_empty());
        assert_eq!(*h.backend.desktop_calls.lock().unwrap(), vec!["firefox"]);
    }

    #[tokio::test]
    async fn the_key_focuses_its_window_on_this_desktop_not_the_one_elsewhere() {
        let h = Harness::new(RecordingFakeBackend {
            desktop_windows: Some(ids(&["w2"])),
            ..with_windows("firefox", &["w1", "w2"])
        });
        h.tap(&firefox_here_only(), &firefox_apps()).await;
        assert_eq!(*h.backend.activate_calls.lock().unwrap(), ids(&["w2"]));
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn with_the_option_off_the_desktop_is_never_queried() {
        let h = Harness::new(RecordingFakeBackend {
            desktop_windows: Some(Vec::new()),
            ..with_windows("firefox", &["w1"])
        });
        h.tap(&firefox(), &firefox_apps()).await;
        assert!(h.backend.desktop_calls.lock().unwrap().is_empty());
        assert_eq!(*h.backend.activate_calls.lock().unwrap(), ids(&["w1"]));
    }

    #[tokio::test]
    async fn a_backend_without_desktops_ignores_the_option() {
        let h = Harness::new(with_windows("firefox", &["w1"]));
        h.tap(&firefox_here_only(), &firefox_apps()).await;
        assert_eq!(h.backend.desktop_calls.lock().unwrap().len(), 1);
        assert_eq!(*h.backend.activate_calls.lock().unwrap(), ids(&["w1"]));
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn a_failed_desktop_query_is_reported_and_does_not_launch() {
        let h = Harness::new(RecordingFakeBackend {
            desktop_err: Some(BackendError::CommandFailed("boom".into())),
            ..with_windows("firefox", &["w1"])
        });
        let outcome = h.tap(&firefox_here_only(), &firefox_apps()).await;
        assert_eq!(outcome, RunOutcome::ListWindowsFailed("boom".into()));
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn the_desktop_scope_queries_the_class_the_id_fallback_matched() {
        let h = Harness::new(RecordingFakeBackend {
            desktop_windows: Some(ids(&["w1"])),
            ..with_windows("chrome-abc-Default", &["w1"])
        });
        let apps = vec![app("chrome-abc-Default", "crx_abc")];
        let mut s = settings("chrome-abc-Default", true, true);
        s.current_desktop_only = true;
        h.tap(&s, &apps).await;
        assert_eq!(
            *h.backend.desktop_calls.lock().unwrap(),
            vec!["chrome-abc-Default"]
        );
        assert_eq!(*h.backend.activate_calls.lock().unwrap(), ids(&["w1"]));
    }

    #[tokio::test]
    async fn a_title_filter_narrows_the_keys_windows() {
        let h = Harness::new(with_titled_windows(GRAFANA_AND_GITHUB));
        assert_eq!(
            h.tap(&firefox_titled("github"), &firefox_apps()).await,
            RunOutcome::Activated(id("w2"))
        );
        assert_eq!(
            *h.backend.title_calls.lock().unwrap(),
            vec![ids(&["w1", "w2", "w3"])]
        );
    }

    #[tokio::test]
    async fn the_title_filter_ignores_case_on_both_sides() {
        let h = Harness::new(with_titled_windows(GRAFANA_AND_GITHUB));
        assert_eq!(
            h.tap(&firefox_titled("  gRAFANA "), &firefox_apps()).await,
            RunOutcome::Activated(id("w1"))
        );
    }

    #[tokio::test]
    async fn a_title_filter_cycles_only_among_its_matches() {
        let mut backend = with_titled_windows(GRAFANA_AND_GITHUB);
        backend.active = Some(id("w3"));
        let h = Harness::new(backend);
        assert_eq!(
            h.tap(&firefox_titled("GitHub"), &firefox_apps()).await,
            RunOutcome::Activated(id("w2"))
        );
    }

    #[tokio::test]
    async fn a_focused_window_outside_the_filter_brings_the_match_forward() {
        let mut backend = with_titled_windows(GRAFANA_AND_GITHUB);
        backend.active = Some(id("w1"));
        let h = Harness::new(backend);
        assert_eq!(
            h.tap(&firefox_titled("github"), &firefox_apps()).await,
            RunOutcome::Activated(id("w2"))
        );
    }

    #[tokio::test]
    async fn a_title_filter_with_no_match_launches() {
        let h = Harness::new(with_titled_windows(GRAFANA_AND_GITHUB));
        let outcome = h.tap(&firefox_titled("jellyfin"), &firefox_apps()).await;
        assert!(matches!(outcome, RunOutcome::Launched(_)), "{outcome:?}");
        assert!(h.backend.activate_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_a_title_filter_titles_are_never_read() {
        for filter in [None, Some(""), Some("   ")] {
            let h = Harness::new(with_titled_windows(GRAFANA_AND_GITHUB));
            let mut s = firefox();
            s.title_filter = filter.map(String::from);
            assert_eq!(
                h.tap(&s, &firefox_apps()).await,
                RunOutcome::Activated(id("w1"))
            );
            assert!(
                h.backend.title_calls.lock().unwrap().is_empty(),
                "{filter:?}"
            );
        }
    }

    #[tokio::test]
    async fn titles_are_not_read_when_no_window_of_the_app_is_open() {
        let h = Harness::new(RecordingFakeBackend::default());
        let outcome = h.tap(&firefox_titled("github"), &firefox_apps()).await;
        assert!(matches!(outcome, RunOutcome::Launched(_)), "{outcome:?}");
        assert!(h.backend.title_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_backend_that_cannot_read_titles_ignores_the_filter() {
        let mut backend = with_titled_windows(GRAFANA_AND_GITHUB);
        backend.titles = None;
        let h = Harness::new(backend);
        assert_eq!(
            h.tap(&firefox_titled("github"), &firefox_apps()).await,
            RunOutcome::Activated(id("w1"))
        );
    }

    #[tokio::test]
    async fn a_failed_title_read_is_reported_and_does_not_launch() {
        let mut backend = with_titled_windows(GRAFANA_AND_GITHUB);
        backend.titles_err = Some(BackendError::CommandFailed("boom".into()));
        let h = Harness::new(backend);
        assert_eq!(
            h.tap(&firefox_titled("jellyfin"), &firefox_apps()).await,
            RunOutcome::ListWindowsFailed("boom".into())
        );
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn a_title_list_of_the_wrong_length_is_reported_and_does_not_launch() {
        let mut backend = with_titled_windows(GRAFANA_AND_GITHUB);
        backend.titles_short = true;
        let h = Harness::new(backend);
        let outcome = h.tap(&firefox_titled("jellyfin"), &firefox_apps()).await;
        assert!(
            matches!(outcome, RunOutcome::ListWindowsFailed(_)),
            "{outcome:?}"
        );
        assert!(h.launched().is_empty());
    }

    #[tokio::test]
    async fn keys_for_one_app_with_different_filters_launch_independently() {
        let h = Harness::new(with_titled_windows(GRAFANA_AND_GITHUB));
        let apps = firefox_apps();
        let jellyfin = firefox_titled("jellyfin");
        let plex = firefox_titled("plex");
        assert!(matches!(
            h.tap(&jellyfin, &apps).await,
            RunOutcome::Launched(_)
        ));
        assert!(matches!(h.tap(&plex, &apps).await, RunOutcome::Launched(_)));
        // The same key pressed again during the cold start still waits.
        assert_eq!(h.tap(&jellyfin, &apps).await, RunOutcome::LaunchPending);
        assert_eq!(h.launched().len(), 2);
    }

    #[tokio::test]
    async fn an_unfiltered_launch_does_not_block_a_filtered_key() {
        let h = Harness::new(RecordingFakeBackend::default());
        let apps = firefox_apps();
        assert!(matches!(
            h.tap(&firefox(), &apps).await,
            RunOutcome::Launched(_)
        ));
        assert!(matches!(
            h.tap(&firefox_titled("grafana"), &apps).await,
            RunOutcome::Launched(_)
        ));
    }

    #[tokio::test]
    async fn close_all_with_a_title_filter_closes_only_the_matches() {
        let h = Harness::new(with_titled_windows(GRAFANA_AND_GITHUB));
        let outcome = h
            .press(Intent::CloseAll, &firefox_titled("github"), &firefox_apps())
            .await;
        assert_eq!(outcome, RunOutcome::ClosedAll(ids(&["w2", "w3"])));
        assert_eq!(*h.backend.close_calls.lock().unwrap(), ids(&["w2", "w3"]));
    }

    #[test]
    fn a_launch_logs_the_program_and_argument_count_not_the_arguments() {
        let message = report_for(&RunOutcome::Launched(vec![
            "x".into(),
            "--token=SECRET".into(),
        ]))
        .message;
        assert!(!message.contains("SECRET"), "{message}");
        assert!(message.contains("\"x\""), "{message}");
        assert!(message.contains("1 argument"), "{message}");
    }

    #[test]
    fn a_settings_app_id_cannot_forge_a_log_line() {
        let message = report_for(&RunOutcome::AppNotFound("a\nb".into())).message;
        assert!(!message.contains('\n'), "{message}");
    }

    #[test]
    fn no_backend_keeps_its_log_line() {
        assert_eq!(
            report_for(&RunOutcome::NoBackend).message,
            "no supported window backend for this desktop session; taking no action"
        );
    }

    #[test]
    fn every_outcome_keeps_its_severity_and_log_line() {
        let cases = [
            (
                RunOutcome::NoAppSelected,
                Severity::Warn,
                "no app selected for this key",
            ),
            (
                RunOutcome::AppNotFound("a".into()),
                Severity::Error,
                "the app selected for this key (\"a\") is not installed",
            ),
            (
                RunOutcome::InvalidClass("bad".into()),
                Severity::Error,
                "invalid window class: bad",
            ),
            (
                RunOutcome::BackendUnavailable("gone".into()),
                Severity::Error,
                "window backend unavailable: gone",
            ),
            (
                RunOutcome::ListWindowsFailed("boom".into()),
                Severity::Error,
                "could not list windows: boom",
            ),
            (
                RunOutcome::LaunchPending,
                Severity::Info,
                "app is still starting; not launching it again",
            ),
            (
                RunOutcome::Launched(vec!["x".into(), "a".into(), "b".into()]),
                Severity::Info,
                "launched \"x\" with 2 argument(s)",
            ),
            (
                RunOutcome::Launched(vec![]),
                Severity::Info,
                "launched \"\" with 0 argument(s)",
            ),
            (
                RunOutcome::LaunchFailed("nope".into()),
                Severity::Error,
                "failed to launch app: nope",
            ),
            (
                RunOutcome::Activated(id("w1")),
                Severity::Info,
                "activated window w1",
            ),
            (
                RunOutcome::ActivateFailed(id("w1"), "no".into()),
                Severity::Error,
                "failed to activate window w1: no",
            ),
            (
                RunOutcome::Minimized(id("w1")),
                Severity::Info,
                "minimized window w1",
            ),
            (
                RunOutcome::MinimizeFailed(id("w1"), "no".into()),
                Severity::Error,
                "failed to minimize window w1: no",
            ),
            (RunOutcome::NoOp, Severity::Info, "nothing to do"),
            (
                RunOutcome::ClosedAll(ids(&["w1", "w2"])),
                Severity::Info,
                "closed 2 window(s) [WindowId(\"w1\"), WindowId(\"w2\")]",
            ),
            (
                RunOutcome::CloseFailed(vec![(id("w1"), "a".into()), (id("w2"), "b".into())]),
                Severity::Error,
                "failed to close 2 window(s): w1: a; w2: b",
            ),
            (
                RunOutcome::NoBackend,
                Severity::Error,
                "no supported window backend for this desktop session; taking no action",
            ),
        ];
        for (outcome, severity, message) in &cases {
            let report = report_for(outcome);
            assert_eq!(report.severity, *severity, "{outcome:?}");
            assert_eq!(report.message, *message, "{outcome:?}");
        }
    }

    #[test]
    fn every_failure_alerts_and_no_success_does() {
        let failures = [
            RunOutcome::AppNotFound("a".into()),
            RunOutcome::InvalidClass("x".into()),
            RunOutcome::BackendUnavailable("x".into()),
            RunOutcome::ListWindowsFailed("x".into()),
            RunOutcome::LaunchFailed("x".into()),
            RunOutcome::ActivateFailed(id("w"), "x".into()),
            RunOutcome::MinimizeFailed(id("w"), "x".into()),
            RunOutcome::CloseFailed(vec![(id("w"), "x".into())]),
            RunOutcome::NoBackend,
        ];
        for outcome in &failures {
            let report = report_for(outcome);
            assert!(report.alert, "{outcome:?} must alert");
            assert_eq!(report.severity, Severity::Error, "{outcome:?}");
        }
        let quiet = [
            RunOutcome::NoAppSelected,
            RunOutcome::LaunchPending,
            RunOutcome::Launched(vec!["a".into()]),
            RunOutcome::Activated(id("w")),
            RunOutcome::Minimized(id("w")),
            RunOutcome::NoOp,
            RunOutcome::ClosedAll(vec![id("w")]),
        ];
        for outcome in &quiet {
            assert!(!report_for(outcome).alert, "{outcome:?} must not alert");
        }
    }
}
