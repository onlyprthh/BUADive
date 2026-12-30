//! Dive 3 Phase 3 zero-LLM `"Show numbers"` / `"Click number 7"` voice command engine
//! (inspired by OpenDive `numbers.js`). Executes numbered control clicks in <20 ms locally.

use buadive_cursor::{SomCandidate, MAX_SOM_BADGES};
use buadive_uia::UiSnapshot;
use parking_lot::Mutex;
use std::time::{Duration, Instant};

pub const NUMBER_OVERLAY_TTL: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NumberVoiceCommand {
    Show,
    Hide,
    Click(usize),
    /// Malformed or out-of-range number selection while numbers are active — cancel cleanly
    /// without guessing or forwarding to a model.
    Invalid,
}

fn parse_number_token(raw: &str) -> Option<usize> {
    let clean = raw
        .trim()
        .trim_start_matches('#')
        .replace('-', " ")
        .to_ascii_lowercase();
    if let Ok(n) = clean.parse::<usize>() {
        return (1..=MAX_SOM_BADGES).contains(&n).then_some(n);
    }
    let ones = [
        ("zero", 0usize),
        ("one", 1),
        ("two", 2),
        ("three", 3),
        ("four", 4),
        ("five", 5),
        ("six", 6),
        ("seven", 7),
        ("eight", 8),
        ("nine", 9),
        ("ten", 10),
        ("eleven", 11),
        ("twelve", 12),
        ("thirteen", 13),
        ("fourteen", 14),
        ("fifteen", 15),
        ("sixteen", 16),
        ("seventeen", 17),
        ("eighteen", 18),
        ("nineteen", 19),
    ];
    if let Some((_, v)) = ones.iter().find(|(w, _)| *w == clean) {
        return (*v >= 1 && *v <= MAX_SOM_BADGES).then_some(*v);
    }
    let tens = [("twenty", 20usize), ("thirty", 30), ("forty", 40)];
    let parts: Vec<&str> = clean.split_whitespace().collect();
    if let Some((_, t)) = tens.iter().find(|(w, _)| Some(*w) == parts.first().copied()) {
        let total = match parts.len() {
            1 => *t,
            2 => {
                let u = ones
                    .iter()
                    .find(|(w, v)| *w == parts[1] && *v >= 1 && *v <= 9)
                    .map(|(_, v)| *v)?;
                t + u
            }
            _ => return None,
        };
        return (1..=MAX_SOM_BADGES).contains(&total).then_some(total);
    }
    None
}

/// Parses spoken/typed number commands locally. Returns `None` for normal commands unrelated
/// to number badges.
pub fn parse_number_command(input: &str, overlay_active: bool) -> Option<NumberVoiceCommand> {
    let text = input
        .trim()
        .trim_end_matches(['.', '!', '?', ','])
        .to_ascii_lowercase();
    let text = text.strip_prefix("please ").unwrap_or(&text).trim();

    if matches!(text, "show numbers" | "show the numbers" | "number controls") {
        return Some(NumberVoiceCommand::Show);
    }
    if matches!(text, "hide numbers" | "hide the numbers" | "clear numbers") {
        return Some(NumberVoiceCommand::Hide);
    }
    let rest = text
        .strip_prefix("click number ")
        .or_else(|| text.strip_prefix("press number "))
        .or_else(|| text.strip_prefix("tap number "))
        .or_else(|| text.strip_prefix("click #"))
        .or_else(|| {
            if overlay_active {
                text.strip_prefix("click ")
                    .or_else(|| text.strip_prefix("press "))
                    .or_else(|| text.strip_prefix("number "))
            } else {
                None
            }
        });
    if let Some(arg) = rest {
        return Some(match parse_number_token(arg) {
            Some(n) => NumberVoiceCommand::Click(n),
            None => NumberVoiceCommand::Invalid,
        });
    }
    if overlay_active && matches!(text, "click" | "click number" | "number") {
        return Some(NumberVoiceCommand::Invalid);
    }
    None
}

/// Builds up to `MAX_SOM_BADGES` interactive candidates from a `UiSnapshot`.
/// Duplicate nodes get ONE badge, by exactly the rule the cursor
/// stamper applies when it paints badges (`is_duplicate_candidate`):
/// same element id, same rect, or the same non-empty label with
/// centres within 4px — UIA trees routinely expose both a wrapper
/// and its inner control (near-duplicate close-X rects). The two
/// rules must not diverge: when this list kept a twin the stamper
/// dropped, the legend listed two entries for the one badge shown,
/// and a spoken number could not tell the twins apart anyway.
pub fn build_som_candidates(snap: &UiSnapshot) -> Vec<SomCandidate> {
    build_som_candidates_counted(snap).0
}

