//! UI Automation: accessibility tree snapshot plus native element actions.
//!
//! The tree text mirrors the information the shipped helper exposes: role,
//! name, state flags, value/description, available secondary actions and a
//! stable `[ID: n]` that maps to the `element_index` accepted by
//! `click_element` / `set_value` / `perform_secondary_action`.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::time::Duration;

use windows::core::{GUID, Interface};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CoCreateInstance, CLSCTX_INPROC_SERVER,
};
use windows::Win32::System::Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayUnaccessData};
use windows::Win32::UI::Accessibility::{
    IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationRangeValuePattern,
    IUIAutomationScrollItemPattern, IUIAutomationScrollPattern, IUIAutomationTextPattern,
    IUIAutomationTextRangeArray, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationSelectionItemPattern, AutomationElementMode_Full,
    ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, ScrollAmount_LargeIncrement,
    ScrollAmount_NoAmount, ScrollAmount_SmallIncrement, ToggleState_Indeterminate, ToggleState_Off,
    ToggleState_On, TreeScope_Subtree,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
    UIA_CalendarControlTypeId, UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId,
    UIA_ControlTypePropertyId, UIA_CustomControlTypeId, UIA_DataGridControlTypeId,
    UIA_DataItemControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_ExpandCollapsePatternId, UIA_GroupControlTypeId, UIA_HeaderControlTypeId,
    UIA_HeaderItemControlTypeId, UIA_HelpTextPropertyId, UIA_ImageControlTypeId,
    UIA_InvokePatternId, UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId,
    UIA_IsPasswordPropertyId, UIA_ItemStatusPropertyId, UIA_ListControlTypeId,
    UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId, UIA_MenuControlTypeId,
    UIA_MenuItemControlTypeId, UIA_NamePropertyId, UIA_PaneControlTypeId,
    UIA_ProgressBarControlTypeId, UIA_RadioButtonControlTypeId, UIA_RangeValuePatternId,
    UIA_ScrollBarControlTypeId, UIA_ScrollItemPatternId, UIA_ScrollPatternId,
    UIA_SelectionItemPatternId, UIA_SliderControlTypeId, UIA_SpinnerControlTypeId,
    UIA_SplitButtonControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId,
    UIA_TextControlTypeId, UIA_TextPatternId, UIA_ThumbControlTypeId, UIA_TogglePatternId,
    UIA_ToolBarControlTypeId, UIA_ToolTipControlTypeId, UIA_TreeControlTypeId,
    UIA_TreeItemControlTypeId, UIA_ValuePatternId, UIA_WindowControlTypeId,
    UIA_LegacyIAccessiblePatternId,
};

/// `CLSID_CUIAutomation` — the legacy (non-8) UIA client factory.
const CLSID_CUIAUTOMATION: GUID = GUID::from_u128(0xff48dba4_60ef_4201_aa87_54103eef594e);

const MAX_DEPTH: usize = 48;
const MAX_NODES: usize = 1500;
const MAX_TEXT: usize = 24_000;

#[derive(Debug, Clone, Default)]
pub struct Node {
    pub index: usize,
    pub depth: usize,
    pub role: String,
    pub name: String,
    pub automation_id: String,
    pub runtime_id: Vec<i32>,
    pub value: String,
    pub description: String,
    pub states: Vec<String>,
    pub actions: Vec<String>,
    pub rect: RECT,
    pub offscreen: bool,
}

pub struct Snapshot {
    pub tree: String,
    pub nodes: Vec<Node>,
    pub truncated: bool,
    pub focused_element: Option<String>,
    pub selected_text: Option<String>,
    pub selected_elements: Option<Vec<String>>,
    pub document_text: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitCondition {
    Appears,
    Disappears,
    ValueChanges,
}

impl WaitCondition {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "appears" => Ok(Self::Appears),
            "disappears" => Ok(Self::Disappears),
            "value_changes" => Ok(Self::ValueChanges),
            _ => Err("condition must be appears, disappears, or value_changes".to_string()),
        }
    }
}

pub struct WaitResult {
    pub matched: bool,
    pub elapsed_ms: u64,
    pub element: Option<Node>,
    pub snapshot_replaced: bool,
    pub truncated: bool,
}

fn find_wait_match<'a>(nodes: &'a [Node], text: Option<&str>, role: Option<&str>) -> Option<&'a Node> {
    nodes.iter().find(|node| {
        let role_matches = role.is_none_or(|role| node.role.eq_ignore_ascii_case(role.trim()));
        let text_matches = text.is_none_or(|text| {
            let query = text.trim().to_lowercase();
            node.name.to_lowercase().contains(&query)
                || node.value.to_lowercase().contains(&query)
                || node.description.to_lowercase().contains(&query)
        });
        role_matches && text_matches
    })
}

fn find_same_wait_element<'a>(nodes: &'a [Node], old: &Node) -> Option<&'a Node> {
    nodes.iter().find(|node| {
        if !old.automation_id.is_empty() {
            node.role == old.role && node.automation_id == old.automation_id
        } else if !old.runtime_id.is_empty() {
            node.role == old.role && node.runtime_id == old.runtime_id
        } else {
            false
        }
    })
}

