//! Managed Chromium and Firefox browser sessions.

mod chromium;
mod firefox;
mod profile;

use std::{
    future::Future,
    io::Cursor,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::Duration,
};

use crate::protocol::browser_use::{
    Delivery, Engine, ErrorCode, Failure, LaunchOptions, Reply, Request, Screenshot, Tab,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader};
use url::{Host, Url};

const MAX_URL_BYTES: usize = 16 * 1024;
const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a page may take to load. The whole request must fit in the time
/// that the browser tool gives it.
const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(20);
const ALLOW_PRIVATE_NETWORKS_ENV: &str = "VANORA_BROWSER_ALLOW_PRIVATE_NETWORKS";

/// Controls which network origins a managed browser session is allowed to visit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NavigationPolicy {
    /// Allow navigating to loopback, RFC 1918 private, link-local, CGNAT, and IMDS origins.
    pub allow_private_networks: bool,
}

impl NavigationPolicy {
    pub const fn allow_private_networks() -> Self {
        Self {
            allow_private_networks: true,
        }
    }

    /// Reads optional private-network opt-in from `VANORA_BROWSER_ALLOW_PRIVATE_NETWORKS`.
    pub fn from_env() -> Self {
        let allow_private_networks =
            std::env::var(ALLOW_PRIVATE_NETWORKS_ENV)
                .ok()
                .is_some_and(|value| {
                    let value = value.trim();
                    value == "1" || value.eq_ignore_ascii_case("true")
                });
        Self {
            allow_private_networks,
        }
    }
}

/// One browser process tree and its private profile.
pub struct Browser {
    backend: Option<Backend>,
    policy: NavigationPolicy,
}

enum Backend {
    Chromium(Box<chromium::Chromium>),
    Firefox(Box<firefox::Firefox>),
}

impl Browser {
    pub async fn launch(options: LaunchOptions) -> Result<Self, Failure> {
        Self::launch_with_policy(options, NavigationPolicy::from_env()).await
    }

    pub async fn launch_with_policy(
        options: LaunchOptions,
        policy: NavigationPolicy,
    ) -> Result<Self, Failure> {
        let backend = match options.engine {
            Engine::Chromium => Backend::Chromium(Box::new(
                chromium::Chromium::launch(&options, policy).await?,
            )),
            Engine::Firefox => {
                Backend::Firefox(Box::new(firefox::Firefox::launch(&options, policy).await?))
            }
        };
        Ok(Self {
            backend: Some(backend),
            policy,
        })
    }

    pub async fn execute(&mut self, request: Request) -> Result<Reply, Failure> {
        validate(&request)?;
        if let Request::Open { url } | Request::Navigate { url, .. } = &request {
            validate_navigation_url(url, self.policy).await?;
        }
        let result = match self.backend.as_mut() {
            Some(Backend::Chromium(browser)) => browser.execute(request).await,
            Some(Backend::Firefox(browser)) => browser.execute(request).await,
            None => Err(Failure::new(
                ErrorCode::NotRunning,
                "No managed browser is running.",
            )),
        };

        if result.as_ref().is_err_and(ends_browser) {
            let _ = self.stop().await;
        }
        result
    }

    pub async fn stop(&mut self) -> Result<(), Failure> {
        match self.backend.take() {
            Some(Backend::Chromium(mut browser)) => browser.stop().await,
            Some(Backend::Firefox(mut browser)) => browser.stop().await,
            None => Ok(()),
        }
    }

    pub fn is_running(&mut self) -> bool {
        match self.backend.as_mut() {
            Some(Backend::Chromium(browser)) => browser.is_running(),
            Some(Backend::Firefox(browser)) => browser.is_running(),
            None => false,
        }
    }

    pub fn version(&self) -> &str {
        match self.backend.as_ref() {
            Some(Backend::Chromium(browser)) => browser.version(),
            Some(Backend::Firefox(browser)) => browser.version(),
            None => "",
        }
    }
}

/// Whether the browser must stop after `failure`: its connection is lost, or
/// input was not acknowledged, and only the end of the process releases what
/// that left behind. A page that did not load is no reason to stop.
pub(crate) fn ends_browser(failure: &Failure) -> bool {
    connection_lost(failure)
        || (failure.delivery == Delivery::Unknown && failure.code != ErrorCode::NavigationFailed)
}

fn connection_lost(failure: &Failure) -> bool {
    matches!(
        failure.code,
        ErrorCode::Disconnected
            | ErrorCode::TimedOut
            | ErrorCode::ProtocolError
            | ErrorCode::Cancelled
    )
}

/// Whether the page of a navigation must not stay open, because its address is
/// blocked or could not be checked.
fn must_leave_page(failure: &Failure) -> bool {
    failure.code == ErrorCode::PermissionDenied
        || (failure.code == ErrorCode::NavigationFailed && failure.delivery == Delivery::NotSent)
}

