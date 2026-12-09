//! AT-SPI observations and default actions bound to an X11 client window.

mod action;

pub(super) use action::LiveSnapshot;

use std::{
    collections::HashSet,
    env,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use crate::protocol::computer_use::{AccessibilityNode, AccessibilityTree, ErrorCode, Failure};
use anyhow::{Result, bail, ensure};
use x11rb::{
    connection::RequestConnection,
    protocol::{res, xproto::ConnectionExt as _},
};
use zbus::{
    Address, Connection, Proxy,
    address::{Transport, transport::UnixSocket},
    fdo::DBusProxy,
    names::BusName,
    proxy::{Builder, CacheProperties},
    zvariant::OwnedObjectPath,
};

use super::{AtomEnum, Geometry, Target, TargetKind, Window, X11Backend};
use crate::desktop::AccessibilitySnapshot;

pub(super) const BUS_ENV: &str = "VANORA_COMPUTER_USE_X11_A11Y_BUS";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const MAX_NODES: usize = 128;
const MAX_DEPTH: u32 = 12;
const MAX_TOP_LEVEL: usize = 128;
const MAX_APPLICATIONS: usize = 256;
const MAX_FIELD_BYTES: usize = 512;
const MAX_TEXT_CHARS: i32 = 512;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

const ROLE_DIALOG: u32 = 16;
const ROLE_FRAME: u32 = 23;
const ROLE_LABEL: u32 = 29;
const ROLE_PASSWORD_TEXT: u32 = 40;
const ROLE_TEXT: u32 = 61;
const ROLE_WINDOW: u32 = 69;
const ROLE_PARAGRAPH: u32 = 73;
const ROLE_STATIC: u32 = 116;

const STATE_DEFUNCT: u32 = 1 << 6;
const STATE_EDITABLE: u32 = 1 << 7;
const STATE_SHOWING: u32 = 1 << 25;
const STATE_VISIBLE: u32 = 1 << 30;

type Object = (String, OwnedObjectPath);
type Bounds = (i32, i32, i32, i32);

#[derive(Clone, PartialEq, Eq)]
struct WindowIdentity {
    xid: Window,
    owner_pid: u32,
    title: String,
    geometry: Geometry,
}

impl X11Backend {
    pub(super) fn read_accessibility(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilityTree, Failure> {
        self.accessibility_from_address(target, cancelled, configured_address()?)
    }

    pub(super) fn read_interactive_accessibility(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilitySnapshot, Failure> {
        self.capture_accessibility(target, cancelled, configured_address()?, true)
    }

    pub(super) fn accessibility_from_address(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
        address: Address,
    ) -> Result<AccessibilityTree, Failure> {
        Ok(self
            .capture_accessibility(target, cancelled, address, false)?
            .tree)
    }

    pub(super) fn capture_accessibility(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
        address: Address,
        interactive: bool,
    ) -> Result<AccessibilitySnapshot, Failure> {
        self.semantic_snapshot = None;
        if target.kind != TargetKind::Window {
            return Err(unavailable(
                "Select a window before reading X11 accessibility.",
            ));
        }
        let before = self.accessible_identity(target)?;
        let interactive = interactive && self.check_focus(before.xid).is_ok();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| unavailable("Could not start the X11 accessibility reader."))?;
        let (tree, mut semantic) = runtime.block_on(async {
            tokio::select! {
                biased;
                _ = wait_for_cancel(cancelled) => Err(Failure::new(
                    ErrorCode::Cancelled, "X11 accessibility observation was cancelled."
                )),
                result = read_tree(address, &before, interactive) => {
                    result.map_err(|_| unavailable(
                        "Could not verify and read the selected window's AT-SPI tree."
                    ))
                }
            }
        })?;
        if self.accessible_identity(target)? != before {
            return Err(Failure::new(
                ErrorCode::TargetChanged,
                "The X11 window changed during accessibility observation.",
            ));
        }
        let invokable_nodes = semantic.as_mut().map_or_else(Vec::new, |snapshot| {
            snapshot.retain_current_buttons(self);
            snapshot.indices()
        });
        if !invokable_nodes.is_empty() {
            self.semantic_snapshot = semantic;
        }
        Ok(AccessibilitySnapshot {
            tree,
            invokable_nodes,
        })
    }

    fn accessible_identity(&mut self, target: &Target) -> Result<WindowIdentity, Failure> {
        let changed = || Failure::new(ErrorCode::TargetChanged, "The X11 window is unavailable.");
        let (xid, revision) = self.resolve(target).map_err(|_| changed())?;
        let (clients, complete) = self.client_list().map_err(|_| changed())?;
        if !complete {
            return Err(unavailable(
                "Too many X11 clients to verify the selected window.",
            ));
        }
        if !clients.contains(&xid) || self.viewable(xid).is_err() {
            return Err(changed());
        }
        let (geometry, _) = self.geometry(xid, revision).map_err(|_| changed())?;
        let title = self
            .accessible_title(xid)
            .map_err(|_| unavailable("The X11 window has no verifiable title."))?;
        let owner_pid = self
            .accessible_owner(xid)
            .map_err(|_| unavailable("The X11 server did not identify the local window owner."))?;
        // The AT-SPI app may expose only one of two indistinguishable X11 windows.
        for candidate in clients.into_iter().filter(|candidate| *candidate != xid) {
            if self.viewable(candidate).is_err()
                || !self
                    .geometry(candidate, revision)
                    .is_ok_and(|(rect, _)| rect == geometry)
                || !self
                    .accessible_title(candidate)
                    .is_ok_and(|name| name == title)
            {
                continue;
            }
            let candidate_pid = self
                .accessible_owner(candidate)
                .map_err(|_| unavailable("Could not identify another matching X11 window."))?;
            if candidate_pid == owner_pid {
                return Err(Failure::new(
                    ErrorCode::TargetUnsafe,
                    "The selected X11 window cannot be distinguished from a sibling window.",
                ));
            }
        }
        Ok(WindowIdentity {
            xid,
            owner_pid,
            title,
            geometry,
        })
    }

    fn accessible_owner(&self, xid: Window) -> Result<u32> {
        let connection = &self.connection;
        ensure!(
            connection
                .extension_information(res::X11_EXTENSION_NAME)?
                .is_some()
        );
        let version = res::query_version(connection, 1, 2)?.reply()?;
        ensure!((version.server_major, version.server_minor) >= (1, 2));
        let ids = res::query_client_ids(
            connection,
            &[res::ClientIdSpec {
                client: xid,
                mask: res::ClientIdMask::LOCAL_CLIENT_PID,
            }],
        )?
        .reply()?
        .ids;
        let [identity] = ids.as_slice() else {
            bail!("missing XRes client identity")
        };
        let [pid] = identity.value.as_slice() else {
            bail!("invalid XRes client PID")
        };
        ensure!(identity.spec.mask == res::ClientIdMask::LOCAL_CLIENT_PID);
        if identity.spec.client != xid {
            // Xorg replies with the owning client's resource base for a window XID.
            let clients = res::query_clients(connection)?.reply()?.clients;
            ensure!(clients.iter().any(|client| {
                client.resource_base == identity.spec.client
                    && xid & !client.resource_mask == client.resource_base
            }));
        }
        ensure!((1..=i32::MAX as u32).contains(pid));
        Ok(*pid)
    }

    fn accessible_title(&self, xid: Window) -> Result<String> {
        let read = |property, property_type| {
            self.connection
                .get_property(false, xid, property, property_type, 0, 128)?
                .reply()
        };
        let title = read(self.atoms.title, self.atoms.utf8)?;
        let (title, expected_type) = if title.type_ == u32::from(AtomEnum::NONE) {
            (
                read(AtomEnum::WM_NAME.into(), AtomEnum::STRING.into())?,
                AtomEnum::STRING.into(),
            )
        } else {
            (title, self.atoms.utf8)
        };
        ensure!(title.type_ == expected_type && title.format == 8 && title.bytes_after == 0);
        let title = String::from_utf8(title.value)?;
        ensure!(!title.trim().is_empty() && !title.chars().any(char::is_control));
        Ok(title)
    }
}

fn configured_address() -> Result<Address, Failure> {
    env::var(BUS_ENV)
        .ok()
        .and_then(|configured| trusted_address(&configured))
        .ok_or_else(|| unavailable(format!("Set {BUS_ENV} to the trusted local AT-SPI bus.")))
}

fn unavailable(message: impl Into<String>) -> Failure {
    Failure::new(ErrorCode::CapabilityUnavailable, message)
}

fn trusted_address(configured: &str) -> Option<Address> {
    if configured.contains(';') {
        return None;
    }
    let address: Address = configured.parse().ok()?;
    let Transport::Unix(socket) = address.transport() else {
        return None;
    };
    match socket.path() {
        UnixSocket::File(path) if path.is_absolute() => Some(address),
        UnixSocket::Abstract(name) if !name.is_empty() => Some(address),
        _ => None,
    }
}

async fn wait_for_cancel(cancelled: &AtomicBool) {
    while !cancelled.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn read_tree(
    address: Address,
    window: &WindowIdentity,
    interactive: bool,
) -> Result<(AccessibilityTree, Option<LiveSnapshot>)> {
    let read = async {
        let connection = zbus::connection::Builder::address(address.clone())?
            .build()
            .await?;
        let root = find_window(&connection, window).await?;
        let (tree, candidates) = read_subtree(&connection, &root, window, interactive).await?;
        ensure!(!tree.nodes.is_empty() && find_window(&connection, window).await? == root);
        Ok::<_, anyhow::Error>((connection, root, tree, candidates))
    };
    let (connection, root, tree, candidates) =
        tokio::time::timeout(CAPTURE_TIMEOUT, read).await??;
    let controls = if candidates.is_empty() {
        None
    } else {
        tokio::time::timeout(
            Duration::from_secs(1),
            action::remember(address, &connection, window, root, candidates),
        )
        .await
        .ok()
        .and_then(Result::ok)
    };
    Ok((tree, controls))
}

async fn find_window(connection: &Connection, window: &WindowIdentity) -> Result<Object> {
    let registry = object_proxy(connection, REGISTRY, ROOT, ACCESSIBLE).await?;
    let applications: Vec<Object> = registry.call("GetChildren", &()).await?;
    ensure!(applications.len() <= MAX_APPLICATIONS);
    let bus = DBusProxy::new(connection).await?;
    let mut found = None;
    for app in applications {
        if !app.0.starts_with(':') || app.1.as_str() != ROOT {
            continue;
        }
        let name = BusName::try_from(app.0.as_str())?;
        if bus.get_connection_unix_process_id(name).await.ok() != Some(window.owner_pid) {
            continue;
        }
        let proxy = node_proxy(connection, &app, ACCESSIBLE).await?;
        let (children, truncated) = child_objects(&proxy, MAX_TOP_LEVEL).await?;
        ensure!(!truncated);
        for node in children.into_iter().filter(|node| node.0 == app.0) {
            if is_window_root(connection, &node, &app, window).await? {
                ensure!(found.is_none(), "ambiguous AT-SPI window");
                found = Some(node);
            }
        }
    }
    found.ok_or_else(|| anyhow::anyhow!("no matching AT-SPI window"))
}

async fn is_window_root(
    connection: &Connection,
    node: &Object,
    app: &Object,
    window: &WindowIdentity,
) -> Result<bool> {
    let accessible = node_proxy(connection, node, ACCESSIBLE).await?;
    let role: u32 = accessible.call("GetRole", &()).await?;
    if !matches!(role, ROLE_DIALOG | ROLE_FRAME | ROLE_WINDOW) {
        return Ok(false);
    }
    let Some(_) = visible_state(&accessible).await? else {
        return Ok(false);
    };
    let parent: Object = accessible.get_property("Parent").await?;
    let name: String = accessible.get_property("Name").await?;
    Ok(
        parent == *app
            && name == window.title
            && bounds(connection, node).await? == window.bounds(),
    )
}

impl WindowIdentity {
    fn bounds(&self) -> Bounds {
        let frame = self.geometry;
        // X11 drawable dimensions originate as u16 values.
        (frame.x, frame.y, frame.width as i32, frame.height as i32)
    }
}

async fn read_subtree(
    connection: &Connection,
    root: &Object,
    window: &WindowIdentity,
    interactive: bool,
) -> Result<(AccessibilityTree, Vec<action::ButtonSeed>)> {
    let mut tree = AccessibilityTree {
        nodes: Vec::new(),
        truncated: false,
    };
    let mut visited = HashSet::new();
    let mut buttons = Vec::new();
    let mut pending = vec![(root.clone(), None, 0)];
    let mut remaining = MAX_NODES * 2;
    while let Some((node, parent, depth)) = pending.pop() {
        if remaining == 0 || tree.nodes.len() == MAX_NODES {
            tree.truncated = true;
            break;
        }
        remaining -= 1;
        if node.0 != root.0 || !visited.insert(node.1.clone()) {
            continue;
        }
        let accessible = node_proxy(connection, &node, ACCESSIBLE).await?;
        let parent_matches = match &parent {
            Some(parent) => accessible
                .get_property::<Object>("Parent")
                .await
                .as_ref()
                .is_ok_and(|actual| actual == parent),
            None => true,
        };
        let Ok(role) = accessible.call::<_, _, u32>("GetRole", &()).await else {
            tree.truncated = true;
            continue;
        };
        let Ok(Some(state)) = visible_state(&accessible).await else {
            continue;
        };
        if !parent_matches || role == ROLE_PASSWORD_TEXT {
            continue;
        }
        let Ok(node_bounds) = bounds(connection, &node).await else {
            tree.truncated = true;
            continue;
        };
        if !inside(node_bounds, window.bounds()) {
            continue;
        }
        let label = if state & STATE_EDITABLE == 0 {
            accessible
                .get_property::<String>("Name")
                .await
                .ok()
                .and_then(|value| bounded_field(&value, &mut tree.truncated))
        } else {
            None
        };
        let role_name = accessible
            .call::<_, _, String>("GetRoleName", &())
            .await
            .ok()
            .and_then(|value| bounded_field(&value, &mut tree.truncated))
            .unwrap_or_else(|| format!("role {role}"));
        let text = if state & STATE_EDITABLE == 0
            && matches!(role, ROLE_LABEL | ROLE_STATIC | ROLE_TEXT | ROLE_PARAGRAPH)
        {
            read_text(connection, &node, window.bounds(), &mut tree.truncated)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        if !accessible
            .call::<_, _, u32>("GetRole", &())
            .await
            .is_ok_and(|current| current == role)
            || !visible_state(&accessible).await.is_ok_and(|current| {
                current.is_some_and(|current| (current ^ state) & STATE_EDITABLE == 0)
            })
            || !bounds(connection, &node)
                .await
                .is_ok_and(|current| current == node_bounds)
        {
            tree.truncated = true;
            continue;
        }
        if let Some(parent) = &parent
            && !accessible
                .get_property::<Object>("Parent")
                .await
                .is_ok_and(|current| current == *parent)
        {
            tree.truncated = true;
            continue;
        }
        if interactive
            && action::ordinary_button(role, state)
            && let Some(label) = &label
        {
            buttons.push(action::ButtonSeed {
                index: tree.nodes.len(),
                node: node.clone(),
                bounds: node_bounds,
                label: label.clone(),
            });
        }
        tree.nodes.push(AccessibilityNode {
            depth,
            role: role_name,
            label,
            text,
        });
        let child_limit = if depth < MAX_DEPTH { MAX_NODES } else { 0 };
        match child_objects(&accessible, child_limit).await {
            Ok((children, truncated)) => {
                tree.truncated |= truncated;
                pending.extend(
                    children
                        .into_iter()
                        .rev()
                        .map(|child| (child, Some(node.clone()), depth + 1)),
                );
            }
            Err(_) => tree.truncated = true,
        }
    }
    Ok((tree, buttons))
}

async fn read_text(
    connection: &Connection,
    node: &Object,
    window: Bounds,
    truncated: &mut bool,
) -> Result<Option<String>> {
    let proxy = node_proxy(connection, node, TEXT).await?;
    let length: i32 = proxy.get_property("CharacterCount").await?;
    if length <= 0 {
        return Ok(None);
    }
    *truncated |= length > MAX_TEXT_CHARS;
    let end = length.min(MAX_TEXT_CHARS);
    let text_bounds = proxy.call("GetRangeExtents", &(0_i32, end, 0_u32)).await?;
    if !inside(text_bounds, window) {
        return Ok(None);
    }
    let value: String = proxy.call("GetText", &(0_i32, end)).await?;
    Ok(bounded_field(&value, truncated))
}

async fn child_objects(proxy: &Proxy<'_>, limit: usize) -> Result<(Vec<Object>, bool)> {
    let count: i32 = proxy.get_property("ChildCount").await?;
    let count = usize::try_from(count)?;
    let mut objects = Vec::with_capacity(count.min(limit));
    for index in 0..count.min(limit) {
        let object: Object = proxy.call("GetChildAtIndex", &(index as i32,)).await?;
        if object.1.as_str() != "/org/a11y/atspi/null" {
            objects.push(object);
        }
    }
    Ok((objects, count > limit))
}

async fn visible_state(proxy: &Proxy<'_>) -> Result<Option<u32>> {
    let states: Vec<u32> = proxy.call("GetState", &()).await?;
    const VISIBILITY: u32 = STATE_SHOWING | STATE_VISIBLE;
    Ok(states
        .first()
        .copied()
        .filter(|state| state & (VISIBILITY | STATE_DEFUNCT) == VISIBILITY))
}

async fn bounds(connection: &Connection, node: &Object) -> Result<Bounds> {
    Ok(node_proxy(connection, node, COMPONENT)
        .await?
        .call("GetExtents", &(0_u32,))
        .await?)
}

async fn node_proxy<'a>(
    connection: &'a Connection,
    node: &'a Object,
    interface: &'static str,
) -> Result<Proxy<'a>> {
    object_proxy(connection, &node.0, node.1.as_str(), interface).await
}

async fn object_proxy<'a>(
    connection: &'a Connection,
    name: &'a str,
    path: &'a str,
    interface: &'static str,
) -> Result<Proxy<'a>> {
    Ok(Builder::<Proxy<'a>>::new(connection)
        .destination(name)?
        .path(path)?
        .interface(interface)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?)
}

