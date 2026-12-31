//! Single Desktop Execution Gate (DIVE2.md §3 & §4).
//!
//! Enforces strict safety & freshness invariants right before EVERY desktop action:
//! - Cancel-generation fencing (late responses from old generations can NEVER act)
//! - `(run_id, plan_revision, seq)` deduplication (streamed actions are NEVER replayed on final echo)
//! - Provider readiness gating (unknown/failed readiness holds desktop actions)
//! - Navigation invalidation barrier (element IDs from before navigation cannot dispatch until DOM refreshes)
//! - Window & target-identity binding checks
//! - Consequential-action authorization and zero-auto-retry protection (Send / Post / Purchase / Delete)

use buadive_providers::{is_consequential_step, is_navigation_tool};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ActionKey {
    pub run_id: String,
    pub plan_revision: u64,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowBinding {
    pub hwnd: isize,
    pub process_name: String,
    pub title: String,
}

impl WindowBinding {
    /// Fail closed: a binding with no identity matches nothing, and every
    /// identity field the binding carries must be present and equal on the
    /// live window. An empty live field is "unknown", never a match — the
    /// old any-empty-field-passes rule let a bound send run in whatever
    /// window happened to be foreground when the snapshot lost its title.
    pub fn matches(&self, current: &WindowBinding) -> bool {
        if self.hwnd == 0 && self.process_name.is_empty() && self.title.is_empty() {
            return false;
        }
        if self.hwnd != 0 && self.hwnd != current.hwnd {
            return false;
        }
        if !self.process_name.is_empty()
            && !self.process_name.eq_ignore_ascii_case(&current.process_name)
        {
            return false;
        }
        if !self.title.is_empty() && !self.title.eq_ignore_ascii_case(&current.title) {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone)]
pub struct DispatchCheck<'a> {
    pub key: ActionKey,
    pub action_cancel_generation: u64,
    pub current_cancel_generation: u64,
    pub action_dom_generation: u64,
    pub provider_ready: bool,
    /// Deterministic local/direct dispatch (no model output involved). Readiness
    /// of the provider must never block it; the probe runs in parallel instead.
    pub local_dispatch: bool,
    pub tool: &'a str,
    pub args: &'a Value,
    pub bound_window: Option<&'a WindowBinding>,
    pub current_window: Option<&'a WindowBinding>,
    /// Standalone explicit user authorization for this exact consequential action & target.
    pub consequential_authorized: bool,
}

pub(crate) const ZERO_RETRY_REASON: &str =
    "This send/post/delete action was already dispatched; inspect visible evidence instead of auto-retrying.";

pub(crate) const DUPLICATE_CLOSE_REASON: &str =
    "This plan already closed a tab/window; inspect the current screen and re-plan before closing another.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    Allow,
    RejectStaleGeneration {
        expected: u64,
        got: u64,
    },
    RejectStaleIntentGeneration {
        expected: u64,
        got: u64,
    },
    RejectDuplicate(ActionKey),
    HoldReadinessUnknown,
    HoldNavigationBarrier {
        reason: String,
    },
    RejectWindowChanged {
        expected: String,
        actual: String,
    },
    HoldAuthorizationRequired {
        reason: String,
    },
    HoldUncertainDelivery {
        reason: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct GateStats {
    pub allowed: usize,
    pub stale_rejected: usize,
    pub duplicate_rejected: usize,
    pub unauthorized_blocked: usize,
    pub navigation_held: usize,
    pub window_mismatch_rejected: usize,
}

/// Owns dispatch authorization, deduplication, generation fencing, and navigation barriers
/// for all local, streamed, and buffered desktop actions.
#[derive(Debug, Default)]
pub struct ExecutionGate {
    plan_revision: u64,
    dom_generation: u64,
    nav_dirty: bool,
    executed_keys: HashSet<ActionKey>,
    /// Consequential dispatches that really ran, for zero-retry:
    /// (run/tool/args identity, window hwnd; 0 = window unknown).
    /// Unknown matches any window — a missing snapshot cannot prove
    /// a different chat — while two known different windows stay
    /// distinct, so the same Send in another chat still runs.
    attempted_consequential: HashSet<(u64, isize)>,
    /// Runs that already dispatched a close in the current plan
    /// epoch. A second close in the same epoch was planned against
    /// the pre-close scene and would close whatever slid into
    /// place; it holds for a re-plan from fresh state. The epoch
    /// ends only at `begin_fresh_plan` (a planner turn that saw the
    /// post-close screen and report) — minting a dispatch revision
    /// for dedup (reflex confirm, local, reflex batch) is not a
    /// re-plan and must never reset the hold, which is exactly how
    /// a second close escaped through those paths.
    close_dispatched: HashSet<String>,
    stats: GateStats,
    chat_only: bool,
    allow_self: bool,
}

impl ExecutionGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_chat_only(&mut self, v: bool) { self.chat_only = v; }
    pub fn set_allow_self(&mut self, v: bool) { self.allow_self = v; }
    pub fn plan_revision(&self) -> u64 {
        self.plan_revision
    }

    /// Begin a fresh planner plan epoch: the planner has seen the
    /// current screen and the report of everything dispatched so
    /// far, so a close it plans now is judged against the live
    /// scene, not the pre-close one. This is the ONLY reset for
    /// the duplicate-close hold.
    pub fn begin_fresh_plan(&mut self) {
        self.close_dispatched.clear();
    }

    pub fn next_plan_revision(&mut self) -> u64 {
        self.plan_revision += 1;
        // Replay echoes only ever carry the current or previous revision;
        // older keys can never be presented again. Pruning keeps a
        // continuous-mode run's dedup set bounded instead of growing for
        // every action the run ever takes.
        let floor = self.plan_revision.saturating_sub(1);
        self.executed_keys.retain(|k| k.plan_revision >= floor);
        self.plan_revision
    }

    pub fn dom_generation(&self) -> u64 {
        self.dom_generation
    }

    pub fn stats(&self) -> &GateStats {
        &self.stats
    }

    /// Call whenever a fresh UIA DOM snapshot has been captured after a navigation.
    pub fn note_dom_refreshed(&mut self) {
        self.dom_generation += 1;
        self.nav_dirty = false;
    }

    /// Call immediately when Stop/Cancel fires to discard navigation state for aborted work.
    pub fn on_cancel(&mut self) {
        self.nav_dirty = false;
        self.plan_revision += 1;
    }

    /// Secondary monotonic fence checked right before native dispatch AND after any blocking lookup
    /// so queued or late provider tokens from a superseded intent generation can NEVER act (D4.1 §4).
    pub fn check_intent_generation(
        &mut self,
        action_intent_generation: u64,
        current_intent_generation: u64,
    ) -> GateVerdict {
        if action_intent_generation != current_intent_generation {
            self.stats.stale_rejected += 1;
            GateVerdict::RejectStaleIntentGeneration {
                expected: current_intent_generation,
                got: action_intent_generation,
            }
        } else {
            GateVerdict::Allow
        }
    }

    /// Checks whether an action with `(run_id, plan_revision, seq)` was already dispatched
    /// (used to skip re-executing streamed steps when the final turn response finishes!).
    pub fn already_executed(&self, key: &ActionKey) -> bool {
        self.executed_keys.contains(key)
    }

    /// Identity of a consequential dispatch for zero-auto-retry:
    /// run, canonical tool and canonical target arguments with
    /// planner bookkeeping stripped, so the same Send re-planned
    /// with a different expectation, name spelling, default flag
    /// or click-alias still counts as the same attempt. The window
    /// rides beside the hash (see `attempted_consequential`).
    fn consequential_base(run_id: &str, tool: &str, args: &Value) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        run_id.hash(&mut h);
        canonical_tool(tool).hash(&mut h);
        hash_args(tool, args, &mut h);
        h.finish()
    }

    /// The window a dispatch targets: the bound handle when
    /// recorded, else the live window, else 0 (unknown). Never the
    /// mutable title, so a renamed chat is still the same window.
    fn req_hwnd(bound_hwnd: Option<isize>, current_hwnd: Option<isize>) -> isize {
        bound_hwnd.filter(|hwnd| *hwnd != 0).or(current_hwnd).unwrap_or(0)
    }

    fn attempted_contains(&self, base: u64, hwnd: isize) -> bool {
        self.attempted_consequential.iter().any(|(marked_base, marked_hwnd)| {
            *marked_base == base && (*marked_hwnd == 0 || hwnd == 0 || *marked_hwnd == hwnd)
        })
    }

    fn attempted_insert(&mut self, req: &DispatchCheck<'_>) {
        let base = Self::consequential_base(&req.key.run_id, req.tool, req.args);
        let hwnd = Self::req_hwnd(
            req.bound_window.map(|w| w.hwnd),
            req.current_window.map(|w| w.hwnd),
        );
        self.attempted_consequential.insert((base, hwnd));
    }

    /// Marks carried into the run outcome so the next utterance in
    /// the same session inherits zero-retry: the gate is rebuilt
    /// per run, and a fresh gate forgot every dispatched Send, so
    /// a re-plan in the next run sent it again.
    pub(crate) fn consequential_marks(&self) -> Vec<(u64, isize)> {
        self.attempted_consequential.iter().copied().collect()
    }

    pub(crate) fn restore_consequential_marks(&mut self, marks: &[(u64, isize)]) {
        self.attempted_consequential.extend(marks.iter().copied());
    }

    /// Zero-retry hold for a step consent judged consequential,
    /// checked BEFORE any consent dialog is shown. Without this a
    /// re-planned Send looped consent -> approve -> gate hold ->
    /// re-plan -> consent, asking the user to approve an action
    /// that can never dispatch again. Same identity as the gate
    /// verdict, so pre-check and verdict can never disagree; the
    /// caller must treat `Some` as the final hold (recovery note,
    /// no dialog, no dispatch) rather than re-checking.
    pub(crate) fn zero_retry_reason(
        &mut self,
        run_id: &str,
        tool: &str,
        args: &Value,
        bound_hwnd: Option<isize>,
        current_hwnd: Option<isize>,
    ) -> Option<&'static str> {
        // Skipped entirely until the first mark, so ordinary steps
        // never pay for the identity hash.
        if self.attempted_consequential.is_empty()
            || !self.attempted_contains(
                Self::consequential_base(run_id, tool, args),
                Self::req_hwnd(bound_hwnd, current_hwnd),
            )
        {
            return None;
        }
        self.stats.duplicate_rejected += 1;
        Some(ZERO_RETRY_REASON)
    }

    /// Duplicate-close hold checked BEFORE any consent dialog, for
    /// the same reason as `zero_retry_reason`: never ask approval
    /// for a close this plan may not dispatch. `consent_close` is
    /// the caller's snapshot-aware judgement (an id-only Close X
    /// has no close name in its args).
    pub(crate) fn duplicate_close_reason(
        &mut self,
        run_id: &str,
        tool: &str,
        args: &Value,
        consent_close: bool,
    ) -> Option<&'static str> {
        if !(consent_close || is_close_step(tool, args))
            || !self.close_dispatched.contains(run_id)
        {
            return None;
        }
        self.stats.duplicate_rejected += 1;
        Some(DUPLICATE_CLOSE_REASON)
    }

    /// Evaluates every pre-dispatch invariant in strict priority order
    /// WITHOUT committing anything. A step that is then blocked by
    /// consent, a highlight guard, an ambiguity refusal or a user
    /// correction must not consume its dedup key, raise the navigation
    /// barrier, or burn its one consequential attempt — it never ran.
    /// Call `commit` only at the moment of actual dispatch.
    pub fn check(&mut self, req: &DispatchCheck<'_>) -> GateVerdict {
        // 0. Chat never acts; own UI is never a target. Capability
        // separation at the single dispatch gate, not prompt pleading.
        if is_mutating_tool(req.tool) {
            if self.chat_only {
                return GateVerdict::HoldUncertainDelivery { reason: "Chat intent: conversation only, no desktop action.".into() };
            }
            if !self.allow_self && [req.bound_window, req.current_window].into_iter().flatten().any(is_self_binding) {
                return GateVerdict::HoldUncertainDelivery { reason: "Self-target blocked: BUA Dive's own window is never clickable.".into() };
            }
        }
        // 1. Cancel-generation fencing (highest priority — late responses from old generations CANNOT act)
        if req.action_cancel_generation != req.current_cancel_generation {
            self.stats.stale_rejected += 1;
            return GateVerdict::RejectStaleGeneration {
                expected: req.current_cancel_generation,
                got: req.action_cancel_generation,
            };
        }

        // 2. Deduplication by (run_id, plan_revision, seq)
        if self.executed_keys.contains(&req.key) {
            self.stats.duplicate_rejected += 1;
            return GateVerdict::RejectDuplicate(req.key.clone());
        }

        // 3. Provider readiness contract: hold *model-planned* desktop actions if
        // readiness is unknown. Local/direct actions need no model, so an
        // in-flight readiness probe must never block them.
        if !req.provider_ready && !req.local_dispatch {
            return GateVerdict::HoldReadinessUnknown;
        }

        // 4. Window identity guard (e.g. user switched WhatsApp chats or sandbox lost focus).
        // A bound target with no live window to compare against cannot be
        // verified, so it fails closed instead of dispatching blind.
        if let Some(bound) = req.bound_window {
            let verified = req.current_window.is_some_and(|curr| bound.matches(curr));
            if !verified {
                self.stats.window_mismatch_rejected += 1;
                return GateVerdict::RejectWindowChanged {
                    expected: format!("{} ({})", bound.title, bound.process_name),
                    actual: req
                        .current_window
                        .map(|curr| format!("{} ({})", curr.title, curr.process_name))
                        .unwrap_or_else(|| "no observed window".into()),
                };
            }
        }

        // 4b. Duplicate close in one plan: the second close was
        // planned against the pre-close scene (click-X then ctrl+w
        // is the duplicate-cross confusion). Hold for a re-plan
        // from fresh state, however the close is spelled. A close
        // consent judged from the snapshot is marked via
        // `mark_close_attempt`; args-visible closes judge here.
        if is_close_step(req.tool, req.args)
            && self.close_dispatched.contains(&req.key.run_id)
        {
            self.stats.duplicate_rejected += 1;
            return GateVerdict::HoldUncertainDelivery {
                reason: DUPLICATE_CLOSE_REASON.into(),
            };
        }

        // 5. Navigation barrier: targets resolved before a navigation are
        // stale — not just element IDs. A name, badge number or raw
        // coordinate planned against the old page points at whatever the
        // new page put there.
        // Every argument shape that resolves against the observed
        // scene counts, not just id/name/x/y: image pixels, a visual
        // description, drag endpoints, a scroll panel and an
        // annotation rect are all planned against the old page.
        // Untargeted typing/hotkeys are absent on purpose: they go
        // to the new page's focus (the address-bar batch).
        let arg_str = |k: &str| {
            req.args.get(k).and_then(|v| v.as_str()).is_some_and(|v| !v.trim().is_empty())
        };
        let targeted = match req.tool {
            "click" | "click_number" | "toggle" | "select" | "expand" | "type_text"
            | "scroll" => {
                arg_str("id") || arg_str("name") || arg_str("visual")
                    || req.args.get("number").is_some()
                    || (req.args.get("x").is_some() && req.args.get("y").is_some())
                    || (req.args.get("ix").is_some() && req.args.get("iy").is_some())
            }
            "drag" | "drag_drop" => {
                arg_str("from_id") || arg_str("from_name") || arg_str("to_id")
                    || arg_str("to_name") || arg_str("from_window") || arg_str("to_window")
                    || ["from_x", "start_x", "x", "to_x", "end_x", "dx"]
                        .iter().any(|k| req.args.get(*k).is_some())
            }
            "annotate_screen" | "highlight" => {
                arg_str("id") || arg_str("name") || arg_str("visual")
                    || req.args.get("img_rect").is_some()
                    || (req.args.get("x").is_some() && req.args.get("y").is_some())
                    || (req.args.get("ix").is_some() && req.args.get("iy").is_some())
            }
            _ => false,
        };
        if targeted && (self.nav_dirty || req.action_dom_generation < self.dom_generation) {
            self.stats.navigation_held += 1;
            return GateVerdict::HoldNavigationBarrier {
                reason: "A prior navigation invalidated the planned target; refresh DOM before acting.".into(),
            };
        }

        // 6. Consequential action authorization + zero-auto-retry protection
        if is_consequential_step(req.tool, req.args) && !req.consequential_authorized {
            self.stats.unauthorized_blocked += 1;
            return GateVerdict::HoldAuthorizationRequired {
                reason: format!(
                    "Consequential action '{}' requires explicit authorization and verified target binding.",
                    req.tool
                ),
            };
        }
        // Zero-retry also covers attempts the caller marked from
        // snapshot-aware consent (an id-only Send has no consequential
        // name in its args, so the provider classifier cannot see
        // it). Skipped entirely until the first mark, so ordinary
        // steps never pay for the signature hash.
        if !self.attempted_consequential.is_empty()
            && self.attempted_contains(
                Self::consequential_base(&req.key.run_id, req.tool, req.args),
                Self::req_hwnd(
                    req.bound_window.map(|w| w.hwnd),
                    req.current_window.map(|w| w.hwnd),
                ),
            )
        {
            self.stats.duplicate_rejected += 1;
            return GateVerdict::HoldUncertainDelivery {
                reason: ZERO_RETRY_REASON.into(),
            };
        }

        GateVerdict::Allow
    }

    /// Records a dispatch that is actually about to run: dedup key,
    /// consequential-attempt mark and the navigation barrier. Must only
    /// follow an `Allow` from `check` for the same request, with no
    /// consent dialog, correction or other veto in between — re-check
    /// after any await instead of committing a stale verdict.
    pub fn commit(&mut self, req: &DispatchCheck<'_>) {
        self.executed_keys.insert(req.key.clone());
        if is_consequential_step(req.tool, req.args) {
            self.attempted_insert(req);
        }
        if is_close_step(req.tool, req.args) {
            self.close_dispatched.insert(req.key.run_id.clone());
        }
        if commit_raises_nav_barrier(req.tool, req.args) {
            self.nav_dirty = true;
        }
        self.stats.allowed += 1;
    }

    /// Record a consequential dispatch the provider classifier
    /// cannot see from args alone (consent judged the control behind
    /// an id/coordinate). Call after `commit`, before execution, so
    /// a re-plan of the same send/delete/execute is held as an
    /// uncertain-delivery retry instead of firing twice.
    pub(crate) fn mark_consequential_attempt(&mut self, req: &DispatchCheck<'_>) {
        self.attempted_insert(req);
    }

    /// Record a close dispatch the args alone cannot see (consent
    /// judged the Close X behind an id/coordinate). Call after
    /// `commit`, before execution, so a second close in the same
    /// plan holds instead of closing the next tab/window.
    pub(crate) fn mark_close_attempt(&mut self, req: &DispatchCheck<'_>) {
        self.close_dispatched.insert(req.key.run_id.clone());
    }

    /// Check and immediately commit, for callers that dispatch in the
    /// same breath with no intervening await or veto.
    pub fn check_and_commit(&mut self, req: &DispatchCheck<'_>) -> GateVerdict {
        let verdict = self.check(req);
        if verdict == GateVerdict::Allow {
            self.commit(req);
        }
        verdict
    }
}