/// Candidates plus how many *distinct* controls the badge cap left
/// unbadged, so model/user-facing output can say so instead of
/// implying every control carries a number.
pub fn build_som_candidates_counted(snap: &UiSnapshot) -> (Vec<SomCandidate>, usize) {
    let mut out: Vec<SomCandidate> = Vec::new();
    let mut omitted: Vec<SomCandidate> = Vec::new();
    for n in snap
        .nodes
        .iter()
        .filter(|n| n.is_interactive() && n.is_enabled && !n.is_protected && !n.rect.is_empty())
    {
        let rect = (n.rect.left, n.rect.top, n.rect.right, n.rect.bottom);
        let centre = (
            (rect.0 as i64 + rect.2 as i64) / 2,
            (rect.1 as i64 + rect.3 as i64) / 2,
        );
        let duplicate = out.iter().chain(omitted.iter()).any(|k: &SomCandidate| {
            if !n.id.is_empty() && k.element_id == n.id {
                return true;
            }
            if k.rect == rect {
                return true;
            }
            let kept_centre = (
                (k.rect.0 as i64 + k.rect.2 as i64) / 2,
                (k.rect.1 as i64 + k.rect.3 as i64) / 2,
            );
            (kept_centre.0 - centre.0).abs() <= 4
                && (kept_centre.1 - centre.1).abs() <= 4
                && !n.name.trim().is_empty()
                && k.name.trim().eq_ignore_ascii_case(n.name.trim())
        });
        if duplicate {
            continue;
        }
        let cand = SomCandidate {
            index: out.len() + 1,
            element_id: n.id.clone(),
            name: n.name.clone(),
            role: n.role.clone(),
            rect,
        };
        if out.len() >= MAX_SOM_BADGES {
            omitted.push(cand);
        } else {
            out.push(cand);
        }
    }
    (out, omitted.len())
}

/// Stores the currently visible `"Show numbers"` overlay mapping with a strict 20s TTL.
#[derive(Default)]
pub struct NumberOverlayStore {
    inner: Mutex<Option<(isize, Instant, Vec<SomCandidate>)>>,
}

