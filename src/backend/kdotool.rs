//! KDE Plasma backend: shells out to `kdotool`, which renders a `KWin` script
//! from a template and runs it inside the compositor.

use super::process::{HostRunner, ToolRunner, check_status};
use super::{BackendError, WindowBackend, WindowClass, WindowId, WindowSnapshot};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Whether a window belongs to a class it doesn't match by `resourceClass`
/// (so only, if at all, by `resourceName`), keyed by window id and then by
/// the class in lower case. See `snapshot_many`.
type NameMatches = HashMap<WindowId, HashMap<String, bool>>;

pub struct KdotoolBackend {
    tools: Box<dyn ToolRunner>,
    name_matches: Mutex<NameMatches>,
}

impl KdotoolBackend {
    pub fn new() -> Self {
        Self::with_runner(Box::new(HostRunner))
    }

    fn with_runner(tools: Box<dyn ToolRunner>) -> Self {
        Self {
            tools,
            name_matches: Mutex::new(HashMap::new()),
        }
    }

    async fn run(&self, args: &[&str]) -> Result<std::process::Output, BackendError> {
        self.tools.run("kdotool", args).await
    }

    /// Brings the name-match cache up to date for `search` (see
    /// `snapshot_many`): drops windows no longer listed, then runs one
    /// per-class `search` for each class with an unanswered window.
    async fn resolve_name_matches(
        &self,
        classes: &[WindowClass],
        search: &ClassedSearch,
    ) -> Result<(), BackendError> {
        let unresolved = {
            let mut cache = self.name_matches();
            cache.retain(|id, _| search.windows.iter().any(|(w, _)| w == id));
            unresolved_classes(classes, &search.windows, &cache)
        };
        for i in unresolved {
            let listed = self.list_windows(&classes[i]).await?;
            record_search(
                &mut self.name_matches(),
                &classes[i],
                &search.windows,
                &listed,
            );
        }
        Ok(())
    }

