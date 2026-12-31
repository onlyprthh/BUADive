#[path = "wayland.rs"]
mod wayland;
use super::*;
use crate::screenshot::DESKTOP;
use anyhow::{anyhow, bail, ensure};
use serde_json::json;
use std::time::{Duration, Instant};
use wayland::Event;

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms))
}
fn require_access() -> Result<()> {
    ensure!(confirm_dialog_hwnd() == 0, "Confirmation pending");
    Ok(())
}
fn parse_keys(combo: &str) -> Result<Vec<u16>> {
    DESKTOP.call(json!(["keys", split_combo(combo)?]))
}
pub(super) fn cursor_pos() -> Option<(i32, i32)> {
    DESKTOP.call(json!(["position"])).ok().flatten()
}

/// Inert on Linux: the only pointer read is a desktop-helper IPC
/// round-trip, far too costly to poll per glide frame. Returning
/// `None` keeps the human-override detector from ever firing here
/// rather than taxing every glide (or guessing from stale data).
pub(super) fn cursor_pos_fast() -> Option<(i32, i32)> {
    None
}
pub(super) fn set_cursor_pos(x: i32, y: i32) {
    let _ = move_to(x, y);
}
fn move_to(x: i32, y: i32) -> Result<()> {
    require_access()?;
    if wayland::send(Event::Absolute(x, y))? {
        return Ok(());
    }
    DESKTOP.call(json!(["move", x, y]))
}
fn key_event(key: u16, down: bool) -> Result<()> {
    if wayland::send(Event::Key(key, down))? {
        return Ok(());
    }
    DESKTOP.call(json!(["key", key, down]))
}
fn button_event(btn: MouseButton, down: bool) -> Result<()> {
    let code = match btn {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
    };
    if wayland::send(Event::Button([0, 272, 274, 273][code], down))? {
        return Ok(());
    }
    DESKTOP.call(json!(["button", code, down]))
}
pub(super) fn release(keys: &[u16], buttons: &[MouseButton]) {
    for &b in buttons.iter().rev() {
        let _ = button_event(b, false);
    }
    for &k in keys.iter().rev() {
        let _ = key_event(k, false);
    }
}
#[derive(Default)]
struct HeldKeys(Vec<(u64, u16)>);
impl HeldKeys {
    fn press(keys: Vec<u16>) -> Result<Self> {
        let mut held = Self::default();
        for k in keys {
            require_access()?;
            if k == 1 {
                hold_synthetic_escape(450);
            }
            // Tracked (tokenised) before the down is sent, so a partial
            // failure still releases, and emergency Stop can find it.
            let token = track_key_down(k);
            held.0.push((token, k));
            key_event(k, true)?;
            if matches!(k, 29 | 42 | 54 | 56 | 97 | 125 | 126) {
                pause(10);
            }
        }
        Ok(held)
    }
}
impl Drop for HeldKeys {
    fn drop(&mut self) {
        // Only registrations emergency release has not already drained
        // get an up here; a stale up could release a newer gesture.
        let keys: Vec<u16> = self
            .0
            .iter()
            .filter(|&&(token, _)| untrack_key(token))
            .map(|&(_, k)| k)
            .collect();
        release(&keys, &[]);
    }
}
struct Held {
    button: MouseButton,
    token: u64,
    _keys: HeldKeys,
}
impl Held {
    fn press(button: MouseButton, _x: i32, _y: i32, keys: Vec<u16>) -> Result<Self> {
        require_access()?;
        let keys = HeldKeys::press(keys)?;
        let token = track_button_down(button);
        let held = Self { button, token, _keys: keys };
        button_event(button, true)?;
        Ok(held)
    }
    fn ensure_held(&self) -> Result<()> {
        ensure!(
            button_still_held(self.token),
            "gesture stopped mid-drag; button already released at an intermediate \
             point, so the item may have dropped there — inspect before retrying"
        );
        Ok(())
    }
    fn drag(&mut self, x: i32, y: i32) -> Result<()> {
        self.ensure_held()?;
        move_to(x, y)
    }
}
impl Drop for Held {
    fn drop(&mut self) {
        if untrack_button(self.token) {
            release(&[], &[self.button]);
        }
    }
}

