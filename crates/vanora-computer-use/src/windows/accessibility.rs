//! Read visible UI Automation metadata within the authorized Windows source.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use vanora_protocol::computer_use::{AccessibilityNode, AccessibilityTree, ErrorCode, Failure};
use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, HWND, RECT},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::{
            Accessibility::{
                CUIAutomation8, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationElement,
                IUIAutomationTreeWalker, TreeScope_Element, UIA_BoundingRectanglePropertyId,
                UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID, UIA_CheckBoxControlTypeId,
                UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId, UIA_DocumentControlTypeId,
                UIA_E_ELEMENTNOTAVAILABLE, UIA_E_TIMEOUT, UIA_EditControlTypeId,
                UIA_GroupControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId,
                UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId, UIA_ListControlTypeId,
                UIA_ListItemControlTypeId, UIA_MenuControlTypeId, UIA_MenuItemControlTypeId,
                UIA_NativeWindowHandlePropertyId, UIA_PaneControlTypeId, UIA_ProcessIdPropertyId,
                UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId, UIA_SliderControlTypeId,
                UIA_TabControlTypeId, UIA_TabItemControlTypeId, UIA_TableControlTypeId,
                UIA_TextControlTypeId, UIA_ToolBarControlTypeId, UIA_TreeControlTypeId,
                UIA_TreeItemControlTypeId, UIA_WindowControlTypeId,
            },
            WindowsAndMessaging::{
                ES_PASSWORD, GA_ROOT, GWL_STYLE, GetAncestor, GetClassNameW, GetForegroundWindow,
                GetWindowLongW, GetWindowThreadProcessId,
            },
        },
    },
    core::{Error as WindowsError, Result as WindowsResult},
};

use super::{PhysicalPixels, Source, Target, WindowsDesktop, session_watch, window_identity};
use crate::Geometry;

const CALL_TIMEOUT_MS: u32 = 120;
const READ_TIMEOUT: Duration = Duration::from_millis(2200);
const RECHECK_BUDGET: Duration = Duration::from_millis(400);
const MAX_NODES: usize = 128;
const MAX_DEPTH: u32 = 12;
const MAX_CHILDREN: usize = 32;
const MAX_STRING_UNITS: usize = 256;

pub(super) fn read(
    desktop: &WindowsDesktop,
    target: &Target,
    cancelled: &AtomicBool,
) -> Result<AccessibilityTree, Failure> {
    let deadline = Instant::now() + READ_TIMEOUT;
    check_authorization(desktop, cancelled)?;
    let _pixels = PhysicalPixels::enter().map_err(|_| unavailable())?;
    let target = desktop
        .target_ids
        .resolve(target)
        .map_err(|_| target_changed())?;
    let source = Source::resolve(&target).map_err(|_| target_changed())?;
    let source_geometry = source.geometry().map_err(|_| target_changed())?;
    let from_display = matches!(source, Source::Display(_));
    let (handle, identity) = match source {
        Source::Window { handle, identity } => (handle, identity),
        Source::Display(_) => {
            let handle = unsafe { GetForegroundWindow() };
            if handle.0.is_null() {
                return Err(no_window_in_display());
            }
            let identity = window_identity(handle).map_err(|_| no_window_in_display())?;
            (handle, identity)
        }
    };
    let window = Source::Window { handle, identity };
    let window_geometry = window.geometry().map_err(|_| target_changed())?;
    let bounds = geometry_rect(window_geometry).ok_or_else(target_changed)?;
    if from_display
        && geometry_rect(source_geometry).and_then(|display| intersection(display, bounds))
            != Some(bounds)
    {
        return Err(no_window_in_display());
    }

    let _apartment = Apartment::enter().map_err(provider_failure)?;
    let automation: IUIAutomation2 =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
            .map_err(provider_failure)?;
    // Bound each provider request independently of the whole traversal budget.
    unsafe {
        automation
            .SetConnectionTimeout(CALL_TIMEOUT_MS)
            .map_err(provider_failure)?;
        automation
            .SetTransactionTimeout(CALL_TIMEOUT_MS)
            .map_err(provider_failure)?;
    }
    let metadata = metadata_cache(&automation).map_err(provider_failure)?;
    let root = unsafe { automation.ElementFromHandleBuildCache(handle, &metadata) }
        .map_err(provider_failure)?;
    let root_handle = unsafe { root.CachedNativeWindowHandle() }.map_err(provider_failure)?;
    let root_pid = unsafe { root.CachedProcessId() }.map_err(provider_failure)?;
    if root_handle != handle || u32::try_from(root_pid).ok() != Some(identity.pid) {
        return Err(target_changed());
    }
    let mut reader = Reader {
        walker: unsafe { automation.ControlViewWalker() }.map_err(provider_failure)?,
        metadata,
        handle,
        deadline: deadline - RECHECK_BUDGET,
        cancelled,
        visits: 0,
        tree: AccessibilityTree {
            nodes: Vec::new(),
            truncated: false,
        },
    };
    reader.visit(&root, identity.pid, 0, bounds);

    check_authorization(desktop, cancelled)?;
    if Instant::now() >= deadline {
        return Err(read_timeout());
    }
    let current = unsafe { automation.ElementFromHandle(handle) }.map_err(provider_failure)?;
    let same_element =
        unsafe { automation.CompareElements(&root, &current) }.map_err(provider_failure)?;
    if !same_element.as_bool()
        || source.geometry().ok() != Some(source_geometry)
        || window.geometry().ok() != Some(window_geometry)
        || (from_display && unsafe { GetForegroundWindow() } != handle)
    {
        return Err(target_changed());
    }
    check_authorization(desktop, cancelled)?;
    if Instant::now() >= deadline {
        return Err(read_timeout());
    }
    if reader.tree.nodes.is_empty() {
        return Err(unavailable());
    }
    Ok(reader.tree)
}

