use crate::types::{
    contains_ascii_ci, dedup_colocated_nodes, BrowserTab, Rect, TargetVerification, UiNode,
    UiSnapshot, WindowInfo,
};
// NodeFilter (the only engine consumer) is Windows/macOS/test-only.
#[cfg(any(windows, target_os = "macos", test))]
use crate::types::contains_word_ci;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

#[cfg(windows)]
#[path = "engine/windows.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "engine/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "engine/linux.rs"]
mod platform;

use platform::Backend;
pub use platform::enumerate_visible_windows;
#[cfg(windows)]
pub use platform::window_info_from_hwnd;
#[cfg(target_os = "macos")]
pub use platform::{
    blocking_own_window_at, foreground_window, window_at, window_element, window_info, window_pid,
};

/// Tri-state outcome of an invoke-style activation.
///
/// `Unknown` means the activation may already have fired (the pattern call
/// timed out, its thread died mid-call, or the reply never arrived):
/// a caller must NOT blindly retry with a hardware click, because that can
/// double-act (e.g. submit twice, or click through a modal the invoke opened).
/// Verify the screen state first instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvokeOutcome {
    /// The pattern call returned success.
    Invoked,
    /// Definitively not activated: no usable pattern, or every pattern failed.
    NotInvoked,
    /// Activation state cannot be determined (timeout / spawn failure).
    Unknown,
}

#[derive(Debug, Clone)]
pub struct UiaActionResult {
    /// Legacy executor-facing flag: `true` only for [`InvokeOutcome::Invoked`].
    /// `Unknown` maps to `false` here (never claim unverified success) but stays
    /// distinguishable from `NotInvoked` via [`Self::outcome`].
    pub used_pattern: bool,
    pub outcome: InvokeOutcome,
    pub message: String,
    pub center: Option<(i32, i32)>,
}

impl UiaActionResult {
    pub fn invoked(message: String, center: Option<(i32, i32)>) -> Self {
        Self { used_pattern: true, outcome: InvokeOutcome::Invoked, message, center }
    }

    pub fn not_invoked(message: String, center: Option<(i32, i32)>) -> Self {
        Self { used_pattern: false, outcome: InvokeOutcome::NotInvoked, message, center }
    }

    pub fn unknown(message: String, center: Option<(i32, i32)>) -> Self {
        Self {
            used_pattern: false,
            outcome: InvokeOutcome::Unknown,
            message: format!("UNKNOWN (may have fired; verify before retrying): {message}"),
            center,
        }
    }

    /// For non-invoke actions, where success/failure is always known.
    pub fn from_used_pattern(used_pattern: bool, message: String, center: Option<(i32, i32)>) -> Self {
        if used_pattern {
            Self::invoked(message, center)
        } else {
            Self::not_invoked(message, center)
        }
    }
}

/// One activating pattern's place in an invoke chain: absent (never
/// dispatched) or refused (dispatched, returned an error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum PatternAttempt {
    Absent,
    Refused,
}

/// Whether a non-idempotent fallback (Toggle, LegacyIAccessible
/// DoDefaultAction) may run after earlier patterns in the chain.
/// A refused pattern was dispatched and errored: providers can fire
/// and then error, so a second non-idempotent activation double-acts
/// (toggle flips back, submit fires twice). Only a chain where every
/// prior pattern was absent may fall through. Idempotent SelectionItem
/// Select is exempt and stays allowed after a refused Invoke.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn non_idempotent_fallback_may_run(prior: &[PatternAttempt]) -> bool {
    prior.iter().all(|a| *a == PatternAttempt::Absent)
}

/// Hard cap on windows reported per snapshot / list call. Beyond this the
/// model only pays tokens for windows it will never target.
pub(crate) const MAX_OPEN_WINDOWS: usize = 24;

/// Hard ceiling on snapshot/query node budgets, applied at dispatch
/// (the one choke point every platform passes through). Callers ask
/// for 40..=240; an unbounded budget let a huge tree return ~2400
/// nodes (plus rescue scans past the budget), and every downstream
/// pass — dedup, prompt render, clone per coalesced waiter — paid
/// quadratically or linearly for nodes the model never sees. Zero
/// is clamped up: rescue paths treat 0 as "no budget" and exceed it.
pub(crate) const MAX_NODE_BUDGET: usize = 512;

pub(crate) fn clamp_node_budget(budget: usize) -> usize {
    budget.clamp(1, MAX_NODE_BUDGET)
}

/// Truncates `windows` to [`MAX_OPEN_WINDOWS`], always keeping the foreground
/// window (identified by `foreground_hwnd`, or the `is_foreground` flag) even
/// when it sits past the cap. Relative order is otherwise preserved.
pub(crate) fn cap_open_windows(mut windows: Vec<WindowInfo>, foreground_hwnd: Option<isize>) -> Vec<WindowInfo> {
    if windows.len() <= MAX_OPEN_WINDOWS {
        return windows;
    }
    let is_fg = |w: &WindowInfo| w.is_foreground || foreground_hwnd.is_some_and(|h| h != 0 && w.hwnd == h);
    if windows[..MAX_OPEN_WINDOWS].iter().any(&is_fg) {
        windows.truncate(MAX_OPEN_WINDOWS);
        return windows;
    }
    match windows.iter().position(&is_fg) {
        Some(pos) => {
            let fg = windows.remove(pos);
            windows.truncate(MAX_OPEN_WINDOWS - 1);
            windows.push(fg);
            windows
        }
        None => {
            windows.truncate(MAX_OPEN_WINDOWS);
            windows
        }
    }
}

/// Hard cap on browser tabs reported per snapshot / list call.
/// Tab enumeration itself is unbounded (a browser can hold
/// thousands of tabs with megabyte titles), and the list clones
/// through the cache, coalesced waiters and IPC while the prompt
/// shows 12. The selected tab is always kept, like the foreground
/// window in cap_open_windows; activation rescans live elements,
/// so a tab past the cap is still activatable by title query.
/// The prompt announces the shown-vs-held remainder ("+N more").
pub(crate) const MAX_BROWSER_TABS: usize = 256;

pub(crate) fn bound_browser_tabs(mut tabs: Vec<crate::types::BrowserTab>) -> Vec<crate::types::BrowserTab> {
    // Count first, strings second: capping titles of tabs that are
    // about to be dropped pays per-tab work on an unbounded list.
    if tabs.len() > MAX_BROWSER_TABS
        && !tabs[..MAX_BROWSER_TABS].iter().any(|t| t.is_selected)
    {
        if let Some(pos) = tabs.iter().position(|t| t.is_selected) {
            let selected = tabs.remove(pos);
            tabs.truncate(MAX_BROWSER_TABS - 1);
            tabs.push(selected);
        }
    }
    tabs.truncate(MAX_BROWSER_TABS);
    for tab in &mut tabs {
        if tab.title.chars().take(257).count() > 256 {
            tab.title = tab.title.chars().take(256).collect();
        }
        if tab.process_name.chars().take(65).count() > 64 {
            tab.process_name = tab.process_name.chars().take(64).collect();
        }
    }
    tabs
}

/// Observe-only snapshots do not bind their node ids, so those ids
/// must live outside the bound `e1..` namespace: otherwise invoking
/// an observe id silently acts on the previous bound snapshot's
/// element with the same id. Applied at dispatch, the one place
/// every platform's snapshot passes through.
pub(crate) fn mark_observe_only_ids(snap: &mut UiSnapshot) {
    for node in &mut snap.nodes {
        // An empty id is no identity; prefixing it would mint a fake
        // shared `obs_` id for every id-less control.
        if !node.id.is_empty() && !node.id.starts_with("obs_") {
            node.id.insert_str(0, "obs_");
        }
    }
}

/// Hard bound on retained element bindings. Query generations
/// (`q3_1`, `l4_2`, ...) accumulate between snapshots; without a
/// bound a long session retains every COM/AX element it ever
/// queried. Snapshot bindings (`e1..`, no generation) and the
/// current query generation are never evicted by this cap.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) const MAX_BOUND_ELEMENTS: usize = 4096;

/// Query generation of a bound id (`q12_3` -> 12, `qf7_0` -> 7).
/// Snapshot ids (`e1..`) and anything without a generation-numbered
/// prefix return `None` and are never eviction candidates. The
/// generation counter is shared across query kinds and only grows,
/// so the number is an exact age order.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn query_generation(id: &str) -> Option<u64> {
    let (prefix, _) = id.split_once('_')?;
    let digits = prefix.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) fn bind_element<V>(
    cache: &mut HashMap<String, (V, Rect)>,
    id: String,
    value: V,
    rect: Rect,
) {
    // Only a query bind can trigger eviction, and only strictly older
    // generations are evictable: the generation currently being
    // handed to the caller must never lose ids it just returned
    // (a single large query would otherwise evict its own earliest
    // results), and snapshot bindings are never evicted by this cap.
    // If older generations cannot bring the cache under the cap, it
    // exceeds the cap until the next snapshot/query — bounded by
    // what the caller asked to bind, never by dead ids.
    if cache.len() >= MAX_BOUND_ELEMENTS && !cache.contains_key(&id) {
        if let Some(generation) = query_generation(&id) {
            // Evict with headroom (down to 7/8 of the cap) so the
            // scan below is paid once per ~512 binds, not on every
            // bind at the cap; borrowed keys, only the evicted
            // strings are cloned.
            let target = MAX_BOUND_ELEMENTS - MAX_BOUND_ELEMENTS / 8;
            let needed = cache.len().saturating_sub(target);
            let mut evictable: Vec<((u64, u64), &String)> = cache
                .keys()
                .filter_map(|k| {
                    let key_gen = query_generation(k)?;
                    if key_gen >= generation {
                        return None;
                    }
                    let suffix = k
                        .rsplit('_')
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(u64::MAX);
                    Some(((key_gen, suffix), k))
                })
                .collect();
            let evict_count = needed.min(evictable.len());
            if evict_count > 0 {
                // Oldest generations first (generation, then suffix):
                // ordering by suffix alone evicted a recent query's
                // `q9_1` before an ancient `q1_500`.
                if evict_count < evictable.len() {
                    evictable.select_nth_unstable_by_key(evict_count - 1, |e| e.0);
                }
                let doomed: Vec<String> = evictable[..evict_count]
                    .iter()
                    .map(|(_, k)| (*k).clone())
                    .collect();
                for key in doomed {
                    cache.remove(&key);
                }
            }
        }
    }
    cache.insert(id, (value, rect));
}

/// PID -> process-name cache. Resolving a name opens the process and queries
/// its image path; window enumeration used to pay that for every window on
/// every snapshot. Entries expire so a recycled PID cannot keep a stale name
/// for long, and empty (unresolvable) names are never cached.
#[cfg(any(windows, test))]
pub(crate) struct ProcessNameCache {
    entries: HashMap<u32, (String, Instant)>,
    ttl: Duration,
}

