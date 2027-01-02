use super::auth_rejection::AuthRejection;
use arc_swap::ArcSwap;
use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{request::Parts, HeaderMap},
};
use log::warn;
use std::{
    collections::HashMap,
    fmt,
    net::{IpAddr, SocketAddr},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

type Rejection = AuthRejection;

const MAX_HEADER_LENGTH: usize = 512;
pub const HEADER_TP_SESSION_ID: &str = "X-TP-Session-Id";
const MAX_CLIENT_ID_LEN: usize = 128;

/// Parses a header value as a client IP. An `ip:port` value contributes
/// only its IP; any other value is not a client IP.
fn client_ip_from_header_value(value: &str) -> Option<String> {
    let value = value.trim();
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    value.parse::<SocketAddr>().ok().map(|addr| addr.ip().to_string())
}

/// An address of the own machine or of a private network, where a reverse proxy can stand.
fn is_local_address(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// The proxies whose forwarding headers count. An empty list is unset: local addresses count as proxies.
#[derive(Debug, Clone, Default)]
pub struct TrustedProxyList {
    networks: Vec<ipnet::IpNet>,
}

impl TrustedProxyList {
    pub fn from_networks(networks: Vec<ipnet::IpNet>) -> Self { Self { networks } }

    pub fn is_empty(&self) -> bool { self.networks.is_empty() }

    /// Whether the address is a proxy whose headers count. A set list replaces the local default.
    pub fn is_proxy(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        if self.networks.is_empty() {
            is_local_address(ip)
        } else {
            self.networks.iter().any(|net| net.contains(&ip))
        }
    }
}

static ACTIVE_TRUSTED_PROXIES: LazyLock<ArcSwap<TrustedProxyList>> =
    LazyLock::new(|| ArcSwap::from_pointee(TrustedProxyList::default()));

/// Publishes the trusted-proxy list of the live config. Called when a config is published.
pub fn publish_trusted_proxies(proxies: TrustedProxyList) { ACTIVE_TRUSTED_PROXIES.store(Arc::new(proxies)); }

fn active_trusted_proxies() -> arc_swap::Guard<Arc<TrustedProxyList>> { ACTIVE_TRUSTED_PROXIES.load() }

/// Whether the live config counts the forwarding headers of this peer.
pub fn is_trusted_proxy(peer: IpAddr) -> bool { active_trusted_proxies().is_proxy(peer) }

fn parse_header_ip(value: &str) -> Option<IpAddr> {
    client_ip_from_header_value(value)?.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

/// The client in an `X-Forwarded-For` chain, which is read from the end because every proxy appends the
/// address it saw. With a list, the entries of listed proxies are skipped and the first other one is the
/// client; when all are listed, the first entry is. Without a list nobody knows whether a local entry is a
/// second proxy, so only the last entry counts, and a local one behind other addresses proves nothing.
fn client_ip_from_chain(chain: &str, proxies: &TrustedProxyList) -> Option<IpAddr> {
    let mut entries = chain.rsplit(',').map(parse_header_ip);
    let mut client = entries.next()??;
    if proxies.is_empty() {
        let is_certain = !is_local_address(client) || entries.all(|entry| entry == Some(client));
        return is_certain.then_some(client);
    }
    while proxies.is_proxy(client) {
        let Some(entry) = entries.next() else { break };
        client = entry?;
    }
    Some(client)
}

/// The client address a rule may trust. Forwarding headers only count when the peer is a proxy, and
/// two headers that name different addresses leave the client unknown: a proxy that sets one of them
/// can pass the other one on from the client. A listed proxy in `X-Real-IP` is not the client.
fn trusted_client_ip(
    peer: IpAddr,
    real_ip: Option<&str>,
    chain: Option<&str>,
    proxies: &TrustedProxyList,
) -> Option<IpAddr> {
    if !proxies.is_proxy(peer) {
        return Some(peer.to_canonical());
    }
    let is_hop = |ip: IpAddr| !proxies.is_empty() && proxies.is_proxy(ip);
    match (real_ip, chain) {
        (None, None) => Some(peer.to_canonical()),
        (Some(real_ip), None) => parse_header_ip(real_ip).filter(|ip| !is_hop(*ip)),
        (None, Some(chain)) => client_ip_from_chain(chain, proxies),
        (Some(real_ip), Some(chain)) => {
            let (real_ip, client) = (parse_header_ip(real_ip)?, client_ip_from_chain(chain, proxies)?);
            (is_hop(real_ip) || real_ip == client).then_some(client)
        }
    }
}

const MAX_WARNED_PEERS: usize = 256;
const WARNING_INTERVAL: Duration = Duration::from_hours(1);

/// Remembers the peers a warning already went to, so a repeated warning stays quiet for an hour.
#[derive(Debug, Default)]
struct ForwardingWarningLimiter {
    warned: Mutex<HashMap<IpAddr, Instant>>,
}

impl ForwardingWarningLimiter {
    fn should_warn(&self, peer: IpAddr, now: Instant) -> bool {
        let Ok(mut warned) = self.warned.lock() else {
            return false;
        };
        if let Some(last) = warned.get(&peer) {
            if now.checked_duration_since(*last).is_some_and(|ago| ago < WARNING_INTERVAL) {
                return false;
            }
        }
        if !warned.contains_key(&peer) && warned.len() >= MAX_WARNED_PEERS {
            warned.retain(|_, last| now.checked_duration_since(*last).is_some_and(|ago| ago < WARNING_INTERVAL));
            // Making room would let many peers in turn fill the log.
            if warned.len() >= MAX_WARNED_PEERS {
                return false;
            }
        }
        warned.insert(peer, now);
        true
    }
}

static FORWARDING_WARNINGS: LazyLock<ForwardingWarningLimiter> = LazyLock::new(ForwardingWarningLimiter::default);

/// Warns once per hour and peer when its forwarding headers do not lead to a client address: the peer is
/// no proxy, or it is one and the headers contradict each other.
fn warn_about_forwarding(
    peer: IpAddr,
    trusted: Option<IpAddr>,
    proxies: &TrustedProxyList,
    real_ip: Option<&str>,
    chain: &str,
) {
    if real_ip.is_none() && chain.is_empty() {
        return;
    }
    let peer = peer.to_canonical();
    if proxies.is_proxy(peer) {
        if trusted.is_none() && FORWARDING_WARNINGS.should_warn(peer, Instant::now()) {
            warn!(
                "The forwarding headers from proxy {} do not prove a client address, network rules deny such \
                 requests; if several proxies stand in a row, add all of them to reverse_proxy.trusted_proxies",
                shared::utils::sanitize_sensitive_info(&peer.to_string())
            );
        }
        return;
    }
    let names_other = real_ip.and_then(parse_header_ip).is_some_and(|ip| ip != peer)
        || chain.split(',').filter_map(parse_header_ip).any(|ip| ip != peer);
    if names_other && FORWARDING_WARNINGS.should_warn(peer, Instant::now()) {
        warn!(
            "Ignoring forwarding headers from untrusted peer {}; if a reverse proxy stands in front, \
             add its address to reverse_proxy.trusted_proxies",
            shared::utils::sanitize_sensitive_info(&peer.to_string())
        );
    }
}

/// The last `X-Real-IP` line. An unreadable value is kept: it is no address, so the client stays unknown.
fn forwarded_real_ip(headers: &HeaderMap) -> Option<String> {
    headers.get_all("x-real-ip").iter().next_back().map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

/// Several header lines are one chain. Unreadable bytes are kept as entries that are no address.
fn forwarded_chain(headers: &HeaderMap) -> String {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()))
        .collect::<Vec<_>>()
        .join(",")
}

fn trusted_ip_from_headers(headers: &HeaderMap, peer: IpAddr) -> Option<IpAddr> {
    let real_ip = forwarded_real_ip(headers);
    let real_ip = real_ip.as_deref();
    let chain = forwarded_chain(headers);
    let proxies = active_trusted_proxies();
    let trusted = trusted_client_ip(peer, real_ip, Some(chain.as_str()).filter(|chain| !chain.is_empty()), &proxies);
    warn_about_forwarding(peer, trusted, &proxies, real_ip, &chain);
    trusted
}

/// The trusted client address of one request, from its headers and peer. Falls back to the peer
/// address when the headers prove no client. For header paths that have no `Fingerprint`.
pub fn trusted_addr_from_headers(headers: &HeaderMap, peer: IpAddr) -> IpAddr {
    trusted_ip_from_headers(headers, peer).unwrap_or_else(|| peer.to_canonical())
}

fn validate_header(value: &str) -> Option<String> {
    // TODO i think this is unnecessary because axum validates the headers ?
    if value.len() <= MAX_HEADER_LENGTH && !value.contains('\0') {
        Some(value.to_string())
    } else {
        None
    }
}

/// Validates a client-generated identifier value: 1 to 128 visible ASCII characters.
/// The token delimiters `|` and `@` are rejected: both appear in session tokens.
pub fn validate_client_id(value: &str) -> Option<&str> {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_CLIENT_ID_LEN
        || !bytes.iter().all(|byte| byte.is_ascii_graphic() && *byte != b'|' && *byte != b'@')
    {
        return None;
    }
    Some(value)
}

/// Returns a short hash of a value for log output, so raw identifiers never reach logs.
pub fn short_hash_for_log(value: &str) -> String {
    let digest = blake3::hash(value.as_bytes());
    let bytes = digest.as_bytes();
    format!("{:02x}{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2], bytes[3])
}

/// Log form of a session token or lease owner: the client id of every
/// `tp:<id>` component (at the token start or right after a `|`) is
/// replaced by its short hash, then the result goes through the sensitive
/// info sanitizer like any other token value.
pub fn session_token_for_log(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut rest = token;
    loop {
        // Only a component start (the token start, or right after a `|`)
        // can carry a `tp:` id; a `tp:` inside a component stays untouched.
        if let Some(tail) = rest.strip_prefix("tp:") {
            out.push_str("tp:");
            let end = tail.find(['|', '@']).unwrap_or(tail.len());
            out.push_str(&short_hash_for_log(&tail[..end]));
            rest = &tail[end..];
        }
        // Advance past the next `|`; it starts the next component. An `@`
        // socket suffix stays inside this component and is copied with it.
        if let Some(index) = rest.find('|') {
            out.push_str(&rest[..=index]);
            rest = &rest[index + 1..];
        } else {
            out.push_str(rest);
            break;
        }
    }
    shared::utils::sanitize_sensitive_info(&out).into_owned()
}

/// The client identity a request is attributed to.
///
/// Derived from the request's headers and peer address. Both the auth layer and
/// the connection layer key on it, so it lives here rather than with either.
/// The header session id is an app-start identifier only: it does not take part
/// in equality, which keeps device semantics on `key`, `client_ip` and `addr`.
#[derive(Clone)]
pub struct Fingerprint {
    pub key: String,
    /// The address the headers name, which a client can choose. For session keys and display only.
    pub client_ip: String,
    /// The client address for rules that open something up, `None` when the request does not prove one.
    pub trusted_ip: Option<IpAddr>,
    pub addr: SocketAddr,
    pub tp_session_id: Option<Arc<str>>,
}

// Equality covers device identity only: the header session id never changes device comparisons.
impl PartialEq for Fingerprint {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.client_ip == other.client_ip && self.addr == other.addr
    }
}

impl Eq for Fingerprint {}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Fingerprint")
            .field("key", &self.key)
            .field("client_ip", &self.client_ip)
            .field("trusted_ip", &self.trusted_ip)
            .field("addr", &self.addr)
            .field("tp_session_id", &self.tp_session_id.as_ref().map(|id| short_hash_for_log(id)))
            .finish()
    }
}

