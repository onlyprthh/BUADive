//! Dive 3 Phase 3 Set-of-Mark (SoM) numbered badges (`#1..#48`).
//! Stamps crisp, high-contrast numbered tags onto model-bound screenshots so cheap
//! low-reasoning models (`GPT-6 Luna Low`, `Gemini Helium Low`) pick `#7` instead of
//! guessing pixel coordinates, and exports click-through screen badges for `"Show numbers"`.

use crate::annotate::AnnotationItem;
use crate::screenshot::ScreenshotResult;
use crate::typography::{draw_text, inter, measure_text};
use anyhow::{Context, Result};
use base64::Engine;
use image::{ImageBuffer, Rgb};
use std::io::Cursor;
use tiny_skia::Pixmap;

pub const MAX_SOM_BADGES: usize = 48;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SomCandidate {
    pub index: usize,
    pub element_id: String,
    pub name: String,
    pub role: String,
    /// Physical screen coordinates `(left, top, right, bottom)`.
    pub rect: (i32, i32, i32, i32),
}

impl SomCandidate {
    pub fn center(&self) -> (i32, i32) {
        // Floor division (see buadive_uia::Rect::center): truncating
        // a negative odd sum puts a 1px candidate's centre on its
        // exclusive edge, outside the control it labels.
        (
            (self.rect.0 as i64 + self.rect.2 as i64).div_euclid(2) as i32,
            (self.rect.1 as i64 + self.rect.3 as i64).div_euclid(2) as i32,
        )
    }
}

/// Candidates that may be stamped: first occurrence wins, duplicates
/// dropped. UIA trees routinely contain the same control twice (e.g.
/// a titlebar close button exposed by both the window and its chrome
/// element); stamping both puts two numbered badges on one `X` and
/// the model cannot tell which number is real. A candidate whose
/// centre lies outside the captured area is also dropped: clamping
/// its badge to the image edge would label a different control.
/// Same control exposed twice: same id, same rect, or the same
/// label at (nearly) the same click point. The near case matters:
/// a titlebar X exposed by two chrome layers often differs by a
/// few px of padding, and exact-rect dedup stamped two numbers on
/// one X. Same label at a *different* point (tab X vs window X)
/// is a genuine duplicate and always kept.
fn is_duplicate_candidate(cand: &SomCandidate, kept: &[&SomCandidate]) -> bool {
    let (cx, cy) = cand.center();
    kept.iter().any(|k| {
        if !cand.element_id.is_empty() && k.element_id == cand.element_id {
            return true;
        }
        if k.rect == cand.rect {
            return true;
        }
        let (kx, ky) = k.center();
        (kx as i64 - cx as i64).abs() <= 4
            && (ky as i64 - cy as i64).abs() <= 4
            && !cand.name.trim().is_empty()
            && k.name.trim().eq_ignore_ascii_case(cand.name.trim())
    })
}

fn stampable_candidates<'a>(
    candidates: &'a [SomCandidate],
    orig_origin: (i32, i32),
    orig_size: (u32, u32),
) -> Vec<&'a SomCandidate> {
    let (ox, oy) = (orig_origin.0 as i64, orig_origin.1 as i64);
    let (ow, oh) = (orig_size.0 as i64, orig_size.1 as i64);
    let mut kept: Vec<&SomCandidate> = Vec::new();
    for cand in candidates {
        if kept.len() >= MAX_SOM_BADGES {
            break;
        }
        if cand.rect.2 <= cand.rect.0 || cand.rect.3 <= cand.rect.1 {
            continue;
        }
        let (cx, cy) = cand.center();
        let (cx, cy) = (cx as i64, cy as i64);
        if cx < ox || cy < oy || cx >= ox + ow || cy >= oy + oh {
            continue;
        }
        if is_duplicate_candidate(cand, &kept) {
            continue;
        }
        kept.push(cand);
    }
    kept
}

/// Fast direct-pixel opaque/alpha-blended rectangle fill on a `Pixmap` (zero Skia path allocation).
#[inline]
fn blend_pixel(dst: &mut [u8], r: u8, g: u8, b: u8, a: u8) {
    if a == 255 {
        dst[0] = r;
        dst[1] = g;
        dst[2] = b;
        dst[3] = 255;
    } else if a > 0 {
        let ia = 255u32 - a as u32;
        let aa = a as u32;
        dst[0] = ((r as u32 * aa + dst[0] as u32 * ia) / 255) as u8;
        dst[1] = ((g as u32 * aa + dst[1] as u32 * ia) / 255) as u8;
        dst[2] = ((b as u32 * aa + dst[2] as u32 * ia) / 255) as u8;
        dst[3] = 255;
    }
}