/// Travel visibly to `(x, y)` in eased frames instead of teleporting:
/// the user watches the real pointer arrive before the click lands.
fn glide_to(x: i32, y: i32) -> Result<()> {
    match cursor_pos() {
        Some(from) => {
            let path = glide_path(from, (x, y));
            for (i, (px, py)) in path.iter().copied().enumerate() {
                if i > 0 {
                    // Yield mid-travel if the user grabbed their mouse
                    // (inert here: no cheap pointer read on Linux).
                    check_glide_human_override(from, (x, y))?;
                }
                move_to(px, py)?;
                note_synthetic_end(px, py);
                pause(glide_step_sleep_ms(i, path.len()));
            }
            Ok(())
        }
        None => move_to(x, y),
    }
}

fn check_target(expected: isize, x: i32, y: i32) -> Result<()> {
    require_access()?;
    // Self-click guard: registry first (notch panel registers its
    // rect), then topmost-at-point — a point covered by our own
    // window is refused even when the expected window's rect
    // contains it or no window was expected at all.
    super::ensure_point_not_own_window(x, y)?;
    if let Some((top, _)) = buadive_uia::window_at(x, y) {
        if top != expected {
            if let Some(info) = buadive_uia::window_info(top) {
                // Click-through overlays (caption/cursor/annotations)
                // never take the press; interactive own windows do.
                let click_through = matches!(
                    info.title.trim().to_ascii_lowercase().as_str(),
                    "bua dive answer" | "buadive cursor" | "buadive annotations"
                        | "buadive screen annotations" | "buadive dive lens"
                );
                ensure!(
                    click_through || !buadive_uia::is_self_window(&info),
                    "self_target: point ({x},{y}) is covered by BUA Dive's own window; refusing to click our own UI"
                );
            }
        }
    }
    if expected != 0 {
        let win =
            buadive_uia::window_info(expected).ok_or_else(|| anyhow!("Target window closed"))?;
        ensure!(
            !buadive_uia::is_self_window(&win)
                && (win.rect.is_empty() || win.rect.contains_point(x, y)),
            "Point outside target window"
        );
    }
    Ok(())
}
fn focus_if_given(window: isize) -> Result<()> {
    if window != 0 {
        focus_window_by_hwnd(window)?;
    }
    Ok(())
}
pub fn mouse_click(window: isize, x: i32, y: i32, right: bool, double: bool) -> Result<()> {
    check_target(window, x, y)?;
    focus_if_given(window)?;
    // Leave the pointer at the target (visible mode): restoring it a
    // frame after the click is a teleport flicker. BatchCursorScope
    // callers still restore on scope drop.
    let _guard = SyntheticPointerGuard::enter();
    glide_to(x, y)?;
    pause(click_hover_dwell_ms());
    ensure_pointer_still_at(x, y)?;
    let total = if double { 2 } else { 1 };
    for i in 0..total {
        // Press-time revalidation (Windows parity): the pre-glide
        // check goes stale during glide+dwell; a window that moved,
        // closed or was covered must not receive the press.
        // Revalidate before the gap sleep, counting its duration
        // toward the gap (see double_click_gap_remaining_ms):
        // enumerating every window after a full gap sleep pushed
        // the second press past the double-click threshold.
        let press = (|| -> Result<()> {
            let started = Instant::now();
            check_target(window, x, y)?;
            if i > 0 {
                pause(double_click_gap_remaining_ms(started.elapsed().as_millis() as u64));
            }
            let held = Held::press(
                if right {
                    MouseButton::Right
                } else {
                    MouseButton::Left
                },
                x,
                y,
                vec![],
            )?;
            pause(CLICK_PRESS_MS);
            drop(held);
            Ok(())
        })();
        press.map_err(|e| click_partial_error(i, total, e))?;
    }
    note_synthetic_end(x, y);
    Ok(())
}
pub fn mouse_scroll(window: isize, (x, y): (i32, i32), direction: &str, ticks: i32) -> Result<()> {
    let (axis, sign) = match direction {
        "up" => (0, -1),
        "down" => (0, 1),
        "left" => (1, -1),
        "right" => (1, 1),
        _ => bail!("Invalid scroll direction"),
    };
    check_target(window, x, y)?;
    focus_if_given(window)?;
    // Visible mode: glide there and leave the pointer at the scroll
    // point, like a click. Restoring it a frame later is the flicker.
    let _guard = SyntheticPointerGuard::enter();
    glide_to(x, y)?;
    check_target(window, x, y)?;
    let count = ticks.clamp(1, 12);
    for i in 0..count {
        if !wayland::send(Event::Scroll(axis, sign))? {
            DESKTOP.call::<()>(json!(["scroll", axis, sign]))?;
        }
        if i + 1 < count {
            pause(8);
        }
    }
    note_synthetic_end(x, y);
    Ok(())
}
pub fn send_hotkey(combo: &str) -> Result<()> {
    require_access()?;
    let _keys = HeldKeys::press(parse_keys(combo)?)?;
    pause(14);
    Ok(())
}
pub fn type_unicode_text(text: &str) -> Result<()> {
    require_access()?;
    crate::clipboard_write_text(text)?;
    send_hotkey("ctrl+v")
}
pub fn manage_window_hwnd(hwnd: isize, action: WindowAction) -> Result<()> {
    require_access()?;
    ensure!(hwnd != 0, "Invalid window handle");
    if let Some(keys) = buadive_uia::manage_window(hwnd, &format!("{action:?}"))? {
        ensure!(
            crate::screenshot::foreground_hwnd() == Some(hwnd),
            "Focus changed before window shortcut"
        );
        send_hotkey(&keys)?;
    }
    Ok(())
}
/// Stops a held gesture on cancel, or when another app comes to the front.
struct Watch<F> {
    app: Option<i32>,
    cancelled: F,
}