/// What a failure means after the browser took a navigation. While the browser
/// is `connected`, the page did not load, or is still loading if the delivery
/// is unknown.
fn navigation_failure(failure: Failure, connected: bool) -> Failure {
    if !connected {
        return Failure::unknown(failure.code, failure.message);
    }
    Failure {
        code: ErrorCode::NavigationFailed,
        delivery: match failure.delivery {
            Delivery::Delivered => Delivery::Delivered,
            Delivery::NotSent | Delivery::Unknown => Delivery::Unknown,
        },
        message: failure.message,
    }
}

/// Close the new tab of an `open` request whose page did not load. A page that
/// may still be loading keeps its tab.
async fn finish_open<Closing>(
    navigation: Result<Reply, Failure>,
    close: impl FnOnce() -> Closing,
) -> Result<Reply, Failure>
where
    Closing: Future<Output = Result<(), Failure>>,
{
    match navigation {
        Err(failure) if failure.delivery != Delivery::Unknown => match close().await {
            Err(error)
                if failure.code == ErrorCode::PermissionDenied || connection_lost(&error) =>
            {
                Err(Failure::unknown(error.code, error.message))
            }
            _ => Err(failure),
        },
        navigation => navigation,
    }
}

fn validate(request: &Request) -> Result<(), Failure> {
    match request {
        Request::Open { url } | Request::Navigate { url, .. } => {
            parse_web_url(url)?;
        }
        Request::Fill { text, .. } if text.len() > 16 * 1024 => {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                "Browser input cannot exceed 16 KiB.",
            ));
        }
        Request::Scroll {
            delta_x, delta_y, ..
        } if delta_x.unsigned_abs() > 100_000 || delta_y.unsigned_abs() > 100_000 => {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                "Browser scroll distance exceeds the supported range.",
            ));
        }
        _ => {}
    }
    Ok(())
}

