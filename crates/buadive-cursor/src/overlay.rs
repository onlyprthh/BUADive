use crate::annotate::Ink;
use crate::panel::{escape_down, pump_messages, Panel};
use anyhow::Result;
use buadive_core::SteeringHub;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};
const TIP: i32 = 40;
/// How long the pointer holds at its target with no new command before it
/// is considered idle and fades. The agent hides it explicitly at task
/// end; this only reaps a pointer whose hide was missed. It must be far
/// longer than a screenshot + model round-trip, or the pointer flickers
/// out mid-task (the old 1.4s self-fade).
const IDLE_HOLD: Duration = Duration::from_secs(10);
const IDLE_FADE: Duration = Duration::from_millis(400);
/// Visible-travel floor/cap for a non-realtime glide. The old 55ms cap
/// made the ghost effectively teleport (a few presented frames, most
/// of them still fading in), so the user never saw where it went.
/// Travel is distance-scaled between these bounds instead: long enough
/// to follow with the eye, short enough not to stall the action.
pub const MIN_VISIBLE_GLIDE_MS: u64 = 220;
pub const MAX_GLIDE_MS: u64 = 450;
/// Fade-in at the origin, completed BEFORE travel starts: a pointer
/// that is still materialising while it moves reads as a flicker, not
/// as something travelling. Skipped when already fully visible.
pub const GLIDE_FADE_IN_MS: u64 = 90;
/// Settled dwell at the target (blink/presenting phase) before the
/// click it points at should fire.
pub const GLIDE_DWELL_MS: u64 = 140;
/// Realtime (`duration_ms == 0`) has no travel to veto during, but the
/// click follows immediately, so the human-override detector still
/// arms for this short window.
const REALTIME_OVERRIDE_WINDOW_MS: u64 = 55;
/// Blink phase while settled/presenting: first blink shortly after
/// arrival (inside the dwell/ripple, so it is seen before the click),
/// then periodically while the pointer holds at its target.
const BLINK_FIRST_DELAY_MS: f32 = 160.;
const BLINK_DURATION_MS: f32 = 180.;
const BLINK_PERIOD_MS: f32 = 2_800.;

/// Distance-scaled visible travel time: ~220ms for a short hop,
/// easing up to the 450ms cap across a full screen. No travel at all
/// for a target the pointer is already on (fade/blink/dwell still
/// present it there).
pub fn visible_travel_ms(distance_px: f64) -> u64 {
    if !distance_px.is_finite() || distance_px <= 2.0 {
        return 0;
    }
    let scaled = MIN_VISIBLE_GLIDE_MS as f64
        + (MAX_GLIDE_MS - MIN_VISIBLE_GLIDE_MS) as f64 * (distance_px / 1800.0).sqrt().min(1.0);
    (scaled.round() as u64).clamp(MIN_VISIBLE_GLIDE_MS, MAX_GLIDE_MS)
}

/// Normalise a caller's requested glide duration. `0` is realtime and
/// stays `0` (instant, no travel); any non-zero request is floored to
/// the visible minimum and capped, so a stale 42/55/180ms request can
/// no longer make the ghost invisible.
pub fn capped_glide_ms(duration_ms: u64) -> u64 {
    if duration_ms == 0 {
        0
    } else {
        duration_ms.clamp(MIN_VISIBLE_GLIDE_MS, MAX_GLIDE_MS)
    }
}

/// Travel time for one glide: the distance-scaled visible duration,
/// or the caller's (normalised) request when that is longer.
fn travel_duration_ms(requested_ms: u64, distance_px: f64) -> u64 {
    if requested_ms == 0 || distance_px <= 2.0 {
        0
    } else {
        capped_glide_ms(requested_ms).max(visible_travel_ms(distance_px))
    }
}

/// How long a caller should wait after `glide_to` before firing the
/// action the pointer points at: fade-in, then travel, then the
/// settled dwell/blink. Realtime waits nothing. (The executor's own
/// wait is outside this crate; until it adopts this, the real
/// pointer's visible glide + dwell in `input` covers the remainder,
/// so the click still lands after the ghost settles.)
pub fn glide_wait_ms(requested_ms: u64, distance_px: f64) -> u64 {
    if requested_ms == 0 {
        0
    } else {
        GLIDE_FADE_IN_MS + travel_duration_ms(requested_ms, distance_px) + GLIDE_DWELL_MS
    }
}

/// Blink amount (0 = eyes open, 1 = eyes closed) `settled_ms` after
/// arrival. Smooth in/out so it reads as a blink, not a flicker.
fn blink_phase(settled_ms: f32) -> f32 {
    if settled_ms < BLINK_FIRST_DELAY_MS {
        return 0.;
    }
    let cycle = (settled_ms - BLINK_FIRST_DELAY_MS) % BLINK_PERIOD_MS;
    if cycle >= BLINK_DURATION_MS {
        0.
    } else {
        (std::f32::consts::PI * cycle / BLINK_DURATION_MS).sin()
    }
}

/// Milliseconds from `settled_ms` until the next blink starts
/// (0 while a blink is in progress).
fn next_blink_delay_ms(settled_ms: f32) -> f32 {
    if settled_ms < BLINK_FIRST_DELAY_MS {
        return BLINK_FIRST_DELAY_MS - settled_ms;
    }
    let cycle = (settled_ms - BLINK_FIRST_DELAY_MS) % BLINK_PERIOD_MS;
    if cycle < BLINK_DURATION_MS {
        0.
    } else {
        BLINK_PERIOD_MS - cycle
    }
}

/// Human mouse movement (px, Euclidean, cumulative from the glide
/// baseline) that vetoes a glide: below this is jitter / a hand
/// resting on the mouse; at or above it inside one glide window
/// (fade-in + travel + dwell) the user is deliberately taking the
/// pointer back.
pub const HUMAN_OVERRIDE_MIN_PX: i64 = 40;
/// Poll cadence while a glide window is armed. The overlay already
/// presents at ~72Hz during motion; this only caps the recv timeout
/// so a settled ghost (already at its target, presenting through the
/// dwell) still polls until the window closes.
const HUMAN_OVERRIDE_POLL: Duration = Duration::from_millis(8);

/// "Mouse override" detector: armed ONLY by a GlideTo command, for
/// exactly that glide's presentation window. Follow (submitted gesture
/// samples), Trace (annotation ink), Hide, idle and every other
/// state are disarmed — the physical pointer is legitimately
/// travelling or the user's own during those, and cancelling there
/// would fight the user instead of yielding to them.
///
/// Synthetic travel never triggers: while our own input guard is
/// active each poll re-baselines to the synthetic position, so the
/// point our glide/click/restore leaves the pointer at is the new
/// origin, not a 40px+ "human" jump measured after the guard drops.
/// An unreadable pointer likewise clears the baseline rather than
/// tripping on the first readable point afterwards.
pub(crate) struct HumanOverrideDetector {
    enabled: bool,
    baseline: Option<(i32, i32)>,
    deadline: Option<Instant>,
    /// Synthetic-gesture generation at the baseline sample. A change
    /// means our own click/restore moved the pointer after the
    /// baseline — re-baseline, never veto on the synthetic end jump.
    generation: u64,
    /// At least one poll ran inside the window. Without one (the
    /// GlideTo sat in the queue past its deadline), the first poll
    /// after the deadline still owes the veto check; with one, the
    /// window closed cleanly and later movement is the user's own.
    polled_in_window: bool,
}

