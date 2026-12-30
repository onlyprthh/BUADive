mod ink;
pub use ink::Ink;
use anyhow::{anyhow, Result};
use crate::panel::{monitor_at, pump_messages, Panel};
use fontdue::Font;
use crate::typography::{inter, measure_text, draw_text as draw_text_premul};
use serde::{Deserialize, Serialize};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AnnotationItem {
    #[serde(alias = "rect", alias = "highlight")]
    Box {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        #[serde(default)]
        color: Option<String>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        fill_alpha: Option<u8>,
    },
    #[serde(alias = "oval", alias = "ellipse")]
    Circle {
        cx: i32,
        cy: i32,
        rx: i32,
        #[serde(default)]
        ry: Option<i32>,
        #[serde(default)]
        color: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    Arrow {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        #[serde(default)]
        color: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    #[serde(alias = "polyline", alias = "stroke", alias = "freehand")]
    Line {
        points: Vec<(i32, i32)>,
        #[serde(default)]
        color: Option<String>,
        #[serde(default)]
        width: Option<f32>,
    },
    #[serde(alias = "text", alias = "callout")]
    Label {
        x: i32,
        y: i32,
        text: String,
        #[serde(default)]
        color: Option<String>,
    },
}

/// Hard bounds on one annotation batch. Items are model-supplied and
/// appends accumulate in the overlay loop, so an unbounded batch (or
/// unbounded appends) grew layout/render work quadratically and the
/// retained set without limit. 256 marks is far past any legible
/// overlay (Set-of-Mark caps at 48); line points are capped in total
/// for the same reason (one 1M-point polyline re-rendered per frame).
pub const MAX_ANNOTATION_ITEMS: usize = 256;
const MAX_ANNOTATION_POINTS: usize = 16_384;
/// Per-frame pixel budget: the old 3840x2160 surface, now spent on
/// tight clusters instead of one spanning surface (see
/// `annotation_frames`), so marks on far-apart monitors are not
/// clipped by a dimension cap and the empty gap between monitors is
/// never allocated or uploaded.
const MAX_FRAME_PIXELS: i64 = 3840 * 2160;
const MAX_FRAME_DIM: i64 = 16_384;
const MAX_ANNOTATION_PANELS: usize = 16;

/// What the annotation loop actually did with a batch, reported back
/// to the caller instead of assuming a queued batch was shown.
/// A queued `Show` can be superseded by a newer batch before it ever
/// renders (coalescing), evicted by the append cap, or lose clusters
/// to panel-creation failure — reporting "drew N" for any of those
/// was a false shown claim the model then reasoned from.
///
/// `Shown` means the loop retained every item, rendered it, and
/// presented it to its panel(s) (for ink-traced batches: panels are
/// allocated and the trace reveal is running). Panel presentation
/// itself is fire-and-forget at the OS layer on every platform, so
/// this is loop-level proof, not compositor proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnotateAck {
    Shown { items: usize, clusters: usize },
    Partial {
        retained_items: usize,
        total_items: usize,
        shown_clusters: usize,
        total_clusters: usize,
    },
    Dropped { items: usize, reason: &'static str },
    Cleared,
}

impl AnnotateAck {
    /// The count a caller may truthfully report as drawn. Anything
    /// short of a full `Shown` is an error naming the shortfall, so
    /// no caller can turn a dropped/partial batch into "drew N".
    pub fn shown_count(&self) -> Result<usize> {
        match self {
            AnnotateAck::Shown { items, .. } => Ok(*items),
            AnnotateAck::Partial {
                retained_items,
                total_items,
                shown_clusters,
                total_clusters,
            } => Err(anyhow!(
                "annotations only partially shown: {retained_items} of {total_items} item(s) retained, {shown_clusters} of {total_clusters} cluster(s) presented"
            )),
            AnnotateAck::Dropped { items, reason } => Err(anyhow!(
                "annotations not shown: {items} item(s) dropped ({reason})"
            )),
            AnnotateAck::Cleared => Err(anyhow!("annotations were cleared, not shown")),
        }
    }
}

/// Pure outcome mapping, separated from the loop so every
/// dropped/partial combination is testable without a desktop.
fn annotate_ack_outcome(
    retained_items: usize,
    total_items: usize,
    shown_clusters: usize,
    total_clusters: usize,
) -> AnnotateAck {
    if retained_items == 0 {
        return AnnotateAck::Dropped {
            items: total_items,
            reason: "evicted before it was shown",
        };
    }
    if total_clusters == 0 || shown_clusters == 0 {
        return AnnotateAck::Dropped {
            items: total_items,
            reason: "render produced no presentable cluster",
        };
    }
    if retained_items < total_items || shown_clusters < total_clusters {
        return AnnotateAck::Partial {
            retained_items,
            total_items,
            shown_clusters,
            total_clusters,
        };
    }
    AnnotateAck::Shown { items: total_items, clusters: total_clusters }
}

/// Bounded ack wait: a wedged loop must not hang the caller, and a
/// timeout is reported as unconfirmed (the batch may still appear),
/// never as dropped or shown.
fn await_ack(rx: &mpsc::Receiver<AnnotateAck>, timeout: Duration) -> Result<AnnotateAck> {
    match rx.recv_timeout(timeout) {
        Ok(ack) => Ok(ack),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(anyhow!(
            "annotation overlay ack not confirmed within {}ms; the batch may still appear",
            timeout.as_millis()
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(anyhow!(
            "annotation overlay ended before confirming; the batch was not shown"
        )),
    }
}

/// How long a caller waits for the loop to present a batch. Normal
/// acks land in one loop iteration (render + present); this only
/// bounds a wedged loop or a slow first panel spawn.
const ANNOTATE_ACK_TIMEOUT: Duration = Duration::from_millis(1500);

type AckTx = mpsc::SyncSender<AnnotateAck>;

enum AnnotateCmd {
    Show {
        items: Vec<AnnotationItem>,
        duration_ms: u64,
        append: bool,
        ink: Vec<Ink>,
        ack: Option<AckTx>,
    },
    Clear {
        ack: Option<AckTx>,
    },
}

/// Sender slot, not a bare OnceLock: if the overlay loop ever dies
/// (panel creation failure, panic), a OnceLock sender stayed dead
/// forever and every later annotation failed with "channel
/// closed" for the life of the process. The slot lets a failed
/// send respawn the loop once and retry.
/// Generation-tagged sender: ack-disconnect cleanup must only drop
/// the slot if it still holds the loop that died, never a newer loop
/// another caller already respawned (orphaning its panels).
static OVERLAY: OnceLock<Mutex<Option<(u64, mpsc::Sender<AnnotateCmd>)>>> = OnceLock::new();
static OVERLAY_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn overlay_slot() -> &'static Mutex<Option<(u64, mpsc::Sender<AnnotateCmd>)>> {
    OVERLAY.get_or_init(|| Mutex::new(None))
}

/// Respawn only over the loop that died (or an empty slot): a
/// concurrent caller may already have respawned, and replacing its
/// slot orphans that live loop — its channel closes once the
/// caller's clone drops and its marks vanish after acking Shown.
fn should_respawn(slot_generation: Option<u64>, dead_generation: u64) -> bool {
    slot_generation.is_none_or(|g| g == dead_generation)
}

fn overlay_tx(dead: Option<u64>) -> Result<(u64, mpsc::Sender<AnnotateCmd>)> {
    let mut slot = overlay_slot().lock().unwrap();
    if let Some((generation, tx)) = slot.as_ref() {
        if dead.is_none_or(|dead| !should_respawn(Some(*generation), dead)) {
            return Ok((*generation, tx.clone()));
        }
    }
    let (tx, rx) = mpsc::channel::<AnnotateCmd>();
    std::thread::Builder::new()
        .name("buadive-screen-annotate".into())
        .spawn(move || {
            if let Err(e) = run_annotate_loop(rx) {
                tracing::warn!("Screen annotation overlay loop ended: {e:#}");
            }
        })?;
    let generation = OVERLAY_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *slot = Some((generation, tx.clone()));
    Ok((generation, tx))
}

fn drop_overlay_if(generation: u64) {
    let mut slot = overlay_slot().lock().unwrap();
    if slot.as_ref().is_some_and(|(g, _)| *g == generation) {
        *slot = None;
    }
}

/// Draws one or more click-through highlights, boxes, circles, arrows, freehand lines, and
/// callout labels directly over the user's Windows desktop without stealing focus or blocking input.
///
/// `duration_ms == 0` persists until `clear_screen_annotations()` is called; default is 9000 ms.
pub fn show_screen_annotations(
    items: Vec<AnnotationItem>,
    duration_ms: u64,
    append: bool,
) -> Result<usize> {
    show_with_pointer(items, duration_ms, append, None, 0)
}

/// Preview the stroke independently of native input. Numbered controls and
/// large multi-mark overlays appear immediately so they remain usable.
pub fn show_with_pointer(
    items: Vec<AnnotationItem>, duration_ms: u64, append: bool,
    cursor: Option<&crate::CursorAnimator>, glide_ms: u64,
) -> Result<usize> {
    validate_annotation_items(&items)?;
    validate_annotations_on_screen(&items, monitor_at)?;
    let strokes = cursor.map_or_else(Vec::new, |_| {
        Ink::sequence(&items, Instant::now(), glide_ms)
    });
    // Queue the marks before tracing them with the pointer: tracing
    // first pointed at marks that never appeared when the send
    // failed. A dead loop respawns once and the send retries. The
    // caller then waits for the loop's ack: only a full Shown may be
    // reported as drawn, and only then does the pointer trace marks
    // that provably exist.
    let (ack_tx, ack_rx) = mpsc::sync_channel(1);
    let cmd = AnnotateCmd::Show {
        ink: strokes.clone(),
        items,
        duration_ms,
        append,
        ack: Some(ack_tx),
    };
    let (generation, tx) = overlay_tx(None)?;
    let generation = match tx.send(cmd) {
        Ok(()) => generation,
        Err(mpsc::SendError(cmd)) => {
            let (generation, tx) = overlay_tx(Some(generation))?;
            tx.send(cmd)
                .map_err(|_| anyhow!("screen annotation overlay channel closed"))?;
            generation
        }
    };
    let ack = match await_ack(&ack_rx, ANNOTATE_ACK_TIMEOUT) {
        Ok(ack) => ack,
        Err(e) => {
            if e.to_string().contains("ended before") {
                // Dead loop: drop its slot (generation-checked) so
                // the next show respawns instead of queueing into a
                // corpse. No retry here: the batch may have been
                // presented before the loop died, and an append
                // retry would duplicate it.
                drop_overlay_if(generation);
            }
            return Err(e);
        }
    };
    let count = ack.shown_count()?;
    if let Some(c) = cursor {
        if strokes.is_empty() { c.hide(); } else { c.trace(strokes); }
    }
    Ok(count)
}

/// Every rejection that must happen before queueing: a batch that
/// cannot render as asked must never reach the loop, where it would
/// be acked Shown for marks that do not match the request.
fn validate_annotation_items(items: &[AnnotationItem]) -> Result<()> {
    if items.is_empty() {
        return Err(anyhow!("annotate_screen requires at least one annotation item"));
    }
    if items.len() > MAX_ANNOTATION_ITEMS {
        return Err(anyhow!(
            "annotate_screen accepts at most {MAX_ANNOTATION_ITEMS} items, got {}",
            items.len()
        ));
    }
    let points: usize = items
        .iter()
        .map(|item| match item {
            AnnotationItem::Line { points, .. } => points.len(),
            _ => 0,
        })
        .sum();
    if points > MAX_ANNOTATION_POINTS {
        return Err(anyhow!(
            "annotate_screen accepts at most {MAX_ANNOTATION_POINTS} line points, got {points}"
        ));
    }
    // Items that render nothing — or render as a different mark than
    // asked — must not be queued and then reported as drawn: a
    // <2-point line draws no stroke, an empty label has no callout
    // extent and is skipped by clustering entirely, and degenerate
    // geometry is silently redrawn by the renderer (width/radius
    // clamped to a 6px minimum, negative radii absolutised), so a
    // zero-width box acked Shown as a 6px blob at its corner.
    for item in items {
        match item {
            AnnotationItem::Box { width, height, .. } if *width <= 0 || *height <= 0 => {
                return Err(anyhow!(
                    "annotate_screen box items require positive width and height, got {width}x{height}"
                ));
            }
            AnnotationItem::Circle { rx, ry, .. }
                if *rx <= 0 || ry.is_some_and(|ry| ry <= 0) =>
            {
                return Err(anyhow!(
                    "annotate_screen circle items require positive radii, got rx={rx} ry={ry:?}"
                ));
            }
            AnnotationItem::Arrow { from_x, from_y, to_x, to_y, .. }
                if from_x == to_x && from_y == to_y =>
            {
                return Err(anyhow!(
                    "annotate_screen arrow items require distinct from/to points"
                ));
            }
            AnnotationItem::Line { points, .. } if points.len() < 2 => {
                return Err(anyhow!("annotate_screen line items require at least 2 points"));
            }
            AnnotationItem::Line { points, .. }
                if points.iter().all(|p| *p == points[0]) =>
            {
                return Err(anyhow!(
                    "annotate_screen line items require at least 2 distinct points"
                ));
            }
            AnnotationItem::Label { text, .. } if text.trim().is_empty() => {
                return Err(anyhow!("annotate_screen label items require non-empty text"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Reject marks that lie entirely off every display. `monitor_at`
/// answers the NEAREST monitor, so an off-screen mark used to render
/// a panel nobody could see — its callout clamped onto the nearest
/// screen, detached from the mark — and ack Shown. Partially visible
/// marks still draw (the visible part is the point), and a monitor
/// lookup that cannot answer never rejects on a guess.
fn validate_annotations_on_screen(
    items: &[AnnotationItem],
    monitor_at: impl Fn(i32, i32) -> Option<(i32, i32, i32, i32)>,
) -> Result<()> {
    // Last monitor answered: a batch clustered on one display (the
    // common case) costs one lookup, not one per item — on Linux the
    // lookup is a helper IPC round-trip.
    let mut cached_monitor: Option<(i32, i32, i32, i32)> = None;
    for item in items {
        // Standalone labels have no shape extent; their anchor plus
        // callout height is the extent that must touch a display.
        let extent = match item {
            AnnotationItem::Label { x, y, .. } => {
                (*x as i64, *y as i64, *x as i64 + 1, *y as i64 + 30)
            }
            _ => match item_extent(item, None) {
                Some(extent) => extent,
                None => continue,
            },
        };
        let (l, t, r, b) = extent;
        let clamp = |v: i64| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let intersects = |m: (i32, i32, i32, i32)| {
            // Half-open: starting exactly at a display edge shows nothing.
            l < m.2 as i64 && (m.0 as i64) < r && t < m.3 as i64 && (m.1 as i64) < b
        };
        // Centre first (the common on-screen path costs one lookup).
        // Only a would-reject pays corner lookups: a huge mark whose
        // centre sits nearer a diagonal monitor it does not touch,
        // while a corner reaches another display, is still visible.
        let probes = [
            (clamp((l + r) / 2), clamp((t + b) / 2)),
            (clamp(l), clamp(t)),
            (clamp(r - 1), clamp(t)),
            (clamp(l), clamp(b - 1)),
            (clamp(r - 1), clamp(b - 1)),
        ];
        let mut answered = false;
        let mut visible = false;
        for (px, py) in probes {
            if let Some(m) = cached_monitor {
                if px >= m.0 && px < m.2 && py >= m.1 && py < m.3 {
                    answered = true;
                    visible = true;
                    break;
                }
            }
            match monitor_at(px, py) {
                Some(monitor) => {
                    answered = true;
                    cached_monitor = Some(monitor);
                    if intersects(monitor) {
                        visible = true;
                        break;
                    }
                }
                None => break,
            }
        }
        if answered && !visible {
            return Err(anyhow!(
                "annotate_screen item at ({l},{t})..({r},{b}) is entirely off-screen;                  convert screenshot pixels to real screen coordinates inside a display"
            ));
        }
    }
    Ok(())
}

/// Immediately hides and clears all active on-screen annotations.
/// Waits for the loop to confirm the panels are hidden: returning
/// before that let a following screenshot capture the marks it was
/// clearing (callers were sleeping a guessed 28ms instead).
pub fn clear_screen_annotations() -> Result<()> {
    let slot = {
        let slot = overlay_slot().lock().unwrap();
        slot.as_ref().map(|(generation, tx)| (*generation, tx.clone()))
    };
    let Some((generation, tx)) = slot else {
        return Ok(()); // No loop ever ran: nothing is shown.
    };
    let (ack_tx, ack_rx) = mpsc::sync_channel(1);
    if tx.send(AnnotateCmd::Clear { ack: Some(ack_tx) }).is_err() {
        // Dead loop: its panels died with it, so the marks are gone.
        // Drop the sender so the next show respawns.
        drop_overlay_if(generation);
        return Ok(());
    }
    match await_ack(&ack_rx, ANNOTATE_ACK_TIMEOUT) {
        Ok(AnnotateAck::Cleared) => Ok(()),
        Ok(other) => Err(anyhow!("annotation clear was not confirmed ({other:?})")),
        Err(e) => {
            if e.to_string().contains("ended before") {
                drop_overlay_if(generation);
                // Loop died after accepting the clear: panels are
                // dropped with it, so nothing remains visible.
                return Ok(());
            }
            Err(anyhow!("annotation clear not confirmed; marks may still be visible ({e})"))
        }
    }
}

/// Reveal the current stroke while retaining completed marks, including earlier appends.
pub fn annotation_frame(
    items: &[AnnotationItem], strokes: &[Ink], now: Instant,
) -> Option<(i32, i32, Pixmap)> {
    annotation_frames(items, strokes, now).into_iter().next()
}

/// Every cluster frame for the current ink state. Marks are grouped
/// into spatial clusters whose bounding boxes fit the per-frame
/// pixel budget, one click-through panel per cluster: marks on two
/// far-apart monitors (negative-coordinate left display + primary,
/// stacked 4K, triple-wide) each render tight instead of sharing one
/// spanning surface that a 3840x2160 dimension clamp used to clip —
/// the right/bottom monitor's marks simply never appeared. Total
/// uploaded pixels never exceed the marks' own extent (the empty
/// inter-monitor gap is not allocated), so this is strictly cheaper
/// than the spanning surface it replaces.
pub fn annotation_frames(
    items: &[AnnotationItem], strokes: &[Ink], now: Instant,
) -> Vec<(i32, i32, Pixmap)> {
    let visible;
    let items = if let Some(i) = strokes.iter().position(|s| now < s.end()) {
        let ink = &strokes[i];
        let Some(index) = items.len().checked_sub(strokes.len()).map(|base| base + i) else {
            return Vec::new();
        };
        let (previous, rest) = items.split_at(index.min(items.len()));
        let Some(last) = rest.first() else {
            return Vec::new();
        };
        if ink.progress(now) <= 0. {
            visible = previous.to_vec();
        } else {
            visible = {
                let mut v = previous.to_vec();
                v.push(ink.partial(last, now));
                v
            };
        }
        &visible
    } else {
        items
    };
    render_clusters(items, inter(true))
}

/// Total clustered surface area, for the ink-animation gate: animating
/// re-renders and re-uploads every cluster per frame, so the gate is
/// on summed cluster area, not one spanning bounding box (two small
/// marks on far monitors animate cheaply; one huge mark does not).
fn clustered_area(items: &[AnnotationItem]) -> i64 {
    let labels = layout_labels(items, inter(true));
    cluster_indices(items, &labels)
        .iter()
        .map(|cluster| {
            bounds(
                &cluster.iter().map(|&i| items[i].clone()).collect::<Vec<_>>(),
                &cluster.iter().map(|&i| labels[i].clone()).collect::<Vec<_>>(),
            )
            .map_or(0, |(_, _, w, h)| w as i64 * h as i64)
        })
        .sum()
}

/// Reduce a drained burst to the commands that can still matter.
/// A `Clear` or a non-append `Show` resets the overlay state, so
/// everything queued before the last reset is superseded: rendering
/// it first only flashes stale marks (and re-renders clusters the
/// next command immediately replaces) while rapid successive
/// annotation commands queue up behind each render. Appends after
/// the last reset accumulate and are all kept, in order.
fn coalesce_cmds(cmds: Vec<AnnotateCmd>) -> Vec<AnnotateCmd> {
    let last_reset = cmds.iter().rposition(|cmd| match cmd {
        AnnotateCmd::Clear { .. } => true,
        AnnotateCmd::Show { append, .. } => !append,
    });
    match last_reset {
        Some(at) if at > 0 => {
            // Superseded commands still get their ack: a dropped
            // batch's caller must learn it was never shown, and a
            // superseded clear's prior marks were cleared by the
            // reset that replaced it.
            let mut kept = Vec::with_capacity(cmds.len() - at);
            for (i, cmd) in cmds.into_iter().enumerate() {
                if i >= at {
                    kept.push(cmd);
                    continue;
                }
                match cmd {
                    AnnotateCmd::Show { items, ack, .. } => {
                        if let Some(ack) = ack {
                            let _ = ack.send(AnnotateAck::Dropped {
                                items: items.len(),
                                reason: "superseded by a newer annotation batch before it was shown",
                            });
                        }
                    }
                    AnnotateCmd::Clear { ack } => {
                        if let Some(ack) = ack {
                            let _ = ack.send(AnnotateAck::Cleared);
                        }
                    }
                }
            }
            kept
        }
        _ => cmds,
    }
}

/// One batch awaiting its ack in the loop iteration that presents it.
/// `id` tags the batch's items in the parallel `origins` vec so
/// append-cap eviction is attributed to the batch that lost items.
struct PendingAck {
    id: usize,
    total: usize,
    tx: AckTx,
}

fn run_annotate_loop(rx: mpsc::Receiver<AnnotateCmd>) -> Result<()> {
    // One panel per spatial cluster, grown on demand and reused:
    // creating a layered window (or a Linux overlay process) per
    // batch would cost more than the render it presents.
    let mut panels = vec![Panel::new(
        "BUADiveScreenAnnotateClass",
        "BUADive Screen Annotations",
    )?];
    let mut items: Vec<AnnotationItem> = Vec::new();
    // Parallel to `items`: which pending batch each item came from
    // (None = shown by an earlier burst, already acked). Bounded by
    // MAX_ANNOTATION_ITEMS like `items` itself.
    let mut origins: Vec<Option<usize>> = Vec::new();
    let mut next_ack_id = 0usize;
    let mut expires: Option<Instant> = None;
    let mut ink = Vec::new();
    let mut visible = 0usize;
    let mut cached: Vec<(i32, i32, Pixmap)> = Vec::new();
    loop {
        pump_messages();
        let fading = expires.is_some_and(|end| end.saturating_duration_since(Instant::now()) <= Duration::from_millis(175));
        let wait = if !ink.is_empty() || fading { 14 } else { 100 };
        let mut dirty = !ink.is_empty();
        let mut raise_pending = false;
        let mut pending_acks: Vec<PendingAck> = Vec::new();
        let mut pending_clears: Vec<AckTx> = Vec::new();
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(first) => {
                // Drain the burst and drop superseded batches: rapid
                // successive commands must not each render/present
                // stale marks on their way to the current one.
                let burst = coalesce_cmds(
                    std::iter::once(first).chain(rx.try_iter().take(64)).collect(),
                );
                for cmd in burst {
                    match cmd {
                        AnnotateCmd::Show { items: added, duration_ms, append, ink: trace, ack } => {
                            if !append { items.clear(); origins.clear(); }
                            let id = next_ack_id;
                            next_ack_id += 1;
                            if let Some(tx) = ack {
                                pending_acks.push(PendingAck { id, total: added.len(), tx });
                            }
                            origins.extend(std::iter::repeat_n(Some(id), added.len()));
                            items.extend(added);
                            // Appends accumulate: retain only the newest batchful
                            // so repeated appends cannot grow the overlay (and
                            // every re-render) without bound. Origins drain in
                            // lockstep so eviction is acked to the losing batch.
                            if items.len() > MAX_ANNOTATION_ITEMS {
                                let excess = items.len() - MAX_ANNOTATION_ITEMS;
                                items.drain(..excess);
                                origins.drain(..excess);
                            }
                            // Avoid repeatedly uploading a full virtual desktop to a layered window.
                            ink = trace;
                            if !ink.is_empty() && clustered_area(&items) > 1_200_000 {
                                ink.clear();
                            }
                            let end = ink.last().map_or_else(Instant::now, Ink::end);
                            expires = (duration_ms != 0).then(|| end + Duration::from_millis(duration_ms.clamp(500, 120_000)));
                            dirty = true;
                            raise_pending = true;
                        }
                        AnnotateCmd::Clear { ack } => {
                            // Clear the state now, not only via expiry:
                            // an append later in this same burst used
                            // to resurrect the cleared marks by
                            // extending the still-populated item vec
                            // under a fresh expiry.
                            items.clear();
                            origins.clear();
                            ink.clear();
                            expires = Some(Instant::now());
                            if let Some(tx) = ack {
                                pending_clears.push(tx);
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        let alpha = expires.map_or(1., |end| (end.saturating_duration_since(now).as_secs_f32()/0.16).min(1.));
        if alpha <= 0. {
            items.clear();
            origins.clear();
            expires = None;
            ink.clear();
            cached.clear();
        } else if dirty {
            cached = annotation_frames(&items, &ink, now);
            if ink.last().is_some_and(|stroke| now >= stroke.end()) { ink.clear(); }
        }
        // Clusters the full item set needs, for ack honesty: the
        // first ink frame may render only earlier marks (or none),
        // so cached.len() alone would ack a traced batch as dropped
        // or partial while its panels are still being allocated.
        // Computed once per burst that carries acks, never per frame.
        let expected_clusters = if pending_acks.is_empty() || items.is_empty() {
            0
        } else {
            cluster_indices(&items, &layout_labels(&items, inter(true))).len()
        };
        let panel_target = cached.len().max(expected_clusters).min(MAX_ANNOTATION_PANELS);
        while panels.len() < panel_target {
            match Panel::new("BUADiveScreenAnnotateClass", "BUADive Screen Annotations") {
                Ok(panel) => panels.push(panel),
                Err(_) => break,
            }
        }
        let shown = cached.len().min(panels.len());
        for (panel, (x, y, frame)) in panels.iter().zip(cached.iter()).take(shown) {
            if dirty || alpha < 1. { panel.present(*x, *y, frame, alpha); }
        }
        if shown != visible {
            for (i, panel) in panels.iter().enumerate() {
                if i < shown && i >= visible {
                    panel.raise();
                    panel.set_visible(true);
                } else if i >= shown && i < visible {
                    panel.set_visible(false);
                }
            }
            visible = shown;
        } else if raise_pending && shown > 0 {
            // A new batch on already-visible panels: another topmost
            // surface (notch, caption, cursor) may have taken the
            // top slot since these panels were shown, burying the
            // new marks. Re-assert once per batch, never per frame.
            for panel in panels.iter().take(shown) {
                panel.raise();
            }
        }
        // Resolve this burst's acks now that presentation for the
        // iteration is done. With ink running, allocated panels are
        // the proof (frames reveal over the next iterations, dirty
        // every frame); without ink, only actually-rendered cached
        // clusters count, so a render failure acks Dropped/Partial.
        if !pending_acks.is_empty() {
            let shown_clusters = if ink.is_empty() {
                shown.min(expected_clusters)
            } else {
                panels.len().min(expected_clusters)
            };
            for pending in pending_acks {
                let retained = origins.iter().filter(|o| **o == Some(pending.id)).count();
                let _ = pending.tx.send(annotate_ack_outcome(
                    retained,
                    pending.total,
                    shown_clusters,
                    expected_clusters,
                ));
            }
        }
        for tx in pending_clears {
            let _ = tx.send(AnnotateAck::Cleared);
        }
    }
    Ok(())
}

const CALLOUT_PADDING: i32 = 12;

// Lay out callouts once in screen coordinates, before allocating the transparent surface.
#[derive(Clone)]
struct Callout {
    x: i32, y: i32, width: i32, text: String,
}

fn callout(item: &AnnotationItem, font: Option<&Font>) -> Option<Callout> {
    let (x, top, bottom, label, standalone) = match item {
        AnnotationItem::Box { x, y, height, label, .. } =>
            (*x, *y, y.saturating_add(*height), label.as_ref()?, false),
        AnnotationItem::Circle { cx, cy, rx, ry, label, .. } => {
            let r = ry.unwrap_or(*rx).saturating_abs();
            (cx.saturating_sub(rx.saturating_abs()), cy.saturating_sub(r), cy.saturating_add(r), label.as_ref()?, false)
        }
        AnnotationItem::Arrow { from_x, from_y, label, .. } =>
            (*from_x, *from_y, *from_y, label.as_ref()?, false),
        AnnotationItem::Label { x, y, text, .. } => (*x, *y, *y, text, true),
        AnnotationItem::Line { .. } => return None,
    };
    // Cap before splitting: a megabyte label re-split on every ink
    // frame bought nothing — the callout fits ~340px of text.
    let label: &str = match label.char_indices().nth(512) {
        Some((byte, _)) => &label[..byte],
        None => label,
    };
    let text = label.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() { return None; }
    let text = crate::typography::fit(&text, 14., font, 340.);
    let width = measure_text(&text, 14., font).ceil() as i32 + 2 * CALLOUT_PADDING;
    let mut pos = Callout { x, y: if standalone { top } else { top.saturating_sub(38) }, width, text };
    let screen = monitor_at(x, top);
    let fits = |x: i32| screen.is_none_or(|(l, _, r, _)| x as i64 >= l as i64 + 6 && x as i64 + width as i64 <= r as i64 - 6);
    match item {
        AnnotationItem::Arrow { from_x, from_y, to_x, to_y, .. } => {
            // Put the caption behind the tail so even an upward arrow stays legible.
            let behind = if to_x >= from_x { from_x.saturating_sub(width).saturating_sub(9) } else { from_x.saturating_add(9) };
            if fits(behind) {
                pos.x = behind;
                pos.y = from_y.saturating_sub(15);
            } else if to_y < from_y {
                pos.y = from_y.saturating_add(8);
            }
        }
        AnnotationItem::Circle { cx, cy, rx, .. } => {
            // Beside a small control keeps the row above it unobstructed.
            let left = cx.saturating_sub(rx.saturating_abs()).saturating_sub(width).saturating_sub(10);
            let right = cx.saturating_add(rx.saturating_abs()).saturating_add(10);
            if let Some(side) = [left, right].into_iter().find(|x| fits(*x)) {
                pos.x = side;
                pos.y = cy.saturating_sub(15);
            }
        }
        _ => {}
    }
    if let Some((left, screen_top, right, screen_bottom)) = screen {
        pos.x = pos.x.clamp(left.saturating_add(6), right.saturating_sub(width).saturating_sub(6).max(left.saturating_add(6)));
        if !standalone && pos.y < screen_top.saturating_add(6) { pos.y = bottom.saturating_add(8); }
        pos.y = pos.y.clamp(screen_top.saturating_add(6), screen_bottom.saturating_sub(36).max(screen_top.saturating_add(6)));
    }
    Some(pos)
}

/// One optional callout per item, index-aligned with `items`, so a
/// spatial cluster renders exactly its own labels (layout/collision
/// decisions are made once, globally, before clustering).
fn layout_labels(items: &[AnnotationItem], font: Option<&Font>) -> Vec<Option<Callout>> {
    // Marked-target extents (boxes/circles), computed once: a
    // callout must not cover a neighbouring marked control — the
    // default row above a stacked control is exactly where the
    // control above it sits. Arrows/lines are excluded: their
    // bounding box is mostly empty space the label may use.
    let targets: Vec<(i64, i64, i64, i64)> = items
        .iter()
        .filter(|item| matches!(item, AnnotationItem::Box { .. } | AnnotationItem::Circle { .. }))
        .filter_map(|item| item_extent(item, None))
        .collect();
    let mut placed: Vec<Callout> = Vec::new();
    let mut out: Vec<Option<Callout>> = Vec::with_capacity(items.len());
    for item in items {
        let Some(mut label) = callout(item, font) else {
            out.push(None);
            continue;
        };
        // Explicit text and numbered hints keep their exact screen coordinates.
        if !matches!(item, AnnotationItem::Label { .. }) {
            let screen = monitor_at(label.x, label.y);
            let covers_target = |y: i32| {
                targets.iter().any(|&(l, t, r, b)| {
                    (label.x as i64) < r
                        && l < label.x as i64 + label.width as i64
                        && (y as i64) < b
                        && t < y as i64 + 30
                })
            };
            let covers_placed = |y: i32| {
                placed.iter().any(|p| (p.y as i64 - y as i64).abs() < 34 && (label.x as i64) < p.x as i64 + p.width as i64 + 4
                    && (p.x as i64) < label.x as i64 + label.width as i64 + 4)
            };
            // First row covering neither a target nor a placed
            // callout; failing that, the first row covering no
            // target (a callout over a callout is illegible, a
            // callout over the marked control hides the point).
            let mut target_free: Option<i32> = None;
            for offset in [0, -36, 36, -72, 72] {
                let y = label.y.saturating_add(offset);
                if screen.is_some_and(|(_, top, _, bottom)| (y as i64) < top as i64 + 4 || y as i64 + 34 > bottom as i64) { continue; }
                if covers_target(y) { continue; }
                if target_free.is_none() { target_free = Some(y); }
                if !covers_placed(y) {
                    target_free = Some(y);
                    break;
                }
            }
            if let Some(y) = target_free {
                label.y = y;
            }
        }
        placed.push(label.clone());
        out.push(Some(label));
    }
    out
}

pub fn compute_bounds(items: &[AnnotationItem]) -> Option<(i32, i32, i32, i32)> {
    let labels = layout_labels(items, inter(true));
    bounds(items, &labels)
}

/// Screen-space extent `(l, t, r, b)` of one item plus its callout,
/// in i64 so model-supplied i32 extremes cannot wrap.
fn item_extent(item: &AnnotationItem, label: Option<&Callout>) -> Option<(i64, i64, i64, i64)> {
    let mut extent: Option<(i64, i64, i64, i64)> = None;
    let mut include = |x: i64, y: i64| {
        extent = Some(match extent {
            None => (x, y, x, y),
            Some((l, t, r, b)) => (l.min(x), t.min(y), r.max(x), b.max(y)),
        });
    };
    match item {
        AnnotationItem::Box { x, y, width, height, .. } => {
            include(*x as i64, *y as i64);
            include(
                x.saturating_add((*width).max(6)) as i64,
                y.saturating_add((*height).max(6)) as i64,
            );
        }
        AnnotationItem::Circle { cx, cy, rx, ry, .. } => {
            let ry = ry.unwrap_or(*rx).saturating_abs().max(6) as i64;
            let rx = rx.saturating_abs() as i64;
            include(*cx as i64 - rx, *cy as i64 - ry);
            include(*cx as i64 + rx, *cy as i64 + ry);
        }
        AnnotationItem::Arrow { from_x, from_y, to_x, to_y, .. } => {
            include(*from_x as i64, *from_y as i64);
            include(*to_x as i64, *to_y as i64);
        }
        AnnotationItem::Line { points, .. } => {
            for &(x, y) in points {
                include(x as i64, y as i64);
            }
        }
        AnnotationItem::Label { .. } => {}
    }
    if let Some(label) = label {
        include(label.x as i64, label.y as i64);
        include(
            label.x.saturating_add(label.width) as i64,
            label.y.saturating_add(30) as i64,
        );
    }
    extent
}

fn bounds(items: &[AnnotationItem], labels: &[Option<Callout>]) -> Option<(i32, i32, i32, i32)> {
    let mut extent: Option<(i64, i64, i64, i64)> = None;
    for (item, label) in items.iter().zip(labels.iter()) {
        if let Some((l, t, r, b)) = item_extent(item, label.as_ref()) {
            extent = Some(match extent {
                None => (l, t, r, b),
                Some((el, et, er, eb)) => (el.min(l), et.min(t), er.max(r), eb.max(b)),
            });
        }
    }
    let (l, t, r, b) = extent?;
    let mut w = (r - l + 40).clamp(16, MAX_FRAME_DIM);
    let mut h = (b - t + 40).clamp(16, MAX_FRAME_DIM);
    // One item larger than the whole budget (a full-8K box, garbage
    // i32-extreme geometry): shrink both axes proportionally so the
    // allocation stays bounded and the visible corner keeps the
    // item's aspect, instead of the old per-axis 3840/2160 clamp
    // that also clipped ordinary multi-monitor marks.
    if w * h > MAX_FRAME_PIXELS {
        let scale = (MAX_FRAME_PIXELS as f64 / (w * h) as f64).sqrt();
        w = ((w as f64 * scale) as i64).clamp(16, MAX_FRAME_DIM);
        h = ((h as f64 * scale) as i64).clamp(16, MAX_FRAME_DIM);
        if w * h > MAX_FRAME_PIXELS {
            h = (MAX_FRAME_PIXELS / w).clamp(16, MAX_FRAME_DIM);
        }
    }
    Some((
        (l - 20).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        (t - 20).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        w as i32,
        h as i32,
    ))
}

/// Greedy first-fit spatial clusters: an item joins the first cluster
/// whose bounding box still fits the frame budget, else starts a new
/// one (up to the panel cap; past it, the item joins the cluster it
/// grows least). Item order is preserved inside each cluster, so
/// overlap z-order is unchanged where marks actually overlap.
fn cluster_indices(items: &[AnnotationItem], labels: &[Option<Callout>]) -> Vec<Vec<usize>> {
    let mut clusters: Vec<(Vec<usize>, (i64, i64, i64, i64))> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let Some(extent) = item_extent(item, labels.get(i).and_then(Option::as_ref)) else {
            continue;
        };
        let fits = |bbox: (i64, i64, i64, i64)| {
            let w = bbox.2 - bbox.0 + 40;
            let h = bbox.3 - bbox.1 + 40;
            w <= MAX_FRAME_DIM && h <= MAX_FRAME_DIM && w.max(16) * h.max(16) <= MAX_FRAME_PIXELS
        };
        let can_open = clusters.len() < MAX_ANNOTATION_PANELS;
        let joined = clusters.iter_mut().find(|(_, bbox)| {
            fits((
                bbox.0.min(extent.0),
                bbox.1.min(extent.1),
                bbox.2.max(extent.2),
                bbox.3.max(extent.3),
            ))
        });
        match joined {
            Some((members, bbox)) => {
                *bbox = (
                    bbox.0.min(extent.0),
                    bbox.1.min(extent.1),
                    bbox.2.max(extent.2),
                    bbox.3.max(extent.3),
                );
                members.push(i);
            }
            None if can_open => {
                clusters.push((vec![i], extent));
            }
            None => {
                // Panel cap reached: grow the least, never drop a mark.
                let (members, bbox) = clusters
                    .iter_mut()
                    .min_by_key(|(_, bbox)| {
                        let w = bbox.2.max(extent.2) - bbox.0.min(extent.0);
                        let h = bbox.3.max(extent.3) - bbox.1.min(extent.1);
                        w.saturating_mul(h)
                    })
                    .expect("clusters non-empty at panel cap");
                *bbox = (
                    bbox.0.min(extent.0),
                    bbox.1.min(extent.1),
                    bbox.2.max(extent.2),
                    bbox.3.max(extent.3),
                );
                members.push(i);
            }
        }
    }
    clusters.into_iter().map(|(members, _)| members).collect()
}

fn render_clusters(items: &[AnnotationItem], font: Option<&Font>) -> Vec<(i32, i32, Pixmap)> {
    let labels = layout_labels(items, font);
    cluster_indices(items, &labels)
        .into_iter()
        .filter_map(|cluster| {
            let subset: Vec<AnnotationItem> =
                cluster.iter().map(|&i| items[i].clone()).collect();
            let subset_labels: Vec<Option<Callout>> =
                cluster.iter().map(|&i| labels[i].clone()).collect();
            render_subset(&subset, &subset_labels, font)
        })
        .collect()
}

fn render_annotations(items: &[AnnotationItem], font: Option<&Font>) -> Option<(i32, i32, Pixmap)> {
    let labels = layout_labels(items, font);
    render_subset(items, &labels, font)
}

fn render_subset(
    items: &[AnnotationItem],
    labels: &[Option<Callout>],
    font: Option<&Font>,
) -> Option<(i32, i32, Pixmap)> {
    let (ox, oy, w, h) = bounds(items, labels)?;
    let mut pixmap = Pixmap::new(w as u32, h as u32)?;

    for item in items {
        match item {
            AnnotationItem::Box {
                x,
                y,
                width,
                height,
                color,
                label: _,
                fill_alpha,
            } => {
                let rgb = parse_color(color.as_deref());
                let lx = (*x as i64 - ox as i64) as f32;
                let ly = (*y as i64 - oy as i64) as f32;
                let lw = (*width).max(6) as f32;
                let lh = (*height).max(6) as f32;

                // Translucent highlight fill + crisp accent outline
                if let Some(path) = rounded_rect(lx, ly, lw, lh, 7.0) {
                    let mut fill = Paint::default();
                    fill.set_color(Color::from_rgba8(
                        rgb.0,
                        rgb.1,
                        rgb.2,
                        fill_alpha.unwrap_or(18),
                    ));
                    fill.anti_alias = true;
                    pixmap.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);

                    let mut border = Paint::default();
                    border.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 245));
                    border.anti_alias = true;
                    pixmap.stroke_path(
                        &path,
                        &border,
                        &Stroke { width: 2.0, ..Stroke::default() },
                        Transform::identity(),
                        None,
                    );
                }

            }

            AnnotationItem::Circle {
                cx,
                cy,
                rx,
                ry,
                color,
                label: _,
            } => {
                let rgb = parse_color(color.as_deref());
                let lcx = (*cx as i64 - ox as i64) as f32;
                let lcy = (*cy as i64 - oy as i64) as f32;
                let rx_f = rx.saturating_abs().max(6) as f32;
                let ry_f = ry.unwrap_or(*rx).saturating_abs().max(6) as f32;

                if let Some(path) = ellipse_path(lcx, lcy, rx_f, ry_f) {
                    let mut fill = Paint::default();
                    fill.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 17));
                    fill.anti_alias = true;
                    pixmap.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);

                    let mut border = Paint::default();
                    border.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 245));
                    border.anti_alias = true;
                    pixmap.stroke_path(
                        &path,
                        &border,
                        &Stroke { width: 2.0, ..Stroke::default() },
                        Transform::identity(),
                        None,
                    );
                }

            }

            AnnotationItem::Arrow {
                from_x,
                from_y,
                to_x,
                to_y,
                color,
                label: _,
            } => {
                let rgb = parse_color(color.as_deref());
                let x0 = (*from_x as i64 - ox as i64) as f32;
                let y0 = (*from_y as i64 - oy as i64) as f32;
                let x1 = (*to_x as i64 - ox as i64) as f32;
                let y1 = (*to_y as i64 - oy as i64) as f32;
                let dx = x1 - x0;
                let dy = y1 - y0;
                let len = dx.hypot(dy).max(1.0);
                let ux = dx / len;
                let uy = dy / len;
                let head_len = 13.0f32.min(len * 0.45);
                let head_w = 6.5f32;
                let shaft_end_x = x1 - ux * (head_len * 0.7);
                let shaft_end_y = y1 - uy * (head_len * 0.7);

                let mut pb = PathBuilder::new();
                pb.move_to(x0, y0);
                pb.line_to(shaft_end_x, shaft_end_y);
                if let Some(shaft) = pb.finish() {
                    let mut line_p = Paint::default();
                    line_p.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 250));
                    line_p.anti_alias = true;
                    pixmap.stroke_path(
                        &shaft,
                        &line_p,
                        &Stroke {
                            width: 2.6,
                            line_cap: LineCap::Round,
                            ..Stroke::default()
                        },
                        Transform::identity(),
                        None,
                    );
                }

                // Crisp filled arrowhead
                let bx = x1 - ux * head_len;
                let by = y1 - uy * head_len;
                let px = -uy * head_w;
                let py = ux * head_w;
                let mut head_pb = PathBuilder::new();
                head_pb.move_to(x1, y1);
                head_pb.line_to(bx + px, by + py);
                head_pb.line_to(bx - px, by - py);
                head_pb.close();
                if let Some(head) = head_pb.finish() {
                    let mut hp = Paint::default();
                    hp.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255));
                    hp.anti_alias = true;
                    pixmap.fill_path(&head, &hp, FillRule::Winding, Transform::identity(), None);
                }

            }

            AnnotationItem::Line {
                points,
                color,
                width,
            } => {
                if points.len() < 2 {
                    continue;
                }
                let rgb = parse_color(color.as_deref());
                let stroke_w = width.unwrap_or(4.0).clamp(1.5, 24.0);
                let mut pb = PathBuilder::new();
                pb.move_to(
                    (points[0].0 as i64 - ox as i64) as f32,
                    (points[0].1 as i64 - oy as i64) as f32,
                );
                for &(px, py) in &points[1..] {
                    pb.line_to((px as i64 - ox as i64) as f32, (py as i64 - oy as i64) as f32);
                }
                if let Some(path) = pb.finish() {
                    let mut p = Paint::default();
                    p.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 245));
                    p.anti_alias = true;
                    pixmap.stroke_path(
                        &path,
                        &p,
                        &Stroke {
                            width: stroke_w,
                            line_cap: LineCap::Round,
                            line_join: LineJoin::Round,
                            ..Stroke::default()
                        },
                        Transform::identity(),
                        None,
                    );
                }
            }

            AnnotationItem::Label { .. } => {}
        }
    }
    for label in labels.iter().flatten() {
        let x = (label.x as i64 - ox as i64) as f32;
        let y = (label.y as i64 - oy as i64) as f32;
        let w = label.width as f32;
        let mut paint = Paint::default();
        for (spread, dy, alpha) in [(4., 2., 12), (2., 1., 21), (1., 1., 32)] {
            let path = rounded_rect(x - spread, y + dy - spread, w + spread * 2., 30. + spread * 2., 8. + spread)?;
            paint.set_color(Color::from_rgba8(0, 0, 0, alpha));
            pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
        let path = rounded_rect(x, y, w, 30., 8.)?;
        paint.set_color(Color::from_rgba8(16, 16, 19, 255));
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        paint.set_color(Color::from_rgba8(255, 255, 255, 65));
        pixmap.stroke_path(&path, &paint, &Stroke { width: 1., ..Stroke::default() }, Transform::identity(), None);
        if let Some(f) = font {
            draw_text_premul(&mut pixmap, f, &label.text, 14., x as i32 + CALLOUT_PADDING, y as i32 + 20, (250,250,251));
        }
    }
    Some((ox, oy, pixmap))
}

