//! Scoped UI Automation observations and default actions.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use vanora_protocol::computer_use::{
    AccessibilityNode, AccessibilityTree, Delivery, ErrorCode, Failure, Scope,
};
use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, HWND, POINT, RECT},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::{
            Accessibility::{
                CUIAutomation8, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationElement,
                IUIAutomationInvokePattern, IUIAutomationTreeWalker, TreeScope_Element,
                UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID,
                UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId,
                UIA_DocumentControlTypeId, UIA_E_ELEMENTNOTAVAILABLE, UIA_E_TIMEOUT,
                UIA_EditControlTypeId, UIA_GroupControlTypeId, UIA_HyperlinkControlTypeId,
                UIA_ImageControlTypeId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
                UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId, UIA_ListControlTypeId,
                UIA_ListItemControlTypeId, UIA_MenuControlTypeId, UIA_MenuItemControlTypeId,
                UIA_NativeWindowHandlePropertyId, UIA_PaneControlTypeId, UIA_ProcessIdPropertyId,
                UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId, UIA_SliderControlTypeId,
                UIA_SpinnerControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId,
                UIA_TableControlTypeId, UIA_TextControlTypeId, UIA_ToolBarControlTypeId,
                UIA_TreeControlTypeId, UIA_TreeItemControlTypeId, UIA_WindowControlTypeId,
            },
            WindowsAndMessaging::{
                ES_PASSWORD, GA_ROOT, GWL_STYLE, GetAncestor, GetClassNameW, GetForegroundWindow,
                GetWindowLongW, GetWindowThreadProcessId, WindowFromPoint,
            },
        },
    },
    core::{Error as WindowsError, Result as WindowsResult},
};

use super::{PhysicalPixels, Source, Target, WindowIdentity, WindowsDesktop, window_identity};
use crate::{AccessibilitySnapshot, BackendInputFailure, Geometry, TargetKind};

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
    observe(desktop, target, cancelled, false).map(|(tree, _)| tree)
}

pub(super) fn snapshot(
    desktop: &mut WindowsDesktop,
    target: &Target,
    cancelled: &AtomicBool,
) -> Result<AccessibilitySnapshot, Failure> {
    desktop.accessibility = None;
    let (tree, snapshot) = observe(desktop, target, cancelled, action_allowed(desktop, target))?;
    let invokable_nodes = snapshot.as_ref().map_or_else(Vec::new, |snapshot| {
        snapshot.nodes.iter().map(|node| node.index).collect()
    });
    desktop.accessibility = snapshot;
    Ok(AccessibilitySnapshot {
        tree,
        invokable_nodes,
    })
}

pub(super) struct Snapshot {
    target_id: String,
    window: SelectedWindow,
    root: IUIAutomationElement,
    nodes: Vec<ActionNode>,
    // The apartment is in Client and must outlive the retained elements above.
    client: Client,
}

struct ActionNode {
    index: usize,
    ancestors: Vec<IUIAutomationElement>,
    element: IUIAutomationElement,
    metadata: VisibleNode,
    anchor: (HWND, WindowIdentity),
    name: String,
}

pub(super) fn invoke(
    desktop: &mut WindowsDesktop,
    target: &Target,
    node_index: usize,
    cancelled: &AtomicBool,
) -> Result<(), BackendInputFailure> {
    // Each snapshot is consumed before any dispatch or error exit.
    let snapshot = desktop
        .accessibility
        .take()
        .ok_or_else(|| not_sent(target_changed()))?;
    let deadline = Instant::now() + READ_TIMEOUT;
    let _pixels = PhysicalPixels::enter().map_err(|_| not_sent(unavailable()))?;
    let node = snapshot
        .nodes
        .iter()
        .find(|node| node.index == node_index)
        .ok_or_else(|| not_sent(target_changed()))?;
    let pattern = snapshot
        .invoke_pattern(desktop, target, node, cancelled, deadline)
        .map_err(not_sent)?;
    if SelectedWindow::resolve(desktop, target).map_err(not_sent)? != snapshot.window {
        return Err(not_sent(target_changed()));
    }
    check_read(desktop, cancelled, deadline).map_err(not_sent)?;
    if !visible_action_point(snapshot.window.handle, node.metadata.bounds) {
        return Err(not_sent(target_changed()));
    }
    // Entering the provider call is the dispatch boundary. It can perform the action
    // and then fail or time out, so there is no fallback or automatic retry.
    unsafe { pattern.Invoke() }.map_err(|_| BackendInputFailure {
        error: Failure::new(
            ErrorCode::DeliveryUnknown,
            "Windows could not confirm the accessibility action.",
        ),
        delivery: Delivery::Unknown,
    })
}

