//! Windows UI Automation backend. Lives on the engine's worker thread.
use super::{
    bind_element, is_browser_process, is_document_or_download_node, is_self_window,
    is_worth_showing, is_zero_uia_gpu_process, rect_intersects_viewport, score_browser_tab_match,
    non_idempotent_fallback_may_run, BrowserTabsCache, NegativeCache, NodeFilter,
    PatternAttempt, ProcessNameCache, UiaActionResult, MAX_OPEN_WINDOWS,
};
use crate::chromium::wake_chromium_accessibility;
use crate::types::{
    verify_live_target, BrowserTab, Rect, TargetVerification, UiAction, UiLayer, UiNode,
    UiSnapshot, WindowInfo,
};
use anyhow::{anyhow, Context, Result};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::{BSTR, Interface, PWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, IUIAutomation,
    IUIAutomationCacheRequest, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern, IUIAutomationScrollPattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationValuePattern,
    ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement, ScrollAmount_NoAmount,
    ToggleState_On, TreeScope_Children, TreeScope_Element, TreeScope_Subtree,
    UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
    UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId, UIA_DataItemControlTypeId,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId, UIA_ExpandCollapsePatternId,
    UIA_GroupControlTypeId, UIA_HasKeyboardFocusPropertyId, UIA_HelpTextPropertyId,
    UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_IsExpandCollapsePatternAvailablePropertyId,
    UIA_IsInvokePatternAvailablePropertyId, UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId,
    UIA_IsScrollPatternAvailablePropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId, UIA_IsTogglePatternAvailablePropertyId,
    UIA_IsValuePatternAvailablePropertyId, UIA_LegacyIAccessiblePatternId, UIA_ListControlTypeId,
    UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId, UIA_MenuControlTypeId,
    UIA_MenuItemControlTypeId, UIA_NamePropertyId, UIA_PaneControlTypeId,
    UIA_RadioButtonControlTypeId, UIA_ScrollPatternId, UIA_SelectionItemIsSelectedPropertyId,
    UIA_SelectionItemPatternId, UIA_SliderControlTypeId, UIA_SplitButtonControlTypeId,
    UIA_TabControlTypeId, UIA_TabItemControlTypeId, UIA_TextControlTypeId, UIA_TogglePatternId,
    UIA_ToggleToggleStatePropertyId, UIA_ToolBarControlTypeId, UIA_TreeControlTypeId,
    UIA_TreeItemControlTypeId, UIA_ValuePatternId, UIA_ValueValuePropertyId,
    UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, IsZoomed, SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_GETTEXT,
};

/// Balances `CoInitializeEx`. Declared last in `Backend` so COM outlives every interface.
struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(super) struct Backend {
    element_cache: HashMap<String, (IUIAutomationElement, Rect)>,
    /// Generation for query-result ids (`q3_1`, `l4_2`, ...). Reusing
    /// `q1` for every query silently rebound an id a caller still held
    /// to a different element; generations make stale ids miss instead.
    query_seq: u64,
    woken_hwnds: HashSet<isize>,
    tabs_cache: BrowserTabsCache,
    composer_rescue_miss: NegativeCache,
    cache_req: IUIAutomationCacheRequest,
    automation: IUIAutomation,
    _com: ComGuard,
}

fn as_hwnd(hwnd: isize) -> HWND {
    HWND(hwnd as *mut core::ffi::c_void)
}

fn or_foreground(hwnd: isize) -> HWND {
    if hwnd == 0 { unsafe { GetForegroundWindow() } } else { as_hwnd(hwnd) }
}

impl Backend {
    pub fn new() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() {
            return Err(anyhow!("CoInitializeEx failed: {:?}", hr));
        }
        let com = ComGuard;
        let automation: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .context("CoCreateInstance(CUIAutomation) failed")?
        };
        let cache_req = build_cache_request(&automation)?;
        Ok(Self {
            element_cache: HashMap::new(),
            query_seq: 0,
            woken_hwnds: HashSet::new(),
            tabs_cache: BrowserTabsCache::new(),
            composer_rescue_miss: NegativeCache::new(Duration::from_secs(2)),
            cache_req,
            automation,
            _com: com,
        })
    }

    pub fn read_text_rows(&self, element_id: &str) -> Result<Vec<String>> {
        let (root, _) = self.element_cache.get(element_id)
            .ok_or_else(|| anyhow!("Text container is no longer available"))?;
        unsafe {
            let cond = self.automation.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &windows::core::VARIANT::from(UIA_TextControlTypeId.0),
            )?;
            let rows = root.FindAllBuildCache(TreeScope_Subtree, &cond, &self.cache_req)?;
            let mut names = Vec::new();
            for i in 0..rows.Length()?.min(640) {
                let name = rows.GetElement(i)?.CachedName()?.to_string();
                if !name.is_empty() && name.len() <= 96 {
                    names.push(name);
                }
            }
            Ok(names)
        }
    }

    /// `None` captures the foreground window. `observe_only` leaves the ID bindings untouched.
    pub fn snapshot(
        &mut self,
        hwnd: Option<isize>,
        max_nodes: usize,
        observe_only: bool,
        goal: Option<&str>,
    ) -> Result<UiSnapshot> {
        let hwnd = hwnd.map_or_else(|| unsafe { GetForegroundWindow() }, as_hwnd);
        let mut scratch = HashMap::new();
        capture_window_snapshot(
            &self.automation,
            &self.cache_req,
            hwnd,
            max_nodes,
            goal,
            if observe_only { &mut scratch } else { &mut self.element_cache },
            &mut self.woken_hwnds,
            &mut self.tabs_cache,
            &mut self.composer_rescue_miss,
        )
    }

    fn next_query_prefix(&mut self, kind: &str) -> String {
        self.query_seq += 1;
        format!("{kind}{}_", self.query_seq)
    }

    pub fn query_focused(&mut self) -> Result<Option<UiNode>> {
        let prefix = self.next_query_prefix("qf");
        query_focused_element(&self.automation, &self.cache_req, &mut self.element_cache, &prefix)
    }

    /// `0` queries the foreground window.
    pub fn query_controls(&mut self, hwnd: isize, roles: &[String], name_hint: Option<&str>, limit: usize) -> Result<Vec<UiNode>> {
        let h = or_foreground(hwnd);
        let prefix = self.next_query_prefix("q");
        query_controls_targeted(&self.automation, &self.cache_req, h, roles, name_hint, limit, &mut self.element_cache, &prefix)
    }

    pub fn query_region(&mut self, hwnd: isize, region: Rect, limit: usize) -> Result<Vec<UiNode>> {
        let h = or_foreground(hwnd);
        let prefix = self.next_query_prefix("l");
        query_region_elements(&self.automation, &self.cache_req, h, region, limit, &mut self.element_cache, &prefix)
    }

    pub fn expand_subtree(&mut self, id: &str, limit: usize) -> Result<Vec<UiNode>> {
        let prefix = self.next_query_prefix("s");
        expand_element_subtree(&self.automation, &self.cache_req, id, limit, &mut self.element_cache, &prefix)
    }

    pub fn list_browser_tabs(&mut self, hwnd: isize) -> Result<Vec<BrowserTab>> {
        let h = as_hwnd(hwnd);
        let win = window_info_from_hwnd(h, false);
        if let Some(tabs) = self.tabs_cache.get(hwnd, &win.title, Instant::now()) {
            return Ok(tabs);
        }
        let tabs: Vec<BrowserTab> =
            collect_browser_tab_elements(&self.automation, &self.cache_req, h, &win.process_name)?
                .into_iter()
                .map(|(tab, _, _)| tab)
                .collect();
        self.tabs_cache.insert(hwnd, win.title, tabs.clone(), Instant::now());
        Ok(tabs)
    }

    pub fn activate_browser_tab(&mut self, hwnd: isize, queries: &[String]) -> Result<Option<BrowserTab>> {
        let h = as_hwnd(hwnd);
        let win = window_info_from_hwnd(h, false);
        // Activation needs live elements, so it always rescans; the cached
        // list is stale the moment a different tab becomes active.
        self.tabs_cache.invalidate(hwnd);
        activate_browser_tab_for_hwnd(&self.automation, &self.cache_req, h, &win.process_name, queries)
    }

    pub fn invoke(&self, id: &str) -> Result<UiaActionResult> {
        exec_invoke(&self.element_cache, id)
    }
    pub fn set_value(&self, id: &str, value: &str) -> Result<UiaActionResult> {
        exec_set_value(&self.element_cache, id, value)
    }
    pub fn toggle(&self, id: &str) -> Result<UiaActionResult> {
        exec_toggle(&self.element_cache, id)
    }
    pub fn select(&self, id: &str) -> Result<UiaActionResult> {
        exec_select(&self.element_cache, id)
    }
    pub fn expand(&self, id: &str, expand: bool) -> Result<UiaActionResult> {
        exec_expand(&self.element_cache, id, expand)
    }
    pub fn focus(&self, id: &str) -> Result<UiaActionResult> {
        exec_focus(&self.element_cache, id)
    }
    pub fn scroll(&self, id: &str, direction: &str) -> Result<UiaActionResult> {
        exec_scroll(&self.element_cache, id, direction)
    }
    pub fn verify_target(
        &self,
        id: &str,
        expected_role: &str,
        expected_name: &str,
        expected_rect: Rect,
    ) -> Result<TargetVerification> {
        exec_verify_target(&self.element_cache, id, expected_role, expected_name, expected_rect)
    }
    pub fn foreground_window_info(&self) -> Result<WindowInfo> {
        let hwnd = unsafe { GetForegroundWindow() };
        Ok(window_info_from_hwnd(hwnd, true))
    }

    /// Topmost element at a screen point, system-wide: an overlay
    /// from another window covering the intended centre is exactly
    /// what this must catch, so `hwnd` does not scope it. Never
    /// binds into `element_cache` — a probe is evidence, not a
    /// registration. Any COM failure is `Ok(None)` (no evidence),
    /// never a new click failure mode on sparse/canvas surfaces.
    pub fn element_at_point(&self, _hwnd: isize, x: i32, y: i32) -> Result<Option<UiNode>> {
        let Ok(elem) = (unsafe {
            self.automation
                .ElementFromPointBuildCache(POINT { x, y }, &self.cache_req)
        }) else {
            return Ok(None);
        };
        // `extract_node` clips to a viewport; the probe's viewport
        // is the point's neighbourhood, saturating at screen edges.
        let viewport = Rect {
            left: x.saturating_sub(4096),
            top: y.saturating_sub(4096),
            right: x.saturating_add(4096),
            bottom: y.saturating_add(4096),
        };
        Ok(extract_node(&elem, 0, &viewport).map(|(mut node, _)| {
            node.id.clear();
            node
        }))
    }
}

