//! The LAN listeners of a Core that started on loopback, open while Remote is on.
//!
//! Every Core starts the same way whether Remote is on or not, on loopback. It
//! listens where paired devices can reach it only while Remote is on, so a
//! computer that never uses Remote exposes nothing to its network and asks
//! for no firewall permission.

use std::{
    net::{SocketAddr, TcpListener},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::Router;
use axum_server::{Handle, tls_rustls::RustlsConfig};

use crate::{
    remote::{
        RemoteOptions,
        options::{NoLanAddress, lan_listen_addresses},
    },
    server::{https, sync::mutex_lock},
};

/// How long closing the LAN listeners waits for requests in progress.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

pub(crate) struct LanListeners {
    app: Router,
    tls: RustlsConfig,
    runtime: tokio::runtime::Handle,
    /// Set from the moment Remote turns on until it turns off.
    open: Mutex<Option<Open>>,
}

/// Where the Core listens while Remote is on, which is nowhere as long as the
/// computer has no network.
#[derive(Default)]
struct Open {
    /// The settings the listeners follow. A listen address saved since then
    /// applies the next time Remote turns on.
    options: Arc<RemoteOptions>,
    /// Primary first.
    listeners: Vec<Listener>,
    /// Addresses that could not be listened on, so that each is reported once.
    unavailable: Vec<SocketAddr>,
}

impl Open {
    fn addresses(&self) -> Vec<SocketAddr> {
        self.listeners
            .iter()
            .map(|listener| listener.local)
            .collect()
    }
}

struct Listener {
    /// The address it was opened for, where port 0 stands for any free one.
    wanted: SocketAddr,
    local: SocketAddr,
    handle: Handle<SocketAddr>,
}

impl Listener {
    fn close(&self) {
        self.handle.graceful_shutdown(Some(CLOSE_GRACE));
    }
}

impl LanListeners {
    /// Serves `app` with `tls` on the LAN when opened. Call it on the Core's
    /// runtime.
    pub(crate) fn new(app: Router, tls: RustlsConfig) -> Self {
        Self {
            app,
            tls,
            runtime: tokio::runtime::Handle::current(),
            open: Mutex::new(None),
        }
    }

    /// Listens where the Remote settings say, or on every active private
    /// address, until [`Self::close`]. This fails while the computer has no
    /// such address; [`Self::follow`] listens as soon as it has one.
    pub(crate) fn open(&self) -> Result<()> {
        let mut open = mutex_lock(&self.open);
        let open = open.get_or_insert_default();
        if open.listeners.is_empty() {
            self.listen_where_set(open)?;
        }
        Ok(())
    }

    /// Follows the computer's private addresses while Remote is on, because a
    /// Core can start before the network is up and a laptop changes networks.
    pub(crate) fn follow(&self) {
        let mut open = mutex_lock(&self.open);
        let Some(current) = open.as_mut() else {
            return;
        };
        if current.listeners.is_empty() {
            let _ = self.listen_where_set(current);
            return;
        }
        // Requests look these addresses up, so they must not have to wait
        // until the system has listed its interfaces.
        let options = Arc::clone(&current.options);
        drop(open);
        let wanted = match lan_listen_addresses(&options) {
            Ok(wanted) => wanted,
            Err(error) if error.is::<NoLanAddress>() => Vec::new(),
            // The interfaces could not be read, which says nothing about them.
            Err(_) => return,
        };
        // Remote can be off by now, or on again with other settings.
        if let Some(current) = mutex_lock(&self.open)
            .as_mut()
            .filter(|open| Arc::ptr_eq(&open.options, &options))
        {
            let _ = self.listen(current, &wanted);
        }
    }

    /// Where the Core listens on the LAN now, primary first.
    pub(crate) fn addresses(&self) -> Vec<SocketAddr> {
        mutex_lock(&self.open)
            .as_ref()
            .map(Open::addresses)
            .unwrap_or_default()
    }

    /// Stops listening on the LAN; requests in progress get a moment to end.
    pub(crate) fn close(&self) {
        if let Some(open) = mutex_lock(&self.open).take() {
            open.listeners.iter().for_each(Listener::close);
        }
    }

    fn listen_where_set(&self, open: &mut Open) -> Result<()> {
        open.options = Arc::new(RemoteOptions::load()?);
        let wanted = lan_listen_addresses(&open.options)?;
        self.listen(open, &wanted)
    }

    /// Listens on the `wanted` addresses and no others. Listeners that are on
    /// one of them stay, with their connections.
    ///
    /// One address can be unavailable for reasons that leave the rest usable,
    /// such as another program on that interface's port or an interface going
    /// away, so paired devices can still reach the Core on the others. This
    /// only fails when the Core can listen on none of them.
    fn listen(&self, open: &mut Open, wanted: &[SocketAddr]) -> Result<()> {
        let mut earlier = std::mem::take(&mut open.listeners);
        open.unavailable.retain(|address| wanted.contains(address));
        let mut failure = None;
        for &address in wanted {
            let listener = match earlier
                .iter()
                .position(|listener| listener.wanted == address)
            {
                Some(index) => Ok(earlier.swap_remove(index)),
                None => self.serve(address),
            };
            match listener {
                Ok(listener) => {
                    open.unavailable.retain(|other| *other != address);
                    open.listeners.push(listener);
                }
                Err(error) => {
                    if !open.unavailable.contains(&address) {
                        eprintln!("vanora: skipping unavailable LAN address {address}: {error:#}");
                        open.unavailable.push(address);
                    }
                    failure.get_or_insert(error.context(format!("listen on {address}")));
                }
            }
        }
        earlier.iter().for_each(Listener::close);
        match failure {
            Some(error) if open.listeners.is_empty() => Err(error),
            _ => Ok(()),
        }
    }

    fn serve(&self, address: SocketAddr) -> Result<Listener> {
        let socket = TcpListener::bind(address)?;
        socket.set_nonblocking(true)?;
        let local = socket.local_addr()?;
        let handle = Handle::new();
        // Pairing finds a device's invitation by the listener it reached.
        let service = self.app.clone().layer(axum::Extension(local));
        let server = https::server(socket, self.tls.clone(), true)
            .context("create a LAN listener")?
            .handle(handle.clone())
            .serve(service.into_make_service_with_connect_info::<SocketAddr>());
        self.runtime.spawn(async move {
            if let Err(error) = server.await {
                eprintln!("vanora: the LAN listener on {local} stopped: {error:#}");
            }
        });
        Ok(Listener {
            wanted: address,
            local,
            handle,
        })
    }
}

#[cfg(test)]
mod tests {
    use axum::routing::get;
    use tokio::sync::Notify;

    use super::*;

    #[tokio::test]
    async fn a_new_address_is_added_without_disturbing_the_others() -> Result<()> {
        let keys = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let certificate = keys.cert.pem();
        let tls = RustlsConfig::from_pem(
            certificate.clone().into_bytes(),
            keys.signing_key.serialize_pem().into_bytes(),
        )
        .await?;
        let (started, finish) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let app = Router::new().route(
            "/",
            get({
                let (started, finish) = (Arc::clone(&started), Arc::clone(&finish));
                move || async move {
                    started.notify_one();
                    finish.notified().await;
                }
            }),
        );
        let listeners = LanListeners::new(app, tls);
        let mut open = Open::default();

        // An address that cannot be used yet leaves the others listening.
        let busy = TcpListener::bind("127.0.0.1:0")?;
        let late = busy.local_addr()?;
        let first = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        assert!(listeners.listen(&mut open, &[late]).is_err());
        listeners.listen(&mut open, &[late, first])?;
        assert_eq!(open.addresses(), [first]);

        let client = reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(reqwest::Certificate::from_pem(certificate.as_bytes())?)
            .build()?;
        let reply = tokio::spawn(client.get(format!("https://{first}")).send());
        started.notified().await;
        drop(busy);
        listeners.listen(&mut open, &[late, first])?;
        assert_eq!(open.addresses(), [late, first]);

        // The connection is still the one of the same listener.
        finish.notify_one();
        reply.await??.error_for_status()?;
        assert_eq!(open.listeners[1].handle.connection_count(), 1);

        listeners.listen(&mut open, &[late])?;
        assert_eq!(open.addresses(), [late]);
        Ok(())
    }
}