/// True when committing this step can navigate, submit, or switch the
/// foreground window/tab, invalidating targets planned against the old
/// page. Navigation tools qualify, and so do keyboard commits: a bare
/// Enter (form/message submit), Ctrl/Cmd+Enter, reload/close/new-tab/
/// tab-switch chords, Alt+Tab/F4, F5, and typing that presses Enter.
/// Focus-only and in-page keys do not: Ctrl+L merely focuses the address
/// bar, so a legit ctrl+l -> type batch runs, and only its Enter commit
/// raises the barrier. Shift+Enter (newline) and plain typing stay
/// in-page. Key spelling/order and array/combo arg shapes are judged by
/// the same extractor the executor dispatches with.
fn commit_raises_nav_barrier(tool: &str, args: &Value) -> bool {
    if is_navigation_tool(tool) {
        return true;
    }
    match tool {
        // The escape tool dispatches a bare Escape: it closes the
        // menu/dialog downstream targets were planned inside,
        // exactly like hotkey("escape").
        "escape" => true,
        "drag_drop" => args
            .get("to_window")
            .and_then(|v| v.as_str())
            .is_some_and(|w| !w.trim().is_empty()),
        "app_control" => {
            args.get("action").and_then(|v| v.as_str()) == Some("open_window")
        }
        "type_text" => {
            args.get("press_enter").and_then(|v| v.as_bool()).unwrap_or(false)
                || args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .is_some_and(|t| t.contains(['\n', '\r']))
        }
        // A multi-line paste is typed line breaks by another route: it
        // can execute in a terminal or submit in a composer.
        "clipboard_write" => {
            args.get("paste").and_then(|v| v.as_bool()).unwrap_or(false)
                && args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .is_some_and(|t| t.contains(['\n', '\r']))
        }
        "hotkey" | "press" | "key" | "press_key" | "keypress" | "hold_key" => {
            let keys = crate::executor::extract_hotkey_string(args).to_ascii_lowercase();
            let parts: Vec<&str> =
                keys.split('+').map(str::trim).filter(|k| !k.is_empty()).collect();
            let has = |k: &str| parts.contains(&k);
            let ctrl = has("ctrl") || has("control");
            let cmd = ["cmd", "command", "win", "super", "meta", "lwin"].iter().any(|k| has(k));
            let alt = has("alt") || has("option") || has("opt");
            let enter = has("enter") || has("return");
            // Bare Enter submits; Ctrl/Cmd+Enter sends in composers that
            // reserve bare Enter for newlines. Shift+Enter never commits.
            (enter && (parts.len() == 1 || ctrl || cmd))
                || (parts.len() == 1
                    && matches!(parts[0], "win" | "super" | "meta" | "f5" | "escape" | "esc"))
                // Alt+Left/Right is browser back/forward, Alt+Home the
                // home page; Alt+Tab/F4 switch or close the window.
                || (alt && (has("tab") || has("f4") || has("left") || has("right") || has("home")))
                // New window/doc, open/print dialogs and history
                // navigation replace the scene exactly like close/new
                // tab — the same families plan_guard holds the stream
                // for; the dispatch barrier must not lag that list.
                || (cmd
                    && (has("tab") || has("w") || has("t") || has("q") || has("[") || has("]")
                        || has("n") || has("o") || has("p")))
                // A Super/Win chord opens system UI or another app
                // (Win+D/E/R/L...), replacing the foreground window.
                || (["win", "super", "meta", "lwin"].iter().any(|k| has(k)) && parts.len() > 1)
                // Ctrl+L is focus-only (address bar), deliberately absent.
                // Ctrl+digit switches browser tabs.
                || (ctrl
                    && (has("w") || has("t") || has("r") || has("tab") || has("pageup")
                        || has("pagedown") || has("n") || has("o") || has("p")
                        || parts.iter().any(|p| {
                            p.len() == 1 && p.as_bytes()[0].is_ascii_digit()
                        })))
        }
        _ => false,
    }
}