fn build_cache_request(automation: &IUIAutomation) -> Result<IUIAutomationCacheRequest> {
    unsafe {
        let req = automation.CreateCacheRequest()?;
        req.SetTreeScope(TreeScope_Element)?;
        for prop in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_HelpTextPropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_ValueValuePropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
            UIA_ExpandCollapseExpandCollapseStatePropertyId,
            UIA_IsInvokePatternAvailablePropertyId,
            UIA_IsValuePatternAvailablePropertyId,
            UIA_IsTogglePatternAvailablePropertyId,
            UIA_IsSelectionItemPatternAvailablePropertyId,
            UIA_IsExpandCollapsePatternAvailablePropertyId,
            UIA_IsScrollPatternAvailablePropertyId,
        ] {
            let _ = req.AddProperty(prop);
        }
        Ok(req)
    }
}

fn capture_window_snapshot(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    hwnd: HWND,
    max_nodes: usize,
    goal: Option<&str>,
    element_cache: &mut HashMap<String, (IUIAutomationElement, Rect)>,
    woken_hwnds: &mut HashSet<isize>,
    tabs_cache: &mut BrowserTabsCache,
    composer_rescue_miss: &mut NegativeCache,
) -> Result<UiSnapshot> {
    // A bound snapshot replaces the bindings from its first moment:
    // early returns below (no window, zero-UIA GPU app, root failure)
    // must not leave the previous window's `e1..` ids invocable
    // against a snapshot that no longer contains them. Observe-only
    // passes a scratch map, so this never touches live bindings.
    element_cache.clear();
    let start = Instant::now();
    let open_windows = enumerate_visible_windows();
    let win_info = window_info_from_hwnd(hwnd, true);

    if hwnd.0.is_null() {
        return Ok(UiSnapshot {
            window: win_info,
            open_windows,
            browser_tabs: Vec::new(),
            nodes: Vec::new(),
            captured_ms: start.elapsed().as_millis() as u64,
            is_sparse: true,
            ..Default::default()
        });
    }

    // 0-UIA OpenGL/Vulkan/DirectX 3D viewport apps (Blender, Unity, Godot, Unreal) have no useful
    // UIA subtree and can block `FindAllBuildCache` for 4500ms+ while rendering — return instantly (~2ms)!
    if is_zero_uia_gpu_process(&win_info.process_name) {
        return Ok(UiSnapshot {
            window: win_info,
            open_windows,
            browser_tabs: Vec::new(),
            nodes: Vec::new(),
            captured_ms: start.elapsed().as_millis() as u64,
            is_sparse: true,
            ..Default::default()
        });
    }

    // Wake Chromium / Electron / WebView2 renderer accessibility ONCE per HWND (saves round-trips!)
    let hwnd_key = hwnd.0 as isize;
    if woken_hwnds.insert(hwnd_key) {
        wake_chromium_accessibility(hwnd, &win_info.class_name, &win_info.process_name);
        if woken_hwnds.len() > 64 {
            woken_hwnds.clear();
            woken_hwnds.insert(hwnd_key);
        }
    }

    let root = unsafe {
        automation
            .ElementFromHandleBuildCache(hwnd, cache_req)
            .or_else(|_| automation.ElementFromHandle(hwnd))
            .context("ElementFromHandle failed")?
    };

    // Filter out offscreen elements in native C++ UIA BEFORE marshaling properties across COM!
    let cond = unsafe {
        automation
            .CreatePropertyCondition(
                UIA_IsOffscreenPropertyId,
                &windows::core::VARIANT::from(false),
            )
            .or_else(|_| automation.CreateTrueCondition())?
    };
    let all_elements = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &cond, cache_req) };

    let mut nodes: Vec<UiNode> = Vec::new();

    let mut idx = 1usize;
    let mut hit_scan_cap = false;

    if let Ok(arr) = all_elements {
        let raw_len = unsafe { arr.Length().unwrap_or(0) };
        hit_scan_cap = raw_len >= 2400;
        let len = raw_len.min(2400);
        let mut filter = NodeFilter::with_goal(max_nodes, goal);

        for i in 0..len {
            if nodes.len() >= max_nodes {
                break;
            }
            let Ok(elem) = (unsafe { arr.GetElement(i) }) else {
                continue;
            };
            if let Some((node, rect)) = extract_node(&elem, idx, &win_info.rect) {
                if !filter.admit(&node, &nodes) {
                    continue;
                }
                bind_element(element_cache, node.id.clone(), elem, rect);
                nodes.push(node);
                idx += 1;
            }
        }
    }

    // DIVE2 §Desktop: Guarantee focused control AND composer/editor inputs are NEVER starved out
    // by a giant chat sidebar or list hitting the 2400-element scan cap (e.g. WhatsApp Web!).
    if !nodes.iter().any(|n| n.has_focus) {
        if let Ok(focused) = unsafe { automation.GetFocusedElementBuildCache(cache_req) } {
            if let Some((fnode, frect)) = extract_node(&focused, idx, &win_info.rect) {
                let already = nodes
                    .iter()
                    .any(|n| n.role == fnode.role && n.rect == fnode.rect && n.name == fnode.name);
                if !already {
                    bind_element(element_cache, fnode.id.clone(), focused, frect);
                    nodes.push(fnode);
                    idx += 1;
                }
            }
        }
    }
    let missing_composer =
        !nodes.iter().any(|n| matches!(n.role.as_str(), "edit" | "combo"));
    // Negative cache: a rescue scan that added nothing for this exact
    // window+title is not repeated for 2s (navigation changes the title and
    // therefore the key, so a real page change retries immediately).
    let rescue_suppressed = composer_rescue_miss.is_suppressed(
        hwnd.0 as isize,
        &win_info.title,
        Instant::now(),
    );
    let nodes_before_rescue = nodes.len();
    if !rescue_suppressed
        && (hit_scan_cap || (missing_composer && is_browser_process(&win_info.process_name)))
    {
        if let Ok(cond) = build_roles_condition(automation, &["edit", "combo"]) {
            if let Ok(editors) = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &cond, cache_req) } {
                let elen = unsafe { editors.Length().unwrap_or(0) }.min(32);
                for i in 0..elen {
                    let Ok(elem) = (unsafe { editors.GetElement(i) }) else {
                        continue;
                    };
                    if let Some((node, rect)) = extract_node(&elem, idx, &win_info.rect) {
                        let dup = nodes.iter().any(|n| {
                            n.role == node.role && n.rect == node.rect && n.name == node.name
                        });
                        if !dup {
                            bind_element(element_cache, node.id.clone(), elem, rect);
                            nodes.push(node);
                            idx += 1;
                        }
                    }
                }
            }
        }
    }

    if !rescue_suppressed
        && (hit_scan_cap || (missing_composer && is_browser_process(&win_info.process_name)))
    {
        if nodes.len() == nodes_before_rescue {
            composer_rescue_miss.record_miss(hwnd.0 as isize, &win_info.title, Instant::now());
        } else {
            composer_rescue_miss.clear(hwnd.0 as isize, &win_info.title);
        }
    }

    // Guarantee visible document links & Download buttons on heavy web portals survive the 2400-element scan cap!
    if hit_scan_cap && is_browser_process(&win_info.process_name) {
        if let Ok(cond) = build_roles_condition(automation, &["link", "btn"]) {
            if let Ok(cands) = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &cond, cache_req) } {
                let clen = unsafe { cands.Length().unwrap_or(0) }.min(400);
                let mut rescued = 0usize;
                for i in 0..clen {
                    if rescued >= 20 {
                        break;
                    }
                    let Ok(elem) = (unsafe { cands.GetElement(i) }) else {
                        continue;
                    };
                    if let Some((node, rect)) = extract_node(&elem, idx, &win_info.rect) {
                        if !is_document_or_download_node(&node) {
                            continue;
                        }
                        let dup = nodes.iter().any(|n| {
                            n.role == node.role && n.rect == node.rect && n.name == node.name
                        });
                        if !dup {
                            bind_element(element_cache, node.id.clone(), elem, rect);
                            nodes.push(node);
                            idx += 1;
                            rescued += 1;
                        }
                    }
                }
            }
        }
    }

    let browser_tabs = if is_browser_process(&win_info.process_name) {
        match tabs_cache.get(hwnd.0 as isize, &win_info.title, Instant::now()) {
            Some(tabs) => tabs,
            None => {
                let tabs: Vec<BrowserTab> = collect_browser_tab_elements_from_root(
                    automation,
                    cache_req,
                    &root,
                    hwnd.0 as isize,
                    &win_info.process_name,
                )
                .map(|items| items.into_iter().map(|(tab, _, _)| tab).collect())
                .unwrap_or_default();
                tabs_cache.insert(
                    hwnd.0 as isize,
                    win_info.title.clone(),
                    tabs.clone(),
                    Instant::now(),
                );
                tabs
            }
        }
    } else {
        Vec::new()
    };

    let interactive_count = nodes.iter().filter(|n| n.is_interactive()).count();
    Ok(UiSnapshot {
        window: win_info,
        open_windows,
        browser_tabs,
        nodes,
        captured_ms: start.elapsed().as_millis() as u64,
        is_sparse: interactive_count < 3,
        ..Default::default()
    })
}

