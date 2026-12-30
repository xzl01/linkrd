//! Windows desktop backend using Win32 window enumeration and UI Automation.
//!
//! The backend keeps COM and UIA objects on the Linkrd transport thread. Window
//! ids are opaque HWND handles and accessibility element ids are valid only for
//! the snapshot revision that returned them.

use super::{
    AX_ACT_V1, AX_READ_V1, DesktopBackend, DesktopError, WINDOW_FOCUS_V1, WINDOWS_LIST_V1,
    status_value,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use windows::{
    Win32::{
        Foundation::{BOOL, HWND, LPARAM, RECT},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
                IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
                IUIAutomationValuePattern, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
                UIA_ComboBoxControlTypeId, UIA_CustomControlTypeId, UIA_DataGridControlTypeId,
                UIA_DataItemControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
                UIA_GroupControlTypeId, UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId,
                UIA_HyperlinkControlTypeId, UIA_InvokePatternId, UIA_ListControlTypeId,
                UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId, UIA_MenuControlTypeId,
                UIA_MenuItemControlTypeId, UIA_PaneControlTypeId, UIA_ProgressBarControlTypeId,
                UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId,
                UIA_SelectionItemPatternId, UIA_SeparatorControlTypeId, UIA_SliderControlTypeId,
                UIA_SpinnerControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId,
                UIA_TableControlTypeId, UIA_TextControlTypeId, UIA_TogglePatternId,
                UIA_ToolBarControlTypeId, UIA_ToolTipControlTypeId, UIA_TreeControlTypeId,
                UIA_TreeItemControlTypeId, UIA_ValuePatternId, UIA_WindowControlTypeId,
            },
            WindowsAndMessaging::{
                EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextW,
                GetWindowThreadProcessId, IsWindow, IsWindowVisible, SW_RESTORE,
                SetForegroundWindow, ShowWindow,
            },
        },
    },
    core::BSTR,
};

const DEFAULT_MAX_NODES: usize = 200;
const HARD_MAX_NODES: usize = 400;
const DEFAULT_MAX_DEPTH: u32 = 16;
const HARD_MAX_DEPTH: u32 = 24;
const MAX_NAME_CHARS: usize = 200;
const MAX_ACTION_NAME_CHARS: usize = 80;

pub struct WindowsDesktop {
    automation: Option<IUIAutomation>,
    init_error: Option<String>,
    com_initialized: bool,
    snapshot: Option<Snapshot>,
    next_revision: u64,
}

