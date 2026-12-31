//! Win32 `SendInput` and window management.
use super::*;
use anyhow::{anyhow, Result};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY, VK_ADD, VK_BACK, VK_CONTROL, VK_DECIMAL,
    VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F10, VK_F11, VK_F12, VK_F2,
    VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_HOME, VK_INSERT, VK_LEFT, VK_LWIN,
    VK_MENU, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_MULTIPLY, VK_NEXT,
    VK_NUMPAD0, VK_NUMPAD1, VK_NUMPAD2, VK_NUMPAD3, VK_NUMPAD4, VK_NUMPAD5, VK_NUMPAD6,
    VK_NUMPAD7, VK_NUMPAD8, VK_NUMPAD9, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5,
    VK_OEM_6, VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP, VK_VOLUME_DOWN,
    VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, GetAncestor, GetClassNameW, GetCursorPos,
    GetForegroundWindow, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindow, PostMessageW, SetCursorPos, SetForegroundWindow, SetWindowPos, ShowWindow, WindowFromPoint,
    ASFW_ANY, GA_ROOT, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE,
    WM_CLOSE,
};

pub(super) fn cursor_pos() -> Option<(i32, i32)> {
    let mut saved = POINT::default();
    unsafe { GetCursorPos(&mut saved).ok().map(|()| (saved.x, saved.y)) }
}

/// GetCursorPos is already a direct, allocation-free OS read.
pub(super) fn cursor_pos_fast() -> Option<(i32, i32)> {
    cursor_pos()
}

pub(super) fn set_cursor_pos(x: i32, y: i32) {
    unsafe {
        let _ = SetCursorPos(x, y);
    }
}

fn send_inputs_raw(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    // Partial delivery is an error, not success: a packet whose button-down
    // landed but whose button-up did not would otherwise strand a held
    // button while the caller believes the gesture completed. Callers
    // holding a release guard recover by sending the up on the raw path.
    if sent as usize != inputs.len() {
        return Err(anyhow!(
            "SendInput delivered {sent} of {} inputs (input may be blocked by UIPI/elevated window)",
            inputs.len()
        ));
    }
    Ok(())
}

