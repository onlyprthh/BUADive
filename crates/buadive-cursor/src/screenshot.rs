use anyhow::{anyhow, Context, Result};
use base64::Engine;
use image::{ImageBuffer, Rgb, Rgba};
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::path::PathBuf;
#[cfg(windows)]
#[path = "screenshot/windows.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "screenshot/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "screenshot/linux.rs"]
mod platform;

pub(crate) use platform::{capture_scaled_bgra, foreground_hwnd, primary_screen, window_rect};
#[cfg(target_os = "macos")]
pub use platform::{can_record_screen, request_screen_recording};
#[cfg(target_os = "macos")]
pub(crate) use platform::{capture_without, display_at, display_with_id_at, usable_screen_at};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenResolution {
    /// 170x96 max — ultra-tiny instant layout check (~2-4 KB JPEG)
    P96,
    /// 256x144 max — lightning-fast coarse scene & panel locator (~4-8 KB JPEG)
    P144,
    /// 426x240 max — fast default visual fallback (~10-18 KB JPEG)
    P240,
    /// 640x360 max — sharp buttons/menus/medium text (~18-32 KB JPEG)
    P360,
    /// 854x480 max — detailed inspection (~32-55 KB JPEG)
    P480,
    /// 1280x720 max — fine small text & dense icons (~65-110 KB JPEG)
    P720,
}

impl ScreenResolution {
    pub fn from_str_loose(s: &str) -> Self {
        let low = s.trim().to_ascii_lowercase();
        let digits: String = low.chars().filter(|c| c.is_ascii_digit()).collect();
        if let Ok(h) = digits.parse::<u32>() {
            return match h {
                0..=110 => ScreenResolution::P96,
                111..=180 => ScreenResolution::P144,
                181..=290 => ScreenResolution::P240,
                291..=410 => ScreenResolution::P360,
                411..=580 => ScreenResolution::P480,
                _ => ScreenResolution::P720,
            };
        }
        match low.as_str() {
            "tiny" | "micro" | "lowest" => ScreenResolution::P96,
            "low" | "fast" | "ultra_fast" => ScreenResolution::P144,
            "small" => ScreenResolution::P240,
            "medium" | "med" => ScreenResolution::P360,
            "hd" | "high" => ScreenResolution::P720,
            _ => ScreenResolution::P240,
        }
    }

    pub fn max_dims(&self) -> (u32, u32) {
        match self {
            ScreenResolution::P96 => (170, 96),
            ScreenResolution::P144 => (256, 144),
            ScreenResolution::P240 => (426, 240),
            ScreenResolution::P360 => (640, 360),
            ScreenResolution::P480 => (854, 480),
            ScreenResolution::P720 => (1280, 720),
        }
    }

