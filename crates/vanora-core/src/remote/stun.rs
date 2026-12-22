//! RFC 8489 Binding requests from the same sockets that later carry QUIC.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

pub(crate) fn public(addr: SocketAddr) -> bool {
    if addr.port() < 1024 {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            a != 0
                && a < 224
                && !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && (b == 18 || b == 19))
        }
        IpAddr::V6(ip) => {
            (ip.segments()[0] & 0xe000) == 0x2000 && ip.segments()[..2] != [0x2001, 0xdb8]
        }
    }
}

fn mapped(frame: &[u8], request: &[u8; 20]) -> Option<SocketAddr> {
    if frame.get(..2)? != [1, 1] || frame.get(4..20)? != &request[4..] {
        return None;
    }
    let length = usize::from(u16::from_be_bytes([frame[2], frame[3]]));
    let mut attrs = frame.get(20..20 + length)?;
    while attrs.len() >= 4 {
        let ty = u16::from_be_bytes([attrs[0], attrs[1]]);
        let n = usize::from(u16::from_be_bytes([attrs[2], attrs[3]]));
        if ty == 0x0020 && (n == 8 || n == 20) {
            let value = attrs.get(4..4 + n)?;
            let port = u16::from_be_bytes([value[2] ^ COOKIE[0], value[3] ^ COOKIE[1]]);
            let mut raw = [0u8; 16];
            for (i, &v) in value[4..].iter().enumerate() {
                raw[i] = v ^ request[4 + i];
            }
            let ip = match (value[1], n) {
                (1, 8) => IpAddr::V4(Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3])),
                (2, 20) => IpAddr::V6(Ipv6Addr::from(raw)),
                _ => return None,
            };
            return Some(SocketAddr::new(ip, port));
        }
        attrs = attrs.get(4 + n.next_multiple_of(4)..)?;
    }
    None
}

/// Whether a peer may offer `addr` as a UDP candidate. Tests exchange
/// loopback candidates.
pub(crate) fn candidate(addr: SocketAddr) -> bool {
    public(addr) || cfg!(test) && addr.ip().is_loopback()
}

/// The most STUN servers a user can set: they share one discovery deadline.
pub(crate) const MAX_SERVERS: usize = 4;
/// How long discovery may take for one address family, over all servers.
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

/// Learn this computer's public address of one family from the first server
/// that answers, and return the socket it belongs to.
pub(crate) async fn discover(
    servers: &[String],
    v6: bool,
) -> Result<(std::net::UdpSocket, SocketAddr)> {
    let socket = UdpSocket::bind(if v6 { "[::]:0" } else { "0.0.0.0:0" }).await?;
    // Every server gets its share of the deadline, name lookup included, so
    // one that never answers cannot use up the time of those after it.
    let share = DISCOVERY_TIMEOUT / servers.len().max(1) as u32;
    for server in servers {
        if let Ok(Ok(address)) = timeout(share, query(&socket, server, v6)).await {
            return Ok((socket.into_std()?, address));
        }
    }
    bail!("STUN unavailable")
}

async fn query(socket: &UdpSocket, server: &str, v6: bool) -> Result<SocketAddr> {
    // The user may run a STUN server on a private network. Only the address
    // it reports has to be public.
    let server = lookup_host(server)
        .await?
        .find(|a| a.is_ipv6() == v6 && !a.ip().is_unspecified() && !a.ip().is_multicast())
        .context("STUN address unavailable")?;
    let mut request = [0; 20];
    request[1] = 1;
    request[4..8].copy_from_slice(&COOKIE);
    SystemRandom::new()
        .fill(&mut request[8..])
        .map_err(|_| anyhow::anyhow!("random source unavailable"))?;
    let mut reply = [0; 1024];
    for delay in [350, 750] {
        socket.send_to(&request, server).await?;
        if let Ok(Ok((n, from))) =
            timeout(Duration::from_millis(delay), socket.recv_from(&mut reply)).await
            && from == server
            && let Some(addr) = mapped(&reply[..n], &request)
            && addr.is_ipv6() == v6
            && candidate(addr)
        {
            return Ok(addr);
        }
    }
    bail!("STUN server did not answer")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_response_has_to_match_the_transaction_and_address_family() {
        // RFC 5769 section 2.2, XOR-MAPPED-ADDRESS and adjusted message length.
        let response = [
            1, 1, 0, 12, 0x21, 0x12, 0xa4, 0x42, 0xb7, 0xe7, 0xa7, 1, 0xbc, 0x34, 0xd6, 0x86, 0xfa,
            0x87, 0xdf, 0xae, 0, 32, 0, 8, 0, 1, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43,
        ];
        let mut request: [u8; 20] = response[..20].try_into().unwrap();
        assert_eq!(
            mapped(&response, &request),
            Some("192.0.2.1:32853".parse().unwrap())
        );
        assert!(mapped(&response[..31], &request).is_none());
        request[8] ^= 1;
        assert!(mapped(&response, &request).is_none());
        for addr in [
            "127.0.0.1:2020",
            "10.0.0.1:9000",
            "[::1]:8080",
            "[::ffff:127.0.0.1]:8080",
            "1.2.3.4:53",
        ] {
            assert!(!public(addr.parse().unwrap()));
        }
    }
}