    fn name_matches(&self) -> MutexGuard<'_, NameMatches> {
        self.name_matches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for KdotoolBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// Arguments for `kdotool search` implementing the matching contract.
///
/// kdotool pastes the pattern unescaped into the generated `KWin` JavaScript,
/// inside both a double-quoted debug string and a ``String.raw`...` ``
/// template, then uses it as an unanchored, case-insensitive regex. So the
/// pattern must be (1) built only from a validated `WindowClass`, whose
/// allowlist excludes quotes, backticks, `$`, braces and backslashes, and
/// (2) anchored and escaped, so it means "exactly this class". `--class`
/// plus `--classname` matches `KWin`'s `resourceClass` or `resourceName`,
/// i.e. either `WM_CLASS` half / the Wayland `app_id`.
fn search_args(class: &WindowClass) -> Vec<String> {
    vec![
        "search".to_string(),
        "--class".to_string(),
        "--classname".to_string(),
        class.anchored_regex(),
    ]
}

/// Arguments for the live state poller's kdotool run: every window
/// matching any of `classes` (`--class` plus `--classname`, as
/// `search_args`), then each of those windows' `resourceClass`. The focused
/// window is read by a separate `getactivewindow` run: chained in front, a
/// moment with no focused window (`workspace.activeWindow` null) would make
/// the generated script throw and lose the whole tick. The pattern is the classes' anchored regexes
/// joined with `|`, so it is built only from validated classes. kdotool
/// can't run two `search`es in one script (v0.2.3 fails with "No such
/// object path '/Scripting/Script0'"), hence one alternation.
fn classed_search_args(classes: &[WindowClass]) -> Vec<String> {
    let pattern: Vec<String> = classes.iter().map(WindowClass::anchored_regex).collect();
    let mut args: Vec<String> = ["search", "--class", "--classname"]
        .into_iter()
        .map(str::to_string)
        .collect();
    args.push(pattern.join("|"));
    args.extend(
        ["getwindowid", "%@", "getwindowclassname", "%@"]
            .into_iter()
            .map(str::to_string),
    );
    args
}

/// The parsed `classed_search_args` output.
#[derive(Debug, PartialEq, Eq)]
struct ClassedSearch {
    /// Each matching window and its `resourceClass`, in `windowList()` order.
    windows: Vec<(WindowId, String)>,
}

fn is_window_id(line: &str) -> bool {
    line.len() > 2 && line.starts_with('{') && line.ends_with('}')
}

/// Parses `classed_search_args` output (captured with kdotool v0.2.3 on
/// Plasma 6): N window ids, then N classes, one per line. A class can be
/// empty, so blank lines are kept. Anything malformed is an error, never a
/// guess.
fn parse_classed_search(stdout: &str) -> Result<ClassedSearch, BackendError> {
    let bad = |what: String| BackendError::CommandFailed(format!("kdotool state query: {what}"));
    let lines: Vec<&str> = stdout
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if lines.len() % 2 == 1 {
        return Err(bad(format!("{} lines for ids and classes", lines.len())));
    }
    let (ids, classes) = lines.split_at(lines.len() / 2);
    let mut windows = Vec::with_capacity(ids.len());
    for (id, class) in ids.iter().zip(classes) {
        let id = id.trim();
        if !is_window_id(id) {
            return Err(bad(format!("{id:?} is not a window id")));
        }
        windows.push((WindowId::new(id), class.trim().to_string()));
    }
    Ok(ClassedSearch { windows })
}

fn class_key(class: &WindowClass) -> String {
    class.as_str().to_ascii_lowercase()
}

/// The classes (by index) for which some listed window neither matches by
/// `resourceClass` nor has a cached answer: each needs one `search`.
fn unresolved_classes(
    classes: &[WindowClass],
    windows: &[(WindowId, String)],
    cache: &NameMatches,
) -> Vec<usize> {
    (0..classes.len())
        .filter(|&i| {
            let key = class_key(&classes[i]);
            windows.iter().any(|(id, resource_class)| {
                !classes[i].matches(resource_class)
                    && !cache.get(id).is_some_and(|m| m.contains_key(&key))
            })
        })
        .collect()
}

/// Records one per-class `search` result (`listed`) for every window that
/// doesn't match `class` by `resourceClass`.
fn record_search(
    cache: &mut NameMatches,
    class: &WindowClass,
    windows: &[(WindowId, String)],
    listed: &[WindowId],
) {
    let key = class_key(class);
    for (id, resource_class) in windows {
        if !class.matches(resource_class) {
            cache
                .entry(id.clone())
                .or_default()
                .insert(key.clone(), listed.contains(id));
        }
    }
}

/// Each class's windows: those whose `resourceClass` matches, plus those the
/// cache says its `search` lists. A pair with no answer counts as "no".
/// `active` is filled in by the caller.
fn assign(
    classes: &[WindowClass],
    search: &ClassedSearch,
    cache: &NameMatches,
) -> Vec<WindowSnapshot> {
    classes
        .iter()
        .map(|class| {
            let key = class_key(class);
            let windows = search
                .windows
                .iter()
                .filter(|(id, resource_class)| {
                    class.matches(resource_class)
                        || cache
                            .get(id)
                            .and_then(|m| m.get(&key))
                            .copied()
                            .unwrap_or(false)
                })
                .map(|(id, _)| id.clone())
                .collect();
            WindowSnapshot {
                windows,
                active: None,
            }
        })
        .collect()
}

/// Arguments for one kdotool run that prints the current desktop number,
/// then the class's window ids, then each of those windows' desktop. Only
/// fixed words and the anchored class pattern (see `search_args`) are
/// passed: the desktop number is read from the output, never sent back.
fn current_desktop_args(class: &WindowClass) -> Vec<String> {
    let mut args = vec!["get_desktop".to_string()];
    args.extend(search_args(class));
    args.extend(
        ["getwindowid", "%@", "get_desktop_for_window", "%@"]
            .into_iter()
            .map(str::to_string),
    );
    args
}

/// Parses `current_desktop_args`' output (captured with kdotool v0.2.3 on
/// Plasma 6): the current desktop, N window ids, then N desktops, where
/// `null` is a window on every desktop (`KWin` 6 lists no desktops for it).
/// Returns the ids on the current desktop or on all desktops, in order. A
/// window on several (not all) desktops is judged by its first one, which
/// is all `get_desktop_for_window` prints. Anything malformed is an error:
/// guessing would launch duplicates on every press.
fn parse_current_desktop_windows(stdout: &str) -> Result<Vec<WindowId>, BackendError> {
    let bad = |what: String| BackendError::CommandFailed(format!("kdotool desktop query: {what}"));
    let mut lines = stdout.lines().map(str::trim).filter(|l| !l.is_empty());
    let current: u32 = lines
        .next()
        .ok_or_else(|| bad("no current desktop".to_string()))?
        .parse()
        .map_err(|e| bad(format!("current desktop is not a number: {e}")))?;
    let rest: Vec<&str> = lines.collect();
    if !rest.len().is_multiple_of(2) {
        return Err(bad(format!("{} lines for ids and desktops", rest.len())));
    }
    let (ids, desktops) = rest.split_at(rest.len() / 2);
    let mut here = Vec::new();
    for (id, desktop) in ids.iter().zip(desktops) {
        if !(id.starts_with('{') && id.ends_with('}')) {
            return Err(bad(format!("{id:?} is not a window id")));
        }
        if on_desktop(desktop, current).map_err(bad)? {
            here.push(WindowId::new(*id));
        }
    }
    Ok(here)
}

/// Whether a window whose `get_desktop_for_window` line is `desktop` shows
/// on desktop `current`: `null` is every desktop, else the numbers match.
fn on_desktop(desktop: &str, current: u32) -> Result<bool, String> {
    if desktop == "null" {
        return Ok(true);
    }
    desktop
        .parse::<u32>()
        .map(|n| n == current)
        .map_err(|e| format!("desktop {desktop:?} is not a number: {e}"))
}

/// Parses `kdotool search` output: one `{uuid}` window id per line, in
/// `KWin`'s `workspace.windowList()` order (creation order, stable across
/// focus changes).
fn parse_search_output(stdout: &str) -> Vec<WindowId> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(WindowId::new)
        .collect()
}