#[cfg(any(windows, test))]
impl ProcessNameCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self { entries: HashMap::new(), ttl }
    }

    pub(crate) fn get(&mut self, pid: u32, now: Instant) -> Option<String> {
        match self.entries.get(&pid) {
            Some((name, at)) if now.duration_since(*at) < self.ttl => Some(name.clone()),
            Some(_) => {
                self.entries.remove(&pid);
                None
            }
            None => None,
        }
    }

    pub(crate) fn insert(&mut self, pid: u32, name: String, now: Instant) {
        if pid == 0 || name.is_empty() {
            return;
        }
        if self.entries.len() >= 512 {
            self.entries.retain(|_, (_, at)| now.duration_since(*at) < self.ttl);
            if self.entries.len() >= 512 {
                self.entries.clear();
            }
        }
        self.entries.insert(pid, (name, now));
    }
}

/// Browser-tab lists cached per window handle. Tab scans walk the browser
/// chrome subtree on every snapshot; the list only changes when tabs open,
/// close, or the active page navigates — the last of which changes the window
/// title, so a title change invalidates immediately. The short TTL bounds
/// staleness for background-tab changes that leave the title untouched.
pub(crate) struct BrowserTabsCache {
    entries: HashMap<isize, (String, Vec<BrowserTab>, Instant)>,
    ttl: Duration,
}

impl BrowserTabsCache {
    pub(crate) fn new() -> Self {
        Self { entries: HashMap::new(), ttl: Duration::from_millis(1500) }
    }

    pub(crate) fn get(&mut self, hwnd: isize, window_title: &str, now: Instant) -> Option<Vec<BrowserTab>> {
        match self.entries.get(&hwnd) {
            Some((title, tabs, at))
                if title == window_title && now.duration_since(*at) < self.ttl =>
            {
                Some(tabs.clone())
            }
            Some(_) => {
                self.entries.remove(&hwnd);
                None
            }
            None => None,
        }
    }

    pub(crate) fn insert(&mut self, hwnd: isize, window_title: String, tabs: Vec<BrowserTab>, now: Instant) {
        if hwnd == 0 {
            return;
        }
        if self.entries.len() >= 16 {
            self.entries.retain(|_, (_, _, at)| now.duration_since(*at) < self.ttl);
            if self.entries.len() >= 16 {
                self.entries.clear();
            }
        }
        self.entries.insert(hwnd, (window_title, tabs, now));
    }

    pub(crate) fn invalidate(&mut self, hwnd: isize) {
        self.entries.remove(&hwnd);
    }
}

/// Negative cache for expensive rescue scans that found nothing, keyed by
/// (window handle, window title): while an entry is fresh the scan is skipped
/// instead of re-walking the whole subtree on every snapshot. A title change
/// (navigation, new conversation) is a different key, so the rescue retries
/// immediately when the page actually changed.
#[cfg(any(windows, test))]
pub(crate) struct NegativeCache {
    entries: HashMap<(isize, String), Instant>,
    ttl: Duration,
}

#[cfg(any(windows, test))]
impl NegativeCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self { entries: HashMap::new(), ttl }
    }

    pub(crate) fn is_suppressed(&mut self, hwnd: isize, title: &str, now: Instant) -> bool {
        let key = (hwnd, title.to_string());
        match self.entries.get(&key) {
            Some(at) if now.duration_since(*at) < self.ttl => true,
            Some(_) => {
                self.entries.remove(&key);
                false
            }
            None => false,
        }
    }

    pub(crate) fn record_miss(&mut self, hwnd: isize, title: &str, now: Instant) {
        if self.entries.len() >= 64 {
            self.entries.retain(|_, at| now.duration_since(*at) < self.ttl);
            if self.entries.len() >= 64 {
                self.entries.clear();
            }
        }
        self.entries.insert((hwnd, title.to_string()), now);
    }

    pub(crate) fn clear(&mut self, hwnd: isize, title: &str) {
        self.entries.remove(&(hwnd, title.to_string()));
    }
}

enum UiaCommand {
    ReadTextRows {
        element_id: String,
        reply: oneshot::Sender<Result<Vec<String>>>,
    },
    QueryFocused {
        reply: oneshot::Sender<Result<Option<UiNode>>>,
    },
    QueryControls {
        hwnd: isize,
        roles: Vec<String>,
        name_hint: Option<String>,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<UiNode>>>,
    },
    QueryRegion {
        hwnd: isize,
        region: Rect,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<UiNode>>>,
    },
    ExpandSubtree {
        element_id: String,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<UiNode>>>,
    },
    SnapshotForeground {
        observe_only: bool,
        max_nodes: usize,
        goal: Option<String>,
        reply: oneshot::Sender<Result<UiSnapshot>>,
    },
    SnapshotWindow {
        hwnd: isize,
        max_nodes: usize,
        reply: oneshot::Sender<Result<UiSnapshot>>,
    },
    ListWindows {
        reply: oneshot::Sender<Result<Vec<WindowInfo>>>,
    },
    ListBrowserTabs {
        hwnd: isize,
        reply: oneshot::Sender<Result<Vec<BrowserTab>>>,
    },
    ActivateBrowserTab {
        hwnd: isize,
        queries: Vec<String>,
        reply: oneshot::Sender<Result<Option<BrowserTab>>>,
    },
    Invoke {
        element_id: String,
        reply: oneshot::Sender<Result<UiaActionResult>>,
    },
    SetValue {
        element_id: String,
        value: String,
        reply: oneshot::Sender<Result<UiaActionResult>>,
    },
    Toggle {
        element_id: String,
        reply: oneshot::Sender<Result<UiaActionResult>>,
    },
    Select {
        element_id: String,
        reply: oneshot::Sender<Result<UiaActionResult>>,
    },
    Expand {
        element_id: String,
        expand: bool,
        reply: oneshot::Sender<Result<UiaActionResult>>,
    },
    Focus {
        element_id: String,
        reply: oneshot::Sender<Result<UiaActionResult>>,
    },
    Scroll {
        element_id: String,
        direction: String,
        reply: oneshot::Sender<Result<UiaActionResult>>,
    },
    VerifyTarget {
        element_id: String,
        expected_role: String,
        expected_name: String,
        expected_rect: Rect,
        reply: oneshot::Sender<Result<TargetVerification>>,
    },
    ForegroundWindow {
        reply: oneshot::Sender<Result<WindowInfo>>,
    },
    ElementAtPoint {
        hwnd: isize,
        x: i32,
        y: i32,
        reply: oneshot::Sender<Result<Option<UiNode>>>,
    },
}

impl UiaCommand {
    /// True when the caller already gave up (reply timeout / dropped future):
    /// executing the command would only burn worker time nobody is waiting for,
    /// and a stale queued action must never fire late.
    fn reply_closed(&self) -> bool {
        match self {
            UiaCommand::ReadTextRows { reply, .. } => reply.is_closed(),
            UiaCommand::QueryFocused { reply } => reply.is_closed(),
            UiaCommand::QueryControls { reply, .. } => reply.is_closed(),
            UiaCommand::QueryRegion { reply, .. } => reply.is_closed(),
            UiaCommand::ExpandSubtree { reply, .. } => reply.is_closed(),
            UiaCommand::SnapshotForeground { reply, .. } => reply.is_closed(),
            UiaCommand::SnapshotWindow { reply, .. } => reply.is_closed(),
            UiaCommand::ListWindows { reply } => reply.is_closed(),
            UiaCommand::ListBrowserTabs { reply, .. } => reply.is_closed(),
            UiaCommand::ActivateBrowserTab { reply, .. } => reply.is_closed(),
            UiaCommand::Invoke { reply, .. } => reply.is_closed(),
            UiaCommand::SetValue { reply, .. } => reply.is_closed(),
            UiaCommand::Toggle { reply, .. } => reply.is_closed(),
            UiaCommand::Select { reply, .. } => reply.is_closed(),
            UiaCommand::Expand { reply, .. } => reply.is_closed(),
            UiaCommand::Focus { reply, .. } => reply.is_closed(),
            UiaCommand::Scroll { reply, .. } => reply.is_closed(),
            UiaCommand::VerifyTarget { reply, .. } => reply.is_closed(),
            UiaCommand::ForegroundWindow { reply } => reply.is_closed(),
            UiaCommand::ElementAtPoint { reply, .. } => reply.is_closed(),
        }
    }
}

/// One unit of worker execution after dead-command dropping and coalescing.
enum Planned {
    Single(UiaCommand),
    /// A run of consecutive foreground snapshots executed once. Parameters are
    /// the superset of the run (largest budget; bindings kept if any waiter
    /// needs them; latest goal wins) so no waiter gets less than it asked for,
    /// and every waiter receives the same capture.
    SnapshotGroup {
        /// True only when every waiter is observe-only, so the
        /// capture itself must not replace live bindings. Mixed
        /// groups capture bound; observe waiters still receive
        /// `obs_`-prefixed ids (marked per reply), never bound ids
        /// they could invoke against a later snapshot.
        observe_only: bool,
        max_nodes: usize,
        goal: Option<String>,
        replies: Vec<(bool, oneshot::Sender<Result<UiSnapshot>>)>,
    },
}

/// Drops commands whose caller already gave up, then coalesces each run of
/// consecutive `SnapshotForeground` commands into a single capture.
fn plan_batch(cmds: Vec<UiaCommand>) -> Vec<Planned> {
    let mut planned: Vec<Planned> = Vec::new();
    for cmd in cmds {
        if cmd.reply_closed() {
            continue;
        }
        match cmd {
            UiaCommand::SnapshotForeground { observe_only, max_nodes, goal, reply } => {
                // Coalesce only identical goals: admission is ranked
                // against the goal, so serving a waiter a capture
                // ranked for a different goal can drop exactly the
                // control it asked to find. (Latest-goal-wins did
                // that silently under rapid repeated snapshots.)
                let coalesce = matches!(
                    planned.last(),
                    Some(Planned::SnapshotGroup { goal: group_goal, .. }) if *group_goal == goal
                );
                if coalesce {
                    if let Some(Planned::SnapshotGroup {
                        observe_only: group_observe,
                        max_nodes: group_max,
                        replies,
                        ..
                    }) = planned.last_mut()
                    {
                        *group_observe = *group_observe && observe_only;
                        *group_max = (*group_max).max(max_nodes);
                        replies.push((observe_only, reply));
                    }
                } else {
                    planned.push(Planned::SnapshotGroup {
                        observe_only,
                        max_nodes,
                        goal,
                        replies: vec![(observe_only, reply)],
                    });
                }
            }
            other => planned.push(Planned::Single(other)),
        }
    }
    planned
}