fn fill_rect_fast(pixmap: &mut Pixmap, x0: i32, y0: i32, x1: i32, y1: i32, r: u8, g: u8, b: u8, a: u8) {
    let w = pixmap.width() as i32;
    let h = pixmap.height() as i32;
    let lx = x0.clamp(0, w - 1);
    let rx = x1.clamp(0, w - 1);
    let ty = y0.clamp(0, h - 1);
    let by = y1.clamp(0, h - 1);
    if rx < lx || by < ty {
        return;
    }
    let data = pixmap.data_mut();
    let stride = w as usize * 4;
    for y in ty..=by {
        let row = y as usize * stride;
        for x in lx..=rx {
            let idx = row + x as usize * 4;
            blend_pixel(&mut data[idx..idx + 4], r, g, b, a);
        }
    }
}

fn stroke_rect_fast(pixmap: &mut Pixmap, x0: i32, y0: i32, x1: i32, y1: i32, r: u8, g: u8, b: u8, a: u8) {
    let w = pixmap.width() as i32;
    let h = pixmap.height() as i32;
    let lx = x0.clamp(0, w - 1);
    let rx = x1.clamp(0, w - 1);
    let ty = y0.clamp(0, h - 1);
    let by = y1.clamp(0, h - 1);
    if rx <= lx || by <= ty {
        return;
    }
    let data = pixmap.data_mut();
    let stride = w as usize * 4;
    let top_row = ty as usize * stride;
    let bot_row = by as usize * stride;
    for x in lx..=rx {
        let ti = top_row + x as usize * 4;
        blend_pixel(&mut data[ti..ti + 4], r, g, b, a);
        let bi = bot_row + x as usize * 4;
        blend_pixel(&mut data[bi..bi + 4], r, g, b, a);
    }
    for y in (ty + 1)..by {
        let row = y as usize * stride;
        let li = row + lx as usize * 4;
        blend_pixel(&mut data[li..li + 4], r, g, b, a);
        let ri = row + rx as usize * 4;
        blend_pixel(&mut data[ri..ri + 4], r, g, b, a);
    }
}

/// First badge spot that overlaps no placed badge and covers no
/// candidate's centre (its own included: a badge wider than a small
/// icon otherwise hides the very control it labels); then spots
/// that cover only its own centre, then merely avoid placed
/// badges, then the first spot.
fn choose_badge_spot(
    spots: &[(f32, f32)],
    bw: f32,
    bh: f32,
    placed: &[(f32, f32, f32, f32)],
    centres: &[(f32, f32)],
    own_index: usize,
) -> (f32, f32) {
    let overlaps = |&(bx, by): &(f32, f32)| {
        placed
            .iter()
            .any(|&(px, py, pw, ph)| bx < px + pw && bx + bw > px && by < py + ph && by + bh > py)
    };
    let covers = |&(bx, by): &(f32, f32), skip_own: bool| {
        centres.iter().enumerate().any(|(i, &(cx, cy))| {
            !(skip_own && i == own_index)
                && cx >= bx && cx < bx + bw && cy >= by && cy < by + bh
        })
    };
    spots
        .iter()
        .find(|spot| !overlaps(spot) && !covers(spot, false))
        .or_else(|| spots.iter().find(|spot| !overlaps(spot) && !covers(spot, true)))
        .or_else(|| spots.iter().find(|spot| !overlaps(spot)))
        // Every spot overlaps a placed badge (crowded toolbar): stay
        // at this control's first spot. Falling back to the image
        // corner would label an unrelated control.
        .or_else(|| spots.first())
        .copied()
        .unwrap_or((1.0, 1.0))
}