impl<F: Fn() -> bool> Watch<F> {
    fn new(window: isize, cancelled: F) -> Self {
        Self {
            app: (window != 0).then_some((window >> 16) as i32),
            cancelled,
        }
    }

    fn check(&self, action: &str) -> Result<()> {
        if (self.cancelled)() {
            bail!("{action} cancelled by user");
        }
        if self.app.is_some()
            && buadive_uia::foreground_window()
                .map(|w| (w.hwnd >> 16) as i32)
                .is_some_and(|front| Some(front) != self.app)
        {
            bail!("Target app lost focus during {action}; released held inputs");
        }
        Ok(())
    }
}

static TOUCH: buadive_core::linux::Worker =
    buadive_core::linux::Worker::new(include_str!("touch.py"), 4);

/// A touch contact is independent of the Wayland mouse. Prepare may wait for
/// hotplug. If this future is cancelled during that wait no input is dispatched.
pub async fn independent_tap(
    window: &buadive_uia::WindowInfo, x: i32, y: i32, cancelled: impl Fn() -> bool,
) -> Result<()> {
    let r = window.rect;
    ensure!(window.hwnd != 0 && window.is_foreground && !buadive_uia::is_self_window(window)
        && r.contains_point(x, y), "Independent tap needs the active window");
    require_access()?;
    ensure!(!cancelled(), "Cancelled by user");
    let request = json!(["prepare", window.hwnd, window.title,
        [r.left, r.top, r.width(), r.height()], x, y]);
    let ticket = tokio::task::spawn_blocking(move || TOUCH.call::<u64>(request)).await??;
    require_access()?;
    ensure!(!cancelled(), "Cancelled by user");
    TOUCH.call(json!(["tap", ticket]))
}