impl HumanOverrideDetector {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            baseline: None,
            deadline: None,
            generation: 0,
            polled_in_window: false,
        }
    }

    /// Arm for one glide's whole presentation window (fade-in +
    /// travel + dwell, as computed by `PointerMotion`). Zero
    /// duration is realtime: no travel, but the click follows
    /// immediately and the user grabbing the mouse must still win,
    /// so it arms the short realtime veto window instead.
    pub(crate) fn arm(
        &mut self,
        now: Instant,
        duration_ms: u64,
        pos: Option<(i32, i32)>,
        generation: u64,
    ) {
        // Bound the window to the longest presentation this crate can
        // produce, whatever a caller asks for.
        let duration_ms = if duration_ms == 0 {
            REALTIME_OVERRIDE_WINDOW_MS
        } else {
            duration_ms.min(MAX_GLIDE_MS + GLIDE_FADE_IN_MS + GLIDE_DWELL_MS)
        };
        if !self.enabled {
            self.disarm();
            return;
        }
        self.baseline = pos;
        self.deadline = Some(now + Duration::from_millis(duration_ms));
        self.generation = generation;
        self.polled_in_window = false;
    }

    pub(crate) fn disarm(&mut self) {
        self.baseline = None;
        self.deadline = None;
        self.polled_in_window = false;
    }

    /// How long the loop may sleep before the next poll, if armed.
    pub(crate) fn poll_timeout(&self, now: Instant) -> Option<Duration> {
        let deadline = self.deadline?;
        if now > deadline {
            return None;
        }
        Some(deadline.saturating_duration_since(now).min(HUMAN_OVERRIDE_POLL))
    }

    /// The loop owes this detector a poll now: inside the window, or
    /// past it without ever having polled (queue delay).
    pub(crate) fn needs_poll(&self, now: Instant) -> bool {
        self.deadline
            .is_some_and(|deadline| now <= deadline || !self.polled_in_window)
    }

    /// Poll with a consistent pointer snapshot, if one is owed.
    /// The position/active/generation triple must come from
    /// `pointer_snapshot` as one bracketed read: sampling them as
    /// separate calls let a synthetic gesture completing between
    /// the position and generation reads pair a stale position
    /// with the new generation and false-trip on the synthetic
    /// end point at the next poll.
    pub(crate) fn poll_now(&mut self, now: Instant) -> bool {
        if !self.needs_poll(now) {
            return false;
        }
        let (pos, synthetic_active, generation) = crate::input::pointer_snapshot();
        self.poll(now, pos, synthetic_active, generation)
    }

    /// One poll. Returns `true` exactly once, when the pointer has
    /// moved >= [`HUMAN_OVERRIDE_MIN_PX`] from the baseline inside
    /// the glide window (or by the first poll after a queue-delayed
    /// window) with no synthetic gesture intervening.
    pub(crate) fn poll(
        &mut self,
        now: Instant,
        pos: Option<(i32, i32)>,
        synthetic_active: bool,
        generation: u64,
    ) -> bool {
        let Some(deadline) = self.deadline else { return false };
        let expired = now > deadline;
        if expired && self.polled_in_window {
            self.disarm();
            return false;
        }
        if !expired {
            self.polled_in_window = true;
        }
        let Some(pos) = pos else {
            // Unreadable (or inert platform): never trigger, and do
            // not keep a stale baseline the next readable point —
            // wherever the pointer legitimately is by then — trips.
            self.baseline = None;
            if expired {
                self.disarm();
            }
            return false;
        };
        if synthetic_active || generation != self.generation {
            // Our own gesture is travelling, or started/ended since
            // the baseline (click travel, cursor restore landing
            // between polls): the synthetic end is the new origin.
            self.baseline = Some(pos);
            self.generation = generation;
            if expired {
                self.disarm();
            }
            return false;
        }
        let Some(base) = self.baseline else {
            self.baseline = Some(pos);
            if expired {
                self.disarm();
            }
            return false;
        };
        // i64 deltas, but squaring a near-2^32 delta still overflows
        // i64: a single axis at/over the threshold is already a
        // trigger (Euclidean distance >= either axis), and below it
        // both squares are tiny.
        let dx = pos.0 as i64 - base.0 as i64;
        let dy = pos.1 as i64 - base.1 as i64;
        if dx.abs() >= HUMAN_OVERRIDE_MIN_PX
            || dy.abs() >= HUMAN_OVERRIDE_MIN_PX
            || dx * dx + dy * dy >= HUMAN_OVERRIDE_MIN_PX * HUMAN_OVERRIDE_MIN_PX
        {
            self.disarm();
            return true;
        }
        if expired {
            self.disarm();
        }
        false
    }
}

#[derive(Debug, Clone)]
pub struct CursorState {
    pub x: i32,
    pub y: i32,
    pub label: String,
    pub visible: bool,
}

enum CursorCmd {
    /// Wake the loop to service a capture-suspend request promptly.
    Wake,
    GlideTo {
        x: i32,
        y: i32,
        duration_ms: u64,
        ripple: bool,
        /// Where the ghost fades in before travelling when it has no
        /// visible position of its own: the real pointer's position at
        /// the call, so it materialises where the user's mouse is and
        /// visibly travels from there instead of popping in at the
        /// target. `None` in pointer-independent mode (a cue there
        /// must not imply the user's mouse is involved), in realtime,
        /// or when the pointer position is unreadable.
        origin: Option<(i32, i32)>,
        /// Human-override baseline sampled at the glide_to call, not
        /// when the loop drains the queue: movement between call and
        /// drain is exactly the veto this exists to catch. `None`
        /// when the toggle is off (zero cost on the glide path).
        override_baseline: Option<(Instant, Option<(i32, i32)>, u64)>,
    },
    Follow(i32, i32),
    Trace(Vec<Ink>),
    Hide,
    Shutdown,
}

/// Click-through agent pointer. Status text belongs in the notch.
#[derive(Clone)]
pub struct CursorAnimator {
    tx: mpsc::Sender<CursorCmd>,
    hub: SteeringHub,
    human_override: bool,
}

impl CursorAnimator {
    pub fn start(hub: SteeringHub, human_override: bool) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<CursorCmd>();
        // A previous animator's loop must not outlive its
        // replacement: its panel would stay visible (and unsuspended
        // by captures, which wake only the newest sender).
        if let Some(old) = overlay_tx().lock().unwrap().replace(tx.clone()) {
            let _ = old.send(CursorCmd::Shutdown);
        }

        let worker = hub.clone();
        std::thread::Builder::new()
            .name("buadive-cursor-overlay".into())
            .spawn(move || {
                if let Err(e) = run_overlay_loop(rx, worker, human_override) {
                    tracing::warn!("Cursor overlay thread ended: {e:#}");
                }
            })?;

        Ok(Self { tx, hub, human_override })
    }

    /// Presentation runs independently. Never put animation on the input path.
    pub fn glide_to(
        &self,
        x: i32,
        y: i32,
        duration_ms: u64,
        label: impl Into<String>,
        ripple: bool,
    ) -> bool {
        self.glide_to_mode(x, y, duration_ms, label, ripple, false)
    }

    /// Glide with the pointer mode named. Pointer-independent mode
    /// promises the user's mouse stays free, so a cue glide there
    /// must never arm human override: the user's own movement during
    /// the cue is the mode working, not a veto, and cancelling on it
    /// punished exactly the freedom the toggle grants. Only a
    /// visible-pointer glide (executor waits, then moves the real
    /// pointer) arms the detector.
    pub fn glide_to_mode(
        &self,
        x: i32,
        y: i32,
        duration_ms: u64,
        _label: impl Into<String>,
        ripple: bool,
        pointer_independent: bool,
    ) -> bool {
        if self.hub.is_cancelled() || is_escape_pressed() {
            self.hub.request_cancel();
            return false;
        }
        // Realtime is signalled only through this duration (0), and
        // the real pointer's glide in `input` has no mode parameter:
        // publish it there so a realtime click's pointer does not pay
        // the visible-travel pacing, and a visible glide's does.
        // Pointer-independent cues never move the real pointer, so
        // they must not flip its mode either.
        if !pointer_independent {
            crate::input::set_realtime_pointer(duration_ms == 0);
        }
        let snapshot = (!pointer_independent).then(|| {
            // Bracketed snapshot: a synthetic gesture completing
            // during the position read must not pair the stale
            // position with the post-gesture generation.
            let (pos, _active, generation) = crate::input::pointer_snapshot();
            (Instant::now(), pos, generation)
        });
        let override_baseline = if self.human_override { snapshot } else { None };
        let origin = match snapshot {
            Some((_, pos, _)) if duration_ms > 0 => pos,
            _ => None,
        };
        // A dead loop (panel creation failed, thread ended) must not
        // report a glide that will never present or poll for human
        // override: the caller waits on this answer before clicking.
        self.tx
            .send(CursorCmd::GlideTo {
                x,
                y,
                duration_ms: capped_glide_ms(duration_ms),
                ripple,
                origin,
                override_baseline,
            })
            .is_ok()
    }

    /// Track submitted gesture samples. The renderer coalesces them at frame rate.
    pub fn follow(&self, x: i32, y: i32) {
        let _ = self.tx.send(CursorCmd::Follow(x, y));
    }

    pub(crate) fn trace(&self, ink: Vec<Ink>) {
        let _ = self.tx.send(CursorCmd::Trace(ink));
    }

    pub fn hide(&self) {
        let _ = self.tx.send(CursorCmd::Hide);
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(CursorCmd::Shutdown);
    }
}