impl Snapshot {
    fn invoke_pattern(
        &self,
        desktop: &WindowsDesktop,
        target: &Target,
        node: &ActionNode,
        cancelled: &AtomicBool,
        deadline: Instant,
    ) -> Result<IUIAutomationInvokePattern, Failure> {
        check_read(desktop, cancelled, deadline)?;
        if !action_allowed(desktop, target) {
            return Err(Failure::new(
                ErrorCode::PermissionDenied,
                "Windows accessibility input is not authorized for this target.",
            ));
        }
        if desktop.held_input.has_pending_releases() {
            return Err(Failure::new(
                ErrorCode::TargetUnsafe,
                "Windows did not confirm release of previous input.",
            ));
        }
        if self.target_id != target.id
            || SelectedWindow::resolve(desktop, target)? != self.window
            || !foreground_root(self.window.handle)
        {
            return Err(target_changed());
        }
        let root = self.window.element(&self.client)?;
        if !self.client.same_element(&root, &self.root)? {
            return Err(target_changed());
        }
        let current = unsafe { node.element.BuildUpdatedCache(&self.client.metadata) }
            .map_err(provider_failure)?;
        if !self.client.same_element(&current, &node.element)? {
            return Err(target_changed());
        }
        let mut path = vec![current];
        // Re-read this element's actual ancestry, rather than resolving by traversal
        // index or label after another application's structure has changed.
        for observed_parent in node.ancestors.iter().rev() {
            check_read(desktop, cancelled, deadline)?;
            let parent = unsafe {
                self.client
                    .walker
                    .GetParentElementBuildCache(path.last().unwrap(), &self.client.metadata)
            }
            .map_err(provider_failure)?;
            if !self.client.same_element(&parent, observed_parent)? {
                return Err(target_changed());
            }
            path.push(parent);
        }
        if !self.client.same_element(path.last().unwrap(), &root)? {
            return Err(target_changed());
        }
        let mut clip = self.window.bounds;
        let mut owner = self.window.identity.pid;
        for (index, element) in path.iter().enumerate().rev() {
            check_read(desktop, cancelled, deadline)?;
            let metadata = visible_metadata(element, self.window.handle, owner, clip)
                .map_err(provider_failure)?
                .ok_or_else(target_changed)?;
            if editable_role(metadata.role)
                || !unsafe { element.CachedIsEnabled() }
                    .map_err(provider_failure)?
                    .as_bool()
            {
                return Err(target_changed());
            }
            if index == 0
                && (metadata != node.metadata
                    || metadata.bounds != metadata.clipped
                    || metadata.role == UIA_DocumentControlTypeId)
            {
                return Err(target_changed());
            }
            owner = metadata.pid;
            clip = metadata.clipped;
        }
        if native_anchor(&path)? != node.anchor {
            return Err(target_changed());
        }
        check_read(desktop, cancelled, deadline)?;
        let pattern = invoke_pattern(&path[0]).map_err(provider_failure)?;
        check_read(desktop, cancelled, deadline)?;
        let name = unsafe { path[0].CurrentName() }.map_err(provider_failure)?;
        if name.len() > MAX_STRING_UNITS
            || safe_string(&name).as_deref() != Some(node.name.as_str())
        {
            return Err(target_changed());
        }
        Ok(pattern)
    }
}

#[derive(Clone, Copy, PartialEq)]
struct SelectedWindow {
    source: Source,
    source_geometry: Geometry,
    handle: HWND,
    identity: WindowIdentity,
    bounds: RECT,
}

impl SelectedWindow {
    fn resolve(desktop: &WindowsDesktop, target: &Target) -> Result<Self, Failure> {
        let listed;
        let native = if let Some(picked) = &desktop.picked {
            picked
                .native_target(target)
                .map_err(|_| target_changed())?
                .ok_or_else(unavailable)?
        } else {
            listed = desktop
                .target_ids
                .resolve(target)
                .map_err(|_| target_changed())?;
            &listed
        };
        let source = Source::resolve(native).map_err(|_| target_changed())?;
        let source_geometry = source.geometry().map_err(|_| target_changed())?;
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
        let bounds = geometry_rect(window.geometry().map_err(|_| target_changed())?)
            .ok_or_else(target_changed)?;
        if matches!(source, Source::Display(_))
            && geometry_rect(source_geometry).and_then(|display| intersection(display, bounds))
                != Some(bounds)
        {
            return Err(no_window_in_display());
        }
        Ok(Self {
            source,
            source_geometry,
            handle,
            identity,
            bounds,
        })
    }

    fn element(&self, client: &Client) -> Result<IUIAutomationElement, Failure> {
        let root = unsafe {
            client
                .automation
                .ElementFromHandleBuildCache(self.handle, &client.metadata)
        }
        .map_err(provider_failure)?;
        let handle = unsafe { root.CachedNativeWindowHandle() }.map_err(provider_failure)?;
        let pid = unsafe { root.CachedProcessId() }.map_err(provider_failure)?;
        if handle != self.handle || u32::try_from(pid).ok() != Some(self.identity.pid) {
            return Err(target_changed());
        }
        Ok(root)
    }
}