/// One independent contact on a pinned, score-bearing game surface. No queued
/// inputs: dropping the future during hotplug/capture leaves only an expiring
/// ticket. The caller must verify the live score and the centered BGRA crop
/// (144x144) immediately before each commit, including the first contact.
pub async fn independent_score_tap(
    window: &buadive_uia::WindowInfo, x: i32, y: i32, address: &str,
    wait_for_change: Option<u64>,
    confirm: impl FnOnce(u64, &[u8]) -> Result<bool>,
) -> Result<(String, bool)> {
    let r = window.rect;
    let radius = 180i64.min(x as i64 - r.left as i64).min(r.right as i64 - x as i64).min(y as i64 - r.top as i64).min(r.bottom as i64 - y as i64) as i32;
    ensure!(window.hwnd != 0 && window.is_foreground && !buadive_uia::is_self_window(window)
        && radius >= 96, "Game target outside the active window");
    require_access()?;
    let request = json!(["prepare", window.hwnd, window.title,
        [r.left, r.top, r.width(), r.height()], x, y, address, wait_for_change]);
    let capture = move || crate::screenshot::capture_scaled_bgra(
        None, x - radius, y - radius, radius * 2, radius * 2, 144, 144,
    );
    for attempt in 0..2 {
        // Overlap compositor checks with the small visual crop during a burst.
        // On first use wait for hotplug, and on an idle score skip capture.
        let parallel = !address.is_empty() && wait_for_change.is_none() && attempt == 0;
        let start = Instant::now();
        let image = parallel.then(|| tokio::task::spawn_blocking(capture));
        let req = request.clone();
        let (ticket, pinned, score) = tokio::task::spawn_blocking(move ||
            TOUCH.call::<(u64, String, u64)>(req)).await??;
        if ticket == 0 {
            ensure!(!confirm(score, &[])?, "No contact authorized during score poll");
            return Ok((pinned, false));
        }
        let since = if parallel { start } else { Instant::now() };
        let pixels = image.unwrap_or_else(|| tokio::task::spawn_blocking(capture)).await??;
        // A slow frame must never queue a late tap. Revalidate once before
        // asking for permission. Never retry a commit, even if delivery fails.
        if since.elapsed() >= Duration::from_millis(105) {
            continue;
        }
        require_access()?;
        let commit = confirm(score, &pixels)?;
        if commit {
            TOUCH.call::<()>(json!(["tap", ticket]))?;
        }
        return Ok((pinned, commit));
    }
    bail!("Game frames were too slow to confirm a fresh target")
}

pub fn window_tap(window: isize, x: i32, y: i32) -> Result<()> {
    if window == 0 || crate::screenshot::foreground_hwnd() != Some(window) {
        bail!("Target window changed before tap.");
    }
    // Pointer-independent fallback: unlike a visible-mode click (which
    // leaves the pointer at the target), a tap must put the user's
    // pointer back — but only while it is still at the tap point, so a
    // user who grabbed their mouse mid-tap is never yanked.
    // Guard spans the restore teleport too: restoring outside it read
    // as a >40px human mouse move to the override detector.
    let _guard = SyntheticPointerGuard::enter();
    let saved = cursor_pos();
    let result = with_realtime_pointer(|| mouse_click(window, x, y, false, false));
    note_synthetic_end(x, y);
    if let (Some((sx, sy)), Some(current)) = (saved, cursor_pos()) {
        if at_synthetic_end(current, (x, y)) {
            set_cursor_pos(sx, sy);
        }
    }
    result
}

pub fn hover_point(window: isize, x: i32, y: i32) -> Result<()> {
    check_target(window, x, y)?;
    focus_if_given(window)?;
    let _guard = SyntheticPointerGuard::enter();
    glide_to(x, y)?;
    check_target(window, x, y)?;
    note_synthetic_end(x, y);
    pause(40);
    Ok(())
}

