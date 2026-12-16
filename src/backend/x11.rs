//! Generic X11 backend: `wmctrl` for listing/activating/closing, `xdotool`
//! for the focused window and minimizing.

use super::process::{HostRunner, ToolRunner, check_status};
use super::{
    BackendError, WindowBackend, WindowClass, WindowId, WindowSnapshot, snapshots_from_listing,
};
use async_trait::async_trait;
use std::collections::HashMap;

pub struct X11Backend {
    tools: Box<dyn ToolRunner>,
}

impl X11Backend {
    pub fn new() -> Self {
        Self::with_runner(Box::new(HostRunner))
    }

    fn with_runner(tools: Box<dyn ToolRunner>) -> Self {
        Self { tools }
    }
}

impl Default for X11Backend {
    fn default() -> Self {
        Self::new()
    }
}

/// The canonical X11 id form shared by both tools' output: `0x%08x`, which
/// is what `wmctrl -l` prints.
fn canonical_id(xid: u64) -> WindowId {
    WindowId::new(format!("0x{xid:08x}"))
}

/// The `WM_CLASS` halves to match against, from wmctrl's joined
/// `<instance>.<class>` column. Both halves may themselves contain dots
/// (`com.anthropic.claude.com.anthropic.Claude`), so the join is ambiguous.
/// Most apps set the two halves to the same string up to case, so a split
/// where they agree is taken as the real one. Otherwise every possible split
/// is offered; matching stays exact equality, so this can only widen the
/// match to a full dot-separated head or tail of the joined string, never a
/// substring.
fn wm_class_candidates(joined: &str) -> Vec<&str> {
    if joined == "N/A" {
        return Vec::new();
    }
    let splits: Vec<(&str, &str)> = joined
        .match_indices('.')
        .map(|(i, _)| (&joined[..i], &joined[i + 1..]))
        .collect();
    if splits.is_empty() {
        return vec![joined];
    }
    if let Some((instance, class)) = splits
        .iter()
        .find(|(instance, class)| instance.eq_ignore_ascii_case(class))
    {
        return vec![instance, class];
    }
    splits
        .into_iter()
        .flat_map(|(instance, class)| [instance, class])
        .collect()
}

/// Parses `wmctrl -l -x` output, keeping the windows that match `class`.
/// Each line is `<id> <desktop> <instance.class> <host> <title...>`. Lines
/// come in `_NET_CLIENT_LIST` (mapping) order, which is stable.
///
/// The columns are split on whitespace and wmctrl doesn't quote them, so a
/// `WM_CLASS` containing a space can't be told apart from the host column:
/// a spaced wanted class never matches (`list_windows` doesn't even ask),
/// and a known limitation is that a one-word class could match the first
/// word of a window's spaced `WM_CLASS`.
fn parse_wmctrl_list(stdout: &str, class: &WindowClass) -> Vec<WindowId> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let id = parse_hex_id(parts.next()?)?;
            let _desktop = parts.next()?;
            let wm_class = parts.next()?;
            wm_class_candidates(wm_class)
                .into_iter()
                .any(|candidate| class.matches(candidate))
                .then(|| canonical_id(id))
        })
        .collect()
}

/// Parses `wmctrl -l -x` output into every window's id and joined
/// `<instance>.<class>` column, in `_NET_CLIENT_LIST` order, for
/// `snapshot_many`. Matching then goes through `wm_class_candidates`, as in
/// `parse_wmctrl_list`.
fn parse_wmctrl_all(stdout: &str) -> Vec<(WindowId, &str)> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let id = parse_hex_id(parts.next()?)?;
            let _desktop = parts.next()?;
            Some((canonical_id(id), parts.next()?))
        })
        .collect()
}

/// The class to offer for one wmctrl `<instance>.<class>` column: the class
/// half of the split where both halves agree (see `wm_class_candidates`),
/// else the part after the last dot. Both are among the window's match
/// candidates, so typing it as the key's class matches the window.
fn offered_class(joined: &str) -> Option<&str> {
    let candidates = wm_class_candidates(joined);
    match candidates.as_slice() {
        [] => None,
        [only] => Some(only),
        [instance, class] if instance.eq_ignore_ascii_case(class) => Some(class),
        _ => joined.rsplit_once('.').map(|(_, class)| class),
    }
}

/// Parses `wmctrl -l -x` output into one offered class per window.
fn parse_wmctrl_classes(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            parse_hex_id(parts.next()?)?;
            let _desktop = parts.next()?;
            offered_class(parts.next()?).map(str::to_string)
        })
        .collect()
}