fn extract_node(elem: &IUIAutomationElement, idx: usize, win_rect: &Rect) -> Option<(UiNode, Rect)> {
    unsafe {
        let is_offscreen = elem.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
        if is_offscreen {
            return None;
        }

        let rect_raw = elem.CachedBoundingRectangle().ok()?;
        let rect = Rect {
            left: rect_raw.left,
            top: rect_raw.top,
            right: rect_raw.right,
            bottom: rect_raw.bottom,
        };
        if rect.is_empty() || rect.width() < 2 || rect.height() < 2 {
            return None;
        }
        // Clip strictly to the visible window viewport (kills scrolled off-screen React DOM nodes!)
        if !rect_intersects_viewport(&rect, win_rect) {
            return None;
        }

        let ctrl_type = elem.CachedControlType().ok()?;
        let role = control_type_to_short_role(ctrl_type.0);
        let name = elem
            .CachedName()
            .map(|b| b.to_string())
            .unwrap_or_default()
            .trim()
            .to_string();
        let automation_id = elem
            .CachedAutomationId()
            .map(|b| b.to_string())
            .unwrap_or_default()
            .trim()
            .to_string();
        let is_enabled = elem.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        let has_focus = elem
            .CachedHasKeyboardFocus()
            .map(|b| b.as_bool())
            .unwrap_or(false);

        let mut actions = Vec::new();
        if get_cached_bool(elem, UIA_IsInvokePatternAvailablePropertyId) {
            actions.push(UiAction::Invoke);
        }
        if get_cached_bool(elem, UIA_IsValuePatternAvailablePropertyId) {
            actions.push(UiAction::Value);
        }
        if get_cached_bool(elem, UIA_IsTogglePatternAvailablePropertyId) {
            actions.push(UiAction::Toggle);
        }
        if get_cached_bool(elem, UIA_IsSelectionItemPatternAvailablePropertyId) {
            actions.push(UiAction::Select);
        }
        if get_cached_bool(elem, UIA_IsExpandCollapsePatternAvailablePropertyId) {
            actions.push(UiAction::Expand);
        }
        if get_cached_bool(elem, UIA_IsScrollPatternAvailablePropertyId) && matches!(role, "list" | "tree" | "doc" | "pane") {
            actions.push(UiAction::Scroll);
        }

        let is_protected = get_cached_bool(elem, UIA_IsPasswordPropertyId)
            || (role == "edit"
                && (name.to_ascii_lowercase().contains("password")
                    || automation_id.to_ascii_lowercase().contains("password")));
        let help = get_cached_string(elem, UIA_HelpTextPropertyId).filter(|s| !s.is_empty());
        let is_nested_modal_window = ctrl_type == UIA_WindowControlTypeId
            && !name.is_empty()
            && rect.height() > 64
            && !win_rect.is_empty()
            && (rect.width() < win_rect.width().saturating_sub(48)
                || rect.height() < win_rect.height().saturating_sub(80));
        let layer = if ctrl_type == UIA_MenuControlTypeId || ctrl_type == UIA_MenuItemControlTypeId {
            Some(UiLayer::Menu)
        } else if is_nested_modal_window {
            Some(UiLayer::Dialog)
        } else {
            None
        };
        let value = if is_protected {
            None
        } else {
            get_cached_string(elem, UIA_ValueValuePropertyId).filter(|s| !s.is_empty())
        };

        let mut states = Vec::new();
        if !is_enabled {
            states.push("disabled");
        }
        if actions.contains(&UiAction::Toggle) {
            if let Some(t) = get_cached_i32(elem, UIA_ToggleToggleStatePropertyId) {
                states.push(if t == ToggleState_On.0 { "checked" } else { "unchecked" });
            }
        }
        if actions.contains(&UiAction::Select)
            && get_cached_bool(elem, UIA_SelectionItemIsSelectedPropertyId)
        {
            states.push("selected");
        }
        if actions.contains(&UiAction::Expand) {
            if let Some(e) = get_cached_i32(elem, UIA_ExpandCollapseExpandCollapseStatePropertyId) {
                if e == ExpandCollapseState_Expanded.0 {
                    states.push("expanded");
                } else if e == ExpandCollapseState_Collapsed.0 {
                    states.push("collapsed");
                }
            }
        }
        let state = if states.is_empty() {
            None
        } else {
            Some(states.join(","))
        };

        let node = UiNode {
            id: format!("e{}", idx),
            role: role.to_string(),
            name,
            automation_id,
            value,
            state,
            rect,
            actions,
            has_focus,
            is_enabled,
            layer,
            help,
            is_protected,
            runtime_id: Vec::new(),
            ..Default::default()
        };
        is_worth_showing(&node).then_some((node, rect))
    }
}