/// Bounded, focus-monitored, cancellable drag gesture with tracked input cleanup.
pub fn mouse_drag_cancellable<F: Fn() -> bool>(
    window: isize,
    fx: i32,
    fy: i32,
    tx: i32,
    ty: i32,
    opts: &DragOptions<'_>,
    cursor: Option<&crate::CursorAnimator>,
    cancelled: F,
) -> Result<()> {
    let button = opts.button.unwrap_or(MouseButton::Left);
    let relative = opts.relative || button == MouseButton::Middle;
    check_target(window, fx, fy)?;
    if !relative && button == MouseButton::Left {
        check_target(window, tx, ty)?;
        super::ensure_segment_not_own_window((fx, fy), (tx, ty))?;
    }
    let keys = match opts.modifiers.map(str::trim).filter(|s| !s.is_empty()) {
        Some(m) => parse_keys(m)?,
        None => Vec::new(),
    };
    focus_if_given(window)?;

    let slow = relative || button != MouseButton::Left || !keys.is_empty();
    let hold_ms = opts
        .hold_ms
        .unwrap_or(if slow { 36 } else { 14 })
        .clamp(6, 500);
    let distance = coord_distance(fx, fy, tx, ty);
    let steps = opts
        .steps
        .unwrap_or(((distance / 12.0).ceil() as i32).clamp(12, 48))
        .clamp(4, 120);
    let step_ms = match opts.duration_ms {
        Some(total) => (total.clamp(20, 4000) / steps as u64).clamp(2, 60),
        None => opts.step_ms.unwrap_or(8).clamp(1, 50),
    };
    let watch = Watch::new(window, cancelled);

    let _guard = SyntheticPointerGuard::enter();
    glide_to(fx, fy)?;
    pause(18);
    watch.check("drag")?;
    check_target(window, fx, fy)?;
    let mut held = Held::press(button, fx, fy, keys)?;
    pause(hold_ms);
    let (mut x, mut y) = (fx, fy);
    for (dx, dy) in compute_eased_relative_steps(coord_delta(tx, fx), coord_delta(ty, fy), steps, opts.easing) {
        watch.check("drag")?;
        held.ensure_held()?;
        (x, y) = (x.saturating_add(dx), y.saturating_add(dy));
        if relative {
            motion(dx, dy)?;
        } else {
            held.drag(x, y)?;
        }
        if let Some(c) = cursor {
            c.follow(x, y);
        }
        pause(step_ms);
    }
    pause(24);
    drop(held);
    pause(16);
    note_synthetic_end(x, y);
    Ok(())
}

/// Holds a key combination for `duration_ms`, clamped to 20..=5000. Returns the time held.
pub fn hold_key<F: Fn() -> bool>(
    window: isize,
    combo: &str,
    duration_ms: u64,
    cancelled: F,
) -> Result<u64> {
    let keys = parse_keys(combo)?;
    require_access()?;
    focus_if_given(window)?;
    let watch = Watch::new(window, cancelled);
    let started = Instant::now();
    let target = Duration::from_millis(duration_ms.clamp(20, 5000));
    let _held = HeldKeys::press(keys)?;
    while started.elapsed() < target {
        watch.check("hold_key")?;
        std::thread::sleep(
            target
                .saturating_sub(started.elapsed())
                .min(Duration::from_millis(12)),
        );
    }
    Ok(started.elapsed().as_millis() as u64)
}

/// Moves the pointer by `(dx, dy)` without holding a button, for 3D look and hover.
pub fn relative_move<F: Fn() -> bool>(
    window: isize,
    dx: i32,
    dy: i32,
    duration_ms: u64,
    easing: EaseCurve,
    cancelled: F,
) -> Result<()> {
    if dx == 0 && dy == 0 {
        return Ok(());
    }
    require_access()?;
    focus_if_given(window)?;
    let watch = Watch::new(window, cancelled);
    let _guard = SyntheticPointerGuard::enter();
    let duration = duration_ms.clamp(16, 4000);
    let steps = ((duration / 8) as i32).clamp(4, 120);
    let step_ms = (duration / steps as u64).clamp(2, 40);
    for delta in compute_eased_relative_steps(dx, dy, steps, easing) {
        watch.check("relative_move")?;
        motion(delta.0, delta.1)?;
        pause(step_ms);
    }
    Ok(())
}

