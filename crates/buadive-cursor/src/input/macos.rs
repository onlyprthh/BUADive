//! CGEvent input and Accessibility window management. Coordinates are global points, top-left origin.
use super::*;
use anyhow::{anyhow, bail, Result};
use buadive_uia::ax;
use objc2_core_foundation::{CFRetained, CGPoint, CGSize};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGMouseButton, CGScrollEventUnit, CGWarpMouseCursorPosition,
};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

const RETURN: u16 = 36;
const TAB: u16 = 48;
const ESCAPE: u16 = 53;

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Events posted without access vanish silently, so refuse up front.
fn require_access() -> Result<()> {
    if !ax::trusted() {
        bail!(ax::ACCESS_HELP);
    }
    Ok(())
}

pub(super) fn cursor_pos() -> Option<(i32, i32)> {
    let at = CGEvent::location(Some(&*CGEvent::new(None)?));
    Some((at.x.round() as i32, at.y.round() as i32))
}

/// Direct CGEvent location read, no IPC: cheap enough for the few
/// polls inside one glide window (fade-in + travel + dwell).
pub(super) fn cursor_pos_fast() -> Option<(i32, i32)> {
    cursor_pos()
}

pub(super) fn set_cursor_pos(x: i32, y: i32) {
    CGWarpMouseCursorPosition(point(x, y));
}

fn point(x: i32, y: i32) -> CGPoint {
    CGPoint { x: x as f64, y: y as f64 }
}

/// A private source keeps keys the user is holding out of our events.
fn source() -> Option<CFRetained<CGEventSource>> {
    CGEventSource::new(CGEventSourceStateID::Private)
}

fn post(event: Option<CFRetained<CGEvent>>, flags: CGEventFlags) -> Result<()> {
    let event = event.ok_or_else(|| anyhow!("macOS could not create an input event"))?;
    // Keep built-in flags such as the function flag on arrow keys.
    CGEvent::set_flags(Some(&event), CGEvent::flags(Some(&event)) | flags);
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    Ok(())
}

impl MouseButton {
    /// `(button, down, up, dragged)`
    fn events(self) -> (CGMouseButton, CGEventType, CGEventType, CGEventType) {
        use CGEventType as T;
        match self {
            Self::Left => (CGMouseButton::Left, T::LeftMouseDown, T::LeftMouseUp, T::LeftMouseDragged),
            Self::Right => (CGMouseButton::Right, T::RightMouseDown, T::RightMouseUp, T::RightMouseDragged),
            Self::Middle => (CGMouseButton::Center, T::OtherMouseDown, T::OtherMouseUp, T::OtherMouseDragged),
        }
    }
}

fn mouse(kind: CGEventType, button: CGMouseButton, x: i32, y: i32, clicks: i64, flags: CGEventFlags) -> Result<()> {
    let event = CGEvent::new_mouse_event(source().as_deref(), kind, point(x, y), button);
    if clicks > 0 {
        CGEvent::set_integer_value_field(event.as_deref(), CGEventField::MouseEventClickState, clicks);
    }
    post(event, flags)
}

fn move_to(x: i32, y: i32) -> Result<()> {
    mouse(CGEventType::MouseMoved, CGMouseButton::Left, x, y, 0, CGEventFlags(0))
}

/// Holds keys and always releases them, even on an early return.
struct HeldKeys {
    keys: Vec<(u64, u16)>,
    flags: CGEventFlags,
}

impl HeldKeys {
    fn press(keys: Vec<u16>) -> Result<Self> {
        let mut held = Self { keys: Vec::new(), flags: CGEventFlags(0) };
        for key in keys {
            held.flags |= modifier_flag(key).unwrap_or(CGEventFlags(0));
            let token = track_key_down(key);
            held.keys.push((token, key));
            key_event(key, true, held.flags)?;
        }
        Ok(held)
    }
}