/// Tool spellings that dispatch the identical action: select/
/// toggle/expand fall back to a plain click, and the key family
/// all send the same chord. Identity must judge the dispatch,
/// not the planner's spelling of it.
fn canonical_tool(tool: &str) -> &str {
    match tool {
        // click_number is a badge click, highlight is annotate's
        // alias, escape dispatches a bare Escape chord: identical
        // dispatch, identical identity.
        "select" | "toggle" | "expand" | "click_number" => "click",
        "press" | "key" | "press_key" | "keypress" | "hold_key" | "escape" => "hotkey",
        "highlight" => "annotate_screen",
        other => other,
    }
}

fn is_hotkey_tool(tool: &str) -> bool {
    matches!(tool, "hotkey" | "press" | "key" | "press_key" | "keypress" | "hold_key")
}

/// Normalized key set of a hotkey step: modifier order, array vs
/// string spelling and ctrl/control, enter/return aliases are
/// planner spelling, not effect.
fn normalized_keys(args: &Value) -> Vec<String> {
    let raw = crate::executor::extract_hotkey_string(args).to_ascii_lowercase();
    let mut parts: Vec<String> = raw
        .split('+')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| match k {
            "control" => "ctrl".to_string(),
            "command" | "super" | "meta" | "lwin" => "cmd".to_string(),
            "option" | "opt" => "alt".to_string(),
            "return" => "enter".to_string(),
            "del" => "delete".to_string(),
            "bksp" => "backspace".to_string(),
            "esc" => "escape".to_string(),
            other => other.to_string(),
        })
        .collect();
    parts.sort();
    parts.dedup();
    parts
}