/// Capture suspension: screenshots must not contain our own agent pointer.
/// The overlay thread owns the panel, so a capture requests suspension and
/// waits for the overlay to confirm the panel is hidden (or was not
/// visible), then resumes it on drop, re-presenting the held frame.
#[derive(Default)]
struct SuspendGate {
    requests: usize,
    /// Overlay has hidden the panel (or confirmed it was not visible).
    acked: bool,
    /// One suspension episode (requests 0 -> 1 -> 0).
    generation: u64,
    /// Generation whose ack wait already timed out: a wedged overlay
    /// is paid for once per episode, not once per nested capture.
    timed_out_generation: Option<u64>,
}

impl SuspendGate {
    /// Register a capture. Returns the generation to wait for, or
    /// `None` when this episode is already acked (or already timed
    /// out). Every capture in an un-acked episode waits — the old
    /// first-requester-only wait let a concurrent second capture
    /// proceed while the pointer was still visible.
    fn acquire(&mut self) -> Option<u64> {
        if self.requests == 0 {
            self.generation += 1;
            self.acked = false;
        }
        self.requests += 1;
        if self.acked || self.timed_out_generation == Some(self.generation) {
            None
        } else {
            Some(self.generation)
        }
    }

    fn ack(&mut self) {
        self.acked = true;
    }

    fn note_timeout(&mut self, generation: u64) {
        if generation == self.generation && !self.acked {
            self.timed_out_generation = Some(generation);
        }
    }

    fn release(&mut self) {
        self.requests = self.requests.saturating_sub(1);
        if self.requests == 0 {
            self.acked = false;
        }
    }

    fn requested(&self) -> bool {
        self.requests > 0
    }
}

static SUSPEND: OnceLock<(Mutex<SuspendGate>, Condvar)> = OnceLock::new();
static OVERLAY_RUNNING: AtomicBool = AtomicBool::new(false);

fn suspend_gate() -> &'static (Mutex<SuspendGate>, Condvar) {
    SUSPEND.get_or_init(|| (Mutex::new(SuspendGate::default()), Condvar::new()))
}

static OVERLAY_TX: OnceLock<Mutex<Option<mpsc::Sender<CursorCmd>>>> = OnceLock::new();

fn overlay_tx() -> &'static Mutex<Option<mpsc::Sender<CursorCmd>>> {
    OVERLAY_TX.get_or_init(|| Mutex::new(None))
}

fn suspend_requested() -> bool {
    suspend_gate().0.lock().unwrap().requested()
}

fn suspend_ack() {
    let (lock, cvar) = suspend_gate();
    lock.lock().unwrap().ack();
    cvar.notify_all();
}

/// RAII: resumes the cursor overlay when dropped. Nesting is refcounted,
/// so a snippet capture wrapping a screenshot capture suspends once.
pub(crate) struct CaptureSuspendGuard;

pub(crate) fn suspend_cursor_for_capture() -> CaptureSuspendGuard {
    let (lock, cvar) = suspend_gate();
    let mut gate = lock.lock().unwrap();
    if let Some(generation) = gate.acquire() {
        if OVERLAY_RUNNING.load(Ordering::Acquire) {
            if let Some(tx) = overlay_tx().lock().unwrap().as_ref() {
                let _ = tx.send(CursorCmd::Wake);
            }
            // Bounded: a wedged overlay must not stall captures. On
            // timeout the capture proceeds and may include the pointer.
            let deadline = Instant::now() + Duration::from_millis(300);
            while !gate.acked && gate.timed_out_generation != Some(generation) {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    gate.note_timeout(generation);
                    cvar.notify_all();
                    break;
                }
                let (g, _) = cvar.wait_timeout(gate, left).unwrap();
                gate = g;
            }
        }
    }
    CaptureSuspendGuard
}

impl Drop for CaptureSuspendGuard {
    fn drop(&mut self) {
        let (lock, cvar) = suspend_gate();
        let mut gate = lock.lock().unwrap();
        gate.release();
        if !gate.requested() {
            cvar.notify_all();
        }
    }
}

type Point = (f32, f32);

struct Motion {
    start: Instant,
    from: Point,
    to: Point,
    velocity: Point,
    /// Total presentation: fade-in phase + travel phase.
    duration: f32,
    /// Leading phase spent fading in at `from` before travel starts.
    fade_ms: f32,
    ripple: bool,
    tracking: bool,
    /// Realtime glide: instant, no fade/travel/dwell presentation.
    realtime: bool,
    initial_alpha: f32,
}

struct Sample {
    pos: Point,
    velocity: Point,
    pulse: f32,
    alpha: f32,
    /// Eye-blink amount while settled/presenting (0 while travelling).
    blink: f32,
}

impl Motion {
    fn sample(&self, now: Instant) -> Sample {
        let ms = now.saturating_duration_since(self.start).as_secs_f32() * 1000.;
        let travel = (self.duration - self.fade_ms).max(1.);
        // Travel clock starts only once the fade-in completes: the
        // pointer materialises at its origin first, then moves.
        let t = ((ms - self.fade_ms) / travel).clamp(0., 1.);
        let (dx, dy) = (self.to.0 - self.from.0, self.to.1 - self.from.1);
        // Cubic Hermite interpolation carries momentum through a change of target.
        // The perpendicular offset and its slope both vanish at each end.
        // Smoothstep easing: gentle departure and arrival, so the eye
        // can pick the pointer up and see where it settles.
        let u = t * t * (3. - 2. * t);
        let du = 6. * t * (1. - t) / travel;
        let carry = t * (1. - t).powi(2) * travel;
        let dc = (1. - t) * (1. - 3. * t);
        let arc = if self.tracking {
            0.
        } else {
            16. * 0.07f32.min(42. / dx.hypot(dy).max(1.))
        };
        let bend = arc * t * t * (1. - t).powi(2);
        let db = 2. * arc * t * (1. - t) * (1. - 2. * t) / travel;
        let (vx, vy) = self.velocity;
        let arrival = ms - self.duration;
        let fade_t = if self.fade_ms > 0. {
            (ms / self.fade_ms).min(1.)
        } else {
            1.
        };
        let fade_eased = fade_t * fade_t * (3. - 2. * fade_t);
        let fade_in = self.initial_alpha + (1. - self.initial_alpha) * fade_eased;
        Sample {
            pos: (
                self.from.0 + dx * u + vx * carry - dy * bend,
                self.from.1 + dy * u + vy * carry + dx * bend,
            ),
            velocity: if ms < self.fade_ms {
                (0., 0.) // still materialising at the origin
            } else {
                (dx * du + vx * dc - dy * db, dy * du + vy * dc + dx * db)
            },
            pulse: if self.ripple {
                (arrival / 310.).clamp(0., 1.)
            } else {
                0.
            },
            // Hold at the target until idle/hide. No self-fade: the old
            // 1.4s decay made the pointer vanish mid-task while the agent
            // was still working (screenshot + model round-trip).
            alpha: fade_in,
            blink: if self.tracking { 0. } else { blink_phase(arrival) },
        }
    }
}

/// Time-based presentation used by the live overlay and deterministic captures.
#[derive(Default)]
pub struct PointerMotion {
    motion: Option<Motion>,
    last: Option<(Point, Instant)>,
    ink: Vec<Ink>,
    /// Set only when idle (no command for IDLE_HOLD): fade from here.
    idle_fade: Option<Instant>,
}

impl PointerMotion {
    pub fn target(&mut self, now: Instant, x: i32, y: i32, ms: u64, ripple: bool) {
        self.retarget(now, (x as f32, y as f32), ms, ripple, false, None);
    }