impl NumberOverlayStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, hwnd: isize, items: Vec<SomCandidate>) {
        *self.inner.lock() = Some((hwnd, Instant::now() + NUMBER_OVERLAY_TTL, items));
    }

    pub fn clear(&self) {
        *self.inner.lock() = None;
    }

    pub fn is_active(&self) -> bool {
        let mut g = self.inner.lock();
        if let Some((_, exp, _)) = *g {
            if Instant::now() < exp {
                return true;
            }
            *g = None;
        }
        false
    }

    pub fn resolve(&self, index: usize) -> Option<(isize, SomCandidate)> {
        let mut g = self.inner.lock();
        let (hwnd, exp, items) = g.as_ref()?;
        if Instant::now() >= *exp {
            *g = None;
            return None;
        }
        let item = items.iter().find(|c| c.index == index)?.clone();
        Some((*hwnd, item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_digits_words_and_rejects_out_of_range_numbers() {
        assert_eq!(parse_number_command("Show numbers.", false), Some(NumberVoiceCommand::Show));
        assert_eq!(parse_number_command("Hide the numbers", true), Some(NumberVoiceCommand::Hide));
        assert_eq!(parse_number_command("Click number 7", false), Some(NumberVoiceCommand::Click(7)));
        assert_eq!(parse_number_command("Click number twenty-three", false), Some(NumberVoiceCommand::Click(23)));
        assert_eq!(parse_number_command("Click seven", true), Some(NumberVoiceCommand::Click(7)));
        assert_eq!(parse_number_command("Click #48", false), Some(NumberVoiceCommand::Click(48)));
        // Out of range (0 or >48) -> Invalid, never guessed
        assert_eq!(parse_number_command("Click number 0", true), Some(NumberVoiceCommand::Invalid));
        assert_eq!(parse_number_command("Click number 99", true), Some(NumberVoiceCommand::Invalid));
        // Normal speech when inactive stays None
        assert_eq!(parse_number_command("Click Save", false), None);
    }

    #[test]
    fn candidates_dedupe_twins_before_the_badge_cap() {
        use buadive_uia::{Rect, UiAction, UiNode};
        let node = |id: &str, name: &str, left: i32| UiNode {
            id: id.into(),
            role: "btn".into(),
            name: name.into(),
            rect: Rect { left, top: 0, right: left + 80, bottom: 32 },
            is_enabled: true,
            actions: vec![UiAction::Invoke],
            ..Default::default()
        };
        let mut nodes = vec![
            node("e1", "Save", 0),
            node("e1", "Save", 0),   // same element id repeated
            node("e2", "Save", 0),   // co-located twin, different id
            node("e3", "Save", 200), // same label, different place: real
        ];
        // Fill past the cap with twins of one control, then a real one:
        // the real control must still get a badge.
        for i in 0..MAX_SOM_BADGES {
            nodes.push(node(&format!("t{i}"), "Twin", 400));
        }
        nodes.push(node("e9", "Last", 600));
        let snap = UiSnapshot { nodes, ..Default::default() };
        let cands = build_som_candidates(&snap);
        let names: Vec<&str> = cands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Save", "Save", "Twin", "Last"]);
        assert_eq!(cands.iter().map(|c| c.index).collect::<Vec<_>>(), [1, 2, 3, 4]);
    }

    #[test]
    fn candidates_dedupe_near_duplicate_twins_like_the_badge_stamper() {
        // The cursor stamper drops a candidate whose label matches a
        // kept badge and whose centre is within 4px (wrapper + inner
        // close-X). The candidate list feeding the legend must apply
        // the same rule, or the legend lists two entries for the one
        // badge actually stamped.
        use buadive_uia::{Rect, UiAction, UiNode};
        let node = |id: &str, role: &str, name: &str, rect: (i32, i32, i32, i32)| UiNode {
            id: id.into(),
            role: role.into(),
            name: name.into(),
            rect: Rect { left: rect.0, top: rect.1, right: rect.2, bottom: rect.3 },
            is_enabled: true,
            actions: vec![UiAction::Invoke],
            ..Default::default()
        };
        let snap = UiSnapshot {
            nodes: vec![
                node("e1", "btn", "Close", (900, 0, 960, 40)),
                // Inner twin: slightly smaller rect, centre within 4px,
                // label differs only by case/whitespace.
                node("e2", "btn", " close ", (902, 2, 958, 38)),
                // Same centre, different label: a real second control
                // the stamper would badge separately... except the
                // stamper also drops exact-rect twins; this rect is
                // offset, so it stays.
                node("e3", "btn", "Minimize", (904, 0, 964, 40)),
                // Same label, centre far away: real.
                node("e4", "btn", "Close", (100, 0, 160, 40)),
                // Exact rect twin under another label/role: stamper
                // drops it, legend must too.
                node("e5", "link", "Dismiss", (900, 0, 960, 40)),
            ],
            ..Default::default()
        };
        let cands = build_som_candidates(&snap);
        let ids: Vec<&str> = cands.iter().map(|c| c.element_id.as_str()).collect();
        assert_eq!(ids, ["e1", "e3", "e4"]);
        assert_eq!(cands.iter().map(|c| c.index).collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[test]
    fn candidates_count_distinct_controls_omitted_by_the_badge_cap() {
        // Past MAX_SOM_BADGES the legend must be able to say how many
        // distinct controls got no badge; twins of kept/omitted
        // controls are not extra omitted controls.
        use buadive_uia::{Rect, UiAction, UiNode};
        let node = |id: String, name: &str, left: i32| UiNode {
            id,
            role: "btn".into(),
            name: name.into(),
            rect: Rect { left, top: 0, right: left + 40, bottom: 40 },
            is_enabled: true,
            actions: vec![UiAction::Invoke],
            ..Default::default()
        };
        let mut nodes: Vec<UiNode> = (0..MAX_SOM_BADGES)
            .map(|i| node(format!("e{i}"), "Btn", (i as i32) * 100))
            .collect();
        nodes.push(node("x1".into(), "Extra", 10_000));
        nodes.push(node("x2".into(), "Extra", 10_000)); // twin of omitted
        nodes.push(node("x3".into(), "More", 11_000));
        nodes.push(node("e0".into(), "Btn", 0)); // twin of kept
        let snap = UiSnapshot { nodes, ..Default::default() };
        let (cands, omitted) = build_som_candidates_counted(&snap);
        assert_eq!(cands.len(), MAX_SOM_BADGES);
        assert_eq!(omitted, 2);
        let (cands, omitted) = build_som_candidates_counted(&UiSnapshot::default());
        assert!(cands.is_empty() && omitted == 0);
    }

    #[test]
    fn store_resolves_active_badges_and_clears_cleanly() {
        let store = NumberOverlayStore::new();
        assert!(!store.is_active());
        store.set(
            55,
            vec![SomCandidate {
                index: 3,
                element_id: "e3".into(),
                name: "Submit".into(),
                role: "btn".into(),
                rect: (10, 10, 80, 40),
            }],
        );
        assert!(store.is_active());
        let (hwnd, cand) = store.resolve(3).unwrap();
        assert_eq!(hwnd, 55);
        assert_eq!(cand.element_id, "e3");
        assert!(store.resolve(4).is_none());
        store.clear();
        assert!(!store.is_active());
    }
}
