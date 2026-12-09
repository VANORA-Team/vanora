//! The ScreenCast and RemoteDesktop portal requests for a single shared source.

mod clipboard;

use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{FutureExt, StreamExt};
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use zbus::{
    Connection, Proxy,
    export::serde::Serialize,
    fdo::DBusProxy,
    names::{BusName, OwnedUniqueName},
    proxy::SignalStream,
    zvariant::{DynamicDeserialize, DynamicType, OwnedObjectPath, OwnedValue, Str},
};

use crate::desktop::{Capabilities, TargetKind};

use self::clipboard::Clipboard;

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const KEYBOARD: u32 = 1;
const POINTER: u32 = 2;
const EMBEDDED_CURSOR: u32 = 2;
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(90);

type Options = HashMap<&'static str, OwnedValue>;
type Properties = HashMap<String, OwnedValue>;

pub(super) struct Session {
    path: OwnedObjectPath,
    pub source: Source,
    owner: OwnedUniqueName,
    closed: SignalStream<'static>,
    clipboard: Option<Clipboard>,
}

pub(super) struct Source {
    pub kind: TargetKind,
    pub node: u32,
    pub serial: Option<u64>,
    pub logical_size: Option<(u32, u32)>,
    devices: u32,
}

#[derive(Clone, Copy)]
pub(super) enum InputScope {
    Observe,
    Pointer,
    PointerAndKeyboard { clipboard_write: bool },
}

impl InputScope {
    fn devices(self) -> u32 {
        match self {
            Self::Observe => 0,
            Self::Pointer => POINTER,
            Self::PointerAndKeyboard { .. } => POINTER | KEYBOARD,
        }
    }

    fn clipboard_write(self) -> bool {
        matches!(
            self,
            Self::PointerAndKeyboard {
                clipboard_write: true
            }
        )
    }
}

pub(super) enum Notification {
    Motion { x: f64, y: f64 },
    Button { code: i32, pressed: bool },
    Scroll { axis: u32, steps: i32 },
    Key { symbol: i32, pressed: bool },
}

impl Session {
    pub(super) async fn start(
        connection: &Connection,
        kind: TargetKind,
        input_scope: InputScope,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        let requested_devices = input_scope.devices();
        let control = requested_devices != 0;
        ensure!(
            !control || kind == TargetKind::Display,
            "Wayland window-only sessions can observe"
        );
        let interface = if control { REMOTE_DESKTOP } else { SCREENCAST };
        let proxy = desktop(connection, interface).await?;
        let screen = desktop(connection, SCREENCAST).await?;
        let embed_cursor = control
            && timeout(
                CALL_TIMEOUT,
                screen.get_property::<u32>("AvailableCursorModes"),
            )
            .await
            .is_ok_and(|result| result.is_ok_and(|modes| modes & EMBEDDED_CURSOR != 0));
        let session_token = token();
        let mut path = object_path(connection, "session", &session_token)?;

        let result = async {
            let mut created = request(
                connection,
                &proxy,
                "CreateSession",
                cancelled,
                |mut options| {
                    options.insert("session_handle_token", Str::from(session_token).into());
                    (options,)
                },
            )
            .await?;
            path = session_path(
                created
                    .remove("session_handle")
                    .context("portal returned no desktop session handle")?,
            )?;
            let owner = portal_owner(connection).await?;
            let proxy_session = Proxy::new(connection, owner.as_ref(), &*path, SESSION).await?;
            // A compositor can revoke the grant as soon as the chooser completes.
            let closed = timeout(CALL_TIMEOUT, proxy_session.receive_signal("Closed")).await??;

            if control {
                request(
                    connection,
                    &proxy,
                    "SelectDevices",
                    cancelled,
                    |mut options| {
                        options.insert("types", requested_devices.into());
                        (&path, options)
                    },
                )
                .await?;
            }
            request(
                connection,
                &screen,
                "SelectSources",
                cancelled,
                |mut options| {
                    options.insert("types", source_bit(kind).into());
                    options.insert("multiple", false.into());
                    if embed_cursor {
                        options.insert("cursor_mode", EMBEDDED_CURSOR.into());
                    }
                    (&path, options)
                },
            )
            .await?;
            let clipboard_proxy = if input_scope.clipboard_write() {
                clipboard::request_access(connection, &owner, &path).await
            } else {
                None
            };
            let started = request(connection, &proxy, "Start", cancelled, |options| {
                (&path, "", options)
            })
            .await?;
            let clipboard_granted = clipboard_proxy.is_some()
                && started
                    .get("clipboard_enabled")
                    .is_some_and(|value| bool::try_from(value).is_ok_and(|enabled| enabled));
            let source = Source::from_start(kind, input_scope, started)?;
            let clipboard = if source.capabilities().keyboard && clipboard_granted {
                Clipboard::new(
                    clipboard_proxy.context("Wayland clipboard proxy is unavailable")?,
                    path.clone(),
                )
                .await
                .ok()
            } else {
                None
            };
            Ok(Self {
                path: path.clone(),
                source,
                owner,
                closed,
                clipboard,
            })
        }
        .await;

        if result.is_err() {
            let _ = close(connection, SESSION, &path).await;
        }
        result
    }

