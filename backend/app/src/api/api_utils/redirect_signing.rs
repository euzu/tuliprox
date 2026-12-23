//! Signed redirect URLs for operator origins and CDNs.
//!
//! One pure function turns the final provider URL into a signed URL. Every redirect answer calls
//! it last, after failover selection and extension replacement, so the signature always covers
//! the URL the client receives. A signing failure fails closed: callers answer 503 and never an
//! unsigned URL.

use crate::model::{ConfigInput, RedirectSigningConfig};
use axum::http::StatusCode;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{KeyInit, Mac, SimpleHmac};
use log::error;
use sha2::{Digest, Sha256};
use shared::{
    model::{RedirectSigningScheme, RedirectSigningSubject},
    utils::sanitize_sensitive_info,
};
use std::fmt;
use url::Url;

type HmacSha256 = SimpleHmac<Sha256>;

/// Identity of the stream and viewer a redirect is signed for.
#[derive(Clone, Copy)]
pub(crate) struct RedirectSigningContext<'a> {
    /// Channel identity: input name plus provider stream id.
    pub stream_identity: &'a str,
    /// Provider stream id of the channel.
    pub stream_id: &'a str,
    /// Proxy user name of the viewer.
    pub username: &'a str,
    /// Trusted client IP of the request.
    pub client_ip: &'a str,
}

#[derive(Debug)]
pub(crate) enum RedirectSigningError {
    MissingSecret,
    InvalidUrl,
    InvalidTemplate,
    Encoding,
}

impl fmt::Display for RedirectSigningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::MissingSecret => "redirect signing secret is missing or unresolvable",
            Self::InvalidUrl => "redirect signing URL is not an http or https URL",
            Self::InvalidTemplate => "redirect signing template produced an invalid URL",
            Self::Encoding => "redirect signing failed to encode the token",
        };
        f.write_str(text)
    }
}

impl std::error::Error for RedirectSigningError {}

/// Channel identity and stream id for one item: input name plus the provider stream id, falling
/// back to the virtual id when the item carries no provider id.
fn stream_identity_parts(input_name: &str, provider_id: Option<u32>, virtual_id: u32) -> (String, String) {
    let stream_id = provider_id.unwrap_or(virtual_id).to_string();
    (format!("{input_name}/{stream_id}"), stream_id)
}

fn hmac_sha256(secret: &str, data: &str) -> Option<Vec<u8>> {
    let mut mac = <HmacSha256 as KeyInit>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(data.as_bytes());
    Some(mac.finalize().into_bytes().to_vec())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn base64_url(data: &[u8]) -> String { URL_SAFE_NO_PAD.encode(data) }

/// The JWT `sub` value: the plain user name, or a stable opaque HMAC-SHA256 of it (32 hex
/// characters) keyed with the signing secret.
fn subject_value(config: &RedirectSigningConfig, username: &str) -> Result<String, RedirectSigningError> {
    match config.subject {
        RedirectSigningSubject::Username => Ok(username.to_string()),
        RedirectSigningSubject::Opaque => {
            let digest =
                hmac_sha256(&config.secret, &format!("sub:{username}")).ok_or(RedirectSigningError::Encoding)?;
            Ok(hex_encode(&digest)[..32].to_string())
        }
    }
}

fn remote_addr<'a>(config: &RedirectSigningConfig, ctx: &RedirectSigningContext<'a>) -> &'a str {
    if config.bind_client_ip {
        ctx.client_ip
    } else {
        ""
    }
}

#[derive(serde::Serialize)]
struct JwtClaims {
    sub: String,
    stream: String,
    path: String,
    exp: i64,
    iat: i64,
    jti: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    aud: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    iss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ip: Option<String>,
}