struct Apartment;

impl Apartment {
    fn enter() -> WindowsResult<Self> {
        // The desktop worker owns no windows and keeps the UIA objects on this MTA thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn metadata_cache(automation: &IUIAutomation2) -> WindowsResult<IUIAutomationCacheRequest> {
    let cache = unsafe { automation.CreateCacheRequest()? };
    unsafe { cache.SetTreeScope(TreeScope_Element)? };
    // Fetch only scope and privacy metadata until the node is safe to read.
    for property in [
        UIA_ProcessIdPropertyId,
        UIA_NativeWindowHandlePropertyId,
        UIA_IsPasswordPropertyId,
        UIA_IsOffscreenPropertyId,
        UIA_BoundingRectanglePropertyId,
        UIA_ControlTypePropertyId,
    ] {
        unsafe { cache.AddProperty(property)? };
    }
    Ok(cache)
}

struct Reader<'a> {
    walker: IUIAutomationTreeWalker,
    metadata: IUIAutomationCacheRequest,
    handle: HWND,
    deadline: Instant,
    cancelled: &'a AtomicBool,
    visits: usize,
    tree: AccessibilityTree,
}

impl Reader<'_> {
    fn has_time(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire) && Instant::now() < self.deadline
    }

    fn visit(&mut self, element: &IUIAutomationElement, owner: u32, depth: u32, clip: RECT) {
        self.visits += 1;
        let Some(node) = self.note_result(visible_metadata(element, self.handle, owner, clip))
        else {
            return;
        };
        let Some((role, pid, bounds, clipped)) = node else {
            return;
        };
        let name = if bounds == clipped && role != UIA_EditControlTypeId && self.has_time() {
            self.note_result(unsafe { element.CurrentName() })
                .and_then(|name| safe_string(&name))
        } else {
            None
        };
        let (label, text) = if role == UIA_TextControlTypeId {
            (None, name)
        } else {
            (name, None)
        };
        self.tree.nodes.push(AccessibilityNode {
            depth,
            role: role_name(role).to_owned(),
            label,
            text,
        });

        let mut previous = None;
        for count in 0..=MAX_CHILDREN {
            if self.visits >= MAX_NODES || !self.has_time() {
                self.tree.truncated = true;
                break;
            }
            let child = unsafe {
                match &previous {
                    None => self
                        .walker
                        .GetFirstChildElementBuildCache(element, &self.metadata),
                    Some(sibling) => self
                        .walker
                        .GetNextSiblingElementBuildCache(sibling, &self.metadata),
                }
            };
            let Some(child) = self.note_result(child) else {
                break;
            };
            if depth >= MAX_DEPTH || count == MAX_CHILDREN {
                self.tree.truncated = true;
                break;
            }
            self.visit(&child, pid, depth + 1, clipped);
            previous = Some(child);
        }
    }

    fn note_result<T>(&mut self, result: WindowsResult<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            // An empty optional COM interface is represented by windows-core as an error with S_OK.
            Err(error) if error.code().0 == 0 => None,
            Err(_) => {
                self.tree.truncated = true;
                None
            }
        }
    }
}

fn visible_metadata(
    element: &IUIAutomationElement,
    root: HWND,
    owner: u32,
    clip: RECT,
) -> WindowsResult<Option<(UIA_CONTROLTYPE_ID, u32, RECT, RECT)>> {
    if unsafe { element.CachedIsPassword()?.as_bool() || element.CachedIsOffscreen()?.as_bool() } {
        return Ok(None);
    }
    let Ok(pid) = u32::try_from(unsafe { element.CachedProcessId()? }) else {
        return Ok(None);
    };
    let handle = unsafe { element.CachedNativeWindowHandle()? };
    if !belongs_to_window(handle, root, owner, pid) {
        return Ok(None);
    }
    let bounds = unsafe { element.CachedBoundingRectangle()? };
    // UIA can include invisible resize borders around the captured window.
    // Clip descendants to the capture instead of treating those borders as visible.
    let Some(clipped) = intersection(clip, bounds) else {
        return Ok(None);
    };
    let role = unsafe { element.CachedControlType()? };
    Ok(Some((role, pid, bounds, clipped)))
}