/// Re-check liveness at dispatch time, not just plan time: a batch
/// executes sequentially, so a caller can time out while an earlier
/// command runs — its queued action (invoke/toggle/set-value) must
/// never fire late, after the caller already reported a timeout and
/// possibly retried. Snapshot groups drop dead waiters (saving the
/// per-waiter snapshot clone) and die only when no waiter remains.
/// Allocation-free: one `is_closed` poll per reply.
fn prune_dead(planned: Planned) -> Option<Planned> {
    match planned {
        Planned::Single(cmd) => (!cmd.reply_closed()).then_some(Planned::Single(cmd)),
        Planned::SnapshotGroup { max_nodes, goal, mut replies, .. } => {
            replies.retain(|(_, reply)| !reply.is_closed());
            // Recompute from the survivors: if the only bound waiter
            // died, the capture must become observe-only, or it
            // replaces live eN bindings nobody bound asked for.
            let observe_only = replies.iter().all(|(observe, _)| *observe);
            (!replies.is_empty()).then_some(Planned::SnapshotGroup {
                observe_only,
                max_nodes,
                goal,
                replies,
            })
        }
    }
}

/// Thread-safe handle to a dedicated accessibility worker (UI Automation or the macOS Accessibility API).
#[derive(Clone)]
pub struct UiaEngine {
    tx: mpsc::Sender<UiaCommand>,
}

fn dispatch(backend: &mut Backend, cmd: UiaCommand) {
    match cmd {
        UiaCommand::ReadTextRows { element_id, reply } => {
            let _ = reply.send(backend.read_text_rows(&element_id));
        }
        UiaCommand::QueryFocused { reply } => {
            let _ = reply.send(backend.query_focused());
        }
        UiaCommand::QueryControls { hwnd, roles, name_hint, limit, reply } => {
            let _ = reply.send(
                backend
                    .query_controls(hwnd, &roles, name_hint.as_deref(), clamp_node_budget(limit))
                    .map(dedup_colocated_nodes),
            );
        }
        UiaCommand::QueryRegion { hwnd, region, limit, reply } => {
            let _ = reply.send(
                backend.query_region(hwnd, region, clamp_node_budget(limit)).map(dedup_colocated_nodes),
            );
        }
        UiaCommand::ExpandSubtree { element_id, limit, reply } => {
            let _ = reply.send(
                backend.expand_subtree(&element_id, clamp_node_budget(limit)).map(dedup_colocated_nodes),
            );
        }
        // Foreground snapshots normally arrive via Planned::SnapshotGroup.
        UiaCommand::SnapshotForeground { observe_only, max_nodes, goal, reply } => {
            let _ = reply.send(
                backend.snapshot(None, clamp_node_budget(max_nodes), observe_only, goal.as_deref()).map(|mut snap| {
                    snap.open_windows = cap_open_windows(snap.open_windows, Some(snap.window.hwnd));
                    snap.browser_tabs = bound_browser_tabs(snap.browser_tabs);
                    snap.nodes = dedup_colocated_nodes(snap.nodes);
                    if observe_only {
                        mark_observe_only_ids(&mut snap);
                    }
                    snap
                }),
            );
        }
        UiaCommand::SnapshotWindow { hwnd, max_nodes, reply } => {
            let _ = reply.send(
                backend.snapshot(Some(hwnd), clamp_node_budget(max_nodes), false, None).map(|mut snap| {
                    snap.open_windows = cap_open_windows(snap.open_windows, Some(snap.window.hwnd));
                    snap.browser_tabs = bound_browser_tabs(snap.browser_tabs);
                    snap.nodes = dedup_colocated_nodes(snap.nodes);
                    snap
                }),
            );
        }
        UiaCommand::ListWindows { reply } => {
            let _ = reply.send(Ok(cap_open_windows(enumerate_visible_windows(), None)));
        }
        UiaCommand::ListBrowserTabs { hwnd, reply } => {
            let _ = reply.send(backend.list_browser_tabs(hwnd).map(bound_browser_tabs));
        }
        UiaCommand::ActivateBrowserTab { hwnd, queries, reply } => {
            let _ = reply.send(backend.activate_browser_tab(hwnd, &queries));
        }
        UiaCommand::Invoke { element_id, reply } => {
            let _ = reply.send(backend.invoke(&element_id));
        }
        UiaCommand::SetValue { element_id, value, reply } => {
            let _ = reply.send(backend.set_value(&element_id, &value));
        }
        UiaCommand::Toggle { element_id, reply } => {
            let _ = reply.send(backend.toggle(&element_id));
        }
        UiaCommand::Select { element_id, reply } => {
            let _ = reply.send(backend.select(&element_id));
        }
        UiaCommand::Expand { element_id, expand, reply } => {
            let _ = reply.send(backend.expand(&element_id, expand));
        }
        UiaCommand::Focus { element_id, reply } => {
            let _ = reply.send(backend.focus(&element_id));
        }
        UiaCommand::Scroll { element_id, direction, reply } => {
            let _ = reply.send(backend.scroll(&element_id, &direction));
        }
        UiaCommand::VerifyTarget {
            element_id,
            expected_role,
            expected_name,
            expected_rect,
            reply,
        } => {
            let _ = reply.send(backend.verify_target(
                &element_id,
                &expected_role,
                &expected_name,
                expected_rect,
            ));
        }
        UiaCommand::ForegroundWindow { reply } => {
            let _ = reply.send(backend.foreground_window_info());
        }
        UiaCommand::ElementAtPoint { hwnd, x, y, reply } => {
            let _ = reply.send(backend.element_at_point(hwnd, x, y).map(strip_probe_id));
        }
    }
}

/// A point probe is evidence, not a binding: it must never mint an
/// invocable id or replace a snapshot/query registration, whatever
/// a backend handed back. Stripping at this single dispatch choke
/// point keeps that true for every platform.
fn strip_probe_id(node: Option<UiNode>) -> Option<UiNode> {
    node.map(|mut node| {
        node.id.clear();
        node
    })
}

