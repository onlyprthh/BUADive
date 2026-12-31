use anyhow::{anyhow, Result};
use buadive_core::supervisor::{ActuatorLease, ActuatorPool, CancelFlag, TaskId};
use buadive_core::{AppCommand, AppConfig, MemoryStore, SteeringHub};
use buadive_cursor::{
    apply_set_of_mark, candidates_to_number_annotations, capture_cv_region, capture_screenshot,
    capture_screenshot_bound, capture_screenshot_with_som_bound, capture_snippet_bound,
    capture_snippet_sized_bound, clear_screen_annotations,
    clipboard_read,
    clipboard_write_files, clipboard_write_image_file, clipboard_write_text,
    emergency_release_all_inputs, ensure_foreground_pointer_allowed, focus_window_by_hwnd,
    foreground_window_rect, format_som_legend, generate_arc_points, generate_ellipse_points,
    generate_star_points, hold_key, hover_point, manage_window_hwnd, mouse_click,
    mouse_drag_cancellable, mouse_scroll, relative_move, send_hotkey, show_screen_annotations,
    type_unicode_text, wait_for_visual_transition, wait_for_visual_transition_cancellable,
    AnnotationItem, AppCatalog, BatchCursorScope, ClipboardContent, CursorAnimator, DragOptions,
    EaseCurve, MouseButton, ScreenResolution, ScreenshotScope, WindowAction,
};
use buadive_cursor::input::{mouse_drag_drop_tracked, mouse_multi_drag_drop_tracked, draw_paced};
use buadive_providers::{is_consequential_label, ChatImage};
use buadive_uia::{BrowserTab, UiNode, UiSnapshot, UiaChangeSignal, UiaEngine, WindowInfo};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
#[path = "repeat_game.rs"]
mod repeat_game;
#[cfg(target_os = "linux")]
pub(crate) use repeat_game::{game_window as cookie_window, repeat_game_requested, repeat_game_target};

/// Transition fence for one in-flight step. A full cancel was never
/// the only barge-in: a spoken correction ("nahi, dusra wala") or a
/// Hold opening ("ruko") arrives while a step is between input
/// stages, and the old checkpoints only tested `is_cancelled`, so
/// the step kept going — typing the corrected-away text, pressing
/// Enter, or holding Shift+mouse through the rest of a drag after
/// the one-shot emergency release had already fired. The fence
/// snapshots intent generation and pause state at step entry and
/// trips on a *change*: intent bump (harness correction/route) or
/// pause rising (voice Hold, set on the capture thread at speak
/// time, so even synchronous drag/hold stages see it). A pause that
/// predates the step never trips it, so later steps of the run are
/// not aborted by a stale hold.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StepFence {
    intent_generation: u64,
    paused_at_entry: bool,
}

impl StepFence {
    pub(crate) fn capture(hub: Option<&SteeringHub>) -> Self {
        Self {
            intent_generation: hub.map_or(0, |h| h.intent_generation()),
            paused_at_entry: hub.is_some_and(|h| h.is_paused()),
        }
    }

    pub(crate) fn trip_reason(&self, hub: Option<&SteeringHub>) -> Option<&'static str> {
        let hub = hub?;
        if hub.is_cancelled() {
            Some("Cancelled by user")
        } else if hub.intent_generation() != self.intent_generation {
            Some("Interrupted by user correction — step stopped before its next input stage")
        } else if !self.paused_at_entry && hub.is_paused() {
            Some("Held by user mid-step — step stopped before its next input stage")
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecutedImageMeta {
    pub(crate) progress_frame: Option<buadive_cursor::LumaFrame>,
    pub width: u32,
    pub height: u32,
    pub encode_ms: u64,
    pub encoded_bytes: u64,
    pub is_snippet: bool,
}

#[derive(Debug, Clone)]
pub struct ExecutedAction {
    #[cfg(target_os = "linux")]
    pub(crate) opened_fallback: bool,
    pub tool: String,
    pub summary: String,
    pub output: String,
    pub duration_ms: u64,
    /// Offset from `execute_observed` start right before native OS dispatch began (D4.0).
    pub dispatched_at_offset_ms: u64,
    /// Time spent observing post-action visual/DOM settle (`cv_watch` + UIA refresh).
    pub observation_ms: u64,
    /// True only when real evidence confirmed an effect (DOM diff, CV change, watch hit, or direct read-only output).
    pub observed_effect: bool,
    pub cv_checked: bool,
    /// Multi-frame visual transition on one window, distinct from a moving animation.
    pub(crate) settled_visual_change: bool,
    pub uia_full_snapshots: usize,
    pub image_meta: Option<ExecutedImageMeta>,
    /// Resolved panel bounds and target point when `tool == "scroll"` (used by D4.3 panel verification).
    pub scroll_panel_rect: Option<buadive_uia::Rect>,
    pub scroll_point: Option<(i32, i32)>,
    pub new_snapshot: Option<UiSnapshot>,
    /// `new_snapshot` is the pre-action snapshot reused for a sparse GPU
    /// window, not a fresh observation: it must not clear the navigation
    /// barrier or prove postconditions.
    pub(crate) snapshot_reused: bool,
    pub attached_image: Option<ChatImage>,
    pub aborted_by_user: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShotTransform {
    pub orig_left: i32,
    pub orig_top: i32,
    pub orig_width: i32,
    pub orig_height: i32,
    pub img_width: i32,
    pub img_height: i32,
}

impl ShotTransform {
    pub fn to_screen_point(self, ix: f64, iy: f64) -> (i32, i32) {
        let iw = self.img_width.max(1) as f64;
        let ih = self.img_height.max(1) as f64;
        let x = self.orig_left + ((ix * self.orig_width as f64) / iw).round() as i32;
        let y = self.orig_top + ((iy * self.orig_height as f64) / ih).round() as i32;
        (x, y)
    }

    pub fn to_screen_rect(self, ix1: f64, iy1: f64, ix2: f64, iy2: f64) -> (i32, i32, i32, i32) {
        let (x1, y1) = self.to_screen_point(ix1.min(ix2), iy1.min(iy2));
        let (x2, y2) = self.to_screen_point(ix1.max(ix2), iy1.max(iy2));
        (x1, y1, (x2 - x1).abs().max(16), (y2 - y1).abs().max(16))
    }
}

/// Wave-2 actuator gate: when set (segment task sub-runs), every
/// actuating tool step first takes the supervisor's single
/// mouse/keyboard lease, so parallel tasks plan/observe concurrently
/// but never drive the pointer/keyboard at the same time.
#[derive(Clone)]
pub(crate) struct ActuatorGate {
    pool: ActuatorPool,
    task: TaskId,
    cancel: CancelFlag,
}

impl ActuatorGate {
    /// Take the lease, giving up on either cancel channel. `None`
    /// means cancelled while waiting — never actuate.
    async fn acquire(&self, cancel_hub: Option<&SteeringHub>) -> Option<ActuatorLease> {
        let acquire = self.pool.acquire(self.task, &self.cancel);
        if let Some(hub) = cancel_hub {
            tokio::select! {
                biased;
                _ = hub.cancelled() => None,
                lease = acquire => lease,
            }
        } else {
            acquire.await
        }
    }
}

/// Only tools that touch no shared desktop state skip the actuator
/// lease; anything unlisted is treated as actuating (fail-safe
/// serialisation). The lease-free set is deliberately narrow:
/// - `wait`/`watch_dom` sleep/poll — holding the lease for their
///   duration would block every sibling task; their polling
///   snapshots are observe-only (non-binding) and the one binding
///   snapshot at the end takes the lease briefly (see
///   `binding_snapshot`).
/// - `list_apps`/`list_files`/`read_file`/`memory_read`/
///   `memory_search` read files/catalogues, not the desktop.
/// - `list_windows` reads window metadata through the serial UIA
///   worker and binds nothing.
///
/// Desktop observation is NOT lease-free, however read-only it
/// looks: `inspect`'s refresh and every capture's post-step
/// snapshot replace the shared `eN` element bindings, so a parallel
/// task observing mid-step could rebind the very id a sibling is
/// about to click; `screenshot` captures torn mid-glide/mid-typing
/// frames a sibling then plans against; `snippet`
/// copies to the clipboard by default and focuses its `window`
/// target. `clipboard_read` likewise serialises: reading it while
/// a sibling's clipboard_write/paste sequence holds the lease
/// would observe (and could leak into its prompt) content meant
/// for the other task's target.
pub(crate) fn tool_actuates(tool: &str) -> bool {
    !matches!(
        tool,
        "wait" | "watch_dom" | "list_apps" | "list_files" | "list_windows"
            | "memory_read" | "memory_search" | "read_file"
    )
}

/// Lease decision for one tool call. Arguments no longer exempt
/// capture tools: the earlier exemption read `copy_to_clipboard`
/// as opt-in while `snippet` defaults it on, and ignored the
/// focus/binding writes a "plain" capture performs — every
/// form of `screenshot`/`snippet`/`inspect` serialises.
pub(crate) fn tool_actuates_args(tool: &str, _args: &Value) -> bool {
    tool_actuates(tool)
}

#[derive(Clone)]
pub struct ToolExecutor {
    pub uia: UiaEngine,
    pub cursor: Option<CursorAnimator>,
    pub apps: AppCatalog,
    pub memory: MemoryStore,
    pub uia_signal: Option<UiaChangeSignal>,
    pub numbers: Arc<crate::numbers::NumberOverlayStore>,
    pub(crate) last_shot: Arc<parking_lot::Mutex<Option<ShotTransform>>>,
    pub(crate) actuator: Option<ActuatorGate>,
}

/// Linux only moves the overlay for an action with an actual screen target.
/// A tool that hasn't specified a location can update the notch instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolCue {
    Passive,
    Keyboard,
    Status,
    Spatial,
}

pub(crate) fn tool_cue(tool: &str) -> ToolCue {
    match tool {
        "hotkey" | "hold_key" | "escape" | "press" | "press_key" | "keypress" | "key"
        | "type_text" => ToolCue::Keyboard,
        "click" | "click_number" | "toggle" | "select" | "expand" | "scroll"
        | "drag" | "drag_drop" | "draw_strokes" | "highlight" | "annotate_screen" => ToolCue::Spatial,
        "inspect" | "screenshot" | "snippet" | "wait" | "watch_dom" | "list_windows"
        | "list_apps" | "list_files" | "read_file" | "memory_search" | "memory_read"
        | "clipboard_read" => ToolCue::Passive,
        _ => ToolCue::Status,
    }
}

#[test]
fn cursor_only_tracks_spatial_actions() {
    for tool in [
        "screenshot", "snippet", "inspect", "watch_dom", "wait", "read_file", "list_apps",
        "list_windows", "memory_search", "clipboard_read",
    ] {
        assert_eq!(tool_cue(tool), ToolCue::Passive, "{tool}");
    }
    for tool in ["hotkey", "press", "hold_key", "key", "type_text", "press_key", "keypress", "escape"] {
        assert_eq!(tool_cue(tool), ToolCue::Keyboard, "{tool}");
    }
    for tool in ["open_app", "open_url", "window_control", "clipboard_write", "unknown"] {
        assert_eq!(tool_cue(tool), ToolCue::Status, "{tool}");
    }
    for tool in ["click", "click_number", "drag_drop", "annotate_screen", "toggle", "scroll", "highlight", "drag", "draw_strokes"] {
        assert_eq!(tool_cue(tool), ToolCue::Spatial, "{tool}");
    }
}

/// Short verbs for the notch and overlay. Never expose clipboard or typed content here.
pub(crate) fn action_label(tool: &str) -> &'static str {
    match tool {
        "open_app" => "Opening app",
        "open_url" => "Opening link",
        "switch_tab" => "Switching tab",
        "open_path" => "Opening file or folder",
        "list_apps" => "Finding apps",
        "list_files" => "Listing files",
        "read_file" => "Reading file",
        "list_windows" => "Finding windows",
        "window_control" => "Managing window",
        "focus_window" => "Switching windows",
        "click" => "Clicking",
        "type_text" => "Typing",
        "toggle" => "Toggling",
        "select" => "Selecting",
        "expand" => "Updating menu",
        "hotkey" | "press" | "press_key" | "keypress" | "key" => "Sending shortcut",
        "scroll" => "Scrolling",
        "drag" => "Dragging",
        "drag_drop" => "Dragging and dropping",
        "hold_key" => "Holding key",
        "relative_move" => "Moving pointer",
        "clipboard_copy_files" => "Copying files",
        "clipboard_read" => "Reading clipboard",
        "clipboard_write" => "Copying to clipboard",
        "draw_strokes" => "Drawing",
        "snippet" => "Capturing region",
        "screenshot" => "Capturing screen",
        "annotate_screen" | "highlight" => "Highlighting",
        "clear_annotations" => "Clearing highlights",
        "show_numbers" => "Showing numbers",
        "hide_numbers" => "Hiding numbers",
        "click_number" => "Clicking number",
        "app_control" => "Updating BUA Dive",
        "inspect" => "Reading controls",
        "wait" | "watch_dom" => "Watching for changes",
        "memory_save" => "Saving memory",
        "memory_search" => "Searching memory",
        "memory_read" => "Reading memory",
        _ => "Working",
    }
}

pub(crate) fn action_caption(tool: &str, args: &Value) -> String {
    let arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("").trim();
    let (verb, target) = match tool {
        "open_url" => ("Opening", arg("url").split_once("://").map_or(arg("url"), |(_, s)| s)
            .split(['/', '?', '#']).next().unwrap_or("").rsplit('@').next().unwrap_or("").trim_start_matches("www.")),
        "open_app" => ("Opening", arg("app")),
        "switch_tab" => (
            "Switching to",
            args.get("target")
                .or_else(|| args.get("query"))
                .or_else(|| args.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim(),
        ),
        "annotate_screen" | "highlight" => {
            let item = args["items"].get(0).unwrap_or(args);
            let label = item["label"].as_str().unwrap_or("").trim();
            match item["type"].as_str().unwrap_or("") {
                "line" | "polyline" | "stroke" | "freehand" => return "Drawing on screen".into(),
                "arrow" if label.is_empty() => return "Drawing an arrow".into(),
                "circle" | "oval" | "ellipse" if !label.is_empty() => ("Circling", label),
                _ => ("Highlighting", label),
            }
        }
        "scroll" => ("Scrolling", arg("direction")),
        "hotkey" | "press" | "press_key" | "keypress" | "key" => ("Pressing", arg("keys")),
        "click" | "select" | "toggle" => (action_label(tool), arg("name")),
        "clipboard_write" | "clipboard_copy_files" if args["paste"] == true => return "Pasting".into(),
        _ => return action_label(tool).into(),
    };
    if target.is_empty() {
        action_label(tool).into()
    } else {
        // Targets are free text (control names, tab titles, app
        // targets): redact before truncating so a secret cut by the
        // cap cannot leak its prefix into the notch/consent caption.
        let clean = buadive_core::redact_secrets(target);
        buadive_core::redact_secrets(&format!("{verb} {}", short_label(&clean, 30)))
    }
}

/// Partial-capture honesty for model-bound screenshot/snippet output:
/// annotate outlines dropped by the cap and snippet leg failures
/// (save/clipboard) must reach the model — a missing outline is not
/// evidence a control is absent, and a failed save leg is not a save.
/// Empty when the capture was complete.
pub(crate) fn capture_honesty_note(annotate_rects_omitted: usize, warnings: &[String]) -> String {
    let mut parts = Vec::new();
    if annotate_rects_omitted > 0 {
        parts.push(format!(
            "NOTE: {annotate_rects_omitted} annotate outline(s) were omitted by the outline cap; controls without an outline may still exist — do not treat a missing outline as absence."
        ));
    }
    for warning in warnings {
        parts.push(format!("WARNING: {}", buadive_core::redact_secrets(warning)));
    }
    parts.join(" ")
}

/// Summaries reach the cursor caption, live status, task record and
/// traces, so they carry counts/hosts only — never the typed payload
/// or a URL's userinfo/query (the caption already redacts; the
/// summary must not re-leak what the caption hid).
fn type_text_summary(text: &str) -> String {
    format!("Typing {} chars", text.chars().count())
}

fn open_url_summary(url: &str, incognito: bool) -> String {
    let host = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .trim_start_matches("www.");
    if incognito {
        format!("Opening {} (incognito)", short_label(host, 20))
    } else {
        format!("Opening {}", short_label(host, 26))
    }
}

/// Hands a command for BUA Dive itself to the app and says what happens next.
fn app_control(args: &Value, hub: Option<&SteeringHub>) -> Result<&'static str> {
    let action = args["action"].as_str().unwrap_or("");
    let command = AppCommand::from_id(action).ok_or_else(|| anyhow!("unknown app_control action '{action}'"))?;
    anyhow::ensure!(hub.is_some_and(|hub| hub.send_app_commands(&[command])), "BUA Dive's window and notch are not running");
    Ok(match command {
        AppCommand::StopListening => "Listening stops when the user finishes this sentence.",
        AppCommand::HideNotch => "Hid the notch.",
        AppCommand::ShowNotch => "The notch is visible.",
        AppCommand::OpenWindow => "Opened the BUA Dive window.",
    })
}

impl ToolExecutor {
    pub fn new(uia: UiaEngine, cursor: Option<CursorAnimator>, apps: AppCatalog) -> Self {
        Self {
            uia,
            cursor,
            apps,
            memory: MemoryStore::new_default(),
            uia_signal: None,
            numbers: Arc::new(crate::numbers::NumberOverlayStore::new()),
            last_shot: Arc::new(parking_lot::Mutex::new(None)),
            actuator: None,
        }
    }

    /// Fork for one parallel segment task: actuator gate plus
    /// per-task observation state. `last_shot` (image-pixel ->
    /// screen transform) and `numbers` (badge -> control) were
    /// shared Arcs across sub-runs, so one task's screenshot/show-
    /// numbers silently re-pointed another task's next click {ix,iy}
    /// or click_number at the wrong control. The lease serialises
    /// the capture itself, but the transform/badge mapping is read
    /// on a later step after the lease was released, so the state
    /// itself must be per-task.
    pub(crate) fn with_actuator(mut self, pool: ActuatorPool, task: TaskId, cancel: CancelFlag) -> Self {
        self.actuator = Some(ActuatorGate { pool, task, cancel });
        self.last_shot = Arc::new(parking_lot::Mutex::new(None));
        self.numbers = Arc::new(crate::numbers::NumberOverlayStore::new());
        self
    }

    /// Foreground snapshot that replaces the shared `eN` bindings.
    /// Under the actuator gate it is taken only while holding the
    /// lease — briefly acquiring it when the calling step is a
    /// lease-free tool (`wait`/`watch_dom` refresh) — so binding
    /// ids can never swap under a sibling task mid-step. `None`
    /// when cancelled while waiting for the lease or the walk
    /// fails; callers already treat a missing refresh as no new
    /// snapshot.
    async fn binding_snapshot(
        &self,
        max_nodes: usize,
        lease_held: bool,
        cancel_hub: Option<&SteeringHub>,
    ) -> Option<UiSnapshot> {
        let _temp_lease = if lease_held {
            None
        } else if let Some(gate) = &self.actuator {
            Some(gate.acquire(cancel_hub).await?)
        } else {
            None
        };
        self.uia.snapshot_foreground(max_nodes).await.ok()
    }

    pub fn with_uia_signal(mut self, signal: UiaChangeSignal) -> Self {
        self.uia_signal = Some(signal);
        self
    }

    /// What the user must approve before `execute` runs this action: the label of a control that
    /// sends, publishes, buys or deletes, or a note that the control has none.
    pub fn approval_label(&self, tool: &str, args: &Value, last_snap: Option<&UiSnapshot>) -> Option<String> {
        let number = args.get("number").and_then(|v| v.as_u64()).and_then(|n| self.numbers.resolve(n as usize));
        crate::consent::approval_label(tool, args, last_snap, number.as_ref().map(|(_, badge)| badge))
    }

    pub async fn execute(
        &self,
        tool: &str,
        args: &Value,
        last_snap: Option<&UiSnapshot>,
        cfg: &AppConfig,
    ) -> Result<ExecutedAction> {
        self.execute_observed(tool, args, last_snap, cfg, true, None).await
    }

    pub(crate) async fn execute_observed(
        &self, tool: &str, args: &Value, last_snap: Option<&UiSnapshot>, cfg: &AppConfig,
        observe_after: bool, cancel_hub: Option<SteeringHub>,
    ) -> Result<ExecutedAction> {
        self.execute_batch_step(
            tool, args, last_snap, cfg, observe_after, cancel_hub,
            #[cfg(target_os = "linux")]
            false,
        ).await
    }

