//! The LAN listeners of a Core that started on loopback, open while Remote is on.
//!
//! Every Core starts the same way whether Remote is on or not, on loopback. It
//! listens where paired devices can reach it only while Remote is on, so a
//! computer that never uses Remote exposes nothing to its network and asks
//! for no firewall permission.

use std::{net::SocketAddr, sync::Mutex, time::Duration};

use anyhow::{Context, Result};
use axum::Router;
use axum_server::{Handle, tls_rustls::RustlsConfig};

use crate::server::sync::mutex_lock;

/// How long closing the LAN listeners waits for requests in progress.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

pub(crate) struct LanListeners {
    app: Router,
    tls: RustlsConfig,
    runtime: tokio::runtime::Handle,
    open: Mutex<Option<Handle<SocketAddr>>>,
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
    /// address, and returns the addresses it listens on, primary first.
    pub(crate) fn open(&self) -> Result<Vec<SocketAddr>> {
        let options = crate::remote::RemoteOptions::load()?;
        let mut sockets = Vec::new();
        for address in crate::remote::options::lan_listen_addresses(&options)? {
            let socket = std::net::TcpListener::bind(address)
                .with_context(|| format!("listen on {address}"))?;
            socket.set_nonblocking(true)?;
            sockets.push(socket);
        }
        let handle = Handle::new();
        let mut addresses = Vec::with_capacity(sockets.len());
        for socket in sockets {
            let local = socket.local_addr()?;
            // Pairing finds a device's invitation by the listener it reached.
            let service = self.app.clone().layer(axum::Extension(local));
            let server = axum_server::from_tcp_rustls(socket, self.tls.clone())
                .context("create a LAN listener")?
                .handle(handle.clone())
                .serve(service.into_make_service_with_connect_info::<SocketAddr>());
            self.runtime.spawn(async move {
                if let Err(error) = server.await {
                    eprintln!("vanora: the LAN listener on {local} stopped: {error:#}");
                }
            });
            addresses.push(local);
        }
        *mutex_lock(&self.open) = Some(handle);
        Ok(addresses)
    }

    /// Stops listening on the LAN; requests in progress get a moment to end.
    pub(crate) fn close(&self) {
        if let Some(handle) = mutex_lock(&self.open).take() {
            handle.graceful_shutdown(Some(CLOSE_GRACE));
        }
    }
}