impl UiaEngine {
    pub fn start() -> Result<Self> {
        let (tx, rx) = mpsc::channel::<UiaCommand>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

        std::thread::Builder::new()
            .name("buadive-uia-worker".into())
            .spawn(move || {
                let mut backend = match Backend::new() {
                    Ok(backend) => {
                        let _ = ready_tx.send(Ok(()));
                        backend
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                while let Ok(first) = rx.recv() {
                    // Drain everything already queued so dead commands (caller
                    // timed out while waiting behind a slow capture) are dropped
                    // instead of executed, and consecutive foreground snapshots
                    // coalesce into one capture.
                    let mut batch = vec![first];
                    while batch.len() < 128 {
                        match rx.try_recv() {
                            Ok(cmd) => batch.push(cmd),
                            Err(_) => break,
                        }
                    }
                    for planned in plan_batch(batch) {
                        // Liveness was checked at plan time; re-check
                        // now, after earlier commands in this batch
                        // ran: a caller that timed out in between
                        // must not have its action fire late.
                        let Some(planned) = prune_dead(planned) else { continue };
                        match planned {
                            Planned::Single(cmd) => dispatch(&mut backend, cmd),
                            Planned::SnapshotGroup { observe_only, max_nodes, goal, replies } => {
                                let result = backend
                                    .snapshot(
                                        None,
                                        clamp_node_budget(max_nodes),
                                        observe_only,
                                        goal.as_deref(),
                                    )
                                    .map(|mut snap| {
                                        snap.open_windows =
                                            cap_open_windows(snap.open_windows, Some(snap.window.hwnd));
                                        snap.browser_tabs = bound_browser_tabs(snap.browser_tabs);
                                        snap.nodes = dedup_colocated_nodes(snap.nodes);
                                        snap
                                    });
                                match result {
                                    Ok(snap) => {
                                        for (observe, reply) in replies {
                                            // Per-reply marking: in a
                                            // mixed group the observe
                                            // waiter must not receive
                                            // bound `eN` ids.
                                            let mut snap = snap.clone();
                                            if observe {
                                                mark_observe_only_ids(&mut snap);
                                            }
                                            let _ = reply.send(Ok(snap));
                                        }
                                    }
                                    Err(e) => {
                                        let message = format!("{e:#}");
                                        for (_, reply) in replies {
                                            let _ = reply.send(Err(anyhow!(message.clone())));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            })?;

        ready_rx
            .recv()
            .map_err(|_| anyhow!("UIA worker failed during startup"))??;

        Ok(Self { tx })
    }

    async fn await_reply<T>(
        rx: oneshot::Receiver<Result<T>>,
        op: &str,
        limit: Duration,
    ) -> Result<T> {
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("UIA {op} cancelled")),
            Err(_) => Err(anyhow!("UIA {op} timed out after {}ms", limit.as_millis())),
        }
    }

    /// For queued actions whose timeout must fail closed as an error
    /// (set_value: a fallback retype would duplicate text that may
    /// already have landed; focus/tab activation likewise), but whose
    /// error must still say the outcome is unknown — a plain "timed
    /// out" reads as "did not happen" and invites a blind retry.
    async fn await_reply_strict<T>(
        rx: oneshot::Receiver<Result<T>>,
        op: &str,
        limit: Duration,
    ) -> Result<T> {
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!(
                "UNKNOWN (may have fired; verify before retrying): UIA {op} reply lost"
            )),
            Err(_) => Err(anyhow!(
                "UNKNOWN (may have fired; verify before retrying): UIA {op} timed out after {}ms",
                limit.as_millis()
            )),
        }
    }

    /// Await an *activating* pattern call (invoke/toggle/select/expand).
    /// Once the command is queued, a reply timeout or a dead worker does
    /// not prove the pattern never fired — it may be executing behind a
    /// slow capture or have opened a modal. That is `Unknown`, never a
    /// plain error: callers treat plain errors as "safe to fall back to a
    /// hardware click", which would double-act (toggle twice, select
    /// then click through). Only a send failure (never queued) is an Err,
    /// and that is handled before this is called.
    async fn await_action_reply(
        rx: oneshot::Receiver<Result<UiaActionResult>>,
        op: &str,
        element_id: &str,
    ) -> Result<UiaActionResult> {
        Self::await_action_reply_within(rx, op, element_id, Duration::from_millis(2500)).await
    }

    async fn await_action_reply_within(
        rx: oneshot::Receiver<Result<UiaActionResult>>,
        op: &str,
        element_id: &str,
        limit: Duration,
    ) -> Result<UiaActionResult> {
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Ok(UiaActionResult::unknown(
                format!("{op} reply lost for {element_id} (worker died mid-call)"),
                None,
            )),
            Err(_) => Ok(UiaActionResult::unknown(
                format!("{op} reply timed out for {element_id}"),
                None,
            )),
        }
    }

    /// Read short text rows including scrolled history without exposing offscreen click targets.
    pub async fn read_text_rows(&self, element_id: String) -> Result<Vec<String>> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(UiaCommand::ReadTextRows { element_id, reply })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "read_text_rows", Duration::from_millis(2500)).await
    }

    /// Instant O(1) query for the currently keyboard-focused control across Windows.
    pub async fn query_focused(&self) -> Result<Option<UiNode>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::QueryFocused { reply })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "query_focused", Duration::from_millis(1200)).await
    }

    /// Targeted native C++ UIA role query (e.g. `["edit", "combo", "btn"]` + optional name hint).
    /// Finds message composers, dialogs, and primary buttons even when a huge list sidebar
    /// exceeds the default snapshot budget.
    pub async fn query_controls(
        &self,
        hwnd: isize,
        roles: Vec<String>,
        name_hint: Option<String>,
        limit: usize,
    ) -> Result<Vec<UiNode>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::QueryControls {
                hwnd,
                roles,
                name_hint,
                limit,
                reply,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "query_controls", Duration::from_millis(2500)).await
    }

    /// Spatial UIA query returning visible controls intersecting `region`, sorted smallest-area
    /// first so Dive Lens resolves the exact button/control under a user's circle or point.
    pub async fn query_region(
        &self,
        hwnd: isize,
        region: Rect,
        limit: usize,
    ) -> Result<Vec<UiNode>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::QueryRegion {
                hwnd,
                region,
                limit,
                reply,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "query_region", Duration::from_millis(2500)).await
    }

    /// Expands direct/descendant controls under an ambiguous element before falling back to a screenshot.
    pub async fn expand_subtree(&self, element_id: &str, limit: usize) -> Result<Vec<UiNode>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::ExpandSubtree {
                element_id: element_id.to_string(),
                limit,
                reply,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "expand_subtree", Duration::from_millis(2000)).await
    }

    pub async fn snapshot_foreground(&self, max_nodes: usize) -> Result<UiSnapshot> {
        self.capture_foreground(max_nodes, false, None).await
    }

    /// Foreground snapshot whose node admission is ranked against `goal`:
    /// goal-matching controls are admitted ahead of navigation chrome, and
    /// navigation nodes are capped so sidebars cannot crowd them out.
    pub async fn snapshot_foreground_with_goal(
        &self,
        max_nodes: usize,
        goal: &str,
    ) -> Result<UiSnapshot> {
        self.capture_foreground(max_nodes, false, Some(goal.to_string())).await
    }

    /// Read-only foreground snapshot for background observation rings (never overwrites live `eN` element bindings).
    pub async fn observe_foreground(&self, max_nodes: usize) -> Result<UiSnapshot> {
        self.capture_foreground(max_nodes, true, None).await
    }

    // Watcher snapshots must never replace the agent's ID -> element bindings.
    pub(crate) async fn capture_foreground(
        &self,
        max_nodes: usize,
        observe_only: bool,
        goal: Option<String>,
    ) -> Result<UiSnapshot> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::SnapshotForeground {
                observe_only,
                max_nodes,
                goal,
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "snapshot_foreground", Duration::from_millis(4500)).await
    }

    pub async fn snapshot_window(&self, hwnd: isize, max_nodes: usize) -> Result<UiSnapshot> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::SnapshotWindow {
                hwnd,
                max_nodes,
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "snapshot_window", Duration::from_millis(4500)).await
    }

    pub async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::ListWindows { reply: tx })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "list_windows", Duration::from_millis(3000)).await
    }

    pub async fn list_browser_tabs(&self, hwnd: isize) -> Result<Vec<BrowserTab>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::ListBrowserTabs { hwnd, reply: tx })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "list_browser_tabs", Duration::from_millis(2500)).await
    }

    pub async fn activate_browser_tab(
        &self,
        hwnd: isize,
        queries: Vec<String>,
    ) -> Result<Option<BrowserTab>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::ActivateBrowserTab {
                hwnd,
                queries,
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply_strict(rx, "activate_browser_tab", Duration::from_millis(2500)).await
    }

    pub async fn invoke(&self, element_id: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Invoke {
                element_id: element_id.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_action_reply(rx, "invoke", element_id).await
    }

    pub async fn set_value(&self, element_id: &str, value: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::SetValue {
                element_id: element_id.to_string(),
                value: value.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply_strict(rx, "set_value", Duration::from_millis(2500)).await
    }

    pub async fn toggle(&self, element_id: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Toggle {
                element_id: element_id.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_action_reply(rx, "toggle", element_id).await
    }

    pub async fn select(&self, element_id: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Select {
                element_id: element_id.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_action_reply(rx, "select", element_id).await
    }

    pub async fn expand(&self, element_id: &str, expand: bool) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Expand {
                element_id: element_id.to_string(),
                expand,
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_action_reply(rx, "expand", element_id).await
    }

    pub async fn focus(&self, element_id: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Focus {
                element_id: element_id.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply_strict(rx, "focus", Duration::from_millis(2500)).await
    }

    pub async fn scroll(&self, element_id: &str, direction: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Scroll {
                element_id: element_id.to_string(),
                direction: direction.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        // Scroll is activating: a timeout may mean it already moved,
        // so it is Unknown, never a plain error a wheel fallback
        // would double-scroll from.
        Self::await_action_reply(rx, "scroll", &element_id).await
    }

    /// Re-reads the live accessibility properties of `element_id` immediately before clicking so
    /// moving lists, role swaps, or morphed destructive labels abort with `StaleTarget`.
    pub async fn verify_target(
        &self,
        element_id: &str,
        expected_role: &str,
        expected_name: &str,
        expected_rect: Rect,
    ) -> Result<TargetVerification> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::VerifyTarget {
                element_id: element_id.to_string(),
                expected_role: expected_role.to_string(),
                expected_name: expected_name.to_string(),
                expected_rect,
                reply,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "verify_target", Duration::from_millis(1200)).await
    }

    /// Live element under a screen point (`ElementFromPoint` on
    /// Windows, `AXUIElementCopyElementAtPosition` on macOS, an
    /// AT-SPI point query on Linux), for UIA-first grounding
    /// validation immediately before a hardware/touch dispatch.
    /// `hwnd` scopes the Linux query (`0` = foreground); Windows and
    /// macOS answer topmost-at-point system-wide, which is what
    /// catches an overlay from another window. `Ok(None)` means the
    /// platform could not name an element there (canvas, sparse
    /// tree, no accessibility) — no evidence, not a refusal. The
    /// returned node carries no id: a probe never binds.
    pub async fn element_at_point(
        &self,
        hwnd: isize,
        x: i32,
        y: i32,
    ) -> Result<Option<UiNode>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::ElementAtPoint { hwnd, x, y, reply })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "element_at_point", Duration::from_millis(1200)).await
    }

    /// Lightweight `<1ms` foreground window identity check (for privacy exclusions & focus guards).
    pub async fn foreground_window_info(&self) -> Result<WindowInfo> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::ForegroundWindow { reply })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "foreground_window_info", Duration::from_millis(1000)).await
    }
}

/// Goal keywords worth matching node names against (stopwords and short
/// fragments removed, lowercased, deduplicated).
pub(crate) fn goal_keywords(goal: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "open", "click", "press",
        "please", "can", "you", "then", "than", "them", "they", "what", "when", "where", "which",
        "will", "would", "there", "their", "about", "after", "before", "button", "page", "window",
        "screen", "find", "show", "look", "check", "tell", "give", "make", "take", "just", "also",
    ];
    // Capped: admission scans every keyword against every
    // candidate name, so an unbounded goal (a pasted paragraph)
    // made snapshot admission quadratic in goal length. The first
    // 32 distinct keywords carry the intent; later ones only
    // diluted the all-keywords bonus.
    let mut words: Vec<String> = Vec::new();
    for raw in goal.split(|c: char| !c.is_alphanumeric()) {
        if words.len() >= 32 {
            break;
        }
        let word = raw.to_ascii_lowercase();
        if word.len() >= 3 && !STOPWORDS.contains(&word.as_str()) && !words.contains(&word) {
            words.push(word);
        }
    }
    words
}

/// Admission score for a candidate node. Higher is admitted earlier / kept
/// under tighter caps. Focused, composer, primary-action and document nodes
/// form the top tier; goal-name matches rank just below them; navigation
/// chrome (links/tabs/menus) ranks low so it is the first thing capped.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn admission_score(node: &UiNode, keywords: &[String]) -> i32 {
    admission_score_with(
        node,
        keywords,
        is_document_or_download_node(node),
        node.role == "btn" && is_primary_action_name(&node.name),
    )
}

/// `admission_score` with the document/primary facts supplied by a
/// caller that already computed them, so the per-candidate filter
/// does not re-derive them (each derivation used to allocate
/// lowercased copies of the name/value).
fn admission_score_with(node: &UiNode, keywords: &[String], is_doc_or_dl: bool, is_primary: bool) -> i32 {
    let mut score: i32 = match node.role.as_str() {
        "edit" | "combo" | "doc" => 60,
        "btn" => 40,
        "chk" | "rad" | "slider" => 30,
        "item" => 20,
        "link" | "tab" | "menu" => 10,
        "text" | "img" => 0,
        _ => 5,
    };
    if node.has_focus {
        score += 100;
    }
    if is_doc_or_dl {
        score += 50;
    }
    if is_primary {
        score += 40;
    }
    if !keywords.is_empty() && !node.name.is_empty() {
        // Keywords are ASCII-lowercased by `goal_keywords`, so a
        // case-insensitive byte search matches the old
        // lowercase-then-contains exactly, without the allocation.
        let hits = keywords
            .iter()
            .filter(|kw| contains_ascii_ci(&node.name, kw))
            .count() as i32;
        if hits > 0 {
            // A name matching every goal keyword outranks generic controls.
            score += 45 + 15 * hits.min(4);
            if hits as usize == keywords.len() {
                score += 25;
            }
        }
    }
    score
}

/// Score at/above which a node counts as goal-relevant and bypasses the
/// general and navigation caps (it still counts against the hard budget).
const GOAL_MATCH_SCORE: i32 = 85;

fn is_nav_role(role: &str) -> bool {
    matches!(role, "link" | "tab" | "menu")
}

/// Ranks already-collected candidates by admission score and truncates to
/// `max_nodes`, capping navigation nodes so a link/tab/menu flood cannot
/// evict goal-relevant or composer controls. Stable for equal scores.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn rank_admission(nodes: Vec<UiNode>, max_nodes: usize, goal: Option<&str>) -> Vec<UiNode> {
    let keywords = goal.map(goal_keywords).unwrap_or_default();
    let nav_cap = nav_cap_for(max_nodes);
    let mut scored: Vec<(i32, UiNode)> =
        nodes.into_iter().map(|n| (admission_score(&n, &keywords), n)).collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out: Vec<UiNode> = Vec::new();
    let mut deferred_nav: Vec<UiNode> = Vec::new();
    let mut nav_count = 0usize;
    for (score, node) in scored {
        if is_nav_role(&node.role)
            && !node.has_focus
            && score < GOAL_MATCH_SCORE
            && !is_document_or_download_node(&node)
        {
            if nav_count >= nav_cap {
                deferred_nav.push(node);
                continue;
            }
            nav_count += 1;
        }
        out.push(node);
    }
    // The nav cap reserves room for content; if nothing else claimed the
    // budget, backfill with the deferred nav nodes instead of wasting slots.
    out.extend(deferred_nav);
    out.truncate(max_nodes);
    out
}