/// True when the step closes a tab/window/app, judged from args
/// alone (snapshot-judged Close X marks via `mark_close_attempt`).
fn is_close_step(tool: &str, args: &Value) -> bool {
    match tool {
        "window_control" => args
            .get("action")
            .and_then(|v| v.as_str())
            .is_some_and(|a| a.trim().eq_ignore_ascii_case("close")),
        _ if is_hotkey_tool(tool) => {
            let parts = normalized_keys(args);
            let has = |k: &str| parts.iter().any(|p| p == k);
            (has("w") && (has("ctrl") || has("cmd")))
                || (has("f4") && has("alt"))
                || (has("q") && has("cmd"))
        }
        "click" | "select" | "toggle" | "expand" | "click_number" => args
            .get("name")
            .and_then(|v| v.as_str())
            .is_some_and(|n| {
                matches!(
                    n.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase().as_str(),
                    "close" | "close tab" | "close window" | "quit" | "quit app" | "exit"
                )
            }),
        _ => false,
    }
}

/// Canonical identity of one planned action, shared by the gate's
/// zero-retry signature and the harness repeat/loop guard so the two
/// can never disagree about whether a re-plan is the same action:
/// key order, planner bookkeeping, element-id churn behind a name
/// and a few pixels of coordinate jitter do not make it novel.
pub(crate) fn canonical_action_hash(tool: &str, args: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    canonical_tool(tool).hash(&mut h);
    hash_args(tool, args, &mut h);
    h.finish()
}

/// Argument keys carrying a scene coordinate, in every spelling the
/// executor accepts.
fn is_coordinate_key(key: &str) -> bool {
    matches!(
        key,
        "x" | "y" | "x1" | "y1" | "x2" | "y2" | "ix" | "iy" | "dx" | "dy"
            | "from_x" | "from_y" | "to_x" | "to_y" | "start_x" | "start_y"
            | "end_x" | "end_y"
    )
}

/// Order-independent argument hash with planner bookkeeping stripped.
/// Object keys are visited in sorted order so the same step re-emitted
/// with keys in another order is still the same consequential attempt.
fn hash_args(tool: &str, value: &Value, h: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    if tool == "escape" {
        // The escape tool takes no key argument; its chord is fixed.
        vec!["escape".to_string()].hash(h);
        return;
    }
    if is_hotkey_tool(tool) {
        // The chord is the identity, however spelled; only a hold
        // duration changes the effect.
        normalized_keys(value).hash(h);
        if let Some(d) = value.get("duration_ms").or_else(|| value.get("delay_ms")) {
            hash_args_keyed(d, h, 0, Some("duration_ms"));
        }
        return;
    }
    hash_args_keyed(value, h, 0, None)
}