impl Fingerprint {
    pub fn new(key: String, client_ip: String, addr: SocketAddr) -> Self {
        Self::new_with_tp_session_id(key, client_ip, addr, None)
    }

    pub fn new_with_tp_session_id(
        key: String,
        client_ip: String,
        addr: SocketAddr,
        tp_session_id: Option<Arc<str>>,
    ) -> Self {
        let proxies = active_trusted_proxies();
        let trusted_ip = trusted_client_ip(addr.ip(), Some(&client_ip), None, &proxies);
        Self { key, client_ip, trusted_ip, addr, tp_session_id }
    }

    /// The trusted client address, or the peer address when no trusted address is proven.
    /// For throttle and audit keys, where the peer is the safe fallback.
    pub fn trusted_addr(&self) -> IpAddr { self.trusted_ip.unwrap_or_else(|| self.addr.ip().to_canonical()) }

    pub fn with_tp_session_id(mut self, tp_session_id: Option<Arc<str>>) -> Self {
        self.tp_session_id = tp_session_id;
        self
    }

    /// The classic identity component: the fingerprint key, or the peer address for socket-bound tokens.
    pub fn classic_component(&self, socket_bound: bool) -> String {
        if socket_bound {
            self.addr.to_string()
        } else {
            self.key.clone()
        }
    }

