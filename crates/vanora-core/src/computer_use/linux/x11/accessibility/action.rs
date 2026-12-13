//! The GTK 3 AT-SPI button action within a verified X11 window.

use super::*;
use crate::computer_use::{BackendInputFailure, Point};
use crate::protocol::computer_use::Delivery;
use zbus::OwnedGuid;

const APPLICATION: &str = "org.a11y.atspi.Application";
const ACTION: &str = "org.a11y.atspi.Action";
const OBJECT_PREFIX: &str = "/org/a11y/atspi/accessible/";
const ROLE_BUTTON: u32 = 43;
const STATE_ENABLED: u32 = 1 << 8;
const STATE_SENSITIVE: u32 = 1 << 24;
const PREPARE_ACTION_TIMEOUT: Duration = Duration::from_secs(3);
const ACTION_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct ButtonSeed {
    pub(super) index: usize,
    pub(super) node: Object,
    pub(super) bounds: Bounds,
    pub(super) label: String,
}

struct Button {
    observed: ButtonSeed,
    ancestry: Vec<(Object, i32)>,
}

pub(in crate::computer_use::linux::x11) struct LiveSnapshot {
    address: Address,
    bus_id: OwnedGuid,
    window: WindowIdentity,
    root: Object,
    buttons: Vec<Button>,
}

impl LiveSnapshot {
    pub(super) fn indices(&self) -> Vec<usize> {
        self.buttons
            .iter()
            .map(|button| button.observed.index)
            .collect()
    }

    pub(super) fn retain_current_buttons(&mut self, backend: &X11Backend) {
        self.buttons
            .retain(|button| can_route(backend, &self.window, button.observed.bounds).is_ok());
    }
}

pub(super) fn ordinary_button(role: u32, state: u32) -> bool {
    const REQUIRED: u32 = STATE_ENABLED | STATE_SENSITIVE;
    role == ROLE_BUTTON && state & (REQUIRED | STATE_EDITABLE | STATE_DEFUNCT) == REQUIRED
}

pub(super) async fn remember(
    address: Address,
    connection: &Connection,
    window: &WindowIdentity,
    root: Object,
    candidates: Vec<ButtonSeed>,
) -> Result<LiveSnapshot> {
    ensure!(gtk3(connection, &root).await? && atk_path(&root));
    let bus_id = DBusProxy::new(connection).await?.get_id().await?;
    let mut buttons = Vec::new();
    for observed in candidates {
        let Ok(ancestry) = ancestry(connection, &root, &observed.node, window).await else {
            continue;
        };
        if check_button(connection, &observed).await.is_ok() {
            buttons.push(Button { observed, ancestry });
        }
    }
    Ok(LiveSnapshot {
        address,
        bus_id,
        window: window.clone(),
        root,
        buttons,
    })
}

impl X11Backend {
    pub(in crate::computer_use::linux::x11) fn invoke_button(
        &mut self,
        target: &Target,
        node_index: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), BackendInputFailure> {
        let snapshot = self.semantic_snapshot.take().ok_or_else(stale)?;
        let button = snapshot
            .buttons
            .iter()
            .find(|button| button.observed.index == node_index)
            .ok_or_else(stale)?;
        if cancelled.load(Ordering::Acquire) {
            return Err(cancelled_action(Delivery::NotSent));
        }
        self.verify_button_window(target, &snapshot.window, button.observed.bounds)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| {
                failure(
                    ErrorCode::BackendUnavailable,
                    "Could not start the AT-SPI action runtime.",
                    Delivery::NotSent,
                )
            })?;
        runtime.block_on(async {
            let action = tokio::select! {
                biased;
                _ = wait_for_cancel(cancelled) => return Err(cancelled_action(Delivery::NotSent)),
                result = tokio::time::timeout(PREPARE_ACTION_TIMEOUT, prepare_action(&snapshot, button)) => {
                    result.ok().and_then(Result::ok).ok_or_else(stale)?
                }
            };
            self.verify_button_window(target, &snapshot.window, button.observed.bounds)?;
            dispatch(action, cancelled).await
        })
    }

    fn verify_button_window(
        &mut self,
        target: &Target,
        expected: &WindowIdentity,
        bounds: Bounds,
    ) -> Result<(), BackendInputFailure> {
        if self
            .accessible_identity(target)
            .map_err(|error| BackendInputFailure {
                error,
                delivery: Delivery::NotSent,
            })?
            != *expected
        {
            return Err(stale());
        }
        can_route(self, expected, bounds).map_err(|_| {
            failure(
                ErrorCode::TargetUnsafe,
                "The selected button is not visible in the focused X11 window.",
                Delivery::NotSent,
            )
        })
    }
}

fn can_route(backend: &X11Backend, window: &WindowIdentity, button: Bounds) -> Result<()> {
    ensure!(inside(button, window.bounds()));
    backend.check_focus(window.xid)?;
    let (x, y, w, h) = button;
    let point = Point {
        x: u32::try_from(i64::from(x) + i64::from(w / 2) - i64::from(window.geometry.x))?,
        y: u32::try_from(i64::from(y) + i64::from(h / 2) - i64::from(window.geometry.y))?,
    };
    backend.check_pointer(window.xid, window.geometry, point)?;
    Ok(())
}