/// Stamps crisp numbered `#1..#48` pills directly onto an in-memory `Pixmap` (single-pass,
/// zero JPEG decode/re-encode overhead, direct integer rect rendering!).
pub fn stamp_set_of_mark_on_pixmap(
    pixmap: &mut Pixmap,
    orig_origin: (i32, i32),
    orig_size: (u32, u32),
    candidates: &[SomCandidate],
) -> Vec<SomCandidate> {
    let w = pixmap.width();
    let h = pixmap.height();
    if w == 0 || h == 0 || orig_size.0 == 0 || orig_size.1 == 0 {
        return Vec::new();
    }

    let font = inter(true);
    let sx = w as f32 / orig_size.0 as f32;
    let sy = h as f32 / orig_size.1 as f32;
    let font_size = (w as f32 / 58.0).clamp(10.5, 14.0);
    let pad_x = 4.0f32;
    let pad_y = 2.0f32;

    let mut placed_boxes: Vec<(f32, f32, f32, f32)> = Vec::with_capacity(candidates.len().min(MAX_SOM_BADGES));
    let mut kept: Vec<SomCandidate> = Vec::with_capacity(candidates.len().min(MAX_SOM_BADGES));

    let stampable = stampable_candidates(candidates, orig_origin, orig_size);
    // Image-space centres of every stampable candidate, so a badge
    // never covers the neighbouring control it disambiguates from
    // (tab X badge over the window X).
    let centres: Vec<(f32, f32)> = stampable
        .iter()
        .map(|c| {
            let (cx, cy) = c.center();
            (
                (cx as i64 - orig_origin.0 as i64) as f32 * sx,
                (cy as i64 - orig_origin.1 as i64) as f32 * sy,
            )
        })
        .collect();

    for (cand_index, cand) in stampable.into_iter().enumerate() {
        // i64 deltas: extreme UIA rects must not overflow.
        let rx = (cand.rect.0 as i64 - orig_origin.0 as i64) as f32 * sx;
        let ry = (cand.rect.1 as i64 - orig_origin.1 as i64) as f32 * sy;
        let rw = ((cand.rect.2 as i64 - cand.rect.0 as i64).max(1)) as f32 * sx;
        let rh = ((cand.rect.3 as i64 - cand.rect.1 as i64).max(1)) as f32 * sy;
        if rx + rw < 0.0 || ry + rh < 0.0 || rx > w as f32 || ry > h as f32 {
            continue;
        }

        let badge_num = kept.len() + 1;
        let label = format!("{badge_num}");
        let tw = measure_text(&label, font_size, font);
        let th = font_size;
        let bw = (tw + pad_x * 2.0).max(15.0);
        let bh = (th + pad_y * 2.0).max(14.0);

        // Badge placement: try the target's top-left, then below,
        // above, and right of it, taking the first spot that overlaps
        // no already-placed badge. The old single downward shift could
        // still land on a third badge — or on the neighbouring close
        // button the badge was meant to disambiguate from.
        let max_bx = (w as f32 - bw - 1.0).max(1.0);
        let max_by = (h as f32 - bh - 1.0).max(1.0);
        // Preferred spots first (on, below, above, right, left of
        // the target), then expanding rings at badge pitch. With
        // only the five preferred spots a crowded toolbar (48 badges
        // in a few rows) exhausted them and fell back to an
        // overlapping spot — two numbers stacked illegibly on one
        // control. Rings keep searching outward; the first
        // non-overlapping, centre-safe spot wins, so a badge moves
        // a row away instead of covering its neighbour. Bounded:
        // <= 41 spots x <= 48 placed/centres per badge.
        let mut spots: Vec<(f32, f32)> = vec![
            (rx, ry),
            (rx, ry + rh + 1.0),
            (rx, ry - bh - 1.0),
            (rx + rw + 1.0, ry),
            (rx - bw - 1.0, ry),
        ];
        for ring in 1..=3 {
            let (dx, dy) = ((bw + 2.0) * ring as f32, (bh + 2.0) * ring as f32);
            for (ox, oy) in [
                (0.0, dy), (0.0, -dy), (dx, 0.0), (-dx, 0.0),
                (dx, dy), (-dx, dy), (dx, -dy), (-dx, -dy),
                (dx / 2.0, dy), (-dx / 2.0, dy),
            ] {
                spots.push((rx + ox, ry + oy));
            }
        }
        let spots: Vec<(f32, f32)> = spots
            .into_iter()
            .map(|(x, y)| (x.clamp(1.0, max_bx), y.clamp(1.0, max_by)))
            .collect();
        let (bx, by) = choose_badge_spot(&spots, bw, bh, &placed_boxes, &centres, cand_index);

        // Fast direct-pixel target outline (amber)
        stroke_rect_fast(
            pixmap,
            rx.round() as i32,
            ry.round() as i32,
            (rx + rw).round() as i32,
            (ry + rh).round() as i32,
            245,
            158,
            11,
            185,
        );

        // High-contrast dark pill + bright yellow border + crisp white number
        let bx0 = bx.round() as i32;
        let by0 = by.round() as i32;
        let bx1 = (bx + bw).round() as i32;
        let by1 = (by + bh).round() as i32;
        fill_rect_fast(pixmap, bx0, by0, bx1, by1, 15, 23, 42, 235);
        stroke_rect_fast(pixmap, bx0, by0, bx1, by1, 250, 204, 21, 255);

        if let Some(f) = font {
            let text_x = (bx + (bw - tw) * 0.5).round() as i32;
            let baseline_y = (by + pad_y + font_size * 0.82).round() as i32;
            draw_text(pixmap, f, &label, font_size, text_x, baseline_y, (255, 255, 255));
        }

        placed_boxes.push((bx, by, bw, bh));
        let mut assigned = cand.clone();
        assigned.index = badge_num;
        kept.push(assigned);
    }

    kept
}