    /// Glide target with a fade-in origin (the real pointer's
    /// position) for when the ghost has no visible position of its
    /// own: it materialises there, then travels visibly to the target.
    pub(crate) fn target_from(
        &mut self,
        now: Instant,
        x: i32,
        y: i32,
        ms: u64,
        ripple: bool,
        origin: Option<(i32, i32)>,
    ) {
        self.retarget(
            now,
            (x as f32, y as f32),
            ms,
            ripple,
            false,
            origin.map(|(ox, oy)| (ox as f32, oy as f32)),
        );
    }

    fn retarget(
        &mut self,
        now: Instant,
        to: Point,
        ms: u64,
        ripple: bool,
        tracking: bool,
        origin: Option<Point>,
    ) {
        self.idle_fade = None;
        let current = self.sample(now);
        self.ink.clear();
        let previous = self
            .last
            .filter(|(_, at)| now.saturating_duration_since(*at) < Duration::from_secs(5));
        let realtime = ms == 0 && !tracking;
        // Realtime pops straight to the target: no origin, no travel.
        let from = if realtime {
            to
        } else {
            current
                .as_ref()
                .filter(|s| s.alpha > 0.)
                .map(|s| s.pos)
                .or_else(|| previous.map(|(pt, _)| pt))
                .or(origin)
                .unwrap_or(to)
        };
        let distance = (to.0 - from.0).hypot(to.1 - from.1);
        let initial_alpha = current.as_ref().map_or(0., |s| s.alpha);
        let (duration, fade_ms) = if realtime {
            // Realtime: instant at the target, no fade/travel phases.
            (1., 0.)
        } else if tracking {
            // One frame: follow samples are already-submitted gesture
            // points, so a longer smoothing lag trails the real pointer.
            (16., 0.)
        } else {
            // Fade in at the origin first (only the part not already
            // visible), then travel for the distance-scaled visible
            // duration. Already at the target: fade + blink/dwell
            // present it there, with no fake travel.
            let fade = GLIDE_FADE_IN_MS as f32 * (1. - initial_alpha).clamp(0., 1.);
            let travel = travel_duration_ms(ms, distance as f64) as f32;
            ((fade + travel).max(1.), fade)
        };
        let (vx, vy) = current.as_ref().map_or((0., 0.), |s| s.velocity);
        // Limit overshoot when an abrupt reversal is very close to the old target.
        let travel = (duration - fade_ms).max(1.);
        let gain = (distance * 1.6 / (travel * vx.hypot(vy)).max(0.001)).min(1.);
        self.motion = Some(Motion {
            start: now,
            from,
            to,
            duration,
            fade_ms,
            ripple,
            tracking,
            realtime,
            velocity: if realtime { (0., 0.) } else { (vx * gain, vy * gain) },
            // Tracking samples are already-submitted gesture points:
            // present at full alpha immediately, or a follow starting
            // from hidden would stay invisible (no fade phase).
            initial_alpha: if realtime || tracking { 1. } else { initial_alpha },
        });
    }

    /// Whole presentation window a human-override veto must cover:
    /// fade-in + travel + settled dwell. `0` for realtime (the
    /// detector substitutes its short realtime window) and when
    /// there is no glide.
    fn glide_window_ms(&self) -> u64 {
        match &self.motion {
            Some(m) if !m.realtime && !m.tracking => {
                m.duration.ceil() as u64 + GLIDE_DWELL_MS
            }
            _ => 0,
        }
    }

    pub fn trace(&mut self, strokes: Vec<Ink>) {
        self.idle_fade = None;
        let Some(ink) = strokes.first() else { return };
        let (x, y) = ink.sample(0.).1;
        self.target(ink.start, x, y, ink.approach.as_millis() as u64, false);
        if let Some(m) = &mut self.motion {
            // The pen must arrive exactly when the ink starts: fit
            // fade-in + travel inside the approach window instead of
            // letting the fade push arrival past it.
            m.duration = (ink.approach.as_secs_f32() * 1000.).max(1.);
            m.fade_ms = m.fade_ms.min(m.duration * 0.4);
        }
        self.ink = strokes;
    }

    fn sample(&self, now: Instant) -> Option<Sample> {
        let m = self.motion.as_ref()?;
        let count = self.ink.partition_point(|s| now >= s.start);
        if count == 0 {
            return Some(m.sample(now));
        }
        let ink = &self.ink[count - 1];
        if now < ink.start + ink.approach {
            if count == 1 {
                return Some(m.sample(now));
            }
            let (x, y) = self.ink[count - 2].sample(1.).1;
            let (tx, ty) = ink.sample(0.).1;
            let transition = Motion {
                start: ink.start,
                from: (x as f32, y as f32),
                to: (tx as f32, ty as f32),
                duration: ink.approach.as_secs_f32() * 1000.,
                fade_ms: 0.,
                velocity: (0., 0.),
                ripple: false,
                tracking: false,
                realtime: false,
                initial_alpha: 1.,
            };
            return Some(transition.sample(now));
        }
        let (x, y) = ink.sample(ink.progress(now)).1;
        let elapsed = now.saturating_duration_since(ink.end()).as_secs_f32();
        Some(Sample {
            pos: (x as f32, y as f32),
            velocity: (0., 0.),
            pulse: 0.,
            alpha: ((0.43 - elapsed) / 0.18).clamp(0., 1.),
            blink: 0., // drawing, not presenting
        })
    }

    pub fn hide(&mut self) {
        self.motion = None;
        self.ink.clear();
        self.idle_fade = None;
        // A hidden pointer has no position to glide from: reusing the
        // pre-hide point made the next task's pointer reappear
        // travelling from wherever the last task ended.
        self.last = None;
    }

    /// Begin the idle fade. The only fade a glide ever gets.
    fn begin_idle_fade(&mut self, now: Instant) {
        if self.motion.is_some() && self.idle_fade.is_none() {
            self.idle_fade = Some(now);
        }
    }

    fn fading(&self) -> bool {
        self.idle_fade.is_some()
    }

    /// Arrived, ripple finished, no ink in progress, not mid-blink:
    /// the held frame is final and the overlay can stop presenting
    /// until the next command or the next blink (see
    /// `next_blink_in`, which wakes the loop to present it).
    fn settled(&self, now: Instant) -> bool {
        let Some(m) = &self.motion else { return false };
        if !self.ink.is_empty() {
            return false; // ink pen-lift fade terminates the motion itself
        }
        let arrival_ms = now.saturating_duration_since(m.start).as_secs_f32() * 1000. - m.duration;
        // The held frame is final only once alpha is too: settling
        // during fade-in froze the held pointer at partial alpha for
        // the whole task. Likewise a blink in progress must keep
        // presenting or the eyes freeze half-closed.
        let sample = m.sample(now);
        arrival_ms >= if m.ripple { 310. } else { 0. }
            && sample.alpha >= 1.
            && sample.blink == 0.
    }

    /// A blink is in progress right now (presenting phase).
    fn blink_active(&self, now: Instant) -> bool {
        self.ink.is_empty()
            && self
                .motion
                .as_ref()
                .is_some_and(|m| !m.tracking && m.sample(now).blink > 0.)
    }

    /// Time until the next blink starts, so a holding overlay can
    /// sleep until then instead of presenting at frame rate forever.
    fn next_blink_in(&self, now: Instant) -> Option<Duration> {
        let m = self.motion.as_ref()?;
        if m.tracking || !self.ink.is_empty() || self.fading() {
            return None;
        }
        let settled_ms = now.saturating_duration_since(m.start).as_secs_f32() * 1000. - m.duration;
        Some(Duration::from_secs_f32(
            (next_blink_delay_ms(settled_ms) / 1000.).max(0.),
        ))
    }

    pub fn frame(&mut self, now: Instant) -> Option<(i32, i32, Pixmap, f32)> {
        let m = self.motion.as_ref()?;
        let sample = self.sample(now)?;
        if sample.alpha == 0. && now > m.start {
            self.hide();
            return None;
        }
        let fade = self.idle_fade.map_or(1., |at| {
            1. - (now.saturating_duration_since(at).as_secs_f32() / IDLE_FADE.as_secs_f32())
                .clamp(0., 1.)
        });
        let alpha = sample.alpha * fade;
        if alpha == 0. {
            self.hide();
            return None;
        }
        self.last = Some((sample.pos, now));
        let frame = pointer_frame(sample.pulse, sample.velocity, sample.blink)?;
        Some((
            sample.pos.0.round() as i32 - TIP,
            sample.pos.1.round() as i32 - TIP,
            frame,
            alpha,
        ))
    }
}