fn exec_verify_target(
    cache: &HashMap<String, (IUIAutomationElement, Rect)>,
    id: &str,
    expected_role: &str,
    expected_name: &str,
    expected_rect: Rect,
) -> Result<TargetVerification> {
    let Some((elem, _)) = cache.get(id) else {
        return Ok(TargetVerification::NotCached);
    };
    unsafe {
        let Ok(ct) = elem.CurrentControlType() else {
            return Ok(TargetVerification::StaleTarget {
                reason: format!("element '{}' is no longer alive in UIA", id),
            });
        };
        let live_role = control_type_to_short_role(ct.0);
        let live_name = elem
            .CurrentName()
            .map(|b| b.to_string())
            .unwrap_or_default()
            .trim()
            .to_string();
        let live_enabled = elem.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        let live_offscreen = elem.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
        let live_rect = elem
            .CurrentBoundingRectangle()
            .map(|r| Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            })
            .unwrap_or_default();
        let is_protected = elem
            .GetCurrentPropertyValue(UIA_IsPasswordPropertyId)
            .ok()
            .and_then(|v| bool::try_from(&v).ok())
            .unwrap_or(false)
            || (live_role == "edit" && live_name.to_ascii_lowercase().contains("password"));

        Ok(verify_live_target(
            expected_role,
            expected_name,
            expected_rect,
            live_role,
            &live_name,
            live_rect,
            live_enabled,
            live_offscreen,
            is_protected,
        ))
    }
}

fn get_cached_bool(elem: &IUIAutomationElement, prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID) -> bool {
    unsafe {
        elem.GetCachedPropertyValue(prop)
            .ok()
            .and_then(|v| bool::try_from(&v).ok())
            .unwrap_or(false)
    }
}

fn get_cached_i32(elem: &IUIAutomationElement, prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID) -> Option<i32> {
    unsafe {
        elem.GetCachedPropertyValue(prop)
            .ok()
            .and_then(|v| i32::try_from(&v).ok())
    }
}

fn get_cached_string(elem: &IUIAutomationElement, prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID) -> Option<String> {
    unsafe {
        elem.GetCachedPropertyValue(prop)
            .ok()
            .and_then(|v| BSTR::try_from(&v).ok())
            .map(|b| b.to_string().trim().to_string())
    }
}

fn control_type_to_short_role(ct: i32) -> &'static str {
    if ct == UIA_ButtonControlTypeId.0 || ct == UIA_SplitButtonControlTypeId.0 {
        "btn"
    } else if ct == UIA_EditControlTypeId.0 {
        "edit"
    } else if ct == UIA_HyperlinkControlTypeId.0 {
        "link"
    } else if ct == UIA_CheckBoxControlTypeId.0 {
        "chk"
    } else if ct == UIA_RadioButtonControlTypeId.0 {
        "rad"
    } else if ct == UIA_TabControlTypeId.0 || ct == UIA_TabItemControlTypeId.0 {
        "tab"
    } else if ct == UIA_MenuControlTypeId.0
        || ct == UIA_MenuBarControlTypeId.0
        || ct == UIA_MenuItemControlTypeId.0
    {
        "menu"
    } else if ct == UIA_ComboBoxControlTypeId.0 {
        "combo"
    } else if ct == UIA_ListControlTypeId.0 {
        "list"
    } else if ct == UIA_ListItemControlTypeId.0 || ct == UIA_DataItemControlTypeId.0 {
        "item"
    } else if ct == UIA_TreeControlTypeId.0 {
        "tree"
    } else if ct == UIA_TreeItemControlTypeId.0 {
        "item"
    } else if ct == UIA_TextControlTypeId.0 {
        "text"
    } else if ct == UIA_ImageControlTypeId.0 {
        "img"
    } else if ct == UIA_DocumentControlTypeId.0 {
        "doc"
    } else if ct == UIA_SliderControlTypeId.0 {
        "slider"
    } else if ct == UIA_WindowControlTypeId.0 {
        "win"
    } else if ct == UIA_PaneControlTypeId.0 {
        "pane"
    } else if ct == UIA_GroupControlTypeId.0 {
        "group"
    } else if ct == UIA_ToolBarControlTypeId.0 {
        "toolbar"
    } else {
        "custom"
    }
}

fn exec_invoke(
    cache: &HashMap<String, (IUIAutomationElement, Rect)>,
    id: &str,
) -> Result<UiaActionResult> {
    let (elem, rect) = cache
        .get(id)
        .ok_or_else(|| anyhow!("element '{}' not in latest UIA snapshot", id))?;
    // Every activating pattern is bounded: an unbounded fallback on the
    // worker hangs it behind a modal until the executor's reply timeout,
    // which then double-acts with a hardware click. An Unknown from any
    // pattern stops the chain — no second activation is ever attempted.
    // Non-idempotent fallbacks (Toggle, LegacyIAccessible) run only
    // when every prior pattern was *absent*: a dispatched pattern that
    // errored may already have fired, and DoDefaultAction after it
    // double-acts (toggle flips back, submit twice). SelectionItem
    // Select is idempotent and stays allowed after a refused Invoke.
    let mut invoke_attempt = PatternAttempt::Absent;
    let mut select_attempt = PatternAttempt::Absent;
    let mut toggle_attempt = PatternAttempt::Absent;
    unsafe {
        if let Ok(unk) = elem.GetCurrentPattern(UIA_InvokePatternId) {
            if let Ok(pat) = unk.cast::<IUIAutomationInvokePattern>() {
                invoke_attempt = PatternAttempt::Refused;
                let wrapped = SendPattern(pat);
                match bounded_call("invoke", id, move || {
                    let w = wrapped;
                    w.0.Invoke()
                }) {
                    Bounded::Done(()) => {
                        return Ok(UiaActionResult::invoked(
                            format!("Invoked {} via UIA InvokePattern", id),
                            Some(rect.center()),
                        ));
                    }
                    Bounded::Unknown(message) => {
                        return Ok(UiaActionResult::unknown(message, Some(rect.center())));
                    }
                    Bounded::Refused(_) => {}
                }
            }
        }
        if let Ok(unk) = elem.GetCurrentPattern(UIA_SelectionItemPatternId) {
            if let Ok(pat) = unk.cast::<IUIAutomationSelectionItemPattern>() {
                select_attempt = PatternAttempt::Refused;
                let wrapped = SendPattern(pat);
                match bounded_call("select", id, move || {
                    let w = wrapped;
                    w.0.Select()
                }) {
                    Bounded::Done(()) => {
                        return Ok(UiaActionResult::invoked(
                            format!("Selected {} via UIA SelectionItemPattern", id),
                            Some(rect.center()),
                        ));
                    }
                    Bounded::Unknown(message) => {
                        return Ok(UiaActionResult::unknown(message, Some(rect.center())));
                    }
                    Bounded::Refused(_) => {}
                }
            }
        }
        if non_idempotent_fallback_may_run(&[invoke_attempt, select_attempt]) {
            if let Ok(unk) = elem.GetCurrentPattern(UIA_TogglePatternId) {
                if let Ok(pat) = unk.cast::<IUIAutomationTogglePattern>() {
                    toggle_attempt = PatternAttempt::Refused;
                    let wrapped = SendPattern(pat);
                    match bounded_call("toggle", id, move || {
                        let w = wrapped;
                        w.0.Toggle()
                    }) {
                        Bounded::Done(()) => {
                            return Ok(UiaActionResult::invoked(
                                format!("Toggled {} via UIA TogglePattern", id),
                                Some(rect.center()),
                            ));
                        }
                        Bounded::Unknown(message) => {
                            return Ok(UiaActionResult::unknown(message, Some(rect.center())));
                        }
                        Bounded::Refused(_) => {}
                    }
                }
            }
        }
        if non_idempotent_fallback_may_run(&[invoke_attempt, select_attempt, toggle_attempt]) {
            if let Ok(unk) = elem.GetCurrentPattern(UIA_LegacyIAccessiblePatternId) {
                if let Ok(pat) = unk.cast::<IUIAutomationLegacyIAccessiblePattern>() {
                    let wrapped = SendPattern(pat);
                    match bounded_call("legacy", id, move || {
                        let w = wrapped;
                        w.0.DoDefaultAction()
                    }) {
                        Bounded::Done(()) => {
                            return Ok(UiaActionResult::invoked(
                                format!(
                                    "Activated {} via LegacyIAccessible.DoDefaultAction",
                                    id
                                ),
                                Some(rect.center()),
                            ));
                        }
                        Bounded::Unknown(message) => {
                            return Ok(UiaActionResult::unknown(
                                message,
                                Some(rect.center()),
                            ));
                        }
                        Bounded::Refused(_) => {}
                    }
                }
            }
        }
    }
    Ok(UiaActionResult::not_invoked(
        format!("Element {} has no direct invoke pattern; use coordinate click", id),
        Some(rect.center()),
    ))
}