fn belongs_to_window(handle: HWND, root: HWND, owner: u32, pid: u32) -> bool {
    if handle.0.is_null() {
        // Virtual controls inherit the PID of their nearest verified native ancestor.
        return pid != 0 && pid == owner;
    }
    let mut native_pid = 0;
    if unsafe { GetAncestor(handle, GA_ROOT) } != root
        || unsafe { GetWindowThreadProcessId(handle, Some(&mut native_pid)) } == 0
        || pid != native_pid
    {
        return false;
    }
    // Also honor the classic Win32 password style when an element has its own HWND.
    let mut class = [0; 32];
    let length = unsafe { GetClassNameW(handle, &mut class) };
    length > 0
        && !(String::from_utf16_lossy(&class[..length as usize]).eq_ignore_ascii_case("edit")
            && unsafe { GetWindowLongW(handle, GWL_STYLE) } & ES_PASSWORD != 0)
}

fn geometry_rect(geometry: Geometry) -> Option<RECT> {
    Some(RECT {
        left: geometry.x,
        top: geometry.y,
        right: geometry.x.checked_add(geometry.width.try_into().ok()?)?,
        bottom: geometry.y.checked_add(geometry.height.try_into().ok()?)?,
    })
}

fn intersection(first: RECT, second: RECT) -> Option<RECT> {
    let result = RECT {
        left: first.left.max(second.left),
        top: first.top.max(second.top),
        right: first.right.min(second.right),
        bottom: first.bottom.min(second.bottom),
    };
    (result.left < result.right && result.top < result.bottom).then_some(result)
}

fn safe_string(name: &[u16]) -> Option<String> {
    let mut end = name.len().min(MAX_STRING_UNITS);
    if name.len() > end && (0xd800..=0xdbff).contains(&name[end - 1]) {
        end -= 1;
    }
    let cleaned: String = String::from_utf16_lossy(&name[..end])
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

#[allow(non_upper_case_globals)] // Use the Windows SDK's UIA control type names.
fn role_name(role: UIA_CONTROLTYPE_ID) -> &'static str {
    match role {
        UIA_ButtonControlTypeId => "button",
        UIA_CheckBoxControlTypeId => "checkbox",
        UIA_ComboBoxControlTypeId => "combobox",
        UIA_DocumentControlTypeId => "document",
        UIA_EditControlTypeId => "edit",
        UIA_GroupControlTypeId => "group",
        UIA_HyperlinkControlTypeId => "link",
        UIA_ImageControlTypeId => "image",
        UIA_ListControlTypeId => "list",
        UIA_ListItemControlTypeId => "list_item",
        UIA_MenuControlTypeId => "menu",
        UIA_MenuItemControlTypeId => "menu_item",
        UIA_PaneControlTypeId => "pane",
        UIA_RadioButtonControlTypeId => "radio_button",
        UIA_ScrollBarControlTypeId => "scroll_bar",
        UIA_SliderControlTypeId => "slider",
        UIA_TabControlTypeId => "tab_list",
        UIA_TabItemControlTypeId => "tab",
        UIA_TableControlTypeId => "table",
        UIA_TextControlTypeId => "text",
        UIA_ToolBarControlTypeId => "toolbar",
        UIA_TreeControlTypeId => "tree",
        UIA_TreeItemControlTypeId => "tree_item",
        UIA_WindowControlTypeId => "window",
        _ => "custom",
    }
}

fn check_authorization(desktop: &WindowsDesktop, cancelled: &AtomicBool) -> Result<(), Failure> {
    if cancelled.load(Ordering::Acquire) {
        return Err(Failure::new(
            ErrorCode::Cancelled,
            "Accessibility observation was cancelled.",
        ));
    }
    session_watch::validate(desktop.session_watch.as_ref()).map_err(|_| {
        Failure::new(
            ErrorCode::SessionClosed,
            "Windows desktop authorization ended.",
        )
    })
}

fn provider_failure(error: WindowsError) -> Failure {
    let code = error.code();
    if code == E_ACCESSDENIED {
        Failure::new(
            ErrorCode::PermissionDenied,
            "Windows denied access to the selected window's accessibility data.",
        )
    } else if code.0 as u32 == UIA_E_ELEMENTNOTAVAILABLE {
        target_changed()
    } else if code.0 as u32 == UIA_E_TIMEOUT {
        read_timeout()
    } else {
        unavailable()
    }
}

fn target_changed() -> Failure {
    Failure::new(
        ErrorCode::TargetChanged,
        "The selected Windows source changed during the accessibility read.",
    )
}

fn no_window_in_display() -> Failure {
    Failure::new(
        ErrorCode::CapabilityUnavailable,
        "No foreground window is fully inside the selected Windows display.",
    )
}

fn unavailable() -> Failure {
    Failure::new(
        ErrorCode::CapabilityUnavailable,
        "No visible accessibility data was available for the selected Windows window.",
    )
}

fn read_timeout() -> Failure {
    Failure::new(
        ErrorCode::CapabilityUnavailable,
        "The Windows accessibility read timed out.",
    )
}
