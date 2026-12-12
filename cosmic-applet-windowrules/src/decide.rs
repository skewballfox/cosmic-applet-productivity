//! Pure rule-selection logic, shared by the running applet (`app.rs`) and the
//! `--debug` dry-run explainer (`debug.rs`).
//!
//! Kept free of any Wayland/iced state so it can be unit-tested in isolation:
//! it takes plain slices of rules and workspace snapshots and returns which
//! rule (if any) governs a given window. `debug.rs` reuses the exact same
//! decision the applet makes, so the logged "would move / would switch"
//! explanation matches what really happens in the panel.

use std::collections::BTreeSet;
use std::time::Duration;

use crate::models::{Rule, WorkspaceTarget};
use crate::wayland::{OutputSnapshot, ToplevelSnapshot, WorkspaceRef, WorkspaceSnapshot};

/// A rule chosen for a window, with the connector its move should target.
#[derive(Debug, Clone, Copy)]
pub struct Selected<'a> {
    pub rule: &'a Rule,
    /// `None` = any output (rule has neither a selector nor `target_output`).
    pub output: Option<&'a str>,
}

/// Where a rule's move would go given the monitors connected right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolved<'a> {
    /// Neither a selector nor `target_output`: any output.
    Any,
    On(&'a str),
    /// The rule's monitor isn't connected.
    Missing,
}

/// Resolve the connector `rule` targets right now.
///
/// A selector picks the matching monitor with the lowest connector name, so
/// the choice is stable when several fit (e.g. two portrait screens). Only
/// monitors that currently expose a workspace count as connected, same as for
/// `target_output`.
pub fn resolve_output<'a>(
    rule: &'a Rule,
    workspaces: &[WorkspaceSnapshot],
    outputs: &'a [OutputSnapshot],
) -> Resolved<'a> {
    let has_workspace = |name: &str| {
        workspaces
            .iter()
            .any(|w| w.output_name.as_deref() == Some(name))
    };
    if let Some(sel) = &rule.output_selector {
        return outputs
            .iter()
            .filter(|o| sel.matches(o) && has_workspace(&o.name))
            .map(|o| o.name.as_str())
            .min()
            .map_or(Resolved::Missing, Resolved::On);
    }
    match rule.target_output.as_deref() {
        None => Resolved::Any,
        Some(out) if has_workspace(out) => Resolved::On(out),
        Some(_) => Resolved::Missing,
    }
}

/// Every enabled rule whose predicate accepts this window, in config order.
/// Exposed so the debugger can show *all* competitors, not just the winner —
/// that's how you spot an unexpected rule (e.g. a catch-all) grabbing a
/// transient window like flameshot's overlay.
pub fn matching_rules<'a>(rules: &'a [Rule], app_id: &str, title: &str) -> Vec<&'a Rule> {
    rules.iter().filter(|r| r.matches(app_id, title)).collect()
}

/// Windows opened before the one with `identifier`, i.e. those preceding it in
/// `toplevels` (kept in opening order). A window not in the list yet counts
/// every listed window as earlier.
pub fn earlier_windows<'a>(
    toplevels: &'a [ToplevelSnapshot],
    identifier: &str,
) -> &'a [ToplevelSnapshot] {
    let end = toplevels
        .iter()
        .position(|t| t.identifier == identifier)
        .unwrap_or(toplevels.len());
    &toplevels[..end]
}

/// How many of `earlier` the rule itself would match. Counting by the rule's
/// own predicate keeps title filters and `skip_empty_title` consistent: a
/// rule for Chrome's Gmail window counts only earlier Gmail windows, and
/// title-less popups never count.
pub fn prior_matches(rule: &Rule, earlier: &[ToplevelSnapshot]) -> usize {
    earlier
        .iter()
        .filter(|t| rule.matches(&t.app_id, &t.title))
        .count()
}

/// Whether the rule's `min_existing` condition holds given the earlier windows.
pub fn count_met(rule: &Rule, earlier: &[ToplevelSnapshot]) -> bool {
    rule.min_existing == 0
        || usize::try_from(rule.min_existing).is_ok_and(|n| prior_matches(rule, earlier) >= n)
}