/// Drags an item within one window or into another one, which is raised once the drag has begun.
pub fn mouse_drag_drop_tracked(
    src_hwnd: isize,
    fx: i32,
    fy: i32,
    dst_hwnd: Option<isize>,
    tx: i32,
    ty: i32,
    cursor: Option<&crate::CursorAnimator>,
) -> Result<()> {
    super::ensure_point_not_own_window(tx, ty)?;
    super::ensure_segment_not_own_window((fx, fy), (tx, ty))?;
    check_target(src_hwnd, fx, fy)?;
    focus_if_given(src_hwnd)?;
    let _guard = SyntheticPointerGuard::enter();
    glide_to(fx, fy)?;
    pause(18);
    check_target(src_hwnd, fx, fy)?;
    let mut held = Held::press(MouseButton::Left, fx, fy, Vec::new())?;
    pause(120);

    let mut glide =
        |(ax, ay): (i32, i32), (bx, by): (i32, i32), steps: i32, ms: u64| -> Result<()> {
            for i in 1..=steps {
                let (x, y) = (coord_lerp(ax, bx, i as f64 / steps as f64), coord_lerp(ay, by, i as f64 / steps as f64));
                held.drag(x, y)?;
                if let Some(c) = cursor {
                    c.follow(x, y);
                }
                pause(ms);
            }
            Ok(())
        };
    let distance = coord_distance(fx, fy, tx, ty).max(1.0);
    let kick = (24.0 / distance).min(0.5);
    let start = (
        coord_lerp(fx, tx, kick),
        coord_lerp(fy, ty, kick),
    );
    glide((fx, fy), start, 6, 10)?;
    if let Some(window) = dst_hwnd.filter(|&h| h != 0 && h != src_hwnd) {
        focus_if_given(window)?;
        pause(80);
    }
    glide(
        start,
        (tx, ty),
        ((distance / 30.0).ceil() as i32).clamp(20, 44),
        8,
    )?;
    // Drop zones appear only after the item rests over them. Nudge to
    // wake the zone, then return to the exact point before release.
    pause(200);
    let mut at = (tx, ty);
    for (i, point) in drag_drop_nudge_points(tx, ty).into_iter().enumerate() {
        glide(at, point, 1, if i == 0 { 40 } else { 16 })?;
        at = point;
    }
    drop(held);
    pause(45);
    note_synthetic_end(tx, ty);
    Ok(())
}

/// Multi-item drag-and-drop without clipboard: Ctrl+clicks items 2..N, then drags the selection.
pub fn mouse_multi_drag_drop_tracked(
    src_hwnd: isize,
    points: &[(i32, i32)],
    dst_hwnd: Option<isize>,
    tx: i32,
    ty: i32,
    cursor: Option<&crate::CursorAnimator>,
) -> Result<()> {
    let Some(&(first_x, first_y)) = points.first() else {
        anyhow::bail!("drag_drop requires at least one source item");
    };
    if points.len() == 1 {
        return mouse_drag_drop_tracked(src_hwnd, first_x, first_y, dst_hwnd, tx, ty, cursor);
    }
    check_target(src_hwnd, first_x, first_y)?;
    focus_if_given(src_hwnd)?;
    let ctrl_keys = parse_keys("ctrl")?;
    // Selection glides are synthetic travel: guard them so the
    // override detector re-baselines instead of cancelling on our
    // own pointer (mouse_click's guard drops between items).
    let _guard = SyntheticPointerGuard::enter();
    mouse_click(src_hwnd, first_x, first_y, false, false)?;
    pause(40);
    for &(px, py) in &points[1..] {
        check_target(src_hwnd, px, py)?;
        glide_to(px, py)?;
        pause(10);
        check_target(src_hwnd, px, py)?;
        let held = Held::press(MouseButton::Left, px, py, ctrl_keys.clone())?;
        pause(20);
        drop(held);
        pause(35);
    }
    let &(drag_x, drag_y) = points.first().unwrap();
    mouse_drag_drop_tracked(src_hwnd, drag_x, drag_y, dst_hwnd, tx, ty, cursor)
}