/// Travel visibly to `(x, y)` in eased frames instead of teleporting:
/// the user watches the real pointer arrive before the click lands.
fn glide_to(x: i32, y: i32) -> Result<()> {
    match cursor_pos() {
        Some(from) => {
            let path = glide_path(from, (x, y));
            let metrics = virtual_desktop_metrics();
            for (i, (px, py)) in path.iter().copied().enumerate() {
                if i > 0 {
                    // Yield mid-travel if the user grabbed their mouse.
                    check_glide_human_override(from, (x, y))?;
                }
                send_inputs(&[mouse_abs_input_on(metrics, px, py, Default::default())])?;
                note_synthetic_end(px, py);
                std::thread::sleep(Duration::from_millis(glide_step_sleep_ms(i, path.len())));
            }
            Ok(())
        }
        None => send_inputs(&[mouse_abs_input(x, y, Default::default())]),
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    super::ensure_not_confirm_dialog(0)?;
    send_inputs_raw(inputs)
}

/// Resolve a point against the observed application (including same-process Chromium/Win32 popups
/// and Windows shell taskbar/desktop surfaces).
struct PointerTarget {
    hwnd: HWND,
    is_shell_surface: bool,
}

fn is_windows_shell_surface(root: HWND) -> bool {
    if root.0.is_null() {
        return false;
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(root, &mut buf) };
    if len <= 0 {
        return false;
    }
    // Borrowed compare: this runs on every click/drag/hover target
    // check and must not allocate a String for the class name.
    let cls = &buf[..len as usize];
    [
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "NotifyIconOverflowWindow",
        "TopLevelWindowForOverflowXamlIsland",
        "Progman",
        "WorkerW",
    ]
    .iter()
    .any(|name| utf16_eq_ascii(cls, name))
}

fn packed(x: i32, y: i32) -> Result<LPARAM> {
    let (x, y) = (i16::try_from(x)?, i16::try_from(y)?);
    Ok(LPARAM((x as u16 as isize) | ((y as u16 as isize) << 16)))
}

fn same_process_hwnd(a: HWND, b: HWND) -> bool {
    if a.0.is_null() || b.0.is_null() {
        return false;
    }
    let mut pid_a = 0u32;
    let mut pid_b = 0u32;
    unsafe {
        GetWindowThreadProcessId(a, Some(&mut pid_a));
        GetWindowThreadProcessId(b, Some(&mut pid_b));
    }
    pid_a != 0 && pid_a == pid_b
}

impl PointerTarget {
    fn at(expected: isize, x: i32, y: i32) -> Result<Self> {
        Self::at_with_shell(expected, x, y, false)
    }

    fn at_with_shell(expected: isize, x: i32, y: i32, allow_shell: bool) -> Result<Self> {
        unsafe {
            let hwnd = WindowFromPoint(POINT { x, y });
            if hwnd.0.is_null() {
                return Err(anyhow!("Point ({x},{y}) is outside any visible window."));
            }
            let root = GetAncestor(hwnd, GA_ROOT);
            // Self-click guard, topmost-at-point: WindowFromPoint is
            // the window that would actually receive the press. If
            // it belongs to this process (notch, confirm card,
            // companion) the press is ours to refuse — whatever
            // window the planner aimed at, and even with no expected
            // window (expected == 0 used to skip every check). The
            // sandbox target is a separate process and stays
            // clickable; click-through panels never appear here
            // (WS_EX_TRANSPARENT hit-tests through). The registry
            // check covers surfaces the OS hit test cannot see.
            super::ensure_point_not_own_window(x, y)?;
            let mut root_pid = 0u32;
            GetWindowThreadProcessId(root, Some(&mut root_pid));
            if root_pid != 0 && root_pid == GetCurrentProcessId() {
                return Err(anyhow!(
                    "self_target: point ({x},{y}) is covered by BUA Dive's own window; \
                     refusing to click our own UI — aim at the target app, or wait for \
                     the overlay to clear"
                ));
            }
            let shell = is_windows_shell_surface(root);
            if expected != 0 {
                let expected_hwnd = HWND(expected as *mut core::ffi::c_void);
                if root.0 as isize != expected
                    && !same_process_hwnd(root, expected_hwnd)
                    && !(allow_shell && shell)
                {
                    let mut r = RECT::default();
                    let bounds_hint = if GetWindowRect(expected_hwnd, &mut r).is_ok() {
                        format!(" [{},{}..{},{}]", r.left, r.top, r.right, r.bottom)
                    } else {
                        String::new()
                    };
                    return Err(anyhow!(
                        "Point ({x},{y}) is outside the observed window{bounds_hint} or obscured. Use coordinates strictly inside the window bounds or refresh the UI."
                    ));
                }
            }
            Ok(Self {
                hwnd,
                is_shell_surface: shell,
            })
        }
    }

    #[allow(dead_code)]
    fn client(&self, x: i32, y: i32) -> Result<LPARAM> {
        let mut point = POINT { x, y };
        unsafe {
            ScreenToClient(self.hwnd, &mut point).ok()?;
        }
        packed(point.x, point.y)
    }

    #[allow(dead_code)]
    fn post(&self, msg: u32, keys: usize, point: LPARAM) -> Result<()> {
        unsafe {
            PostMessageW(self.hwnd, msg, WPARAM(keys), point)?;
        }
        Ok(())
    }
}

/// Re-resolve the press point immediately before a button-down /
/// wheel dispatch. The pre-glide check goes stale during the visible
/// glide (visible travel + dwell): a window that moved, closed or was covered in
/// between would otherwise receive the press on whatever now sits at
/// the point — the duplicate-close-button class. `WindowFromPoint`
/// is one cheap hit-test, paid once per press, never per glide frame.
fn ensure_press_target(expected: isize, x: i32, y: i32, allow_shell: bool) -> Result<()> {
    PointerTarget::at_with_shell(expected, x, y, allow_shell).map(|_| ())
}

/// Use a separate touch contact for browser canvases that ignore window messages.
/// Keep the up event synchronous so cancellation cannot strand a contact.
pub fn window_tap(window: isize, x: i32, y: i32) -> Result<()> {
    use windows::Win32::UI::Input::Pointer::*;
    use windows::Win32::UI::WindowsAndMessaging::{PT_TOUCH, TOUCH_MASK_CONTACTAREA};
    static READY: std::sync::OnceLock<windows::core::Result<()>> = std::sync::OnceLock::new();
    READY.get_or_init(|| unsafe { InitializeTouchInjection(1, TOUCH_FEEDBACK_NONE) }).clone().map_err(|e| anyhow!("Touch initialization failed: {e}"))?;
    let target = PointerTarget::at(window, x, y)?;
    unsafe {
        if window == 0 || GetForegroundWindow().0 as isize != window
            || GetAncestor(target.hwnd, GA_ROOT).0 as isize != window
        {
            return Err(anyhow!("Target window changed before tap."));
        }
        let mut contact = POINTER_TOUCH_INFO {
            pointerInfo: POINTER_INFO {
                pointerType: PT_TOUCH,
                pointerId: 0,
                ptPixelLocation: POINT { x, y },
                pointerFlags: POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                ..Default::default()
            },
            touchMask: TOUCH_MASK_CONTACTAREA,
            rcContact: RECT { left: x.saturating_sub(2), right: x.saturating_add(2), top: y.saturating_sub(2), bottom: y.saturating_add(2) },
            ..Default::default()
        };
        // Windows promotes a primary touch to a cursor update. Only undo that
        // promotion while the pointer still belongs to this contact.
        let mut before = POINT::default();
        GetCursorPos(&mut before)?;
        let _guard = SyntheticPointerGuard::enter();
        InjectTouchInput(&[contact]).map_err(|e| anyhow!("Touch down failed: {e}"))?;
        std::thread::sleep(Duration::from_millis(10));
        contact.pointerInfo.pointerFlags = POINTER_FLAG_UP;
        // A failed up strands the contact down; one retry is the
        // recovery, and only a second failure is reported.
        let up = InjectTouchInput(&[contact]).or_else(|_| {
            std::thread::sleep(Duration::from_millis(4));
            InjectTouchInput(&[contact])
        });
        // Promotion happens asynchronously on the desktop input thread. Do not
        // overwrite a user movement to any point other than the injected tap.
        // Restore is best-effort: a cursor read/restore failure here
        // must not mask the tap's own result — reporting a landed
        // tap as failed invites a retry that taps twice.
        let until = std::time::Instant::now() + Duration::from_millis(120);
        loop {
            let mut after = POINT::default();
            let current = GetCursorPos(&mut after).ok().map(|()| (after.x, after.y));
            match tap_restore_decision(
                current,
                (before.x, before.y),
                (x, y),
                std::time::Instant::now() >= until,
            ) {
                TapRestore::Restore => {
                    let _ = SetCursorPos(before.x, before.y);
                    break;
                }
                TapRestore::Wait => std::thread::sleep(Duration::from_millis(4)),
                TapRestore::Leave => break,
            }
        }
        up.map_err(|e| anyhow!("Touch up failed: {e}"))?;
    }
    Ok(())
}

/// Maps physical screen coordinates `(x, y)` (including negative multi-monitor coordinates!)
/// into Win32 `SendInput` virtual-desktop normalized `[0..=65535]` units.
fn normalize_virtual_desktop_xy(
    x: i32,
    y: i32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let denom_w = (vw.max(2) - 1) as f64;
    let denom_h = (vh.max(2) - 1) as f64;
    let nx = (((x as i64 - vx as i64) as f64) * 65535.0 / denom_w)
        .round()
        .clamp(0.0, 65535.0) as i32;
    let ny = (((y as i64 - vy as i64) as f64) * 65535.0 / denom_h)
        .round()
        .clamp(0.0, 65535.0) as i32;
    (nx, ny)
}

/// Virtual-desktop metrics, fetched once per gesture: a glide used
/// to pay four `GetSystemMetrics` calls per frame. Never cached
/// across gestures, so a display change cannot stale the mapping.
fn virtual_desktop_metrics() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

fn mouse_abs_input(x: i32, y: i32, extra_flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS) -> INPUT {
    mouse_abs_input_on(virtual_desktop_metrics(), x, y, extra_flags)
}

fn mouse_abs_input_on(
    (vx, vy, vw, vh): (i32, i32, i32, i32),
    x: i32,
    y: i32,
    extra_flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
) -> INPUT {
    let (nx, ny) = normalize_virtual_desktop_xy(x, y, vx, vy, vw, vh);
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: nx,
                dy: ny,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | extra_flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Dispatches a genuine Win32 hardware-level click at `(x, y)` so Chromium/Google Docs canvases,
/// Electron apps, Blender 3D viewports, and custom dropdown menus ALWAYS activate cleanly.
/// The physical pointer is left at the target: visible-pointer mode means
/// the user watches it glide there and click, and teleporting it back to
/// where it started a frame later reads as a flicker/glitch. (A caller
/// that explicitly wraps a batch in `BatchCursorScope` — hover-scoped
/// hotkeys — still gets that scope's restore on drop.)
pub fn mouse_click(window: isize, x: i32, y: i32, right: bool, double: bool) -> Result<()> {
    super::ensure_not_confirm_dialog(window)?;
    let target = PointerTarget::at_with_shell(window, x, y, true)?;
    if window != 0 && !target.is_shell_surface {
        let _ = focus_window_by_hwnd(window);
    }
    let _guard = SyntheticPointerGuard::enter();

    let button = if right { MouseButton::Right } else { MouseButton::Left };
    let (down, _up) = button.down_up_flags();

    // Visible glide, then paced packets: hover dwell + press hold. One
    // zero-duration teleport packet is dropped by hover-armed controls.
    glide_to(x, y)?;
    std::thread::sleep(Duration::from_millis(click_hover_dwell_ms()));
    ensure_pointer_still_at(x, y)?;
    let total = if double { 2 } else { 1 };
    for i in 0..total {
        // A failure after the first click landed must say so: a
        // blind double-click retry would deliver a third click.
        // Revalidate before the gap sleep, counting its duration
        // toward the gap (see double_click_gap_remaining_ms).
        let press = (|| -> Result<()> {
            let started = Instant::now();
            ensure_press_target(window, x, y, true)?;
            if i > 0 {
                std::thread::sleep(Duration::from_millis(double_click_gap_remaining_ms(
                    started.elapsed().as_millis() as u64,
                )));
            }
            // Tracked press; release goes through the guard's raw path.
            let mut guard = press_button(button, mouse_abs_input(x, y, down))?;
            std::thread::sleep(Duration::from_millis(CLICK_PRESS_MS));
            guard.release_now()
        })();
        press.map_err(|e| click_partial_error(i, total, e))?;
    }

    note_synthetic_end(x, y);
    Ok(())
}

/// Moves hover focus to `(x, y)` during a hover-scoped hotkey (e.g. Blender `Shift+A` in 3D Viewport).
pub fn hover_point(window: isize, x: i32, y: i32) -> Result<()> {
    let _target = PointerTarget::at(window, x, y)?;
    if window != 0 {
        let _ = focus_window_by_hwnd(window);
    }
    let _guard = SyntheticPointerGuard::enter();
    glide_to(x, y)?;
    ensure_press_target(window, x, y, false)?;
    note_synthetic_end(x, y);
    std::thread::sleep(Duration::from_millis(40));
    Ok(())
}

impl MouseButton {
    fn down_up_flags(
        self,
    ) -> (
        windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
        windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
    ) {
        match self {
            Self::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            Self::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            Self::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        }
    }
}

fn mouse_button_input(
    flag: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse_rel_move_input(dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

impl Drop for ModifierReleaseGuard {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            // Only registrations emergency release has not already
            // drained get an up: a stale up could release a newer
            // gesture's same key.
            let ups: Vec<INPUT> = self.0.iter().rev().filter_map(|&(token, vk)| {
                untrack_key(token).then(|| vk_input(vk, true))
            }).collect();
            // Key-up on the raw path: releasing must never be blocked by
            // the Confirm-dialog gate, or a dialog appearing mid-gesture
            // strands held modifiers.
            let _ = send_inputs_raw(&ups);
        }
    }
}

impl MouseButtonReleaseGuard {
    fn release_now(&mut self) -> Result<()> {
        if let Some((token, _btn, up_flag)) = self.0.take() {
            if untrack_button(token) {
                // Button-up bypasses the Confirm gate (raw path): a dialog
                // appearing between down and up must not strand the button.
                send_inputs_raw(&[mouse_button_input(up_flag)])?;
            }
        }
        Ok(())
    }

    /// Emergency Stop drained this registration and sent the up:
    /// the gesture must abort instead of moving an unpressed
    /// pointer and reporting a drop at the requested point.
    fn ensure_held(&self) -> Result<()> {
        match self.0 {
            Some((token, _, _)) if button_still_held(token) => Ok(()),
            _ => Err(anyhow!(concat!(
                "gesture stopped mid-drag; button already released at an intermediate ",
                "point, so the item may have dropped there — inspect before retrying"
            ))),
        }
    }

    /// The up was already delivered inside a packet; just untrack.
    fn disarm(&mut self) {
        if let Some((token, _, _)) = self.0.take() {
            untrack_button(token);
        }
    }
}

impl Drop for MouseButtonReleaseGuard {
    fn drop(&mut self) {
        if let Some((token, _btn, up_flag)) = self.0.take() {
            if untrack_button(token) {
                let _ = send_inputs_raw(&[mouse_button_input(up_flag)]);
            }
        }
    }
}

/// Track every key before any down is sent, so partial delivery and
/// emergency Stop both release exactly what was registered.
fn track_keys(vks: &[VIRTUAL_KEY]) -> ModifierReleaseGuard {
    ModifierReleaseGuard(vks.iter().map(|&vk| (track_key_down(vk.0), vk)).collect())
}

/// Press a mouse button with emergency-release tracking. The guard is
/// armed before sending, so a partial SendInput (down delivered, error
/// reported) still releases via the raw path on drop.
fn press_button(btn: MouseButton, down: INPUT) -> Result<MouseButtonReleaseGuard> {
    let (_, up_flag) = btn.down_up_flags();
    let token = track_button_down(btn);
    let guard = MouseButtonReleaseGuard(Some((token, btn, up_flag)));
    send_inputs(&[down])?;
    Ok(guard)
}

/// A down+up click packet with tracking: if delivery is partial (down
/// landed, up did not), the guard's raw up completes the release.
fn click_packet(btn: MouseButton, down: INPUT, up: INPUT) -> Result<()> {
    let (_, up_flag) = btn.down_up_flags();
    let token = track_button_down(btn);
    let mut guard = MouseButtonReleaseGuard(Some((token, btn, up_flag)));
    send_inputs(&[down, up])?;
    guard.disarm();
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
    let use_relative = opts.relative || button == MouseButton::Middle;
    let _start = PointerTarget::at(window, fx, fy)?;
    if !use_relative && button == MouseButton::Left {
        let _end = PointerTarget::at(window, tx, ty)?;
        super::ensure_segment_not_own_window((fx, fy), (tx, ty))?;
    }
    if window != 0 {
        let _ = focus_window_by_hwnd(window);
    }

    let mod_vks: Vec<VIRTUAL_KEY> = match opts.modifiers.map(str::trim).filter(|s| !s.is_empty()) {
        Some(m) => parse_hotkey_vks(m)?,
        None => Vec::new(),
    };

    let _guard = SyntheticPointerGuard::enter();

    let is_3d_or_mod = use_relative || button != MouseButton::Left || !mod_vks.is_empty();
    let hold_ms = opts
        .hold_ms
        .unwrap_or(if is_3d_or_mod { 36 } else { 14 })
        .clamp(6, 500);
    let dist = (coord_distance(fx, fy, tx, ty)).max(1.0);
    let default_steps = if is_3d_or_mod {
        ((dist / 10.0).ceil() as i32).clamp(22, 48)
    } else {
        ((dist / 14.0).ceil() as i32).clamp(12, 36)
    };
    let steps = opts.steps.unwrap_or(default_steps).clamp(4, 120);
    let step_ms = if let Some(dur) = opts.duration_ms {
        (dur.clamp(20, 4000) / steps.max(1) as u64).clamp(2, 60)
    } else {
        opts.step_ms
            .unwrap_or(if is_3d_or_mod { 8 } else { 3 })
            .clamp(1, 50)
    };
    let (down_flag, _up_flag) = button.down_up_flags();

    // 1. Glide visibly to the start point & let the target register hover
    glide_to(fx, fy)?;
    std::thread::sleep(Duration::from_millis(if is_3d_or_mod { 18 } else { 8 }));
    if cancelled() {
        return Err(anyhow!("Drag cancelled by user before press; nothing was pressed"));
    }
    ensure_press_target(window, fx, fy, false)?;

    // 2. Press optional modifiers (tracked + RAII guard guarantees release on error/cancel/focus-loss)
    let _mod_guard = if !mod_vks.is_empty() {
        // Guard armed before sending: partial delivery still releases.
        let guard = track_keys(&mod_vks);
        let downs: Vec<INPUT> = mod_vks.iter().map(|&vk| vk_input(vk, false)).collect();
        send_inputs(&downs)?;
        std::thread::sleep(Duration::from_millis(16));
        guard
    } else {
        ModifierReleaseGuard(Vec::new())
    };

    // 3. Send PURE button-down event (not combined with MOVE), tracked for
    // emergency release with the guard armed before the send.
    let mut btn_guard = press_button(button, mouse_button_input(down_flag))?;
    std::thread::sleep(Duration::from_millis(hold_ms));

    // 4. Smoothly drag across intermediate steps with easing, cancellation, and focus-loss guard
    if use_relative {
        let deltas = compute_eased_relative_steps(coord_delta(tx, fx), coord_delta(ty, fy), steps, opts.easing);
        let (mut x, mut y) = (fx, fy);
        for (sdx, sdy) in deltas {
            if cancelled() {
                drop(btn_guard);
                drop(_mod_guard);
                return Err(anyhow!("Drag cancelled by user"));
            }
            btn_guard.ensure_held()?;
            if window != 0 && unsafe { GetForegroundWindow().0 as isize != window } {
                drop(btn_guard);
                drop(_mod_guard);
                return Err(anyhow!("Target window lost focus mid-drag; released held inputs"));
            }
            if sdx != 0 || sdy != 0 {
                send_inputs(&[mouse_rel_move_input(sdx, sdy)])?;
                x = x.saturating_add(sdx);
                y = y.saturating_add(sdy);
                note_synthetic_end(x, y);
                if let Some(c) = cursor { c.follow(x, y); }
            }
            std::thread::sleep(Duration::from_millis(step_ms));
        }
    } else {
        for i in 1..=steps {
            if cancelled() {
                drop(btn_guard);
                drop(_mod_guard);
                return Err(anyhow!("Drag cancelled by user"));
            }
            btn_guard.ensure_held()?;
            if window != 0 && unsafe { GetForegroundWindow().0 as isize != window } {
                drop(btn_guard);
                drop(_mod_guard);
                return Err(anyhow!("Target window lost focus mid-drag; released held inputs"));
            }
            let u = opts.easing.eval(i as f64 / steps as f64);
            let ix = coord_lerp(fx, tx, u);
            let iy = coord_lerp(fy, ty, u);
            send_inputs(&[mouse_abs_input(ix, iy, Default::default())])?;
            note_synthetic_end(ix, iy);
            if let Some(c) = cursor { c.follow(ix, iy); }
            std::thread::sleep(Duration::from_millis(step_ms));
        }
    }

    // 5. Dwell briefly so final frame processes, then send PURE button-up event
    std::thread::sleep(Duration::from_millis(if is_3d_or_mod { 24 } else { 10 }));
    btn_guard.release_now()?;
    std::thread::sleep(Duration::from_millis(if is_3d_or_mod { 16 } else { 10 }));
    drop(_mod_guard);

    // Visible mode: leave the pointer at the drop point, like a click.
    note_synthetic_end(tx, ty);
    Ok(())
}

pub(super) fn release(keys: &[u16], buttons: &[MouseButton]) {
    let mut inputs = Vec::with_capacity(keys.len() + buttons.len());
    for btn in buttons.iter().rev() {
        let (_, up) = btn.down_up_flags();
        inputs.push(mouse_button_input(up));
    }
    for &vk in keys.iter().rev() {
        inputs.push(vk_input(VIRTUAL_KEY(vk), true));
    }
    let _ = send_inputs_raw(&inputs);
}

/// Bounded keyboard hold gesture (`duration_ms` clamped to `20..=5000` ms) with tracked
/// emergency release on completion, cancellation, focus loss, timeout, or error (DIVE2.md §Desktop).
pub fn hold_key<F: Fn() -> bool>(
    window: isize,
    combo: &str,
    duration_ms: u64,
    cancelled: F,
) -> Result<u64> {
    let vks = parse_hotkey_vks(combo)?;
    let clamped = duration_ms.clamp(20, 5000);
    if window != 0 {
        let _ = focus_window_by_hwnd(window);
    }

    let _guard = track_keys(&vks);
    let downs: Vec<INPUT> = vks.iter().map(|&vk| vk_input(vk, false)).collect();
    send_inputs(&downs)?;

    let started = std::time::Instant::now();
    let target = Duration::from_millis(clamped);
    while started.elapsed() < target {
        if cancelled() {
            return Err(anyhow!("hold_key cancelled by user; released held keys"));
        }
        if window != 0 && unsafe { GetForegroundWindow().0 as isize != window } {
            return Err(anyhow!("Target window lost focus during hold_key; released held keys"));
        }
        let rem = target.saturating_sub(started.elapsed());
        std::thread::sleep(rem.min(Duration::from_millis(12)));
    }
    Ok(started.elapsed().as_millis() as u64)
}

/// Smooth bounded relative mouse motion without holding a button (useful for 3D look/hover/camera).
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
    if window != 0 {
        let _ = focus_window_by_hwnd(window);
    }
    let _guard = SyntheticPointerGuard::enter();
    if let Some((x, y)) = cursor_pos() {
        note_synthetic_end(x.saturating_add(dx), y.saturating_add(dy));
    }
    let clamped = duration_ms.clamp(16, 4000);
    let steps = ((clamped / 8) as i32).clamp(4, 120);
    let step_ms = (clamped / steps as u64).clamp(2, 40);
    let deltas = compute_eased_relative_steps(dx, dy, steps, easing);
    for (sdx, sdy) in deltas {
        if cancelled() {
            return Err(anyhow!("relative_move cancelled by user"));
        }
        if window != 0 && unsafe { GetForegroundWindow().0 as isize != window } {
            return Err(anyhow!("Target window lost focus during relative_move"));
        }
        if sdx != 0 || sdy != 0 {
            send_inputs(&[mouse_rel_move_input(sdx, sdy)])?;
        }
        std::thread::sleep(Duration::from_millis(step_ms));
    }
    Ok(())
}

pub fn mouse_drag_drop_tracked(
    src_hwnd: isize,
    fx: i32,
    fy: i32,
    dst_hwnd: Option<isize>,
    tx: i32,
    ty: i32,
    cursor: Option<&crate::CursorAnimator>,
) -> Result<()> {
    // Drop point + path: press target alone left dropping onto our
    // own notch/confirm card unchecked.
    super::ensure_point_not_own_window(tx, ty)?;
    super::ensure_segment_not_own_window((fx, fy), (tx, ty))?;
    if src_hwnd != 0 {
        let _ = focus_window_by_hwnd(src_hwnd);
        std::thread::sleep(Duration::from_millis(35));
    }
    let _guard = SyntheticPointerGuard::enter();

    // 1. Glide visibly & grab the item (85ms hold for Win11 Explorer DirectUIHWND)
    glide_to(fx, fy)?;
    std::thread::sleep(Duration::from_millis(18));
    ensure_press_target(src_hwnd, fx, fy, false)?;
    // Tracked press: emergency Stop can release this OLE drag button, and
    // any early error below releases it via the guard's raw up.
    let mut btn_guard = press_button(
        MouseButton::Left,
        mouse_abs_input(fx, fy, MOUSEEVENTF_LEFTDOWN),
    )?;
    std::thread::sleep(Duration::from_millis(85));

    // 2. Break Windows' SM_CXDRAG / SM_CYDRAG threshold (~24px over 6 steps) so File Explorer
    //    definitively initiates OLE SHDoDragDrop instead of a click or marquee box!
    let dx = (tx as i64 - fx as i64) as f64;
    let dy = (ty as i64 - fy as i64) as f64;
    let dist = dx.hypot(dy).max(1.0);
    let ux = dx / dist;
    let uy = dy / dist;
    let kick = drag_drop_kick_px(dist);
    let mut cur_x = fx;
    let mut cur_y = fy;
    for i in 1..=6 {
        let step_d = kick * (i as f64 / 6.0);
        btn_guard.ensure_held()?;
        cur_x = (fx as f64 + ux * step_d).round() as i32;
        cur_y = (fy as f64 + uy * step_d).round() as i32;
        send_inputs(&[mouse_abs_input(cur_x, cur_y, Default::default())])?;
        note_synthetic_end(cur_x, cur_y);
        if let Some(c) = cursor { c.follow(cur_x, cur_y); }
        std::thread::sleep(Duration::from_millis(10));
    }

    // 3. For cross-window drops, raise destination window to top WITHOUT breaking OLE drag capture!
    if let Some(dh_raw) = dst_hwnd.filter(|&h| h != 0 && h != src_hwnd) {
        let dh = HWND(dh_raw as *mut core::ffi::c_void);
        unsafe {
            if IsIconic(dh).as_bool() {
                let _ = ShowWindow(dh, SW_RESTORE);
            } else {
                let _ = ShowWindow(dh, SW_SHOWNOACTIVATE);
            }
            let _ = SetWindowPos(
                dh,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = SetWindowPos(
                dh,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = SetWindowPos(
                dh,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        std::thread::sleep(Duration::from_millis(60));
    }

    // 4. Smooth multi-monitor glide into destination (40 steps across large distances so DPI
    //    monitor crossings never skip Chromium's OLE IDropTarget::DragEnter!)
    let glide_steps = ((dist / 30.0).ceil() as i32).clamp(20, 44);
    for i in 1..=glide_steps {
        let t = i as f64 / glide_steps as f64;
        btn_guard.ensure_held()?;
        let ix = coord_lerp(cur_x, tx, t);
        let iy = coord_lerp(cur_y, ty, t);
        send_inputs(&[mouse_abs_input(ix, iy, Default::default())])?;
        note_synthetic_end(ix, iy);
        if let Some(c) = cursor { c.follow(ix, iy); }
        std::thread::sleep(Duration::from_millis(5));
    }

    // 5. Dwell over drop zone + 3px nudge so Chromium/Excalidraw/Drive activates its drop overlay,
    //    then return to the exact requested point before release.
    std::thread::sleep(Duration::from_millis(150));
    for (i, (nx, ny)) in drag_drop_nudge_points(tx, ty).into_iter().enumerate() {
        btn_guard.ensure_held()?;
        send_inputs(&[mouse_abs_input(nx, ny, Default::default())])?;
        note_synthetic_end(nx, ny);
        std::thread::sleep(Duration::from_millis(if i == 0 { 40 } else { 16 }));
    }
    btn_guard.release_now()?;
    std::thread::sleep(Duration::from_millis(45));

    note_synthetic_end(tx, ty);
    Ok(())
}

/// Native Windows multi-item OLE drag-and-drop without touching the clipboard:
/// clicks the first item, `Ctrl+Click`s each additional item to build a multi-selection
/// in File Explorer / list views, then drags the full selection into `dst_hwnd` / `(tx, ty)`.
pub fn mouse_multi_drag_drop_tracked(
    src_hwnd: isize,
    points: &[(i32, i32)],
    dst_hwnd: Option<isize>,
    tx: i32,
    ty: i32,
    cursor: Option<&crate::CursorAnimator>,
) -> Result<()> {
    let Some(&(first_x, first_y)) = points.first() else {
        return Err(anyhow!("drag_drop requires at least one source item"));
    };
    if points.len() == 1 {
        return mouse_drag_drop_tracked(src_hwnd, first_x, first_y, dst_hwnd, tx, ty, cursor);
    }
    if src_hwnd != 0 {
        let _ = focus_window_by_hwnd(src_hwnd);
        std::thread::sleep(Duration::from_millis(35));
    }
    {
        let _guard = SyntheticPointerGuard::enter();
        // 1. Select first item cleanly, travelling visibly to it
        glide_to(first_x, first_y)?;
        if let Some(c) = cursor { c.follow(first_x, first_y); }
        std::thread::sleep(Duration::from_millis(16));
        ensure_press_target(src_hwnd, first_x, first_y, false)?;
        click_packet(
            MouseButton::Left,
            mouse_abs_input(first_x, first_y, MOUSEEVENTF_LEFTDOWN),
            mouse_abs_input(first_x, first_y, MOUSEEVENTF_LEFTUP),
        )?;
        std::thread::sleep(Duration::from_millis(40));

        // 2. Ctrl+Click remaining items with RAII release guard
        let _ctrl_guard = track_keys(&[VK_CONTROL]);
        send_inputs(&[vk_input(VK_CONTROL, false)])?;
        std::thread::sleep(Duration::from_millis(20));
        for &(px, py) in &points[1..] {
            glide_to(px, py)?;
            if let Some(c) = cursor { c.follow(px, py); }
            std::thread::sleep(Duration::from_millis(16));
            ensure_press_target(src_hwnd, px, py, false)?;
            click_packet(
                MouseButton::Left,
                mouse_abs_input(px, py, MOUSEEVENTF_LEFTDOWN),
                mouse_abs_input(px, py, MOUSEEVENTF_LEFTUP),
            )?;
            std::thread::sleep(Duration::from_millis(35));
        }
    }
    std::thread::sleep(Duration::from_millis(55));
    // Start the drag from the FIRST selected item (not the last Ctrl+Clicked item!),
    // because clicking `points[1..]` in between resets Windows Explorer's 500ms double-click
    // detector on `points[0]` so LEFTDOWN starts a clean multi-file OLE drag instead of opening!
    mouse_drag_drop_tracked(src_hwnd, first_x, first_y, dst_hwnd, tx, ty, cursor)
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
        return Err(anyhow!("draw_strokes requires at least one stroke"));
    }
    if window != 0 {
        let _ = focus_window_by_hwnd(window);
    }
    let _batch = BatchCursorScope::enter();
    let mut drawn = 0usize;
    let mut skipped = 0usize;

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
        if dense.len() < 2 {
            skipped += 1;
            continue;
        }
        let first = dense[0];
        let last = dense[dense.len() - 1];
        let _ = PointerTarget::at(window, first.0, first.1)
            .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        for pair in dense.windows(2) {
            super::ensure_segment_not_own_window(pair[0], pair[1])
                .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        }

        glide_to(first.0, first.1)
            .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        if let Some(c) = cursor { c.follow(first.0, first.1); }
        std::thread::sleep(Duration::from_millis(5));
        ensure_press_target(window, first.0, first.1, false)
            .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        let mut btn_guard = press_button(
            MouseButton::Left,
            mouse_abs_input(first.0, first.1, MOUSEEVENTF_LEFTDOWN),
        )
        .map_err(|e| draw_partial_error(drawn, strokes.len(), e))?;
        std::thread::sleep(Duration::from_millis(6));

        // One SendInput packet per stroke prevents physical mouse moves from being
        // interleaved between vertices. Keep each vertex visible to WM_MOUSEMOVE.
        use windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MOVE_NOCOALESCE;
        let mut packet = Vec::with_capacity(dense.len() + 1);
        for &(px, py) in &dense[1..] {
            packet.push(mouse_abs_input(px, py, MOUSEEVENTF_MOVE_NOCOALESCE));
        }
        packet.push(mouse_abs_input(last.0, last.1, MOUSEEVENTF_LEFTUP));
        // Browser canvases coalesce pointer moves into animation frames. Preserve
        // corners and endpoints instead of delivering a whole path in one frame.
        let sent = if browser {
            packet.chunks(1).enumerate().try_for_each(|(i, sample)| {
                if cancelled() {
                    return Err(draw_partial_error(drawn, strokes.len(), anyhow!("Drawing cancelled")));
                }
                send_inputs(sample)?;
                if let (Some(c), Some(&(x, y))) = (cursor, dense.get(i + 1)) {
                    c.follow(x, y);
                }
                std::thread::sleep(Duration::from_millis(12));
                Ok::<(),anyhow::Error>(())
            })
        } else { send_inputs(&packet) };
        if let Err(err) = sent {
            // Partial packet may not have delivered the up; the guard's
            // raw release completes it, bypassing the Confirm gate.
            drop(btn_guard);
            return Err(draw_partial_error(drawn, strokes.len(), err));
        }
        btn_guard.disarm(); // packet delivered the up
        note_synthetic_end(last.0, last.1);
        if let Some(c) = cursor { c.follow(last.0, last.1); }
        std::thread::sleep(Duration::from_millis(10));
        drawn += 1;
    }
    draw_finish(drawn, strokes.len(), skipped)
}

/// Dispatches genuine Win32 hardware mouse-wheel scroll at `(x, y)` so Chromium (LinkedIn,
/// YouTube, Dia, Chrome), Electron, VS Code, and Blender scroll reliably even when the user's
/// physical cursor is on another monitor, leaving the pointer visibly at the scroll point!
pub fn mouse_scroll(window: isize, (x, y): (i32, i32), direction: &str, ticks: i32) -> Result<()> {
    super::ensure_not_confirm_dialog(window)?;
    let _target = PointerTarget::at(window, x, y)?;
    if window != 0 {
        let _ = focus_window_by_hwnd(window);
    }
    let (wheel_flag, sign) = match direction {
        "up" => (MOUSEEVENTF_WHEEL, 1i32),
        "down" => (MOUSEEVENTF_WHEEL, -1i32),
        "left" => (MOUSEEVENTF_HWHEEL, -1i32),
        "right" => (MOUSEEVENTF_HWHEEL, 1i32),
        _ => return Err(anyhow!("Invalid scroll direction")),
    };
    let _guard = SyntheticPointerGuard::enter();

    let notch_count = ticks.clamp(1, 12);
    let single_delta = (sign * 120) as u32;
    let wheel_input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: single_delta,
                dwFlags: wheel_flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // Glide visibly to `(x, y)`, give the compositor a brief hit-test
    // settle, dispatch per-notch wheel ticks, and leave the pointer at
    // the scroll point (visible mode; restoring is the flicker).
    glide_to(x, y)?;
    std::thread::sleep(Duration::from_millis(12));
    ensure_press_target(window, x, y, false)?;
    for i in 0..notch_count {
        send_inputs(&[wheel_input])?;
        if i + 1 < notch_count {
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    note_synthetic_end(x, y);
    Ok(())
}

/// Fast, reliable Unicode text typing via SendInput (handles newlines & arbitrary Unicode).
/// Dispatches 1 character (down+up) per SendInput with a tiny 2ms pace so Windows 11 WinUI 3
/// editors (Notepad RichEditD2DPT), Electron, and Chromium never drop or repeat characters!
pub fn type_unicode_text(text: &str) -> Result<()> {
    let char_count = text.chars().count();
    let pace_ms = if char_count <= 80 { 2 } else { 1 };
    let mut typed = 0usize;
    for ch in text.chars() {
        // Partial honesty: a mid-string failure leaves the typed
        // prefix in the field; the error must say so or a retry
        // duplicates it.
        let send = (|| -> Result<()> {
            if ch == '\n' {
                return send_inputs(&[vk_input(VK_RETURN, false), vk_input(VK_RETURN, true)]);
            }
            if ch == '\t' {
                return send_inputs(&[vk_input(VK_TAB, false), vk_input(VK_TAB, true)]);
            }
            let mut utf16 = [0u16; 2];
            let mut pair = Vec::with_capacity(4);
            for &mut unit in ch.encode_utf16(&mut utf16) {
                pair.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
                pair.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            send_inputs(&pair)
        })();
        send.map_err(|e| type_partial_error(typed, char_count, e))?;
        typed += 1;
        std::thread::sleep(Duration::from_millis(pace_ms));
    }
    Ok(())
}

struct ModifierReleaseGuard(Vec<(u64, VIRTUAL_KEY)>);

struct MouseButtonReleaseGuard(
    Option<(u64, MouseButton, windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS)>,
);

/// Parses a hotkey combo string like `"ctrl+shift+["`, `"shift+a"`, `"ctrl++"`, or `"numpad7"`
/// into Win32 `VIRTUAL_KEY`s.
fn parse_hotkey_vks(combo: &str) -> Result<Vec<VIRTUAL_KEY>> {
    let parts = split_combo(combo)?;
    let mut vks = Vec::with_capacity(parts.len());
    for part in &parts {
        let vk = parse_vk(part).ok_or_else(|| anyhow!("unknown key '{}'", part))?;
        vks.push(vk);
    }
    Ok(vks)
}

/// Sends a hardware-scanned key chord like `"shift+a"`, `"ctrl+shift+["`, `"alt+f4"`, `"numpad7"`.
/// Uses real Win32 hardware scan codes (`MapVirtualKeyW`), extended-key flags, and brief modifier
/// hold pacing so OpenGL/Vulkan apps like Blender (`GHOST_SystemWin32`), games, Excalidraw,
/// and Chromium register every shortcut cleanly!
pub fn send_hotkey(combo: &str) -> Result<()> {
    let vks = parse_hotkey_vks(combo)?;
    let sends_escape = vks.contains(&VK_ESCAPE);
    if sends_escape {
        hold_synthetic_escape(220);
    }
    if vks.len() == 1 {
        let guard = track_keys(&vks);
        send_inputs(&[vk_input(vks[0], false)])?;
        std::thread::sleep(Duration::from_millis(8));
        drop(guard); // raw key-up, untracks
        if sends_escape {
            hold_synthetic_escape(180);
        }
        return Ok(());
    }

    let (mods, main_keys) = vks.split_at(vks.len() - 1);
    let main_vk = main_keys[0];

    let mod_guard = track_keys(mods);
    let mod_downs: Vec<INPUT> = mods.iter().map(|&vk| vk_input(vk, false)).collect();
    send_inputs(&mod_downs)?;
    std::thread::sleep(Duration::from_millis(10));

    let main_guard = track_keys(&[main_vk]);
    send_inputs(&[vk_input(main_vk, false)])?;
    std::thread::sleep(Duration::from_millis(10));
    drop(main_guard); // raw key-up
    std::thread::sleep(Duration::from_millis(6));

    drop(mod_guard); // raw modifier ups, reverse order
    let res: Result<()> = Ok(());
    if sends_escape {
        hold_synthetic_escape(180);
    }
    res
}

fn is_extended_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_DIVIDE
            | VK_LWIN
    )
}

fn vk_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16 };
    let mut flags = if key_up {
        KEYEVENTF_KEYUP
    } else {
        Default::default()
    };
    if is_extended_vk(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn parse_vk(key: &str) -> Option<VIRTUAL_KEY> {
    match key {
        "ctrl" | "control" => Some(VK_CONTROL),
        "alt" | "menu" => Some(VK_MENU),
        "shift" => Some(VK_SHIFT),
        "win" | "super" | "meta" | "lwin" => Some(VK_LWIN),
        "enter" | "return" => Some(VK_RETURN),
        "tab" => Some(VK_TAB),
        "esc" | "escape" => Some(VK_ESCAPE),
        "space" => Some(VK_SPACE),
        "backspace" | "bksp" => Some(VK_BACK),
        "ins" | "insert" => Some(VK_INSERT),
        "del" | "delete" => Some(VK_DELETE),
        "home" => Some(VK_HOME),
        "end" => Some(VK_END),
        "pageup" | "pgup" => Some(VK_PRIOR),
        "pagedown" | "pgdn" => Some(VK_NEXT),
        "media_play_pause" | "play_pause" | "playpause" => Some(VK_MEDIA_PLAY_PAUSE),
        "media_next" | "next_track" => Some(VK_MEDIA_NEXT_TRACK),
        "media_prev" | "prev_track" | "previous_track" => Some(VK_MEDIA_PREV_TRACK),
        "volume_mute" | "mute" => Some(VK_VOLUME_MUTE),
        "volume_up" | "vol_up" => Some(VK_VOLUME_UP),
        "volume_down" | "vol_down" => Some(VK_VOLUME_DOWN),
        "up" => Some(VK_UP),
        "down" => Some(VK_DOWN),
        "left" => Some(VK_LEFT),
        "right" => Some(VK_RIGHT),
        "[" | "lbracket" | "bracketleft" | "opening square bracket" => Some(VK_OEM_4),
        "]" | "rbracket" | "bracketright" | "closing square bracket" => Some(VK_OEM_6),
        "-" | "minus" | "hyphen" => Some(VK_OEM_MINUS),
        "=" | "equal" | "equals" | "+" | "plus" => Some(VK_OEM_PLUS),
        "," | "comma" => Some(VK_OEM_COMMA),
        "." | "period" | "dot" | "full stop" => Some(VK_OEM_PERIOD),
        "/" | "slash" => Some(VK_OEM_2),
        ";" | "semicolon" => Some(VK_OEM_1),
        "'" | "quote" | "apostrophe" => Some(VK_OEM_7),
        "\\" | "backslash" => Some(VK_OEM_5),
        "`" | "backtick" | "grave" | "~" | "tilde" => Some(VK_OEM_3),
        "numpad0" | "num0" => Some(VK_NUMPAD0),
        "numpad1" | "num1" => Some(VK_NUMPAD1),
        "numpad2" | "num2" => Some(VK_NUMPAD2),
        "numpad3" | "num3" => Some(VK_NUMPAD3),
        "numpad4" | "num4" => Some(VK_NUMPAD4),
        "numpad5" | "num5" => Some(VK_NUMPAD5),
        "numpad6" | "num6" => Some(VK_NUMPAD6),
        "numpad7" | "num7" => Some(VK_NUMPAD7),
        "numpad8" | "num8" => Some(VK_NUMPAD8),
        "numpad9" | "num9" => Some(VK_NUMPAD9),
        "numpad+" | "numpadadd" | "add" => Some(VK_ADD),
        "numpad-" | "numpadsubtract" | "subtract" => Some(VK_SUBTRACT),
        "numpad*" | "numpadmultiply" | "multiply" => Some(VK_MULTIPLY),
        "numpad/" | "numpaddivide" | "divide" => Some(VK_DIVIDE),
        "numpad." | "numpaddecimal" | "decimal" => Some(VK_DECIMAL),
        "f1" => Some(VK_F1),
        "f2" => Some(VK_F2),
        "f3" => Some(VK_F3),
        "f4" => Some(VK_F4),
        "f5" => Some(VK_F5),
        "f6" => Some(VK_F6),
        "f7" => Some(VK_F7),
        "f8" => Some(VK_F8),
        "f9" => Some(VK_F9),
        "f10" => Some(VK_F10),
        "f11" => Some(VK_F11),
        "f12" => Some(VK_F12),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_alphanumeric() {
                Some(VIRTUAL_KEY(b.to_ascii_uppercase() as u16))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Returns `(hwnd, left, top, right, bottom)` for the current foreground window in <0.1ms
/// without walking the UIA tree (ideal for instant local scroll/hotkey fast-paths).
pub fn foreground_window_rect() -> Option<(isize, i32, i32, i32, i32)> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(fg, &mut r).is_ok() && (r.right as i64 - r.left as i64) > 40 && (r.bottom as i64 - r.top as i64) > 40 {
            Some((fg.0 as isize, r.left, r.top, r.right, r.bottom))
        } else {
            None
        }
    }
}

pub fn manage_window_hwnd(hwnd_raw: isize, action: WindowAction) -> Result<()> {
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    if hwnd.0.is_null() {
        return Err(anyhow!("invalid window handle"));
    }
    // A dead handle must fail loudly: ShowWindow/PostMessage on it
    // no-op silently, and callers reported "closed"/"focused" for a
    // window that no longer exists.
    if !unsafe { IsWindow(hwnd) }.as_bool() {
        return Err(anyhow!("stale window handle {hwnd_raw}: window no longer exists"));
    }
    unsafe {
        match action {
            WindowAction::Minimize => {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
            WindowAction::Maximize => {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                let _ = SetForegroundWindow(hwnd);
            }
            WindowAction::Restore => {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            WindowAction::Close => {
                PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0))?;
            }
            WindowAction::Focus => {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                } else {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                }
                let fg = GetForegroundWindow();
                let fg_tid = if !fg.0.is_null() {
                    GetWindowThreadProcessId(fg, None)
                } else {
                    0
                };
                let target_tid = GetWindowThreadProcessId(hwnd, None);
                let cur_tid = GetCurrentThreadId();
                let attached_fg = fg_tid != 0
                    && fg_tid != cur_tid
                    && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
                let attached_tgt = target_tid != 0
                    && target_tid != cur_tid
                    && target_tid != fg_tid
                    && AttachThreadInput(cur_tid, target_tid, true).as_bool();
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                if GetForegroundWindow() != hwnd {
                    // Break Windows foreground lock (e.g. when UWP ApplicationFrameHost holds focus)
                    let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_NOTOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                    );
                    let _ = SetForegroundWindow(hwnd);
                }
                if attached_tgt {
                    let _ = AttachThreadInput(cur_tid, target_tid, false);
                }
                if attached_fg {
                    let _ = AttachThreadInput(cur_tid, fg_tid, false);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_monitor_coordinates_round_trip() {
        let v = packed(-381, -2171).unwrap().0;
        assert_eq!((v as i16, (v >> 16) as i16), (-381, -2171));
        assert!(packed(65536, 0).is_err());
    }

    #[test]
    fn normalizes_negative_upper_monitor_coordinates() {
        // Virtual desktop: [-381, -2160] size 3840 x 4320 (4K monitor stacked above primary)
        let (nx, ny) = normalize_virtual_desktop_xy(1539, -1080, -381, -2160, 3840, 4320);
        assert!((nx - 32768).abs() <= 20, "nx={nx}");
        assert!((ny - 16384).abs() <= 20, "ny={ny}");
        let (nx0, ny0) = normalize_virtual_desktop_xy(-381, -2160, -381, -2160, 3840, 4320);
        assert_eq!((nx0, ny0), (0, 0));
    }

    #[test]
    fn parses_oem_punctuation_and_blender_numpad_hotkeys() {
        assert_eq!(parse_hotkey_vks("ctrl+shift+[").unwrap(), vec![VK_CONTROL, VK_SHIFT, VK_OEM_4]);
        assert_eq!(parse_hotkey_vks("ctrl+shift+]").unwrap(), vec![VK_CONTROL, VK_SHIFT, VK_OEM_6]);
        assert_eq!(parse_hotkey_vks("ctrl++").unwrap(), vec![VK_CONTROL, VK_OEM_PLUS]);
        assert_eq!(parse_hotkey_vks("ctrl+-").unwrap(), vec![VK_CONTROL, VK_OEM_MINUS]);
        assert_eq!(parse_hotkey_vks("numpad7").unwrap(), vec![VK_NUMPAD7]);
        assert_eq!(parse_hotkey_vks("shift+a").unwrap(), vec![VK_SHIFT, VIRTUAL_KEY(b'A' as u16)]);
    }
}