fn observe(
    desktop: &WindowsDesktop,
    target: &Target,
    cancelled: &AtomicBool,
    interactive: bool,
) -> Result<(AccessibilityTree, Option<Snapshot>), Failure> {
    let deadline = Instant::now() + READ_TIMEOUT;
    check_authorization(desktop, cancelled)?;
    let _pixels = PhysicalPixels::enter().map_err(|_| unavailable())?;
    let window = SelectedWindow::resolve(desktop, target)?;
    let interactive = interactive && foreground_root(window.handle);
    let client = Client::new(interactive).map_err(provider_failure)?;
    let root = window.element(&client)?;
    let (tree, mut nodes) = {
        let mut reader = Reader {
            client: &client,
            handle: window.handle,
            deadline: deadline - RECHECK_BUDGET,
            cancelled,
            visits: 0,
            tree: AccessibilityTree {
                nodes: Vec::new(),
                truncated: false,
            },
            action_nodes: Vec::new(),
            ancestors: Vec::new(),
            interactive,
        };
        reader.visit(&root, window.identity.pid, 0, window.bounds, interactive);
        (reader.tree, reader.action_nodes)
    };
    check_read(desktop, cancelled, deadline)?;
    let current = window.element(&client)?;
    if !client.same_element(&root, &current)? || SelectedWindow::resolve(desktop, target)? != window
    {
        return Err(target_changed());
    }
    nodes.retain(|node| visible_action_point(window.handle, node.metadata.bounds));
    check_read(desktop, cancelled, deadline)?;
    if tree.nodes.is_empty() {
        return Err(unavailable());
    }
    let snapshot = if nodes.is_empty() {
        None
    } else {
        Some(Snapshot {
            target_id: target.id.clone(),
            window,
            root,
            nodes,
            client,
        })
    };
    Ok((tree, snapshot))
}

struct Client {
    automation: IUIAutomation2,
    walker: IUIAutomationTreeWalker,
    metadata: IUIAutomationCacheRequest,
    _apartment: Apartment,
}

impl Client {
    fn new(interactive: bool) -> WindowsResult<Self> {
        let apartment = Apartment::enter()?;
        let automation: IUIAutomation2 =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)? };
        // Bound each provider request independently of the whole traversal budget.
        unsafe {
            automation.SetConnectionTimeout(CALL_TIMEOUT_MS)?;
            automation.SetTransactionTimeout(CALL_TIMEOUT_MS)?;
        }
        let metadata = metadata_cache(&automation)?;
        if interactive {
            unsafe { metadata.AddProperty(UIA_IsEnabledPropertyId)? };
        }
        let walker = unsafe { automation.ControlViewWalker()? };
        Ok(Self {
            automation,
            walker,
            metadata,
            _apartment: apartment,
        })
    }

    fn same_element(
        &self,
        left: &IUIAutomationElement,
        right: &IUIAutomationElement,
    ) -> Result<bool, Failure> {
        unsafe { self.automation.CompareElements(left, right) }
            .map(|same| same.as_bool())
            .map_err(provider_failure)
    }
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
    client: &'a Client,
    handle: HWND,
    deadline: Instant,
    cancelled: &'a AtomicBool,
    visits: usize,
    tree: AccessibilityTree,
    action_nodes: Vec<ActionNode>,
    ancestors: Vec<IUIAutomationElement>,
    interactive: bool,
}

