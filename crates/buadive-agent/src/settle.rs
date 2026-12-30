//! Dive 3 Phase 2 adaptive change-driven settle detector.
//! Replaces static post-action sleeps with meaningful UIA delta checks that ignore
//! periodic ticking clocks, playback counters, and blinking cursors.

use buadive_uia::{UiNode, UiSnapshot};

/// Returns true when a UIA text/name value is purely a ticking clock or media timestamp
/// (e.g. `12:34`, `12:34:56`, `1:05 PM`, `04:19 / 12:00`), so settle watchers ignore it.
pub fn is_clock_like_text(s: &str) -> bool {
    // Allocation-free: this runs per node on every settle poll (~65ms).
    let t = s.trim();
    if t.is_empty() || t.len() > 24 {
        return false;
    }
    let mut saw_colon = false;
    for part in t.split(|c: char| c.is_whitespace() || c == '/' || c == '-') {
        if part.is_empty() || part.eq_ignore_ascii_case("am") || part.eq_ignore_ascii_case("pm") {
            continue;
        }
        // Any casing of the meridiem suffix ("1:05Pm" is a clock too;
        // the old lowercase-everything version caught it).
        let part = if part.len() > 2
            && part.as_bytes()[part.len() - 2..].iter().all(u8::is_ascii_alphabetic)
            && (part[part.len() - 2..].eq_ignore_ascii_case("am")
                || part[part.len() - 2..].eq_ignore_ascii_case("pm"))
        {
            &part[..part.len() - 2]
        } else {
            part
        };
        if !part.contains(':') {
            return false;
        }
        saw_colon = true;
        let mut segs = 0usize;
        for seg in part.split(':') {
            segs += 1;
            if seg.is_empty() || seg.len() > 2 || !seg.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
        if !(2..=3).contains(&segs) {
            return false;
        }
    }
    saw_colon
}

/// The comparable identity of a node for settle purposes, or `None` for
/// pure ticking-clock nodes. Borrowed fields only — no per-poll strings.
fn node_key(n: &UiNode) -> Option<(&str, &str, &str, &str, bool, bool, Option<buadive_uia::UiLayer>)> {
    let val = if n.is_protected {
        "[P]"
    } else {
        n.value.as_deref().unwrap_or("")
    };
    if !n.is_interactive() && is_clock_like_text(&n.name) && (val.is_empty() || is_clock_like_text(val)) {
        return None;
    }
    let filtered_val = if is_clock_like_text(val) { "" } else { val.trim() };
    Some((
        n.role.as_str(),
        n.name.trim(),
        filtered_val,
        n.state.as_deref().unwrap_or(""),
        n.has_focus,
        // Enabled/layer transitions are often exactly what a wait is
        // waiting for (button enables, menu layer opens) with the
        // visible text unchanged.
        n.is_enabled,
        n.layer,
    ))
}

/// Whether a DOM delta may count as a *proven effect* of the action that
/// just ran. This must be the meaningful-change test, not the raw
/// `diff_from`: a ticking clock / playback counter changes its node name
/// every second, so `diff_from` reported a change after ANY action on a
/// media page — resetting the Progress idle/repeat guards forever and
/// marking dead clicks "observed effect" while nothing the agent did
/// had any effect at all.
pub fn dom_proves_effect(prev: &UiSnapshot, curr: &UiSnapshot) -> bool {
    has_meaningful_ui_change(prev, curr)
}

/// Returns true when `curr` differs meaningfully from `prev` (window switch, added/removed
/// interactive controls, focus/state/value changes — ignoring pure ticking clock updates).
pub fn has_meaningful_ui_change(prev: &UiSnapshot, curr: &UiSnapshot) -> bool {
    if prev.window.hwnd != curr.window.hwnd || prev.window.title != curr.window.title {
        return true;
    }
    let mut prev_keys = prev.nodes.iter().filter_map(node_key);
    let mut curr_keys = curr.nodes.iter().filter_map(node_key);
    loop {
        match (prev_keys.next(), curr_keys.next()) {
            (None, None) => return false,
            (a, b) if a != b => return true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buadive_uia::{UiAction, WindowInfo};

    #[test]
    fn clock_filter_ignores_timestamps_and_keeps_real_text() {
        for clk in ["12:34", "12:34:56", "1:05 PM", "1:05Pm", "12:34aM", "04:19 / 12:00", "00:01"] {
            assert!(is_clock_like_text(clk), "expected clock: {clk}");
        }
        for real in ["Save", "Meeting at 3:00", "213x62", "Display is 42", "Error 404", "12:34\u{20ac}"] {
            assert!(!is_clock_like_text(real), "unexpected clock: {real}");
        }
    }

    #[test]
    fn meaningful_ui_change_ignores_clock_ticks_but_detects_real_updates() {
        let base = UiSnapshot {
            window: WindowInfo {
                hwnd: 1,
                title: "Player".into(),
                ..Default::default()
            },
            nodes: vec![
                UiNode {
                    id: "e1".into(),
                    role: "text".into(),
                    name: "01:23".into(),
                    ..Default::default()
                },
                UiNode {
                    id: "e2".into(),
                    role: "btn".into(),
                    name: "Pause".into(),
                    actions: vec![UiAction::Invoke],
                    is_enabled: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let mut clock_tick = base.clone();
        clock_tick.nodes[0].name = "01:24".into();
        assert!(!has_meaningful_ui_change(&base, &clock_tick));
        // A clock tick must never prove an action worked, even though
        // the raw diff sees the renamed node.
        assert!(clock_tick.diff_from(&base).is_some());
        assert!(!dom_proves_effect(&base, &clock_tick));

        let mut real_change = base.clone();
        real_change.nodes[1].name = "Play".into();
        assert!(has_meaningful_ui_change(&base, &real_change));

        // A control becoming enabled / moving into a menu layer is the
        // change a wait is waiting for, even with identical text.
        let mut enabled = base.clone();
        enabled.nodes[1].is_enabled = false;
        assert!(has_meaningful_ui_change(&base, &enabled));
        let mut layered = base.clone();
        layered.nodes[1].layer = Some(buadive_uia::UiLayer::Menu);
        assert!(has_meaningful_ui_change(&base, &layered));
    }
}
