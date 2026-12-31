//! Dive 3 sleek dark monotone human confirmation popup with live voice Yes/No approval
//! and 1-click "Bypass all" toggle.
//!
//! Replaces the legacy Win32 `MessageBoxW` with a custom borderless layered obsidian card
//! (`tiny_skia` + bundled Inter typography) positioned cleanly below the Dynamic Notch:
//! - Registers `set_confirm_dialog_hwnd(hwnd)` on creation so BUA Dive's own synthetic
//!   mouse/keyboard engine cannot click or type into it
//! - Listens to live local speech via `VoiceEngine::set_confirm_intercept(true)` so saying
//!   **"Yes" / "Allow" / "Go ahead"** approves, **"No" / "Cancel" / "Stop"** denies, and
//!   **"Bypass all" / "Always allow"** disables future popups automatically
//! - Also responds to mouse clicks (**Allow**, **Deny**, **Bypass all**) and keyboard:
//!   `Alt+Y` = Allow, `Alt+N` / `Esc` = Deny from anywhere (the card never takes
//!   focus, so plain `Y`/`N` only work after clicking the card itself)

use buadive_agent::ConfirmCancel;
use buadive_core::{AppConfig, SteeringHub};
use buadive_cursor::set_confirm_dialog_hwnd;
use buadive_cursor::typography::{draw_text, inter, measure_text};
use buadive_voice::VoiceEngine;
#[cfg(windows)]
use parking_lot::Mutex;
#[cfg(windows)]
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};
#[cfg(windows)]
use windows::core::w;
#[cfg(windows)]
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
};
#[cfg(windows)]
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
#[cfg(windows)]
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetCursor, SetTimer, SetWindowPos, SetWindowsHookExW, ShowWindow, TranslateMessage,
    UnhookWindowsHookEx, UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW, HC_ACTION, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_INJECTED, MSG, SM_CXSCREEN,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, ULW_ALPHA, WH_KEYBOARD_LL, WM_APP,
    WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_SETCURSOR, WM_SYSKEYDOWN, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

/// A confirmation nobody answers must not block the agent forever: after this
/// bound the card denies (never approves) and closes on every platform.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(120);

fn confirm_timed_out(started: Instant, now: Instant) -> bool {
    now.duration_since(started) >= CONFIRM_TIMEOUT
}

/// No recorded decision (timeout, window failure, handler absent) is a denial.
#[cfg_attr(not(windows), allow(dead_code))]
fn outcome_or_deny(outcome: Option<ConfirmOutcome>) -> ConfirmOutcome {
    outcome.unwrap_or(ConfirmOutcome::Denied)
}

/// One confirmation dialog at a time, across every caller (harness, MCP,
/// CLI): the card, voice intercept and dialog hwnd are shared state, so
/// overlapping requests would race them and an answer could land on the
/// wrong action. The mutex serializes this process; the file lock in
/// `crate::instance` serializes across processes (GUI + MCP servers
/// coexist by design, so an in-process lock alone stacked cards).
static CONFIRM_SERIALIZE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Longest a request may queue behind another card. A holder's card
/// lives at most `CONFIRM_TIMEOUT`, so a waiter that cannot start
/// within that plus teardown grace is queued behind more than one
/// card (or a wedged holder): deny it unshown rather than surface a
/// stale approval minutes after its caller gave up. The old blocking
/// mutex wait was unbounded.
pub const CONFIRM_QUEUE_WAIT: Duration = Duration::from_secs(125);

/// Both consent slots, held for the card's whole lifetime. Dropping
/// releases in-process first by field order is irrelevant — the next
/// card needs both, in the same acquisition order everywhere.
struct ConsentArbiter {
    _in_process: std::sync::MutexGuard<'static, ()>,
    _cross_process: crate::instance::ConsentGuard,
}

/// Acquires the in-process slot, then the cross-process slot, under
/// one shared deadline, abandoning the wait as soon as `stale`
/// reports the request's run died. `None` means deny without
/// showing a card — queue expiry, staleness, and lock failure all
/// fail closed, never approve.
fn acquire_consent_at(
    lock_path: &std::path::Path,
    wait: Duration,
    stale: &mut dyn FnMut() -> bool,
) -> Option<ConsentArbiter> {
    let deadline = Instant::now() + wait;
    let in_process = loop {
        match CONFIRM_SERIALIZE.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if stale() || remaining.is_zero() {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25).min(remaining));
            }
        }
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    let cross_process = crate::instance::acquire_consent_lock_at(lock_path, remaining, stale)?;
    Some(ConsentArbiter {
        _in_process: in_process,
        _cross_process: cross_process,
    })
}

fn acquire_consent(
    entry_epoch: Option<u64>,
    hub: Option<&SteeringHub>,
    cancel: Option<&ConfirmCancel>,
) -> Option<ConsentArbiter> {
    let lock_path = crate::instance::consent_lock_path(&AppConfig::config_path());
    acquire_consent_at(&lock_path, CONFIRM_QUEUE_WAIT, &mut || {
        confirm_stale(entry_epoch, hub, cancel)
    })
}

/// Epoch captured before queueing for the serialize lock, plus the
/// per-request cancel token minted before queueing for the harness
/// lock. A request that waited behind another card while its task
/// was cancelled (and a new run reset the hub) is stale: showing it
/// would let an approval land on an action from the dead run. The
/// same check runs on every dialog poll, not just at entry: a card
/// already up when Stop lands must close even if the next run
/// resets the hub's cancelled flag before the next poll tick, and
/// a dropped consent future (token cancelled, hub untouched) must
/// close it too. Deny without showing / close as denied.
fn confirm_stale(
    entry_epoch: Option<u64>,
    hub: Option<&SteeringHub>,
    cancel: Option<&ConfirmCancel>,
) -> bool {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return true;
    }
    match (entry_epoch, hub) {
        (Some(epoch), Some(hub)) => epoch != hub.cancel_epoch() || hub.is_cancelled(),
        _ => false,
    }
}

/// Rising edge of the physical Esc key. A synthetic Esc (the agent
/// pressing Esc in the app underneath) never denies, and the previous
/// level tracks the physical key through the synthetic window so a
/// key still held when it ends does not fire late.
#[cfg_attr(not(windows), allow(dead_code))]
fn esc_edge(prev_down: bool, down: bool, synthetic: bool) -> (bool, bool) {
    (down && !prev_down && !synthetic, down)
}

/// How long after the card appears keyboard answers stay disarmed.
/// The card deliberately never takes focus (the user's app keeps
/// it), so a plain `Y` typed into that app must never approve —
/// that was the old dead path's trap: `WM_KEYDOWN` Y/N could only
/// arrive after clicking the card, yet the hint promised them.
/// The working keyboard path is a chord, `Alt+Y` / `Alt+N`,
/// caught by a low-level hook while the card is up. The delay
/// (plus requiring the answer keys to be seen released) means a
/// chord already in flight when the card appears — meant for the
/// app underneath — cannot answer it.
#[cfg_attr(not(windows), allow(dead_code))]
const KEY_ARM_DELAY: Duration = Duration::from_millis(500);

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy)]
struct ConfirmKeyGate {
    opened: Instant,
    armed: bool,
}

/// Mouse answers arm on the same delay as keyboard chords. The
/// card appears top-center, over browser tabs and page content,
/// without taking focus: a click already in flight toward the
/// app underneath (press started before the card existed, release
/// lands on it) must not approve — or grant Bypass-all — before
/// the user has seen the card. Keyboard and voice answers were
/// gated; the mouse was the ungated path.
#[cfg_attr(not(windows), allow(dead_code))]
fn click_armed(opened: Instant, now: Instant) -> bool {
    now.duration_since(opened) >= KEY_ARM_DELAY
}