    pub(super) async fn validate(&mut self, connection: &Connection) -> Result<()> {
        ensure!(
            portal_owner(connection).await? == self.owner,
            "Wayland portal restarted"
        );
        // The bus round trip above lets zbus receive earlier closure messages.
        ensure!(
            self.closed.next().now_or_never().is_none(),
            "Wayland portal closed the session"
        );
        Ok(())
    }

    pub(super) async fn stream_fd(&self, connection: &Connection) -> Result<OwnedFd> {
        let proxy = desktop(connection, SCREENCAST).await?;
        let fd: zbus::zvariant::OwnedFd =
            call(&proxy, "OpenPipeWireRemote", &(&self.path, Options::new())).await?;
        Ok(fd.into())
    }

    pub(super) fn clipboard_paste_supported(&self) -> bool {
        self.clipboard.as_ref().is_some_and(Clipboard::is_available)
    }

    pub(super) async fn set_clipboard_text(
        &mut self,
        text: &str,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        self.clipboard
            .as_mut()
            .context("Wayland clipboard access is unavailable")?
            .set_text(text, cancelled)
            .await
    }

    pub(super) fn owns_clipboard(&self) -> bool {
        self.clipboard
            .as_ref()
            .is_some_and(Clipboard::owns_selection)
    }

    pub(super) async fn clear_clipboard(&mut self) {
        if let Some(clipboard) = self.clipboard.as_mut() {
            clipboard.clear().await;
        }
    }

    pub(super) async fn notify(&self, connection: &Connection, event: Notification) -> Result<()> {
        let proxy = desktop(connection, REMOTE_DESKTOP).await?;
        let options = Options::new();
        match event {
            Notification::Motion { x, y } => {
                call(
                    &proxy,
                    "NotifyPointerMotionAbsolute",
                    &(&self.path, options, self.source.node, x, y),
                )
                .await
            }
            Notification::Button { code, pressed } => {
                call(
                    &proxy,
                    "NotifyPointerButton",
                    &(&self.path, options, code, u32::from(pressed)),
                )
                .await
            }
            Notification::Scroll { axis, steps } => {
                call(
                    &proxy,
                    "NotifyPointerAxisDiscrete",
                    &(&self.path, options, axis, steps),
                )
                .await
            }
            Notification::Key { symbol, pressed } => {
                call(
                    &proxy,
                    "NotifyKeyboardKeysym",
                    &(&self.path, options, symbol, u32::from(pressed)),
                )
                .await
            }
        }
    }

    pub(super) async fn close(self, connection: &Connection) -> Result<()> {
        drop(self.clipboard);
        // Dropping the revocation stream schedules cleanup on this runtime.
        close(connection, SESSION, &self.path).await
    }
}