    /// The master identity component: the header session id when present, else the classic component.
    /// Socket-bound tokens keep the peer address next to the header id.
    pub fn master_component(&self, socket_bound: bool) -> String {
        match &self.tp_session_id {
            Some(id) if socket_bound => format!("tp:{id}@{}", self.addr),
            Some(id) => format!("tp:{id}"),
            None => self.classic_component(socket_bound),
        }
    }

    pub fn from_headers_and_addr(headers: &HeaderMap, addr: SocketAddr) -> Self {
        let mut user_agent = None;
        let mut forwarded_for = None;
        let mut real_ip = None;
        let mut tp_session_id = None;
        for header in headers {
            if header.0.as_str().eq_ignore_ascii_case(axum::http::header::USER_AGENT.as_str()) {
                if let Ok(val) = header.1.to_str() {
                    user_agent = validate_header(val);
                }
            } else if header.0.as_str().eq_ignore_ascii_case("x-forwarded-for") {
                if let Ok(val) = header.1.to_str() {
                    forwarded_for = validate_header(val);
                }
            } else if header.0.as_str().eq_ignore_ascii_case("x-real-ip") {
                if let Ok(val) = header.1.to_str() {
                    real_ip = validate_header(val);
                }
            } else if header.0.as_str().eq_ignore_ascii_case(HEADER_TP_SESSION_ID) {
                if let Ok(val) = header.1.to_str() {
                    tp_session_id = validate_client_id(val).map(Arc::from);
                }
            }
        }

        // Only values that parse as an IP count as a client IP, so header
        // input cannot start a classic key with a token prefix such as `tp:`.
        // X-Forwarded-For may be a comma-separated chain; the first entry is the client.
        let client_ip = real_ip
            .as_deref()
            .and_then(client_ip_from_header_value)
            .or_else(|| {
                forwarded_for.as_deref().and_then(|list| list.split(',').next()).and_then(client_ip_from_header_value)
            })
            .unwrap_or_else(|| addr.ip().to_string());

        let ua = user_agent.unwrap_or_else(String::new);
        let key = format!("{client_ip}|{ua}");

        let trusted_ip = trusted_ip_from_headers(headers, addr.ip());

        Self { key, client_ip, trusted_ip, addr, tp_session_id }
    }
}

