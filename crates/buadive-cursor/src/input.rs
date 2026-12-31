use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
#[path = "input/windows.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "input/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "input/linux.rs"]
mod platform;

#[cfg(target_os = "linux")]
pub use platform::{independent_score_tap, independent_tap};

pub use platform::{
    draw_paced, foreground_window_rect, hold_key, hover_point, manage_window_hwnd, mouse_click,
    mouse_drag_cancellable, mouse_drag_drop_tracked, mouse_multi_drag_drop_tracked, mouse_scroll,
    relative_move, send_hotkey, type_unicode_text, window_tap,
};

/// Refcount, not a bool: nested/concurrent synthetic gestures must not
/// clear the flag for each other (an inner guard dropping used to expose
/// the outer gesture's moves to the human-override detector).
static SYNTHETIC_POINTER_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Bumped on every synthetic-guard enter AND exit. The human-override
/// detector samples it with its baseline: any change means a synthetic
/// gesture started or ended (click travel, cursor restore) after the
/// baseline, so the pointer's jump to the synthetic end must
/// re-baseline the detector even when no poll observed the guard
/// active — the poll cadence alone left a race where the restore
/// jump read as a >=40px human veto.
static SYNTHETIC_POINTER_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Bumped by emergency Stop. A batch entered before the stop must never
/// restore the cursor afterwards: the user has taken their mouse back.
static STOP_GENERATION: AtomicU64 = AtomicU64::new(0);
static SYNTHETIC_ESCAPE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// Realtime pointer pacing. Realtime reaches this crate only as a
/// zero-duration ghost glide (`CursorAnimator::glide_to_mode`, which
/// publishes it here); the real pointer's click/hover/scroll entry
/// points take no mode parameter. In realtime the pointer teleports
/// with the minimum hover dwell; otherwise it travels visibly
/// (distance-scaled, see `overlay::visible_travel_ms`) and dwells
/// settled before a click. Default is visible.
static REALTIME_POINTER: AtomicBool = AtomicBool::new(false);

/// Publish realtime vs visible pointer pacing (see `REALTIME_POINTER`).
pub fn set_realtime_pointer(realtime: bool) {
    REALTIME_POINTER.store(realtime, Ordering::Release);
}

pub(crate) fn realtime_pointer() -> bool {
    REALTIME_POINTER.load(Ordering::Acquire)
}

/// Run `f` with realtime pointer pacing, restoring the previous mode
/// after. Pointer-independent taps (macOS/Linux `window_tap`) borrow
/// the real pointer and put it back: visibly dragging it to the tap
/// point and teleporting it home would be the worst flicker of all,
/// so a tap always teleports with the minimum dwell. (Windows touch
/// never moves the pointer, so it has no tap to wrap.)
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn with_realtime_pointer<T>(f: impl FnOnce() -> T) -> T {
    let previous = REALTIME_POINTER.swap(true, Ordering::AcqRel);
    let result = f();
    REALTIME_POINTER.store(previous, Ordering::Release);
    result
}

static CONFIRM_DIALOG_HWND: AtomicIsize = AtomicIsize::new(0);
/// (depth, saved point, stop generation at entry, batch token). The
/// token identifies one outermost batch: after an emergency stop
/// clears the state, a stale scope dropping late must not decrement
/// or restore a newer batch that has since been entered.
static BATCH_CURSOR_STATE: Mutex<Option<(usize, Option<(i32, i32)>, u64, u64)>> =
    Mutex::new(None);
static NEXT_BATCH_TOKEN: AtomicU64 = AtomicU64::new(1);
/// Where the last synthetic gesture left the physical pointer. Cursor
/// restore is only allowed while the pointer is still there: if the user
/// has moved their own mouse since, restoring would yank it away.
static LAST_SYNTHETIC_END: Mutex<Option<(i32, i32)>> = Mutex::new(None);

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn note_synthetic_end(x: i32, y: i32) {
    *LAST_SYNTHETIC_END.lock() = Some((x, y));
}

fn take_synthetic_end() -> Option<(i32, i32)> {
    LAST_SYNTHETIC_END.lock().take()
}

/// True while the physical pointer is still at the synthetic gesture's end
/// point (within 2px, absorbing normalization rounding).
pub(crate) fn at_synthetic_end(current: (i32, i32), end: (i32, i32)) -> bool {
    (current.0 as i64 - end.0 as i64).abs() <= 2 && (current.1 as i64 - end.1 as i64).abs() <= 2
}

/// Whether a saved cursor position may be restored: only while the
/// pointer is provably still ours — at the synthetic gesture's end, or
/// (no synthetic move happened) still at the saved point. An unreadable
/// pointer or a pointer anywhere else means the user took it back:
/// restoring would yank it away, so never restore blind.
fn may_restore_cursor(
    saved: (i32, i32),
    current: Option<(i32, i32)>,
    end: Option<(i32, i32)>,
) -> bool {
    match (current, end) {
        (Some(cur), Some(end)) => at_synthetic_end(cur, end),
        (Some(cur), None) => at_synthetic_end(cur, saved),
        (None, _) => false,
    }
}
/// Global registry of every key and mouse button currently held by BUA Dive so emergency Stop,
/// Esc, focus loss, timeout, or errors release ALL physical inputs in <1ms (DIVE2.md §Desktop).
/// Held inputs are tokenised registrations, not a deduplicated set.
/// The old set had two root failures: a nested press of the same key
/// was invisible, so the inner release untracked the outer hold and
/// emergency Stop missed it; and a guard dropping after an emergency
/// release untracked (and re-released) a *new* gesture's same key.
static HELD_KEYS: Mutex<Vec<(u64, u16)>> = Mutex::new(Vec::new());
static HELD_BUTTONS: Mutex<Vec<(u64, MouseButton)>> = Mutex::new(Vec::new());
static NEXT_HELD_TOKEN: AtomicU64 = AtomicU64::new(1);

fn track_key_down(key: u16) -> u64 {
    let token = NEXT_HELD_TOKEN.fetch_add(1, Ordering::Relaxed);
    HELD_KEYS.lock().push((token, key));
    token
}

/// Removes exactly this registration. `false` means emergency release
/// already drained it (and sent the up): the caller must not send
/// another up, which could release a newer gesture's same key.
fn untrack_key(token: u64) -> bool {
    let mut g = HELD_KEYS.lock();
    let before = g.len();
    g.retain(|&(t, _)| t != token);
    g.len() != before
}

fn track_button_down(btn: MouseButton) -> u64 {
    let token = NEXT_HELD_TOKEN.fetch_add(1, Ordering::Relaxed);
    HELD_BUTTONS.lock().push((token, btn));
    token
}

/// Is this registration still held? Emergency Stop drains the
/// registry and sends the up itself; a gesture that keeps moving
/// afterwards drags an unpressed pointer across the screen (and a
/// drag-drop reports success for a drop that happened wherever
/// Stop caught it). Every held-button move checks this first —
/// one short lock, no allocation, on gesture steps that already
/// sleep milliseconds between frames.
pub(crate) fn button_still_held(token: u64) -> bool {
    HELD_BUTTONS.lock().iter().any(|&(t, _)| t == token)
}

fn untrack_button(token: u64) -> bool {
    let mut g = HELD_BUTTONS.lock();
    let before = g.len();
    g.retain(|&(t, _)| t != token);
    g.len() != before
}

/// Returns `(held_keys, held_mouse_buttons)` currently tracked as pressed by Dive.
pub fn held_inputs_count() -> (usize, usize) {
    (HELD_KEYS.lock().len(), HELD_BUTTONS.lock().len())
}

/// Registers or clears the active native Confirm dialog handle (DIVE3 §3.5).
/// While non-zero, synthetic mouse clicks, drags, scrolls, and keystrokes aimed at the
/// Confirm dialog (or while it holds foreground focus) are rejected so the agent can NEVER
/// click or press Enter on its own confirmation prompt.
pub fn set_confirm_dialog_hwnd(hwnd: isize) {
    CONFIRM_DIALOG_HWND.store(hwnd, Ordering::Release);
}

pub fn confirm_dialog_hwnd() -> isize {
    CONFIRM_DIALOG_HWND.load(Ordering::Acquire)
}

pub fn is_confirm_dialog_protected(hwnd: isize) -> bool {
    let active = CONFIRM_DIALOG_HWND.load(Ordering::Acquire);
    active != 0 && hwnd == active
}

pub fn ensure_not_confirm_dialog(target_hwnd: isize) -> Result<()> {
    let active = CONFIRM_DIALOG_HWND.load(Ordering::Acquire);
    if active == 0 {
        return Ok(());
    }
    if target_hwnd != 0 && target_hwnd == active {
        return Err(anyhow!(
            "Blocked: synthetic input cannot target BUA Dive's active Confirm dialog."
        ));
    }
    if crate::screenshot::foreground_hwnd() == Some(active) {
        return Err(anyhow!(
            "Blocked: synthetic input paused while BUA Dive's Confirm dialog is awaiting human approval."
        ));
    }
    Ok(())
}