/// Stamps crisp numbered `#1..#48` pills onto an RGB JPEG screenshot (model-side only,
/// never cluttering the user's screen). Returns the re-encoded JPEG bytes and the active
/// badge mapping in exact 1..=N order.
pub fn stamp_set_of_mark_jpeg(
    jpeg_bytes: &[u8],
    orig_origin: (i32, i32),
    orig_size: (u32, u32),
    candidates: &[SomCandidate],
    jpeg_quality: u8,
) -> Result<(Vec<u8>, Vec<SomCandidate>)> {
    let img = image::load_from_memory(jpeg_bytes)
        .context("Failed to decode screenshot for Set-of-Mark")?
        .to_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || orig_size.0 == 0 || orig_size.1 == 0 {
        return Ok((jpeg_bytes.to_vec(), Vec::new()));
    }

    // Reuse the decoded RGBA buffer as the pixmap (alpha is 255
    // from JPEG decode) instead of allocating a second full frame
    // and copying pixel by pixel.
    let size = tiny_skia::IntSize::from_wh(w, h).context("Invalid Set-of-Mark size")?;
    let mut pixmap =
        Pixmap::from_vec(img.into_raw(), size).context("Failed to allocate Set-of-Mark pixmap")?;

    let kept = stamp_set_of_mark_on_pixmap(&mut pixmap, orig_origin, orig_size, candidates);

    let mut rgb_bytes = vec![0u8; (w * h * 3) as usize];
    for (src, dst) in pixmap.data().chunks_exact(4).zip(rgb_bytes.chunks_exact_mut(3)) {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
    }
    let rgb = ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(w, h, rgb_bytes)
        .context("Failed to build RGB image for SoM encode")?;
    let mut out = Cursor::new(Vec::with_capacity((w * h / 4).max(4096) as usize));
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, jpeg_quality);
    enc.encode_image(&rgb)?;
    Ok((out.into_inner(), kept))
}

/// Converts Set-of-Mark candidates into click-through `AnnotationItem` badges for `"Show numbers"`.
/// Labels keep each candidate's own `index`: the caller registers the
/// un-deduped candidate list for `click_number`, which resolves by
/// `index`, so renumbering after de-duplication would shift every
/// badge after a dropped duplicate onto the wrong control. A second
/// candidate carrying an already-shown index is dropped for the same
/// reason. Index 0 (unassigned) falls back to kept order.
pub fn candidates_to_number_annotations(candidates: &[SomCandidate]) -> Vec<AnnotationItem> {
    let mut kept: Vec<&SomCandidate> = Vec::new();
    let mut seen_indices: Vec<usize> = Vec::new();
    for c in candidates {
        if kept.len() >= MAX_SOM_BADGES {
            break;
        }
        if c.rect.2 <= c.rect.0 || c.rect.3 <= c.rect.1 {
            continue;
        }
        if is_duplicate_candidate(c, &kept)
            || (c.index != 0 && seen_indices.contains(&c.index))
        {
            continue;
        }
        if c.index != 0 {
            seen_indices.push(c.index);
        }
        kept.push(c);
    }
    // Index 0 falls back to the smallest unused number, never a
    // number an explicit index already carries: [index 0, index 1]
    // used to render two "#1" badges on different controls.
    let mut used = seen_indices;
    kept.into_iter()
        .map(|c| {
            let number = if c.index != 0 {
                c.index
            } else {
                let n = (1..).find(|n| !used.contains(n)).unwrap_or(1);
                used.push(n);
                n
            };
            AnnotationItem::Box {
                x: c.rect.0,
                y: c.rect.1,
                width: (c.rect.2 as i64 - c.rect.0 as i64).clamp(16, i32::MAX as i64) as i32,
                height: (c.rect.3 as i64 - c.rect.1 as i64).clamp(16, i32::MAX as i64) as i32,
                color: Some("#f59e0b".into()),
                label: Some(format!("#{number}")),
                fill_alpha: Some(24),
            }
        })
        .collect()
}

