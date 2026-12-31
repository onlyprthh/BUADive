//! Answers written straight onto the screen, without a panel behind them.
//!
//! The surface is the shared click-through overlay (`Panel`:
//! `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` on Windows, the equivalent
//! non-activating panel on macOS/Linux), so text never takes a click
//! or focus. Placement reads the screen back to find a blank area;
//! the caption's own pixels are excluded from that read (see
//! `capture_screen`), so it never mistakes itself for page content
//! and wanders. There is no background or shade at any point:
//! legibility over busy content comes from the contrasting outline
//! around each glyph (`draw_outlined` below).
use crate::placement::{CELL, NOTCH, ScreenMap};
#[cfg(unix)]
use crate::panel::main_scale;
use crate::panel::{escape_down, monitor_at, pump_messages, Panel};
#[cfg(unix)]
use crate::screenshot::capture_without;
use crate::typography::{draw_text, inter, measure_text};
use fontdue::Font;
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use tiny_skia::Pixmap;

const TITLE: &str = "BUA Dive Answer";
/// Window class for the overlay. Ignored on macOS/Linux, but Windows
/// `CreateWindowExW` refuses an empty class name, which is one of the
/// reasons this surface could never appear there.
const CLASS: &str = "BUADiveAnswerClass";
/// Medium-large answer text, in points. The notch reply this replaces
/// is 11.8px inside an opaque drawer; on-screen answers are read at
/// arm's length over arbitrary content, so they are roughly double.
const SIZE: f32 = 23.;
const LINE: f32 = 32.;
/// Column widths to try. Narrow ones fit beside a page. Wider than
/// the old 18px columns so a line still holds a readable phrase at
/// the larger size instead of wrapping every few words.
const WIDTHS: [f32; 3] = [480., 380., 300.];
const MAX_LINES: usize = 20;
/// Lines set aside while the length of an answer is still unknown, if there is space for them.
const ROOMS: [usize; 2] = [9, 4];
const EDGE: f32 = 8.;
const FADE: f32 = 0.25;
/// Pause between words.
const PACE: Duration = Duration::from_millis(40);

#[derive(Debug, PartialEq)]
enum Message {
    /// An answer so far. More may follow.
    Part(String),
    /// A whole answer, and how long it stays once written out.
    Whole(String, Duration),
    Clear,
}

/// Long enough to read, including the time to notice it.
pub fn reading_time(text: &str) -> Duration {
    Duration::from_millis((5000 + 380 * text.split_whitespace().count() as u64).clamp(8000, 45_000))
}

/// Writes click-through text word by word on the emptiest part of the main display, moving if that
/// fills up. Finishes an answer started with `stream_caption`. Esc hides it.
pub fn show_caption(text: &str, duration: Duration) {
    send(Message::Whole(text.to_owned(), duration));
}

/// Shows an answer that is still arriving. Pass all of the text so far each time.
pub fn stream_caption(text: &str) {
    send(Message::Part(text.to_owned()));
}

pub fn clear_caption() {
    send(Message::Clear);
}

fn send(message: Message) {
    // Sender slot, not a bare OnceLock: a loop that died (panel
    // creation failure, spawn failure) used to leave a dead sender
    // stored forever, silently swallowing every later caption. The
    // slot is generation-tagged: two senders racing a dead loop both
    // fail, and force-replacing unconditionally let the second one
    // orphan the first one's freshly spawned caption thread (two
    // panels, one unreachable). Only the sender that still owns the
    // current generation may replace it.
    static CAPTION: OnceLock<Mutex<Option<(u64, mpsc::Sender<Message>)>>> = OnceLock::new();
    let slot = CAPTION.get_or_init(|| Mutex::new(None));
    let spawn_locked = |slot: &mut Option<(u64, mpsc::Sender<Message>)>| {
        let generation = slot.as_ref().map_or(0, |(g, _)| g + 1);
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new().name("buadive-caption".into()).spawn(move || run(rx)) {
            Ok(_) => {
                *slot = Some((generation, tx.clone()));
                Some((generation, tx))
            }
            Err(e) => {
                tracing::warn!("Answer text could not start: {e}");
                *slot = None;
                None
            }
        }
    };
    let current = {
        let mut slot = slot.lock().unwrap();
        match slot.as_ref() {
            Some((generation, tx)) => Some((*generation, tx.clone())),
            None => spawn_locked(&mut slot),
        }
    };
    if let Some((generation, tx)) = current {
        if let Err(mpsc::SendError(message)) = tx.send(message) {
            let replacement = {
                let mut slot = slot.lock().unwrap();
                match slot.as_ref() {
                    // Another sender already replaced the dead loop:
                    // use theirs instead of orphaning it.
                    Some((current_generation, tx)) if *current_generation != generation => {
                        Some(tx.clone())
                    }
                    _ => spawn_locked(&mut slot).map(|(_, tx)| tx),
                }
            };
            if let Some(tx) = replacement {
                let _ = tx.send(message);
            }
        }
    }
}