/// Screen rectangle of one of BUA Dive's own windows, in the same
/// global physical coordinates hardware dispatch uses (negative on
/// upper/left monitors). `right`/`bottom` are exclusive, matching
/// Win32 `RECT` and `Rect::contains_point`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnWindowRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl OwnWindowRect {
    pub fn from_xywh(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { left: x, top: y, right: x.saturating_add(w), bottom: y.saturating_add(h) }
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.left <= x && x < self.right && self.top <= y && y < self.bottom
    }
    fn segment_crosses(&self, (x0, y0): (i32, i32), (x1, y1): (i32, i32)) -> bool {
        if self.contains(x0, y0) || self.contains(x1, y1) {
            return true;
        }
        // Liang-Barsky clip of the segment against the rect: a drag
        // whose endpoints both miss the notch can still cross it
        // with the button down.
        let (dx, dy) = (x1 as f64 - x0 as f64, y1 as f64 - y0 as f64);
        let (mut t0, mut t1) = (0.0f64, 1.0f64);
        for (p, q) in [
            (-dx, x0 as f64 - self.left as f64),
            (dx, self.right as f64 - x0 as f64),
            (-dy, y0 as f64 - self.top as f64),
            (dy, self.bottom as f64 - y0 as f64),
        ] {
            if p == 0.0 {
                if q < 0.0 { return false; }
            } else {
                let t = q / p;
                if p < 0.0 { t0 = t0.max(t); } else { t1 = t1.min(t); }
                if t0 > t1 { return false; }
            }
        }
        true
    }
}

struct OwnWindow {
    id: u64,
    label: String,
    rect: OwnWindowRect,
    /// Click-through surfaces (caption/annotation/cursor panels)
    /// register for completeness but never block: the press passes
    /// through them to the app underneath. Interactive surfaces
    /// (notch, confirm card, companion) block.
    interactive: bool,
    visible: bool,
}

/// Registry of BUA Dive's own on-screen windows. The executor's
/// self-target block only fires when the *snapshot* window is ours;
/// a coordinate click planned against Chrome whose point sits under
/// the topmost notch/confirm card passed every check and clicked
/// our own UI (the self-click loop class). Hardware dispatch now
/// consults this registry — plus the OS topmost-at-point hit test
/// in each platform backend — immediately before the press, so a
/// surface that appeared or moved during the glide is still caught.
static OWN_WINDOWS: Mutex<Vec<OwnWindow>> = Mutex::new(Vec::new());
static NEXT_OWN_WINDOW_ID: AtomicU64 = AtomicU64::new(1);

/// Register an own window; returns the id for update/unregister.
/// Re-registering is not needed on move/resize: call
/// [`update_own_window_rect`] from the present path.
pub fn register_own_window(label: &str, rect: OwnWindowRect, interactive: bool) -> u64 {
    let id = NEXT_OWN_WINDOW_ID.fetch_add(1, Ordering::Relaxed);
    OWN_WINDOWS.lock().push(OwnWindow {
        id, label: label.to_string(), rect, interactive, visible: true,
    });
    id
}

pub fn update_own_window_rect(id: u64, rect: OwnWindowRect) {
    if let Some(w) = OWN_WINDOWS.lock().iter_mut().find(|w| w.id == id) {
        w.rect = rect;
        w.visible = true;
    }
}

pub fn set_own_window_visible(id: u64, visible: bool) {
    if let Some(w) = OWN_WINDOWS.lock().iter_mut().find(|w| w.id == id) {
        w.visible = visible;
    }
}

pub fn unregister_own_window(id: u64) {
    OWN_WINDOWS.lock().retain(|w| w.id != id);
}

/// Label of the interactive own window covering `(x, y)`, if any.
/// Last registered wins: surfaces register in creation order and the
/// confirm card (created last, topmost) must outrank the notch.
pub fn own_window_at(x: i32, y: i32) -> Option<String> {
    OWN_WINDOWS.lock().iter().rev()
        .find(|w| w.interactive && w.visible && w.rect.contains(x, y))
        .map(|w| w.label.clone())
}

/// Hard block before any hardware press at `(x, y)`: our own
/// interactive UI is never a coordinate target, whatever window the
/// planner believed it was aiming at.
pub fn ensure_point_not_own_window(x: i32, y: i32) -> Result<()> {
    match own_window_at(x, y) {
        Some(label) => Err(anyhow!(
            "self_target: point ({x},{y}) is covered by BUA Dive's own {label};              refusing to click our own window — aim at the target app, or wait for              the overlay to clear"
        )),
        None => Ok(()),
    }
}

/// Drag/draw path variant: the whole segment must miss every
/// interactive own window, not just its endpoints.
pub(crate) fn ensure_segment_not_own_window(from: (i32, i32), to: (i32, i32)) -> Result<()> {
    let hit = OWN_WINDOWS.lock().iter().rev()
        .find(|w| w.interactive && w.visible && w.rect.segment_crosses(from, to))
        .map(|w| w.label.clone());
    match hit {
        Some(label) => Err(anyhow!(
            "self_target: drag path ({},{})->({},{}) crosses BUA Dive's own {label};              refusing to drag across our own window",
            from.0, from.1, to.0, to.1
        )),
        None => Ok(()),
    }
}

/// Immediately releases EVERY key and mouse button Dive currently holds (<1 ms, never blocked
/// by cursor animation). Safe to call from Stop, Esc, focus-loss, timeout, or drop paths.
pub fn emergency_release_all_inputs() -> (usize, usize) {
    // Invalidate any in-flight batch's cursor restore first: after a
    // stop the pointer belongs to the user again.
    STOP_GENERATION.fetch_add(1, Ordering::AcqRel);
    *BATCH_CURSOR_STATE.lock() = None;
    let mut keys: Vec<u16> = HELD_KEYS.lock().drain(..).map(|(_, k)| k).collect();
    let mut buttons: Vec<MouseButton> =
        HELD_BUTTONS.lock().drain(..).map(|(_, b)| b).collect();
    // One up per distinct input, however many nested registrations held it.
    keys.sort_unstable();
    keys.dedup();
    buttons.sort_by_key(|b| *b as u8);
    buttons.dedup();
    platform::release(&keys, &buttons);
    (keys.len(), buttons.len())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EaseCurve {
    #[default]
    Linear,
    EaseInOut,
}

impl EaseCurve {
    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "ease_in_out" | "ease-in-out" | "smooth" | "cubic" => Self::EaseInOut,
            _ => Self::Linear,
        }
    }

    pub fn eval(self, t: f64) -> f64 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::EaseInOut => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
                }
            }
        }
    }
}