fn jwt_token(
    config: &RedirectSigningConfig,
    url: &str,
    path: &str,
    ctx: &RedirectSigningContext<'_>,
    now: i64,
    expires: i64,
) -> Result<String, RedirectSigningError> {
    let sub = subject_value(config, ctx.username)?;
    let mut hasher = Sha256::new();
    hasher.update(ctx.stream_identity.as_bytes());
    hasher.update(b"|");
    hasher.update(sub.as_bytes());
    hasher.update(b"|");
    hasher.update(expires.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(url.as_bytes());
    let jti = hex_encode(&hasher.finalize())[..16].to_string();
    let claims = JwtClaims {
        sub,
        stream: ctx.stream_identity.to_string(),
        path: path.to_string(),
        exp: expires,
        iat: now,
        jti,
        aud: config.aud.clone(),
        iss: config.iss.clone(),
        ip: config.bind_client_ip.then(|| ctx.client_ip.to_string()),
    };
    let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    let key = jsonwebtoken::EncodingKey::from_secret(config.secret.as_bytes());
    jsonwebtoken::encode(&header, &claims, &key).map_err(|_| RedirectSigningError::Encoding)
}

fn secure_link_signature(
    config: &RedirectSigningConfig,
    path: &str,
    ctx: &RedirectSigningContext<'_>,
    expires: i64,
) -> String {
    let payload = format!("{expires}{path}{}{}", remote_addr(config, ctx), config.secret);
    let mut hasher = md5::Md5::new();
    md5::Digest::update(&mut hasher, payload.as_bytes());
    base64_url(&hasher.finalize())
}

fn hmac_signature(
    config: &RedirectSigningConfig,
    path: &str,
    ctx: &RedirectSigningContext<'_>,
    expires: i64,
) -> Result<String, RedirectSigningError> {
    let mut payload = format!("{path}:{expires}");
    if config.bind_client_ip {
        payload.push(':');
        payload.push_str(ctx.client_ip);
    }
    let digest = hmac_sha256(&config.secret, &payload).ok_or(RedirectSigningError::Encoding)?;
    Ok(base64_url(&digest))
}

fn render_template(
    template: &str,
    url: &str,
    path: &str,
    ctx: &RedirectSigningContext<'_>,
    sub: &str,
    credential: &str,
    expires: i64,
) -> Result<String, RedirectSigningError> {
    let values: [(&str, String); 9] = [
        ("{url}", url.to_string()),
        ("{path}", path.to_string()),
        ("{stream_id}", ctx.stream_id.to_string()),
        ("{stream}", ctx.stream_identity.to_string()),
        ("{token}", credential.to_string()),
        ("{signature}", credential.to_string()),
        ("{expires}", expires.to_string()),
        ("{sub}", url::form_urlencoded::byte_serialize(sub.as_bytes()).collect()),
        ("{remote_addr}", ctx.client_ip.to_string()),
    ];
    // One pass over the template: a value that looks like a placeholder is not replaced again.
    let mut rendered = String::with_capacity(template.len() + url.len() + credential.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        rendered.push_str(&rest[..open]);
        rest = &rest[open..];
        let (placeholder, value) =
            values.iter().find(|(name, _)| rest.starts_with(name)).ok_or(RedirectSigningError::InvalidTemplate)?;
        rendered.push_str(value);
        rest = &rest[placeholder.len()..];
    }
    rendered.push_str(rest);
    Url::parse(&rendered).map_err(|_| RedirectSigningError::InvalidTemplate)?;
    Ok(rendered)
}

/// Removes query parameters the signature is about to set. An origin such as nginx reads the first
/// value of a name, which must not be a stale one of the provider URL.
fn drop_query_params(url: &mut Url, names: &[&str]) {
    let Some(query) = url.query() else { return };
    let kept: Vec<&str> =
        query.split('&').filter(|pair| !names.contains(&pair.split('=').next().unwrap_or_default())).collect();
    let kept = (!kept.is_empty()).then(|| kept.join("&"));
    if kept.as_deref() != url.query() {
        url.set_query(kept.as_deref());
    }
}

/// Signs one final redirect URL. The result is constant for equal inputs and `now`, carries no
/// randomness, and keeps existing query parameters, IPv6 hosts and percent-encoding intact.
/// An empty secret fails closed.
pub(crate) fn sign_redirect_url(
    config: &RedirectSigningConfig,
    url: &str,
    ctx: &RedirectSigningContext<'_>,
    now: i64,
) -> Result<String, RedirectSigningError> {
    if config.secret.is_empty() {
        return Err(RedirectSigningError::MissingSecret);
    }
    let parsed = Url::parse(url).map_err(|_| RedirectSigningError::InvalidUrl)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(RedirectSigningError::InvalidUrl);
    }
    let expires = now.saturating_add(i64::try_from(config.ttl_secs).unwrap_or(i64::MAX));
    let path = parsed.path().to_string();
    let sub = subject_value(config, ctx.username)?;
    let credential = match config.scheme {
        RedirectSigningScheme::Jwt => jwt_token(config, url, &path, ctx, now, expires)?,
        RedirectSigningScheme::SecureLink => secure_link_signature(config, &path, ctx, expires),
        RedirectSigningScheme::HmacSha256 => hmac_signature(config, &path, ctx, expires)?,
    };
    if let Some(template) = &config.template {
        return render_template(template, url, &path, ctx, &sub, &credential, expires);
    }
    let mut signed = parsed;
    match config.scheme {
        RedirectSigningScheme::Jwt => drop_query_params(&mut signed, &[&config.token_param]),
        RedirectSigningScheme::SecureLink | RedirectSigningScheme::HmacSha256 => {
            drop_query_params(&mut signed, &[&config.expires_param, &config.signature_param]);
        }
    }
    {
        let mut pairs = signed.query_pairs_mut();
        match config.scheme {
            RedirectSigningScheme::Jwt => {
                pairs.append_pair(&config.token_param, &credential);
            }
            RedirectSigningScheme::SecureLink | RedirectSigningScheme::HmacSha256 => {
                pairs.append_pair(&config.expires_param, &expires.to_string());
                pairs.append_pair(&config.signature_param, &credential);
            }
        }
    }
    Ok(signed.to_string())
}