impl Source {
    fn from_start(
        kind: TargetKind,
        input_scope: InputScope,
        mut started: Properties,
    ) -> Result<Self> {
        let requested_devices = input_scope.devices();
        let devices = if requested_devices != 0 {
            started
                .get("devices")
                .map(u32::try_from)
                .transpose()?
                .unwrap_or(0)
                & requested_devices
        } else {
            0
        };
        let streams: Vec<(u32, Properties)> = started
            .remove("streams")
            .context("Wayland portal returned no authorized capture streams")?
            .try_into()?;
        let [(node, mut properties)] = streams
            .try_into()
            .map_err(|_| anyhow::anyhow!("Wayland desktop grant requires exactly one source"))?;
        ensure!(
            properties
                .get("source_type")
                .map(u32::try_from)
                .transpose()?
                .is_none_or(|value| value == source_bit(kind)),
            "Wayland portal selected a different kind of source"
        );
        let serial = properties
            .get("pipewire-serial")
            .map(u64::try_from)
            .transpose()?;
        let logical_size = properties
            .remove("size")
            .map(<(i32, i32)>::try_from)
            .transpose()?
            .and_then(|(width, height)| {
                Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?))
            })
            .filter(|(width, height)| *width != 0 && *height != 0);
        Ok(Self {
            kind,
            node,
            serial,
            logical_size,
            devices,
        })
    }

    pub(super) fn capabilities(&self) -> Capabilities {
        let keyboard = self.devices & KEYBOARD != 0;
        Capabilities {
            pointer: self.devices & POINTER != 0 && self.logical_size.is_some(),
            keyboard,
            text: keyboard,
            clipboard_write: false,
            window_control: false,
        }
    }
}

async fn portal_owner(connection: &Connection) -> Result<OwnedUniqueName> {
    let bus = DBusProxy::new(connection).await?;
    Ok(timeout(
        CALL_TIMEOUT,
        bus.get_name_owner(BusName::try_from(DESTINATION)?),
    )
    .await??)
}

pub(super) fn source_bit(kind: TargetKind) -> u32 {
    match kind {
        TargetKind::Display => 1,
        TargetKind::Window => 2,
        TargetKind::Surface => unreachable!("Wayland portal sources have a known type"),
    }
}

pub(super) async fn available_sources(connection: &Connection) -> Result<u32> {
    let proxy = desktop(connection, SCREENCAST).await?;
    Ok(timeout(CALL_TIMEOUT, proxy.get_property("AvailableSourceTypes")).await??)
}

async fn desktop<'a>(connection: &Connection, interface: &'a str) -> Result<Proxy<'a>> {
    // Properties are fetched explicitly. Input notifications need no property
    // tracking or per-action signal subscriptions.
    Ok(timeout(
        CALL_TIMEOUT,
        zbus::proxy::Builder::new(connection)
            .destination(DESTINATION)?
            .path(DESKTOP_PATH)?
            .interface(interface)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build(),
    )
    .await??)
}