fn find_changed_wait_element<'a>(nodes: &'a [Node], old: &Node) -> Option<&'a Node> {
    find_same_wait_element(nodes, old)
        .filter(|node| node.value != old.value || node.name != old.name)
}

fn wait_walk_budget(remaining: Duration) -> Duration {
    remaining.clamp(Duration::from_millis(500), Duration::from_millis(2_000))
}

fn wait_condition_satisfied(
    condition: WaitCondition,
    snapshot_complete: bool,
    found: bool,
    value_changed: bool,
) -> bool {
    match condition {
        WaitCondition::Appears => found,
        WaitCondition::Disappears => snapshot_complete && !found,
        WaitCondition::ValueChanges => value_changed,
    }
}

fn check_wait_interrupt() -> Result<(), String> {
    crate::interrupt::stop_message_if_requested()
        .map_or(Ok(()), |message| Err(message.to_string()))
}

pub struct Uia {
    automation: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    cache: IUIAutomationCacheRequest,
    snapshots: HashMap<i64, (Vec<Node>, Vec<IUIAutomationElement>)>,
}

fn role_for(control_type: i32) -> &'static str {
    let id = control_type;
    if id == UIA_ButtonControlTypeId.0 {
        "button"
    } else if id == UIA_CalendarControlTypeId.0 {
        "calendar"
    } else if id == UIA_CheckBoxControlTypeId.0 {
        "checkbox"
    } else if id == UIA_ComboBoxControlTypeId.0 {
        "combo box"
    } else if id == UIA_EditControlTypeId.0 {
        "text field"
    } else if id == UIA_ImageControlTypeId.0 {
        "image"
    } else if id == UIA_ListItemControlTypeId.0 {
        "list item"
    } else if id == UIA_ListControlTypeId.0 {
        "list"
    } else if id == UIA_MenuControlTypeId.0 {
        "menu"
    } else if id == UIA_MenuBarControlTypeId.0 {
        "menu bar"
    } else if id == UIA_MenuItemControlTypeId.0 {
        "menu item"
    } else if id == UIA_ProgressBarControlTypeId.0 {
        "progress bar"
    } else if id == UIA_RadioButtonControlTypeId.0 {
        "radio button"
    } else if id == UIA_ScrollBarControlTypeId.0 {
        "scroll bar"
    } else if id == UIA_SliderControlTypeId.0 {
        "slider"
    } else if id == UIA_SpinnerControlTypeId.0 {
        "spinner"
    } else if id == UIA_TabControlTypeId.0 {
        "tab"
    } else if id == UIA_TabItemControlTypeId.0 {
        "tab item"
    } else if id == UIA_TextControlTypeId.0 {
        "text"
    } else if id == UIA_ToolBarControlTypeId.0 {
        "toolbar"
    } else if id == UIA_ToolTipControlTypeId.0 {
        "tooltip"
    } else if id == UIA_TreeControlTypeId.0 {
        "tree"
    } else if id == UIA_TreeItemControlTypeId.0 {
        "tree item"
    } else if id == UIA_CustomControlTypeId.0 {
        "custom"
    } else if id == UIA_GroupControlTypeId.0 {
        "group"
    } else if id == UIA_ThumbControlTypeId.0 {
        "thumb"
    } else if id == UIA_DataGridControlTypeId.0 {
        "data grid"
    } else if id == UIA_DataItemControlTypeId.0 {
        "data item"
    } else if id == UIA_DocumentControlTypeId.0 {
        "document"
    } else if id == UIA_SplitButtonControlTypeId.0 {
        "split button"
    } else if id == UIA_WindowControlTypeId.0 {
        "window"
    } else if id == UIA_PaneControlTypeId.0 {
        "pane"
    } else if id == UIA_HeaderControlTypeId.0 {
        "header"
    } else if id == UIA_HeaderItemControlTypeId.0 {
        "header item"
    } else {
        "element"
    }
}

fn bstr(value: windows::core::Result<windows::core::BSTR>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}

fn pattern_cached<T: Interface>(
    el: &IUIAutomationElement,
    id: windows::Win32::UI::Accessibility::UIA_PATTERN_ID,
) -> Option<T> {
    unsafe { el.GetCachedPatternAs::<T>(id).ok() }
}

fn pattern<T: Interface>(el: &IUIAutomationElement, id: windows::Win32::UI::Accessibility::UIA_PATTERN_ID) -> Option<T> {
    unsafe {
        el.GetCachedPatternAs::<T>(id)
            .ok()
            .or_else(|| el.GetCurrentPatternAs::<T>(id).ok())
    }
}