fn parse_web_url(raw: &str) -> Result<Url, Failure> {
    if raw.len() > MAX_URL_BYTES {
        return Err(Failure::new(
            ErrorCode::InvalidRequest,
            "Navigation requires an HTTP or HTTPS URL without embedded credentials.",
        ));
    }
    let parsed = Url::parse(raw).map_err(|_| {
        Failure::new(
            ErrorCode::InvalidRequest,
            "Navigation requires an HTTP or HTTPS URL without embedded credentials.",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(Failure::new(
            ErrorCode::InvalidRequest,
            "Navigation requires an HTTP or HTTPS URL without embedded credentials.",
        ));
    }
    Ok(parsed)
}

pub(crate) fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    // 0.0.0.0/8 ("this network")
    octets[0] == 0
        || ip.is_loopback()
        || ip.is_private()
        // 169.254.0.0/16 covers link-local and cloud IMDS endpoints (169.254.169.254).
        || ip.is_link_local()
        // 100.64.0.0/10 covers CGNAT / shared address space and Alibaba Cloud IMDS (100.100.100.200).
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // 192.0.0.0/24 IETF protocol assignments
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        // 198.18.0.0/15 benchmarking
        || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
        // 240.0.0.0/4 reserved
        || octets[0] >= 240
}

pub(crate) fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped().or_else(|| ip.to_ipv4()) {
        return is_blocked_ipv4(mapped);
    }
    let segments = ip.segments();
    // NAT64 well-known prefix 64:ff9b::/96 embeds an IPv4 address in the final 32 bits.
    if segments[0] == 0x0064
        && segments[1] == 0xff9b
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0
        && segments[5] == 0
    {
        let embedded = Ipv4Addr::from(((u32::from(segments[6])) << 16) | u32::from(segments[7]));
        return is_blocked_ipv4(embedded);
    }
    // 6to4 prefix 2002::/16 embeds an IPv4 address in segments 1..3.
    if segments[0] == 0x2002 {
        let embedded = Ipv4Addr::from(((u32::from(segments[1])) << 16) | u32::from(segments[2]));
        return is_blocked_ipv4(embedded);
    }
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        // Unique Local Addresses fc00::/7 (includes AWS IPv6 IMDS fd00:ec2::254).
        || (segments[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (segments[0] & 0xffc0) == 0xfe80
        // Deprecated site-local fec0::/10
        || (segments[0] & 0xffc0) == 0xfec0
        // Documentation 2001:db8::/32
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        // Local-use NAT64 64:ff9b:1::/48
        || (segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001)
        // Discard-only 100::/64
        || (segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0)
}

pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

pub(crate) fn is_blocked_domain(domain: &str) -> bool {
    let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty()
        || normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
        || normalized.ends_with(".localdomain")
        || normalized.ends_with(".home.arpa")
        || matches!(
            normalized.as_str(),
            "metadata" | "metadata.goog" | "metadata.google.internal" | "instance-data"
        )
    {
        return true;
    }
    normalized.parse::<IpAddr>().is_ok_and(is_blocked_ip)
}

fn blocked_origin_failure() -> Failure {
    Failure::new(
        ErrorCode::PermissionDenied,
        "Navigation to loopback, private, CGNAT, or metadata network addresses is blocked by default.",
    )
}

pub(crate) fn is_controllable_url(url: &str, policy: NavigationPolicy) -> bool {
    if url == "about:blank" {
        return true;
    }
    let Ok(parsed) = parse_web_url(url) else {
        return false;
    };
    if policy.allow_private_networks {
        return true;
    }
    match parsed.host() {
        Some(Host::Ipv4(ip)) => !is_blocked_ipv4(ip),
        Some(Host::Ipv6(ip)) => !is_blocked_ipv6(ip),
        Some(Host::Domain(domain)) => !is_blocked_domain(domain),
        None => false,
    }
}

pub(crate) async fn validate_navigation_url(
    url: &str,
    policy: NavigationPolicy,
) -> Result<(), Failure> {
    validate_url_with_resolver(url, policy, false, resolve_host_ips).await
}

pub(crate) async fn validate_landing_url(
    url: &str,
    policy: NavigationPolicy,
) -> Result<(), Failure> {
    validate_url_with_resolver(url, policy, true, resolve_host_ips).await
}

async fn resolve_host_ips(host: String, port: u16) -> Result<Vec<IpAddr>, Failure> {
    let lookup = tokio::time::timeout(DNS_LOOKUP_TIMEOUT, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| {
            Failure::new(
                ErrorCode::NavigationFailed,
                "Timed out resolving the destination hostname.",
            )
        })?
        .map_err(|_| {
            Failure::new(
                ErrorCode::NavigationFailed,
                "Could not resolve the destination hostname.",
            )
        })?;
    let ips: Vec<IpAddr> = lookup.map(|addr| addr.ip()).collect();
    if ips.is_empty() {
        return Err(Failure::new(
            ErrorCode::NavigationFailed,
            "Destination hostname resolved to no IP addresses.",
        ));
    }
    Ok(ips)
}

async fn validate_url_with_resolver<F, Fut>(
    url: &str,
    policy: NavigationPolicy,
    allow_about_blank: bool,
    resolver: F,
) -> Result<(), Failure>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = Result<Vec<IpAddr>, Failure>>,
{
    if allow_about_blank && url == "about:blank" {
        return Ok(());
    }
    let parsed = parse_web_url(url)?;
    if policy.allow_private_networks {
        return Ok(());
    }
    match parsed.host() {
        Some(Host::Ipv4(ip)) => {
            if is_blocked_ipv4(ip) {
                return Err(blocked_origin_failure());
            }
            Ok(())
        }
        Some(Host::Ipv6(ip)) => {
            if is_blocked_ipv6(ip) {
                return Err(blocked_origin_failure());
            }
            Ok(())
        }
        Some(Host::Domain(domain)) => {
            if is_blocked_domain(domain) {
                return Err(blocked_origin_failure());
            }
            let port = parsed.port_or_known_default().unwrap_or(80);
            let ips = resolver(domain.to_owned(), port).await?;
            if ips.is_empty() {
                return Err(Failure::new(
                    ErrorCode::NavigationFailed,
                    "Destination hostname resolved to no IP addresses.",
                ));
            }
            if ips.into_iter().any(is_blocked_ip) {
                return Err(blocked_origin_failure());
            }
            Ok(())
        }
        None => Err(Failure::new(
            ErrorCode::InvalidRequest,
            "Navigation requires an HTTP or HTTPS URL without embedded credentials.",
        )),
    }
}

fn screenshot(tab: Tab, encoded_png: &str) -> Result<Reply, Failure> {
    const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
    const MAX_PIXELS: u64 = 32 * 1024 * 1024;

    if encoded_png.len() > MAX_PNG_BYTES.div_ceil(3) * 4 {
        return Err(Failure::new(
            ErrorCode::CaptureFailed,
            "Browser screenshot exceeds the image size limit.",
        ));
    }
    let png = STANDARD
        .decode(encoded_png)
        .map_err(|_| Failure::new(ErrorCode::CaptureFailed, "Invalid browser screenshot."))?;
    let (width, height) = ImageReader::with_format(Cursor::new(&png), ImageFormat::Png)
        .into_dimensions()
        .map_err(|_| Failure::new(ErrorCode::CaptureFailed, "Invalid browser screenshot."))?;
    if png.len() > MAX_PNG_BYTES
        || width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(Failure::new(
            ErrorCode::CaptureFailed,
            "Browser screenshot exceeds the image size limit.",
        ));
    }

    Ok(Reply::Screenshot {
        screenshot: Screenshot {
            tab,
            width,
            height,
            png,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_loopback_private_cgnat_imds_and_mapped_ips_by_default() {
        let default = NavigationPolicy::default();
        for blocked in [
            "http://127.0.0.1/",
            "http://127.0.0.2:7717/v2/sessions",
            "http://0.0.0.0/",
            "http://0.1.2.3/",
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "http://100.100.100.200/latest/meta-data/",
            "http://100.127.255.254/",
            "http://[::1]:7717/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[::ffff:100.64.0.1]/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[fc00::1]/",
            "http://[fe80::1]/",
            "http://[64:ff9b::169.254.169.254]/",
            "http://[2002:7f00:0001::1]/",
            "http://localhost:8080/",
            "http://sub.localhost/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata.goog/",
            "http://service.internal/",
            "http://printer.local/",
        ] {
            assert!(
                !is_controllable_url(blocked, default),
                "expected {blocked} to be blocked by default"
            );
        }

        for allowed in [
            "about:blank",
            "https://93.184.216.34/",
            "https://1.1.1.1/",
            "https://[2606:2800:220:1:248:1893:25c8:1946]/",
            "https://example.com/",
        ] {
            assert!(
                is_controllable_url(allowed, default),
                "expected {allowed} to be allowed"
            );
        }

        // Explicit opt-in permits loopback but still blocks non-web schemes and
        // embedded credentials.
        let opt_in = NavigationPolicy::allow_private_networks();
        assert!(is_controllable_url("http://127.0.0.1:8080/first", opt_in));
        assert!(is_controllable_url("http://localhost:3000/", opt_in));
        assert!(!is_controllable_url("file:///etc/passwd", opt_in));
        assert!(!is_controllable_url("javascript:alert(1)", opt_in));
        assert!(!is_controllable_url(
            "http://user:pass@127.0.0.1:8080/",
            opt_in
        ));
    }

    #[tokio::test]
    async fn a_page_that_does_not_load_leaves_the_browser_running() {
        let refused = Failure {
            code: ErrorCode::NavigationFailed,
            message: "refused".to_owned(),
            delivery: Delivery::Delivered,
        };
        let no_reply = || Failure::unknown(ErrorCode::TimedOut, "no reply");
        for (failure, closes_tab, ends) in [
            (navigation_failure(refused, true), true, false),
            // This page may still be loading.
            (navigation_failure(no_reply(), true), false, false),
            (navigation_failure(no_reply(), false), false, true),
            (
                Failure::unknown(ErrorCode::InputFailed, "in doubt"),
                false,
                true,
            ),
        ] {
            let closed = std::cell::Cell::new(false);
            let failure = finish_open(Err(failure), || async {
                closed.set(true);
                Ok(())
            })
            .await
            .unwrap_err();
            assert_eq!(closed.get(), closes_tab, "{failure:?}");
            assert_eq!(ends_browser(&failure), ends, "{failure:?}");
        }
    }

    #[tokio::test]
    async fn dns_resolution_blocks_domains_resolving_to_private_cgnat_or_imds_ips() {
        let policy = NavigationPolicy::default();

        for resolved in [
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            vec![IpAddr::V4(Ipv4Addr::new(100, 64, 1, 2))],
            vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
            vec![
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            ],
            vec![IpAddr::V6("fd00:ec2::254".parse().unwrap())],
        ] {
            let error = validate_url_with_resolver("https://rebind.example/", policy, false, {
                let ips = resolved.clone();
                move |_, _| async move { Ok(ips) }
            })
            .await
            .unwrap_err();
            assert_eq!(error.code, ErrorCode::PermissionDenied, "{resolved:?}");
        }

        validate_url_with_resolver("https://public.example/", policy, false, |_, _| async {
            Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))])
        })
        .await
        .unwrap();

        let lookup_failed =
            validate_url_with_resolver("https://nxdomain.example/", policy, false, |_, _| async {
                Err(Failure::new(
                    ErrorCode::NavigationFailed,
                    "DNS lookup failed",
                ))
            })
            .await
            .unwrap_err();
        assert_eq!(lookup_failed.code, ErrorCode::NavigationFailed);

        // Post-redirect landing validation permits about:blank, while direct navigation does not.
        validate_url_with_resolver("about:blank", policy, true, |_, _| async {
            unreachable!("about:blank does not perform DNS lookup")
        })
        .await
        .unwrap();
        let blank_nav = validate_url_with_resolver("about:blank", policy, false, |_, _| async {
            unreachable!()
        })
        .await
        .unwrap_err();
        assert_eq!(blank_nav.code, ErrorCode::InvalidRequest);
    }
}
