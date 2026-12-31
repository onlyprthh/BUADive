use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        // i64: offscreen/minimized UIA rects carry extreme coordinates
        // whose i32 subtraction overflows (panic in debug, wrap in
        // release, and a wrapped width reads as a real control).
        (self.right as i64 - self.left as i64).clamp(0, i32::MAX as i64) as i32
    }

    pub fn height(&self) -> i32 {
        (self.bottom as i64 - self.top as i64).clamp(0, i32::MAX as i64) as i32
    }

    pub fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    pub fn center(&self) -> (i32, i32) {
        // Floor division, not truncation: the centre is the
        // glide/click point and must stay inside the half-open rect.
        // Truncating a negative odd sum rounds toward zero, landing
        // a 1px control on a left/upper monitor on its exclusive
        // right/bottom edge (the neighbour's first pixel).
        (
            (self.left as i64 + self.right as i64).div_euclid(2) as i32,
            (self.top as i64 + self.bottom as i64).div_euclid(2) as i32,
        )
    }

    pub fn area(&self) -> i64 {
        (self.width() as i64) * (self.height() as i64)
    }

    /// Half-open, like every OS rect: the pixel at `right`/`bottom`
    /// belongs to the neighbouring control/window, not this one.
    /// Inclusive bounds let a point on a close button's right edge
    /// read as "inside" it while the click landed next door.
    pub fn contains_point(&self, x: i32, y: i32) -> bool {
        !self.is_empty() && x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    pub process_name: String,
    pub class_name: String,
    pub rect: Rect,
    pub is_minimized: bool,
    pub is_maximized: bool,
    pub is_foreground: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiAction {
    Invoke,
    Value,
    Toggle,
    Select,
    Expand,
    Scroll,
}

impl UiAction {
    pub fn short_tag(&self) -> &'static str {
        match self {
            UiAction::Invoke => "inv",
            UiAction::Value => "val",
            UiAction::Toggle => "tog",
            UiAction::Select => "sel",
            UiAction::Expand => "exp",
            UiAction::Scroll => "scr",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiLayer {
    Menu,
    Popover,
    Sheet,
    Dialog,
}

impl UiLayer {
    pub fn tag(&self) -> &'static str {
        match self {
            UiLayer::Menu => "menu",
            UiLayer::Popover => "popover",
            UiLayer::Sheet => "sheet",
            UiLayer::Dialog => "dialog",
        }
    }
}

/// Result of re-verifying a UIA target right before clicking (DIVE3 §3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetVerification {
    Matched { center: (i32, i32) },
    StaleTarget { reason: String },
    ProtectedField { name: String },
    /// Element was not bound to a live COM handle (e.g. synthetic replay snapshot).
    NotCached,
}

/// Checks whether a live element still matches the planned click target.
/// Catches moving/reordering lists, role changes, disabled/offscreen shifts, and
/// targets that morphed into a destructive action (e.g. Delete/Send/Pay).
pub fn verify_live_target(
    expected_role: &str,
    expected_name: &str,
    expected_rect: Rect,
    live_role: &str,
    live_name: &str,
    live_rect: Rect,
    live_enabled: bool,
    live_offscreen: bool,
    is_protected: bool,
) -> TargetVerification {
    if is_protected {
        return TargetVerification::ProtectedField {
            name: live_name.to_string(),
        };
    }
    if live_offscreen || live_rect.is_empty() {
        return TargetVerification::StaleTarget {
            reason: "target moved offscreen".into(),
        };
    }
    if !live_enabled {
        return TargetVerification::StaleTarget {
            reason: "target became disabled".into(),
        };
    }
    if !expected_role.is_empty() && !live_role.eq_ignore_ascii_case(expected_role) {
        return TargetVerification::StaleTarget {
            reason: format!("target role changed from '{}' to '{}'", expected_role, live_role),
        };
    }
    let exp_n = expected_name.trim();
    let live_n = live_name.trim();
    if !live_n.eq_ignore_ascii_case(exp_n) {
        // Allocation-free: this runs on every verified click.
        // Close/cancel-class labels included: an unnamed icon that
        // gained "Close"/"Discard"/"Sign out" is a different
        // control from the one observed, and clicking it on the
        // strength of geometry alone is the duplicate-X failure.
        // A false stale here only costs a re-observe.
        let destructive = [
            "delete", "remove", "erase", "format", "send", "pay", "buy", "submit",
            "close", "cancel", "discard", "quit", "exit", "uninstall", "sign out",
            "log out", "shut down", "restart", "power off", "wipe",
        ]
        .iter()
        // Word boundaries: "Sender"/"Enclose"/"Payment history"
        // contain send/close/pay as substrings but are not the
        // destructive control; substring matching made every such
        // renamed icon a false stale (a re-observe per click).
        .any(|w| contains_word_ci(live_n, w));
        // An unnamed icon that gained a destructive label is a different
        // control, however well its geometry matches.
        if !exp_n.is_empty() || destructive {
            let suffix = if destructive { " (destructive label!)" } else { "" };
            return TargetVerification::StaleTarget {
                reason: format!("target label changed from '{}' to '{}'{}", exp_n, live_n, suffix),
            };
        }
    }
    if !expected_rect.is_empty() {
        let (ex, ey) = expected_rect.center();
        let (lx, ly) = live_rect.center();
        let (dx, dy) = (ex as i64 - lx as i64, ey as i64 - ly as i64);
        let dist_sq = dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy));
        // The click lands on the live centre: if that point has left the
        // observed rect (small control shifted one row), it now sits on
        // a neighbour even when the shift is under the distance cap.
        let inside_observed = lx as i64 >= expected_rect.left as i64 - 8
            && lx as i64 <= expected_rect.right as i64 + 8
            && ly as i64 >= expected_rect.top as i64 - 8
            && ly as i64 <= expected_rect.bottom as i64 + 8;
        if dist_sq > 64 * 64 || !inside_observed {
            return TargetVerification::StaleTarget {
                reason: format!("target moved from ({},{}) to ({},{})", ex, ey, lx, ly),
            };
        }
        // Same centre, different control: a rect that ballooned
        // (card expanded over its neighbours) or shrank to a
        // sliver keeps the click point but not the identity.
        // 3x per axis is past any DPI/resize scaling between
        // snapshot and click; beyond it, re-observe.
        let (ew, eh) = (expected_rect.width() as i64, expected_rect.height() as i64);
        let (lw, lh) = (live_rect.width() as i64, live_rect.height() as i64);
        // Absolute slack for tiny controls: a 2px icon re-measured at
        // 7px after a DPI/rounding change is >3x but the same icon;
        // the ratio alone made small targets permanently stale.
        let morphed = |expected: i64, live: i64| {
            live > (expected * 3).max(expected + 8) || expected > (live * 3).max(live + 8)
        };
        if morphed(ew, lw) || morphed(eh, lh) {
            return TargetVerification::StaleTarget {
                reason: format!("target size changed from {ew}x{eh} to {lw}x{lh}"),
            };
        }
    }
    TargetVerification::Matched {
        center: live_rect.center(),
    }
}

/// Verdict of the UIA-first point check run immediately before a
/// hardware/touch dispatch at `(x, y)`: what does the accessibility
/// tree say is *actually* under the point right now
/// (`ElementFromPoint` / `AXUIElementCopyElementAtPosition` /
/// AT-SPI point query), versus the control the step intends?
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PointValidation {
    /// The element at the point is the intended control (or its
    /// label/icon child, or a container wrapping it).
    Match,
    /// No positive evidence either way: no element at the point
    /// (canvas/sparse tree), or only a non-interactive container.
    /// A coordinate click may proceed — refusing here would break
    /// every canvas/board/drawing surface UIA cannot see into.
    NoConflict,
    /// Positive evidence the point now lands on a different,
    /// protected, or disabled control. Dispatching would click
    /// that control while reporting the intended one.
    Refused { reason: String },
}

/// Identity check for a click point. `expected` is the resolved
/// control when the step targeted one by id/name/badge (its rect
/// already re-verified live); `None` for a pure coordinate/visual
/// point. `at_point` is the live element under the point, if the
/// platform could name one.
///
/// Refusal needs positive evidence, never mere absence: an overlay
/// menu item, a reordered list row, or a dialog button covering the
/// intended centre is a different *interactive* control with a
/// different identity. A text/icon child inside the intended rect,
/// a wrapping pane/document, and an empty answer are not.
pub fn validate_point_identity(
    expected: Option<&UiNode>,
    at_point: Option<&UiNode>,
    x: i32,
    y: i32,
) -> PointValidation {
    let Some(at) = at_point else {
        return PointValidation::NoConflict;
    };
    // A backend answer whose rect does not contain the point is no
    // evidence about the point (stale/clipped geometry).
    if !at.rect.contains_point(x, y) {
        return PointValidation::NoConflict;
    }
    if at.is_protected {
        return PointValidation::Refused {
            reason: format!(
                "point ({x},{y}) lands on protected field '{}'; refusing coordinate dispatch",
                at.name.trim()
            ),
        };
    }
    // A disabled interactive control swallows the click and would
    // report a success that never happened — including when it is
    // the intended control itself, disabled since the snapshot
    // (same id/name matching below must not resurrect it).
    // Consequential-label consent is the caller's check on `at.name`.
    if at.is_interactive() && !at.is_enabled {
        return PointValidation::Refused {
            reason: format!(
                "point ({x},{y}) lands on disabled {} '{}'; the click would be swallowed",
                at.role,
                at.name.trim()
            ),
        };
    }
    let Some(expected) = expected else {
        return PointValidation::NoConflict;
    };

    // Same automation id is the same control however it is labelled.
    if !expected.automation_id.trim().is_empty()
        && expected
            .automation_id
            .trim()
            .eq_ignore_ascii_case(at.automation_id.trim())
    {
        return PointValidation::Match;
    }
    let expected_name = expected.name.trim();
    let at_name = at.name.trim();
    let same_name = !expected_name.is_empty() && expected_name.eq_ignore_ascii_case(at_name);
    if same_name && expected.role.eq_ignore_ascii_case(&at.role) {
        return PointValidation::Match;
    }
    // Label/icon child of the intended control: inside its rect and
    // not itself a differently-named interactive control. An
    // interactive overlay button inside a big card's rect fails
    // this and falls through to refusal below.
    let at_inside_expected = !expected.rect.is_empty()
        && at.rect.left >= expected.rect.left
        && at.rect.top >= expected.rect.top
        && at.rect.right <= expected.rect.right
        && at.rect.bottom <= expected.rect.bottom;
    if at_inside_expected && (!at.is_interactive() || at_name.is_empty() || same_name) {
        return PointValidation::Match;
    }
    // Wrapping container/document the platform returned instead of
    // the control itself: no conflicting identity.
    if !at.is_interactive() {
        return PointValidation::NoConflict;
    }
    // Same geometry, label dropped by the provider: the same icon
    // button, not an overlay. Centres within the co-located-twin
    // tolerance used everywhere else (4px).
    let (ex, ey) = expected.center();
    let (ax, ay) = at.center();
    if at_name.is_empty()
        && expected.role.eq_ignore_ascii_case(&at.role)
        && (ex as i64 - ax as i64).abs() <= 4
        && (ey as i64 - ay as i64).abs() <= 4
    {
        return PointValidation::Match;
    }
    if !at.is_enabled {
        return PointValidation::Refused {
            reason: format!(
                "disabled {} '{}' covers the centre of '{}' at ({x},{y}); refresh controls before clicking",
                at.role, at_name, expected_name
            ),
        };
    }
    PointValidation::Refused {
        reason: format!(
            "point ({x},{y}) now lands on {} '{}', not the intended {} '{}' (overlay or reorder); refresh controls before clicking",
            at.role, at_name, expected.role, expected_name
        ),
    }
}