impl Uia {
    pub fn new() -> Result<Self, String> {
        let automation: IUIAutomation = unsafe {
            CoCreateInstance(
                &CLSID_CUIAUTOMATION,
                None::<&windows::core::IUnknown>,
                CLSCTX_INPROC_SERVER,
            )
            .map_err(|e| format!("CoCreateInstance(CUIAutomation) failed: {e}"))?
        };
        let walker = unsafe { automation.ControlViewWalker() }
            .map_err(|e| format!("IUIAutomation::ControlViewWalker failed: {e}"))?;
        let cache = unsafe { automation.CreateCacheRequest() }
            .map_err(|e| format!("IUIAutomation::CreateCacheRequest failed: {e}"))?;
        unsafe {
            for property in [
                UIA_ControlTypePropertyId,
                UIA_NamePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_HelpTextPropertyId,
                UIA_ItemStatusPropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsPasswordPropertyId,
            ] {
                let _ = cache.AddProperty(property);
            }
            for pattern in [
                UIA_ValuePatternId,
                UIA_RangeValuePatternId,
                UIA_SelectionItemPatternId,
                UIA_ExpandCollapsePatternId,
                UIA_TogglePatternId,
                UIA_ScrollPatternId,
                UIA_ScrollItemPatternId,
                UIA_InvokePatternId,
                UIA_LegacyIAccessiblePatternId,
                UIA_TextPatternId,
            ] {
                let _ = cache.AddPattern(pattern);
            }
            let _ = cache.SetTreeScope(TreeScope_Subtree);
            let _ = cache.SetAutomationElementMode(AutomationElementMode_Full);
        }
        Ok(Self { automation, walker, cache, snapshots: HashMap::new() })
    }

    pub fn element_from_handle(&self, hwnd: HWND) -> Result<IUIAutomationElement, String> {
        unsafe { self.automation.ElementFromHandleBuildCache(hwnd, &self.cache) }
            .map_err(|e| format!("UI Automation could not attach to the window: {e}"))
    }

    /// Cheap readiness probe: the window exposes at least one child element.
    pub fn has_content(&self, hwnd: HWND) -> bool {
        let Ok(root) = self.element_from_handle(hwnd) else {
            return false;
        };
        unsafe { self.walker.GetFirstChildElementBuildCache(&root, &self.cache) }.is_ok()
    }

    /// Build the accessibility snapshot for a window.
    pub fn snapshot(
        &mut self,
        window_id: i64,
        hwnd: HWND,
        include_text: bool,
        walk_budget: std::time::Duration,
        compact: bool,
        visible_only: bool,
    ) -> Result<Snapshot, String> {
        let root = self.element_from_handle(hwnd)?;
        let mut raw: Vec<RawNode> = Vec::new();
        let mut budget = MAX_NODES;
        let mut deadline = Some(std::time::Instant::now() + walk_budget);
        let root_index = self.collect(&root, 0, &mut raw, &mut budget, include_text, &mut deadline);
        let truncated = deadline.is_none() || budget == 0;

        let mut nodes = Vec::new();
        let mut elements = Vec::new();
        if let Some(root_index) = root_index {
            emit(&raw, root_index, 0, &mut nodes, &mut elements, visible_only, compact);
        }

        let mut text = String::new();
        let title = raw
            .get(root_index.unwrap_or(0))
            .map(|raw| raw.node.name.clone())
            .unwrap_or_default();
        text.push_str(&format!("Window: \"{title}\""));
        text.push('\n');
        for node in &nodes {
            render_node(&mut text, node, compact);
        }
        if truncated {
            text.push_str("(truncated: the accessibility tree exceeded the helper's traversal limit)\n");
        }

        let focused_element = if crate::sys::is_foreground(hwnd) {
            self.focused_label(&root)
        } else {
            None
        };
        let (selected_text, selected_elements, document_text) = if include_text {
            (
                self.selected_text(&root),
                self.selected_elements(&nodes),
                self.document_text(&elements),
            )
        } else {
            (None, None, None)
        };

        if let Some(focused) = &focused_element {
            text.push_str(&format!("The focused UI element is {focused}\n"));
        }
        if let Some(document) = &document_text {
            text.push_str("Document text: ```\n");
            text.push_str(document);
            text.push_str("\n```\n");
        }
        if let Some(selected) = &selected_text {
            text.push_str("Selected text: ```\n");
            text.push_str(selected);
            text.push_str("\n```\n");
        }

        self.snapshots.insert(window_id, (nodes.clone(), elements.clone()));

        Ok(Snapshot {
            tree: text,
            nodes,
            truncated,
            focused_element,
            selected_text,
            selected_elements,
            document_text,
        })
    }

    /// Poll UI Automation locally; every poll replaces this window's cached indices.
    pub fn wait_for(
        &mut self,
        window_id: i64,
        hwnd: HWND,
        text: Option<&str>,
        role: Option<&str>,
        condition: WaitCondition,
        timeout: std::time::Duration,
    ) -> Result<WaitResult, String> {
        let started = std::time::Instant::now();
        let deadline = started + timeout;
        let mut snapshot_replaced = self.snapshots.contains_key(&window_id);
        let mut first = true;
        let mut baseline: Option<Node> = None;

        loop {
            check_wait_interrupt()?;
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let walk_budget = wait_walk_budget(remaining);
            let snapshot = match self.snapshot(window_id, hwnd, false, walk_budget, true, true) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    check_wait_interrupt()?;
                    return Err(error);
                }
            };
            snapshot_replaced |= !first;
            first = false;
            check_wait_interrupt()?;
            let truncated = snapshot.truncated;