async fn prepare_action(snapshot: &LiveSnapshot, button: &Button) -> Result<Proxy<'static>> {
    let connection = zbus::connection::Builder::address(snapshot.address.clone())?
        .build()
        .await?;
    ensure!(DBusProxy::new(&connection).await?.get_id().await? == snapshot.bus_id);
    ensure!(find_window(&connection, &snapshot.window).await? == snapshot.root);
    ensure!(gtk3(&connection, &snapshot.root).await?);
    ensure!(
        ancestry(
            &connection,
            &snapshot.root,
            &button.observed.node,
            &snapshot.window
        )
        .await?
            == button.ancestry
    );
    check_button(&connection, &button.observed).await?;
    Ok(Proxy::new_owned(
        connection,
        button.observed.node.0.clone(),
        button.observed.node.1.clone(),
        ACTION,
    )
    .await?)
}

async fn dispatch(
    action: Proxy<'static>,
    cancelled: &AtomicBool,
) -> Result<(), BackendInputFailure> {
    let mut attempted = false;
    let result = tokio::select! {
        biased;
        _ = wait_for_cancel(cancelled) => None,
        result = tokio::time::timeout(ACTION_TIMEOUT, async {
            if cancelled.load(Ordering::Acquire) {
                return None;
            }
            attempted = true;
            action.call::<_, _, bool>("DoAction", &(0_i32,)).await.ok()
        }) => result.ok().flatten(),
    };
    if cancelled.load(Ordering::Acquire) || !attempted {
        return Err(cancelled_action(if attempted {
            Delivery::Unknown
        } else {
            Delivery::NotSent
        }));
    }
    match result {
        Some(true) => Ok(()),
        _ => Err(failure(
            ErrorCode::DeliveryUnknown,
            "AT-SPI did not confirm the button action.",
            Delivery::Unknown,
        )),
    }
}

async fn gtk3(connection: &Connection, root: &Object) -> Result<bool> {
    let app = object_proxy(connection, &root.0, ROOT, APPLICATION).await?;
    let toolkit: String = app.get_property("ToolkitName").await?;
    let version: String = app.get_property("Version").await?;
    Ok(toolkit == "gtk" && version.starts_with("3."))
}

fn atk_path(object: &Object) -> bool {
    // The GTK 3 ATK bridge allocates increasing object IDs within this bus owner.
    object
        .1
        .as_str()
        .strip_prefix(OBJECT_PREFIX)
        .is_some_and(|suffix| {
            !suffix.starts_with('0')
                && suffix.bytes().all(|byte| byte.is_ascii_digit())
                && suffix.parse::<i32>().is_ok_and(|identifier| identifier > 0)
        })
}

async fn ancestry(
    connection: &Connection,
    root: &Object,
    node: &Object,
    window: &WindowIdentity,
) -> Result<Vec<(Object, i32)>> {
    let mut chain = Vec::new();
    let mut current = node.clone();
    while current != *root {
        ensure!(chain.len() < MAX_DEPTH as usize && current.0 == root.0 && atk_path(&current));
        let accessible = node_proxy(connection, &current, ACCESSIBLE).await?;
        ensure!(
            visible_state(&accessible).await?.is_some()
                && inside(bounds(connection, &current).await?, window.bounds())
        );
        let parent: Object = accessible.get_property("Parent").await?;
        ensure!(parent.0 == root.0 && atk_path(&parent));
        let index: i32 = accessible.call("GetIndexInParent", &()).await?;
        ensure!((0..MAX_NODES as i32).contains(&index));
        let parent_proxy = node_proxy(connection, &parent, ACCESSIBLE).await?;
        let child: Object = parent_proxy.call("GetChildAtIndex", &(index,)).await?;
        ensure!(child == current);
        chain.push((parent.clone(), index));
        current = parent;
    }
    ensure!(!chain.is_empty());
    Ok(chain)
}

async fn check_button(connection: &Connection, button: &ButtonSeed) -> Result<()> {
    let accessible = node_proxy(connection, &button.node, ACCESSIBLE).await?;
    let role: u32 = accessible.call("GetRole", &()).await?;
    ensure!(
        visible_state(&accessible)
            .await?
            .is_some_and(|state| ordinary_button(role, state))
    );
    let label: String = accessible.get_property("Name").await?;
    ensure!(label == button.label && bounds(connection, &button.node).await? == button.bounds);
    let action = node_proxy(connection, &button.node, ACTION).await?;
    ensure!(action.get_property::<i32>("NActions").await? == 1);
    let name: String = action.call("GetName", &(0_i32,)).await?;
    ensure!(name == "click");
    Ok(())
}

fn stale() -> BackendInputFailure {
    failure(
        ErrorCode::SnapshotStale,
        "The selected AT-SPI button is no longer verifiable. Observe again.",
        Delivery::NotSent,
    )
}

fn cancelled_action(delivery: Delivery) -> BackendInputFailure {
    failure(
        ErrorCode::Cancelled,
        "X11 accessibility invocation was cancelled.",
        delivery,
    )
}

fn failure(code: ErrorCode, message: &str, delivery: Delivery) -> BackendInputFailure {
    BackendInputFailure {
        error: Failure::new(code, message),
        delivery,
    }
}