fn exec_set_value(
    cache: &HashMap<String, (IUIAutomationElement, Rect)>,
    id: &str,
    value: &str,
) -> Result<UiaActionResult> {
    let (elem, rect) = cache
        .get(id)
        .ok_or_else(|| anyhow!("element '{}' not in latest UIA snapshot", id))?;
    // Bounded and read back: SetValue returning S_OK is not proof the
    // field took the text (Chromium stubs do exactly that), and an
    // unbounded call can hang the worker behind a modal. Only a
    // verified value counts as success; anything else falls back to
    // real typing instead of silently leaving the box blank.
    let wrapped = SendPattern(elem.clone());
    let value = value.to_string();
    let outcome = bounded_call("set_value", id, move || {
        let w = wrapped;
        unsafe {
            let _ = w.0.SetFocus();
            let unk = w.0.GetCurrentPattern(UIA_ValuePatternId)?;
            let pat = unk.cast::<IUIAutomationValuePattern>()?;
            pat.SetValue(&BSTR::from(value.as_str()))?;
            let read_back = pat.CurrentValue().map(|b| b.to_string()).unwrap_or_default();
            Ok(read_back == value || read_back.trim() == value.trim())
        }
    });
    Ok(match outcome {
        Bounded::Done(true) => UiaActionResult::invoked(
            format!("Set value on {} via UIA ValuePattern (verified)", id),
            Some(rect.center()),
        ),
        Bounded::Done(false) | Bounded::Refused(_) => UiaActionResult::not_invoked(
            format!("Focused {} (ValuePattern unavailable or unverified; use keyboard typing)", id),
            Some(rect.center()),
        ),
        Bounded::Unknown(message) => UiaActionResult::unknown(message, Some(rect.center())),
    })
}

/// Outcome of one bounded activating-pattern call.
enum Bounded<T> {
    /// Pattern returned success (with its verified result, if any).
    Done(T),
    /// Pattern definitively refused/errored, or the call could not even
    /// be dispatched: a hardware fallback is safe.
    Refused(String),
    /// Call timed out or its thread died: it may already have fired (or
    /// opened a modal). Never fall back to a second activation.
    Unknown(String),
}

/// Run an activating UIA pattern call on a side thread with a 450ms
/// modal bound. Unbounded pattern calls hang the worker until the
/// executor's reply timeout, which surfaced as a plain error and a
/// double-acting hardware-click fallback.
fn bounded_call<T, F>(op: &str, id: &str, call: F) -> Bounded<T>
where
    T: Send + 'static,
    F: FnOnce() -> windows::core::Result<T> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    match std::thread::Builder::new()
        .name(format!("buadive-uia-{op}"))
        .spawn(move || {
            let _ = tx.send(call());
        }) {
        Ok(_) => match rx.recv_timeout(Duration::from_millis(450)) {
            Ok(Ok(value)) => Bounded::Done(value),
            Ok(Err(e)) => Bounded::Refused(format!("{op} pattern refused for {id}: {e}")),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Bounded::Unknown(format!("UIA {op} pattern timed out for {id}"))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Bounded::Unknown(format!("UIA {op} pattern thread died for {id}"))
            }
        },
        // Never dispatched, so definitively not fired.
        Err(e) => Bounded::Refused(format!("could not spawn UIA {op} thread for {id}: {e}")),
    }
}

/// COM pattern interfaces are apartment-bound pointers; the bounded call
/// above moves one to a side thread exactly like the invoke path does.
struct SendPattern<T>(T);
unsafe impl<T> Send for SendPattern<T> {}

fn bounded_pattern_result(
    outcome: Bounded<()>,
    done_message: String,
    unavailable_message: String,
    center: (i32, i32),
) -> UiaActionResult {
    match outcome {
        Bounded::Done(()) => UiaActionResult::invoked(done_message, Some(center)),
        Bounded::Refused(reason) => UiaActionResult::not_invoked(
            format!("{unavailable_message} ({reason})"),
            Some(center),
        ),
        Bounded::Unknown(message) => UiaActionResult::unknown(message, Some(center)),
    }
}

fn exec_toggle(
    cache: &HashMap<String, (IUIAutomationElement, Rect)>,
    id: &str,
) -> Result<UiaActionResult> {
    let (elem, rect) = cache
        .get(id)
        .ok_or_else(|| anyhow!("element '{}' not in latest UIA snapshot", id))?;
    unsafe {
        if let Ok(unk) = elem.GetCurrentPattern(UIA_TogglePatternId) {
            if let Ok(pat) = unk.cast::<IUIAutomationTogglePattern>() {
                let wrapped = SendPattern(pat);
                let outcome = bounded_call("toggle", id, move || {
                    let w = wrapped;
                    w.0.Toggle()
                });
                return Ok(bounded_pattern_result(
                    outcome,
                    format!("Toggled {}", id),
                    format!("TogglePattern unavailable on {}", id),
                    rect.center(),
                ));
            }
        }
    }
    Ok(UiaActionResult::not_invoked(format!("TogglePattern unavailable on {}", id), Some(rect.center())))
}

fn exec_select(
    cache: &HashMap<String, (IUIAutomationElement, Rect)>,
    id: &str,
) -> Result<UiaActionResult> {
    let (elem, rect) = cache
        .get(id)
        .ok_or_else(|| anyhow!("element '{}' not in latest UIA snapshot", id))?;
    unsafe {
        if let Ok(unk) = elem.GetCurrentPattern(UIA_SelectionItemPatternId) {
            if let Ok(pat) = unk.cast::<IUIAutomationSelectionItemPattern>() {
                let wrapped = SendPattern(pat);
                // Verified: Select() S_OK without the item becoming
                // selected is a stub, not a selection.
                let outcome = bounded_call("select", id, move || {
                    let w = wrapped;
                    w.0.Select()?;
                    Ok(w.0.CurrentIsSelected().map(|b| b.as_bool()).unwrap_or(true))
                });
                return Ok(match outcome {
                    Bounded::Done(true) => {
                        UiaActionResult::invoked(format!("Selected {}", id), Some(rect.center()))
                    }
                    Bounded::Done(false) | Bounded::Refused(_) => UiaActionResult::not_invoked(
                        format!("SelectionItemPattern did not select {}", id),
                        Some(rect.center()),
                    ),
                    Bounded::Unknown(message) => {
                        UiaActionResult::unknown(message, Some(rect.center()))
                    }
                });
            }
        }
    }
    Ok(UiaActionResult::not_invoked(format!("SelectionItemPattern unavailable on {}", id), Some(rect.center())))
}

fn exec_expand(
    cache: &HashMap<String, (IUIAutomationElement, Rect)>,
    id: &str,
    expand: bool,
) -> Result<UiaActionResult> {
    let (elem, rect) = cache
        .get(id)
        .ok_or_else(|| anyhow!("element '{}' not in latest UIA snapshot", id))?;
    unsafe {
        if let Ok(unk) = elem.GetCurrentPattern(UIA_ExpandCollapsePatternId) {
            if let Ok(pat) = unk.cast::<IUIAutomationExpandCollapsePattern>() {
                let wrapped = SendPattern(pat);
                let outcome = bounded_call("expand", id, move || {
                    let w = wrapped;
                    if expand { w.0.Expand() } else { w.0.Collapse() }
                });
                return Ok(bounded_pattern_result(
                    outcome,
                    format!("{} {}", if expand { "Expanded" } else { "Collapsed" }, id),
                    format!("ExpandCollapsePattern unavailable on {}", id),
                    rect.center(),
                ));
            }
        }
    }
    Ok(UiaActionResult::not_invoked(format!("ExpandCollapsePattern unavailable on {}", id), Some(rect.center())))
}