fn nav_cap_for(max_nodes: usize) -> usize {
    (max_nodes / 3).clamp(12, 40)
}

/// Shares the node budget fairly, so long sidebars never crowd out the controls that matter.
/// Live on Windows/macOS (streaming admission during the walk);
/// Linux collects then ranks (`rank_admission`), so the filter is
/// compiled out there instead of warning as dead code.
#[cfg(any(windows, target_os = "macos", test))]
struct NodeFilter {
    max_list_items: usize,
    general_cap: usize,
    control_cap: usize,
    nav_cap: usize,
    nav_count: usize,
    keywords: Vec<String>,
    item_count: usize,
    repeated_btn_names: HashMap<String, usize>,
    /// Centre -> (name, count) pairs seen there. Keyed by centre so
    /// lookup borrows the name instead of cloning it into a tuple
    /// key on every candidate; names stacked at one centre are few.
    repeated_text_names: HashMap<(i32, i32), Vec<(String, usize)>>,
}

#[cfg(any(windows, target_os = "macos", test))]
impl NodeFilter {
    #[allow(dead_code)]
    fn new(max_nodes: usize) -> Self {
        Self::with_goal(max_nodes, None)
    }

    fn with_goal(max_nodes: usize, goal: Option<&str>) -> Self {
        let reserve_for_compose = (max_nodes / 6).clamp(10, 16);
        let reserve_for_controls = (max_nodes / 5).min(20);
        Self {
            max_list_items: (max_nodes / 4).max(16),
            general_cap: max_nodes.saturating_sub(reserve_for_controls + reserve_for_compose),
            control_cap: max_nodes.saturating_sub(reserve_for_compose),
            nav_cap: nav_cap_for(max_nodes),
            nav_count: 0,
            keywords: goal.map(goal_keywords).unwrap_or_default(),
            item_count: 0,
            repeated_btn_names: HashMap::new(),
            repeated_text_names: HashMap::new(),
        }
    }

    fn admit(&mut self, node: &UiNode, nodes: &[UiNode]) -> bool {
        // Derived once per candidate: this runs for every scanned
        // element (up to 2400), and each derivation used to allocate
        // lowercased name/value copies — admission_score re-derived
        // both, and the repeat cap re-derived primary a third time.
        let is_doc_or_dl = is_document_or_download_node(node);
        let is_primary = node.role == "btn" && is_primary_action_name(&node.name);
        let goal_match = !self.keywords.is_empty()
            && admission_score_with(node, &self.keywords, is_doc_or_dl, is_primary)
                >= GOAL_MATCH_SCORE;
        let is_compose_or_primary = node.has_focus
            || is_doc_or_dl
            || goal_match
            || matches!(node.role.as_str(), "edit" | "combo" | "doc")
            || is_primary;
        let is_high_priority = is_compose_or_primary
            || matches!(
                node.role.as_str(),
                "btn" | "link" | "tab" | "menu" | "chk" | "rad" | "slider"
            );

        // Reserve the final slots for focused/compose/download/primary controls so browser
        // chrome NEVER crowds out downloadable document links, Download buttons, or composers!
        if nodes.len() >= self.control_cap && !is_compose_or_primary {
            return false;
        }
        if nodes.len() >= self.general_cap && !is_high_priority {
            return false;
        }

        // Cap navigation chrome (sidebar links, tab strips, menus) so a nav
        // flood cannot consume the budget ahead of page content and controls.
        // Focused, document/download and goal-matching nav nodes are exempt.
        // The counter commits only on admission (below): a rejected
        // co-located twin must not burn the cap for real links after it.
        let counts_as_nav =
            is_nav_role(&node.role) && !node.has_focus && !is_doc_or_dl && !goal_match;
        if counts_as_nav && self.nav_count >= self.nav_cap {
            return false;
        }

        // Drop completely unnamed non-focused chrome buttons (e.g. YouTube `btn ""`) unless
        // they carry an automation_id, value, or help text: an icon
        // whose only label is its tooltip ("Close") is exactly the
        // control the planner needs to tell from its neighbours.
        if node.role == "btn"
            && !node.has_focus
            && node.name.is_empty()
            && node.automation_id.is_empty()
            && node.value.is_none()
            && node.help.as_deref().is_none_or(|h| h.trim().is_empty())
        {
            return false;
        }

        // Deduplicate co-located duplicate web links/buttons/tabs at the exact same pixel
        // (e.g. YouTube renders every sidebar link twice at the identical `(x, y)`!).
        if matches!(node.role.as_str(), "link" | "btn" | "tab" | "menu")
            && !node.has_focus
            && !node.name.is_empty()
        {
            let (cx, cy) = node.rect.center();
            let name = node.name.trim();
            // Scan every admitted node, not just the last few: Chromium
            // twins are often separated by a whole subtree, and a
            // whitespace/case twin is still the same click point.
            // Distance first: it rejects nearly every pair, so the
            // string compares only run for genuine neighbours. This
            // scan is candidates x admitted (2400 x up to 240).
            let is_colocated_dup = nodes.iter().any(|prev| {
                let (px, py) = prev.rect.center();
                (px as i64 - cx as i64).abs() <= 8
                    && (py as i64 - cy as i64).abs() <= 8
                    && prev.role == node.role
                    && prev.name.trim().eq_ignore_ascii_case(name)
            });
            if is_colocated_dup {
                return false;
            }
        }

        // Cap repetitive identical chrome noise buttons ("Snooze thread" x 7, "Action menu" x 8),
        // while NEVER truncating legitimate multi-row Download / Save / Export / Open buttons!
        // Close/cancel-class buttons get the same headroom: a tab
        // strip exposes one "Close" per tab plus the window X, and
        // capping at 2 silently dropped the window X from the
        // snapshot — the duplicate-close confusion itself.
        if node.role == "btn" && !node.has_focus && !node.name.is_empty() {
            let close_class = ["close", "cancel", "dismiss"]
                .iter()
                .any(|w| contains_word_ci(node.name.trim(), w));
            let max_repeat = if is_primary || is_doc_or_dl || close_class { 12 } else { 2 };
            // Borrowed lookup first: `entry(name.clone())` allocated
            // a String for every button candidate, hit or miss.
            if !self.repeated_btn_names.contains_key(&node.name) {
                self.repeated_btn_names.insert(node.name.clone(), 0);
            }
            let count = self.repeated_btn_names.get_mut(&node.name).unwrap();
            if *count >= max_repeat {
                return false;
            }
            *count += 1;
        }

        // Cap repetitive list/grid `item` rows so sidebars leave room for the active conversation/page
        if node.role == "item" && !node.has_focus {
            if node.name.is_empty() || self.item_count >= self.max_list_items {
                return false;
            }
            // Deduplicate WhatsApp/Web stacked duplicate items sharing the same name within 28px
            let (cx, cy) = node.rect.center();
            let is_dup_item = nodes.iter().rev().take(6).any(|prev| {
                let (px, py) = prev.center();
                prev.role == "item"
                    && (prev.name == node.name || prev.name.starts_with(&node.name))
                    && (cx as i64 - px as i64).abs() < 80
                    && (cy as i64 - py as i64).abs() < 32
            });
            if is_dup_item {
                return false;
            }
            self.item_count += 1;
        }

        // Cap repetitive identical static `text` nodes (e.g. Chess.com's 45 stacked SVG
        // "1.00" nodes at the same coordinate) so they never starve the UIA node budget!
        if node.role == "text" && !node.name.is_empty() && !node.has_focus {
            if let Some(prev) = nodes.last() {
                if prev.is_interactive() && prev.name == node.name {
                    return false;
                }
            }
            let at_centre = self.repeated_text_names.entry(node.rect.center()).or_default();
            let count = match at_centre.iter_mut().find(|(n, _)| n == &node.name) {
                Some((_, count)) => count,
                None => {
                    at_centre.push((node.name.clone(), 0));
                    &mut at_centre.last_mut().unwrap().1
                }
            };
            if *count >= 2 {
                return false;
            }
            *count += 1;
        }
        if counts_as_nav {
            self.nav_count += 1;
        }
        true
    }
}

/// Prunes unnamed wrappers that would only cost the model tokens.
#[cfg(any(windows, target_os = "macos"))]
fn is_worth_showing(node: &UiNode) -> bool {
    let UiNode { name, value, actions, has_focus, rect, automation_id, .. } = node;
    let (role, has_focus) = (node.role.as_str(), *has_focus);
    // Aggressively prune noisy React/Chromium wrapper divs (`group "" [inv]`, `pane ""`, etc.)
    // that have no human-readable name/value — even if they advertise InvokePattern!
    let is_container = matches!(role, "pane" | "group" | "win" | "toolbar" | "custom");
    if is_container && name.is_empty() && value.is_none() && !has_focus {
        return false;
    }
    if is_container && actions.is_empty() && value.is_none() && !has_focus && name.len() < 4 {
        return false;
    }
    // An unnamed link whose tooltip names it is identifiable; only
    // the truly anonymous ones are noise.
    if role == "link"
        && name.is_empty()
        && !has_focus
        && node.help.as_deref().is_none_or(|h| h.trim().is_empty())
    {
        return false;
    }
    if role == "text" && name.is_empty() && value.is_none() {
        return false;
    }
    // Keep large unnamed canvas/board `img` containers (e.g. Chess.com 8x8 board `arrows` SVG)
    // so dynamic grid/canvas calculators can read their exact screen bounding box!
    if role == "img"
        && name.is_empty()
        && actions.is_empty()
        && (rect.width() < 260 || rect.height() < 260)
    {
        return false;
    }
    if name.is_empty() && automation_id.is_empty() && value.is_none() && actions.is_empty() {
        return false;
    }
    true
}

fn is_primary_action_name(name: &str) -> bool {
    // Case-insensitive search on the borrowed name: this runs per
    // scanned candidate and must not allocate a lowercased copy.
    let name = name.trim();
    if name.is_empty() {
        return false;
    }
    [
        "send", "submit", "post", "reply", "comment", "compose", "search", "message", "save",
        "apply", "confirm", "continue", "play", "pause", "like", "share", "new ",
        "download", "export", "open", "view", "attachment", "file",
    ]
    .iter()
    .any(|kw| contains_ascii_ci(name, kw))
}

