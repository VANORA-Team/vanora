//! RFC 8489 Binding requests that find a STUN server which answers.
//!
//! libdatachannel asks a single server while it gathers candidates, picked at
//! random. Asking the user's servers here first keeps their order and leaves
//! out the ones that are down.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

/// Whether `frame` is a success response to `request`.
fn answers(frame: &[u8], request: &[u8; 20]) -> bool {
    frame.get(..2) == Some(&[1, 1]) && frame.get(4..20) == Some(&request[4..])
}

/// The most STUN servers a user can set: they share one discovery deadline.
pub(crate) const MAX_SERVERS: usize = 4;
/// How long the search may take over all servers.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

/// Check a user's `host:port` STUN servers and drop repeated ones.
pub(crate) fn parse_servers(servers: &[String]) -> Result<Vec<String>> {
    let mut parsed = Vec::new();
    for server in servers {
        let server = server.trim();
        let (host, port) = server
            .rsplit_once(':')
            .context("a STUN server needs a port")?;
        ensure!(
            port.bytes().all(|byte| byte.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|port| port != 0),
            "invalid STUN server port"
        );
        // An IPv6 address keeps its brackets, so its colons cannot be read
        // as the port separator.
        url::Host::parse(host).context("invalid STUN server host")?;
        let server = server.to_ascii_lowercase();
        if !parsed.contains(&server) {
            parsed.push(server);
        }
    }
    ensure!(
        parsed.len() <= MAX_SERVERS,
        "at most {MAX_SERVERS} STUN servers can be set"
    );
    Ok(parsed)
}

/// The first of `servers` that answers.
pub(crate) async fn first_available(servers: &[String]) -> Option<&str> {
    // Every server gets its share of the deadline, name lookup included, so
    // one that never answers cannot use up the time of those after it.
    let share = DISCOVERY_TIMEOUT / servers.len().max(1) as u32;
    for server in servers {
        if let Ok(Ok(())) = timeout(share, query(server)).await {
            return Some(server);
        }
    }
    None
}

async fn query(server: &str) -> Result<()> {
    let server = lookup_host(server)
        .await?
        .filter(|address| !address.ip().is_unspecified() && !address.ip().is_multicast())
        // Most networks have IPv4, while a name can have IPv6 anywhere.
        .min_by_key(std::net::SocketAddr::is_ipv6)
        .context("STUN address unavailable")?;
    let any = if server.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = UdpSocket::bind(any).await?;
    let mut request = [0; 20];
    request[1] = 1;
    request[4..8].copy_from_slice(&COOKIE);
    SystemRandom::new()
        .fill(&mut request[8..])
        .map_err(|_| anyhow::anyhow!("random source unavailable"))?;
    let mut reply = [0; 1024];
    for delay in [350, 750] {
        socket.send_to(&request, server).await?;
        if let Ok(Ok((size, from))) =
            timeout(Duration::from_millis(delay), socket.recv_from(&mut reply)).await
            && from == server
            && answers(&reply[..size], &request)
        {
            return Ok(());
        }
    }
    bail!("STUN server did not answer")
}