/// How often the place is checked while text is showing.
const RECHECK: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Debug)]
struct Spot {
    x: i32,
    y: i32,
    width: f32,
    light: bool,
    /// Nowhere is blank enough; the words sit over content and rely
    /// on their outline alone (there is never a shade behind them).
    busy: bool,
}

struct Shown {
    text: String,
    lines: Vec<String>,
    /// How long it stays once written out. `None` while more text may arrive.
    stay: Option<Duration>,
    /// Words written so far.
    words: usize,
    wrote: Instant,
    pixmap: Pixmap,
    /// Lines the pixmap has room for.
    room: usize,
    spot: Spot,
    /// A better place seen by the last check. Moving waits for a second one, so a passing change is ignored.
    unsettled: bool,
    checked: Instant,
    since: Instant,
    end: Option<Instant>,
}

impl Shown {
    fn new(text: String, stay: Option<Duration>) -> Option<Self> {
        let (spot, room) = place(&text, stay.is_none(), None)?;
        let now = Instant::now();
        Some(Self {
            lines: wrap(&text, inter(true), spot.width),
            pixmap: blank(spot.width, room)?,
            text, spot, stay, room, words: 0, wrote: now, unsettled: false, checked: now, since: now, end: None,
        })
    }

    fn update(&mut self, text: String, stay: Option<Duration>) {
        let lines = wrap(&text, inter(true), self.spot.width);
        let changed = !continues(&self.lines, &lines);
        if changed {
            // A different answer, not a continuation (chat reply
            // replaced by the task summary, a corrected draft): the
            // written-word count and fade clock belong to the old
            // text. Keeping them drew the new answer instantly at
            // the old word offset and could start its stay timer
            // before a word was paced out.
            self.words = 0;
            self.wrote = Instant::now();
            self.since = Instant::now();
        }
        (self.text, self.lines, self.stay, self.end) = (text, lines, stay, None);
        if self.lines.len() > self.room {
            self.room = (self.lines.len() + 2).min(MAX_LINES);
            // It may now reach content below, so look for a better place right away.
            (self.checked, self.unsettled) = (Instant::now() - RECHECK, true);
            self.redraw();
        } else if changed {
            self.redraw();
        }
    }

    /// Looks for a better place. Returns true if the text moved.
    fn check(&mut self) -> bool {
        self.checked = Instant::now();
        // Once the answer is complete, only the lines it uses matter.
        let room = if self.stay.is_some() { self.lines.len() } else { self.room };
        let Some((spot, room)) = place(&self.text, self.stay.is_none(), Some((self.spot, room))) else { return false };
        let better = spot != self.spot;
        let moves = better && self.unsettled;
        if moves {
            (self.spot, self.room, self.since) = (spot, room, Instant::now());
            self.lines = wrap(&self.text, inter(true), spot.width);
            self.redraw();
        }
        self.unsettled = better && !moves;
        moves
    }

    fn total(&self) -> usize {
        self.lines.iter().map(|l| l.split(' ').count()).sum()
    }

    fn redraw(&mut self) {
        if let Some(pixmap) = blank(self.spot.width, self.room) {
            self.pixmap = pixmap;
            draw(&mut self.pixmap, &self.lines, 0..self.words, self.spot);
        }
    }

    /// Writes the next words, faster when many are waiting. Returns whether any were added.
    fn write(&mut self) -> bool {
        let waiting = self.total().saturating_sub(self.words);
        if waiting == 0 {
            if self.end.is_none() && let Some(stay) = self.stay {
                self.end = Some(Instant::now() + stay);
            }
            return false;
        }
        if self.wrote.elapsed() < PACE {
            return false;
        }
        let next = self.words + 1 + waiting / 12;
        draw(&mut self.pixmap, &self.lines, self.words..next, self.spot);
        (self.words, self.wrote) = (next.min(self.total()), Instant::now());
        true
    }
}