impl Reader<'_> {
    fn has_time(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire) && Instant::now() < self.deadline
    }

    fn visit(
        &mut self,
        element: &IUIAutomationElement,
        owner: u32,
        depth: u32,
        clip: RECT,
        allow_actions: bool,
    ) {
        self.visits += 1;
        let Some(metadata) = self
            .note_result(visible_metadata(element, self.handle, owner, clip))
            .flatten()
        else {
            return;
        };
        let VisibleNode {
            role,
            pid,
            bounds,
            clipped,
            ..
        } = metadata;
        let raw_name = if bounds == clipped && role != UIA_EditControlTypeId && self.has_time() {
            self.note_result(unsafe { element.CurrentName() })
        } else {
            None
        };
        let name = raw_name.as_deref().and_then(safe_string);
        // A truncated name cannot distinguish retitled controls with the same prefix.
        let action_name = raw_name
            .as_deref()
            .filter(|name| name.len() <= MAX_STRING_UNITS)
            .and(name.as_ref());
        let allow_actions = allow_actions
            && !editable_role(role)
            && unsafe { element.CachedIsEnabled() }.is_ok_and(|enabled| enabled.as_bool());
        if allow_actions
            && depth != 0
            && role != UIA_DocumentControlTypeId
            && bounds == clipped
            && self.has_time()
            && let Some(name) = action_name
            && visible_action_point(self.handle, bounds)
            && let Ok(anchor) =
                native_anchor(std::iter::once(element).chain(self.ancestors.iter().rev()))
            && invoke_pattern(element).is_ok()
        {
            self.action_nodes.push(ActionNode {
                index: self.tree.nodes.len(),
                ancestors: self.ancestors.clone(),
                element: element.clone(),
                metadata,
                anchor,
                name: name.clone(),
            });
        }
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
        if self.interactive {
            self.ancestors.push(element.clone());
        }
        for count in 0..=MAX_CHILDREN {
            if self.visits >= MAX_NODES || !self.has_time() {
                self.tree.truncated = true;
                break;
            }
            let child = unsafe {
                match &previous {
                    None => self
                        .client
                        .walker
                        .GetFirstChildElementBuildCache(element, &self.client.metadata),
                    Some(sibling) => self
                        .client
                        .walker
                        .GetNextSiblingElementBuildCache(sibling, &self.client.metadata),
                }
            };
            let Some(child) = self.note_result(child) else {
                break;
            };
            if depth >= MAX_DEPTH || count == MAX_CHILDREN {
                self.tree.truncated = true;
                break;
            }
            self.visit(&child, pid, depth + 1, clipped, allow_actions);
            previous = Some(child);
        }
        if self.interactive {
            self.ancestors.pop();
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

#[derive(Clone, Copy, PartialEq)]
struct VisibleNode {
    role: UIA_CONTROLTYPE_ID,
    handle: HWND,
    pid: u32,
    bounds: RECT,
    clipped: RECT,
}

fn visible_metadata(
    element: &IUIAutomationElement,
    root: HWND,
    owner: u32,
    clip: RECT,
) -> WindowsResult<Option<VisibleNode>> {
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
    Ok(Some(VisibleNode {
        role,
        pid,
        handle,
        bounds,
        clipped,
    }))
}

fn action_allowed(desktop: &WindowsDesktop, target: &Target) -> bool {
    match desktop.action_scope.as_ref() {
        Some(Scope::TestDesktop) => true,
        Some(Scope::Display { target_id }) => {
            target.kind == TargetKind::Display && target.id == *target_id
        }
        Some(Scope::Target { target_id }) => {
            target.kind == TargetKind::Window && target.id == *target_id
        }
        None => false,
    }
}

fn foreground_root(root: HWND) -> bool {
    let foreground = unsafe { GetForegroundWindow() };
    !foreground.0.is_null() && unsafe { GetAncestor(foreground, GA_ROOT) } == root
}

fn visible_action_point(root: HWND, bounds: RECT) -> bool {
    if !foreground_root(root) || bounds.left >= bounds.right || bounds.top >= bounds.bottom {
        return false;
    }
    // Native screen coordinates can be negative on an adjacent monitor.
    let center = POINT {
        x: bounds.left.midpoint(bounds.right - 1),
        y: bounds.top.midpoint(bounds.bottom - 1),
    };
    unsafe { GetAncestor(WindowFromPoint(center), GA_ROOT) == root }
}

fn editable_role(role: UIA_CONTROLTYPE_ID) -> bool {
    [
        UIA_EditControlTypeId,
        UIA_ComboBoxControlTypeId,
        UIA_SpinnerControlTypeId,
    ]
    .contains(&role)
}

fn invoke_pattern(element: &IUIAutomationElement) -> WindowsResult<IUIAutomationInvokePattern> {
    unsafe { element.GetCurrentPatternAs(UIA_InvokePatternId) }
}

fn native_anchor<'a>(
    path: impl IntoIterator<Item = &'a IUIAutomationElement>,
) -> Result<(HWND, WindowIdentity), Failure> {
    for element in path {
        let handle = unsafe { element.CachedNativeWindowHandle() }.map_err(provider_failure)?;
        if !handle.0.is_null() {
            let identity = window_identity(handle).map_err(|_| target_changed())?;
            return Ok((handle, identity));
        }
    }
    Err(target_changed())
}

fn not_sent(error: Failure) -> BackendInputFailure {
    BackendInputFailure {
        error,
        delivery: Delivery::NotSent,
    }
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
    desktop.validate_desktop().map_err(|_| {
        Failure::new(
            ErrorCode::SessionClosed,
            "Windows desktop authorization ended.",
        )
    })
}

fn check_read(
    desktop: &WindowsDesktop,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<(), Failure> {
    check_authorization(desktop, cancelled)?;
    if Instant::now() >= deadline {
        return Err(read_timeout());
    }
    Ok(())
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