fn hash_args_keyed(
    value: &Value,
    h: &mut impl std::hash::Hasher,
    depth: usize,
    key: Option<&str>,
) {
    use std::hash::Hash;
    // Adversarial nesting must not overflow the stack hashing model
    // args; past this depth the subtree is one marker.
    if depth > 32 {
        0xDEAD_u64.hash(h);
        return;
    }
    match value {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => (1u8, b).hash(h),
        Value::Number(n) => {
            // Coordinate jitter (and int/float spelling) must not
            // disguise the same target.
            if key.is_some_and(is_coordinate_key) {
                if let Some(f) = n.as_f64() {
                    (2u8, (f / 8.0).floor() as i64).hash(h);
                    return;
                }
            }
            // Badge number as 7 vs "7" is one target.
            if key == Some("number") {
                if let Some(f) = n.as_f64() {
                    (2u8, f as i64).hash(h);
                    return;
                }
            }
            (2u8, n.to_string()).hash(h)
        }
        Value::String(s) => {
            if key.is_some_and(is_coordinate_key) {
                if let Ok(f) = s.trim().parse::<f64>() {
                    (2u8, (f / 8.0).floor() as i64).hash(h);
                    return;
                }
            }
            if key == Some("number") {
                if let Ok(f) = s.trim().parse::<f64>() {
                    (2u8, f as i64).hash(h);
                    return;
                }
            }
            // Control names resolve case/space-insensitively in the
            // executor, so identity must too; payload text (typed
            // messages, paths, URLs) stays exact.
            if matches!(key, Some("name" | "from_name" | "to_name" | "visual" | "title")) {
                let norm = s.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
                (3u8, norm).hash(h);
                return;
            }
            if matches!(key, Some("id" | "from_id" | "to_id")) {
                (3u8, s.trim()).hash(h);
                return;
            }
            (3u8, s).hash(h)
        }
        Value::Array(items) => {
            4u8.hash(h);
            items.len().hash(h);
            for item in items {
                hash_args_keyed(item, h, depth + 1, None);
            }
        }
        Value::Object(map) => {
            5u8.hash(h);
            // Element ids are reissued per snapshot: the same named
            // control under a fresh id is the same action, so id
            // churn must not reset dedup/zero-retry. Coordinates,
            // badge number and visual description beside a name are
            // planner decoration on the same identity, so they drop
            // too. (An id/coordinate-only step keeps both: nothing
            // else names it.)
            let named = ["name", "from_name", "to_name"].iter().any(|k| {
                map.get(*k).and_then(|v| v.as_str()).is_some_and(|n| !n.trim().is_empty())
            });
            let mut entries: Vec<(&String, &Value)> = map
                .iter()
                .filter(|(k, v)| {
                    let k = k.as_str();
                    // Planner bookkeeping and nulls never dispatch.
                    if k.starts_with("expect_")
                        || matches!(k, "thought" | "reason" | "description")
                        || v.is_null()
                    {
                        return false;
                    }
                    // Default-valued flags are the absence of the
                    // flag: double:false dispatches a plain click.
                    if matches!(k, "double" | "right" | "press_enter" | "paste")
                        && **v != Value::Bool(true)
                    {
                        return false;
                    }
                    if matches!(k, "button" | "mouse_button")
                        && v.as_str().is_some_and(|b| {
                            matches!(b.trim().to_ascii_lowercase().as_str(), "left" | "primary")
                        })
                    {
                        return false;
                    }
                    // Empty target spellings name nothing.
                    if matches!(k, "id" | "from_id" | "to_id" | "name" | "from_name" | "to_name" | "visual")
                        && v.as_str().is_some_and(|t| t.trim().is_empty())
                    {
                        return false;
                    }
                    !(named
                        && (matches!(k, "id" | "from_id" | "to_id" | "number" | "visual")
                            || is_coordinate_key(k)))
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            entries.len().hash(h);
            for (k, v) in entries {
                k.hash(h);
                hash_args_keyed(v, h, depth + 1, Some(k));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn enforces_generation_dedup_readiness_navigation_window_and_consequential_guards() {
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let key1 = ActionKey {
            run_id: "r1".into(),
            plan_revision: rev,
            seq: 1,
        };

        // 1. Unknown readiness blocks desktop action
        let v0 = gate.check_and_commit(&DispatchCheck {
            key: key1.clone(),
            action_cancel_generation: 3,
            current_cancel_generation: 3,
            action_dom_generation: 0,
            provider_ready: false,
            local_dispatch: false,
            tool: "open_url",
            args: &json!({"url": "https://youtube.com"}),
            bound_window: None,
            current_window: None,
            consequential_authorized: false,
        });
        assert_eq!(v0, GateVerdict::HoldReadinessUnknown);

        // 2. Stale cancel generation is rejected
        let v_stale = gate.check_and_commit(&DispatchCheck {
            key: key1.clone(),
            action_cancel_generation: 2,
            current_cancel_generation: 3,
            action_dom_generation: 0,
            provider_ready: true,
            local_dispatch: false,
            tool: "open_url",
            args: &json!({"url": "https://youtube.com"}),
            bound_window: None,
            current_window: None,
            consequential_authorized: false,
        });
        assert!(matches!(v_stale, GateVerdict::RejectStaleGeneration { expected: 3, got: 2 }));

        // 3. Valid navigation commits and raises navigation barrier
        let v_ok = gate.check_and_commit(&DispatchCheck {
            key: key1.clone(),
            action_cancel_generation: 3,
            current_cancel_generation: 3,
            action_dom_generation: 0,
            provider_ready: true,
            local_dispatch: false,
            tool: "open_url",
            args: &json!({"url": "https://youtube.com"}),
            bound_window: None,
            current_window: None,
            consequential_authorized: false,
        });
        assert_eq!(v_ok, GateVerdict::Allow);

        // 4. Replaying same (run_id, plan_revision, seq) when final response echoes it is rejected!
        let v_dup = gate.check_and_commit(&DispatchCheck {
            key: key1.clone(),
            action_cancel_generation: 3,
            current_cancel_generation: 3,
            action_dom_generation: 0,
            provider_ready: true,
            local_dispatch: false,
            tool: "open_url",
            args: &json!({"url": "https://youtube.com"}),
            bound_window: None,
            current_window: None,
            consequential_authorized: false,
        });
        assert!(matches!(v_dup, GateVerdict::RejectDuplicate(_)));

        // 5. Clicking old element ID e5 before DOM refreshes is blocked by navigation barrier!
        let key2 = ActionKey {
            run_id: "r1".into(),
            plan_revision: rev,
            seq: 2,
        };
        let v_nav = gate.check_and_commit(&DispatchCheck {
            key: key2.clone(),
            action_cancel_generation: 3,
            current_cancel_generation: 3,
            action_dom_generation: 0,
            provider_ready: true,
            local_dispatch: false,
            tool: "click",
            args: &json!({"id": "e5"}),
            bound_window: None,
            current_window: None,
            consequential_authorized: false,
        });
        assert!(matches!(v_nav, GateVerdict::HoldNavigationBarrier { .. }));

        // After DOM refreshes, fresh element click succeeds!
        gate.note_dom_refreshed();
        let dom_gen = gate.dom_generation();
        let v_click = gate.check_and_commit(&DispatchCheck {
            key: key2,
            action_cancel_generation: 3,
            current_cancel_generation: 3,
            action_dom_generation: dom_gen,
            provider_ready: true,
            local_dispatch: false,
            tool: "click",
            args: &json!({"id": "e5"}),
            bound_window: None,
            current_window: None,
            consequential_authorized: false,
        });
        assert_eq!(v_click, GateVerdict::Allow);

        // 6. Window switch blocks sending to the wrong WhatsApp chat!
        let bound = WindowBinding {
            hwnd: 50,
            process_name: "Dia.exe".into(),
            title: "Ahmed - WhatsApp".into(),
        };
        let switched = WindowBinding {
            hwnd: 50,
            process_name: "Dia.exe".into(),
            title: "Work Group - WhatsApp".into(),
        };
        let key3 = ActionKey {
            run_id: "r1".into(),
            plan_revision: rev,
            seq: 3,
        };
        let v_win = gate.check_and_commit(&DispatchCheck {
            key: key3.clone(),
            action_cancel_generation: 3,
            current_cancel_generation: 3,
            action_dom_generation: dom_gen,
            provider_ready: true,
            local_dispatch: false,
            tool: "click",
            args: &json!({"name": "Send"}),
            bound_window: Some(&bound),
            current_window: Some(&switched),
            consequential_authorized: true,
        });
        assert!(matches!(v_win, GateVerdict::RejectWindowChanged { .. }));

        // 7. Unauthorized Send is blocked; authorized Send runs ONCE and refuses automatic retry!
        let v_unauth = gate.check_and_commit(&DispatchCheck {
            key: key3.clone(),
            action_cancel_generation: 3,
            current_cancel_generation: 3,
            action_dom_generation: dom_gen,
            provider_ready: true,
            local_dispatch: false,
            tool: "click",
            args: &json!({"name": "Send"}),
            bound_window: Some(&bound),
            current_window: Some(&bound),
            consequential_authorized: false,
        });
        assert!(matches!(v_unauth, GateVerdict::HoldAuthorizationRequired { .. }));

        let v_send = gate.check_and_commit(&DispatchCheck {
            key: key3,
            action_cancel_generation: 3,
            current_cancel_generation: 3,
            action_dom_generation: dom_gen,
            provider_ready: true,
            local_dispatch: false,
            tool: "click",
            args: &json!({"name": "Send"}),
            bound_window: Some(&bound),
            current_window: Some(&bound),
            consequential_authorized: true,
        });
        assert_eq!(v_send, GateVerdict::Allow);

        // Automatic retry on new seq for the exact same Send is blocked as uncertain delivery!
        let key4 = ActionKey {
            run_id: "r1".into(),
            plan_revision: rev,
            seq: 4,
        };
        let v_retry = gate.check_and_commit(&DispatchCheck {
            key: key4,
            action_cancel_generation: 3,
            current_cancel_generation: 3,
            action_dom_generation: dom_gen,
            provider_ready: true,
            local_dispatch: false,
            tool: "click",
            args: &json!({"name": "Send"}),
            bound_window: Some(&bound),
            current_window: Some(&bound),
            consequential_authorized: true,
        });
        assert!(matches!(v_retry, GateVerdict::HoldUncertainDelivery { .. }));
    }

    #[test]
    fn local_dispatch_never_waits_for_provider_readiness() {
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let args = json!({"url": "https://example.com"});
        let check = |seq, local| DispatchCheck {
            key: ActionKey { run_id: "r".into(), plan_revision: rev, seq },
            action_cancel_generation: 0,
            current_cancel_generation: 0,
            action_dom_generation: 0,
            provider_ready: false,
            local_dispatch: local,
            tool: "open_url",
            args: &args,
            bound_window: None,
            current_window: None,
            consequential_authorized: false,
        };
        // Model-planned action: held while readiness is unknown.
        assert_eq!(gate.check_and_commit(&check(1, false)), GateVerdict::HoldReadinessUnknown);
        // Same action as deterministic local dispatch: allowed immediately,
        // and the held planner attempt did not consume the dedup key space.
        assert_eq!(gate.check_and_commit(&check(1, true)), GateVerdict::Allow);
    }

    #[test]
    fn an_uncommitted_check_burns_nothing_and_binding_fails_closed() {
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let bound = WindowBinding { hwnd: 50, process_name: "Dia.exe".into(), title: "Ahmed - WhatsApp".into() };
        let send_args = json!({"name": "Send", "expect_text": "hello"});
        fn send<'a>(seq: u64, args: &'a Value, rev: u64, bound: &'a WindowBinding) -> DispatchCheck<'a> {
            DispatchCheck {
                key: ActionKey { run_id: "r".into(), plan_revision: rev, seq },
                action_cancel_generation: 0,
                current_cancel_generation: 0,
                action_dom_generation: 0,
                provider_ready: true,
                local_dispatch: false,
                tool: "click",
                args,
                bound_window: Some(bound),
                current_window: Some(bound),
                consequential_authorized: true,
            }
        }
        // Checked but vetoed by consent/correction before dispatch: the
        // same step may be presented again and still run exactly once.
        assert_eq!(gate.check(&send(1, &send_args, rev, &bound)), GateVerdict::Allow);
        assert_eq!(gate.check(&send(1, &send_args, rev, &bound)), GateVerdict::Allow);
        gate.commit(&send(1, &send_args, rev, &bound));
        assert!(matches!(gate.check(&send(1, &send_args, rev, &bound)), GateVerdict::RejectDuplicate(_)));
        // Re-planned with different bookkeeping, the same Send is still a
        // retry of a dispatched consequential action.
        let replanned = json!({"expect_focus": "composer", "name": "Send"});
        assert!(matches!(gate.check(&send(2, &replanned, rev, &bound)), GateVerdict::HoldUncertainDelivery { .. }));

        // A bound target with no live window, an empty binding, or a live
        // window missing the bound title never verifies.
        let ok_args = json!({"name": "OK"});
        let mut no_live = send(3, &ok_args, rev, &bound);
        no_live.current_window = None;
        assert!(matches!(gate.check(&no_live), GateVerdict::RejectWindowChanged { .. }));
        let empty = WindowBinding { hwnd: 0, process_name: String::new(), title: String::new() };
        assert!(!empty.matches(&bound));
        let titleless = WindowBinding { hwnd: 50, process_name: "Dia.exe".into(), title: String::new() };
        assert!(!bound.matches(&titleless));

        // The navigation barrier holds coordinate/name targets too, and
        // only a committed navigation raises it.
        let nav_args = json!({"url": "https://example.com"});
        let nav = DispatchCheck {
            key: ActionKey { run_id: "r".into(), plan_revision: rev, seq: 4 },
            action_cancel_generation: 0,
            current_cancel_generation: 0,
            action_dom_generation: gate.dom_generation(),
            provider_ready: true,
            local_dispatch: false,
            tool: "open_url",
            args: &nav_args,
            bound_window: None,
            current_window: None,
            consequential_authorized: false,
        };
        assert_eq!(gate.check(&nav), GateVerdict::Allow);
        let coord_args = json!({"x": 10, "y": 10});
        let coord = DispatchCheck { tool: "click", args: &coord_args, ..nav.clone() };
        let coord = DispatchCheck {
            key: ActionKey { seq: 5, ..coord.key.clone() },
            ..coord
        };
        assert_eq!(gate.check(&coord), GateVerdict::Allow, "uncommitted nav raises no barrier");
        gate.commit(&nav);
        assert!(matches!(gate.check(&coord), GateVerdict::HoldNavigationBarrier { .. }));
    }

    #[test]
    fn consequential_zero_retry_survives_binding_and_title_changes() {
        // The same Send dispatched with no bound target, then re-planned
        // with a bound target (or a renamed chat title, same hwnd), is
        // still the same attempt: zero auto-retry must not depend on
        // which optional identity fields happened to be present.
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let args = json!({"name": "Send"});
        let bound = WindowBinding { hwnd: 50, process_name: "Dia.exe".into(), title: "Ahmed - WhatsApp".into() };
        let renamed = WindowBinding { title: "Ahmed (2) - WhatsApp".into(), ..bound.clone() };
        fn check<'a>(
            seq: u64,
            rev: u64,
            args: &'a Value,
            bound_window: Option<&'a WindowBinding>,
            current: &'a WindowBinding,
        ) -> DispatchCheck<'a> {
            DispatchCheck {
                key: ActionKey { run_id: "r".into(), plan_revision: rev, seq },
                action_cancel_generation: 0,
                current_cancel_generation: 0,
                action_dom_generation: 0,
                provider_ready: true,
                local_dispatch: false,
                tool: "click",
                args,
                bound_window,
                current_window: Some(current),
                consequential_authorized: true,
            }
        }
        assert_eq!(gate.check_and_commit(&check(1, rev, &args, None, &bound)), GateVerdict::Allow);
        assert!(matches!(
            gate.check(&check(2, rev, &args, Some(&bound), &bound)),
            GateVerdict::HoldUncertainDelivery { .. }
        ));
        assert!(matches!(
            gate.check(&check(3, rev, &args, Some(&renamed), &renamed)),
            GateVerdict::HoldUncertainDelivery { .. }
        ));
    }

    #[test]
    fn hotkey_and_type_enter_commits_raise_navigation_barrier() {
        // A committed navigation by keyboard (Enter submit, Ctrl+W/T/R,
        // Alt+Tab, type+Enter) invalidates pre-navigation targets exactly
        // like open_url does. Focus-only / in-page keys (Ctrl+L address
        // bar, Ctrl+A, Shift+Enter newline, plain typing) must not, so a
        // legit ctrl+l -> type batch still runs; its Enter then raises it.
        fn dispatch<'a>(seq: u64, rev: u64, tool: &'a str, args: &'a Value) -> DispatchCheck<'a> {
            DispatchCheck {
                key: ActionKey { run_id: "r".into(), plan_revision: rev, seq },
                action_cancel_generation: 0,
                current_cancel_generation: 0,
                action_dom_generation: 0,
                provider_ready: true,
                local_dispatch: false,
                tool,
                args,
                bound_window: None,
                current_window: None,
                consequential_authorized: true,
            }
        }
        let stale = json!({"id": "e5"});
        for (tool, args) in [
            ("hotkey", json!({"keys": "enter"})),
            ("hotkey", json!({"keys": "ctrl+w"})),
            ("hotkey", json!({"keys": ["ctrl", "t"]})),
            ("press", json!({"key": "ctrl+r"})),
            ("hotkey", json!({"keys": "alt+tab"})),
            ("hotkey", json!({"keys": "alt+left"})),
            ("hotkey", json!({"keys": "alt+right"})),
            ("hotkey", json!({"keys": "ctrl+2"})),
            ("hotkey", json!({"keys": "win+d"})),
            ("hotkey", json!({"keys": "f5"})),
            // Scene-replacing families plan_guard already holds for:
            // new window/doc, dialogs, history, Escape closing a menu.
            ("hotkey", json!({"keys": "ctrl+n"})),
            ("hotkey", json!({"keys": "ctrl+shift+n"})),
            ("hotkey", json!({"keys": "ctrl+o"})),
            ("hotkey", json!({"keys": "ctrl+p"})),
            ("hotkey", json!({"keys": "cmd+["})),
            ("hotkey", json!({"keys": "alt+home"})),
            ("hotkey", json!({"keys": "escape"})),
            ("type_text", json!({"text": "https://example.com", "press_enter": true})),
            ("type_text", json!({"text": "query\n"})),
            // A multi-line paste can execute in a terminal or submit in
            // a composer: later targets are stale until re-observed.
            ("clipboard_write", json!({"text": "whoami\nid\n", "paste": true})),
        ] {
            let mut gate = ExecutionGate::new();
            let rev = gate.next_plan_revision();
            assert_eq!(gate.check_and_commit(&dispatch(1, rev, tool, &args)), GateVerdict::Allow, "{tool} {args}");
            assert!(
                matches!(gate.check(&dispatch(2, rev, "click", &stale)), GateVerdict::HoldNavigationBarrier { .. }),
                "{tool} {args} must raise the barrier"
            );
            gate.note_dom_refreshed();
            let mut fresh = dispatch(2, rev, "click", &stale);
            fresh.action_dom_generation = gate.dom_generation();
            assert_eq!(gate.check(&fresh), GateVerdict::Allow, "refresh clears barrier after {tool} {args}");
        }
        // Legit address-bar batch: ctrl+l (focus only) -> targeted typing
        // without Enter -> Enter commit raises the barrier for later steps.
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        for (seq, tool, args) in [
            (1, "hotkey", json!({"keys": "ctrl+l"})),
            (2, "type_text", json!({"name": "Address bar", "text": "https://example.com"})),
            (3, "hotkey", json!({"keys": "ctrl+a"})),
            (4, "hotkey", json!({"keys": "shift+enter"})),
            (8, "hotkey", json!({"keys": "ctrl+left"})),
            (9, "hotkey", json!({"keys": "ctrl+v"})),
            (10, "clipboard_write", json!({"text": "hello", "paste": true})),
        ] {
            assert_eq!(
                gate.check_and_commit(&dispatch(seq, rev, tool, &args)),
                GateVerdict::Allow,
                "in-page step {tool} {args} must not be held or raise the barrier"
            );
        }
        assert_eq!(gate.check(&dispatch(5, rev, "click", &stale)), GateVerdict::Allow);
        let enter = json!({"keys": "enter"});
        assert_eq!(gate.check_and_commit(&dispatch(6, rev, "hotkey", &enter)), GateVerdict::Allow);
        assert!(matches!(
            gate.check(&dispatch(7, rev, "click", &stale)),
            GateVerdict::HoldNavigationBarrier { .. }
        ));
    }

    #[test]
    fn navigation_barrier_holds_every_scene_resolved_target_shape() {
        // Targets planned against the old scene are stale after a
        // navigation whatever spelling carries them: image pixels,
        // a visual description, drag endpoints, a scroll panel.
        fn dispatch<'a>(seq: u64, rev: u64, tool: &'a str, args: &'a Value) -> DispatchCheck<'a> {
            DispatchCheck {
                key: ActionKey { run_id: "r".into(), plan_revision: rev, seq },
                action_cancel_generation: 0,
                current_cancel_generation: 0,
                action_dom_generation: 0,
                provider_ready: true,
                local_dispatch: false,
                tool,
                args,
                bound_window: None,
                current_window: None,
                consequential_authorized: true,
            }
        }
        let nav = json!({"url": "https://example.com"});
        for (tool, args) in [
            ("click", json!({"ix": 10, "iy": 10})),
            ("click", json!({"visual": "the blue button"})),
            ("drag_drop", json!({"from_id": "e1", "to_id": "e2"})),
            ("drag", json!({"from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4})),
            ("scroll", json!({"id": "e5", "direction": "down"})),
            ("annotate_screen", json!({"img_rect": [0, 0, 10, 10]})),
        ] {
            let mut gate = ExecutionGate::new();
            let rev = gate.next_plan_revision();
            assert_eq!(gate.check_and_commit(&dispatch(1, rev, "open_url", &nav)), GateVerdict::Allow);
            assert!(
                matches!(gate.check(&dispatch(2, rev, tool, &args)), GateVerdict::HoldNavigationBarrier { .. }),
                "{tool} {args} must be held after navigation"
            );
        }
        // Untargeted typing/hotkeys go to the new page's focus (the
        // address-bar batch) and are not scene-resolved targets.
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        assert_eq!(gate.check_and_commit(&dispatch(1, rev, "open_url", &nav)), GateVerdict::Allow);
        let typing = json!({"text": "query"});
        assert_eq!(gate.check(&dispatch(2, rev, "type_text", &typing)), GateVerdict::Allow);
    }

    #[test]
    fn consequential_zero_retry_survives_id_churn_and_coordinate_jitter() {
        // Element ids are reissued per snapshot: the same Send
        // re-planned after a refresh carries a fresh id (and a few
        // pixels of coordinate jitter), but it is the same attempt.
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let bound = WindowBinding { hwnd: 50, process_name: "Dia.exe".into(), title: "Chat".into() };
        fn check<'a>(seq: u64, rev: u64, args: &'a Value, bound: &'a WindowBinding) -> DispatchCheck<'a> {
            DispatchCheck {
                key: ActionKey { run_id: "r".into(), plan_revision: rev, seq },
                action_cancel_generation: 0,
                current_cancel_generation: 0,
                action_dom_generation: 0,
                provider_ready: true,
                local_dispatch: false,
                tool: "click",
                args,
                bound_window: Some(bound),
                current_window: Some(bound),
                consequential_authorized: true,
            }
        }
        let first = json!({"id": "e5", "name": "Send", "x": 100, "y": 200});
        assert_eq!(gate.check_and_commit(&check(1, rev, &first, &bound)), GateVerdict::Allow);
        let replanned = json!({"id": "e9", "name": "Send", "x": 103, "y": 198});
        assert!(matches!(
            gate.check(&check(2, rev, &replanned, &bound)),
            GateVerdict::HoldUncertainDelivery { .. }
        ));
    }

    #[test]
    fn a_consent_marked_id_only_send_is_never_auto_retried() {
        // Consent judged the control behind the id as Send; the
        // provider classifier sees only {"id": ...}. Once the caller
        // marks the dispatched attempt, a re-plan of the same click
        // is held instead of sending twice.
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let bound = WindowBinding { hwnd: 50, process_name: "Dia.exe".into(), title: "Chat".into() };
        fn check<'a>(seq: u64, rev: u64, args: &'a Value, bound: &'a WindowBinding) -> DispatchCheck<'a> {
            DispatchCheck {
                key: ActionKey { run_id: "r".into(), plan_revision: rev, seq },
                action_cancel_generation: 0,
                current_cancel_generation: 0,
                action_dom_generation: 0,
                provider_ready: true,
                local_dispatch: false,
                tool: "click",
                args,
                bound_window: Some(bound),
                current_window: Some(bound),
                consequential_authorized: true,
            }
        }
        let send = json!({"id": "e5"});
        assert_eq!(gate.check_and_commit(&check(1, rev, &send, &bound)), GateVerdict::Allow);
        gate.mark_consequential_attempt(&check(1, rev, &send, &bound));
        assert!(matches!(
            gate.check(&check(2, rev, &send, &bound)),
            GateVerdict::HoldUncertainDelivery { .. }
        ));
        // A different control in the same window is unaffected.
        let other = json!({"id": "e6"});
        assert_eq!(gate.check(&check(3, rev, &other, &bound)), GateVerdict::Allow);
    }

    #[test]
    fn zero_retry_precheck_holds_before_any_consent_dialog() {
        // A re-planned Send must be held by a pre-check the caller
        // runs BEFORE showing consent: approving a dialog for an
        // action the gate will never dispatch loops the user
        // through consent -> hold -> re-plan -> consent.
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let bound = WindowBinding { hwnd: 50, process_name: "Dia.exe".into(), title: "Chat".into() };
        let send = json!({"id": "e5"});
        let first = DispatchCheck {
            key: ActionKey { run_id: "r".into(), plan_revision: rev, seq: 1 },
            action_cancel_generation: 0, current_cancel_generation: 0,
            action_dom_generation: 0, provider_ready: true, local_dispatch: false,
            tool: "click", args: &send, bound_window: Some(&bound),
            current_window: Some(&bound), consequential_authorized: true,
        };
        // Nothing dispatched yet: no hold, dialog may show.
        assert!(gate.zero_retry_reason("r", "click", &send, Some(50), Some(50)).is_none());
        assert_eq!(gate.check_and_commit(&first), GateVerdict::Allow);
        gate.mark_consequential_attempt(&first);
        // Same attempt via bound or current hwnd, renamed title or
        // not: held before consent, exactly like the gate verdict.
        assert!(gate.zero_retry_reason("r", "click", &send, Some(50), Some(50)).is_some());
        assert!(gate.zero_retry_reason("r", "click", &send, None, Some(50)).is_some());
        assert!(gate.zero_retry_reason("r", "click", &send, Some(0), Some(50)).is_some());
        // Different control / window / run unaffected.
        assert!(gate.zero_retry_reason("r", "click", &json!({"id": "e6"}), Some(50), Some(50)).is_none());
        assert!(gate.zero_retry_reason("r", "click", &send, Some(51), Some(51)).is_none());
        assert!(gate.zero_retry_reason("other", "click", &send, Some(50), Some(50)).is_none());
    }

    #[test]
    fn zero_retry_survives_arg_spelling_tool_alias_and_unknown_window() {
        // Adversarial re-plan of the same Send: name case/space, a
        // default flag, a visual decoration and the select alias all
        // dispatch the identical click, so none may reset zero-retry.
        // A missing snapshot (hwnd unknown) likewise cannot prove a
        // different window than the marked dispatch.
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let bound = WindowBinding { hwnd: 50, process_name: "Dia.exe".into(), title: "Chat".into() };
        let send = json!({"name": "Send"});
        let first = DispatchCheck {
            key: ActionKey { run_id: "r".into(), plan_revision: rev, seq: 1 },
            action_cancel_generation: 0, current_cancel_generation: 0,
            action_dom_generation: 0, provider_ready: true, local_dispatch: false,
            tool: "click", args: &send, bound_window: Some(&bound),
            current_window: Some(&bound), consequential_authorized: true,
        };
        assert_eq!(gate.check_and_commit(&first), GateVerdict::Allow);
        gate.mark_consequential_attempt(&first);
        for (tool, args) in [
            ("click", json!({"name": "  send "})),
            ("click", json!({"name": "Send", "double": false, "right": false})),
            ("click", json!({"name": "Send", "visual": "paper plane icon"})),
            ("select", json!({"name": "Send"})),
            ("click", json!({"name": "Send", "button": "left"})),
        ] {
            assert!(gate.zero_retry_reason("r", tool, &args, Some(50), Some(50)).is_some(),
                "{tool} {args} bypassed zero-retry");
        }
        // Unknown window on the re-plan cannot prove a different chat.
        assert!(gate.zero_retry_reason("r", "click", &send, None, None).is_some());
        // A known different window is still a different Send.
        assert!(gate.zero_retry_reason("r", "click", &send, Some(51), Some(51)).is_none());

        // And the mirror: marked blind (no snapshot), re-planned with
        // a snapshot must still hold.
        let mut blind = ExecutionGate::new();
        let rev = blind.next_plan_revision();
        let first = DispatchCheck {
            key: ActionKey { run_id: "r".into(), plan_revision: rev, seq: 1 },
            action_cancel_generation: 0, current_cancel_generation: 0,
            action_dom_generation: 0, provider_ready: true, local_dispatch: false,
            tool: "click", args: &send, bound_window: None,
            current_window: None, consequential_authorized: true,
        };
        assert_eq!(blind.check_and_commit(&first), GateVerdict::Allow);
        blind.mark_consequential_attempt(&first);
        assert!(blind.zero_retry_reason("r", "click", &send, Some(50), Some(50)).is_some());
    }

    #[test]
    fn duplicate_close_in_one_plan_is_held_across_spellings() {
        // One plan, two closes: the second close was planned against
        // the pre-close scene, so it closes whatever tab/window slid
        // into place. It must hold for a re-plan from fresh state,
        // however spelled; a fresh plan revision may close again.
        fn dispatch<'a>(seq: u64, rev: u64, tool: &'a str, args: &'a Value) -> DispatchCheck<'a> {
            DispatchCheck {
                key: ActionKey { run_id: "r".into(), plan_revision: rev, seq },
                action_cancel_generation: 0, current_cancel_generation: 0,
                action_dom_generation: 99, provider_ready: true, local_dispatch: false,
                tool, args, bound_window: None, current_window: None,
                consequential_authorized: true,
            }
        }
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        assert_eq!(gate.check_and_commit(&dispatch(1, rev, "hotkey", &json!({"keys": "ctrl+w"}))),
            GateVerdict::Allow);
        for (tool, args) in [
            ("hotkey", json!({"keys": ["control", "W"]})),
            ("press_key", json!({"key": "ctrl+w"})),
            ("window_control", json!({"action": "close"})),
            ("click", json!({"name": "Close tab"})),
            ("hotkey", json!({"keys": "alt+f4"})),
        ] {
            assert!(matches!(gate.check(&dispatch(2, rev, tool, &args)),
                GateVerdict::HoldUncertainDelivery { .. }), "{tool} {args} was a second close in one plan");
        }
        // Non-close follow-ups are unaffected, and a fresh planner
        // plan (which saw the post-close screen) may close again.
        assert_eq!(gate.check(&dispatch(3, rev, "hotkey", &json!({"keys": "ctrl+t"}))),
            GateVerdict::Allow);
        gate.begin_fresh_plan();
        let rev2 = gate.next_plan_revision();
        assert_eq!(gate.check_and_commit(&dispatch(1, rev2, "hotkey", &json!({"keys": "ctrl+w"}))),
            GateVerdict::Allow);

        // An id-only Close X consent judged close marks the plan too:
        // click-X then ctrl+w is the duplicate-cross confusion.
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let x = json!({"id": "e9"});
        let first = dispatch(1, rev, "click", &x);
        assert_eq!(gate.check_and_commit(&first), GateVerdict::Allow);
        gate.mark_close_attempt(&first);
        assert!(matches!(gate.check(&dispatch(2, rev, "hotkey", &json!({"keys": "ctrl+w"}))),
            GateVerdict::HoldUncertainDelivery { .. }));
    }

    #[test]
    fn duplicate_close_survives_a_fresh_dispatch_revision() {
        // Reflex-confirm and local dispatch mint a fresh revision for
        // dedup; that mint is not a re-plan from fresh state, so it
        // must not reset the duplicate-close hold. Only an explicit
        // fresh planner plan may close again.
        fn dispatch<'a>(seq: u64, rev: u64, tool: &'a str, args: &'a Value) -> DispatchCheck<'a> {
            DispatchCheck {
                key: ActionKey { run_id: "r".into(), plan_revision: rev, seq },
                action_cancel_generation: 0, current_cancel_generation: 0,
                action_dom_generation: 99, provider_ready: true, local_dispatch: true,
                tool, args, bound_window: None, current_window: None,
                consequential_authorized: true,
            }
        }
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        assert_eq!(gate.check_and_commit(&dispatch(1, rev, "hotkey", &json!({"keys": "ctrl+w"}))),
            GateVerdict::Allow);
        // A fresh dispatch revision (reflex confirm / local) is still
        // the same plan epoch: the second close holds, pre-consent too.
        let rev2 = gate.next_plan_revision();
        assert!(gate.duplicate_close_reason("r", "hotkey", &json!({"keys": "ctrl+w"}), false).is_some());
        assert!(matches!(gate.check(&dispatch(1, rev2, "window_control", &json!({"action": "close"}))),
            GateVerdict::HoldUncertainDelivery { .. }));
        // A planner re-plan from the post-close screen may close again.
        gate.begin_fresh_plan();
        assert!(gate.duplicate_close_reason("r", "hotkey", &json!({"keys": "ctrl+w"}), false).is_none());
        assert_eq!(gate.check_and_commit(&dispatch(2, rev2, "hotkey", &json!({"keys": "ctrl+w"}))),
            GateVerdict::Allow);
    }

    #[test]
    fn zero_retry_marks_survive_gate_recreation_for_the_same_run() {
        // The gate is rebuilt per run invocation; without carrying
        // marks through the outcome, a Send dispatched in run 1
        // could be re-planned and sent again in run 2 of the same
        // session. A different run id is a different session.
        let bound = WindowBinding { hwnd: 50, process_name: "Dia.exe".into(), title: "Chat".into() };
        let send = json!({"name": "Send"});
        let mut gate = ExecutionGate::new();
        let rev = gate.next_plan_revision();
        let first = DispatchCheck {
            key: ActionKey { run_id: "r".into(), plan_revision: rev, seq: 1 },
            action_cancel_generation: 0, current_cancel_generation: 0,
            action_dom_generation: 0, provider_ready: true, local_dispatch: false,
            tool: "click", args: &send, bound_window: Some(&bound),
            current_window: Some(&bound), consequential_authorized: true,
        };
        assert_eq!(gate.check_and_commit(&first), GateVerdict::Allow);
        gate.mark_consequential_attempt(&first);
        let marks = gate.consequential_marks();
        assert!(!marks.is_empty());
        let mut next_run = ExecutionGate::new();
        next_run.restore_consequential_marks(&marks);
        assert!(next_run.zero_retry_reason("r", "click", &send, Some(50), Some(50)).is_some());
        assert!(next_run.zero_retry_reason("other", "click", &send, Some(50), Some(50)).is_none());
    }

    #[test]
    fn alias_spellings_share_one_duplicate_identity() {
        // click_number/highlight/escape dispatch the identical action
        // as click/annotate_screen/hotkey-escape: re-spelling must not
        // reset zero-retry or the repeat guard.
        assert_eq!(
            canonical_action_hash("click", &json!({"number": 7})),
            canonical_action_hash("click_number", &json!({"number": 7})),
        );
        assert_eq!(
            canonical_action_hash("annotate_screen", &json!({"name": "Stars"})),
            canonical_action_hash("highlight", &json!({"name": "Stars"})),
        );
        assert_eq!(
            canonical_action_hash("escape", &json!({})),
            canonical_action_hash("hotkey", &json!({"keys": "esc"})),
        );
    }
    #[test]
    fn chat_and_self_target_never_dispatch() {
        let args = json!({"name":"Action"});
        let bound = WindowBinding{hwnd:1,process_name:"buadive.exe".into(),title:"BUA Dive".into()};
        fn mk<'a>(args: &'a Value, bound: Option<&'a WindowBinding>) -> DispatchCheck<'a> { DispatchCheck {
            key: ActionKey{run_id:"r".into(),plan_revision:1,seq:1},
            action_cancel_generation:0,current_cancel_generation:0,action_dom_generation:0,
            provider_ready:true,local_dispatch:false,tool:"click",args,
            bound_window:bound,current_window:bound,consequential_authorized:true,
        } }
        let mut g = ExecutionGate::new(); g.set_chat_only(true);
        assert_ne!(g.check(&mk(&args,None)), GateVerdict::Allow, "chat click blocked");
        let mut g = ExecutionGate::new();
        assert_ne!(g.check(&mk(&args,Some(&bound))), GateVerdict::Allow, "self click blocked");
    }
}

pub fn is_mutating_tool(tool: &str) -> bool {
    !matches!(tool, "inspect" | "screenshot" | "observe" | "wait" | "done" | "ask" | "answer")
}
fn is_self_binding(w: &WindowBinding) -> bool {
    let proc = w.process_name.trim().to_ascii_lowercase();
    if matches!(proc.as_str(), "buadive.exe" | "buadive" | "bua dive") { return true; }
    let t = w.title.trim().to_ascii_lowercase();
    matches!(t.as_str(), "bua dive" | "bua dive answer" | "bua dive — confirm" | "bua dive - confirm" | "buadive" | "buadive cursor" | "buadive dynamic notch" | "buadive annotations" | "buadive screen annotations" | "buadive dive lens")
}