/// Pixels per point on the main display. macOS/Linux report display
/// geometry in points and scale the pixmap to match; Windows reports
/// physical pixels, so the caption converts geometry to points here
/// and back at present time, keeping every placement decision in one
/// unit system on every platform.
#[cfg(unix)]
fn caption_scale() -> f32 {
    main_scale()
}

#[cfg(windows)]
fn caption_scale() -> f32 {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST) };
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    (dpi_x.max(96) as f32 / 96.).clamp(1., 3.)
}

/// Main display bounds in points: `(left, top, right, bottom)`.
fn screen() -> (i32, i32, i32, i32) {
    let (left, top, right, bottom) = monitor_at(0, 0).unwrap_or((0, 0, 1280, 720));
    #[cfg(windows)]
    {
        let scale = caption_scale();
        let points = |v: i32| (v as f32 / scale).round() as i32;
        (points(left), points(top), points(right), points(bottom))
    }
    #[cfg(unix)]
    {
        (left, top, right, bottom)
    }
}

/// Shows the pixmap at a spot measured in points.
fn present(panel: &Panel, spot: Spot, pixmap: &Pixmap, opacity: f32) {
    #[cfg(unix)]
    panel.present_scaled(
        spot.x,
        spot.y,
        pixmap,
        pixmap.width() as f32 / size(spot.width, 1).0,
        opacity,
    );
    #[cfg(windows)]
    {
        // The Windows panel presents the pixmap 1:1 in physical
        // pixels; the pixmap is already rendered at display scale,
        // so only the origin converts back from points.
        let scale = caption_scale();
        panel.present(
            (spot.x as f32 * scale).round() as i32,
            (spot.y as f32 * scale).round() as i32,
            pixmap,
            opacity,
        );
    }
}

/// Reads the display back at placement resolution, excluding the
/// caption itself. `own` is the caption's current rectangle in
/// points relative to the display origin, if it is showing.
fn capture_screen(
    origin: (i32, i32),
    width: i32,
    height: i32,
    cols: i32,
    rows: i32,
    own: Option<(i32, i32, i32, i32)>,
) -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        // macOS excludes the titled window from the capture itself;
        // Linux cannot, which is why the periodic recheck (the only
        // capture taken while the caption is visible) is disabled
        // there in `run`.
        let _ = own;
        capture_without(Some(TITLE), (origin.0, origin.1, width, height), cols, rows).ok()
    }
    #[cfg(windows)]
    {
        // GDI captures every topmost layered window, and this panel
        // deliberately stays `WDA_NONE` so answers remain visible in
        // the user's own recordings. Self-exclusion therefore happens
        // here instead: capture, then blank the caption's own
        // rectangle before placement analysis (see `mask_own_text`).
        let scale = caption_scale();
        let physical = |v: i32| (v as f32 * scale).round() as i32;
        let mut bgra = crate::screenshot::capture_scaled_bgra(
            None,
            physical(origin.0),
            physical(origin.1),
            physical(width),
            physical(height),
            cols,
            rows,
        )
        .ok()?;
        if let Some((x, y, w, h)) = own {
            mask_own_text(&mut bgra, cols as usize, rows as usize, (x, y, w, h));
        }
        Some(bgra)
    }
}

