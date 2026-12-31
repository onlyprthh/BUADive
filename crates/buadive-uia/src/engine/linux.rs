use super::*;
use crate::types::verify_live_target;
use buadive_core::linux::Worker;
use serde_json::json;

static WINDOWS: Worker = Worker::new(SCRIPT, 3);

pub fn enumerate_visible_windows() -> Vec<WindowInfo> {
    WINDOWS.call(json!(["windows"])).unwrap_or_default()
}
pub fn foreground_window() -> Option<WindowInfo> {
    enumerate_visible_windows()
        .into_iter()
        .find(|w| w.is_foreground)
}
pub fn window_info(id: isize) -> Option<WindowInfo> {
    enumerate_visible_windows()
        .into_iter()
        .find(|w| w.hwnd == id)
}
pub fn window_at(x: i32, y: i32) -> Option<(isize, i32)> {
    enumerate_visible_windows()
        .into_iter()
        .filter(|w| !w.is_minimized && w.rect.contains_point(x, y))
        .max_by_key(|w| w.is_foreground)
        .map(|w| (w.hwnd, (w.hwnd >> 16) as i32))
}
pub fn manage_window(hwnd: isize, action: &str) -> Result<Option<String>> {
    WINDOWS.call(json!(["manage", hwnd, action]))
}