fn exec_focus(
    cache: &HashMap<String, (IUIAutomationElement, Rect)>,
    id: &str,
) -> Result<UiaActionResult> {
    let (elem, rect) = cache
        .get(id)
        .ok_or_else(|| anyhow!("element '{}' not in latest UIA snapshot", id))?;
    // Bounded and verified: SetFocus S_OK while keyboard focus stays
    // elsewhere sends the following typing into the wrong field.
    let wrapped = SendPattern(elem.clone());
    let outcome = bounded_call("focus", id, move || {
        let w = wrapped;
        unsafe {
            w.0.SetFocus()?;
            Ok(w.0.CurrentHasKeyboardFocus().map(|b| b.as_bool()).unwrap_or(false))
        }
    });
    Ok(match outcome {
        Bounded::Done(true) => {
            UiaActionResult::invoked(format!("Focused {}", id), Some(rect.center()))
        }
        Bounded::Done(false) | Bounded::Refused(_) => UiaActionResult::not_invoked(
            format!("Could not focus {} (keyboard focus did not move)", id),
            Some(rect.center()),
        ),
        Bounded::Unknown(message) => UiaActionResult::unknown(message, Some(rect.center())),
    })
}

fn exec_scroll(
    cache: &HashMap<String, (IUIAutomationElement, Rect)>,
    id: &str,
    direction: &str,
) -> Result<UiaActionResult> {
    let (elem, rect) = cache
        .get(id)
        .ok_or_else(|| anyhow!("element '{}' not in latest UIA snapshot", id))?;
    // An unrecognised direction must never silently scroll down.
    let (h, v, vertical) = match direction.trim().to_ascii_lowercase().as_str() {
        "up" => (ScrollAmount_NoAmount, ScrollAmount_LargeDecrement, true),
        "down" => (ScrollAmount_NoAmount, ScrollAmount_LargeIncrement, true),
        "left" => (ScrollAmount_LargeDecrement, ScrollAmount_NoAmount, false),
        "right" => (ScrollAmount_LargeIncrement, ScrollAmount_NoAmount, false),
        other => {
            return Ok(UiaActionResult::not_invoked(
                format!("Invalid scroll direction '{other}'"),
                Some(rect.center()),
            ));
        }
    };
    unsafe {
        if let Ok(unk) = elem.GetCurrentPattern(UIA_ScrollPatternId) {
            if let Ok(pat) = unk.cast::<IUIAutomationScrollPattern>() {
                let wrapped = SendPattern(pat);
                // Verified movement: Scroll() at the limit returns S_OK
                // without moving, which used to read as a successful
                // scroll and stop the wheel fallback from ever firing.
                let outcome = bounded_call("scroll", id, move || {
                    let w = wrapped;
                    let percent = |p: &IUIAutomationScrollPattern| {
                        if vertical {
                            p.CurrentVerticalScrollPercent()
                        } else {
                            p.CurrentHorizontalScrollPercent()
                        }
                        .unwrap_or(-1.0)
                    };
                    let before = percent(&w.0);
                    if before < 0.0 {
                        return Ok(false);
                    }
                    w.0.Scroll(h, v)?;
                    let after = percent(&w.0);
                    Ok(after >= 0.0 && (after - before).abs() > 0.01)
                });
                return Ok(match outcome {
                    Bounded::Done(true) => UiaActionResult::invoked(
                        format!("Scrolled {} {}", id, direction),
                        Some(rect.center()),
                    ),
                    Bounded::Done(false) | Bounded::Refused(_) => UiaActionResult::not_invoked(
                        format!("ScrollPattern did not move {} (at limit or not scrollable)", id),
                        Some(rect.center()),
                    ),
                    Bounded::Unknown(message) => {
                        UiaActionResult::unknown(message, Some(rect.center()))
                    }
                });
            }
        }
    }
    Ok(UiaActionResult::not_invoked(format!("ScrollPattern unavailable on {}", id), Some(rect.center())))
}

pub fn window_info_from_hwnd(hwnd: HWND, is_foreground: bool) -> WindowInfo {
    if hwnd.0.is_null() {
        return WindowInfo::default();
    }
    unsafe {
        // Non-blocking SMTO_ABORTIFHUNG WM_GETTEXT so a busy/hung window can NEVER hang BUADive!
        let mut title_buf = [0u16; 256];
        let mut copied: usize = 0;
        let ok = SendMessageTimeoutW(
            hwnd,
            WM_GETTEXT,
            WPARAM(title_buf.len()),
            LPARAM(title_buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG,
            30,
            Some(&mut copied),
        );
        let title = if ok.0 != 0 && copied > 0 {
            let n = copied.min(title_buf.len() - 1);
            String::from_utf16_lossy(&title_buf[..n])
        } else {
            String::new()
        };

        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(hwnd, &mut class_buf) as usize;
        let class_name = String::from_utf16_lossy(&class_buf[..class_len]);

        let mut rect_raw = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rect_raw);
        let rect = Rect {
            left: rect_raw.left,
            top: rect_raw.top,
            right: rect_raw.right,
            bottom: rect_raw.bottom,
        };

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process_name = process_name_from_pid(pid);

        WindowInfo {
            hwnd: hwnd.0 as isize,
            title,
            process_name,
            class_name,
            rect,
            is_minimized: IsIconic(hwnd).as_bool(),
            is_maximized: IsZoomed(hwnd).as_bool(),
            is_foreground,
        }
    }
}

fn process_name_from_pid(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    static CACHE: Mutex<Option<ProcessNameCache>> = Mutex::new(None);
    if let Ok(mut slot) = CACHE.lock() {
        let cache = slot.get_or_insert_with(|| ProcessNameCache::new(Duration::from_secs(30)));
        if let Some(name) = cache.get(pid, Instant::now()) {
            return name;
        }
    }
    let name = process_name_from_pid_uncached(pid);
    if let Ok(mut slot) = CACHE.lock() {
        if let Some(cache) = slot.as_mut() {
            cache.insert(pid, name.clone(), Instant::now());
        }
    }
    name
}

fn process_name_from_pid_uncached(pid: u32) -> String {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 512];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        if !ok || size == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        std::path::Path::new(&full)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("")
            .to_string()
    }
}

fn collect_browser_tab_elements(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    hwnd: HWND,
    process_name: &str,
) -> Result<Vec<(BrowserTab, bool, IUIAutomationElement)>> {
    if hwnd.0.is_null() {
        return Ok(Vec::new());
    }
    let root = unsafe {
        automation
            .ElementFromHandleBuildCache(hwnd, cache_req)
            .or_else(|_| automation.ElementFromHandle(hwnd))
            .context("ElementFromHandle failed for browser tab scan")?
    };
    collect_browser_tab_elements_from_root(
        automation,
        cache_req,
        &root,
        hwnd.0 as isize,
        process_name,
    )
}