/// Blanks the caption's own rectangle (points, display-relative) in a
/// placement-resolution capture, filling it with the average colour
/// of its border. The area then reads as blank at roughly the
/// brightness of what surrounds it, so placement neither flees its
/// own text nor flips the face colour because of it. The trade-off
/// is a blind spot exactly the caption's size: content changing
/// underneath a showing answer is not detected until the next
/// answer is placed. The outlined text stays readable meanwhile.
#[cfg_attr(unix, allow(dead_code))] // Windows capture path + tests.
fn mask_own_text(bgra: &mut [u8], cols: usize, rows: usize, own: (i32, i32, i32, i32)) {
    if cols == 0 || rows == 0 || bgra.len() < cols * rows * 4 {
        return;
    }
    let cell = |v: i32| (v / CELL).clamp(0, i32::MAX) as usize;
    let (x0, y0) = (cell(own.0).min(cols), cell(own.1).min(rows));
    let (x1, y1) = (
        cell(own.0.saturating_add(own.2)).min(cols),
        cell(own.1.saturating_add(own.3)).min(rows),
    );
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    // Border average: the ring just outside the rectangle, so the
    // fill matches the page around the text, not the text itself.
    let (mut sum, mut count) = ([0u64; 3], 0u64);
    let mut sample = |x: usize, y: usize| {
        let p = &bgra[(y * cols + x) * 4..][..3];
        for (total, value) in sum.iter_mut().zip(p) {
            *total += u64::from(*value);
        }
        count += 1;
    };
    for x in x0.saturating_sub(1)..x1.min(cols - 1) + 1 {
        if y0 > 0 {
            sample(x, y0 - 1);
        }
        if y1 < rows {
            sample(x, y1);
        }
    }
    for y in y0..y1 {
        if x0 > 0 {
            sample(x0 - 1, y);
        }
        if x1 < cols {
            sample(x1, y);
        }
    }
    let fill = if count == 0 {
        [0u8; 3]
    } else {
        sum.map(|total| (total / count) as u8)
    };
    for y in y0..y1 {
        for x in x0..x1 {
            bgra[(y * cols + x) * 4..][..3].copy_from_slice(&fill);
        }
    }
}