/// Pick the rule to apply to a window. Rules matching the same window form an
/// ordered fallback list: prefer the first (top-most) whose target monitor is
/// currently connected, so "workspace 1 on the external screen" wins when it's
/// plugged in and "workspace 1 on the laptop panel" takes over when it isn't.
/// If none of the targets' monitors are present, fall back to the first
/// connector-based match (best effort — the move may silently no-op). Rules
/// with a selector never take part in that fallback: with no monitor resolved
/// they would carry `output: None`, which means "any monitor". Rules whose
/// `min_existing` isn't met by `earlier` are skipped entirely.
pub fn select_rule<'a>(
    rules: &'a [Rule],
    workspaces: &[WorkspaceSnapshot],
    outputs: &'a [OutputSnapshot],
    app_id: &str,
    title: &str,
    earlier: &[ToplevelSnapshot],
) -> Option<Selected<'a>> {
    let matches: Vec<&Rule> = matching_rules(rules, app_id, title)
        .into_iter()
        .filter(|r| count_met(r, earlier))
        .collect();
    matches
        .iter()
        .find_map(|r| match resolve_output(r, workspaces, outputs) {
            Resolved::Any => Some(Selected {
                rule: r,
                output: None,
            }),
            Resolved::On(out) => Some(Selected {
                rule: r,
                output: Some(out),
            }),
            Resolved::Missing => None,
        })
        .or_else(|| {
            matches
                .iter()
                .find(|r| r.output_selector.is_none())
                .map(|r| Selected {
                    rule: r,
                    output: r.target_output.as_deref(),
                })
        })
}

/// How long to wait after the last monitor change before re-placing windows.
/// cosmic-comp migrates an unplugged monitor's workspaces (and assigns a new
/// one's) over several events; acting on the first one would resolve rules
/// against a half-updated layout.
pub const RESHUFFLE_SETTLE: Duration = Duration::from_millis(1500);

/// Monitors that currently expose a workspace: what rules treat as connected.
pub fn connected_outputs(workspaces: &[WorkspaceSnapshot]) -> BTreeSet<String> {
    workspaces
        .iter()
        .filter_map(|w| w.output_name.clone())
        .collect()
}

/// Issued per monitor change; redeemed once the settle delay has passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleTicket(u64);

/// Tracks the connected-monitor set across snapshots to spot plug/unplug, and
/// debounces the reshuffle: a hotplug arrives as several snapshots, so only
/// the ticket from the most recent change may trigger it.
#[derive(Debug, Default)]
pub struct MonitorWatch {
    /// `None` until the first non-empty set: at startup workspaces arrive
    /// before their output assignment, and that initial fill isn't a change.
    connected: Option<BTreeSet<String>>,
    latest: u64,
}

impl MonitorWatch {
    /// Record the latest snapshot; a ticket when the connected set changed.
    pub fn observe(&mut self, workspaces: &[WorkspaceSnapshot]) -> Option<SettleTicket> {
        let now = connected_outputs(workspaces);
        match &self.connected {
            None if now.is_empty() => None,
            None => {
                self.connected = Some(now);
                None
            }
            Some(prev) if *prev == now => None,
            Some(_) => {
                self.connected = Some(now);
                self.latest += 1;
                Some(SettleTicket(self.latest))
            }
        }
    }

    /// Whether no monitor change has happened since `ticket` was issued.
    pub fn is_settled(&self, ticket: SettleTicket) -> bool {
        ticket.0 == self.latest
    }
}

/// A window the reshuffle would move.
#[derive(Debug, Clone)]
pub struct Reshuffle<'a> {
    pub toplevel: &'a ToplevelSnapshot,
    pub rule: &'a Rule,
    pub target: WorkspaceRef,
    pub output: Option<&'a str>,
}