impl Drop for HeldKeys {
    fn drop(&mut self) {
        while let Some((token, key)) = self.keys.pop() {
            self.flags &= !modifier_flag(key).unwrap_or(CGEventFlags(0));
            // Skip the up if emergency release already sent it: a stale
            // up could release a newer gesture's same key.
            if untrack_key(token) {
                let _ = key_event(key, false, self.flags);
            }
        }
    }
}

/// Holds a mouse button, plus modifiers that are released after it.
struct Held {
    button: MouseButton,
    at: (i32, i32),
    /// Click-state stamp shared by this press's down and up: macOS
    /// reads double-click from it, so the second press of a double
    /// must carry 2 on both events, not 1.
    clicks: i64,
    token: Option<u64>,
    keys: HeldKeys,
}

impl Held {
    fn press(button: MouseButton, x: i32, y: i32, keys: Vec<u16>, clicks: i64) -> Result<Self> {
        let mut held = Self { button, at: (x, y), clicks, token: None, keys: HeldKeys::press(keys)? };
        if !held.keys.keys.is_empty() {
            pause(16);
        }
        let (cg, down, ..) = button.events();
        held.token = Some(track_button_down(button));
        mouse(down, cg, x, y, clicks, held.keys.flags)?;
        Ok(held)
    }

    fn ensure_held(&self) -> Result<()> {
        match self.token {
            Some(token) if button_still_held(token) => Ok(()),
            _ => Err(anyhow!(
                "gesture stopped mid-drag; button already released at an intermediate \
                 point, so the item may have dropped there — inspect before retrying"
            )),
        }
    }

    fn drag(&mut self, x: i32, y: i32) -> Result<()> {
        // Emergency Stop already sent the up: moving on would drag
        // an unpressed pointer and report a drop at the target.
        self.ensure_held()?;
        let (cg, _, _, dragged) = self.button.events();
        let delta = (coord_delta(x, self.at.0), coord_delta(y, self.at.1));
        self.at = (x, y);
        motion(dragged, cg, (x, y), delta, self.keys.flags)
    }
}

/// 3D viewports read the deltas, not the position.
fn motion(kind: CGEventType, button: CGMouseButton, (x, y): (i32, i32), (dx, dy): (i32, i32), flags: CGEventFlags) -> Result<()> {
    let event = CGEvent::new_mouse_event(source().as_deref(), kind, point(x, y), button);
    for (field, delta) in [(CGEventField::MouseEventDeltaX, dx), (CGEventField::MouseEventDeltaY, dy)] {
        CGEvent::set_integer_value_field(event.as_deref(), field, delta as i64);
    }
    post(event, flags)
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            if untrack_button(token) {
                let (cg, _, up, _) = self.button.events();
                let _ = mouse(up, cg, self.at.0, self.at.1, self.clicks, self.keys.flags);
            }
        }
    }
}

