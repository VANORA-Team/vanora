//! Clipboard ownership and write transfers within one Remote Desktop portal session.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Result, ensure};
use futures_util::StreamExt;
use tokio::{
    io::AsyncWriteExt,
    net::unix::pipe::Sender,
    sync::{Mutex, watch},
    task::JoinHandle,
    time::timeout,
};
use zbus::{
    Connection, Proxy,
    names::OwnedUniqueName,
    zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value},
};

use super::{CALL_TIMEOUT, DESKTOP_PATH, Options, Properties, call, wait_for_cancel};

const INTERFACE: &str = "org.freedesktop.portal.Clipboard";
const TEXT_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

pub(super) async fn request_access(
    connection: &Connection,
    owner: &OwnedUniqueName,
    path: &OwnedObjectPath,
) -> Option<Proxy<'static>> {
    let proxy = timeout(
        CALL_TIMEOUT,
        Proxy::new_owned(connection.clone(), owner.clone(), DESKTOP_PATH, INTERFACE),
    )
    .await
    .ok()?
    .ok()?;
    call::<_, ()>(&proxy, "RequestClipboard", &(path, Options::new()))
        .await
        .ok()?;
    Some(proxy)
}

pub(super) struct Clipboard {
    proxy: Proxy<'static>,
    path: OwnedObjectPath,
    text: Arc<Mutex<Option<Arc<str>>>>,
    owns_selection: watch::Receiver<bool>,
    owner_task: JoinHandle<()>,
    transfer_task: JoinHandle<()>,
}

impl Clipboard {
    pub(super) async fn new(proxy: Proxy<'static>, path: OwnedObjectPath) -> Result<Self> {
        let mut owners =
            timeout(CALL_TIMEOUT, proxy.receive_signal("SelectionOwnerChanged")).await??;
        let mut transfers =
            timeout(CALL_TIMEOUT, proxy.receive_signal("SelectionTransfer")).await??;
        let (sender, owns_selection) = watch::channel(false);
        let owner_path = path.clone();
        let owner_task = tokio::spawn(async move {
            while let Some(message) = owners.next().await {
                let Ok((session, info)) = message
                    .body()
                    .deserialize::<(OwnedObjectPath, Properties)>()
                else {
                    continue;
                };
                if session == owner_path {
                    sender.send_replace(
                        info.get("session_is_owner")
                            .and_then(|is_owner| bool::try_from(is_owner).ok())
                            .unwrap_or(false),
                    );
                }
            }
            sender.send_replace(false);
        });
        let text = Arc::new(Mutex::new(None::<Arc<str>>));
        let transfer_text = Arc::clone(&text);
        let transfer_proxy = proxy.clone();
        let transfer_path = path.clone();
        let transfer_task = tokio::spawn(async move {
            while let Some(message) = transfers.next().await {
                let body = message.body();
                let Ok((session, mime_type, serial)) =
                    body.deserialize::<(OwnedObjectPath, &str, u32)>()
                else {
                    continue;
                };
                if session != transfer_path {
                    continue;
                }
                let selected = transfer_text.lock().await.clone();
                let transferred =
                    if let Some(text) = selected.filter(|_| TEXT_TYPES.contains(&mime_type)) {
                        write_selection(&transfer_proxy, &transfer_path, serial, &text)
                            .await
                            .is_ok()
                    } else {
                        false
                    };
                let _ = call::<_, ()>(
                    &transfer_proxy,
                    "SelectionWriteDone",
                    &(&transfer_path, serial, transferred),
                )
                .await;
            }
        });
        Ok(Self {
            proxy,
            path,
            text,
            owns_selection,
            owner_task,
            transfer_task,
        })
    }

    pub(super) fn is_available(&self) -> bool {
        !self.owner_task.is_finished() && !self.transfer_task.is_finished()
    }

    pub(super) fn owns_selection(&self) -> bool {
        self.is_available() && *self.owns_selection.borrow()
    }

    pub(super) async fn set_text(&mut self, text: &str, cancelled: &AtomicBool) -> Result<()> {
        ensure!(self.is_available(), "Wayland clipboard service is closed");
        let options = Options::from([(
            "mime_types",
            OwnedValue::try_from(Value::new(TEXT_TYPES.to_vec()))?,
        )]);
        let args = (&self.path, options);
        let mut selected = self.text.lock().await;
        ensure!(
            !cancelled.load(Ordering::Acquire),
            "Wayland paste was cancelled"
        );
        self.owns_selection.mark_unchanged();
        let set = tokio::select! {
            biased;
            () = wait_for_cancel(cancelled) => Err(anyhow::anyhow!("Wayland paste was cancelled")),
            result = call::<_, ()>(&self.proxy, "SetSelection", &args) => result,
        };
        *selected = set.is_ok().then(|| Arc::from(text));
        drop(selected);
        set?;

        // XDG replies before the compositor takes ownership. Sending Ctrl+V
        // before the ownership notification could paste someone else's data.
        let confirm = async {
            loop {
                self.owns_selection.changed().await?;
                if *self.owns_selection.borrow_and_update() {
                    return Ok(());
                }
            }
        };
        let confirmed = tokio::select! {
            biased;
            () = wait_for_cancel(cancelled) => Err(anyhow::anyhow!("Wayland paste was cancelled")),
            result = timeout(CALL_TIMEOUT, confirm) => match result {
                Ok(inner) => inner,
                Err(_) => Err(anyhow::anyhow!("Wayland clipboard ownership was not confirmed")),
            },
        };
        if let Err(error) = confirmed {
            self.clear().await;
            return Err(error);
        }
        Ok(())
    }

    pub(super) async fn clear(&mut self) {
        *self.text.lock().await = None;
        if self.is_available() {
            let _ = timeout(
                CALL_TIMEOUT,
                call::<_, ()>(&self.proxy, "SetSelection", &(&self.path, Options::new())),
            )
            .await;
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.owner_task.abort();
        self.transfer_task.abort();
    }
}

async fn write_selection(
    proxy: &Proxy<'_>,
    path: &OwnedObjectPath,
    serial: u32,
    text: &str,
) -> Result<()> {
    let fd: OwnedFd = call(proxy, "SelectionWrite", &(path, serial)).await?;
    let mut writer = Sender::from_owned_fd(fd.into())?;
    timeout(CALL_TIMEOUT, writer.write_all(text.as_bytes())).await??;
    Ok(())
}