impl<B> FromRequestParts<B> for Fingerprint
where
    B: Send + Sync,
{
    type Rejection = Rejection;

    async fn from_request_parts(req: &mut Parts, state: &B) -> Result<Self, Self::Rejection> {
        Self::decode_request_parts(req, state).await
    }
}

impl Fingerprint {
    async fn decode_request_parts<B>(req: &mut Parts, state: &B) -> Result<Self, Rejection>
    where
        B: Send + Sync,
    {
        if let Some(fp) = req.extensions.get::<Fingerprint>() {
            return Ok(fp.clone());
        }

        let ConnectInfo(addr) = ConnectInfo::<SocketAddr>::from_request_parts(req, state)
            .await
            .map_err(|_| AuthRejection::MissingPeerAddress)?;

        Ok(Self::from_headers_and_addr(&req.headers, addr))
    }
}

#[cfg(test)]
mod tests {
    use super::{short_hash_for_log, validate_client_id, Fingerprint, HEADER_TP_SESSION_ID};
    use axum::http::{HeaderMap, HeaderValue};
    use std::{net::SocketAddr, sync::Arc};

    fn addr() -> SocketAddr { "203.0.113.7:5000".parse().unwrap() }

    fn headers_with(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("test-agent"));
        headers.insert(HEADER_TP_SESSION_ID, HeaderValue::from_str(value).unwrap());
        headers
    }

    fn proxy_list(entries: &[&str]) -> super::TrustedProxyList {
        super::TrustedProxyList::from_networks(
            entries.iter().map(|entry| entry.parse::<ipnet::IpNet>().unwrap()).collect(),
        )
    }

    #[test]
    fn a_client_cannot_name_its_own_trusted_address() {
        let trusted = |peer: &str, proxies: &super::TrustedProxyList, headers: &[(&'static str, &'static str)]| {
            let real_ip = headers.iter().find(|(name, _)| *name == "x-real-ip").map(|(_, value)| *value);
            let chain = headers
                .iter()
                .filter(|(name, _)| *name == "x-forwarded-for")
                .map(|(_, value)| *value)
                .collect::<Vec<_>>()
                .join(",");
            super::trusted_client_ip(
                peer.parse().unwrap(),
                real_ip,
                Some(chain.as_str()).filter(|chain| !chain.is_empty()),
                proxies,
            )
            .map(|ip| ip.to_string())
        };
        let some = |ip: &str| Some(ip.to_string());
        let unset = super::TrustedProxyList::default();
        let (real, chain) = ("x-real-ip", "x-forwarded-for");

        // A direct peer from outside proves only itself.
        assert_eq!(
            trusted("203.0.113.7", &unset, &[(real, "192.168.1.5"), (chain, "192.168.1.5")]),
            some("203.0.113.7")
        );
        assert_eq!(trusted("192.168.1.5", &unset, &[]), some("192.168.1.5"));
        // Behind a proxy the entry of the proxy counts, not the ones the client sent.
        assert_eq!(trusted("172.18.0.2", &unset, &[(chain, "192.168.1.5, 203.0.113.7")]), some("203.0.113.7"));
        assert_eq!(
            trusted("172.18.0.2", &unset, &[(chain, "192.168.1.5"), (chain, "203.0.113.7")]),
            some("203.0.113.7")
        );
        assert_eq!(trusted("172.18.0.2", &unset, &[(chain, "192.168.1.5")]), some("192.168.1.5"));
        assert_eq!(trusted("172.18.0.2", &unset, &[(chain, "192.168.1.5, 192.168.1.5")]), some("192.168.1.5"));
        assert_eq!(trusted("172.18.0.2", &unset, &[(real, "192.168.1.5")]), some("192.168.1.5"));
        assert_eq!(
            trusted("172.18.0.2", &unset, &[(real, "192.168.1.5"), (chain, "192.168.1.5")]),
            some("192.168.1.5")
        );
        assert_eq!(
            trusted("172.18.0.2", &unset, &[(real, "203.0.113.7"), (chain, "203.0.113.7")]),
            some("203.0.113.7")
        );
        // A client at home cannot take an address from outside or of another local network.
        assert_eq!(trusted("172.18.0.2", &unset, &[(chain, "198.51.100.9, 192.168.1.5")]), None);
        assert_eq!(trusted("172.18.0.2", &unset, &[(chain, "10.0.0.5, 192.168.1.5")]), None);
        assert_eq!(trusted("172.18.0.2", &unset, &[(real, "192.168.1.5"), (chain, "198.51.100.9, 192.168.1.5")]), None);
        // A proxy that sets one header can pass the other one on from the client.
        assert_eq!(trusted("172.18.0.2", &unset, &[(real, "192.168.1.5"), (chain, "203.0.113.7")]), None);
        assert_eq!(trusted("172.18.0.2", &unset, &[(real, "203.0.113.7"), (chain, "192.168.1.5")]), None);
        assert_eq!(trusted("172.18.0.2", &unset, &[(real, "198.51.100.1"), (chain, "203.0.113.7")]), None);
        assert_eq!(trusted("172.18.0.2", &unset, &[(real, "unknown"), (chain, "203.0.113.7")]), None);
        assert_eq!(trusted("172.18.0.2", &unset, &[(chain, "unknown")]), None);
    }

    #[test]
    fn listed_proxies_in_a_row_lead_to_the_client() {
        let trusted = |real_ip: Option<&str>, chain: &str, proxies: &super::TrustedProxyList| {
            super::trusted_client_ip("172.18.0.2".parse().unwrap(), real_ip, Some(chain), proxies)
                .map(|ip| ip.to_string())
        };
        let some = |ip: &str| Some(ip.to_string());
        let unset = super::TrustedProxyList::default();
        let listed = proxy_list(&["172.18.0.2/32", "172.18.0.3/32"]);

        // Only the list tells a second proxy from an invented chain.
        assert_eq!(trusted(None, "203.0.113.7, 172.18.0.3", &unset), None);
        assert_eq!(trusted(None, "203.0.113.7, 172.18.0.3", &listed), some("203.0.113.7"));
        assert_eq!(trusted(None, "192.168.1.5, 203.0.113.7, 172.18.0.3", &listed), some("203.0.113.7"));
        // A client at home stays at home, whatever it puts before its own entry.
        assert_eq!(trusted(None, "198.51.100.9, 192.168.1.5, 172.18.0.3", &listed), some("192.168.1.5"));
        // The address of the first proxy in X-Real-IP says nothing about the client.
        assert_eq!(trusted(Some("172.18.0.3"), "203.0.113.7, 172.18.0.3", &listed), some("203.0.113.7"));
        assert_eq!(trusted(Some("203.0.113.7"), "203.0.113.7, 172.18.0.3", &listed), some("203.0.113.7"));
        assert_eq!(trusted(Some("192.168.1.5"), "203.0.113.7, 172.18.0.3", &listed), None);
        assert_eq!(trusted(None, "203.0.113.7, unknown, 172.18.0.3", &listed), None);
        // Without a chain nothing names the client behind it.
        let alone = |real_ip: &str, proxies| {
            super::trusted_client_ip("172.18.0.2".parse().unwrap(), Some(real_ip), None, proxies)
                .map(|ip| ip.to_string())
        };
        assert_eq!(alone("172.18.0.3", &listed), None);
        assert_eq!(alone("203.0.113.7", &listed), some("203.0.113.7"));
        assert_eq!(alone("172.18.0.3", &unset), some("172.18.0.3"));
    }

    #[test]
    fn a_set_list_replaces_the_local_default() {
        let trusted = |peer: &str, proxies: &super::TrustedProxyList, chain: &str| {
            super::trusted_client_ip(peer.parse().unwrap(), None, Some(chain), proxies).map(|ip| ip.to_string())
        };
        let some = |ip: &str| Some(ip.to_string());
        let local_only = proxy_list(&["10.9.0.0/24"]);

        // A local peer outside the list is no proxy any more.
        assert_eq!(trusted("172.18.0.2", &local_only, "203.0.113.7"), some("172.18.0.2"));
        // A listed peer inside a private range is a proxy.
        assert_eq!(trusted("10.9.0.7", &local_only, "203.0.113.7"), some("203.0.113.7"));
        // A listed public peer is a proxy, and the chain skips its own entries.
        let cloud = proxy_list(&["203.0.113.0/24"]);
        assert_eq!(trusted("203.0.113.7", &cloud, "198.51.100.9, 203.0.113.7"), some("198.51.100.9"));
        assert_eq!(trusted("203.0.113.7", &cloud, "198.51.100.9"), some("198.51.100.9"));
        // When every entry is a proxy, the first entry of the chain is the client.
        let both = proxy_list(&["10.0.0.0/8", "203.0.113.0/24"]);
        assert_eq!(trusted("203.0.113.7", &both, "10.0.0.1, 203.0.113.7"), some("10.0.0.1"));
        // IPv6 peers and entries match IPv6 networks.
        let v6 = proxy_list(&["2001:db8::/32"]);
        assert_eq!(trusted("2001:db8::5", &v6, "198.51.100.9, 2001:db8::5"), some("198.51.100.9"));
        assert_eq!(trusted("2001:db8::5", &v6, "2001:db8:1::9"), some("2001:db8:1::9"));
        // IPv4-mapped IPv6 addresses count as IPv4 on both sides.
        let mapped = proxy_list(&["10.0.0.0/8"]);
        assert_eq!(trusted("::ffff:10.0.0.2", &mapped, "::ffff:198.51.100.9, ::ffff:10.0.0.9"), some("198.51.100.9"));
        // Two headers that name different non-proxy addresses contradict each other.
        let contradicted =
            super::trusted_client_ip("203.0.113.7".parse().unwrap(), Some("198.51.100.1"), Some("192.0.2.9"), &cloud);
        assert_eq!(contradicted, None);
    }

    #[test]
    fn forwarding_warning_limiter_warns_once_per_peer_per_hour() {
        let limiter = super::ForwardingWarningLimiter::default();
        let now = std::time::Instant::now();
        let peer: std::net::IpAddr = "203.0.113.7".parse().unwrap();
        let other: std::net::IpAddr = "203.0.113.8".parse().unwrap();

        assert!(limiter.should_warn(peer, now));
        assert!(!limiter.should_warn(peer, now + std::time::Duration::from_mins(59)));
        assert!(limiter.should_warn(other, now));
        assert!(limiter.should_warn(peer, now + std::time::Duration::from_hours(1)));
    }

    #[test]
    fn forwarding_warning_limiter_stays_bounded() {
        let limiter = super::ForwardingWarningLimiter::default();
        let now = std::time::Instant::now();
        let warnings = |now| {
            (0..300_u16)
                .map(|peer| std::net::Ipv4Addr::from(0x0a00_0000 + u32::from(peer)))
                .filter(|ip| limiter.should_warn(std::net::IpAddr::V4(*ip), now))
                .count()
        };
        assert_eq!(warnings(now), super::MAX_WARNED_PEERS);
        assert_eq!(warnings(now), 0);
        assert_eq!(warnings(now + super::WARNING_INTERVAL), super::MAX_WARNED_PEERS);
    }

    // Serializes the tests that publish the process-wide list or read it through the extractor.
    static PUBLISH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn trusted_addr_ignores_spoofed_headers_from_a_direct_peer() {
        let _guard = PUBLISH_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        super::publish_trusted_proxies(super::TrustedProxyList::default());
        let peer: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let with_chain = |chain: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", HeaderValue::from_str(chain).unwrap());
            Fingerprint::from_headers_and_addr(&headers, peer)
        };
        let first = with_chain("198.51.100.1");
        let second = with_chain("198.51.100.2");

        assert_ne!(first.client_ip, second.client_ip);
        assert_eq!(first.trusted_addr().to_string(), "203.0.113.7");
        assert_eq!(first.trusted_addr(), second.trusted_addr());
    }

    #[test]
    fn published_trusted_proxies_apply_and_a_reload_republishes_them() {
        let _guard = PUBLISH_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

        let peer: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let forwarded = |addr: SocketAddr| {
            let mut headers = HeaderMap::new();
            headers.append("x-forwarded-for", HeaderValue::from_static("198.51.100.9"));
            headers.append("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
            Fingerprint::from_headers_and_addr(&headers, addr).trusted_ip.map(|ip| ip.to_string())
        };

        // Without a list a public peer proves only itself, its headers prove nothing.
        super::publish_trusted_proxies(super::TrustedProxyList::default());
        assert_eq!(forwarded(peer), Some("203.0.113.7".to_string()));

        super::publish_trusted_proxies(proxy_list(&["203.0.113.0/24"]));
        assert_eq!(forwarded(peer), Some("198.51.100.9".to_string()));

        // A config publication replaces the active list.
        let dir = tempfile::tempdir().expect("temp dir");
        let dto = shared::model::ReverseProxyConfigDto {
            trusted_proxies: Some(vec!["198.51.100.0/24".to_string()]),
            ..Default::default()
        };
        let config = crate::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            reverse_proxy: Some(crate::model::ReverseProxyConfig::from(&dto)),
            ..Default::default()
        };
        config.update_runtime();
        assert_eq!(forwarded(peer), Some("203.0.113.7".to_string()));
        let listed_peer: SocketAddr = "198.51.100.7:5000".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.4, 198.51.100.7"));
        let reloaded = Fingerprint::from_headers_and_addr(&headers, listed_peer);
        assert_eq!(reloaded.trusted_ip.map(|ip| ip.to_string()), Some("192.0.2.4".to_string()));

        super::publish_trusted_proxies(super::TrustedProxyList::default());
    }

    #[test]
    fn valid_header_id_is_parsed() {
        let fp = Fingerprint::from_headers_and_addr(&headers_with("client-start-1"), addr());
        assert_eq!(fp.tp_session_id.as_deref(), Some("client-start-1"));
        assert_eq!(fp.key, "203.0.113.7|test-agent");
    }

    #[test]
    fn invalid_header_ids_fall_back_to_none() {
        let long = "x".repeat(129);
        for value in [long.as_str(), "", "has space", "a|b", "x@1.2.3.4:5000", "x|archive|1"] {
            let fp = Fingerprint::from_headers_and_addr(&headers_with(value), addr());
            assert_eq!(fp.tp_session_id, None, "value: {value:?}");
        }
        assert_eq!(validate_client_id("a|b"), None);
        assert_eq!(validate_client_id("x@1.2.3.4:5000"), None);
        assert_eq!(validate_client_id("has space"), None);
        assert_eq!(validate_client_id(""), None);
        assert_eq!(validate_client_id(&"x".repeat(129)), None);
        assert_eq!(validate_client_id(&"x".repeat(128)), Some("x".repeat(128).as_str()));
        assert_eq!(validate_client_id("non-ascii-\u{00e9}"), None);
    }

    #[test]
    fn missing_header_id_is_none() {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("test-agent"));
        let fp = Fingerprint::from_headers_and_addr(&headers, addr());
        assert_eq!(fp.tp_session_id, None);
    }

    #[test]
    fn tp_session_id_does_not_change_equality() {
        let plain = Fingerprint::new("203.0.113.7|agent".to_string(), "203.0.113.7".to_string(), addr());
        let with_id = plain.clone().with_tp_session_id(Some(Arc::from("client-start-1")));
        assert_eq!(plain, with_id);
        let other = plain.clone().with_tp_session_id(Some(Arc::from("client-start-2")));
        assert_eq!(plain, other);
    }

    #[test]
    fn debug_never_shows_raw_tp_session_id() {
        let fp = Fingerprint::new("203.0.113.7|agent".to_string(), "203.0.113.7".to_string(), addr())
            .with_tp_session_id(Some(Arc::from("secret-client-start")));
        let rendered = format!("{fp:?}");
        assert!(!rendered.contains("secret-client-start"), "debug output: {rendered}");
        assert!(rendered.contains(&short_hash_for_log("secret-client-start")), "debug output: {rendered}");
    }

    #[test]
    fn valid_ip_headers_become_the_client_ip() {
        let addr = addr();
        let cases: [(&str, &str, &str); 5] = [
            ("x-real-ip", "198.51.100.9", "198.51.100.9"),
            ("x-real-ip", "2001:db8::1", "2001:db8::1"),
            ("x-real-ip", "198.51.100.9:8080", "198.51.100.9"),
            ("x-forwarded-for", "198.51.100.10, 10.0.0.1", "198.51.100.10"),
            ("x-forwarded-for", " [2001:db8::2]:9000 , 10.0.0.1", "2001:db8::2"),
        ];
        for (header, value, expected) in cases {
            let mut headers = HeaderMap::new();
            headers.insert("user-agent", HeaderValue::from_static("test-agent"));
            headers.insert(header, HeaderValue::from_str(value).unwrap());
            let fp = Fingerprint::from_headers_and_addr(&headers, addr);
            assert_eq!(fp.client_ip, expected, "header {header} value {value:?}");
            assert_eq!(fp.key, format!("{expected}|test-agent"), "header {header} value {value:?}");
        }
    }

    #[test]
    fn invalid_ip_headers_fall_back_to_the_socket_ip() {
        let addr = addr();
        for value in ["tp:foo", "not-an-ip", "999.1.1.1", "1.2.3.4:99999", ""] {
            let mut headers = HeaderMap::new();
            headers.insert("user-agent", HeaderValue::from_static("test-agent"));
            headers.insert("x-real-ip", HeaderValue::from_str(value).unwrap());
            let fp = Fingerprint::from_headers_and_addr(&headers, addr);
            assert_eq!(fp.client_ip, "203.0.113.7", "x-real-ip value {value:?}");
            assert_eq!(fp.key, "203.0.113.7|test-agent", "x-real-ip value {value:?}");
        }
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("test-agent"));
        headers.insert("x-real-ip", HeaderValue::from_static("tp:foo"));
        headers.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.20, 10.0.0.1"));
        let fp = Fingerprint::from_headers_and_addr(&headers, addr);
        assert_eq!(fp.client_ip, "198.51.100.20");
        assert_eq!(fp.key, "198.51.100.20|test-agent");

        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("test-agent"));
        headers.insert("x-forwarded-for", HeaderValue::from_static("tp:foo, 198.51.100.20"));
        let fp = Fingerprint::from_headers_and_addr(&headers, addr);
        assert_eq!(fp.client_ip, "203.0.113.7");
        assert_eq!(fp.key, "203.0.113.7|test-agent");
    }

    #[test]
    fn unreadable_forwarding_header_from_a_proxy_leaves_the_client_unknown() {
        let _guard = PUBLISH_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        super::publish_trusted_proxies(super::TrustedProxyList::default());
        let proxy: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        for header in ["x-forwarded-for", "x-real-ip"] {
            let mut headers = HeaderMap::new();
            headers.insert(header, HeaderValue::from_bytes(b"\xc3\xa9").unwrap());
            assert_eq!(Fingerprint::from_headers_and_addr(&headers, proxy).trusted_ip, None, "{header}");
        }
        // The entry the proxy appended still counts behind unreadable client input.
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_bytes(b"\xc3\xa9, 198.51.100.4").unwrap());
        let fp = Fingerprint::from_headers_and_addr(&headers, proxy);
        assert_eq!(fp.trusted_ip, Some("198.51.100.4".parse().unwrap()));
    }

    #[test]
    fn master_and_classic_components() {
        let plain = Fingerprint::new("203.0.113.7|agent".to_string(), "203.0.113.7".to_string(), addr());
        assert_eq!(plain.classic_component(false), "203.0.113.7|agent");
        assert_eq!(plain.master_component(false), "203.0.113.7|agent");
        assert_eq!(plain.classic_component(true), "203.0.113.7:5000");
        assert_eq!(plain.master_component(true), "203.0.113.7:5000");
        let with_id = plain.clone().with_tp_session_id(Some(Arc::from("client-start-1")));
        assert_eq!(with_id.classic_component(false), "203.0.113.7|agent");
        assert_eq!(with_id.master_component(false), "tp:client-start-1");
        assert_eq!(with_id.master_component(true), "tp:client-start-1@203.0.113.7:5000");
    }
}