/// True if `new` only adds words after `old`, so what is already written can stay.
fn continues(old: &[String], new: &[String]) -> bool {
    let Some((last, before)) = old.split_last() else { return true };
    new.len() >= old.len() && new[..before.len()] == *before
        && new[before.len()].strip_prefix(last.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}


/// Coalesce a drained burst to its last message. Every Part carries
/// the full text so far, so an earlier Part/Whole in the same burst
/// is already superseded; processing the queue one message per frame
/// let fast streaming grow it unboundedly (each entry a full copy of
/// the answer) and lagged the caption behind stale prefixes. A Clear
/// anywhere before the last message is reported separately: it resets
/// the Esc-dismissed state, which dropping it would silently keep.
fn coalesce_burst(first: Message, rest: impl Iterator<Item = Message>) -> (Message, bool) {
    let mut cleared = matches!(first, Message::Clear);
    let mut last = first;
    for msg in rest {
        if matches!(last, Message::Clear) {
            cleared = true;
        }
        last = msg;
    }
    let cleared = cleared && !matches!(last, Message::Clear);
    (last, cleared)
}

fn run(rx: mpsc::Receiver<Message>) {
    let Ok(panel) = Panel::new(CLASS, TITLE) else { return };
    let mut visible = false;
    let hide = |visible: &mut bool| {
        panel.set_visible(false);
        *visible = false;
    };
    let mut shown: Option<Shown> = None;
    // Esc was pressed while the answer was arriving, so the rest of it stays hidden.
    let mut dismissed = false;
    let mut opacity = 0.;
    loop {
        // The overlay window lives on this thread; on Windows its
        // message queue must be drained or the layered window goes
        // stale/ghosted. No-op on macOS/Linux.
        pump_messages();
        let busy = shown.as_ref().is_some_and(|s| {
            opacity < 1. || s.words < s.total() || s.end.is_none_or(|end| Instant::now() + Duration::from_millis(300) > end)
        });
        let wait = if busy { 16 } else if shown.is_some() { 50 } else { 150 };
        // Drain the whole burst: only its last message can still be
        // current (see coalesce_burst), so the queue cannot grow
        // behind a fast stream.
        let burst = match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(first) => {
                let (last, cleared) = coalesce_burst(first, rx.try_iter());
                if cleared {
                    if shown.take().is_some() { hide(&mut visible); }
                    dismissed = false;
                }
                Ok(last)
            }
            Err(e) => Err(e),
        };
        let (text, stay) = match burst {
            // The last word may be cut in half.
            Ok(Message::Part(text)) => (text.rfind(char::is_whitespace).map(|end| text[..end].to_owned()), None),
            Ok(Message::Whole(text, stay)) => (Some(text), Some(stay)),
            Ok(Message::Clear) => {
                if shown.take().is_some() { hide(&mut visible); }
                dismissed = false;
                (None, None)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (None, None),
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        if let Some(text) = text {
            if dismissed {
                dismissed = stay.is_none();
            } else {
                match &mut shown {
                    Some(s) if s.stay.is_none() => s.update(text, stay),
                    _ => {
                        hide(&mut visible);
                        shown = Shown::new(text, stay);
                        opacity = 0.;
                    }
                }
            }
        }
        let Some(s) = &mut shown else { continue };
        let left = s.end.map_or(f32::MAX, |end| end.saturating_duration_since(Instant::now()).as_secs_f32());
        if left == 0. || (!crate::input::is_synthetic_escape_active() && escape_down()) {
            dismissed = left != 0. && s.stay.is_none();
            hide(&mut visible);
            shown = None;
            continue;
        }
        // The user may switch windows or scroll while reading.
        if !cfg!(target_os = "linux")
            && (opacity == 1. || s.unsettled)
            && s.checked.elapsed() >= RECHECK
        {
            if s.check() {
                hide(&mut visible);
                opacity = 0.;
            }
        }
        let wrote = s.write();
        let next = (s.since.elapsed().as_secs_f32() / FADE).min(left / FADE).clamp(0.02, 1.);
        if next != opacity || wrote {
            opacity = next;
            present(&panel, s.spot, &s.pixmap, opacity);
            if !visible {
                panel.set_visible(true);
                visible = true;
            }
        }
    }
}

/// Where the text goes and how many lines there is room for: a blank area, or the least busy one.
/// Text already at `current` stays there unless it covers something and another place is clearly better.
fn place(text: &str, arriving: bool, current: Option<(Spot, usize)>) -> Option<(Spot, usize)> {
    let (left, top, right, bottom) = screen();
    let (cols, rows) = (((right as i64 - left as i64) / CELL as i64) as i32, ((bottom as i64 - top as i64) / CELL as i64) as i32);
    let own = current.map(|(s, room)| {
        let (w, h) = size(s.width, room);
        (s.x.saturating_sub(left), s.y.saturating_sub(top), w.ceil() as i32, h.ceil() as i32)
    });
    let map = capture_screen(
        (left, top),
        (right as i64 - left as i64).clamp(0, i32::MAX as i64) as i32,
        (bottom as i64 - top as i64).clamp(0, i32::MAX as i64) as i32,
        cols,
        rows,
        own,
    )
    .and_then(|bgra| ScreenMap::new(&bgra, cols as usize, rows as usize));
    let Some(map) = map else {
        // The screen can't be read.
        return current.or_else(|| {
            let room = wrap(text, inter(true), WIDTHS[0]).len();
            let (w, h) = size(WIDTHS[0], room);
            let (x, y) = ((left as i64 + (right as i64 - left as i64 - w as i64) / 2) as i32, (top as i64 + ((bottom as i64 - top as i64 - h as i64) / 3).max(NOTCH as i64)) as i32);
            (room > 0).then_some((Spot { x, y, width: WIDTHS[0], light: false, busy: true }, room))
        });
    };
    pick(&map, text, arriving, current.map(|(s, room)| (Spot { x: s.x.saturating_sub(left), y: s.y.saturating_sub(top), ..s }, room)))
        .map(|(s, room)| (Spot { x: s.x.saturating_add(left), y: s.y.saturating_add(top), ..s }, room))
}

fn pick(map: &ScreenMap, text: &str, arriving: bool, current: Option<(Spot, usize)>) -> Option<(Spot, usize)> {
    let cells = |width, room| {
        let (w, h) = size(width, room);
        ((w as i32 / CELL + 1) as usize, (h as i32 / CELL + 1) as usize)
    };
    let now = current.and_then(|(s, room)| {
        let (w, h) = cells(s.width, room);
        Some((s, room, map.at((s.x / CELL) as usize, (s.y / CELL) as usize, w, h)?))
    });
    let light = |area, (w, h)| {
        // Near the limit the colour stays as it was, so it doesn't flicker.
        let limit = match current { Some((s, _)) if s.light => 120, Some(_) => 160, None => 140 };
        map.brightness(area, w, h) > limit
    };
    if let Some((s, room, area)) = now.filter(|n| n.2.is_blank()) {
        return Some((Spot { light: light(area, cells(s.width, room)), busy: false, ..s }, room));
    }
    // Wide and roomy first; a later shape is used only if it covers clearly less.
    let mut best: Option<(f32, usize, crate::placement::Area)> = None;
    for spare in if arriving { &ROOMS[..] } else { &[0][..] } {
        for width in WIDTHS {
            let lines = wrap(text, inter(true), width).len();
            if lines == 0 { return None; }
            // An answer still arriving keeps some space for its next lines.
            let room = if lines > *spare { lines + if arriving { 2 } else { 0 } } else { *spare };
            let (w, h) = cells(width, room);
            if let Some(area) = map.best(w, h) && best.as_ref().is_none_or(|b| area.beats(&b.2)) {
                best = Some((width, room, area));
            }
        }
    }
    match (best, now) {
        (Some((width, room, area)), now) if now.as_ref().is_none_or(|n| area.beats(&n.2)) => {
            let (x, y) = (area.x as i32 * CELL, area.y as i32 * CELL);
            Some((Spot { x, y, width, light: light(area, cells(width, room)), busy: !area.is_blank() }, room))
        }
        (_, Some((s, room, area))) => Some((Spot { light: light(area, cells(s.width, room)), busy: true, ..s }, room)),
        (_, None) => current,
    }
}

#[test]
fn a_narrower_column_is_used_when_only_a_margin_is_blank() {
    let (cols, rows) = (750, 490);
    // Text covers the page except for 360 points on the right: too
    // narrow for the wide columns at the medium-large answer size,
    // wide enough for the narrowest plus placement margins.
    let mut bgra = vec![250u8; cols * rows * 4];
    for y in 0..rows {
        for x in (0..cols - 180).step_by(3) {
            if y % 9 < 5 { bgra[(y * cols + x) * 4..][..3].fill(30); }
        }
    }
    let map = ScreenMap::new(&bgra, cols, rows).unwrap();
    let text = "Air molecules scatter short blue wavelengths of sunlight far more than red.";
    for arriving in [false, true] {
        let (spot, room) = pick(&map, text, arriving, None).unwrap();
        assert!(!spot.busy && spot.light && spot.width == WIDTHS[2] && spot.x >= 1140, "{spot:?}");
        assert!(room >= wrap(text, inter(true), spot.width).len());
        assert_eq!(pick(&map, text, arriving, Some((spot, room))), Some((spot, room)), "it stays there");
        // From on top of the page it moves into the margin.
        let over = Spot { x: 300, y: 300, width: 400., light: true, busy: true };
        assert!(!pick(&map, text, arriving, Some((over, 4))).unwrap().0.busy);
    }
    assert!(pick(&map, "  ", false, None).is_none());
}

#[test]
fn words_never_get_a_background_or_shade() {
    // Busy or blank underneath, the drawing is identical: outlined
    // glyphs on transparency, nothing painted between or behind them.
    let lines = ["One two".to_string()];
    let render = |busy| {
        let mut pixmap = blank(400., 1).unwrap();
        draw(&mut pixmap, &lines, 0..2, Spot { x: 0, y: 0, width: 400., light: false, busy });
        pixmap
    };
    let (plain, over_content) = (render(false), render(true));
    assert_eq!(plain.data(), over_content.data(), "busy content must not add a shade");
    let pixels = plain.pixels();
    let clear = pixels.iter().filter(|p| p.alpha() == 0).count() as f32 / pixels.len() as f32;
    assert!(clear > 0.8, "only the glyphs and their outline are painted: {clear}");
    // Light face and dark outline both present, at full strength.
    assert!(pixels.iter().any(|p| p.alpha() == 255 && p.red() > 240), "face");
    assert!(pixels.iter().any(|p| p.alpha() == 255 && p.red() < 30), "outline");
    // Corners stay fully transparent: no panel, no box.
    for corner in [0, plain.width() as usize - 1, pixels.len() - plain.width() as usize, pixels.len() - 1] {
        assert_eq!(pixels[corner].alpha(), 0, "corner {corner}");
    }
}

#[test]
fn answer_text_is_medium_large() {
    // The whole point of the on-screen answer: far larger than the
    // 11.8px notch reply, in the 22-24px band, with line spacing
    // that clears descenders plus the outline.
    assert!((22. ..=24.).contains(&SIZE), "{SIZE}");
    assert!(LINE >= SIZE * 1.3, "{LINE} vs {SIZE}");
    assert!(WIDTHS.iter().all(|w| *w >= SIZE * 12.), "a line holds a phrase: {WIDTHS:?}");
}

#[test]
fn own_text_is_masked_out_of_the_placement_capture() {
    // 100x50 cells of white page with a dark block where the caption
    // itself is showing; after masking, that block reads as the
    // surrounding page, so placement sees a blank area there.
    let (cols, rows) = (100, 50);
    let mut bgra = vec![250u8; cols * rows * 4];
    for y in 10..20 {
        for x in 10..40 {
            bgra[(y * cols + x) * 4..][..3].fill(10);
        }
    }
    // Caption rect in points: cells are CELL points each.
    mask_own_text(&mut bgra, cols, rows, (10 * CELL, 10 * CELL, 30 * CELL, 10 * CELL));
    let map = ScreenMap::new(&bgra, cols, rows).unwrap();
    let area = map.at(10, 10, 30, 10).unwrap();
    assert!(area.is_blank(), "own text must not count as content: {area:?}");
    assert!(map.brightness(area, 30, 10) > 200, "fill matches the light page");
    // Degenerate inputs are ignored, not panics.
    mask_own_text(&mut bgra, cols, rows, (-500, -500, 10, 10));
    mask_own_text(&mut [], 0, 0, (0, 0, 10, 10));
}

fn size(width: f32, lines: usize) -> (f32, f32) {
    (width + EDGE * 2., lines as f32 * LINE + EDGE * 2.)
}

fn blank(width: f32, lines: usize) -> Option<Pixmap> {
    let (scale, (w, h)) = (caption_scale(), size(width, lines));
    Pixmap::new((w * scale).ceil() as u32, (h * scale).ceil() as u32)
}

/// Outlined text for any background: the glyph is stamped in the
/// contrasting edge colour at every offset in a small disc, then the
/// face is drawn on top. That outline is the only legibility aid —
/// no background, shade or panel is ever painted behind the words.
/// The disc radius grows with the font size so the outline stays
/// proportional at the medium-large answer size. Position and size
/// are in points; `scale` is pixels per point.
#[allow(clippy::too_many_arguments)]
fn draw_outlined(
    pixmap: &mut Pixmap,
    font: &Font,
    text: &str,
    px: f32,
    scale: f32,
    x: f32,
    baseline: f32,
    face: (u8, u8, u8),
    edge: (u8, u8, u8),
) {
    let (x, y) = ((x * scale) as i32, (baseline * scale) as i32);
    let radius = ((px * 0.09) * scale).round().max(1.) as i32;
    for dy in -radius..=radius {
        for dx in -radius..=radius {
            if (dx, dy) != (0, 0) && dx * dx + dy * dy <= radius * radius + 1 {
                draw_text(pixmap, font, text, px * scale, x + dx, y + dy, edge);
            }
        }
    }
    draw_text(pixmap, font, text, px * scale, x, y, face);
}

/// Draws the words in `range`, counted over all lines. Lines start at the left so that written words stay put.
fn draw(pixmap: &mut Pixmap, lines: &[String], range: std::ops::Range<usize>, spot: Spot) {
    let Some(font) = inter(true) else { return };
    let scale = pixmap.width() as f32 / size(spot.width, 1).0;
    let (white, black) = ((255, 255, 255), (14, 14, 16));
    let (face, edge) = if spot.light { (black, white) } else { (white, black) };
    let mut index = 0;
    for (i, line) in lines.iter().enumerate() {
        let mut x = EDGE;
        for word in line.split(' ') {
            if range.contains(&index) {
                draw_outlined(pixmap, font, word, SIZE, scale, x, EDGE + i as f32 * LINE + SIZE, face, edge);
            }
            x += measure_text(word, SIZE, Some(font)) + measure_text(" ", SIZE, Some(font));
            index += 1;
        }
    }
}

#[test]
fn an_arriving_answer_adds_words_without_moving_written_ones() {
    let text = "Red, green and blue make white light, which is why screens use tiny dots of each.\nPrinters use cyan, magenta and yellow.";
    let ends: Vec<_> = text.char_indices().filter(|(_, c)| c.is_whitespace()).map(|(i, _)| i).collect();
    for pair in ends.windows(2) {
        let [old, new] = [pair[0], pair[1]].map(|end| wrap(&text[..end], inter(true), WIDTHS[0]));
        assert!(continues(&old, &new), "{old:?} -> {new:?}");
    }
    let lines = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(!continues(&lines(&["Opened Maps"]), &lines(&["Opened Mapsy"])));
    assert!(!continues(&lines(&["One", "two"]), &lines(&["One"])));
}

fn wrap(text: &str, font: Option<&Font>, width: f32) -> Vec<String> {
    // Only MAX_LINES ever render. Stop wrapping once one line past
    // the cap proves truncation: placement wraps the answer at
    // three widths (twice while arriving), and wrapping a whole
    // long reply at each width paid for text that is discarded.
    // Width is tracked incrementally instead of re-measuring the
    // growing line per word.
    let space = measure_text(" ", SIZE, font);
    let mut lines: Vec<String> = Vec::new();
    'outer: for paragraph in text.lines() {
        let mut line = String::new();
        let mut line_width = 0.0f32;
        for raw_word in paragraph.split_whitespace() {
            // Markdown markers strip per word: replacing over the
            // whole answer copied it twice before wrapping began.
            let cleaned;
            let word = if raw_word.contains("**") || raw_word.contains('`') {
                cleaned = raw_word.replace("**", "").replace('`', "");
                cleaned.as_str()
            } else {
                raw_word
            };
            if word.is_empty() {
                continue;
            }
            let word = crate::typography::fit(word, SIZE, font, width);
            let word_width = measure_text(&word, SIZE, font);
            let longer_width = if line.is_empty() {
                word_width
            } else {
                line_width + space + word_width
            };
            if longer_width <= width {
                if !line.is_empty() {
                    line.push(' ');
                }
                line.push_str(&word);
                line_width = longer_width;
            } else {
                lines.push(std::mem::replace(&mut line, word));
                line_width = word_width;
                if lines.len() > MAX_LINES {
                    break 'outer;
                }
            }
        }
        if !line.is_empty() {
            lines.push(line);
            if lines.len() > MAX_LINES {
                break;
            }
        }
    }
    if lines.len() > MAX_LINES {
        lines.truncate(MAX_LINES);
        if let Some(last) = lines.last_mut() {
            *last = format!("{}…", crate::typography::fit(last, SIZE, font, width - SIZE).trim_end_matches('…'));
        }
    }
    lines
}

#[test]
fn answers_wrap_within_the_width_and_long_ones_end_with_an_ellipsis() {
    let font = inter(true);
    let lines = wrap("The **total** is 42.\n\nIt adds `6` sevens.", font, 400.);
    assert_eq!(lines, ["The total is 42.", "It adds 6 sevens."]);
    let long = wrap(&"several words that need wrapping ".repeat(80), font, 400.);
    assert_eq!(long.len(), MAX_LINES);
    assert!(long.last().unwrap().ends_with('…'));
    assert!(long.iter().all(|l| measure_text(l, SIZE, font) <= 400.));
    assert!(wrap("  ", font, 400.).is_empty());
    assert!(reading_time("42") >= Duration::from_secs(8));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_the_answer_resets_word_pacing() {
        let spot = Spot { x: 0, y: 0, width: 400., light: false, busy: false };
        let now = Instant::now();
        let mut shown = Shown {
            text: "first answer here".into(),
            lines: wrap("first answer here", inter(true), spot.width),
            stay: None,
            words: 3,
            wrote: now,
            pixmap: blank(spot.width, 4).unwrap(),
            room: 4,
            spot,
            unsettled: false,
            checked: now,
            since: now,
            end: None,
        };
        // Continuation keeps the written count.
        shown.update("first answer here now".into(), None);
        assert_eq!(shown.words, 3);
        // A different answer restarts pacing from zero.
        shown.update("completely different reply".into(), Some(Duration::from_secs(8)));
        assert_eq!(shown.words, 0);
        assert!(shown.end.is_none(), "stay starts only once written out");
    }

    #[test]
    fn burst_coalesces_to_last_message_and_keeps_clear_semantics() {
        let part = |t: &str| Message::Part(t.into());
        // Stale prefixes dropped; only the newest full text survives.
        let (last, cleared) = coalesce_burst(part("a"), [part("ab"), part("abc")].into_iter());
        assert_eq!(last, part("abc"));
        assert!(!cleared);
        // Clear before a new answer still resets dismissed state.
        let (last, cleared) = coalesce_burst(Message::Clear, [part("new")].into_iter());
        assert_eq!(last, part("new"));
        assert!(cleared);
        // Trailing Clear is the message itself, not a side reset.
        let (last, cleared) = coalesce_burst(part("old"), [Message::Clear].into_iter());
        assert_eq!(last, Message::Clear);
        assert!(!cleared);
        let (last, cleared) = coalesce_burst(part("only"), std::iter::empty());
        assert_eq!(last, part("only"));
        assert!(!cleared);
    }
}