/// The control a point probe resolves to among candidates whose
/// rects contain the point: interactive first, then smallest area
/// (the innermost control, never its wrapping container). Half-open
/// rects, so a point on a shared edge belongs to exactly one
/// neighbour. Deterministic on ties (role, then name) so repeated
/// probes of stacked twins answer the same way.
pub fn innermost_at_point<'a>(nodes: &'a [UiNode], x: i32, y: i32) -> Option<&'a UiNode> {
    nodes
        .iter()
        .filter(|n| n.rect.contains_point(x, y))
        .min_by(|a, b| {
            (!a.is_interactive(), a.rect.area(), &a.role, &a.name)
                .cmp(&(!b.is_interactive(), b.rect.area(), &b.role, &b.name))
        })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UiNode {
    pub id: String,
    pub role: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub automation_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub rect: Rect,
    pub actions: Vec<UiAction>,
    #[serde(default)]
    pub has_focus: bool,
    #[serde(default)]
    pub is_enabled: bool,
    /// Overlay layer (`menu`, `popover`, `sheet`, `dialog`) when element sits above the main view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<UiLayer>,
    /// Accessibility tooltip / help text for disambiguating unnamed icon buttons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Nearest named ancestor container for unnamed controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ancestor: Option<String>,
    /// Title of enclosing dialog/sheet when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog_title: Option<String>,
    /// True when the control is a password or protected credential field.
    #[serde(default)]
    pub is_protected: bool,
    #[serde(skip)]
    pub runtime_id: Vec<i32>,
}

impl UiNode {
    pub fn is_interactive(&self) -> bool {
        !self.actions.is_empty()
            || matches!(
                self.role.as_str(),
                "btn" | "edit" | "link" | "chk" | "rad" | "tab" | "menu" | "item" | "combo" | "slider"
            )
    }