            let found = find_wait_match(&snapshot.nodes, text, role);
            if condition == WaitCondition::ValueChanges && baseline.is_none() {
                baseline = found.cloned();
            }
            let changed = baseline.as_ref().and_then(|old| {
                find_changed_wait_element(&snapshot.nodes, old)
            });
            let satisfied = wait_condition_satisfied(
                condition,
                !truncated,
                found.is_some(),
                changed.is_some(),
            );
            if satisfied {
                let element = match condition {
                    WaitCondition::Appears => found.cloned(),
                    WaitCondition::ValueChanges => changed.cloned(),
                    WaitCondition::Disappears => None,
                };
                return Ok(WaitResult {
                    matched: true,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    element,
                    snapshot_replaced,
                    truncated,
                });
            }
            if std::time::Instant::now() >= deadline {
                return Ok(WaitResult {
                    matched: false,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    element: None,
                    snapshot_replaced,
                    truncated,
                });
            }
            let pause = deadline
                .saturating_duration_since(std::time::Instant::now())
                .min(std::time::Duration::from_millis(75));
            std::thread::sleep(pause);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect(
        &self,
        element: &IUIAutomationElement,
        depth: usize,
        raw: &mut Vec<RawNode>,
        budget: &mut usize,
        include_text: bool,
        deadline: &mut Option<std::time::Instant>,
    ) -> Option<usize> {
        if *budget == 0 || depth > MAX_DEPTH || deadline.is_none() {
            if *budget == 0 || depth > MAX_DEPTH {
                *deadline = None;
            }
            return None;
        }
        if check_wait_interrupt().is_err() {
            *deadline = None;
            return None;
        }
        if let Some(limit) = *deadline {
            if std::time::Instant::now() >= limit {
                *deadline = None;
                return None;
            }
        }
        *budget -= 1;
        let node = self.describe_node(element, depth, 0, include_text);
        if check_wait_interrupt().is_err() {
            *deadline = None;
            return None;
        }

        let all_children = self.children(element);
        if check_wait_interrupt().is_err() {
            *deadline = None;
            return None;
        }
        let allowed = all_children.len().min(*budget);
        let mut children = Vec::new();
        for child in all_children.iter().take(allowed) {
            if deadline.is_none() || check_wait_interrupt().is_err() {
                *deadline = None;
                break;
            }
            if let Some(index) = self.collect(child, depth + 1, raw, budget, include_text, deadline) {
                children.push(index);
            }
        }

        let mut subtree_visible = !node.offscreen;
        if !subtree_visible {
            subtree_visible = children.iter().any(|&index| raw[index].subtree_visible);
        }

        let index = raw.len();
        raw.push(RawNode {
            element: element.clone(),
            node,
            children,
            subtree_visible,
        });

        if allowed < all_children.len() {
            let omitted = all_children.len() - allowed;
            let marker = raw.len();
            raw.push(RawNode {
                element: element.clone(),
                node: Node {
                    index: usize::MAX,
                    depth: depth + 1,
                    role: format!("(truncated: , omitted {omitted} children)"),
                    ..Default::default()
                },
                children: Vec::new(),
                subtree_visible: true,
            });
            raw[index].children.push(marker);
        }

        Some(index)
    }

    fn children(&self, element: &IUIAutomationElement) -> Vec<IUIAutomationElement> {
        let mut out = Vec::new();
        if crate::interrupt::requested() {
            return out;
        }
        let mut current =
            unsafe { self.walker.GetFirstChildElementBuildCache(element, &self.cache) }.ok();
        while let Some(child) = current {
            if crate::interrupt::requested() {
                break;
            }
            out.push(child.clone());
            if out.len() >= MAX_NODES {
                break;
            }
            current = unsafe { self.walker.GetNextSiblingElementBuildCache(&child, &self.cache) }.ok();
        }
        out
    }

