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
        let sockets = bind_available(crate::remote::options::lan_listen_addresses(&options)?)?;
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

/// Binds every address that can be bound, in order, and skips the others.
///
/// One address can be unavailable for reasons that leave the rest usable, such
/// as another program on that interface's port or an interface going away, so
/// paired devices can still reach the Core on the others. Only when no address
/// can be bound does Remote fail to open.
fn bind_available(addresses: Vec<SocketAddr>) -> Result<Vec<std::net::TcpListener>> {
    let mut sockets = Vec::with_capacity(addresses.len());
    let mut unavailable = Vec::new();
    for address in addresses {
        let socket = std::net::TcpListener::bind(address).and_then(|socket| {
            socket.set_nonblocking(true)?;
            Ok(socket)
        });
        match socket {
            Ok(socket) => sockets.push(socket),
            Err(error) => unavailable.push((address, error)),
        }
    }
    if sockets.is_empty() && !unavailable.is_empty() {
        let (address, error) = unavailable.swap_remove(0);
        return Err(error).with_context(|| format!("listen on {address}"));
    }
    for (address, error) in unavailable {
        eprintln!("vanora: skipping unavailable LAN address {address}: {error}");
    }
    Ok(sockets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_address_leaves_the_others_listening() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = taken.local_addr().unwrap();
        let free = SocketAddr::from(([127, 0, 0, 1], 0));

        let sockets = bind_available(vec![taken, free]).unwrap();
        assert_eq!(sockets.len(), 1);
        assert_ne!(sockets[0].local_addr().unwrap(), taken);

        assert!(bind_available(vec![taken]).is_err());
    }
}
