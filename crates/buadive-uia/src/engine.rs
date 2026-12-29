use crate::types::{BrowserTab, Rect, TargetVerification, UiNode, UiSnapshot, WindowInfo};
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
pub use platform::{foreground_window, window_at, window_element, window_info, window_pid};

/// Tri-state outcome of an invoke-style activation.
///
/// `Unknown` means the activation may already have fired (the pattern call
/// timed out, its thread could not be spawned, or the reply never arrived):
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

/// Hard cap on windows reported per snapshot / list call. Beyond this the
/// model only pays tokens for windows it will never target.
pub(crate) const MAX_OPEN_WINDOWS: usize = 24;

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
        observe_only: bool,
        max_nodes: usize,
        goal: Option<String>,
        replies: Vec<oneshot::Sender<Result<UiSnapshot>>>,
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
                if let Some(Planned::SnapshotGroup {
                    observe_only: group_observe,
                    max_nodes: group_max,
                    goal: group_goal,
                    replies,
                }) = planned.last_mut()
                {
                    *group_observe = *group_observe && observe_only;
                    *group_max = (*group_max).max(max_nodes);
                    if goal.is_some() {
                        *group_goal = goal;
                    }
                    replies.push(reply);
                } else {
                    planned.push(Planned::SnapshotGroup {
                        observe_only,
                        max_nodes,
                        goal,
                        replies: vec![reply],
                    });
                }
            }
            other => planned.push(Planned::Single(other)),
        }
    }
    planned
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
            let _ = reply.send(backend.query_controls(hwnd, &roles, name_hint.as_deref(), limit));
        }
        UiaCommand::QueryRegion { hwnd, region, limit, reply } => {
            let _ = reply.send(backend.query_region(hwnd, region, limit));
        }
        UiaCommand::ExpandSubtree { element_id, limit, reply } => {
            let _ = reply.send(backend.expand_subtree(&element_id, limit));
        }
        // Foreground snapshots normally arrive via Planned::SnapshotGroup.
        UiaCommand::SnapshotForeground { observe_only, max_nodes, goal, reply } => {
            let _ = reply.send(
                backend.snapshot(None, max_nodes, observe_only, goal.as_deref()).map(|mut snap| {
                    snap.open_windows = cap_open_windows(snap.open_windows, Some(snap.window.hwnd));
                    snap
                }),
            );
        }
        UiaCommand::SnapshotWindow { hwnd, max_nodes, reply } => {
            let _ = reply.send(
                backend.snapshot(Some(hwnd), max_nodes, false, None).map(|mut snap| {
                    snap.open_windows = cap_open_windows(snap.open_windows, Some(snap.window.hwnd));
                    snap
                }),
            );
        }
        UiaCommand::ListWindows { reply } => {
            let _ = reply.send(Ok(cap_open_windows(enumerate_visible_windows(), None)));
        }
        UiaCommand::ListBrowserTabs { hwnd, reply } => {
            let _ = reply.send(backend.list_browser_tabs(hwnd));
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
    }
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
                        match planned {
                            Planned::Single(cmd) => dispatch(&mut backend, cmd),
                            Planned::SnapshotGroup { observe_only, max_nodes, goal, replies } => {
                                let result = backend
                                    .snapshot(None, max_nodes, observe_only, goal.as_deref())
                                    .map(|mut snap| {
                                        snap.open_windows =
                                            cap_open_windows(snap.open_windows, Some(snap.window.hwnd));
                                        snap
                                    });
                                match result {
                                    Ok(snap) => {
                                        for reply in replies {
                                            let _ = reply.send(Ok(snap.clone()));
                                        }
                                    }
                                    Err(e) => {
                                        let message = format!("{e:#}");
                                        for reply in replies {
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
        Self::await_reply(rx, "activate_browser_tab", Duration::from_millis(2500)).await
    }

    pub async fn invoke(&self, element_id: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Invoke {
                element_id: element_id.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        match Self::await_reply(rx, "invoke", Duration::from_millis(2500)).await {
            Ok(result) => Ok(result),
            // The command may still be executing (or queued commands ahead of
            // it are); whether the invoke fired is unknowable from here.
            Err(e) if e.to_string().contains("timed out") => Ok(UiaActionResult::unknown(
                format!("invoke reply timed out for {element_id}"),
                None,
            )),
            Err(e) => Err(e),
        }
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
        Self::await_reply(rx, "set_value", Duration::from_millis(2500)).await
    }

    pub async fn toggle(&self, element_id: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Toggle {
                element_id: element_id.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "toggle", Duration::from_millis(2500)).await
    }

    pub async fn select(&self, element_id: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Select {
                element_id: element_id.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "select", Duration::from_millis(2500)).await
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
        Self::await_reply(rx, "expand", Duration::from_millis(2500)).await
    }

    pub async fn focus(&self, element_id: &str) -> Result<UiaActionResult> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(UiaCommand::Focus {
                element_id: element_id.to_string(),
                reply: tx,
            })
            .map_err(|_| anyhow!("UIA worker disconnected"))?;
        Self::await_reply(rx, "focus", Duration::from_millis(2500)).await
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
        Self::await_reply(rx, "scroll", Duration::from_millis(2500)).await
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
    let mut words: Vec<String> = Vec::new();
    for raw in goal.split(|c: char| !c.is_alphanumeric()) {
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
pub(crate) fn admission_score(node: &UiNode, keywords: &[String]) -> i32 {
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
    if is_document_or_download_node(node) {
        score += 50;
    }
    if node.role == "btn" && is_primary_action_name(&node.name) {
        score += 40;
    }
    if !keywords.is_empty() && !node.name.is_empty() {
        let name = node.name.to_ascii_lowercase();
        let hits = keywords.iter().filter(|kw| name.contains(kw.as_str())).count() as i32;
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
struct NodeFilter {
    max_list_items: usize,
    general_cap: usize,
    control_cap: usize,
    nav_cap: usize,
    nav_count: usize,
    keywords: Vec<String>,
    item_count: usize,
    repeated_btn_names: HashMap<String, usize>,
    repeated_text_names: HashMap<(String, (i32, i32)), usize>,
}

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
        let is_doc_or_dl = is_document_or_download_node(node);
        let goal_match =
            !self.keywords.is_empty() && admission_score(node, &self.keywords) >= GOAL_MATCH_SCORE;
        let is_compose_or_primary = node.has_focus
            || is_doc_or_dl
            || goal_match
            || matches!(node.role.as_str(), "edit" | "combo" | "doc")
            || (node.role == "btn" && is_primary_action_name(&node.name));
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
        if is_nav_role(&node.role) && !node.has_focus && !is_doc_or_dl && !goal_match {
            if self.nav_count >= self.nav_cap {
                return false;
            }
            self.nav_count += 1;
        }

        // Drop completely unnamed non-focused chrome buttons (e.g. YouTube `btn ""`) unless
        // they carry an automation_id or value!
        if node.role == "btn"
            && !node.has_focus
            && node.name.is_empty()
            && node.automation_id.is_empty()
            && node.value.is_none()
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
            let is_colocated_dup = nodes.iter().rev().take(8).any(|prev| {
                prev.role == node.role
                    && prev.name == node.name
                    && (prev.rect.center().0 - cx).abs() <= 8
                    && (prev.rect.center().1 - cy).abs() <= 8
            });
            if is_colocated_dup {
                return false;
            }
        }

        // Cap repetitive identical chrome noise buttons ("Snooze thread" x 7, "Action menu" x 8),
        // while NEVER truncating legitimate multi-row Download / Save / Export / Open buttons!
        if node.role == "btn" && !node.has_focus && !node.name.is_empty() {
            let max_repeat = if is_primary_action_name(&node.name) || is_doc_or_dl {
                12
            } else {
                2
            };
            let count = self.repeated_btn_names.entry(node.name.clone()).or_insert(0);
            *count += 1;
            if *count > max_repeat {
                return false;
            }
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
                    && (cx - px).abs() < 80
                    && (cy - py).abs() < 32
            });
            if is_dup_item {
                return false;
            }
            self.item_count += 1;
        }

        // Cap repetitive identical static `text` nodes (e.g. Chess.com's 45 stacked SVG
        // "1.00" nodes at the same coordinate) so they never starve the UIA node budget!
        if node.role == "text" && !node.name.is_empty() && !node.has_focus {
            let count = self.repeated_text_names.entry((node.name.clone(), node.rect.center())).or_insert(0);
            *count += 1;
            if *count > 2 {
                return false;
            }
            if let Some(prev) = nodes.last() {
                if prev.is_interactive() && prev.name == node.name {
                    return false;
                }
            }
        }
        true
    }
}

/// Prunes unnamed wrappers that would only cost the model tokens.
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
    if role == "link" && name.is_empty() && !has_focus {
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
    let low = name.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    [
        "send", "submit", "post", "reply", "comment", "compose", "search", "message", "save",
        "apply", "confirm", "continue", "play", "pause", "like", "share", "new ",
        "download", "export", "open", "view", "attachment", "file",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

/// Identifies visible links, buttons, or list items representing downloadable files or documents
/// so heavy browser chrome never crowds them out of the accessibility snapshot.
pub(crate) fn is_document_or_download_node(node: &UiNode) -> bool {
    if !matches!(node.role.as_str(), "link" | "btn" | "item" | "menu") {
        return false;
    }
    let name_low = node.name.trim().to_ascii_lowercase();
    let val_low = node
        .value
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if name_low.is_empty() && val_low.is_empty() {
        return false;
    }
    const EXTS: &[&str] = &[
        ".pdf", ".docx", ".doc", ".xlsx", ".xls", ".pptx", ".ppt", ".csv", ".zip", ".tar", ".gz",
        ".7z", ".rar", ".txt", ".rtf", ".odt", ".epub",
    ];
    if EXTS
        .iter()
        .any(|ext| name_low.contains(ext) || val_low.contains(ext))
    {
        return true;
    }
    const DOC_KEYWORDS: &[&str] = &[
        "download", "export", "attachment", "document", "report", "invoice", "syllabus", "slides",
        "worksheet", "handbook", "manual", "paper", "chapter",
    ];
    DOC_KEYWORDS.iter().any(|kw| name_low.contains(kw))
}

fn rect_intersects_viewport(rect: &Rect, win: &Rect) -> bool {
    if win.is_empty() {
        return true;
    }
    let margin = 24;
    rect.right >= win.left - margin
        && rect.left <= win.right + margin
        && rect.bottom >= win.top - margin
        && rect.top <= win.bottom + margin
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
}

#[cfg(target_os = "linux")]
pub(crate) use platform::SCRIPT;
#[cfg(target_os = "linux")]
pub use platform::{desktop_action, foreground_window, manage_window, window_at, window_info};