    fn describe_node(
        &self,
        element: &IUIAutomationElement,
        depth: usize,
        index: usize,
        include_text: bool,
    ) -> Node {
        let control_type = unsafe { element.CachedControlType() }
            .map(|v| v.0)
            .unwrap_or(0);
        let role = role_for(control_type).to_string();
        let name = bstr(unsafe { element.CachedName() });
        let automation_id = bstr(unsafe { element.CachedAutomationId() });
        let runtime_id = if automation_id.is_empty() {
            runtime_id(element)
        } else {
            Vec::new()
        };
        let mut description = bstr(unsafe { element.CachedHelpText() });
        if description.is_empty() {
            description = bstr(unsafe { element.CachedItemStatus() });
        }
        let rect = unsafe { element.CachedBoundingRectangle() }.unwrap_or_default();
        // Minimized windows report elements at -32000 with no usable bounds.
        let rect_usable = rect.right > rect.left
            && rect.bottom > rect.top
            && rect.left > -30_000
            && rect.top > -30_000;
        let offscreen = unsafe { element.CachedIsOffscreen() }
            .map(|v| v.as_bool())
            .unwrap_or(false)
            || !rect_usable;
        let enabled = unsafe { element.CachedIsEnabled() }
            .map(|v| v.as_bool())
            .unwrap_or(true);
        let password = unsafe { element.CachedIsPassword() }
            .map(|v| v.as_bool())
            .unwrap_or(false);

        let mut states = Vec::new();
        let mut value = String::new();
        let mut actions = Vec::new();

        if !enabled {
            states.push("disabled".to_string());
        }

        if let Some(pattern) = pattern_cached::<IUIAutomationSelectionItemPattern>(element, UIA_SelectionItemPatternId) {
            let selected = unsafe { pattern.CurrentIsSelected() }
                .map(|v| v.as_bool())
                .unwrap_or(false);
            states.push(if selected { "selected" } else { "selectable" }.to_string());
        }

        if let Some(pattern) = pattern_cached::<IUIAutomationExpandCollapsePattern>(element, UIA_ExpandCollapsePatternId) {
            if let Ok(state) = unsafe { pattern.CurrentExpandCollapseState() } {
                if state == ExpandCollapseState_Expanded {
                    states.push("expanded".to_string());
                    actions.push("Collapse".to_string());
                } else if state == ExpandCollapseState_Collapsed {
                    states.push("collapsed".to_string());
                    actions.push("Expand".to_string());
                } else {
                    states.push("partially expanded".to_string());
                }
            }
        }

        if let Some(pattern) = pattern_cached::<IUIAutomationValuePattern>(element, UIA_ValuePatternId) {
            let readonly = unsafe { pattern.CurrentIsReadOnly() }
                .map(|v| v.as_bool())
                .unwrap_or(true);
            if !readonly {
                states.push("settable, string".to_string());
            }
            if !password {
                value = bstr(unsafe { pattern.CurrentValue() });
            } else if !name.is_empty() {
                value = "••••••".to_string();
            }
        } else if let Some(pattern) = pattern_cached::<IUIAutomationRangeValuePattern>(element, UIA_RangeValuePatternId) {
            let readonly = unsafe { pattern.CurrentIsReadOnly() }
                .map(|v| v.as_bool())
                .unwrap_or(true);
            if !readonly {
                states.push("settable, float".to_string());
            }
            if let Ok(v) = unsafe { pattern.CurrentValue() } {
                value = format!("{v}");
            }
        }

        if let Some(pattern) = pattern_cached::<IUIAutomationTogglePattern>(element, UIA_TogglePatternId) {
            if let Ok(state) = unsafe { pattern.CurrentToggleState() } {
                let label = if state == ToggleState_On {
                    "on"
                } else if state == ToggleState_Off {
                    "off"
                } else if state == ToggleState_Indeterminate {
                    "indeterminate"
                } else {
                    ""
                };
                if !label.is_empty() {
                    states.push(label.to_string());
                }
            }
        }

        if let Some(pattern) = pattern_cached::<IUIAutomationScrollPattern>(element, UIA_ScrollPatternId) {
            let vertical = unsafe { pattern.CurrentVerticallyScrollable() }
                .map(|v| v.as_bool())
                .unwrap_or(false);
            let horizontal = unsafe { pattern.CurrentHorizontallyScrollable() }
                .map(|v| v.as_bool())
                .unwrap_or(false);
            if vertical {
                actions.push("Scroll Up".to_string());
                actions.push("Scroll Down".to_string());
            }
            if horizontal {
                actions.push("Scroll Left".to_string());
                actions.push("Scroll Right".to_string());
            }
        }

        if pattern_cached::<IUIAutomationLegacyIAccessiblePattern>(element, UIA_LegacyIAccessiblePatternId).is_some()
            || pattern_cached::<IUIAutomationInvokePattern>(element, UIA_InvokePatternId).is_some()
        {
            actions.push("Raise".to_string());
        }

        let _ = include_text;

        Node {
            index,
            depth,
            role,
            name,
            automation_id,
            runtime_id,
            value,
            description,
            states,
            actions,
            rect,
            offscreen,
        }
    }

    fn focused_label(&self, _root: &IUIAutomationElement) -> Option<String> {
        let focused = unsafe { self.automation.GetFocusedElementBuildCache(&self.cache) }.ok()?;
        let control_type = unsafe { focused.CachedControlType() }.map(|v| v.0).unwrap_or(0);
        let name = bstr(unsafe { focused.CachedName() });
        let role = role_for(control_type);
        let label = if name.is_empty() {
            role.to_string()
        } else {
            format!("{role} \"{name}\"")
        };
        Some(label)
    }

    fn selected_text(&self, root: &IUIAutomationElement) -> Option<String> {
        let mut candidates = vec![root.clone()];
        if let Ok(focused) = unsafe { self.automation.GetFocusedElement() } {
            candidates.insert(0, focused);
        }
        for element in candidates {
            if let Some(text_pattern) = pattern::<IUIAutomationTextPattern>(&element, UIA_TextPatternId) {
                if let Ok(array) = unsafe { text_pattern.GetSelection() } {
                    if let Some(out) = text_from_ranges(&array) {
                        return Some(out);
                    }
                }
            }
        }
        None
    }