fn run_overlay_loop(
    rx: mpsc::Receiver<CursorCmd>,
    hub: SteeringHub,
    human_override: bool,
) -> Result<()> {
    let panel = Panel::new("BUADiveCursorOverlayClass", "BUADive Cursor")?;
    OVERLAY_RUNNING.store(true, Ordering::Release);
    let result = overlay_loop(&rx, &hub, &panel, human_override);
    OVERLAY_RUNNING.store(false, Ordering::Release);
    suspend_ack(); // never leave a capture waiting on a dead overlay
    result
}

fn overlay_loop(
    rx: &mpsc::Receiver<CursorCmd>,
    hub: &SteeringHub,
    panel: &Panel,
    human_override: bool,
) -> Result<()> {
    let mut pointer = PointerMotion::default();
    let mut visible = false;
    let mut next_frame = Instant::now();
    let mut pending = None;
    // Last command time: idle (and its fade) is measured from here, not
    // from arrival, so a long task keeps its pointer.
    let mut last_activity = Instant::now();
    // Settled at target: held frame stays up, no per-frame presents.
    let mut holding = false;
    // Hidden for a capture; resume re-presents the held frame.
    let mut suspended = false;
    // Inert on Linux: no cheap pointer read exists there, so the
    // detector is disabled outright instead of polling a None.
    let mut override_detector =
        HumanOverrideDetector::new(human_override && !cfg!(target_os = "linux"));
    'worker: loop {
        pump_messages();
        let now = Instant::now();
        let timeout = if let Some(poll) = override_detector.poll_timeout(now) {
            // Armed glide window: wake to poll even if the ghost has
            // settled or a capture suspended presentation.
            poll
        } else if suspended {
            // Poll for resume; captures are short and this bounds the
            // pointer's reappearance latency after one.
            Duration::from_millis(4)
        } else if pointer.motion.is_some() && !holding {
            next_frame.saturating_duration_since(now)
        } else if holding && !pointer.fading() {
            // Wake at the idle deadline to start the fade, or at the
            // next blink to present it, whichever comes first.
            let idle_in = (last_activity + IDLE_HOLD).saturating_duration_since(now);
            idle_in
                .min(pointer.next_blink_in(now).unwrap_or(idle_in))
                .min(Duration::from_millis(100))
        } else {
            Duration::from_millis(100)
        };
        match rx.recv_timeout(timeout) {
            Err(mpsc::RecvTimeoutError::Disconnected) | Ok(CursorCmd::Shutdown) => break,
            Ok(first) => {
                let mut raise_pending = false;
                let mut override_tripped = false;
                for cmd in std::iter::once(first).chain(rx.try_iter().take(256)) {
                    // A queued GlideTo followed in the same drain by a
                    // disarming/re-arming command must get its owed
                    // poll before the supersede erases it: queue delay
                    // otherwise silently dropped the veto (or, with a
                    // synthetic gesture intervening, the generation
                    // check re-baselines instead of false-tripping).
                    if !matches!(cmd, CursorCmd::Wake | CursorCmd::Shutdown)
                        && override_detector.poll_now(Instant::now())
                    {
                        override_tripped = true;
                    }
                    match cmd {
                        CursorCmd::Shutdown => break 'worker,
                        CursorCmd::Wake => {}
                        CursorCmd::Hide => {
                            override_detector.disarm();
                            pointer.hide();
                            pending = None;
                            holding = false;
                        }
                        CursorCmd::GlideTo {
                            x,
                            y,
                            duration_ms,
                            ripple,
                            origin,
                            override_baseline,
                        } => {
                            pointer.target_from(
                                Instant::now(),
                                x,
                                y,
                                duration_ms,
                                ripple,
                                origin,
                            );
                            // GlideTo is the only arming command. The
                            // baseline is from the call site; the
                            // window is the whole presentation just
                            // computed (fade-in + travel + dwell), so
                            // a veto anywhere in it cancels before
                            // the click.
                            match override_baseline {
                                Some((armed_at, baseline, generation)) => override_detector
                                    .arm(armed_at, pointer.glide_window_ms(), baseline, generation),
                                None => override_detector.disarm(),
                            }
                            raise_pending = true;
                            pending = None;
                            holding = false;
                            last_activity = Instant::now();
                        }
                        CursorCmd::Trace(ink) => {
                            override_detector.disarm();
                            pointer.trace(ink);
                            raise_pending = true;
                            pending = None;
                            holding = false;
                            last_activity = Instant::now();
                        }
                        CursorCmd::Follow(x, y) => {
                            // Submitted gesture samples: the pointer
                            // is ours, travelling. Never veto here.
                            override_detector.disarm();
                            pending = Some((x as f32, y as f32));
                            holding = false;
                            last_activity = Instant::now();
                        }
                    }
                }
                if override_tripped {
                    tracing::info!("Human mouse override: cancelling during cursor glide");
                    hub.request_cancel();
                    pointer.hide();
                    pending = None;
                    holding = false;
                    raise_pending = false;
                }
                if raise_pending && visible {
                    // Already visible: another topmost surface
                    // (annotation callout, caption, notch) may sit
                    // over the pointer tip. A new glide/trace
                    // re-asserts the top slot once per batch; the
                    // not-yet-visible path raises via set_visible.
                    panel.raise();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if visible && is_escape_pressed() {
            hub.request_cancel();
        }
        let now = Instant::now();
        if hub.is_cancelled() {
            pointer = PointerMotion::default();
            pending = None;
            holding = false;
            override_detector.disarm();
        }
        // Human override: polled before capture suspension so a
        // capture during the glide cannot mask the veto, and before
        // presenting so the ghost stops instead of gliding on to a
        // target the user just vetoed. The executor is waiting out
        // the glide on hub.cancelled(), so the click never fires.
        if override_detector.poll_now(now) {
            tracing::info!("Human mouse override: cancelling during cursor glide");
            hub.request_cancel();
            pointer.hide();
            pending = None;
            holding = false;
        }
        // Capture suspension: hide before acking so the capture cannot
        // race a still-visible pointer; resume re-presents + raises.
        if suspend_requested() {
            if visible {
                panel.set_visible(false);
                visible = false;
            }
            suspended = true;
            suspend_ack();
            continue;
        }
        if suspended {
            suspended = false;
            // Present the current sample below, never the held frame
            // from before the capture: the glide kept travelling
            // while hidden, so re-presenting the stale frame flashed
            // the pointer back at its old position for one frame.
            holding = false;
            next_frame = now;
        }
        if holding && !pointer.fading() && now >= last_activity + IDLE_HOLD {
            pointer.begin_idle_fade(now);
            holding = false;
            next_frame = now;
        }
        if holding && pointer.blink_active(now) {
            // Blink phase while settled/presenting: resume presenting
            // for the blink, then `settled` re-holds the frame.
            holding = false;
            next_frame = now;
        }
        if (pointer.motion.is_some() && !holding) || pending.is_some() {
            if now < next_frame {
                continue;
            }
            if let Some(target) = pending.take() {
                pointer.retarget(now, target, 0, false, true, None);
            }
            if let Some((x, y, frame, alpha)) = pointer.frame(now) {
                panel.present(x, y, &frame, alpha);
                if !visible {
                    panel.set_visible(true); // raises
                    visible = true;
                }
                next_frame = now + Duration::from_micros(13_889);
                if pointer.settled(now) && !pointer.fading() {
                    holding = true;
                }
            }
        }
        if visible && pointer.motion.is_none() {
            panel.set_visible(false);
            visible = false;
            holding = false;
        }
    }
    Ok(())
}

#[test]
fn glide_travel_is_visible_distance_scaled_and_arrives_by_the_wait() {
    // The old 55ms cap made the ghost teleport: at any non-realtime
    // request it now fades in at the origin, travels 220-450ms
    // (distance-scaled, eased), and has arrived by glide_wait_ms
    // minus the settled dwell.
    let start = Instant::now();
    for (ms, x, y) in [(55, 1900, 1000), (180, 1900, 1000), (55, 120, 90), (30, 800, 600)] {
        let mut p = PointerMotion::default();
        p.target_from(start, x, y, ms, true, Some((0, 0)));
        let m = p.motion.as_ref().unwrap();
        let travel = m.duration - m.fade_ms;
        assert!(
            (MIN_VISIBLE_GLIDE_MS as f32..=MAX_GLIDE_MS as f32).contains(&travel),
            "ms={ms} travel={travel} outside the visible band"
        );
        assert_eq!(m.fade_ms, GLIDE_FADE_IN_MS as f32, "fade-in before travel");
        // Still at the origin, materialising, halfway through the fade.
        let fading = m.sample(start + Duration::from_millis(GLIDE_FADE_IN_MS / 2));
        assert_eq!(fading.pos, (0., 0.));
        assert!(fading.alpha > 0. && fading.alpha < 1.);
        // Not arrived at the old 55ms cap, arrived by fade+travel.
        assert_ne!(m.sample(start + Duration::from_millis(55)).pos, (x as f32, y as f32));
        let dist = (x as f64).hypot(y as f64);
        let arrived = glide_wait_ms(ms, dist) - GLIDE_DWELL_MS;
        assert_eq!(
            m.sample(start + Duration::from_millis(arrived)).pos,
            (x as f32, y as f32),
            "ms={ms} must arrive by the waited presentation"
        );
        assert_eq!(p.glide_window_ms(), arrived + GLIDE_DWELL_MS);
    }
    // Longer distance, longer travel; both inside the band.
    assert!(visible_travel_ms(100.) < visible_travel_ms(600.));
    assert!(visible_travel_ms(600.) < visible_travel_ms(1800.));
    assert_eq!(visible_travel_ms(1800.), MAX_GLIDE_MS);
    assert_eq!(visible_travel_ms(100_000.), MAX_GLIDE_MS);
    assert!(visible_travel_ms(10.) >= MIN_VISIBLE_GLIDE_MS);
    assert_eq!(visible_travel_ms(0.), 0, "already there: no fake travel");
    assert_eq!(visible_travel_ms(f64::NAN), 0);
}

#[test]
fn glide_duration_is_floored_visible_and_realtime_stays_zero() {
    assert_eq!(capped_glide_ms(0), 0, "realtime is instant");
    assert_eq!(capped_glide_ms(42), MIN_VISIBLE_GLIDE_MS);
    assert_eq!(capped_glide_ms(55), MIN_VISIBLE_GLIDE_MS);
    assert_eq!(capped_glide_ms(180), MIN_VISIBLE_GLIDE_MS);
    assert_eq!(capped_glide_ms(330), 330);
    assert_eq!(capped_glide_ms(10_000), MAX_GLIDE_MS);
    assert_eq!(glide_wait_ms(0, 1900.), 0, "realtime waits nothing");
    assert_eq!(
        glide_wait_ms(180, 0.),
        GLIDE_FADE_IN_MS + GLIDE_DWELL_MS,
        "already at target still fades in and dwells/blinks"
    );
}

#[test]
fn realtime_glide_is_instant_and_already_visible_glide_skips_fade() {
    let start = Instant::now();
    let mut p = PointerMotion::default();
    p.target_from(start, 900, 700, 0, true, Some((0, 0)));
    let m = p.motion.as_ref().unwrap();
    assert_eq!(m.sample(start).pos, (900., 700.));
    assert_eq!(m.sample(start).alpha, 1.);
    assert_eq!(p.glide_window_ms(), 0, "realtime arms only the short veto");
    // A redirect while fully visible travels immediately: the fade-in
    // phase is only for materialising, not a tax on every glide.
    p.target(start + Duration::from_millis(10), 100, 100, 180, false);
    let m = p.motion.as_ref().unwrap();
    assert_eq!(m.fade_ms, 0.);
    assert!(m.duration >= MIN_VISIBLE_GLIDE_MS as f32);
}

#[test]
fn settled_pointer_blinks_while_presenting() {
    let start = Instant::now();
    let mut p = PointerMotion::default();
    p.target_from(start, 1000, 0, 180, false, Some((0, 0)));
    let arrival = start + Duration::from_millis(p.motion.as_ref().unwrap().duration as u64);
    // Eyes open on arrival, blinking inside the dwell/presenting
    // phase, open again after, and periodically while holding.
    assert_eq!(p.motion.as_ref().unwrap().sample(arrival).blink, 0.);
    assert!(p.settled(arrival));
    let blink_at = arrival + Duration::from_millis(250);
    assert!(p.motion.as_ref().unwrap().sample(blink_at).blink > 0.5);
    assert!(p.blink_active(blink_at));
    assert!(!p.settled(blink_at), "mid-blink must keep presenting");
    let after = arrival + Duration::from_millis(600);
    assert_eq!(p.motion.as_ref().unwrap().sample(after).blink, 0.);
    assert!(p.settled(after));
    assert!(p.next_blink_in(after).unwrap() > Duration::from_secs(1));
    let next_cycle = arrival + Duration::from_millis(250 + 2800);
    assert!(p.motion.as_ref().unwrap().sample(next_cycle).blink > 0.5);
    // The blink is drawn, not just sampled: closed-eye frame differs.
    let open = pointer_frame(0., (0., 0.), 0.).unwrap();
    let closed = pointer_frame(0., (0., 0.), 1.).unwrap();
    assert_ne!(open.data(), closed.data());
    // No blink while travelling.
    assert_eq!(p.motion.as_ref().unwrap().sample(start + Duration::from_millis(200)).blink, 0.);
}

#[test]
fn glide_reaches_target_before_pulse_and_holds_without_self_fade() {
    let start = Instant::now();
    let m = Motion {
        start,
        from: (10., 20.),
        to: (-600., 90.),
        duration: 180.,
        fade_ms: 0.,
        ripple: true,
        tracking: false,
        realtime: false,
        velocity: (0., 0.),
        initial_alpha: 1.,
    };
    assert_eq!(m.sample(start).pos, m.from);
    assert_eq!(m.sample(start + Duration::from_millis(180)).pos, m.to);
    assert!(m.sample(start + Duration::from_millis(250)).pulse > 0.);
    assert!(m.sample(start + Duration::from_millis(1100)).alpha > 0.9); // holds through settle
    // No 1.4s self-fade: still fully visible long after arrival. Only an
    // idle fade (PointerMotion::begin_idle_fade) or Hide removes it.
    assert_eq!(m.sample(start + Duration::from_millis(3200)).alpha, 1.);
    assert_eq!(m.sample(start + Duration::from_secs(60)).alpha, 1.);
}

/// The hot spot stays at the center of the overlay even during a press or a turn.
fn pointer_frame(pulse: f32, velocity: (f32, f32), blink: f32) -> Option<Pixmap> {
    let mut frame = Pixmap::new((TIP * 2) as u32, (TIP * 2) as u32)?;
    let (x, y) = (TIP as f32, TIP as f32);
    let mut paint = Paint::default();
    if pulse > 0. && pulse < 1. {
        let radius = 5. + 29. * (1. - (1. - pulse).powi(2));
        let circle = PathBuilder::from_circle(x, y, radius)?;
        let fade = (1. - pulse).powi(2);
        paint.set_color_rgba8(70, 130, 255, (75. * fade) as u8);
        frame.fill_path(
            &circle,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        for (width, color) in [(4., (40, 90, 220, 125.)), (1.9, (176, 215, 255, 255.))] {
            paint.set_color_rgba8(color.0, color.1, color.2, (color.3 * fade) as u8);
            frame.stroke_path(
                &circle,
                &paint,
                &Stroke {
                    width,
                    ..Default::default()
                },
                Transform::identity(),
                None,
            );
        }
    }

    // Rounded BUA silhouette, tilted very slightly into the direction of travel.
    let mut body = PathBuilder::new();
    body.move_to(0., 0.);
    body.cubic_to(-1.8, -1.2, -3., -0.3, -5., 1.4);
    body.line_to(-21., 15.4);
    body.cubic_to(-23.1, 17.3, -22., 19.7, -19., 19.5);
    body.line_to(-11.8, 19.);
    body.quad_to(-10.4, 18.9, -9.7, 20.2);
    body.line_to(-6., 27.2);
    body.cubic_to(-4.8, 29.7, -2., 29.3, -1.6, 26.4);
    body.line_to(0.9, 3.);
    body.quad_to(1.1, 0.8, 0., 0.);
    let path = body.finish()?;
    let press = (pulse * 2.6).min(1.) * std::f32::consts::PI;
    let scale = 1. - 0.13 * press.sin();
    let angle = (velocity.0 * 0.035).clamp(-0.16, 0.16);
    let (s, c) = angle.sin_cos();
    let pose = Transform::from_row(scale * c, scale * s, -scale * s, scale * c, x, y);
    // The fill covers the inner half of the stroke, leaving a fine edge on light surfaces.
    paint.set_color_rgba8(0, 0, 0, 144);
    frame.stroke_path(
        &path,
        &paint,
        &Stroke {
            width: 1.5,
            ..Default::default()
        },
        pose,
        None,
    );
    paint.shader = tiny_skia::LinearGradient::new(
        tiny_skia::Point::from_xy(-4., 0.),
        tiny_skia::Point::from_xy(-8., 28.),
        vec![
            tiny_skia::GradientStop::new(0., Color::from_rgba8(159, 202, 255, 255)),
            tiny_skia::GradientStop::new(0.55, Color::from_rgba8(70, 132, 255, 255)),
            tiny_skia::GradientStop::new(1., Color::from_rgba8(52, 91, 244, 255)),
        ],
        tiny_skia::SpreadMode::Pad,
        Transform::identity(),
    )?;
    frame.fill_path(&path, &paint, FillRule::Winding, pose, None);
    paint.set_color_rgba8(9, 18, 40, 250);
    // Blink: the eyes close toward their centre line while settled/
    // presenting, so a held pointer reads as alive, not frozen.
    let blink = blink.clamp(0., 1.);
    let eye_half = 1.2 * (1. - blink);
    for x in [-7.1, -3.55] {
        let mut eye = PathBuilder::new();
        eye.move_to(x, 9.6 - eye_half);
        eye.line_to(x, 9.6 + eye_half);
        let stroke = Stroke {
            width: 2.15 + 0.5 * blink,
            line_cap: tiny_skia::LineCap::Round,
            ..Default::default()
        };
        frame.stroke_path(&eye.finish()?, &paint, &stroke, pose, None);
    }
    Some(frame)
}

fn is_escape_pressed() -> bool {
    !crate::input::is_synthetic_escape_active() && escape_down()
}

#[test]
fn pointer_preserves_position_and_momentum_when_redirected() {
    let mut p = PointerMotion::default();
    let start = Instant::now();
    p.target(start, 50, 80, 180, true);
    assert_eq!(p.motion.as_ref().unwrap().from, (50., 80.));
    let at = |ms| start + Duration::from_millis(ms);
    p.target(at(100), 320, 200, 180, false);
    let before = p.motion.as_ref().unwrap().sample(at(155));
    p.target(at(155), -730, 400, 180, true);
    let after = p.motion.as_ref().unwrap().sample(at(155));
    assert_eq!(before.pos, after.pos);
    assert_eq!(before.velocity, after.velocity);
    assert!(p.frame(at(540)).is_some());
    assert!(p.frame(at(1500)).is_some());
    assert!(p.frame(at(4000)).is_some(), "holds until idle/hide, no self-fade");
    // Idle fade is the only fade: gone IDLE_FADE after it begins.
    p.begin_idle_fade(at(4000));
    let (_, _, _, alpha) = p.frame(at(4200)).unwrap();
    assert!(alpha > 0. && alpha < 1., "mid idle-fade alpha={alpha}");
    assert!(p.frame(at(4500)).is_none());
    // After the idle fade hid it, the pointer has no position to
    // glide from: it reappears at the new target, not travelling
    // from the previous task's end point.
    p.target(at(4600), 240, 200, 100, false);
    assert_eq!(p.motion.as_ref().unwrap().from, (240., 200.));
    p.hide();
    assert!(p.frame(at(1800)).is_none());
    // >5s after the last presented frame: no stale position is reused.
    p.target(at(10000), 80, 40, 0, false);
    assert_eq!(p.motion.as_ref().unwrap().from, (80., 40.));
}

#[test]
fn pen_lifts_between_marks_without_drawing_a_connector() {
    use crate::annotate::{annotation_frame, AnnotationItem};
    let line = |x| AnnotationItem::Line {
        points: vec![(x, 50), (x + 100, 50)],
        color: None,
        width: None,
    };
    let items = [line(0), line(500)];
    let start = Instant::now();
    let strokes = Ink::sequence(&items, start, 150);
    let mut pointer = PointerMotion::default();
    pointer.trace(strokes.clone());
    let between = strokes[1].start + strokes[1].approach / 2;
    let position = pointer.sample(between).unwrap().pos;
    assert!(position.0 > 100. && position.0 < 500.);
    let (x, _, pm) = annotation_frame(&items, &strokes, between).unwrap();
    assert!(x + (pm.width() as i32) < 500);
    assert_eq!(pointer.sample(strokes[1].end()).unwrap().pos, (600., 50.));
    pointer.hide();
    assert!(pointer.frame(between).is_none());
}

#[test]
fn capture_suspend_is_refcounted_and_resumes_on_drop() {
    assert!(!suspend_requested());
    let outer = suspend_cursor_for_capture();
    assert!(suspend_requested());
    {
        let _inner = suspend_cursor_for_capture();
        assert!(suspend_requested());
    }
    assert!(suspend_requested(), "inner drop must not resume an outer capture");
    drop(outer);
    assert!(!suspend_requested());
}

#[test]
fn settled_waits_for_fade_in_so_the_held_frame_is_not_dim() {
    // First glide from hidden, already at the target: the fade-in
    // phase presents it there. Settling before it completes froze
    // the held pointer at partial alpha for the whole task (the
    // dim/flicker class).
    let start = Instant::now();
    let mut p = PointerMotion::default();
    p.target(start, 120, 90, 55, false);
    let arrival = start + Duration::from_millis(30);
    let (_, _, _, alpha) = p.frame(arrival).unwrap();
    assert!(alpha < 1., "still fading in: {alpha}");
    assert!(!p.settled(arrival), "must keep presenting until fade-in completes");
    let faded = start + Duration::from_millis(GLIDE_FADE_IN_MS + 10);
    let (_, _, _, alpha) = p.frame(faded).unwrap();
    assert_eq!(alpha, 1.);
    assert!(p.settled(faded));
}

#[test]
fn glide_to_a_dead_overlay_reports_failure_not_a_phantom_glide() {
    // Loop died (panel creation failed / thread ended): the send
    // fails, and glide_to must say so. Returning true made the
    // executor wait out a glide that never presented, then click
    // with no visible pointer and no human-override polling.
    let (tx, rx) = mpsc::channel::<CursorCmd>();
    drop(rx);
    let animator = CursorAnimator { tx, hub: SteeringHub::new(), human_override: true };
    assert!(!animator.glide_to(100, 100, 55, "target", true));
}

#[test]
fn settled_only_after_arrival_and_ripple() {
    let start = Instant::now();
    let mut p = PointerMotion::default();
    p.target(start, 300, 200, 180, true);
    assert!(!p.settled(start));
    assert!(!p.settled(start + Duration::from_millis(200)), "ripple still running");
    assert!(p.settled(start + Duration::from_secs(2)));
    p.hide();
    assert!(!p.settled(start + Duration::from_secs(2)));
}

#[test]
fn human_override_triggers_at_40px_inside_the_glide_window_only() {
    let t0 = Instant::now();
    let at = |ms| t0 + Duration::from_millis(ms);
    let mut d = HumanOverrideDetector::new(true);
    // Not armed (no GlideTo yet): any movement is ignored.
    assert!(!d.poll(at(0), Some((500, 500)), false, 0));
    d.arm(t0, 55, Some((100, 100)), 0);
    // Cumulative drift counts, not per-poll delta: 39px total is safe…
    assert!(!d.poll(at(10), Some((124, 130)), false, 0)); // 24-30-39.7px
    assert!(!d.poll(at(20), Some((139, 100)), false, 0)); // 39px
    // …exactly 40px (24-32-40) inside the window triggers, once.
    assert!(d.poll(at(30), Some((124, 132)), false, 0));
    assert!(!d.poll(at(31), Some((900, 900)), false, 0), "trigger is one-shot");
    // After a window that was polled clean, the same movement is
    // the user's own mouse. (A never-polled expired window is the
    // queue-delay case, covered separately.)
    d.arm(t0, 55, Some((100, 100)), 0);
    assert!(!d.poll(at(20), Some((110, 100)), false, 0));
    assert!(!d.poll(at(56), Some((500, 100)), false, 0));
    assert!(!d.poll(at(10), Some((500, 100)), false, 0), "expired window stays disarmed");
    // Disabled and disarmed (Follow/Trace/Hide) never trigger; zero glide arms.
    let mut off = HumanOverrideDetector::new(false);
    off.arm(t0, 55, Some((0, 0)), 0);
    assert!(!off.poll(at(10), Some((500, 0)), false, 0));
    d.arm(t0, 0, Some((0, 0)), 0);
    assert!(d.poll(at(0), Some((500, 0)), false, 0), "zero glide still arms veto");
    d.arm(t0, 55, Some((0, 0)), 0);
    d.disarm();
    assert!(!d.poll(at(10), Some((500, 0)), false, 0));
    // The veto covers the whole visible presentation (fade-in +
    // travel + dwell), not just the old 55ms cap: a grab during the
    // dwell, hundreds of ms in, still cancels before the click.
    let window = GLIDE_FADE_IN_MS + MAX_GLIDE_MS + GLIDE_DWELL_MS;
    d.arm(t0, window, Some((0, 0)), 0);
    assert!(!d.poll(at(300), Some((10, 0)), false, 0));
    assert!(d.poll(at(window - 10), Some((40, 0)), false, 0), "dwell grab vetoes");
    // An over-long requested window is bounded to that presentation.
    d.arm(t0, 10_000, Some((0, 0)), 0);
    assert!(!d.poll(at(100), Some((10, 0)), false, 0));
    assert!(!d.poll(at(window + 1), Some((500, 0)), false, 0), "window is capped");
}

#[test]
fn human_override_rebaselines_on_synthetic_motion_and_unreadable_pointer() {
    let t0 = Instant::now();
    let at = |ms| t0 + Duration::from_millis(ms);
    let mut d = HumanOverrideDetector::new(true);
    d.arm(t0, 55, Some((100, 100)), 0);
    // Our own synthetic glide travels 500px: never a human override, and
    // it re-baselines so the synthetic end point is not counted after.
    assert!(!d.poll(at(10), Some((600, 100)), true, 0));
    assert!(!d.poll(at(20), Some((639, 100)), false, 0), "39px from synthetic end");
    assert!(d.poll(at(30), Some((640, 100)), false, 0), "40px from synthetic end");
    // Unreadable pointer: no trigger and no stale baseline to trip on.
    d.arm(t0, 55, Some((100, 100)), 0);
    assert!(!d.poll(at(10), None, false, 0));
    assert!(!d.poll(at(20), Some((900, 100)), false, 0), "first readable point re-baselines");
    assert!(d.poll(at(30), Some((940, 100)), false, 0));
    // No baseline at arm time: first poll baselines instead of triggering.
    d.arm(t0, 55, None, 0);
    assert!(!d.poll(at(10), Some((900, 100)), false, 0));
    assert!(d.poll(at(20), Some((860, 100)), false, 0));
    // Extreme coordinates cannot overflow the distance check.
    d.arm(t0, 55, Some((i32::MIN, i32::MIN)), 0);
    assert!(d.poll(at(10), Some((i32::MAX, i32::MAX)), false, 0));
    // Re-arming (a new GlideTo) resets baseline and window.
    d.arm(at(1000), 55, Some((0, 0)), 0);
    assert!(!d.poll(at(1010), Some((39, 0)), false, 0));
    assert!(d.poll(at(1055), Some((40, 0)), false, 0), "deadline instant is in-window");
    // Poll cadence is capped while armed so a settled ghost still polls.
    d.arm(t0, 55, Some((0, 0)), 0);
    assert_eq!(d.poll_timeout(t0), Some(Duration::from_millis(8)));
    assert_eq!(d.poll_timeout(at(54)), Some(Duration::from_millis(1)));
    assert_eq!(d.poll_timeout(at(56)), None);
}

#[test]
fn concurrent_capture_waits_for_the_same_suspend_ack() {
    // A second capture starting while the first still waits for the
    // overlay to hide must also wait: proceeding captures the pointer.
    let mut gate = SuspendGate::default();
    let first = gate.acquire();
    assert!(first.is_some(), "first capture waits for ack");
    let second = gate.acquire();
    assert!(second.is_some(), "concurrent capture also waits for ack");
    gate.ack();
    assert!(gate.acquire().is_none(), "acked generation captures proceed");
    gate.release();
    gate.release();
    gate.release();
    // Next generation waits again.
    let next = gate.acquire();
    assert!(next.is_some() && next != first);
    // A wedged overlay is paid for once per generation, not per capture.
    gate.note_timeout(next.unwrap());
    assert!(gate.acquire().is_none(), "nested capture does not re-wait a timed-out generation");
}

#[test]
fn pointer_independent_glide_never_arms_human_override() {
    // Pointer-independent mode promises the user's mouse stays free:
    // their own >=40px movement during a cue glide must not cancel
    // the task. Only a visible-pointer glide (the executor waits,
    // then moves the real pointer) may arm the detector.
    let (tx, rx) = mpsc::channel::<CursorCmd>();
    let animator = CursorAnimator { tx, hub: SteeringHub::new(), human_override: true };
    assert!(animator.glide_to_mode(100, 100, 55, "cue", true, true));
    match rx.try_recv() {
        Ok(CursorCmd::GlideTo { override_baseline, .. }) => {
            assert!(override_baseline.is_none(), "independent cue armed the detector");
        }
        _ => panic!("expected GlideTo"),
    }
    assert!(animator.glide_to_mode(100, 100, 55, "target", true, false));
    match rx.try_recv() {
        Ok(CursorCmd::GlideTo { duration_ms, override_baseline, .. }) => {
            assert!(override_baseline.is_some(), "visible glide must arm the detector");
            assert_eq!(duration_ms, MIN_VISIBLE_GLIDE_MS, "55ms request floored visible");
        }
        _ => panic!("expected GlideTo"),
    }
    // Realtime stays realtime through the animator.
    assert!(animator.glide_to_mode(100, 100, 0, "target", true, false));
    match rx.try_recv() {
        Ok(CursorCmd::GlideTo { duration_ms, origin, .. }) => {
            assert_eq!(duration_ms, 0);
            assert!(origin.is_none(), "realtime has no fade-in origin");
        }
        _ => panic!("expected GlideTo"),
    }
}

#[test]
fn human_override_queue_delay_and_synthetic_end() {
    let t0 = Instant::now();
    let at = |ms| t0 + Duration::from_millis(ms);
    let mut d = HumanOverrideDetector::new(true);
    // Queue delay: the loop drains the GlideTo after the window and
    // polls for the first time past the deadline. Movement measured
    // then is the veto that happened during the window; silently
    // disarming lost it and the task ran on.
    d.arm(t0, 55, Some((100, 100)), 7);
    assert!(d.needs_poll(at(80)), "expired but never polled: still owes one poll");
    assert!(d.poll(at(80), Some((200, 100)), false, 7));
    // A window that was polled clean in-window stays closed: later
    // movement is the user's own mouse again.
    d.arm(t0, 55, Some((100, 100)), 7);
    assert!(!d.poll(at(20), Some((110, 100)), false, 7));
    assert!(!d.poll(at(80), Some((500, 100)), false, 7));
    // Synthetic end between polls: our click/restore moved the
    // pointer while no poll observed the guard active. The jump to
    // the synthetic end is ours, not a human veto; movement after
    // it is measured from there.
    d.arm(t0, 55, Some((100, 100)), 7);
    assert!(!d.poll(at(20), Some((600, 100)), false, 8), "synthetic end re-baselines");
    assert!(!d.poll(at(30), Some((639, 100)), false, 8));
    assert!(d.poll(at(40), Some((640, 100)), false, 8));
    // Queue delay spanning a synthetic gesture: expired first poll
    // after our own click/restore must not false-trigger on it.
    d.arm(t0, 55, Some((100, 100)), 7);
    assert!(!d.poll(at(80), Some((600, 100)), false, 8));
    assert!(!d.needs_poll(at(90)), "settled after the owed poll");
}