struct Snapshot {
    revision: u64,
    window_id: String,
    nodes: Vec<SnapshotNode>,
    elements: Vec<IUIAutomationElement>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotNode {
    role: String,
    name: String,
    description: String,
    bounds: Option<Bounds>,
    enabled: bool,
    focused: bool,
    selected: bool,
    actions: Vec<String>,
    password: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bounds {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Debug, Clone)]
struct WindowMeta {
    id: String,
    title: String,
    app_id: String,
    pid: u32,
    focused: bool,
    bounds: Option<Bounds>,
}

impl WindowsDesktop {
    pub fn new() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if !hr.is_ok() {
            return Self {
                automation: None,
                init_error: Some(format!("COM initialization failed: {hr:?}")),
                com_initialized: false,
                snapshot: None,
                next_revision: 0,
            };
        }
        let automation = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) };
        match automation {
            Ok(automation) => Self {
                automation: Some(automation),
                init_error: None,
                com_initialized: true,
                snapshot: None,
                next_revision: 0,
            },
            Err(error) => Self {
                automation: None,
                init_error: Some(format!("UI Automation initialization failed: {error}")),
                com_initialized: true,
                snapshot: None,
                next_revision: 0,
            },
        }
    }

    fn status(&self) -> Value {
        let capabilities = self.capabilities();
        let mut notes = Vec::new();
        if let Some(error) = &self.init_error {
            notes.push(error.clone());
        }
        status_value(
            capabilities,
            "windows-uia",
            json!({
                "desktop": "windows",
                "accessibility": self.automation.is_some(),
                "windows": true,
                "notes": notes,
            }),
        )
    }

    fn require_automation(&self) -> Result<&IUIAutomation, DesktopError> {
        self.automation.as_ref().ok_or_else(|| {
            DesktopError::new(
                "ax_unavailable",
                self.init_error
                    .clone()
                    .unwrap_or_else(|| "Windows UI Automation is unavailable".to_owned()),
            )
        })
    }

    fn window_handles() -> Result<Vec<HWND>, DesktopError> {
        unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let windows = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
            if unsafe { IsWindowVisible(hwnd).as_bool() } {
                windows.push(hwnd);
            }
            BOOL(1)
        }
        let mut handles = Vec::new();
        unsafe { EnumWindows(Some(collect), LPARAM(&mut handles as *mut _ as isize)) }.map_err(
            |error| {
                DesktopError::new(
                    "windows_unavailable",
                    format!("EnumWindows failed: {error}"),
                )
            },
        )?;
        Ok(handles)
    }

    fn hwnd_id(hwnd: HWND) -> String {
        format!("windows:0x{:x}", hwnd.0 as usize)
    }

    fn parse_hwnd(id: &str) -> Result<HWND, DesktopError> {
        let value = id
            .strip_prefix("windows:")
            .unwrap_or(id)
            .trim_start_matches("0x");
        let raw = usize::from_str_radix(value, 16).map_err(|_| {
            DesktopError::new("invalid_params", format!("invalid Windows windowId {id:?}"))
        })?;
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return Err(DesktopError::new(
                "not_found",
                format!("window {id} is no longer open"),
            ));
        }
        Ok(hwnd)
    }

    fn read_wide_window_text(hwnd: HWND, class_name: bool) -> String {
        let mut buffer = vec![0u16; 512];
        let len = unsafe {
            if class_name {
                GetClassNameW(hwnd, &mut buffer)
            } else {
                GetWindowTextW(hwnd, &mut buffer)
            }
        };
        String::from_utf16_lossy(&buffer[..(len.max(0) as usize).min(buffer.len())])
    }

    fn window_meta(hwnd: HWND) -> WindowMeta {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let mut rect = RECT::default();
        let bounds = unsafe { GetWindowRect(hwnd, &mut rect).is_ok() }
            .then_some(())
            .filter(|_| rect.right > rect.left && rect.bottom > rect.top)
            .map(|_| Bounds {
                x: rect.left,
                y: rect.top,
                width: rect.right - rect.left,
                height: rect.bottom - rect.top,
            });
        let title = Self::read_wide_window_text(hwnd, false);
        WindowMeta {
            id: Self::hwnd_id(hwnd),
            title,
            app_id: Self::read_wide_window_text(hwnd, true),
            pid,
            focused: unsafe { GetForegroundWindow() == hwnd },
            bounds,
        }
    }

    fn list_windows(&self) -> Result<Value, DesktopError> {
        let out: Vec<Value> = Self::window_handles()?
            .into_iter()
            .map(Self::window_meta)
            .filter(|window| !window.title.is_empty())
            .map(|window| {
                json!({
                    "windowId": window.id,
                    "appId": window.app_id,
                    "appName": window.app_id,
                    "title": window.title,
                    "pid": window.pid,
                    "workspaceId": Value::Null,
                    "focused": window.focused,
                    "bounds": window.bounds.map(|bounds| json!({
                        "x": bounds.x, "y": bounds.y,
                        "width": bounds.width, "height": bounds.height,
                    })).unwrap_or(Value::Null),
                })
            })
            .collect();
        Ok(json!({
            "windows": out,
            "desktop": "windows",
            "capabilities": self.capabilities(),
        }))
    }

    fn focus_window(&self, params: &Value) -> Result<Value, DesktopError> {
        let id = params
            .get("windowId")
            .and_then(Value::as_str)
            .ok_or_else(|| DesktopError::new("invalid_params", "window.focus requires windowId"))?;
        let hwnd = Self::parse_hwnd(id)?;
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        };
        if !unsafe { SetForegroundWindow(hwnd).as_bool() } {
            return Err(DesktopError::new(
                "action_failed",
                "SetForegroundWindow rejected the window",
            ));
        }
        if let Ok(element) = unsafe { self.require_automation()?.ElementFromHandle(hwnd) } {
            let _ = unsafe { element.SetFocus() };
        }
        Ok(json!({ "ok": true, "windowId": id }))
    }

    fn snapshot(&mut self, params: &Value) -> Result<Value, DesktopError> {
        let window_id = params
            .get("windowId")
            .and_then(Value::as_str)
            .ok_or_else(|| DesktopError::new("invalid_params", "ax.snapshot requires windowId"))?;
        let hwnd = Self::parse_hwnd(window_id)?;
        let max_nodes = params
            .get("maxNodes")
            .and_then(Value::as_u64)
            .map(|value| (value as usize).clamp(1, HARD_MAX_NODES))
            .unwrap_or(DEFAULT_MAX_NODES);
        let max_depth = params
            .get("maxDepth")
            .and_then(Value::as_u64)
            .map(|value| (value as u32).min(HARD_MAX_DEPTH))
            .unwrap_or(DEFAULT_MAX_DEPTH);
        self.snapshot = None;
        let root =
            unsafe { self.require_automation()?.ElementFromHandle(hwnd) }.map_err(|error| {
                DesktopError::new(
                    "ax_unavailable",
                    format!("UIA could not open the window: {error}"),
                )
            })?;
        let walker =
            unsafe { self.require_automation()?.ControlViewWalker() }.map_err(|error| {
                DesktopError::new(
                    "ax_unavailable",
                    format!("UIA control tree unavailable: {error}"),
                )
            })?;
        let mut queue = VecDeque::from([(root, 0u32)]);
        let mut nodes = Vec::new();
        let mut elements = Vec::new();
        let mut truncated = false;
        while let Some((element, depth)) = queue.pop_front() {
            if nodes.len() >= max_nodes {
                truncated = true;
                break;
            }
            nodes.push(Self::read_node(&element));
            elements.push(element.clone());
            if depth >= max_depth {
                if !queue.is_empty() {
                    truncated = true;
                }
                continue;
            }
            let Ok(mut child) = (unsafe { walker.GetFirstChildElement(&element) }) else {
                continue;
            };
            loop {
                if nodes.len() + queue.len() >= max_nodes {
                    truncated = true;
                    break;
                }
                queue.push_back((child.clone(), depth + 1));
                match unsafe { walker.GetNextSiblingElement(&child) } {
                    Ok(next) => child = next,
                    Err(_) => break,
                }
            }
        }
        let revision = self.next_revision.checked_add(1).ok_or_else(|| {
            DesktopError::new(
                "stale_target",
                "snapshot revision exhausted; restart linkrd",
            )
        })?;
        self.next_revision = revision;
        let nodes_json: Vec<Value> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| node_json(index, node))
            .collect();
        self.snapshot = Some(Snapshot {
            revision,
            window_id: window_id.to_owned(),
            nodes,
            elements,
        });
        Ok(json!({
            "windowId": window_id,
            "snapshotRevision": revision,
            "nodes": nodes_json,
            "nodeCount": nodes_json.len(),
            "maxNodes": max_nodes,
            "maxDepth": max_depth,
            "truncated": truncated,
        }))
    }

    fn act(&mut self, params: &Value) -> Result<Value, DesktopError> {
        let window_id = params
            .get("windowId")
            .and_then(Value::as_str)
            .ok_or_else(|| DesktopError::new("invalid_params", "ax.act requires windowId"))?;
        let revision = params
            .get("snapshotRevision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                DesktopError::new("invalid_params", "ax.act requires snapshotRevision")
            })?;
        let element_id = params
            .get("elementId")
            .and_then(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| value.as_u64().map(|n| n.to_string()))
            })
            .ok_or_else(|| DesktopError::new("invalid_params", "ax.act requires elementId"))?;
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| DesktopError::new("invalid_params", "ax.act requires action"))?;
        let value = params.get("value").and_then(Value::as_str);
        let index = element_id.parse::<usize>().map_err(|_| {
            DesktopError::new("stale_target", "elementId is not from the current snapshot")
        })?;
        let element = {
            let snapshot = self
                .snapshot
                .as_ref()
                .ok_or_else(|| DesktopError::new("stale_target", "take ax.snapshot again"))?;
            if snapshot.revision != revision || snapshot.window_id != window_id {
                return Err(DesktopError::new(
                    "stale_target",
                    "snapshotRevision/windowId do not match the current snapshot",
                ));
            }
            let expected = snapshot.nodes.get(index).ok_or_else(|| {
                DesktopError::new("stale_target", "elementId is not in the current snapshot")
            })?;
            let element = snapshot.elements.get(index).cloned().ok_or_else(|| {
                DesktopError::new("stale_target", "elementId has no live UIA element")
            })?;
            let current = Self::read_node(&element);
            if current.role != expected.role
                || current.name != expected.name
                || !same_bounds(current.bounds, expected.bounds)
            {
                return Err(DesktopError::new(
                    "stale_target",
                    "the UIA element changed since the snapshot",
                ));
            }
            element
        };
        let normalized = action.to_ascii_lowercase();
        let result = unsafe {
            match normalized.as_str() {
                "click" | "press" | "activate" | "invoke" => element
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .and_then(|pattern| pattern.Invoke())
                    .map(|_| "invoke"),
                "toggle" => element
                    .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .and_then(|pattern| pattern.Toggle())
                    .map(|_| "toggle"),
                "select" => element
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                    .and_then(|pattern| pattern.Select())
                    .map(|_| "select"),
                "focus" => element.SetFocus().map(|_| "focus"),
                "set_value" | "set_text" => {
                    if element.CurrentIsPassword().is_ok_and(|flag| flag.as_bool()) {
                        return Err(DesktopError::new(
                            "unsupported_action",
                            "password fields are not writable through Linkrd",
                        ));
                    }
                    let value = value.ok_or_else(|| {
                        DesktopError::new("invalid_params", "set_value requires value")
                    })?;
                    let value: BSTR = value.into();
                    element
                        .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        .and_then(|pattern| pattern.SetValue(&value))
                        .map(|_| "set_value")
                }
                _ => {
                    return Err(DesktopError::new(
                        "unsupported_action",
                        format!("unsupported UIA action {action:?}"),
                    ));
                }
            }
        };
        result.map_err(|error| {
            DesktopError::new("action_failed", format!("UIA action failed: {error}"))
        })?;
        Ok(json!({
            "ok": true,
            "windowId": window_id,
            "snapshotRevision": revision,
            "elementId": index.to_string(),
            "action": normalized,
        }))
    }

    fn read_node(element: &IUIAutomationElement) -> SnapshotNode {
        let name = unsafe { element.CurrentName() }
            .ok()
            .and_then(|value| String::try_from(value).ok())
            .map(|value| clamp_text(value, MAX_NAME_CHARS))
            .unwrap_or_default();
        let role = unsafe { element.CurrentControlType() }
            .ok()
            .map(control_type_name)
            .unwrap_or_else(|| "unknown".to_owned());
        let description = unsafe { element.CurrentHelpText() }
            .ok()
            .and_then(|value| String::try_from(value).ok())
            .map(|value| clamp_text(value, MAX_NAME_CHARS))
            .unwrap_or_default();
        let bounds = unsafe { element.CurrentBoundingRectangle() }
            .ok()
            .filter(|rect| rect.right > rect.left && rect.bottom > rect.top)
            .map(|rect| Bounds {
                x: rect.left,
                y: rect.top,
                width: rect.right - rect.left,
                height: rect.bottom - rect.top,
            });
        let enabled = unsafe {
            element
                .CurrentIsEnabled()
                .is_ok_and(|value| value.as_bool())
        };
        let focused = unsafe {
            element
                .CurrentHasKeyboardFocus()
                .is_ok_and(|value| value.as_bool())
        };
        let password = unsafe {
            element
                .CurrentIsPassword()
                .is_ok_and(|value| value.as_bool())
        };
        let selected = unsafe {
            element
                .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
                .ok()
                .and_then(|pattern| pattern.CurrentIsSelected().ok())
                .is_some_and(|value| value.as_bool())
        };
        let mut actions = Vec::new();
        unsafe {
            if element
                .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                .is_ok()
            {
                actions.push("invoke".to_owned());
            }
            if element
                .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                .is_ok()
            {
                actions.push("toggle".to_owned());
            }
            if element
                .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
                .is_ok()
            {
                actions.push("select".to_owned());
            }
            if element
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .is_ok()
                && !password
            {
                actions.push("set_value".to_owned());
            }
            if element
                .CurrentIsKeyboardFocusable()
                .is_ok_and(|value| value.as_bool())
            {
                actions.push("focus".to_owned());
            }
        }
        actions.truncate(MAX_ACTION_NAME_CHARS);
        SnapshotNode {
            role,
            name,
            description,
            bounds,
            enabled,
            focused,
            selected,
            actions,
            password,
        }
    }
}