async fn call<B, T>(proxy: &Proxy<'_>, method: &str, arguments: &B) -> Result<T>
where
    B: Serialize + DynamicType,
    T: for<'d> DynamicDeserialize<'d>,
{
    timeout(CALL_TIMEOUT, proxy.call(method, arguments))
        .await
        .with_context(|| format!("Wayland portal {method} timed out"))?
        .with_context(|| format!("Wayland portal {method} failed"))
}

async fn request<B: Serialize + DynamicType>(
    connection: &Connection,
    proxy: &Proxy<'_>,
    method: &str,
    cancelled: &AtomicBool,
    arguments: impl FnOnce(Options) -> B,
) -> Result<Properties> {
    ensure!(
        !cancelled.load(Ordering::Acquire),
        "Wayland desktop request was cancelled"
    );
    let token = token();
    let path = object_path(connection, "request", &token)?;
    let reply = Proxy::new(connection, DESTINATION, &*path, REQUEST).await?;
    // The token predicts the handle. Subscribe before sending the request,
    // since a fast portal can emit a response before returning its handle.
    let mut signals = timeout(CALL_TIMEOUT, reply.receive_signal("Response")).await??;
    let options = HashMap::from([("handle_token", Str::from(token).into())]);
    let arguments = arguments(options);
    let opened: OwnedObjectPath = tokio::select! {
        biased;
        () = wait_for_cancel(cancelled) => {
            let _ = close(connection, REQUEST, &path).await;
            bail!("Wayland desktop request was cancelled");
        }
        result = call(proxy, method, &arguments) => {
            match result {
                Ok(opened) => opened,
                Err(error) => {
                    let _ = close(connection, REQUEST, &path).await;
                    return Err(error);
                }
            }
        }
    };
    if opened != path {
        let _ = close(connection, REQUEST, &opened).await;
        bail!("Wayland portal {method} returned an unexpected request handle");
    }
    let message = tokio::select! {
        biased;
        () = wait_for_cancel(cancelled) => {
            let _ = close(connection, REQUEST, &path).await;
            bail!("Wayland desktop request was cancelled");
        }
        result = timeout(CONSENT_TIMEOUT, signals.next()) => {
            match result {
                Ok(Some(message)) => message,
                Ok(None) => bail!("Wayland portal disconnected during {method}"),
                Err(_) => {
                    let _ = close(connection, REQUEST, &path).await;
                    bail!("Wayland portal {method} consent timed out");
                }
            }
        }
    };
    let (status, results): (u32, Properties) = message.body().deserialize()?;
    match status {
        0 => Ok(results),
        1 => bail!("Wayland portal {method} was denied or cancelled"),
        _ => bail!("Wayland portal {method} failed"),
    }
}

async fn close(connection: &Connection, interface: &str, path: &OwnedObjectPath) -> Result<()> {
    let proxy = Proxy::new(connection, DESTINATION, &**path, interface).await?;
    call(&proxy, "Close", &()).await
}

fn token() -> String {
    format!("vanora_{}", Uuid::new_v4().simple())
}

fn object_path(connection: &Connection, kind: &str, token: &str) -> Result<OwnedObjectPath> {
    let name = connection
        .unique_name()
        .context("Wayland portal bus connection lacks a unique name")?;
    let sender = name.as_str().trim_start_matches(':').replace('.', "_");
    Ok(OwnedObjectPath::try_from(format!(
        "{DESKTOP_PATH}/{kind}/{sender}/{token}"
    ))?)
}

fn session_path(handle: OwnedValue) -> Result<OwnedObjectPath> {
    // ScreenCast historically declares session_handle as a string. Remote
    // Desktop backends also return a proper object path on newer portals.
    match <&str>::try_from(&handle) {
        Ok(path) => Ok(OwnedObjectPath::try_from(path)?),
        Err(_) => Ok(handle.try_into()?),
    }
}

async fn wait_for_cancel(cancelled: &AtomicBool) {
    while !cancelled.load(Ordering::Acquire) {
        sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    fn portal_response(streams: Vec<(u32, Properties)>) -> Properties {
        HashMap::from([
            ("devices".to_owned(), (KEYBOARD | POINTER).into()),
            (
                "streams".to_owned(),
                OwnedValue::try_from(Value::new(streams)).unwrap(),
            ),
        ])
    }

    fn properties(kind: TargetKind) -> Properties {
        HashMap::from([
            ("source_type".to_owned(), source_bit(kind).into()),
            ("pipewire-serial".to_owned(), 42_u64.into()),
            (
                "size".to_owned(),
                OwnedValue::try_from(Value::new((1280_i32, 800_i32))).unwrap(),
            ),
        ])
    }

    #[test]
    fn only_the_single_approved_portal_source_is_usable() {
        let scope = InputScope::PointerAndKeyboard {
            clipboard_write: true,
        };
        let monitor = portal_response(vec![(7, properties(TargetKind::Display))]);
        let source = Source::from_start(TargetKind::Display, scope, monitor).unwrap();
        assert_eq!(source.node, 7);
        assert_eq!(source.serial, Some(42));
        assert_eq!(source.logical_size, Some((1280, 800)));
        assert!(source.capabilities().pointer);
        assert!(source.capabilities().keyboard);
        assert!(source.capabilities().text);
        assert!(scope.clipboard_write());

        let windows = portal_response(vec![(7, properties(TargetKind::Window))]);
        assert!(Source::from_start(TargetKind::Display, scope, windows).is_err());

        let multiple = portal_response(vec![
            (7, properties(TargetKind::Display)),
            (8, properties(TargetKind::Display)),
        ]);
        assert!(Source::from_start(TargetKind::Display, scope, multiple).is_err());
    }

    #[test]
    fn observe_mode_never_uses_device_bits_in_the_response() {
        let response = portal_response(vec![(7, properties(TargetKind::Window))]);
        let source = Source::from_start(TargetKind::Window, InputScope::Observe, response).unwrap();
        assert_eq!(source.capabilities(), Capabilities::default());
    }

    #[test]
    fn pointer_only_scope_drops_keyboard_even_if_the_portal_grants_it() {
        let scope = InputScope::Pointer;
        let mut response = portal_response(vec![(7, properties(TargetKind::Display))]);
        response.insert("clipboard_enabled".to_owned(), true.into());
        let source = Source::from_start(TargetKind::Display, scope, response).unwrap();
        assert_eq!(scope.devices(), POINTER);
        assert!(!scope.clipboard_write());
        assert_eq!(
            source.capabilities(),
            Capabilities {
                pointer: true,
                ..Capabilities::default()
            },
        );
    }
}