/// Fast shallow child walk (max depth 6, skipping web `Document` / `ArcWebContents` subtrees)
/// that reads open browser tabs from Dia/Arc (`TabListScrollViewer` -> `ListItem`) and
/// Chrome/Edge/Brave/Firefox (`TabItem`) even while the browser window is minimized or in the background.
fn collect_browser_tab_elements_from_root(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    root: &IUIAutomationElement,
    hwnd: isize,
    process_name: &str,
) -> Result<Vec<(BrowserTab, bool, IUIAutomationElement)>> {
    let true_cond = unsafe { automation.CreateTrueCondition()? };
    let mut out: Vec<(BrowserTab, bool, IUIAutomationElement)> = Vec::new();
    let mut visited = 0usize;

    fn walk(
        elem: &IUIAutomationElement,
        true_cond: &windows::Win32::UI::Accessibility::IUIAutomationCondition,
        cache_req: &IUIAutomationCacheRequest,
        hwnd: isize,
        process_name: &str,
        depth: usize,
        visited: &mut usize,
        out: &mut Vec<(BrowserTab, bool, IUIAutomationElement)>,
    ) {
        if depth > 6 || *visited > 96 || out.len() >= 48 {
            return;
        }
        *visited += 1;

        let Ok(children) = (unsafe { elem.FindAllBuildCache(TreeScope_Children, true_cond, cache_req) }) else {
            return;
        };
        let len = unsafe { children.Length().unwrap_or(0) }.min(80);
        for i in 0..len {
            let Ok(child) = (unsafe { children.GetElement(i) }) else {
                continue;
            };
            let ct = unsafe { child.CachedControlType().map(|c| c.0).unwrap_or(0) };
            if ct == UIA_DocumentControlTypeId.0
                || ct == UIA_MenuBarControlTypeId.0
                || ct == UIA_TextControlTypeId.0
                || ct == UIA_ImageControlTypeId.0
                || ct == UIA_EditControlTypeId.0
                || ct == UIA_HyperlinkControlTypeId.0
            {
                continue;
            }
            let name = unsafe { child.CachedName().map(|b| b.to_string()).unwrap_or_default() };
            let trimmed_name = name.trim();
            if trimmed_name == "ArcWebContents" {
                continue;
            }
            let aid = unsafe {
                child
                    .CachedAutomationId()
                    .map(|b| b.to_string())
                    .unwrap_or_default()
            };

            // Dia / Arc sidebar tab container: direct ListItem children are the browser's open tabs!
            if aid == "TabListScrollViewer" {
                if let Ok(tab_children) =
                    unsafe { child.FindAllBuildCache(TreeScope_Children, true_cond, cache_req) }
                {
                    let tlen = unsafe { tab_children.Length().unwrap_or(0) }.min(48);
                    for j in 0..tlen {
                        let Ok(item) = (unsafe { tab_children.GetElement(j) }) else {
                            continue;
                        };
                        let ict = unsafe { item.CachedControlType().map(|c| c.0).unwrap_or(0) };
                        if ict != UIA_ListItemControlTypeId.0 {
                            continue;
                        }
                        let tname = unsafe {
                            item.CachedName()
                                .map(|b| b.to_string())
                                .unwrap_or_default()
                                .trim()
                                .to_string()
                        };
                        if tname.is_empty() || tname.eq_ignore_ascii_case("New Tab") {
                            continue;
                        }
                        let is_selected =
                            get_cached_bool(&item, UIA_SelectionItemIsSelectedPropertyId);
                        let has_finite_rect = unsafe {
                            item.CachedBoundingRectangle()
                                .map(|r| r.right > r.left && r.bottom > r.top)
                                .unwrap_or(false)
                        };
                        out.push((
                            BrowserTab {
                                title: tname,
                                is_selected,
                                hwnd,
                                process_name: process_name.to_string(),
                            },
                            has_finite_rect,
                            item,
                        ));
                    }
                }
                continue;
            }

            // Chrome / Edge / Brave / Firefox / Opera / Vivaldi TabItem controls
            if ct == UIA_TabItemControlTypeId.0 {
                if !trimmed_name.is_empty() && !trimmed_name.eq_ignore_ascii_case("New Tab") {
                    let is_selected =
                        get_cached_bool(&child, UIA_SelectionItemIsSelectedPropertyId);
                    let has_finite_rect = unsafe {
                        child
                            .CachedBoundingRectangle()
                            .map(|r| r.right > r.left && r.bottom > r.top)
                            .unwrap_or(false)
                    };
                    out.push((
                        BrowserTab {
                            title: trimmed_name.to_string(),
                            is_selected,
                            hwnd,
                            process_name: process_name.to_string(),
                        },
                        has_finite_rect,
                        child,
                    ));
                }
                continue;
            }

            if ct == UIA_ButtonControlTypeId.0 || ct == UIA_SplitButtonControlTypeId.0 {
                continue;
            }

            walk(
                &child,
                true_cond,
                cache_req,
                hwnd,
                process_name,
                depth + 1,
                visited,
                out,
            );
        }
    }

    walk(
        root,
        &true_cond,
        cache_req,
        hwnd,
        process_name,
        0,
        &mut visited,
        &mut out,
    );

    // Prefer tabs from the currently active space/strip (finite rect) before background spaces
    out.sort_by_key(|(_, has_rect, _)| !*has_rect);
    Ok(out)
}