pub fn preview(path: &str) -> Result<()> {
    let item = AnnotationItem::Box {
        x: 150, y: 180, width: 268, height: 36, label: Some("Quarterly report.pdf".into()),
        color: None, fill_alpha: None,
    };
    let (_, _, pm) = render_annotations(&[item], inter(true)).ok_or_else(|| anyhow!("No annotation"))?;
    pm.save_png(path)?;
    Ok(())
}

pub fn parse_color(name: Option<&str>) -> (u8, u8, u8) {
    let Some(raw) = name.map(str::trim).filter(|s| !s.is_empty()) else {
        return (65, 124, 237);
    };
    if let Some(hex) = raw.strip_prefix('#') {
        if hex.len() == 6 && hex.is_ascii() {
            if let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            ) {
                return (r, g, b);
            }
        }
    }
    match raw.to_ascii_lowercase().as_str() {
        "green" | "lime" | "emerald" => (34, 197, 94),
        "yellow" | "amber" | "gold" => (250, 204, 21),
        "orange" => (251, 146, 60),
        "red" | "crimson" => (239, 68, 68),
        "pink" | "magenta" | "rose" => (236, 72, 153),
        "purple" | "violet" => (168, 85, 247),
        "white" => (248, 250, 252),
        "blue" | "cyan" | "sky" => (56, 189, 248),
        _ => (56, 189, 248),
    }
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