pub fn target_ref(target: &WorkspaceTarget) -> WorkspaceRef {
    match target {
        WorkspaceTarget::ByName(n) => WorkspaceRef::Name(n.clone()),
        WorkspaceTarget::ByIndex(i) => WorkspaceRef::Index(*i),
    }
}

/// Re-run rule selection for every open window after a monitor change.
/// Windows already on their target are left alone so a reshuffle only moves
/// what the new layout actually displaced. A connector rule whose monitor is
/// absent is skipped here, unlike for new windows: the best-effort move
/// would no-op, and the window is better left where cosmic-comp put it.
pub fn reshuffle_moves<'a>(
    rules: &'a [Rule],
    workspaces: &[WorkspaceSnapshot],
    outputs: &'a [OutputSnapshot],
    toplevels: &'a [ToplevelSnapshot],
) -> Vec<Reshuffle<'a>> {
    let connected = connected_outputs(workspaces);
    toplevels
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            let Selected { rule, output } = select_rule(
                rules,
                workspaces,
                outputs,
                &t.app_id,
                &t.title,
                &toplevels[..i],
            )?;
            if output.is_some_and(|o| !connected.contains(o)) {
                return None;
            }
            let target = target_ref(&rule.target);
            if is_on_target(t, &target, output, workspaces) {
                return None;
            }
            Some(Reshuffle {
                toplevel: t,
                rule,
                target,
                output,
            })
        })
        .collect()
}