/// The playlist item and viewer a redirect answer belongs to.
#[derive(Clone, Copy)]
pub(crate) struct RedirectSigningItem<'a> {
    /// Name of the input or alias the item came from.
    pub input_name: &'a str,
    pub provider_id: Option<u32>,
    pub virtual_id: u32,
    pub username: &'a str,
    /// Trusted client IP of the request.
    pub client_ip: &'a str,
}

impl RedirectSigningItem<'_> {
    /// Signs the stream `url` when `input` signs its redirects and returns it unchanged otherwise.
    /// A failure is logged and answered with 503, never with the unsigned URL.
    pub(crate) fn sign(&self, input: &ConfigInput, url: &str) -> Result<String, StatusCode> {
        input.redirect_signing().map_or_else(|| Ok(url.to_string()), |config| self.sign_with(config, url))
    }

    /// Like [`Self::sign`] for logos, EPG and info answers. The template describes stream URLs only, so
    /// these keep their own URL and carry the signature as query parameters.
    pub(crate) fn sign_without_template(&self, input: &ConfigInput, url: &str) -> Result<String, StatusCode> {
        input.redirect_signing().map_or_else(
            || Ok(url.to_string()),
            |config| self.sign_with(&RedirectSigningConfig { template: None, ..config.clone() }, url),
        )
    }

    fn sign_with(&self, config: &RedirectSigningConfig, url: &str) -> Result<String, StatusCode> {
        let (stream_identity, stream_id) = stream_identity_parts(self.input_name, self.provider_id, self.virtual_id);
        let ctx = RedirectSigningContext {
            stream_identity: &stream_identity,
            stream_id: &stream_id,
            username: self.username,
            client_ip: self.client_ip,
        };
        sign_redirect_url(config, url, &ctx, current_unix_secs()).map_err(|err| {
            error!("Redirect signing failed for input '{}': {err}", sanitize_sensitive_info(self.input_name));
            StatusCode::SERVICE_UNAVAILABLE
        })
    }
}