impl Drop for WindowsDesktop {
    fn drop(&mut self) {
        if self.com_initialized {
            unsafe { CoUninitialize() };
        }
    }
}

impl DesktopBackend for WindowsDesktop {
    fn capabilities(&self) -> Vec<String> {
        let mut caps = vec![WINDOWS_LIST_V1.to_owned(), WINDOW_FOCUS_V1.to_owned()];
        if self.automation.is_some() {
            caps.extend([AX_READ_V1.to_owned(), AX_ACT_V1.to_owned()]);
        }
        caps
    }

    fn dispatch(&mut self, method: &str, params: Value) -> Result<Value, DesktopError> {
        match method {
            "desktop.status" => Ok(self.status()),
            "windows.list" => self.list_windows(),
            "window.focus" => self.focus_window(&params),
            "ax.snapshot" => self.snapshot(&params),
            "ax.act" => self.act(&params),
            other => Err(DesktopError::new(
                "unsupported_method",
                format!("unknown desktop method {other:?}"),
            )),
        }
    }
}

fn clamp_text(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn same_bounds(left: Option<Bounds>, right: Option<Bounds>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            (left.x - right.x).abs() <= 4
                && (left.y - right.y).abs() <= 4
                && (left.width - right.width).abs() <= 4
                && (left.height - right.height).abs() <= 4
        }
        _ => false,
    }
}