fn inside((x, y, width, height): Bounds, (left, top, total_width, total_height): Bounds) -> bool {
    width > 0
        && height > 0
        && x >= left
        && y >= top
        && i64::from(x) + i64::from(width) <= i64::from(left) + i64::from(total_width)
        && i64::from(y) + i64::from(height) <= i64::from(top) + i64::from(total_height)
}

fn bounded_field(value: &str, truncated: &mut bool) -> Option<String> {
    let mut result = String::new();
    for character in value
        .trim()
        .chars()
        .filter(|character| !character.is_control() || *character == '\n')
    {
        if result.len() + character.len_utf8() > MAX_FIELD_BYTES {
            *truncated = true;
            break;
        }
        result.push(character);
    }
    (!result.is_empty()).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_local_socket_addresses_are_accepted() {
        assert!(trusted_address("unix:path=/tmp/vanora-atspi").is_some());
        assert!(trusted_address("unix:abstract=vanora-atspi").is_some());
        for address in [
            "",
            "unix:path=relative",
            "unix:abstract=",
            "unix:tmpdir=/tmp",
            "autolaunch:",
            "unixexec:path=/usr/bin/false",
            "tcp:host=localhost,port=1234",
            "unix:path=/tmp/fixture;unix:path=/tmp/other",
        ] {
            assert!(trusted_address(address).is_none(), "accepted {address}");
        }
    }

    #[test]
    fn accessibility_omits_partial_or_outside_rectangles_and_bounds_unicode() {
        assert!(inside((-10, 22, 15, 2), (-11, 20, 18, 10)));
        assert!(!inside((-12, 22, 15, 2), (-11, 20, 18, 10)));
        assert!(!inside((-10, 22, 18, 2), (-11, 20, 18, 10)));
        assert!(!inside((i32::MAX, 20, i32::MAX, 10), (0, 20, i32::MAX, 10)));
        let mut truncated = false;
        let value = bounded_field(&"窗".repeat(MAX_FIELD_BYTES), &mut truncated).unwrap();
        assert!(truncated);
        assert_eq!(
            value.len(),
            MAX_FIELD_BYTES - MAX_FIELD_BYTES % '窗'.len_utf8()
        );
    }
}