    pub fn jpeg_quality(&self) -> u8 {
        match self {
            ScreenResolution::P96 => 64,
            ScreenResolution::P144 => 68,
            ScreenResolution::P240 => 72,
            ScreenResolution::P360 => 75,
            ScreenResolution::P480 => 78,
            ScreenResolution::P720 => 84,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ScreenResolution::P96 => "96p",
            ScreenResolution::P144 => "144p",
            ScreenResolution::P240 => "240p",
            ScreenResolution::P360 => "360p",
            ScreenResolution::P480 => "480p",
            ScreenResolution::P720 => "720p",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotScope {
    Screen,
    Window,
    Region {
        left: i32,
        top: i32,
        width: i32,
        height: i32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnippetResult {
    pub screenshot: ScreenshotResult,
    pub copied_to_clipboard: bool,
    pub saved_path: Option<String>,
    /// Partial-failure honesty: a hi-res leg (capture / PNG save /
    /// clipboard copy) that failed after the model shot succeeded
    /// is named here instead of discarding the whole result in an
    /// `Err`. Empty when every requested leg succeeded. Callers
    /// surfacing tool output must include these — a silent warning
    /// is the same lie as a silent cap.
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenshotResult {
    /// Ephemeral, unannotated pixels for comparing successive input batches.
    /// Present on every platform: visual-progress proof must not be a
    /// Linux-only capability. Derived from the captured pixels before
    /// any Set-of-Mark/annotate stamping, so badges never read as
    /// screen change.
    #[serde(skip)]
    pub progress_frame: Option<crate::LumaFrame>,
    /// Window the pixels were resolved from, when known. `None` means
    /// a desktop/region capture or a window-scope fallback — a caller
    /// holding element ids for a specific window must not stamp them
    /// onto a shot whose `hwnd` does not match (see the `_bound`
    /// capture variants, which enforce this at capture time).
    #[serde(default)]
    pub hwnd: Option<isize>,
    /// Process-wide monotonic capture sequence, shared with CV frames.
    #[serde(default)]
    pub seq: u64,
    /// Capture instant for freshness checks; not serialised.
    #[serde(skip)]
    pub captured_at: Option<std::time::Instant>,
    pub mime_type: String,
    pub base64_data: String,
    pub resolution: String,
    pub img_width: u32,
    pub img_height: u32,
    pub orig_left: i32,
    pub orig_top: i32,
    pub orig_width: i32,
    pub orig_height: i32,
    pub size_bytes: usize,
    /// Annotate outlines actually drawn vs visible rects omitted by
    /// the [`MAX_ANNOTATE_RECTS`] cap. `omitted > 0` must reach the
    /// model: outlines it cannot see are not evidence a control is
    /// absent. Off-screen/invalid rects count as neither.
    #[serde(default)]
    pub annotate_rects_drawn: usize,
    #[serde(default)]
    pub annotate_rects_omitted: usize,
}

/// Cap on cyan annotate outlines per screenshot. Selection spends
/// slots only on rects that intersect the capture (see
/// [`select_annotate_bounds`]); visible rects past the cap are
/// counted in `annotate_rects_omitted`, never silently dropped.
pub const MAX_ANNOTATE_RECTS: usize = 40;

fn progress_frame(
    bgra: &[u8],
    width: u32,
    height: u32,
    hwnd: Option<isize>,
    bounds: (i32, i32, i32, i32),
    captured_at: std::time::Instant,
    seq: u64,
) -> crate::LumaFrame {
    use crate::cv_watch::{CV_H, CV_W};
    let (w, h) = (width.max(1) as usize, height.max(1) as usize);
    let mut luma = Vec::with_capacity(CV_W * CV_H);
    for row in 0..CV_H {
        let y = ((2 * row + 1) * h / (2 * CV_H)).min(h - 1);
        for col in 0..CV_W {
            let x = ((2 * col + 1) * w / (2 * CV_W)).min(w - 1);
            // Callers validate the buffer length; `get` keeps a short
            // platform buffer from panicking the perception path.
            let p = bgra.get(4 * (y * w + x)..4 * (y * w + x) + 3);
            luma.push(match p {
                Some(p) => ((77 * p[2] as u32 + 150 * p[1] as u32 + 29 * p[0] as u32) >> 8) as u8,
                None => 0,
            });
        }
    }
    crate::LumaFrame::from_luma_at(hwnd.unwrap_or(0), bounds, luma, captured_at, seq)
}

impl ScreenshotResult {
    pub fn age(&self) -> Option<std::time::Duration> {
        self.captured_at.map(|t| t.elapsed())
    }

    /// A shot with no capture instant (deserialised, hand-built) is
    /// never fresh: its age is unknown, not zero.
    pub fn is_fresh(&self, max_age: std::time::Duration) -> bool {
        self.age().is_some_and(|age| age <= max_age)
    }
}

/// Reject a capture whose resolved window is not the window the
/// caller's element ids / candidates belong to. Stamping one window's
/// candidates onto another window's pixels is how duplicate close
/// buttons get confused: the badge lands on a real but wrong `X`.
fn validate_expected_hwnd(expected: Option<isize>, resolved: Option<isize>) -> Result<()> {
    match expected.filter(|&h| h != 0) {
        Some(h) if resolved != Some(h) => Err(anyhow!(
            "stale target: expected window {h}, capture resolved to {resolved:?}"
        )),
        _ => Ok(()),
    }
}

/// What window identity a capture may claim, decided once at resolve
/// time from the scope, the resolved foreground, the caller's bound
/// window and whether SoM badges will be stamped on the pixels.
///
/// Screen/region pixels are desktop pixels: the resolve-time
/// foreground is not their owner, and reporting it mislabels them
/// the moment focus moves before the capture lands. They claim no
/// identity (`Desktop`) unless the caller bound the capture to a
/// window or badges from that window's snapshot will be stamped on
/// them — then that window must still be foreground after the
/// pixels are taken (`MustHold`), or the capture is refused rather
/// than relabelled. Window scope keeps its resolved identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureIdentity {
    Desktop,
    Window(Option<isize>),
    MustHold(isize),
}

impl CaptureIdentity {
    /// The `hwnd` reported on the result / progress frame.
    fn reported(self) -> Option<isize> {
        match self {
            CaptureIdentity::Desktop => None,
            CaptureIdentity::Window(hwnd) => hwnd,
            CaptureIdentity::MustHold(hwnd) => Some(hwnd),
        }
    }

    /// After the pixels are taken, a `MustHold` window must still be
    /// foreground: focus moving mid-capture means the desktop rect
    /// may show another window under this window's badges/identity.
    /// One foreground read, only on bound/badged captures (a single
    /// `GetForegroundWindow` on Windows); plain captures pay nothing.
    fn verify_still_holds(self) -> Result<()> {
        if let CaptureIdentity::MustHold(hwnd) = self {
            let now = foreground_hwnd().filter(|&h| h != 0);
            if now != Some(hwnd) {
                return Err(anyhow!(
                    "stale target: window {hwnd} lost foreground during capture (now {now:?})"
                ));
            }
        }
        Ok(())
    }
}

fn capture_identity(
    scope: ScreenshotScope,
    resolved: Option<isize>,
    bound: Option<isize>,
    badged: bool,
) -> Result<CaptureIdentity> {
    let resolved = resolved.filter(|&h| h != 0);
    validate_expected_hwnd(bound, resolved)?;
    if let Some(hwnd) = bound.filter(|&h| h != 0) {
        return Ok(CaptureIdentity::MustHold(hwnd));
    }
    if badged {
        // Badges belong to a snapshot of some window; with no
        // resolved window there is nothing they can truthfully
        // label, so refuse instead of stamping them on the desktop.
        let hwnd = resolved.ok_or_else(|| {
            anyhow!("stale target: Set-of-Mark badges with no foreground window to hold")
        })?;
        return Ok(CaptureIdentity::MustHold(hwnd));
    }
    Ok(match scope {
        ScreenshotScope::Window => CaptureIdentity::Window(resolved),
        ScreenshotScope::Screen | ScreenshotScope::Region { .. } => CaptureIdentity::Desktop,
    })
}

/// Validate capture geometry and the platform pixel buffer once, so a
/// short/oversized buffer fails as an error instead of panicking in
/// sampling or silently truncating into a corrupt image.
fn validate_bgra(bgra: &[u8], out_w: u32, out_h: u32) -> Result<()> {
    let need = out_w as usize * out_h as usize * 4;
    if bgra.len() < need {
        return Err(anyhow!(
            "capture buffer too small: {} < {need} for {out_w}x{out_h}",
            bgra.len()
        ));
    }
    Ok(())
}

fn validate_capture_dims(width: i32, height: i32) -> Result<()> {
    // 32768 covers multi-monitor virtual desktops while keeping
    // origin+size arithmetic and platform source rects sane. The
    // area cap (~4x 8K) matters separately: 32768x32768 passed the
    // per-axis check and the Windows PrintWindow fallback would try
    // to allocate a 4 GiB source bitmap for it.
    if width <= 0
        || height <= 0
        || width > 32768
        || height > 32768
        || width as i64 * height as i64 > 134_217_728
    {
        return Err(anyhow!("invalid capture dimensions {width}x{height}"));
    }
    Ok(())
}

fn fit_dimensions(orig_w: u32, orig_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if orig_w == 0 || orig_h == 0 {
        return (1, 1);
    }
    if orig_w <= max_w && orig_h <= max_h {
        return (orig_w, orig_h);
    }
    let scale = (max_w as f64 / orig_w as f64).min(max_h as f64 / orig_h as f64);
    let out_w = ((orig_w as f64 * scale).round() as u32).clamp(1, max_w);
    let out_h = ((orig_h as f64 * scale).round() as u32).clamp(1, max_h);
    (out_w, out_h)
}

/// One live observation binding a capture to its geometry and the
/// foreground window at resolve time. `capture_hwnd` is what the
/// platform capture may use (Windows `PrintWindow` fallback);
/// `resolved_hwnd` is only the resolve-time foreground — what
/// identity the capture may claim from it is `capture_identity`'s
/// call, never assumed here. They differ for screen/region captures:
/// passing the foreground window as the capture target there would
/// let a minimized window's `PrintWindow` content replace the
/// desktop rect.
struct ResolvedScope {
    capture_hwnd: Option<isize>,
    resolved_hwnd: Option<isize>,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

fn resolve_scope_bounds(scope: ScreenshotScope) -> ResolvedScope {
    // On Linux both foreground_hwnd() and window_rect() enumerate the entire
    // accessibility tree's top-level windows. Bind identity and bounds to one
    // live observation so a focus change cannot mix two different windows.
    #[cfg(target_os = "linux")]
    if scope == ScreenshotScope::Window {
        let win = buadive_uia::foreground_window();
        let rect = win.as_ref().map(|w| w.rect).filter(|r| !r.is_empty())
            .map(|r| (r.left, r.top, r.width(), r.height()));
        // Identity is only claimed when the bounds are that window's;
        // a desktop fallback must not masquerade as the window.
        let identity = rect.and(win.as_ref().map(|w| w.hwnd));
        let (left, top, width, height) = rect.unwrap_or_else(primary_screen);
        return ResolvedScope {
            capture_hwnd: identity,
            resolved_hwnd: identity,
            left,
            top,
            width,
            height,
        };
    }
    let fg = foreground_hwnd();
    let (capture_hwnd, resolved_hwnd, (left, top, width, height)) = match scope {
        ScreenshotScope::Window => match fg.and_then(|h| window_rect(h).map(|r| (h, r))) {
            Some((hwnd, rect)) => (Some(hwnd), Some(hwnd), rect),
            None => (None, None, primary_screen()),
        },
        ScreenshotScope::Screen => (
            None,
            fg,
            fg.and_then(platform::screen_of).unwrap_or_else(primary_screen),
        ),
        ScreenshotScope::Region { left, top, width, height } => {
            (None, fg, (left, top, width, height))
        }
    };
    ResolvedScope {
        capture_hwnd,
        resolved_hwnd,
        left,
        top,
        width,
        height,
    }
}

#[derive(Debug, Clone)]
pub struct RawBgraFrame {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub orig_left: i32,
    pub orig_top: i32,
    pub orig_width: i32,
    pub orig_height: i32,
    /// Window the pixels belong to, when known (see `ScreenshotResult::hwnd`).
    pub hwnd: Option<isize>,
    pub seq: u64,
    pub captured_at: std::time::Instant,
}

impl RawBgraFrame {
    pub fn is_fresh(&self, max_age: std::time::Duration) -> bool {
        self.captured_at.elapsed() <= max_age
    }
}

/// Ultra-fast raw BGRA capture (zero JPEG/base64 encoding) for local vision engines
/// (Tic-Tac-Toe, board/CV detectors) — typically ~10–25ms!
pub fn capture_raw_bgra_frame(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
) -> Result<RawBgraFrame> {
    capture_raw_bgra_frame_bound(resolution, scope, None)
}

/// Raw capture bound to an expected window identity: fails instead of
/// returning another window's pixels when focus has moved since the
/// caller's snapshot (stale-target guard for local vision engines).
pub fn capture_raw_bgra_frame_bound(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
    expected_hwnd: Option<isize>,
) -> Result<RawBgraFrame> {
    // A raw Linux crop has no HWND-based capture. Avoid re-enumerating
    // all AT-SPI windows after the game's focus check — unless the
    // caller bound the capture to a window, which needs the identity.
    #[cfg(target_os = "linux")]
    let resolved = match scope {
        ScreenshotScope::Region { left, top, width, height }
            if expected_hwnd.is_none_or(|h| h == 0) =>
        {
            ResolvedScope {
                capture_hwnd: None,
                resolved_hwnd: None,
                left,
                top,
                width,
                height,
            }
        }
        _ => resolve_scope_bounds(scope),
    };
    #[cfg(not(target_os = "linux"))]
    let resolved = resolve_scope_bounds(scope);
    let identity = capture_identity(scope, resolved.resolved_hwnd, expected_hwnd, false)?;
    validate_capture_dims(resolved.width, resolved.height)?;
    let (max_w, max_h) = resolution.max_dims();
    let (out_w, out_h) =
        fit_dimensions(resolved.width as u32, resolved.height as u32, max_w, max_h);
    // Our own agent pointer must not appear in the model's screenshot.
    let _suspend = crate::overlay::suspend_cursor_for_capture();
    // Stamp before the pixels are taken: stamping after a slow
    // capture (PrintWindow fallback) labelled old pixels fresh.
    let captured_at = std::time::Instant::now();
    let seq = crate::cv_watch::next_frame_seq();
    let bgra = capture_scaled_bgra(
        resolved.capture_hwnd,
        resolved.left,
        resolved.top,
        resolved.width,
        resolved.height,
        out_w as i32,
        out_h as i32,
    )?;
    validate_bgra(&bgra, out_w, out_h)?;
    identity.verify_still_holds()?;
    Ok(RawBgraFrame {
        bgra,
        width: out_w,
        height: out_h,
        orig_left: resolved.left,
        orig_top: resolved.top,
        orig_width: resolved.width,
        orig_height: resolved.height,
        hwnd: identity.reported(),
        seq,
        captured_at,
    })
}

/// Map a screen-space rect `(l, t, r, b)` into image pixel bounds, or
/// `None` when it does not intersect the captured area at all.
fn annotate_rect_image_bounds(
    rect: (i32, i32, i32, i32),
    origin: (i32, i32),
    scale: (f64, f64),
    out: (u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    let (rl, rt, rr, rb) = rect;
    if rr <= rl || rb <= rt || out.0 == 0 || out.1 == 0 {
        return None;
    }
    let x0 = ((rl as i64 - origin.0 as i64) as f64 * scale.0).round() as i64;
    let y0 = ((rt as i64 - origin.1 as i64) as f64 * scale.1).round() as i64;
    let x1 = ((rr as i64 - origin.0 as i64) as f64 * scale.0).round() as i64;
    let y1 = ((rb as i64 - origin.1 as i64) as f64 * scale.1).round() as i64;
    if x1 < 0 || y1 < 0 || x0 >= out.0 as i64 || y0 >= out.1 as i64 {
        return None;
    }
    // Minimum readable outline: a small target at a tiny scale
    // fraction maps to a 0-1px box and the outline vanished.
    // Expand to at least 3px per axis, shifting back inside the
    // image at the right/bottom edge instead of clipping away.
    let expand = |lo: i64, hi: i64, limit: u32| {
        let limit = limit as i64 - 1;
        let (mut lo, mut hi) = (lo.clamp(0, limit), hi.clamp(0, limit));
        if hi - lo < 2 {
            hi = (lo + 2).min(limit);
            lo = (hi - 2).max(0);
        }
        (lo as u32, hi as u32)
    };
    let (x0, x1) = expand(x0, x1, out.0);
    let (y0, y1) = expand(y0, y1, out.1);
    Some((x0, y0, x1, y1))
}

/// Choose which annotate rects get outlines: caller order (snapshot
/// order = relevance order), but only rects that intersect the
/// capture consume a slot. The old `take(40)` let off-screen rects
/// burn slots and then silently dropped visible outlines past them.
/// Returns `(bounds to draw, visible rects omitted by the cap)`.
/// Pure arithmetic over the input; allocates only the <=40 bounds.
fn select_annotate_bounds(
    rects: &[(i32, i32, i32, i32)],
    origin: (i32, i32),
    scale: (f64, f64),
    out: (u32, u32),
) -> (Vec<(u32, u32, u32, u32)>, usize) {
    let mut bounds = Vec::with_capacity(rects.len().min(MAX_ANNOTATE_RECTS));
    let mut omitted = 0usize;
    for &rect in rects {
        let Some(b) = annotate_rect_image_bounds(rect, origin, scale, out) else {
            continue;
        };
        // A bound too small to outline (sub-3px image) is visible
        // but undrawable: count it, don't claim it drawn.
        if b.2 <= b.0 + 1 || b.3 <= b.1 + 1 {
            omitted += 1;
        } else if bounds.contains(&b) {
            // Exact duplicate outline (same control exposed twice):
            // already drawn, so neither a second slot nor an
            // omission — duplicates burning slots pushed distinct
            // visible rects past the cap.
            continue;
        } else if bounds.len() < MAX_ANNOTATE_RECTS {
            bounds.push(b);
        } else {
            omitted += 1;
        }
    }
    (bounds, omitted)
}

/// Ultra-fast pure-Rust screenshot (96p / 144p / 240p / 360p / 480p / 720p JPEG).
pub fn capture_screenshot(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
    annotate_rects: &[(i32, i32, i32, i32)],
) -> Result<ScreenshotResult> {
    let (shot, _) = capture_screenshot_with_som(resolution, scope, annotate_rects, &[])?;
    Ok(shot)
}

/// Screenshot bound to an expected window identity. When the caller's
/// annotate rects / element ids belong to a snapshot of window `h`,
/// pass `Some(h)`: if focus has moved, this fails fast instead of
/// returning another window's pixels with the old window's rects
/// drawn on them.
pub fn capture_screenshot_bound(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
    annotate_rects: &[(i32, i32, i32, i32)],
    expected_hwnd: Option<isize>,
) -> Result<ScreenshotResult> {
    let (shot, _) =
        capture_screenshot_with_som_bound(resolution, scope, annotate_rects, &[], expected_hwnd)?;
    Ok(shot)
}

/// Single-pass ultra-fast screenshot with optional in-memory Set-of-Mark `#1..#48` stamping.
/// Stamps badges directly onto the raw frame BEFORE JPEG encoding ONCE (eliminating redundant
/// JPEG encode -> base64 -> decode -> JPEG decode -> re-encode for a 4-6x speedup!).
pub fn capture_screenshot_with_som(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
    annotate_rects: &[(i32, i32, i32, i32)],
    som_candidates: &[crate::som::SomCandidate],
) -> Result<(ScreenshotResult, Vec<crate::som::SomCandidate>)> {
    capture_screenshot_with_som_bound(resolution, scope, annotate_rects, som_candidates, None)
}

/// Set-of-Mark screenshot bound to the window the candidates belong
/// to. Candidates are element rects from a snapshot; stamping them
/// onto a different window's pixels puts badges on real but wrong
/// controls (the duplicate close-button confusion). Bound capture
/// refuses that instead of producing a confidently wrong image.
pub fn capture_screenshot_with_som_bound(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
    annotate_rects: &[(i32, i32, i32, i32)],
    som_candidates: &[crate::som::SomCandidate],
    expected_hwnd: Option<isize>,
) -> Result<(ScreenshotResult, Vec<crate::som::SomCandidate>)> {
    let resolved = resolve_scope_bounds(scope);
    let identity = capture_identity(
        scope,
        resolved.resolved_hwnd,
        expected_hwnd,
        !som_candidates.is_empty(),
    )?;
    capture_resolved(resolution, &resolved, identity, annotate_rects, som_candidates)
}

fn capture_resolved(
    resolution: ScreenResolution,
    resolved: &ResolvedScope,
    identity: CaptureIdentity,
    annotate_rects: &[(i32, i32, i32, i32)],
    som_candidates: &[crate::som::SomCandidate],
) -> Result<(ScreenshotResult, Vec<crate::som::SomCandidate>)> {
    let (left, top, width, height) = (resolved.left, resolved.top, resolved.width, resolved.height);
    validate_capture_dims(width, height)?;

    let (max_w, max_h) = resolution.max_dims();
    let (out_w, out_h) = fit_dimensions(width as u32, height as u32, max_w, max_h);

    // Our own agent pointer must not appear in the model's screenshot.
    let _suspend = crate::overlay::suspend_cursor_for_capture();
    // Stamp before the pixels are taken (see raw capture): a slow
    // capture must not label old pixels with a fresh instant, and
    // the progress frame shares this capture's identity.
    let captured_at = std::time::Instant::now();
    let seq = crate::cv_watch::next_frame_seq();
    let bgra = capture_scaled_bgra(
        resolved.capture_hwnd,
        left,
        top,
        width,
        height,
        out_w as i32,
        out_h as i32,
    )?;
    validate_bgra(&bgra, out_w, out_h)?;
    // Refuse before any badge is stamped or identity reported: a
    // bound/badged window that lost foreground mid-capture means
    // these desktop pixels may be another window's.
    identity.verify_still_holds()?;
    // Progress frame from the unstamped pixels, before the SoM path
    // consumes the capture buffer.
    let progress = progress_frame(
        &bgra,
        out_w,
        out_h,
        identity.reported(),
        (left, top, width, height),
        captured_at,
        seq,
    );

    let (mut rgb, kept_som) = if !som_candidates.is_empty() {
        // Swap B/R in place and reuse the capture buffer as the
        // pixmap: no second full-frame allocation + copy.
        let mut rgba = bgra;
        rgba.truncate((out_w * out_h * 4) as usize);
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        let size = tiny_skia::IntSize::from_wh(out_w, out_h)
            .ok_or_else(|| anyhow!("invalid Set-of-Mark size"))?;
        let mut pixmap = tiny_skia::Pixmap::from_vec(rgba, size)
            .ok_or_else(|| anyhow!("failed to allocate Set-of-Mark pixmap"))?;
        let kept = crate::som::stamp_set_of_mark_on_pixmap(
            &mut pixmap,
            (left, top),
            (width as u32, height as u32),
            som_candidates,
        );
        let mut rgb_bytes = vec![0u8; (out_w * out_h * 3) as usize];
        for (src, dst) in pixmap.data().chunks_exact(4).zip(rgb_bytes.chunks_exact_mut(3)) {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        }
        let img = ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(out_w, out_h, rgb_bytes)
            .ok_or_else(|| anyhow!("failed to build RGB image buffer"))?;
        (img, kept)
    } else {
        let mut rgb_bytes = vec![0u8; (out_w * out_h * 3) as usize];
        for (src, dst) in bgra.chunks_exact(4).zip(rgb_bytes.chunks_exact_mut(3)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
        }
        let img = ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(out_w, out_h, rgb_bytes)
            .ok_or_else(|| anyhow!("failed to build RGB image buffer"))?;
        (img, Vec::new())
    };

    // Optional lightweight cyan outlines directly in target coordinates (O(perimeter), ~0ms!)
    let (annotate_bounds, annotate_rects_omitted) = if annotate_rects.is_empty() {
        (Vec::new(), 0)
    } else {
        select_annotate_bounds(
            annotate_rects,
            (left, top),
            (out_w as f64 / width as f64, out_h as f64 / height as f64),
            (out_w, out_h),
        )
    };
    let annotate_rects_drawn = annotate_bounds.len();
    {
        let cyan = Rgb([0, 210, 255]);
        for (x0, y0, x1, y1) in annotate_bounds {
            for x in x0..=x1 {
                rgb.put_pixel(x, y0, cyan);
                rgb.put_pixel(x, y1, cyan);
            }
            for y in y0..=y1 {
                rgb.put_pixel(x0, y, cyan);
                rgb.put_pixel(x1, y, cyan);
            }
        }
    }

    let mut buf = Cursor::new(Vec::with_capacity((out_w * out_h / 4).max(4096) as usize));
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, resolution.jpeg_quality());
    enc.encode_image(&rgb)?;

    let bytes = buf.into_inner();
    let size_bytes = bytes.len();
    let base64_data = base64::engine::general_purpose::STANDARD.encode(&bytes);

    Ok((
        ScreenshotResult {
            progress_frame: Some(progress),
            hwnd: identity.reported(),
            seq,
            captured_at: Some(captured_at),
            mime_type: "image/jpeg".to_string(),
            base64_data,
            resolution: resolution.label().to_string(),
            img_width: out_w,
            img_height: out_h,
            orig_left: left,
            orig_top: top,
            orig_width: width,
            orig_height: height,
            size_bytes,
            annotate_rects_drawn,
            annotate_rects_omitted,
        },
        kept_som,
    ))
}

/// Captures a cropped region / window / screen snippet: returns a compact JPEG `ScreenshotResult`
/// for the LLM AND optionally copies a crisp native-res (up to 1920x1080) RGBA image straight to
/// the Windows clipboard and/or saves a PNG file to disk.
pub fn capture_snippet(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
    copy_to_clipboard: bool,
    save_path: Option<&str>,
) -> Result<SnippetResult> {
    capture_snippet_sized(resolution, scope, copy_to_clipboard, save_path, 1920)
}

/// Captures a cropped region / window / screen snippet with a configurable clipboard/PNG max
/// dimension (`max_dim`, e.g. 720–900 for clean side-by-side whiteboard pasting or 1920 for HD).
pub fn capture_snippet_sized(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
    copy_to_clipboard: bool,
    save_path: Option<&str>,
    max_dim: u32,
) -> Result<SnippetResult> {
    capture_snippet_sized_bound(resolution, scope, copy_to_clipboard, save_path, max_dim, None)
}

/// Snippet bound to an expected window identity (see
/// `capture_screenshot_bound`): the model shot, the clipboard image
/// and the saved PNG must all be the window the caller's snapshot
/// describes, never a window focus moved to in between.
pub fn capture_snippet_bound(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
    copy_to_clipboard: bool,
    save_path: Option<&str>,
    expected_hwnd: Option<isize>,
) -> Result<SnippetResult> {
    capture_snippet_sized_bound(resolution, scope, copy_to_clipboard, save_path, 1920, expected_hwnd)
}

pub fn capture_snippet_sized_bound(
    resolution: ScreenResolution,
    scope: ScreenshotScope,
    copy_to_clipboard: bool,
    save_path: Option<&str>,
    max_dim: u32,
    expected_hwnd: Option<isize>,
) -> Result<SnippetResult> {
    // Hold suspension across both captures so the pointer does not
    // flicker back between the model shot and the hi-res shot.
    let _suspend = crate::overlay::suspend_cursor_for_capture();
    // Resolve scope once: the hi-res clipboard/PNG capture must cover
    // the exact geometry the model shot reported. Re-resolving between
    // captures let a focus/move change silently shift the hi-res image
    // to a different window than the JPEG the model reasoned about,
    // and paid a second window enumeration for the privilege.
    let resolved = resolve_scope_bounds(scope);
    let identity = capture_identity(scope, resolved.resolved_hwnd, expected_hwnd, false)?;
    let (screenshot, _) = capture_resolved(resolution, &resolved, identity, &[], &[])?;
    let mut copied_to_clipboard = false;
    let mut saved_path: Option<String> = None;
    let mut warnings: Vec<String> = Vec::new();
    let save_target = save_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if copy_to_clipboard || save_target.is_some() {
        // The model shot already succeeded: a hi-res failure must
        // not discard it. Each leg reports into `warnings` and the
        // caller still gets the screenshot plus whatever succeeded.
        let hi_res = (|| -> Result<(u32, u32, Vec<u8>)> {
            let (left, top, width, height) =
                (resolved.left, resolved.top, resolved.width, resolved.height);
            let cap_w = max_dim.clamp(200, 1920);
            let cap_h = ((cap_w as u64 * 9) / 16).max(cap_w as u64 * 3 / 4).min(1080) as u32;
            let (hi_w, hi_h) = fit_dimensions(width as u32, height as u32, cap_w, cap_h.max(cap_w));
            let bgra = capture_scaled_bgra(
                resolved.capture_hwnd,
                left,
                top,
                width,
                height,
                hi_w as i32,
                hi_h as i32,
            )?;
            validate_bgra(&bgra, hi_w, hi_h)?;
            // The hi-res shot is a second capture: a bound window must
            // hold through it too, or clipboard/PNG would carry another
            // window than the model shot reported.
            identity.verify_still_holds()?;
            // In-place B/R swap reusing the capture buffer.
            let mut rgba = bgra;
            rgba.truncate((hi_w * hi_h * 4) as usize);
            for px in rgba.chunks_exact_mut(4) {
                px.swap(0, 2);
                px[3] = 255;
            }
            Ok((hi_w, hi_h, rgba))
        })();
        match hi_res {
            Err(e) => warnings.push(format!(
                "hi-res snippet capture failed ({e:#}); model screenshot returned, \
                 nothing copied or saved."
            )),
            Ok((hi_w, hi_h, mut rgba)) => {
                // Clone the full frame only when both legs need it.
                let png_rgba = if save_target.is_some() {
                    if copy_to_clipboard {
                        rgba.clone()
                    } else {
                        std::mem::take(&mut rgba)
                    }
                } else {
                    Vec::new()
                };
                let save_leg = save_target.map(|raw_path| {
                    move || -> Result<String> {
                        let path: PathBuf = if raw_path.eq_ignore_ascii_case("auto") {
                            let dir = buadive_core::paths::config_root()
                                .join("BUADive-Computer")
                                .join("snippets");
                            let _ = std::fs::create_dir_all(&dir);
                            let ts = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis())
                                .unwrap_or(0);
                            // Millisecond names collide on rapid
                            // successive snippets, silently
                            // overwriting the previous save.
                            static SEQ: std::sync::atomic::AtomicU64 =
                                std::sync::atomic::AtomicU64::new(0);
                            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            dir.join(format!("snippet-{ts}-{seq}.png"))
                        } else {
                            let p = PathBuf::from(&raw_path);
                            if let Some(parent) = p.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            p
                        };
                        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
                            ImageBuffer::from_raw(hi_w, hi_h, png_rgba)
                                .ok_or_else(|| anyhow!("failed to build snippet PNG buffer"))?;
                        if let Err(e) = img.save(&path) {
                            // A failed encode/write leaves a partial
                            // PNG at the reported path; remove it so
                            // "save failed" never leaves a corrupt
                            // file a later step reads as the snippet.
                            let _ = std::fs::remove_file(&path);
                            return Err(e).with_context(|| {
                                format!("failed to save snippet PNG to {}", path.display())
                            });
                        }
                        Ok(path.to_string_lossy().to_string())
                    }
                });
                let copy_leg = copy_to_clipboard.then(|| {
                    move || {
                        crate::clipboard::clipboard_write_image_rgba(
                            hi_w as usize,
                            hi_h as usize,
                            rgba,
                        )
                    }
                });
                let (saved, copied, leg_warnings) = run_snippet_legs(save_leg, copy_leg);
                saved_path = saved;
                copied_to_clipboard = copied;
                warnings.extend(leg_warnings);
            }
        }
    }

    Ok(SnippetResult {
        screenshot,
        copied_to_clipboard,
        saved_path,
        warnings,
    })
}

/// Run the snippet's independent hi-res legs. Neither leg blocks
/// the other (a failed PNG save must not skip the clipboard copy),
/// and every failure becomes a warning naming what did succeed —
/// in particular a saved PNG is named do-not-re-save, so a retry
/// does not save a second copy.
fn run_snippet_legs<S, C>(
    save: Option<S>,
    copy: Option<C>,
) -> (Option<String>, bool, Vec<String>)
where
    S: FnOnce() -> Result<String>,
    C: FnOnce() -> Result<()>,
{
    let mut warnings = Vec::new();
    let saved_path = match save {
        Some(leg) => match leg() {
            Ok(path) => Some(path),
            Err(e) => {
                warnings.push(format!("snippet PNG save failed: {e:#}"));
                None
            }
        },
        None => None,
    };
    let copied = match copy {
        Some(leg) => match leg() {
            Ok(()) => true,
            Err(e) => {
                warnings.push(match &saved_path {
                    Some(path) => format!(
                        "snippet PNG already saved to {path}, but copying it to the \
                         clipboard failed; do not re-save. Cause: {e:#}"
                    ),
                    None => format!("snippet clipboard copy failed: {e:#}"),
                });
                false
            }
        },
        None => false,
    };
    (saved_path, copied, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sub_480p_resolutions_and_preserves_aspect_ratio() {
        assert_eq!(ScreenResolution::from_str_loose("96p"), ScreenResolution::P96);
        assert_eq!(ScreenResolution::from_str_loose("144p"), ScreenResolution::P144);
        assert_eq!(ScreenResolution::from_str_loose("120"), ScreenResolution::P144);
        assert_eq!(ScreenResolution::from_str_loose("240p"), ScreenResolution::P240);
        assert_eq!(ScreenResolution::from_str_loose("360p"), ScreenResolution::P360);
        assert_eq!(ScreenResolution::from_str_loose("480p"), ScreenResolution::P480);
        assert_eq!(ScreenResolution::from_str_loose("720p"), ScreenResolution::P720);

        let (w, h) = fit_dimensions(3862, 2110, 256, 144);
        assert!(w <= 256 && h <= 144 && w >= 240);
    }

    #[test]
    fn bound_capture_refuses_a_different_window() {
        assert!(validate_expected_hwnd(None, Some(7)).is_ok());
        assert!(validate_expected_hwnd(Some(0), None).is_ok());
        assert!(validate_expected_hwnd(Some(7), Some(7)).is_ok());
        // Focus moved / desktop fallback: never stamp the old window's
        // candidates onto these pixels.
        assert!(validate_expected_hwnd(Some(7), Some(9)).is_err());
        assert!(validate_expected_hwnd(Some(7), None).is_err());
    }

    #[test]
    fn screen_and_region_captures_claim_no_window_identity_unless_bound_or_badged() {
        let region = ScreenshotScope::Region { left: 0, top: 0, width: 100, height: 100 };
        // Plain desktop pixels are not the foreground window's pixels:
        // reporting the resolve-time foreground mislabels them the
        // moment focus moves before the capture lands.
        for scope in [ScreenshotScope::Screen, region] {
            assert_eq!(
                capture_identity(scope, Some(7), None, false).unwrap(),
                CaptureIdentity::Desktop
            );
            assert_eq!(
                capture_identity(scope, Some(7), None, false).unwrap().reported(),
                None
            );
            // Bound to a window, or carrying that window's badges:
            // identity must still hold at capture time.
            assert_eq!(
                capture_identity(scope, Some(7), Some(7), false).unwrap(),
                CaptureIdentity::MustHold(7)
            );
            assert_eq!(
                capture_identity(scope, Some(7), None, true).unwrap(),
                CaptureIdentity::MustHold(7)
            );
            // Focus already moved at resolve: refuse, never relabel.
            assert!(capture_identity(scope, Some(9), Some(7), false).is_err());
            // Badges with no window identity at all: refuse.
            assert!(capture_identity(scope, None, None, true).is_err());
        }
        // Window scope keeps its resolved identity; bound/badged
        // window captures must hold it through the capture.
        assert_eq!(
            capture_identity(ScreenshotScope::Window, Some(7), None, false).unwrap(),
            CaptureIdentity::Window(Some(7))
        );
        assert_eq!(
            capture_identity(ScreenshotScope::Window, Some(7), None, true).unwrap(),
            CaptureIdentity::MustHold(7)
        );
        assert!(capture_identity(ScreenshotScope::Window, None, Some(7), false).is_err());
    }

    #[test]
    fn annotate_rects_outside_the_capture_are_not_edge_drawn() {
        let scale = (0.5, 0.5);
        let out = (640, 360);
        // Fully left of the capture origin: no outline at the edge.
        assert_eq!(
            annotate_rect_image_bounds((-500, 10, -400, 60), (0, 0), scale, out),
            None
        );
        // Fully below.
        assert_eq!(
            annotate_rect_image_bounds((10, 900, 100, 960), (0, 0), scale, out),
            None
        );
        // Partially visible: clamped to the visible part only.
        assert_eq!(
            annotate_rect_image_bounds((-40, 20, 80, 100), (0, 0), scale, out),
            Some((0, 10, 40, 50))
        );
        // Duplicate outlines consume one slot and count as drawn,
        // not omitted: 50 copies of one rect + 1 distinct rect all
        // fit under the cap with zero omissions.
        let mut rects = vec![(0, 0, 100, 100); 50];
        rects.push((200, 200, 300, 300));
        let (bounds, omitted) = select_annotate_bounds(&rects, (0, 0), scale, out);
        assert_eq!(bounds.len(), 2);
        assert_eq!(omitted, 0);
        // Inverted rect: nothing.
        assert_eq!(
            annotate_rect_image_bounds((100, 100, 50, 50), (0, 0), scale, out),
            None
        );
        // A small target at an odd scale fraction (16px icon in a
        // 96p shot, scale ~0.089) maps to a 1px box: the old
        // bounds made the outline vanish entirely. It must expand
        // to a readable minimum box around the mapped point, and
        // stay inside the image at the right/bottom edge.
        let (x0, y0, x1, y1) =
            annotate_rect_image_bounds((100, 100, 116, 116), (0, 0), (170.0 / 1920.0, 96.0 / 1080.0), out).unwrap();
        assert!(x1 >= x0 + 2 && y1 >= y0 + 2, "minimum outline box: {x0},{y0}..{x1},{y1}");
        let (x0, y0, x1, y1) =
            annotate_rect_image_bounds((1904, 1064, 1920, 1080), (0, 0), (1.0 / 3.0, 1.0 / 3.0), out)
                .unwrap();
        assert!(x1 < out.0 && y1 < out.1 && x1 >= x0 + 2 && y1 >= y0 + 2, "edge box {x0},{y0}..{x1},{y1}");
    }

    #[test]
    fn annotate_selection_spends_slots_only_on_visible_rects_and_counts_omitted() {
        // 20 off-screen rects used to burn half the 40 slots before
        // being skipped, silently dropping visible outlines.
        let mut rects: Vec<(i32, i32, i32, i32)> =
            (0..20).map(|i| (-500 - i * 10, 0, -400 - i * 10, 50)).collect();
        rects.extend((0..30).map(|i| (i * 20, 0, i * 20 + 10, 50)));
        let (bounds, omitted) = select_annotate_bounds(&rects, (0, 0), (1.0, 1.0), (1280, 720));
        assert_eq!(bounds.len(), 30);
        assert_eq!(omitted, 0);
        // Past the cap, omission is counted, never silent.
        let many: Vec<(i32, i32, i32, i32)> =
            (0..55).map(|i| (i * 20, 0, i * 20 + 10, 50)).collect();
        let (bounds, omitted) = select_annotate_bounds(&many, (0, 0), (1.0, 1.0), (1280, 720));
        assert_eq!(bounds.len(), MAX_ANNOTATE_RECTS);
        assert_eq!(omitted, 15);
    }

    #[test]
    fn snippet_legs_report_partial_success_instead_of_discarding_it() {
        // Save succeeds, clipboard fails: the saved PNG is reported
        // (and named as do-not-re-save), not lost inside an Err.
        let (saved, copied, warnings) = run_snippet_legs(
            Some(|| Ok("C:/tmp/snip.png".to_string())),
            Some(|| Err(anyhow!("clipboard busy"))),
        );
        assert_eq!(saved.as_deref(), Some("C:/tmp/snip.png"));
        assert!(!copied);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("do not re-save"), "{}", warnings[0]);
        // Save fails, clipboard succeeds: copy still happens.
        let (saved, copied, warnings) = run_snippet_legs(
            Some(|| Err(anyhow!("disk full"))),
            Some(|| Ok(())),
        );
        assert!(saved.is_none() && copied);
        assert_eq!(warnings.len(), 1);
        // Both fail: both warnings, nothing claimed.
        let (saved, copied, warnings) = run_snippet_legs(
            Some(|| Err(anyhow!("disk full"))),
            Some(|| Err(anyhow!("clipboard busy"))),
        );
        assert!(saved.is_none() && !copied);
        assert_eq!(warnings.len(), 2);
    }

    #[test]
    fn progress_frame_and_buffer_validation_are_safe() {
        // Short platform buffer: error, not panic/truncation.
        assert!(validate_bgra(&[0u8; 100], 640, 360).is_err());
        assert!(validate_bgra(&vec![0u8; 640 * 360 * 4], 640, 360).is_ok());
        assert!(validate_capture_dims(0, 100).is_err());
        assert!(validate_capture_dims(100_000, 100).is_err());
        assert!(validate_capture_dims(32768, 32768).is_err(), "area cap");
        assert!(validate_capture_dims(30720, 4320).is_ok(), "quad 8K row");
        assert!(validate_capture_dims(7680, 4320).is_ok(), "8K");
        assert!(validate_capture_dims(1, 1).is_ok());
        assert!(validate_capture_dims(-1920, 1080).is_err());
        assert!(validate_capture_dims(1920, 1080).is_ok());
        // Tiny capture still yields a full CV grid with identity.
        let bgra = vec![200u8; 4 * 4 * 4];
        let stamp = std::time::Instant::now();
        let frame = progress_frame(&bgra, 4, 4, Some(42), (10, 20, 800, 600), stamp, 99);
        assert_eq!(frame.hwnd, 42);
        assert_eq!(frame.bounds, (10, 20, 800, 600));
        assert_eq!(frame.luma.len(), crate::cv_watch::CV_W * crate::cv_watch::CV_H);
        assert!(frame.luma.iter().all(|&v| v == 200));
        // Same observation as the screenshot: same instant, same seq.
        assert_eq!(frame.captured_at, stamp);
        assert_eq!(frame.seq, 99);
    }
}

/// Detect a blank Paint canvas in an already captured preview. Require near-solid
/// white interior and nonwhite margins so we never recenter edits to an existing scene.
impl ScreenshotResult {
    pub fn blank_paper(&self) -> Option<[i32; 4]> {
        let bytes = base64::engine::general_purpose::STANDARD.decode(&self.base64_data).ok()?;
        let pixels = image::load_from_memory(&bytes).ok()?.to_rgb8();
        let (w, h) = pixels.dimensions();
        if w < 48 || h < 48 { return None; }
        let white = |x,y| pixels.get_pixel(x,y).0.iter().all(|v| *v >= 243);
        let (cx,cy) = (w/2, h*3/5);
        let mut l = cx;
        let mut r = cx;
        let mut t = cy;
        let mut b = cy;
        while l > 0 && white(l-1,cy) { l -= 1; }
        while r+1 < w && white(r+1,cy) { r += 1; }
        while t > 0 && white(cx,t-1) { t -= 1; }
        while b+1 < h && white(cx,b+1) { b += 1; }
        if r-l < w/4 || b-t < h/4 || t < h/10 || l == 0 || r+1 == w || b+1 == h {
            return None;
        }
        // Ignore JPEG ringing on the edges and a small pointer over the page.
        let area = (b-t-6) * (r-l-6);
        let ink: usize = (t+3..b-3).map(|y| (l+3..r-3).filter(|&x| !white(x,y)).count()).sum();
        if ink > (area / 1000) as usize { return None; }
        // i64: a deserialised/hand-built result can carry extreme
        // orig_* geometry; the i32 product overflowed (panic in
        // debug, wrapped canvas bounds in release).
        let x = |v:u32| (self.orig_left as i64 + v as i64 * self.orig_width as i64 / w as i64)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let y = |v:u32| (self.orig_top as i64 + v as i64 * self.orig_height as i64 / h as i64)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        Some([x(l+3), y(t+3), x(r-3), y(b-3)])
    }

    /// Detects the exact painted canvas bounding box inside MS Paint (even when filled with
    /// colored sky/grass/art!) by scanning the non-dark-backdrop interior in the canvas band.
    pub fn painted_canvas(&self) -> Option<[i32; 4]> {
        if let Some(blank) = self.blank_paper() {
            return Some(blank);
        }
        let bytes = base64::engine::general_purpose::STANDARD.decode(&self.base64_data).ok()?;
        let pixels = image::load_from_memory(&bytes).ok()?.to_rgb8();
        let (w, h) = pixels.dimensions();
        if w < 64 || h < 64 {
            return None;
        }
        // MS Paint dark-mode workspace surround sits below the ribbon (~22%..93% height) and is
        // uniform dark neutral gray (RGB <= 56, low chroma); light-mode surround is ~235..248 gray.
        let sample_bg = pixels.get_pixel(w / 12, h * 3 / 5).0;
        let is_bg = |x: u32, y: u32| -> bool {
            let p = pixels.get_pixel(x, y).0;
            let dr = (p[0] as i32 - sample_bg[0] as i32).abs();
            let dg = (p[1] as i32 - sample_bg[1] as i32).abs();
            let db = (p[2] as i32 - sample_bg[2] as i32).abs();
            dr <= 18 && dg <= 18 && db <= 18
        };
        let y_start = (h * 22) / 100;
        let y_end = (h * 94) / 100;
        let x_start = (w * 6) / 100;
        let x_end = (w * 95) / 100;

        let mut min_x = x_end;
        let mut max_x = x_start;
        let mut min_y = y_end;
        let mut max_y = y_start;
        // Count non-bg pixels per column/row so thin resize handles or scrollbars are ignored
        for y in y_start..y_end {
            let mut row_non_bg = 0u32;
            for x in x_start..x_end {
                if !is_bg(x, y) {
                    row_non_bg += 1;
                }
            }
            if row_non_bg > (w / 5) {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
        if max_y <= min_y + h / 5 {
            return None;
        }
        for x in x_start..x_end {
            let mut col_non_bg = 0u32;
            for y in min_y..=max_y {
                if !is_bg(x, y) {
                    col_non_bg += 1;
                }
            }
            if col_non_bg > (max_y - min_y) / 2 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
            }
        }
        if max_x <= min_x + w / 5 {
            return None;
        }
        let sx = |v: u32| (self.orig_left as i64 + v as i64 * self.orig_width as i64 / w as i64)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let sy = |v: u32| (self.orig_top as i64 + v as i64 * self.orig_height as i64 / h as i64)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        Some([sx(min_x + 2), sy(min_y + 2), sx(max_x.saturating_sub(2)), sy(max_y.saturating_sub(2))])
    }
}

#[cfg(target_os = "linux")]
pub(crate) use platform::{DESKTOP, display_at};

#[cfg(target_os = "linux")]
pub(crate) fn capture_without(
    _title: Option<&str>,
    (x, y, w, h): (i32, i32, i32, i32),
    ow: i32,
    oh: i32,
) -> Result<Vec<u8>> {
    let _suspend = crate::overlay::suspend_cursor_for_capture();
    capture_scaled_bgra(None, x, y, w, h, ow, oh)
}