// Each engine owns its element cache. Watchers use scratch snapshots.
pub(super) struct Backend {
    worker: Worker,
    tabs_cache: BrowserTabsCache,
}
impl Backend {
    pub fn new() -> Result<Self> {
        Ok(Self { worker: Worker::new(SCRIPT, 4), tabs_cache: BrowserTabsCache::new() })
    }
    pub fn snapshot(
        &mut self,
        hwnd: Option<isize>,
        limit: usize,
        observe: bool,
        goal: Option<&str>,
    ) -> Result<UiSnapshot> {
        let start = std::time::Instant::now();
        let (open_windows, mut nodes): (Vec<WindowInfo>, Vec<UiNode>) =
            self.worker.call(json!(["snapshot", hwnd, limit, observe]))?;
        let window = open_windows
            .iter()
            .find(|w| hwnd.map_or(w.is_foreground, |h| w.hwnd == h))
            .cloned()
            .unwrap_or_default();
        if window.hwnd == 0 || is_self_window(&window) {
            nodes.clear();
        }
        let browser_tabs = if is_browser_process(&window.process_name) {
            match self.tabs_cache.get(window.hwnd, &window.title, std::time::Instant::now()) {
                Some(tabs) => tabs,
                None => {
                    let tabs = tabs(&window, &nodes);
                    self.tabs_cache.insert(
                        window.hwnd,
                        window.title.clone(),
                        tabs.clone(),
                        std::time::Instant::now(),
                    );
                    tabs
                }
            }
        } else {
            vec![]
        };
        // The AT-SPI worker already applied the node limit; goal ranking can
        // still reorder admission and cap navigation chrome within it.
        let nodes = if goal.is_some() {
            rank_admission(nodes, limit, goal)
        } else {
            nodes
        };
        Ok(UiSnapshot {
            window,
            open_windows,
            browser_tabs,
            is_sparse: nodes.iter().filter(|n| n.is_interactive()).count() < 3,
            nodes,
            captured_ms: start.elapsed().as_millis() as u64,
            ..Default::default()
        })
    }
    pub fn foreground_window_info(&self) -> Result<WindowInfo> {
        Ok(foreground_window().unwrap_or_default())
    }
    /// Innermost element containing the point in `hwnd` (`0` =
    /// foreground). AT-SPI has no system-wide point query, so this
    /// is window-scoped; the worker's `point` mode is read-only —
    /// a probe never binds or evicts a cached target. Any worker
    /// failure is `Ok(None)` (no evidence), matching the other
    /// backends.
    pub fn element_at_point(&self, hwnd: isize, x: i32, y: i32) -> Result<Option<UiNode>> {
        let nodes: Vec<UiNode> = match self.worker.call(json!(["nodes", hwnd, 256, "point", [x, y]])) {
            Ok(nodes) => nodes,
            Err(_) => return Ok(None),
        };
        Ok(crate::types::innermost_at_point(&nodes, x, y).cloned().map(|mut node| {
            node.id.clear();
            node
        }))
    }
    pub fn query_focused(&self) -> Result<Option<UiNode>> {
        let nodes: Vec<UiNode> = self.worker.call(json!(["nodes", 0, 1, "focus", null]))?;
        Ok(nodes.into_iter().next())
    }
    pub fn query_controls(
        &self,
        h: isize,
        roles: &[String],
        hint: Option<&str>,
        limit: usize,
    ) -> Result<Vec<UiNode>> {
        self.worker
            .call(json!(["nodes", h, limit, "controls", [roles, hint]]))
    }
    pub fn query_region(&self, h: isize, r: Rect, limit: usize) -> Result<Vec<UiNode>> {
        let mut nodes: Vec<UiNode> = self.worker.call(json!(["nodes", h, 1000, "region", r]))?;
        // Innermost interactive control first, like the other backends:
        // a small text label inside a button must not win the region.
        nodes.sort_by_key(|n| (!n.is_interactive(), n.rect.area()));
        nodes.truncate(limit.max(1));
        Ok(nodes)
    }
    pub fn expand_subtree(&self, id: &str, limit: usize) -> Result<Vec<UiNode>> {
        self.worker.call(json!(["nodes", 0, limit, "subtree", id]))
    }
    pub fn read_text_rows(&self, id: &str) -> Result<Vec<String>> {
        self.worker.call(json!(["rows", id]))
    }
    fn tab_nodes(&self, h: isize) -> Result<Vec<(BrowserTab, String)>> {
        let w = window_info(h).ok_or_else(|| anyhow!("Window closed"))?;
        let nodes = self.query_controls(h, &["tab".into()], None, 100)?;
        Ok(tabs(&w, &nodes)
            .into_iter()
            .zip(nodes.into_iter().map(|n| n.id))
            .collect())
    }
    pub fn list_browser_tabs(&mut self, h: isize) -> Result<Vec<BrowserTab>> {
        if let Some(w) = window_info(h) {
            if let Some(tabs) = self.tabs_cache.get(h, &w.title, std::time::Instant::now()) {
                return Ok(tabs);
            }
            let tabs: Vec<BrowserTab> =
                self.tab_nodes(h)?.into_iter().map(|p| p.0).collect();
            self.tabs_cache.insert(h, w.title, tabs.clone(), std::time::Instant::now());
            return Ok(tabs);
        }
        Ok(self.tab_nodes(h)?.into_iter().map(|p| p.0).collect())
    }
    pub fn activate_browser_tab(&mut self, h: isize, q: &[String]) -> Result<Option<BrowserTab>> {
        self.tabs_cache.invalidate(h);
        let mut best: Option<(usize, BrowserTab, String)> = None;
        let mut tied_title: Option<String> = None;
        for (tab, id) in self.tab_nodes(h)? {
            let score = score_browser_tab_match(&tab.title, q);
            if score == 0 {
                continue;
            }
            match &best {
                None => best = Some((score, tab, id)),
                Some((best_score, _, _)) if score > *best_score => {
                    tied_title = None;
                    best = Some((score, tab, id));
                }
                Some((best_score, best_tab, _)) if score == *best_score => {
                    tied_title = Some(best_tab.title.clone());
                }
                _ => {}
            }
        }
        if let Some(title) = tied_title {
            return Err(anyhow!(
                "Ambiguous browser tab '{title}': several tabs match equally; refusing to guess"
            ));
        }
        if let Some((_, tab, id)) = best {
            if !tab.is_selected {
                // The select result decides: ignoring a refusal/unknown
                // reported a tab switch that never happened.
                let result = self.select(&id)?;
                match result.outcome {
                    super::InvokeOutcome::Invoked => {}
                    super::InvokeOutcome::Unknown => {
                        return Err(anyhow!(
                            "UNKNOWN (may have switched; verify the window title before retrying): {}",
                            result.message
                        ));
                    }
                    super::InvokeOutcome::NotInvoked => {
                        return Err(anyhow!(
                            "Matched browser tab '{}' but could not activate it",
                            tab.title
                        ));
                    }
                }
            }
            return Ok(Some(tab));
        }
        Ok(None)
    }
    fn act(&self, id: &str, action: &str, value: &str) -> Result<UiaActionResult> {
        let node: UiNode = self.worker.call(json!(["act", id, action, value]))?;
        Ok(UiaActionResult::invoked(
            format!("AT-SPI {action} {id}"),
            Some(node.center()),
        ))
    }
    /// Activating AT-SPI action: a worker read timeout means the action
    /// may already have been dispatched; report Unknown instead of a
    /// plain error so the caller does not blindly retry with a hardware
    /// click and double-act. Applies to toggle/select/expand exactly as
    /// to invoke.
    fn act_activating(&self, id: &str, action: &str) -> Result<UiaActionResult> {
        self.act_activating_value(id, action, "")
    }

