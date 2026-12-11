//! The requests of a link card: the page or the oEmbed answer, then the
//! picture. Each request has a time limit, at most [`MAX_REDIRECTS`]
//! redirects, and a size limit. The resolver refuses each address that is
//! not on the public internet, also after a redirect, so a link cannot make
//! the app read a device of the local network. No line of the log has an
//! address.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

/// The most bytes of a page that the app reads. The tags are in the head.
pub(super) const PAGE_MAX_BYTES: u64 = 1024 * 1024;
/// The largest picture that the app reads.
pub(super) const IMAGE_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// The most redirects of one request.
pub(super) const MAX_REDIRECTS: u32 = 5;
/// The time limit of one request, redirects included.
const REQUEST_LIMIT: Duration = Duration::from_secs(10);
const CONNECT_LIMIT: Duration = Duration::from_secs(5);

/// A resolver that keeps only public addresses.
#[derive(Debug, Default)]
struct PublicOnly(DefaultResolver);

impl Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let found = self.0.resolve(uri, config, timeout)?;
        let mut kept = self.empty();
        for address in found.iter().filter(|address| is_public(address.ip())) {
            kept.push(*address);
        }
        if kept.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(kept)
    }
}

/// An HTTP client for one card. It does not use a proxy of the environment:
/// the resolver would then check only the proxy.
pub(super) fn agent(user_agent: &str) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(MAX_REDIRECTS)
        .user_agent(user_agent)
        .timeout_connect(Some(CONNECT_LIMIT))
        .timeout_global(Some(REQUEST_LIMIT))
        .build();
    ureq::Agent::with_parts(config, DefaultConnector::new(), PublicOnly::default())
}

/// The text of `url`, and the address that it came from after redirects.
/// `None` when the answer is not a success, not of `accept` type, or fails.
pub(super) fn text(agent: &ureq::Agent, url: &str, accept: &[&str]) -> Option<(String, String)> {
    let mut response = agent.get(url).call().ok()?;
    let mime = response
        .body()
        .mime_type()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !accept.iter().any(|kind| mime == *kind) {
        return None;
    }
    let final_url = ureq::ResponseExt::get_uri(&response).to_string();
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(PAGE_MAX_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some((final_url, String::from_utf8_lossy(&bytes).into_owned()))
}

/// The bytes of a picture. `None` over [`IMAGE_MAX_BYTES`] or when the
/// answer is not an image.
pub(super) fn image(agent: &ureq::Agent, url: &str) -> Option<Vec<u8>> {
    let mut response = agent.get(url).call().ok()?;
    let mime = response
        .body()
        .mime_type()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !mime.starts_with("image/") {
        return None;
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(IMAGE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= IMAGE_MAX_BYTES && !bytes.is_empty()).then_some(bytes)
}

/// The address is on the public internet: not loopback, private, link
/// local, shared (carrier NAT), multicast, documentation, or unspecified.
/// An IPv6 address that holds an IPv4 address gets the IPv4 rules.
pub(super) fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            is_public_v6(v6)
        }
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(address.is_unspecified()
        || address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_broadcast()
        || address.is_multicast()
        || address.is_documentation()
        || a == 0
        // 100.64.0.0/10: shared address space of carrier NAT.
        || (a == 100 && (64..128).contains(&b))
        // 192.0.0.0/24: protocol assignments.
        || (a == 192 && b == 0 && c == 0)
        // 198.18.0.0/15: benchmark networks.
        || (a == 198 && (b == 18 || b == 19))
        // 240.0.0.0/4: reserved.
        || a >= 240)
}

fn is_public_v6(address: Ipv6Addr) -> bool {
    let first = address.segments()[0];
    !(address.is_unspecified()
        || address.is_loopback()
        || address.is_multicast()
        // fc00::/7: unique local.
        || (first & 0xfe00) == 0xfc00
        // fe80::/10: link local.
        || (first & 0xffc0) == 0xfe80
        // fec0::/10: old site local.
        || (first & 0xffc0) == 0xfec0
        // 2001:db8::/32: documentation.
        || (first == 0x2001 && address.segments()[1] == 0x0db8)
        // 64:ff9b:1::/48 and the IPv4-compatible ::a.b.c.d form.
        || (first == 0x0064 && address.segments()[1] == 0xff9b && address.segments()[2] == 1)
        || address.segments()[..6].iter().all(|segment| *segment == 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(text: &str) -> bool {
        is_public(text.parse().expect("address"))
    }

    #[test]
    fn local_and_private_addresses_are_refused() {
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.0.70",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.0.1",
            "192.0.0.8",
            "192.0.2.1",
            "240.0.0.1",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.1",
            "::127.0.0.1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
        ] {
            assert!(!public(address), "{address}");
        }
    }

    #[test]
    fn internet_addresses_pass() {
        for address in [
            "1.1.1.1",
            "157.240.1.35",
            "100.128.0.1",
            "172.32.0.1",
            "2a03:2880:f12f:83:face:b00c:0:25de",
            "::ffff:8.8.8.8",
        ] {
            assert!(public(address), "{address}");
        }
    }

    #[test]
    fn the_resolver_refuses_a_loopback_literal_with_no_network() {
        let agent = agent(super::super::sites::PAGE_AGENT);
        assert!(text(&agent, "http://127.0.0.1:9/", &["text/html"]).is_none());
        assert!(image(&agent, "http://[::1]:9/x.png").is_none());
    }
}