/// Identifies visible links, buttons, or list items representing downloadable files or documents
/// so heavy browser chrome never crowds them out of the accessibility snapshot.
pub(crate) fn is_document_or_download_node(node: &UiNode) -> bool {
    if !matches!(node.role.as_str(), "link" | "btn" | "item" | "menu") {
        return false;
    }
    // Borrowed, allocation-free (per scanned candidate; see
    // `is_primary_action_name`).
    let name = node.name.trim();
    let value = node.value.as_deref().unwrap_or("").trim();
    if name.is_empty() && value.is_empty() {
        return false;
    }
    const EXTS: &[&str] = &[
        ".pdf", ".docx", ".doc", ".xlsx", ".xls", ".pptx", ".ppt", ".csv", ".zip", ".tar", ".gz",
        ".7z", ".rar", ".txt", ".rtf", ".odt", ".epub",
    ];
    if EXTS
        .iter()
        .any(|ext| contains_ascii_ci(name, ext) || contains_ascii_ci(value, ext))
    {
        return true;
    }
    const DOC_KEYWORDS: &[&str] = &[
        "download", "export", "attachment", "document", "report", "invoice", "syllabus", "slides",
        "worksheet", "handbook", "manual", "paper", "chapter",
    ];
    DOC_KEYWORDS.iter().any(|kw| contains_ascii_ci(name, kw))
}

#[cfg(any(windows, target_os = "macos"))]
fn rect_intersects_viewport(rect: &Rect, win: &Rect) -> bool {
    if win.is_empty() {
        return true;
    }
    let margin = 24;
    rect.right as i64 >= win.left as i64 - margin
        && rect.left as i64 <= win.right as i64 + margin
        && rect.bottom as i64 >= win.top as i64 - margin
        && rect.top as i64 <= win.bottom as i64 + margin
}

/// Returns true for OpenGL/Vulkan/DirectX 3D viewport apps that do not expose a UIA tree
/// and would otherwise block `FindAllBuildCache` for seconds during rendering.
pub fn is_zero_uia_gpu_process(process_name: &str) -> bool {
    let p = process_name.trim().to_ascii_lowercase();
    let names = if cfg!(windows) {
        ["blender.exe", "unity.exe", "godot", "unrealeditor"]
    } else {
        ["blender", "unity", "godot", "unrealeditor"]
    };
    names
        .iter()
        .any(|k| p.contains(k))
}

/// Returns true for desktop web browsers whose open tabs can be enumerated and switched via UIA.
pub fn is_browser_process(process_name: &str) -> bool {
    let p = process_name.trim().to_ascii_lowercase();
    if p.is_empty() || p.contains("webview") {
        return false;
    }
    if cfg!(target_os = "macos") {
        // Names are whole app names here, so match exactly: "Obsidian" contains "dia".
        return [
            "dia", "google chrome", "google chrome canary", "chromium", "microsoft edge", "arc",
            "brave browser", "firefox", "opera", "vivaldi", "zen", "safari", "orion",
        ]
        .contains(&p.as_str());
    }
    if cfg!(target_os = "linux") {
        return matches!(p.trim_end_matches(".exe"),
            "dia" | "chrome" | "google chrome" | "google-chrome" | "google-chrome-stable"
            | "com.google.chrome" | "chromium" | "chromium-browser" | "org.chromium.chromium"
            | "msedge" | "microsoft-edge" | "microsoft-edge-stable" | "arc"
            | "brave" | "brave-browser" | "brave-browser-stable" | "com.brave.browser"
            | "firefox" | "firefox-bin" | "firefox-esr" | "org.mozilla.firefox"
            | "opera" | "vivaldi" | "vivaldi-bin" | "vivaldi-stable"
            | "zen" | "zen-bin" | "zen-browser" | "app.zen_browser.zen");
    }
    ["dia", "chrome", "msedge", "arc", "brave", "firefox", "opera", "vivaldi", "zen"]
        .iter()
        .any(|k| p.contains(k))
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn desktop_browser_executable_and_app_ids() {
    for name in ["chromium-browser", "org.chromium.Chromium", "Zen", "app.zen_browser.zen", "google-chrome"] {
        assert!(is_browser_process(name), "{name}");
    }
    for name in ["Obsidian", "Archive Manager", "Chromium WebView", "frozen"] {
        assert!(!is_browser_process(name), "{name}");
    }
}

pub fn score_browser_tab_match(tab_title: &str, queries: &[String]) -> usize {
    let title_low = tab_title.trim().to_ascii_lowercase();
    if title_low.is_empty() {
        return 0;
    }
    let mut best = 0usize;
    for raw_q in queries {
        let q = raw_q.trim().to_ascii_lowercase();
        if q.len() < 2 {
            continue;
        }
        let score = if title_low == q {
            100
        } else if title_low.starts_with(&q) || title_low.ends_with(&q) {
            88
        } else if title_low.contains(&q) {
            74
        } else {
            let words: Vec<&str> = q
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| w.len() >= 2)
                .collect();
            if !words.is_empty() && words.iter().all(|w| title_low.contains(w)) {
                60
            } else {
                0
            }
        };
        if score > best {
            best = score;
        }
    }
    best
}

pub fn is_self_process(process_name: &str) -> bool {
    matches!(process_name.trim().to_ascii_lowercase().as_str(), "buadive.exe" | "buadive" | "bua dive")
}