/// A mouse answer is a click that both starts and ends on the
/// same button, with the press after the arm delay. The delay
/// alone still let a press that began before the card existed
/// (a drag, a held button aimed at the app underneath) approve
/// by merely releasing over Allow/Bypass-all once 500 ms had
/// passed — the release was gated, the press origin was not.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Default)]
struct ConfirmClickGate {
    pressed: Option<HitBtn>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl ConfirmClickGate {
    fn press(&mut self, btn: HitBtn, armed: bool) {
        self.pressed = (armed && btn != HitBtn::None).then_some(btn);
    }

    fn release(&mut self, btn: HitBtn) -> Option<ConfirmOutcome> {
        match self.pressed.take() {
            Some(pressed) if pressed == btn => match btn {
                HitBtn::Allow => Some(ConfirmOutcome::Approved),
                HitBtn::Deny => Some(ConfirmOutcome::Denied),
                HitBtn::BypassAll => Some(ConfirmOutcome::BypassAll),
                HitBtn::None => None,
            },
            _ => None,
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
impl ConfirmKeyGate {
    fn new(opened: Instant) -> Self {
        Self { opened, armed: false }
    }

    /// Poll from the card timer: arms once the delay has passed
    /// and neither answer key is down, so a key held from before
    /// the card appeared (auto-repeat included) never answers it.
    fn poll(&mut self, now: Instant, answer_key_down: bool) -> bool {
        if !self.armed
            && !answer_key_down
            && now.duration_since(self.opened) >= KEY_ARM_DELAY
        {
            self.armed = true;
        }
        self.armed
    }

    fn armed(&self) -> bool {
        self.armed
    }
}

/// The global chord, as seen by the low-level keyboard hook.
/// Injected (synthetic) keys never answer: the agent must not be
/// able to approve its own confirmation by sending Alt+Y at the
/// app underneath, which the synthetic-input guard permits while
/// the card is not foreground.
#[cfg_attr(not(windows), allow(dead_code))]
fn chord_outcome(vk: u32, alt_down: bool, injected: bool) -> Option<ConfirmOutcome> {
    if injected || !alt_down {
        return None;
    }
    match vk {
        v if v == 'Y' as u32 => Some(ConfirmOutcome::Approved),
        v if v == 'N' as u32 => Some(ConfirmOutcome::Denied),
        _ => None,
    }
}

/// Plain keys, only reachable when the card itself has focus
/// (the user clicked its body). Esc is handled by the global
/// rising-edge poll as well; both deny.
#[cfg_attr(not(windows), allow(dead_code))]
fn key_outcome(vk: u32) -> Option<ConfirmOutcome> {
    match vk {
        v if v == 'Y' as u32 => Some(ConfirmOutcome::Approved),
        v if v == 'N' as u32 => Some(ConfirmOutcome::Denied),
        _ => None,
    }
}

const CARD_W: i32 = 432;
const CARD_H: i32 = 164;
#[cfg(windows)]
const TIMER_POLL_ID: usize = 0xC0F1;
/// Posted by the keyboard hook to the card: wparam is the answer vk.
#[cfg(windows)]
const WM_CONFIRM_CHORD: u32 = WM_APP + 41;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmRequest {
    pub action: String,
    pub target: String,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmOutcome {
    Approved,
    Denied,
    /// Approves this action AND toggles Bypass Action Permissions ON (`confirm_dialog_enabled = false`).
    BypassAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitBtn {
    None,
    Allow,
    Deny,
    BypassAll,
}

/// Caps a card field at `max` chars, marking the cut. Card fields
/// carry caller-controlled text (MCP tool args, window titles, UIA
/// labels) with no length bound; the dialog only ever shows a
/// bounded prefix, so the rest is dropped here instead of being
/// handed unbounded to osascript/GTK or the renderer.
fn cap_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((byte, _)) => format!("{}… (truncated)", &s[..byte]),
    }
}

impl ConfirmRequest {
    #[allow(dead_code)]
    pub fn format_body(&self) -> String {
        let mut s = format!(
            "Action: {}\nTarget: {}",
            cap_chars(self.action.trim(), 512),
            if self.target.trim().is_empty() {
                "Active window".to_string()
            } else {
                cap_chars(self.target.trim(), 512)
            }
        );
        if !self.detail.trim().is_empty() {
            s.push_str("\nDetails: ");
            s.push_str(&cap_chars(self.detail.trim(), 2000));
        }
        s
    }
}

fn is_refusal(word: &str) -> bool {
    matches!(
        word,
        "no" | "nope" | "nah" | "deny" | "denied" | "cancel" | "stop" | "abort" | "reject" | "don't"
    )
}

/// Classifies a live spoken phrase heard while the confirmation card is active.
#[allow(dead_code)]
pub fn classify_voice_approval(transcript: &str) -> Option<ConfirmOutcome> {
    // Before the English words, because "Okay, jangan" is a refusal.
    if let Some(approved) = buadive_core::indonesian::answer(transcript) {
        return Some(if approved { ConfirmOutcome::Approved } else { ConfirmOutcome::Denied });
    }
    // There is no Romanian phrase for turning confirmations off. That needs the button or the English one.
    if let Some(approved) = buadive_core::romanian::answer(transcript) {
        return Some(if approved { ConfirmOutcome::Approved } else { ConfirmOutcome::Denied });
    }
    // "Haan, kar do" approves, "bilkul nahi" / "mat karo" denies. A Hindi
    // approval must stand alone, so "haan, bypass all" still reaches the
    // bypass phrases below.
    if let Some(approved) = buadive_core::hindi::answer(transcript) {
        return Some(if approved { ConfirmOutcome::Approved } else { ConfirmOutcome::Denied });
    }
    let norm: String = transcript
        .to_ascii_lowercase()
        .replace('’', "'")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '\'' || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect();
    let clean = norm.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return None;
    }

    // Words left once the bypass phrases are taken out. "Don't ask again" is a bypass phrase,
    // but the "don't" in "No, don't bypass" is a refusal.
    let mut rest = clean.clone();
    for phrase in [
        "bypass all",
        "always allow",
        "bypass permissions",
        "bypass action",
        "bypass",
        "stop asking",
        "don't ask again",
        "do not ask again",
    ] {
        rest = rest.replace(phrase, " ");
    }
    if rest != clean {
        let refused = rest.split_whitespace().any(|t| is_refusal(t) || matches!(t, "not" | "never" | "dont"));
        return Some(if refused { ConfirmOutcome::Denied } else { ConfirmOutcome::BypassAll });
    }

    let tokens: Vec<&str> = clean.split_whitespace().collect();
    let has_deny = tokens.iter().any(|t| is_refusal(t)) || clean.contains("do not")
        || clean.contains("never mind")
        || clean.contains("nevermind");
    if has_deny {
        return Some(ConfirmOutcome::Denied);
    }

    let has_allow = tokens.iter().any(|t| {
        matches!(
            *t,
            "yes" | "yeah" | "yep" | "yup" | "allow" | "approve" | "approved" | "confirm" | "confirmed" | "okay" | "ok" | "sure" | "continue"
        )
    }) || clean.contains("go ahead")
        || clean.contains("do it")
        || clean.contains("send it")
        || clean.contains("post it")
        || clean.contains("submit it");
    if has_allow {
        return Some(ConfirmOutcome::Approved);
    }
    None
}

/// The transcript grows while the person is still speaking, so "Da" may be the start of "Dar nu trimite".
/// A refusal counts at once. An approval counts once the words have stayed the same for a moment.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
#[derive(Default)]
struct SpokenAnswer {
    words: String,
    since: Option<Instant>,
}

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
impl SpokenAnswer {
    /// Longer than the gap between two live updates on a laptop CPU.
    const SETTLED: Duration = Duration::from_millis(900);

    fn update(&mut self, heard: &str, now: Instant) -> Option<ConfirmOutcome> {
        // The final transcript often differs only in punctuation, which must not restart the wait.
        let words: String = heard.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
        if words != self.words {
            self.words = words;
            self.since = Some(now);
        }
        let outcome = classify_voice_approval(heard)?;
        let settled = self.since.is_some_and(|t| now.duration_since(t) >= Self::SETTLED);
        (outcome == ConfirmOutcome::Denied || settled).then_some(outcome)
    }
}

#[cfg(windows)]
struct ActiveConfirm {
    req: ConfirmRequest,
    scale: f32,
    hover: HitBtn,
    outcome: Option<ConfirmOutcome>,
    voice_listening: bool,
    heard: String,
    answer: SpokenAnswer,
    voice: Option<VoiceEngine>,
    hub: Option<SteeringHub>,
    entry_epoch: Option<u64>,
    cancel: Option<ConfirmCancel>,
    started: Instant,
    /// Esc level when the card opened / last poll: only a fresh press denies,
    /// so an Esc already held (e.g. cancelling the task) is not re-read as input.
    esc_prev: bool,
    key_gate: ConfirmKeyGate,
    click_gate: ConfirmClickGate,
    /// Whether the Alt+Y/Alt+N hook installed; the hint must not
    /// promise a keyboard path that is not actually live.
    keyboard_hook_active: bool,
}

#[cfg(windows)]
static CONFIRM_STATE: OnceLock<Mutex<Option<ActiveConfirm>>> = OnceLock::new();
#[cfg(windows)]
static CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();

#[cfg(windows)]
static CONFIRM_REG_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
fn confirm_reg_id() -> u64 {
    let existing = CONFIRM_REG_ID.load(std::sync::atomic::Ordering::Acquire);
    if existing != 0 {
        return existing;
    }
    let id = buadive_cursor::register_own_window(
        "Confirm card",
        buadive_cursor::OwnWindowRect::from_xywh(0, 0, 0, 0),
        true,
    );
    buadive_cursor::set_own_window_visible(id, false);
    match CONFIRM_REG_ID.compare_exchange(
        0, id,
        std::sync::atomic::Ordering::AcqRel,
        std::sync::atomic::Ordering::Acquire,
    ) {
        Ok(_) => id,
        Err(winner) => {
            buadive_cursor::unregister_own_window(id);
            winner
        }
    }
}

#[cfg(windows)]
fn state_slot() -> &'static Mutex<Option<ActiveConfirm>> {
    CONFIRM_STATE.get_or_init(|| Mutex::new(None))
}

#[allow(dead_code)]
struct ConfirmGuard {
    voice: Option<VoiceEngine>,
    started_mic_temporarily: bool,
}

impl Drop for ConfirmGuard {
    fn drop(&mut self) {
        set_confirm_dialog_hwnd(0);
        #[cfg(windows)]
        buadive_cursor::set_own_window_visible(confirm_reg_id(), false);
        if let Some(ref v) = self.voice {
            v.set_confirm_intercept(false);
            if self.started_mic_temporarily {
                v.stop_listening();
            }
        }
        #[cfg(windows)]
        {
            *state_slot().lock() = None;
        }
    }
}

fn btn_rects() -> (
    (f32, f32, f32, f32),
    (f32, f32, f32, f32),
    (f32, f32, f32, f32),
) {
    // Logical coordinates inside (CARD_W x CARD_H)
    let by = CARD_H as f32 - 46.0;
    let bh = 30.0;
    let bypass = (18.0, by, 108.0, bh);
    let deny = (CARD_W as f32 - 186.0, by, 76.0, bh);
    let allow = (CARD_W as f32 - 100.0, by, 82.0, bh);
    (bypass, deny, allow)
}

#[allow(dead_code)]
fn hit_test(lx: f32, ly: f32) -> HitBtn {
    let (bypass, deny, allow) = btn_rects();
    let in_rect = |(x, y, w, h): (f32, f32, f32, f32)| lx >= x && lx <= x + w && ly >= y && ly <= y + h;
    if in_rect(allow) {
        HitBtn::Allow
    } else if in_rect(deny) {
        HitBtn::Deny
    } else if in_rect(bypass) {
        HitBtn::BypassAll
    } else {
        HitBtn::None
    }
}

#[allow(dead_code)]
fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let k = r * 0.55228475;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

#[allow(dead_code)]
fn truncate_to_width(s: &str, max_px: f32, size: f32, font: Option<&fontdue::Font>) -> String {
    // Bound the scan first: the card is ~400px wide, so nothing past
    // a few hundred chars can ever be visible, and zero-width input
    // (combining marks from a window title) would otherwise keep the
    // clone-per-char loop below quadratic in an unbounded string.
    let bounded: String = s.chars().take(512).collect();
    if bounded.len() == s.len() && measure_text(&bounded, size, font) <= max_px {
        return bounded;
    }
    let mut out = String::new();
    for ch in bounded.chars() {
        let mut next = out.clone();
        next.push(ch);
        next.push('…');
        if measure_text(&next, size, font) > max_px {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

/// Renders the dark monotone confirmation card into a premultiplied RGBA `Pixmap`
/// (shared by both the live layered Win32 popup and headless UI preview tests).
#[allow(dead_code)]
pub fn render_confirm_card_pixmap(
    req: &ConfirmRequest,
    scale: f32,
    hover: HitBtn,
    voice_listening: bool,
    heard: &str,
    keyboard_hook_active: bool,
) -> Option<Pixmap> {
    let lw = CARD_W as f32;
    let lh = CARD_H as f32;
    let w = (lw * scale).round().max(1.0) as u32;
    let h = (lh * scale).round().max(1.0) as u32;
    let mut pm = Pixmap::new(w, h)?;
    let tr = Transform::from_scale(scale, scale);

    let mut paint = Paint::default();
    paint.anti_alias = true;

    // Obsidian monotone card body + crisp hairline border (no glow, no harsh warning colors)
    if let Some(body) = rounded_rect(1.0, 1.0, lw - 2.0, lh - 2.0, 16.0) {
        paint.set_color(Color::from_rgba8(11, 11, 13, 248));
        pm.fill_path(&body, &paint, FillRule::Winding, tr, None);

        paint.set_color(Color::from_rgba8(42, 42, 48, 255));
        let stroke = Stroke {
            width: 1.0,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&body, &paint, &stroke, tr, None);
    }

    let font_reg = inter(false);
    let font_bold = inter(true);

    // Subtle monochrome shield glyph
    let sx = 24.0;
    let sy = 25.0;
    let mut shield = PathBuilder::new();
    shield.move_to(sx, sy - 6.5);
    shield.line_to(sx + 5.5, sy - 4.2);
    shield.line_to(sx + 5.0, sy + 1.5);
    shield.line_to(sx, sy + 6.5);
    shield.line_to(sx - 5.0, sy + 1.5);
    shield.line_to(sx - 5.5, sy - 4.2);
    shield.close();
    if let Some(p) = shield.finish() {
        paint.set_color(Color::from_rgba8(228, 228, 232, 230));
        let st = Stroke { width: 1.35, line_join: LineJoin::Round, ..Stroke::default() };
        pm.stroke_path(&p, &paint, &st, tr, None);
    }

    // Title
    if let Some(fb) = font_bold {
        draw_text(
            &mut pm,
            fb,
            "Confirm action",
            14.0 * scale,
            (38.0 * scale).round() as i32,
            (29.5 * scale).round() as i32,
            (244, 244, 246),
        );
    }

    // Right-side monochrome voice hint pill
    let hint_text = if !heard.trim().is_empty() {
        truncate_to_width(&format!("Heard: \"{}\"", heard.trim()), 180.0 * scale, 10.5 * scale, font_reg)
    } else if voice_listening {
        "Say \"Yes\" or \"No\"".to_string()
    } else if keyboard_hook_active {
        "Alt+Y Allow · Alt+N Deny".to_string()
    } else {
        "Click Allow · Esc = Deny".to_string()
    };
    let hint_w = (measure_text(&hint_text, 10.5 * scale, font_reg) / scale + 16.0).min(196.0);
    let hint_x = lw - 16.0 - hint_w;
    if let Some(pill) = rounded_rect(hint_x, 14.0, hint_w, 21.0, 10.5) {
        paint.set_color(Color::from_rgba8(24, 24, 28, 255));
        pm.fill_path(&pill, &paint, FillRule::Winding, tr, None);
        paint.set_color(Color::from_rgba8(48, 48, 56, 255));
        pm.stroke_path(&pill, &paint, &Stroke { width: 0.9, ..Stroke::default() }, tr, None);
    }
    if let Some(fr) = font_reg {
        draw_text(
            &mut pm,
            fr,
            &hint_text,
            10.5 * scale,
            ((hint_x + 8.0) * scale).round() as i32,
            (28.0 * scale).round() as i32,
            if voice_listening { (212, 212, 220) } else { (148, 148, 158) },
        );
    }

    // Subtle divider line
    paint.set_color(Color::from_rgba8(32, 32, 38, 255));
    if let Some(div) = rounded_rect(16.0, 44.0, lw - 32.0, 1.0, 0.5) {
        pm.fill_path(&div, &paint, FillRule::Winding, tr, None);
    }

    // Action + Target lines
    let action_line = truncate_to_width(
        if req.action.trim().is_empty() { "Consequential action" } else { req.action.trim() },
        (lw - 36.0) * scale,
        13.2 * scale,
        font_bold,
    );
    let target_raw = if req.target.trim().is_empty() {
        "Active window".to_string()
    } else {
        req.target.trim().to_string()
    };
    let target_line = truncate_to_width(&target_raw, (lw - 36.0) * scale, 11.6 * scale, font_reg);

    if let Some(fb) = font_bold {
        draw_text(
            &mut pm,
            fb,
            &action_line,
            13.2 * scale,
            (18.0 * scale).round() as i32,
            (69.0 * scale).round() as i32,
            (238, 238, 242),
        );
    }
    if let Some(fr) = font_reg {
        draw_text(
            &mut pm,
            fr,
            &target_line,
            11.6 * scale,
            (18.0 * scale).round() as i32,
            (91.0 * scale).round() as i32,
            (146, 146, 156),
        );
    }

    // Buttons row: [Bypass all]               [Deny]  [Allow]
    let (bypass_r, deny_r, allow_r) = btn_rects();

    // Bypass all (muted ghost pill)
    if let Some(p) = rounded_rect(bypass_r.0, bypass_r.1, bypass_r.2, bypass_r.3, 9.0) {
        let bg = if hover == HitBtn::BypassAll {
            Color::from_rgba8(34, 34, 40, 255)
        } else {
            Color::from_rgba8(20, 20, 24, 255)
        };
        paint.set_color(bg);
        pm.fill_path(&p, &paint, FillRule::Winding, tr, None);
        paint.set_color(Color::from_rgba8(44, 44, 52, 255));
        pm.stroke_path(&p, &paint, &Stroke { width: 1.0, ..Stroke::default() }, tr, None);
    }
    if let Some(fr) = font_reg {
        let lbl = "Bypass all";
        let tw = measure_text(lbl, 11.5 * scale, Some(fr)) / scale;
        draw_text(
            &mut pm,
            fr,
            lbl,
            11.5 * scale,
            ((bypass_r.0 + (bypass_r.2 - tw) * 0.5) * scale).round() as i32,
            ((bypass_r.1 + 19.0) * scale).round() as i32,
            if hover == HitBtn::BypassAll { (236, 236, 240) } else { (152, 152, 162) },
        );
    }

    // Deny (monochrome secondary dark pill)
    if let Some(p) = rounded_rect(deny_r.0, deny_r.1, deny_r.2, deny_r.3, 9.0) {
        let bg = if hover == HitBtn::Deny {
            Color::from_rgba8(46, 46, 54, 255)
        } else {
            Color::from_rgba8(28, 28, 34, 255)
        };
        paint.set_color(bg);
        pm.fill_path(&p, &paint, FillRule::Winding, tr, None);
        paint.set_color(Color::from_rgba8(64, 64, 74, 255));
        pm.stroke_path(&p, &paint, &Stroke { width: 1.0, ..Stroke::default() }, tr, None);
    }
    if let Some(fb) = font_bold {
        let lbl = "Deny";
        let tw = measure_text(lbl, 12.0 * scale, Some(fb)) / scale;
        draw_text(
            &mut pm,
            fb,
            lbl,
            12.0 * scale,
            ((deny_r.0 + (deny_r.2 - tw) * 0.5) * scale).round() as i32,
            ((deny_r.1 + 19.5) * scale).round() as i32,
            (236, 236, 240),
        );
    }

    // Allow (high-contrast monochrome white pill with obsidian text)
    if let Some(p) = rounded_rect(allow_r.0, allow_r.1, allow_r.2, allow_r.3, 9.0) {
        let bg = if hover == HitBtn::Allow {
            Color::from_rgba8(255, 255, 255, 255)
        } else {
            Color::from_rgba8(236, 236, 240, 255)
        };
        paint.set_color(bg);
        pm.fill_path(&p, &paint, FillRule::Winding, tr, None);
    }
    if let Some(fb) = font_bold {
        let lbl = "Allow";
        let tw = measure_text(lbl, 12.0 * scale, Some(fb)) / scale;
        draw_text(
            &mut pm,
            fb,
            lbl,
            12.0 * scale,
            ((allow_r.0 + (allow_r.2 - tw) * 0.5) * scale).round() as i32,
            ((allow_r.1 + 19.5) * scale).round() as i32,
            (11, 11, 13),
        );
    }

    Some(pm)
}

#[cfg(windows)]
fn present_confirm_window(hwnd: HWND) {
    let guard = state_slot().lock();
    let Some(st) = guard.as_ref() else { return };
    let Some(pm) = render_confirm_card_pixmap(
        &st.req,
        st.scale,
        st.hover,
        st.voice_listening,
        &st.heard,
        st.keyboard_hook_active,
    ) else {
        return;
    };
    let w = pm.width() as i32;
    let h = pm.height() as i32;
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800);
    let left = (screen_w - w) / 2;
    let top = (78.0 * st.scale).round() as i32;
    drop(guard);
    // Self-click guard registry: the card is interactive own UI;
    // a coordinate press on it must be refused before dispatch
    // (the hwnd gate alone only fires when the planner aimed at
    // the card itself, not when it aimed underneath it).
    buadive_cursor::update_own_window_rect(
        confirm_reg_id(),
        buadive_cursor::OwnWindowRect::from_xywh(left, top, w, h),
    );

    unsafe {
        let hdc_mem = CreateCompatibleDC(None);
        if hdc_mem.is_invalid() {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(hdc_mem, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(hdc_mem);
            return;
        };
        if !bits.is_null() {
            let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
            for (src, out) in pm.data().chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                out[0] = src[2]; // B
                out[1] = src[1]; // G
                out[2] = src[0]; // R
                out[3] = src[3]; // A
            }
        }
        let old = SelectObject(hdc_mem, hbmp);
        let pt_dst = POINT { x: left, y: top };
        let size = SIZE { cx: w, cy: h };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            Some(&pt_dst),
            Some(&size),
            hdc_mem,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        let _ = SelectObject(hdc_mem, old);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(hdc_mem);
    }
}

/// Card window the keyboard hook posts chords to; 0 when no card
/// is up. Only one card exists at a time, in this process or any
/// other sharing the profile (`acquire_consent`).
#[cfg(windows)]
static CONFIRM_HOOK_HWND: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);

/// Mirror of the card's `ConfirmKeyGate` for the hook, which cannot
/// take the state lock. Until the gate arms, Alt+Y/Alt+N belong to
/// the app underneath: swallowing a chord the card then ignores
/// (in-flight when it appeared) eats the user's keystroke for
/// nothing. The wndproc re-checks the gate itself on receipt, so
/// this flag only decides swallow-vs-pass-through.
#[cfg(windows)]
static CONFIRM_KEY_ARMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Low-level keyboard hook, installed only while the card is up.
/// It exists because the card never takes focus: plain Y/N typed
/// into the user's app must not answer, and stealing focus for a
/// modal card would swallow the user's typing (and risk an
/// in-flight `y` approving). Alt+Y / Alt+N is deliberate, works
/// from any app, and the hook can tell physical keys from the
/// agent's synthetic ones (`LLKHF_INJECTED`), which a hotkey or
/// `GetAsyncKeyState` poll cannot. The chord is swallowed so the
/// app underneath does not also act on it. Callback stays trivial
/// (classify + post) so Windows never times the hook out.
#[cfg(windows)]
unsafe extern "system" fn confirm_keyboard_hook(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == HC_ACTION as i32
        && (wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN)
    {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let outcome = chord_outcome(
            info.vkCode,
            info.flags.contains(LLKHF_ALTDOWN),
            info.flags.contains(LLKHF_INJECTED),
        );
        if outcome.is_some()
            && CONFIRM_KEY_ARMED.load(std::sync::atomic::Ordering::Acquire)
        {
            let raw = CONFIRM_HOOK_HWND.load(std::sync::atomic::Ordering::Acquire);
            if raw != 0 {
                // Swallow only when the card actually got the chord;
                // a failed post must not eat the keystroke silently.
                let posted = unsafe {
                    PostMessageW(
                        HWND(raw as *mut _),
                        WM_CONFIRM_CHORD,
                        WPARAM(info.vkCode as usize),
                        LPARAM(0),
                    )
                };
                if posted.is_ok() {
                    return LRESULT(1);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(windows)]
unsafe extern "system" fn confirm_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let changed = {
                let mut g = state_slot().lock();
                if let Some(st) = g.as_mut() {
                    let next = hit_test(x / st.scale, y / st.scale);
                    if next != st.hover {
                        st.hover = next;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if changed {
                present_confirm_window(hwnd);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let is_btn = state_slot()
                .lock()
                .as_ref()
                .is_some_and(|st| st.hover != HitBtn::None);
            unsafe {
                let id = if is_btn { IDC_HAND } else { IDC_ARROW };
                if let Ok(cur) = LoadCursorW(None, id) {
                    SetCursor(cur);
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut g = state_slot().lock();
            if let Some(st) = g.as_mut() {
                let btn = hit_test(x / st.scale, y / st.scale);
                let armed = click_armed(st.started, Instant::now());
                st.click_gate.press(btn, armed);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let picked = {
                let mut g = state_slot().lock();
                match g.as_mut() {
                    Some(st) => {
                        let btn = hit_test(x / st.scale, y / st.scale);
                        let out = st.click_gate.release(btn);
                        if out.is_some() {
                            st.outcome = out;
                        }
                        out
                    }
                    None => None,
                }
            };
            if picked.is_some() {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        // Plain Y/N reach here only if the user clicked the card
        // body and gave it focus; Alt+Y/Alt+N arrive as
        // WM_CONFIRM_CHORD from the hook. Both are gated so a key
        // already in flight when the card appeared cannot answer
        // it. Esc denies immediately (also polled globally).
        WM_KEYDOWN | WM_CONFIRM_CHORD => {
            let vk = wparam.0 as u32;
            let out = if vk == VK_ESCAPE.0 as u32 && msg == WM_KEYDOWN {
                Some(ConfirmOutcome::Denied)
            } else {
                key_outcome(vk)
            };
            let accepted = out.is_some_and(|dec| {
                let mut g = state_slot().lock();
                match g.as_mut() {
                    Some(st) if st.key_gate.armed() => {
                        st.outcome = Some(dec);
                        true
                    }
                    _ => false,
                }
            });
            if accepted {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let mut should_close = false;
            let mut needs_redraw = false;

            // Global Esc cancels immediately even when unfocused (rising edge only)
            let esc_down = unsafe { (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16) & 0x8000 != 0 };
            {
                let mut g = state_slot().lock();
                if let Some(st) = g.as_mut() {
                    let answer_down = unsafe {
                        (GetAsyncKeyState('Y' as i32) as u16) & 0x8000 != 0
                            || (GetAsyncKeyState('N' as i32) as u16) & 0x8000 != 0
                    };
                    let armed = st.key_gate.poll(Instant::now(), answer_down);
                    CONFIRM_KEY_ARMED.store(armed, std::sync::atomic::Ordering::Release);
                    let (esc_edge, esc_prev) = esc_edge(
                        st.esc_prev,
                        esc_down,
                        buadive_cursor::is_synthetic_escape_active(),
                    );
                    st.esc_prev = esc_prev;
                    if esc_edge
                        || confirm_timed_out(st.started, Instant::now())
                        || confirm_stale(st.entry_epoch, st.hub.as_ref(), st.cancel.as_ref())
                    {
                        st.outcome = Some(ConfirmOutcome::Denied);
                        should_close = true;
                    } else if let Some(ref v) = st.voice {
                        let heard = v.confirm_transcript();
                        if heard != st.heard {
                            st.heard = heard.clone();
                            needs_redraw = true;
                        }
                        if let Some(dec) = st.answer.update(&heard, Instant::now()) {
                            st.outcome = Some(dec);
                            should_close = true;
                        }
                    }
                }
            }
            if should_close {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            } else if needs_redraw {
                present_confirm_window(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_POLL_ID);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Shows the sleek dark monotone confirmation popup (without voice/hub context, e.g. MCP/CLI).
pub fn request_human_confirmation(req: &ConfirmRequest) -> ConfirmOutcome {
    request_human_confirmation_live(req, None, None, None)
}

/// Return answers "Deny", so a key pressed as the dialog appears can't approve anything.
#[cfg(target_os = "macos")]
fn confirm_script(req: &ConfirmRequest) -> String {
    let body = req
        .format_body()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!(
        "button returned of (display dialog \"{body}\" with title \"BUA Dive — Confirm\" buttons {{\"Bypass all\", \"Deny\", \"Allow\"}} default button \"Deny\" cancel button \"Deny\")"
    )
}

/// Shows the confirmation prompt with live voice Yes/No approval, Stop/Esc cancellation,
/// and a 1-click "Bypass all" button.
#[cfg(target_os = "macos")]
pub fn request_human_confirmation_live(
    req: &ConfirmRequest,
    _voice: Option<VoiceEngine>,
    hub: Option<SteeringHub>,
    cancel: Option<ConfirmCancel>,
) -> ConfirmOutcome {
    let entry_epoch = hub.as_ref().map(|h| h.cancel_epoch());
    let Some(_consent) = acquire_consent(entry_epoch, hub.as_ref(), cancel.as_ref()) else {
        return ConfirmOutcome::Denied;
    };
    if confirm_stale(entry_epoch, hub.as_ref(), cancel.as_ref()) {
        return ConfirmOutcome::Denied;
    }
    let script = confirm_script(req);
    // Bounded wait: poll the dialog so timeout / hub cancel deny instead of
    // blocking the agent on an unanswered osascript forever.
    let started = Instant::now();
    let mut child = match std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdout(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return ConfirmOutcome::Denied,
    };
    let out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break child.wait_with_output(),
            Ok(None) => {
                if confirm_timed_out(started, Instant::now())
                    || confirm_stale(entry_epoch, hub.as_ref(), cancel.as_ref())
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    return ConfirmOutcome::Denied;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => break Err(e),
        }
    };
    match out {
        Ok(o) if o.status.success() => {
            let txt = String::from_utf8_lossy(&o.stdout);
            if txt.contains("Bypass") {
                ConfirmOutcome::BypassAll
            } else if txt.contains("Allow") {
                ConfirmOutcome::Approved
            } else {
                ConfirmOutcome::Denied
            }
        }
        _ => ConfirmOutcome::Denied,
    }
}

/// Shows the sleek dark monotone confirmation popup with live voice Yes/No approval,
/// Stop/Esc cancellation, and a 1-click "Bypass all" button.
#[cfg(windows)]
pub fn request_human_confirmation_live(
    req: &ConfirmRequest,
    voice: Option<VoiceEngine>,
    hub: Option<SteeringHub>,
    cancel: Option<ConfirmCancel>,
) -> ConfirmOutcome {
    let entry_epoch = hub.as_ref().map(|h| h.cancel_epoch());
    let Some(_consent) = acquire_consent(entry_epoch, hub.as_ref(), cancel.as_ref()) else {
        return ConfirmOutcome::Denied;
    };
    if confirm_stale(entry_epoch, hub.as_ref(), cancel.as_ref()) {
        return ConfirmOutcome::Denied;
    }
    let mut started_mic_temporarily = false;
    let voice_listening = if let Some(ref v) = voice {
        v.set_confirm_intercept(true);
        if v.is_listening() {
            true
        } else if v.is_ready() {
            v.start_listening();
            started_mic_temporarily = true;
            true
        } else {
            false
        }
    } else {
        false
    };

    let _guard = ConfirmGuard {
        voice: voice.clone(),
        started_mic_temporarily,
    };

    let class_name = w!("BUADiveDarkConfirmCard");
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CLASS_REGISTERED.get_or_init(|| {
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(confirm_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassW(&wc) != 0
        });

        let hwnd = match CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name,
            w!("BUA Dive — Confirm"),
            WS_POPUP,
            0,
            0,
            CARD_W,
            CARD_H,
            None,
            None,
            hinst,
            None,
        ) {
            Ok(h) if !h.0.is_null() => h,
            _ => return ConfirmOutcome::Denied,
        };

        set_confirm_dialog_hwnd(hwnd.0 as isize);

        // Alt+Y/Alt+N from any app, without taking focus. If the
        // hook cannot install, the hint falls back to click/Esc
        // instead of promising a dead keyboard path.
        CONFIRM_KEY_ARMED.store(false, std::sync::atomic::Ordering::Release);
        CONFIRM_HOOK_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::Release);
        let keyboard_hook = SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(confirm_keyboard_hook),
            hinst,
            0,
        )
        .ok();
        if keyboard_hook.is_none() {
            CONFIRM_HOOK_HWND.store(0, std::sync::atomic::Ordering::Release);
        }

        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32 / 96.0;
        let scale = dpi.clamp(1.0, 2.5);
        let opened = Instant::now();
        *state_slot().lock() = Some(ActiveConfirm {
            req: req.clone(),
            scale,
            hover: HitBtn::None,
            outcome: None,
            voice_listening,
            heard: String::new(),
            answer: SpokenAnswer::default(),
            voice,
            hub,
            entry_epoch,
            cancel,
            started: opened,
            esc_prev: (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16) & 0x8000 != 0,
            key_gate: ConfirmKeyGate::new(opened),
            click_gate: ConfirmClickGate::default(),
            keyboard_hook_active: keyboard_hook.is_some(),
        });

        present_confirm_window(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_SHOWWINDOW | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE,
        );
        if SetTimer(hwnd, TIMER_POLL_ID, 35, None) == 0 {
            // No poll timer means no timeout/Esc/voice path: deny by
            // destroying the card, then still run the loop below so
            // the queued WM_QUIT is consumed here, not by the next
            // dialog (or the notch) on this thread.
            if let Some(st) = state_slot().lock().as_mut() {
                st.outcome = Some(ConfirmOutcome::Denied);
            }
            let _ = DestroyWindow(hwnd);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // The hook lives exactly as long as the card: Alt+Y/N go
        // back to the app underneath the moment it closes.
        CONFIRM_KEY_ARMED.store(false, std::sync::atomic::Ordering::Release);
        CONFIRM_HOOK_HWND.store(0, std::sync::atomic::Ordering::Release);
        if let Some(hook) = keyboard_hook {
            let _ = UnhookWindowsHookEx(hook);
        }
    }

    outcome_or_deny(state_slot().lock().as_ref().and_then(|st| st.outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_yes_no_and_bypass_phrases_classify_accurately() {
        for yes in ["Yes", "yeah go ahead", "allow it", "approve", "send it", "okay"] {
            assert_eq!(classify_voice_approval(yes), Some(ConfirmOutcome::Approved), "{yes}");
        }
        for no in ["No", "nope", "cancel", "deny", "stop", "don't do it", "never mind"] {
            assert_eq!(classify_voice_approval(no), Some(ConfirmOutcome::Denied), "{no}");
        }
        for bypass in ["bypass all", "always allow", "stop asking", "bypass permissions"] {
            assert_eq!(classify_voice_approval(bypass), Some(ConfirmOutcome::BypassAll), "{bypass}");
        }
        assert_eq!(classify_voice_approval("um let me see"), None);
    }

    #[test]
    fn a_refusal_wins_over_a_bypass_phrase() {
        for no in [
            "No, don't bypass", "Don't bypass all", "Do not bypass permissions", "Never bypass", "Bypass? No!",
            "Don't always allow", "No, don’t always allow it", "Don't stop asking",
        ] {
            assert_eq!(classify_voice_approval(no), Some(ConfirmOutcome::Denied), "{no}");
        }
        // These contain "stop" or "don't" themselves, which is not a refusal.
        for bypass in [
            "Stop asking", "Don't ask again", "Do not ask again", "Yes, don't ask again",
            "Always allow, don't ask again", "Bypass all and stop asking",
        ] {
            assert_eq!(classify_voice_approval(bypass), Some(ConfirmOutcome::BypassAll), "{bypass}");
        }
    }

    #[test]
    fn indonesian_refusals_win_over_an_english_yes() {
        for no in ["Okay, jangan", "Tidak ok", "Jangan confirm", "Jangan"] {
            assert_eq!(classify_voice_approval(no), Some(ConfirmOutcome::Denied), "{no}");
        }
        assert_eq!(classify_voice_approval("Ya, lanjutkan"), Some(ConfirmOutcome::Approved));
        assert_eq!(classify_voice_approval("Itu apa ya?"), None);
    }

    #[test]
    fn romanian_refusals_win_and_only_a_clear_yes_approves() {
        for no in [
            "Nu", "Nu, mersi", "Okay, nu", "Da, nu trimite", "Anulează", "Oprește", "Nu mă mai întreba",
            // How Parakeet Ultra writes a lone "Nu", "Stai" or "Oprește".
            "No.", "Non.", "Ну.", "Стай.", "Стоп.", "Obrešte.",
        ] {
            assert_eq!(classify_voice_approval(no), Some(ConfirmOutcome::Denied), "{no}");
        }
        for yes in ["Da", "Да.", "Da, te rog", "Da, trimite-l", "Sigur", "De acord"] {
            assert_eq!(classify_voice_approval(yes), Some(ConfirmOutcome::Approved), "{yes}");
        }
        for unclear in ["Da ce face asta?", "Trimite un mesaj", "Ce este asta"] {
            assert_eq!(classify_voice_approval(unclear), None, "{unclear}");
        }
    }

    #[test]
    fn hindi_refusals_win_and_only_a_clear_haan_approves() {
        for no in ["Nahi", "Bilkul nahi", "Mat karo", "Haan nahi", "Okay, nahi", "नहीं", "मत करो"] {
            assert_eq!(classify_voice_approval(no), Some(ConfirmOutcome::Denied), "{no}");
        }
        for yes in ["Haan", "Haan, kar do", "Theek hai", "Bilkul", "हाँ", "ठीक है"] {
            assert_eq!(classify_voice_approval(yes), Some(ConfirmOutcome::Approved), "{yes}");
        }
        // An approval opening a longer sentence is not an answer, and the
        // English bypass phrases still work after a Hindi yes/no.
        assert_eq!(classify_voice_approval("Haan, youtube kholo"), None);
        assert_eq!(classify_voice_approval("Haan, bypass all"), Some(ConfirmOutcome::BypassAll));
        assert_eq!(classify_voice_approval("Nahi, bypass all"), Some(ConfirmOutcome::Denied));
        assert_eq!(classify_voice_approval("always allow"), Some(ConfirmOutcome::BypassAll));
        // Hindi consent fragments never approve; reported consent neither.
        for unclear in ["Hai", "Kar", "Do", "Theek", "Sahi", "Ha", "Usne kaha haan kar do"] {
            assert_eq!(classify_voice_approval(unclear), None, "{unclear}");
        }
        assert_eq!(classify_voice_approval("Kar do"), Some(ConfirmOutcome::Approved));
    }

    #[test]
    fn a_spoken_yes_waits_for_the_rest_of_the_sentence() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);

        let mut answer = SpokenAnswer::default();
        assert_eq!(answer.update("", at(0)), None);
        assert_eq!(answer.update("Да", at(500)), None);
        assert_eq!(answer.update("Dar nu", at(950)), Some(ConfirmOutcome::Denied), "a refusal counts at once");

        let mut answer = SpokenAnswer::default();
        assert_eq!(answer.update("Da", at(500)), None);
        assert_eq!(answer.update("Da ce face", at(950)), None);
        assert_eq!(answer.update("Da ce face", at(5_000)), None, "a question is not an approval");

        let mut answer = SpokenAnswer::default();
        assert_eq!(answer.update("Da", at(500)), None);
        assert_eq!(answer.update("Da.", at(1_300)), None);
        assert_eq!(answer.update("Da.", at(1_400)), Some(ConfirmOutcome::Approved), "punctuation does not restart the wait");

        let mut answer = SpokenAnswer::default();
        assert_eq!(answer.update("always allow", at(0)), None);
        assert_eq!(answer.update("always allow", at(900)), Some(ConfirmOutcome::BypassAll));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn return_denies_in_the_mac_dialog() {
        let script = confirm_script(&ConfirmRequest {
            action: "Clicking \"Delete\"".into(),
            target: String::new(),
            detail: String::new(),
        });
        assert!(script.contains(r#"default button "Deny""#), "{script}");
        assert!(script.contains(r#"Clicking \"Delete\""#), "{script}");
    }

    #[test]
    fn unanswered_confirmation_times_out_to_deny() {
        let start = Instant::now();
        assert!(!confirm_timed_out(start, start + CONFIRM_TIMEOUT - Duration::from_millis(1)));
        assert!(confirm_timed_out(start, start + CONFIRM_TIMEOUT));
        assert_eq!(outcome_or_deny(None), ConfirmOutcome::Denied);
        assert_eq!(outcome_or_deny(Some(ConfirmOutcome::Approved)), ConfirmOutcome::Approved);
    }

    #[test]
    fn queued_confirmation_from_a_cancelled_run_is_stale() {
        let hub = SteeringHub::new();
        let entry = Some(hub.cancel_epoch());
        assert!(!confirm_stale(entry, Some(&hub), None), "same run, still valid");
        hub.request_cancel();
        assert!(confirm_stale(entry, Some(&hub), None), "cancelled while queued");
        hub.reset_for_run();
        assert!(confirm_stale(entry, Some(&hub), None),
            "a new run must not revive the dead run's card");
        assert!(!confirm_stale(None, Some(&hub), None), "no hub context (MCP/CLI)");
        assert!(!confirm_stale(entry, None, None));
    }

    #[test]
    fn consent_arbiter_blocks_second_card_until_first_releases() {
        let dir = std::env::temp_dir().join(format!("bua-arbiter-{}", std::process::id()));
        let lock = crate::instance::consent_lock_path(&dir.join("config.json"));
        let held = acquire_consent_at(&lock, Duration::from_secs(1), &mut || false)
            .expect("first card takes both slots");
        // Same-process second requester queues on the mutex, then
        // denies at the bound instead of stacking or waiting forever.
        assert!(
            acquire_consent_at(&lock, Duration::from_millis(150), &mut || false).is_none(),
            "second card denied while first is up"
        );
        drop(held);
        // Another process holding only the file lock blocks us too.
        let foreign =
            crate::instance::acquire_consent_lock_at(&lock, Duration::from_secs(1), &mut || false)
                .expect("foreign holder");
        assert!(
            acquire_consent_at(&lock, Duration::from_millis(150), &mut || false).is_none(),
            "foreign process's card blocks ours"
        );
        drop(foreign);
        assert!(acquire_consent_at(&lock, Duration::from_secs(1), &mut || false).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn card_fields_are_capped_before_rendering() {
        let req = ConfirmRequest {
            action: "a".repeat(100_000),
            target: "t".repeat(100_000),
            detail: "d".repeat(100_000),
        };
        let body = req.format_body();
        assert!(body.chars().count() < 3_200, "dialog body bounded: {}", body.len());
        assert!(body.contains("(truncated)"));
        // Zero-width combining marks never exceed the pixel budget;
        // the char cap is what bounds the scan.
        let zero_width = "\u{301}".repeat(100_000);
        assert!(truncate_to_width(&zero_width, 400.0, 12.0, None).chars().count() <= 513);
        assert_eq!(truncate_to_width("Allow", 400.0, 12.0, None), "Allow");
    }

    #[test]
    fn synthetic_escape_never_denies_and_held_key_does_not_fire_late() {
        // Agent presses Esc in the app underneath while the card is up.
        let (fire, prev) = esc_edge(false, true, true);
        assert!(!fire && prev);
        // Synthetic window ends while the key is still down.
        let (fire, prev) = esc_edge(prev, true, false);
        assert!(!fire, "no late fire from a held key");
        let (fire, prev) = esc_edge(prev, false, false);
        assert!(!fire && !prev);
        // A fresh physical press denies.
        let (fire, _) = esc_edge(prev, true, false);
        assert!(fire);
    }

    #[test]
    fn keyboard_chord_is_physical_alt_y_or_alt_n_only() {
        let (y, n) = ('Y' as u32, 'N' as u32);
        assert_eq!(chord_outcome(y, true, false), Some(ConfirmOutcome::Approved));
        assert_eq!(chord_outcome(n, true, false), Some(ConfirmOutcome::Denied));
        // Plain Y/N typed into the app underneath never answer: the
        // card holds no focus, so those keys are the app's.
        assert_eq!(chord_outcome(y, false, false), None);
        assert_eq!(chord_outcome(n, false, false), None);
        // The agent's synthetic Alt+Y must not approve its own card.
        assert_eq!(chord_outcome(y, true, true), None);
        assert_eq!(chord_outcome(n, true, true), None);
        assert_eq!(chord_outcome('B' as u32, true, false), None);
        // Plain keys are only for a card the user clicked into focus.
        assert_eq!(key_outcome(y), Some(ConfirmOutcome::Approved));
        assert_eq!(key_outcome(n), Some(ConfirmOutcome::Denied));
        assert_eq!(key_outcome('B' as u32), None);
    }

    #[test]
    fn keyboard_answers_arm_only_after_delay_and_key_release() {
        let opened = Instant::now();
        let at = |ms| opened + Duration::from_millis(ms);
        let mut gate = ConfirmKeyGate::new(opened);
        assert!(!gate.poll(at(0), false), "in-flight chord cannot answer");
        assert!(!gate.poll(at(499), false));
        assert!(gate.poll(at(500), false), "armed after the delay");
        assert!(gate.poll(at(600), true), "stays armed while answering");

        // A key held from before the card appeared (auto-repeat)
        // blocks arming until it is released and seen up.
        let mut gate = ConfirmKeyGate::new(opened);
        assert!(!gate.poll(at(500), true));
        assert!(!gate.poll(at(5_000), true), "held key never arms");
        assert!(gate.poll(at(5_100), false), "release, then a fresh press");
    }

    #[test]
    fn mouse_answer_needs_press_and_release_on_the_same_button() {
        // Release over Allow with no press on the card (drag or
        // held button from before it appeared): never approves,
        // however long the card has been up.
        let mut gate = ConfirmClickGate::default();
        assert_eq!(gate.release(HitBtn::Allow), None);
        // Press before the arm delay, release after it: the press
        // was aimed at the app underneath.
        gate.press(HitBtn::Allow, false);
        assert_eq!(gate.release(HitBtn::Allow), None);
        // Press on the card body, slide onto Bypass-all, release.
        gate.press(HitBtn::None, true);
        assert_eq!(gate.release(HitBtn::BypassAll), None);
        // Press Allow, release Deny: no answer either way.
        gate.press(HitBtn::Allow, true);
        assert_eq!(gate.release(HitBtn::Deny), None);
        // A real click answers, exactly once.
        gate.press(HitBtn::BypassAll, true);
        assert_eq!(gate.release(HitBtn::BypassAll), Some(ConfirmOutcome::BypassAll));
        assert_eq!(gate.release(HitBtn::BypassAll), None);
    }

    #[test]
    fn mouse_answers_arm_on_the_same_delay_as_keyboard() {
        let opened = Instant::now();
        assert!(!click_armed(opened, opened), "click in flight as the card appears");
        assert!(!click_armed(opened, opened + KEY_ARM_DELAY - Duration::from_millis(1)));
        assert!(click_armed(opened, opened + KEY_ARM_DELAY));
    }

    #[test]
    fn renders_dark_monotone_confirm_card_and_clears_hwnd_guard() {
        let req = ConfirmRequest {
            action: "Clicking \"Comment\"".into(),
            target: "Avengers: Doomsday — YouTube".into(),
            detail: "".into(),
        };
        let pm = render_confirm_card_pixmap(&req, 1.5, HitBtn::Allow, true, "", true).unwrap();
        assert_eq!(pm.width(), (CARD_W as f32 * 1.5).round() as u32);
        assert_eq!(pm.height(), (CARD_H as f32 * 1.5).round() as u32);

        set_confirm_dialog_hwnd(0x7777);
        {
            let _guard = ConfirmGuard {
                voice: None,
                started_mic_temporarily: false,
            };
            assert_eq!(buadive_cursor::confirm_dialog_hwnd(), 0x7777);
        }
        assert_eq!(buadive_cursor::confirm_dialog_hwnd(), 0);
    }
}

#[cfg(target_os = "linux")]
pub fn request_human_confirmation_live(
    req: &ConfirmRequest,
    voice: Option<VoiceEngine>,
    hub: Option<SteeringHub>,
    cancel: Option<ConfirmCancel>,
) -> ConfirmOutcome {
    use std::{io::Write, process::Stdio};
    let entry_epoch = hub.as_ref().map(|h| h.cancel_epoch());
    let Some(_consent) = acquire_consent(entry_epoch, hub.as_ref(), cancel.as_ref()) else {
        return ConfirmOutcome::Denied;
    };
    if confirm_stale(entry_epoch, hub.as_ref(), cancel.as_ref()) {
        return ConfirmOutcome::Denied;
    }
    let mut started_mic_temporarily = false;
    if let Some(v) = &voice {
        v.set_confirm_intercept(true);
        if !v.is_listening() && v.is_ready() {
            v.start_listening();
            started_mic_temporarily = true;
        }
    }
    let _guard = ConfirmGuard {
        voice: voice.clone(),
        started_mic_temporarily,
    };
    let request = || -> anyhow::Result<i32> {
        let mut child = buadive_core::linux::python(
            r#"
import gi, sys
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
dialog = Gtk.MessageDialog(message_type=Gtk.MessageType.QUESTION, text="BUA Dive — Confirm")
dialog.set_title("BUA Dive — Confirm")
dialog.format_secondary_text(sys.stdin.read())
dialog.add_button("Bypass all", 12)
dialog.add_button("Deny", 10)
dialog.add_button("Allow", 11)
dialog.set_default_response(10)
dialog.set_keep_above(True)
answer = dialog.run()
sys.exit(answer if answer in (11, 12) else 10)
"#,
        )
        .stdin(Stdio::piped())
        .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(req.format_body().as_bytes())?;
        let mut answer = SpokenAnswer::default();
        let started = Instant::now();
        loop {
            if confirm_timed_out(started, Instant::now())
                || confirm_stale(entry_epoch, hub.as_ref(), cancel.as_ref())
            {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(10);
            }
            if let Some(choice) = voice
                .as_ref()
                .and_then(|v| answer.update(&v.confirm_transcript(), Instant::now()))
            {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(match choice {
                    ConfirmOutcome::Approved => 11,
                    ConfirmOutcome::BypassAll => 12,
                    _ => 10,
                });
            }
            if let Some(status) = child.try_wait()? {
                return Ok(status.code().unwrap_or(10));
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
    };
    buadive_cursor::set_confirm_dialog_hwnd(-1);
    let response = request();
    match response {
        Ok(11) => ConfirmOutcome::Approved,
        Ok(12) => ConfirmOutcome::BypassAll,
        _ => ConfirmOutcome::Denied,
    }
}