    fn selected_elements(&self, nodes: &[Node]) -> Option<Vec<String>> {
        let mut out = Vec::new();
        for node in nodes {
            if node.states.iter().any(|s| s == "selected") {
                out.push(format!("{} \"{}\"", node.role, node.name));
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    fn document_text(&self, elements: &[IUIAutomationElement]) -> Option<String> {
        let mut edit_text: Option<String> = None;
        for element in elements {
            let control_type = unsafe { element.CachedControlType() }
                .map(|v| v.0)
                .unwrap_or(0);
            if control_type != UIA_DocumentControlTypeId.0 && control_type != UIA_EditControlTypeId.0 {
                continue;
            }
            let Some(text_pattern) = pattern_cached::<IUIAutomationTextPattern>(element, UIA_TextPatternId) else {
                continue;
            };
            let Ok(range) = (unsafe { text_pattern.DocumentRange() }) else { continue };
            let Ok(text) = (unsafe { range.GetText(MAX_TEXT as i32) }) else { continue };
            let value = text.to_string();
            if value.trim().is_empty() {
                continue;
            }
            if control_type == UIA_DocumentControlTypeId.0 {
                return Some(value);
            }
            edit_text.get_or_insert(value);
        }
        edit_text
    }

    pub fn cached_element(&self, window_id: i64, index: usize) -> Result<IUIAutomationElement, String> {
        let (_, elements) = self
            .snapshots
            .get(&window_id)
            .ok_or_else(|| "no accessibility snapshot is available for this window; call get_window_state first".to_string())?;
        elements
            .get(index)
            .cloned()
            .ok_or_else(|| format!("element_index {index} is not part of the current snapshot"))
    }

    pub fn cached_node(&self, window_id: i64, index: usize) -> Result<Node, String> {
        let (nodes, _) = self
            .snapshots
            .get(&window_id)
            .ok_or_else(|| "no accessibility snapshot is available for this window; call get_window_state first".to_string())?;
        nodes
            .get(index)
            .cloned()
            .ok_or_else(|| format!("element_index {index} is not part of the current snapshot"))
    }

    /// Re-read the element right before acting: the cached rectangle may be stale.
    pub fn live_rect(&self, window_id: i64, index: usize) -> Result<RECT, String> {
        let element = self.cached_element(window_id, index)?;
        let node = self.cached_node(window_id, index)?;
        let stale = |why: &str| format!("element_index {index} is stale ({why}); call get_window_state again");
        let rect = unsafe { element.CurrentBoundingRectangle() }.map_err(|_| stale("gone"))?;
        if bstr(unsafe { element.CurrentName() }) != node.name {
            return Err(stale("its name changed"));
        }
        if !unsafe { element.CurrentIsEnabled() }.map(|v| v.as_bool()).unwrap_or(true) {
            return Err(format!("element_index {index} is disabled"));
        }
        if unsafe { element.CurrentIsOffscreen() }.map(|v| v.as_bool()).unwrap_or(false)
            || rect.right <= rect.left
            || rect.bottom <= rect.top
            || rect.left <= -30_000
            || rect.top <= -30_000
        {
            return Err(format!("element_index {index} is offscreen; scroll it into view first"));
        }
        Ok(rect)
    }

    /// Raise / scroll / expand / collapse through native UIA patterns.
    pub fn secondary_action(&self, window_id: i64, index: usize, action: &str) -> Result<(), String> {
        let element = self.cached_element(window_id, index)?;
        let normalized = action.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "raise" => {
                if let Some(legacy) = pattern::<IUIAutomationLegacyIAccessiblePattern>(&element, UIA_LegacyIAccessiblePatternId) {
                    unsafe { legacy.DoDefaultAction() }
                        .map_err(|e| format!("the element does not support the default action: {e}"))?;
                    return Ok(());
                }
                if let Some(invoke) = pattern::<IUIAutomationInvokePattern>(&element, UIA_InvokePatternId) {
                    unsafe { invoke.Invoke() }
                        .map_err(|e| format!("invoking the element failed: {e}"))?;
                    return Ok(());
                }
                Err("the element does not support Raise".to_string())
            }
            "scroll up" | "scroll down" | "scroll left" | "scroll right" => {
                let scroll = pattern_cached::<IUIAutomationScrollPattern>(&element, UIA_ScrollPatternId)
                    .ok_or_else(|| "element no longer exposes ScrollPattern".to_string())?;
                let (horizontal, vertical) = match normalized.as_str() {
                    "scroll up" => (ScrollAmount_NoAmount, ScrollAmount_SmallIncrement),
                    "scroll down" => (ScrollAmount_NoAmount, ScrollAmount_LargeIncrement),
                    "scroll left" => (ScrollAmount_SmallIncrement, ScrollAmount_NoAmount),
                    _ => (ScrollAmount_LargeIncrement, ScrollAmount_NoAmount),
                };
                unsafe { scroll.Scroll(horizontal, vertical) }
                    .map_err(|e| format!("requesting the scroll failed: {e}"))?;
                Ok(())
            }
            "expand" => {
                let pattern = pattern_cached::<IUIAutomationExpandCollapsePattern>(&element, UIA_ExpandCollapsePatternId)
                    .ok_or_else(|| "element no longer exposes ExpandCollapsePattern".to_string())?;
                unsafe { pattern.Expand() }.map_err(|e| format!("expanding the element failed: {e}"))
            }
            "collapse" => {
                let pattern = pattern_cached::<IUIAutomationExpandCollapsePattern>(&element, UIA_ExpandCollapsePatternId)
                    .ok_or_else(|| "element no longer exposes ExpandCollapsePattern".to_string())?;
                unsafe { pattern.Collapse() }.map_err(|e| format!("collapsing the element failed: {e}"))
            }
            _ => Err(format!(
                "unsupported secondary action: {action}; expected Raise, Scroll Up, Scroll Down, Scroll Left, Scroll Right, Expand, or Collapse"
            )),
        }
    }

    pub fn set_value(&self, window_id: i64, index: usize, value: &str) -> Result<(), String> {
        let element = self.cached_element(window_id, index)?;
        if let Some(pattern) = pattern_cached::<IUIAutomationValuePattern>(&element, UIA_ValuePatternId) {
            let readonly = unsafe { pattern.CurrentIsReadOnly() }
                .map(|v| v.as_bool())
                .unwrap_or(true);
            if readonly {
                return Err("the element is read-only".to_string());
            }
            return unsafe { pattern.SetValue(&windows::core::BSTR::from(value)) }
                .map_err(|e| format!("setting the element value failed: {e}"));
        }
        if let Some(pattern) = pattern_cached::<IUIAutomationRangeValuePattern>(&element, UIA_RangeValuePatternId) {
            let parsed: f64 = value
                .trim()
                .parse()
                .map_err(|_| "the element requires a numeric value".to_string())?;
            return unsafe { pattern.SetValue(parsed) }
                .map_err(|e| format!("setting the element value failed: {e}"));
        }
        Err("the element does not support set_value; click it and type instead".to_string())
    }

    /// Scroll an element into view (used before synthetic clicks).
    pub fn scroll_into_view(&self, window_id: i64, index: usize) -> bool {
        let Ok(element) = self.cached_element(window_id, index) else { return false };
        let Some(pattern) = pattern::<IUIAutomationScrollItemPattern>(&element, UIA_ScrollItemPatternId) else {
            return false;
        };
        unsafe { pattern.ScrollIntoView() }.is_ok()
    }
}

fn runtime_id(element: &IUIAutomationElement) -> Vec<i32> {
    let Ok(array) = (unsafe { element.GetRuntimeId() }) else {
        return Vec::new();
    };
    if array.is_null() {
        return Vec::new();
    }

    let header = unsafe { &*array };
    let length = header.rgsabound[0].cElements as usize;
    if header.cDims != 1 || header.cbElements != std::mem::size_of::<i32>() as u32 || length > 128 {
        unsafe { let _ = SafeArrayDestroy(array); }
        return Vec::new();
    }

    let mut data: *mut c_void = ptr::null_mut();
    if unsafe { SafeArrayAccessData(array, &mut data) }.is_err() {
        unsafe { let _ = SafeArrayDestroy(array); }
        return Vec::new();
    }
    let values = if data.is_null() || length == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(data.cast::<i32>(), length) }.to_vec()
    };
    unsafe {
        let _ = SafeArrayUnaccessData(array);
        let _ = SafeArrayDestroy(array);
    }
    values
}

