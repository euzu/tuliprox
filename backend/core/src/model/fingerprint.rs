use super::auth_rejection::AuthRejection;
use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{request::Parts, HeaderMap},
};
use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    sync::Arc,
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

/// The client in an `X-Forwarded-For` chain. Only the last entry comes from the proxy that talks to
/// this server, the ones before it can come from the client. A local last entry behind other
/// addresses is either a client that made them up or a second proxy, so the client stays unknown.
fn client_ip_from_chain(chain: &str) -> Option<IpAddr> {
    let parse = |entry: &str| client_ip_from_header_value(entry)?.parse::<IpAddr>().ok();
    let mut entries = chain.rsplit(',');
    let client = parse(entries.next()?)?;
    (!is_local_address(client) || entries.all(|entry| parse(entry) == Some(client))).then_some(client)
}

/// The client address a rule may trust. Forwarding headers only count when the peer is local, and
/// two headers that name different addresses leave the client unknown: a proxy that sets one of them
/// can pass the other one on from the client.
fn trusted_client_ip(peer: IpAddr, real_ip: Option<&str>, chain: Option<&str>) -> Option<IpAddr> {
    if !is_local_address(peer) {
        return Some(peer);
    }
    let parse = |value: &str| client_ip_from_header_value(value)?.parse::<IpAddr>().ok();
    match (real_ip, chain) {
        (None, None) => Some(peer),
        (Some(real_ip), None) => parse(real_ip),
        (None, Some(chain)) => client_ip_from_chain(chain),
        (Some(real_ip), Some(chain)) => client_ip_from_chain(chain).filter(|client| parse(real_ip) == Some(*client)),
    }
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
        let trusted_ip = trusted_client_ip(addr.ip(), Some(&client_ip), None);
        Self { key, client_ip, trusted_ip, addr, tp_session_id }
    }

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

        // Several header lines are one chain.
        let chain = headers
            .get_all("x-forwarded-for")
            .iter()
            .map(|value| value.to_str().unwrap_or_default())
            .collect::<Vec<_>>()
            .join(",");
        let trusted_ip =
            trusted_client_ip(addr.ip(), real_ip.as_deref(), Some(chain.as_str()).filter(|chain| !chain.is_empty()));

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

    #[test]
    fn a_client_cannot_name_its_own_trusted_address() {
        let trusted = |peer: &str, headers: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in headers {
                map.append(*name, HeaderValue::from_static(value));
            }
            let addr = SocketAddr::new(peer.parse().unwrap(), 5000);
            Fingerprint::from_headers_and_addr(&map, addr).trusted_ip.map(|ip| ip.to_string())
        };
        let some = |ip: &str| Some(ip.to_string());
        let (real, chain) = ("x-real-ip", "x-forwarded-for");

        // A direct peer from outside proves only itself.
        assert_eq!(trusted("203.0.113.7", &[(real, "192.168.1.5"), (chain, "192.168.1.5")]), some("203.0.113.7"));
        assert_eq!(trusted("192.168.1.5", &[]), some("192.168.1.5"));
        // Behind a proxy the entry of the proxy counts, not the ones the client sent.
        assert_eq!(trusted("172.18.0.2", &[(chain, "192.168.1.5, 203.0.113.7")]), some("203.0.113.7"));
        assert_eq!(trusted("172.18.0.2", &[(chain, "192.168.1.5"), (chain, "203.0.113.7")]), some("203.0.113.7"));
        assert_eq!(trusted("172.18.0.2", &[(chain, "192.168.1.5")]), some("192.168.1.5"));
        assert_eq!(trusted("172.18.0.2", &[(chain, "192.168.1.5, 192.168.1.5")]), some("192.168.1.5"));
        assert_eq!(trusted("172.18.0.2", &[(real, "192.168.1.5")]), some("192.168.1.5"));
        assert_eq!(trusted("172.18.0.2", &[(real, "192.168.1.5"), (chain, "192.168.1.5")]), some("192.168.1.5"));
        assert_eq!(trusted("172.18.0.2", &[(real, "203.0.113.7"), (chain, "203.0.113.7")]), some("203.0.113.7"));
        // A client at home cannot take an address from outside or of another local network.
        assert_eq!(trusted("172.18.0.2", &[(chain, "198.51.100.9, 192.168.1.5")]), None);
        assert_eq!(trusted("172.18.0.2", &[(chain, "10.0.0.5, 192.168.1.5")]), None);
        assert_eq!(trusted("172.18.0.2", &[(real, "192.168.1.5"), (chain, "198.51.100.9, 192.168.1.5")]), None);
        // A proxy that sets one header can pass the other one on from the client.
        assert_eq!(trusted("172.18.0.2", &[(real, "192.168.1.5"), (chain, "203.0.113.7")]), None);
        assert_eq!(trusted("172.18.0.2", &[(real, "203.0.113.7"), (chain, "192.168.1.5")]), None);
        assert_eq!(trusted("172.18.0.2", &[(real, "198.51.100.1"), (chain, "203.0.113.7")]), None);
        assert_eq!(trusted("172.18.0.2", &[(real, "unknown"), (chain, "203.0.113.7")]), None);
        assert_eq!(trusted("172.18.0.2", &[(chain, "unknown")]), None);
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