fn node_json(index: usize, node: &SnapshotNode) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("elementId".into(), json!(index.to_string()));
    object.insert("role".into(), json!(node.role));
    object.insert("name".into(), json!(node.name));
    if !node.description.is_empty() {
        object.insert("description".into(), json!(node.description));
    }
    if let Some(bounds) = node.bounds {
        object.insert(
            "bounds".into(),
            json!({"x": bounds.x, "y": bounds.y, "width": bounds.width, "height": bounds.height}),
        );
    }
    object.insert("enabled".into(), json!(node.enabled));
    object.insert("focused".into(), json!(node.focused));
    object.insert("selected".into(), json!(node.selected));
    object.insert("actions".into(), json!(node.actions));
    Value::Object(object)
}

fn control_type_name(
    control_type: windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID,
) -> String {
    let value = control_type.0;
    match value {
        x if x == UIA_ButtonControlTypeId.0 => "button",
        x if x == UIA_CheckBoxControlTypeId.0 => "checkbox",
        x if x == UIA_ComboBoxControlTypeId.0 => "combobox",
        x if x == UIA_CustomControlTypeId.0 => "custom",
        x if x == UIA_DataGridControlTypeId.0 => "datagrid",
        x if x == UIA_DataItemControlTypeId.0 => "dataitem",
        x if x == UIA_DocumentControlTypeId.0 => "document",
        x if x == UIA_EditControlTypeId.0 => "textbox",
        x if x == UIA_GroupControlTypeId.0 => "group",
        x if x == UIA_HeaderControlTypeId.0 => "header",
        x if x == UIA_HeaderItemControlTypeId.0 => "headeritem",
        x if x == UIA_HyperlinkControlTypeId.0 => "link",
        x if x == UIA_ListControlTypeId.0 => "list",
        x if x == UIA_ListItemControlTypeId.0 => "listitem",
        x if x == UIA_MenuBarControlTypeId.0 => "menubar",
        x if x == UIA_MenuControlTypeId.0 => "menu",
        x if x == UIA_MenuItemControlTypeId.0 => "menuitem",
        x if x == UIA_PaneControlTypeId.0 => "pane",
        x if x == UIA_ProgressBarControlTypeId.0 => "progressbar",
        x if x == UIA_RadioButtonControlTypeId.0 => "radiobutton",
        x if x == UIA_ScrollBarControlTypeId.0 => "scrollbar",
        x if x == UIA_SeparatorControlTypeId.0 => "separator",
        x if x == UIA_SliderControlTypeId.0 => "slider",
        x if x == UIA_SpinnerControlTypeId.0 => "spinner",
        x if x == UIA_TabControlTypeId.0 => "tab",
        x if x == UIA_TabItemControlTypeId.0 => "tabitem",
        x if x == UIA_TableControlTypeId.0 => "table",
        x if x == UIA_TextControlTypeId.0 => "text",
        x if x == UIA_ToolBarControlTypeId.0 => "toolbar",
        x if x == UIA_ToolTipControlTypeId.0 => "tooltip",
        x if x == UIA_TreeControlTypeId.0 => "tree",
        x if x == UIA_TreeItemControlTypeId.0 => "treeitem",
        x if x == UIA_WindowControlTypeId.0 => "window",
        _ => "unknown",
    }
    .to_owned()
}