fn text_from_ranges(array: &IUIAutomationTextRangeArray) -> Option<String> {
    let length = unsafe { array.Length() }.ok()?;
    if length <= 0 {
        return None;
    }
    let mut out = String::new();
    for i in 0..length {
        if let Ok(range) = unsafe { array.GetElement(i) } {
            if let Ok(text) = unsafe { range.GetText(MAX_TEXT as i32) } {
                out.push_str(&text.to_string());
            }
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

struct RawNode {
    element: IUIAutomationElement,
    node: Node,
    children: Vec<usize>,
    subtree_visible: bool,
}

/// Emit the pruned tree: drop invisible subtrees, hoist transparent containers
/// and renumber element indices in render order.
fn emit(
    raw: &[RawNode],
    index: usize,
    depth: usize,
    nodes: &mut Vec<Node>,
    elements: &mut Vec<IUIAutomationElement>,
    visible_only: bool,
    compact: bool,
) {
    let raw_node = &raw[index];
    let keep = if depth == 0 {
        true
    } else {
        (!visible_only || raw_node.subtree_visible)
            && !(compact && is_transparent(&raw_node.node))
    };
    if keep {
        let mut node = raw_node.node.clone();
        if node.index != usize::MAX {
            node.index = nodes.len();
        }
        node.depth = depth;
        nodes.push(node);
        elements.push(raw_node.element.clone());
        for &child in &raw_node.children {
            emit(raw, child, depth + 1, nodes, elements, visible_only, compact);
        }
    } else {
        for &child in &raw_node.children {
            emit(raw, child, depth, nodes, elements, visible_only, compact);
        }
    }
}

/// A container that carries no information of its own: no name, value,
/// description, state or real action.
fn is_transparent(node: &Node) -> bool {
    node.name.is_empty()
        && node.value.is_empty()
        && node.description.is_empty()
        && node.states.is_empty()
        && node
            .actions
            .iter()
            .all(|action| action.eq_ignore_ascii_case("raise"))
        && matches!(node.role.as_str(), "pane" | "group" | "custom" | "element")
}

fn render_node(out: &mut String, node: &Node, compact: bool) {
    let indent = if compact {
        " ".repeat(node.depth.min(MAX_DEPTH))
    } else {
        "  ".repeat(node.depth.min(MAX_DEPTH))
    };
    if node.index == usize::MAX {
        out.push_str(&format!("{indent}{}\n", node.role));
        return;
    }
    out.push_str(&indent);
    out.push_str("- ");
    out.push_str(&node.role);
    if !node.name.is_empty() {
        out.push_str(&format!(" \"{}\"", escape(&node.name)));
    }
    let mut states = node.states.clone();
    if node.offscreen {
        states.push("offscreen".to_string());
    }
    if !states.is_empty() {
        out.push_str(&format!(" ({})", states.join(", ")));
    }
    if compact {
        out.push_str(&format!(" [{}]", node.index));
    } else {
        out.push_str(&format!(" [ID: {}]", node.index));
    }
    if !node.automation_id.is_empty() && !compact {
        out.push_str(&format!(", AutomationId: {}", escape(&node.automation_id)));
    }
    out.push('\n');

    let limit = if compact { 160 } else { 2_000 };
    let description = clamp(&node.description, limit);
    let value = clamp(&node.value, limit);
    if !description.is_empty() && description != node.name {
        out.push_str(&format!("{indent}  Description: {}\n", escape(&description)));
    }
    if !value.is_empty() && value != node.name && value != description {
        out.push_str(&format!("{indent}  Value: {}\n", escape(&value)));
    }
    let actions: Vec<&str> = if compact {
        node.actions
            .iter()
            .map(String::as_str)
            .filter(|action| !action.eq_ignore_ascii_case("raise"))
            .collect()
    } else {
        node.actions.iter().map(String::as_str).collect()
    };
    if !actions.is_empty() {
        out.push_str(&format!("{indent}  Secondary Actions: {}\n", actions.join(", ")));
    }
}

fn clamp(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let mut out: String = value.chars().take(limit).collect();
    out.push('…');
    out
}

fn escape(value: &str) -> String {
    value.replace('\r', " ").replace('\n', "\\n")
}

#[cfg(test)]
mod wait_tests {
    use super::*;

    fn node(role: &str, name: &str, value: &str) -> Node {
        Node {
            index: 4,
            depth: 2,
            role: role.to_string(),
            name: name.to_string(),
            automation_id: "display".to_string(),
            value: value.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn matches_text_and_role_case_insensitively() {
        let nodes = vec![node("text field", "Display", "46")];
        assert!(find_wait_match(&nodes, Some("display"), Some("TEXT FIELD")).is_some());
        assert!(find_wait_match(&nodes, Some("missing"), Some("text field")).is_none());
    }

    #[test]
    fn covers_appears_and_disappears_conditions() {
        assert!(wait_condition_satisfied(WaitCondition::Appears, false, true, false));
        assert!(!wait_condition_satisfied(WaitCondition::Disappears, false, false, false));
        assert!(wait_condition_satisfied(WaitCondition::Disappears, true, false, false));
        assert!(!wait_condition_satisfied(WaitCondition::Disappears, true, true, false));
    }

    #[test]
    fn value_changes_compares_against_the_initial_value() {
        let old = node("text field", "Display", "12");
        let same = node("text field", "Display", "12");
        let changed = node("text field", "Display", "46");
        assert!(find_changed_wait_element(&[same], &old).is_none());
        assert_eq!(find_changed_wait_element(&[changed], &old).unwrap().value, "46");
        assert!(wait_condition_satisfied(WaitCondition::ValueChanges, true, true, true));
    }

    #[test]
    fn value_changes_detects_name_changes_and_matches_without_name_identity() {
        let mut old = node("text", "Se muestra 12", "");
        old.automation_id.clear();
        old.runtime_id = vec![7, 3, 99];
        let mut renamed = old.clone();
        renamed.name = "Se muestra 46".to_string();

        assert_eq!(find_same_wait_element(&[renamed.clone()], &old).unwrap().runtime_id, old.runtime_id);
        assert_eq!(find_changed_wait_element(&[renamed], &old).unwrap().name, "Se muestra 46");
    }

    #[test]
    fn no_automation_or_runtime_id_never_falls_back_to_mutable_name() {
        let mut old = node("text", "Se muestra 12", "");
        old.automation_id.clear();
        old.runtime_id.clear();
        let mut renamed = old.clone();
        renamed.name = "Se muestra 46".to_string();
        assert!(find_same_wait_element(&[renamed], &old).is_none());
    }

    #[test]
    fn wait_walk_budget_uses_remaining_time_with_500ms_and_2s_bounds() {
        assert_eq!(wait_walk_budget(Duration::from_millis(120)), Duration::from_millis(500));
        assert_eq!(wait_walk_budget(Duration::from_millis(900)), Duration::from_millis(900));
        assert_eq!(wait_walk_budget(Duration::from_secs(8)), Duration::from_secs(2));
    }

    #[test]
    fn parses_only_supported_conditions() {
        assert_eq!(WaitCondition::parse("appears").unwrap(), WaitCondition::Appears);
        assert_eq!(WaitCondition::parse("disappears").unwrap(), WaitCondition::Disappears);
        assert_eq!(WaitCondition::parse("value_changes").unwrap(), WaitCondition::ValueChanges);
        assert!(WaitCondition::parse("changes").is_err());
    }
}