pub fn draw_paced(
    window: isize,
    strokes: &[Vec<(i32, i32)>],
    smooth: bool,
    cursor: Option<&crate::CursorAnimator>,
    browser: bool,
    cancelled: impl Fn() -> bool,
) -> Result<usize> {
    if strokes.is_empty() {
        bail!("draw_strokes requires at least one stroke");
    }
    focus_if_given(window)?;
    let _batch = BatchCursorScope::enter();
    // Apps merge drag events that arrive within one frame, which would cut corners.
    let step_ms = if browser { 12 } else { 5 };
    let mut drawn = 0;
    let mut skipped = 0;
    for raw in strokes {
        if cancelled() {
            return Err(draw_partial_error(drawn, strokes.len(), anyhow!("Drawing cancelled")));
        }
        if raw.len() < 2 {
            skipped += 1;
            continue;
        }
        let dense = if smooth && raw.len() >= 3 {
            catmull_rom_resample(raw, 14.0)
        } else {
            subdivide_polyline(raw, 16.0)
        };
        let [first, rest @ ..] = dense.as_slice() else {
            skipped += 1;
            continue;
        };
        if rest.is_empty() {
            skipped += 1;
            continue;
        }
        check_target(window, first.0, first.1)
            .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        for pair in dense.windows(2) {
            super::ensure_segment_not_own_window(pair[0], pair[1])
                .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        }
        glide_to(first.0, first.1)
            .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        pause(8);
        check_target(window, first.0, first.1)
            .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        let mut held = Held::press(MouseButton::Left, first.0, first.1, Vec::new())
            .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        pause(8);
        for &(x, y) in rest {
            if cancelled() {
                bail!(draw_partial_error(drawn, strokes.len(), anyhow!("Drawing cancelled")));
            }
            held.drag(x, y)
                .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
            if let Some(c) = cursor {
                c.follow(x, y);
            }
            pause(step_ms);
        }
        drop(held);
        pause(12);
        drawn += 1;
    }
    draw_finish(drawn, strokes.len(), skipped)
}

pub fn foreground_window_rect() -> Option<(isize, i32, i32, i32, i32)> {
    let win = buadive_uia::foreground_window()?;
    let r = win.rect;
    (r.width() > 40 && r.height() > 40).then_some((win.hwnd, r.left, r.top, r.right, r.bottom))
}

fn motion(dx: i32, dy: i32) -> Result<()> {
    require_access()?;
    if wayland::send(Event::Relative(dx, dy))? {
        return Ok(());
    }
    DESKTOP.call(json!(["relative", dx, dy]))
}

#[test]
#[ignore = "only run in an isolated graphical session with the sandbox focused"]
fn isolated_desktop_input_and_capture() -> Result<()> {
    use crate::screenshot::*;
    use anyhow::Context;
    let win = buadive_uia::foreground_window().context("missing sandbox")?;
    ensure!(
        win.title == "BUADive Sandbox Target",
        "Refusing to send input outside sandbox"
    );
    let image = capture_raw_bgra_frame(ScreenResolution::P240, ScreenshotScope::Screen)?;
    ensure!(image.bgra.len() == image.width as usize * image.height as usize * 4);
    ensure!(image.bgra.chunks_exact(4).any(|p| p[1] > 20));
    send_hotkey("z")?;
    send_hotkey("ctrl+a")?;
    send_hotkey("x")?;
    pause(120);
    let data = std::fs::read(std::env::var("BUA_SANDBOX")?)?;
    let state: serde_json::Value = serde_json::from_slice(&data)?;
    ensure!(
        state["query_text"] == "x",
        "Keyboard input missed sandbox entry: {state}"
    );
    crate::clipboard_write_text("Linux clipboard ✓")?;
    pause(70);
    ensure!(
        matches!(crate::clipboard_read(100)?,crate::ClipboardContent::Text(t) if t=="Linux clipboard ✓")
    );
    Ok(())
}