fn is_on_target(
    toplevel: &ToplevelSnapshot,
    target: &WorkspaceRef,
    output: Option<&str>,
    workspaces: &[WorkspaceSnapshot],
) -> bool {
    toplevel.workspaces.iter().any(|tw| {
        if output.is_some_and(|o| tw.output_name.as_deref() != Some(o)) {
            return false;
        }
        match target {
            WorkspaceRef::Index(i) => tw.index == *i,
            WorkspaceRef::Name(n) => workspaces
                .iter()
                .any(|w| w.output_name == tw.output_name && w.index == tw.index && w.name == *n),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{OutputSelector, WorkspaceTarget};
    use uuid::Uuid;

    fn rule(app: &str, output: Option<&str>) -> Rule {
        Rule {
            id: Uuid::new_v4(),
            label: app.into(),
            enabled: true,
            app_id: app.into(),
            title_contains: None,
            target: WorkspaceTarget::ByName("1".into()),
            target_output: output.map(Into::into),
            switch_to_workspace: false,
            skip_empty_title: true,
            output_selector: None,
            min_existing: 0,
        }
    }

    fn sel_rule(app: &str, sel: OutputSelector) -> Rule {
        let mut r = rule(app, None);
        r.output_selector = Some(sel);
        r
    }

    fn out(name: &str, portrait: bool) -> OutputSnapshot {
        OutputSnapshot {
            name: name.into(),
            make: "Acme".into(),
            model: "27X".into(),
            description: None,
            portrait,
            builtin: crate::wayland::is_builtin_connector(name),
        }
    }

    fn ws(output: &str) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            name: "1".into(),
            index: 0,
            output_name: Some(output.into()),
            is_pinned: false,
            is_active: false,
        }
    }

    #[test]
    fn no_rules_no_match() {
        assert!(select_rule(&[], &[], &[], "flameshot", "Flameshot", &[]).is_none());
    }

    #[test]
    fn matches_by_app_id() {
        let rules = vec![rule("firefox", None)];
        assert!(select_rule(&rules, &[], &[], "firefox", "Page", &[]).is_some());
        assert!(select_rule(&rules, &[], &[], "flameshot", "Page", &[]).is_none());
    }

    #[test]
    fn skip_empty_title_hides_transient_from_selection() {
        // A transient overlay (empty title) sharing an app_id must NOT be
        // captured while skip_empty_title is on — this is the flameshot case.
        let rules = vec![rule("flameshot", None)];
        assert!(select_rule(&rules, &[], &[], "flameshot", "", &[]).is_none());
        assert!(select_rule(&rules, &[], &[], "flameshot", "Flameshot", &[]).is_some());
    }

    #[test]
    fn prefers_rule_whose_output_is_connected() {
        // Two fallback rules for the same window on different monitors.
        let rules = vec![
            rule("firefox", Some("DP-4")),
            rule("firefox", Some("eDP-1")),
        ];
        // Only the laptop panel is connected → the eDP-1 rule wins.
        let picked = select_rule(&rules, &[ws("eDP-1")], &[], "firefox", "Page", &[]).unwrap();
        assert_eq!(picked.output, Some("eDP-1"));
    }

    #[test]
    fn falls_back_to_first_match_when_no_output_present() {
        let rules = vec![
            rule("firefox", Some("DP-4")),
            rule("firefox", Some("eDP-1")),
        ];
        // Neither monitor connected → first match wins (best effort).
        let picked = select_rule(&rules, &[], &[], "firefox", "Page", &[]).unwrap();
        assert_eq!(picked.output, Some("DP-4"));
    }

    #[test]
    fn matching_rules_lists_all_competitors() {
        let rules = vec![
            rule("firefox", Some("DP-4")),
            rule("firefox", Some("eDP-1")),
        ];
        assert_eq!(matching_rules(&rules, "firefox", "Page").len(), 2);
    }

    #[test]
    fn selector_resolves_to_matching_connector() {
        // VS Code case: portrait monitor first, laptop panel as fallback.
        let rules = vec![
            sel_rule("code", OutputSelector::Portrait),
            sel_rule("code", OutputSelector::Builtin),
        ];
        let outputs = [out("DP-2", true), out("eDP-1", false)];
        let wss = [ws("DP-2"), ws("eDP-1")];
        let picked = select_rule(&rules, &wss, &outputs, "code", "x", &[]).unwrap();
        assert_eq!(picked.rule.output_selector, Some(OutputSelector::Portrait));
        assert_eq!(picked.output, Some("DP-2"));

        // Unplug the portrait monitor: the built-in rule takes over.
        let picked = select_rule(&rules, &wss[1..], &outputs[1..], "code", "x", &[]).unwrap();
        assert_eq!(picked.rule.output_selector, Some(OutputSelector::Builtin));
        assert_eq!(picked.output, Some("eDP-1"));
    }

    #[test]
    fn unmatched_selector_is_never_the_fallback() {
        let rules = vec![sel_rule("code", OutputSelector::Portrait)];
        let outputs = [out("eDP-1", false)];
        assert!(select_rule(&rules, &[ws("eDP-1")], &outputs, "code", "x", &[]).is_none());

        // A connector rule after it still gets the best-effort fallback.
        let rules = vec![
            sel_rule("code", OutputSelector::Portrait),
            rule("code", Some("DP-4")),
        ];
        let picked = select_rule(&rules, &[ws("eDP-1")], &outputs, "code", "x", &[]).unwrap();
        assert_eq!(picked.output, Some("DP-4"));
    }

    #[test]
    fn selector_picks_lowest_connector_when_several_match() {
        let r = sel_rule("code", OutputSelector::External);
        let outputs = [out("HDMI-A-1", false), out("DP-3", false)];
        let wss = [ws("HDMI-A-1"), ws("DP-3")];
        assert_eq!(resolve_output(&r, &wss, &outputs), Resolved::On("DP-3"));
    }

    #[test]
    fn selector_ignores_outputs_without_workspaces() {
        let r = sel_rule("code", OutputSelector::Portrait);
        let outputs = [out("DP-1", true)];
        assert_eq!(resolve_output(&r, &[], &outputs), Resolved::Missing);
    }
    fn ws_named(output: &str, name: &str, index: u32) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            name: name.into(),
            index,
            output_name: Some(output.into()),
            is_pinned: false,
            is_active: false,
        }
    }

    fn window(app: &str, output: &str, index: u32) -> ToplevelSnapshot {
        ToplevelSnapshot {
            identifier: format!("{app}@{output}#{index}"),
            app_id: app.into(),
            title: "x".into(),
            workspaces: vec![crate::wayland::TlWorkspace {
                output_name: Some(output.into()),
                index,
            }],
        }
    }

    #[test]
    fn monitor_watch_ignores_startup_fill_then_reports_changes() {
        let mut watch = MonitorWatch::default();
        let unassigned = WorkspaceSnapshot {
            output_name: None,
            ..ws("eDP-1")
        };
        assert!(watch.observe(&[unassigned]).is_none());
        assert!(watch.observe(&[ws("eDP-1"), ws("DP-1")]).is_none());
        assert!(watch.observe(&[ws("DP-1"), ws("eDP-1")]).is_none());
        assert!(watch.observe(&[ws("eDP-1")]).is_some());
        assert!(watch.observe(&[ws("eDP-1")]).is_none());
        assert!(watch.observe(&[ws("eDP-1"), ws("HDMI-A-1")]).is_some());
    }

    #[test]
    fn only_the_latest_change_settles() {
        let mut watch = MonitorWatch::default();
        watch.observe(&[ws("eDP-1"), ws("DP-1")]);

        // Unplug lands as two snapshots: the monitor goes, then its
        // workspaces are migrated and a second change is seen.
        let first = watch.observe(&[ws("eDP-1")]).unwrap();
        assert!(watch.is_settled(first));
        let second = watch.observe(&[ws("eDP-1"), ws("DP-1")]).unwrap();
        assert!(!watch.is_settled(first));
        assert!(watch.is_settled(second));

        // Unrelated snapshots don't invalidate a pending ticket.
        watch.observe(&[ws("DP-1"), ws("eDP-1")]);
        assert!(watch.is_settled(second));
    }

    #[test]
    fn reshuffle_follows_monitor_changes() {
        let mut fallback = sel_rule("code", OutputSelector::Builtin);
        fallback.target = WorkspaceTarget::ByName("2".into());
        let rules = vec![sel_rule("code", OutputSelector::Portrait), fallback];
        let outputs = [out("DP-1", true), out("eDP-1", false)];
        let laptop = [ws_named("eDP-1", "1", 0), ws_named("eDP-1", "2", 1)];
        let both = [
            laptop[0].clone(),
            laptop[1].clone(),
            ws_named("DP-1", "1", 0),
        ];

        // Unplugged: cosmic-comp parked the window on laptop workspace 6.
        let parked = [window("code", "eDP-1", 5)];
        let moves = reshuffle_moves(&rules, &laptop, &outputs[1..], &parked);
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].target, WorkspaceRef::Name("2".into()));
        assert_eq!(moves[0].output, Some("eDP-1"));

        // Plugged back in: the portrait rule pulls it to DP-1 workspace 1.
        let on_laptop = [window("code", "eDP-1", 1)];
        let moves = reshuffle_moves(&rules, &both, &outputs, &on_laptop);
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].target, WorkspaceRef::Name("1".into()));
        assert_eq!(moves[0].output, Some("DP-1"));
    }

    #[test]
    fn reshuffle_leaves_windows_already_on_target() {
        let rules = vec![sel_rule("code", OutputSelector::Portrait)];
        let outputs = [out("DP-1", true), out("eDP-1", false)];
        let wss = [ws_named("DP-1", "1", 0), ws_named("eDP-1", "1", 0)];
        let placed = [window("code", "DP-1", 0)];
        assert!(reshuffle_moves(&rules, &wss, &outputs, &placed).is_empty());

        // Same workspace name, wrong monitor: still moved.
        let wrong = [window("code", "eDP-1", 0)];
        assert_eq!(reshuffle_moves(&rules, &wss, &outputs, &wrong).len(), 1);
    }

    #[test]
    fn reshuffle_skips_unmatched_and_absent_connectors() {
        let rules = vec![rule("code", Some("DP-4"))];
        let wss = [ws_named("eDP-1", "1", 0)];
        let windows = [window("code", "eDP-1", 3), window("kitty", "eDP-1", 3)];
        assert!(reshuffle_moves(&rules, &wss, &[], &windows).is_empty());
    }
    fn nth_window(app: &str, title: &str, n: u32) -> ToplevelSnapshot {
        ToplevelSnapshot {
            identifier: format!("{app}-{n}"),
            title: title.into(),
            ..window(app, "eDP-1", 0)
        }
    }

    fn count_rule(app: &str, sel: OutputSelector, min: u32, ws_name: &str) -> Rule {
        let mut r = sel_rule(app, sel);
        r.min_existing = min;
        r.target = WorkspaceTarget::ByName(ws_name.into());
        r
    }

    #[test]
    fn later_windows_take_the_count_rule() {
        let rules = vec![
            count_rule("firefox", OutputSelector::External, 1, "2"),
            count_rule("firefox", OutputSelector::Builtin, 0, "1"),
        ];
        let outputs = [out("DP-3", false), out("eDP-1", false)];
        let wss = [ws("DP-3"), ws("eDP-1")];
        let pick = |earlier: &[ToplevelSnapshot]| {
            select_rule(&rules, &wss, &outputs, "firefox", "Page", earlier)
                .unwrap()
                .output
        };

        assert_eq!(pick(&[]), Some("eDP-1"));
        assert_eq!(pick(&[nth_window("firefox", "Page", 0)]), Some("DP-3"));
        // Other apps and title-less popups don't count toward the minimum.
        assert_eq!(pick(&[nth_window("mpv", "Video", 0)]), Some("eDP-1"));
        assert_eq!(pick(&[nth_window("firefox", "", 0)]), Some("eDP-1"));
    }

    #[test]
    fn count_rule_without_its_monitor_falls_through() {
        let rules = vec![
            count_rule("firefox", OutputSelector::External, 1, "2"),
            count_rule("firefox", OutputSelector::Builtin, 0, "1"),
        ];
        let outputs = [out("eDP-1", false)];
        let earlier = [nth_window("firefox", "Page", 0)];
        let picked = select_rule(
            &rules,
            &[ws("eDP-1")],
            &outputs,
            "firefox",
            "Page",
            &earlier,
        )
        .unwrap();
        assert_eq!(picked.rule.min_existing, 0);
    }

    #[test]
    fn title_filter_limits_what_counts() {
        let mut r = count_rule("firefox", OutputSelector::Builtin, 1, "1");
        r.title_contains = Some("mail".into());
        let earlier = [
            nth_window("firefox", "News", 0),
            nth_window("firefox", "Inbox - Mail", 1),
        ];
        assert_eq!(prior_matches(&r, &earlier), 1);
        assert!(count_met(&r, &earlier));
        assert!(!count_met(&r, &earlier[..1]));
    }

    #[test]
    fn earlier_windows_follow_list_order() {
        let list = [
            nth_window("firefox", "a", 0),
            nth_window("firefox", "b", 1),
            nth_window("firefox", "c", 2),
        ];
        assert_eq!(earlier_windows(&list, "firefox-0").len(), 0);
        assert_eq!(earlier_windows(&list, "firefox-2").len(), 2);
        // Not listed yet (a brand-new window): everything listed is earlier.
        assert_eq!(earlier_windows(&list, "firefox-9").len(), 3);
    }

    #[test]
    fn reshuffle_counts_in_list_order() {
        let rules = vec![
            count_rule("firefox", OutputSelector::External, 1, "1"),
            count_rule("firefox", OutputSelector::Builtin, 0, "1"),
        ];
        let outputs = [out("DP-3", false), out("eDP-1", false)];
        let wss = [ws_named("DP-3", "1", 0), ws_named("eDP-1", "1", 0)];
        // Both windows ended up on the laptop, e.g. after an unplug.
        let windows = [
            nth_window("firefox", "first", 0),
            nth_window("firefox", "second", 1),
        ];
        let moves = reshuffle_moves(&rules, &wss, &outputs, &windows);
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].toplevel.title, "second");
        assert_eq!(moves[0].output, Some("DP-3"));
    }
}