fn current_unix_secs() -> i64 { chrono::Utc::now().timestamp() }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RedirectSigningConfig;
    use serde::Deserialize;

    const SECRET: &str = "test-signing-secret";
    const NOW: i64 = 1_893_456_000;

    fn config(scheme: RedirectSigningScheme) -> RedirectSigningConfig {
        RedirectSigningConfig {
            scheme,
            secret: SECRET.to_string(),
            ttl_secs: 120,
            token_param: "token".to_string(),
            expires_param: "expires".to_string(),
            signature_param: if scheme == RedirectSigningScheme::SecureLink { "md5" } else { "sig" }.to_string(),
            template: None,
            aud: None,
            iss: None,
            subject: RedirectSigningSubject::Opaque,
            bind_client_ip: false,
        }
    }

    fn ctx() -> RedirectSigningContext<'static> {
        RedirectSigningContext {
            stream_identity: "main/81356",
            stream_id: "81356",
            username: "alice",
            client_ip: "192.0.2.10",
        }
    }

    fn query_value(url: &str, name: &str) -> String {
        let parsed = Url::parse(url).expect("signed url parses");
        parsed
            .query_pairs()
            .find(|(key, _)| key == name)
            .map_or_else(|| panic!("no {name} parameter in {url}"), |(_, value)| value.into_owned())
    }

    #[derive(Deserialize)]
    struct TestClaims {
        sub: String,
        stream: String,
        path: String,
        exp: i64,
        iat: i64,
    }

    #[test]
    fn jwt_verifies_with_the_same_key_and_uses_opaque_subject() {
        let now = current_unix_secs();
        let signed =
            sign_redirect_url(&config(RedirectSigningScheme::Jwt), "https://cdn.example/live/81356.ts", &ctx(), now)
                .expect("signs");
        let token = query_value(&signed, "token");
        let decoded = jsonwebtoken::decode::<TestClaims>(
            &token,
            &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
            &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
        )
        .expect("token verifies");
        assert_eq!(decoded.claims.stream, "main/81356");
        assert_eq!(decoded.claims.path, "/live/81356.ts");
        assert_eq!(decoded.claims.exp - decoded.claims.iat, 120);
        assert_eq!(decoded.claims.sub.len(), 32);
        assert_ne!(decoded.claims.sub, "alice");
        assert!(decoded.claims.sub.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn jwt_with_username_subject_writes_the_plain_name() {
        let mut cfg = config(RedirectSigningScheme::Jwt);
        cfg.subject = RedirectSigningSubject::Username;
        let signed = sign_redirect_url(&cfg, "https://cdn.example/live/81356.ts", &ctx(), NOW).expect("signs");
        let token = query_value(&signed, "token");
        let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
        validation.validate_exp = false;
        let decoded = jsonwebtoken::decode::<TestClaims>(
            &token,
            &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
            &validation,
        )
        .expect("token verifies");
        assert_eq!(decoded.claims.sub, "alice");
    }

    #[test]
    fn secure_link_matches_the_independent_nginx_reference_value() {
        let signed = sign_redirect_url(
            &config(RedirectSigningScheme::SecureLink),
            "https://cdn.example/live/81356.ts",
            &ctx(),
            NOW,
        )
        .expect("signs");
        let expires = NOW + 120;
        let payload = format!("{expires}/live/81356.ts{SECRET}");
        let expected = {
            let mut hasher = md5::Md5::new();
            md5::Digest::update(&mut hasher, payload.as_bytes());
            base64_url(&hasher.finalize())
        };
        assert_eq!(query_value(&signed, "md5"), expected);
        assert_eq!(query_value(&signed, "expires"), expires.to_string());
    }

    #[test]
    fn secure_link_with_bound_ip_matches_the_reference_value_with_remote_addr() {
        let mut cfg = config(RedirectSigningScheme::SecureLink);
        cfg.bind_client_ip = true;
        let signed = sign_redirect_url(&cfg, "https://cdn.example/live/81356.ts", &ctx(), NOW).expect("signs");
        let expires = NOW + 120;
        let payload = format!("{expires}/live/81356.ts192.0.2.10{SECRET}");
        let expected = {
            let mut hasher = md5::Md5::new();
            md5::Digest::update(&mut hasher, payload.as_bytes());
            base64_url(&hasher.finalize())
        };
        assert_eq!(query_value(&signed, "md5"), expected);

        let unbound = sign_redirect_url(
            &config(RedirectSigningScheme::SecureLink),
            "https://cdn.example/live/81356.ts",
            &ctx(),
            NOW,
        )
        .expect("signs");
        assert_ne!(query_value(&signed, "md5"), query_value(&unbound, "md5"));
    }

    #[test]
    fn hmac_sha256_matches_an_independent_computation() {
        let signed = sign_redirect_url(
            &config(RedirectSigningScheme::HmacSha256),
            "https://cdn.example/live/81356.ts?x=1",
            &ctx(),
            NOW,
        )
        .expect("signs");
        let expires = NOW + 120;
        let mut mac = <HmacSha256 as KeyInit>::new_from_slice(SECRET.as_bytes()).expect("key");
        mac.update(format!("/live/81356.ts:{expires}").as_bytes());
        let expected = base64_url(&mac.finalize().into_bytes());
        assert_eq!(query_value(&signed, "sig"), expected);
    }

    #[test]
    fn template_rendering_places_the_token_in_the_path() {
        let mut cfg = config(RedirectSigningScheme::Jwt);
        cfg.template = Some("https://cdn.example/token/{token}/{stream_id}/index.m3u8".to_string());
        let signed = sign_redirect_url(&cfg, "https://origin.example/live/81356.m3u8", &ctx(), NOW).expect("signs");
        assert!(signed.starts_with("https://cdn.example/token/"), "{signed}");
        assert!(signed.contains("/81356/index.m3u8"), "{signed}");
        assert!(!signed.contains("token="), "{signed}");
    }

    #[test]
    fn signing_is_constant_and_keeps_query_ipv6_and_encoding_intact() {
        let url = "http://[2001:db8::1]:8080/live/a%20b/81356.ts?x=1&name=two%20words";
        let first = sign_redirect_url(&config(RedirectSigningScheme::Jwt), url, &ctx(), NOW).expect("signs");
        let second = sign_redirect_url(&config(RedirectSigningScheme::Jwt), url, &ctx(), NOW).expect("signs");
        assert_eq!(first, second);
        assert!(first.starts_with("http://[2001:db8::1]:8080/live/a%20b/81356.ts"), "{first}");
        assert!(first.contains("x=1"), "{first}");
        assert!(first.contains("name=two%20words"), "{first}");
        assert!(first.contains("token="), "{first}");
    }

    #[test]
    fn template_values_are_not_expanded_again_and_the_subject_is_encoded() {
        let mut cfg = config(RedirectSigningScheme::Jwt);
        cfg.subject = RedirectSigningSubject::Username;
        cfg.template = Some("https://cdn.example/{sub}/{stream_id}?t={token}".to_string());
        let mut viewer = ctx();
        viewer.username = "a/b?{expires}";
        let signed = sign_redirect_url(&cfg, "https://origin.example/live/81356.m3u8", &viewer, NOW).expect("signs");
        assert!(signed.starts_with("https://cdn.example/a%2Fb%3F%7Bexpires%7D/81356?t="), "{signed}");
    }

    #[test]
    fn stale_parameters_of_the_provider_url_are_replaced() {
        let url = "https://cdn.example/live/81356.ts?expires=1&x=1&md5=old";
        let signed = sign_redirect_url(&config(RedirectSigningScheme::SecureLink), url, &ctx(), NOW).expect("signs");
        assert!(signed.starts_with("https://cdn.example/live/81356.ts?x=1&expires="), "{signed}");
        assert_eq!(signed.matches("expires=").count(), 1, "{signed}");
        assert_eq!(signed.matches("md5=").count(), 1, "{signed}");
    }

    #[test]
    fn missing_secret_fails_closed() {
        let mut cfg = config(RedirectSigningScheme::Jwt);
        cfg.secret = String::new();
        let err = sign_redirect_url(&cfg, "https://cdn.example/live/81356.ts", &ctx(), NOW)
            .expect_err("empty secret must fail");
        assert!(matches!(err, RedirectSigningError::MissingSecret));
    }
}