/// Decodes a `ScreenshotResult`'s base64 JPEG, stamps Set-of-Mark `#1..#48` badges onto it,
/// updates `shot.base64_data` and `shot.size_bytes` in place, and returns the assigned badges.
pub fn apply_set_of_mark(
    shot: &mut ScreenshotResult,
    candidates: &[SomCandidate],
    jpeg_quality: u8,
) -> Result<Vec<SomCandidate>> {
    if candidates.is_empty() || shot.orig_width <= 0 || shot.orig_height <= 0 {
        return Ok(Vec::new());
    }
    // Badges belong to a snapshot of one window; a shot claiming no
    // window identity (plain screen/region capture) cannot prove
    // they belong on these pixels. Bound captures report their
    // window and pass; unbound desktop pixels refuse instead of
    // stamping one window's badges over another's controls.
    if shot.hwnd.is_none_or(|h| h == 0) {
        anyhow::bail!(
            "stale target: Set-of-Mark badges need a window-bound capture, shot has no window identity"
        );
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(&shot.base64_data)
        .context("Failed to decode base64 screenshot for Set-of-Mark")?;
    let (stamped, kept) = stamp_set_of_mark_jpeg(
        &raw,
        (shot.orig_left, shot.orig_top),
        (shot.orig_width as u32, shot.orig_height as u32),
        candidates,
        jpeg_quality,
    )?;
    if !kept.is_empty() {
        shot.size_bytes = stamped.len();
        shot.base64_data = base64::engine::general_purpose::STANDARD.encode(&stamped);
    }
    Ok(kept)
}

/// Formats a compact one-line legend (`#1=e1 "Play", #2=e2 "Share"`) for model prompts.
pub fn format_som_legend(badges: &[SomCandidate]) -> String {
    // This is a public formatter, so it cannot assume the list came
    // from stamp dedup: a foreign list with a repeated index would
    // render two "#1" entries for different controls, index 0 claims
    // a badge that was never stamped, and an unbounded list blows
    // the prompt. First occurrence of each stamped number wins,
    // exactly like stampable_candidates; renumbering is not an
    // option because the numbers must match the image.
    let mut seen: Vec<usize> = Vec::new();
    let badges: Vec<&SomCandidate> = badges
        .iter()
        .filter(|b| {
            if b.index == 0 || seen.len() >= MAX_SOM_BADGES || seen.contains(&b.index) {
                return false;
            }
            seen.push(b.index);
            true
        })
        .collect();
    if badges.is_empty() {
        return String::new();
    }
    // Names/ids come from the accessibility tree: control chars,
    // quotes, newlines and the grammar delimiters themselves
    // (`#`, `=`) in a name/id must not break — or forge entries
    // in — the one-line legend the model parses badge numbers from.
    let clean = |s: &str, max: usize| -> String {
        s.chars()
            .take(max)
            .map(|c| {
                if c.is_control() || matches!(c, '"' | '#' | '=') {
                    ' '
                } else {
                    c
                }
            })
            .collect::<String>()
            .trim()
            .to_string()
    };
    // Ids/roles are single tokens in the grammar: keep only token
    // characters so spaces/commas cannot split one entry into two.
    let token = |s: &str, max: usize| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .take(max)
            .collect()
    };
    let items: Vec<String> = badges
        .iter()
        .map(|b| {
            let name = clean(&b.name, 24);
            if name.is_empty() {
                format!("#{}={}({})", b.index, token(&b.element_id, 32), token(&b.role, 16))
            } else {
                format!("#{}={} \"{}\"", b.index, token(&b.element_id, 32), name)
            }
        })
        .collect();
    format!("SET-OF-MARK BADGES: {}", items.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_center_stays_inside_rect_on_negative_monitors() {
        let cand = SomCandidate {
            index: 0,
            element_id: "e1".into(),
            name: "Close".into(),
            role: "btn".into(),
            rect: (-1, -1, 0, 0),
        };
        assert_eq!(cand.center(), (-1, -1));
    }

    #[test]
    fn stamps_numbered_badges_onto_jpeg_and_assigns_sequential_ids() {
        let img = ImageBuffer::<Rgb<u8>, Vec<u8>>::from_pixel(320, 180, Rgb([240, 240, 240]));
        let mut buf = Cursor::new(Vec::new());
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 80)
            .encode_image(&img)
            .unwrap();
        let raw_jpeg = buf.into_inner();

        let cands = vec![
            SomCandidate {
                index: 0,
                element_id: "e1".into(),
                name: "Play".into(),
                role: "btn".into(),
                rect: (20, 20, 100, 60),
            },
            SomCandidate {
                index: 0,
                element_id: "e2".into(),
                name: "Share".into(),
                role: "btn".into(),
                rect: (140, 20, 220, 60),
            },
        ];

        let (stamped, kept) = stamp_set_of_mark_jpeg(&raw_jpeg, (0, 0), (320, 180), &cands, 80).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].index, 1);
        assert_eq!(kept[1].index, 2);
        assert_ne!(stamped, raw_jpeg, "badges should modify the screenshot pixels");
        let decoded = image::load_from_memory(&stamped).unwrap();
        assert_eq!(decoded.width(), 320);
        assert_eq!(decoded.height(), 180);

        let anns = candidates_to_number_annotations(&kept);
        assert_eq!(anns.len(), 2);

        let mut shot = ScreenshotResult {
            progress_frame: None,
            hwnd: Some(1),
            seq: 1,
            captured_at: None,
            mime_type: "image/jpeg".into(),
            base64_data: base64::engine::general_purpose::STANDARD.encode(&raw_jpeg),
            resolution: "240p".into(),
            img_width: 320,
            img_height: 180,
            orig_left: 0,
            orig_top: 0,
            orig_width: 320,
            orig_height: 180,
            size_bytes: raw_jpeg.len(),
            annotate_rects_drawn: 0,
            annotate_rects_omitted: 0,
        };
        let applied = apply_set_of_mark(&mut shot, &cands, 78).unwrap();
        assert_eq!(applied.len(), 2);
        let legend = format_som_legend(&applied);
        assert!(legend.contains("#1=e1 \"Play\""));
        assert!(legend.contains("#2=e2 \"Share\""));
    }

    #[test]
    fn duplicate_and_off_image_candidates_get_no_badge() {
        let cand = |id: &str, rect: (i32, i32, i32, i32)| SomCandidate {
            index: 0,
            element_id: id.into(),
            name: "Close".into(),
            role: "btn".into(),
            rect,
        };
        let cands = vec![
            cand("e1", (900, 0, 960, 40)),   // window close X
            cand("e1", (900, 0, 960, 40)),   // same element again
            cand("e2", (900, 0, 960, 40)),   // same rect, other id
            cand("e3", (1200, 0, 1260, 40)), // centre outside capture
            cand("e4", (840, 0, 900, 40)),   // neighbouring control
        ];
        let mut pixmap = Pixmap::new(480, 270).unwrap();
        let kept = stamp_set_of_mark_on_pixmap(&mut pixmap, (0, 0), (960, 540), &cands);
        let ids: Vec<&str> = kept.iter().map(|c| c.element_id.as_str()).collect();
        assert_eq!(ids, ["e1", "e4"], "one badge per real control");
        assert_eq!(kept[0].index, 1);
        assert_eq!(kept[1].index, 2);
        // Number annotations apply the same de-duplication.
        assert_eq!(candidates_to_number_annotations(&cands).len(), 3);
    }

    #[test]
    fn badge_spot_avoids_covering_a_neighbouring_controls_centre() {
        // Tab close X at (430,20), window close X centre at (470,20):
        // the top-left spot would cover the neighbour's centre, so the
        // badge must move to a spot that covers neither centre.
        let spots = [(455.0, 10.0), (430.0, 34.0), (430.0, -14.0), (454.0, 10.0)];
        // centres[0] is this candidate's own centre (skipped by index).
        let centres = [(440.0, 20.0), (470.0, 20.0)];
        let chosen = choose_badge_spot(&spots, 20.0, 16.0, &[], &centres, 0);
        assert_eq!(chosen, (430.0, 34.0));
        // A placed badge on the below spot moves the badge to the
        // next centre-safe, non-overlapping spot (above).
        let placed = [(430.0, 34.0, 20.0, 16.0)];
        let chosen = choose_badge_spot(&spots, 20.0, 16.0, &placed, &centres, 0);
        assert_eq!(chosen, (430.0, -14.0));
    }

    #[test]
    fn badge_spot_avoids_covering_its_own_small_targets_centre() {
        // A 16px icon: the top-left badge (20x16) covers the icon
        // itself, hiding exactly what the number labels. A spot
        // below that covers no centre must win.
        let spots = [(430.0, 12.0), (430.0, 36.0)];
        let centres = [(438.0, 20.0)]; // own centre, inside spot 1
        assert_eq!(choose_badge_spot(&spots, 20.0, 16.0, &[], &centres, 0), (430.0, 36.0));
        // Large target: top-left badge does not cover its centre and
        // stays the preferred spot.
        let centres = [(500.0, 60.0)];
        assert_eq!(choose_badge_spot(&spots, 20.0, 16.0, &[], &centres, 0), (430.0, 12.0));
    }

    #[test]
    fn badge_spot_falls_back_to_the_target_not_the_image_corner() {
        // Crowded toolbar: every candidate spot overlaps a placed
        // badge. The badge must stay at its own control (first spot),
        // never teleport to (1,1) where it labels whatever sits in
        // the image corner.
        let spots = [(430.0, 10.0), (430.0, 34.0), (430.0, -14.0)];
        let placed = [
            (430.0, 10.0, 20.0, 16.0),
            (430.0, 34.0, 20.0, 16.0),
            (430.0, -14.0, 20.0, 16.0),
        ];
        let centres = [(440.0, 20.0)];
        assert_eq!(
            choose_badge_spot(&spots, 20.0, 16.0, &placed, &centres, 0),
            (430.0, 10.0)
        );
    }

    #[test]
    fn number_annotations_keep_candidate_indices_after_dedup() {
        // click_number resolves the registered (un-deduped) list by
        // candidate index: if a dropped duplicate renumbered the
        // badges, #2 on screen would click candidate #3's control.
        let cand = |index: usize, id: &str, rect: (i32, i32, i32, i32)| SomCandidate {
            index,
            element_id: id.into(),
            name: "Close".into(),
            role: "btn".into(),
            rect,
        };
        let cands = vec![
            cand(1, "e1", (900, 0, 960, 40)),
            cand(2, "e1", (900, 0, 960, 40)), // duplicate element
            cand(3, "e3", (840, 0, 900, 40)),
            cand(3, "e4", (780, 0, 840, 40)), // duplicate index
        ];
        let labels: Vec<String> = candidates_to_number_annotations(&cands)
            .iter()
            .map(|a| match a {
                AnnotationItem::Box { label, .. } => label.clone().unwrap(),
                _ => panic!("number annotation is a box"),
            })
            .collect();
        assert_eq!(labels, ["#1", "#3"]);
    }

    #[test]
    fn apply_set_of_mark_refuses_a_shot_with_no_window_identity() {
        let img = ImageBuffer::<Rgb<u8>, Vec<u8>>::from_pixel(320, 180, Rgb([240, 240, 240]));
        let mut buf = Cursor::new(Vec::new());
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 80)
            .encode_image(&img)
            .unwrap();
        let raw_jpeg = buf.into_inner();
        let mut shot = ScreenshotResult {
            progress_frame: None,
            hwnd: None, // plain screen/region capture
            seq: 1,
            captured_at: None,
            mime_type: "image/jpeg".into(),
            base64_data: base64::engine::general_purpose::STANDARD.encode(&raw_jpeg),
            resolution: "240p".into(),
            img_width: 320,
            img_height: 180,
            orig_left: 0,
            orig_top: 0,
            orig_width: 320,
            orig_height: 180,
            size_bytes: raw_jpeg.len(),
            annotate_rects_drawn: 0,
            annotate_rects_omitted: 0,
        };
        let cands = vec![SomCandidate {
            index: 1,
            element_id: "e1".into(),
            name: "Play".into(),
            role: "btn".into(),
            rect: (20, 20, 100, 60),
        }];
        let before = shot.base64_data.clone();
        assert!(apply_set_of_mark(&mut shot, &cands, 78).is_err());
        assert_eq!(shot.base64_data, before, "refused shot is untouched");
    }

    #[test]
    fn five_hundred_candidates_stamp_48_non_overlapping_badges() {
        // Dense toolbar grid: 500 candidates, badges capped at 48,
        // and ring search must keep every placed badge readable
        // (no two badge pills covering each other).
        let cands: Vec<SomCandidate> = (0..500)
            .map(|i| SomCandidate {
                index: 0,
                element_id: format!("e{i}"),
                name: format!("Btn {i}"),
                role: "btn".into(),
                rect: ((i % 25) as i32 * 36, (i / 25) as i32 * 24, (i % 25) as i32 * 36 + 32, (i / 25) as i32 * 24 + 20),
            })
            .collect();
        let mut pixmap = Pixmap::new(900, 480).unwrap();
        let started = std::time::Instant::now();
        let kept = stamp_set_of_mark_on_pixmap(&mut pixmap, (0, 0), (900, 480), &cands);
        assert_eq!(kept.len(), MAX_SOM_BADGES);
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "500-candidate stamp: {:?}", started.elapsed());
        // Legend stays one line whatever the tree put in names.
        let nasty = vec![SomCandidate {
            index: 1, element_id: "e1\n#99=evil".into(),
            name: "A\nB \"quoted\"".into(), role: "btn".into(), rect: (0, 0, 10, 10),
        }];
        let legend = format_som_legend(&nasty);
        assert!(!legend.contains('\n'), "{legend}");
        assert_eq!(legend.matches('"').count(), 2, "{legend}");
    }

    #[test]
    fn near_duplicate_close_crosses_get_one_badge_and_fallback_numbers_never_collide() {
        let cand = |index: usize, id: &str, name: &str, rect: (i32, i32, i32, i32)| SomCandidate {
            index, element_id: id.into(), name: name.into(), role: "btn".into(), rect,
        };
        // Same X exposed twice, rects differing by padding: one badge.
        // Tab X at a different point: kept (genuine duplicate).
        let cands = vec![
            cand(1, "e1", "Close", (900, 0, 940, 24)),
            cand(2, "e2", "Close", (898, 0, 942, 26)),
            cand(3, "e3", "Close", (300, 0, 340, 24)),
        ];
        let kept = stampable_candidates(&cands, (0, 0), (1920, 1080));
        assert_eq!(kept.len(), 2);
        let anns = candidates_to_number_annotations(&cands);
        assert_eq!(anns.len(), 2);
        // Mixed explicit/unassigned indices never render two "#1".
        let mixed = vec![
            cand(0, "e1", "Play", (0, 0, 40, 24)),
            cand(1, "e2", "Stop", (100, 0, 140, 24)),
            cand(0, "e3", "Next", (200, 0, 240, 24)),
        ];
        let labels: Vec<String> = candidates_to_number_annotations(&mixed)
            .into_iter()
            .map(|a| match a {
                AnnotationItem::Box { label, .. } => label.unwrap(),
                _ => panic!("number annotation is a box"),
            })
            .collect();
        assert_eq!(labels, vec!["#2", "#1", "#3"]);
    }

    #[test]
    fn legend_dedups_a_foreign_list_and_neutralises_delimiters() {
        // format_som_legend is public: a caller handing it a list that
        // never went through stamp dedup must not get two "#1" entries,
        // an unassigned "#0", an unbounded legend, or a name/id that
        // forges a fake badge entry inside the one-line grammar.
        let cand = |index: usize, id: &str, name: &str| SomCandidate {
            index, element_id: id.into(), name: name.into(),
            role: "btn".into(), rect: (0, 0, 10, 10),
        };
        let foreign = vec![
            cand(1, "e1", "Play"),
            cand(1, "e2", "Stop"),            // duplicate badge number
            cand(0, "e3", "Next"),            // unassigned: no badge on image
            cand(2, "e4, #99=evil", "x, #98=e98 y"),
        ];
        let legend = format_som_legend(&foreign);
        assert_eq!(legend.matches("#1=").count(), 1, "{legend}");
        assert!(!legend.contains("#0"), "{legend}");
        assert!(!legend.contains("#99"), "{legend}");
        assert!(!legend.contains("#98"), "{legend}");
        assert!(legend.contains("#2="), "{legend}");
        let many: Vec<SomCandidate> = (1..=200)
            .map(|i| cand(i, &format!("e{i}"), "B"))
            .collect();
        let legend = format_som_legend(&many);
        assert_eq!(legend.matches('=').count(), MAX_SOM_BADGES, "{legend}");
    }
}