/// Parses `kdotool getwindowname <id>`: the title followed by one newline.
/// An id whose window has gone prints nothing (exit 0), read as `""`.
/// Only the final newline is removed; the title's own spaces are kept.
fn parse_window_name(stdout: &str) -> String {
    let title = stdout.strip_suffix('\n').unwrap_or(stdout);
    title.strip_suffix('\r').unwrap_or(title).to_string()
}

/// Every window's class: `kdotool search --class . getwindowclassname %@`
/// (the README's manual command). The pattern is a fixed constant, never
/// user text, so nothing reaches kdotool's generated `KWin` script.
const CLASSES_ARGS: &[&str] = &["search", "--class", ".", "getwindowclassname", "%@"];

/// Parses the `CLASSES_ARGS` output: one class per line, one line per
/// window (captured with kdotool v0.2.3 on Plasma 6 Wayland).
fn parse_classes(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_single_id(stdout: &str) -> Option<WindowId> {
    let trimmed = stdout.trim();
    (!trimmed.is_empty()).then(|| WindowId::new(trimmed))
}

/// Interprets a completed `kdotool search`. kdotool v0.2.3 (captured on the
/// development machine) exits 0 with empty output when nothing matches, and
/// that is the normal no-match case. A non-zero exit that printed an error
/// and no ids is a real failure (e.g. no `KWin` scripting interface). A
/// non-zero exit with nothing on either stream is still read as "no match",
/// to stay tolerant of kdotool versions that signal no-match by exit code.
fn interpret_search_output(
    stdout: &str,
    status_success: bool,
    stderr: &str,
) -> Result<Vec<WindowId>, BackendError> {
    let windows = parse_search_output(stdout);
    let stderr = stderr.trim();
    if windows.is_empty() && !status_success && !stderr.is_empty() {
        return Err(BackendError::CommandFailed(format!(
            "kdotool search failed: {stderr}"
        )));
    }
    Ok(windows)
}

#[async_trait]
impl WindowBackend for KdotoolBackend {
    async fn list_windows(&self, class: &WindowClass) -> Result<Vec<WindowId>, BackendError> {
        let args = search_args(class);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = self.run(&args).await?;
        interpret_search_output(
            &String::from_utf8_lossy(&output.stdout),
            output.status.success(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    async fn activate(&self, id: &WindowId) -> Result<(), BackendError> {
        let output = self.run(&["windowactivate", id.as_str()]).await?;
        check_status(&output, "kdotool windowactivate")
    }

    async fn minimize(&self, id: &WindowId) -> Result<(), BackendError> {
        let output = self.run(&["windowminimize", id.as_str()]).await?;
        check_status(&output, "kdotool windowminimize")
    }

    async fn close(&self, id: &WindowId) -> Result<(), BackendError> {
        let output = self.run(&["windowclose", id.as_str()]).await?;
        check_status(&output, "kdotool windowclose")
    }

    async fn active_window(&self) -> Result<Option<WindowId>, BackendError> {
        let output = self.run(&["getactivewindow"]).await?;
        check_status(&output, "kdotool getactivewindow")?;
        Ok(parse_single_id(&String::from_utf8_lossy(&output.stdout)))
    }

    /// One kdotool run: current desktop, ids, and each window's desktop.
    async fn current_desktop_windows(
        &self,
        class: &WindowClass,
    ) -> Result<Option<Vec<WindowId>>, BackendError> {
        let args = current_desktop_args(class);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = self.run(&args).await?;
        check_status(&output, "kdotool get_desktop")?;
        parse_current_desktop_windows(&String::from_utf8_lossy(&output.stdout)).map(Some)
    }

    /// Two kdotool runs per tick in the steady state: `classed_search_args`,
    /// then `getactivewindow` if any class has a window. A failed focus read
    /// is taken as "nothing focused" (kdotool's script throws when no
    /// window is active), as the default `snapshot` does.
    /// `getwindowclassname` prints only `resourceClass`, so a window that
    /// matched a class by `resourceName` alone (VS Code's `code`) can't be
    /// placed from that output: for each (window, class) pair with no
    /// `resourceClass` match, one per-class `search` decides, and the answer
    /// is cached by window id. Ids are never reused and a window's names
    /// don't change, so the cache stays exact; ids no longer listed are
    /// dropped. A new matching window costs at most one extra `search` per
    /// class, once. The lock is never held across a kdotool run.
    async fn snapshot_many(
        &self,
        classes: &[WindowClass],
    ) -> Result<Vec<WindowSnapshot>, BackendError> {
        if classes.is_empty() {
            return Ok(Vec::new());
        }
        let args = classed_search_args(classes);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = self.run(&args).await?;
        check_status(&output, "kdotool search")?;
        let search = parse_classed_search(&String::from_utf8_lossy(&output.stdout))?;
        self.resolve_name_matches(classes, &search).await?;
        let mut snapshots = assign(classes, &search, &self.name_matches());
        if snapshots.iter().any(|s| !s.windows.is_empty()) {
            let active = self.active_window().await.unwrap_or_else(|e| {
                log::debug!("no focused window read, assuming none: {e}");
                None
            });
            for snapshot in &mut snapshots {
                snapshot.active.clone_from(&active);
            }
        }
        Ok(snapshots)
    }

    async fn open_window_classes(&self) -> Result<Vec<String>, BackendError> {
        let output = self.run(CLASSES_ARGS).await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let classes = parse_classes(&stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if classes.is_empty() && !output.status.success() && !stderr.trim().is_empty() {
            return Err(BackendError::CommandFailed(format!(
                "kdotool search failed: {}",
                stderr.trim()
            )));
        }
        Ok(classes)
    }

    /// One `kdotool getwindowname <id>` per window. Not chained after
    /// `search`: separate runs need no line splitting, so a title with a
    /// newline in it can't shift titles onto other windows. Only the fixed
    /// subcommand and a kdotool-issued id are passed; user text (the title
    /// filter) never reaches kdotool.
    async fn window_titles(&self, ids: &[WindowId]) -> Result<Option<Vec<String>>, BackendError> {
        let mut titles = Vec::with_capacity(ids.len());
        for id in ids {
            let output = self.run(&["getwindowname", id.as_str()]).await?;
            check_status(&output, "kdotool getwindowname")?;
            titles.push(parse_window_name(&String::from_utf8_lossy(&output.stdout)));
        }
        Ok(Some(titles))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured from kdotool v0.2.3 on KDE Plasma 6 (Wayland): `kdotool
    // search --class --classname '^org\.kde\.konsole$|^code$|^zzz$'
    // getwindowid %@ getwindowclassname %@`, exit 0. Konsole, then VS Code,
    // which matched `code` by its resourceName: its resourceClass is
    // `com.microsoft.VSCode`.
    const CLASSED: &str = include_str!("../../tests/fixtures/kdotool-search-classnames.stdout");

    fn classes(names: &[&str]) -> Vec<WindowClass> {
        names
            .iter()
            .map(|c| WindowClass::parse(c).unwrap())
            .collect()
    }

    #[test]
    fn the_state_query_passes_only_fixed_words_and_anchored_classes() {
        let wanted = classes(&["org.kde.konsole", "code"]);
        assert_eq!(
            classed_search_args(&wanted),
            [
                "search",
                "--class",
                "--classname",
                r"^org\.kde\.konsole$|^code$",
                "getwindowid",
                "%@",
                "getwindowclassname",
                "%@",
            ]
        );
    }

    #[test]
    fn parses_the_real_state_query_output() {
        let search = parse_classed_search(CLASSED).unwrap();
        assert_eq!(
            search.windows,
            [
                (
                    WindowId::new("{6bd0e314-ef58-41f0-83aa-2cf821a91a35}"),
                    "org.kde.konsole".to_string()
                ),
                (
                    WindowId::new("{bb1fdfae-a29e-4a87-8fe1-ef2ed1201c55}"),
                    "com.microsoft.VSCode".to_string()
                ),
            ]
        );
    }

    #[test]
    fn the_state_query_with_no_match_or_an_empty_class() {
        assert_eq!(
            parse_classed_search("").unwrap(),
            ClassedSearch { windows: vec![] }
        );
        assert_eq!(
            parse_classed_search("{a}\n{b}\nk\n\n").unwrap().windows,
            [
                (WindowId::new("{a}"), "k".to_string()),
                (WindowId::new("{b}"), String::new())
            ]
        );
    }

    #[test]
    fn malformed_state_output_is_an_error_not_a_guess() {
        for out in [
            "konsole\n",
            "{a}\n",
            "x\nk\n",
            "{a}\nk\n{b}\n",
            "{a}\n{b}\nk\n",
        ] {
            assert!(
                matches!(
                    parse_classed_search(out),
                    Err(BackendError::CommandFailed(_))
                ),
                "{out:?}"
            );
        }
    }

    #[test]
    fn a_window_matched_by_its_name_only_is_placed_by_one_search_then_cached() {
        let wanted = classes(&["org.kde.konsole", "Code"]);
        let search = parse_classed_search(CLASSED).unwrap();
        let konsole = search.windows[0].0.clone();
        let vscode = search.windows[1].0.clone();
        let mut cache = NameMatches::new();
        // Konsole doesn't match `Code` by class and VS Code doesn't match
        // either class by class: both classes need a search.
        assert_eq!(unresolved_classes(&wanted, &search.windows, &cache), [0, 1]);
        record_search(
            &mut cache,
            &wanted[0],
            &search.windows,
            std::slice::from_ref(&konsole),
        );
        record_search(
            &mut cache,
            &wanted[1],
            &search.windows,
            std::slice::from_ref(&vscode),
        );
        assert!(unresolved_classes(&wanted, &search.windows, &cache).is_empty());
        let snapshots = assign(&wanted, &search, &cache);
        assert_eq!(snapshots[0].windows, [konsole]);
        assert_eq!(snapshots[1].windows, [vscode]);
        // A new class reopens only its own question.
        let more = classes(&["org.kde.konsole", "Code", "org.kde.dolphin"]);
        assert_eq!(unresolved_classes(&more, &search.windows, &cache), [2]);
    }

    #[test]
    fn a_pair_with_no_answer_counts_as_not_matching() {
        let wanted = classes(&["code"]);
        let search = parse_classed_search(CLASSED).unwrap();
        let snapshots = assign(&wanted, &search, &NameMatches::new());
        assert!(snapshots[0].windows.is_empty());
    }

    // Captured from kdotool v0.2.3 on KDE Plasma 6 (Wayland), one desktop:
    // `kdotool get_desktop search --class --classname
    // '^(plasmashell|org\.kde\.konsole)$' getwindowid %@
    // get_desktop_for_window %@`, exit 0. Konsole is on desktop 1; the four
    // plasmashell windows are on every desktop (`null`).
    const CURRENT_DESKTOP: &str =
        include_str!("../../tests/fixtures/kdotool-current-desktop.stdout");

    #[test]
    fn keeps_windows_on_the_current_desktop_and_sticky_ones_from_real_output() {
        let here = parse_current_desktop_windows(CURRENT_DESKTOP).unwrap();
        assert_eq!(here.len(), 5);
        assert_eq!(
            here[0],
            WindowId::new("{6bd0e314-ef58-41f0-83aa-2cf821a91a35}")
        );
    }

    #[test]
    fn drops_windows_on_another_desktop() {
        let out = "2\n{a}\n{b}\n{c}\n1\n2\nnull\n";
        assert_eq!(
            parse_current_desktop_windows(out).unwrap(),
            [WindowId::new("{b}"), WindowId::new("{c}")]
        );
    }

    #[test]
    fn no_matching_window_prints_only_the_desktop() {
        assert_eq!(parse_current_desktop_windows("3\n").unwrap(), []);
    }

    #[test]
    fn malformed_desktop_output_is_an_error_not_a_guess() {
        for out in [
            "",
            "one\n{a}\n1\n",
            "-1\n{a}\n1\n",
            "1\n{a}\n",
            "1\n{a}\nx\n",
            "1\nnot-an-id\n1\n",
            "1\n{a}\n{b}\n1\n",
        ] {
            assert!(
                matches!(
                    parse_current_desktop_windows(out),
                    Err(BackendError::CommandFailed(_))
                ),
                "{out:?}"
            );
        }
    }

    #[test]
    fn the_desktop_query_passes_only_fixed_words_and_the_anchored_class() {
        let class = WindowClass::parse("org.kde.konsole").unwrap();
        assert_eq!(
            current_desktop_args(&class),
            [
                "get_desktop",
                "search",
                "--class",
                "--classname",
                &class.anchored_regex(),
                "getwindowid",
                "%@",
                "get_desktop_for_window",
                "%@",
            ]
        );
    }

    // Captured from kdotool v0.2.3 on KDE Plasma 6 (Wayland):
    // `kdotool search --class --classname '^plasmashell$'`, exit 0.
    const SEARCH_PLASMASHELL: &str =
        include_str!("../../tests/fixtures/kdotool-search-plasmashell.stdout");
    /// `kdotool search --class --classname '^plasmashell$' getwindowclassname %@`
    /// on the development machine: the `CLASSES_ARGS` output format, captured
    /// with a filter matching only Plasma's own windows.
    const CLASSNAMES: &str =
        include_str!("../../tests/fixtures/kdotool-getwindowclassname-all.stdout");

    #[test]
    fn chained_class_names_are_one_per_window() {
        let classes = parse_classes(CLASSNAMES);
        assert_eq!(classes.len(), parse_search_output(SEARCH_PLASMASHELL).len());
        assert!(classes.iter().all(|c| c == "plasmashell"));
        assert!(parse_classes("").is_empty());
    }
    // `kdotool search --class --classname '^opendeck-focus-launcher-no-such-app$'`:
    // empty output, exit 0.
    const SEARCH_NO_MATCH: &str =
        include_str!("../../tests/fixtures/kdotool-search-no-match.stdout");
    // `kdotool getactivewindow`, exit 0.
    const GETACTIVEWINDOW: &str =
        include_str!("../../tests/fixtures/kdotool-getactivewindow.stdout");
    // Captured from kdotool v0.2.3 on KDE Plasma 6 (Wayland):
    // `kdotool getwindowname <id>` for a Konsole window, exit 0; the
    // directory name in the title is redacted to `myproject`.
    const GETWINDOWNAME: &str = include_str!("../../tests/fixtures/kdotool-getwindowname.stdout");
    // `kdotool getwindowname '{00000000-0000-0000-0000-000000000000}'` (no such
    // window): empty output, exit 0.
    const GETWINDOWNAME_MISSING: &str =
        include_str!("../../tests/fixtures/kdotool-getwindowname-missing.stdout");

    fn class(s: &str) -> WindowClass {
        WindowClass::parse(s).unwrap()
    }

    #[test]
    fn search_args_anchor_and_escape_the_class() {
        assert_eq!(
            search_args(&class("org.kde.kate")),
            vec!["search", "--class", "--classname", r"^org\.kde\.kate$"]
        );
    }

    #[test]
    fn search_args_never_carry_template_or_regex_syntax_through() {
        // Whatever reaches kdotool went through WindowClass::parse, which
        // rejects anything that could break out of kdotool's JS template.
        assert!(WindowClass::parse("x`${callDBus()}`").is_err());
        assert!(WindowClass::parse("a\"); evil(); (\"").is_err());
        assert_eq!(search_args(&class("crx_abc"))[3], "^crx_abc$");
    }

    #[test]
    fn parses_a_real_multi_window_search() {
        let ids = parse_search_output(SEARCH_PLASMASHELL);
        assert_eq!(ids.len(), 4);
        assert_eq!(
            ids[0],
            WindowId::new("{66f646df-02d5-4289-bc00-aba6b4d45d2a}")
        );
    }

    #[test]
    fn real_no_match_output_is_an_empty_list_not_an_error() {
        let result = interpret_search_output(SEARCH_NO_MATCH, true, "");
        assert_eq!(result.unwrap(), Vec::<WindowId>::new());
    }

    #[test]
    fn parses_a_real_active_window_id() {
        assert_eq!(
            parse_single_id(GETACTIVEWINDOW),
            Some(WindowId::new("{cdbe9b36-5750-4d4a-8338-1479a28592da}"))
        );
    }

    #[test]
    fn parses_a_real_window_name() {
        assert_eq!(parse_window_name(GETWINDOWNAME), "myproject : uv — Konsole");
    }

    #[test]
    fn a_vanished_window_has_an_empty_name() {
        assert_eq!(parse_window_name(GETWINDOWNAME_MISSING), "");
    }

    #[test]
    fn only_the_final_newline_is_removed_from_a_name() {
        assert_eq!(parse_window_name("  a  b \n"), "  a  b ");
        assert_eq!(
            parse_window_name("line one\nline two\r\n"),
            "line one\nline two"
        );
    }

    #[test]
    fn parses_no_active_window() {
        assert_eq!(parse_single_id(""), None);
        assert_eq!(parse_single_id("\n"), None);
    }

    #[test]
    fn non_zero_exit_with_nothing_on_either_stream_is_read_as_no_match() {
        let result = interpret_search_output("", false, "");
        assert_eq!(result.unwrap(), Vec::<WindowId>::new());
    }

    #[test]
    fn non_zero_exit_with_stderr_and_empty_stdout_is_a_command_failure() {
        let result = interpret_search_output("", false, "kdotool: no KWin scripting interface");
        assert!(matches!(result, Err(BackendError::CommandFailed(_))));
    }

    #[test]
    fn non_zero_exit_with_matches_on_stdout_still_returns_them() {
        // Defensive: if kdotool ever prints a partial match list alongside a
        // non-zero exit, prefer the data it did produce over discarding it.
        let result = interpret_search_output("{aaaa}\n", false, "some warning");
        assert_eq!(result.unwrap(), vec![WindowId::new("{aaaa}")]);
    }

    mod with_scripted_kdotool {
        use super::super::*;
        use crate::backend::process::scripted::{ScriptedRunner, exit, ok};

        const KONSOLE: &str = "{6bd0e314-ef58-41f0-83aa-2cf821a91a35}";
        const VSCODE: &str = "{bb1fdfae-a29e-4a87-8fe1-ef2ed1201c55}";
        const CLASSED: &str = include_str!("../../tests/fixtures/kdotool-search-classnames.stdout");
        const ACTIVE: &str = include_str!("../../tests/fixtures/kdotool-getactivewindow.stdout");
        const DESKTOP: &str = include_str!("../../tests/fixtures/kdotool-current-desktop.stdout");

        fn backend(runner: &ScriptedRunner) -> KdotoolBackend {
            KdotoolBackend::with_runner(Box::new(runner.clone()))
        }

        fn class(name: &str) -> WindowClass {
            WindowClass::parse(name).unwrap()
        }

        fn ids(ids: &[&str]) -> Vec<WindowId> {
            ids.iter().map(|id| WindowId::new(*id)).collect()
        }

        #[tokio::test]
        async fn list_windows_runs_one_anchored_search() {
            let runner = ScriptedRunner::new([ok(&format!("{KONSOLE}\n"))]);
            let windows = backend(&runner)
                .list_windows(&class("org.kde.konsole"))
                .await
                .unwrap();
            assert_eq!(windows, ids(&[KONSOLE]));
            assert_eq!(
                runner.calls(),
                ["kdotool search --class --classname ^org\\.kde\\.konsole$"]
            );
        }

        #[tokio::test]
        async fn a_failed_search_with_an_error_message_is_an_error() {
            let runner = ScriptedRunner::new([exit(1, "", "no KWin scripting")]);
            let err = backend(&runner)
                .list_windows(&class("firefox"))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("no KWin scripting"), "{err}");
        }

        #[tokio::test]
        async fn window_actions_pass_the_id_to_the_matching_subcommand() {
            let runner = ScriptedRunner::new([ok(""), ok(""), ok("")]);
            let kdotool = backend(&runner);
            let id = WindowId::new(KONSOLE);
            kdotool.activate(&id).await.unwrap();
            kdotool.minimize(&id).await.unwrap();
            kdotool.close(&id).await.unwrap();
            assert_eq!(
                runner.calls(),
                [
                    format!("kdotool windowactivate {KONSOLE}"),
                    format!("kdotool windowminimize {KONSOLE}"),
                    format!("kdotool windowclose {KONSOLE}"),
                ]
            );
        }

        #[tokio::test]
        async fn a_failed_window_action_is_an_error() {
            let runner = ScriptedRunner::new([exit(1, "", "boom")]);
            let err = backend(&runner)
                .activate(&WindowId::new(KONSOLE))
                .await
                .unwrap_err();
            assert!(matches!(err, BackendError::CommandFailed(_)), "{err:?}");
        }

        #[tokio::test]
        async fn active_window_reads_one_id_or_none() {
            let runner = ScriptedRunner::new([ok(ACTIVE), ok("\n")]);
            let kdotool = backend(&runner);
            assert_eq!(
                kdotool.active_window().await.unwrap(),
                Some(WindowId::new(ACTIVE.trim()))
            );
            assert_eq!(kdotool.active_window().await.unwrap(), None);
        }

        #[tokio::test]
        async fn current_desktop_windows_keeps_the_windows_on_this_desktop() {
            let runner = ScriptedRunner::new([ok(DESKTOP)]);
            let here = backend(&runner)
                .current_desktop_windows(&class("org.kde.konsole"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(here.len(), 5, "{here:?}");
            assert_eq!(
                runner.calls(),
                [
                    "kdotool get_desktop search --class --classname ^org\\.kde\\.konsole$ getwindowid %@ get_desktop_for_window %@"
                ]
            );
        }

        #[tokio::test]
        async fn open_window_classes_lists_every_class_or_fails_with_stderr() {
            let runner = ScriptedRunner::new([ok("a\nb\n"), exit(1, "", "no KWin")]);
            let kdotool = backend(&runner);
            assert_eq!(kdotool.open_window_classes().await.unwrap(), ["a", "b"]);
            let err = kdotool.open_window_classes().await.unwrap_err();
            assert!(err.to_string().contains("no KWin"), "{err}");
            assert_eq!(
                runner.calls(),
                [
                    "kdotool search --class . getwindowclassname %@",
                    "kdotool search --class . getwindowclassname %@"
                ]
            );
        }

        #[tokio::test]
        async fn window_titles_reads_one_title_per_window() {
            let runner = ScriptedRunner::new([ok("first\n"), ok("")]);
            let titles = backend(&runner)
                .window_titles(&ids(&[KONSOLE, VSCODE]))
                .await
                .unwrap();
            assert_eq!(titles, Some(vec!["first".to_string(), String::new()]));
            assert_eq!(
                runner.calls(),
                [
                    format!("kdotool getwindowname {KONSOLE}"),
                    format!("kdotool getwindowname {VSCODE}"),
                ]
            );
        }

        #[tokio::test]
        async fn snapshot_many_of_no_class_runs_nothing() {
            let runner = ScriptedRunner::new([]);
            assert!(
                backend(&runner)
                    .snapshot_many(&[])
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(runner.calls().is_empty());
        }

        #[tokio::test]
        async fn snapshot_many_places_a_name_only_match_once_and_caches_it() {
            let wanted = [class("org.kde.konsole"), class("code"), class("zzz")];
            // Tick 1: the classed search, then one per-class search for each
            // class a listed window doesn't match by resourceClass, then
            // the focus read.
            let runner = ScriptedRunner::new([
                ok(CLASSED),
                ok(&format!("{KONSOLE}\n")),
                ok(&format!("{VSCODE}\n")),
                ok(""),
                ok(ACTIVE),
                // Tick 2: the cache answers, so only the search and focus.
                ok(CLASSED),
                ok(ACTIVE),
            ]);
            let kdotool = backend(&runner);
            let first = kdotool.snapshot_many(&wanted).await.unwrap();
            assert_eq!(first[0].windows, ids(&[KONSOLE]));
            assert_eq!(first[1].windows, ids(&[VSCODE]));
            assert!(first[2].windows.is_empty());
            let active = Some(WindowId::new(ACTIVE.trim()));
            assert!(first.iter().all(|s| s.active == active), "{first:?}");
            assert_eq!(runner.calls().len(), 5, "{:?}", runner.calls());

            let second = kdotool.snapshot_many(&wanted).await.unwrap();
            assert_eq!(second, first);
            assert_eq!(runner.calls().len(), 7, "{:?}", runner.calls());
            assert!(runner.finished());
        }

        #[tokio::test]
        async fn snapshot_many_with_no_window_skips_the_focus_read() {
            let runner = ScriptedRunner::new([ok("")]);
            let snapshots = backend(&runner)
                .snapshot_many(&[class("firefox")])
                .await
                .unwrap();
            assert_eq!(snapshots, [WindowSnapshot::default()]);
            assert_eq!(runner.calls().len(), 1);
        }

        #[tokio::test]
        async fn snapshot_many_takes_a_failed_focus_read_as_nothing_focused() {
            let runner = ScriptedRunner::new([
                ok(&format!("{KONSOLE}\norg.kde.konsole\n")),
                exit(1, "", "no active window"),
            ]);
            let snapshots = backend(&runner)
                .snapshot_many(&[class("org.kde.konsole")])
                .await
                .unwrap();
            assert_eq!(snapshots[0].windows, ids(&[KONSOLE]));
            assert_eq!(snapshots[0].active, None);
        }

        #[tokio::test]
        async fn snapshot_many_fails_when_the_search_or_a_name_search_fails() {
            let runner = ScriptedRunner::new([exit(1, "", "boom")]);
            assert!(
                backend(&runner)
                    .snapshot_many(&[class("code")])
                    .await
                    .is_err()
            );
            let runner = ScriptedRunner::new([ok(CLASSED), exit(1, "", "boom")]);
            assert!(
                backend(&runner)
                    .snapshot_many(&[class("code")])
                    .await
                    .is_err()
            );
        }
    }
}
