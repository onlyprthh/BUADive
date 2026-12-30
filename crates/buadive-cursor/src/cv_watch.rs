use crate::screenshot::{capture_scaled_bgra, foreground_hwnd, primary_screen, window_rect};
use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Monotonic sequence shared by every perception frame (CV, screenshot,
/// raw BGRA) so consumers can order frames and reject a stale one that
/// arrives after a newer one, instead of trusting arrival order.
static FRAME_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_frame_seq() -> u64 {
    FRAME_SEQ.fetch_add(1, Ordering::Relaxed)
}

pub const CV_W: usize = 96;
pub const CV_H: usize = 54;
pub const TILE_COLS: usize = 8;
pub const TILE_ROWS: usize = 6;
pub const TOTAL_TILES: usize = TILE_COLS * TILE_ROWS; // 48 tiles (12x9 px each)

/// Ultra-lightweight pure-Rust 96x54 luma + Sobel-edge frame (~10 KB) for ~30 Hz temporal
/// screen-state change detection with <0.1 ms comparison latency and ~3-6 ms GDI capture.
#[derive(Debug, Clone)]
pub struct LumaFrame {
    pub hwnd: isize,
    pub bounds: (i32, i32, i32, i32),
    /// Optional explicit screen-space crop `(left, top, width, height)` so temporal CV watches
    /// can monitor ONLY a specific board/panel/canvas and ignore background PiP videos or ads!
    pub region: Option<(i32, i32, i32, i32)>,
    pub luma: Vec<u8>,
    pub edges: Vec<u8>,
    /// When the pixels were captured. A frame without a capture instant
    /// cannot be judged fresh or stale, so every constructor stamps it;
    /// clones keep the original instant (a clone is not a new capture).
    pub captured_at: Instant,
    /// Process-wide monotonic capture sequence (see `next_frame_seq`).
    pub seq: u64,
}

impl LumaFrame {
    pub fn age_at(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.captured_at)
    }

    pub fn is_fresh_at(&self, now: Instant, max_age: Duration) -> bool {
        // A future capture instant is never fresh (replayed/cloned
        // frame from another clock), matching CropFrameMeta.
        self.captured_at <= now && self.age_at(now) <= max_age
    }

    /// Two frames are pixel-comparable only when they cover the exact
    /// same screen geometry. Same window moved/resized, or a different
    /// watch region, makes tile/pixel diffs meaningless even when the
    /// window identity matches.
    pub fn comparable_to(&self, other: &LumaFrame) -> bool {
        self.bounds == other.bounds && self.region == other.region
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FrameDelta {
    pub global_mad: f32,
    pub edge_mad: f32,
    pub changed_tiles: usize,
    /// 48-bit spatial mask over the 8x6 tile grid (bit `row * 8 + col` is 1 iff that tile changed).
    pub dirty_mask: u64,
    pub max_tile_mad: f32,
    pub window_switched: bool,
    /// The two frames cover different screen geometry (window moved or
    /// resized, watch region changed, or a malformed frame). Pixel and
    /// tile numbers are then not comparable: the change is real, but no
    /// dirty-region crop may be derived from it.
    pub geometry_changed: bool,
    /// Screen bounds of the newer frame this delta was computed from.
    /// `dirty_bbox_screen` refuses any other bounds, so a crop can never
    /// be mapped through a stale frame's geometry.
    pub bounds: (i32, i32, i32, i32),
    /// Tight bounding box `(x0, y0, x1, y1)` (exclusive) in CV-grid
    /// pixels of the strongly changed pixels inside dirty tiles. A tile
    /// is 240x180 screen px on a 1080p window — wide enough to hold both
    /// a tab close `x` and the window close `X`; the refined box keeps
    /// a dirty crop on the control that actually changed.
    pub dirty_px_bbox: Option<(usize, usize, usize, usize)>,
}

impl FrameDelta {
    /// Whether this delta represents a meaningful visual UI state transition (not cursor blink/noise).
    pub fn is_visual_change(&self) -> bool {
        self.window_switched
            || self.geometry_changed
            || self.changed_tiles >= 2
            || self.global_mad >= 3.2
            || self.edge_mad >= 4.0
            || self.max_tile_mad >= 14.0
    }

    /// True when change spans too much of the window (>=40% of tiles or window switched) to crop.
    pub fn is_widespread(&self) -> bool {
        self.window_switched || self.geometry_changed || self.changed_tiles >= 20
    }

    /// Returns true if the specific tile `(col, row)` in `0..8 x 0..6` is marked dirty.
    pub fn tile_dirty(&self, col: usize, row: usize) -> bool {
        if col >= TILE_COLS || row >= TILE_ROWS {
            return false;
        }
        (self.dirty_mask & (1u64 << (row * TILE_COLS + col))) != 0
    }

    /// Computes a padded screen-space bounding box `(left, top, width, height)` covering the
    /// change, optionally intersected with `clip_region` (e.g. a popup/panel)
    /// so unrelated background animations outside `clip_region` are ignored (D4.4 §5).
    ///
    /// Refuses (returns `None`) when the delta is not pixel-comparable
    /// (`geometry_changed`) or when `frame_bounds` is not the exact
    /// geometry the delta was computed from — mapping dirty pixels
    /// through a moved window's old bounds is how a crop lands on the
    /// wrong control. When a refined `dirty_px_bbox` exists it is used
    /// instead of whole tiles, so a small change in a tile that also
    /// holds an unrelated close button does not crop both.
    pub fn dirty_bbox_screen(
        &self,
        frame_bounds: (i32, i32, i32, i32),
        pad_px: i32,
        clip_region: Option<(i32, i32, i32, i32)>,
    ) -> Option<(i32, i32, i32, i32)> {
        if self.geometry_changed || self.dirty_mask == 0 {
            return None;
        }
        if frame_bounds.2 <= 0 || frame_bounds.3 <= 0 {
            return None;
        }
        // A delta from `diff` always carries its frame bounds; a
        // hand-built default delta (zero bounds) keeps the old contract.
        if self.bounds.2 > 0 && self.bounds.3 > 0 && self.bounds != frame_bounds {
            return None;
        }
        let (fl, ft, fw, fh) = (
            frame_bounds.0 as i64,
            frame_bounds.1 as i64,
            frame_bounds.2 as i64,
            frame_bounds.3 as i64,
        );
        let (fr, fb) = (fl + fw, ft + fh);

        // Changed extent in screen space, before clip/pad.
        let (mut min_x, mut min_y, mut max_x, mut max_y) = match self.dirty_px_bbox {
            Some((x0, y0, x1, y1)) if x1 > x0 && y1 > y0 => (
                fl + x0 as i64 * fw / CV_W as i64,
                ft + y0 as i64 * fh / CV_H as i64,
                fl + x1 as i64 * fw / CV_W as i64,
                ft + y1 as i64 * fh / CV_H as i64,
            ),
            _ => {
                let (mut min_x, mut min_y) = (i64::MAX, i64::MAX);
                let (mut max_x, mut max_y) = (i64::MIN, i64::MIN);
                for row in 0..TILE_ROWS {
                    for col in 0..TILE_COLS {
                        if !self.tile_dirty(col, row) {
                            continue;
                        }
                        min_x = min_x.min(fl + col as i64 * fw / TILE_COLS as i64);
                        max_x = max_x.max(fl + (col as i64 + 1) * fw / TILE_COLS as i64);
                        min_y = min_y.min(ft + row as i64 * fh / TILE_ROWS as i64);
                        max_y = max_y.max(ft + (row as i64 + 1) * fh / TILE_ROWS as i64);
                    }
                }
                (min_x, min_y, max_x, max_y)
            }
        };
        if min_x >= max_x || min_y >= max_y {
            return None;
        }
        if let Some((cl, ct, cw, ch)) = clip_region {
            if cw <= 0 || ch <= 0 {
                return None;
            }
            min_x = min_x.max(cl as i64);
            min_y = min_y.max(ct as i64);
            max_x = max_x.min(cl as i64 + cw as i64);
            max_y = max_y.min(ct as i64 + ch as i64);
            if min_x >= max_x || min_y >= max_y {
                return None;
            }
        }
        let pad = pad_px.max(0) as i64;
        let mut l = (min_x - pad).max(fl);
        let mut t = (min_y - pad).max(ft);
        let mut r = (max_x + pad).min(fr);
        let mut b = (max_y + pad).min(fb);
        // A crop smaller than 16px is useless to a vision model, but
        // refusing it forces a full-window re-screenshot (the expensive
        // path). Grow it inside the frame instead; only a frame that is
        // itself smaller than 16px cannot yield a crop.
        if r - l < 16 {
            let grow = 16 - (r - l);
            l = (l - grow / 2).max(fl);
            r = (l + 16).min(fr);
            l = (r - 16).max(fl);
        }
        if b - t < 16 {
            let grow = 16 - (b - t);
            t = (t - grow / 2).max(ft);
            b = (t + 16).min(fb);
            t = (b - 16).max(ft);
        }
        ((r - l) >= 16 && (b - t) >= 16)
            .then_some((l as i32, t as i32, (r - l) as i32, (b - t) as i32))
    }

    /// Whether two consecutive frames during settling have stabilized
    /// (animation/render finished). Settled is exactly "no meaningful
    /// motion between these frames" — the negation of
    /// `is_visual_change`. The old stricter thresholds (0 tiles,
    /// MAD < 1.8) left a dead zone where a blinking caret or a clock
    /// second hand was neither a visual change nor settled, so every
    /// post-action wait burned its full settle cap before returning.
    pub fn is_settled(&self) -> bool {
        !self.is_visual_change()
    }
}

/// Metadata attached to every dirty-region or target crop frame (D4.4 §5).
/// Guarantees image coordinates transform strictly through this frame's origin & scale and
/// prevents cross-account crop reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CropFrameMeta {
    pub frame_id: u64,
    pub account_scope: String,
    pub orig_left: i32,
    pub orig_top: i32,
    pub orig_width: u32,
    pub orig_height: u32,
    pub img_width: u32,
    pub img_height: u32,
    pub dpi_scale_pct: u32,
    pub monotonic_ms: u64,
    pub image_hash: u64,
}

impl CropFrameMeta {
    /// Converts a pixel coordinate `(ix, iy)` inside the cropped image back into desktop screen coords.
    pub fn image_to_screen(&self, ix: i32, iy: i32) -> (i32, i32) {
        let iw = self.img_width.max(1) as i64;
        let ih = self.img_height.max(1) as i64;
        // Clamp to the last pixel, not one past it: `ix == img_width`
        // used to map to `orig_left + orig_width`, a point outside the
        // crop (and possibly on the neighbouring window's control).
        let cx = (ix as i64).clamp(0, iw - 1);
        let cy = (iy as i64).clamp(0, ih - 1);
        let sx = self.orig_left as i64 + cx * self.orig_width as i64 / iw;
        let sy = self.orig_top as i64 + cy * self.orig_height as i64 / ih;
        (
            sx.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            sy.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        )
    }

    pub fn is_valid_for_account(&self, account_scope: &str) -> bool {
        self.account_scope == account_scope
    }

    /// Freshness against the caller's monotonic clock (same epoch as
    /// `monotonic_ms`). A timestamp from the future is never fresh:
    /// it belongs to a different clock epoch or a replayed frame.
    pub fn is_fresh_at_ms(&self, now_ms: u64, max_age_ms: u64) -> bool {
        now_ms >= self.monotonic_ms && now_ms - self.monotonic_ms <= max_age_ms
    }
}

#[derive(Debug, Clone)]
pub struct CvTransitionReport {
    pub changed: bool,
    pub settled: bool,
    pub onset_ms: Option<u64>,
    pub total_ms: u64,
    pub changed_tiles: usize,
    pub dirty_mask: u64,
    pub global_mad: f32,
    pub window_switched: bool,
    pub frames_sampled: usize,
    /// Capture attempts that failed and were retried inside the budget.
    /// A report with errors and no frames is "unknown", never proof
    /// that nothing changed.
    pub capture_errors: usize,
    /// The watched geometry changed mid-wait (window moved/resized or
    /// region changed); tile/mask numbers only cover comparable frames.
    pub geometry_changed: bool,
}

impl CvTransitionReport {
    /// Compact single-line telemetry note appended to tool results so the model immediately knows
    /// whether the screen visually updated or whether an action had no visible effect.
    pub fn summary_tag(&self) -> String {
        if self.changed {
            let win_note = if self.window_switched { ", window switched" } else { "" };
            let settle_note = if self.settled { "settled" } else { "updating" };
            format!(
                "[CV: screen changed ({}/{} tiles{}, onset {}ms, {} in {}ms)]",
                self.changed_tiles,
                TOTAL_TILES,
                win_note,
                self.onset_ms.unwrap_or(self.total_ms),
                settle_note,
                self.total_ms
            )
        } else if self.frames_sampled == 0 && self.capture_errors > 0 {
            format!("[CV: screen state unknown, {} capture errors in {}ms]", self.capture_errors, self.total_ms)
        } else {
            format!("[CV: no visual screen change in {}ms]", self.total_ms)
        }
    }
}

impl LumaFrame {
    /// Builds a `LumaFrame` from a `CV_W x CV_H` BGRA buffer (Rec.601 integer luma + fast gradient map).
    pub fn from_bgra(hwnd: isize, bounds: (i32, i32, i32, i32), bgra: &[u8]) -> Result<Self> {
        Self::from_bgra_at(hwnd, bounds, bgra, Instant::now(), next_frame_seq())
    }

    /// `from_bgra` with a caller-supplied capture identity, stamped
    /// before the pixels were taken so a slow capture cannot label
    /// old pixels fresh.
    pub fn from_bgra_at(
        hwnd: isize,
        bounds: (i32, i32, i32, i32),
        bgra: &[u8],
        captured_at: Instant,
        seq: u64,
    ) -> Result<Self> {
        let pixels = CV_W * CV_H;
        if bgra.len() < pixels * 4 {
            return Err(anyhow!(
                "BGRA buffer too small for CV frame: {} < {}",
                bgra.len(),
                pixels * 4
            ));
        }
        let mut luma = vec![0u8; pixels];
        for (i, px) in bgra.chunks_exact(4).take(pixels).enumerate() {
            // Integer Rec.601 luma: (77*R + 150*G + 29*B) >> 8
            luma[i] = ((77u32 * px[2] as u32 + 150u32 * px[1] as u32 + 29u32 * px[0] as u32) >> 8)
                as u8;
        }
        let edges = compute_edge_map(&luma);
        Ok(Self {
            hwnd,
            bounds,
            region: None,
            luma,
            edges,
            captured_at,
            seq,
        })
    }

    /// Builds a `LumaFrame` directly from a grayscale luma buffer.
    /// The buffer is normalised to exactly `CV_W * CV_H` (truncated or
    /// zero-padded): a short buffer used to panic inside the edge map
    /// and kill the perception thread, and an over-long one silently
    /// shifted every tile below the first row.
    pub fn from_luma(hwnd: isize, bounds: (i32, i32, i32, i32), luma: Vec<u8>) -> Self {
        Self::from_luma_at(hwnd, bounds, luma, Instant::now(), next_frame_seq())
    }

    /// `from_luma` with the capture identity supplied by the caller:
    /// a frame derived from an existing capture (a screenshot's
    /// progress frame) is the same observation, so it keeps that
    /// capture's instant and sequence instead of minting a newer
    /// identity for identical pixels.
    pub fn from_luma_at(
        hwnd: isize,
        bounds: (i32, i32, i32, i32),
        mut luma: Vec<u8>,
        captured_at: Instant,
        seq: u64,
    ) -> Self {
        luma.resize(CV_W * CV_H, 0);
        let edges = compute_edge_map(&luma);
        Self {
            hwnd,
            bounds,
            region: None,
            luma,
            edges,
            captured_at,
            seq,
        }
    }

    /// Computes global MAD, Sobel edge-energy MAD, and spatial 8x6 tile
    /// change counts against `other` (the older/baseline frame).
    ///
    /// Geometry is part of the comparison: if the frames cover
    /// different screen bounds or watch regions, or either buffer is
    /// malformed, the delta is marked `geometry_changed` and carries
    /// no tile/pixel numbers — comparing grids that map to different
    /// screen areas invents dirty tiles and crops the wrong control.
    pub fn diff(&self, other: &LumaFrame) -> FrameDelta {
        let window_switched = self.hwnd != 0 && other.hwnd != 0 && self.hwnd != other.hwnd;
        let pixels = CV_W * CV_H;
        let well_formed = self.luma.len() == pixels
            && self.edges.len() == pixels
            && other.luma.len() == pixels
            && other.edges.len() == pixels;
        if !well_formed || !self.comparable_to(other) {
            return FrameDelta {
                window_switched,
                geometry_changed: true,
                bounds: self.bounds,
                ..FrameDelta::default()
            };
        }
        let tile_w = CV_W / TILE_COLS; // 12
        let tile_h = CV_H / TILE_ROWS; // 9
        let tile_pixels = (tile_w * tile_h) as f32;

        let mut total_luma_diff = 0u64;
        let mut total_edge_diff = 0u64;
        let mut changed_tiles = 0usize;
        let mut dirty_mask = 0u64;
        let mut max_tile_mad = 0.0f32;
        // Tight extent of strongly changed pixels, merged only from
        // tiles that are themselves dirty so isolated noise elsewhere
        // cannot stretch the crop.
        let (mut px0, mut py0) = (usize::MAX, usize::MAX);
        let (mut px1, mut py1) = (0usize, 0usize);

        for tr in 0..TILE_ROWS {
            let y0 = tr * tile_h;
            for tc in 0..TILE_COLS {
                let x0 = tc * tile_w;
                let mut t_luma = 0u32;
                let mut t_edge = 0u32;
                let (mut tx0, mut ty0) = (usize::MAX, usize::MAX);
                let (mut tx1, mut ty1) = (0usize, 0usize);
                for y in y0..(y0 + tile_h) {
                    let row_off = y * CV_W + x0;
                    for x in 0..tile_w {
                        let idx = row_off + x;
                        let dl = self.luma[idx].abs_diff(other.luma[idx]);
                        let de = self.edges[idx].abs_diff(other.edges[idx]);
                        t_luma += dl as u32;
                        t_edge += de as u32;
                        if dl >= 24 || de >= 32 {
                            tx0 = tx0.min(x0 + x);
                            ty0 = ty0.min(y);
                            tx1 = tx1.max(x0 + x + 1);
                            ty1 = ty1.max(y + 1);
                        }
                    }
                }
                total_luma_diff += t_luma as u64;
                total_edge_diff += t_edge as u64;

                let tile_luma_mad = t_luma as f32 / tile_pixels;
                let tile_edge_mad = t_edge as f32 / tile_pixels;
                if tile_luma_mad > max_tile_mad {
                    max_tile_mad = tile_luma_mad;
                }
                if tile_luma_mad >= 7.0 || tile_edge_mad >= 9.0 {
                    changed_tiles += 1;
                    dirty_mask |= 1u64 << (tr * TILE_COLS + tc);
                    if tx1 > tx0 {
                        px0 = px0.min(tx0);
                        py0 = py0.min(ty0);
                        px1 = px1.max(tx1);
                        py1 = py1.max(ty1);
                    }
                }
            }
        }

        let total_px = pixels as f32;
        FrameDelta {
            global_mad: total_luma_diff as f32 / total_px,
            edge_mad: total_edge_diff as f32 / total_px,
            changed_tiles,
            dirty_mask,
            max_tile_mad,
            window_switched,
            geometry_changed: false,
            bounds: self.bounds,
            dirty_px_bbox: (px1 > px0).then_some((px0, py0, px1, py1)),
        }
    }
}

/// Fast integer Sobel-like gradient magnitude map: emphasizes crisp UI structure (buttons, text,
/// popups, panels) while ignoring gradual lighting/animation noise.
fn compute_edge_map(luma: &[u8]) -> Vec<u8> {
    let mut edges = vec![0u8; CV_W * CV_H];
    if luma.len() < CV_W * CV_H {
        return edges;
    }
    for y in 1..(CV_H - 1) {
        let row = y * CV_W;
        let up = (y - 1) * CV_W;
        let dn = (y + 1) * CV_W;
        for x in 1..(CV_W - 1) {
            let dx = luma[row + x + 1].abs_diff(luma[row + x - 1]) as u16;
            let dy = luma[dn + x].abs_diff(luma[up + x]) as u16;
            edges[row + x] = ((dx + dy) >> 1).min(255) as u8;
        }
    }
    edges
}

/// Captures a 96x54 luma+edge CV frame of the active foreground window (or monitor fallback)
/// in ~3-6 ms via hardware GDI `StretchBlt`.
pub fn capture_cv_frame(prefer_hwnd: Option<isize>) -> Result<LumaFrame> {
    capture_cv_region(prefer_hwnd, None)
}

/// Captures a 96x54 luma+edge CV frame of either an explicit screen region `(left, top, w, h)`
/// or the active foreground window (when `region` is `None`). Region-scoped watching prevents
/// unrelated animations elsewhere on screen (e.g. YouTube PiP videos, clocks, ads) from causing
/// false wakeups during `wait(until_change:true)`.
pub fn capture_cv_region(
    prefer_hwnd: Option<isize>,
    region: Option<(i32, i32, i32, i32)>,
) -> Result<LumaFrame> {
    // Our own agent pointer (glide, click ripple, fade) must not be in
    // the frame: screenshots already suspend it, CV frames did not, so
    // the ripple after every click read as screen motion and burned
    // the whole settle cap, and continuous observation woke inference
    // on our own pointer. Suspension is refcounted, so frames inside
    // `wait_for_visual_transition_cancellable` (which holds one guard
    // for the whole wait) pay no per-frame ack wait.
    let _suspend = crate::overlay::suspend_cursor_for_capture();
    if let Some((left, top, width, height)) = region {
        // An explicit region that is too small is a caller bug; the old
        // code silently fell through to a whole-window capture, whose
        // geometry then diffed against the region baseline as phantom
        // motion. Fail loudly instead of watching the wrong area.
        if width < 24 || height < 24 {
            return Err(anyhow!("CV watch region too small: {width}x{height}"));
        }
        let fg_raw = foreground_hwnd().or(prefer_hwnd).unwrap_or(0);
        let (captured_at, seq) = (Instant::now(), next_frame_seq());
        let bgra = capture_scaled_bgra(None, left, top, width, height, CV_W as i32, CV_H as i32)?;
        let mut frame =
            LumaFrame::from_bgra_at(fg_raw, (left, top, width, height), &bgra, captured_at, seq)?;
        frame.region = Some((left, top, width, height));
        return Ok(frame);
    }

    let prefer = prefer_hwnd.filter(|&h| h != 0);
    // Foreground identity first (a focus change must read as a window
    // switch), then the caller's window. If a specific window was
    // asked for and neither resolves, error: capturing the whole
    // desktop and labelling it as that window invents dirty tiles
    // across every other window on screen.
    let found = foreground_hwnd()
        .and_then(|h| window_rect(h).map(|r| (h, r)))
        .or_else(|| prefer.and_then(|h| window_rect(h).map(|r| (h, r))));
    let (target_hwnd, (left, top, width, height)) = match found {
        Some((h, rect)) => (Some(h), rect),
        None if prefer.is_some() => {
            return Err(anyhow!("CV target window no longer resolvable"));
        }
        None => (None, primary_screen()),
    };
    if width <= 0 || height <= 0 {
        return Err(anyhow!("CV capture bounds invalid: {width}x{height}"));
    }
    let (captured_at, seq) = (Instant::now(), next_frame_seq());
    let bgra = capture_scaled_bgra(
        target_hwnd,
        left,
        top,
        width,
        height,
        CV_W as i32,
        CV_H as i32,
    )?;
    LumaFrame::from_bgra_at(
        target_hwnd.unwrap_or(0),
        (left, top, width, height),
        &bgra,
        captured_at,
        seq,
    )
}

/// Pure-Rust temporal CV transition detector:
/// 1. Polls 96x54 luma+edge frames at ~30 Hz (`poll_ms`) until visual change onset vs `baseline`
///    (or exits immediately once `onset_timeout_ms` elapses with no visible change).
/// 2. Once visual change starts, tracks frame-to-frame temporal velocity and returns the INSTANT
///    the screen stabilizes (`motion.is_settled()`), eliminating slow fixed post-click waits!
pub fn wait_for_visual_transition(
    baseline: &LumaFrame,
    onset_timeout_ms: u64,
    settle_timeout_ms: u64,
    poll_ms: u64,
) -> CvTransitionReport {
    wait_for_visual_transition_cancellable(baseline, onset_timeout_ms, settle_timeout_ms, poll_ms, || false)
}

/// Cancellable variant of `wait_for_visual_transition` for long passive monitoring waits (e.g.
/// `wait(ms=15000, until_change=true)` while waiting for a friend's reply in continuous chat mode):
/// wakes up the instant the screen changes OR `is_cancelled()` returns true (<100ms abort!).
pub fn wait_for_visual_transition_cancellable<F: Fn() -> bool>(
    baseline: &LumaFrame,
    onset_timeout_ms: u64,
    settle_timeout_ms: u64,
    poll_ms: u64,
    is_cancelled: F,
) -> CvTransitionReport {
    // One suspension for the whole wait: the pointer stays out of every
    // sampled frame without a per-frame hide/show flicker, and resumes
    // the instant the wait returns.
    let _suspend = crate::overlay::suspend_cursor_for_capture();
    wait_for_visual_transition_impl(
        baseline,
        onset_timeout_ms,
        settle_timeout_ms,
        poll_ms,
        is_cancelled,
        || capture_cv_region(Some(baseline.hwnd), baseline.region),
        std::thread::sleep,
        Instant::now,
    )
}

/// Capture/sleep are injected only so tests can prove the poll order
/// without a real screen; production passes the real capture + sleep.
fn wait_for_visual_transition_impl<F: Fn() -> bool>(
    baseline: &LumaFrame,
    onset_timeout_ms: u64,
    settle_timeout_ms: u64,
    poll_ms: u64,
    is_cancelled: F,
    mut capture: impl FnMut() -> Result<LumaFrame>,
    mut sleep: impl FnMut(Duration),
    mut now: impl FnMut() -> Instant,
) -> CvTransitionReport {
    let started = now();
    let poll = Duration::from_millis(poll_ms.clamp(16, 200));
    let onset_deadline = started + Duration::from_millis(onset_timeout_ms);
    let total_deadline = started + Duration::from_millis(onset_timeout_ms + settle_timeout_ms);

    let mut prev = baseline.clone();
    let mut onset_ms: Option<u64> = None;
    let mut best_tiles = 0usize;
    let mut combined_dirty_mask = 0u64;
    let mut best_mad = 0.0f32;
    let mut window_switched = false;
    let mut geometry_changed = false;
    let mut frames_sampled = 0usize;
    let mut capture_errors = 0usize;

    let report = |total_ms: u64,
                  changed: bool,
                  settled: bool,
                  onset_ms: Option<u64>,
                  best_tiles: usize,
                  combined_dirty_mask: u64,
                  best_mad: f32,
                  window_switched: bool,
                  geometry_changed: bool,
                  frames_sampled: usize,
                  capture_errors: usize| CvTransitionReport {
        changed,
        settled,
        onset_ms,
        total_ms,
        changed_tiles: best_tiles,
        dirty_mask: combined_dirty_mask,
        global_mad: best_mad,
        window_switched,
        frames_sampled,
        capture_errors,
        geometry_changed,
    };

    // Fixed-cadence schedule: the next capture is due one poll after
    // the previous due time, so capture duration does not stretch the
    // period (the old sleep-then-capture loop ran at poll+capture and
    // overshot every deadline by up to a full poll). Missed slots are
    // dropped, never caught up in a burst — latest frame wins.
    // The first capture is due immediately: the baseline predates the
    // action, so the transition may already be on screen.
    let mut next_due = started;
    loop {
        if is_cancelled() {
            break;
        }
        // Sleep until due, capped at the applicable deadline and sliced
        // so cancellation lands within ~25ms even at a 200ms poll.
        let deadline = if onset_ms.is_some() { total_deadline } else { onset_deadline };
        let wake = next_due.min(deadline);
        loop {
            let now_i = now();
            if now_i >= wake || is_cancelled() {
                break;
            }
            sleep((wake - now_i).min(Duration::from_millis(25)));
        }
        if is_cancelled() {
            break;
        }
        next_due += poll;
        let after_sleep = now();
        if next_due < after_sleep {
            next_due = after_sleep;
        }

        let frame_t0 = now();
        let cur = match capture() {
            Ok(cur) => cur,
            Err(_) => {
                // A transient capture failure (window closing, display
                // reconfiguring) is not evidence of "no change". Retry
                // inside the budget the caller already granted; only a
                // budget spent entirely on errors reports unknown.
                capture_errors += 1;
                if now() >= deadline {
                    return report(
                        now().saturating_duration_since(started).as_millis() as u64,
                        onset_ms.is_some(),
                        false,
                        onset_ms,
                        best_tiles,
                        combined_dirty_mask,
                        best_mad,
                        window_switched,
                        geometry_changed,
                        frames_sampled,
                        capture_errors,
                    );
                }
                continue;
            }
        };
        let frame_ms = now().saturating_duration_since(frame_t0).as_millis() as u64;
        // Timestamps are taken after the capture: onset/total used to
        // be measured before it, under-reporting by the capture time.
        let elapsed = now().saturating_duration_since(started);
        frames_sampled += 1;

        let vs_base = cur.diff(baseline);
        let vs_prev = cur.diff(&prev);
        window_switched |= vs_base.window_switched;
        geometry_changed |= vs_base.geometry_changed;
        if !vs_base.geometry_changed {
            best_tiles = best_tiles.max(vs_base.changed_tiles);
            combined_dirty_mask |= vs_base.dirty_mask;
            best_mad = best_mad.max(vs_base.global_mad);
        }

        // Guard against slow OpenGL/Vulkan DWM readback (e.g. 4K Blender
        // viewport on integrated GPU): if a single 96x54 capture took
        // >120ms, never loop repeatedly and stall. One slow frame can
        // prove change, but it cannot prove the screen has settled —
        // report that honestly instead of claiming settled.
        if frame_ms > 120 && onset_timeout_ms <= 1200 {
            let changed = vs_base.is_visual_change();
            return report(
                now().saturating_duration_since(started).as_millis() as u64,
                changed,
                !changed,
                changed.then_some(elapsed.as_millis() as u64),
                best_tiles,
                combined_dirty_mask,
                best_mad,
                window_switched,
                geometry_changed,
                frames_sampled,
                capture_errors,
            );
        }

        if onset_ms.is_none() {
            if vs_base.is_visual_change() {
                onset_ms = Some(elapsed.as_millis() as u64);
                if elapsed >= Duration::from_millis(onset_timeout_ms + settle_timeout_ms) {
                    return report(
                        now().saturating_duration_since(started).as_millis() as u64,
                        true,
                        false,
                        onset_ms,
                        best_tiles,
                        combined_dirty_mask,
                        best_mad,
                        window_switched,
                        geometry_changed,
                        frames_sampled,
                        capture_errors,
                    );
                }
            } else if now() >= onset_deadline {
                return report(
                    now().saturating_duration_since(started).as_millis() as u64,
                    false,
                    // Settled only if we actually saw frames; an
                    // all-error wait returned above as unknown.
                    frames_sampled > 0,
                    None,
                    best_tiles,
                    combined_dirty_mask,
                    best_mad,
                    window_switched,
                    geometry_changed,
                    frames_sampled,
                    capture_errors,
                );
            }
        } else {
            // Transition already started; return the moment consecutive
            // frames show no meaningful motion.
            if vs_prev.is_settled() {
                return report(
                    now().saturating_duration_since(started).as_millis() as u64,
                    true,
                    true,
                    onset_ms,
                    best_tiles,
                    combined_dirty_mask,
                    best_mad,
                    window_switched,
                    geometry_changed,
                    frames_sampled,
                    capture_errors,
                );
            }
            if now() >= total_deadline {
                return report(
                    now().saturating_duration_since(started).as_millis() as u64,
                    true,
                    false,
                    onset_ms,
                    best_tiles,
                    combined_dirty_mask,
                    best_mad,
                    window_switched,
                    geometry_changed,
                    frames_sampled,
                    capture_errors,
                );
            }
        }

        prev = cur;
    }

    report(
        now().saturating_duration_since(started).as_millis() as u64,
        onset_ms.is_some(),
        false,
        onset_ms,
        best_tiles,
        combined_dirty_mask,
        best_mad,
        window_switched,
        geometry_changed,
        frames_sampled,
        capture_errors,
    )
}


/// Backpressure gate for continuous observation (the background
/// "eyes" stream and any future always-on watcher).
///
/// The failure mode this kills: a watcher that compares against the
/// last *successfully consumed* frame re-detects the same change on
/// every tick while inference is busy/failing, and queues or repeats
/// expensive screenshot+inference work for a frame that is already
/// stale. This gate is bounded and latest-wins:
///
/// - at most one pending frame is retained; a newer frame replaces it,
///   so a slow consumer never works through a backlog of stale frames;
/// - emission is rate-limited to `min_interval` and requires a visual
///   change against the last *emitted* frame (unchanged scenes emit
///   nothing, however long they sit);
/// - frames older than `max_age` at offer/poll time are dropped, never
///   emitted — a target described from a stale frame is worse than no
///   description;
/// - geometry/window changes emit (they are real changes) but carry
///   `geometry_changed`, so no dirty crop is derived from them.
///
/// Time is injected (`now`) so the policy is deterministically
/// testable; production passes `Instant::now()`.
#[derive(Debug)]
pub struct ObservationGate {
    min_interval: Duration,
    max_age: Duration,
    last_emitted: Option<LumaFrame>,
    last_emit_at: Option<Instant>,
    pending: Option<LumaFrame>,
}

impl ObservationGate {
    pub fn new(min_interval: Duration, max_age: Duration) -> Self {
        Self {
            min_interval,
            max_age,
            last_emitted: None,
            last_emit_at: None,
            pending: None,
        }
    }

    /// Forget all state (task ended / watcher disabled). The next
    /// offered frame emits immediately as a fresh scene.
    pub fn reset(&mut self) {
        self.last_emitted = None;
        self.last_emit_at = None;
        self.pending = None;
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn try_emit(&mut self, frame: LumaFrame, now: Instant) -> Option<(LumaFrame, FrameDelta)> {
        if !frame.is_fresh_at(now, self.max_age) {
            return None;
        }
        let delta = match &self.last_emitted {
            None => FrameDelta {
                geometry_changed: true,
                bounds: frame.bounds,
                ..FrameDelta::default()
            },
            Some(prev) => frame.diff(prev),
        };
        if self.last_emitted.is_some() && !delta.is_visual_change() {
            return None;
        }
        if let Some(at) = self.last_emit_at {
            if now.saturating_duration_since(at) < self.min_interval {
                // Too soon: keep only this newest frame for `poll`.
                self.pending = Some(frame);
                return None;
            }
        }
        self.last_emitted = Some(frame.clone());
        self.last_emit_at = Some(now);
        self.pending = None;
        Some((frame, delta))
    }

    /// Offer a freshly captured frame. Returns the frame and its delta
    /// against the last emitted frame when it should be consumed now.
    pub fn offer(
        &mut self,
        frame: LumaFrame,
        now: Instant,
    ) -> Option<(LumaFrame, FrameDelta)> {
        // A frame that is not newer than what we already hold is stale
        // on arrival (out-of-order completion); never let it replace a
        // fresher pending/emitted frame.
        if self.pending.as_ref().is_some_and(|p| frame.seq <= p.seq)
            || self.last_emitted.as_ref().is_some_and(|e| frame.seq <= e.seq)
        {
            return None;
        }
        if !frame.is_fresh_at(now, self.max_age) {
            return None;
        }
        let delta = match &self.last_emitted {
            None => FrameDelta {
                geometry_changed: true,
                bounds: frame.bounds,
                ..FrameDelta::default()
            },
            Some(prev) => frame.diff(prev),
        };
        if self.last_emitted.is_some() && !delta.is_visual_change() {
            // The newest frame matches the last emitted scene, so any
            // retained pending change has reverted — drop it rather
            // than emitting a scene that no longer exists.
            self.pending = None;
            return None;
        }
        if self
            .last_emit_at
            .is_some_and(|at| now.saturating_duration_since(at) < self.min_interval)
        {
            self.pending = Some(frame);
            return None;
        }
        self.last_emitted = Some(frame.clone());
        self.last_emit_at = Some(now);
        self.pending = None;
        Some((frame, delta))
    }

    /// Emit the retained pending frame once the rate limit allows.
    /// Call on a timer/tick; returns `None` when nothing is due, the
    /// pending frame went stale, or it no longer differs from the
    /// last emitted frame (scene changed back).
    pub fn poll(&mut self, now: Instant) -> Option<(LumaFrame, FrameDelta)> {
        let frame = self.pending.take()?;
        if !frame.is_fresh_at(now, self.max_age) {
            return None;
        }
        if let Some(at) = self.last_emit_at {
            if now.saturating_duration_since(at) < self.min_interval {
                self.pending = Some(frame);
                return None;
            }
        }
        // Re-check against last emitted: the scene may have reverted.
        match self.try_emit(frame, now) {
            Some(emitted) => Some(emitted),
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_localized_popup_change_and_ignores_identical_frames() {
        let base = LumaFrame::from_luma(100, (0, 0, 1920, 1080), vec![20u8; CV_W * CV_H]);
        let same = LumaFrame::from_luma(100, (0, 0, 1920, 1080), vec![20u8; CV_W * CV_H]);
        let d0 = same.diff(&base);
        assert!(!d0.is_visual_change());
        assert!(d0.is_settled());

        // Simulate a small crisp dropdown menu opening in 4 tiles (24x18 px on 96x54 grid)
        let mut popup = vec![20u8; CV_W * CV_H];
        for y in 10..28 {
            for x in 24..48 {
                popup[y * CV_W + x] = 220;
            }
        }
        let changed = LumaFrame::from_luma(100, (0, 0, 1920, 1080), popup);
        let d1 = changed.diff(&base);
        assert!(d1.is_visual_change(), "expected localized popup to trigger visual change: {:?}", d1);
        assert!(d1.changed_tiles >= 2);
        // Once popup stops animating, consecutive frames immediately report settled!
        let settled = changed.diff(&changed);
        assert!(settled.is_settled());
        assert_eq!(settled.dirty_mask, 0);

        // 48-bit dirty mask maps localized popup to exact screen bbox and ignores outside regions!
        assert_ne!(d1.dirty_mask, 0);
        assert!(!d1.is_widespread());
        let bbox = d1.dirty_bbox_screen((0, 0, 1920, 1080), 20, None).unwrap();
        assert!(bbox.0 >= 400 && bbox.0 <= 520, "unexpected crop left: {bbox:?}");
        assert!(bbox.2 <= 600 && bbox.3 <= 600, "crop should stay tight around popup: {bbox:?}");

        // Clipping to an unrelated region on the far right yields None (ignores unrelated motion!)
        assert!(d1
            .dirty_bbox_screen((0, 0, 1920, 1080), 16, Some((1500, 600, 350, 400)))
            .is_none());

        // CropFrameMeta maps image pixels strictly back into desktop coordinates & enforces account scope
        let meta = CropFrameMeta {
            frame_id: 7,
            account_scope: "acct-a".into(),
            orig_left: -1920,
            orig_top: 200,
            orig_width: 400,
            orig_height: 300,
            img_width: 200,
            img_height: 150,
            dpi_scale_pct: 150,
            monotonic_ms: 420,
            image_hash: 0x1234,
        };
        assert_eq!(meta.image_to_screen(100, 75), (-1720, 350));
        assert!(meta.is_valid_for_account("acct-a"));
        assert!(!meta.is_valid_for_account("acct-b"));
    }

    fn popup_frame(hwnd: isize, bounds: (i32, i32, i32, i32)) -> LumaFrame {
        let mut popup = vec![20u8; CV_W * CV_H];
        for y in 10..28 {
            for x in 24..48 {
                popup[y * CV_W + x] = 220;
            }
        }
        LumaFrame::from_luma(hwnd, bounds, popup)
    }

    /// Fake clock: sleep advances it, capture can advance it too.
    struct FakeClock(std::cell::Cell<Instant>);
    impl FakeClock {
        fn new() -> Self {
            Self(std::cell::Cell::new(Instant::now()))
        }
        fn now(&self) -> Instant {
            self.0.get()
        }
        fn advance(&self, d: Duration) {
            self.0.set(self.0.get() + d);
        }
    }

    #[test]
    fn transition_check_runs_before_first_sleep() {
        use std::cell::RefCell;
        let base = LumaFrame::from_luma(100, (0, 0, 1920, 1080), vec![20u8; CV_W * CV_H]);
        let changed = popup_frame(100, (0, 0, 1920, 1080));

        // Already changed at entry: onset is seen on the first capture;
        // one poll interval (sliced for cancellation) separates it from
        // the settle check, and no extra poll is burned.
        let clock = FakeClock::new();
        let order = RefCell::new(Vec::new());
        let slept = RefCell::new(Duration::ZERO);
        let mut frames = vec![changed.clone(), changed].into_iter();
        let report = wait_for_visual_transition_impl(
            &base,
            1000,
            1000,
            33,
            || false,
            || {
                order.borrow_mut().push("capture");
                Ok(frames.next().expect("frame"))
            },
            |d| {
                order.borrow_mut().push("sleep");
                *slept.borrow_mut() += d;
                clock.advance(d);
            },
            || clock.now(),
        );
        assert_eq!(order.borrow().first(), Some(&"capture"));
        assert_eq!(order.borrow().last(), Some(&"capture"));
        assert_eq!(*slept.borrow(), Duration::from_millis(33));
        assert!(report.changed && report.settled);
        assert_eq!(report.frames_sampled, 2);
        assert_eq!(report.onset_ms, Some(0));
        assert_eq!(report.total_ms, 33);

        // Unchanged with a zero onset budget returns after one capture,
        // never sleeping a poll first.
        let clock = FakeClock::new();
        let order = RefCell::new(Vec::new());
        let report = wait_for_visual_transition_impl(
            &base,
            0,
            1000,
            200,
            || false,
            || {
                order.borrow_mut().push("capture");
                Ok(base.clone())
            },
            |_| order.borrow_mut().push("sleep"),
            || clock.now(),
        );
        assert_eq!(*order.borrow(), ["capture"]);
        assert!(!report.changed && report.settled);
        assert_eq!(report.frames_sampled, 1);
    }

    #[test]
    fn geometry_change_is_real_but_never_crops() {
        let base = LumaFrame::from_luma(100, (0, 0, 1920, 1080), vec![20u8; CV_W * CV_H]);
        // Same pixels, window moved: not settled, is a change, no crop.
        let moved = LumaFrame::from_luma(100, (120, 40, 1920, 1080), vec![20u8; CV_W * CV_H]);
        let d = moved.diff(&base);
        assert!(d.geometry_changed && d.is_visual_change() && !d.is_settled());
        assert!(d.is_widespread());
        assert_eq!(d.dirty_mask, 0);
        assert!(d.dirty_bbox_screen(moved.bounds, 48, None).is_none());

        // A comparable delta refuses mapping through stale bounds.
        let changed = popup_frame(100, (0, 0, 1920, 1080));
        let d = changed.diff(&base);
        assert!(d.dirty_bbox_screen((0, 0, 1920, 1080), 20, None).is_some());
        assert!(d.dirty_bbox_screen((120, 40, 1920, 1080), 20, None).is_none(),
            "crop through a moved window's bounds must be refused");

        // Malformed buffers never panic and never look settled.
        let short = LumaFrame::from_luma(100, (0, 0, 1920, 1080), vec![9u8; 17]);
        assert_eq!(short.luma.len(), CV_W * CV_H);
        let mut broken = base.clone();
        broken.luma.truncate(10);
        let d = broken.diff(&base);
        assert!(d.geometry_changed && !d.is_settled());
    }

    #[test]
    fn refined_dirty_bbox_excludes_duplicate_close_in_same_tile() {
        // 1920x1080 window: one tile is 240x180 screen px. A change at
        // the window close X (top-right CV pixels) must not crop the
        // whole tile, which also contains the tab close x to its left.
        let base = LumaFrame::from_luma(100, (0, 0, 1920, 1080), vec![30u8; CV_W * CV_H]);
        let mut px = vec![30u8; CV_W * CV_H];
        for y in 0..4 {
            for x in 92..96 {
                px[y * CV_W + x] = 230;
            }
        }
        let changed = LumaFrame::from_luma(100, (0, 0, 1920, 1080), px);
        let d = changed.diff(&base);
        assert!(d.is_visual_change(), "{d:?}");
        let bbox = d.dirty_bbox_screen((0, 0, 1920, 1080), 8, None).unwrap();
        // Refined box starts near x=1840-8, far right of the tile edge
        // (1680) where a tab close button would sit.
        assert!(bbox.0 > 1750, "crop must stay on the changed control: {bbox:?}");
        assert!(bbox.2 < 120, "crop must be tight: {bbox:?}");
    }

    #[test]
    fn caret_blink_is_settled_not_a_dead_zone() {
        // One tile, moderate MAD: neither old-settled nor visual change.
        // The wait must treat it as settled instead of burning its cap.
        let base = LumaFrame::from_luma(100, (0, 0, 1920, 1080), vec![20u8; CV_W * CV_H]);
        let mut px = vec![20u8; CV_W * CV_H];
        for y in 9..18 {
            for x in 12..24 {
                px[y * CV_W + x] = 30;
            }
        }
        let blink = LumaFrame::from_luma(100, (0, 0, 1920, 1080), px);
        let d = blink.diff(&base);
        assert!(!d.is_visual_change(), "{d:?}");
        assert!(d.is_settled(), "{d:?}");
    }

    #[test]
    fn capture_errors_retry_inside_budget_then_report_honestly() {
        let base = LumaFrame::from_luma(100, (0, 0, 1920, 1080), vec![20u8; CV_W * CV_H]);
        let changed = popup_frame(100, (0, 0, 1920, 1080));

        // Two transient failures, then the change: onset still found.
        let clock = FakeClock::new();
        let mut attempts = 0usize;
        let mut frames = vec![changed.clone(), changed].into_iter();
        let report = wait_for_visual_transition_impl(
            &base,
            1000,
            1000,
            16,
            || false,
            || {
                attempts += 1;
                if attempts <= 2 {
                    Err(anyhow!("transient"))
                } else {
                    Ok(frames.next().expect("frame"))
                }
            },
            |d| clock.advance(d),
            || clock.now(),
        );
        assert!(report.changed && report.settled, "{report:?}");
        assert_eq!(report.capture_errors, 2);
        assert_eq!(report.frames_sampled, 2);

        // Every capture fails: unknown, never "no change, settled".
        let clock = FakeClock::new();
        let report = wait_for_visual_transition_impl(
            &base,
            64,
            64,
            16,
            || false,
            || Err(anyhow!("display gone")),
            |d| clock.advance(d),
            || clock.now(),
        );
        assert!(!report.changed && !report.settled, "{report:?}");
        assert_eq!(report.frames_sampled, 0);
        assert!(report.capture_errors >= 4, "{report:?}");
        assert!(report.summary_tag().contains("unknown"));
        // Deadline respected: no poll overshoot past the onset budget.
        assert!(report.total_ms <= 64, "{report:?}");
    }

    #[test]
    fn slow_capture_cannot_claim_settled() {
        let base = LumaFrame::from_luma(100, (0, 0, 1920, 1080), vec![20u8; CV_W * CV_H]);
        let changed = popup_frame(100, (0, 0, 1920, 1080));
        let clock = FakeClock::new();
        let report = wait_for_visual_transition_impl(
            &base,
            750,
            380,
            24,
            || false,
            || {
                clock.advance(Duration::from_millis(200));
                Ok(changed.clone())
            },
            |d| clock.advance(d),
            || clock.now(),
        );
        assert!(report.changed && !report.settled, "{report:?}");
        assert_eq!(report.frames_sampled, 1);
        assert_eq!(report.onset_ms, Some(200), "onset measured after capture");
    }

    #[test]
    fn observation_gate_is_latest_wins_and_drops_stale() {
        let t0 = Instant::now();
        let mut gate = ObservationGate::new(Duration::from_millis(300), Duration::from_millis(1000));
        let scene = |v: u8, at_ms: u64| {
            let mut px = vec![20u8; CV_W * CV_H];
            for y in 10..28 {
                for x in 24..48 {
                    px[y * CV_W + x] = v;
                }
            }
            let mut f = LumaFrame::from_luma(100, (0, 0, 1920, 1080), px);
            f.captured_at = t0 + Duration::from_millis(at_ms);
            f
        };
        // First frame emits immediately.
        let (f, _) = gate.offer(scene(20, 0), t0).expect("first emits");
        assert!(f.is_fresh_at(t0, Duration::from_millis(1000)));
        // Unchanged scene never re-emits, however much time passes.
        assert!(gate.offer(scene(20, 5000), t0 + Duration::from_millis(5000)).is_none());
        // Change inside the rate limit is held, then replaced by a
        // newer change: only the newest pending frame ever emits.
        assert!(gate.offer(scene(220, 100), t0 + Duration::from_millis(100)).is_none());
        assert!(gate.has_pending());
        let newest = scene(120, 150);
        let newest_seq = newest.seq;
        assert!(gate.offer(newest, t0 + Duration::from_millis(150)).is_none());
        assert!(gate.poll(t0 + Duration::from_millis(200)).is_none(), "rate limited");
        let (f, d) = gate.poll(t0 + Duration::from_millis(300)).expect("pending emits");
        assert_eq!(f.seq, newest_seq, "latest wins, no stale backlog");
        assert!(d.is_visual_change());
        assert!(!gate.has_pending());
        // Scene reverting to the emitted state drops the pending change.
        assert!(gate.offer(scene(220, 350), t0 + Duration::from_millis(350)).is_none());
        assert!(gate.has_pending());
        assert!(gate.offer(scene(120, 400), t0 + Duration::from_millis(400)).is_none());
        assert!(!gate.has_pending(), "reverted pending must be dropped");
        // A pending frame that goes stale is dropped, never emitted.
        assert!(gate.offer(scene(220, 450), t0 + Duration::from_millis(450)).is_none());
        assert!(gate.poll(t0 + Duration::from_millis(2000)).is_none(), "stale pending dropped");
        // Reset: next frame is a fresh scene again.
        gate.reset();
        assert!(gate.offer(scene(120, 2100), t0 + Duration::from_millis(2100)).is_some());
    }

    #[test]
    fn crop_meta_clamps_inside_and_checks_freshness() {
        let meta = CropFrameMeta {
            frame_id: 7,
            account_scope: "acct-a".into(),
            orig_left: -1920,
            orig_top: 200,
            orig_width: 400,
            orig_height: 300,
            img_width: 200,
            img_height: 150,
            dpi_scale_pct: 150,
            monotonic_ms: 420,
            image_hash: 0x1234,
        };
        // One-past-the-edge pixel maps inside the crop, not outside it.
        let (x, y) = meta.image_to_screen(200, 150);
        assert!(x < -1920 + 400 && y < 200 + 300, "({x},{y})");
        assert_eq!(meta.image_to_screen(-5, -5), (-1920, 200));
        assert!(meta.is_fresh_at_ms(500, 100));
        assert!(!meta.is_fresh_at_ms(521, 100));
        assert!(!meta.is_fresh_at_ms(419, 100_000), "future timestamp is never fresh");
    }

    #[test]
    fn future_frame_is_never_fresh_and_stamped_frame_keeps_its_identity() {
        let t0 = Instant::now();
        let mut frame = LumaFrame::from_luma(7, (0, 0, 800, 600), vec![10u8; CV_W * CV_H]);
        frame.captured_at = t0 + Duration::from_secs(5);
        assert!(!frame.is_fresh_at(t0, Duration::from_secs(60)), "future frame is not fresh");
        // A frame derived from a screenshot shares that capture's
        // instant and sequence instead of minting a newer identity
        // for the same pixels.
        let stamped = LumaFrame::from_luma_at(7, (0, 0, 800, 600), vec![10u8; CV_W * CV_H], t0, 4242);
        assert_eq!(stamped.captured_at, t0);
        assert_eq!(stamped.seq, 4242);
        assert!(stamped.is_fresh_at(t0 + Duration::from_millis(50), Duration::from_millis(100)));
    }
}