    pub(crate) async fn execute_batch_step(
        &self, tool: &str, args: &Value, last_snap: Option<&UiSnapshot>, cfg: &AppConfig,
        observe_after: bool, cancel_hub: Option<SteeringHub>,
        #[cfg(target_os = "linux")] frame_follows_keys: bool,
    ) -> Result<ExecutedAction> {
        #[cfg(not(target_os = "linux"))]
        let frame_follows_keys = false;
        let independent = cfg.pointer_independent_mode;
        let fence = StepFence::capture(cancel_hub.as_ref());
        let step_aborted = || fence.trip_reason(cancel_hub.as_ref()).is_some();
        let check_cancel = || -> Result<()> {
            match fence.trip_reason(cancel_hub.as_ref()) {
                Some(reason) => Err(anyhow!(reason)),
                None => Ok(()),
            }
        };
        let check_pointer_fallback = || -> Result<()> {
            ensure_foreground_pointer_allowed(cfg.pointer_independent_mode, tool)?;
            check_cancel()
        };
        check_cancel()?;
        // Actuator lease for the whole step (glide + action + settle):
        // parallel segment tasks serialise here, planning does not.
        let _actuator_lease: Option<ActuatorLease> = match &self.actuator {
            Some(gate) if tool_actuates_args(tool, args) => {
                let lease = gate.acquire(cancel_hub.as_ref()).await;
                Some(lease.ok_or_else(|| anyhow!("Cancelled by user"))?)
            }
            _ => None,
        };
        check_cancel()?;
        // Self-target hard block: own UI is never clickable/typable.
        // Launch tools stay allowed so a job typed in the companion
        // can still open its target app.
        if matches!(tool, "click"|"click_number"|"toggle"|"select"|"expand"|"type_text"|"scroll"|"drag"|"drag_drop"|"hotkey"|"key"|"press")
            && last_snap.is_some_and(|snap| buadive_uia::is_self_window(&snap.window)) {
            anyhow::bail!("self_target: BUA Dive's own window is never a target; focus the target app first");
        }
        let started = Instant::now();
        let cursor = self.cursor.as_ref().filter(|_| cfg.animate_cursor);
        let cursor = {
            // End the previous animation before capture, even if a wait has
            // a pre-watch delay or cursor animation has just been disabled.
            if cursor.is_none() {
                if let Some(c) = &self.cursor { c.hide(); }
                None
            } else {
                cursor
            }
        };
        let mut attached_image: Option<ChatImage> = None;
        let mut image_meta: Option<ExecutedImageMeta> = None;
        #[cfg(target_os = "linux")]
        let mut opened_fallback = false;
        let mut need_dom_refresh = false;
        let mut settle_ms: u64 = 24;
        let mut refresh_budget = 0;
        let mut wait_until_change = false;
        let mut dom_watch_spec: Option<DomWatchSpec> = None;
        let mut aborted_by_user = false;
        let mut cv_checked = false;
        let mut cv_saw_change = false;
        let mut settled_visual_change = false;
        let mut uia_full_snapshots = 0usize;
        let mut dom_watch_hit = false;
        let mut snapshot_reused = false;
        let mut scroll_panel_rect: Option<buadive_uia::Rect> = None;
        let mut scroll_point: Option<(i32, i32)> = None;
        let summary: String;
        let mut output: String;
        // Subscribe BEFORE dispatch so event-driven DOM waits wake immediately on real WinEvents!
        let mut uia_rev_rx = self.uia_signal.as_ref().map(|s| s.subscribe());

        let window = last_snap.map_or(0, |s| s.window.hwnd);
        let has_dom_watch_args = matches!(tool, "wait" | "watch_dom")
            && parse_dom_watch_spec(args, last_snap).is_some();
        let wait_until_change_arg = matches!(tool, "wait" | "watch_dom")
            && args
                .get("until_change")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        // Optional pre-watch delay on `wait(until_change:true, delay_ms:450)` so an immediately
        // preceding click/move animation (e.g. our own chess piece sliding) finishes settling
        // BEFORE capturing `cv_baseline` — preventing false wakeups before the opponent replies!
        if observe_after && matches!(tool, "wait" | "watch_dom") && !has_dom_watch_args {
            if let Some(delay) = args.get("delay_ms").and_then(|v| v.as_u64()) {
                let clamped = delay.min(1500);
                if clamped > 0 {
                    tokio::time::sleep(Duration::from_millis(clamped)).await;
                }
            }
        }
        // Optional screen-space CV watch crop: explicit `region:[x,y,w,h]` on `wait`, or automatic
        // 8x8 board crop on Chess.com/Lichess so background YouTube PiP videos or ads in the same
        // browser window NEVER trigger false CV wakeups!
        let cv_region = if matches!(tool, "wait" | "watch_dom") && wait_until_change_arg {
            parse_explicit_cv_region(args)
                .or_else(|| last_snap.and_then(chess_board_cv_region))
        } else {
            None
        };
        // Capture a 96x54 luma+edge baseline (~3-5ms) before visual UI actions so the pure-Rust
        // temporal CV watcher can detect exact transition onset & settle immediately after.
        // Skip CV baseline when watching a semantic parsed-DOM predicate (zero false pixel wakeups!)
        // or if GPU readback is slow (>85ms, e.g. 4K OpenGL Blender).
        let native_workspace_check = cfg!(target_os = "linux") && tool == "window_control"
            && args.get("action").and_then(Value::as_str) == Some("workspace")
            && (std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|s| !s.is_empty())
                || std::env::var_os("NIRI_SOCKET").is_some_and(|s| !s.is_empty()));
        let cv_baseline = if observe_after && !native_workspace_check && !frame_follows_keys
            && !has_dom_watch_args
            && matches!(
                tool,
                "click"
                    | "select"
                    | "toggle"
                    | "expand"
                    | "hotkey"
                    | "scroll"
                    | "open_url"
                    | "switch_tab"
                    | "open_app"
                    | "open_path"
                    | "window_control"
                    | "focus_window"
                    | "wait"
            ) {
            let t0 = Instant::now();
            let frame = capture_cv_region((window != 0).then_some(window), cv_region).ok();
            if t0.elapsed() > Duration::from_millis(85) && tool != "wait" {
                None
            } else {
                frame
            }
        } else {
            None
        };
        let cue = |target: Option<(i32, i32)>, label: &str, ripple: bool| -> Result<()> {
            if let Some(c) = cursor {
                let Some((x, y)) = target else {
                    c.hide();
                    return Ok(());
                };
                anyhow::ensure!(c.glide_to_mode(x, y, cfg.cursor_glide_ms, label, ripple, independent), "Cancelled by user");
            }
            Ok(())
        };
        // Record exact monotonic offset right before the native tool operation runs (D4.0).
        #[cfg(target_os = "linux")]
        check_cancel()?;
        let dispatched_at_offset_ms = started.elapsed().as_millis() as u64;
        match tool {
            "open_url" => {
                let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                if url.is_empty() {
                    return Err(anyhow!("open_url requires non-empty 'url'"));
                }
                let incognito = args
                    .get("incognito")
                    .or_else(|| args.get("private"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let prev_title = last_snap.map(|s| s.window.title.clone()).unwrap_or_default();
                let reused_tab = if !incognito {
                    if let Some(site_key) = reusable_tab_query_for_url(url, args) {
                        self.try_activate_existing_tab(&site_key, Some(url)).await
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some((win, tab)) = reused_tab {
                    summary = format!("Switched to {}", short_label(&tab.title, 22));
                    output = format!(
                        "Switched to already-open tab \"{}\" in {} (avoided duplicate tab)",
                        tab.title, win.process_name
                    );
                    need_dom_refresh = true;
                    settle_ms = 65;
                } else {
                    summary = open_url_summary(url, incognito);
                    output = if incognito {
                        AppCatalog::open_url_incognito(url)?
                    } else {
                        AppCatalog::open_url(url)?
                    };
                    if observe_after {
                        // Wait briefly until the browser opens/switches to the new window or tab
                        let wait_ms = if incognito { 2200 } else { 1200 };
                        let deadline = Instant::now() + Duration::from_millis(wait_ms);
                        loop {
                            if step_aborted() {
                                break;
                            }
                            // Check first, then sleep: no fixed delay when the
                            // browser is already foreground with the new title.
                            if let Ok(wins) = self.uia.list_windows().await {
                                if let Some(fg) = wins.iter().find(|w| w.is_foreground) {
                                    if !prev_title.is_empty() && fg.title != prev_title {
                                        break;
                                    }
                                }
                            }
                            if Instant::now() >= deadline {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(NAV_POLL_MS)).await;
                        }
                    }
                    need_dom_refresh = true;
                    settle_ms = 85;
                }
            }

            "switch_tab" => {
                let raw_target = args
                    .get("target")
                    .or_else(|| args.get("query"))
                    .or_else(|| args.get("title"))
                    .or_else(|| args.get("tab"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if raw_target.is_empty() {
                    return Err(anyhow!("switch_tab requires 'target' (or 'query')"));
                }
                let target_low = raw_target.to_ascii_lowercase();
                if is_self_target_query(&target_low) {
                    return Err(anyhow!(
                        "Never switch to BUA Dive's own window; target the user's browser tab or app instead"
                    ));
                }
                let fallback_url = args
                    .get("fallback_url")
                    .or_else(|| args.get("url"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let fallback_app = args
                    .get("fallback_app")
                    .or_else(|| args.get("app"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                // 1. First check ALL open browser windows for an already-open matching tab!
                if let Some((win, tab)) = self
                    .try_activate_existing_tab(raw_target, fallback_url)
                    .await
                {
                    summary = format!("Switched to {}", short_label(&tab.title, 22));
                    output = format!(
                        "Switched to existing browser tab \"{}\" in {}",
                        tab.title, win.process_name
                    );
                    need_dom_refresh = true;
                    settle_ms = 65;
                } else {
                    // 2. Check open non-self desktop windows (e.g. Paint, Blender, File Explorer, T3 Code)
                    let wins = self.uia.list_windows().await.unwrap_or_default();
                    let matched_win = wins.iter().find(|w| {
                        !buadive_uia::is_self_window(w) && window_matches_query(w, &target_low)
                    });
                    if let Some(win) = matched_win {
                        manage_window_hwnd(win.hwnd, WindowAction::Focus)?;
                        self.memory
                            .record_visit(None, &win.title, &win.title, &win.process_name);
                        summary = format!("Focused {}", short_label(&win.title, 22));
                        output = format!("Focused already-open window \"{}\"", win.title);
                        need_dom_refresh = true;
                        settle_ms = 45;
                    } else if let Some(url) = fallback_url {
                        #[cfg(target_os = "linux")]
                        { opened_fallback = true; }
                        // 3. No open tab/window found -> open fallback URL cleanly and wait for
                        // the browser to take foreground so subsequent Ctrl+V/hotkeys never hit the old app!
                        let prev_title = last_snap.map(|s| s.window.title.clone()).unwrap_or_default();
                        summary = format!("Opening {}", short_label(raw_target, 22));
                        output = format!(
                            "No open '{}' tab found; {}",
                            raw_target,
                            AppCatalog::open_url(url)?
                        );
                        if observe_after {
                            let deadline = Instant::now() + Duration::from_millis(1600);
                            loop {
                                if step_aborted() {
                                    break;
                                }
                                if let Ok(wins) = self.uia.list_windows().await {
                                    if let Some(fg) = wins.iter().find(|w| w.is_foreground) {
                                        if buadive_uia::is_browser_process(&fg.process_name)
                                            && (prev_title.is_empty() || fg.title != prev_title)
                                        {
                                            break;
                                        }
                                    }
                                }
                                if Instant::now() >= deadline {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(NAV_POLL_MS)).await;
                            }
                        }
                        need_dom_refresh = true;
                        settle_ms = 100;
                    } else if let Some(app) = fallback_app {
                        // 4. Launch desktop app fallback
                        summary = format!("Opening {}", short_label(app, 22));
                        output = format!(
                            "No open '{}' window found; {}",
                            raw_target,
                            self.apps.launch_app(app, None)?
                        );
                        need_dom_refresh = true;
                        settle_ms = 85;
                    } else {
                        // Return all currently open browser tabs & windows so the LLM can pick immediately!
                        let mut open_tabs = Vec::new();
                        for w in wins.iter().filter(|w| buadive_uia::is_browser_process(&w.process_name)) {
                            if let Ok(tabs) = self.uia.list_browser_tabs(w.hwnd).await {
                                for t in tabs.into_iter().take(12) {
                                    open_tabs.push(format!("\"{}\"", short_label(&t.title, 32)));
                                }
                            }
                        }
                        let open_wins: Vec<String> = wins
                            .iter()
                            .take(8)
                            .map(|w| format!("\"{}\"", short_label(&w.title, 32)))
                            .collect();
                        return Err(anyhow!(
                            "No open tab or window matching '{}'. Open browser tabs: [{}]. Open windows: [{}].",
                            raw_target,
                            open_tabs.join(", "),
                            open_wins.join(", ")
                        ));
                    }
                }
            }

            "open_app" => {
                let app = args.get("app").and_then(|v| v.as_str()).unwrap_or("").trim();
                let extra_args = args.get("args").and_then(|v| v.as_str());
                if app.is_empty() {
                    return Err(anyhow!("open_app requires 'app'"));
                }
                let app_low = app.to_ascii_lowercase();
                if is_self_target_query(&app_low) {
                    return Err(anyhow!(
                        "BUA Dive is already running as the overlay agent — never launch or focus BUA Dive's own window; target the user's app or browser instead"
                    ));
                }
                let reuse_existing = extra_args.is_none() && is_reuse_window_app(&app_low);
                let existing_win = if reuse_existing {
                    self.uia.list_windows().await.ok().and_then(|wins| {
                        wins.into_iter().find(|w| {
                            !w.title.is_empty()
                                && (w.title.to_ascii_lowercase().contains(&app_low)
                                    || w.process_name.to_ascii_lowercase().contains(&app_low))
                        })
                    })
                } else {
                    None
                };
                if let Some(existing) = existing_win {
                    let _ = manage_window_hwnd(existing.hwnd, WindowAction::Focus);
                    summary = format!("Focused {}", short_label(&existing.title, 22));
                    output = format!(
                        "Focused already-open '{}' ({})",
                        existing.title, existing.process_name
                    );
                } else {
                    summary = format!("Opening {}", short_label(app, 22));
                    output = self.apps.launch_app(app, extra_args)?;
                    if observe_after {
                        let wait_budget_ms = if is_slow_launch_app(&app_low) { 4500 } else { 1500 };
                        let deadline = Instant::now() + Duration::from_millis(wait_budget_ms);
                        loop {
                            if step_aborted() {
                                break;
                            }
                            if let Ok(wins) = self.uia.list_windows().await {
                                if let Some(launched) = wins.into_iter().find(|w| {
                                    !w.title.is_empty()
                                        && (w.title.to_ascii_lowercase().contains(&app_low)
                                            || w.process_name.to_ascii_lowercase().contains(&app_low))
                                }) {
                                    let _ = manage_window_hwnd(launched.hwnd, WindowAction::Focus);
                                    // No fixed settle sleep after the window is
                                    // found: the post-action CV watcher proves
                                    // the paint actually settled.
                                    break;
                                }
                            }
                            if Instant::now() >= deadline {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(NAV_POLL_MS)).await;
                        }
                    }
                }
                need_dom_refresh = true;
                settle_ms = 85;
            }

            "list_apps" => {
                let query = args.get("query").and_then(|v| v.as_str());
                let list = self.apps.search(query, 24);
                summary = format!("Listed {} installed apps", list.len());
                if list.is_empty() {
                    output = "No matching installed apps found.".into();
                } else {
                    output = list
                        .into_iter()
                        .map(|a| format!("- {} ({})", a.name, a.source))
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }

            "open_path" => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                summary = format!("Opening {}", short_label(path, 22));
                output = AppCatalog::open_path(path)?;
                need_dom_refresh = true;
                settle_ms = 85;
            }

            "list_files" => {
                let path = args.get("path").and_then(|v| v.as_str());
                let query = args.get("query").and_then(|v| v.as_str());
                let sort_newest = args
                    .get("sort")
                    .and_then(|v| v.as_str())
                    .map(|s| {
                        let l = s.to_ascii_lowercase();
                        l == "newest" || l == "recent" || l == "modified"
                    })
                    .unwrap_or_else(|| {
                        path.is_some_and(|p| p.trim().eq_ignore_ascii_case("downloads"))
                    });
                let (root, entries) = AppCatalog::list_files_sorted(path, query, 30, sort_newest)?;
                summary = format!("Listed {} items in {}", entries.len(), root.display());
                if entries.is_empty() {
                    output = format!("No matching files in {}", root.display());
                } else {
                    let lines: Vec<String> = entries
                        .into_iter()
                        .map(|e| {
                            if e.is_dir {
                                format!("[DIR] {} ({})", e.name, e.path)
                            } else {
                                format!("[FILE {}B] {} ({})", e.size_bytes, e.name, e.path)
                            }
                        })
                        .collect();
                    output = format!(
                        "Dir: {}{}\n{}",
                        root.display(),
                        if sort_newest { " (newest first)" } else { "" },
                        lines.join("\n")
                    );
                }
            }

            "read_file" => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let max_chars = capped_arg(args, "max_chars", 1500, 20_000);
                summary = format!("Reading {}", short_label(path, 22));
                output = AppCatalog::read_file_preview(path, max_chars)?;
            }

            "list_windows" => {
                let wins = self.uia.list_windows().await?;
                summary = format!("Listed {} windows", wins.len());
                output = wins
                    .into_iter()
                    .take(20)
                    .map(|w| {
                        let flag = if w.is_foreground { "*FG* " } else if w.is_minimized { "[min] " } else { "" };
                        format!("{}\"{}\" ({})", flag, w.title, w.process_name)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }

            #[cfg(target_os = "linux")]
            "window_control"
                if !matches!(
                    args.get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("focus")
                        .to_ascii_lowercase()
                        .as_str(),
                    "focus" | "minimize" | "maximize" | "restore" | "close"
                ) =>
            {
                anyhow::ensure!(
                    buadive_cursor::confirm_dialog_hwnd() == 0,
                    "Confirmation pending"
                );
                if let Some(keys) = buadive_uia::desktop_action(args)? {
                    send_hotkey(&keys)?;
                }
                summary = format!("Desktop {}", args["action"].as_str().unwrap_or_default());
                need_dom_refresh = true;
                if native_workspace_check {
                    let compositor = if std::env::var_os("NIRI_SOCKET").is_some_and(|s| !s.is_empty()) {
                        "Niri"
                    } else {
                        "Hyprland"
                    };
                    output = format!("{compositor} confirmed workspace {} is active.", args["workspace"]);
                    settle_ms = 0;
                } else {
                    output = format!("{summary} requested. Verify the new desktop state.");
                    settle_ms = 180;
                }
            }

            "window_control" | "focus_window" => {
                let action_str = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("focus");
                let title_q = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let is_minimize_or_close = matches!(
                    action_str.to_ascii_lowercase().as_str(),
                    "minimize" | "close"
                );
                if is_self_target_query(&title_q) && !is_minimize_or_close {
                    return Err(anyhow!(
                        "Cannot focus/open BUA Dive's own window — focus the user's browser or target app instead"
                    ));
                }
                let is_generic_browser = matches!(
                    title_q.as_str(),
                    "browser" | "my browser" | "the browser" | "web browser"
                );
                let wins = self.uia.list_windows().await?;
                let target_opt = if title_q.is_empty() {
                    wins.into_iter().find(|w| w.is_foreground).or_else(|| {
                        // Allow minimizing/closing if BUA Dive's companion window happens to be foreground
                        // and the user explicitly said "minimize this app" with empty title.
                        is_minimize_or_close
                            .then(|| last_snap.map(|s| s.window.clone()))
                            .flatten()
                            .filter(|w| w.hwnd != 0)
                    })
                } else if is_generic_browser {
                    best_browser_window(wins)
                } else {
                    wins.into_iter().find(|w| {
                        !buadive_uia::is_self_window(w) && window_matches_query(w, &title_q)
                    })
                };

                if target_opt.is_none() && is_generic_browser && action_str.eq_ignore_ascii_case("focus") {
                    summary = "Opening default browser".into();
                    output = AppCatalog::open_url("https://www.google.com/")?;
                    need_dom_refresh = true;
                    settle_ms = 120;
                } else {
                    let target = target_opt
                        .ok_or_else(|| anyhow!("no open window matching '{}'", title_q))?;
                    let action = match action_str.to_ascii_lowercase().as_str() {
                        "minimize" => WindowAction::Minimize,
                        "maximize" => WindowAction::Maximize,
                        "restore" => WindowAction::Restore,
                        "close" => WindowAction::Close,
                        _ => WindowAction::Focus,
                    };
                    // Guard against accidentally closing an entire multi-tab browser window on an
                    // ambiguous ASR typo (e.g. "close main" misheard from "close paint" matching
                    // Dia's "Main: ..." title!). Require an explicit browser name when >1 tab is open.
                    if matches!(action, WindowAction::Close)
                        && buadive_uia::is_browser_process(&target.process_name)
                        && !title_q.is_empty()
                    {
                        let proc_stem = target
                            .process_name
                            .trim_end_matches(".exe")
                            .to_ascii_lowercase();
                        let explicit_browser = is_generic_browser
                            || [
                                "dia", "chrome", "edge", "firefox", "brave", "opera", "vivaldi",
                                "arc", "browser", "window",
                            ]
                            .iter()
                            .any(|b| title_q.contains(b))
                            || (!proc_stem.is_empty() && title_q.contains(&proc_stem));
                        if !explicit_browser {
                            let tab_count = self
                                .uia
                                .list_browser_tabs(target.hwnd)
                                .await
                                .map(|t| t.len())
                                .unwrap_or(0);
                            if tab_count > 1 {
                                return Err(anyhow!(
                                    "Blocked closing multi-tab browser '{}' ({tab_count} open tabs) on ambiguous query '{}'. Name the browser explicitly or close a specific tab/app instead.",
                                    target.title,
                                    title_q
                                ));
                            }
                        }
                    }
                    manage_window_hwnd(target.hwnd, action)?;
                    if is_generic_browser && action_str.eq_ignore_ascii_case("focus") {
                        let deadline = Instant::now() + Duration::from_millis(200);
                        while foreground_window_rect().map(|w| w.0) != Some(target.hwnd) {
                            if Instant::now() >= deadline || step_aborted() {
                                return Err(anyhow!("Browser focus was not confirmed"));
                            }
                            tokio::time::sleep(Duration::from_millis(12)).await;
                        }
                    }
                    summary = format!("{} \"{}\"", action_str, short_label(&target.title, 20));
                    output = format!("Window action '{}' applied to \"{}\"", action_str, target.title);
                    need_dom_refresh = true;
                    settle_ms = 24;
                }
            }

            "click" => {
                let id = args.get("id").and_then(|v| v.as_str());
                let name = args.get("name").and_then(|v| v.as_str());
                let visual = args
                    .get("visual")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let double = args.get("double").and_then(|v| v.as_bool()).unwrap_or(false);
                let right = args.get("right").and_then(|v| v.as_bool()).unwrap_or(false);
                // Image-pixel and visually grounded points were never
                // judged by consent (it cannot map them to a control):
                // remember that so a consequential control under the
                // point is refused below instead of clicked unasked.
                let mut unjudged_point = false;
                let mut explicit_xy = match (
                    args.get("x").and_then(|v| v.as_i64()),
                    args.get("y").and_then(|v| v.as_i64()),
                ) {
                    (Some(x), Some(y)) => Some((x.try_into()?, y.try_into()?)),
                    _ => match (
                        args.get("ix").and_then(|v| v.as_f64()),
                        args.get("iy").and_then(|v| v.as_f64()),
                    ) {
                        (Some(ix), Some(iy)) => {
                            unjudged_point = true;
                            let shot = *self.last_shot.lock();
                            shot.map(|tr| tr.to_screen_point(ix, iy))
                        }
                        _ => None,
                    },
                };

                let mut matched_node: Option<&UiNode> = last_snap.and_then(|s| s.find_node(id, name));
                let number_hit = if matched_node.is_none() {
                    args.get("number")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| self.numbers.resolve(n as usize))
                } else {
                    None
                };
                if let Some((badge_hwnd, _)) = &number_hit {
                    // Badges belong to the window they were shown on: a
                    // badge from another window must not resolve against
                    // this window's element ids or geometry.
                    anyhow::ensure!(
                        badge_window_matches(*badge_hwnd, window),
                        "Numbered badge belongs to a different window. Refresh controls before clicking."
                    );
                }
                if matched_node.is_none() {
                    if let Some((_, ref cand)) = number_hit {
                        matched_node = last_snap.and_then(|s| s.find_node(Some(&cand.element_id), None));
                    }
                }
                // Duplicate control refusal: a name shared by several
                // live controls (tab X vs window X) must not be
                // resolved by coordinates, image pixels, or visual
                // grounding riding along in the same step — identical
                // labels are indistinguishable in pixels too, and a
                // guessed point is exactly the wrong-X failure. Only
                // an exact id/badge identity (matched above) resolves
                // it.
                if matched_node.is_none() {
                    if let Some(err) = duplicate_name_refusal(last_snap, name) {
                        return Err(anyhow!(err));
                    }
                }
                // An identity target with geometry wins over any point
                // in the same step: the point never lands, and consent
                // judged the identity control by its label.
                let identity_wins = matched_node.is_some_and(|n| !n.rect.is_empty());
                explicit_xy = explicit_xy.or_else(|| number_hit.as_ref().map(|(_, c)| c.center()));
                // Dive-Vision 2-Stage Foveated Local Hands: when `visual` is requested (or a `name`
                // isn't in UIA) and local `Dive-Vision-0.8B` has vision ready, ground via 480p
                // coarse + 1:1 native 448x448 crop zoom locally with zero cloud screenshot upload!
                if matched_node.is_none()
                    && explicit_xy.is_none()
                    && cfg.local_reflex_enabled
                    && buadive_providers::discover_dive_vision().has_vision()
                {
                    if let Some(vis_desc) = visual.or(name) {
                        let win_rect = last_snap
                            .map(|s| (s.window.rect.left, s.window.rect.top, s.window.rect.right, s.window.rect.bottom))
                            .filter(|r| r.2 > r.0 && r.3 > r.1);
                        if let Some((pt, _ms, _zoomed)) = ground_visual_foveated(vis_desc, win_rect).await {
                            unjudged_point = true;
                            explicit_xy = Some(pt);
                            if let Some(snap) = last_snap {
                                matched_node = snap
                                    .nodes
                                    .iter()
                                    .filter(|n| {
                                        n.is_enabled
                                            && !n.is_protected
                                            && n.is_interactive()
                                            && n.rect.contains_point(pt.0, pt.1)
                                    })
                                    .min_by_key(|n| n.rect.area());
                            }
                        }
                    }
                }
                #[cfg(windows)]
                if independent && matched_node.is_none() && !right && !double
                    && id.is_none() && name.is_none() && args.get("number").is_none()
                {
                    if let (Some(snap), Some((x, y))) = (last_snap, explicit_xy) {
                        // Only resolve within the observed window. verify_target below
                        // must still confirm the control before any UIA action.
                        matched_node = independent_target(&snap.nodes, x, y)?;
                    }
                }
                // Resolve the agent cursor against live accessibility bounds. A virtual
                // mouse device on the user's Wayland seat would move their pointer.
                #[cfg(target_os = "linux")]
                let hits;
                #[cfg(target_os = "linux")]
                if independent && matched_node.is_none() && !right && !double {
                    if let Some((x, y)) = explicit_xy {
                        anyhow::ensure!(window != 0, "No target window for independent click");
                        let point = buadive_uia::Rect { left: x, top: y, right: x, bottom: y };
                        hits = self.uia.query_region(window, point, 64).await?;
                        matched_node = independent_target(&hits, x, y)?;
                        if matched_node.is_none() {
                            anyhow::ensure!(id.is_none() && name.is_none() && args.get("number").is_none(),
                                "Stale named target. Refresh controls before clicking.");
                            anyhow::ensure!(!last_snap.is_some_and(|s| s.nodes.iter().any(|n|
                                n.rect.contains_point(x,y) && (n.is_protected || (!n.is_enabled && n.is_interactive())))),
                                "Protected or disabled target");
                        }
                    }
                }
                if unjudged_point {
                    let under = matched_node.or_else(|| {
                        let (x, y) = explicit_xy?;
                        last_snap.and_then(|snap| {
                            snap.nodes
                                .iter()
                                .filter(|n| n.is_interactive() && n.rect.contains_point(x, y))
                                .min_by_key(|n| n.rect.area())
                        })
                    });
                    if let Some(node) = under {
                        if unjudged_point_refused(name, &node.name, identity_wins) {
                            return Err(anyhow!(
                                "Refusing to click '{}' from image/visual coordinates: consent cannot judge that point. Click it by exact id or name so approval can ask first.",
                                node.name
                            ));
                        }
                    }
                }
                let target_label = matched_node
                    .map(|n| if !n.name.is_empty() { n.name.clone() } else { n.id.clone() })
                    .or_else(|| name.map(|s| s.to_string()))
                    .or_else(|| visual.map(|s| s.to_string()))
                    .or_else(|| id.map(|s| s.to_string()))
                    .unwrap_or_else(|| {
                        explicit_xy
                            .map(|(x, y)| format!("({},{})", x, y))
                            .unwrap_or_else(|| "target".into())
                    });
                summary = format!("Clicking \"{}\"", short_label(&target_label, 20));

                // A click resolving to a window/tab Close X is rewritten
                // or rejected, never clicked (duplicate Close ambiguity).
                let is_browser = last_snap.is_some_and(|s| {
                    buadive_uia::is_browser_process(&s.window.process_name)
                });
                let close_guard = matched_node.and_then(|n| {
                    close_click_guard(
                        &n.name,
                        n.rect,
                        last_snap.map(|s| s.window.rect),
                        is_browser,
                        n.layer.is_some() || n.dialog_title.is_some(),
                        close_x_is_active_tab(last_snap, &n.name, n.rect),
                    )
                });
                let identity_click =
                    id.is_some() || name.is_some() || args.get("number").is_some();

                // Glide first (visible mode waits for arrival), then
                // verify live right before acting so the check is not
                // stale by the time the click fires.
                let coords = if close_guard.is_some() {
                    None
                } else {
                    matched_node
                        .filter(|n| !n.rect.is_empty())
                        .map(|n| n.center())
                        .or(explicit_xy)
                };
                if let Some((cx, cy)) = coords {
                    let glide_ms = cfg.cursor_glide_ms;
                    if !glide_and_await(
                        cursor,
                        cx,
                        cy,
                        glide_ms,
                        &summary,
                        independent,
                        &cancel_hub,
                    )
                    .await?
                    {
                        aborted_by_user = true;
                    }
                }

                if aborted_by_user {
                    output = "Aborted by user override.".into();
                } else if let Some(guard) = close_guard {
                    check_cancel()?;
                    match guard {
                        CloseRewrite::CloseTab => {
                            // No observed window: ctrl+w would close a
                            // tab in whatever is foreground.
                            anyhow::ensure!(window != 0, "No window for close-tab hotkey");
                            let _ = focus_window_by_hwnd(window);
                            ensure_foreground_window(window, "close-tab hotkey")?;
                            check_cancel()?;
                            send_hotkey(CLOSE_TAB)?;
                            output =
                                "Closed the current tab via hotkey (never click a tab/window Close X)."
                                    .into();
                        }
                        CloseRewrite::CloseWindow => {
                            anyhow::ensure!(window != 0, "No window to close");
                            manage_window_hwnd(window, WindowAction::Close)?;
                            output =
                                "Closed the window (rewritten from its Close X; never click duplicate Close elements)."
                                    .into();
                        }
                        CloseRewrite::Reject(message) => {
                            return Err(anyhow!(message));
                        }
                    }
                } else if let Some(node) = matched_node {
                    if node.is_protected {
                        return Err(anyhow!(
                            "Blocked: '{}' is a protected password field",
                            node.name
                        ));
                    }
                    // DIVE3 §3.1: re-verify live UIA properties right
                    // before clicking so moving/reordering lists or
                    // morphed destructive labels abort safely. An
                    // unverifiable id/name/number target fails closed:
                    // acting on snapshot geometry (or invoking a stale
                    // cache id) can hit a different control entirely.
                    let verified = verified_target(&self.uia, node, last_snap).await?;
                    if verified.is_none() && identity_click {
                        return Err(anyhow!(
                            "Stale accessibility target. Refresh controls before clicking."
                        ));
                    }
                    if let Some((effective_id, live_center)) = verified {
                        #[cfg(target_os = "linux")]
                        check_cancel()?;
                        let is_explorer_file_item = last_snap.is_some_and(|s| {
                            s.window.process_name.eq_ignore_ascii_case("explorer.exe")
                                && matches!(node.role.as_str(), "item" | "edit" | "group")
                        });
                        let is_chromium = last_snap
                            .is_some_and(|s| is_chromium_or_browser(&s.window.process_name));
                        let prefer_hw_click = prefer_hardware_click(
                            independent,
                            double,
                            right,
                            &node.role,
                            is_chromium,
                            is_explorer_file_item,
                            true,
                        );
                        if !prefer_hw_click {
                            // UIA pattern first (pointer-independent mode,
                            // containers/text), hardware/touch fallback.
                            // Chromium LegacyIAccessible stub success does
                            // not count: it reports S_OK without firing
                            // React onClick.
                            let activation = if independent && node.role == "edit" {
                                self.uia.focus(&effective_id).await
                            } else if independent
                                && node.actions.contains(&buadive_uia::UiAction::Select)
                                && !node.actions.contains(&buadive_uia::UiAction::Invoke)
                            {
                                self.uia.select(&effective_id).await
                            } else {
                                self.uia.invoke(&effective_id).await
                            };
                            match activation {
                                Ok(res)
                                    if res.used_pattern
                                        && !(is_chromium
                                            && res.message.contains("LegacyIAccessible")) =>
                                {
                                    output = format!("{} (\"{}\")", res.message, node.name);
                                }
                                Ok(res)
                                    if res.outcome == buadive_uia::InvokeOutcome::Unknown =>
                                {
                                    // May have fired: never a second activation.
                                    output = format!(
                                        "{} (\"{}\") Verify the result; do not click again.",
                                        res.message, node.name
                                    );
                                }
                                _ => {
                                    let (cx, cy) = live_center;
                                    check_cancel()?;
                                    if !glide_to_live(cursor, coords, live_center, cfg.cursor_glide_ms, &summary, independent, &cancel_hub).await? {
                                        aborted_by_user = true;
                                        output = "Aborted by user override.".into();
                                    } else {
                                        // UIA-first: the live element under
                                        // the point must still be this
                                        // control, not an overlay that
                                        // appeared during activation.
                                        let expected = node_at_live_center(node, live_center);
                                        validate_click_point(&self.uia, window, Some(&expected), cx, cy, name, unjudged_point).await?;
                                        check_cancel()?;
                                        let touched = click_fallback_dispatch(
                                            independent,
                                            window,
                                            cx,
                                            cy,
                                            false,
                                            false,
                                            "click fallback",
                                        )?;
                                        output = if touched {
                                            format!("UIA activation failed; sent independent touch to \"{}\" at ({cx},{cy}). Verify the result visually.", node.name)
                                        } else {
                                            format!("Sent click to \"{}\" at ({},{})", node.name, cx, cy)
                                        };
                                    }
                                }
                            }
                        } else {
                            let (cx, cy) = live_center;
                            check_cancel()?;
                            if !glide_to_live(cursor, coords, live_center, cfg.cursor_glide_ms, &summary, independent, &cancel_hub).await? {
                                aborted_by_user = true;
                                output = "Aborted by user override.".into();
                            } else {
                                // Verified identity is not topmost
                                // identity: an overlay covering the
                                // centre would take the hardware
                                // click. ElementFromPoint decides.
                                let expected = node_at_live_center(node, live_center);
                                validate_click_point(&self.uia, window, Some(&expected), cx, cy, name, unjudged_point).await?;
                                check_cancel()?;
                                click_fallback_dispatch(
                                    independent,
                                    window,
                                    cx,
                                    cy,
                                    right,
                                    double,
                                    "pointer click",
                                )?;
                                output = format!("Sent click to \"{}\" at ({},{})", node.name, cx, cy);
                            }
                        }
                    } else if let Some((cx, cy)) = explicit_xy {
                        // Unverified incidental node (coordinate/visual
                        // click): act on the explicit point only, never
                        // invoke the unverified element. The live
                        // element under the point must not positively
                        // be a different/protected/disabled control.
                        validate_click_point(&self.uia, window, Some(node), cx, cy, name, unjudged_point).await?;
                        check_cancel()?;
                        let touched = click_fallback_dispatch(
                            independent,
                            window,
                            cx,
                            cy,
                            right,
                            double,
                            "coordinate click",
                        )?;
                        output = if touched {
                            format!("Sent independent touch at ({cx},{cy}). Verify the result visually.")
                        } else {
                            format!("Sent click to ({},{})", cx, cy)
                        };
                    } else {
                        return Err(anyhow!(
                            "Stale accessibility target. Refresh controls before clicking."
                        ));
                    }
                } else if let Some((cx, cy)) = explicit_xy {
                    // Pointer-independent coordinate click: a touch contact on
                    // Windows (`window_tap`) and Linux (`independent_tap`), never
                    // the real pointer. Double/right have no touch equivalent.
                    if let Some(err) =
                        unsupported_independent_click(click_fallback(independent, right, double))
                    {
                        return Err(err);
                    }
                    #[cfg(any(target_os = "linux", windows))]
                    let touch = independent && !right && !double;
                    #[cfg(not(any(target_os = "linux", windows)))]
                    let touch = false;
                    if touch {
                        validate_click_point(&self.uia, window, None, cx, cy, name, unjudged_point).await?;
                        check_cancel()?;
                        #[cfg(target_os = "linux")]
                        {
                            let target = &last_snap.ok_or_else(|| anyhow!("No window for independent tap"))?.window;
                            buadive_cursor::input::independent_tap(target, cx, cy, || check_cancel().is_err())
                                .await.map_err(|e| anyhow!("No accessible control. Independent tap unavailable ({e}). Do not repeat blind clicks or search the page for a control."))?;
                        }
                        #[cfg(windows)]
                        {
                            check_cancel()?;
                            anyhow::ensure!(window != 0, "No window for independent tap");
                            buadive_cursor::input::window_tap(window, cx, cy)
                                .map_err(|e| anyhow!("No accessible control. Independent touch unavailable ({e}). Do not repeat blind clicks or search the page for a control."))?;
                        }
                        output = format!("Sent independent touch at ({cx},{cy}). Verify the result visually.");
                    } else {
                        // Safety guard (multi-monitor sign-drop protection): block raw `(x, y)`
                        // coordinate clicks that fall far outside the active window bounds (e.g.
                        // dropping a minus sign `y=+1085` when active window is on an upper monitor
                        // at `y=-2171..-61`, which would otherwise click the desktop and select files!).
                        if let Some(win) = last_snap.map(|s| s.window.rect).filter(|r| !r.is_empty()) {
                            if point_way_outside_window(win, cx, cy) {
                                return Err(anyhow!(
                                    "Blocked off-window click at ({cx},{cy}): active window is [{},{}..{},{}] — check coordinate signs (upper/left monitors use negative coords!) and stay inside WIN bounds!",
                                    win.left, win.top, win.right, win.bottom
                                ));
                            }
                        }
                        // UIA-first grounding: a live protected,
                        // disabled, or unjudged consequential control
                        // under the point refuses the coordinate
                        // click, however fresh the snapshot looked.
                        validate_click_point(&self.uia, window, None, cx, cy, name, unjudged_point).await?;
                        check_cancel()?;
                        click_fallback_dispatch(
                            independent, window, cx, cy, right, double, "coordinate click",
                        )?;
                        output = format!("Sent click to ({},{})", cx, cy);
                    }
                } else {
                    return Err(anyhow!(
                        "click target not found (id={:?}, name={:?}); check latest UIA IDs or pass (x,y)",
                        id,
                        name
                    ));
                }
                need_dom_refresh = !aborted_by_user;
                settle_ms = 24;
            }

            "type_text" => {
                let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                ensure_text_within_cap("type_text", text)?;
                let id = args.get("id").and_then(|v| v.as_str());
                let name = args.get("name").and_then(|v| v.as_str());
                let clear = args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
                let press_enter = args.get("press_enter").and_then(|v| v.as_bool()).unwrap_or(false);

                summary = type_text_summary(text);
                let matched_node = last_snap.and_then(|s| s.find_node(id, name));

                if let Some(node) = matched_node.filter(|n| n.role == "edit" && n.name.to_lowercase().contains("comment")) {
                    if !matches!(self.uia.verify_target(&node.id,&node.role,&node.name,node.rect).await,
                        Ok(buadive_uia::TargetVerification::Matched { center }) if center == node.center()) {
                        return Err(anyhow!("Comment editor moved or expired. Refresh the thread before typing."));
                    }
                }
                let mut value_set = false;
                if let Some(node) = matched_node {
                    if node.is_protected {
                        return Err(anyhow!(
                            "Blocked: '{}' is a protected password field; enter credentials manually",
                            node.name
                        ));
                    }
                    // Act on the live-verified (possibly rescued) id and
                    // centre; an unverifiable typing target fails closed
                    // instead of clicking/typing at snapshot geometry.
                    let (effective_id, (cx, cy)) =
                        verified_target(&self.uia, node, last_snap)
                            .await?
                            .ok_or_else(|| {
                                anyhow!("Stale typing target. Refresh controls before typing.")
                            })?;
                    if !aborted_by_user {
                        // NEVER use UIA `ValuePattern::SetValue` on Chromium/Electron/browser editors
                        // (WhatsApp Web Lexical, Slack, Discord, Docs, Gmail) — Chromium returns S_OK
                        // without firing React/Lexical input events, leaving the box visually blank!
                        let is_browser_editor = last_snap
                            .is_some_and(|s| is_chromium_or_browser(&s.window.process_name));
                        if clear && node.role == "edit" && !press_enter && !is_browser_editor {
                            let res = self.uia.set_value(&effective_id, text).await?;
                            if res.outcome == buadive_uia::InvokeOutcome::Unknown {
                                // The value may already have landed: a
                                // clear+retype fallback could duplicate
                                // or clobber it. Verify, never retype.
                                return Err(anyhow!(
                                    "{} Verify the field contents before typing again.",
                                    res.message
                                ));
                            }
                            value_set = res.used_pattern;
                        }
                        if !value_set {
                            if window != 0 {
                                let _ = focus_window_by_hwnd(window);
                            }
                            let focused = self.uia.focus(&effective_id).await;
                            check_cancel()?;
                            if independent {
                                anyhow::ensure!(focused?.used_pattern, "Unable to focus the requested field");
                            } else {
                                // Visible mode: glide there, wait for
                                // arrival, then a real click — and if
                                // that click fails, typing must not
                                // proceed into whatever had focus.
                                if !glide_and_await(
                                    cursor,
                                    cx,
                                    cy,
                                    cfg.cursor_glide_ms,
                                    &summary,
                                    independent,
                                    &cancel_hub,
                                )
                                .await?
                                {
                                    aborted_by_user = true;
                                } else {
                                    // Verified identity is not topmost
                                    // identity: an overlay over the
                                    // field centre would take the
                                    // click and the typed text.
                                    let expected = node_at_live_center(node, (cx, cy));
                                    validate_click_point(&self.uia, window, Some(&expected), cx, cy, name, false).await?;
                                    check_cancel()?;
                                    mouse_click(window, cx, cy, false, false).map_err(|e| {
                                        anyhow!("Could not click the typing target \"{}\" at ({cx},{cy}): {e}. Not typing.", node.name)
                                    })?;
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }
                } else if id.is_some() || name.is_some() {
                    return Err(anyhow!("Typing target missing from the observed window"));
                } else if last_snap.is_some_and(|s| {
                    s.nodes.iter().any(|n| n.has_focus && n.is_protected)
                }) {
                    // Untargeted typing lands in the focused field:
                    // a focused password field is blocked exactly
                    // like a named one, never typed into by omission.
                    return Err(anyhow!(
                        "Blocked: the focused field is a protected password field; enter credentials manually"
                    ));
                } else {
                    if window != 0 {
                        let _ = focus_window_by_hwnd(window);
                    }
                }

                if aborted_by_user {
                    output = "Aborted by user override.".into();
                } else {
                    // Keyboard input lands in the foreground window:
                    // re-check foreground + cancel immediately before
                    // each keyboard stage, on every platform.
                    if clear && !value_set {
                        check_cancel()?;
                        ensure_foreground_window(window, "clearing the field")?;
                        send_hotkey(SELECT_ALL)?;
                        if text.is_empty() {
                            check_cancel()?;
                            ensure_foreground_window(window, "clearing the field")?;
                            send_hotkey("backspace")?;
                        }
                    }
                    if !value_set && !text.is_empty() {
                        check_cancel()?;
                        ensure_foreground_window(window, "typing")?;
                        type_unicode_text(text)?;
                    }
                    if press_enter {
                        check_cancel()?;
                        ensure_foreground_window(window, "pressing Enter")?;
                        send_hotkey("enter")?;
                    }
                    output = format!(
                        "Typed {} chars{}",
                        text.chars().count(),
                        if press_enter { " + Enter" } else { "" }
                    );
                }
                need_dom_refresh = !aborted_by_user;
                settle_ms = if press_enter { 50 } else { 16 };
            }

            "toggle" => {
                let id = args.get("id").and_then(|v| v.as_str());
                let name = args.get("name").and_then(|v| v.as_str());
                let node = last_snap
                    .and_then(|s| s.find_node(id, name))
                    .ok_or_else(|| anyhow!("toggle target not found"))?;
                let wanted = args["expect_checked"].as_bool();
                let current = node.state.as_deref().and_then(crate::verify::checked_value);
                let already_set = wanted.is_some() && wanted == current;
                if wanted.is_some() && current.is_none() {
                    return Err(anyhow!("Cannot verify current toggle state. Refresh before changing it."));
                }
                summary = format!("Toggling \"{}\"", short_label(&node.name, 20));
                if already_set {
                    output = format!("{} is already in the requested state", node.name);
                } else {
                    if !node.rect.is_empty() {
                        let (cx, cy) = node.center();
                        if !glide_and_await(
                            cursor,
                            cx,
                            cy,
                            cfg.cursor_glide_ms,
                            &summary,
                            independent,
                            &cancel_hub,
                        )
                        .await?
                        {
                            aborted_by_user = true;
                        }
                    }
                    if aborted_by_user {
                        output = "Aborted by user override.".into();
                    } else {
                        let (effective_id, live_center) =
                            verified_target(&self.uia, node, last_snap)
                                .await?
                                .ok_or_else(|| {
                                    anyhow!("Stale accessibility target. Refresh controls before toggling.")
                                })?;
                        match self.uia.toggle(&effective_id).await {
                            Ok(res) if res.used_pattern => output = res.message,
                            Ok(res) if res.outcome == buadive_uia::InvokeOutcome::Unknown => {
                                // Toggle may have fired: a fallback click
                                // would toggle it straight back.
                                output = format!(
                                    "{} (\"{}\") Verify the state; do not toggle again.",
                                    res.message, node.name
                                );
                            }
                            _ => {
                                let (cx, cy) = live_center;
                                check_cancel()?;
                                let glide_from = (!node.rect.is_empty()).then(|| node.center());
                                if !glide_to_live(cursor, glide_from, live_center, cfg.cursor_glide_ms, &summary, independent, &cancel_hub).await? {
                                    aborted_by_user = true;
                                    output = "Aborted by user override.".into();
                                } else {
                                let expected = node_at_live_center(node, live_center);
                                validate_click_point(&self.uia, window, Some(&expected), cx, cy, name, false).await?;
                                check_cancel()?;
                                let touched = click_fallback_dispatch(
                                    independent, window, cx, cy, false, false, "toggle fallback",
                                )?;
                                output = if touched {
                                    format!("UIA toggle failed; sent independent touch to \"{}\" at ({cx},{cy}). Verify the result visually.", node.name)
                                } else {
                                    format!("Clicked to toggle \"{}\"", node.name)
                                };
                                }
                            }
                        }
                    }
                }
                need_dom_refresh = !aborted_by_user && !already_set;
                settle_ms = 24;
            }

            "select" => {
                let id = args.get("id").and_then(|v| v.as_str());
                let name = args.get("name").and_then(|v| v.as_str());
                let node = last_snap
                    .and_then(|s| s.find_node(id, name))
                    .ok_or_else(|| anyhow!("select target not found"))?;
                summary = format!("Selecting \"{}\"", short_label(&node.name, 20));
                if !node.rect.is_empty() {
                    let (cx, cy) = node.center();
                    if !glide_and_await(
                        cursor,
                        cx,
                        cy,
                        cfg.cursor_glide_ms,
                        &summary,
                        independent,
                        &cancel_hub,
                    )
                    .await?
                    {
                        aborted_by_user = true;
                    }
                }
                if aborted_by_user {
                    output = "Aborted by user override.".into();
                } else {
                    let (effective_id, live_center) =
                        verified_target(&self.uia, node, last_snap)
                            .await?
                            .ok_or_else(|| {
                                anyhow!("Stale accessibility target. Refresh controls before selecting.")
                            })?;
                    match self.uia.select(&effective_id).await {
                        Ok(res) if res.used_pattern => output = res.message,
                        Ok(res) if res.outcome == buadive_uia::InvokeOutcome::Unknown => {
                            output = format!(
                                "{} (\"{}\") Verify the selection; do not select again.",
                                res.message, node.name
                            );
                        }
                        _ => {
                            let (cx, cy) = live_center;
                            check_cancel()?;
                            let glide_from = (!node.rect.is_empty()).then(|| node.center());
                            if !glide_to_live(cursor, glide_from, live_center, cfg.cursor_glide_ms, &summary, independent, &cancel_hub).await? {
                                aborted_by_user = true;
                                output = "Aborted by user override.".into();
                            } else {
                            let expected = node_at_live_center(node, live_center);
                            validate_click_point(&self.uia, window, Some(&expected), cx, cy, name, false).await?;
                            check_cancel()?;
                            let touched = click_fallback_dispatch(
                                independent, window, cx, cy, false, false, "select fallback",
                            )?;
                            output = if touched {
                                format!("UIA select failed; sent independent touch to \"{}\" at ({cx},{cy}). Verify the result visually.", node.name)
                            } else {
                                format!("Clicked to select \"{}\"", node.name)
                            };
                            }
                        }
                    }
                }
                need_dom_refresh = !aborted_by_user;
                settle_ms = 24;
            }

            "expand" => {
                let id = args.get("id").and_then(|v| v.as_str());
                let name = args.get("name").and_then(|v| v.as_str());
                let expand = args.get("expand").and_then(|v| v.as_bool()).unwrap_or(true);
                let node = last_snap
                    .and_then(|s| s.find_node(id, name))
                    .ok_or_else(|| anyhow!("expand target not found"))?;
                summary = format!("{} \"{}\"", if expand { "Expanding" } else { "Collapsing" }, short_label(&node.name, 18));
                if !node.rect.is_empty() {
                    let (cx, cy) = node.center();
                    if !glide_and_await(
                        cursor,
                        cx,
                        cy,
                        cfg.cursor_glide_ms,
                        &summary,
                        independent,
                        &cancel_hub,
                    )
                    .await?
                    {
                        aborted_by_user = true;
                    }
                }
                if aborted_by_user {
                    output = "Aborted by user override.".into();
                } else {
                    let (effective_id, live_center) =
                        verified_target(&self.uia, node, last_snap)
                            .await?
                            .ok_or_else(|| {
                                anyhow!("Stale accessibility target. Refresh controls before expanding.")
                            })?;
                    match self.uia.expand(&effective_id, expand).await {
                        Ok(res) if res.used_pattern => output = res.message,
                        Ok(res) if res.outcome == buadive_uia::InvokeOutcome::Unknown => {
                            output = format!(
                                "{} (\"{}\") Verify the state; do not expand again.",
                                res.message, node.name
                            );
                        }
                        _ => {
                            let (cx, cy) = live_center;
                            check_cancel()?;
                            let glide_from = (!node.rect.is_empty()).then(|| node.center());
                            if !glide_to_live(cursor, glide_from, live_center, cfg.cursor_glide_ms, &summary, independent, &cancel_hub).await? {
                                aborted_by_user = true;
                                output = "Aborted by user override.".into();
                            } else {
                            let expected = node_at_live_center(node, live_center);
                            validate_click_point(&self.uia, window, Some(&expected), cx, cy, name, false).await?;
                            check_cancel()?;
                            let touched = click_fallback_dispatch(
                                independent, window, cx, cy, false, false, "expand fallback",
                            )?;
                            output = if touched {
                                format!("UIA expand failed; sent independent touch to \"{}\" at ({cx},{cy}). Verify the result visually.", node.name)
                            } else {
                                format!("Clicked to toggle expand \"{}\"", node.name)
                            };
                            }
                        }
                    }
                }
                need_dom_refresh = !aborted_by_user;
                settle_ms = 24;
            }

            "hotkey" | "escape" | "press" | "press_key" | "keypress" | "key" => {
                let keys_owned = if tool == "escape" {
                    "escape".to_string()
                } else {
                    extract_hotkey_string(args)
                };
                let keys = keys_owned.as_str();
                let explicit_hover = match (
                    args.get("x").and_then(|v| v.as_i64()),
                    args.get("y").and_then(|v| v.as_i64()),
                ) {
                    (Some(x), Some(y)) => Some((x.try_into()?, y.try_into()?)),
                    _ => None,
                };
                // Hover-routed apps (Blender GHOST 3D viewport, Krita, Excalidraw, Figma, etc.)
                // route shortcuts to whichever panel the pointer is hovering over — automatically
                // hover the active viewport center inside BatchCursorScope if no explicit (x,y) was given.
                let hover_xy = explicit_hover.or_else(|| {
                    last_snap.and_then(|snap| viewport_hover_point(snap))
                });
                summary = format!("Pressing {}", keys);
                #[cfg(target_os = "linux")]
                if frame_follows_keys {
                    // Never steal focus to continue a rapid sequence after a
                    // switch. Revalidate each key against the live foreground.
                    let live = self.uia.foreground_window_info().await?;
                    anyhow::ensure!(window != 0 && live.hwnd == window
                        && !cfg.is_app_excluded(&live.process_name, &live.title)
                        && !buadive_uia::is_self_window(&live),
                        "Active window changed before keyboard input");
                    check_cancel()?;
                }
                if window != 0 && !frame_follows_keys {
                    let _ = focus_window_by_hwnd(window);
                }
                // The hotkey lands in the foreground window: verify it
                // is still the observed one (after the focus attempt)
                // and that the user has not cancelled, immediately
                // before sending. Pure Escape is exempt from the
                // foreground block — it must reach whatever popup or
                // dialog currently holds focus.
                let check_before_keys = || -> Result<()> {
                    check_cancel()?;
                    let k = keys.trim().to_ascii_lowercase();
                    if k != "escape" && k != "esc" {
                        ensure_foreground_window(window, "sending the hotkey")?;
                    }
                    Ok(())
                };
                if let Some((hx, hy)) = hover_xy.filter(|_| !independent) {
                    let _scope = BatchCursorScope::enter();
                    let _ = hover_point(window, hx, hy);
                    check_before_keys()?;
                    send_hotkey(keys)?;
                } else {
                    check_before_keys()?;
                    send_hotkey(keys)?;
                }
                if last_snap.is_some_and(is_3d_viewport_app) {
                    let kl = keys.trim().to_ascii_lowercase();
                    let extra_ms = match kl.as_str() {
                        "ctrl+pageup" | "ctrl+pagedown" | "alt+p" => 240,
                        "alt+n" | "z" | "escape" | "esc" => 120,
                        _ => 0,
                    };
                    if extra_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(extra_ms)).await;
                    }
                }
                output = format!("Sent hotkey '{}'", keys);
                need_dom_refresh = true;
                // Preserve the key-down/up interval and the final accessibility
                // refresh. The requested frame replaces the additional CV poll.
                settle_ms = if frame_follows_keys { 0 } else { 24 };
            }

            "scroll" => {
                let dir = args
                    .get("direction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("down");
                let raw_amount = args.get("amount").and_then(|v| v.as_i64()).unwrap_or(3).clamp(-10_000, 10_000) as i32;
                let amount = normalize_scroll_ticks(raw_amount);
                let id = args.get("id").and_then(|v| v.as_str());
                let name = args.get("name").and_then(|v| v.as_str());
                let explicit_xy = args
                    .get("x")
                    .and_then(|v| v.as_i64())
                    .zip(args.get("y").and_then(|v| v.as_i64()))
                    .map(|(x, y)| (x.clamp(-100_000, 100_000) as i32, y.clamp(-100_000, 100_000) as i32));
                let require_panel = args
                    .get("require_panel")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                summary = format!("Scrolling {}", dir);
                if let Some(snap) = last_snap {
                    let (point, target_kind, panel_rect) = resolve_scroll_target_detailed(
                        snap,
                        id,
                        name,
                        explicit_xy,
                        require_panel,
                        None,
                    )?;
                    scroll_panel_rect = Some(panel_rect);
                    scroll_point = Some(point);
                    // An inferred viewport center is not a visible target.
                    cue((explicit_xy.is_some() || id.is_some() || name.is_some()).then_some(point), &summary, false)?;
                    // Chromium/Electron UIA ScrollPattern frequently reports success without moving
                    // web scrollers (e.g. LinkedIn/YouTube/Dia). Use hardware SendInput wheel at target
                    // directly for browser/Electron hosts, and UIA ScrollPattern for native Win32 lists.
                    let accessible = if independent {
                        id.or_else(|| snap.find_node(None, name).map(|n| n.id.as_str()))
                            .or_else(|| {
                                if explicit_xy.is_none() && !require_panel {
                                    snap.nodes
                                        .iter()
                                        .filter(|n| {
                                            n.is_enabled
                                                && n.actions.contains(&buadive_uia::UiAction::Scroll)
                                                && n.rect.contains_point(point.0, point.1)
                                        })
                                        .min_by_key(|n| n.rect.area())
                                        .map(|n| n.id.as_str())
                                } else {
                                    None
                                }
                            })
                    } else {
                        id.filter(|_| explicit_xy.is_none() && !is_chromium_or_browser(&snap.window.process_name))
                    };
                    // Unknown means the pattern scroll may already have
                    // moved the panel: falling through to keyboard/wheel
                    // would double-scroll. Only a definitive NotInvoked
                    // (or a send failure that never queued) may fall back.
                    let scrolled = match accessible {
                        Some(elem_id) => match self.uia.scroll(elem_id, dir).await {
                            Ok(res) if res.used_pattern
                                || res.outcome == buadive_uia::InvokeOutcome::Unknown =>
                            {
                                Some(res)
                            }
                            _ => None,
                        },
                        None => None,
                    };
                    if let Some(res) = scrolled {
                        output = if res.outcome == buadive_uia::InvokeOutcome::Unknown {
                            format!("{} Verify the scroll position; do not scroll again.", res.message)
                        } else {
                            res.message
                        };
                    } else if cfg!(target_os = "linux") && independent && id.is_none() && name.is_none()
                        && explicit_xy.is_none() && !require_panel && snap.window.is_foreground
                        && matches!(dir, "up" | "down")
                    {
                        // Only unscoped page navigation can safely use keyboard scrolling.
                        #[cfg(target_os = "linux")]
                        check_cancel()?;
                        send_hotkey(if dir == "down" { "pagedown" } else { "pageup" })?;
                        output = format!("Sent page {dir} to the active window");
                    } else {
                        check_pointer_fallback()?;
                        mouse_scroll(window, point, dir, amount)?;
                        output = format!("Sent scroll {} x{} at ({},{}) [{}]",
                            dir, amount, point.0, point.1, target_kind);
                    }
                } else if require_panel {
                    return Err(anyhow!("panel_unresolved: missing foreground tree"));
                } else if id.is_none() && name.is_none() {
                    let (fg_hwnd, l, t, r, b) = foreground_window_rect()
                        .ok_or_else(|| anyhow!("Scroll requires an active foreground window"))?;
                    let center = explicit_xy.unwrap_or(((l + r) / 2, (t + b) / 2));
                    cue(None, &summary, false)?;
                    ensure_foreground_pointer_allowed(cfg.pointer_independent_mode, tool)?;
                    mouse_scroll(fg_hwnd, center, dir, amount)?;
                    output = format!("Sent scroll {} x{} at ({},{})", dir, amount, center.0, center.1);
                } else {
                    return Err(anyhow!("Scroll by element id/name requires an observed window"));
                }
                need_dom_refresh = true;
                settle_ms = 24;
            }

            "drag" => {
                ensure_foreground_pointer_allowed(cfg.pointer_independent_mode, "drag")?;
                let req = parse_drag_request(args, last_snap)?;
                let mod_prefix = req
                    .modifiers
                    .as_deref()
                    .filter(|m| !m.is_empty())
                    .map(|m| format!("{m}+"))
                    .unwrap_or_default();
                summary = if req.button != MouseButton::Left || !mod_prefix.is_empty() {
                    format!(
                        "{}{} drag ({},{})->({},{})",
                        mod_prefix,
                        req.button.label(),
                        req.fx,
                        req.fy,
                        req.tx,
                        req.ty
                    )
                } else {
                    format!("Dragging ({},{})->({},{})", req.fx, req.fy, req.tx, req.ty)
                };
                let opts = DragOptions {
                    button: Some(req.button),
                    modifiers: req.modifiers.as_deref(),
                    hold_ms: req.hold_ms,
                    step_ms: req.step_ms,
                    steps: req.steps,
                    duration_ms: args.get("duration_ms").and_then(|v| v.as_u64()).map(|v| v.min(10_000)),
                    easing: args
                        .get("easing")
                        .and_then(|v| v.as_str())
                        .map(EaseCurve::from_str_loose)
                        .unwrap_or_default(),
                    relative: req.relative,
                };
                // The press point is an actuation like a click: a
                // sign-dropped source presses a desktop icon and
                // drags it, and a protected/disabled control under
                // the source swallows the press while the drag is
                // reported as done. Canvas/viewport sources have no
                // element at the point — no evidence, no refusal.
                // The release point is not validated: dragging a
                // slider/window/selection legitimately ends over
                // disabled or unrelated controls.
                if req.explicit_from {
                    if let Some(win) = last_snap.map(|s| s.window.rect).filter(|r| !r.is_empty()) {
                        anyhow::ensure!(
                            !point_way_outside_window(win, req.fx, req.fy),
                            "Blocked off-window drag source at ({},{}): active window is [{},{}..{},{}] — check coordinate signs (upper/left monitors use negative coords!)",
                            req.fx, req.fy, win.left, win.top, win.right, win.bottom
                        );
                    }
                }
                validate_click_point(&self.uia, window, None, req.fx, req.fy, None, false).await?;
                check_cancel()?;
                cue(Some((req.fx, req.fy)), &format!("{} drag", req.button.label()), false)?;
                let res = mouse_drag_cancellable(window, req.fx, req.fy, req.tx, req.ty, &opts, cursor, || {
                    step_aborted()
                });
                if res.is_err() {
                    let _ = emergency_release_all_inputs();
                }
                res?;
                output = summary.clone();
                need_dom_refresh = true;
                settle_ms = if req.is_3d { 48 } else { 24 };
            }

            "hold_key" => {
                let key = args
                    .get("key")
                    .or_else(|| args.get("keys"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if key.is_empty() {
                    return Err(anyhow!("hold_key requires non-empty 'key'"));
                }
                let duration_ms = args
                    .get("duration_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(300)
                    .clamp(20, 5000);
                summary = format!("Holding '{}' ({}ms)", key, duration_ms);
                let res = hold_key(window, key, duration_ms, || {
                    step_aborted()
                });
                if res.is_err() {
                    let _ = emergency_release_all_inputs();
                }
                let held_ms = res?;
                output = format!("Held '{}' for {}ms and released cleanly.", key, held_ms);
                need_dom_refresh = true;
                settle_ms = 20;
            }

            "relative_move" => {
                ensure_foreground_pointer_allowed(cfg.pointer_independent_mode, "relative_move")?;
                let dx = args.get("dx").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let dy = args.get("dy").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let duration_ms = args
                    .get("duration_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(160)
                    .clamp(16, 4000);
                let easing = args
                    .get("easing")
                    .and_then(|v| v.as_str())
                    .map(EaseCurve::from_str_loose)
                    .unwrap_or(EaseCurve::EaseInOut);
                summary = format!("Moving pointer ({:+},{:+})", dx, dy);
                relative_move(window, dx, dy, duration_ms, easing, || {
                    step_aborted()
                })?;
                output = format!("Moved pointer relatively by ({:+},{:+}) over {}ms.", dx, dy, duration_ms);
                need_dom_refresh = false;
                settle_ms = 16;
            }

            "drag_drop" => {
                ensure_foreground_pointer_allowed(cfg.pointer_independent_mode, "drag_drop")?;
                // Support dragging ONE OR MULTIPLE files/items natively without copy/paste!
                let mut src_points: Vec<(i32, i32)> = Vec::new();
                let mut src_labels: Vec<String> = Vec::new();
                // Expected live identity per source point (id/name
                // sources), validated at the press point before
                // anything is selected: snapshot geometry alone
                // ctrl-clicked whatever overlay/reordered row now
                // covers the source centre.
                let mut src_expected: Vec<Option<UiNode>> = Vec::new();
                // Every requested source must resolve BEFORE anything is
                // selected or dragged: silently dropping unresolved ids
                // dragged a subset and reported full success, and a
                // duplicated source ctrl-clicks the same file twice,
                // toggling it back OUT of the multi-selection.
                let mut unresolved: Vec<String> = Vec::new();
                let push_src = |pt: (i32, i32), label: String, expected: Option<UiNode>,
                                    points: &mut Vec<(i32, i32)>,
                                    labels: &mut Vec<String>,
                                    expecteds: &mut Vec<Option<UiNode>>| {
                    if !points.contains(&pt) {
                        points.push(pt);
                        labels.push(label);
                        expecteds.push(expected);
                    }
                };
                if let Some(arr) = args.get("from_ids").and_then(|v| v.as_array()) {
                    anyhow::ensure!(arr.len() <= 256, "drag_drop from_ids has {} entries (max 256); split it. Nothing was dragged.", arr.len());
                    for v in arr {
                        match v.as_str().and_then(|id| {
                            last_snap.and_then(|s| s.find_node(Some(id), None)).map(|n| (id, n))
                        }) {
                            Some((_, n)) => {
                                let (pt, label) = (n.center(), short_label(&n.name, 14));
                                push_src(pt, label, Some(n.clone()), &mut src_points, &mut src_labels, &mut src_expected);
                            }
                            None => unresolved.push(format!("id {}", v.as_str().unwrap_or("?"))),
                        }
                    }
                }
                if let Some(arr) = args.get("from_names").and_then(|v| v.as_array()) {
                    anyhow::ensure!(arr.len() <= 256, "drag_drop from_names has {} entries (max 256); split it. Nothing was dragged.", arr.len());
                    for v in arr {
                        match v.as_str().and_then(|nm| {
                            last_snap.and_then(|s| s.find_node(None, Some(nm))).map(|n| (nm, n))
                        }) {
                            Some((_, n)) => {
                                let (pt, label) = (n.center(), short_label(&n.name, 14));
                                push_src(pt, label, Some(n.clone()), &mut src_points, &mut src_labels, &mut src_expected);
                            }
                            None => unresolved.push(format!("name {}", v.as_str().unwrap_or("?"))),
                        }
                    }
                }
                if let Some(arr) = args.get("from_points").and_then(|v| v.as_array()) {
                    anyhow::ensure!(arr.len() <= 256, "drag_drop from_points has {} entries (max 256); split it. Nothing was dragged.", arr.len());
                    for v in arr {
                        let pt = v.as_array().and_then(|pair| {
                            match (
                                pair.first().and_then(|n| n.as_i64()),
                                pair.get(1).and_then(|n| n.as_i64()),
                            ) {
                                (Some(x), Some(y)) => Some((coord(x).ok()?, coord(y).ok()?)),
                                _ => None,
                            }
                        });
                        match pt {
                            Some(pt) => push_src(pt, format!("({},{})", pt.0, pt.1), None, &mut src_points, &mut src_labels, &mut src_expected),
                            None => unresolved.push(format!("point {v}")),
                        }
                    }
                }
                anyhow::ensure!(
                    unresolved.is_empty(),
                    "drag_drop source(s) not found in the observed window: {}. Nothing was selected or dragged; re-inspect and retry with current ids.",
                    unresolved.join(", ")
                );
                if src_points.is_empty() {
                    let from_id = args.get("from_id").or_else(|| args.get("id")).and_then(|v| v.as_str());
                    let from_name = args.get("from_name").or_else(|| args.get("name")).and_then(|v| v.as_str());
                    let from_node = last_snap.and_then(|s| s.find_node(from_id, from_name));
                    // A named source that no longer resolves must
                    // not silently become a coordinate press on a
                    // different file.
                    anyhow::ensure!(
                        from_node.is_some() || (from_id.is_none() && from_name.is_none()),
                        "drag_drop source not found in the observed window (id={from_id:?}, name={from_name:?}); nothing was dragged. Re-inspect and retry with current ids."
                    );
                    let (fx, fy) = if let Some(n) = from_node {
                        src_labels.push(short_label(&n.name, 16));
                        src_expected.push(Some(n.clone()));
                        n.center()
                    } else {
                        src_expected.push(None);
                        let x = coord(args.get("from_x").and_then(|v| v.as_i64()).ok_or_else(|| {
                            anyhow!("drag_drop requires from_id/from_ids/from_name/from_names or from_x/from_y")
                        })?)?;
                        let y = coord(args.get("from_y").and_then(|v| v.as_i64()).ok_or_else(|| {
                            anyhow!("drag_drop requires from_id/from_ids/from_name/from_names or from_x/from_y")
                        })?)?;
                        (x, y)
                    };
                    src_points.push((fx, fy));
                }
                let (fx, fy) = src_points[0];

                let to_window_q = args
                    .get("to_window")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty());

                let (dst_hwnd, default_dst_xy) = if let Some(ref q) = to_window_q {
                    let wins = self.uia.list_windows().await?;
                    let is_generic_browser = matches!(q.as_str(), "browser" | "my browser" | "web browser");
                    let other_win = wins
                        .iter()
                        .find(|w| {
                            w.hwnd != window
                                && (if is_generic_browser {
                                    is_chromium_or_browser(&w.process_name)
                                } else {
                                    window_matches_query(w, q)
                                })
                        })
                        .cloned();
                    if let Some(target_win) = other_win {
                        (Some(target_win.hwnd), Some(target_win.rect.center()))
                    } else if wins.iter().any(|w| {
                        w.hwnd == window
                            && (if is_generic_browser {
                                is_chromium_or_browser(&w.process_name)
                            } else {
                                window_matches_query(w, q)
                            })
                    }) {
                        // Model passed `to_window` naming the CURRENT active window (same-window
                        // drag, e.g. dragging files into a folder inside the same File Explorer
                        // window) — treat cleanly as same-window drag!
                        (None, None)
                    } else {
                        let open_list: Vec<String> = wins
                            .iter()
                            .filter(|w| w.hwnd != window && !w.title.is_empty())
                            .take(6)
                            .map(|w| format!("\"{}\"", short_label(&w.title, 28)))
                            .collect();
                        return Err(anyhow!(
                            "no destination window matching '{}' (open windows: {})",
                            q,
                            open_list.join(", ")
                        ));
                    }
                } else {
                    (None, None)
                };

                let to_id = args.get("to_id").and_then(|v| v.as_str());
                let to_name = args.get("to_name").and_then(|v| v.as_str());
                let to_node = last_snap.and_then(|s| s.find_node(to_id, to_name));
                // A named destination that no longer resolves must
                // not silently become a drop at raw coordinates or
                // the destination window's centre — the file lands
                // somewhere the step never named.
                anyhow::ensure!(
                    to_node.is_some() || (to_id.is_none() && to_name.is_none()),
                    "drag_drop destination not found in the observed window (id={to_id:?}, name={to_name:?}); nothing was dragged. Re-inspect and retry with current ids."
                );
                let (tx, ty) = if let (Some(x), Some(y)) = (
                    args.get("to_x").and_then(|v| v.as_i64()),
                    args.get("to_y").and_then(|v| v.as_i64()),
                ) {
                    (coord(x)?, coord(y)?)
                } else if let Some(n) = to_node {
                    n.center()
                } else if let Some(xy) = default_dst_xy {
                    xy
                } else {
                    return Err(anyhow!(
                        "drag_drop requires to_window, to_id/to_name, or to_x/to_y"
                    ));
                };

                let src_label = if src_points.len() > 1 {
                    format!("{} items", src_points.len())
                } else {
                    src_labels
                        .first()
                        .cloned()
                        .unwrap_or_else(|| format!("({fx},{fy})"))
                };
                let dst_label = to_window_q
                    .as_deref()
                    .map(|q| short_label(q, 16))
                    .or_else(|| to_node.map(|n| short_label(&n.name, 16)))
                    .unwrap_or_else(|| format!("({tx},{ty})"));
                summary = format!("Dropping {} -> {}", src_label, dst_label);
                // Every source press (ctrl-clicks included) and
                // the drop point are validated live before
                // anything is selected: an overlay or reordered
                // row over a source centre selects/drags the
                // wrong file, and a consequential control that
                // only appears live at the destination (consent
                // judged the snapshot) must not receive the drop.
                // A named destination validates by identity; a
                // coordinate destination is unjudged unless
                // consent already asked about the trash node
                // under that point.
                {
                    let mut points: Vec<(isize, Option<UiNode>, i32, i32, bool)> = src_points
                        .iter()
                        .zip(src_expected.iter())
                        .map(|(&(x, y), expected)| (window, expected.clone(), x, y, false))
                        .collect();
                    let dest_expected = if args.get("to_x").is_some() && args.get("to_y").is_some() {
                        None
                    } else {
                        to_node.cloned()
                    };
                    let dest_unjudged = dest_expected.is_none()
                        && default_dst_xy.is_none()
                        && !drop_dest_consent_judged(last_snap, tx, ty);
                    points.push((dst_hwnd.unwrap_or(window), dest_expected, tx, ty, dest_unjudged));
                    validate_press_points(&self.uia, points).await?;
                    check_cancel()?;
                }
                cue(Some((fx, fy)), "Dragging to destination", false)?;
                // Same cleanup contract as drag/hold_key: a failed
                // drag-drop may leave the button (and Ctrl, for
                // multi-select) physically down.
                let drop_res = if src_points.len() > 1 {
                    mouse_multi_drag_drop_tracked(window, &src_points, dst_hwnd, tx, ty, cursor)
                } else {
                    mouse_drag_drop_tracked(window, fx, fy, dst_hwnd, tx, ty, cursor)
                };
                if drop_res.is_err() {
                    let _ = emergency_release_all_inputs();
                }
                drop_res?;
                if src_points.len() > 1 {
                    output = format!(
                        "Multi-selected {} item(s) and dragged them directly onto {} at ({},{}) without copy/paste.",
                        src_points.len(), dst_label, tx, ty
                    );
                } else {
                    output = format!(
                        "Dragged {} from ({},{}) and dropped onto {} at ({},{}).",
                        src_label, fx, fy, dst_label, tx, ty
                    );
                }
                need_dom_refresh = true;
                settle_ms = 60;
            }

            "clipboard_copy_files" => {
                let mut paths: Vec<String> = Vec::new();
                if let Some(arr) = args.get("paths").and_then(|v| v.as_array()) {
                    for p in arr {
                        if let Some(s) = p.as_str().filter(|s| !s.trim().is_empty()) {
                            paths.push(s.to_string());
                        }
                    }
                } else if let Some(single) = args.get("path").and_then(|v| v.as_str()) {
                    if !single.trim().is_empty() {
                        paths.push(single.to_string());
                    }
                }
                anyhow::ensure!(
                    paths.len() <= 256,
                    "clipboard_copy_files has {} paths (max 256); split it into multiple calls. Clipboard unchanged.",
                    paths.len()
                );
                let paste = args.get("paste").and_then(|v| v.as_bool()).unwrap_or(false);
                let as_image = args.get("as_image").and_then(|v| v.as_bool()).unwrap_or(false);
                let single_img = paths.len() == 1 && {
                    let low = paths[0].to_ascii_lowercase();
                    low.ends_with(".png") || low.ends_with(".jpg") || low.ends_with(".jpeg")
                };
                if as_image && single_img {
                    let (p, w, h) = clipboard_write_image_file(&paths[0])?;
                    summary = if paste {
                        format!("Pasting image ({w}x{h})")
                    } else {
                        format!("Copied image ({w}x{h})")
                    };
                    if paste {
                        if window != 0 {
                            let _ = focus_window_by_hwnd(window);
                        }
                        // Paste lands in the foreground window: never
                        // paste into whatever the user switched to.
                        check_cancel()?;
                        ensure_foreground_window(window, "pasting")?;
                        send_hotkey(PASTE)?;
                        need_dom_refresh = true;
                        settle_ms = 50;
                    }
                    output = format!(
                        "Copied image pixels ({w}x{h}) from {} to clipboard{}.",
                        p.display(),
                        if paste { " and pasted" } else { "" }
                    );
                } else {
                    let resolved = clipboard_write_files(&paths)?;
                    summary = if paste {
                        format!("Pasting {} file(s)", resolved.len())
                    } else {
                        format!("Copied {} file(s)", resolved.len())
                    };
                    if paste {
                        if window != 0 {
                            let _ = focus_window_by_hwnd(window);
                        }
                        // Paste lands in the foreground window: never
                        // paste into whatever the user switched to.
                        check_cancel()?;
                        ensure_foreground_window(window, "pasting")?;
                        send_hotkey(PASTE)?;
                        need_dom_refresh = true;
                        settle_ms = 50;
                    }
                    let names: Vec<String> = resolved
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect();
                    output = format!(
                        "Placed {} file(s) on the clipboard{}: {}",
                        resolved.len(),
                        if paste { " and pasted" } else { "" },
                        names.join(", ")
                    );
                }
            }

            "draw_strokes" => {
                ensure_foreground_pointer_allowed(cfg.pointer_independent_mode, "draw_strokes")?;
                let smooth = args.get("smooth").and_then(|v| v.as_bool()).unwrap_or(true);
                let strokes = parse_draw_strokes_args(args)?;
                summary = format!("Drawing {} stroke(s)", strokes.len());
                cue(strokes.iter().flatten().next().copied(), "Drawing", false)?;
                let browser = last_snap.is_some_and(|s| is_chromium_or_browser(&s.window.process_name));
                let drawn = draw_paced(window, &strokes, smooth, cursor, browser,
                    || step_aborted());
                if drawn.is_err() {
                    let _ = emergency_release_all_inputs();
                }
                let drawn = drawn?;
                output = format!("Drew {} smooth stroke(s) on canvas.", drawn);
                need_dom_refresh = true;
                settle_ms = 24;
            }

            "clipboard_read" => {
                let max_chars = capped_arg(args, "max_chars", 4000, 20_000);
                summary = "Reading clipboard".into();
                output = match clipboard_read(max_chars)? {
                    ClipboardContent::Text(t) => {
                        format!("Clipboard text ({} chars):\n{}", t.chars().count(), t)
                    }
                    ClipboardContent::Image { width, height } => {
                        format!("Clipboard contains an image ({width}x{height} px).")
                    }
                    ClipboardContent::Empty => "Clipboard is empty.".into(),
                };
            }

            "clipboard_write" => {
                let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                ensure_text_within_cap("clipboard_write", text)?;
                let paste = args.get("paste").and_then(|v| v.as_bool()).unwrap_or(false);
                let hover_xy = match (
                    args.get("x").and_then(|v| v.as_i64()),
                    args.get("y").and_then(|v| v.as_i64()),
                ) {
                    (Some(x), Some(y)) => Some((x.try_into()?, y.try_into()?)),
                    _ => None,
                };
                summary = if paste {
                    format!("Pasting {} chars", text.chars().count())
                } else {
                    format!("Copied {} chars", text.chars().count())
                };
                clipboard_write_text(text)?;
                if paste {
                    if window != 0 {
                        let _ = focus_window_by_hwnd(window);
                    }
                    check_cancel()?;
                    ensure_foreground_window(window, "pasting")?;
                    if let Some((hx, hy)) = hover_xy.filter(|_| !independent) {
                        let _scope = BatchCursorScope::enter();
                        let _ = hover_point(window, hx, hy);
                        check_cancel()?;
                        ensure_foreground_window(window, "pasting")?;
                        send_hotkey(PASTE)?;
                    } else {
                        send_hotkey(PASTE)?;
                    }
                    need_dom_refresh = true;
                    settle_ms = 24;
                    output = format!("Copied {} chars to clipboard and pasted.", text.chars().count());
                } else {
                    output = format!("Copied {} chars to the clipboard.", text.chars().count());
                }
            }

            "snippet" => {
                let res_str = args
                    .get("resolution")
                    .and_then(|v| v.as_str())
                    .unwrap_or("360p");
                let resolution = ScreenResolution::from_str_loose(res_str);
                let copy_to_clipboard = args
                    .get("copy_to_clipboard")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let save_path = args.get("save_path").and_then(|v| v.as_str());
                let max_width = args
                    .get("max_width")
                    .and_then(|v| v.as_u64())
                    .map(|v| v.clamp(240, 1920) as u32)
                    .unwrap_or(1920);
                let attach = args
                    .get("attach")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let crop_mode = args
                    .get("crop")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let target_window = args
                    .get("window")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                // Optional `window` argument: cleanly focus the target app window or browser tab first!
                let mut focused_snap: Option<UiSnapshot> = None;
                if let Some(win_q) = target_window {
                    let q_low = win_q.to_ascii_lowercase();
                    if !is_self_target_query(&q_low) {
                        let mut switched = false;
                        if let Ok(wins) = self.uia.list_windows().await {
                            if let Some(w) = wins.into_iter().find(|w| {
                                !buadive_uia::is_self_window(w)
                                    && (w.title.to_ascii_lowercase().contains(&q_low)
                                        || w.process_name.to_ascii_lowercase().contains(&q_low))
                            }) {
                                let _ = manage_window_hwnd(w.hwnd, WindowAction::Focus);
                                switched = true;
                            }
                        }
                        if !switched {
                            let _ = self.try_activate_existing_tab(win_q, None).await;
                        }
                        // Poll foreground at 40ms (check-then-sleep) instead
                        // of a fixed 160ms settle after focusing.
                        let deadline = Instant::now() + Duration::from_millis(160);
                        loop {
                            let foreground_matches = self
                                .uia
                                .list_windows()
                                .await
                                .map(|wins| {
                                    wins.iter().any(|w| {
                                        w.is_foreground
                                            && (w.title.to_ascii_lowercase().contains(&q_low)
                                                || w.process_name
                                                    .to_ascii_lowercase()
                                                    .contains(&q_low))
                                    })
                                })
                                .unwrap_or(false);
                            if foreground_matches || Instant::now() >= deadline {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(NAV_POLL_MS)).await;
                        }
                        focused_snap = self.uia.snapshot_foreground(50).await.ok();
                    }
                }
                let active_snap = focused_snap.as_ref().or(last_snap);
                if let Some(snap) = active_snap {
                    if cfg.is_app_excluded(&snap.window.process_name, &snap.window.title) {
                        return Err(anyhow!(
                            "Blocked: '{}' is in privacy excluded_apps; snippet capture refused",
                            snap.window.process_name
                        ));
                    }
                }
                if let Ok(fg) = self.uia.foreground_window_info().await {
                    if cfg.is_app_excluded(&fg.process_name, &fg.title) {
                        return Err(anyhow!(
                            "Blocked: '{}' is in privacy excluded_apps; snippet capture refused",
                            fg.process_name
                        ));
                    }
                }
                let scope = if let Some(reg) = parse_region_scope(args, active_snap) {
                    reg
                } else if matches!(crop_mode.as_str(), "canvas" | "content" | "viewport") {
                    smart_content_crop_scope(active_snap).unwrap_or(ScreenshotScope::Window)
                } else {
                    ScreenshotScope::Window
                };

                // Window-scope pixels must be the snapshot's window, not
                // wherever focus moved; region pixels are absolute and
                // stay correct regardless of foreground.
                let expected_hwnd = matches!(scope, ScreenshotScope::Window)
                    .then(|| active_snap.map(|s| s.window.hwnd))
                    .flatten();
                let cap_t0 = Instant::now();
                let res = capture_snippet_sized_bound(
                    resolution,
                    scope,
                    copy_to_clipboard,
                    save_path,
                    max_width,
                    expected_hwnd,
                )?;
                let cap_ms = cap_t0.elapsed().as_millis() as u64;
                let honesty = capture_honesty_note(
                    res.screenshot.annotate_rects_omitted,
                    &res.warnings,
                );
                let partial = !res.warnings.is_empty();
                let shot = res.screenshot;
                summary = format!(
                    "Snippet {}x{}{}{}",
                    shot.orig_width,
                    shot.orig_height,
                    if res.copied_to_clipboard { " (copied)" } else { "" },
                    if partial { " (partial)" } else { "" }
                );
                let mut extra = Vec::new();
                if !honesty.is_empty() {
                    extra.push(honesty);
                }
                if res.copied_to_clipboard {
                    extra.push("Copied crisp PNG image to the clipboard (ready to paste).".to_string());
                }
                if let Some(p) = res.saved_path {
                    extra.push(format!("Saved PNG to {p}."));
                }
                *self.last_shot.lock() = Some(ShotTransform {
                    orig_left: shot.orig_left,
                    orig_top: shot.orig_top,
                    orig_width: shot.orig_width as i32,
                    orig_height: shot.orig_height as i32,
                    img_width: shot.img_width as i32,
                    img_height: shot.img_height as i32,
                });
                output = format!(
                    "Snippet captured ({}, {}x{}, {} bytes). Screen origin=({},{}), region={}x{}. EASIEST & EXACT (no math needed): pass image pixels directly as click {{\"ix\":X,\"iy\":Y}} or annotate_screen {{\"img_rect\":[x1,y1,x2,y2],\"label\":\"...\"}} — BUA Dive converts automatically! (Or manual screen coords: x = {} + ix*{}/{}, y = {} + iy*{}/{}.) {}",
                    shot.resolution,
                    shot.img_width,
                    shot.img_height,
                    shot.size_bytes,
                    shot.orig_left,
                    shot.orig_top,
                    shot.orig_width,
                    shot.orig_height,
                    shot.orig_left,
                    shot.orig_width,
                    shot.img_width.max(1),
                    shot.orig_top,
                    shot.orig_height,
                    shot.img_height.max(1),
                    extra.join(" ")
                );
                if attach {
                    let b64_len = shot.base64_data.len() as u64;
                    image_meta = Some(ExecutedImageMeta {
                        progress_frame: shot.progress_frame,
                        width: shot.img_width,
                        height: shot.img_height,
                        encode_ms: cap_ms,
                        encoded_bytes: b64_len,
                        is_snippet: true,
                    });
                    attached_image = Some(ChatImage {
                        mime_type: shot.mime_type,
                        base64_data: shot.base64_data,
                    });
                }
            }

            "annotate_screen" | "highlight" => {
                let duration_ms = args
                    .get("duration_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(9000);
                let append = args.get("append").and_then(|v| v.as_bool()).unwrap_or(false);
                let shot_tr = *self.last_shot.lock();
                // If `name` was requested and isn't in the capped 82-node `last_snap` (e.g. GitHub
                // right-sidebar "Releases"), do one fast <35ms deep live UIA lookup first!
                let mut enriched_snap: Option<UiSnapshot> = None;
                let direct_name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(nm) = direct_name {
                    let missing = last_snap.is_none_or(|s| s.find_node(None, Some(nm)).is_none());
                    if missing && window != 0 {
                        if let Ok(found) = self
                            .uia
                            .query_controls(
                                window,
                                vec![
                                    "link".into(),
                                    "btn".into(),
                                    "text".into(),
                                    "group".into(),
                                    "item".into(),
                                    "tab".into(),
                                ],
                                Some(nm.to_string()),
                                12,
                            )
                            .await
                        {
                            if !found.is_empty() {
                                let mut s = last_snap.cloned().unwrap_or_default();
                                for n in found {
                                    if !n.rect.is_empty() {
                                        s.nodes.push(n);
                                    }
                                }
                                enriched_snap = Some(s);
                            }
                        }
                    }
                }
                let snap_for_parse = enriched_snap.as_ref().or(last_snap);
                let visual_target = args
                    .get("visual")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let mut items = match parse_annotation_args(args, snap_for_parse, shot_tr) {
                    Ok(parsed) => parsed,
                    Err(parse_err) => {
                        if cfg.local_reflex_enabled
                            && buadive_providers::discover_dive_vision().has_vision()
                        {
                            if let Some(vis_desc) = visual_target.or(direct_name) {
                                let win_rect = snap_for_parse
                                    .map(|s| (s.window.rect.left, s.window.rect.top, s.window.rect.right, s.window.rect.bottom))
                                    .filter(|r| r.2 > r.0 && r.3 > r.1);
                                if let Some(((gx, gy), _ms, _zoomed)) =
                                    ground_visual_foveated(vis_desc, win_rect).await
                                {
                                    let top_color = args
                                        .get("color")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.to_string())
                                        .or_else(|| Some("cyan".to_string()));
                                    let lbl = args
                                        .get("label")
                                        .or_else(|| args.get("text"))
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.trim().to_string())
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or_else(|| vis_desc.to_string());
                                    vec![AnnotationItem::Box {
                                        x: gx - 56,
                                        y: gy - 20,
                                        width: 112,
                                        height: 40,
                                        color: top_color,
                                        label: Some(lbl),
                                        fill_alpha: args
                                            .get("fill_alpha")
                                            .and_then(|v| v.as_u64())
                                            .map(|v| v as u8),
                                    }]
                                } else {
                                    return Err(parse_err);
                                }
                            } else {
                                return Err(parse_err);
                            }
                        } else {
                            return Err(parse_err);
                        }
                    }
                };

                // Precision UIA snap: when a visual highlight box carries a short UI label (like
                // "Releases" or "Releases (6)") that was past the 82-node snapshot cap, query live
                // UIA and snap the box to the exact real element rect if found nearby (<600px) so
                // LLM mental-math or 480p-grid offsets drop to 0 pixels!
                let used_explicit_uia = args.get("id").is_some() || direct_name.is_some();
                if !used_explicit_uia && window != 0 && items.len() == 1 {
                    if let AnnotationItem::Box {
                        ref mut x,
                        ref mut y,
                        ref mut width,
                        ref mut height,
                        ref label,
                        ..
                    } = items[0]
                    {
                        if let Some(kw) = label.as_deref().and_then(extract_annotation_uia_keyword) {
                            if let Ok(found) = self
                                .uia
                                .query_controls(
                                    window,
                                    vec![
                                        "link".into(),
                                        "btn".into(),
                                        "text".into(),
                                        "group".into(),
                                        "item".into(),
                                        "tab".into(),
                                    ],
                                    Some(kw.clone()),
                                    12,
                                )
                                .await
                            {
                                let box_cx = *x + *width / 2;
                                let box_cy = *y + *height / 2;
                                let kw_low = kw.to_ascii_lowercase();
                                // Prefer a matching control whose center is closest to the visual box
                                // (within 600px so we never jump to an unrelated link in a far header!).
                                if let Some(best) = found
                                    .into_iter()
                                    .filter(|n| {
                                        !n.rect.is_empty()
                                            && n.rect.width() >= 12
                                            && n.rect.height() >= 10
                                            && n.name.to_ascii_lowercase().contains(&kw_low)
                                    })
                                    .filter_map(|n| {
                                        let (nx, ny) = n.center();
                                        let dist = ((nx - box_cx) as f64).hypot((ny - box_cy) as f64);
                                        (dist <= 600.0).then_some((dist, n))
                                    })
                                    .min_by(|a, b| a.0.total_cmp(&b.0))
                                    .map(|(_, n)| n)
                                {
                                    let pad = 8;
                                    *x = best.rect.left - pad;
                                    *y = best.rect.top - pad;
                                    *width = (best.rect.width() + pad * 2).max(28);
                                    *height = (best.rect.height() + pad * 2).max(24);
                                }
                            }
                        }
                    }
                }
                let count = buadive_cursor::annotate::show_with_pointer(
                    items, duration_ms, append, cursor, cfg.cursor_glide_ms,
                )?;
                summary = format!("Highlighted {} item(s) on screen", count);
                output = if duration_ms == 0 {
                    format!("Drew {} persistent click-through annotation(s) on screen.", count)
                } else {
                    format!(
                        "Drew {} click-through annotation(s) on screen (auto-fades in {}s).",
                        count,
                        (duration_ms + 500) / 1000
                    )
                };
            }

            "clear_annotations" => {
                clear_screen_annotations()?;
                self.numbers.clear();
                summary = "Cleared screen annotations".into();
                output = "Cleared all on-screen highlights and drawings.".into();
            }

            "show_numbers" => {
                let snap = match last_snap {
                    Some(s) => s.clone(),
                    None => self.uia.snapshot_foreground(90).await?,
                };
                if cfg.is_app_excluded(&snap.window.process_name, &snap.window.title) {
                    return Err(anyhow!(
                        "Blocked: '{}' is in privacy excluded_apps",
                        snap.window.process_name
                    ));
                }
                let (cands, omitted) = crate::numbers::build_som_candidates_counted(&snap);
                if cands.is_empty() {
                    self.numbers.clear();
                    summary = "No numbered controls found".into();
                    output = "No interactive controls available to number on this window.".into();
                } else {
                    let anns = candidates_to_number_annotations(&cands);
                    let count = show_screen_annotations(
                        anns,
                        crate::numbers::NUMBER_OVERLAY_TTL.as_millis() as u64,
                        false,
                    )?;
                    self.numbers.set(snap.window.hwnd, cands.clone());
                    summary = format!("Showing {} numbered controls", count);
                    output = format!(
                        "Displayed {} numbered badges (auto-clears in 20s). {}{}",
                        count,
                        format_som_legend(&cands),
                        if omitted > 0 {
                            format!(" NOTE: {omitted} more distinct control(s) got no badge (badge cap); absence of a number is not absence of a control.")
                        } else {
                            String::new()
                        }
                    );
                }
            }

            "hide_numbers" => {
                self.numbers.clear();
                let _ = clear_screen_annotations();
                summary = "Hid control numbers".into();
                output = "Cleared numbered control badges.".into();
            }

            "click_number" => {
                let num = args
                    .get("number")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| anyhow!("click_number requires a positive integer 'number'"))?
                    as usize;
                let Some((badge_hwnd, cand)) = self.numbers.resolve(num) else {
                    self.numbers.clear();
                    let _ = clear_screen_annotations();
                    return Err(anyhow!(
                        "Number #{num} is not active or has expired. Say 'Show numbers' first."
                    ));
                };
                if !badge_window_matches(badge_hwnd, window) {
                    self.numbers.clear();
                    let _ = clear_screen_annotations();
                    return Err(anyhow!(
                        "Number #{num} belongs to a different window. Say 'Show numbers' to refresh."
                    ));
                }
                let (mut cx, mut cy) = cand.center();
                let badge_center = (cx, cy);
                let expected_rect = buadive_uia::Rect {
                    left: cand.rect.0,
                    top: cand.rect.1,
                    right: cand.rect.2,
                    bottom: cand.rect.3,
                };
                summary = format!("Clicking #{} \"{}\"", num, short_label(&cand.name, 18));
                // Same Close-X guard as click: a numbered tab/window
                // Close is rewritten or rejected, never clicked.
                let close_guard = close_click_guard(
                    &cand.name,
                    expected_rect,
                    last_snap.map(|s| s.window.rect),
                    last_snap.is_some_and(|s| {
                        buadive_uia::is_browser_process(&s.window.process_name)
                    }),
                    last_snap
                        .and_then(|s| s.nodes.iter().find(|n| n.id == cand.element_id))
                        .is_some_and(|n| n.layer.is_some() || n.dialog_title.is_some()),
                    close_x_is_active_tab(last_snap, &cand.name, expected_rect),
                );
                if let Some(guard) = close_guard {
                    self.numbers.clear();
                    let _ = clear_screen_annotations();
                    check_cancel()?;
                    match guard {
                        CloseRewrite::CloseTab => {
                            // No observed window: ctrl+w would close a
                            // tab in whatever is foreground.
                            anyhow::ensure!(window != 0, "No window for close-tab hotkey");
                            let _ = focus_window_by_hwnd(window);
                            ensure_foreground_window(window, "close-tab hotkey")?;
                            check_cancel()?;
                            send_hotkey(CLOSE_TAB)?;
                            output =
                                "Closed the current tab via hotkey (never click a tab/window Close X)."
                                    .into();
                        }
                        CloseRewrite::CloseWindow => {
                            let target_hwnd = if badge_hwnd != 0 { badge_hwnd } else { window };
                            anyhow::ensure!(target_hwnd != 0, "No window to close");
                            manage_window_hwnd(target_hwnd, WindowAction::Close)?;
                            output =
                                "Closed the window (rewritten from its Close X; never click duplicate Close elements)."
                                    .into();
                        }
                        CloseRewrite::Reject(message) => {
                            return Err(anyhow!(message));
                        }
                    }
                    need_dom_refresh = true;
                    settle_ms = 24;
                } else {
                    if !glide_and_await(
                        cursor,
                        cx,
                        cy,
                        cfg.cursor_glide_ms,
                        &summary,
                        independent,
                        &cancel_hub,
                    )
                    .await?
                    {
                        aborted_by_user = true;
                    }
                    // Fail closed on any unverifiable badge target:
                    // invoking a stale cache id or clicking stale badge
                    // geometry can hit a different control.
                    match self
                        .uia
                        .verify_target(&cand.element_id, &cand.role, &cand.name, expected_rect)
                        .await
                    {
                        Ok(buadive_uia::TargetVerification::Matched { center }) => {
                            cx = center.0;
                            cy = center.1;
                        }
                        Ok(buadive_uia::TargetVerification::StaleTarget { reason }) => {
                            self.numbers.clear();
                            let _ = clear_screen_annotations();
                            return Err(anyhow!(
                                "stale_target for #{num}: {reason}; say 'Show numbers' to refresh"
                            ));
                        }
                        Ok(buadive_uia::TargetVerification::ProtectedField { name }) => {
                            return Err(anyhow!(
                                "Blocked: '{}' is a protected password field",
                                name
                            ));
                        }
                        Ok(buadive_uia::TargetVerification::NotCached) | Err(_) => {
                            self.numbers.clear();
                            let _ = clear_screen_annotations();
                            return Err(anyhow!(
                                "Stale numbered target #{num}. Say 'Show numbers' to refresh."
                            ));
                        }
                    }
                    self.numbers.clear();
                    let _ = clear_screen_annotations();
                    if aborted_by_user {
                        output = "Aborted by user override.".into();
                    } else {
                        let is_chromium = last_snap
                            .is_some_and(|s| is_chromium_or_browser(&s.window.process_name));
                        let target_hwnd = if badge_hwnd != 0 { badge_hwnd } else { window };
                        if prefer_hardware_click(
                            independent,
                            false,
                            false,
                            &cand.role,
                            is_chromium,
                            false,
                            true,
                        ) {
                            check_cancel()?;
                            if !glide_to_live(cursor, Some(badge_center), (cx, cy), cfg.cursor_glide_ms, &summary, independent, &cancel_hub).await? {
                                aborted_by_user = true;
                                output = "Aborted by user override.".into();
                            } else {
                                let expected = UiNode {
                                    role: cand.role.clone(),
                                    name: cand.name.clone(),
                                    rect: expected_rect,
                                    is_enabled: true,
                                    ..Default::default()
                                };
                                let expected = node_at_live_center(&expected, (cx, cy));
                                validate_click_point(&self.uia, target_hwnd, Some(&expected), cx, cy, Some(&cand.name), false).await?;
                                check_cancel()?;
                                click_fallback_dispatch(
                                    independent, target_hwnd, cx, cy, false, false, "click_number",
                                )?;
                                output = format!("Clicked #{} \"{}\" at ({},{})", num, cand.name, cx, cy);
                            }
                        } else {
                            match self.uia.invoke(&cand.element_id).await {
                                Ok(res)
                                    if res.used_pattern
                                        && !(is_chromium && res.message.contains("LegacyIAccessible")) =>
                                {
                                    output = format!("{} (#{} \"{}\")", res.message, num, cand.name);
                                }
                                Ok(res) if res.outcome == buadive_uia::InvokeOutcome::Unknown => {
                                    output = format!("{} (#{} \"{}\") Verify; do not click again.", res.message, num, cand.name);
                                }
                                _ => {
                                    check_cancel()?;
                                    if !glide_to_live(cursor, Some(badge_center), (cx, cy), cfg.cursor_glide_ms, &summary, independent, &cancel_hub).await? {
                                        aborted_by_user = true;
                                        output = "Aborted by user override.".into();
                                    } else {
                                        let expected = UiNode {
                                            role: cand.role.clone(),
                                            name: cand.name.clone(),
                                            rect: expected_rect,
                                            is_enabled: true,
                                            ..Default::default()
                                        };
                                        let expected = node_at_live_center(&expected, (cx, cy));
                                        validate_click_point(&self.uia, target_hwnd, Some(&expected), cx, cy, Some(&cand.name), false).await?;
                                        check_cancel()?;
                                        let touched = click_fallback_dispatch(
                                            independent, target_hwnd, cx, cy, false, false, "click_number",
                                        )?;
                                        output = if touched {
                                            format!("UIA invoke failed; sent independent touch to #{} \"{}\" at ({cx},{cy}). Verify the result visually.", num, cand.name)
                                        } else {
                                            format!("Clicked #{} \"{}\" at ({},{})", num, cand.name, cx, cy)
                                        };
                                    }
                                }
                            }
                        }
                    }
                    need_dom_refresh = !aborted_by_user;
                    settle_ms = 24;
                }
            }

            "app_control" => {
                output = app_control(args, cancel_hub.as_ref())?.into();
                summary = output.clone();
            }

            "wait" | "watch_dom" => {
                dom_watch_spec = parse_dom_watch_spec(args, last_snap);
                wait_until_change = args
                    .get("until_change")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let has_watch = dom_watch_spec.is_some();
                let default_ms = if has_watch {
                    12_000
                } else if wait_until_change {
                    15_000
                } else {
                    500
                };
                let max_ms = if has_watch || wait_until_change {
                    30_000
                } else {
                    4_000
                };
                let ms = args
                    .get("ms")
                    .and_then(|v| v.as_u64())
                    .or_else(|| args.get("seconds").and_then(|v| v.as_u64()).map(|s| s.saturating_mul(1000)))
                    .unwrap_or(default_ms)
                    .clamp(16, max_ms);
                summary = if let Some(ref spec) = dom_watch_spec {
                    format!("Watching DOM: {}", short_label(&spec.describe(), 24))
                } else if wait_until_change {
                    "Watching for next reply/update".into()
                } else {
                    "Waiting for state settle".into()
                };
                if !observe_after && !has_watch && !wait_until_change {
                    // Mid-batch mechanical settle sleep (e.g. menu open -> submenu hotkey):
                    // sleep exact requested duration without burning 350ms on an unused UIA DOM scan!
                    let sleep_ms = ms.min(2500);
                    if let Some(ref hub) = cancel_hub {
                        tokio::select! {
                            biased;
                            _ = hub.cancelled() => { aborted_by_user = true; }
                            _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    }
                    need_dom_refresh = false;
                    settle_ms = 0;
                    output = format!("Slept {sleep_ms}ms for UI settle");
                } else {
                    need_dom_refresh = true;
                    settle_ms = ms.min(60);
                    output = if let Some(ref spec) = dom_watch_spec {
                        format!("Watching parsed DOM for {} (timeout {ms}ms)", spec.describe())
                    } else if wait_until_change {
                        format!("Monitored screen for new message/change (window {ms}ms)")
                    } else {
                        format!("Waited for visual settle (budget {ms}ms)")
                    };
                    refresh_budget = ms;
                }
            }

            "inspect" => {
                // Refresh errors are dropped below, and the model would plan against an empty screen.
                #[cfg(target_os = "macos")]
                anyhow::ensure!(buadive_uia::ax::trusted(), buadive_uia::ax::ACCESS_HELP);
                summary = "Inspecting UIA DOM".into();
                output = "Refreshed foreground UIA DOM.".into();
                need_dom_refresh = true;
                settle_ms = 0;
            }

            "screenshot" => {
                let res_str = args
                    .get("resolution")
                    .and_then(|v| v.as_str())
                    .unwrap_or("240p");
                let scope_str = args
                    .get("scope")
                    .and_then(|v| v.as_str())
                    .unwrap_or("window");
                let annotate = args
                    .get("annotate")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let copy_to_clipboard = args
                    .get("copy_to_clipboard")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let save_path = args.get("save_path").and_then(|v| v.as_str());
                let resolution = ScreenResolution::from_str_loose(res_str);
                if let Some(snap) = last_snap {
                    if cfg.is_app_excluded(&snap.window.process_name, &snap.window.title) {
                        return Err(anyhow!(
                            "Blocked: '{}' is in privacy excluded_apps; screenshot refused",
                            snap.window.process_name
                        ));
                    }
                }
                if let Ok(fg) = self.uia.foreground_window_info().await {
                    if cfg.is_app_excluded(&fg.process_name, &fg.title) {
                        return Err(anyhow!(
                            "Blocked: '{}' is in privacy excluded_apps; screenshot refused",
                            fg.process_name
                        ));
                    }
                }
                let scope = if let Some(reg) = parse_region_scope(args, last_snap) {
                    reg
                } else if scope_str.eq_ignore_ascii_case("screen") {
                    ScreenshotScope::Screen
                } else {
                    ScreenshotScope::Window
                };

                let want_som = args
                    .get("som")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(cfg.set_of_mark_enabled && !copy_to_clipboard && save_path.is_none());
                let (som_cands, som_omitted) = if want_som {
                    last_snap
                        .map(crate::numbers::build_som_candidates_counted)
                        .unwrap_or_default()
                } else {
                    (Vec::new(), 0)
                };

                // SoM candidates / annotate rects belong to last_snap's
                // window: a capture of any other window would stamp
                // badges on real but wrong controls (the duplicate
                // close-button confusion). That holds for screen/region
                // scopes too — their pixels are absolute, but the badges
                // are not: if focus moved, the snapshot's controls may
                // be covered or gone while badges still claim them.
                // Bind whenever badges/rects ride along, any scope;
                // plain screen/region shots stay unbound (Desktop).
                let badges_ride_along = !som_cands.is_empty() || annotate;
                let expected_hwnd = (matches!(scope, ScreenshotScope::Window)
                    || badges_ride_along)
                    .then(|| last_snap.map(|s| s.window.hwnd))
                    .flatten()
                    .filter(|h| *h != 0);
                let cap_t0 = Instant::now();
                let (shot, extra_note, applied_som) = if copy_to_clipboard || save_path.is_some() {
                    let snip = capture_snippet_bound(
                        resolution,
                        scope,
                        copy_to_clipboard,
                        save_path,
                        expected_hwnd,
                    )?;
                    let mut notes = Vec::new();
                    let honesty = capture_honesty_note(
                        snip.screenshot.annotate_rects_omitted,
                        &snip.warnings,
                    );
                    if !honesty.is_empty() {
                        notes.push(honesty);
                    }
                    if annotate {
                        notes.push(
                            "NOTE: annotate outlines are not drawn on a copied/saved capture; absence of outlines is not evidence controls are absent."
                                .to_string(),
                        );
                    }
                    if snip.copied_to_clipboard {
                        notes.push("Copied image to the clipboard.".to_string());
                    }
                    if let Some(p) = snip.saved_path {
                        notes.push(format!("Saved PNG to {p}."));
                    }
                    let mut s = snip.screenshot;
                    let applied = if !som_cands.is_empty() {
                        apply_set_of_mark(&mut s, &som_cands, resolution.jpeg_quality())
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    (s, notes.join(" "), applied)
                } else {
                    let boxes: Vec<(i32, i32, i32, i32)> = if annotate {
                        last_snap
                            .map(|s| {
                                s.nodes
                                    .iter()
                                    .filter(|n| n.is_interactive())
                                    .map(|n| (n.rect.left, n.rect.top, n.rect.right, n.rect.bottom))
                                    .collect()
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let (s, applied) = capture_screenshot_with_som_bound(
                        resolution,
                        scope,
                        &boxes,
                        &som_cands,
                        expected_hwnd,
                    )?;
                    let mut notes = Vec::new();
                    let honesty = capture_honesty_note(s.annotate_rects_omitted, &[]);
                    if !honesty.is_empty() {
                        notes.push(honesty);
                    }
                    if annotate && s.annotate_rects_drawn == 0 {
                        notes.push(
                            "NOTE: annotate was requested but no outlines were drawn (no interactive controls in the bound snapshot); absence of outlines is not evidence controls are absent."
                                .to_string(),
                        );
                    }
                    (s, notes.join(" "), applied)
                };
                let som_omitted_note = if som_omitted > 0 {
                    format!(" NOTE: {som_omitted} more distinct control(s) got no badge (badge cap); absence of a badge is not absence of a control.")
                } else {
                    String::new()
                };
                let som_failed_note = if !som_cands.is_empty() && applied_som.is_empty() {
                    " NOTE: numbered badges were requested but could not be applied to this capture; do not use badge numbers from it."
                } else {
                    ""
                };
                let som_note = if !applied_som.is_empty() {
                    if let Some(snap) = last_snap {
                        self.numbers.set(snap.window.hwnd, applied_som.clone());
                    }
                    format!(" {}", format_som_legend(&applied_som))
                } else {
                    String::new()
                };
                summary = format!(
                    "Captured {} {} ({}KB)",
                    shot.resolution,
                    scope_str,
                    (shot.size_bytes + 512) / 1024
                );
                *self.last_shot.lock() = Some(ShotTransform {
                    orig_left: shot.orig_left,
                    orig_top: shot.orig_top,
                    orig_width: shot.orig_width as i32,
                    orig_height: shot.orig_height as i32,
                    img_width: shot.img_width as i32,
                    img_height: shot.img_height as i32,
                });
                output = format!(
                    "Screenshot captured ({}, {}x{}, {} bytes). Screen origin=({},{}), original size={}x{}. EASIEST & EXACT (no math needed): pass image pixels directly as click {{\"ix\":X,\"iy\":Y}} or annotate_screen {{\"img_rect\":[x1,y1,x2,y2],\"label\":\"...\"}} — BUA Dive converts automatically! (Or manual screen coords: x = {} + ix*{}/{}, y = {} + iy*{}/{}.){}{}",
                    shot.resolution,
                    shot.img_width,
                    shot.img_height,
                    shot.size_bytes,
                    shot.orig_left,
                    shot.orig_top,
                    shot.orig_width,
                    shot.orig_height,
                    shot.orig_left,
                    shot.orig_width,
                    shot.img_width.max(1),
                    shot.orig_top,
                    shot.orig_height,
                    shot.img_height.max(1),
                    if extra_note.is_empty() { String::new() } else { format!(" {extra_note}") },
                    format!("{som_note}{som_failed_note}{som_omitted_note}")
                );
                let cap_ms = cap_t0.elapsed().as_millis() as u64;
                let b64_len = shot.base64_data.len() as u64;
                image_meta = Some(ExecutedImageMeta {
                    progress_frame: shot.progress_frame,
                    width: shot.img_width,
                    height: shot.img_height,
                    encode_ms: cap_ms,
                    encoded_bytes: b64_len,
                    is_snippet: false,
                });
                attached_image = Some(ChatImage {
                    mime_type: shot.mime_type,
                    base64_data: shot.base64_data,
                });
            }

            "memory_save" => {
                let kind = args
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("memory");
                let key = args.get("key").and_then(|v| v.as_str()).unwrap_or("");
                let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
                summary = format!("Saved memory \"{}\"", short_label(key, 20));
                output = self.memory.save(kind, key, content)?;
            }

            "memory_search" => {
                let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let limit = capped_arg(args, "limit", 5, 20);
                let hits = self.memory.search(query, limit)?;
                summary = format!("Memory search ({} hits)", hits.len());
                if hits.is_empty() {
                    output = format!("No markdown memory entries matched '{}'.", query);
                } else {
                    output = hits
                        .into_iter()
                        .map(|h| format!("[{}] {}\n{}", h.file, h.heading, h.snippet))
                        .collect::<Vec<_>>()
                        .join("\n---\n");
                }
            }

            "memory_read" => {
                let file = args
                    .get("file")
                    .and_then(|v| v.as_str())
                    .unwrap_or("scratchpad.md");
                let max_chars = capped_arg(args, "max_chars", 2400, 20_000);
                summary = format!("Read {}", short_label(file, 20));
                output = self.memory.read(file, max_chars)?;
            }

            other => {
                return Err(anyhow!("unknown tool '{}'", other));
            }
        }

        let obs_t0 = Instant::now();
        let had_dom_watch_spec = dom_watch_spec.is_some();
        let new_snapshot = if let Some(spec) = dom_watch_spec.filter(|_| observe_after) {
            // Code-level parsed-DOM element-change trigger: polls UIA DOM in pure Rust with
            // zero LLM turns and triggers the EXACT millisecond the target element appears,
            // disappears, or changes from its baseline value (instantly cancellable via Stop!).
            let deadline = Instant::now() + Duration::from_millis(refresh_budget.max(100));
            let mut latest: Option<UiSnapshot> = None;
            let mut triggered_msg: Option<String> = None;
            loop {
                if step_aborted() {
                    aborted_by_user = true;
                    break;
                }
                uia_full_snapshots += 1;
                // Polling snapshots must not rebind `eN` ids while a
                // sibling task actuates: under the actuator gate
                // they are observe-only (`obs_` ids, no bindings);
                // one binding snapshot under the lease follows the
                // watch. Single-run (no gate) keeps binding polls.
                let polled = if self.actuator.is_some() {
                    self.uia.observe_foreground(90).await
                } else {
                    self.uia.snapshot_foreground(90).await
                };
                if let Ok(snap) = polled {
                    if let Some(hit) = eval_dom_watch_predicate(&spec, &snap, last_snap) {
                        triggered_msg = Some(hit);
                        dom_watch_hit = true;
                        latest = Some(snap);
                        break;
                    }
                    latest = Some(snap);
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let sleep_dur = Duration::from_millis(60).min(deadline - now);
                if let Some(ref hub) = cancel_hub {
                    if let Some(ref mut rev_rx) = uia_rev_rx {
                        tokio::select! {
                            biased;
                            _ = hub.cancelled() => {
                                aborted_by_user = true;
                                break;
                            }
                            _ = rev_rx.changed() => {}
                            _ = tokio::time::sleep(sleep_dur) => {}
                        }
                    } else {
                        tokio::select! {
                            biased;
                            _ = hub.cancelled() => {
                                aborted_by_user = true;
                                break;
                            }
                            _ = tokio::time::sleep(sleep_dur) => {}
                        }
                    }
                } else if let Some(ref mut rev_rx) = uia_rev_rx {
                    tokio::select! {
                        _ = rev_rx.changed() => {}
                        _ = tokio::time::sleep(sleep_dur) => {}
                    }
                } else {
                    tokio::time::sleep(sleep_dur).await;
                }
            }
            // The planner acts on the returned snapshot's ids, so
            // under the gate the observe-only poll result is
            // replaced by one binding snapshot taken under the
            // lease — never by rebinding ids mid-watch.
            if self.actuator.is_some() && !aborted_by_user && latest.is_some() {
                uia_full_snapshots += 1;
                if let Some(bound) = self
                    .binding_snapshot(90, _actuator_lease.is_some(), cancel_hub.as_ref())
                    .await
                {
                    latest = Some(bound);
                }
            }
            let elapsed_ms = started.elapsed().as_millis();
            if aborted_by_user {
                output = format!("DOM watch cancelled after {elapsed_ms}ms.");
            } else if let Some(hit) = triggered_msg {
                output = format!("[DOM TRIGGERED in {elapsed_ms}ms]: {hit}");
            } else {
                output = format!(
                    "[DOM WATCH TIMEOUT after {elapsed_ms}ms]: Condition ({}) did not trigger yet.",
                    spec.describe()
                );
            }
            latest
        } else if need_dom_refresh && observe_after {
            // Pure-Rust temporal CV transition watcher: exits the INSTANT the new screen state
            // paints and stabilizes instead of sleeping fixed multi-second delays!
            let cv_report = if let Some(base) = cv_baseline {
                let (onset_ms, settle_cap_ms, poll_ms) = match tool {
                    "open_url" | "open_app" | "open_path" => (750, 380, 24),
                    "window_control" | "focus_window" => (180, 140, 20),
                    "drag" | "draw_strokes" => (60, 100, 18),
                    "wait" if wait_until_change => (refresh_budget, 240, 50),
                    "wait" => (refresh_budget.clamp(220, 1000), refresh_budget, 36),
                    _ => (75, 135, 18),
                };
                let hub_for_cv = cancel_hub.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(hub) = hub_for_cv {
                        wait_for_visual_transition_cancellable(
                            &base,
                            onset_ms,
                            settle_cap_ms,
                            poll_ms,
                            move || fence.trip_reason(Some(&hub)).is_some(),
                        )
                    } else {
                        wait_for_visual_transition(&base, onset_ms, settle_cap_ms, poll_ms)
                    }
                })
                .await
                .ok()
            } else {
                if settle_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(settle_ms)).await;
                }
                None
            };
            if step_aborted() {
                aborted_by_user = true;
            }
            if let Some(ref rep) = cv_report {
                cv_checked = true;
                cv_saw_change = rep.changed;
                {
                    // A slow single-frame capture can be marked settled by the time cap.
                    settled_visual_change = rep.changed && rep.settled
                        && rep.frames_sampled >= 2 && !rep.window_switched;
                }
                output.push(' ');
                output.push_str(&rep.summary_tag());
            }
            // For static-chrome GPU apps (e.g. Blender / games exposing <=8 UIA nodes),
            // if the same HWND is still foreground after click/hotkey/drag/scroll/wait, reuse
            // `last_snap` in 0ms instead of stalling 400-2180ms re-walking an empty UIA tree!
            let same_sparse_gpu_window = last_snap.is_some_and(|s| {
                s.nodes.len() <= 8
                    && window != 0
                    && matches!(
                        tool,
                        "click" | "hotkey" | "drag" | "draw_strokes" | "scroll" | "wait"
                    )
                    && foreground_window_rect().is_some_and(|(fg, ..)| fg == window)
            });
            let mut fresh = if same_sparse_gpu_window {
                snapshot_reused = true;
                last_snap.cloned()
            } else {
                uia_full_snapshots += 1;
                // Lease-free tools reaching this refresh (`wait`)
                // bind ids only under a briefly-held lease, so the
                // snapshot cannot rebind a sibling's click target.
                self.binding_snapshot(90, _actuator_lease.is_some(), cancel_hub.as_ref())
                    .await
            };
            // Browser navigation and sorting can briefly expose the old results.
            // Recheck locally only when needed (CV already settled normal clicks & waits!).
            let opened_url = if tool == "open_url" {
                args.get("url").and_then(|v| v.as_str()).unwrap_or("")
            } else {
                ""
            };
            let is_new_google_doc = opened_url.contains("docs.new")
                || opened_url.contains("sheets.new")
                || opened_url.contains("slides.new");
            let is_youtube_results = opened_url.contains("youtube.com/results?");
            let launched_app_q = if tool == "open_app" {
                args.get("app")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
            } else {
                None
            };
            let cv_already_settled = cv_report.as_ref().is_some_and(|r| r.changed && r.settled);
            let is_yt_sort_tab = matches!(tool, "click" | "select")
                && last_snap.is_some_and(|prev| {
                    is_channel(prev)
                        && prev.find_node(args["id"].as_str(), args["name"].as_str()).is_some_and(|n| {
                            n.role == "tab" && matches!(n.name.as_str(), "Oldest" | "Latest" | "Popular")
                        })
                });
            let budget = match tool {
                "open_url" if is_new_google_doc => 2800,
                "open_url" if is_youtube_results => 2200,
                "open_app" => 3200,
                "open_url" | "open_path" if cv_already_settled => 350,
                "open_url" | "open_path" => 1100,
                "click" | "select" if is_yt_sort_tab => 700,
                "wait" if wait_until_change || cv_already_settled => 0,
                "wait" => refresh_budget.min(600),
                _ => 0,
            };
            let mut tried_restore_existing = false;
            while started.elapsed() < Duration::from_millis(budget) {
                if step_aborted() {
                    aborted_by_user = true;
                    break;
                }
                let Some(now) = fresh.as_ref() else { break; };
                let still_self = matches!(tool, "open_url" | "open_app" | "open_path")
                    && buadive_uia::is_self_process(&now.window.process_name);
                let app_ready = if let Some(ref q) = launched_app_q {
                    let q_key = match q.as_str() {
                        "calc" => "calculator",
                        "wt" | "terminal" => "terminal",
                        "vscode" | "vs code" => "visual studio code",
                        other => other,
                    };
                    now.window.title.to_ascii_lowercase().contains(q_key)
                        || now.window.process_name.to_ascii_lowercase().contains(q_key)
                } else {
                    true
                };
                // If an already-open minimized app (e.g. Notepad) didn't jump to foreground on launch,
                // automatically restore & focus its window instead of wasting 3 LLM turns!
                if !app_ready && !tried_restore_existing && started.elapsed() >= Duration::from_millis(450) {
                    if let Some(ref q) = launched_app_q {
                        let q_key = match q.as_str() {
                            "calc" => "calculator",
                            other => other,
                        };
                        if let Ok(wins) = self.uia.list_windows().await {
                            if let Some(found) = wins.into_iter().find(|w| {
                                w.title.to_ascii_lowercase().contains(q_key)
                                    || w.process_name.to_ascii_lowercase().contains(q_key)
                            }) {
                                tried_restore_existing = true;
                                if found.is_minimized {
                                    let _ = manage_window_hwnd(found.hwnd, WindowAction::Restore);
                                }
                                let _ = manage_window_hwnd(found.hwnd, WindowAction::Focus);
                            }
                        }
                    }
                }
                let doc_still_loading = is_new_google_doc
                    && !now.nodes.iter().any(|n| {
                        n.role == "doc"
                            && n.value.as_deref().is_some_and(|v| {
                                v.contains("docs.google.com/document/d/")
                                    || v.contains("docs.google.com/spreadsheets/d/")
                                    || v.contains("docs.google.com/presentation/d/")
                            })
                    });
                let yt_results_loading =
                    (is_youtube_results || is_youtube_search(now)) && first_video(now).is_none();
                let pending = if still_self || doc_still_loading || yt_results_loading || !app_ready {
                    true
                } else if let Some(prev) = last_snap {
                    match tool {
                        "wait" => !crate::settle::has_meaningful_ui_change(prev, now),
                        "open_url" | "open_app" | "open_path" => {
                            !crate::settle::has_meaningful_ui_change(prev, now)
                                || channel_loading(now)
                        }
                        "click" | "select" => {
                            let target = prev.find_node(args["id"].as_str(), args["name"].as_str());
                            target.is_some_and(|n| {
                                n.role == "tab"
                                    && matches!(n.name.as_str(), "Oldest" | "Latest" | "Popular")
                            }) && is_channel(prev)
                                && first_video(prev) == first_video(now)
                        }
                        _ => false,
                    }
                } else {
                    false
                };
                if !pending { break; }
                tokio::time::sleep(Duration::from_millis(65)).await;
                uia_full_snapshots += 1;
                fresh = self
                    .binding_snapshot(90, _actuator_lease.is_some(), cancel_hub.as_ref())
                    .await;
                // A newly captured snapshot replaces the reused one:
                // it may clear the barrier and prove postconditions.
                snapshot_reused = false;
            }
            fresh
        } else {
            None
        };
        let observation_ms = if observe_after && (need_dom_refresh || had_dom_watch_spec) {
            obs_t0.elapsed().as_millis() as u64
        } else {
            0
        };

        // Proven-effect evidence uses the meaningful-change test: a
        // ticking clock must not mark a dead action as effective.
        let dom_changed = new_snapshot
            .as_ref()
            .zip(last_snap)
            .is_some_and(|(new, old)| crate::settle::dom_proves_effect(old, new));
        let is_raw_xy_click = tool == "click"
            && args.get("id").is_none()
            && args.get("name").is_none()
            && args.get("x").is_some()
            && args.get("y").is_some();
        if is_raw_xy_click && observe_after {
            let cv_unchanged = output.contains("CV: unchanged") || !output.contains("CV: screen changed");
            if !dom_changed && cv_unchanged {
                output.push_str(
                    " [NO EFFECT — POSSIBLE STALE COORDS]: Clicking (x,y) produced zero visual or DOM change. Controls may have shifted after a filter/dropdown change or been covered by a popup — re-read live UIA IDs or capture a fresh 360p screenshot before clicking again.",
                );
            }
        }

        // Honest effect detection (D4.0): never infer desktop effect merely from returning Ok(()).
        // Read-only / capture / memory tools complete directly; mutating desktop actions require
        // observed DOM change, CV change, watch trigger, or verified pattern readback when observed.
        let is_read_only_tool = matches!(
            tool,
            "list_apps"
                | "list_files"
                | "read_file"
                | "list_windows"
                | "inspect"
                | "screenshot"
                | "snippet"
                | "clipboard_read"
                | "memory_save"
                | "memory_search"
                | "memory_read"
                | "annotate_screen"
                | "highlight"
                | "clear_annotations"
                | "show_numbers"
                | "hide_numbers"
        );
        let observed_effect = !aborted_by_user
            && (is_read_only_tool
                || dom_watch_hit
                || dom_changed
                || cv_saw_change);

        Ok(ExecutedAction {
            #[cfg(target_os = "linux")]
            opened_fallback,
            tool: tool.to_string(),
            summary,
            output,
            duration_ms: started.elapsed().as_millis() as u64,
            dispatched_at_offset_ms,
            observation_ms,
            observed_effect,
            cv_checked,
            settled_visual_change,
            uia_full_snapshots,
            image_meta,
            scroll_panel_rect,
            scroll_point,
            new_snapshot,
            snapshot_reused,
            attached_image,
            aborted_by_user,
        })
    }

    pub fn focus_hwnd(&self, hwnd: isize) -> Result<()> {
        focus_window_by_hwnd(hwnd)
    }

    /// Searches all open desktop browser windows (Dia/Arc/Chrome/Edge/Brave/Firefox) for an
    /// already-open tab matching `query`, known site aliases, or remembered `MemoryStore` tab titles.
    /// Direct tab-title & active-window-title matches ALWAYS take priority over memory-recalled aliases.
    /// If found, focuses/restores that browser window and activates that exact tab via UIA
    /// (`SelectionItemPattern::Select` / `InvokePattern::Invoke`) without opening a duplicate tab!
    async fn try_activate_existing_tab(
        &self,
        query: &str,
        url_hint: Option<&str>,
    ) -> Option<(WindowInfo, BrowserTab)> {
        let (direct_candidates, memory_candidates) =
            self.build_tab_search_candidates(query, url_hint);
        if direct_candidates.is_empty() && memory_candidates.is_empty() {
            return None;
        }
        let mut wins = self.uia.list_windows().await.ok()?;
        wins.retain(|w| buadive_uia::is_browser_process(&w.process_name));
        // Check foreground browser window first
        wins.sort_by_key(|w| !w.is_foreground);

        let mut all_tabs: Vec<(WindowInfo, BrowserTab)> = Vec::new();
        let mut fallback_title_win: Option<(usize, WindowInfo)> = None;
        for win in wins {
            // Also check the browser's live window title directly so even if an occluded/minimized
            // WinUI browser returns 0 tabs from `list_browser_tabs`, an active matching tab STILL matches!
            let wscore = buadive_uia::score_browser_tab_match(&win.title, &direct_candidates);
            if wscore > 0
                && fallback_title_win
                    .as_ref()
                    .is_none_or(|(bs, _)| wscore > *bs)
            {
                fallback_title_win = Some((wscore, win.clone()));
            }
            if let Ok(tabs) = self.uia.list_browser_tabs(win.hwnd).await {
                for tab in tabs {
                    all_tabs.push((win.clone(), tab));
                }
            }
        }

        // Pass 1: Direct match against live tab titles (or the active tab's browser window title,
        // e.g. Dia tab "(39) lofi music" whose window title is "Main: (39) lofi music - YouTube").
        let mut best: Option<(usize, WindowInfo, BrowserTab)> = None;
        for (win, tab) in &all_tabs {
            let mut score = buadive_uia::score_browser_tab_match(&tab.title, &direct_candidates);
            if score == 0 && tab.is_selected {
                let win_score =
                    buadive_uia::score_browser_tab_match(&win.title, &direct_candidates);
                if win_score > 0 {
                    score = win_score.min(72);
                }
            }
            if score > 0 && best.as_ref().is_none_or(|(bs, _, _)| score > *bs) {
                best = Some((score, win.clone(), tab.clone()));
            }
        }

        // Pass 2: Memory-recalled tab titles (e.g. "youtube" -> "(39) lofi music" from recent-tabs.json).
        // Require EXACT normalized key match (never loose substring like "Ali Sharjeel" matching
        // GitHub tab "AliSharjeell (Ali Sharjeel)") AND skip any tab whose latest recorded host
        // explicitly belongs to a DIFFERENT site brand!
        let mut matched_via_memory = false;
        let requested_brand = buadive_core::memory::detect_known_site_brand(query)
            .or_else(|| url_hint.and_then(buadive_core::memory::detect_known_site_brand));
        if best.is_none() && !memory_candidates.is_empty() {
            let mem_keys: Vec<String> = memory_candidates
                .iter()
                .map(|m| buadive_core::memory::normalize_tab_match_key(m))
                .filter(|k| k.len() >= 2)
                .collect();
            for (win, tab) in &all_tabs {
                let tab_key = buadive_core::memory::normalize_tab_match_key(&tab.title);
                if tab_key.len() < 2 {
                    continue;
                }
                if let Some(req_brand) = requested_brand {
                    if let Some(tab_brand) = buadive_core::memory::detect_known_site_brand(&tab.title)
                        .or_else(|| {
                            self.memory
                                .host_for_tab_title(&tab.title)
                                .as_deref()
                                .and_then(buadive_core::memory::detect_known_site_brand)
                        })
                    {
                        if tab_brand != req_brand {
                            continue;
                        }
                    }
                }
                if mem_keys.iter().any(|mk| mk == &tab_key) {
                    best = Some((60, win.clone(), tab.clone()));
                    matched_via_memory = true;
                    break;
                }
            }
        }

        // Pass 3: Fallback to browser window whose live title already matches (e.g. occluded Dia window)
        if best.is_none() {
            if let Some((wscore, win)) = fallback_title_win {
                let tab = BrowserTab {
                    title: win.title.clone(),
                    is_selected: true,
                    hwnd: win.hwnd,
                    process_name: win.process_name.clone(),
                };
                best = Some((wscore, win, tab));
            }
        }

        let (_, win, tab) = best?;
        let was_minimized = win.is_minimized;
        let _ = manage_window_hwnd(win.hwnd, WindowAction::Focus);
        if was_minimized {
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        if !tab.is_selected {
            let _ = self
                .uia
                .activate_browser_tab(win.hwnd, vec![tab.title.clone()])
                .await;
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        // Read the POST-switch window title so recent-tabs.json ALWAYS pairs `tab.title` with
        // its own live window title (e.g. "(39) lofi music" <-> "Main: (39) lofi music - YouTube")
        // and NEVER pollutes it with the previous tab's title!
        let fresh_win_title = self
            .uia
            .list_windows()
            .await
            .ok()
            .and_then(|ws| ws.into_iter().find(|w| w.hwnd == win.hwnd))
            .map(|w| w.title)
            .filter(|t| t != &win.title || tab.is_selected)
            .unwrap_or_else(|| tab.title.clone());
        self.memory.record_visit(
            if matched_via_memory { None } else { url_hint },
            &tab.title,
            &fresh_win_title,
            &win.process_name,
        );
        Some((win, tab))
    }

    fn build_tab_search_candidates(
        &self,
        query: &str,
        url_hint: Option<&str>,
    ) -> (Vec<String>, Vec<String>) {
        let mut direct: Vec<String> = Vec::new();
        let mut memory: Vec<String> = Vec::new();
        let push_unique = |list: &mut Vec<String>, s: &str| {
            let t = s.trim();
            if t.len() >= 2 && !list.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                list.push(t.to_string());
            }
        };

        let q_low = query.trim().to_ascii_lowercase();
        push_unique(&mut direct, &q_low);
        for alias in site_tab_title_aliases(&q_low) {
            push_unique(&mut direct, alias);
        }
        for remembered in self.memory.lookup_recent_tab_titles(&q_low) {
            if !direct.iter().any(|d| d.eq_ignore_ascii_case(&remembered)) {
                push_unique(&mut memory, &remembered);
            }
        }
        if let Some(url) = url_hint {
            if let Some(site_key) = site_key_from_url(url) {
                push_unique(&mut direct, &site_key);
                for alias in site_tab_title_aliases(&site_key) {
                    push_unique(&mut direct, alias);
                }
                for remembered in self.memory.lookup_recent_tab_titles(&site_key) {
                    if !direct.iter().any(|d| d.eq_ignore_ascii_case(&remembered)) {
                        push_unique(&mut memory, &remembered);
                    }
                }
            }
            for remembered in self.memory.lookup_recent_tab_titles(url) {
                if !direct.iter().any(|d| d.eq_ignore_ascii_case(&remembered)) {
                    push_unique(&mut memory, &remembered);
                }
            }
        }
        (direct, memory)
    }
}

pub(crate) fn extract_hotkey_string(args: &Value) -> String {
    let val = args
        .get("keys")
        .or_else(|| args.get("key"))
        .or_else(|| args.get("combo"));
    match val {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
            .collect::<Vec<_>>()
            .join("+"),
        _ => String::new(),
    }
}

/// Model-supplied size/count arguments are untrusted: an adversarial or
/// hallucinating planner asking for `max_chars: 1000000000` must not pull
/// a whole file/clipboard into the next prompt (or memory). Every read
/// tool caps its result; the cap is generous vs the defaults (1.5–4k).
fn capped_arg(args: &Value, key: &str, default: usize, max: usize) -> usize {
    args.get(key)
        .and_then(|v| v.as_u64())
        .map(|v| (v as usize).min(max))
        .unwrap_or(default)
}

/// Longest text one type/paste step may carry. Typing is synchronous
/// input with no mid-string cancel checkpoint, so an unbounded string
/// is an unbounded, uncancellable input burst; past this the step is
/// refused whole (never truncated — a half-typed command/message is
/// worse than none) and the planner can split or use a file.
const MAX_TYPED_CHARS: usize = 20_000;

fn ensure_text_within_cap(tool: &str, text: &str) -> Result<()> {
    let chars = text.chars().count();
    anyhow::ensure!(
        chars <= MAX_TYPED_CHARS,
        "{tool} text is {chars} chars (max {MAX_TYPED_CHARS}); split it into smaller steps or write it to a file instead. Nothing was typed or pasted."
    );
    Ok(())
}

fn short_label(s: &str, max_chars: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= max_chars {
        t.to_string()
    } else {
        format!("{}…", t.chars().take(max_chars.saturating_sub(1)).collect::<String>())
    }
}

/// Normalizes LLM `scroll.amount` into natural mouse-wheel notches (`1..=8`):
/// - Models frequently pass pixel distances (`300`, `500`, `650`) instead of notches; convert
///   values `>= 30` at ~150 px/notch so a 600px request scrolls ~4 notches (~half page) rather
///   than slamming 100 notches (10+ full pages!).
/// - Standard notch counts (`1..=29`) clamp cleanly to `1..=8` (~2=little, 3=normal, 6=a lot).
pub(crate) fn normalize_scroll_ticks(raw: i32) -> i32 {
    if raw <= 0 {
        3
    } else if raw >= 30 {
        ((raw + 75) / 150).clamp(1, 8)
    } else {
        raw.clamp(1, 8)
    }
}

fn is_channel(snap: &UiSnapshot) -> bool {
    snap.nodes.iter().any(|n| n.role == "doc" && n.value.as_deref().is_some_and(|url|
        url.starts_with("https://www.youtube.com/@") && url.contains("/videos")))
}

fn is_youtube_search(snap: &UiSnapshot) -> bool {
    snap.nodes.iter().any(|n| {
        n.role == "doc"
            && n.value
                .as_deref()
                .is_some_and(|url| url.contains("youtube.com/results?"))
    })
}

fn first_video(snap: &UiSnapshot) -> Option<&str> {
    snap.nodes.iter().find(|n| n.role == "link" && n.value.as_deref().is_some_and(|v|
        v.starts_with("https://www.youtube.com/watch?"))).map(|n| n.name.as_str())
}

fn channel_loading(snap: &UiSnapshot) -> bool {
    is_channel(snap) && first_video(snap).is_none()
}

fn is_reuse_window_app(app_low: &str) -> bool {
    [
        "blender", "spotify", "discord", "slack", "obsidian", "notion", "figma", "dia", "chrome",
        "edge", "msedge", "firefox", "brave", "arc", "teams", "steam", "obs",
    ]
    .iter()
    .any(|k| app_low == *k)
}

fn is_slow_launch_app(app_low: &str) -> bool {
    ["blender", "capcut", "gimp", "krita", "photoshop", "obs", "unity", "unreal"]
        .iter()
        .any(|k| app_low.contains(k))
}

fn is_self_target_query(q: &str) -> bool {
    let compact: String = q
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    matches!(compact.as_str(), "buadive" | "buadiveexe" | "buadivecomputer")
}

/// Returns a site-matching query when `open_url` targets a root app/site homepage that should
/// switch to an already-open tab instead of spawning a duplicate tab (unless `new_tab: true`).
fn reusable_tab_query_for_url(url: &str, args: &Value) -> Option<String> {
    if args.get("new_tab").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    // Never reuse a tab for explicit "create new" domains, search queries, or specific deep pages
    if lower.contains('?')
        || lower.contains("docs.new")
        || lower.contains("sheets.new")
        || lower.contains("slides.new")
        || lower.contains("forms.new")
        || lower.contains("meet.new")
        || lower.contains("cal.new")
        || lower.contains("repo.new")
    {
        return None;
    }
    let after_scheme = trimmed.split_once("://").map_or(trimmed, |(_, r)| r);
    let path = after_scheme
        .split_once('/')
        .map_or("", |(_, p)| p.trim_matches('/'));
    // Allow root homepages ("", "/", "/feed", "/home") to reuse existing tabs; let deep URLs open directly
    if !path.is_empty() && !matches!(path.to_ascii_lowercase().as_str(), "home" | "feed" | "app") {
        return None;
    }
    site_key_from_url(trimmed)
}

fn site_key_from_url(url: &str) -> Option<String> {
    let after_scheme = url.trim().split_once("://").map_or(url.trim(), |(_, r)| r);
    let host = after_scheme
        .split(['/', '?', '#'])
        .next()?
        .rsplit('@')
        .next()?
        .split(':')
        .next()?
        .trim()
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    if host.is_empty() || !host.contains('.') {
        return None;
    }
    match host.as_str() {
        "web.whatsapp.com" | "whatsapp.com" => Some("whatsapp".into()),
        "mail.google.com" => Some("gmail".into()),
        "docs.google.com" => Some("google docs".into()),
        "sheets.google.com" => Some("google sheets".into()),
        "slides.google.com" => Some("google slides".into()),
        "drive.google.com" => Some("google drive".into()),
        "calendar.google.com" => Some("google calendar".into()),
        "gemini.google.com" => Some("gemini".into()),
        "youtube.com" | "m.youtube.com" => Some("youtube".into()),
        "x.com" | "twitter.com" => Some("twitter".into()),
        "github.com" => Some("github".into()),
        "excalidraw.com" => Some("excalidraw".into()),
        "linkedin.com" => Some("linkedin".into()),
        "chess.com" => Some("chess".into()),
        "krillion.io" => Some("krillion".into()),
        "chatgpt.com" => Some("chatgpt".into()),
        "claude.ai" => Some("claude".into()),
        "figma.com" => Some("figma".into()),
        "notion.so" => Some("notion".into()),
        "reddit.com" => Some("reddit".into()),
        "netflix.com" => Some("netflix".into()),
        "twitch.tv" => Some("twitch".into()),
        "instagram.com" => Some("instagram".into()),
        "perplexity.ai" => Some("perplexity".into()),
        other => {
            let label = other.split('.').next()?.trim();
            (label.len() >= 3 && label != "web" && label != "app").then(|| label.to_string())
        }
    }
}

fn site_tab_title_aliases(key: &str) -> &'static [&'static str] {
    match key {
        "whatsapp" | "whats app" => &["whatsapp"],
        "youtube" | "you tube" | "yt" => &["youtube"],
        "gmail" | "google mail" => &["gmail", "inbox"],
        "x" | "twitter" => &["/ x", "twitter"],
        "github" | "git hub" => &["github"],
        "excalidraw" => &["excalidraw"],
        "linkedin" | "linked in" => &["linkedin"],
        "chess" | "chess.com" => &["chess"],
        "krillion" | "krillian" => &["krillion"],
        "chatgpt" | "chat gpt" => &["chatgpt"],
        "claude" => &["claude"],
        "gemini" => &["gemini"],
        "google docs" | "docs" => &["google docs"],
        "google drive" | "drive" => &["google drive"],
        "google calendar" | "calendar" => &["google calendar"],
        _ => &[],
    }
}

const PASTE: &str = if cfg!(target_os = "macos") { "cmd+v" } else { "ctrl+v" };
const SELECT_ALL: &str = if cfg!(target_os = "macos") { "cmd+a" } else { "ctrl+a" };
const CLOSE_TAB: &str = if cfg!(target_os = "macos") { "cmd+w" } else { "ctrl+w" };

fn best_browser_window(windows: Vec<WindowInfo>) -> Option<WindowInfo> {
    windows.into_iter().filter(|w| {
        let title = w.title.trim().to_ascii_lowercase();
        let name = w.process_name.to_ascii_lowercase();
        let browser = if cfg!(any(target_os = "macos", target_os = "linux")) {
            buadive_uia::is_browser_process(&name)
        } else {
            matches!(name.trim_end_matches(".exe"), "dia" | "chrome" | "chromium" | "msedge"
                | "arc" | "brave" | "firefox" | "opera" | "vivaldi" | "zen")
        };
        browser && w.hwnd != 0 && !title.is_empty()
            && !title.contains("drag destination") && !title.starts_with("devtools -")
            && !title.contains("picture-in-picture")
            && (w.is_minimized || (w.rect.width() >= 240 && w.rect.height() >= 160))
    }).max_by_key(|w| (w.is_foreground, !w.is_minimized,
        i64::from(w.rect.width()) * i64::from(w.rect.height())))
}

/// Matches a window query against a live `WindowInfo`, handling both plain titles/process names
/// AND the `"Title (process)"` format printed in the compact DOM's `OPEN:` list
/// (e.g. `"Untitled - Paint (mspaint)"`, `"Remote Desktop Connection (mstsc)"`).
fn window_matches_query(w: &WindowInfo, query_low: &str) -> bool {
    let q = query_low.trim();
    if q.is_empty() {
        return false;
    }
    let title = w.title.to_ascii_lowercase();
    let proc = w.process_name.to_ascii_lowercase();
    let proc_stem = proc.trim_end_matches(".exe");
    if title.contains(q) || proc.contains(q) {
        return true;
    }
    if !proc_stem.is_empty() {
        let formatted = format!("{title} ({proc_stem})");
        if formatted.contains(q) {
            return true;
        }
    }
    if let Some(open) = q.rfind('(') {
        if q.ends_with(')') {
            let base = q[..open].trim();
            let paren = q[open + 1..q.len() - 1].trim().trim_end_matches(".exe");
            let base_ok = !base.is_empty() && (title.contains(base) || proc.contains(base));
            let paren_ok = paren.is_empty() || proc.contains(paren) || proc_stem == paren;
            if base_ok && paren_ok {
                return true;
            }
            if base.is_empty() && !paren.is_empty() && (proc.contains(paren) || proc_stem == paren) {
                return true;
            }
        }
    }
    false
}


/// Foreground/navigation polling interval. Loops check first, then sleep
/// this long, so an already-foreground target costs no fixed delay and a
/// late one is noticed within one interval. No extra settle sleep follows
/// a found target: the post-action CV watcher proves the paint settled.
const NAV_POLL_MS: u64 = 40;

/// How a click that UIA could not perform is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickFallback {
    /// Real pointer click (pointer-independent mode off).
    Pointer,
    /// Independent touch contact (`window_tap` on Windows): the user's
    /// pointer is never moved, so this is the fallback before giving up
    /// when a UIA invoke/select/toggle pattern fails in that mode.
    Touch,
    /// Double/right click has no touch equivalent in pointer-independent
    /// mode; callers must surface this explicitly instead of a generic
    /// "requires moving the real pointer" error.
    UnsupportedDouble,
    UnsupportedRight,
}

fn click_fallback(independent: bool, right: bool, double: bool) -> ClickFallback {
    if !independent {
        ClickFallback::Pointer
    } else if double {
        ClickFallback::UnsupportedDouble
    } else if right {
        ClickFallback::UnsupportedRight
    } else if cfg!(windows) {
        ClickFallback::Touch
    } else {
        // Linux explicit-coordinate taps go through `independent_tap`;
        // other platforms have no pointer-free contact to fall back to.
        ClickFallback::Pointer
    }
}

fn unsupported_independent_click(fallback: ClickFallback) -> Option<anyhow::Error> {
    let kind = match fallback {
        ClickFallback::UnsupportedDouble => "double-click",
        ClickFallback::UnsupportedRight => "right-click",
        _ => return None,
    };
    Some(anyhow!(
        "Pointer-independent mode does not support {kind}: there is no touch equivalent that keeps your mouse free. Use a single click on the named UIA control instead, or turn off Keep my mouse free in Settings > Controls to allow {kind}."
    ))
}

/// Deliver a click UIA could not perform. In pointer-independent mode on
/// Windows this is a `window_tap` touch contact, tried before erroring;
/// double/right clicks fail with an explicit unsupported message.
/// Returns true when a touch contact was used.
fn click_fallback_dispatch(
    independent: bool,
    window: isize,
    cx: i32,
    cy: i32,
    right: bool,
    double: bool,
    action: &str,
) -> Result<bool> {
    let fallback = click_fallback(independent, right, double);
    if let Some(err) = unsupported_independent_click(fallback) {
        return Err(err);
    }
    if fallback == ClickFallback::Touch {
        buadive_cursor::input::window_tap(window, cx, cy).map_err(|e| {
            anyhow!(
                "UIA activation failed and the pointer-independent touch fallback also failed at ({cx},{cy}): {e}. Refresh controls before retrying."
            )
        })?;
        return Ok(true);
    }
    ensure_foreground_pointer_allowed(independent, action)?;
    mouse_click(window, cx, cy, right, double)?;
    Ok(false)
}

/// Hard cap on cursor-glide time before any action.
pub(crate) const MAX_GLIDE_MS: u64 = buadive_cursor::overlay::MAX_GLIDE_MS;

/// Glide the agent pointer to a click target and, in visible-pointer
/// mode, actually wait for the glide to arrive before the click/invoke
/// fires. `glide_to` is fire-and-forget presentation: without the wait
/// the real pointer teleports and clicks while the overlay is still
/// travelling, which reads as a glitch and breaks the visible-pointer
/// promise. Pointer-independent mode does not wait (the user's mouse is
/// not involved; the overlay is only a cue). Returns `false` when the
/// user override aborted the glide.
async fn glide_and_await(
    cursor: Option<&CursorAnimator>,
    cx: i32,
    cy: i32,
    glide_ms: u64,
    label: &str,
    independent: bool,
    cancel_hub: &Option<SteeringHub>,
) -> Result<bool> {
    // Every action's glide is capped, whatever the configured duration:
    // a 180ms presentation wait before each click/select/toggle is pure
    // latency, and the overlay caps its own motion the same way.
    let glide_ms = glide_ms.min(MAX_GLIDE_MS);
    let Some(animator) = cursor else {
        return Ok(true);
    };
    // Distance from the real pointer now, so the wait covers the
    // overlay's actual fade-in + distance-scaled travel + dwell
    // (overlay::glide_wait_ms), not just the requested duration.
    let distance_px = buadive_cursor::cursor_pos().map_or(0.0, |(x, y)| {
        ((cx - x) as f64).hypot((cy - y) as f64)
    });
    if !animator.glide_to_mode(cx, cy, glide_ms, label, true, independent) {
        return Ok(false);
    }
    if independent || glide_ms == 0 {
        return Ok(true);
    }
    let wait_ms = buadive_cursor::overlay::glide_wait_ms(glide_ms, distance_px);
    if let Some(hub) = cancel_hub {
        tokio::select! {
            biased;
            _ = hub.cancelled() => return Err(anyhow!("Cancelled by user")),
            _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
        }
    } else {
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    }
    Ok(true)
}

/// The live-verified centre can differ from the snapshot centre the
/// pointer glided to (the control moved during the glide). A hardware
/// click must not teleport from the glide target to the live centre:
/// glide the remaining distance first, but only when it actually moved
/// so the common path adds no serial wait.
fn needs_reglide(from: Option<(i32, i32)>, to: (i32, i32)) -> bool {
    match from {
        Some((x, y)) => (x - to.0).abs() > 12 || (y - to.1).abs() > 12,
        None => true,
    }
}

async fn glide_to_live(
    cursor: Option<&CursorAnimator>,
    from: Option<(i32, i32)>,
    to: (i32, i32),
    glide_ms: u64,
    label: &str,
    independent: bool,
    cancel_hub: &Option<SteeringHub>,
) -> Result<bool> {
    if !needs_reglide(from, to) {
        return Ok(true);
    }
    glide_and_await(cursor, to.0, to.1, glide_ms, label, independent, cancel_hub).await
}

/// Whether a hardware click is the primary activation for a resolved
/// control. In visible-pointer mode the user watches the real pointer
/// travel to the target, so a verified clickable control gets a real
/// click there (and the pointer stays there) instead of an invisible
/// UIA invoke somewhere the pointer never went. Containers/text/doc
/// roles keep UIA: their centre can sit on a child or a different
/// control. Pointer-independent mode never prefers hardware.
fn prefer_hardware_click(
    independent: bool,
    double: bool,
    right: bool,
    role: &str,
    is_browser_or_chromium: bool,
    is_explorer_file_item: bool,
    verified_live: bool,
) -> bool {
    if double || right {
        return true;
    }
    if independent {
        return false;
    }
    if is_explorer_file_item {
        return true;
    }
    if !verified_live {
        // Chromium/Electron stub LegacyIAccessible on non-standard roles
        // reports S_OK without firing React onClick: hardware there.
        return is_browser_or_chromium
            && !matches!(role, "btn" | "link" | "tab" | "menu" | "chk" | "rad");
    }
    matches!(
        role,
        "btn" | "link" | "tab" | "menu" | "chk" | "rad" | "item" | "edit" | "combo"
    )
}

/// What a click that resolved to a window/tab Close X must become.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseRewrite {
    /// Explicit "close tab" in the tab strip: the close-tab hotkey, never the X.
    CloseTab,
    /// The window's own corner X: a window close.
    CloseWindow,
    /// Ambiguous tab-strip Close X: refuse and say the safe route.
    Reject(&'static str),
}

/// Duplicate "Close" X buttons (tab X vs window X) in browser chrome must
/// never be clicked by resolved id/number: picking the wrong one closes
/// the whole window, and ctrl+w for an inactive tab's X would close the
/// wrong tab. The guard's scope is exactly that chrome — the tab strip
/// (top band of a browser window) and the window's own top-right corner.
/// Everywhere else a "Close" control is page content: a dialog, chip,
/// banner or panel close is a normal click and must never escalate into
/// closing the tab or window, whatever it is named. Overlay/dialog-layer
/// controls are likewise always normal clicks. A rewrite that does fire
/// is consequential and goes through consent (`consent::approval_label`
/// asks for CloseTab/CloseWindow rewrites) before it runs.
pub(crate) fn close_click_guard(
    name: &str,
    rect: buadive_uia::Rect,
    window_rect: Option<buadive_uia::Rect>,
    is_browser: bool,
    in_overlay: bool,
    active_tab_proven: bool,
) -> Option<CloseRewrite> {
    if in_overlay || rect.is_empty() {
        return None;
    }
    let win = window_rect.filter(|r| !r.is_empty())?;
    // Browsers label the same X several ways: "Close", "Close tab",
    // "Close tab: YouTube", "Close YouTube tab", "Close (Ctrl+W)".
    // Classify by the words present; "Close dialog/menu/panel" is page
    // content and stays a normal click.
    let n = name.trim().to_ascii_lowercase();
    let words: Vec<&str> = n
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.first() != Some(&"close") {
        return None;
    }
    let kind = if words.len() == 1 {
        "close"
    } else if words.contains(&"tab") {
        "close tab"
    } else if words.contains(&"window") {
        "close window"
    } else if words.iter().all(|w| matches!(*w, "close" | "ctrl" | "cmd" | "w" | "button")) {
        "close"
    } else {
        return None;
    };
    // The window's own X: flush with the top-right corner, title-bar
    // sized. Bounds are physical pixels, so they must tolerate display
    // scaling (at 200% the X is ~90x64 and the tab strip ~80 tall);
    // the old 100%-only caps silently stopped guarding scaled displays.
    // A modal/page X near (not at) the corner, or a large button that
    // happens to sit there, is not it.
    let window_corner = rect.right >= win.right - 20
        && rect.left >= win.right - 144
        && rect.top <= win.top + 32
        && rect.bottom <= win.top + 96
        && rect.width() <= 128
        && rect.height() <= 80;
    // A tab X: small, inside the browser's top tab-strip band.
    let tab_strip = is_browser
        && rect.top <= win.top + 40
        && rect.bottom <= win.top + 96
        && rect.left >= win.left
        && rect.right <= win.right
        && rect.width() <= 56
        && rect.height() <= 56;
    match kind {
        // Ctrl+W closes the ACTIVE tab. Rewriting an inactive tab's X
        // ("Close tab: YouTube" while Gmail is active) would close the
        // wrong tab, so the rewrite requires proof this X belongs to
        // the active tab; unproven, refuse with the safe route
        // (switch_tab to it, then ctrl+w).
        "close tab" if tab_strip || window_corner => {
            if active_tab_proven {
                Some(CloseRewrite::CloseTab)
            } else {
                Some(CloseRewrite::Reject(
                    "Blocked clicking a tab Close X that is not proven to be the active tab: ctrl+w would close the active tab instead. Close another tab via switch_tab to it, then hotkey ctrl+w.",
                ))
            }
        }
        "close tab" => None,
        "close window" => window_corner.then_some(CloseRewrite::CloseWindow),
        _ if window_corner => Some(CloseRewrite::CloseWindow),
        _ if tab_strip => Some(CloseRewrite::Reject(
            "Blocked clicking a browser tab-strip \"Close\" X (duplicate Close elements are ambiguous). Close the current tab with hotkey ctrl+w, another tab via switch_tab then ctrl+w, or the window with window_control close.",
        )),
        _ => None,
    }
}


/// Proof that a tab-strip Close X belongs to the ACTIVE tab, the only
/// tab ctrl+w can close: either the X sits inside a selected tab
/// node's rect, or its label names a tab title that exactly one
/// browser tab carries and that tab is selected. Anything less is
/// unproven and the guard rejects instead of closing the wrong tab.
pub(crate) fn close_x_is_active_tab(
    snap: Option<&UiSnapshot>,
    name: &str,
    rect: buadive_uia::Rect,
) -> bool {
    let Some(snap) = snap else { return false };
    let (cx, cy) = rect.center();
    if snap.nodes.iter().any(|n| {
        n.role == "tab"
            && n.state
                .as_deref()
                .is_some_and(|st| crate::verify::state_has(st, "selected"))
            && n.rect.contains_point(cx, cy)
    }) {
        return true;
    }
    // "Close tab: YouTube" / "Close YouTube tab" -> "youtube".
    let label: Vec<String> = name
        .to_ascii_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !matches!(*w, "close" | "tab" | "ctrl" | "cmd" | "w" | "button"))
        .map(str::to_string)
        .collect();
    if label.is_empty() {
        return false;
    }
    let phrase = label.join(" ");
    let mut matches = snap.browser_tabs.iter().filter(|t| {
        let title: Vec<&str> = t
            .title
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        let title = title.join(" ").to_ascii_lowercase();
        title == phrase
            || title
                .split(' ')
                .collect::<Vec<_>>()
                .windows(label.len())
                .any(|w| w.join(" ") == phrase)
    });
    match (matches.next(), matches.next()) {
        (Some(only), None) => only.is_selected,
        _ => false,
    }
}

/// Keyboard input goes to the foreground window, whoever that is now.
/// Before typing or a hotkey, the observed window must still be (or
/// have been made) foreground — otherwise the text lands in whatever
/// the user switched to. `window == 0` (no observed window) cannot be
/// checked and keeps the legacy behaviour.
fn foreground_matches(expected: isize, actual: Option<isize>) -> bool {
    expected == 0 || actual == Some(expected)
}

fn ensure_foreground_window(window: isize, action: &str) -> Result<()> {
    let actual = foreground_window_rect().map(|w| w.0);
    anyhow::ensure!(
        foreground_matches(window, actual),
        "Foreground window changed before {action}; not sending keyboard input to the wrong window. Refresh and retry."
    );
    Ok(())
}

/// Re-verify a resolved control immediately before acting on it.
///
/// `Ok(Some((id, center)))` — live-verified; `id` is the id to act on,
/// which after a stale-target rescue is the *new* element's id from
/// the fresh snapshot, never the stale one (invoking the stale id can
/// fire a different control that inherited the cache slot).
/// `Ok(None)` — verification errored or the element is not cached:
/// the caller must fail closed for id/name clicks instead of acting
/// on snapshot geometry. `Err` — stale/protected with no rescue.
async fn verified_target(
    uia: &UiaEngine,
    node: &UiNode,
    last_snap: Option<&UiSnapshot>,
) -> Result<Option<(String, (i32, i32))>> {
    match uia.verify_target(&node.id, &node.role, &node.name, node.rect).await {
        Ok(buadive_uia::TargetVerification::Matched { center }) => {
            Ok(Some((node.id.clone(), center)))
        }
        Ok(buadive_uia::TargetVerification::ProtectedField { name }) => Err(anyhow!(
            "Blocked: '{}' is a protected password field",
            name
        )),
        Ok(buadive_uia::TargetVerification::StaleTarget { reason }) => {
            // Chromium/Dia popup menus often rebuild transient UIA
            // handles on minor ticks while the exact control is still
            // visible in the same window. One fast live exact
            // (role, name) re-resolution, then act on the NEW id.
            // Rescue only a target that was unique when observed: with
            // duplicate same-named controls (two "Delete"/"Close"), the
            // one surviving match in a fresh snapshot may be the other
            // control entirely.
            let originally_unique = last_snap.is_some_and(|snap| {
                snap.nodes
                    .iter()
                    .filter(|n| {
                        n.is_enabled
                            && n.role == node.role
                            && n.name.eq_ignore_ascii_case(&node.name)
                    })
                    .count()
                    == 1
            });
            if originally_unique && !node.name.trim().is_empty() {
                if let Ok(fresh) = uia.snapshot_foreground(80).await {
                    // Same window only: another window of the same
                    // process (a second browser window, a dialog) can
                    // hold an identically named control that is not the
                    // one the planner targeted. No snapshot, no rescue.
                    let same_win = rescue_same_window(
                        last_snap.map(|s| s.window.hwnd),
                        fresh.window.hwnd,
                    );
                    if same_win {
                        let matches: Vec<&UiNode> = fresh
                            .nodes
                            .iter()
                            .filter(|n| {
                                n.is_enabled
                                    && n.role == node.role
                                    && n.name.eq_ignore_ascii_case(&node.name)
                                    && !n.is_protected
                                    && !n.rect.is_empty()
                            })
                            .collect();
                        if matches.len() == 1 && rescue_near(node, matches[0]) {
                            let rescued = matches[0];
                            // The fresh snapshot rebinds the element
                            // cache; confirm the new id live before
                            // anyone invokes it.
                            if let Ok(buadive_uia::TargetVerification::Matched { center }) =
                                uia.verify_target(
                                    &rescued.id,
                                    &rescued.role,
                                    &rescued.name,
                                    rescued.rect,
                                )
                                .await
                            {
                                return Ok(Some((rescued.id.clone(), center)));
                            }
                        }
                    }
                }
            }
            Err(anyhow!(
                "stale_target: {reason}; refresh controls before clicking"
            ))
        }
        Ok(buadive_uia::TargetVerification::NotCached) | Err(_) => Ok(None),
    }
}

/// A numbered badge is only valid on the window it was shown on.
fn badge_window_matches(badge_hwnd: isize, window: isize) -> bool {
    badge_hwnd == 0 || window == 0 || badge_hwnd == window
}

/// An image/visual point landing on a consequential control that consent
/// never judged (the step's own name is not that label, so no approval
/// was asked for it).
fn unjudged_consequential(step_name: Option<&str>, node_name: &str) -> bool {
    is_consequential_label(node_name)
        && !step_name.is_some_and(|n| is_consequential_label(n))
}

/// Refuse an unjudged point only when it will actually land on the
/// consequential control. When an id/name/badge identity resolved to
/// that same control, consent already judged it by label; when the
/// identity resolved elsewhere, the identity centre wins and the
/// point never lands. A badge number riding along does not judge a
/// point whose badge target is missing from the snapshot.
fn unjudged_point_refused(
    step_name: Option<&str>,
    node_name: &str,
    identity_resolved: bool,
) -> bool {
    !identity_resolved && unjudged_consequential(step_name, node_name)
}

/// Duplicate-control refusal for a click step whose name resolved to
/// no single control: coordinates, image pixels, and visual
/// grounding in the same step do not disambiguate identical labels.
/// `None` when the name is absent, unique, or unobserved.
fn duplicate_name_refusal(snap: Option<&UiSnapshot>, name: Option<&str>) -> Option<String> {
    let name = name.map(str::trim).filter(|n| !n.is_empty())?;
    snap?.ambiguous_name_error(name).map(|err| {
        format!(
            "{err} Coordinates and visual grounding do not resolve duplicate controls; click the exact id."
        )
    })
}

/// The expected control re-centred on its live-verified centre, so
/// point-identity containment compares against where the control
/// is now, not where the snapshot saw it.
fn node_at_live_center(node: &UiNode, live_center: (i32, i32)) -> UiNode {
    let mut expected = node.clone();
    let (w, h) = (node.rect.width(), node.rect.height());
    expected.rect = buadive_uia::Rect {
        left: live_center.0.saturating_sub(w / 2),
        top: live_center.1.saturating_sub(h / 2),
        right: live_center.0.saturating_sub(w / 2).saturating_add(w),
        bottom: live_center.1.saturating_sub(h / 2).saturating_add(h),
    };
    expected
}

/// UIA-first grounding validation immediately before a hardware or
/// touch dispatch at `(x, y)`. The live element under the point
/// (`ElementFromPoint` and equivalents) must not positively be a
/// different, protected, or disabled control than the step intends;
/// for an unjudged image/visual point it must also not be a
/// consequential control consent never saw — checked live, not
/// only against the possibly stale snapshot.
///
/// A probe error refuses an identity click (its claim needs proof)
/// but not a pure coordinate click, which was never UIA-judged and
/// may target a canvas the tree cannot see into.
async fn validate_click_point(
    uia: &UiaEngine,
    window: isize,
    expected: Option<&UiNode>,
    x: i32,
    y: i32,
    step_name: Option<&str>,
    unjudged_point: bool,
) -> Result<()> {
    let at_point = match uia.element_at_point(window, x, y).await {
        Ok(at_point) => at_point,
        Err(e) if expected.is_some() => {
            return Err(anyhow!(
                "Could not verify the control under ({x},{y}) before clicking ({e}); refresh controls and retry."
            ));
        }
        Err(_) => return Ok(()),
    };
    if let buadive_uia::PointValidation::Refused { reason } =
        buadive_uia::validate_point_identity(expected, at_point.as_ref(), x, y)
    {
        return Err(anyhow!(reason));
    }
    if unjudged_point && expected.is_none() {
        if let Some(at) = &at_point {
            if unjudged_point_refused(step_name, &at.name, false) {
                return Err(anyhow!(
                    "Refusing to click '{}' from image/visual coordinates: consent cannot judge that point. Click it by exact id or name so approval can ask first.",
                    at.name.trim()
                ));
            }
        }
    }
    Ok(())
}

/// Multi-monitor sign-drop guard shared by coordinate press points
/// (click, drag source): a point far outside the observed window —
/// or with the sign dropped on a negative-coordinate monitor —
/// presses the desktop/another app while reporting the target.
fn point_way_outside_window(win: buadive_uia::Rect, x: i32, y: i32) -> bool {
    let margin = 120;
    (win.bottom < 0 && y > 0)
        || (win.right < 0 && x > 0)
        || x < win.left - margin
        || x > win.right + margin
        || y < win.top - margin
        || y > win.bottom + margin
}

/// Whether consent already judged a coordinate drop destination:
/// a Trash/Recycle Bin node containing the point in the observed
/// snapshot is exactly what the consent gate asks about, so the
/// live unjudged-consequential refusal must not re-refuse the
/// approved drop. A consequential control that only appears live
/// (overlay, stale snapshot) was never judged and still refuses.
fn drop_dest_consent_judged(snap: Option<&UiSnapshot>, x: i32, y: i32) -> bool {
    snap.is_some_and(|s| {
        s.nodes.iter().any(|n| {
            n.rect.contains_point(x, y) && crate::consent::is_trash_label(&n.name)
        })
    })
}

/// Validate several press/drop points concurrently: the probes
/// queue back-to-back on the single UIA worker instead of each
/// paying a serial round trip while other tasks' commands
/// interleave between source and destination checks. First
/// refusal wins; nothing has been pressed yet either way.
async fn validate_press_points(
    uia: &UiaEngine,
    points: Vec<(isize, Option<UiNode>, i32, i32, bool)>,
) -> Result<()> {
    let mut set = tokio::task::JoinSet::new();
    for (window, expected, x, y, unjudged) in points {
        let uia = uia.clone();
        set.spawn(async move {
            validate_click_point(&uia, window, expected.as_ref(), x, y, None, unjudged).await
        });
    }
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(result) => result?,
            Err(e) => return Err(anyhow!("point validation task failed: {e}")),
        }
    }
    Ok(())
}

/// A rescued control must still be where the planner saw it: a
/// same-named control that moved across the window (list reorder) is a
/// different row's control, not a rebuilt handle for this one.
fn rescue_near(original: &UiNode, rescued: &UiNode) -> bool {
    if original.rect.is_empty() || rescued.rect.is_empty() {
        return false;
    }
    let (ox, oy) = original.center();
    let (rx, ry) = rescued.center();
    (ox - rx).abs() <= 240 && (oy - ry).abs() <= 240
}

/// A stale-target rescue may only re-resolve inside the exact window the
/// target was observed in.
fn rescue_same_window(observed_hwnd: Option<isize>, fresh_hwnd: isize) -> bool {
    fresh_hwnd != 0 && observed_hwnd == Some(fresh_hwnd)
}

fn is_chromium_or_browser(process_name: &str) -> bool {
    let p = process_name.to_ascii_lowercase();
    if cfg!(target_os = "linux") && buadive_uia::is_browser_process(&p) {
        return true;
    }
    // VS Code's Mac process is only called "Code".
    if cfg!(target_os = "macos") && (p == "code" || buadive_uia::is_browser_process(process_name)) {
        return true;
    }
    [
        "chrome", "msedge", "dia", "arc", "brave", "firefox", "opera", "vivaldi", "electron",
        "t3 code", "code.exe", "discord", "spotify", "slack", "notion", "obsidian", "figma",
    ]
    .iter()
    .any(|k| p.contains(k))
}

fn is_3d_viewport_app(snap: &UiSnapshot) -> bool {
    let proc = snap.window.process_name.to_ascii_lowercase();
    let title = snap.window.title.to_ascii_lowercase();
    [
        "blender",
        "maya",
        "houdini",
        "cinema",
        "unity",
        "unreal",
        "godot",
        "fusion",
        "solidworks",
        "freecad",
        "zbrush",
        "nomad",
        "3dsmax",
    ]
    .iter()
    .any(|k| proc.contains(k) || title.contains(k))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedDragRequest {
    fx: i32,
    fy: i32,
    tx: i32,
    ty: i32,
    button: MouseButton,
    modifiers: Option<String>,
    hold_ms: Option<u64>,
    step_ms: Option<u64>,
    steps: Option<i32>,
    relative: bool,
    is_3d: bool,
    /// Source came from planner coordinates (sign-drop guard
    /// applies); a viewport/window-centre default is inside by
    /// construction.
    explicit_from: bool,
}

/// Planner coordinates are untrusted i64s: truncating with `as i32`
/// wraps a huge value onto another monitor instead of refusing it.
fn coord(v: i64) -> Result<i32> {
    i32::try_from(v).map_err(|_| anyhow!("coordinate {v} is out of range"))
}

fn parse_drag_request(args: &Value, last_snap: Option<&UiSnapshot>) -> Result<ParsedDragRequest> {
    let is_3d = last_snap.is_some_and(is_3d_viewport_app);
    let explicit_from = args
        .get("from_x")
        .or_else(|| args.get("start_x"))
        .or_else(|| args.get("x"))
        .and_then(|v| v.as_i64())
        .zip(
            args.get("from_y")
                .or_else(|| args.get("start_y"))
                .or_else(|| args.get("y"))
                .and_then(|v| v.as_i64()),
        );
    let (fx, fy) = if let Some((x, y)) = explicit_from {
        (coord(x)?, coord(y)?)
    } else if let Some(pt) = last_snap.and_then(viewport_hover_point) {
        pt
    } else if let Some(snap) = last_snap {
        snap.window.rect.center()
    } else if let Some((_, l, t, r, b)) = foreground_window_rect() {
        ((l + r) / 2, (t + b) / 2)
    } else {
        return Err(anyhow!("drag requires from_x/from_y or an active window"));
    };

    let explicit_to = args
        .get("to_x")
        .or_else(|| args.get("end_x"))
        .and_then(|v| v.as_i64())
        .zip(
            args.get("to_y")
                .or_else(|| args.get("end_y"))
                .and_then(|v| v.as_i64()),
        );
    let has_dx_dy = args.get("dx").is_some() || args.get("dy").is_some();
    let (tx, ty) = if let Some((x, y)) = explicit_to {
        (coord(x)?, coord(y)?)
    } else if has_dx_dy {
        let dx = coord(args.get("dx").and_then(|v| v.as_i64()).unwrap_or(0))?;
        let dy = coord(args.get("dy").and_then(|v| v.as_i64()).unwrap_or(0))?;
        (fx.saturating_add(dx), fy.saturating_add(dy))
    } else {
        return Err(anyhow!("drag requires to_x/to_y or dx/dy"));
    };

    let explicit_button = args
        .get("button")
        .or_else(|| args.get("mouse_button"))
        .and_then(|v| v.as_str())
        .map(MouseButton::from_str_loose);
    let button = explicit_button.unwrap_or_else(|| {
        if is_3d && explicit_from.is_none() && has_dx_dy {
            MouseButton::Middle
        } else {
            MouseButton::Left
        }
    });

    let modifiers = args
        .get("modifiers")
        .or_else(|| args.get("modifier"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let relative = args
        .get("relative")
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| button == MouseButton::Middle || (is_3d && modifiers.is_some()));

    let hold_ms = args
        .get("hold_ms")
        .and_then(|v| v.as_u64())
        .map(|v| v.min(5_000))
        .or(if is_3d { Some(36) } else { None });
    let steps = args
        .get("steps")
        .and_then(|v| v.as_i64())
        .map(|v| v.clamp(1, 10_000) as i32);
    let step_ms = if let Some(dur) = args.get("duration_ms").and_then(|v| v.as_u64()) {
        let s = steps.unwrap_or(28).max(4) as u64;
        Some((dur / s).clamp(2, 50))
    } else if is_3d {
        Some(8)
    } else {
        None
    };

    Ok(ParsedDragRequest {
        fx,
        fy,
        tx,
        ty,
        button,
        modifiers,
        hold_ms,
        step_ms,
        steps,
        relative,
        is_3d,
        explicit_from: explicit_from.is_some(),
    })
}

/// For hover-routed creative / 3D apps (Blender GHOST 3D viewport, Krita, Figma, Excalidraw),
/// return the main viewport center so keyboard shortcuts route reliably into the canvas
/// even when the user's physical cursor is on another monitor or near the Dynamic Notch.
fn viewport_hover_point(snap: &UiSnapshot) -> Option<(i32, i32)> {
    let r = snap.window.rect;
    let w = r.right - r.left;
    let h = r.bottom - r.top;
    if w < 120 || h < 120 {
        return None;
    }
    let proc = snap.window.process_name.to_ascii_lowercase();
    let title = snap.window.title.to_ascii_lowercase();
    if proc.contains("blender") || title.contains("blender") {
        // Blender's 3D Viewport sits slightly left-of-center because Outliner + Properties sit on the right.
        return Some((r.left + (w * 42) / 100, r.top + (h * 46) / 100));
    }
    let hover_canvas = [
        "excalidraw", "figma", "tldraw", "miro", "canva", "whiteboard", "krita", "photoshop",
        "photopea", "gimp", "illustrator", "maya", "houdini", "cinema", "unity", "unreal",
        "godot", "mspaint", "paint", "draw.io", "diagrams.net",
    ]
    .iter()
    .any(|k| proc.contains(k) || title.contains(k));
    if hover_canvas {
        Some(r.center())
    } else {
        None
    }
}

fn parse_points_array(val: &Value) -> Vec<(i32, i32)> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|pt| {
            if let Some(pair) = pt.as_array() {
                if pair.len() >= 2 {
                    return Some((pair[0].as_i64()? as i32, pair[1].as_i64()? as i32));
                }
            }
            Some((pt.get("x")?.as_i64()? as i32, pt.get("y")?.as_i64()? as i32))
        })
        .collect()
}

/// Recenter out-of-bounds geometry on new blank paper only. Use one transform
/// for every stroke so wheel centers and shared edges stay aligned.
pub(crate) fn fit_paper(args: &mut Value, [l,t,r,b]: [i32;4]) {
    let Ok(mut lines) = parse_draw_strokes_args(args) else { return };
    let mut bounds = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
    for &(x,y) in lines.iter().flatten() {
        bounds = [bounds[0].min(x),bounds[1].min(y),bounds[2].max(x),bounds[3].max(y)];
    }
    let [x0,y0,x1,y1] = bounds;
    if x0 >= l && y0 >= t && x1 <= r && y1 <= b { return; }
    let w = (x1 as f64 - x0 as f64).max(1.);
    let h = (y1 as f64 - y0 as f64).max(1.);
    let k = (0.88 * ((r-l) as f64/w).min((b-t) as f64/h)).min(1.);
    for (x,y) in lines.iter_mut().flatten() {
        *x = (((l+r) as f64 + k*(2.* *x as f64-x0 as f64-x1 as f64))*0.5).round() as i32;
        *y = (((t+b) as f64 + k*(2.* *y as f64-y0 as f64-y1 as f64))*0.5).round() as i32;
    }
    // The points already include tessellated circles and arcs.
    let smooth = args["smooth"].as_bool().unwrap_or(true);
    *args = serde_json::json!({"strokes":lines,"smooth":smooth});
}

#[test]
fn keeps_an_oversized_sketch_inside_blank_paper() {
    let mut args = serde_json::json!({"strokes":[[[100,100],[1500,500]]],"smooth":false});
    fit_paper(&mut args, [800,600,1800,1200]);
    let points = parse_draw_strokes_args(&args).unwrap();
    assert!(points[0].iter().all(|&(x,y)| x>800 && x<1800 && y>600 && y<1200));
    assert_eq!(points[0][0].0+points[0][1].0,2600);
}

pub(crate) fn parse_draw_strokes_args(args: &Value) -> Result<Vec<Vec<(i32, i32)>>> {
    let mut strokes: Vec<Vec<(i32, i32)>> = Vec::new();

    if let Some(raw_strokes) = args.get("strokes").and_then(|v| v.as_array()) {
        for s in raw_strokes {
            let pts = if let Some(inner) = s.get("points") {
                parse_points_array(inner)
            } else {
                parse_points_array(s)
            };
            if pts.len() >= 2 {
                strokes.push(pts);
            }
        }
    }

    if let Some(pts_val) = args.get("points") {
        let pts = parse_points_array(pts_val);
        if pts.len() >= 2 {
            strokes.push(pts);
        }
    }

    if let Some(shapes) = args.get("shapes").and_then(|v| v.as_array()) {
        for sh in shapes {
            let kind = sh
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            match kind.as_str() {
                "circle" | "oval" | "ellipse" => {
                    let cx = sh.get("cx").or_else(|| sh.get("x")).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let cy = sh.get("cy").or_else(|| sh.get("y")).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let rx = sh.get("rx").or_else(|| sh.get("r")).or_else(|| sh.get("radius")).and_then(|v| v.as_i64()).unwrap_or(40) as i32;
                    let ry = sh.get("ry").and_then(|v| v.as_i64()).map(|v| v as i32).unwrap_or(rx);
                    let segs = sh.get("segments").and_then(|v| v.as_u64()).unwrap_or(32) as usize;
                    strokes.push(generate_ellipse_points(cx, cy, rx.abs().max(4), ry.abs().max(4), segs));
                }
                "arc" => {
                    let cx = sh.get("cx").or_else(|| sh.get("x")).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let cy = sh.get("cy").or_else(|| sh.get("y")).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let rx = sh.get("rx").or_else(|| sh.get("r")).or_else(|| sh.get("radius")).and_then(|v| v.as_i64()).unwrap_or(40) as i32;
                    let ry = sh.get("ry").and_then(|v| v.as_i64()).map(|v| v as i32).unwrap_or(rx);
                    let start_deg = sh.get("start_deg").and_then(|v| v.as_f64()).unwrap_or(180.0);
                    let end_deg = sh.get("end_deg").and_then(|v| v.as_f64()).unwrap_or(360.0);
                    let segs = sh.get("segments").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
                    strokes.push(generate_arc_points(cx, cy, rx.abs().max(4), ry.abs().max(4), start_deg, end_deg, segs));
                }
                "rect" | "rectangle" | "box" => {
                    let x = sh.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let y = sh.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let w = sh.get("width").or_else(|| sh.get("w")).and_then(|v| v.as_i64()).unwrap_or(100) as i32;
                    let h = sh.get("height").or_else(|| sh.get("h")).and_then(|v| v.as_i64()).unwrap_or(80) as i32;
                    strokes.push(vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)]);
                }
                "polygon" | "poly" => {
                    if let Some(p) = sh.get("points") {
                        let mut pts = parse_points_array(p);
                        if pts.len() >= 2 {
                            if pts.first() != pts.last() {
                                if let Some(first) = pts.first().copied() {
                                    pts.push(first);
                                }
                            }
                            strokes.push(pts);
                        }
                    }
                }
                "star" => {
                    let cx = sh.get("cx").or_else(|| sh.get("x")).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let cy = sh.get("cy").or_else(|| sh.get("y")).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let ro = sh.get("r_outer").or_else(|| sh.get("r")).and_then(|v| v.as_i64()).unwrap_or(50) as i32;
                    let ri = sh.get("r_inner").and_then(|v| v.as_i64()).map(|v| v as i32).unwrap_or(ro / 2);
                    let tips = sh.get("tips").or_else(|| sh.get("points")).and_then(|v| v.as_u64()).unwrap_or(5) as usize;
                    strokes.push(generate_star_points(cx, cy, ro.abs().max(6), ri.abs().max(3), tips));
                }
                "line" | "curve" | "polyline" => {
                    if let Some(p) = sh.get("points") {
                        let pts = parse_points_array(p);
                        if pts.len() >= 2 {
                            strokes.push(pts);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if strokes.is_empty() {
        return Err(anyhow!(
            "draw_strokes requires 'strokes' ([[[x,y],...]]) or 'shapes' ([{{\"type\":\"circle|arc|rect|polygon|star\",...}}])"
        ));
    }
    // Unbounded stroke/point counts are unbounded paced mouse work
    // (100k shapes = hours of drawing). Refuse the whole step so the
    // planner splits it; never draw a truncated half and call it done.
    const MAX_STROKES: usize = 512;
    const MAX_POINTS: usize = 20_000;
    let points: usize = strokes.iter().map(Vec::len).sum();
    anyhow::ensure!(
        strokes.len() <= MAX_STROKES && points <= MAX_POINTS,
        "draw_strokes has {} strokes / {points} points (max {MAX_STROKES} strokes, {MAX_POINTS} points); split it into multiple draw_strokes steps. Nothing was drawn.",
        strokes.len()
    );
    Ok(strokes)
}

/// Computes a clean, chrome-free content/canvas crop region for Paint, Blender 3D Viewport,
/// or browser web canvases (Excalidraw/Figma/whiteboards) without hardcoding screen sizes.
fn smart_content_crop_scope(snap: Option<&UiSnapshot>) -> Option<ScreenshotScope> {
    let snap = snap?;
    let r = snap.window.rect;
    let w = r.width();
    let h = r.height();
    if w < 120 || h < 120 {
        return None;
    }
    let proc = snap.window.process_name.to_ascii_lowercase();
    let title = snap.window.title.to_ascii_lowercase();

    // MS Paint: crop tightly to the painted (or blank) canvas (strips dark backdrop, ribbon & status bar!)
    if proc.contains("mspaint") {
        if let Ok(shot) = capture_screenshot_bound(
            ScreenResolution::P360,
            ScreenshotScope::Window,
            &[],
            Some(snap.window.hwnd),
        ) {
            if let Some([l, t, right, b]) = shot.painted_canvas() {
                let cw = (right - l).max(80);
                let ch = (b - t).max(80);
                return Some(ScreenshotScope::Region {
                    left: l,
                    top: t,
                    width: cw,
                    height: ch,
                });
            }
        }
        return Some(ScreenshotScope::Region {
            left: r.left + (w * 19) / 100,
            top: r.top + (h * 25) / 100,
            width: (w * 62) / 100,
            height: (h * 68) / 100,
        });
    }

    // Blender: crop cleanly to the 3D Viewport (excludes Outliner, Properties & Timeline!)
    if proc.contains("blender") {
        return Some(ScreenshotScope::Region {
            left: r.left + (w * 4) / 100,
            top: r.top + (h * 11) / 100,
            width: (w * 74) / 100,
            height: (h * 75) / 100,
        });
    }

    // Browser web canvas (Excalidraw, Figma, etc.): crop to `doc` element, trimming top toolbar
    if let Some(doc) = snap.nodes.iter().find(|n| n.role == "doc" && n.rect.width() > 200) {
        let top_trim = if title.contains("excalidraw") {
            (doc.rect.height() * 11) / 100
        } else {
            0
        };
        let bottom_trim = if title.contains("excalidraw") {
            (doc.rect.height() * 8) / 100
        } else {
            0
        };
        let cw = doc.rect.width().max(80);
        let ch = (doc.rect.height() - top_trim - bottom_trim).max(80);
        return Some(ScreenshotScope::Region {
            left: doc.rect.left,
            top: doc.rect.top + top_trim,
            width: cw,
            height: ch,
        });
    }

    None
}

fn parse_region_scope(args: &Value, last_snap: Option<&UiSnapshot>) -> Option<ScreenshotScope> {
    if let Some(arr) = args.get("region").and_then(|v| v.as_array()) {
        if arr.len() >= 4 {
            let x = arr[0].as_i64()? as i32;
            let y = arr[1].as_i64()? as i32;
            let w = arr[2].as_i64()? as i32;
            let h = arr[3].as_i64()? as i32;
            if w > 4 && h > 4 {
                return Some(ScreenshotScope::Region {
                    left: x,
                    top: y,
                    width: w,
                    height: h,
                });
            }
        }
    }
    if let (Some(x), Some(y), Some(w), Some(h)) = (
        args.get("x").and_then(|v| v.as_i64()),
        args.get("y").and_then(|v| v.as_i64()),
        args.get("width").or_else(|| args.get("w")).and_then(|v| v.as_i64()),
        args.get("height").or_else(|| args.get("h")).and_then(|v| v.as_i64()),
    ) {
        if w > 4 && h > 4 {
            return Some(ScreenshotScope::Region {
                left: x as i32,
                top: y as i32,
                width: w as i32,
                height: h as i32,
            });
        }
    }
    let id = args.get("id").and_then(|v| v.as_str());
    let name = args.get("name").and_then(|v| v.as_str());
    if id.is_some() || name.is_some() {
        if let Some(node) = last_snap.and_then(|s| s.find_node(id, name)) {
            let pad = 16;
            let w = (node.rect.width() + pad * 2).max(24);
            let h = (node.rect.height() + pad * 2).max(24);
            return Some(ScreenshotScope::Region {
                left: node.rect.left - pad,
                top: node.rect.top - pad,
                width: w,
                height: h,
            });
        }
    }
    None
}

fn extract_annotation_uia_keyword(label: &str) -> Option<String> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip trailing parenthetical counts like "Releases (6)" -> "Releases"
    let base = trimmed.split('(').next().unwrap_or(trimmed).trim();
    let base = base
        .strip_suffix(" section")
        .or_else(|| base.strip_suffix(" button"))
        .or_else(|| base.strip_suffix(" card"))
        .or_else(|| base.strip_suffix(" area"))
        .or_else(|| base.strip_suffix(" link"))
        .unwrap_or(base)
        .trim();
    let wc = base.split_whitespace().count();
    if base.len() >= 3 && wc >= 1 && wc <= 3 {
        Some(base.to_string())
    } else {
        None
    }
}

fn parse_single_annotation(
    obj: &Value,
    last_snap: Option<&UiSnapshot>,
    default_color: Option<&str>,
    default_label: Option<&str>,
    shot_tr: Option<ShotTransform>,
) -> Option<Vec<AnnotationItem>> {
    let color = obj
        .get("color")
        .and_then(|v| v.as_str())
        .or(default_color)
        .map(|s| s.to_string());
    let label = obj
        .get("label")
        .or_else(|| obj.get("text"))
        .and_then(|v| v.as_str())
        .or(default_label)
        .map(|s| s.to_string());
    let kind = obj
        .get("type")
        .or_else(|| obj.get("shape"))
        .and_then(|v| v.as_str())
        .unwrap_or("box")
        .to_ascii_lowercase();

    // Auto-resolve UIA element id / name into exact screen bounding box + optional pointer arrow!
    let id = obj.get("id").and_then(|v| v.as_str());
    let name = obj.get("name").and_then(|v| v.as_str());
    if id.is_some() || name.is_some() {
        if let Some(node) = last_snap.and_then(|s| s.find_node(id, name)) {
            let pad = 6;
            let x = node.rect.left - pad;
            let y = node.rect.top - pad;
            let w = (node.rect.width() + pad * 2).max(24);
            let h = (node.rect.height() + pad * 2).max(20);
            let lbl = label.or_else(|| {
                (!node.name.is_empty()).then(|| node.name.clone())
            });
            let mut out = Vec::new();
            if kind == "circle" || kind == "oval" {
                out.push(AnnotationItem::Circle {
                    cx: x + w / 2,
                    cy: y + h / 2,
                    rx: (w / 2).max(16),
                    ry: Some((h / 2).max(14)),
                    color: color.clone(),
                    label: lbl,
                });
            } else {
                out.push(AnnotationItem::Box {
                    x,
                    y,
                    width: w,
                    height: h,
                    color: color.clone(),
                    label: lbl,
                    fill_alpha: None,
                });
            }
            if obj.get("arrow").and_then(|v| v.as_bool()).unwrap_or(false) {
                out.push(AnnotationItem::Arrow {
                    from_x: x - 68,
                    from_y: y - 34,
                    to_x: x - 4,
                    to_y: y + h / 2,
                    color,
                    label: None,
                });
            }
            return Some(out);
        }
    }

    match kind.as_str() {
        "arrow" => Some(vec![AnnotationItem::Arrow {
            from_x: obj.get("from_x").or_else(|| obj.get("x1"))?.as_i64()? as i32,
            from_y: obj.get("from_y").or_else(|| obj.get("y1"))?.as_i64()? as i32,
            to_x: obj.get("to_x").or_else(|| obj.get("x2"))?.as_i64()? as i32,
            to_y: obj.get("to_y").or_else(|| obj.get("y2"))?.as_i64()? as i32,
            color,
            label,
        }]),
        "circle" | "oval" | "ellipse" => Some(vec![AnnotationItem::Circle {
            cx: obj.get("cx").or_else(|| obj.get("x"))?.as_i64()? as i32,
            cy: obj.get("cy").or_else(|| obj.get("y"))?.as_i64()? as i32,
            rx: obj.get("rx").or_else(|| obj.get("r")).or_else(|| obj.get("radius"))?.as_i64()? as i32,
            ry: obj.get("ry").and_then(|v| v.as_i64()).map(|v| v as i32),
            color,
            label,
        }]),
        "line" | "polyline" | "stroke" | "freehand" => {
            let pts = obj.get("points").map(parse_points_array).unwrap_or_default();
            if pts.len() < 2 {
                return None;
            }
            Some(vec![AnnotationItem::Line {
                points: pts,
                color,
                width: obj.get("width").and_then(|v| v.as_f64()).map(|v| v as f32),
            }])
        }
        "label" | "text" | "callout" => Some(vec![AnnotationItem::Label {
            x: obj.get("x")?.as_i64()? as i32,
            y: obj.get("y")?.as_i64()? as i32,
            text: label?,
            color,
        }]),
        _ => {
            // 1. Exact zero-math image-pixel rectangle `img_rect: [ix1, iy1, ix2, iy2]` or `ix, iy`!
            if let Some(tr) = shot_tr {
                if let Some(ir) = obj
                    .get("img_rect")
                    .or_else(|| obj.get("image_rect"))
                    .and_then(|v| v.as_array())
                    .filter(|a| a.len() == 4)
                {
                    let (x, y, w, h) = tr.to_screen_rect(
                        ir[0].as_f64()?,
                        ir[1].as_f64()?,
                        ir[2].as_f64()?,
                        ir[3].as_f64()?,
                    );
                    return Some(vec![AnnotationItem::Box {
                        x,
                        y,
                        width: w,
                        height: h,
                        color,
                        label,
                        fill_alpha: obj.get("fill_alpha").and_then(|v| v.as_u64()).map(|v| v as u8),
                    }]);
                }
                if let (Some(ix), Some(iy)) = (
                    obj.get("ix").and_then(|v| v.as_f64()),
                    obj.get("iy").and_then(|v| v.as_f64()),
                ) {
                    let (x, y, w, h) = match (
                        obj.get("iw").or_else(|| obj.get("width")).or_else(|| obj.get("w")).and_then(|v| v.as_f64()),
                        obj.get("ih").or_else(|| obj.get("height")).or_else(|| obj.get("h")).and_then(|v| v.as_f64()),
                    ) {
                        (Some(iw), Some(ih)) => tr.to_screen_rect(ix, iy, ix + iw, iy + ih),
                        _ => {
                            let (sx, sy) = tr.to_screen_point(ix, iy);
                            (sx - 60, sy - 24, 120, 48)
                        }
                    };
                    return Some(vec![AnnotationItem::Box {
                        x,
                        y,
                        width: w,
                        height: h,
                        color,
                        label,
                        fill_alpha: obj.get("fill_alpha").and_then(|v| v.as_u64()).map(|v| v as u8),
                    }]);
                }
            }
            // 2. Screen-space `[x1, y1, x2, y2]` under `rect` / `bbox` / `bounds` (common on Gemini models!)
            if let Some(rect_arr) = obj
                .get("rect")
                .or_else(|| obj.get("bbox"))
                .or_else(|| obj.get("bounds"))
                .and_then(|v| v.as_array())
                .filter(|a| a.len() == 4)
            {
                let x1 = rect_arr[0].as_i64()? as i32;
                let y1 = rect_arr[1].as_i64()? as i32;
                let x2 = rect_arr[2].as_i64()? as i32;
                let y2 = rect_arr[3].as_i64()? as i32;
                return Some(vec![AnnotationItem::Box {
                    x: x1.min(x2),
                    y: y1.min(y2),
                    width: (x2 - x1).abs().max(12),
                    height: (y2 - y1).abs().max(12),
                    color,
                    label,
                    fill_alpha: obj.get("fill_alpha").and_then(|v| v.as_u64()).map(|v| v as u8),
                }]);
            }
            let x = obj.get("x")?.as_i64()? as i32;
            let y = obj.get("y")?.as_i64()? as i32;
            let (bx, by, w, h) = match (
                obj.get("width").or_else(|| obj.get("w")).and_then(|v| v.as_i64()),
                obj.get("height").or_else(|| obj.get("h")).and_then(|v| v.as_i64()),
            ) {
                (Some(w), Some(h)) => (x, y, (w as i32).max(12), (h as i32).max(12)),
                _ => {
                    // Graceful point-highlight default when model passes `{x, y, label}` without w/h
                    let dw = 110;
                    let dh = 42;
                    (x - dw / 2, y - dh / 2, dw, dh)
                }
            };
            Some(vec![AnnotationItem::Box {
                x: bx,
                y: by,
                width: w,
                height: h,
                color,
                label,
                fill_alpha: obj.get("fill_alpha").and_then(|v| v.as_u64()).map(|v| v as u8),
            }])
        }
    }
}

fn parse_annotation_args(
    args: &Value,
    last_snap: Option<&UiSnapshot>,
    shot_tr: Option<ShotTransform>,
) -> Result<Vec<AnnotationItem>> {
    let mut out = Vec::new();
    let explicit_coords_used = args.get("id").is_none() && args.get("name").is_none();
    let top_color = args.get("color").and_then(|v| v.as_str());
    let top_label = args
        .get("label")
        .or_else(|| args.get("text"))
        .and_then(|v| v.as_str());
    if let Some(items) = args.get("items").and_then(|v| v.as_array()) {
        anyhow::ensure!(
            items.len() <= 128,
            "annotate_screen has {} items (max 128); split it into multiple calls. Nothing was drawn.",
            items.len()
        );
        for item in items {
            if let Some(parsed) = parse_single_annotation(item, last_snap, top_color, top_label, shot_tr) {
                out.extend(parsed);
            }
        }
    } else if let Some(parsed) = parse_single_annotation(args, last_snap, None, None, shot_tr) {
        out.extend(parsed);
    }
    if out.is_empty() {
        return Err(anyhow!(
            "annotate_screen requires 'id'/'name' (UIA target), explicit box/circle/arrow/line/label args, or 'items' array"
        ));
    }
    // Catch unconverted 480p/360p screenshot pixel coords on multi-monitor setups (e.g. y=55 when
    // active window is on an upper monitor at y=-2171..-61) so highlights ALWAYS land on the target!
    if explicit_coords_used {
        if let Some(win) = last_snap.map(|s| s.window.rect).filter(|r| !r.is_empty()) {
            let margin = 140;
            for item in &out {
                let pt = match item {
                    AnnotationItem::Box { x, y, width, height, .. } => (*x + *width / 2, *y + *height / 2),
                    AnnotationItem::Circle { cx, cy, .. } => (*cx, *cy),
                    AnnotationItem::Label { x, y, .. } => (*x, *y),
                    AnnotationItem::Arrow { to_x, to_y, .. } => (*to_x, *to_y),
                    AnnotationItem::Line { points, .. } => points.first().copied().unwrap_or((win.left, win.top)),
                };
                let dropped_y_sign = win.bottom < 0 && pt.1 > 0;
                let dropped_x_sign = win.right < 0 && pt.0 > 0;
                if dropped_y_sign
                    || dropped_x_sign
                    || pt.0 < win.left - margin
                    || pt.0 > win.right + margin
                    || pt.1 < win.top - margin
                    || pt.1 > win.bottom + margin
                {
                    return Err(anyhow!(
                        "annotate_screen coord ({},{}) is outside active window [{},{}..{},{}] — convert screenshot (ix,iy) pixels to real screen coords using the screenshot formula (or pass UIA id/name)!",
                        pt.0, pt.1, win.left, win.top, win.right, win.bottom
                    ));
                }
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct DomWatchSpec {
    wait_for_button: Option<String>,
    wait_for: Option<String>,
    wait_gone: Option<String>,
    watch_id: Option<String>,
    watch_name: Option<String>,
    watch_text: Option<String>,
    current_value: Option<String>,
}

impl DomWatchSpec {
    fn describe(&self) -> String {
        if let Some(ref s) = self.wait_for_button {
            return format!("enabled button '{s}'");
        }
        if let Some(ref s) = self.wait_for {
            return format!("appear '{s}'");
        }
        if let Some(ref s) = self.wait_gone {
            return format!("disappear '{s}'");
        }
        if let Some(ref s) = self.watch_text {
            return format!("change/new reply after '{s}'");
        }
        let target = self
            .watch_name
            .as_deref()
            .or(self.watch_id.as_deref())
            .unwrap_or("element");
        if let Some(ref cur) = self.current_value {
            format!("'{target}' change from '{cur}'")
        } else {
            format!("'{target}' change")
        }
    }
}

fn text_matches_needle(haystack: &str, needle: &str) -> bool {
    let n = needle.trim().to_ascii_lowercase();
    if n.is_empty() {
        return false;
    }
    let h = haystack.to_ascii_lowercase();
    // For short single alphanumeric words (e.g. "RARE", "PLAY", "DONE"), require word boundaries
    // so "RARE" matches "RARE · 60" but NEVER falsely matches "rarer"!
    let single_short_word = n.len() <= 7 && n.chars().all(|c| c.is_ascii_alphanumeric());
    if single_short_word {
        let bytes = h.as_bytes();
        let nb = n.as_bytes();
        let mut start = 0usize;
        while let Some(pos) = h[start..].find(&n) {
            let abs = start + pos;
            let end = abs + nb.len();
            let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
            let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
            if left_ok && right_ok {
                return true;
            }
            start = abs + 1;
        }
        return false;
    }
    h.contains(&n)
}

/// For `wait_for` (appear), skip matching the typed `value` of a focused `edit` input so
/// `type_text("Siam") -> wait(wait_for="Siam")` waits for real search results rather than
/// immediately matching the search input box itself! Still matches `edit.name` (e.g. "Your answer").
fn node_matches_wait_for(node: &UiNode, spec_pattern: &str) -> Option<String> {
    let ignore_value = node.role == "edit" && node.has_focus;
    for part in spec_pattern.split('|').map(str::trim).filter(|s| !s.is_empty()) {
        if text_matches_needle(&node.name, part)
            || (!ignore_value
                && node
                    .value
                    .as_deref()
                    .is_some_and(|v| text_matches_needle(v, part)))
            || text_matches_needle(&node.automation_id, part)
        {
            return Some(part.to_string());
        }
    }
    None
}

fn node_matches_any_needle(node: &UiNode, spec_pattern: &str) -> Option<String> {
    for part in spec_pattern.split('|').map(str::trim).filter(|s| !s.is_empty()) {
        if text_matches_needle(&node.name, part)
            || node
                .value
                .as_deref()
                .is_some_and(|v| text_matches_needle(v, part))
            || text_matches_needle(&node.automation_id, part)
        {
            return Some(part.to_string());
        }
    }
    None
}

fn node_matches_substring(node: &UiNode, needle_low: &str) -> bool {
    node_matches_any_needle(node, needle_low).is_some()
}

fn node_state_signature(node: &UiNode) -> String {
    format!(
        "{}|{}|{}",
        node.name.trim(),
        node.value.as_deref().unwrap_or("").trim(),
        node.state.as_deref().unwrap_or("").trim()
    )
}

pub(crate) fn has_semantic_dom_watch(args: &Value) -> bool {
    parse_dom_watch_spec(args, None).is_some()
}

fn parse_explicit_cv_region(args: &Value) -> Option<(i32, i32, i32, i32)> {
    let arr = args.get("region").and_then(|v| v.as_array())?;
    if arr.len() < 4 {
        return None;
    }
    let x = arr[0].as_i64()? as i32;
    let y = arr[1].as_i64()? as i32;
    let w = arr[2].as_i64()? as i32;
    let h = arr[3].as_i64()? as i32;
    (w >= 24 && h >= 24).then_some((x, y, w, h))
}

fn chess_board_cv_region(snap: &UiSnapshot) -> Option<(i32, i32, i32, i32)> {
    let title = snap.window.title.to_ascii_lowercase();
    let doc_url = snap
        .nodes
        .iter()
        .find(|n| n.role == "doc")
        .and_then(|n| n.value.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !title.contains("chess.com")
        && !title.contains("lichess")
        && !doc_url.contains("chess.com")
        && !doc_url.contains("lichess.org")
    {
        return None;
    }
    snap.nodes
        .iter()
        .find(|n| {
            n.role == "img"
                && n.rect.width() >= 260
                && n.rect.height() >= 260
                && (n.rect.width() - n.rect.height()).abs() <= 24
        })
        .map(|n| (n.rect.left, n.rect.top, n.rect.width(), n.rect.height()))
}

fn parse_dom_watch_spec(args: &Value, last_snap: Option<&UiSnapshot>) -> Option<DomWatchSpec> {
    let get_str = |keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|k| {
            args.get(*k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        })
    };
    let get_str_or_pipe = |keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|k| {
            let val = args.get(*k)?;
            if let Some(s) = val.as_str() {
                let t = s.trim();
                return (!t.is_empty()).then(|| t.to_string());
            }
            if let Some(arr) = val.as_array() {
                let joined: Vec<&str> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .collect();
                return (!joined.is_empty()).then(|| joined.join("|"));
            }
            None
        })
    };
    let wait_for_button = get_str_or_pipe(&["wait_for_button"]);
    let wait_for = get_str_or_pipe(&["wait_for", "until_appears", "appear"]);
    let wait_gone = get_str_or_pipe(&["wait_gone", "until_gone", "disappear"]);
    let watch_id = get_str(&["watch_id", "id"]);
    let watch_name = get_str(&["watch_name", "name"]);
    let watch_text = get_str(&["watch_text", "last_message"]);
    let mut current_value = get_str(&["current_value", "current", "from_value"]);

    if wait_for_button.is_none() && wait_for.is_none()
        && wait_gone.is_none()
        && watch_id.is_none()
        && watch_name.is_none()
        && watch_text.is_none()
    {
        return None;
    }

    // If caller passed watch_id/watch_name without explicit current_value, snapshot its current
    // text/value/state from `last_snap` automatically!
    if current_value.is_none() && (watch_id.is_some() || watch_name.is_some()) {
        if let Some(node) = last_snap.and_then(|s| s.find_node(watch_id.as_deref(), watch_name.as_deref())) {
            current_value = Some(node_state_signature(node));
        }
    }

    Some(DomWatchSpec {
        wait_for_button,
        wait_for,
        wait_gone,
        watch_id,
        watch_name,
        watch_text,
        current_value,
    })
}

/// Match only a unique enabled action, even if the same words appear in surrounding text.
pub(crate) fn enabled_button<'a>(snap: &'a UiSnapshot, alternatives: &str) -> Option<&'a UiNode> {
    let mut candidates = snap.nodes.iter().filter(|node| {
        node.role == "btn" && node.is_enabled && !node.name.trim().is_empty()
            && alternatives.split('|').any(|n| n.trim().eq_ignore_ascii_case(node.name.trim()))
    });
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

/// Evaluates a semantic parsed-DOM watch condition against a live `UiSnapshot`.
/// Returns `Some(reason)` the exact instant the condition triggers, or `None` to keep polling.
fn eval_dom_watch_predicate(
    spec: &DomWatchSpec,
    snap: &UiSnapshot,
    baseline: Option<&UiSnapshot>,
) -> Option<String> {
    if let Some(ref names) = spec.wait_for_button {
        return enabled_button(snap, names).map(|n| format!("Enabled {} ({})", n.name, n.id));
    }
    if let Some(ref needle) = spec.wait_for {
        for part in needle.split('|').map(str::trim).filter(|s| !s.is_empty()) {
            if text_matches_needle(&snap.window.title, part) {
                return Some(format!("Window title now matches '{part}': \"{}\"", snap.window.title));
            }
        }
        for node in &snap.nodes {
            if let Some(matched) = node_matches_wait_for(node, needle) {
                return Some(format!(
                    "Element matching '{matched}' appeared: {} {} \"{}\"",
                    node.id, node.role, node.name
                ));
            }
        }
        return None;
    }

    if let Some(ref needle) = spec.wait_gone {
        let title_matches = needle
            .split('|')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .any(|part| text_matches_needle(&snap.window.title, part));
        let still_present = title_matches
            || snap
                .nodes
                .iter()
                .any(|n| node_matches_any_needle(n, needle).is_some());
        if !still_present {
            return Some(format!("Element matching '{needle}' disappeared from DOM."));
        }
        return None;
    }

    if let Some(ref anchor) = spec.watch_text {
        let low = anchor.to_ascii_lowercase();
        let tail_after = |s: &UiSnapshot| -> Option<Vec<String>> {
            let pos = s.nodes.iter().rposition(|n| node_matches_substring(n, &low))?;
            Some(
                s.nodes[(pos + 1)..]
                    .iter()
                    .filter(|n| !n.name.trim().is_empty())
                    .map(|n| format!("{}:{}", n.role, n.name.trim()))
                    .collect(),
            )
        };
        let base_tail = baseline.and_then(tail_after);
        let curr_tail = tail_after(snap);
        match (base_tail, curr_tail) {
            (Some(bt), Some(ct)) if ct != bt => {
                let newest = ct.last().cloned().unwrap_or_default();
                return Some(format!(
                    "New content appeared after '{anchor}' (latest: {newest})."
                ));
            }
            (Some(_), None) => {
                return Some(format!("Watched text '{anchor}' scrolled/changed in DOM."));
            }
            (None, _) => {
                if let Some(prev) = baseline {
                    if let Some(diff) = snap.diff_from(prev) {
                        return Some(format!("DOM changed while watching '{anchor}': {diff}"));
                    }
                }
            }
            _ => {}
        }
        return None;
    }

    // Element value/text/state change watch (`watch_id` / `watch_name` + `current_value`)
    let target_node = snap.find_node(spec.watch_id.as_deref(), spec.watch_name.as_deref());
    match (target_node, spec.current_value.as_deref()) {
        (Some(node), Some(cur)) => {
            let cur_low = cur.trim().to_ascii_lowercase();
            let sig = node_state_signature(node);
            let unchanged = sig.to_ascii_lowercase() == cur_low
                || node.name.trim().eq_ignore_ascii_case(cur.trim())
                || node
                    .value
                    .as_deref()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case(cur.trim()))
                || node
                    .state
                    .as_deref()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case(cur.trim()));
            if !unchanged {
                return Some(format!(
                    "Watched element {} ({}) changed from '{}' -> '{}'",
                    node.id, node.role, cur, sig
                ));
            }
            None
        }
        (None, Some(cur)) => Some(format!(
            "Watched element (was '{cur}') is no longer present / replaced in DOM."
        )),
        _ => None,
    }
}

/// Picks the best screen `(x, y)` coordinate to receive a hardware scroll wheel event.
/// When no explicit `id`/`name`/`(x, y)` is passed (including instant `"scroll down"` voice
/// commands), automatically detects open popups/overlays/dropdowns (e.g. YouTube's right-anchored
/// Accounts menu, year picker dropdowns, or scrollable modal lists) so the wheel scrolls the
/// active popup instead of hitting the locked background page at `window.rect.center()`.
pub(crate) fn resolve_scroll_target_point(
    snap: &UiSnapshot,
    id: Option<&str>,
    name: Option<&str>,
    explicit_xy: Option<(i32, i32)>,
) -> Result<((i32, i32), &'static str)> {
    resolve_scroll_target_detailed(snap, id, name, explicit_xy, false, None)
        .map(|(pt, kind, _)| (pt, kind))
}

/// Extended D4.3 scroll target resolver that also returns the resolved panel bounding box,
/// honors a recently verified scroll panel, and refuses to fall back to `window_center` when
/// `require_panel_target` is true (e.g. `"scroll this list"` when the popup is unresolved).
pub(crate) fn resolve_scroll_target_detailed(
    snap: &UiSnapshot,
    id: Option<&str>,
    name: Option<&str>,
    explicit_xy: Option<(i32, i32)>,
    require_panel_target: bool,
    verified_panel: Option<(buadive_uia::Rect, (i32, i32))>,
) -> Result<((i32, i32), &'static str, buadive_uia::Rect)> {
    let win = snap.window.rect;
    let rail = snap.nodes.iter().find(|n| {
        matches!(n.automation_id.as_str(), "main-menu" | "navigation-rail" | "side-menu")
            && n.role == "menu" && !n.rect.is_empty()
    }).map(|n| n.rect);
    let in_rail = |n: &UiNode| rail.is_some_and(|r| {
        let (x, y) = n.center();
        x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
    });
    let chart_doc = snap.nodes.iter().find(|n| n.role == "doc" && !n.rect.is_empty()
        && (n.value.as_deref().is_some_and(|s| s.starts_with("https://studio.youtube.com/") && s.contains("/analytics"))
            || snap.nodes.iter().any(|c| matches!(c.role.as_str(), "chart" | "graph") && !c.rect.is_empty())));
    let gutter = |doc: &UiNode| {
        let r = doc.rect;
        let right = r.right.min(win.right);
        let top = r.top.max(win.top);
        let bottom = r.bottom.min(win.bottom);
        ((right - (r.width() / 32).clamp(16, 96), top + (bottom - top) / 4), "document_gutter", r)
    };
    if let Some(pt) = explicit_xy {
        // Recover the full live popup for explicit points rather than testing a synthetic patch.
        if let Ok((_, kind, rect)) = resolve_scroll_target_detailed(snap, None, None, None, true, None) {
            if pt.0 >= rect.left && pt.0 < rect.right && pt.1 >= rect.top && pt.1 < rect.bottom {
                return Ok((pt, kind, rect));
            }
        }
        if require_panel_target {
            return Err(anyhow!("panel_unresolved: previous panel no longer contains the target"));
        }
        if let Some(doc) = chart_doc {
            let (x,y) = doc.center();
            if (i64::from(pt.0) - i64::from(x)).abs() < 24 && (i64::from(pt.1) - i64::from(y)).abs() < 24 {
                return Ok(gutter(doc));
            }
        }
        let r = buadive_uia::Rect {
            left: pt.0 - 160,
            top: pt.1 - 160,
            right: pt.0 + 160,
            bottom: pt.1 + 160,
        };
        return Ok((pt, "coords", r));
    }
    if id.is_some() || name.is_some() {
        let node = snap
            .find_node(id, name)
            .ok_or_else(|| anyhow!("Scroll target missing"))?;
        if node.role == "doc" && chart_doc.is_some() && !require_panel_target {
            return Ok(gutter(node));
        }
        if require_panel_target && (node.role == "doc" || in_rail(node)) {
            return Err(anyhow!("panel_unresolved: expected a popup or scroller"));
        }
        return Ok((node.center(), "element", node.rect));
    }

    let win_w = win.width().max(1);
    let win_h = win.height().max(1);

    // 0. Recently verified panel for contextual follow-ups ("more down") when still inside window!
    if let Some((vrect, vpt)) = verified_panel {
        if !vrect.is_empty()
            && vpt.0 >= win.left
            && vpt.0 <= win.right
            && vpt.1 >= win.top
            && vpt.1 <= win.bottom
        {
            return Ok((vpt, "verified_panel", vrect));
        }
    }

    // 1. Explicit floating overlay/popup menu or dialog (e.g. dropdown list, Accounts popover)
    let overlay_nodes: Vec<&buadive_uia::UiNode> = snap
        .nodes
        .iter()
        .filter(|n| {
            matches!(
                n.layer,
                Some(buadive_uia::UiLayer::Menu | buadive_uia::UiLayer::Dialog | buadive_uia::UiLayer::Sheet)
            ) && !in_rail(n) && !n.rect.is_empty()
                && n.rect.width() < (win_w * 85) / 100
        })
        .collect();
    if let Some(container) = overlay_nodes
        .iter()
        .filter(|n| n.rect.height() >= 80 && n.rect.width() >= 90)
        .max_by_key(|n| {
            (
                n.has_focus as i32,
                n.actions.contains(&buadive_uia::UiAction::Scroll) as i32,
                n.rect.width() * n.rect.height(),
            )
        })
    {
        return Ok((container.center(), "overlay", container.rect));
    }
    if overlay_nodes.len() >= 3 {
        let l = overlay_nodes.iter().map(|n| n.rect.left).min().unwrap_or(win.left);
        let t = overlay_nodes.iter().map(|n| n.rect.top).min().unwrap_or(win.top);
        let r = overlay_nodes.iter().map(|n| n.rect.right).max().unwrap_or(win.right);
        let b = overlay_nodes.iter().map(|n| n.rect.bottom).max().unwrap_or(win.bottom);
        if (b - t) >= 80 && (r - l) < (win_w * 75) / 100 {
            let rect = buadive_uia::Rect { left: l, top: t, right: r, bottom: b };
            return Ok((rect.center(), "overlay_menu", rect));
        }
    }

    if let Some(doc) = chart_doc.filter(|_| !require_panel_target && !snap.nodes.iter().any(|n|
        n.has_focus && matches!(n.role.as_str(), "list" | "menu" | "item" | "combo") && !in_rail(n))) {
        return Ok(gutter(doc));
    }

    // 2. Narrow scrollable sub-container (dropdown list, Accounts scroller, modal pane)
    let focused_pt = snap
        .nodes
        .iter()
        .find(|n| n.has_focus && !n.rect.is_empty())
        .map(|n| n.center());
    let mut scroll_containers: Vec<(&buadive_uia::UiNode, i32)> = snap
        .nodes
        .iter()
        .filter(|n| {
            n.actions.contains(&buadive_uia::UiAction::Scroll)
                && !n.rect.is_empty()
                && n.rect.width() >= 100
                && n.rect.height() >= 100
                && !in_rail(n)
                && n.rect.width() < (win_w * 78) / 100
        })
        .map(|n| {
            let contains_focus = focused_pt.is_some_and(|(fx, fy)| {
                fx >= n.rect.left && fx <= n.rect.right && fy >= n.rect.top && fy <= n.rect.bottom
            });
            let is_popup_role = matches!(n.role.as_str(), "list" | "menu" | "combo");
            let score = (contains_focus as i32) * 1000
                + (is_popup_role as i32) * 200
                + (n.rect.height() * 100 / win_h);
            (n, score)
        })
        .collect();
    scroll_containers.sort_by_key(|(_, sc)| std::cmp::Reverse(*sc));
    if let Some((best, _)) = scroll_containers.first() {
        return Ok((best.center(), "scrollable_panel", best.rect));
    }

    // 2b. Focused floating popup/group/dialog container (e.g. YouTube's "Accounts" switcher
    //     exposed as `group "Back Accounts ..." *FOCUS*` whose items are mostly `text` nodes
    //     rather than >=4 `menu`/`link` rows — MUST beat unfocused sidebars like YouTube's Guide!).
    let top_chrome_cutoff = win.top + 92;
    let max_popup_w = ((win_w * 35) / 100).clamp(460, 720);
    if let Some(foc_popup) = snap
        .nodes
        .iter()
        .filter(|n| {
            n.has_focus
                && !n.rect.is_empty()
                && !in_rail(n)
                && matches!(n.role.as_str(), "group" | "dialog" | "menu" | "list" | "pane")
                && n.rect.top >= top_chrome_cutoff
                && n.rect.width() >= 180
                && n.rect.width() <= max_popup_w + 120
                && n.rect.height() >= 180
        })
        .min_by_key(|n| (n.rect.width() as i64) * (n.rect.height() as i64))
    {
        return Ok((foc_popup.center(), "focused_popup", foc_popup.rect));
    }

    // 3. Narrow floating vertical popup column (e.g. YouTube's "Accounts" channel switcher where
    //    Chromium exposes stacked `menu`/`item`/`link`/`btn` rows without advertising `UiLayer::Menu`
    //    or `ScrollPattern`).
    //    D4.3 CRITICAL: Keep `has_focus` STRICTLY above `menu_role` and `count` so a focused popup
    //    ALWAYS beats a denser inset sidebar regardless of left/right monitor layout!
    let popup_rows: Vec<&buadive_uia::UiNode> = snap
        .nodes
        .iter()
        .filter(|n| {
            matches!(n.role.as_str(), "menu" | "item" | "link" | "btn")
                && !n.rect.is_empty()
                && !in_rail(n)
                && n.rect.top >= top_chrome_cutoff
                && n.rect.width() >= 90
                && n.rect.width() <= max_popup_w
                && n.rect.height() >= 20
                && n.rect.height() <= 140
        })
        .collect();
    // (has_focus, has_menu_role, count, l, t, r, b)
    let mut best_cluster: Option<(bool, bool, usize, i32, i32, i32, i32)> = None;
    for anchor in &popup_rows {
        let mut count = 0usize;
        let mut l = anchor.rect.left;
        let mut r = anchor.rect.right;
        let mut t = anchor.rect.top;
        let mut b = anchor.rect.bottom;
        let mut has_focus = anchor.has_focus;
        let mut has_menu_role = anchor.role == "menu";
        for other in &popup_rows {
            if (other.rect.left - anchor.rect.left).abs() <= 48
                && (other.rect.right - anchor.rect.right).abs() <= 64
            {
                count += 1;
                l = l.min(other.rect.left);
                r = r.max(other.rect.right);
                t = t.min(other.rect.top);
                b = b.max(other.rect.bottom);
                has_focus |= other.has_focus;
                has_menu_role |= other.role == "menu";
            }
        }
        let span_h = b - t;
        let span_w = r - l;
        // Exclude unfocused flush-left navigation sidebars; focused columns are ALWAYS eligible
        // even when mirrored onto the left side of the window!
        let is_unfocused_left_edge = l <= win.left + 32 && !has_focus && !has_menu_role;
        if count >= 4 && span_h >= 160 && span_w <= max_popup_w + 40 && !is_unfocused_left_edge {
            let key = (has_focus, has_menu_role, count);
            let take = match best_cluster {
                None => true,
                Some((bf, bm, bc, ..)) => key > (bf, bm, bc),
            };
            if take {
                best_cluster = Some((has_focus, has_menu_role, count, l, t, r, b));
            }
        }
    }
    if let Some((_, _, _, l, t, r, b)) = best_cluster {
        let rect = buadive_uia::Rect { left: l, top: t, right: r, bottom: b };
        return Ok((rect.center(), "popup_column", rect));
    }

    // 4. Focused control inside a dropdown/list below the top bar
    if let Some(foc) = snap.nodes.iter().find(|n| {
        n.has_focus
            && !n.rect.is_empty()
            && !in_rail(n)
            && n.rect.top > top_chrome_cutoff
            && matches!(n.role.as_str(), "menu" | "list" | "item" | "combo")
    }) {
        return Ok((foc.center(), "focused_list", foc.rect));
    }

    if require_panel_target {
        return Err(anyhow!(
            "panel_unresolved: active list or popup could not be resolved; refusing to scroll window center"
        ));
    }

    Ok((win.center(), "window_center", win))
}

#[cfg(test)]
mod tests {
    #[test]
    fn step_fence_trips_on_correction_and_hold_not_on_stale_pause() {
        // A correction/hold spoken mid-step must stop the step before
        // its next input stage (typing, Enter, held modifiers), not
        // only a full cancel. The fence is transition-based: a pause
        // that already predates the step must not abort every later
        // step of the run.
        let hub = SteeringHub::new();
        let fence = super::StepFence::capture(Some(&hub));
        assert!(fence.trip_reason(Some(&hub)).is_none());
        hub.set_paused(true); // voice Hold opening: "nahi, ruko"
        assert!(fence.trip_reason(Some(&hub)).is_some(), "hold mid-step trips");
        let fence = super::StepFence::capture(Some(&hub));
        assert!(fence.trip_reason(Some(&hub)).is_none(), "stale pause does not trip");
        hub.bump_intent_generation(); // harness correction/route fence
        assert!(fence.trip_reason(Some(&hub)).is_some(), "correction mid-step trips");
        let fence = super::StepFence::capture(Some(&hub));
        hub.request_cancel();
        assert!(fence.trip_reason(Some(&hub)).is_some(), "cancel still trips");
        assert!(super::StepFence::capture(None).trip_reason(None).is_none());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn inspect_reports_missing_accessibility_permission() {
        if buadive_uia::ax::trusted() { return; }
        let uia = buadive_uia::UiaEngine::start().unwrap();
        let executor = super::ToolExecutor::new(uia, None, buadive_cursor::AppCatalog::new_indexed());
        let result = executor.execute("inspect", &serde_json::json!({}), None, &Default::default()).await;
        assert!(result.err().unwrap().to_string().contains("Accessibility permission is off"));
    }

    #[test]
    fn actuator_fork_isolates_observation_state_per_task() {
        // Parallel segment tasks must not share the screenshot
        // transform or badge store: one task's observation would
        // re-point the other's next image-pixel/badge click.
        let Ok(uia) = buadive_uia::UiaEngine::start() else { return };
        let base = super::ToolExecutor::new(uia, None, buadive_cursor::AppCatalog::new_indexed());
        let supervisor = buadive_core::supervisor::Supervisor::new();
        let fork = |id: u64| {
            base.clone().with_actuator(
                supervisor.actuator(),
                buadive_core::supervisor::TaskId(id),
                buadive_core::supervisor::CancelFlag::new(),
            )
        };
        let (a, b) = (fork(1), fork(2));
        assert!(!std::sync::Arc::ptr_eq(&a.last_shot, &b.last_shot));
        assert!(!std::sync::Arc::ptr_eq(&a.numbers, &b.numbers));
        assert!(!std::sync::Arc::ptr_eq(&a.last_shot, &base.last_shot));
        assert!(!std::sync::Arc::ptr_eq(&a.numbers, &base.numbers));
    }

    #[test]
    fn adversarial_model_sizes_are_capped_or_refused_whole() {
        // Read sizes clamp instead of pulling a whole file/clipboard
        // into the prompt.
        let args = serde_json::json!({"max_chars": 1_000_000_000u64, "limit": 99999});
        assert_eq!(capped_arg(&args, "max_chars", 1500, 20_000), 20_000);
        assert_eq!(capped_arg(&args, "limit", 5, 20), 20);
        assert_eq!(capped_arg(&serde_json::json!({}), "max_chars", 1500, 20_000), 1500);
        // Oversized typed/pasted text is refused whole, never truncated.
        assert!(ensure_text_within_cap("type_text", &"x".repeat(MAX_TYPED_CHARS)).is_ok());
        assert!(ensure_text_within_cap("type_text", &"x".repeat(MAX_TYPED_CHARS + 1)).is_err());
        // 10k shapes refuse whole instead of drawing for hours.
        let shapes: Vec<_> = (0..10_000)
            .map(|i| serde_json::json!({"type": "circle", "cx": i, "cy": 0, "r": 10}))
            .collect();
        let err = parse_draw_strokes_args(&serde_json::json!({"shapes": shapes}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Nothing was drawn"), "{err}");
        // A normal drawing still parses.
        assert!(parse_draw_strokes_args(&serde_json::json!({
            "strokes": [[[0, 0], [10, 10]]]
        }))
        .is_ok());
    }

    #[test]
    fn app_control_reaches_the_app_and_reports_when_it_cannot() {
        let hub = SteeringHub::new();
        let hide = serde_json::json!({"action": "hide_notch"});
        assert!(app_control(&hide, Some(&hub)).is_err(), "nothing is listening");
        let mut app = hub.subscribe_app_commands();
        assert_eq!(app_control(&hide, Some(&hub)).unwrap(), "Hid the notch.");
        assert_eq!(app.try_recv().unwrap(), AppCommand::HideNotch);
        assert!(app_control(&serde_json::json!({"action": "start_listening"}), Some(&hub)).is_err());
        assert!(app_control(&hide, None).is_err());
    }

    #[test]
    fn action_captions_do_not_echo_typed_text_clipboard_or_url_secrets() {
        use super::action_caption;
        let args = serde_json::json!({
            "url": "https://user:secret@www.example.com/private?token=key",
            "text": "secret", "paste": true, "direction": "down"
        });
        assert_eq!(action_caption("open_url", &args), "Opening example.com");
        assert_eq!(action_caption("type_text", &args), "Typing");
        assert_eq!(action_caption("clipboard_write", &args), "Pasting");
        assert_eq!(action_caption("scroll", &args), "Scrolling down");
        // Executor summaries reach captions, status and traces too:
        // they must not echo the payload either.
        assert!(!super::type_text_summary("hunter2secret").contains("hunter2secret"));
        let url_summary = super::open_url_summary(
            "https://user:pw@example.com/private?token=abc", false,
        );
        assert!(!url_summary.contains("pw") && !url_summary.contains("token"), "{url_summary}");
        assert!(url_summary.contains("example.com"), "{url_summary}");
    }

    #[test]
    fn capture_honesty_note_surfaces_omitted_outlines_and_warnings() {
        // The cursor counts outlines dropped by the annotate cap and
        // names partial snippet failures in `warnings`; neither may
        // be silently dropped on the way to the model.
        assert_eq!(super::capture_honesty_note(0, &[]), "");
        let note = super::capture_honesty_note(17, &["snippet PNG save failed: disk full".to_string()]);
        assert!(note.contains("17"), "{note}");
        assert!(note.contains("omitted"), "{note}");
        assert!(note.contains("disk full"), "{note}");
        // Warning text can embed a save path carrying a secret shape;
        // the note is model-bound, not a secret channel.
        let secret = super::capture_honesty_note(0, &["save failed for token=sk-live-abcdef123456".to_string()]);
        assert!(!secret.contains("sk-live-abcdef123456"), "{secret}");
    }

    #[test]
    fn action_caption_redacts_secret_shapes_in_targets() {
        use super::action_caption;
        // Control names, tab titles and app targets are free text: a
        // secret shape inside one must not reach the notch caption.
        let click = action_caption("click", &serde_json::json!({"name": "Send token=sk-live-abcdef123456"}));
        assert!(!click.contains("sk-live-abcdef123456"), "{click}");
        let app = action_caption("open_app", &serde_json::json!({"app": "myapp://auth?token=sk-live-abcdef123456"}));
        assert!(!app.contains("sk-live-abcdef123456"), "{app}");
        assert_eq!(action_caption("click", &serde_json::json!({"name": "Send"})), "Clicking Send");
    }

    use super::*;
    use buadive_uia::{Rect, WindowInfo};

    #[test]
    fn blender_and_canvas_apps_compute_viewport_hover_center() {
        let mut snap = UiSnapshot::default();
        snap.window = WindowInfo {
            hwnd: 1,
            title: "Blender 4.2".into(),
            process_name: "blender.exe".into(),
            rect: Rect { left: 0, top: 0, right: 2000, bottom: 1000 },
            is_foreground: true,
            ..Default::default()
        };
        assert_eq!(viewport_hover_point(&snap), Some((840, 460)));

        snap.window.title = "Main: Excalidraw Whiteboard".into();
        snap.window.process_name = "Dia.exe".into();
        assert_eq!(viewport_hover_point(&snap), Some((1000, 500)));

        snap.window.title = "Untitled - Notepad".into();
        snap.window.process_name = "Notepad.exe".into();
        assert_eq!(viewport_hover_point(&snap), None);
    }

    #[test]
    fn parses_blender_middle_and_modifier_viewport_drags() {
        let mut snap = UiSnapshot::default();
        snap.window = WindowInfo {
            hwnd: 1,
            title: "Blender 5.3".into(),
            process_name: "blender.exe".into(),
            rect: Rect { left: 0, top: 0, right: 2000, bottom: 1000 },
            is_foreground: true,
            ..Default::default()
        };

        // Omitting from_x/from_y in Blender with dx/dy auto-targets 3D viewport center + MMB relative orbit!
        let orbit = parse_drag_request(
            &serde_json::json!({"dx": 240, "dy": -60}),
            Some(&snap),
        )
        .unwrap();
        assert_eq!((orbit.fx, orbit.fy), (840, 460));
        assert_eq!((orbit.tx, orbit.ty), (1080, 400));
        assert_eq!(orbit.button, MouseButton::Middle);
        assert!(orbit.relative);
        assert_eq!(orbit.hold_ms, Some(36));

        // Shift + Middle pan
        let pan = parse_drag_request(
            &serde_json::json!({"button": "middle", "modifiers": "shift", "dx": -150, "dy": 80}),
            Some(&snap),
        )
        .unwrap();
        assert_eq!(pan.button, MouseButton::Middle);
        assert_eq!(pan.modifiers.as_deref(), Some("shift"));
        assert!(pan.relative);

        // Explicit Left drag on Blender's XYZ Navigation Gizmo keeps exact coords with 36ms hold!
        let gizmo = parse_drag_request(
            &serde_json::json!({"from_x": 1480, "from_y": 170, "to_x": 1360, "to_y": 210}),
            Some(&snap),
        )
        .unwrap();
        assert_eq!(gizmo.button, MouseButton::Left);
        assert!(!gizmo.relative);
        assert_eq!(gizmo.hold_ms, Some(36));
        assert_eq!(gizmo.step_ms, Some(8));
    }

    #[test]
    fn drag_press_point_guards_match_click() {
        // Sign-dropped source on a negative-coordinate monitor.
        let win = Rect { left: -1920, top: -1080, right: 0, bottom: -40 };
        assert!(point_way_outside_window(win, 500, 500));
        assert!(point_way_outside_window(win, -500, 500));
        assert!(!point_way_outside_window(win, -500, -500));
        // Margin: just outside the window edge is still a press
        // on its chrome/shadow, far outside is another surface.
        let win = Rect { left: 100, top: 100, right: 900, bottom: 700 };
        assert!(!point_way_outside_window(win, 950, 400));
        assert!(point_way_outside_window(win, 1500, 400));
        // Explicit vs defaulted drag source.
        let explicit = parse_drag_request(
            &serde_json::json!({"from_x": 10, "from_y": 10, "to_x": 90, "to_y": 90}),
            None,
        ).unwrap();
        assert!(explicit.explicit_from);
        // Consent-judged trash destination: only when the
        // observed snapshot had the trash node under the point.
        let mut snap = UiSnapshot::default();
        snap.nodes.push(UiNode {
            name: "Recycle Bin".into(),
            role: "item".into(),
            rect: Rect { left: 1400, top: 700, right: 1480, bottom: 780 },
            is_enabled: true,
            ..Default::default()
        });
        assert!(drop_dest_consent_judged(Some(&snap), 1440, 740));
        assert!(!drop_dest_consent_judged(Some(&snap), 100, 100));
        assert!(!drop_dest_consent_judged(None, 1440, 740));
    }

    #[test]
    fn guards_against_targeting_own_bua_dive_window_or_app() {
        assert!(is_self_target_query("BUA Dive"));
        assert!(is_self_target_query("buadive.exe"));
        assert!(is_self_target_query("buadive"));
        assert!(!is_self_target_query("Dia"));
        assert!(!is_self_target_query("WhatsApp"));

        // Smart open_url reuse detects root app URLs vs search/creation/deep URLs
        assert_eq!(
            reusable_tab_query_for_url("https://web.whatsapp.com/", &serde_json::json!({})).as_deref(),
            Some("whatsapp")
        );
        assert_eq!(
            reusable_tab_query_for_url("https://excalidraw.com/", &serde_json::json!({})).as_deref(),
            Some("excalidraw")
        );
        assert!(reusable_tab_query_for_url(
            "https://web.whatsapp.com/",
            &serde_json::json!({"new_tab": true})
        )
        .is_none());
        assert!(reusable_tab_query_for_url(
            "https://www.youtube.com/results?search_query=lofi",
            &serde_json::json!({})
        )
        .is_none());
        assert!(reusable_tab_query_for_url("https://docs.new", &serde_json::json!({})).is_none());
    }

    #[test]
    fn independent_click_falls_back_to_touch_and_rejects_double_right_explicitly() {
        // Pointer mode off: always the real pointer, double/right included.
        assert_eq!(click_fallback(false, false, false), ClickFallback::Pointer);
        assert_eq!(click_fallback(false, true, false), ClickFallback::Pointer);
        assert_eq!(click_fallback(false, false, true), ClickFallback::Pointer);
        // Pointer-independent: double/right are explicitly unsupported...
        assert_eq!(click_fallback(true, false, true), ClickFallback::UnsupportedDouble);
        assert_eq!(click_fallback(true, true, false), ClickFallback::UnsupportedRight);
        let err = unsupported_independent_click(ClickFallback::UnsupportedDouble)
            .unwrap()
            .to_string();
        assert!(err.contains("does not support double-click"), "{err}");
        assert!(err.contains("Keep my mouse free"), "{err}");
        let err = unsupported_independent_click(ClickFallback::UnsupportedRight)
            .unwrap()
            .to_string();
        assert!(err.contains("does not support right-click"), "{err}");
        // ...while a single click falls back to touch on Windows (the
        // window_tap path) instead of erroring after a failed UIA invoke.
        #[cfg(windows)]
        assert_eq!(click_fallback(true, false, false), ClickFallback::Touch);
        assert!(unsupported_independent_click(ClickFallback::Touch).is_none());
        assert!(unsupported_independent_click(ClickFallback::Pointer).is_none());
    }

    #[test]
    fn close_x_clicks_are_rewritten_or_rejected_never_clicked() {
        let win = buadive_uia::Rect { left: 0, top: 0, right: 1600, bottom: 900 };
        let rect = |l, t, r, b| buadive_uia::Rect { left: l, top: t, right: r, bottom: b };
        // Window X at the top-right corner -> window close, browser or not.
        assert_eq!(
            close_click_guard("Close", rect(1552, 0, 1600, 32), Some(win), true, false, false),
            Some(CloseRewrite::CloseWindow)
        );
        assert_eq!(
            close_click_guard("Close", rect(1552, 0, 1600, 32), Some(win), false, false, false),
            Some(CloseRewrite::CloseWindow)
        );
        // Tab X in the strip -> rejected with the safe route.
        assert!(matches!(
            close_click_guard("Close", rect(420, 8, 436, 24), Some(win), true, false, false),
            Some(CloseRewrite::Reject(_))
        ));
        // Explicit phrasing rewrites only inside the guard's scope.
        assert_eq!(
            close_click_guard("Close tab", rect(420, 8, 436, 24), Some(win), true, false, true),
            Some(CloseRewrite::CloseTab)
        );
        assert_eq!(
            close_click_guard("Close window", rect(1552, 0, 1600, 32), Some(win), true, false, false),
            Some(CloseRewrite::CloseWindow)
        );
        // In-page Close controls never escalate, whatever they are named:
        // a small chip/banner X below the strip, an in-page "Close tab" /
        // "Close window" button, a modal X near (not at) the corner, and
        // a large button sitting in the corner are all normal clicks.
        for (name, r) in [
            ("Close", rect(180, 300, 196, 316)),
            ("Close tab", rect(700, 500, 780, 536)),
            ("Close window", rect(700, 500, 820, 536)),
            ("Close window", rect(420, 8, 520, 40)),
            ("Close", rect(1500, 60, 1532, 92)),
            ("Close", rect(1400, 0, 1600, 90)),
            ("Close tab", rect(420, 300, 436, 316)),
        ] {
            assert_eq!(close_click_guard(name, r, Some(win), true, false, false), None, "{name} {r:?}");
        }
        // An overlay/dialog X flush with the corner is the dialog's, not
        // the window's.
        assert_eq!(
            close_click_guard("Close", rect(1552, 0, 1600, 32), Some(win), true, true, false),
            None,
            "overlay corner Close"
        );
        // Page/dialog Close controls are normal clicks: layered, or a
        // full-size button, or outside a browser entirely.
        assert_eq!(
            close_click_guard("Close", rect(420, 8, 436, 24), Some(win), true, true, false),
            None,
            "overlay-layer Close"
        );
        assert_eq!(
            close_click_guard("Close", rect(700, 500, 780, 536), Some(win), true, false, false),
            None,
            "full-size page Close button"
        );
        assert_eq!(
            close_click_guard("Close", rect(420, 8, 436, 24), Some(win), false, false, false),
            None,
            "native app panel Close"
        );
        assert_eq!(
            close_click_guard("Send", rect(1552, 0, 1600, 32), Some(win), true, false, false),
            None
        );
        // No window bounds: outside the guard's scope, a normal click on
        // the exact resolved element (never an escalation).
        assert_eq!(close_click_guard("Close", rect(420, 8, 436, 24), None, true, false, false), None);

        // Label variants browsers actually use for the same X.
        for name in ["Close tab: YouTube", "Close YouTube tab", "Close tab (Ctrl+W)"] {
            assert_eq!(
                close_click_guard(name, rect(420, 8, 436, 24), Some(win), true, false, true),
                Some(CloseRewrite::CloseTab),
                "{name}"
            );
        }
        assert!(matches!(
            close_click_guard("Close (Ctrl+W)", rect(420, 8, 436, 24), Some(win), true, false, false),
            Some(CloseRewrite::Reject(_))
        ));
        // Page-content closes stay normal clicks even in the strip band.
        for name in ["Close dialog", "Close menu", "Close panel"] {
            assert_eq!(
                close_click_guard(name, rect(420, 8, 436, 24), Some(win), true, false, false),
                None,
                "{name}"
            );
        }
        // 200% display scaling: bigger X, taller tab strip, same guard.
        let win2 = rect(0, 0, 3840, 2160);
        assert_eq!(
            close_click_guard("Close", rect(3750, 0, 3840, 64), Some(win2), true, false, false),
            Some(CloseRewrite::CloseWindow)
        );
        assert_eq!(
            close_click_guard("Close tab", rect(840, 16, 872, 48), Some(win2), true, false, true),
            Some(CloseRewrite::CloseTab)
        );
        assert!(matches!(
            close_click_guard("Close", rect(840, 16, 872, 48), Some(win2), true, false, false),
            Some(CloseRewrite::Reject(_))
        ));
        // An inactive tab's X must never rewrite to ctrl+w (that closes
        // the ACTIVE tab): unproven active-tab identity rejects.
        for name in ["Close tab", "Close tab: YouTube", "Close YouTube tab"] {
            assert!(matches!(
                close_click_guard(name, rect(420, 8, 436, 24), Some(win), true, false, false),
                Some(CloseRewrite::Reject(_))
            ), "{name} unproven must reject");
        }
    }

    #[test]
    fn active_tab_proof_needs_selected_geometry_or_unique_selected_title() {
        let rect = buadive_uia::Rect { left: 420, top: 8, right: 436, bottom: 24 };
        let tab = |title: &str, selected: bool| buadive_uia::BrowserTab {
            title: title.into(),
            is_selected: selected,
            ..Default::default()
        };
        // Label names the inactive tab while another is active: no proof.
        let mut snap = UiSnapshot::default();
        snap.browser_tabs = vec![tab("Gmail", true), tab("YouTube", false)];
        assert!(!close_x_is_active_tab(Some(&snap), "Close tab: YouTube", rect));
        assert!(close_x_is_active_tab(Some(&snap), "Close tab: Gmail", rect));
        // Duplicate titles are ambiguous even when one is selected.
        snap.browser_tabs = vec![tab("YouTube", true), tab("YouTube", false)];
        assert!(!close_x_is_active_tab(Some(&snap), "Close tab: YouTube", rect));
        // Bare "Close tab" carries no title: geometry must prove it.
        snap.browser_tabs.clear();
        assert!(!close_x_is_active_tab(Some(&snap), "Close tab", rect));
        let mut node = UiNode {
            id: "e1".into(),
            role: "tab".into(),
            name: "Gmail".into(),
            automation_id: String::new(),
            value: None,
            state: Some("selected".into()),
            rect: buadive_uia::Rect { left: 300, top: 0, right: 460, bottom: 40 },
            actions: Vec::new(),
            has_focus: false,
            is_enabled: true,
            layer: None,
            help: None,
            ancestor: None,
            dialog_title: None,
            is_protected: false,
            runtime_id: Vec::new(),
        };
        snap.nodes = vec![node.clone()];
        assert!(close_x_is_active_tab(Some(&snap), "Close tab", rect));
        node.state = None;
        snap.nodes = vec![node];
        assert!(!close_x_is_active_tab(Some(&snap), "Close tab", rect));
        assert!(!close_x_is_active_tab(None, "Close tab: Gmail", rect));
    }

    #[test]
    fn stale_rescue_only_inside_the_same_window() {
        assert!(rescue_same_window(Some(42), 42));
        assert!(!rescue_same_window(Some(42), 43), "another window of the same process");
        assert!(!rescue_same_window(None, 42), "no observed window");
        assert!(!rescue_same_window(Some(0), 0));
        assert!(!rescue_same_window(Some(42), 0));
    }

    #[test]
    fn badges_unjudged_points_and_reglide_are_bounded() {
        assert!(badge_window_matches(42, 42));
        assert!(!badge_window_matches(42, 43), "badge from another window");
        assert!(badge_window_matches(0, 43));
        // Image/visual points on Send/Delete refuse unless the step
        // itself named that label (then consent already asked).
        assert!(unjudged_consequential(None, "Send"));
        assert!(unjudged_consequential(Some("button"), "Delete"));
        assert!(!unjudged_consequential(Some("Send"), "Send"));
        // A point the identity target overrides never lands, so it is
        // not refused; a point that will land on Send is, even when a
        // badge number rode along in the same step.
        assert!(!unjudged_point_refused(None, "Send", true));
        assert!(unjudged_point_refused(None, "Send", false));
        assert!(!unjudged_point_refused(Some("Send"), "Send", false));
        assert!(!unjudged_consequential(None, "OK"));
        // Re-glide only when the live centre actually moved.
        assert!(!needs_reglide(Some((100, 100)), (108, 104)));
        assert!(needs_reglide(Some((100, 100)), (200, 100)));
        assert!(needs_reglide(None, (100, 100)));
        // Out-of-range planner coordinates refuse instead of wrapping
        // onto another monitor.
        assert!(parse_drag_request(
            &serde_json::json!({"from_x": 0, "from_y": 0, "to_x": 9_999_999_999i64, "to_y": 0}),
            None
        )
        .is_err());
        let node = |l: i32, t: i32| UiNode {
            name: "Delete".into(),
            role: "btn".into(),
            rect: buadive_uia::Rect { left: l, top: t, right: l + 80, bottom: t + 32 },
            ..Default::default()
        };
        assert!(rescue_near(&node(100, 100), &node(120, 110)));
        assert!(!rescue_near(&node(100, 100), &node(100, 900)), "another row's Delete");
    }

    #[test]
    fn duplicate_names_refuse_coordinate_resolution_and_live_centre_recentres() {
        let btn = |id: &str, name: &str, x: i32| UiNode {
            id: id.into(),
            role: "btn".into(),
            name: name.into(),
            rect: buadive_uia::Rect { left: x, top: 0, right: x + 40, bottom: 24 },
            actions: vec![buadive_uia::UiAction::Invoke],
            is_enabled: true,
            ..Default::default()
        };
        // Tab X vs window X: coordinates/visual in the same step do
        // not resolve the duplicate; only an exact id does (that
        // path never reaches this refusal).
        let snap = UiSnapshot {
            nodes: vec![btn("e1", "Close", 100), btn("e2", "Close", 900), btn("e3", "Save", 500)],
            ..Default::default()
        };
        let err = duplicate_name_refusal(Some(&snap), Some("close")).expect("duplicates refuse");
        assert!(err.contains("dup 1/2") && err.contains("exact id"), "{err}");
        assert!(duplicate_name_refusal(Some(&snap), Some("Save")).is_none(), "unique name");
        assert!(duplicate_name_refusal(Some(&snap), Some("Missing")).is_none());
        assert!(duplicate_name_refusal(Some(&snap), None).is_none());
        assert!(duplicate_name_refusal(None, Some("Close")).is_none(), "unobserved");
        // Co-located twins are one click point, not a duplicate.
        let snap = UiSnapshot {
            nodes: vec![btn("e1", "Close", 900), btn("e2", "Close", 902)],
            ..Default::default()
        };
        assert!(duplicate_name_refusal(Some(&snap), Some("Close")).is_none());
        // Expected identity re-centres on the live centre, size kept.
        let moved = node_at_live_center(&btn("e3", "Save", 500), (700, 112));
        assert_eq!(moved.center(), (700, 112));
        assert_eq!((moved.rect.width(), moved.rect.height()), (40, 24));
    }

    #[test]
    fn visible_mode_prefers_hardware_click_only_where_safe() {
        // Verified clickable roles in visible mode: real click.
        for role in ["btn", "link", "tab", "menu", "chk", "rad", "item", "edit", "combo"] {
            assert!(
                prefer_hardware_click(false, false, false, role, false, false, true),
                "{role}"
            );
        }
        // Containers/text keep UIA (centre may hit a child).
        for role in ["group", "text", "doc", "pane", "custom", "slider"] {
            assert!(
                !prefer_hardware_click(false, false, false, role, false, false, true),
                "{role}"
            );
        }
        // Pointer-independent: never hardware for a plain click.
        assert!(!prefer_hardware_click(true, false, false, "btn", true, false, true));
        // Double/right always hardware (independent mode rejects them later).
        assert!(prefer_hardware_click(true, true, false, "btn", false, false, true));
        assert!(prefer_hardware_click(false, false, true, "group", false, false, true));
        // Unverified: only the legacy Chromium stub roles go hardware.
        assert!(prefer_hardware_click(false, false, false, "item", true, false, false));
        assert!(!prefer_hardware_click(false, false, false, "btn", true, false, false));
        assert!(!prefer_hardware_click(false, false, false, "item", false, false, false));
    }

    #[test]
    fn keyboard_input_requires_the_observed_foreground_window() {
        assert!(foreground_matches(42, Some(42)));
        assert!(!foreground_matches(42, Some(7)), "user switched windows");
        assert!(!foreground_matches(42, None), "no foreground window");
        assert!(foreground_matches(0, Some(7)), "no observed window: legacy path");
    }

    #[test]
    fn navigation_polling_is_40ms_check_then_sleep() {
        assert_eq!(NAV_POLL_MS, 40);
    }

    #[test]
    fn recognizes_chromium_and_electron_scroll_hosts() {
        assert!(is_chromium_or_browser("Dia.exe"));
        assert!(is_chromium_or_browser("chrome.exe"));
        assert!(is_chromium_or_browser("T3 Code.exe"));
        assert!(!is_chromium_or_browser("explorer.exe"));
    }

    #[test]
    fn parses_draw_strokes_shapes_and_uia_highlight_annotations() {
        let strokes = parse_draw_strokes_args(&serde_json::json!({
            "shapes": [
                {"type": "circle", "cx": 500, "cy": 500, "rx": 60},
                {"type": "star", "cx": 700, "cy": 400, "r_outer": 40, "tips": 5}
            ],
            "strokes": [[[100, 100], [140, 80], [180, 100]]]
        }))
        .unwrap();
        assert_eq!(strokes.len(), 3);

        let mut snap = UiSnapshot::default();
        snap.nodes.push(UiNode {
            id: "e18".into(),
            role: "item".into(),
            name: "setup.exe".into(),
            automation_id: String::new(),
            value: None,
            state: None,
            rect: Rect { left: 400, top: 320, right: 640, bottom: 348 },
            actions: vec![buadive_uia::UiAction::Invoke],
            has_focus: false,
            is_enabled: true,
            runtime_id: Vec::new(),
            ..Default::default()
        });
        let ann = parse_annotation_args(
            &serde_json::json!({"id": "e18", "color": "green", "label": "setup.exe is here", "arrow": true}),
            Some(&snap),
            None,
        )
        .unwrap();
        assert_eq!(ann.len(), 2); // Box + pointer Arrow!

        let reg = parse_region_scope(&serde_json::json!({"name": "setup.exe"}), Some(&snap)).unwrap();
        assert!(matches!(reg, ScreenshotScope::Region { left: 384, top: 304, .. }));
    }

    #[test]
    fn evaluates_parsed_dom_watch_predicates_for_appear_gone_change_and_chat_reply() {
        let mk_node = |id: &str, role: &str, name: &str, val: Option<&str>| UiNode {
            id: id.into(),
            role: role.into(),
            name: name.into(),
            automation_id: String::new(),
            value: val.map(|s| s.into()),
            state: None,
            rect: Rect::default(),
            actions: vec![],
            has_focus: false,
            is_enabled: true,
            runtime_id: vec![],
            ..Default::default()
        };

        let mut round = UiSnapshot::default();
        let alternatives = serde_json::json!({"wait_for_button":["DESCEND ▼","SURFACE ▲"]});
        let spec = parse_dom_watch_spec(&alternatives, None).unwrap();
        round.nodes.push(mk_node("e1", "text", "SURFACE ▲", None));
        round.nodes.push(mk_node("e2", "btn", "DESCEND ▼", None));
        round.nodes[1].is_enabled = false;
        assert!(eval_dom_watch_predicate(&spec, &round, None).is_none());
        round.nodes.push(mk_node("e3", "btn", "SURFACE ▲", None));
        assert!(eval_dom_watch_predicate(&spec, &round, None).unwrap().contains("e3"));
        round.nodes[1].is_enabled = true;
        assert!(eval_dom_watch_predicate(&spec, &round, None).is_none());

        // 1. wait_for: triggers exact moment "DESCEND" button appears
        let mut s1 = UiSnapshot::default();
        s1.nodes.push(mk_node("e1", "text", "RARE · 60", None));
        let spec_appear = parse_dom_watch_spec(&serde_json::json!({"wait_for": "DESCEND"}), Some(&s1)).unwrap();
        assert!(eval_dom_watch_predicate(&spec_appear, &s1, Some(&s1)).is_none());
        let mut s2 = s1.clone();
        s2.nodes.push(mk_node("e2", "btn", "DESCEND ▼", None));
        assert!(eval_dom_watch_predicate(&spec_appear, &s2, Some(&s1)).is_some());

        // 2. wait_gone: triggers exact moment countdown disappears
        let mut c1 = UiSnapshot::default();
        c1.nodes.push(mk_node("e1", "text", "descending · the clock starts in 2", None));
        let spec_gone = parse_dom_watch_spec(&serde_json::json!({"wait_gone": "clock starts in"}), Some(&c1)).unwrap();
        assert!(eval_dom_watch_predicate(&spec_gone, &c1, Some(&c1)).is_none());
        let c2 = UiSnapshot::default();
        assert!(eval_dom_watch_predicate(&spec_gone, &c2, Some(&c1)).is_some());

        // 3. watch_id + current_value: triggers exact moment score changes from 205 -> 290
        let mut g1 = UiSnapshot::default();
        g1.nodes.push(mk_node("e28", "text", "205", None));
        let spec_chg = parse_dom_watch_spec(
            &serde_json::json!({"watch_id": "e28", "current_value": "205"}),
            Some(&g1),
        )
        .unwrap();
        assert!(eval_dom_watch_predicate(&spec_chg, &g1, Some(&g1)).is_none());
        let mut g2 = UiSnapshot::default();
        g2.nodes.push(mk_node("e28", "text", "290", None));
        assert!(eval_dom_watch_predicate(&spec_chg, &g2, Some(&g1)).is_some());

        // 4. watch_text: chat reply triggers exact moment new message arrives after our last text
        let mut chat1 = UiSnapshot::default();
        chat1.nodes.push(mk_node("e10", "text", "Hey what's up", None));
        let spec_chat = parse_dom_watch_spec(&serde_json::json!({"watch_text": "Hey what's up"}), Some(&chat1)).unwrap();
        assert!(eval_dom_watch_predicate(&spec_chat, &chat1, Some(&chat1)).is_none());
        let mut chat2 = chat1.clone();
        chat2.nodes.push(mk_node("e11", "text", "Yo not much, you?", None));
        let hit = eval_dom_watch_predicate(&spec_chat, &chat2, Some(&chat1)).unwrap();
        assert!(hit.contains("Yo not much, you?"));

        // 5. Word-boundary guard: wait_gone "RARE" MUST NOT be blocked by "▼ rarer answers sink deeper ▼"!
        let mut r_snap = UiSnapshot::default();
        r_snap.nodes.push(mk_node("e22", "text", "▼ rarer answers sink deeper ▼", None));
        let spec_rare = parse_dom_watch_spec(&serde_json::json!({"wait_gone": "RARE"}), Some(&r_snap)).unwrap();
        assert!(eval_dom_watch_predicate(&spec_rare, &r_snap, Some(&r_snap)).is_some());

        // 6. Multi-target pipe/array wait_for ("DESCEND|SURFACE")
        let mut sf_snap = UiSnapshot::default();
        sf_snap.nodes.push(mk_node("e34", "btn", "SURFACE ▲", None));
        let spec_multi = parse_dom_watch_spec(
            &serde_json::json!({"wait_for": "DESCEND|SURFACE"}),
            Some(&s1),
        )
        .unwrap();
        assert!(eval_dom_watch_predicate(&spec_multi, &sf_snap, Some(&s1)).is_some());
    }

    #[test]
    fn scroll_auto_targets_youtube_accounts_popup_and_dropdown_overlays() {
        let mut snap = UiSnapshot::default();
        snap.window = WindowInfo {
            hwnd: 1,
            title: "YouTube - Dia".into(),
            process_name: "Dia.exe".into(),
            rect: Rect { left: 0, top: 0, right: 1920, bottom: 1080 },
            is_foreground: true,
            ..Default::default()
        };
        // Simulate YouTube's right-anchored Accounts channel list popup (x=1420..1760)
        for (i, label) in [
            "Ali Sharjeel @AwesomeAliTV",
            "GameSome @GameSomeTV",
            "Calrunner @calrunnerr",
            "Algorizz @Algorizz",
            "Ideali @idealii",
            "MinuteTale @MinuteTale.",
        ]
        .iter()
        .enumerate()
        {
            let top = 180 + (i as i32) * 68;
            snap.nodes.push(buadive_uia::UiNode {
                id: format!("e{}", i + 10),
                role: "item".into(),
                name: (*label).into(),
                rect: Rect { left: 1420, top, right: 1760, bottom: top + 60 },
                is_enabled: true,
                ..Default::default()
            });
        }
        let (pt, kind) = resolve_scroll_target_point(&snap, None, None, None).unwrap();
        assert_eq!(kind, "popup_column");
        assert!(pt.0 >= 1420 && pt.0 <= 1760, "expected scroll inside right popup, got {:?}", pt);
        assert!(pt.1 >= 180 && pt.1 <= 620, "expected scroll vertically centered in popup, got {:?}", pt);

        // Explicit (x, y) overrides auto-detection
        let (xy_pt, xy_kind) = resolve_scroll_target_point(&snap, None, None, Some((300, 400))).unwrap();
        assert_eq!((xy_pt, xy_kind), ((300, 400), "coords"));

        // Explicit UiLayer::Menu dropdown overlay takes top priority
        let mut dd = snap.clone();
        dd.nodes.push(buadive_uia::UiNode {
            id: "e50".into(),
            role: "list".into(),
            name: "Year".into(),
            rect: Rect { left: 420, top: 240, right: 620, bottom: 520 },
            layer: Some(buadive_uia::UiLayer::Menu),
            actions: vec![buadive_uia::UiAction::Scroll],
            is_enabled: true,
            ..Default::default()
        });
        let (dd_pt, dd_kind) = resolve_scroll_target_point(&dd, None, None, None).unwrap();
        assert_eq!(dd_kind, "overlay");
        assert_eq!(dd_pt, (520, 380));
    }
}

#[test]
fn browser_focus_filters_drag_helpers_and_process_substrings() {
    let mut main = WindowInfo {
        hwnd: 1, title: "Main: Repo".into(), process_name: "Dia".into(),
        rect: buadive_uia::Rect { left: 0, top: 0, right: 1200, bottom: 800 },
        ..Default::default()
    };
    let helper = WindowInfo { title: "Dia New Window Drag Destination".into(),
        hwnd: 2, is_foreground: true, ..main.clone() };
    let other = WindowInfo { process_name: "Obsidian".into(), ..main.clone() };
    assert!(best_browser_window(vec![other, helper.clone()]).is_none());
    main.is_minimized = true;
    assert_eq!(best_browser_window(vec![helper, main]).unwrap().hwnd, 1);
}

#[test]
fn window_matches_query_handles_open_list_process_suffixes() {
    let paint = WindowInfo {
        hwnd: 10,
        title: "Untitled - Paint".into(),
        process_name: "mspaint.exe".into(),
        ..Default::default()
    };
    let rdp = WindowInfo {
        hwnd: 11,
        title: "Remote Desktop Connection".into(),
        process_name: "mstsc.exe".into(),
        ..Default::default()
    };
    assert!(window_matches_query(&paint, "untitled - paint (mspaint)"));
    assert!(window_matches_query(&paint, "paint (mspaint.exe)"));
    assert!(window_matches_query(&paint, "paint"));
    assert!(!window_matches_query(&paint, "untitled - paint (chrome)"));
    assert!(window_matches_query(&rdp, "remote desktop connection (mstsc)"));
    assert!(window_matches_query(&rdp, "mstsc"));
}

#[test]
fn studio_rail_is_not_a_popup_and_document_center_avoids_chart() {
    use buadive_uia::{Rect, UiLayer};
    let mut s = UiSnapshot::default();
    s.window.rect = Rect {left:0,top:0,right:3072,bottom:1824};
    s.nodes.push(UiNode { role:"menu".into(), automation_id:"main-menu".into(),
        layer:Some(UiLayer::Menu), rect:Rect {left:500,top:600,right:890,bottom:1416}, ..Default::default() });
    s.nodes.push(UiNode {id:"e16".into(),role:"doc".into(),has_focus:true,
        value:Some("https://studio.youtube.com/video/abc/analytics/hub".into()),
        rect:Rect {left:448,top:104,right:3072,bottom:1800}, ..Default::default() });
    for (id,point) in [(None,None),(Some("e16"),None),(None,Some((1760,952)))] {
        let ((x,_),kind) = resolve_scroll_target_point(&s,id,None,point).unwrap();
        assert_eq!(kind, "document_gutter");
        assert!(x > 2900 && x < 3072);
    }
    assert!(resolve_scroll_target_detailed(&s,None,None,None,true,None).is_err());
}

#[test]
fn scroll_ticks_normalize_pixel_values_and_clamp_overshooting_notches() {
    assert_eq!(normalize_scroll_ticks(0), 3);
    assert_eq!(normalize_scroll_ticks(2), 2);
    assert_eq!(normalize_scroll_ticks(3), 3);
    assert_eq!(normalize_scroll_ticks(6), 6);
    assert_eq!(normalize_scroll_ticks(15), 8);
    // Pixel-style LLM amounts (>= 30) convert smoothly (~150px/notch) instead of scrolling 10 pages!
    assert_eq!(normalize_scroll_ticks(300), 2);
    assert_eq!(normalize_scroll_ticks(500), 3);
    assert_eq!(normalize_scroll_ticks(650), 4);
    assert_eq!(normalize_scroll_ticks(2000), 8);
}

#[test]
fn annotate_screen_parses_rect_arrays_inherits_top_color_and_blocks_wrong_monitor_coords() {
    let mut upper_win = UiSnapshot::default();
    upper_win.window.rect = buadive_uia::Rect {
        left: -381,
        top: -2171,
        right: 3481,
        bottom: -61,
    };

    // Gemini-style `rect: [x1, y1, x2, y2]` with top-level color inheritance
    let tr = ShotTransform {
        orig_left: -381,
        orig_top: -2171,
        orig_width: 3862,
        orig_height: 2110,
        img_width: 854,
        img_height: 467,
    };
    let args = serde_json::json!({
        "color": "#ffaa00",
        "items": [{"label": "Releases (6)", "rect": [2210, -960, 2620, -760]}]
    });
    let parsed = parse_annotation_args(&args, Some(&upper_win), Some(tr)).unwrap();
    assert_eq!(parsed.len(), 1);
    match &parsed[0] {
        AnnotationItem::Box { x, y, width, height, color, label, .. } => {
            assert_eq!((*x, *y, *width, *height), (2210, -960, 410, 200));
            assert_eq!(color.as_deref(), Some("#ffaa00"));
            assert_eq!(label.as_deref(), Some("Releases (6)"));
        }
        other => panic!("expected Box, got {other:?}"),
    }

    // Zero-math `img_rect` converts exact 480p image pixels -> exact upper-monitor screen coords!
    let img_args = serde_json::json!({
        "img_rect": [570, 270, 665, 318],
        "label": "Releases"
    });
    let img_parsed = parse_annotation_args(&img_args, Some(&upper_win), Some(tr)).unwrap();
    match &img_parsed[0] {
        AnnotationItem::Box { x, y, width, height, .. } => {
            assert_eq!((*x, *y, *width, *height), (2197, -951, 429, 217));
        }
        other => panic!("expected Box, got {other:?}"),
    }
    assert_eq!(extract_annotation_uia_keyword("Releases (6)").as_deref(), Some("Releases"));
    assert_eq!(extract_annotation_uia_keyword("Releases section").as_deref(), Some("Releases"));

    // Wrong-monitor unconverted positive coords on upper monitor MUST be rejected
    let oob = serde_json::json!({
        "items": [{"label": "1 star", "x": 608, "y": 55, "width": 61, "height": 17}]
    });
    assert!(parse_annotation_args(&oob, Some(&upper_win), Some(tr)).is_err());
}

/// Computes a clamped square native-pixel crop region (`crop_side x crop_side`) centered on
/// `center` strictly inside `win_rect` (supports negative multi-monitor coordinates cleanly).
fn compute_foveated_crop(
    center: (i32, i32),
    win_rect: (i32, i32, i32, i32),
    crop_side: i32,
) -> (i32, i32, i32, i32) {
    let (wl, wt, wr, wb) = win_rect;
    let ww = (wr - wl).max(1);
    let wh = (wb - wt).max(1);
    let cw = crop_side.clamp(64, ww);
    let ch = crop_side.clamp(64, wh);
    let mut left = center.0 - cw / 2;
    let mut top = center.1 - ch / 2;
    if left < wl {
        left = wl;
    }
    if top < wt {
        top = wt;
    }
    if left + cw > wr {
        left = (wr - cw).max(wl);
    }
    if top + ch > wb {
        top = (wb - ch).max(wt);
    }
    (left, top, left + cw, top + ch)
}

/// Two-stage foveated local visual grounding via `Dive-Vision-0.8B` (Skydive-style local hands):
/// 1. Stage 1 (Coarse): captures a crisp `480p` foreground window frame and locates coarse `(cx, cy)`.
/// 2. Stage 2 (1:1 Native Zoom): captures a crisp `448x448` lossless-scale region centered on `(cx, cy)`
///    (when the window is larger than 560px) and refines `(fx, fy)` for sub-5px click/highlight accuracy!
async fn ground_visual_foveated(
    desc: &str,
    hint_rect: Option<(i32, i32, i32, i32)>,
) -> Option<((i32, i32), u64, bool)> {
    let shot = tokio::task::spawn_blocking(|| {
        capture_screenshot(ScreenResolution::P480, ScreenshotScope::Window, &[])
    })
    .await
    .ok()?
    .ok()?;
    let win_rect = (
        shot.orig_left,
        shot.orig_top,
        shot.orig_left + shot.orig_width,
        shot.orig_top + shot.orig_height,
    );
    let effective_rect = if shot.orig_width > 0 && shot.orig_height > 0 {
        win_rect
    } else {
        hint_rect?
    };
    let (coarse_pt, ms1) = tokio::time::timeout(
        Duration::from_millis(1600),
        buadive_providers::shared_onejev().locate_visual_point(
            desc,
            &shot.base64_data,
            effective_rect,
        ),
    )
    .await
    .ok()?
    .ok()??;

    // Stage 2: 1:1 native pixel crop refinement when the window is larger than our crop tile.
    let win_w = effective_rect.2 - effective_rect.0;
    let win_h = effective_rect.3 - effective_rect.1;
    if win_w > 560 || win_h > 560 {
        let crop_rect = compute_foveated_crop(coarse_pt, effective_rect, 448);
        let scope = ScreenshotScope::Region {
            left: crop_rect.0,
            top: crop_rect.1,
            width: crop_rect.2 - crop_rect.0,
            height: crop_rect.3 - crop_rect.1,
        };
        let stage1_hwnd = shot.hwnd;
        if let Ok(Ok(zoom_shot)) = tokio::task::spawn_blocking(move || {
            capture_screenshot_bound(ScreenResolution::P480, scope, &[], stage1_hwnd)
        })
        .await
        {
            if let Ok(Ok(Some((fine_pt, ms2)))) = tokio::time::timeout(
                Duration::from_millis(1400),
                buadive_providers::shared_onejev().locate_visual_point(
                    desc,
                    &zoom_shot.base64_data,
                    crop_rect,
                ),
            )
            .await
            {
                return Some((fine_pt, ms1 + ms2, true));
            }
        }
    }
    Some((coarse_pt, ms1, false))
}

#[test]
fn foveated_crop_clamps_to_negative_multi_monitor_and_edge_bounds() {
    // Upper-right negative-Y monitor [1920, -1080 .. 3840, 0]
    let mon = (1920, -1080, 3840, 0);
    // Near top-left corner: must stay strictly inside window bounds
    let tl = compute_foveated_crop((1960, -1050), mon, 448);
    assert_eq!(tl, (1920, -1080, 2368, -632));
    // Near bottom-right corner: must not spill past bottom or right
    let br = compute_foveated_crop((3810, -20), mon, 448);
    assert_eq!(br, (3392, -448, 3840, 0));
    // Center point: exact 448x448 tile around center
    let mid = compute_foveated_crop((2880, -540), mon, 448);
    assert_eq!(mid, (2656, -764, 3104, -316));
}

#[cfg(any(windows, target_os = "linux"))]
fn independent_target(nodes: &[UiNode], x: i32, y: i32) -> Result<Option<&UiNode>> {
    use buadive_uia::UiAction;
    let mut candidates = nodes.iter().filter(|node| node.rect.contains_point(x, y)
        && (node.is_protected || node.role == "edit" || node.actions.iter().any(|a|
            matches!(a, UiAction::Invoke | UiAction::Select | UiAction::Toggle))));
    anyhow::ensure!(!candidates.clone().any(|n| !n.is_enabled || n.is_protected),
        "Protected or disabled target");
    let Some(target) = candidates.clone().min_by_key(|n| n.rect.area()) else { return Ok(None) };
    anyhow::ensure!(!candidates.any(|n| n.id != target.id && n.rect.area() == target.rect.area()),
        "Ambiguous controls under the agent cursor");
    Ok(Some(target))
}

#[test]
#[cfg(any(windows, target_os = "linux"))]
fn independent_click_respects_hit_bounds_and_protection() {
    let button = UiNode {
        id: "button".into(), actions: vec![buadive_uia::UiAction::Invoke],
        is_enabled: true, rect: buadive_uia::Rect { left: 10, top: 20, right: 90, bottom: 60 },
        ..Default::default()
    };
    let mut nodes = vec![button.clone()];
    assert_eq!(independent_target(&nodes, 20, 30).unwrap().unwrap().id, "button");
    assert!(independent_target(&nodes, 9, 30).unwrap().is_none());
    nodes.push(UiNode { id: "other".into(), ..button });
    assert!(independent_target(&nodes, 20, 30).is_err());
    nodes[1].rect.right = 40;
    nodes[1].is_protected = true;
    assert!(independent_target(&nodes, 20, 30).is_err());
}