    fn act_activating_value(
        &self,
        id: &str,
        action: &str,
        value: &str,
    ) -> Result<UiaActionResult> {
        match self.act(id, action, value) {
            Ok(result) => Ok(result),
            Err(e) if is_worker_timeout(&e) => Ok(UiaActionResult::unknown(
                format!("AT-SPI {action} timed out for {id}"),
                None,
            )),
            Err(e) => Err(e),
        }
    }

    /// set_value/focus timeouts fail closed as errors (a fallback
    /// retype would duplicate text that may have landed), but the
    /// error says the outcome is unknown, not "did not happen".
    fn act_strict(&self, id: &str, action: &str, value: &str) -> Result<UiaActionResult> {
        match self.act(id, action, value) {
            Ok(result) => Ok(result),
            Err(e) if is_worker_timeout(&e) => Err(anyhow!(
                "UNKNOWN (may have fired; verify before retrying): AT-SPI {action} timed out for {id}"
            )),
            Err(e) => Err(e),
        }
    }
    pub fn invoke(&self, id: &str) -> Result<UiaActionResult> {
        self.act_activating(id, "invoke")
    }
    pub fn toggle(&self, id: &str) -> Result<UiaActionResult> {
        self.act_activating(id, "toggle")
    }
    pub fn select(&self, id: &str) -> Result<UiaActionResult> {
        self.act_activating(id, "select")
    }
    pub fn focus(&self, id: &str) -> Result<UiaActionResult> {
        self.act_strict(id, "focus", "")
    }
    pub fn expand(&self, id: &str, expand: bool) -> Result<UiaActionResult> {
        self.act_activating(id, if expand { "expand" } else { "collapse" })
    }
    pub fn scroll(&self, id: &str, d: &str) -> Result<UiaActionResult> {
        // Unknown on timeout, never a plain error a wheel fallback
        // would double-scroll from. Direction rides in the value slot.
        self.act_activating_value(id, "scroll", d)
    }
    pub fn set_value(&self, id: &str, v: &str) -> Result<UiaActionResult> {
        self.act_strict(id, "value", v)
    }
    pub fn verify_target(
        &self,
        id: &str,
        role: &str,
        name: &str,
        r: Rect,
    ) -> Result<TargetVerification> {
        let n: UiNode = self.worker.call(json!(["live", id]))?;
        Ok(verify_live_target(
            role,
            name,
            r,
            &n.role,
            &n.name,
            n.rect,
            n.is_enabled,
            n.rect.is_empty(),
            n.is_protected,
        ))
    }
}
fn tabs(w: &WindowInfo, nodes: &[UiNode]) -> Vec<BrowserTab> {
    nodes
        .iter()
        .filter(|n| n.role == "tab")
        .map(|n| BrowserTab {
            hwnd: w.hwnd,
            title: n.name.clone(),
            process_name: w.process_name.clone(),
            is_selected: n.state.as_deref() == Some("selected"),
        })
        .collect()
}

fn is_worker_timeout(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| {
                matches!(
                    io.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                )
            })
    })
}

pub(crate) const SCRIPT: &str = concat!(
    include_str!("navigation.py"),
    "\n",
    include_str!("atspi.py")
);
pub fn desktop_action(args: &serde_json::Value) -> Result<Option<String>> {
    // Compositor commands don't need to load PyGObject or wait behind a
    // window enumeration if a client is slow to answer AT-SPI requests.
    static DESKTOP: Worker = Worker::new(
        concat!(include_str!("navigation.py"), "\ndispatch = desktop_action"),
        4,
    );
    DESKTOP.call(json!([args]))
}