    pub fn center(&self) -> (i32, i32) {
        self.rect.center()
    }

    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}",
            self.role,
            self.name.trim(),
            self.automation_id.trim()
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserTab {
    pub title: String,
    #[serde(default)]
    pub is_selected: bool,
    #[serde(default)]
    pub hwnd: isize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub process_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UiSnapshot {
    pub window: WindowInfo,
    pub open_windows: Vec<WindowInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub browser_tabs: Vec<BrowserTab>,
    pub nodes: Vec<UiNode>,
    pub captured_ms: u64,
    pub is_sparse: bool,
    /// True when the foreground window matched `[privacy] excluded_apps` and was withheld.
    #[serde(default)]
    pub is_excluded_window: bool,
}

/// Drops co-located duplicate elements: the same label at the same
/// click point exposed two or three times (Chromium parent/child
/// wrappers, a `text` twin of a `btn`, the same link in two subtrees).
/// Keeping them all made identical controls look ambiguous — the
/// planner refused, or guessed between indistinguishable ids — when
/// the click point was never in doubt. The best representative wins:
/// overlay layer first, then interactive/enabled/focused, then the
/// smallest rect (the innermost real control). Same label at a
/// *different* point is a genuine duplicate and is always kept, so
/// duplicate-name refusal still protects tab-X vs window-X.
pub fn dedup_colocated_nodes(nodes: Vec<UiNode>) -> Vec<UiNode> {
    fn normalized(name: &str) -> String {
        // One allocation: whitespace-collapsed, ASCII-lowercased.
        // (Was collect::<Vec<_>>() + join + lowercase = 3 per node.)
        let mut out = String::new();
        for word in name.split_whitespace() {
            if out.is_empty() {
                out.reserve(name.len());
            } else {
                out.push(' ');
            }
            out.extend(word.chars().map(|c| c.to_ascii_lowercase()));
        }
        out
    }
    fn rank(n: &UiNode) -> (bool, u8, bool, bool, i64) {
        let layer = match n.layer {
            Some(UiLayer::Menu) => 0,
            Some(UiLayer::Popover) => 1,
            Some(UiLayer::Sheet) => 2,
            Some(UiLayer::Dialog) => 3,
            None => 4,
        };
        // Lower is better; booleans inverted so true sorts first.
        // Interactive before layer: a non-interactive dialog/menu
        // container sharing the button's name and centre must never
        // evict the button itself — layer only breaks ties between
        // two actionable twins (menu item over the page control).
        (!n.is_interactive(), layer, !n.is_enabled, !n.has_focus, n.rect.area())
    }
    // Cap tree-supplied strings at this choke point (every snapshot
    // and query passes through): a control whose name/value is a
    // megabyte of text otherwise clones through coalesced waiters,
    // diffing and IPC, while the prompt only ever shows ~120 chars.
    // Caps are far past any real label/filename, so exact-name
    // matching on displayed names is unaffected.
    fn cap(s: &mut String, max_chars: usize) {
        if s.chars().take(max_chars + 1).count() > max_chars {
            *s = s.chars().take(max_chars).collect();
        }
    }
    let mut nodes = nodes;
    for node in &mut nodes {
        cap(&mut node.name, 512);
        cap(&mut node.automation_id, 256);
        if let Some(value) = &mut node.value {
            cap(value, 1024);
        }
        for field in [&mut node.help, &mut node.ancestor, &mut node.dialog_title, &mut node.state] {
            if let Some(text) = field {
                cap(text, 256);
            }
        }
    }
    let mut kept: Vec<UiNode> = Vec::with_capacity(nodes.len());
    let mut kept_names: Vec<String> = Vec::with_capacity(nodes.len());
    // Parallel centres + id set, so the per-node scan is not
    // O(n^2) centre recomputation and id string compares. The id
    // set tracks replacements exactly: a replaced node's id leaves
    // the set, so a later node carrying it is not a duplicate.
    let mut kept_centres: Vec<(i32, i32)> = Vec::with_capacity(nodes.len());
    let mut kept_ids: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(nodes.len());
    for node in nodes {
        // An empty id is no identity: distinct id-less controls must
        // not collapse into the first one.
        if !node.id.is_empty() && kept_ids.contains(&node.id) {
            continue;
        }
        let name = normalized(&node.name);
        let (cx, cy) = node.center();
        let dup_at = kept.iter().enumerate().position(|(i, k)| {
            let (kx, ky) = kept_centres[i];
            if (kx as i64 - cx as i64).abs() > 4 || (ky as i64 - cy as i64).abs() > 4 {
                return false;
            }
            if !name.is_empty() {
                if kept_names[i] != name {
                    return false;
                }
                // Same label at the same point is one control only
                // when the actionable identity matches too: a checked
                // toggle under a plain button, opposite-state twins,
                // or two automation ids stacked at one centre are
                // distinct controls, and collapsing them hid the
                // role/state the planner must act on. A non-interactive
                // twin (text/container wrapper) carries no identity
                // of its own and still collapses into the control.
                if !k.is_interactive() || !node.is_interactive() {
                    return true;
                }
                return k.role == node.role
                    && k.state == node.state
                    && k.is_protected == node.is_protected
                    && (k.automation_id.is_empty()
                        || node.automation_id.is_empty()
                        || k.automation_id.eq_ignore_ascii_case(&node.automation_id))
                    && (k.value.is_none() || node.value.is_none() || k.value == node.value);
            }
            // Unnamed: only an exact twin (same role and rect, or the
            // same automation id) is a duplicate, never a neighbour.
            k.role == node.role
                && (k.rect == node.rect
                    || (!node.automation_id.is_empty()
                        && k.automation_id.eq_ignore_ascii_case(&node.automation_id)))
        });
        match dup_at {
            Some(i) => {
                if rank(&node) < rank(&kept[i]) {
                    if !kept[i].id.is_empty() {
                        kept_ids.remove(&kept[i].id);
                    }
                    if !node.id.is_empty() {
                        kept_ids.insert(node.id.clone());
                    }
                    kept_names[i] = name;
                    kept_centres[i] = (cx, cy);
                    kept[i] = node;
                }
            }
            None => {
                if !node.id.is_empty() {
                    kept_ids.insert(node.id.clone());
                }
                kept_names.push(name);
                kept_centres.push((cx, cy));
                kept.push(node);
            }
        }
    }
    kept
}

impl UiSnapshot {
    /// Renders an ultra-compact, high-signal DOM representation (<500 tokens target).
    /// Active overlay layers (`menu`, `popover`, `sheet`, `dialog`) are emitted FIRST so
    /// low-reasoning models target popups instead of same-named controls behind them.
    pub fn to_compact_prompt(&self, max_nodes: usize) -> String {
        self.to_compact_prompt_with(max_nodes, true)
    }

    /// Compact prompt; `offer_screenshot` is false for text-only models, so a
    /// sparse tree never advertises a capture the model cannot receive.
    pub fn to_compact_prompt_with(&self, max_nodes: usize, offer_screenshot: bool) -> String {
        if self.is_excluded_window {
            return "WIN: [EXCLUDED PRIVACY APP] — UIA reads and screenshots are blocked by privacy settings.\n".to_string();
        }
        // Pre-size for the rows actually shown (~96 B/row typical) so the
        // render is one allocation, then write fragments straight into it —
        // no per-fragment `format!`/`join` temporaries.
        let shown_cap = self.nodes.len().min(max_nodes);
        let mut out = String::with_capacity(384 + shown_cap.saturating_mul(96));
        let r = self.window.rect;
        out.push_str("WIN: \"");
        write_truncated(&mut out, &self.window.title, 70);
        let _ = write!(
            out,
            "\" ({}) [{},{}..{},{}]\n",
            truncate_str(&self.window.process_name, 64), r.left, r.top, r.right, r.bottom
        );

        // Truncation must be announced: a silently capped OPEN/TABS
        // list reads as "that window/tab is not open" and the
        // planner reopens it instead of switching to it.
        let open_total = self
            .open_windows
            .iter()
            .filter(|w| !crate::engine::is_self_window(w))
            .count();
        let mut open = self
            .open_windows
            .iter()
            .filter(|w| !crate::engine::is_self_window(w))
            .take(8)
            .peekable();
        if open.peek().is_some() {
            out.push_str("OPEN: [");
            for (i, w) in open.enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let proc_short = w
                    .process_name
                    .strip_suffix(".exe")
                    .or_else(|| w.process_name.strip_suffix(".EXE"))
                    .unwrap_or(&w.process_name);
                out.push('"');
                if !proc_short.is_empty() && !contains_ascii_ci(&w.title, proc_short) {
                    write_truncated(&mut out, &w.title, 30);
                    // Bounded like every other tree-supplied field: a
                    // foreign/helper snapshot's process name must not
                    // inject lines or blow the prompt budget.
                    out.push_str(" (");
                    write_truncated(&mut out, proc_short, 32);
                    out.push(')');
                } else {
                    write_truncated(&mut out, &w.title, 34);
                }
                out.push('"');
            }
            if open_total > 8 {
                let _ = write!(out, ", +{} more", open_total - 8);
            }
            out.push_str("]\n");
        }

        if !self.browser_tabs.is_empty() {
            out.push_str("TABS: [");
            for (i, t) in self.browser_tabs.iter().take(12).enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push('"');
                if t.is_selected {
                    out.push_str("*ACTIVE* ");
                }
                write_truncated(&mut out, &t.title, 34);
                out.push('"');
            }
            if self.browser_tabs.len() > 12 {
                let _ = write!(out, ", +{} more", self.browser_tabs.len() - 12);
            }
            out.push_str("]\n");
        }

        let interactive_count = self.nodes.iter().filter(|n| n.is_interactive()).count();
        let _ = write!(
            out,
            "UI ({} nodes, {} interactive, {}ms):\n",
            self.nodes.len(),
            interactive_count,
            self.captured_ms
        );

        // Layer-first order by bucketing, not sorting: stable within
        // a layer exactly like the old stable sort, but only the
        // shown rows are materialised — a huge snapshot rendered at
        // max_nodes=90 no longer sorts/clones every node. Duplicate
        // totals below still count the whole snapshot.
        let layer_rank = |n: &UiNode| match n.layer {
            Some(UiLayer::Menu) => 0u8,
            Some(UiLayer::Popover) => 1,
            Some(UiLayer::Sheet) => 2,
            Some(UiLayer::Dialog) => 3,
            None => 4,
        };
        let mut ordered: Vec<&UiNode> = Vec::with_capacity(shown_cap);
        for rank in 0..=4u8 {
            for node in &self.nodes {
                if ordered.len() >= max_nodes {
                    break;
                }
                if layer_rank(node) == rank {
                    ordered.push(node);
                }
            }
            if ordered.len() >= max_nodes {
                break;
            }
        }

        // Duplicate (role, name) groups: every member carries its ancestor
        // and `dup i/n` so the planner can tell identical labels apart and
        // must target by id, never by the ambiguous name alone.
        // Borrowed keys (role exact, name trimmed + ASCII-case-insensitive):
        // grouping allocates only the maps, never a lowercased name or
        // cloned role/id per node. Positions are counted by occurrence in
        // render order, not looked up by id: id-less (or duplicate-id)
        // twins would otherwise all render as `dup 1/n`.
        let mut dup_totals: HashMap<(&str, CiStr<'_>), usize> =
            HashMap::with_capacity(self.nodes.len().min(1024));
        for node in &self.nodes {
            let name = node.name.trim();
            if !name.is_empty() {
                *dup_totals.entry((node.role.as_str(), CiStr(name))).or_default() += 1;
            }
        }
        let mut dup_seen: HashMap<(&str, CiStr<'_>), usize> =
            HashMap::with_capacity(dup_totals.len());
        let dup_positions: Vec<Option<(usize, usize)>> = ordered
            .iter()
            .map(|node| {
                let name = node.name.trim();
                if name.is_empty() {
                    return None;
                }
                let key = (node.role.as_str(), CiStr(name));
                let total = dup_totals.get(&key).copied().unwrap_or(0);
                if total < 2 {
                    return None;
                }
                let seen = dup_seen.entry(key).or_default();
                *seen += 1;
                Some((*seen, total))
            })
            .collect();

        let mut shown = 0usize;
        for (node, dup) in ordered.into_iter().zip(dup_positions) {
            if shown >= max_nodes {
                let remaining = self.nodes.len().saturating_sub(shown);
                if remaining > 0 {
                    let _ = write!(out, "... (+{remaining} more)\n");
                }
                break;
            }
            let (cx, cy) = node.center();
            // Id/role are tree/helper-supplied: bound them like the
            // name so a foreign snapshot cannot inject prompt lines
            // or blow the budget through an untruncated field.
            if let Some(layer) = node.layer {
                let _ = write!(out, "[{}] ", layer.tag());
            }
            write_truncated(&mut out, &node.id, 24);
            out.push(' ');
            write_truncated(&mut out, &node.role, 16);
            out.push(' ');
            let name_limit = if matches!(node.role.as_str(), "text" | "item" | "link" | "edit") {
                120
            } else {
                64
            };
            if !node.name.is_empty() {
                out.push('"');
                write_truncated(&mut out, &node.name, name_limit);
                out.push('"');
            } else if !node.automation_id.is_empty() {
                out.push('#');
                write_truncated(&mut out, &node.automation_id, 36);
            } else {
                out.push_str("\"\"");
            }
            if node.name.is_empty() || node.name.chars().take(3).count() <= 2 || dup.is_some() {
                if let Some(help) = &node.help {
                    if !help.is_empty() && !help.eq_ignore_ascii_case(&node.name) {
                        out.push_str(" help=\"");
                        write_truncated(&mut out, help, 48);
                        out.push('"');
                    }
                }
                if let Some(anc) = &node.ancestor {
                    if !anc.is_empty() {
                        out.push_str(" in=\"");
                        write_truncated(&mut out, anc, 36);
                        out.push('"');
                    }
                }
            }
            if let Some(dlg) = &node.dialog_title {
                if !dlg.is_empty() {
                    out.push_str(" dlg=\"");
                    write_truncated(&mut out, dlg, 36);
                    out.push('"');
                }
            }
            if node.is_protected {
                out.push_str(" val=\"[PROTECTED]\"");
            } else if let Some(val) = &node.value {
                if !val.is_empty() && val != &node.name {
                    out.push_str(" val=\"");
                    write_truncated(&mut out, val, 64);
                    out.push('"');
                }
            }
            if let Some(st) = &node.state {
                let _ = write!(out, " ({})", truncate_str(st, 64));
            }
            if node.has_focus {
                out.push_str(" *FOCUS*");
            }
            if let Some((i, n)) = dup {
                let _ = write!(out, " dup {i}/{n}");
            }
            let _ = write!(out, " @({cx},{cy})");
            if !node.actions.is_empty() {
                out.push_str(" [");
                for (i, action) in node.actions.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(action.short_tag());
                }
                out.push(']');
            }
            out.push('\n');
            shown += 1;
        }
        if shown >= max_nodes && self.nodes.len() > shown {
            let _ = write!(out, "... (+{} more)\n", self.nodes.len() - shown);
        }

        if self.is_sparse && offer_screenshot {
            out.push_str(
                "[Note: UIA tree is sparse on this window; call screenshot(resolution=\"480p\") or \"720p\" if you need visual inspection.]\n",
            );
        } else if self.is_sparse {
            out.push_str(
                "[Note: UIA tree is sparse on this window; use the listed controls, scroll, or inspect to reveal more.]\n",
            );
        }

        out
    }

    /// Computes a concise structural diff from a previous snapshot for real-time DOM-change steering.
    pub fn diff_from(&self, prev: &UiSnapshot) -> Option<String> {
        let mut lines = Vec::new();

        if self.window.hwnd != prev.window.hwnd || self.window.title != prev.window.title {
            lines.push(format!(
                "~ window changed: \"{}\" ({})",
                truncate_str(&self.window.title, 60),
                self.window.process_name
            ));
        }

        // Multiset by fingerprint: duplicate-labelled rows (two
        // "Download" buttons, chat list items) must each consume one
        // previous twin, or a second identical row appearing/vanishing
        // diffs as no change at all.
        let mut prev_map: HashMap<String, Vec<&UiNode>> = HashMap::new();
        for n in &prev.nodes {
            prev_map.entry(n.fingerprint()).or_default().push(n);
        }

        let mut added = Vec::new();
        let mut changed = Vec::new();
        for node in &self.nodes {
            let fp = node.fingerprint();
            let old = prev_map.get_mut(&fp).and_then(|twins| {
                if twins.is_empty() {
                    None
                } else {
                    // Prefer the twin at the same point, else any twin.
                    let at = twins
                        .iter()
                        .position(|t| t.rect == node.rect)
                        .unwrap_or(0);
                    Some(twins.remove(at))
                }
            });
            if let Some(old) = old {
                if !node.is_protected && node.value != old.value {
                    if let Some(v) = &node.value {
                        changed.push(format!(
                            "~ {} {} \"{}\" val=\"{}\"",
                            node.id,
                            node.role,
                            truncate_str(&node.name, 32),
                            truncate_str(v, 32)
                        ));
                    }
                } else if node.state != old.state {
                    if let Some(s) = &node.state {
                        changed.push(format!(
                            "~ {} {} \"{}\" ({})",
                            node.id,
                            node.role,
                            truncate_str(&node.name, 32),
                            s
                        ));
                    }
                } else if node.has_focus && !old.has_focus {
                    changed.push(format!(
                        "~ focused {} {} \"{}\"",
                        node.id,
                        node.role,
                        truncate_str(&node.name, 32)
                    ));
                }
            } else if node.is_interactive() || !node.name.is_empty() {
                added.push(format!(
                    "+ {} {} \"{}\"",
                    node.id,
                    node.role,
                    truncate_str(&node.name, 96)
                ));
            }
        }

        let removed_count: usize = prev_map.values().map(|twins| twins.len()).sum();

        for a in added.into_iter().take(6) {
            lines.push(a);
        }
        for c in changed.into_iter().take(4) {
            lines.push(c);
        }
        if removed_count > 0 && lines.is_empty() && removed_count >= 2 {
            lines.push(format!("- {} elements disappeared", removed_count));
        }

        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }


    /// Enabled interactive nodes whose name matches `name` exactly
    /// (case-insensitive). A disabled twin cannot be clicked, so it
    /// must not make the one enabled control look ambiguous.
    pub fn exact_name_candidates(&self, name: &str) -> Vec<&UiNode> {
        let q = name.trim();
        if q.is_empty() {
            return Vec::new();
        }
        self.nodes
            .iter()
            .filter(|n| n.is_interactive() && n.is_enabled && n.name.trim().eq_ignore_ascii_case(q))
            .collect()
    }

    /// When `name` matches several interactive controls exactly, the error
    /// the planner must see instead of a guess: every candidate with its
    /// id, ancestor, `dup i/n` position and coordinates. `None` when the
    /// name is unique or absent. Visual grounding must not resolve this —
    /// identical labels are indistinguishable in pixels too.
    pub fn ambiguous_name_error(&self, name: &str) -> Option<String> {
        // Co-located twins are one click point, not an ambiguity.
        let mut cands: Vec<&UiNode> = Vec::new();
        for cand in self.exact_name_candidates(name) {
            let (cx, cy) = cand.center();
            if cand.rect.is_empty() || !cands.iter().any(|k: &&UiNode| {
                let (kx, ky) = k.center();
                (kx as i64 - cx as i64).abs() <= 4 && (ky as i64 - cy as i64).abs() <= 4
            }) {
                cands.push(cand);
            }
        }
        if cands.len() < 2 {
            return None;
        }
        let total = cands.len();
        let mut out = String::with_capacity(160 + total.saturating_mul(96));
        let _ = write!(
            out,
            "Ambiguous target \"{}\": {total} controls share this exact name. Do not click by name or by visual guess; pick the exact id using ancestor/position, or ask which one:",
            name.trim()
        );
        for (i, n) in cands.iter().enumerate() {
            let (cx, cy) = n.center();
            let _ = write!(out, "\n- {} {} \"", n.id, n.role);
            write_truncated(&mut out, &n.name, 48);
            let _ = write!(out, "\" dup {}/{total}", i + 1);
            if let Some(anc) = n.ancestor.as_deref().filter(|a| !a.is_empty()) {
                out.push_str(" in=\"");
                write_truncated(&mut out, anc, 36);
                out.push('"');
            }
            if let Some(dlg) = n.dialog_title.as_deref().filter(|d| !d.is_empty()) {
                out.push_str(" dlg=\"");
                write_truncated(&mut out, dlg, 36);
                out.push('"');
            }
            if let Some(layer) = n.layer {
                let _ = write!(out, " [{}]", layer.tag());
            }
            let _ = write!(out, " @({cx},{cy})");
        }
        Some(out)
    }

    pub fn find_node(&self, id: Option<&str>, name: Option<&str>) -> Option<&UiNode> {
        // Single allocation-free pass: every fallback candidate is recorded
        // in node order, then the original priority order decides. All
        // comparisons are `eq_ignore_ascii_case` / byte-window contains —
        // no per-node `to_ascii_lowercase()` allocation, no re-scans.
        // An empty id is no identity: it must never match an id-less
        // control (the first one in the snapshot would be clicked).
        let id_trim = id.map(str::trim).filter(|i| !i.is_empty());
        let q = name.map(str::trim).filter(|n| !n.is_empty());
        // Loose contains matching is only reachable with no stale ID and a
        // query of at least 3 chars; skip its cost otherwise.
        let loose_ok = q.is_some_and(|q| {
            !id_trim.is_some_and(|i| !i.is_empty()) && q.chars().take(3).count() >= 3
        });
        let explorer = self.window.process_name.eq_ignore_ascii_case("explorer.exe");

        let mut by_id: Option<&UiNode> = None;
        // Exact interactive name matches: first, plus whether a second
        // exists (duplicate refusal / no name-over-ID override).
        let mut exact: Option<&UiNode> = None;
        let mut exact_dup = false;
        // Every fallback tier also tracks whether a second candidate at
        // a different point exists: first-match luck in any tier can
        // click the wrong control, so ambiguity refuses at every tier.
        let mut exact_any: Option<&UiNode> = None;
        let mut exact_any_dup = false;
        let mut explorer_cell: Option<&UiNode> = None;
        let mut explorer_dup = false;
        let mut contains_interactive: Option<&UiNode> = None;
        let mut contains_interactive_dup = false;
        let mut contains_any: Option<&UiNode> = None;
        let mut contains_any_dup = false;
        let far = |a: &UiNode, b: &UiNode| {
            // An empty rect is an unknown point, never the same point.
            if a.rect.is_empty() || b.rect.is_empty() {
                return true;
            }
            let (ax, ay) = a.center();
            let (bx, by) = b.center();
            (ax as i64 - bx as i64).abs() > 4 || (ay as i64 - by as i64).abs() > 4
        };

        for node in &self.nodes {
            if by_id.is_none() {
                if let Some(want) = id_trim {
                    if node.id.eq_ignore_ascii_case(want) {
                        by_id = Some(node);
                        // No usable name, or the name already agrees with the
                        // ID's node: the ID decides, nothing later can change it.
                        match q {
                            None => return by_id,
                            Some(q) if q.eq_ignore_ascii_case(node.name.trim()) => return by_id,
                            // Duplicate exact names already seen: the name
                            // can never override this ID.
                            Some(_) if exact_dup => return by_id,
                            _ => {}
                        }
                    }
                }
            }
            let Some(q) = q else { continue };
            // Enabled only: a disabled twin (greyed tab X beside the
            // live window X) cannot be clicked and must not refuse
            // the one actionable control as "ambiguous". A lone
            // disabled match still surfaces via `exact_any` below,
            // where press-time verification reports it disabled.
            if node.is_interactive() && node.is_enabled && node.name.trim().eq_ignore_ascii_case(q) {
                if exact.is_none() {
                    exact = Some(node);
                } else if far(exact.unwrap(), node) {
                    // Co-located twins share one click point and are
                    // not ambiguous; only a twin at a different point
                    // (tab X vs window X) refuses.
                    exact_dup = true;
                    // Decided either way: with an ID hit the override needs a
                    // unique name (refused), without any ID the duplicate
                    // itself refuses. A not-yet-seen ID could still win, so
                    // only stop when no ID can appear later.
                    if by_id.is_some() {
                        return by_id;
                    }
                    if id_trim.is_none() {
                        return None;
                    }
                }
            }
            if node.name.trim().eq_ignore_ascii_case(q)
                || node.automation_id.trim().eq_ignore_ascii_case(q)
            {
                match exact_any {
                    None => exact_any = Some(node),
                    Some(first) if far(first, node) => exact_any_dup = true,
                    _ => {}
                }
            }
            // Windows 11 File Explorer exposes filenames inside
            // `edit "Name" val="TargetFolder"` cells rather than `node.name`.
            if explorer
                && node.role == "edit"
                && node.name.trim().eq_ignore_ascii_case("Name")
                && node
                    .value
                    .as_deref()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case(q))
            {
                match explorer_cell {
                    None => explorer_cell = Some(node),
                    Some(first) if far(first, node) => explorer_dup = true,
                    _ => {}
                }
            }
            if loose_ok && contains_ascii_ci(&node.name, q) {
                match contains_any {
                    None => contains_any = Some(node),
                    Some(first) if far(first, node) => contains_any_dup = true,
                    _ => {}
                }
                // Enabled only, like the exact tier: a disabled loose
                // twin cannot be clicked and must not refuse the one
                // actionable match. A lone disabled match still
                // surfaces via `contains_any` below.
                if node.is_interactive() && node.is_enabled {
                    match contains_interactive {
                        None => contains_interactive = Some(node),
                        Some(first) if far(first, node) => contains_interactive_dup = true,
                        _ => {}
                    }
                }
            }
        }

        if let Some(node) = by_id {
            // Models sometimes pair the right name with a neighbour's ID.
            // Trust the name when it is exactly one other control's.
            if let Some(q) = q {
                if !q.eq_ignore_ascii_case(node.name.trim()) && !exact_dup {
                    if let Some(only) = exact {
                        return Some(only);
                    }
                }
            }
            return Some(node);
        }
        // Exact interactive match must be unique: duplicate names (tab X vs
        // window X both "Close") refuse instead of first-match luck — even
        // when a looser fallback below would have matched.
        if exact_dup {
            return None;
        }
        if let Some(node) = exact {
            return Some(node);
        }
        if q.is_none() {
            return None;
        }
        if let Some(node) = exact_any {
            return if exact_any_dup { None } else { Some(node) };
        }
        if let Some(node) = explorer_cell {
            return if explorer_dup { None } else { Some(node) };
        }
        // A stale ID means the window changed, and "1" is part of many
        // names. Guessing in either case can click something in the wrong
        // app (`loose_ok` already gated the contains candidates). A
        // loose query matching several controls ("Download" in both
        // "Download PDF" and "Download DOCX") refuses the same way.
        if contains_interactive.is_some() {
            return if contains_interactive_dup {
                None
            } else {
                contains_interactive
            };
        }
        if contains_any_dup {
            return None;
        }
        contains_any
    }
}