fn ellipse_path(cx: f32, cy: f32, rx: f32, ry: f32) -> Option<tiny_skia::Path> {
    let segs = 40;
    let mut pb = PathBuilder::new();
    for i in 0..=segs {
        let theta = 2.0 * std::f32::consts::PI * (i as f32) / (segs as f32);
        let px = cx + rx * theta.cos();
        let py = cy + ry * theta.sin();
        if i == 0 {
            pb.move_to(px, py);
        } else {
            pb.line_to(px, py);
        }
    }
    pb.close();
    pb.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callout_text_has_even_padding_and_no_color_marker() {
        let font = inter(true);
        let render = |color: &str| {
            let item = AnnotationItem::Label {
                x: 200, y: 120, text: "Compact mode".into(), color: Some(color.into()),
            };
            let label = callout(&item, font).unwrap();
            assert_eq!(label.width, measure_text(&label.text, 14., font).ceil() as i32 + 24);
            render_annotations(&[item], font).unwrap().2
        };
        assert_eq!(render("blue").data(), render("green").data());
    }

    #[test]
    fn extreme_annotation_coordinates_do_not_overflow() {
        // Model-supplied geometry: i32::MIN radius abs() panicked, and
        // x+width / r-l wrapped. Bounds stay clamped to a renderable size.
        let items = vec![
            AnnotationItem::Circle { cx: i32::MAX, cy: i32::MIN, rx: i32::MIN, ry: Some(i32::MIN),
                label: Some("edge".into()), color: None },
            AnnotationItem::Box { x: i32::MIN, y: i32::MAX, width: i32::MAX, height: i32::MAX,
                color: None, label: Some("box".into()), fill_alpha: None },
        ];
        let (_, _, w, h) = bounds(&items, &layout_labels(&items, None)).unwrap();
        // Allocation stays inside the frame budget at any geometry.
        assert!(w as i64 * h as i64 <= MAX_FRAME_PIXELS, "{w}x{h}");
        assert!(w as i64 <= MAX_FRAME_DIM && h as i64 <= MAX_FRAME_DIM);
        // Line points are model-supplied too: rendering a line across
        // the extremes must widen before subtracting the origin.
        let line = vec![AnnotationItem::Line {
            points: vec![(i32::MIN, i32::MIN), (i32::MAX, i32::MAX)],
            color: None,
            width: None,
        }];
        assert!(render_annotations(&line, None).is_some());
    }

    #[test]
    fn callout_never_covers_a_neighbouring_marked_target() {
        // Two stacked controls 36px apart, both labelled. The lower
        // control's callout defaults to 38px above it — exactly on
        // top of the upper control. It must move to a row that
        // covers neither marked target.
        let mark = |y: i32, label: &str| AnnotationItem::Box {
            x: 400, y, width: 160, height: 24,
            color: None, label: Some(label.into()), fill_alpha: None,
        };
        let items = vec![mark(300, "Upper"), mark(336, "Lower")];
        let labels = layout_labels(&items, None);
        for (item, label) in items.iter().zip(labels.iter()) {
            let label = label.as_ref().expect("label placed");
            for other in &items {
                let AnnotationItem::Box { x, y, width, height, .. } = other else { unreachable!() };
                let overlaps = label.x < x + width && label.x + label.width > *x
                    && label.y < y + height && label.y + 30 > *y;
                assert!(!overlaps, "callout {:?} at {},{} covers target at {x},{y}", label.text, label.x, label.y);
            }
            let _ = item;
        }
        // Callouts also do not cover each other (existing rule kept).
        let (a, b) = (labels[0].as_ref().unwrap(), labels[1].as_ref().unwrap());
        assert!((a.y - b.y).abs() >= 30 || a.x + a.width <= b.x || b.x + b.width <= a.x);
    }

    #[test]
    fn queued_annotation_commands_coalesce_to_the_superseding_batch() {
        let show = |append: bool| AnnotateCmd::Show {
            items: vec![AnnotationItem::Box {
                x: 0, y: 0, width: 10, height: 10, color: None, label: None, fill_alpha: None,
            }],
            duration_ms: 1000,
            append,
            ink: Vec::new(),
            ack: None,
        };
        let kinds = |cmds: Vec<AnnotateCmd>| {
            cmds.iter().map(|c| match c {
                AnnotateCmd::Clear { .. } => "clear",
                AnnotateCmd::Show { append: true, .. } => "append",
                AnnotateCmd::Show { .. } => "show",
            }).collect::<Vec<_>>()
        };
        // A non-append Show supersedes everything queued before it:
        // rendering the stale batch first only flashes wrong marks.
        assert_eq!(kinds(coalesce_cmds(vec![show(false), show(true), show(false)])), ["show"]);
        // Appends after the last reset are all kept, in order.
        assert_eq!(
            kinds(coalesce_cmds(vec![show(false), show(false), show(true), show(true)])),
            ["show", "append", "append"]
        );
        // Clear supersedes queued shows; a show after it survives.
        assert_eq!(kinds(coalesce_cmds(vec![show(false), AnnotateCmd::Clear { ack: None }])), ["clear"]);
        assert_eq!(kinds(coalesce_cmds(vec![AnnotateCmd::Clear { ack: None }, show(true)])), ["clear", "append"]);
    }

    #[test]
    fn coalesced_annotation_batches_ack_dropped_never_silently_vanish() {
        let show = |append: bool| {
            let (tx, rx) = mpsc::sync_channel(1);
            (AnnotateCmd::Show {
                items: vec![AnnotationItem::Box {
                    x: 0, y: 0, width: 10, height: 10, color: None, label: None, fill_alpha: None,
                }],
                duration_ms: 1000,
                append,
                ink: Vec::new(),
                ack: Some(tx),
            }, rx)
        };
        let (stale, stale_rx) = show(false);
        let (stale_append, stale_append_rx) = show(true);
        let (kept, kept_rx) = show(false);
        let kept_cmds = coalesce_cmds(vec![stale, stale_append, kept]);
        assert_eq!(kept_cmds.len(), 1);
        // Superseded batches are told they were dropped, with their count.
        assert!(matches!(
            stale_rx.try_recv(),
            Ok(AnnotateAck::Dropped { items: 1, .. })
        ));
        assert!(matches!(
            stale_append_rx.try_recv(),
            Ok(AnnotateAck::Dropped { items: 1, .. })
        ));
        // The surviving batch is not acked until the loop presents it.
        assert!(kept_rx.try_recv().is_err());
        // A clear superseded by a later reset still cleared prior marks:
        // it acks Cleared, not Dropped.
        let (tx, clear_rx) = mpsc::sync_channel(1);
        let (later, _later_rx) = show(false);
        let _ = coalesce_cmds(vec![AnnotateCmd::Clear { ack: Some(tx) }, later]);
        assert_eq!(clear_rx.try_recv(), Ok(AnnotateAck::Cleared));
    }

    #[test]
    fn annotate_ack_outcomes_are_honest_about_partial_and_missing_shows() {
        // All retained, all clusters presented: Shown.
        assert_eq!(
            annotate_ack_outcome(3, 3, 2, 2),
            AnnotateAck::Shown { items: 3, clusters: 2 }
        );
        // Append-cap eviction before present: Partial, never Shown.
        assert_eq!(
            annotate_ack_outcome(1, 3, 1, 1),
            AnnotateAck::Partial {
                retained_items: 1, total_items: 3, shown_clusters: 1, total_clusters: 1,
            }
        );
        // Panel shortfall: Partial with the cluster shortfall named.
        assert_eq!(
            annotate_ack_outcome(3, 3, 1, 3),
            AnnotateAck::Partial {
                retained_items: 3, total_items: 3, shown_clusters: 1, total_clusters: 3,
            }
        );
        // Nothing retained or nothing rendered: Dropped.
        assert!(matches!(annotate_ack_outcome(0, 3, 1, 1), AnnotateAck::Dropped { items: 3, .. }));
        assert!(matches!(annotate_ack_outcome(3, 3, 0, 0), AnnotateAck::Dropped { items: 3, .. }));
        // Only a full Shown may be reported as a count by the caller.
        assert_eq!(AnnotateAck::Shown { items: 3, clusters: 2 }.shown_count().unwrap(), 3);
        assert!(AnnotateAck::Partial {
            retained_items: 1, total_items: 3, shown_clusters: 1, total_clusters: 1,
        }.shown_count().is_err());
        assert!(AnnotateAck::Dropped { items: 3, reason: "superseded" }.shown_count().is_err());
    }

    #[test]
    fn annotate_ack_wait_times_out_and_disconnects_honestly() {
        let (_tx, rx) = mpsc::sync_channel::<AnnotateAck>(1);
        let err = await_ack(&rx, Duration::from_millis(5)).unwrap_err().to_string();
        assert!(err.contains("not confirmed"), "{err}");
        let (tx, rx) = mpsc::sync_channel::<AnnotateAck>(1);
        drop(tx);
        let err = await_ack(&rx, Duration::from_millis(50)).unwrap_err().to_string();
        assert!(err.contains("ended before"), "{err}");
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(AnnotateAck::Cleared).unwrap();
        assert_eq!(await_ack(&rx, Duration::from_millis(50)).unwrap(), AnnotateAck::Cleared);
    }

    #[test]
    fn degenerate_annotation_items_are_rejected_before_queueing() {
        // A 1-point line and an empty label render nothing: queueing them
        // and reporting "drew 1" was a false shown claim.
        let line = vec![AnnotationItem::Line { points: vec![(10, 10)], color: None, width: None }];
        assert!(show_screen_annotations(line, 1000, false).is_err());
        let label = vec![AnnotationItem::Label {
            x: 10, y: 10, text: "  ".into(), color: None,
        }];
        assert!(show_screen_annotations(label, 1000, false).is_err());
        // Degenerate geometry renders as a different mark than asked
        // (the renderer clamps width/radius to a 6px minimum and
        // absolutises negative radii), then acks Shown: a zero-width
        // box, a negative-radius circle, a zero-length arrow and an
        // all-same-point line must be rejected, not silently redrawn
        // as a 6px blob at the corner.
        let degenerate = [
            AnnotationItem::Box { x: 10, y: 10, width: 0, height: 40, color: None, label: None, fill_alpha: None },
            AnnotationItem::Box { x: 10, y: 10, width: -80, height: 40, color: None, label: None, fill_alpha: None },
            AnnotationItem::Box { x: 10, y: 10, width: 80, height: 0, color: None, label: None, fill_alpha: None },
            AnnotationItem::Circle { cx: 50, cy: 50, rx: 0, ry: None, color: None, label: None },
            AnnotationItem::Circle { cx: 50, cy: 50, rx: -30, ry: None, color: None, label: None },
            AnnotationItem::Circle { cx: 50, cy: 50, rx: 30, ry: Some(0), color: None, label: None },
            AnnotationItem::Arrow { from_x: 10, from_y: 10, to_x: 10, to_y: 10, color: None, label: None },
            AnnotationItem::Line { points: vec![(10, 10), (10, 10), (10, 10)], color: None, width: None },
        ];
        for item in degenerate {
            assert!(
                validate_annotation_items(std::slice::from_ref(&item)).is_err(),
                "degenerate item accepted: {item:?}"
            );
        }
        // Ordinary marks still validate.
        let ok = [AnnotationItem::Box {
            x: 10, y: 10, width: 80, height: 40, color: None, label: None, fill_alpha: None,
        }];
        assert!(validate_annotation_items(&ok).is_ok());
    }

    #[test]
    fn arrow_label_stays_behind_the_tail_and_circles_use_the_same_row() {
        let arrow = AnnotationItem::Arrow { from_x: 480, from_y: 320, to_x: 560, to_y: 230,
            label: Some("Edit".into()), color: None };
        let a = callout(&arrow, None).unwrap();
        assert!(a.x + a.width < 480);
        let circle = AnnotationItem::Circle { cx: 450, cy: 360, rx: 30, ry: None,
            label: Some("Save".into()), color: None };
        let c = callout(&circle, None).unwrap();
        assert_eq!(c.y + 15, 360);
        assert!(c.x + c.width < 420);
    }

    #[test]
    fn computes_tight_overlay_bounds_and_renders_all_primitives() {
        let items = vec![
            AnnotationItem::Box {
                x: 400,
                y: 300,
                width: 240,
                height: 36,
                color: Some("green".into()),
                label: Some("setup.exe is right here".into()),
                fill_alpha: None,
            },
            AnnotationItem::Arrow {
                from_x: 320,
                from_y: 250,
                to_x: 400,
                to_y: 315,
                color: Some("#FF6B6B".into()),
                label: None,
            },
            AnnotationItem::Circle {
                cx: 520,
                cy: 318,
                rx: 40,
                ry: Some(22),
                color: Some("yellow".into()),
                label: None,
            },
        ];
        let (ox, oy, w, h) = compute_bounds(&items).unwrap();
        assert!(ox < 320 && oy < 250 && w > 240 && h > 80);
        let rendered = render_annotations(&items, None).unwrap();
        assert!(rendered.2.data().iter().any(|&b| b > 0));
        assert_eq!(parse_color(Some("#FF6B6B")), (255, 107, 107));
        assert_eq!(parse_color(Some("green")), (34, 197, 94));
    }

    #[test]
    fn marks_on_far_apart_monitors_render_as_tight_clusters_not_clipped() {
        // Left monitor at negative coords, primary at origin, stacked
        // 4K above: one spanning surface is 7680x4320 and the old
        // 3840x2160 clamp clipped everything past x=3840/y=2160.
        let mark = |x: i32, y: i32| AnnotationItem::Box {
            x, y, width: 200, height: 40, color: None, label: None, fill_alpha: None,
        };
        // Four corners of a 7680x4320 virtual desktop: the old clamp
        // clipped the right column and bottom row entirely. Clusters
        // keep every mark; total surface is a fraction of spanning.
        let items = vec![
            mark(-3800, -2100), mark(3600, -2100), mark(-3800, 2000), mark(3600, 2000),
        ];
        let frames = render_clusters(&items, None);
        assert!(frames.len() >= 2, "split past the frame budget: {}", frames.len());
        let total: u64 = frames.iter().map(|(_, _, pm)| pm.width() as u64 * pm.height() as u64).sum();
        assert!(total < 7680 * 4320 / 4, "gap not allocated: {total}");
        for (x, y, pm) in &frames {
            assert!(pm.data().iter().any(|&b| b > 0), "mark rendered at {x},{y}");
        }
        // Every mark's origin lies inside some frame.
        for item in &items {
            let AnnotationItem::Box { x, y, .. } = item else { unreachable!() };
            assert!(
                frames.iter().any(|(fx, fy, pm)| {
                    *x >= *fx && *y >= *fy
                        && *x < fx + pm.width() as i32
                        && *y < fy + pm.height() as i32
                }),
                "mark at {x},{y} covered"
            );
        }
        // Diagonal far marks split into two tight frames.
        let diagonal = vec![mark(-3800, -2100), mark(3600, 2000)];
        let frames = render_clusters(&diagonal, None);
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|(_, _, pm)| pm.width() < 400 && pm.height() < 200));
        // Nearby marks still share one frame (no panel per mark).
        let near = vec![mark(100, 100), mark(400, 160)];
        assert_eq!(render_clusters(&near, None).len(), 1);
        // Triple-4K-wide row: one thin spanning strip fits the
        // budget, so it stays one frame — and nothing is clipped
        // (the old clamp cut everything past x=3840).
        let row: Vec<_> = (0..3).map(|i| mark(i * 3840 + 100, 100)).collect();
        let frames = render_clusters(&row, None);
        assert_eq!(frames.len(), 1);
        let (fx, _, pm) = &frames[0];
        assert!(*fx <= 100 && fx + pm.width() as i32 >= 7780, "full row covered");
        // Batch caps are errors, not silent truncation.
        let many = vec![mark(0, 0); MAX_ANNOTATION_ITEMS + 1];
        assert!(show_screen_annotations(many, 1000, false).is_err());
    }
    #[test]
    fn off_screen_annotations_are_rejected_not_acked_shown() {
        // monitor_at returns the NEAREST monitor, so a mark entirely
        // off every display rendered a panel nobody could see (its
        // callout clamped onto the nearest screen, detached) and
        // acked Shown. Entirely-off-screen items must be rejected
        // before queueing; partially visible marks still draw.
        let primary = |x: i32, _y: i32| {
            if x < 0 { Some((-1920, 0, 0, 1080)) } else { Some((0, 0, 1920, 1080)) }
        };
        let bx = |x, y| AnnotationItem::Box {
            x, y, width: 80, height: 40, color: None, label: None, fill_alpha: None,
        };
        assert!(validate_annotations_on_screen(&[bx(5000, 100)], primary).is_err());
        assert!(validate_annotations_on_screen(&[bx(100, 5000)], primary).is_err());
        assert!(validate_annotations_on_screen(&[bx(1920, 100)], primary).is_err(),
            "starting exactly at the right edge shows nothing");
        assert!(validate_annotations_on_screen(&[bx(1880, 100)], primary).is_ok(),
            "partially visible still draws");
        assert!(validate_annotations_on_screen(&[bx(-1900, 100)], primary).is_ok(),
            "negative-coordinate monitor is on-screen");
        assert!(validate_annotations_on_screen(&[bx(-5000, 100)], primary).is_err());
        let label = AnnotationItem::Label { x: 5000, y: 100, text: "here".into(), color: None };
        assert!(validate_annotations_on_screen(&[label], primary).is_err());
        let line = AnnotationItem::Line {
            points: vec![(5000, 100), (5100, 200)], color: None, width: None,
        };
        assert!(validate_annotations_on_screen(&[line], primary).is_err());
        let crossing = AnnotationItem::Arrow {
            from_x: -100, from_y: 100, to_x: 2000, to_y: 100, color: None, label: None,
        };
        assert!(validate_annotations_on_screen(&[crossing], primary).is_ok());
        // No monitor answer (helper down): cannot prove off-screen,
        // so never reject on a guess.
        assert!(validate_annotations_on_screen(&[bx(5000, 100)], |_, _| None).is_ok());
    }

    #[test]
    fn respawn_only_replaces_the_loop_that_died() {
        // Two concurrent shows find the loop dead and both respawn:
        // the second must reuse the first's fresh loop, not replace
        // its slot — replacing orphaned the first loop, whose
        // channel then closed and whose (possibly persistent) marks
        // vanished right after acking Shown.
        assert!(should_respawn(None, 7), "empty slot: spawn");
        assert!(should_respawn(Some(7), 7), "slot still holds the dead loop");
        assert!(!should_respawn(Some(8), 7), "another caller already respawned");
    }
}