#[cfg(test)]
mod session_token_log_tests {
    use super::{session_token_for_log, short_hash_for_log};

    #[test]
    fn session_token_for_log_hashes_only_the_client_id() {
        let hashed = short_hash_for_log("start-1");
        assert_eq!(session_token_for_log("tp:start-1|alice|42"), format!("tp:{hashed}|alice|42"));
        assert_eq!(session_token_for_log("tp:start-1@1.2.3.4:5|alice|42"), format!("tp:{hashed}@3.***:5|alice|42"));
        assert_eq!(session_token_for_log("catchup|tp:start-1|alice|42"), format!("catchup|tp:{hashed}|alice|42"));
        assert_eq!(session_token_for_log("hls-cache:abc"), "hls-cache:abc");
        assert_eq!(session_token_for_log("1.2.3.4|ua|alice|42"), "3.***|ua|alice|42");
    }

    #[test]
    fn session_token_for_log_keeps_http_in_user_agent_and_masks_ips() {
        let previous = shared::utils::is_sanitize_sensitive_info_enabled();
        shared::utils::set_sanitize_sensitive_info(true);
        let classic = session_token_for_log("1.2.3.4|http:agent|alice|42");
        let socket_bound = session_token_for_log("203.0.113.7:5000|alice|42");
        let tp_socket = session_token_for_log("tp:start-1@1.2.3.4:5|alice|42");
        shared::utils::set_sanitize_sensitive_info(previous);
        let hashed = short_hash_for_log("start-1");
        assert_eq!(classic, "3.***|http:agent|alice|42");
        assert_eq!(socket_bound, "113.***:5000|alice|42");
        assert_eq!(tp_socket, format!("tp:{hashed}@3.***:5|alice|42"));
    }
}