/// Travel visibly to `(x, y)` in eased frames instead of teleporting.
fn glide_to(x: i32, y: i32) -> Result<()> {
    match cursor_pos() {
        Some(from) => {
            let path = glide_path(from, (x, y));
            for (i, (px, py)) in path.iter().copied().enumerate() {
                if i > 0 {
                    // Yield mid-travel if the user grabbed their mouse.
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

pub(super) fn release(keys: &[u16], buttons: &[MouseButton]) {
    let (x, y) = cursor_pos().unwrap_or_default();
    for button in buttons.iter().rev() {
        let (cg, _, up, _) = button.events();
        let _ = mouse(up, cg, x, y, 1, CGEventFlags(0));
    }
    for &key in keys.iter().rev() {
        let _ = key_event(key, false, CGEventFlags(0));
    }
}

/// Stops a held gesture on cancel, or when another app comes to the front.
struct Watch<F> {
    app: Option<i32>,
    cancelled: F,
}

impl<F: Fn() -> bool> Watch<F> {
    fn new(window: isize, cancelled: F) -> Self {
        Self { app: buadive_uia::window_pid(window), cancelled }
    }

    fn check(&self, action: &str) -> Result<()> {
        if (self.cancelled)() {
            bail!("{action} cancelled by user");
        }
        if self.app.is_some() && ax::focused_app_pid().is_some_and(|front| Some(front) != self.app) {
            bail!("Target app lost focus during {action}; released held inputs");
        }
        Ok(())
    }
}

/// The point must hit the observed app, including its popups and menus.
fn check_target(expected: isize, x: i32, y: i32) -> Result<()> {
    require_access()?;
    // Self-click guard: registry + topmost-at-point including our
    // own windows. `window_at` below deliberately ignores own
    // overlays, which let a press land on the notch while the
    // check passed against the app underneath.
    super::ensure_point_not_own_window(x, y)?;
    if let Some(title) = buadive_uia::blocking_own_window_at(x, y) {
        bail!("self_target: point ({x},{y}) is covered by BUA Dive's own {title}; refusing to click our own UI");
    }
    let (id, pid) = buadive_uia::window_at(x, y)
        .ok_or_else(|| anyhow!("Point ({x},{y}) is outside any visible window."))?;
    if expected != 0 && id != expected && buadive_uia::window_pid(expected) != Some(pid) {
        let bounds = buadive_uia::window_info(expected)
            .map(|w| format!(" [{},{}..{},{}]", w.rect.left, w.rect.top, w.rect.right, w.rect.bottom))
            .unwrap_or_default();
        bail!("Point ({x},{y}) is outside the observed window{bounds} or obscured. Use coordinates strictly inside the window bounds or refresh the UI.");
    }
    Ok(())
}

fn focus_if_given(window: isize) {
    if window != 0 {
        let _ = focus_window_by_hwnd(window);
    }
}

/// macOS has no public touch injection, so a tap is a click that puts the pointer back.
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

/// Clicks at `(x, y)` and leaves the pointer there (visible mode).
pub fn mouse_click(window: isize, x: i32, y: i32, right: bool, double: bool) -> Result<()> {
    check_target(window, x, y)?;
    focus_if_given(window);
    // Leave the pointer at the target (visible mode): restoring it a
    // frame after the click is a teleport flicker. BatchCursorScope
    // callers still restore on scope drop.
    let _guard = SyntheticPointerGuard::enter();
    glide_to(x, y)?;
    pause(click_hover_dwell_ms());
    ensure_pointer_still_at(x, y)?;
    // Tracked Held press: an up that fails to post can no longer strand
    // a physically held button invisible to emergency Stop.
    let total = if double { 2 } else { 1 };
    for i in 0..total {
        // Press-time revalidation (Windows parity): the pre-glide
        // check goes stale during glide+dwell; a window that moved,
        // closed or was covered must not receive the press.
        // Revalidate before the gap sleep, counting its duration
        // toward the gap (see double_click_gap_remaining_ms):
        // listing on-screen windows after a full gap sleep pushed
        // the second press past the double-click threshold.
        let press = (|| -> Result<()> {
            let started = Instant::now();
            check_target(window, x, y)?;
            if i > 0 {
                pause(double_click_gap_remaining_ms(started.elapsed().as_millis() as u64));
            }
            let held = Held::press(
                if right { MouseButton::Right } else { MouseButton::Left },
                x,
                y,
                Vec::new(),
                click_state(i),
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

pub fn hover_point(window: isize, x: i32, y: i32) -> Result<()> {
    check_target(window, x, y)?;
    focus_if_given(window);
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
    focus_if_given(window);

    let slow = relative || button != MouseButton::Left || !keys.is_empty();
    let hold_ms = opts.hold_ms.unwrap_or(if slow { 36 } else { 14 }).clamp(6, 500);
    let distance = coord_distance(fx, fy, tx, ty);
    let steps = opts.steps.unwrap_or(((distance / 12.0).ceil() as i32).clamp(12, 48)).clamp(4, 120);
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
    let mut held = Held::press(button, fx, fy, keys, click_state(0))?;
    pause(hold_ms);
    let (mut x, mut y) = (fx, fy);
    for (dx, dy) in compute_eased_relative_steps(coord_delta(tx, fx), coord_delta(ty, fy), steps, opts.easing) {
        watch.check("drag")?;
        held.ensure_held()?;
        (x, y) = (x.saturating_add(dx), y.saturating_add(dy));
        held.drag(x, y)?;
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
pub fn hold_key<F: Fn() -> bool>(window: isize, combo: &str, duration_ms: u64, cancelled: F) -> Result<u64> {
    let keys = parse_keys(combo)?;
    require_access()?;
    focus_if_given(window);
    let watch = Watch::new(window, cancelled);
    let started = Instant::now();
    let target = Duration::from_millis(duration_ms.clamp(20, 5000));
    let _held = HeldKeys::press(keys)?;
    while started.elapsed() < target {
        watch.check("hold_key")?;
        std::thread::sleep(target.saturating_sub(started.elapsed()).min(Duration::from_millis(12)));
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
    focus_if_given(window);
    let watch = Watch::new(window, cancelled);
    let _guard = SyntheticPointerGuard::enter();
    let duration = duration_ms.clamp(16, 4000);
    let steps = ((duration / 8) as i32).clamp(4, 120);
    let step_ms = (duration / steps as u64).clamp(2, 40);
    let (mut x, mut y) = cursor_pos().ok_or_else(|| anyhow!("macOS did not report the pointer position"))?;
    for delta in compute_eased_relative_steps(dx, dy, steps, easing) {
        watch.check("relative_move")?;
        (x, y) = (x.saturating_add(delta.0), y.saturating_add(delta.1));
        motion(CGEventType::MouseMoved, CGMouseButton::Left, (x, y), delta, CGEventFlags(0))?;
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
    focus_if_given(src_hwnd);
    let _guard = SyntheticPointerGuard::enter();
    glide_to(fx, fy)?;
    pause(18);
    check_target(src_hwnd, fx, fy)?;
    let mut held = Held::press(MouseButton::Left, fx, fy, Vec::new(), click_state(0))?;
    pause(120);

    let mut glide = |(ax, ay): (i32, i32), (bx, by): (i32, i32), steps: i32, ms: u64| -> Result<()> {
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
    let start = (coord_lerp(fx, tx, kick), coord_lerp(fy, ty, kick));
    glide((fx, fy), start, 6, 10)?;
    if let Some(window) = dst_hwnd.filter(|&h| h != 0 && h != src_hwnd) {
        if let Some(el) = buadive_uia::window_element(window) {
            ax::set_flag(&el, "AXMinimized", false);
            ax::perform(&el, "AXRaise");
        }
        pause(80);
    }
    glide(start, (tx, ty), ((distance / 30.0).ceil() as i32).clamp(20, 44), 8)?;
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

/// Multi-item drag-and-drop without clipboard: Cmd+clicks items 2..N, then drags the selection.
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
    focus_if_given(src_hwnd);
    let cmd_keys = parse_keys("cmd")?;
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
        let held = Held::press(MouseButton::Left, px, py, cmd_keys.clone(), click_state(0))?;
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
    focus_if_given(window);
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
        let mut held = Held::press(MouseButton::Left, first.0, first.1, Vec::new(), click_state(0))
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

pub fn mouse_scroll(window: isize, (x, y): (i32, i32), direction: &str, ticks: i32) -> Result<()> {
    // One Windows wheel tick scrolls three lines; step one tick at a time for smooth scrolling (#58).
    let count = ticks.clamp(1, 12);
    let (vertical, horizontal) = match direction {
        "up" => (3, 0),
        "down" => (-3, 0),
        "left" => (0, 3),
        "right" => (0, -3),
        _ => bail!("Invalid scroll direction"),
    };
    check_target(window, x, y)?;
    focus_if_given(window);
    // Visible mode: glide there and leave the pointer at the scroll point.
    let _guard = SyntheticPointerGuard::enter();
    glide_to(x, y)?;
    pause(8);
    check_target(window, x, y)?;
    for i in 0..count {
        let event = CGEvent::new_scroll_wheel_event2(
            source().as_deref(), CGScrollEventUnit::Line, 2, vertical, horizontal, 0,
        );
        CGEvent::set_location(event.as_deref(), point(x, y));
        post(event, CGEventFlags(0))?;
        if i + 1 < count {
            pause(8);
        }
    }
    note_synthetic_end(x, y);
    Ok(())
}

fn key_event(key: u16, down: bool, flags: CGEventFlags) -> Result<()> {
    post(CGEvent::new_keyboard_event(source().as_deref(), key, down), flags)
}

/// Types any Unicode text, whatever the keyboard layout.
pub fn type_unicode_text(text: &str) -> Result<()> {
    require_access()?;
    let total = text.chars().filter(|&c| c != '\r').count();
    let mut typed = 0usize;
    for ch in text.chars() {
        let key = match ch {
            '\r' => continue,
            '\n' => RETURN,
            '\t' => TAB,
            _ => 0,
        };
        let mut buffer = [0u16; 2];
        let units = ch.encode_utf16(&mut buffer);
        for down in [true, false] {
            let event = CGEvent::new_keyboard_event(source().as_deref(), key, down);
            if key == 0 {
                unsafe {
                    CGEvent::keyboard_set_unicode_string(event.as_deref(), units.len() as _, units.as_ptr());
                }
            }
            // A failure mid-string must name the typed prefix
            // (Windows parity): a whole-string retry duplicates it.
            post(event, CGEventFlags(0))
                .map_err(|e| type_partial_error(typed, total, e))?;
        }
        typed += 1;
        pause(3);
    }
    Ok(())
}

/// Volume and playback keys are system events with no virtual key code.
fn media_key(name: &str) -> Option<isize> {
    Some(match name {
        "volume_up" | "vol_up" => 0,
        "volume_down" | "vol_down" => 1,
        "volume_mute" | "mute" => 7,
        "media_play_pause" | "play_pause" | "playpause" => 16,
        "media_next" | "next_track" => 17,
        "media_prev" | "prev_track" | "previous_track" => 18,
        _ => return None,
    })
}

fn press_media_key(key: isize) -> Result<()> {
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
    const AUX_CONTROL_BUTTONS: i16 = 8;
    for state in [0xA, 0xB] {
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::SystemDefined,
            CGPoint::ZERO,
            NSEventModifierFlags(state << 8),
            0.0,
            0,
            None,
            AUX_CONTROL_BUTTONS,
            key << 16 | (state << 8) as isize,
            -1,
        );
        let event = event.and_then(|e| e.CGEvent()).ok_or_else(|| anyhow!("macOS could not create a media key event"))?;
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }
    Ok(())
}

pub fn send_hotkey(combo: &str) -> Result<()> {
    if let Some(key) = media_key(&combo.trim().to_ascii_lowercase()) {
        require_access()?;
        return press_media_key(key);
    }
    let keys = parse_keys(combo)?;
    require_access()?;
    let escape = keys.contains(&ESCAPE);
    if escape {
        hold_synthetic_escape(220);
    }
    let (main, modifiers) = keys.split_last().ok_or_else(|| anyhow!("empty hotkey"))?;
    let mut flags = CGEventFlags(0);
    let mut result = Ok(());
    let mut held: Vec<(u64, u16)> = Vec::new();
    // Stop dispatching on the first failure (releases below still
    // run): pressing the main key after a modifier down failed
    // fires the UNMODIFIED key — e.g. a bare Enter where Cmd+Enter
    // was meant.
    for &key in modifiers {
        if result.is_err() {
            break;
        }
        flags |= modifier_flag(key).unwrap_or(CGEventFlags(0));
        held.push((track_key_down(key), key));
        result = key_event(key, true, flags);
    }
    if result.is_ok() {
        if !modifiers.is_empty() {
            pause(10);
        }
        held.push((track_key_down(*main), *main));
        result = key_event(*main, true, flags);
    }
    pause(10);
    // Release in reverse, skipping anything emergency Stop already sent.
    for (token, key) in held.into_iter().rev() {
        if key != *main {
            flags &= !modifier_flag(key).unwrap_or(CGEventFlags(0));
        }
        if untrack_key(token) {
            result = result.and(key_event(key, false, flags));
        }
    }
    if escape {
        hold_synthetic_escape(180);
    }
    result
}

fn parse_keys(combo: &str) -> Result<Vec<u16>> {
    split_combo(combo)?
        .iter()
        .map(|part| key_code(part).ok_or_else(|| anyhow!("unknown key '{part}'")))
        .collect()
}

fn modifier_flag(key: u16) -> Option<CGEventFlags> {
    Some(match key {
        55 => CGEventFlags::MaskCommand,
        56 => CGEventFlags::MaskShift,
        58 => CGEventFlags::MaskAlternate,
        59 => CGEventFlags::MaskControl,
        63 => CGEventFlags::MaskSecondaryFn,
        _ => return None,
    })
}

/// Virtual key codes of a US keyboard.
// shortcut: assumes QWERTY positions, translate through UCKeyTranslate to support AZERTY or Dvorak
fn key_code(key: &str) -> Option<u16> {
    Some(match key {
        "cmd" | "command" | "win" | "super" | "meta" | "lwin" => 55,
        "shift" => 56,
        "alt" | "option" | "opt" | "menu" => 58,
        "ctrl" | "control" => 59,
        "fn" => 63,
        "enter" | "return" => RETURN,
        "tab" => TAB,
        "esc" | "escape" => ESCAPE,
        "space" => 49,
        // The Mac key labelled "delete" erases backwards.
        "backspace" | "bksp" | "delete" => 51,
        "del" | "forwarddelete" => 117,
        "ins" | "insert" | "help" => 114,
        "home" => 115,
        "end" => 119,
        "pageup" | "pgup" => 116,
        "pagedown" | "pgdn" => 121,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        "a" => 0, "s" => 1, "d" => 2, "f" => 3, "h" => 4, "g" => 5, "z" => 6, "x" => 7,
        "c" => 8, "v" => 9, "b" => 11, "q" => 12, "w" => 13, "e" => 14, "r" => 15, "y" => 16,
        "t" => 17, "o" => 31, "u" => 32, "i" => 34, "p" => 35, "l" => 37, "j" => 38, "k" => 40,
        "n" => 45, "m" => 46,
        "1" => 18, "2" => 19, "3" => 20, "4" => 21, "5" => 23, "6" => 22, "7" => 26, "8" => 28,
        "9" => 25, "0" => 29,
        "=" | "equal" | "equals" | "+" | "plus" => 24,
        "-" | "minus" | "hyphen" => 27,
        "]" | "rbracket" | "bracketright" | "closing square bracket" => 30,
        "[" | "lbracket" | "bracketleft" | "opening square bracket" => 33,
        "'" | "quote" | "apostrophe" => 39,
        ";" | "semicolon" => 41,
        "\\" | "backslash" => 42,
        "," | "comma" => 43,
        "/" | "slash" => 44,
        "." | "period" | "dot" | "full stop" => 47,
        "`" | "backtick" | "grave" | "~" | "tilde" => 50,
        "numpad." | "numpaddecimal" | "decimal" => 65,
        "numpad*" | "numpadmultiply" | "multiply" => 67,
        "numpad+" | "numpadadd" | "add" => 69,
        "numpad/" | "numpaddivide" | "divide" => 75,
        "numpad-" | "numpadsubtract" | "subtract" => 78,
        "numpad0" | "num0" => 82, "numpad1" | "num1" => 83, "numpad2" | "num2" => 84,
        "numpad3" | "num3" => 85, "numpad4" | "num4" => 86, "numpad5" | "num5" => 87,
        "numpad6" | "num6" => 88, "numpad7" | "num7" => 89, "numpad8" | "num8" => 91,
        "numpad9" | "num9" => 92,
        "f1" => 122, "f2" => 120, "f3" => 99, "f4" => 118, "f5" => 96, "f6" => 97, "f7" => 98,
        "f8" => 100, "f9" => 101, "f10" => 109, "f11" => 103, "f12" => 111,
        _ => return None,
    })
}

/// `(window, left, top, right, bottom)` of the foreground window.
pub fn foreground_window_rect() -> Option<(isize, i32, i32, i32, i32)> {
    let win = buadive_uia::foreground_window()?;
    let r = win.rect;
    (r.width() > 40 && r.height() > 40).then_some((win.hwnd, r.left, r.top, r.right, r.bottom))
}

pub fn manage_window_hwnd(hwnd: isize, action: WindowAction) -> Result<()> {
    if hwnd == 0 {
        bail!("invalid window handle");
    }
    require_access()?;
    if action == WindowAction::Focus && crate::screenshot::foreground_hwnd() == Some(hwnd) {
        return Ok(());
    }
    let window = buadive_uia::window_element(hwnd).ok_or_else(|| anyhow!("window is no longer open"))?;
    match action {
        WindowAction::Minimize => {
            ax::set_flag(&window, "AXMinimized", true);
            return Ok(());
        }
        WindowAction::Close => {
            let button = ax::element(&window, "AXCloseButton")
                .ok_or_else(|| anyhow!("window has no close button"))?;
            ax::perform(&button, "AXPress");
            return Ok(());
        }
        WindowAction::Maximize => {
            ax::set_flag(&window, "AXMinimized", false);
            // Fill the screen, not full-screen mode, which would move the window to its own Space.
            let rect = buadive_uia::window_info(hwnd).map(|w| w.rect).unwrap_or_default();
            let (x, y) = rect.center();
            let (left, top, right, bottom) = crate::screenshot::usable_screen_at(x, y);
            let mut origin = point(left, top);
            let mut size = CGSize { width: (right as i64 - left as i64) as f64, height: (bottom as i64 - top as i64) as f64 };
            set_geometry(&window, "AXPosition", AXValueType::CGPoint, NonNull::from(&mut origin).cast());
            set_geometry(&window, "AXSize", AXValueType::CGSize, NonNull::from(&mut size).cast());
        }
        WindowAction::Restore | WindowAction::Focus => {
            if ax::flag(&window, "AXMinimized") == Some(true) {
                ax::set_flag(&window, "AXMinimized", false);
            }
        }
    }
    ax::set_flag(&window, "AXMain", true);
    ax::perform(&window, "AXRaise");
    if let Some(pid) = buadive_uia::window_pid(hwnd) {
        ax::set_flag(&ax::app(pid), "AXFrontmost", true);
    }
    // Activation is asynchronous, and input sent too early lands in the previous app.
    let until = Instant::now() + Duration::from_millis(400);
    while crate::screenshot::foreground_hwnd() != Some(hwnd) && Instant::now() < until {
        pause(10);
    }
    Ok(())
}

use objc2_application_services::{AXUIElement, AXValue, AXValueType};

fn set_geometry(window: &AXUIElement, name: &str, kind: AXValueType, value: NonNull<std::ffi::c_void>) {
    if let Some(value) = unsafe { AXValue::new(kind, value) } {
        ax::set(window, name, &value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mac_shortcuts() {
        assert_eq!(parse_keys("cmd+shift+[").unwrap(), vec![55, 56, 33]);
        assert_eq!(parse_keys("Command+C").unwrap(), vec![55, 8]);
        assert_eq!(parse_keys("cmd++").unwrap(), vec![55, 24]);
        assert_eq!(parse_keys("ctrl+option+delete").unwrap(), vec![59, 58, 51]);
        assert!(parse_keys("cmd+nope").is_err() && parse_keys("").is_err());
        let mut codes: Vec<_> = ('a'..='z').chain('0'..='9').map(|c| key_code(&c.to_string()).unwrap()).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), 36);
        for name in ["volume_up", "volume_down", "mute", "play_pause", "media_next", "media_prev"] {
            assert!(media_key(name).is_some(), "{name}");
        }
    }
}