/// Parses `wmctrl -l -x` output into each window's title: the rest of the
/// line after the host column, keyed by canonical id. A line with no title
/// gets `""`.
fn parse_wmctrl_titles(stdout: &str) -> HashMap<WindowId, String> {
    stdout
        .lines()
        .filter_map(|line| {
            let (id, _) = next_field(line)?;
            let id = parse_hex_id(id)?;
            let mut rest = line;
            for _ in 0..4 {
                rest = next_field(rest).map_or("", |(_, after)| after);
            }
            Some((canonical_id(id), rest.trim_start().to_string()))
        })
        .collect()
}

/// Splits off the first whitespace-separated field: `(field, rest)`.
fn next_field(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    Some((&s[..end], &s[end..]))
}

fn parse_hex_id(raw: &str) -> Option<u64> {
    u64::from_str_radix(raw.strip_prefix("0x")?, 16).ok()
}

/// Parses `xdotool getactivewindow`, which prints the id in decimal, into
/// the canonical hex form so it compares equal to wmctrl's ids.
fn parse_xdotool_active_window(stdout: &str) -> Result<Option<WindowId>, BackendError> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let xid: u64 = trimmed.parse().map_err(|_| {
        BackendError::CommandFailed(format!(
            "unexpected xdotool getactivewindow output: {trimmed}"
        ))
    })?;
    Ok((xid != 0).then(|| canonical_id(xid)))
}

#[async_trait]
impl WindowBackend for X11Backend {
    async fn list_windows(&self, class: &WindowClass) -> Result<Vec<WindowId>, BackendError> {
        if class.as_str().contains(' ') {
            // Not an error: the key still launches the app, as it would
            // after finding no window.
            log::warn!(
                "the X11 backend can't match a window class with spaces ({:?}); \
                 set the key's Window class override (e.g. steam_app_<n> for a Steam game)",
                class.as_str()
            );
            return Ok(Vec::new());
        }
        let output = self.tools.run("wmctrl", &["-l", "-x"]).await?;
        check_status(&output, "wmctrl -l -x")?;
        Ok(parse_wmctrl_list(
            &String::from_utf8_lossy(&output.stdout),
            class,
        ))
    }

    async fn activate(&self, id: &WindowId) -> Result<(), BackendError> {
        let output = self.tools.run("wmctrl", &["-i", "-a", id.as_str()]).await?;
        check_status(&output, "wmctrl -i -a")
    }

    async fn minimize(&self, id: &WindowId) -> Result<(), BackendError> {
        let output = self
            .tools
            .run("xdotool", &["windowminimize", id.as_str()])
            .await?;
        check_status(&output, "xdotool windowminimize")
    }

    async fn close(&self, id: &WindowId) -> Result<(), BackendError> {
        let output = self.tools.run("wmctrl", &["-i", "-c", id.as_str()]).await?;
        check_status(&output, "wmctrl -i -c")
    }

    async fn active_window(&self) -> Result<Option<WindowId>, BackendError> {
        let output = self.tools.run("xdotool", &["getactivewindow"]).await?;
        check_status(&output, "xdotool getactivewindow")?;
        parse_xdotool_active_window(&String::from_utf8_lossy(&output.stdout))
    }

    async fn open_window_classes(&self) -> Result<Vec<String>, BackendError> {
        let output = self.tools.run("wmctrl", &["-l", "-x"]).await?;
        check_status(&output, "wmctrl -l -x")?;
        Ok(parse_wmctrl_classes(&String::from_utf8_lossy(
            &output.stdout,
        )))
    }

    /// One `wmctrl -l -x` for every class, then one `xdotool
    /// getactivewindow` only if some class has a window.
    async fn snapshot_many(
        &self,
        classes: &[WindowClass],
    ) -> Result<Vec<WindowSnapshot>, BackendError> {
        if classes.is_empty() {
            return Ok(Vec::new());
        }
        let output = self.tools.run("wmctrl", &["-l", "-x"]).await?;
        check_status(&output, "wmctrl -l -x")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut snapshots = snapshots_from_wmctrl(&stdout, classes);
        if snapshots.iter().any(|s| !s.windows.is_empty()) {
            let active = self.active_window().await?;
            for snapshot in &mut snapshots {
                snapshot.active.clone_from(&active);
            }
        }
        Ok(snapshots)
    }