/// Returns true for any window belonging to BUA Dive itself (`buadive.exe`, companion window,
/// Dynamic Notch, ghost cursor, or annotation overlay) so the agent NEVER targets or focuses itself.
pub fn is_self_window(info: &WindowInfo) -> bool {
    if is_self_process(&info.process_name) {
        return true;
    }
    let title_low = info.title.trim().to_ascii_lowercase();
    matches!(
        title_low.as_str(),
        "bua dive"
            | "bua dive answer"
            | "bua dive — confirm"
            | "bua dive - confirm"
            | "buadive"
            | "buadive cursor"
            | "buadive dynamic notch"
            | "buadive annotations"
            | "buadive screen annotations"
            | "buadive dive lens"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_links_and_multiple_download_buttons_are_never_dropped_by_budget_rules() {
        let make_node = |role: &str, name: &str, val: Option<&str>| UiNode {
            id: "e1".into(),
            role: role.into(),
            name: name.into(),
            value: val.map(|s| s.to_string()),
            is_enabled: true,
            ..Default::default()
        };

        assert!(is_primary_action_name("Download"));
        assert!(is_primary_action_name("Download PDF"));
        assert!(is_primary_action_name("Export as DOCX"));
        assert!(is_document_or_download_node(&make_node(
            "link",
            "Q4 Financial Report.pdf",
            Some("https://example.com/files/q4-report.pdf"),
        )));
        assert!(is_document_or_download_node(&make_node(
            "link",
            "Lecture 3 Notes",
            Some("https://portal.edu/dl/lecture3.docx"),
        )));
        assert!(is_document_or_download_node(&make_node("btn", "Download", None)));
        assert!(!is_document_or_download_node(&make_node("btn", "Snooze thread", None)));
    }

    #[test]
    fn node_filter_preserves_tabs_and_menus_past_general_cap() {
        let mut filter = NodeFilter::new(90);
        let mut nodes: Vec<UiNode> = (0..58)
            .map(|i| UiNode {
                id: format!("e{}", i + 1),
                role: "text".into(),
                name: format!("Label {i}"),
                is_enabled: true,
                rect: Rect { left: 10, top: (i as i32) * 20, right: 120, bottom: (i as i32) * 20 + 18 },
                ..Default::default()
            })
            .collect();
        let popular_tab = UiNode {
            id: "e59".into(),
            role: "tab".into(),
            name: "Popular".into(),
            is_enabled: true,
            rect: Rect { left: 200, top: 200, right: 280, bottom: 230 },
            ..Default::default()
        };
        assert!(filter.admit(&popular_tab, &nodes), "tab 'Popular' must survive past general_cap!");
        nodes.push(popular_tab);
        let menu_item = UiNode {
            id: "e60".into(),
            role: "menu".into(),
            name: "Sort".into(),
            is_enabled: true,
            rect: Rect { left: 300, top: 200, right: 360, bottom: 230 },
            ..Default::default()
        };
        assert!(filter.admit(&menu_item, &nodes), "menu item must survive past general_cap!");
    }
    fn win(hwnd: isize, foreground: bool) -> WindowInfo {
        WindowInfo { hwnd, is_foreground: foreground, ..Default::default() }
    }

    #[test]
    fn open_windows_capped_at_24_keeping_foreground() {
        let windows: Vec<WindowInfo> = (1..=40).map(|h| win(h, false)).collect();
        let capped = cap_open_windows(windows, None);
        assert_eq!(capped.len(), MAX_OPEN_WINDOWS);
        assert_eq!(capped[0].hwnd, 1);

        // Foreground past the cap is kept, displacing the last plain window.
        let mut windows: Vec<WindowInfo> = (1..=40).map(|h| win(h, false)).collect();
        windows[39].is_foreground = true;
        let capped = cap_open_windows(windows, None);
        assert_eq!(capped.len(), MAX_OPEN_WINDOWS);
        assert!(capped.iter().any(|w| w.hwnd == 40 && w.is_foreground));
        assert!(!capped.iter().any(|w| w.hwnd == 24));

        // Foreground identified by handle even without the flag.
        let windows: Vec<WindowInfo> = (1..=40).map(|h| win(h, false)).collect();
        let capped = cap_open_windows(windows, Some(38));
        assert!(capped.iter().any(|w| w.hwnd == 38));

        // Under the cap nothing changes.
        let windows: Vec<WindowInfo> = (1..=5).map(|h| win(h, false)).collect();
        assert_eq!(cap_open_windows(windows, None).len(), 5);
    }

    #[test]
    fn process_name_cache_expires_and_never_caches_empty() {
        let t0 = Instant::now();
        let mut cache = ProcessNameCache::new(Duration::from_secs(30));
        cache.insert(42, "chrome.exe".into(), t0);
        assert_eq!(cache.get(42, t0 + Duration::from_secs(29)).as_deref(), Some("chrome.exe"));
        assert_eq!(cache.get(42, t0 + Duration::from_secs(31)), None, "recycled PID must not keep a stale name");
        cache.insert(7, String::new(), t0);
        assert_eq!(cache.get(7, t0), None);
        cache.insert(0, "System".into(), t0);
        assert_eq!(cache.get(0, t0), None);
    }

    #[test]
    fn browser_tab_lists_are_bounded_and_keep_the_selected_tab() {
        let tab = |i: usize, selected: bool| crate::types::BrowserTab {
            title: format!("t{i} {}", "x".repeat(1000)),
            is_selected: selected,
            ..Default::default()
        };
        let tabs: Vec<_> = (0..1000).map(|i| tab(i, i == 999)).collect();
        let bounded = bound_browser_tabs(tabs);
        assert_eq!(bounded.len(), MAX_BROWSER_TABS);
        assert!(bounded.iter().any(|t| t.is_selected), "selected tab survives the cap");
        assert!(bounded.iter().all(|t| t.title.chars().count() <= 256));
    }

    #[test]
    fn browser_tabs_cache_invalidates_on_title_change_and_ttl() {
        let t0 = Instant::now();
        let tab = |title: &str| BrowserTab {
            title: title.into(),
            is_selected: true,
            hwnd: 9,
            process_name: "chrome.exe".into(),
        };
        let mut cache = BrowserTabsCache::new();
        cache.insert(9, "Inbox - Gmail".into(), vec![tab("Inbox")], t0);
        assert_eq!(
            cache.get(9, "Inbox - Gmail", t0 + Duration::from_millis(1000)).map(|t| t.len()),
            Some(1)
        );
        assert_eq!(
            cache.get(9, "YouTube", t0 + Duration::from_millis(1000)),
            None,
            "navigation (title change) must invalidate immediately"
        );
        cache.insert(9, "YouTube".into(), vec![tab("YouTube")], t0);
        assert_eq!(cache.get(9, "YouTube", t0 + Duration::from_millis(1600)), None, "TTL bounds staleness");
        cache.insert(9, "YouTube".into(), vec![tab("YouTube")], t0);
        cache.invalidate(9);
        assert_eq!(cache.get(9, "YouTube", t0), None);
    }

    #[test]
    fn composer_rescue_negative_cache_is_per_window_and_title() {
        let t0 = Instant::now();
        let mut cache = NegativeCache::new(Duration::from_secs(2));
        assert!(!cache.is_suppressed(5, "Chat", t0));
        cache.record_miss(5, "Chat", t0);
        assert!(cache.is_suppressed(5, "Chat", t0 + Duration::from_secs(1)));
        assert!(!cache.is_suppressed(5, "Other chat", t0 + Duration::from_secs(1)), "title change retries");
        assert!(!cache.is_suppressed(6, "Chat", t0 + Duration::from_secs(1)), "other window retries");
        assert!(!cache.is_suppressed(5, "Chat", t0 + Duration::from_secs(3)), "expires after 2s");
        cache.record_miss(5, "Chat", t0);
        cache.clear(5, "Chat");
        assert!(!cache.is_suppressed(5, "Chat", t0));
    }

    fn snapshot_cmd(observe_only: bool, max_nodes: usize) -> (UiaCommand, oneshot::Receiver<Result<UiSnapshot>>) {
        let (reply, rx) = oneshot::channel();
        (UiaCommand::SnapshotForeground { observe_only, max_nodes, goal: None, reply }, rx)
    }

    #[test]
    fn plan_batch_drops_dead_commands_and_coalesces_consecutive_snapshots() {
        // Dead invoke (caller timed out) between two snapshots: dropped, and
        // the snapshots become consecutive so they coalesce into one capture.
        let (snap_a, _rx_a) = snapshot_cmd(true, 55);
        let (invoke_reply, invoke_rx) = oneshot::channel::<Result<UiaActionResult>>();
        drop(invoke_rx);
        let dead_invoke = UiaCommand::Invoke { element_id: "e1".into(), reply: invoke_reply };
        let (snap_b, _rx_b) = snapshot_cmd(false, 90);
        let planned = plan_batch(vec![snap_a, dead_invoke, snap_b]);
        assert_eq!(planned.len(), 1);
        match &planned[0] {
            Planned::SnapshotGroup { observe_only, max_nodes, replies, .. } => {
                assert!(!observe_only, "bindings kept when any waiter needs them");
                assert_eq!(*max_nodes, 90, "largest budget wins");
                assert_eq!(replies.len(), 2);
            }
            _ => panic!("expected one coalesced snapshot group"),
        }

        // A live command between snapshots prevents coalescing.
        let (snap_a, _rx_a) = snapshot_cmd(false, 90);
        let (list_reply, _list_rx) = oneshot::channel::<Result<Vec<WindowInfo>>>();
        let (snap_b, _rx_b) = snapshot_cmd(false, 90);
        let planned = plan_batch(vec![
            snap_a,
            UiaCommand::ListWindows { reply: list_reply },
            snap_b,
        ]);
        assert_eq!(planned.len(), 3);

        // All-dead batch plans no work at all.
        let (snap_a, rx_a) = snapshot_cmd(false, 90);
        drop(rx_a);
        assert!(plan_batch(vec![snap_a]).is_empty());

        // Different goals never coalesce: admission ranking is
        // goal-specific, so a shared capture could drop the other
        // waiter's target control.
        let goal_cmd = |goal: &str| {
            let (reply, rx) = oneshot::channel();
            (
                UiaCommand::SnapshotForeground {
                    observe_only: false,
                    max_nodes: 90,
                    goal: Some(goal.into()),
                    reply,
                },
                rx,
            )
        };
        let (a, _ra) = goal_cmd("download invoice");
        let (b, _rb) = goal_cmd("send message");
        let (c, _rc) = goal_cmd("send message");
        let planned = plan_batch(vec![a, b, c]);
        assert_eq!(planned.len(), 2, "identical goals coalesce, different do not");
        // Mixed observe/bound group keeps per-reply observe flags.
        let (snap_a, _rx_a) = snapshot_cmd(true, 55);
        let (snap_b, _rx_b) = snapshot_cmd(false, 90);
        match &plan_batch(vec![snap_a, snap_b])[0] {
            Planned::SnapshotGroup { replies, .. } => {
                assert_eq!(
                    replies.iter().map(|(observe, _)| *observe).collect::<Vec<_>>(),
                    [true, false]
                );
            }
            _ => panic!("expected coalesced group"),
        }
        assert_eq!(clamp_node_budget(0), 1);
        assert_eq!(clamp_node_budget(90), 90);
        assert_eq!(clamp_node_budget(usize::MAX), MAX_NODE_BUDGET);
    }

    #[test]
    fn planned_work_is_repruned_at_dispatch_so_timed_out_actions_never_fire_late() {
        // plan_batch checks liveness once, but a batch executes
        // sequentially: a caller can time out while an earlier
        // snapshot runs, and its queued Invoke must not fire after.
        let (reply, rx) = oneshot::channel::<Result<UiaActionResult>>();
        let planned = plan_batch(vec![UiaCommand::Invoke { element_id: "e1".into(), reply }]);
        assert_eq!(planned.len(), 1);
        drop(rx); // caller gave up while the batch was executing
        assert!(prune_dead(planned.into_iter().next().unwrap()).is_none());

        // Snapshot group: dead waiters are dropped (no clone/send for
        // them); the group dies only when every waiter is gone.
        let (snap_a, rx_a) = snapshot_cmd(false, 90);
        let (snap_b, _rx_b) = snapshot_cmd(false, 90);
        let planned = plan_batch(vec![snap_a, snap_b]);
        drop(rx_a);
        match prune_dead(planned.into_iter().next().unwrap()) {
            Some(Planned::SnapshotGroup { replies, .. }) => assert_eq!(replies.len(), 1),
            _ => panic!("group with one live waiter must survive"),
        }
        let (snap_a, rx_a) = snapshot_cmd(false, 90);
        let planned = plan_batch(vec![snap_a]);
        drop(rx_a);
        assert!(prune_dead(planned.into_iter().next().unwrap()).is_none());

        // Mixed group whose only bound waiter died: the survivors are
        // observe-only, so the capture must become observe-only too.
        // Keeping the group's bound flag replaced live eN bindings
        // for a capture nobody bound asked for — the next invoke by
        // an old id then acted on the observe snapshot's element.
        let (snap_obs, _rx_obs) = snapshot_cmd(true, 55);
        let (snap_bound, rx_bound) = snapshot_cmd(false, 90);
        let planned = plan_batch(vec![snap_obs, snap_bound]);
        drop(rx_bound);
        match prune_dead(planned.into_iter().next().unwrap()) {
            Some(Planned::SnapshotGroup { observe_only, replies, .. }) => {
                assert!(observe_only, "bound waiter gone: capture must not replace bindings");
                assert_eq!(replies.len(), 1);
            }
            _ => panic!("observe waiter must survive"),
        }
        // Converse: observe waiter dies, bound survives — still bound.
        let (snap_obs, rx_obs) = snapshot_cmd(true, 55);
        let (snap_bound, _rx_bound) = snapshot_cmd(false, 90);
        let planned = plan_batch(vec![snap_obs, snap_bound]);
        drop(rx_obs);
        match prune_dead(planned.into_iter().next().unwrap()) {
            Some(Planned::SnapshotGroup { observe_only, .. }) => {
                assert!(!observe_only, "live bound waiter still needs bindings");
            }
            _ => panic!("bound waiter must survive"),
        }
    }

    #[test]
    fn goal_keywords_are_capped_so_admission_stays_bounded() {
        // Admission scans every keyword against every candidate name;
        // an unbounded goal made that quadratic in goal length.
        let goal = (0..500).map(|i| format!("keyword{i}")).collect::<Vec<_>>().join(" ");
        assert!(goal_keywords(&goal).len() <= 32);
        assert_eq!(goal_keywords("download the invoice"), ["download", "invoice"]);
    }

    #[test]
    fn legacy_fallback_never_runs_after_a_refused_activation() {
        // LegacyIAccessible.DoDefaultAction is the same non-idempotent
        // activation as Invoke/Toggle. Running it after Invoke or
        // Toggle returned an error double-acts when the provider
        // fired and then errored (toggle flips back, submit twice).
        // It may only run when every prior pattern was absent.
        use PatternAttempt::{Absent, Refused};
        assert!(non_idempotent_fallback_may_run(&[]));
        assert!(non_idempotent_fallback_may_run(&[Absent, Absent, Absent]));
        assert!(!non_idempotent_fallback_may_run(&[Refused]));
        assert!(!non_idempotent_fallback_may_run(&[Absent, Refused]));
        assert!(!non_idempotent_fallback_may_run(&[Refused, Absent]));
    }

    #[test]
    fn invoke_unknown_is_distinct_from_not_invoked_in_legacy_api() {
        let invoked = UiaActionResult::invoked("ok".into(), None);
        assert!(invoked.used_pattern);
        assert_eq!(invoked.outcome, InvokeOutcome::Invoked);

        let not_invoked = UiaActionResult::not_invoked("no pattern".into(), None);
        assert!(!not_invoked.used_pattern);
        assert_eq!(not_invoked.outcome, InvokeOutcome::NotInvoked);

        let unknown = UiaActionResult::unknown("timed out".into(), None);
        assert!(!unknown.used_pattern, "unknown must never claim verified success");
        assert_eq!(unknown.outcome, InvokeOutcome::Unknown);
        assert!(unknown.message.contains("UNKNOWN"), "legacy message readers can tell it apart");
    }

    #[tokio::test]
    async fn action_reply_timeout_and_lost_reply_are_unknown_never_plain_errors() {
        // Toggle/select/expand share this path with invoke: a timeout must
        // not reach the executor as an Err it would click-fall-back from.
        let (_tx, rx) = oneshot::channel::<Result<UiaActionResult>>();
        let timed_out = UiaEngine::await_action_reply_within(
            rx,
            "toggle",
            "e7",
            Duration::from_millis(10),
        )
        .await
        .expect("timeout maps to Unknown, not Err");
        assert_eq!(timed_out.outcome, InvokeOutcome::Unknown);
        assert!(!timed_out.used_pattern);

        let (tx, rx) = oneshot::channel::<Result<UiaActionResult>>();
        drop(tx);
        let lost = UiaEngine::await_action_reply_within(
            rx,
            "select",
            "e8",
            Duration::from_millis(10),
        )
        .await
        .expect("lost reply maps to Unknown, not Err");
        assert_eq!(lost.outcome, InvokeOutcome::Unknown);

        // A definitive backend answer passes through untouched.
        let (tx, rx) = oneshot::channel::<Result<UiaActionResult>>();
        let _ = tx.send(Ok(UiaActionResult::not_invoked("no pattern".into(), None)));
        let answered = UiaEngine::await_action_reply_within(
            rx,
            "expand",
            "e9",
            Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert_eq!(answered.outcome, InvokeOutcome::NotInvoked);
    }

    fn node(role: &str, name: &str, x: i32) -> UiNode {
        UiNode {
            id: format!("e{x}"),
            role: role.into(),
            name: name.into(),
            is_enabled: true,
            rect: Rect { left: x, top: 0, right: x + 80, bottom: 24 },
            ..Default::default()
        }
    }

    #[test]
    fn goal_ranked_admission_scores_matches_and_caps_navigation() {
        let keywords = goal_keywords("click the Download invoice button please");
        assert!(keywords.contains(&"download".to_string()));
        assert!(keywords.contains(&"invoice".to_string()));
        assert!(!keywords.contains(&"click".to_string()));

        let goal_btn = node("btn", "Download invoice", 0);
        let nav_link = node("link", "Settings", 100);
        assert!(admission_score(&goal_btn, &keywords) >= GOAL_MATCH_SCORE);
        assert!(admission_score(&goal_btn, &keywords) > admission_score(&nav_link, &keywords));

        // 60 nav links + goal button + composer, budget 30: nav is capped,
        // goal/composer survive and rank first.
        let mut candidates: Vec<UiNode> =
            (0..60).map(|i| node("link", &format!("Nav {i}"), i * 90)).collect();
        candidates.push(node("edit", "Message", 6000));
        candidates.push(goal_btn);
        let ranked = rank_admission(candidates, 30, Some("download invoice"));
        assert_eq!(ranked.len(), 30);
        assert!(ranked.iter().any(|n| n.name == "Download invoice"));
        assert!(ranked.iter().any(|n| n.role == "edit"));
        assert_eq!(ranked[0].name, "Download invoice");
        assert!(
            ranked.iter().position(|n| n.role == "edit").unwrap()
                < ranked.iter().position(|n| n.name == "Nav 59").unwrap_or(usize::MAX),
            "composer ranks ahead of deferred navigation"
        );
    }

    #[test]
    fn node_filter_nav_cap_and_goal_bypass() {
        // Streaming admission: nav flood stops at the cap, then a goal-matching
        // link and a composer are still admitted.
        let mut filter = NodeFilter::with_goal(90, Some("billing history"));
        let mut nodes: Vec<UiNode> = Vec::new();
        for i in 0..60 {
            let link = node("link", &format!("Nav {i}"), i * 90);
            if filter.admit(&link, &nodes) {
                nodes.push(link);
            }
        }
        assert_eq!(nodes.len(), nav_cap_for(90));
        let goal_link = node("link", "Billing history", 9000);
        assert!(filter.admit(&goal_link, &nodes), "goal-matching nav bypasses the nav cap");
        nodes.push(goal_link);
        let composer = node("edit", "Message", 9200);
        assert!(filter.admit(&composer, &nodes));
    }

    #[test]
    fn rejected_duplicate_links_do_not_burn_the_nav_cap() {
        // Chromium twins are rejected as co-located duplicates; counting
        // them against the nav cap starved every real link after them,
        // so the model never saw controls that were on screen.
        let mut filter = NodeFilter::new(90);
        let mut nodes: Vec<UiNode> = Vec::new();
        let first = node("link", "Inbox", 0);
        assert!(filter.admit(&first, &nodes));
        nodes.push(first);
        for _ in 0..60 {
            let twin = node("link", "Inbox", 0);
            assert!(!filter.admit(&twin, &nodes), "co-located twin rejected");
        }
        let distinct = node("link", "Settings", 4000);
        assert!(filter.admit(&distinct, &nodes), "distinct link still admitted");
    }

    #[test]
    fn close_buttons_and_help_labelled_icons_survive_admission() {
        // One "Close" per tab plus the window X: the repeat cap
        // must not drop the window X (it did at 2).
        let mut filter = NodeFilter::new(240);
        let mut nodes: Vec<UiNode> = Vec::new();
        for i in 0..8 {
            let close = node("btn", "Close", i * 200);
            assert!(filter.admit(&close, &nodes), "close #{i} admitted");
            nodes.push(close);
        }
        // Noise repeats still cap.
        let mut snoozed = 0;
        for i in 0..6 {
            let snooze = node("btn", "Snooze thread", 3000 + i * 200);
            if filter.admit(&snooze, &nodes) {
                snoozed += 1;
                nodes.push(snooze);
            }
        }
        assert_eq!(snoozed, 2, "chrome noise still capped");
        // Unnamed icon identified only by its tooltip is admitted;
        // a truly anonymous one is not.
        let mut icon = node("btn", "", 6000);
        icon.help = Some("Close".into());
        assert!(filter.admit(&icon, &nodes), "help-labelled icon admitted");
        let anonymous = node("btn", "", 6400);
        assert!(!filter.admit(&anonymous, &nodes));
    }

    #[test]
    fn observe_only_ids_cannot_collide_with_bound_ids() {
        // An observe snapshot does not bind its ids; if they reuse the
        // bound snapshot's `e1..` namespace, invoking an observe id
        // silently acts on the previous snapshot's element.
        let mut snap = UiSnapshot {
            nodes: vec![node("btn", "Close", 0), node("btn", "Save", 100)],
            ..Default::default()
        };
        snap.nodes[0].id = "e1".into();
        snap.nodes[1].id = "e2".into();
        mark_observe_only_ids(&mut snap);
        assert_eq!(snap.nodes[0].id, "obs_e1");
        assert_eq!(snap.nodes[1].id, "obs_e2");
        // Idempotent: a coalesced group must not double-prefix.
        mark_observe_only_ids(&mut snap);
        assert_eq!(snap.nodes[0].id, "obs_e1");
        // Id-less controls stay id-less: no shared fake `obs_` id.
        snap.nodes[0].id = String::new();
        mark_observe_only_ids(&mut snap);
        assert_eq!(snap.nodes[0].id, "");
    }

    #[test]
    fn query_bindings_are_bounded_and_keep_snapshot_and_current_generation() {
        let mut cache: HashMap<String, (i32, Rect)> = HashMap::new();
        bind_element(&mut cache, "e1".into(), 1, Rect::default());
        for i in 0..(MAX_BOUND_ELEMENTS + 10) {
            bind_element(&mut cache, format!("q1_{i}"), i as i32, Rect::default());
        }
        // The generation being handed out is never evicted, even past
        // the cap: evicting its earliest ids would return dead ids
        // from a single large query.
        assert!(cache.contains_key("e1"), "snapshot binding kept");
        assert!(cache.contains_key("q1_0"), "live generation kept past the cap");
        // A new generation evicts older query bindings (with
        // headroom, so the eviction scan is not paid per bind),
        // never its own entries or the snapshot's.
        bind_element(&mut cache, "q2_1".into(), 7, Rect::default());
        bind_element(&mut cache, "q2_2".into(), 8, Rect::default());
        assert!(cache.contains_key("e1"));
        assert!(cache.contains_key("q2_1") && cache.contains_key("q2_2"));
        assert!(
            cache.len() <= MAX_BOUND_ELEMENTS - MAX_BOUND_ELEMENTS / 8 + 2,
            "evicted with headroom: {}",
            cache.len()
        );
        assert!(
            !cache.contains_key("q1_0") && !cache.contains_key("q1_11"),
            "oldest stale-generation bindings evicted first"
        );
    }

    #[test]
    fn eviction_orders_by_generation_age_not_suffix() {
        // An ancient high-suffix id must go before a recent
        // low-suffix one: suffix-only ordering evicted the newest
        // query's `q9_1` while keeping dead `q1_9999`.
        let mut cache: HashMap<String, (i32, Rect)> = HashMap::new();
        bind_element(&mut cache, "q1_9999".into(), 0, Rect::default());
        for i in 1..MAX_BOUND_ELEMENTS {
            bind_element(&mut cache, format!("q9_{i}"), i as i32, Rect::default());
        }
        assert_eq!(cache.len(), MAX_BOUND_ELEMENTS);
        bind_element(&mut cache, "q10_1".into(), 7, Rect::default());
        assert!(!cache.contains_key("q1_9999"), "ancient generation evicted first");
        // Headroom evicts 512: q1_9999 plus q9_1..=q9_511, so q9_512
        // survives — suffix-only ordering would have kept q1_9999
        // and evicted q9_512 instead.
        assert!(cache.contains_key("q9_512"), "recent generation survives");
        assert!(cache.contains_key("q10_1"));
    }

    #[test]
    fn point_probe_never_mints_or_replaces_a_bound_id() {
        // Coordinate registry: a probe answer is evidence only. Even
        // if a backend hands back a snapshot-shaped id, dispatch
        // strips it, so the probe can neither be invoked nor shadow
        // the live `e1` binding the planner still holds.
        let mut cache: HashMap<String, (i32, Rect)> = HashMap::new();
        bind_element(&mut cache, "e1".into(), 1, Rect::default());
        bind_element(&mut cache, "q3_1".into(), 2, Rect::default());
        let probe = strip_probe_id(Some(UiNode {
            id: "e1".into(),
            role: "btn".into(),
            name: "Delete".into(),
            ..Default::default()
        }))
        .expect("probe node survives");
        assert!(probe.id.is_empty(), "probe carries no invocable id");
        assert_eq!(cache.get("e1").map(|(v, _)| *v), Some(1), "snapshot binding untouched");
        assert_eq!(cache.get("q3_1").map(|(v, _)| *v), Some(2), "query binding untouched");
        assert!(strip_probe_id(None).is_none());
    }
}

#[cfg(target_os = "linux")]
pub(crate) use platform::SCRIPT;
#[cfg(target_os = "linux")]
pub use platform::{desktop_action, foreground_window, manage_window, window_at, window_info};