/// Allocation-free ASCII-case-insensitive substring test, equivalent to
/// `haystack.to_ascii_lowercase().contains(&needle.to_ascii_lowercase())`
/// for valid UTF-8 inputs (ASCII bytes never occur inside a multi-byte
/// char, and non-ASCII bytes compare exactly in both forms).
pub(crate) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let (hay, needle) = (haystack.as_bytes(), needle.as_bytes());
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    hay.windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// ASCII-case-insensitive whole-word/phrase search: the match must
/// not be flanked by alphanumeric bytes, so "send" matches
/// "Send now" and "Send…" but not "Sender". Allocation-free.
pub(crate) fn contains_word_ci(haystack: &str, needle: &str) -> bool {
    let (hay, needle) = (haystack.as_bytes(), needle.as_bytes());
    if needle.is_empty() || needle.len() > hay.len() {
        return false;
    }
    hay.windows(needle.len()).enumerate().any(|(i, w)| {
        w.eq_ignore_ascii_case(needle)
            && (i == 0 || !hay[i - 1].is_ascii_alphanumeric())
            && (i + needle.len() == hay.len()
                || !hay[i + needle.len()].is_ascii_alphanumeric())
    })
}

/// Borrowed map key hashed/compared ASCII-case-insensitively, so grouping
/// by name needs no lowercased copy. Non-ASCII bytes hash/compare exactly,
/// matching `to_ascii_lowercase` key semantics.
#[derive(Clone, Copy)]
struct CiStr<'a>(&'a str);

impl PartialEq for CiStr<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(other.0)
    }
}
impl Eq for CiStr<'_> {}
impl std::hash::Hash for CiStr<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // Length first so e.g. "ab" and "a\0b"-style splits cannot collide
        // into the same bucket stream as a different key.
        state.write_usize(self.0.len());
        let mut buf = [0u8; 32];
        for chunk in self.0.as_bytes().chunks(buf.len()) {
            for (dst, src) in buf.iter_mut().zip(chunk) {
                *dst = src.to_ascii_lowercase();
            }
            state.write(&buf[..chunk.len()]);
        }
    }
}

/// Writes `truncate_str(s, max_chars)` straight into `out`, no temporary.
fn write_truncated(out: &mut String, s: &str, max_chars: usize) {
    // Original semantics: control chars become spaces, then trim, then cap
    // at `max_chars` chars with a trailing ellipsis. Trimming the cleaned
    // text removes exactly the leading/trailing control-or-whitespace
    // chars of the original.
    let trimmed = s.trim_matches(|c: char| c.is_control() || c.is_whitespace());
    if trimmed.chars().take(max_chars.saturating_add(1)).count() <= max_chars {
        out.extend(trimmed.chars().map(|c| if c.is_control() { ' ' } else { c }));
    } else {
        out.extend(
            trimmed
                .chars()
                .take(max_chars.saturating_sub(1))
                .map(|c| if c.is_control() { ' ' } else { c }),
        );
        out.push('…');
    }
}