    /// One more `wmctrl -l -x`; a window that has gone since gets `""`.
    async fn window_titles(&self, ids: &[WindowId]) -> Result<Option<Vec<String>>, BackendError> {
        let output = self.tools.run("wmctrl", &["-l", "-x"]).await?;
        check_status(&output, "wmctrl -l -x")?;
        let mut titles = parse_wmctrl_titles(&String::from_utf8_lossy(&output.stdout));
        Ok(Some(
            ids.iter()
                .map(|id| titles.remove(id).unwrap_or_default())
                .collect(),
        ))
    }
}

/// Every class's windows from one `wmctrl -l -x` listing, `active` unset.
fn snapshots_from_wmctrl(stdout: &str, classes: &[WindowClass]) -> Vec<WindowSnapshot> {
    let all = parse_wmctrl_all(stdout);
    snapshots_from_listing(
        classes,
        all.iter()
            .map(|(id, joined)| (id.clone(), wm_class_candidates(joined))),
        None,
    )
}

/// `wmctrl -l -x` output with one window of `window_class` (both
/// `WM_CLASS` halves), run through the real parser.
#[cfg(test)]
pub(super) fn near_miss_probe(window_class: &str, wanted: &WindowClass) -> bool {
    let stdout = format!("0x00000001  0 {window_class}.{window_class}  myhost t\n");
    !parse_wmctrl_list(&stdout, wanted).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::process::scripted::ScriptedRunner;
    use crate::backend::testing::{class, ids};

    // Captured from `wmctrl -l -x` on KDE Plasma 6 Wayland (XWayland
    // clients); hostname redacted to `myhost`. Both WM_CLASS halves of the
    // Claude window contain dots.
    const REAL_WMCTRL: &str = include_str!("../../tests/fixtures/wmctrl-l-x.stdout");

    #[test]
    fn snapshot_many_matches_each_class_like_list_windows() {
        let classes: Vec<WindowClass> = [
            "com.anthropic.Claude",
            "xwaylandvideobridge",
            "nope",
            "with space",
        ]
        .iter()
        .map(|c| WindowClass::parse(c).unwrap())
        .collect();
        let snapshots = snapshots_from_wmctrl(REAL_WMCTRL, &classes);
        assert_eq!(snapshots.len(), classes.len());
        for (class, snapshot) in classes.iter().zip(&snapshots) {
            assert_eq!(
                snapshot.windows,
                parse_wmctrl_list(REAL_WMCTRL, class),
                "{class}"
            );
            assert_eq!(snapshot.active, None);
        }
        assert_eq!(snapshots[0].windows.len(), 1);
        assert_eq!(snapshots[1].windows.len(), 1);
        assert!(snapshots[2].windows.is_empty());
        assert!(snapshots[3].windows.is_empty());
    }

    #[test]
    fn every_window_offers_a_class_that_matches_it() {
        let classes = parse_wmctrl_classes(REAL_WMCTRL);
        assert_eq!(classes, ["xwaylandvideobridge", "com.anthropic.Claude"]);
        for class in &classes {
            let wanted = WindowClass::parse(class).unwrap();
            assert_eq!(parse_wmctrl_list(REAL_WMCTRL, &wanted).len(), 1, "{class}");
        }
    }

    #[test]
    fn the_offered_class_is_the_class_half() {
        assert_eq!(offered_class("Navigator.firefox"), Some("firefox"));
        assert_eq!(offered_class("kate"), Some("kate"));
        assert_eq!(offered_class("a.b.c"), Some("c"));
        assert_eq!(offered_class("N/A"), None);
    }

    #[test]
    fn matches_a_dotted_class_from_real_output() {
        assert_eq!(
            parse_wmctrl_list(REAL_WMCTRL, &class("com.anthropic.Claude")),
            ids(&["0x01800004"])
        );
        assert_eq!(
            parse_wmctrl_list(REAL_WMCTRL, &class("com.anthropic.claude")),
            ids(&["0x01800004"])
        );
    }

    #[test]
    fn matches_a_reverse_dns_desktop_id_used_as_the_class() {
        let stdout = "0x03e00007  0 org.gnome.Nautilus.Org.gnome.Nautilus  myhost Files\n";
        assert_eq!(
            parse_wmctrl_list(stdout, &class("org.gnome.Nautilus")),
            ids(&["0x03e00007"])
        );
    }

    #[test]
    fn matches_either_half_when_they_differ() {
        let stdout = "0x03e00007  0 Navigator.firefox  myhost Mozilla Firefox\n0x01c00003  0 kate.kate myhost Kate\n";
        assert_eq!(
            parse_wmctrl_list(stdout, &class("firefox")),
            ids(&["0x03e00007"])
        );
        assert_eq!(
            parse_wmctrl_list(stdout, &class("navigator")),
            ids(&["0x03e00007"])
        );
    }

    #[test]
    fn a_dotted_head_or_tail_is_not_a_substring_match() {
        assert!(parse_wmctrl_list(REAL_WMCTRL, &class("claude")).is_empty());
        assert!(parse_wmctrl_list(REAL_WMCTRL, &class("anthropic")).is_empty());
        assert!(parse_wmctrl_list(REAL_WMCTRL, &class("xwayland")).is_empty());
    }

    /// A synthetic line (not in the captured fixture): a window whose
    /// `WM_CLASS` halves contain spaces, as a Steam game's can.
    const SPACED_WM_CLASS_LINE: &str = "0x00000002  0 ELDEN RING.ELDEN RING  myhost Elden Ring\n";

    #[test]
    fn a_spaced_wanted_class_never_matches() {
        assert!(parse_wmctrl_list(SPACED_WM_CLASS_LINE, &class("ELDEN RING")).is_empty());
    }

    #[tokio::test]
    async fn list_windows_skips_wmctrl_for_a_spaced_class() {
        // Returns before running wmctrl: the scripted runner has no answers, so
        // a wmctrl call would fail the unwrap, and it records every call.
        let runner = ScriptedRunner::new([]);
        let windows = X11Backend::with_runner(Box::new(runner.clone()))
            .list_windows(&class("ELDEN RING"))
            .await
            .unwrap();
        assert!(runner.calls().is_empty());
        assert!(windows.is_empty());
    }

    #[test]
    fn windows_without_a_wm_class_never_match() {
        let stdout = "0x00000001  0 N/A  myhost untitled\n";
        assert!(parse_wmctrl_list(stdout, &class("N")).is_empty());
    }

    #[test]
    fn ids_are_canonicalized_from_wmctrl_hex() {
        let stdout = "0x3e00007  -1 kate.kate myhost Kate\n";
        assert_eq!(
            parse_wmctrl_list(stdout, &class("kate")),
            ids(&["0x03e00007"])
        );
    }

    #[test]
    fn parses_titles_with_spaces_from_real_output() {
        let titles = parse_wmctrl_titles(REAL_WMCTRL);
        assert_eq!(titles.len(), 2);
        assert_eq!(titles[&WindowId::new("0x01800004")], "Claude");
        assert_eq!(
            titles[&WindowId::new("0x01200008")],
            "Wayland to X Recording bridge — Xwayland Video Bridge"
        );
    }

    #[test]
    fn title_ids_are_canonical_and_a_missing_title_is_empty() {
        let stdout =
            "0x3e00007  -1 kate.kate myhost\n0x01c00003  0 kate.kate myhost   two  spaces\n";
        let titles = parse_wmctrl_titles(stdout);
        assert_eq!(titles[&WindowId::new("0x03e00007")], "");
        assert_eq!(titles[&WindowId::new("0x01c00003")], "two  spaces");
    }

    #[test]
    fn xdotool_decimal_id_normalizes_to_wmctrl_hex() {
        // 0x01800004 from the real wmctrl fixture is 25165828 in decimal.
        let active = parse_xdotool_active_window("25165828\n").unwrap();
        assert_eq!(active, Some(WindowId::new("0x01800004")));
        assert_eq!(
            parse_wmctrl_list(REAL_WMCTRL, &class("com.anthropic.Claude")).first(),
            active.as_ref()
        );
    }

    #[test]
    fn no_active_window_when_empty_or_zero() {
        assert_eq!(parse_xdotool_active_window("").unwrap(), None);
        assert_eq!(parse_xdotool_active_window("\n").unwrap(), None);
        assert_eq!(parse_xdotool_active_window("0\n").unwrap(), None);
    }

    #[test]
    fn garbage_active_window_output_is_an_error() {
        assert!(matches!(
            parse_xdotool_active_window("0x0\n"),
            Err(BackendError::CommandFailed(_))
        ));
    }

    mod with_scripted_tools {
        use super::super::*;
        use crate::backend::process::scripted::{ScriptedRunner, exit, ok};
        use crate::backend::testing::class;

        const WMCTRL: &str = include_str!("../../tests/fixtures/wmctrl-l-x.stdout");
        const CLAUDE: &str = "0x01800004";
        const BRIDGE: &str = "0x01200008";

        fn backend(runner: &ScriptedRunner) -> X11Backend {
            X11Backend::with_runner(Box::new(runner.clone()))
        }

        #[tokio::test]
        async fn list_windows_reads_one_wmctrl_listing() {
            let runner = ScriptedRunner::new([ok(WMCTRL)]);
            let windows = backend(&runner)
                .list_windows(&class("com.anthropic.Claude"))
                .await
                .unwrap();
            assert_eq!(windows, [WindowId::new(CLAUDE)]);
            assert_eq!(runner.calls(), ["wmctrl -l -x"]);
        }

        #[tokio::test]
        async fn a_class_with_a_space_matches_nothing_and_runs_nothing() {
            let runner = ScriptedRunner::new([]);
            let windows = backend(&runner)
                .list_windows(&class("ELDEN RING"))
                .await
                .unwrap();
            assert!(windows.is_empty());
            assert!(runner.calls().is_empty());
        }

        #[tokio::test]
        async fn window_actions_use_wmctrl_and_xdotool_with_the_id() {
            let runner = ScriptedRunner::new([ok(""), ok(""), ok("")]);
            let x11 = backend(&runner);
            let id = WindowId::new(CLAUDE);
            x11.activate(&id).await.unwrap();
            x11.minimize(&id).await.unwrap();
            x11.close(&id).await.unwrap();
            assert_eq!(
                runner.calls(),
                [
                    format!("wmctrl -i -a {CLAUDE}"),
                    format!("xdotool windowminimize {CLAUDE}"),
                    format!("wmctrl -i -c {CLAUDE}"),
                ]
            );
        }

        #[tokio::test]
        async fn a_failed_tool_run_is_an_error() {
            let runner = ScriptedRunner::new([exit(1, "", "BadWindow")]);
            let err = backend(&runner)
                .close(&WindowId::new(CLAUDE))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("BadWindow"), "{err}");
        }

        #[tokio::test]
        async fn active_window_converts_xdotools_decimal_id() {
            let runner = ScriptedRunner::new([ok("25165828\n")]);
            assert_eq!(
                backend(&runner).active_window().await.unwrap(),
                Some(WindowId::new(CLAUDE))
            );
            assert_eq!(runner.calls(), ["xdotool getactivewindow"]);
        }

        #[tokio::test]
        async fn open_window_classes_reads_the_listing() {
            let runner = ScriptedRunner::new([ok(WMCTRL)]);
            let classes = backend(&runner).open_window_classes().await.unwrap();
            assert_eq!(classes.len(), 2, "{classes:?}");
        }

        #[tokio::test]
        async fn window_titles_reads_each_title_and_blanks_a_gone_window() {
            let runner = ScriptedRunner::new([ok(WMCTRL)]);
            let titles = backend(&runner)
                .window_titles(&[WindowId::new(CLAUDE), WindowId::new("0x0badbeef")])
                .await
                .unwrap();
            assert_eq!(titles, Some(vec!["Claude".to_string(), String::new()]));
        }

        #[tokio::test]
        async fn snapshot_many_lists_once_and_reads_focus_once() {
            let runner = ScriptedRunner::new([ok(WMCTRL), ok("18874376\n")]);
            let snapshots = backend(&runner)
                .snapshot_many(&[class("com.anthropic.Claude"), class("nope")])
                .await
                .unwrap();
            assert_eq!(snapshots[0].windows, [WindowId::new(CLAUDE)]);
            assert!(snapshots[1].windows.is_empty());
            assert!(
                snapshots
                    .iter()
                    .all(|s| s.active == Some(WindowId::new(BRIDGE))),
                "{snapshots:?}"
            );
            assert_eq!(runner.calls(), ["wmctrl -l -x", "xdotool getactivewindow"]);
        }

        #[tokio::test]
        async fn snapshot_many_skips_the_focus_read_with_no_window_or_no_class() {
            let runner = ScriptedRunner::new([ok(WMCTRL)]);
            let x11 = backend(&runner);
            assert!(x11.snapshot_many(&[]).await.unwrap().is_empty());
            let snapshots = x11.snapshot_many(&[class("nope")]).await.unwrap();
            assert_eq!(snapshots, [WindowSnapshot::default()]);
            assert_eq!(runner.calls(), ["wmctrl -l -x"]);
        }

        #[tokio::test]
        async fn snapshot_many_fails_on_a_failed_focus_read() {
            let runner = ScriptedRunner::new([ok(WMCTRL), exit(1, "", "no display")]);
            assert!(
                backend(&runner)
                    .snapshot_many(&[class("com.anthropic.Claude")])
                    .await
                    .is_err()
            );
        }
    }
}