fn activate_browser_tab_for_hwnd(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    hwnd: HWND,
    process_name: &str,
    queries: &[String],
) -> Result<Option<BrowserTab>> {
    let tabs = collect_browser_tab_elements(automation, cache_req, hwnd, process_name)?;
    let mut best_match: Option<(usize, bool, BrowserTab, IUIAutomationElement)> = None;
    let mut tied_title: Option<String> = None;
    for (tab, has_rect, elem) in tabs {
        let score = score_browser_tab_match(&tab.title, queries);
        if score == 0 {
            continue;
        }
        match &best_match {
            None => best_match = Some((score, has_rect, tab, elem)),
            Some((best_score, best_rect, best_tab, _)) => {
                if score > *best_score || (score == *best_score && has_rect && !*best_rect) {
                    tied_title = None;
                    best_match = Some((score, has_rect, tab, elem));
                } else if score == *best_score && has_rect == *best_rect {
                    // Two indistinguishable tabs (same title, same
                    // strip): activating either is a guess.
                    tied_title = Some(best_tab.title.clone());
                }
            }
        }
    }
    if let Some(title) = tied_title {
        return Err(anyhow!(
            "Ambiguous browser tab '{title}': several tabs match equally; refusing to guess"
        ));
    }

    let Some((_, _, tab, elem)) = best_match else {
        return Ok(None);
    };
    if tab.is_selected {
        return Ok(Some(tab));
    }

    // Bounded and verified like every activating pattern: an unbounded
    // Select/Invoke here hung the worker, and S_OK without the tab
    // becoming selected was reported as a successful switch.
    let wrapped = SendPattern(elem);
    let outcome = bounded_call("activate_tab", &tab.title, move || {
        let w = wrapped;
        unsafe {
            if let Ok(unk) = w.0.GetCurrentPattern(UIA_SelectionItemPatternId) {
                if let Ok(pat) = unk.cast::<IUIAutomationSelectionItemPattern>() {
                    if pat.Select().is_ok()
                        && pat.CurrentIsSelected().map(|b| b.as_bool()).unwrap_or(false)
                    {
                        return Ok(true);
                    }
                }
            }
            if let Ok(unk) = w.0.GetCurrentPattern(UIA_InvokePatternId) {
                if let Ok(pat) = unk.cast::<IUIAutomationInvokePattern>() {
                    if pat.Invoke().is_ok() {
                        return Ok(true);
                    }
                }
            }
            if let Ok(unk) = w.0.GetCurrentPattern(UIA_LegacyIAccessiblePatternId) {
                if let Ok(pat) = unk.cast::<IUIAutomationLegacyIAccessiblePattern>() {
                    if pat.DoDefaultAction().is_ok() {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
    });
    match outcome {
        Bounded::Done(true) => Ok(Some(tab)),
        Bounded::Done(false) | Bounded::Refused(_) => Err(anyhow!(
            "Matched browser tab '{}' but none of SelectionItem/Invoke/LegacyIAccessible succeeded",
            tab.title
        )),
        Bounded::Unknown(message) => Err(anyhow!(
            "UNKNOWN (may have switched; verify the window title before retrying): {message}"
        )),
    }
}

fn role_to_control_type_id(role: &str) -> Option<i32> {
    match role.trim().to_ascii_lowercase().as_str() {
        "btn" | "button" => Some(UIA_ButtonControlTypeId.0),
        "edit" | "input" | "composer" => Some(UIA_EditControlTypeId.0),
        "combo" | "combobox" => Some(UIA_ComboBoxControlTypeId.0),
        "link" | "hyperlink" => Some(UIA_HyperlinkControlTypeId.0),
        "chk" | "checkbox" => Some(UIA_CheckBoxControlTypeId.0),
        "rad" | "radio" => Some(UIA_RadioButtonControlTypeId.0),
        "tab" | "tabitem" => Some(UIA_TabItemControlTypeId.0),
        "menu" | "menuitem" => Some(UIA_MenuItemControlTypeId.0),
        "item" | "listitem" => Some(UIA_ListItemControlTypeId.0),
        "doc" | "document" => Some(UIA_DocumentControlTypeId.0),
        "text" => Some(UIA_TextControlTypeId.0),
        "group" => Some(UIA_GroupControlTypeId.0),
        "slider" => Some(UIA_SliderControlTypeId.0),
        _ => None,
    }
}

fn build_roles_condition(
    automation: &IUIAutomation,
    roles: &[&str],
) -> Result<windows::Win32::UI::Accessibility::IUIAutomationCondition> {
    let ids: Vec<i32> = roles
        .iter()
        .filter_map(|r| role_to_control_type_id(r))
        .collect();
    if ids.is_empty() {
        return Ok(unsafe { automation.CreateTrueCondition()? });
    }
    unsafe {
        let mut cond = automation.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &windows::core::VARIANT::from(ids[0]),
        )?;
        for &ct in &ids[1..] {
            let next = automation.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &windows::core::VARIANT::from(ct),
            )?;
            cond = automation.CreateOrCondition(&cond, &next)?;
        }
        Ok(cond)
    }
}

fn query_focused_element(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    element_cache: &mut HashMap<String, (IUIAutomationElement, Rect)>,
    prefix: &str,
) -> Result<Option<UiNode>> {
    let Ok(elem) = (unsafe { automation.GetFocusedElementBuildCache(cache_req) }) else {
        return Ok(None);
    };
    let fg = unsafe { GetForegroundWindow() };
    let win_rect = window_info_from_hwnd(fg, true).rect;
    let Some((mut node, rect)) = extract_node(&elem, 0, &win_rect) else {
        return Ok(None);
    };
    node.id = format!("{prefix}0");
    bind_element(element_cache, node.id.clone(), elem, rect);
    Ok(Some(node))
}

fn query_controls_targeted(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    hwnd: HWND,
    roles: &[String],
    name_hint: Option<&str>,
    limit: usize,
    element_cache: &mut HashMap<String, (IUIAutomationElement, Rect)>,
    prefix: &str,
) -> Result<Vec<UiNode>> {
    if hwnd.0.is_null() {
        return Ok(Vec::new());
    }
    let win_info = window_info_from_hwnd(hwnd, true);
    if is_zero_uia_gpu_process(&win_info.process_name) {
        return Ok(Vec::new());
    }
    let root = unsafe {
        automation
            .ElementFromHandleBuildCache(hwnd, cache_req)
            .or_else(|_| automation.ElementFromHandle(hwnd))
            .context("ElementFromHandle failed for targeted query")?
    };
    let role_refs: Vec<&str> = roles.iter().map(String::as_str).collect();
    let role_cond = build_roles_condition(automation, &role_refs)?;
    let visible_cond = unsafe {
        automation
            .CreatePropertyCondition(
                UIA_IsOffscreenPropertyId,
                &windows::core::VARIANT::from(false),
            )
            .ok()
    };
    let cond = match visible_cond {
        Some(vc) => unsafe { automation.CreateAndCondition(&role_cond, &vc)? },
        None => role_cond,
    };
    let arr = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &cond, cache_req)? };
    let len = unsafe { arr.Length().unwrap_or(0) }.min(400);
    let hint_low = name_hint
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty());

    let mut out = Vec::new();
    let mut seq = 1usize;
    for i in 0..len {
        let Ok(elem) = (unsafe { arr.GetElement(i) }) else {
            continue;
        };
        let Some((mut node, rect)) = extract_node(&elem, seq, &win_info.rect) else {
            continue;
        };
        if let Some(ref hint) = hint_low {
            let matches_hint = node.name.to_ascii_lowercase().contains(hint)
                || node.automation_id.to_ascii_lowercase().contains(hint)
                || node
                    .value
                    .as_deref()
                    .is_some_and(|v| v.to_ascii_lowercase().contains(hint));
            if !matches_hint && !node.has_focus {
                continue;
            }
        }
        node.id = format!("{prefix}{seq}");
        bind_element(element_cache, node.id.clone(), elem, rect);
        out.push(node);
        seq += 1;
        if out.len() >= limit.max(1) {
            break;
        }
    }
    Ok(out)
}

fn query_region_elements(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    hwnd: HWND,
    region: Rect,
    limit: usize,
    element_cache: &mut HashMap<String, (IUIAutomationElement, Rect)>,
    prefix: &str,
) -> Result<Vec<UiNode>> {
    if hwnd.0.is_null() || region.is_empty() {
        return Ok(Vec::new());
    }
    let win_info = window_info_from_hwnd(hwnd, true);
    if is_zero_uia_gpu_process(&win_info.process_name) {
        return Ok(Vec::new());
    }
    let root = unsafe {
        automation
            .ElementFromHandleBuildCache(hwnd, cache_req)
            .or_else(|_| automation.ElementFromHandle(hwnd))
            .context("ElementFromHandle failed for region query")?
    };
    let cond = unsafe {
        automation
            .CreatePropertyCondition(
                UIA_IsOffscreenPropertyId,
                &windows::core::VARIANT::from(false),
            )
            .or_else(|_| automation.CreateTrueCondition())?
    };
    let arr = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &cond, cache_req)? };
    let len = unsafe { arr.Length().unwrap_or(0) }.min(2400);

    let mut matched: Vec<(i64, UiNode, IUIAutomationElement, Rect)> = Vec::new();
    for i in 0..len {
        let Ok(elem) = (unsafe { arr.GetElement(i) }) else {
            continue;
        };
        let Some((node, rect)) = extract_node(&elem, (i + 1) as usize, &win_info.rect) else {
            continue;
        };
        if !rect.intersects(&region) {
            continue;
        }
        matched.push((rect.area(), node, elem, rect));
    }

    // Smallest area first so the innermost specific control under a Dive Lens circle/point wins!
    matched.sort_by_key(|(area, node, _, _)| (!node.is_interactive(), *area));
    let mut out = Vec::new();
    for (idx, (_, mut node, elem, rect)) in matched.into_iter().take(limit.max(1)).enumerate() {
        node.id = format!("{prefix}{}", idx + 1);
        bind_element(element_cache, node.id.clone(), elem, rect);
        out.push(node);
    }
    Ok(out)
}

fn expand_element_subtree(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    element_id: &str,
    limit: usize,
    element_cache: &mut HashMap<String, (IUIAutomationElement, Rect)>,
    prefix: &str,
) -> Result<Vec<UiNode>> {
    let (root, win_rect) = element_cache
        .get(element_id)
        .cloned()
        .ok_or_else(|| anyhow!("element '{}' not in latest UIA snapshot", element_id))?;
    let cond = unsafe { automation.CreateTrueCondition()? };
    let arr = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &cond, cache_req)? };
    let len = unsafe { arr.Length().unwrap_or(0) }.min(128);
    let mut out = Vec::new();
    let mut seq = 1usize;
    for i in 0..len {
        let Ok(elem) = (unsafe { arr.GetElement(i) }) else {
            continue;
        };
        let Some((mut node, rect)) = extract_node(&elem, seq, &win_rect) else {
            continue;
        };
        node.id = format!("{prefix}{seq}");
        bind_element(element_cache, node.id.clone(), elem, rect);
        out.push(node);
        seq += 1;
        if out.len() >= limit.max(1) {
            break;
        }
    }
    Ok(out)
}

pub fn enumerate_visible_windows() -> Vec<WindowInfo> {
    struct Ctx {
        fg: HWND,
        self_pid: u32,
        list: Vec<WindowInfo>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == ctx.self_pid {
            return BOOL(1);
        }
        if ctx.list.len() >= MAX_OPEN_WINDOWS && hwnd != ctx.fg {
            return BOOL(1);
        }
        let info = window_info_from_hwnd(hwnd, hwnd == ctx.fg);
        if info.title.trim().is_empty() {
            return BOOL(1);
        }
        if info.class_name == "Progman"
            || info.class_name == "WorkerW"
            || is_self_window(&info)
        {
            return BOOL(1);
        }
        if info.rect.width() < 60 && !info.is_minimized {
            return BOOL(1);
        }
        ctx.list.push(info);
        BOOL(1)
    }

    let fg = unsafe { GetForegroundWindow() };
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut ctx = Ctx {
        fg,
        self_pid,
        list: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.list
}