pub fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars.saturating_mul(4)));
    write_truncated(&mut out, s, max_chars);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exact_unique_name_beats_a_mismatched_id() {
        let button = |id: &str, name: &str| UiNode {
            id: id.into(), role: "btn".into(), name: name.into(),
            actions: vec![UiAction::Invoke], is_enabled: true, ..Default::default()
        };
        let snap = UiSnapshot {
            nodes: vec![button("e10", "7"), button("e12", "9"), button("e20", "Open"), button("e21", "Open")],
            ..Default::default()
        };
        let found = |id, name| snap.find_node(Some(id), Some(name)).unwrap().id.as_str();
        assert_eq!(found("e12", "7"), "e10");
        assert_eq!(found("e12", "9"), "e12");
        // No match, or several, leaves the ID in charge.
        assert_eq!(found("e12", "nine"), "e12");
        assert_eq!(found("e21", "Open"), "e21");
        assert_eq!(found("e12", "Open"), "e12");
    }

    #[test]
    fn a_stale_id_never_falls_back_to_a_loose_name_match() {
        let snap = UiSnapshot {
            nodes: vec![UiNode {
                id: "e1".into(), role: "btn".into(), name: "Desktop - claude - 213x62".into(),
                actions: vec![UiAction::Invoke], is_enabled: true, ..Default::default()
            }],
            ..Default::default()
        };
        assert!(snap.find_node(Some("e32"), Some("1")).is_none());
        assert!(snap.find_node(Some("e32"), Some("claude")).is_none());
        assert!(snap.find_node(None, Some("1")).is_none());
        assert!(snap.find_node(None, Some("claude")).is_some());
        assert!(snap.find_node(Some("e32"), Some("desktop - claude - 213x62")).is_some());
    }

    #[test]
    fn compact_prompt_is_concise_and_diffs_cleanly() {
        let snap1 = UiSnapshot {
            window: WindowInfo {
                hwnd: 1,
                title: "Calculator".into(),
                process_name: "CalculatorApp.exe".into(),
                rect: Rect { left: 0, top: 0, right: 320, bottom: 500 },
                ..Default::default()
            },
            open_windows: vec![],
            browser_tabs: vec![],
            nodes: vec![
                UiNode {
                    id: "e1".into(),
                    role: "btn".into(),
                    name: "Seven".into(),
                    automation_id: "num7Button".into(),
                    rect: Rect { left: 10, top: 200, right: 80, bottom: 250 },
                    actions: vec![UiAction::Invoke],
                    is_enabled: true,
                    runtime_id: vec![1],
                    ..Default::default()
                },
                UiNode {
                    id: "e2".into(),
                    role: "text".into(),
                    name: "Display is 0".into(),
                    automation_id: "CalculatorResults".into(),
                    value: Some("0".into()),
                    rect: Rect { left: 10, top: 60, right: 300, bottom: 120 },
                    is_enabled: true,
                    runtime_id: vec![2],
                    ..Default::default()
                },
            ],
            captured_ms: 12,
            is_sparse: false,
            ..Default::default()
        };

        let prompt = snap1.to_compact_prompt(50);
        assert!(prompt.contains("WIN: \"Calculator\""));
        assert!(prompt.contains("e1 btn \"Seven\" @(45,225) [inv]"));
        assert!(prompt.len() < 400);

        let mut snap2 = snap1.clone();
        snap2.nodes[1].value = Some("7".into());
        let diff = snap2.diff_from(&snap1).expect("should produce diff");
        assert!(diff.contains("val=\"7\""));
    }

    #[test]
    fn prompt_renders_browser_tabs_and_hides_own_bua_dive_window() {
        let snap = UiSnapshot {
            window: WindowInfo {
                hwnd: 10,
                title: "Main: (39) lofi music - YouTube".into(),
                process_name: "Dia.exe".into(),
                rect: Rect { left: 0, top: 0, right: 1920, bottom: 1080 },
                is_foreground: true,
                ..Default::default()
            },
            open_windows: vec![
                WindowInfo {
                    hwnd: 10,
                    title: "Main: (39) lofi music - YouTube".into(),
                    process_name: "Dia.exe".into(),
                    ..Default::default()
                },
                WindowInfo {
                    hwnd: 99,
                    title: "BUA Dive".into(),
                    process_name: "buadive.exe".into(),
                    ..Default::default()
                },
            ],
            browser_tabs: vec![
                BrowserTab {
                    title: "WhatsApp".into(),
                    is_selected: false,
                    hwnd: 10,
                    process_name: "Dia.exe".into(),
                },
                BrowserTab {
                    title: "(39) lofi music".into(),
                    is_selected: true,
                    hwnd: 10,
                    process_name: "Dia.exe".into(),
                },
            ],
            nodes: vec![],
            captured_ms: 8,
            is_sparse: false,
            ..Default::default()
        };
        let prompt = snap.to_compact_prompt(50);
        assert!(!prompt.contains("\"BUA Dive\""));
        assert!(prompt.contains("TABS: [\"WhatsApp\", \"*ACTIVE* (39) lofi music\"]"));
        assert!(crate::score_browser_tab_match("WhatsApp", &["whatsapp".into()]) >= 90);
        assert!(crate::score_browser_tab_match("(39) lofi music", &["lofi music".into()]) >= 70);
        if cfg!(windows) {
            assert!(crate::is_browser_process("Dia.exe"));
            assert!(!crate::is_browser_process("msedgewebview2.exe"));
        }

        let r1 = Rect { left: 100, top: 100, right: 200, bottom: 160 };
        let r2 = Rect { left: 150, top: 120, right: 260, bottom: 200 };
        let r3 = Rect { left: 300, top: 300, right: 350, bottom: 350 };
        assert_eq!(r1.area(), 6000);
        assert!(r1.contains_point(150, 130));
        assert!(!r1.contains_point(99, 130));
        assert!(r1.intersects(&r2));
        assert!(!r1.intersects(&r3));
    }

    #[test]
    fn verify_live_target_catches_reordered_morphed_and_protected_controls() {
        let r = Rect { left: 100, top: 100, right: 180, bottom: 140 };
        assert_eq!(
            verify_live_target("btn", "Save", r, "btn", "Save", r, true, false, false),
            TargetVerification::Matched { center: (140, 120) }
        );
        // Moving/reordering list shifts target far away -> stale_target
        let shifted = Rect { left: 100, top: 240, right: 180, bottom: 280 };
        assert!(matches!(
            verify_live_target("btn", "Save", r, "btn", "Save", shifted, true, false, false),
            TargetVerification::StaleTarget { .. }
        ));
        // Button morphed into Delete -> stale_target with destructive note
        match verify_live_target("btn", "Archive", r, "btn", "Delete forever", r, true, false, false) {
            TargetVerification::StaleTarget { reason } => assert!(reason.contains("destructive")),
            other => panic!("expected StaleTarget, got {:?}", other),
        }
        // Password field -> ProtectedField
        assert!(matches!(
            verify_live_target("edit", "Password", r, "edit", "Password", r, true, false, true),
            TargetVerification::ProtectedField { .. }
        ));
    }

    #[test]
    fn verify_live_target_extreme_rects_do_not_overflow() {
        // Offscreen/minimized UIA rects carry extreme coordinates; the
        // centre distance must widen before subtracting.
        let far = Rect { left: i32::MIN, top: i32::MIN, right: i32::MIN + 80, bottom: i32::MIN + 40 };
        let near = Rect { left: i32::MAX - 80, top: i32::MAX - 40, right: i32::MAX, bottom: i32::MAX };
        assert!(matches!(
            verify_live_target("btn", "Save", far, "btn", "Save", near, true, false, false),
            TargetVerification::StaleTarget { .. }
        ));
        assert_eq!(far.width(), 80);
        assert_eq!(near.center(), (i32::MAX - 40, i32::MAX - 20));
    }

    #[test]
    fn rect_center_stays_inside_half_open_rect_on_negative_monitors() {
        // The centre is the glide/click point. Truncating division
        // rounds a negative odd sum toward zero, putting the centre
        // of a 1px control on a left/upper monitor on its exclusive
        // right/bottom edge — the neighbouring control's first pixel.
        for rect in [
            Rect { left: -1, top: -1, right: 0, bottom: 0 },
            Rect { left: -1801, top: -901, right: -1800, bottom: -900 },
            Rect { left: -3, top: -3, right: 0, bottom: 0 },
        ] {
            let (x, y) = rect.center();
            assert!(rect.contains_point(x, y), "centre ({x},{y}) outside {rect:?}");
        }
        assert_eq!(Rect { left: -1, top: -1, right: 0, bottom: 0 }.center(), (-1, -1));
    }

    #[test]
    fn layer_first_prompt_prioritizes_overlays_and_redacts_protected_fields() {
        let snap = UiSnapshot {
            window: WindowInfo {
                hwnd: 7,
                title: "Account Settings".into(),
                process_name: "chrome.exe".into(),
                rect: Rect { left: 0, top: 0, right: 1280, bottom: 800 },
                ..Default::default()
            },
            nodes: vec![
                UiNode {
                    id: "e1".into(),
                    role: "btn".into(),
                    name: "Save".into(),
                    rect: Rect { left: 10, top: 10, right: 90, bottom: 40 },
                    actions: vec![UiAction::Invoke],
                    is_enabled: true,
                    ..Default::default()
                },
                UiNode {
                    id: "e2".into(),
                    role: "edit".into(),
                    name: "Password".into(),
                    value: Some("super-secret-123".into()),
                    rect: Rect { left: 10, top: 50, right: 200, bottom: 80 },
                    actions: vec![UiAction::Value],
                    is_enabled: true,
                    is_protected: true,
                    ..Default::default()
                },
                UiNode {
                    id: "e3".into(),
                    role: "btn".into(),
                    name: String::new(),
                    help: Some("Export CSV".into()),
                    ancestor: Some("Toolbar".into()),
                    rect: Rect { left: 220, top: 10, right: 250, bottom: 40 },
                    actions: vec![UiAction::Invoke],
                    is_enabled: true,
                    ..Default::default()
                },
                UiNode {
                    id: "e4".into(),
                    role: "btn".into(),
                    name: "Confirm Save".into(),
                    layer: Some(UiLayer::Dialog),
                    dialog_title: Some("Confirm changes".into()),
                    rect: Rect { left: 400, top: 300, right: 520, bottom: 340 },
                    actions: vec![UiAction::Invoke],
                    is_enabled: true,
                    ..Default::default()
                },
            ],
            captured_ms: 9,
            is_sparse: false,
            ..Default::default()
        };

        let prompt = snap.to_compact_prompt(20);
        let dlg_pos = prompt.find("[dialog] e4").expect("dialog control must appear");
        let base_pos = prompt.find("e1 btn \"Save\"").expect("base control must appear");
        assert!(dlg_pos < base_pos, "dialog layer must be listed before base controls:\n{prompt}");
        assert!(prompt.contains("help=\"Export CSV\""), "{prompt}");
        assert!(prompt.contains("in=\"Toolbar\""), "{prompt}");
        assert!(prompt.contains("val=\"[PROTECTED]\""), "{prompt}");
        assert!(!prompt.contains("super-secret-123"), "secret leaked in prompt:\n{prompt}");

        let excluded = UiSnapshot {
            is_excluded_window: true,
            ..snap
        };
        let blocked = excluded.to_compact_prompt(20);
        assert!(blocked.contains("EXCLUDED PRIVACY APP"));
        assert!(!blocked.contains("Confirm Save"));
    }

    #[test]
    fn find_node_resolves_explorer_name_cell_values_without_touching_browser_edits() {
        let explorer = UiSnapshot {
            window: WindowInfo {
                hwnd: 10,
                title: "buadive-drag-demo - File Explorer".into(),
                process_name: "explorer.exe".into(),
                ..Default::default()
            },
            nodes: vec![
                UiNode {
                    id: "e41".into(),
                    role: "edit".into(),
                    name: "Name".into(),
                    value: Some("TargetFolder".into()),
                    is_enabled: true,
                    ..Default::default()
                },
                UiNode {
                    id: "e46".into(),
                    role: "edit".into(),
                    name: "Name".into(),
                    value: Some("alpha.txt".into()),
                    is_enabled: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(explorer.find_node(None, Some("TargetFolder")).map(|n| n.id.as_str()), Some("e41"));
        assert_eq!(explorer.find_node(None, Some("alpha.txt")).map(|n| n.id.as_str()), Some("e46"));

        let browser = UiSnapshot {
            window: WindowInfo {
                hwnd: 20,
                title: "Search - Dia".into(),
                process_name: "Dia.exe".into(),
                ..Default::default()
            },
            nodes: vec![UiNode {
                id: "e5".into(),
                role: "edit".into(),
                name: "Search".into(),
                value: Some("TargetFolder".into()),
                is_enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(browser.find_node(None, Some("TargetFolder")).is_none());
    }
    #[test]
    fn duplicates_carry_ancestor_and_dup_position_and_ambiguous_error_lists_candidates() {
        let btn = |id: &str, anc: &str, x: i32| UiNode {
            id: id.into(), role: "btn".into(), name: "Close".into(),
            ancestor: Some(anc.into()),
            rect: Rect { left: x, top: 0, right: x + 20, bottom: 20 },
            actions: vec![UiAction::Invoke], is_enabled: true, ..Default::default()
        };
        let snap = UiSnapshot {
            nodes: vec![btn("e1", "Tab strip", 0), btn("e2", "Window chrome", 100),
                UiNode { id: "e3".into(), role: "btn".into(), name: "Save".into(),
                    actions: vec![UiAction::Invoke], is_enabled: true, ..Default::default() }],
            is_sparse: true,
            ..Default::default()
        };
        let prompt = snap.to_compact_prompt(10);
        assert!(prompt.contains("e1 btn \"Close\" in=\"Tab strip\" dup 1/2"), "{prompt}");
        assert!(prompt.contains("e2 btn \"Close\" in=\"Window chrome\" dup 2/2"), "{prompt}");
        assert!(!prompt.contains("dup 1/1"), "{prompt}");
        // Text-only variant never offers a screenshot.
        let text_only = snap.to_compact_prompt_with(10, false);
        assert!(!text_only.contains("screenshot"), "{text_only}");
        assert!(prompt.contains("screenshot"), "{prompt}");

        let err = snap.ambiguous_name_error("close").expect("duplicates are ambiguous");
        assert!(err.contains("2 controls"), "{err}");
        assert!(err.contains("e1") && err.contains("Tab strip") && err.contains("dup 1/2"), "{err}");
        assert!(err.contains("e2") && err.contains("Window chrome") && err.contains("dup 2/2"), "{err}");
        assert!(snap.ambiguous_name_error("Save").is_none());
        assert!(snap.ambiguous_name_error("Missing").is_none());
        assert!(snap.find_node(None, Some("Close")).is_none(), "never first-match luck");
    }

    #[test]
    fn find_node_single_pass_keeps_priority_and_duplicate_refusal() {
        let node = |id: &str, role: &str, name: &str, auto: &str, interactive: bool| UiNode {
            id: id.into(),
            role: role.into(),
            name: name.into(),
            automation_id: auto.into(),
            actions: if interactive { vec![UiAction::Invoke] } else { vec![] },
            is_enabled: true,
            ..Default::default()
        };
        // Contains candidates precede the exact match; exact still wins.
        // A non-interactive exact-name row precedes the interactive one;
        // the interactive exact still wins over exact-any.
        let snap = UiSnapshot {
            nodes: vec![
                node("e1", "text", "Save document now", "", false),
                node("e2", "text", "SAVE", "", false),
                node("e3", "btn", "Save", "", true),
                node("e4", "text", "Other", "saveButton", false),
            ],
            ..Default::default()
        };
        assert_eq!(snap.find_node(None, Some(" save ")).map(|n| n.id.as_str()), Some("e3"));
        // Automation-id exact (case-insensitive) beats loose contains.
        assert_eq!(snap.find_node(None, Some("SAVEBUTTON")).map(|n| n.id.as_str()), Some("e4"));
        // Loose contains prefers interactive over an earlier text row.
        let snap = UiSnapshot {
            nodes: vec![
                node("e1", "text", "Open settings page", "", false),
                node("e2", "btn", "Settings", "", true),
            ],
            ..Default::default()
        };
        assert_eq!(snap.find_node(None, Some("SETT")).map(|n| n.id.as_str()), Some("e2"));
        // Duplicate exact interactive names refuse even though exact-any /
        // contains fallbacks exist, and even when the ID hit comes last
        // (then the ID, not a guessed duplicate, decides).
        let snap = UiSnapshot {
            nodes: vec![
                node("e1", "btn", "Close", "", true),
                node("e2", "btn", "CLOSE", "", true),
                node("e3", "text", "Close all", "", false),
                node("e9", "btn", "Keep", "", true),
            ],
            ..Default::default()
        };
        assert!(snap.find_node(None, Some("close")).is_none());
        assert_eq!(snap.find_node(Some("E9"), Some("close")).map(|n| n.id.as_str()), Some("e9"));
        // Stale ID: exact name still resolves, loose contains does not.
        assert_eq!(snap.find_node(Some("gone"), Some("Keep")).map(|n| n.id.as_str()), Some("e9"));
        assert!(snap.find_node(Some("gone"), Some("Kee")).is_none());
    }

    #[test]
    fn truncate_and_contains_match_lowercased_semantics() {
        assert_eq!(truncate_str("  hello\tworld  ", 64), "hello world");
        assert_eq!(truncate_str("\u{1}ab\u{2}", 64), "ab");
        assert_eq!(truncate_str("abcdef", 4), "abc…");
        assert_eq!(truncate_str("abcd", 4), "abcd");
        assert_eq!(truncate_str("ab", 0), "…");
        assert_eq!(truncate_str("  ", 0), "");
        assert!(contains_ascii_ci("Main: YouTube - Dia", "youtube"));
        assert!(contains_ascii_ci("Café MENU", "menu"));
        assert!(!contains_ascii_ci("Café", "cafe"));
        assert!(!contains_ascii_ci("ab", "abc"));
        assert!(contains_ascii_ci("ab", ""));
    }

    #[test]
    fn colocated_duplicates_collapse_but_real_duplicates_stay() {
        let node = |id: &str, role: &str, name: &str, x: i32, w: i32, interactive: bool| UiNode {
            id: id.into(),
            role: role.into(),
            name: name.into(),
            rect: Rect { left: x, top: 0, right: x + w, bottom: 24 },
            actions: if interactive { vec![UiAction::Invoke] } else { vec![] },
            is_enabled: true,
            ..Default::default()
        };
        // Chromium twin: wrapper btn + inner btn + text, same label/point.
        let kept = dedup_colocated_nodes(vec![
            node("e1", "btn", "Close", 100, 80, true),
            node("e2", "btn", " close ", 120, 40, true),
            node("e3", "text", "Close", 120, 40, false),
            // Genuine duplicate at a different point: always kept.
            node("e4", "btn", "Close", 900, 40, true),
            // Duplicate id: dropped.
            node("e4", "btn", "Other", 0, 40, true),
        ]);
        let ids: Vec<&str> = kept.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec!["e2", "e4"], "innermost interactive twin wins, far duplicate stays");
    }

    #[test]
    fn dedup_replacement_frees_the_replaced_id() {
        // e1 is replaced by its innermost twin e2; a later distinct
        // control reusing id e1 (snapshot ids are positional) must
        // not be dropped as a duplicate of a node no longer kept.
        let node = |id: &str, name: &str, x: i32, w: i32| UiNode {
            id: id.into(),
            role: "btn".into(),
            name: name.into(),
            rect: Rect { left: x, top: 0, right: x + w, bottom: 24 },
            actions: vec![UiAction::Invoke],
            is_enabled: true,
            ..Default::default()
        };
        let kept = dedup_colocated_nodes(vec![
            node("e1", "Close", 100, 80),
            node("e2", "Close", 120, 40),
            node("e1", "Save", 900, 40),
        ]);
        let ids: Vec<&str> = kept.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec!["e2", "e1"]);
    }

    #[test]
    fn every_fallback_tier_refuses_ambiguous_duplicates() {
        let node = |id: &str, role: &str, name: &str, x: i32, interactive: bool| UiNode {
            id: id.into(),
            role: role.into(),
            name: name.into(),
            rect: Rect { left: x, top: 0, right: x + 80, bottom: 24 },
            actions: if interactive { vec![UiAction::Invoke] } else { vec![] },
            is_enabled: true,
            ..Default::default()
        };
        // Loose contains matching two controls refuses.
        let snap = UiSnapshot {
            nodes: vec![
                node("e1", "btn", "Download PDF", 0, true),
                node("e2", "btn", "Download DOCX", 200, true),
            ],
            ..Default::default()
        };
        assert!(snap.find_node(None, Some("Download")).is_none());
        assert_eq!(snap.find_node(None, Some("Download PDF")).map(|n| n.id.as_str()), Some("e1"));
        // Exact non-interactive duplicates refuse; whitespace twins of an
        // exact interactive name are duplicates, not a first-match win.
        let snap = UiSnapshot {
            nodes: vec![
                node("e1", "text", "Status", 0, false),
                node("e2", "text", "Status", 200, false),
                node("e3", "btn", "Close ", 400, true),
                node("e4", "btn", "Close", 600, true),
            ],
            ..Default::default()
        };
        assert!(snap.find_node(None, Some("Status")).is_none());
        assert!(snap.find_node(None, Some("close")).is_none());
    }

    #[test]
    fn verify_live_target_rejects_morphed_icon_and_row_shift() {
        let r = Rect { left: 100, top: 100, right: 140, bottom: 124 };
        // Unnamed icon gained a destructive label at the same geometry.
        assert!(matches!(
            verify_live_target("btn", "", r, "btn", "Delete", r, true, false, false),
            TargetVerification::StaleTarget { .. }
        ));
        // Small control shifted one row: centre left the observed rect
        // even though the shift is under the 64px distance cap.
        let shifted = Rect { left: 100, top: 140, right: 140, bottom: 164 };
        assert!(matches!(
            verify_live_target("btn", "Save", r, "btn", "Save", shifted, true, false, false),
            TargetVerification::StaleTarget { .. }
        ));
        // Slight jitter inside the observed rect still matches.
        let jitter = Rect { left: 104, top: 102, right: 144, bottom: 126 };
        assert!(matches!(
            verify_live_target("btn", "Save", r, "btn", "Save", jitter, true, false, false),
            TargetVerification::Matched { .. }
        ));
    }

    #[test]
    fn verify_live_target_rejects_close_morph_and_size_morph_at_same_centre() {
        let r = Rect { left: 100, top: 100, right: 140, bottom: 124 };
        // Unnamed icon that gained a close/cancel-class label is a
        // different control even though "close" is not in the old
        // delete/send/pay vocabulary.
        for label in ["Close", "Cancel", "Discard changes", "Sign out", "Uninstall"] {
            assert!(
                matches!(
                    verify_live_target("btn", "", r, "btn", label, r, true, false, false),
                    TargetVerification::StaleTarget { .. }
                ),
                "unnamed -> {label} must be stale"
            );
        }
        // Same name/role/centre, but the rect ballooned 10x (a card
        // expanded over its neighbours) or shrank to a sliver: the
        // click point is the same, the control is not.
        let ballooned = Rect { left: -80, top: -8, right: 320, bottom: 232 };
        assert_eq!(ballooned.center(), r.center());
        assert!(matches!(
            verify_live_target("btn", "Save", r, "btn", "Save", ballooned, true, false, false),
            TargetVerification::StaleTarget { .. }
        ));
        let sliver = Rect { left: 118, top: 110, right: 122, bottom: 114 };
        assert_eq!(sliver.center(), r.center());
        assert!(matches!(
            verify_live_target("btn", "Save", r, "btn", "Save", sliver, true, false, false),
            TargetVerification::StaleTarget { .. }
        ));
        // Ordinary resize / DPI-scale growth still matches.
        let grown = Rect { left: 80, top: 88, right: 160, bottom: 136 };
        assert!(matches!(
            verify_live_target("btn", "Save", r, "btn", "Save", grown, true, false, false),
            TargetVerification::Matched { .. }
        ));
    }

    #[test]
    fn diff_counts_duplicate_twins() {
        let row = |id: &str, y: i32| UiNode {
            id: id.into(),
            role: "btn".into(),
            name: "Download".into(),
            rect: Rect { left: 0, top: y, right: 80, bottom: y + 24 },
            actions: vec![UiAction::Invoke],
            is_enabled: true,
            ..Default::default()
        };
        let prev = UiSnapshot { nodes: vec![row("e1", 0)], ..Default::default() };
        let curr = UiSnapshot { nodes: vec![row("e1", 0), row("e2", 40)], ..Default::default() };
        let diff = curr.diff_from(&prev).expect("second twin is an addition");
        assert!(diff.contains("+ e2"), "{diff}");
    }

    #[test]
    fn empty_id_nodes_are_not_duplicates_and_extreme_rects_do_not_overflow() {
        let node = |name: &str, x: i32| UiNode {
            id: String::new(), role: "btn".into(), name: name.into(),
            rect: Rect { left: x, top: 0, right: x + 40, bottom: 24 },
            actions: vec![UiAction::Invoke], is_enabled: true, ..Default::default()
        };
        // Distinct controls that happen to carry no id must both survive:
        // dropping by empty id hides clickable controls from the model.
        assert_eq!(dedup_colocated_nodes(vec![node("Save", 0), node("Open", 200)]).len(), 2);
        // Offscreen/minimized UIA rects can carry extreme coordinates.
        let extreme = Rect { left: i32::MAX - 10, top: i32::MIN, right: i32::MAX, bottom: i32::MIN + 20 };
        assert_eq!(extreme.width(), 10);
        assert_eq!(extreme.center(), (i32::MAX - 5, i32::MIN + 10));
        let inverted = Rect { left: i32::MAX, top: 0, right: i32::MIN, bottom: 10 };
        assert!(inverted.is_empty());
        assert_eq!(inverted.width(), 0);
    }

    #[test]
    fn exact_name_twins_at_the_same_point_are_not_ambiguous() {
        let btn = |id: &str, x: i32| UiNode {
            id: id.into(), role: "btn".into(), name: "Close".into(),
            rect: Rect { left: x, top: 0, right: x + 40, bottom: 24 },
            actions: vec![UiAction::Invoke], is_enabled: true, ..Default::default()
        };
        // Same click point: the point is never in doubt.
        let snap = UiSnapshot { nodes: vec![btn("e1", 900), btn("e2", 902)], ..Default::default() };
        assert_eq!(snap.find_node(None, Some("Close")).map(|n| n.id.as_str()), Some("e1"));
        // Genuine duplicates at different points still refuse.
        let snap = UiSnapshot { nodes: vec![btn("e1", 100), btn("e2", 900)], ..Default::default() };
        assert!(snap.find_node(None, Some("Close")).is_none());
    }

    #[test]
    fn empty_id_is_no_id_and_never_matches_an_id_less_control() {
        // An empty id is no identity (same rule as dedup/observe): a
        // model passing element_id:"" must not resolve to the first
        // id-less control in the snapshot and click it.
        let btn = |id: &str, name: &str, x: i32| UiNode {
            id: id.into(), role: "btn".into(), name: name.into(),
            rect: Rect { left: x, top: 0, right: x + 40, bottom: 24 },
            actions: vec![UiAction::Invoke], is_enabled: true, ..Default::default()
        };
        let snap = UiSnapshot {
            nodes: vec![btn("", "Delete", 0), btn("e2", "Save", 200)],
            ..Default::default()
        };
        assert!(snap.find_node(Some(""), None).is_none());
        assert!(snap.find_node(Some("  "), None).is_none());
        // With a name, empty id behaves as no id: the name decides.
        assert_eq!(
            snap.find_node(Some(""), Some("Save")).map(|n| n.id.as_str()),
            Some("e2")
        );
    }

    #[test]
    fn id_less_duplicates_render_distinct_dup_positions() {
        // Occurrence-counted, not id-looked-up: two id-less "Close"
        // twins must not both render `dup 1/2`.
        let btn = |x: i32| UiNode {
            id: String::new(), role: "btn".into(), name: "Close".into(),
            rect: Rect { left: x, top: 0, right: x + 40, bottom: 24 },
            actions: vec![UiAction::Invoke], is_enabled: true, ..Default::default()
        };
        let snap = UiSnapshot { nodes: vec![btn(100), btn(900)], ..Default::default() };
        let prompt = snap.to_compact_prompt(10);
        assert!(prompt.contains("dup 1/2"), "{prompt}");
        assert!(prompt.contains("dup 2/2"), "{prompt}");
    }

    #[test]
    fn huge_tree_strings_are_capped_and_prompt_stays_bounded() {
        let nodes: Vec<UiNode> = (0..5000)
            .map(|i| UiNode {
                id: format!("e{i}"),
                role: "btn".into(),
                name: "x".repeat(100_000),
                value: Some("y".repeat(100_000)),
                rect: Rect { left: i * 10, top: 0, right: i * 10 + 8, bottom: 20 },
                actions: vec![UiAction::Invoke],
                is_enabled: true,
                ..Default::default()
            })
            .collect();
        let kept = dedup_colocated_nodes(nodes);
        assert!(kept.iter().all(|n| n.name.chars().count() <= 512));
        assert!(kept.iter().all(|n| n.value.as_ref().unwrap().chars().count() <= 1024));
        let snap = UiSnapshot { nodes: kept, ..Default::default() };
        let started = std::time::Instant::now();
        let prompt = snap.to_compact_prompt(90);
        assert!(prompt.lines().count() < 100, "{}", prompt.lines().count());
        assert!(prompt.contains("more)"), "{prompt}");
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
    }

    #[test]
    fn rect_bounds_are_half_open_and_disabled_twins_do_not_refuse_the_live_one() {
        let r = Rect { left: 100, top: 100, right: 140, bottom: 124 };
        assert!(r.contains_point(139, 123));
        assert!(!r.contains_point(140, 110), "right edge is the neighbour");
        assert!(!r.contains_point(110, 124), "bottom edge is the neighbour");
        let touching = Rect { left: 140, top: 100, right: 180, bottom: 124 };
        assert!(!r.intersects(&touching), "sharing an edge is not overlap");

        let btn = |id: &str, x: i32, enabled: bool| UiNode {
            id: id.into(), role: "btn".into(), name: "Close".into(),
            rect: Rect { left: x, top: 0, right: x + 40, bottom: 24 },
            actions: vec![UiAction::Invoke], is_enabled: enabled, ..Default::default()
        };
        // Greyed tab X + live window X: only one is clickable.
        let snap = UiSnapshot { nodes: vec![btn("e1", 100, false), btn("e2", 900, true)], ..Default::default() };
        assert_eq!(snap.find_node(None, Some("Close")).map(|n| n.id.as_str()), Some("e2"));
        assert!(snap.ambiguous_name_error("Close").is_none());
        // Both live: still refuses.
        let snap = UiSnapshot { nodes: vec![btn("e1", 100, true), btn("e2", 900, true)], ..Default::default() };
        assert!(snap.find_node(None, Some("Close")).is_none());
    }

    #[test]
    fn destructive_morph_check_uses_word_boundaries_and_tiny_controls_get_slack() {
        let r = Rect { left: 100, top: 100, right: 180, bottom: 140 };
        // Unnamed icon that gained a benign label containing a
        // destructive substring is the same control, not a morph.
        for benign in ["Sender", "Enclose", "Payment history", "Buyers"] {
            assert!(
                matches!(
                    verify_live_target("btn", "", r, "btn", benign, r, true, false, false),
                    TargetVerification::Matched { .. }
                ),
                "{benign} must not read as destructive"
            );
        }
        for destructive in ["Send", "Close tab", "Sign out", "Delete…"] {
            assert!(
                matches!(
                    verify_live_target("btn", "", r, "btn", destructive, r, true, false, false),
                    TargetVerification::StaleTarget { .. }
                ),
                "{destructive} is a morph"
            );
        }
        // 2px icon re-measured at 7px (DPI rounding): same centre,
        // same label — not a size morph. A real balloon still is.
        let tiny = Rect { left: 139, top: 119, right: 141, bottom: 121 };
        let grown = Rect { left: 136, top: 116, right: 143, bottom: 123 };
        assert!(matches!(
            verify_live_target("btn", "Save", tiny, "btn", "Save", grown, true, false, false),
            TargetVerification::Matched { .. }
        ));
        let balloon = Rect { left: 0, top: 0, right: 280, bottom: 240 };
        assert!(matches!(
            verify_live_target("btn", "Save", r, "btn", "Save", balloon, true, false, false),
            TargetVerification::StaleTarget { .. }
        ));
    }

    #[test]
    fn dedup_never_lets_a_container_evict_the_button_it_wraps() {
        let container = UiNode {
            id: "e1".into(), role: "group".into(), name: "Close".into(),
            rect: Rect { left: 880, top: 0, right: 940, bottom: 40 },
            layer: Some(UiLayer::Dialog), is_enabled: true, ..Default::default()
        };
        let button = UiNode {
            id: "e2".into(), role: "btn".into(), name: "Close".into(),
            rect: Rect { left: 890, top: 5, right: 930, bottom: 35 },
            actions: vec![UiAction::Invoke], is_enabled: true, ..Default::default()
        };
        let kept = dedup_colocated_nodes(vec![container, button]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "e2", "the actionable twin survives");
    }

    #[test]
    fn loose_match_ignores_a_disabled_twin_like_the_exact_tier() {
        // Exact tier already refuses to let a disabled twin make the
        // enabled control ambiguous; the loose contains tier counted
        // the disabled twin, so "Download" refused although only one
        // Download control could actually be clicked.
        let node = |id: &str, name: &str, x: i32, enabled: bool| UiNode {
            id: id.into(),
            role: "btn".into(),
            name: name.into(),
            rect: Rect { left: x, top: 0, right: x + 80, bottom: 24 },
            actions: vec![UiAction::Invoke],
            is_enabled: enabled,
            ..Default::default()
        };
        let snap = UiSnapshot {
            nodes: vec![
                node("e1", "Download DOCX", 0, false),
                node("e2", "Download PDF", 200, true),
            ],
            ..Default::default()
        };
        assert_eq!(snap.find_node(None, Some("Download")).map(|n| n.id.as_str()), Some("e2"));
        // A lone disabled loose match still surfaces, so press-time
        // verification can report it disabled instead of "not found".
        let snap = UiSnapshot {
            nodes: vec![node("e1", "Download DOCX", 0, false)],
            ..Default::default()
        };
        assert_eq!(snap.find_node(None, Some("Download")).map(|n| n.id.as_str()), Some("e1"));
    }

    #[test]
    fn dedup_keeps_colocated_controls_with_different_role_or_state() {
        // Same label, same centre, but different actionable identity:
        // a checked toggle and a plain button (or checked vs
        // unchecked twins) are not one control. Collapsing them hid
        // the toggle state/role the planner must act on.
        let node = |id: &str, role: &str, state: Option<&str>| UiNode {
            id: id.into(),
            role: role.into(),
            name: "Wi-Fi".into(),
            rect: Rect { left: 100, top: 0, right: 180, bottom: 24 },
            actions: vec![UiAction::Invoke],
            state: state.map(str::to_string),
            is_enabled: true,
            ..Default::default()
        };
        let kept = dedup_colocated_nodes(vec![
            node("e1", "chk", Some("checked")),
            node("e2", "btn", None),
        ]);
        assert_eq!(kept.len(), 2, "chk and btn twins both survive: {kept:?}");
        let kept = dedup_colocated_nodes(vec![
            node("e1", "chk", Some("checked")),
            node("e2", "chk", Some("unchecked")),
        ]);
        assert_eq!(kept.len(), 2, "opposite-state twins both survive");
        // True twins (same role and state) still collapse.
        let kept = dedup_colocated_nodes(vec![
            node("e1", "chk", Some("checked")),
            node("e2", "chk", Some("checked")),
        ]);
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn prompt_announces_open_and_tab_truncation_and_bounds_raw_fields() {
        // OPEN shows 8 and TABS 12: silently dropping the rest reads
        // as "that window/tab is not open" and the planner reopens it.
        // Raw id/role/process fields from a foreign/helper snapshot
        // must not inject lines or blow the prompt budget either.
        let snap = UiSnapshot {
            window: WindowInfo { hwnd: 1, title: "Main".into(), process_name: "app".into(), ..Default::default() },
            open_windows: (0..20).map(|i| WindowInfo {
                hwnd: 100 + i, title: format!("Win {i}"),
                process_name: format!("proc{i}\nINJECTED {}", "x".repeat(500)),
                ..Default::default()
            }).collect(),
            browser_tabs: (0..20).map(|i| BrowserTab {
                title: format!("Tab {i}"), ..Default::default()
            }).collect(),
            nodes: vec![UiNode {
                id: format!("e1\nINJECTED {}", "y".repeat(500)),
                role: format!("btn\nINJECTED {}", "z".repeat(500)),
                name: "Go".into(), ..Default::default()
            }],
            ..Default::default()
        };
        let prompt = snap.to_compact_prompt(50);
        assert!(prompt.contains("+12 more"), "{prompt}");
        assert!(prompt.contains("+8 more"), "{prompt}");
        assert!(!prompt.contains("\nINJECTED"), "{prompt}");
        assert!(prompt.len() < 4000, "prompt {} bytes", prompt.len());
    }

    fn point_node(role: &str, name: &str, rect: Rect) -> UiNode {
        UiNode {
            role: role.into(),
            name: name.into(),
            rect,
            actions: if matches!(role, "btn" | "link" | "edit" | "item" | "menu") {
                vec![UiAction::Invoke]
            } else {
                Vec::new()
            },
            is_enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn point_identity_refuses_overlay_and_reorder_but_not_children_or_canvas() {
        let save = point_node("btn", "Save", Rect { left: 100, top: 100, right: 180, bottom: 140 });
        let (x, y) = save.center();
        // The control itself, its label child, and a wrapping pane.
        assert_eq!(validate_point_identity(Some(&save), Some(&save), x, y), PointValidation::Match);
        let label = point_node("text", "Save", Rect { left: 120, top: 110, right: 160, bottom: 130 });
        assert_eq!(validate_point_identity(Some(&save), Some(&label), x, y), PointValidation::Match);
        let pane = point_node("pane", "Toolbar", Rect { left: 0, top: 0, right: 800, bottom: 200 });
        assert_eq!(
            validate_point_identity(Some(&save), Some(&pane), x, y),
            PointValidation::NoConflict
        );
        // Canvas/sparse: no element at the point is not a refusal.
        assert_eq!(validate_point_identity(Some(&save), None, x, y), PointValidation::NoConflict);
        assert_eq!(validate_point_identity(None, None, x, y), PointValidation::NoConflict);
        // Overlay menu item / reordered row covering the centre:
        // positive evidence of a different interactive control.
        let delete = point_node("menu", "Delete", Rect { left: 90, top: 90, right: 220, bottom: 150 });
        assert!(matches!(
            validate_point_identity(Some(&save), Some(&delete), x, y),
            PointValidation::Refused { .. }
        ));
        // A small differently-named button inside a big card rect is
        // an overlay, not a label child.
        let card = point_node("btn", "Report", Rect { left: 0, top: 0, right: 400, bottom: 300 });
        let close = point_node("btn", "Close", Rect { left: 180, top: 130, right: 220, bottom: 170 });
        assert!(matches!(
            validate_point_identity(Some(&card), Some(&close), 200, 150),
            PointValidation::Refused { .. }
        ));
        // Same automation id wins over a relabel; same geometry with
        // the label dropped is the same icon.
        let mut by_id = save.clone();
        by_id.automation_id = "saveBtn".into();
        let mut relabelled = delete.clone();
        relabelled.automation_id = "SAVEBTN".into();
        assert_eq!(
            validate_point_identity(Some(&by_id), Some(&relabelled), x, y),
            PointValidation::Match
        );
        let icon = point_node("btn", "", save.rect);
        assert_eq!(validate_point_identity(Some(&save), Some(&icon), x, y), PointValidation::Match);
        // An answer whose rect excludes the point is no evidence.
        let elsewhere = point_node("btn", "Delete", Rect { left: 500, top: 500, right: 580, bottom: 540 });
        assert_eq!(
            validate_point_identity(Some(&save), Some(&elsewhere), x, y),
            PointValidation::NoConflict
        );
    }

    #[test]
    fn point_identity_refuses_protected_and_disabled_under_coordinate_clicks() {
        let mut password = point_node("edit", "Password", Rect { left: 0, top: 0, right: 200, bottom: 40 });
        password.is_protected = true;
        assert!(matches!(
            validate_point_identity(None, Some(&password), 100, 20),
            PointValidation::Refused { .. }
        ));
        let mut disabled = point_node("btn", "Submit", Rect { left: 0, top: 0, right: 200, bottom: 40 });
        disabled.is_enabled = false;
        assert!(matches!(
            validate_point_identity(None, Some(&disabled), 100, 20),
            PointValidation::Refused { .. }
        ));
        // A disabled cover over the intended control refuses too,
        // while an enabled coordinate point on a plain control is
        // the caller's consent decision, not an identity refusal.
        let save = point_node("btn", "Save", Rect { left: 0, top: 0, right: 200, bottom: 40 });
        assert!(matches!(
            validate_point_identity(Some(&save), Some(&disabled), 100, 20),
            PointValidation::Refused { .. }
        ));
        assert_eq!(
            validate_point_identity(None, Some(&save), 100, 20),
            PointValidation::NoConflict
        );
        // The intended control itself, disabled since the snapshot:
        // same name/role (or automation id) must not resurrect it
        // into a Match whose click is silently swallowed.
        let mut disabled_save = save.clone();
        disabled_save.is_enabled = false;
        assert!(matches!(
            validate_point_identity(Some(&save), Some(&disabled_save), 100, 20),
            PointValidation::Refused { .. }
        ));
        let mut by_id = save.clone();
        by_id.automation_id = "saveBtn".into();
        let mut disabled_by_id = disabled_save.clone();
        disabled_by_id.automation_id = "saveBtn".into();
        assert!(matches!(
            validate_point_identity(Some(&by_id), Some(&disabled_by_id), 100, 20),
            PointValidation::Refused { .. }
        ));
    }

    #[test]
    fn innermost_at_point_picks_the_control_not_its_container_or_neighbour() {
        let nodes = vec![
            point_node("pane", "Window", Rect { left: 0, top: 0, right: 800, bottom: 600 }),
            point_node("btn", "Save", Rect { left: 100, top: 100, right: 180, bottom: 140 }),
            point_node("text", "Save", Rect { left: 120, top: 110, right: 160, bottom: 130 }),
            point_node("btn", "Open", Rect { left: 180, top: 100, right: 260, bottom: 140 }),
            point_node("btn", "Ghost", Rect::default()),
        ];
        // Interactive beats the smaller label and the big container.
        assert_eq!(innermost_at_point(&nodes, 140, 120).map(|n| n.name.as_str()), Some("Save"));
        // Half-open edge: x=180 is Open's first pixel, not Save's last.
        assert_eq!(innermost_at_point(&nodes, 180, 120).map(|n| n.name.as_str()), Some("Open"));
        assert!(innermost_at_point(&nodes, 900, 900).is_none());
        // Negative multi-monitor coordinates resolve the same way.
        let left_monitor = vec![point_node(
            "btn",
            "Save",
            Rect { left: -1800, top: -900, right: -1720, bottom: -860 },
        )];
        assert_eq!(
            innermost_at_point(&left_monitor, -1760, -880).map(|n| n.name.as_str()),
            Some("Save")
        );
    }
}