/// Enforces pointer-independent mode cleanly (DIVE2.md §Desktop): never silently moves the
/// user's physical OS mouse when `pointer_independent_mode` is enabled.
pub fn ensure_foreground_pointer_allowed(pointer_independent_mode: bool, action: &str) -> Result<()> {
    if pointer_independent_mode {
        return Err(anyhow!(
            "Pointer-independent mode is enabled: '{}' requires moving the real pointer. To allow it, turn off Keep my mouse free in Settings > Controls.",
            action
        ));
    }
    Ok(())
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Physical pointer position on the desktop.
pub fn cursor_pos() -> Option<(i32, i32)> {
    platform::cursor_pos()
}

/// Pointer position cheap enough to poll per overlay frame during a
/// glide (human-override detection). Windows/macOS read it directly
/// from the OS; Linux has no cheap read (the desktop helper is an IPC
/// round-trip), so this is inert there and the detector never fires —
/// polling the helper per frame would tax every glide for a toggle
/// that is off by default.
pub fn cursor_pos_fast() -> Option<(i32, i32)> {
    platform::cursor_pos_fast()
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn cursor_pos_fast_is_inert_on_linux() {
    assert_eq!(cursor_pos_fast(), None);
}

fn hold_synthetic_escape(ms: u64) {
    SYNTHETIC_ESCAPE_UNTIL_MS.store(now_epoch_ms().saturating_add(ms), Ordering::Release);
}

/// Returns `true` while BUADive itself is sending a synthetic `Escape` hotkey (plus a 180ms
/// settle window) so the Notch & Cursor emergency-cancel Escape pollers never self-cancel runs!
pub fn is_synthetic_escape_active() -> bool {
    now_epoch_ms() <= SYNTHETIC_ESCAPE_UNTIL_MS.load(Ordering::Acquire)
}

/// Returns `true` during synthetic save-restore pointer batches so the cursor overlay's
/// human-override detector never misinterprets our own synthetic click as user mouse motion.
pub fn is_synthetic_pointer_active() -> bool {
    SYNTHETIC_POINTER_COUNT.load(Ordering::Acquire) > 0
}

/// Synthetic-gesture generation for the human-override detector's
/// baseline (see `SYNTHETIC_POINTER_GENERATION`).
pub(crate) fn synthetic_pointer_generation() -> u64 {
    SYNTHETIC_POINTER_GENERATION.load(Ordering::Acquire)
}

/// Consistent `(position, synthetic_active, generation)` snapshot
/// for the human-override detector. Reading the position and the
/// generation as separate calls left an ordering hole: a whole
/// synthetic gesture completing between the position read and the
/// generation read paired the stale pre-gesture position with the
/// post-gesture generation, the detector re-baselined to the
/// stale point, and the synthetic end point on the next poll
/// read as a >=40px human override. Bracketing the position read
/// with generation reads and discarding the position when the
/// generation moved makes that pairing impossible: the detector
/// clears its baseline and adopts the next clean position.
pub(crate) fn pointer_snapshot() -> (Option<(i32, i32)>, bool, u64) {
    pointer_snapshot_with(cursor_pos_fast)
}

fn pointer_snapshot_with(
    read: impl FnOnce() -> Option<(i32, i32)>,
) -> (Option<(i32, i32)>, bool, u64) {
    let before = synthetic_pointer_generation();
    let pos = read();
    let active = is_synthetic_pointer_active();
    let after = synthetic_pointer_generation();
    if after != before {
        (None, true, after)
    } else {
        (pos, active, after)
    }
}

/// Click pacing shared by every platform. A zero-dwell teleport click
/// is dropped by hover-armed controls, a sub-frame press by canvases,
/// and a zero-gap double-click merges into one; Windows' proven pacing
/// is the floor everywhere.
pub(crate) const CLICK_PRESS_MS: u64 = 28;
pub(crate) const DOUBLE_CLICK_GAP_MS: u64 = 60;
/// Minimum hover dwell (realtime): hover-armed controls need a beat
/// at the target before the press registers.
pub(crate) const CLICK_HOVER_DWELL_MIN_MS: u64 = 16;

/// Dwell settled at the target before a click fires. Visible mode
/// dwells through the ghost's blink/presenting phase, so the user
/// sees where the click will land before it lands; realtime keeps
/// only the hover-arming minimum.
pub(crate) fn click_hover_dwell_ms() -> u64 {
    click_hover_dwell_ms_for(realtime_pointer())
}

pub(crate) fn click_hover_dwell_ms_for(realtime: bool) -> u64 {
    if realtime {
        CLICK_HOVER_DWELL_MIN_MS
    } else {
        crate::overlay::GLIDE_DWELL_MS
    }
}

/// Remaining double-click gap after press-time revalidation.
/// Revalidation runs BEFORE the gap sleep and its duration counts
/// toward the gap: sleeping the full gap first and then paying a
/// slow revalidation (Linux enumerates every window, macOS lists
/// on-screen windows) pushed the second press past the OS
/// double-click threshold, so a reported double-click landed as
/// two singles. Staleness cost is bounded by the gap itself,
/// far under the glide the check already survives.
pub(crate) fn double_click_gap_remaining_ms(revalidation_elapsed_ms: u64) -> u64 {
    DOUBLE_CLICK_GAP_MS.saturating_sub(revalidation_elapsed_ms)
}

/// Click-state stamp for press `index` of a multi-click. macOS
/// derives double-click from this field, not from timing: stamping
/// every press 1 delivered two singles where a double was asked.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn click_state(index: usize) -> i64 {
    index as i64 + 1
}

/// What the Windows touch tap may do with the physical cursor after
/// the contact lifts. Promotion of the touch to a cursor update is
/// asynchronous: only a cursor sitting at the tap point is ours to
/// restore; one still at the pre-tap point may yet be promoted
/// (wait, bounded); one anywhere else — or unreadable — is the
/// user's, and a restore-read failure must never turn a landed tap
/// into an error the caller retries as a second tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum TapRestore {
    Restore,
    Wait,
    Leave,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn tap_restore_decision(
    current: Option<(i32, i32)>,
    before: (i32, i32),
    target: (i32, i32),
    deadline_passed: bool,
) -> TapRestore {
    match current {
        Some(cur) if at_synthetic_end(cur, target) => TapRestore::Restore,
        Some(cur) if cur == before && !deadline_passed => TapRestore::Wait,
        _ => TapRestore::Leave,
    }
}
/// One visible-glide frame (~72Hz, matching the ghost overlay). The
/// physical pointer travels in these steps instead of teleporting:
/// the old 4-10 frames at 6ms crossed the screen in 24-54ms, which
/// read as a flicker at the target, not as travel. Frame count now
/// comes from the same distance-scaled duration as the ghost
/// (`overlay::visible_travel_ms`, ~220-450ms), so the real pointer
/// and the ghost arrive together.
pub(crate) const GLIDE_STEP_MS: u64 = 14;

/// Eased intermediate points from `from` to `to` (excluding `from`,
/// ending exactly at `to`, no duplicates, monotonic progress).
/// A near-stationary target is a single point: no fake motion.
/// Coordinate delta clamped to i32, computed in i64: model/OS-supplied
/// endpoints at opposite i32 extremes must not overflow `tx - fx`
/// (panic in debug, wrap to a wrong-direction drag in release).
pub(crate) fn coord_delta(to: i32, from: i32) -> i32 {
    (to as i64 - from as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// Euclidean distance between two points, deltas widened before use.
pub(crate) fn coord_distance(fx: i32, fy: i32, tx: i32, ty: i32) -> f64 {
    ((tx as i64 - fx as i64) as f64).hypot((ty as i64 - fy as i64) as f64)
}

/// Point `t` of the way from `from` to `to`, in f64 so extreme
/// endpoints interpolate instead of overflowing i32 subtraction.
pub(crate) fn coord_lerp(from: i32, to: i32, t: f64) -> i32 {
    (from as f64 + (to as i64 - from as i64) as f64 * t).round() as i32
}

/// Glide frames on the stack: at most 40 by construction (the
/// 450ms travel cap at one frame per `GLIDE_STEP_MS`, plus a final
/// exact-landing frame), so every click/hover/drag glide allocates
/// nothing.
pub(crate) struct GlidePath {
    frames: [(i32, i32); 40],
    len: usize,
}

impl std::ops::Deref for GlidePath {
    type Target = [(i32, i32)];
    fn deref(&self) -> &[(i32, i32)] {
        &self.frames[..self.len]
    }
}

pub(crate) fn glide_path(from: (i32, i32), to: (i32, i32)) -> GlidePath {
    glide_path_mode(from, to, realtime_pointer())
}

/// Eased visible-travel frames, or a single teleport frame in
/// realtime / when already at the target.
pub(crate) fn glide_path_mode(from: (i32, i32), to: (i32, i32), realtime: bool) -> GlidePath {
    let mut out = GlidePath { frames: [(0, 0); 40], len: 0 };
    let push = |out: &mut GlidePath, pt: (i32, i32)| {
        // steps <= 33 and the final frame is `to`, so this never
        // truncates; the guard keeps a future steps change safe.
        if out.len < out.frames.len() {
            out.frames[out.len] = pt;
            out.len += 1;
        }
    };
    // i64 deltas: extreme multi-monitor coordinates must not overflow.
    let (dx, dy) = (to.0 as i64 - from.0 as i64, to.1 as i64 - from.1 as i64);
    let dist = (dx as f64).hypot(dy as f64);
    if realtime || dist <= 2.0 {
        push(&mut out, to);
        return out;
    }
    let travel_ms = crate::overlay::visible_travel_ms(dist);
    let steps = (travel_ms.div_ceil(GLIDE_STEP_MS) as usize).clamp(1, 39);
    for i in 1..=steps {
        let u = EaseCurve::EaseInOut.eval(i as f64 / steps as f64);
        let pt = if i == steps {
            to
        } else {
            (
                (from.0 as f64 + dx as f64 * u).round() as i32,
                (from.1 as f64 + dy as f64 * u).round() as i32,
            )
        };
        if out.last().copied() != Some(pt) && pt != from {
            push(&mut out, pt);
        }
    }
    if out.last().copied() != Some(to) {
        push(&mut out, to);
    }
    out
}

/// True when a UTF-16 window class name equals an ASCII literal,
/// without allocating a String per click-path target check.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn utf16_eq_ascii(units: &[u16], ascii: &str) -> bool {
    units.len() == ascii.len()
        && units.iter().zip(ascii.bytes()).all(|(&u, b)| u == b as u16)
}

/// Sleep after glide frame `index` of `len`: pacing belongs between
/// frames. Sleeping after arrival only delays the click/drag that
/// follows, whose own hover dwell already covers settling.
pub(crate) fn glide_step_sleep_ms(index: usize, len: usize) -> u64 {
    if index + 1 < len {
        GLIDE_STEP_MS
    } else {
        0
    }
}

/// True when the physical pointer sits more than the human-override
/// threshold off the glide's straight path: the user grabbed their
/// mouse mid-travel. Distance to the path *segment*, not to the last
/// synthetic frame: a pointer merely lagging a frame behind the
/// eased travel is still on the line and must not false-trigger,
/// however large that frame's step was.
pub(crate) fn pointer_off_glide_path(
    from: (i32, i32),
    to: (i32, i32),
    actual: (i32, i32),
) -> bool {
    let (fx, fy) = (from.0 as f64, from.1 as f64);
    let (dx, dy) = (to.0 as f64 - fx, to.1 as f64 - fy);
    let len_sq = dx * dx + dy * dy;
    let t = if len_sq > 0. {
        (((actual.0 as f64 - fx) * dx + (actual.1 as f64 - fy) * dy) / len_sq).clamp(0., 1.)
    } else {
        0.
    };
    let (px, py) = (fx + dx * t, fy + dy * t);
    (actual.0 as f64 - px).hypot(actual.1 as f64 - py)
        > crate::overlay::HUMAN_OVERRIDE_MIN_PX as f64
}

/// Human-override check between real-pointer glide frames. The
/// overlay detector cannot see this travel (our synthetic guard
/// re-baselines it), so the glide itself must yield: aborting here
/// means the click that follows never fires. Inert where there is
/// no cheap pointer read (Linux `cursor_pos_fast` is `None`, same
/// as the overlay detector); an unreadable pointer never blocks.
pub(crate) fn check_glide_human_override(from: (i32, i32), to: (i32, i32)) -> Result<()> {
    if let Some(actual) = cursor_pos_fast() {
        if pointer_off_glide_path(from, to, actual) {
            return Err(anyhow!(
                "Cancelled by user: human mouse override during pointer glide"
            ));
        }
    }
    Ok(())
}

/// After the pre-click dwell: the pointer must still be where the
/// glide left it. A user who grabbed the mouse during the dwell
/// vetoes the click; an unreadable pointer (or Linux, where the
/// fast read is inert) never blocks it.
pub(crate) fn ensure_pointer_still_at(x: i32, y: i32) -> Result<()> {
    if let Some(actual) = cursor_pos_fast() {
        let dx = actual.0 as i64 - x as i64;
        let dy = actual.1 as i64 - y as i64;
        let min = crate::overlay::HUMAN_OVERRIDE_MIN_PX;
        if dx.abs() > min || dy.abs() > min || dx * dx + dy * dy > min * min {
            return Err(anyhow!(
                "Cancelled by user: human mouse override before click"
            ));
        }
    }
    Ok(())
}

/// Drag-drop wake-up nudge: move off the drop point so the drop zone
/// registers, then return to the exact requested point before
/// release. Releasing at the nudged point drops 3px right of the
/// target — onto the neighbouring tab/control on narrow targets.
pub(crate) fn drag_drop_nudge_points(tx: i32, ty: i32) -> [(i32, i32); 2] {
    [(tx.saturating_add(3), ty), (tx, ty)]
}

/// Initial drag kick that breaks the OS drag threshold without ever
/// travelling past a short drag's own target.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn drag_drop_kick_px(distance: f64) -> f64 {
    (distance * 0.25).clamp(12.0, 24.0).min(distance.max(0.0))
}

/// Scoped cursor preservation across a multi-step batch (e.g. Blender `[click(viewport), hotkey("x"), hotkey("enter")]`).
/// Saves the user's physical OS cursor ONCE when entered, allows clicks inside the batch to keep
/// hover focus for subsequent hover-scoped hotkeys, and restores the user's exact physical cursor on drop!
pub struct BatchCursorScope {
    token: u64,
    _synthetic: SyntheticPointerGuard,
}

impl BatchCursorScope {
    pub fn enter() -> Self {
        let synthetic = SyntheticPointerGuard::enter();
        let mut guard = BATCH_CURSOR_STATE.lock();
        let token = match guard.as_mut() {
            Some((depth, _, _, token)) => {
                *depth += 1;
                *token
            }
            None => {
                let pt = platform::cursor_pos();
                take_synthetic_end();
                let token = NEXT_BATCH_TOKEN.fetch_add(1, Ordering::Relaxed);
                *guard = Some((1, pt, STOP_GENERATION.load(Ordering::Acquire), token));
                token
            }
        };
        Self { token, _synthetic: synthetic }
    }
}

impl Drop for BatchCursorScope {
    fn drop(&mut self) {
        // Only the outermost scope of *this* batch restores, and only
        // if no emergency stop happened since entry: a stop hands the
        // mouse back to the user, and a late restore would yank it
        // away again. A stale scope (its batch was cleared by a stop)
        // must not touch a newer batch's state.
        let restore_pt = {
            let mut guard = BATCH_CURSOR_STATE.lock();
            match guard.as_mut() {
                Some((depth, _, _, token)) if *token == self.token && *depth > 1 => {
                    *depth -= 1;
                    None
                }
                Some((_, pt, generation, token)) if *token == self.token => {
                    let restore = if *generation == STOP_GENERATION.load(Ordering::Acquire) {
                        *pt
                    } else {
                        None
                    };
                    *guard = None;
                    restore
                }
                _ => None,
            }
        };
        if let Some(saved) = restore_pt {
            if may_restore_cursor(saved, platform::cursor_pos(), take_synthetic_end()) {
                platform::set_cursor_pos(saved.0, saved.1);
            }
        }
    }
}

struct SyntheticPointerGuard;

impl SyntheticPointerGuard {
    fn enter() -> Self {
        SYNTHETIC_POINTER_GENERATION.fetch_add(1, Ordering::AcqRel);
        SYNTHETIC_POINTER_COUNT.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for SyntheticPointerGuard {
    fn drop(&mut self) {
        // Saturating: a guard must never underflow the refcount and
        // leave the flag stuck on for the next gesture.
        let _ = SYNTHETIC_POINTER_COUNT.try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |n| Some(n.saturating_sub(1)),
        );
        // After the count drops: a poll racing the exit either still
        // sees the guard active (and re-baselines) or sees the new
        // generation (and re-baselines). Never neither.
        SYNTHETIC_POINTER_GENERATION.fetch_add(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowAction {
    Focus,
    Minimize,
    Maximize,
    Restore,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

impl MouseButton {
    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "middle" | "mid" | "mmb" | "wheel" | "center" => Self::Middle,
            "right" | "rmb" => Self::Right,
            _ => Self::Left,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DragOptions<'a> {
    pub button: Option<MouseButton>,
    pub modifiers: Option<&'a str>,
    pub hold_ms: Option<u64>,
    pub step_ms: Option<u64>,
    pub steps: Option<i32>,
    /// Optional total timed duration (ms) for bounded eased drags (DIVE2.md §Desktop).
    pub duration_ms: Option<u64>,
    /// Easing curve for timed drags (`Linear` or `EaseInOut`).
    pub easing: EaseCurve,
    /// Use pure relative `MOUSEEVENTF_MOVE` deltas while button is held (essential for
    /// Blender/3D viewport Continuous Grab orbit, pan, zoom, and camera rotation).
    pub relative: bool,
}

/// Splits a total `(dx, dy)` drag into `steps` integer relative deltas whose exact sum equals `(dx, dy)`.
pub fn compute_relative_drag_steps(total_dx: i32, total_dy: i32, steps: i32) -> Vec<(i32, i32)> {
    compute_eased_relative_steps(total_dx, total_dy, steps, EaseCurve::Linear)
}

/// Splits `(total_dx, total_dy)` along `easing` while preserving the EXACT integer total sum.
pub fn compute_eased_relative_steps(
    total_dx: i32,
    total_dy: i32,
    steps: i32,
    easing: EaseCurve,
) -> Vec<(i32, i32)> {
    // Cap: steps is model-supplied via DragOptions; an unbounded value
    // would allocate an unbounded Vec before any platform clamp runs.
    let n = steps.clamp(1, 10_000);
    let mut out = Vec::with_capacity(n as usize);
    let mut acc_x = 0i32;
    let mut acc_y = 0i32;
    for i in 1..=n {
        let u = easing.eval(i as f64 / n as f64);
        let target_x = if i == n {
            total_dx
        } else {
            ((total_dx as f64) * u).round() as i32
        };
        let target_y = if i == n {
            total_dy
        } else {
            ((total_dy as f64) * u).round() as i32
        };
        out.push((coord_delta(target_x, acc_x), coord_delta(target_y, acc_y)));
        acc_x = target_x;
        acc_y = target_y;
    }
    out
}

pub fn mouse_drag(window: isize, fx: i32, fy: i32, tx: i32, ty: i32) -> Result<()> {
    mouse_drag_ext(window, fx, fy, tx, ty, &DragOptions::default())
}

/// Full-featured Win32 hardware hold-and-drag supporting Left/Middle/Right buttons, modifier
/// keys (`shift`, `ctrl`, `alt`), frame-paced holds, and Continuous-Grab-safe relative motion
/// (critical for Blender 3D Viewport orbit/pan/zoom and gizmo manipulation).
pub fn mouse_drag_ext(
    window: isize,
    fx: i32,
    fy: i32,
    tx: i32,
    ty: i32,
    opts: &DragOptions<'_>,
) -> Result<()> {
    mouse_drag_ext_tracked(window, fx, fy, tx, ty, opts, None)
}

pub fn mouse_drag_ext_tracked(
    window: isize,
    fx: i32,
    fy: i32,
    tx: i32,
    ty: i32,
    opts: &DragOptions<'_>,
    cursor: Option<&crate::CursorAnimator>,
) -> Result<()> {
    mouse_drag_cancellable(window, fx, fy, tx, ty, opts, cursor, || false)
}

/// Full Windows OLE-compatible drag-and-drop across the same window OR two different windows
/// (e.g. grabbing a document from File Explorer and dropping it into Google Drive / Discord in
/// Chrome/Dia — even when both windows are overlapping/maximized!).
///
/// Raises `dst_hwnd` with `SWP_NOACTIVATE` *after* crossing Windows' `SM_CXDRAG` threshold so
/// Explorer keeps OLE `DoDragDrop` capture active while the destination window receives clean
/// `DragEnter`/`DragOver`/`Drop` events!
pub fn mouse_drag_drop(
    src_hwnd: isize,
    fx: i32,
    fy: i32,
    dst_hwnd: Option<isize>,
    tx: i32,
    ty: i32,
) -> Result<()> {
    mouse_drag_drop_tracked(src_hwnd, fx, fy, dst_hwnd, tx, ty, None)
}

/// Draws one or more multi-point freehand strokes or smooth Catmull-Rom curves on a canvas
/// (MS Paint, Excalidraw, Krita, Figma, etc.) inside a single atomic cursor-preserving batch.
pub fn mouse_draw_strokes(
    window: isize,
    strokes: &[Vec<(i32, i32)>],
    smooth: bool,
) -> Result<usize> {
    mouse_draw_strokes_tracked(window, strokes, smooth, None)
}

/// Partial-draw honesty: a failure or cancellation after some strokes
/// landed must say how many of how many are already on the canvas, or
/// the planner retries the whole batch and double-draws the completed
/// strokes. Zero drawn keeps the bare cause (nothing to protect).
pub(crate) fn draw_partial_error(drawn: usize, total: usize, cause: anyhow::Error) -> anyhow::Error {
    if drawn == 0 {
        cause
    } else {
        anyhow!(
            "Drew {drawn} of {total} stroke(s) before failing; those {drawn} stroke(s) are \
             already on the canvas — do not redraw them; the interrupted stroke may be partially \
             drawn, so inspect before retrying the remaining {} stroke(s). \
             Cause: {cause:#}",
            total.saturating_sub(drawn)
        )
    }
}

/// Partial double-click honesty: the first click already landed, so
/// a failure on the second must never read as "nothing happened" —
/// a blind retry of the double-click delivers a third click
/// (triple-click: select paragraph / open-and-close).
pub(crate) fn click_partial_error(completed: usize, total: usize, cause: anyhow::Error) -> anyhow::Error {
    if completed == 0 {
        cause
    } else {
        anyhow!(
            "Click {completed} of {total} already landed before failing; do not retry as a \
             {total}-click — inspect first, then send only the remaining click if still needed. \
             Cause: {cause:#}"
        )
    }
}

/// Partial typing honesty: characters before the failure are already
/// in the field; a whole-string retry duplicates the prefix.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn type_partial_error(typed: usize, total: usize, cause: anyhow::Error) -> anyhow::Error {
    if typed == 0 {
        cause
    } else {
        anyhow!(
            "Typed {typed} of {total} character(s) before failing; that prefix is already in \
             the field — do not retype the whole string. Cause: {cause:#}"
        )
    }
}

/// End-of-batch verdict: skipped invalid strokes make the batch a
/// partial success, which must never surface as a plain Ok the
/// planner reads as "all strokes drawn".
pub(crate) fn draw_finish(drawn: usize, total: usize, skipped: usize) -> Result<usize> {
    if drawn == 0 {
        return Err(anyhow!("no valid strokes (>= 2 points) to draw; drew 0 of {total} stroke(s)"));
    }
    if skipped > 0 {
        return Err(anyhow!(
            "Drew {drawn} of {total} stroke(s); {skipped} invalid stroke(s) (< 2 points) were \
             skipped and not drawn. The {drawn} drawn stroke(s) are already on the canvas — \
             do not redraw them."
        ));
    }
    Ok(drawn)
}

pub fn mouse_draw_strokes_tracked(
    window: isize,
    strokes: &[Vec<(i32, i32)>],
    smooth: bool,
    cursor: Option<&crate::CursorAnimator>,
) -> Result<usize> {
    for stroke in strokes {
        for pair in stroke.windows(2) {
            ensure_segment_not_own_window(pair[0], pair[1])?;
        }
        if let Some(&(x, y)) = stroke.first() {
            ensure_point_not_own_window(x, y)?;
        }
    }
    draw_paced(window, strokes, smooth, cursor, false, || false)
}

/// Subdivides a polyline so consecutive points are spaced at most `max_step_px` apart.
/// Hard bound on resampled stroke vertices. Points are model-supplied
/// and every vertex becomes a synthetic input event (one SendInput
/// packet per stroke on Windows): an unbounded polyline allocated an
/// unbounded packet and held the button for its whole length with no
/// cancellation point. Past the bound the spacing grows instead, so
/// shape and endpoints survive and only vertex density drops.
pub(crate) const MAX_STROKE_POINTS: usize = 8192;

fn bounded_step_px(pts: &[(i32, i32)], requested: f64) -> f64 {
    // NaN/inf spacing from a model must not poison the subdivision
    // count (`as usize` of NaN is 0, of inf is usize::MAX).
    let step = if requested.is_finite() { requested.max(4.0) } else { 4.0 };
    let total: f64 = pts
        .windows(2)
        .map(|w| coord_distance(w[0].0, w[0].1, w[1].0, w[1].1))
        .sum();
    step.max(total / MAX_STROKE_POINTS as f64)
}

/// Uniformly decimate an over-long point list to the stroke bound,
/// endpoints exact. Spacing alone cannot bound output: 100k points
/// 1px apart each emit their segment endpoint however large the
/// spacing grows.
fn decimate(pts: &[(i32, i32)]) -> std::borrow::Cow<'_, [(i32, i32)]> {
    if pts.len() <= MAX_STROKE_POINTS {
        return std::borrow::Cow::Borrowed(pts);
    }
    let stride = pts.len().div_ceil(MAX_STROKE_POINTS);
    let mut out: Vec<(i32, i32)> = pts.iter().step_by(stride).copied().collect();
    if out.last() != pts.last() {
        out.push(*pts.last().expect("non-empty"));
    }
    std::borrow::Cow::Owned(out)
}

pub fn subdivide_polyline(pts: &[(i32, i32)], max_step_px: f64) -> Vec<(i32, i32)> {
    if pts.len() < 2 {
        return pts.to_vec();
    }
    let pts = &decimate(pts);
    let step_px = bounded_step_px(pts, max_step_px);
    let mut out = Vec::with_capacity(pts.len().min(MAX_STROKE_POINTS));
    out.push(pts[0]);
    for win in pts.windows(2) {
        let (x0, y0) = win[0];
        let (x1, y1) = win[1];
        let dist = coord_distance(x0, y0, x1, y1);
        let n = ((dist / step_px).ceil() as usize).clamp(1, 80);
        for i in 1..=n {
            let t = i as f64 / n as f64;
            let ix = coord_lerp(x0, x1, t);
            let iy = coord_lerp(y0, y1, t);
            if out.last().copied() != Some((ix, iy)) {
                out.push((ix, iy));
            }
        }
    }
    // Per-segment ceil can overshoot the spacing bound by up to one
    // vertex per segment; decimation makes the bound strict.
    decimate(&out).into_owned()
}

/// Smooth centripetal Catmull-Rom spline resampling for organic Paint/canvas strokes (clouds,
/// birds, hills, trees, waves, handwriting).
pub fn catmull_rom_resample(pts: &[(i32, i32)], spacing_px: f64) -> Vec<(i32, i32)> {
    if pts.len() < 3 {
        return subdivide_polyline(pts, spacing_px);
    }
    let decimated = decimate(pts);
    let pts = &decimated;
    let step_px = bounded_step_px(pts, spacing_px);
    let mut out = Vec::with_capacity(pts.len().min(MAX_STROKE_POINTS));
    out.push(pts[0]);
    let n = pts.len();
    for i in 0..(n - 1) {
        let p0 = if i == 0 { pts[0] } else { pts[i - 1] };
        let p1 = pts[i];
        let p2 = pts[i + 1];
        let p3 = if i + 2 >= n { pts[n - 1] } else { pts[i + 2] };
        let chord = coord_distance(p1.0, p1.1, p2.0, p2.1);
        // No per-segment floor: 100k tiny segments at a floor of 4
        // would emit 400k vertices past the stroke bound. Short
        // chords need one sample; long ones subdivide by spacing.
        let floor = if n <= 64 { 4 } else { 1 };
        let segs = ((chord / step_px).ceil() as usize).clamp(floor, 32);
        for s in 1..=segs {
            let t = s as f64 / segs as f64;
            let t2 = t * t;
            let t3 = t2 * t;
            let eval = |a: i32, b: i32, c: i32, d: i32| -> i32 {
                // Widen first: `-a as f64` negates the i32 (overflow at MIN).
                let (a, b, c, d) = (a as f64, b as f64, c as f64, d as f64);
                let v = 0.5
                    * ((2.0 * b)
                        + (-a + c) * t
                        + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2
                        + (-a + 3.0 * b - 3.0 * c + d) * t3);
                v.round() as i32
            };
            let pt = (eval(p0.0, p1.0, p2.0, p3.0), eval(p0.1, p1.1, p2.1, p3.1));
            if out.last().copied() != Some(pt) {
                out.push(pt);
            }
        }
    }
    decimate(&out).into_owned()
}

/// Generates a closed smooth circle/ellipse polyline around `(cx, cy)`.
pub fn generate_ellipse_points(cx: i32, cy: i32, rx: i32, ry: i32, segments: usize) -> Vec<(i32, i32)> {
    let segs = segments.clamp(12, 96);
    (0..=segs)
        .map(|i| {
            let theta = 2.0 * std::f64::consts::PI * (i as f64) / (segs as f64);
            (
                (cx as f64 + (rx as f64) * theta.cos()).round() as i32,
                (cy as f64 + (ry as f64) * theta.sin()).round() as i32,
            )
        })
        .collect()
}

/// Generates an arc polyline from `start_deg` to `end_deg` (0° = right, 90° = down, -90° = up).
pub fn generate_arc_points(
    cx: i32,
    cy: i32,
    rx: i32,
    ry: i32,
    start_deg: f64,
    end_deg: f64,
    segments: usize,
) -> Vec<(i32, i32)> {
    let segs = segments.clamp(6, 72);
    let a0 = start_deg.to_radians();
    let a1 = end_deg.to_radians();
    (0..=segs)
        .map(|i| {
            let theta = a0 + (a1 - a0) * (i as f64) / (segs as f64);
            (
                (cx as f64 + (rx as f64) * theta.cos()).round() as i32,
                (cy as f64 + (ry as f64) * theta.sin()).round() as i32,
            )
        })
        .collect()
}

/// Generates a closed N-pointed star polyline around `(cx, cy)`.
pub fn generate_star_points(cx: i32, cy: i32, r_outer: i32, r_inner: i32, tips: usize) -> Vec<(i32, i32)> {
    let n = tips.clamp(3, 16);
    let total = n * 2;
    let mut pts = Vec::with_capacity(total + 1);
    for i in 0..=total {
        let r = if i % 2 == 0 { r_outer as f64 } else { r_inner as f64 };
        let theta = -std::f64::consts::FRAC_PI_2 + std::f64::consts::PI * (i as f64) / (n as f64);
        pts.push((
            (cx as f64 + r * theta.cos()).round() as i32,
            (cy as f64 + r * theta.sin()).round() as i32,
        ));
    }
    pts
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_mouse_buttons_and_exact_relative_drag_deltas() {
        assert_eq!(MouseButton::from_str_loose("middle"), MouseButton::Middle);
        assert_eq!(MouseButton::from_str_loose("MMB"), MouseButton::Middle);
        assert_eq!(MouseButton::from_str_loose("wheel"), MouseButton::Middle);
        assert_eq!(MouseButton::from_str_loose("right"), MouseButton::Right);
        assert_eq!(MouseButton::from_str_loose("left"), MouseButton::Left);

        let steps = compute_relative_drag_steps(247, -113, 30);
        assert_eq!(steps.len(), 30);
        let sum_x: i32 = steps.iter().map(|p| p.0).sum();
        let sum_y: i32 = steps.iter().map(|p| p.1).sum();
        assert_eq!((sum_x, sum_y), (247, -113));
    }

    #[test]
    fn generates_smooth_curves_ellipses_and_stars_for_paint() {
        let curve = catmull_rom_resample(&[(100, 100), (150, 60), (200, 100), (250, 60)], 10.0);
        assert!(curve.len() >= 15);
        assert_eq!(curve.first().copied(), Some((100, 100)));
        assert_eq!(curve.last().copied(), Some((250, 60)));

        let oval = generate_ellipse_points(500, 500, 80, 60, 24);
        assert_eq!(oval.len(), 25);
        assert_eq!(oval.first(), oval.last());

        let star = generate_star_points(500, 500, 60, 25, 5);
        assert_eq!(star.len(), 11);
        assert_eq!(star.first(), star.last());
    }

    #[test]
    fn eased_relative_steps_preserve_exact_total_and_pointer_guard_blocks_independent_mode() {
        let steps = compute_eased_relative_steps(317, -149, 28, EaseCurve::EaseInOut);
        assert_eq!(steps.len(), 28);
        assert_eq!(steps.iter().map(|p| p.0).sum::<i32>(), 317);
        assert_eq!(steps.iter().map(|p| p.1).sum::<i32>(), -149);
        assert_eq!(EaseCurve::from_str_loose("ease_in_out"), EaseCurve::EaseInOut);

        assert!(ensure_foreground_pointer_allowed(true, "drag").is_err());
        assert!(ensure_foreground_pointer_allowed(false, "drag").is_ok());

        // Registry tracking + emergency release leaves zero held inputs.
        // Nested registrations of the same input are each tracked: the
        // inner release must not untrack the outer hold (emergency Stop
        // would miss it), and a stale guard dropping after an emergency
        // release must not untrack a newer gesture's same input.
        let shift = if cfg!(windows) { 0x10 } else { 56 };
        let outer_key = track_key_down(shift);
        let inner_key = track_key_down(shift);
        let outer_btn = track_button_down(MouseButton::Middle);
        let inner_btn = track_button_down(MouseButton::Middle);
        assert_eq!(held_inputs_count(), (2, 2));
        assert!(untrack_key(inner_key));
        assert!(untrack_button(inner_btn));
        assert_eq!(held_inputs_count(), (1, 1), "outer hold still tracked");
        let released = emergency_release_all_inputs();
        assert_eq!(released, (1, 1), "one up per distinct input");
        assert_eq!(held_inputs_count(), (0, 0));
        assert!(!untrack_key(outer_key), "already emergency-released");
        assert!(!untrack_button(outer_btn));
        let fresh_key = track_key_down(shift);
        assert!(!untrack_key(outer_key), "stale token cannot untrack the fresh hold");
        assert_eq!(held_inputs_count(), (1, 0));
        assert!(untrack_key(fresh_key));
    }
    #[test]
    fn own_window_registry_blocks_coordinate_presses_on_our_ui() {
        // Far-offscreen coords: the registry is process-global and
        // other tests must never see these rects.
        let notch = register_own_window(
            "Dynamic Notch", OwnWindowRect::from_xywh(1_000_000, -500_000, 400, 60), true);
        let caption = register_own_window(
            "BUA Dive Answer", OwnWindowRect::from_xywh(1_000_000, -499_000, 800, 120), false);
        // Interactive surface blocks, edges exclusive right/bottom.
        assert_eq!(own_window_at(1_000_200, -499_970).as_deref(), Some("Dynamic Notch"));
        assert!(ensure_point_not_own_window(1_000_200, -499_970)
            .unwrap_err().to_string().contains("self_target"));
        assert!(ensure_point_not_own_window(1_000_400, -499_970).is_ok(), "right edge outside");
        assert!(ensure_point_not_own_window(1_000_200, -499_940).is_ok(), "bottom edge outside");
        // Click-through caption never blocks the app underneath.
        assert!(ensure_point_not_own_window(1_000_400, -498_940).is_ok());
        // Hidden notch does not block; moved notch blocks at new home only.
        set_own_window_visible(notch, false);
        assert!(ensure_point_not_own_window(1_000_200, -499_970).is_ok());
        update_own_window_rect(notch, OwnWindowRect::from_xywh(1_002_000, -500_000, 400, 60));
        assert!(ensure_point_not_own_window(1_000_200, -499_970).is_ok(), "old home clear");
        assert!(ensure_point_not_own_window(1_002_200, -499_970).is_err(), "new home blocks");
        // Drag crossing with both endpoints clear still blocks;
        // a path missing the rect passes.
        assert!(ensure_segment_not_own_window((1_001_900, -499_970), (1_002_500, -499_970)).is_err());
        assert!(ensure_segment_not_own_window((1_001_900, -499_900), (1_002_500, -499_900)).is_ok());
        // Unregistered surfaces stop blocking.
        unregister_own_window(notch);
        unregister_own_window(caption);
        assert!(ensure_point_not_own_window(1_002_200, -499_970).is_ok());
    }

    #[test]
    fn cursor_restore_only_while_still_at_synthetic_end() {
        assert!(at_synthetic_end((100, 200), (100, 200)));
        assert!(at_synthetic_end((102, 198), (100, 200)), "within 2px");
        assert!(!at_synthetic_end((103, 200), (100, 200)), "user moved it");
        assert!(!at_synthetic_end((100, 190), (100, 200)));
        let saved = (10, 10);
        assert!(may_restore_cursor(saved, Some((101, 200)), Some((100, 200))));
        assert!(!may_restore_cursor(saved, Some((400, 200)), Some((100, 200))));
        // Never restore blind: unreadable pointer, or a pointer that
        // moved during a hotkey-only batch (no synthetic end), is the
        // user taking their mouse back.
        assert!(!may_restore_cursor(saved, None, Some((100, 200))));
        assert!(!may_restore_cursor(saved, Some((400, 200)), None));
        assert!(may_restore_cursor(saved, Some((11, 10)), None), "never moved");
    }

    #[test]
    fn glide_path_travels_visibly_and_lands_exactly() {
        assert_eq!(&*glide_path_mode((100, 100), (101, 100), false), &[(101, 100)]);
        // Realtime teleports in one frame, however far.
        assert_eq!(&*glide_path_mode((0, 0), (1600, 900), true), &[(1600, 900)]);
        let path = glide_path_mode((0, 0), (1600, 900), false);
        // Visible travel: enough eased frames that the paced total
        // lands in the 220-450ms band (the old 24-54ms was a flicker).
        let paced_ms = (path.len() as u64 - 1) * GLIDE_STEP_MS;
        assert!(
            (crate::overlay::MIN_VISIBLE_GLIDE_MS..=crate::overlay::MAX_GLIDE_MS)
                .contains(&paced_ms),
            "paced travel {paced_ms}ms from {} frames",
            path.len()
        );
        assert_eq!(path.last().copied(), Some((1600, 900)));
        assert!(path.windows(2).all(|w| w[0] != w[1]), "no duplicate frames");
        assert!(
            path.windows(2).all(|w| w[1].0 >= w[0].0 && w[1].1 >= w[0].1),
            "monotonic progress, no backtracking"
        );
        // Negative multi-monitor travel lands exactly too.
        let path = glide_path_mode((500, 500), (-1200, -800), false);
        assert_eq!(path.last().copied(), Some((-1200, -800)));
        assert!(path.windows(2).all(|w| w[1].0 <= w[0].0 && w[1].1 <= w[0].1));
        // Extreme coordinates must not overflow the delta arithmetic.
        let path = glide_path_mode((i32::MIN + 5, 0), (i32::MAX - 5, 0), false);
        assert_eq!(path.last().copied(), Some((i32::MAX - 5, 0)));
        // Stack-bounded at every distance: no per-click allocation.
        for d in [0, 3, 50, 440, 1100, 4000, 100_000] {
            let path = glide_path_mode((0, 0), (d, d / 2), false);
            assert!(path.len() <= 40 && path.last().copied() == Some((d, d / 2)));
        }
        // Short hop still travels visibly; longer hop takes longer.
        let short = glide_path_mode((0, 0), (120, 90), false);
        let long = glide_path_mode((0, 0), (1600, 900), false);
        assert!(short.len() >= 12, "short hop frames: {}", short.len());
        assert!(long.len() > short.len());
    }

    #[test]
    fn utf16_class_names_compare_without_allocating() {
        let shell: Vec<u16> = "Shell_TrayWnd".encode_utf16().collect();
        assert!(utf16_eq_ascii(&shell, "Shell_TrayWnd"));
        assert!(!utf16_eq_ascii(&shell, "Shell_TrayWn"));
        assert!(!utf16_eq_ascii(&shell, "shell_traywnd"));
        assert!(!utf16_eq_ascii(&[], "Progman"));
        assert!(utf16_eq_ascii(&[], ""));
    }

    #[test]
    fn double_click_gap_counts_revalidation_and_held_token_tracks_stop() {
        assert_eq!(double_click_gap_remaining_ms(0), DOUBLE_CLICK_GAP_MS);
        assert_eq!(double_click_gap_remaining_ms(25), DOUBLE_CLICK_GAP_MS - 25);
        assert_eq!(double_click_gap_remaining_ms(10_000), 0);
        let token = track_button_down(MouseButton::Left);
        assert!(button_still_held(token));
        assert!(untrack_button(token));
        assert!(!button_still_held(token), "drained token = gesture stopped");
    }

    #[test]
    fn click_state_counts_up_for_double_click_and_tap_restore_never_masks_the_tap() {
        // macOS derives double-click from the event clickState field,
        // not timing: a second press stamped 1 is a second single.
        assert_eq!(click_state(0), 1);
        assert_eq!(click_state(1), 2);
        // Windows touch tap: promotion moved the cursor to the tap
        // point -> restore the user's point; cursor still at the
        // pre-tap point -> promotion may still land, keep waiting
        // until the deadline; user moved it elsewhere, or the read
        // failed -> leave it, and never turn a landed tap into an
        // error the caller retries as a second tap.
        let (before, target) = ((10, 10), (500, 300));
        assert_eq!(tap_restore_decision(Some((501, 299)), before, target, false), TapRestore::Restore);
        assert_eq!(tap_restore_decision(Some(before), before, target, false), TapRestore::Wait);
        assert_eq!(tap_restore_decision(Some(before), before, target, true), TapRestore::Leave);
        assert_eq!(tap_restore_decision(Some((900, 900)), before, target, false), TapRestore::Leave);
        assert_eq!(tap_restore_decision(None, before, target, false), TapRestore::Leave);
    }

    #[test]
    fn glide_pacing_sleeps_between_frames_not_after_arrival() {
        // The caller's hover dwell covers arrival; sleeping after the
        // final glide frame only delays every click.
        assert_eq!(glide_step_sleep_ms(0, 1), 0);
        assert_eq!(glide_step_sleep_ms(0, 4), GLIDE_STEP_MS);
        assert_eq!(glide_step_sleep_ms(2, 4), GLIDE_STEP_MS);
        assert_eq!(glide_step_sleep_ms(3, 4), 0);
    }

    #[test]
    fn click_dwell_presents_in_visible_mode_and_is_minimal_in_realtime() {
        assert_eq!(click_hover_dwell_ms_for(false), crate::overlay::GLIDE_DWELL_MS);
        assert!(click_hover_dwell_ms_for(false) >= 100, "settled dwell before click");
        assert_eq!(click_hover_dwell_ms_for(true), CLICK_HOVER_DWELL_MIN_MS);
    }

    #[test]
    fn human_grab_off_the_glide_path_vetoes_but_lag_does_not() {
        let (from, to) = ((0, 0), (1000, 0));
        // On the path (lagging a frame, or ahead): ours, no veto.
        assert!(!pointer_off_glide_path(from, to, (0, 0)));
        assert!(!pointer_off_glide_path(from, to, (120, 0)));
        assert!(!pointer_off_glide_path(from, to, (1000, 0)));
        // Within the threshold off-path is jitter/resting hand.
        assert!(!pointer_off_glide_path(from, to, (500, 40)));
        // Grabbed and pulled away mid-travel: veto.
        assert!(pointer_off_glide_path(from, to, (500, 41)));
        assert!(pointer_off_glide_path(from, to, (500, -200)));
        // Past either end of the segment counts from the endpoint.
        assert!(pointer_off_glide_path(from, to, (-100, 0)));
        assert!(pointer_off_glide_path(from, to, (1100, 0)));
        // Diagonal path, extreme coordinates: no overflow, no veto on-line.
        assert!(!pointer_off_glide_path(
            (i32::MIN + 5, i32::MIN + 5),
            (i32::MAX - 5, i32::MAX - 5),
            (0, 0)
        ));
    }

    #[test]
    fn drag_drop_releases_at_the_requested_point_and_kick_never_overshoots() {
        // The nudge that wakes the drop zone must return to the exact
        // requested point before release: releasing 3px right drops
        // onto the neighbouring tab/control on narrow targets.
        assert_eq!(drag_drop_nudge_points(500, 300), [(503, 300), (500, 300)]);
        assert_eq!(drag_drop_nudge_points(i32::MAX, 0)[0].0, i32::MAX);
        // A short drag's kick must not travel past its own target.
        assert!(drag_drop_kick_px(8.0) <= 8.0);
        assert!(drag_drop_kick_px(10_000.0) <= 24.0);
        assert!(drag_drop_kick_px(100.0) >= 12.0);
    }

    #[test]
    fn extreme_coordinates_never_overflow_drag_math() {
        // tx - fx at opposite extremes: clamped delta, finite distance,
        // interpolation lands on both endpoints and the midpoint.
        assert_eq!(coord_delta(i32::MAX, i32::MIN), i32::MAX);
        assert_eq!(coord_delta(i32::MIN, i32::MAX), i32::MIN);
        assert_eq!(coord_delta(500, 200), 300);
        assert!(coord_distance(i32::MIN, i32::MIN, i32::MAX, i32::MAX).is_finite());
        assert_eq!(coord_lerp(i32::MIN, i32::MAX, 0.0), i32::MIN);
        assert_eq!(coord_lerp(i32::MIN, i32::MAX, 1.0), i32::MAX);
        assert_eq!(coord_lerp(i32::MIN, i32::MAX, 0.5), -1); // exact midpoint is -0.5
        assert!(at_synthetic_end((i32::MAX, 0), (i32::MAX - 1, 0)));
        assert!(!at_synthetic_end((i32::MAX, 0), (i32::MIN, 0)));
        // Steps are model-supplied: capped, exact sum preserved.
        let steps = compute_eased_relative_steps(i32::MAX, i32::MIN, i32::MAX, EaseCurve::EaseInOut);
        assert_eq!(steps.len(), 10_000);
        assert_eq!(steps.iter().map(|s| s.0 as i64).sum::<i64>(), i32::MAX as i64);
        assert_eq!(steps.iter().map(|s| s.1 as i64).sum::<i64>(), i32::MIN as i64);
        // Polyline subdivision / spline across extremes stay in range
        // and end exactly at the target.
        let sub = subdivide_polyline(&[(i32::MIN, 0), (i32::MAX, 0)], 8.0);
        assert_eq!(sub.last().copied(), Some((i32::MAX, 0)));
        let spline = catmull_rom_resample(&[(i32::MIN, i32::MIN), (0, 0), (i32::MAX, i32::MAX)], 8.0);
        assert_eq!(spline.last().copied(), Some((i32::MAX, i32::MAX)));
    }

        #[test]
    fn synthetic_pointer_generation_bumps_on_enter_and_exit() {
        // The override detector's synthetic-end re-baseline keys off
        // this: a gesture that starts or ends after its baseline
        // sample must change the generation, nested or not.
        let before = synthetic_pointer_generation();
        let outer = SyntheticPointerGuard::enter();
        let entered = synthetic_pointer_generation();
        assert!(entered > before, "enter bumps");
        {
            let _inner = SyntheticPointerGuard::enter();
            assert!(synthetic_pointer_generation() > entered, "nested enter bumps");
        }
        let inner_exit = synthetic_pointer_generation();
        drop(outer);
        assert!(synthetic_pointer_generation() > inner_exit, "exit bumps");
    }

    #[test]
    fn pointer_snapshot_discards_position_raced_by_synthetic_gesture() {
        // Sampling-order hole: the overlay read the pointer
        // position first and the synthetic generation second, so a
        // whole synthetic gesture (enter, travel, exit) completing
        // between the two reads paired the stale pre-gesture
        // position with the post-gesture generation. The detector
        // re-baselined to the stale point, then read the synthetic
        // end point on the next poll as a >=40px human override.
        // A raced snapshot must discard the position instead.
        let (pos, _active, _generation) = pointer_snapshot_with(|| {
            drop(SyntheticPointerGuard::enter());
            Some((100, 100)) // stale pre-gesture position
        });
        assert_eq!(pos, None, "raced position must not pair with the new generation");
    }

    #[test]
    fn synthetic_pointer_flag_is_refcounted() {
        assert!(!is_synthetic_pointer_active());
        let outer = SyntheticPointerGuard::enter();
        {
            let _inner = SyntheticPointerGuard::enter();
            assert!(is_synthetic_pointer_active());
        }
        assert!(is_synthetic_pointer_active(), "inner drop must not clear the outer gesture");
        drop(outer);
        assert!(!is_synthetic_pointer_active());
    }

    #[test]
    fn huge_polylines_resample_bounded_and_keep_endpoints() {
        // 100k model points: output stays bounded, endpoints exact,
        // and NaN/inf spacing cannot poison the subdivision count.
        let pts: Vec<(i32, i32)> = (0..100_000).map(|i| (i, i % 97)).collect();
        for spacing in [8.0, f64::NAN, f64::INFINITY, -1.0] {
            let sub = subdivide_polyline(&pts, spacing);
            assert!(sub.len() <= MAX_STROKE_POINTS + pts.len().min(2) + 2, "{} at {spacing}", sub.len());
            assert_eq!(sub.first().copied(), Some((0, 0)));
            assert_eq!(sub.last().copied(), Some((99_999, 99_999 % 97)));
            let spline = catmull_rom_resample(&pts, spacing);
            assert!(spline.len() <= MAX_STROKE_POINTS + 2, "{} at {spacing}", spline.len());
            assert_eq!(spline.last().copied(), Some((99_999, 99_999 % 97)));
        }
        // Ordinary strokes keep their density.
        let curve = catmull_rom_resample(&[(100, 100), (150, 60), (200, 100), (250, 60)], 10.0);
        assert!(curve.len() >= 15);
    }

    #[test]
    fn split_combo_normalizes_w3c_arrow_and_navigation_aliases() {
        assert_eq!(split_combo("arrowleft").unwrap(), vec!["left"]);
        assert_eq!(split_combo("ArrowRight").unwrap(), vec!["right"]);
        assert_eq!(split_combo("ctrl+arrow_up").unwrap(), vec!["ctrl", "up"]);
        assert_eq!(split_combo("shift+arrowdown").unwrap(), vec!["shift", "down"]);
        assert_eq!(split_combo("spacebar").unwrap(), vec!["space"]);
        assert_eq!(split_combo("ctrl+page_down").unwrap(), vec!["ctrl", "pagedown"]);
    }
}

/// Normalizes common W3C/LLM key aliases (`arrowleft`, `arrow_up`, `spacebar`, `page_down`)
/// into the canonical short key names supported on Windows, macOS, and Linux.
fn normalize_key_alias(raw: &str) -> String {
    match raw {
        "arrowleft" | "arrow_left" | "leftarrow" => "left".to_string(),
        "arrowright" | "arrow_right" | "rightarrow" => "right".to_string(),
        "arrowup" | "arrow_up" | "uparrow" => "up".to_string(),
        "arrowdown" | "arrow_down" | "downarrow" => "down".to_string(),
        "spacebar" => "space".to_string(),
        "page_up" => "pageup".to_string(),
        "page_down" => "pagedown".to_string(),
        other => other.to_string(),
    }
}

/// Splits `"ctrl+shift+["` or `"ctrl++"` into normalized lowercase key names.
fn split_combo(combo: &str) -> Result<Vec<String>> {
    let trimmed = combo.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty hotkey"));
    }
    let mut parts: Vec<String> = Vec::new();
    if trimmed == "+" {
        parts.push("+".to_string());
    } else if let Some(prefix) = trimmed.strip_suffix("++") {
        for p in prefix
            .split('+')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            parts.push(normalize_key_alias(&p));
        }
        parts.push("+".to_string());
    } else {
        for p in trimmed
            .split('+')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            parts.push(normalize_key_alias(&p));
        }
    }
    if parts.is_empty() {
        return Err(anyhow!("empty hotkey"));
    }
    Ok(parts)
}

pub fn focus_window_by_hwnd(hwnd_raw: isize) -> Result<()> {
    manage_window_hwnd(hwnd_raw, WindowAction::Focus)
}

#[cfg(test)]
mod draw_partial_tests {
    use super::*;

    #[test]
    fn partial_draw_reports_completed_count_and_skips_never_read_as_full() {
        let err = draw_partial_error(2, 5, anyhow!("Drawing cancelled")).to_string();
        assert!(err.contains("Drew 2 of 5"), "{err}");
        assert!(err.contains("do not redraw"), "{err}");
        assert!(err.contains("remaining 3"), "{err}");
        // Nothing drawn: bare cause, no invented progress.
        assert_eq!(draw_partial_error(0, 5, anyhow!("boom")).to_string(), "boom");
        // Same honesty for a half-landed double-click / typed prefix.
        let err = click_partial_error(1, 2, anyhow!("window moved")).to_string();
        assert!(err.contains("1 of 2") && err.contains("do not retry"), "{err}");
        assert_eq!(click_partial_error(0, 2, anyhow!("boom")).to_string(), "boom");
        let err = type_partial_error(7, 20, anyhow!("blocked")).to_string();
        assert!(err.contains("7 of 20") && err.contains("do not retype"), "{err}");
        assert_eq!(type_partial_error(0, 20, anyhow!("boom")).to_string(), "boom");
        assert_eq!(draw_finish(5, 5, 0).unwrap(), 5);
        let err = draw_finish(3, 5, 2).unwrap_err().to_string();
        assert!(err.contains("Drew 3 of 5") && err.contains("2 invalid"), "{err}");
        assert!(draw_finish(0, 2, 2).unwrap_err().to_string().contains("drew 0 of 2"));
    }
}
