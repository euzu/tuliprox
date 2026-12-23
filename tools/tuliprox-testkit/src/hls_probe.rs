//! Synthetic HLS timing and representation checks. These measure bytes, not decoded pictures.
use crate::{
    frame::{Frame, FrameDecoder, FrameValidator},
    protocol::{OriginStreamId, RunId},
    TestkitError,
};
use aes::{
    cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit},
    Aes128,
};
use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, time::Duration};

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupMode {
    Conservative,
    FirstReady,
    Progressive,
    Optimistic,
}

impl fmt::Display for StartupMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Conservative => "conservative",
            Self::FirstReady => "first_ready",
            Self::Progressive => "progressive",
            Self::Optimistic => "optimistic",
        })
    }
}

/// Encryption one synthetic HLS account applies to its segments. Accounts without an entry
/// stay clear, which matches the origin behavior before per-account settings existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HlsEncryption {
    #[default]
    None,
    #[serde(rename = "aes_128")]
    Aes128,
}

/// Media container one synthetic HLS account serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HlsContainer {
    #[default]
    MpegTs,
    Fmp4,
}

/// Per-account HLS settings, keyed by the account name the origin sees in the request token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccountHlsProfile {
    pub encryption: HlsEncryption,
    pub container: HlsContainer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HlsOriginProfile {
    pub window_segments: u32,
    pub prefix_delay_millis: u64,
    pub missing_head_segments: u32,
    pub abort_segments: Vec<u64>,
    pub unknown_length: bool,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "segment_duration")]
    pub segment_duration_secs: Option<u32>,
    /// Advance the live window with wall-clock time instead of the manifest request count, so a
    /// client polling faster than one segment sees the window move at the advertised cadence.
    #[serde(default, skip_serializing_if = "is_false")]
    pub realtime: bool,
    /// Optional encryption and container per account name. Accounts not listed here keep the
    /// clear MPEG-TS default, so existing scenarios serialize and behave as before.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, AccountHlsProfile>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde calls this with a reference to the field
fn is_false(value: &bool) -> bool { !*value }

impl Default for HlsOriginProfile {
    fn default() -> Self {
        Self {
            window_segments: 6,
            prefix_delay_millis: 1000,
            missing_head_segments: 0,
            abort_segments: Vec::new(),
            unknown_length: false,
            segment_duration_secs: None,
            realtime: false,
            accounts: BTreeMap::new(),
        }
    }
}

impl HlsOriginProfile {
    pub fn validate(&self) -> Result<(), TestkitError> {
        if !(3..=64).contains(&self.window_segments)
            || self.missing_head_segments >= self.window_segments
            || self.prefix_delay_millis > 10_000
            || self.abort_segments.len() > 64
        {
            return Err(TestkitError::Configuration(
                "HLS profile requires 3..64 segments, a shorter missing head, at most 64 aborts and delay <= 10000 ms"
                    .to_owned(),
            ));
        }
        if let Some(duration) = self.segment_duration_secs {
            if !(1..=60).contains(&duration) {
                return Err(TestkitError::Configuration(
                    "HLS profile segment duration must be between 1 and 60 seconds".to_owned(),
                ));
            }
        }
        if self.realtime && self.segment_duration_secs.is_none() {
            return Err(TestkitError::Configuration(
                "HLS profile realtime mode requires segment_duration_secs".to_owned(),
            ));
        }
        if self.accounts.keys().any(String::is_empty) {
            return Err(TestkitError::Configuration("HLS profile account names must not be empty".to_owned()));
        }
        if self.accounts.keys().any(|name| name.contains(';')) {
            return Err(TestkitError::Configuration("HLS profile account names must not contain ';'".to_owned()));
        }
        Ok(())
    }

    /// Settings for one account token, or the clear MPEG-TS default when the account has no
    /// entry. The token is the account name the catalog URL carries.
    #[must_use]
    pub fn account_profile(&self, account: Option<&str>) -> AccountHlsProfile {
        account.and_then(|name| self.accounts.get(name)).copied().unwrap_or_default()
    }
}

pub fn segment_parts(run: &RunId, marker: u32, segment: u64) -> Result<(Bytes, Bytes), TestkitError> {
    let first =
        segment.checked_mul(2).ok_or_else(|| TestkitError::Protocol("HLS frame sequence overflow".to_owned()))?;
    let second =
        first.checked_add(1).ok_or_else(|| TestkitError::Protocol("HLS frame sequence overflow".to_owned()))?;
    let stream = OriginStreamId::new(format!("hls-presentation-{marker}"));
    let mut prefix = BytesMut::new();
    let mut tail = BytesMut::new();
    Frame::synthetic(run, &stream, marker, first).encode(&mut prefix)?;
    Frame::synthetic(run, &stream, marker, second).encode(&mut tail)?;
    Ok((prefix.freeze(), tail.freeze()))
}

pub fn segment_stream(
    parts: (Bytes, Bytes),
    profile: &HlsOriginProfile,
    sequence: u64,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    let delay = Duration::from_millis(profile.prefix_delay_millis);
    let abort = profile.abort_segments.contains(&sequence);
    futures::stream::once(async move { Ok(parts.0) }).chain(futures::stream::once(async move {
        tokio::time::sleep(delay).await;
        if abort {
            Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "injected HLS origin body drop"))
        } else {
            Ok(parts.1)
        }
    }))
}

pub const AES_BLOCK_BYTES: usize = 16;

fn derive_account_bytes(label: &str, domain: &str) -> [u8; AES_BLOCK_BYTES] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain.as_bytes());
    hasher.update(&[0]);
    hasher.update(label.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0_u8; AES_BLOCK_BYTES];
    out.copy_from_slice(&digest.as_bytes()[..AES_BLOCK_BYTES]);
    out
}

/// Account name used for keys, IVs and fMP4 tokens. Requests without an account token share
/// the default label, so key derivation stays consistent between playlist and segment.
#[must_use]
pub fn account_label(account: Option<&str>) -> String {
    match account {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => "default".to_owned(),
    }
}

/// Stable per-account AES-128 key. Different accounts never share a key, which is what makes
/// a stale key after a member switch visible as a decryption failure.
#[must_use]
pub fn account_key(label: &str) -> [u8; AES_BLOCK_BYTES] { derive_account_bytes(label, "tuliprox-testkit hls key v1") }

/// Stable per-account IV, advertised in the EXT-X-KEY tag so every segment of the account
/// uses the same IV.
#[must_use]
pub fn account_iv(label: &str) -> [u8; AES_BLOCK_BYTES] { derive_account_bytes(label, "tuliprox-testkit hls iv v1") }

/// IV in the tag form: `0x` followed by 32 hex digits.
#[must_use]
pub fn format_iv(iv: &[u8; AES_BLOCK_BYTES]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(34);
    out.push_str("0x");
    for byte in iv {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Parses a tag IV. Short hex values are right-aligned, matching the HLS rule that the IV is
/// a 128-bit integer.
pub fn parse_iv_hex(value: &str) -> Result<[u8; AES_BLOCK_BYTES], TestkitError> {
    let hex = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")).unwrap_or(value);
    if hex.is_empty() || hex.len() > AES_BLOCK_BYTES * 2 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(TestkitError::Protocol(format!("invalid EXT-X-KEY IV {value}")));
    }
    let mut digits = [b'0'; AES_BLOCK_BYTES * 2];
    let offset = digits.len() - hex.len();
    digits[offset..].copy_from_slice(hex.as_bytes());
    let mut iv = [0_u8; AES_BLOCK_BYTES];
    for (index, pair) in digits.as_chunks::<2>().0.iter().enumerate() {
        let high = hex_digit(pair[0]).ok_or_else(|| TestkitError::Protocol(format!("invalid EXT-X-KEY IV {value}")))?;
        let low = hex_digit(pair[1]).ok_or_else(|| TestkitError::Protocol(format!("invalid EXT-X-KEY IV {value}")))?;
        iv[index] = high << 4 | low;
    }
    Ok(iv)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Sequence-derived IV for key tags without an explicit IV: the media sequence number as the
/// low 64 bits of the IV.
#[must_use]
pub fn sequence_iv(media_sequence: u64) -> [u8; AES_BLOCK_BYTES] {
    let mut iv = [0_u8; AES_BLOCK_BYTES];
    iv[AES_BLOCK_BYTES - size_of::<u64>()..].copy_from_slice(&media_sequence.to_be_bytes());
    iv
}

pub fn encrypt_aes128_cbc_pkcs7(
    plaintext: &[u8],
    key: &[u8; AES_BLOCK_BYTES],
    iv: &[u8; AES_BLOCK_BYTES],
) -> Result<Vec<u8>, TestkitError> {
    let cipher =
        Aes128::new_from_slice(key).map_err(|_| TestkitError::Protocol("invalid AES-128 key length".to_owned()))?;
    let padding = AES_BLOCK_BYTES - plaintext.len() % AES_BLOCK_BYTES;
    let mut padded = Vec::with_capacity(plaintext.len() + padding);
    padded.extend_from_slice(plaintext);
    padded.resize(padded.len() + padding, u8::try_from(padding).unwrap_or(0));
    Ok(encrypt_aes128_cbc(&padded, &cipher, iv))
}

pub fn decrypt_aes128_cbc_pkcs7(
    ciphertext: &[u8],
    key: &[u8; AES_BLOCK_BYTES],
    iv: &[u8; AES_BLOCK_BYTES],
) -> Result<Vec<u8>, TestkitError> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(AES_BLOCK_BYTES) {
        return Err(TestkitError::Protocol(
            "decryption failed: ciphertext is not a whole number of AES blocks".to_owned(),
        ));
    }
    let cipher =
        Aes128::new_from_slice(key).map_err(|_| TestkitError::Protocol("invalid AES-128 key length".to_owned()))?;
    let mut previous = *iv;
    let mut plaintext = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.as_chunks::<AES_BLOCK_BYTES>().0 {
        let mut block = Block::<Aes128>::default();
        block.copy_from_slice(chunk);
        let current = block;
        cipher.decrypt_block(&mut block);
        for (target, prev) in block.iter_mut().zip(previous.iter()) {
            *target ^= prev;
        }
        previous.copy_from_slice(&current);
        plaintext.extend_from_slice(&block);
    }
    let padding = plaintext.last().copied().unwrap_or(0) as usize;
    let valid = (1..=AES_BLOCK_BYTES).contains(&padding)
        && plaintext.len() >= padding
        && plaintext[plaintext.len() - padding..].iter().all(|byte| *byte as usize == padding);
    if !valid {
        return Err(TestkitError::Protocol("decryption failed: invalid PKCS7 padding".to_owned()));
    }
    plaintext.truncate(plaintext.len() - padding);
    Ok(plaintext)
}

fn encrypt_aes128_cbc(padded: &[u8], cipher: &Aes128, iv: &[u8; AES_BLOCK_BYTES]) -> Vec<u8> {
    let mut previous = *iv;
    let mut output = Vec::with_capacity(padded.len());
    for chunk in padded.as_chunks::<AES_BLOCK_BYTES>().0 {
        let mut block = Block::<Aes128>::default();
        for ((target, source), prev) in block.iter_mut().zip(chunk.iter()).zip(previous.iter()) {
            *target = source ^ prev;
        }
        cipher.encrypt_block(&mut block);
        previous.copy_from_slice(&block);
        output.extend_from_slice(&block);
    }
    output
}

const ACCOUNT_TOKEN_PREFIX: &[u8] = b"tpx-account=";

/// Account marker bytes carried inside init and media segments; `;` ends the name.
#[must_use]
pub fn account_token_bytes(label: &str) -> Vec<u8> { format!("tpx-account={label};").into_bytes() }

/// Account named by a token inside init or media segment bytes, when one is present.
#[must_use]
pub fn extract_account_token(bytes: &[u8]) -> Option<String> {
    let start = bytes.windows(ACCOUNT_TOKEN_PREFIX.len()).position(|window| window == ACCOUNT_TOKEN_PREFIX)?
        + ACCOUNT_TOKEN_PREFIX.len();
    let len = bytes[start..].iter().position(|byte| *byte == b';')?;
    let name = std::str::from_utf8(&bytes[start..start + len]).ok()?;
    (!name.is_empty()).then(|| name.to_owned())
}

fn fmp4_box(kind: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&u32::try_from(payload.len() + 8).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(payload);
    out
}

/// Minimal ftyp plus moov init segment naming the account. Not decodable by design; the
/// testkit viewer only checks that the init segment names the segment's account.
#[must_use]
pub fn init_segment(label: &str) -> Bytes {
    let mut ftyp_payload = Vec::new();
    ftyp_payload.extend_from_slice(b"isom");
    ftyp_payload.extend_from_slice(&512_u32.to_be_bytes());
    ftyp_payload.extend_from_slice(b"isomiso6");
    let moov = fmp4_box(*b"moov", &fmp4_box(*b"free", &account_token_bytes(label)));
    let mut out = BytesMut::new();
    out.extend_from_slice(&fmp4_box(*b"ftyp", &ftyp_payload));
    out.extend_from_slice(&moov);
    out.freeze()
}

/// Minimal moof plus mdat media segment. The frame bytes and the account token sit in mdat.
#[must_use]
pub fn media_segment(label: &str, sequence: u64, frame_bytes: &[u8]) -> Bytes {
    let mut mfhd_payload = Vec::with_capacity(8);
    mfhd_payload.extend_from_slice(&0_u32.to_be_bytes());
    mfhd_payload.extend_from_slice(&u32::try_from(sequence.saturating_add(1)).unwrap_or(u32::MAX).to_be_bytes());
    let moof = fmp4_box(*b"moof", &fmp4_box(*b"mfhd", &mfhd_payload));
    let mut mdat_payload = account_token_bytes(label);
    mdat_payload.extend_from_slice(frame_bytes);
    let mut out = BytesMut::new();
    out.extend_from_slice(&moof);
    out.extend_from_slice(&fmp4_box(*b"mdat", &mdat_payload));
    out.freeze()
}

/// Encryption in force for the following segments, from EXT-X-KEY tags. A key tag holds until
/// the next key tag; METHOD=NONE ends encryption for the segments after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum HlsKeyState {
    #[default]
    Clear,
    Aes {
        uri: String,
        iv: Option<[u8; AES_BLOCK_BYTES]>,
    },
}

pub fn parse_key_tag(line: &str) -> Result<HlsKeyState, TestkitError> {
    let attributes = parse_tag_attributes(line, "#EXT-X-KEY:")?;
    let method =
        attributes.get("METHOD").ok_or_else(|| TestkitError::Protocol("EXT-X-KEY without METHOD".to_owned()))?;
    match method.as_str() {
        "NONE" => Ok(HlsKeyState::Clear),
        "AES-128" => {
            let uri = attributes
                .get("URI")
                .cloned()
                .ok_or_else(|| TestkitError::Protocol("EXT-X-KEY with METHOD=AES-128 has no URI".to_owned()))?;
            let iv = attributes.get("IV").map(|value| parse_iv_hex(value)).transpose()?;
            Ok(HlsKeyState::Aes { uri, iv })
        }
        other => Err(TestkitError::Protocol(format!("unsupported EXT-X-KEY METHOD {other}"))),
    }
}

pub fn parse_map_tag(line: &str) -> Result<String, TestkitError> {
    let attributes = parse_tag_attributes(line, "#EXT-X-MAP:")?;
    attributes.get("URI").cloned().ok_or_else(|| TestkitError::Protocol("EXT-X-MAP without URI".to_owned()))
}

fn parse_tag_attributes(line: &str, prefix: &str) -> Result<BTreeMap<String, String>, TestkitError> {
    let rest = line.strip_prefix(prefix).ok_or_else(|| TestkitError::Protocol(format!("malformed HLS tag {line}")))?;
    let mut attributes = BTreeMap::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut items = Vec::new();
    for character in rest.chars() {
        if character == '"' {
            in_quotes = !in_quotes;
            current.push(character);
        } else if character == ',' && !in_quotes {
            items.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    if in_quotes {
        return Err(TestkitError::Protocol(format!("unterminated quote in HLS tag {line}")));
    }
    items.push(current);
    for item in items {
        let Some((name, value)) = item.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        attributes.insert(name.trim().to_owned(), value.to_owned());
    }
    Ok(attributes)
}

/// Fetches keys and init segments named by a served playlist and prepares segment bodies the
/// way a player would: decrypt under the current key, then check the current init segment.
pub struct HlsDownloadContext {
    client: reqwest::Client,
    headers: BTreeMap<String, String>,
    keys: BTreeMap<String, [u8; AES_BLOCK_BYTES]>,
    inits: BTreeMap<String, String>,
}

impl HlsDownloadContext {
    pub fn new(headers: BTreeMap<String, String>) -> Result<Self, TestkitError> {
        Ok(Self {
            client: reqwest::Client::builder().http1_only().build()?,
            headers,
            keys: BTreeMap::new(),
            inits: BTreeMap::new(),
        })
    }

    async fn fetch_bytes(&self, url: &url::Url) -> Result<Bytes, TestkitError> {
        let mut request = self.client.get(url.clone());
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let response = request.send().await?.error_for_status()?;
        Ok(response.bytes().await?)
    }

    async fn fetch_key(&mut self, manifest_url: &url::Url, uri: &str) -> Result<[u8; AES_BLOCK_BYTES], TestkitError> {
        let url = manifest_url
            .join(uri)
            .map_err(|error| TestkitError::Configuration(format!("invalid HLS key URI {uri}: {error}")))?;
        if let Some(key) = self.keys.get(url.as_str()) {
            return Ok(*key);
        }
        let fetched = self
            .fetch_bytes(&url)
            .await
            .map_err(|error| TestkitError::Protocol(format!("failed to fetch HLS key {url}: {error}")))?;
        if fetched.len() != AES_BLOCK_BYTES {
            return Err(TestkitError::Protocol(format!("HLS key {url} has {} bytes, expected 16", fetched.len())));
        }
        let key: [u8; AES_BLOCK_BYTES] = fetched
            .as_ref()
            .try_into()
            .map_err(|_| TestkitError::Protocol(format!("HLS key {url} has {} bytes, expected 16", fetched.len())))?;
        self.keys.insert(url.to_string(), key);
        Ok(key)
    }

    async fn fetch_init_account(&mut self, manifest_url: &url::Url, uri: &str) -> Result<String, TestkitError> {
        let url = manifest_url
            .join(uri)
            .map_err(|error| TestkitError::Configuration(format!("invalid EXT-X-MAP URI {uri}: {error}")))?;
        if let Some(account) = self.inits.get(url.as_str()) {
            return Ok(account.clone());
        }
        let fetched = self
            .fetch_bytes(&url)
            .await
            .map_err(|error| TestkitError::Protocol(format!("failed to fetch HLS init segment {url}: {error}")))?;
        let account = extract_account_token(&fetched)
            .ok_or_else(|| TestkitError::Protocol(format!("HLS init segment {url} does not name an account")))?;
        self.inits.insert(url.to_string(), account.clone());
        Ok(account)
    }

    /// Decrypts one segment body under the key in force and checks it against the init
    /// segment in force. Any mismatch is a protocol failure with the segment named.
    pub async fn prepare_segment(
        &mut self,
        manifest_url: &url::Url,
        segment_uri: &str,
        media_sequence: u64,
        key_state: &HlsKeyState,
        map_uri: Option<&str>,
        body: &[u8],
    ) -> Result<Bytes, TestkitError> {
        let plaintext = match key_state {
            HlsKeyState::Clear => Bytes::copy_from_slice(body),
            HlsKeyState::Aes { uri, iv } => {
                let key = self.fetch_key(manifest_url, uri).await?;
                let iv = iv.unwrap_or_else(|| sequence_iv(media_sequence));
                let decrypted = decrypt_aes128_cbc_pkcs7(body, &key, &iv).map_err(|error| {
                    TestkitError::Protocol(format!("HLS segment {segment_uri} decryption failed: {error}"))
                })?;
                Bytes::from(decrypted)
            }
        };
        if let Some(map) = map_uri {
            let init_account = self.fetch_init_account(manifest_url, map).await?;
            let media_account = extract_account_token(&plaintext).ok_or_else(|| {
                TestkitError::Protocol(format!(
                    "HLS segment {segment_uri} does not name an account for its EXT-X-MAP init segment"
                ))
            })?;
            if media_account != init_account {
                return Err(TestkitError::Protocol(format!(
                    "HLS init segment mismatch for {segment_uri}: playlist init names {init_account}, segment names {media_account}"
                )));
            }
        } else {
            let path = segment_uri.split('?').next().unwrap_or(segment_uri);
            let is_fmp4 =
                std::path::Path::new(path).extension().is_some_and(|extension| extension.eq_ignore_ascii_case("m4s"));
            if is_fmp4 {
                return Err(TestkitError::Protocol(format!(
                    "HLS fMP4 segment {segment_uri} has no EXT-X-MAP in the playlist"
                )));
            }
        }
        Ok(plaintext)
    }
}

#[derive(Debug, Default)]
pub struct ProbeOptions {
    pub verify_revision: bool,
    pub expect_body_error: bool,
    pub max_first_byte_millis: Option<u64>,
    pub min_prefix_to_eof_millis: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct ProbeResult {
    pub entry_to_first_byte_millis: u64,
    pub entry_to_body_end_millis: u64,
    pub prefix_to_body_end_millis: u64,
    pub received_bytes: usize,
    pub valid_frames: u64,
    pub body_error: bool,
    pub retry_identical: bool,
    pub range_identical: bool,
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 1024 * 1024;

/// All requests share one absolute deadline. Errors after a prefix must be observable as errors.
pub async fn probe(url: &str, run: &RunId, marker: u32, options: &ProbeOptions) -> Result<ProbeResult, TestkitError> {
    if options.verify_revision && options.expect_body_error {
        return Err(TestkitError::Configuration("revision verification requires a complete body".to_owned()));
    }
    tokio::time::timeout(PROBE_TIMEOUT, probe_inner(url, run, marker, options))
        .await
        .map_err(|_| TestkitError::Protocol("HLS probe exceeded absolute deadline".to_owned()))?
}

struct FirstSegment {
    manifest_url: url::Url,
    segment_url: url::Url,
    segment_uri: String,
    media_sequence: u64,
    key_state: HlsKeyState,
    map_uri: Option<String>,
}

fn probe_variant_uri(manifest: &str) -> Option<String> {
    let mut lines = manifest.lines().map(str::trim);
    lines.find(|line| line.starts_with("#EXT-X-STREAM-INF"))?;
    lines.find(|line| !line.is_empty() && !line.starts_with('#')).map(str::to_owned)
}

async fn first_segment(client: &reqwest::Client, url: &str) -> Result<FirstSegment, TestkitError> {
    let mut url = url::Url::parse(url).map_err(|error| TestkitError::Configuration(error.to_string()))?;
    for _ in 0..8 {
        let response = client.get(url).send().await?.error_for_status()?;
        url = response.url().clone();
        let manifest = response.text().await?;
        if let Some(variant) = probe_variant_uri(&manifest) {
            url = url.join(&variant).map_err(|error| TestkitError::Configuration(error.to_string()))?;
            continue;
        }
        let mut key_state = HlsKeyState::Clear;
        let mut map_uri: Option<String> = None;
        let mut media_sequence = 0_u64;
        for raw_line in manifest.lines() {
            let line = raw_line.trim();
            if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                media_sequence = rest.trim().parse().unwrap_or(0);
            } else if line.starts_with("#EXT-X-KEY:") {
                key_state = parse_key_tag(line)?;
            } else if line.starts_with("#EXT-X-MAP:") {
                map_uri = Some(parse_map_tag(line)?);
            } else if !line.is_empty() && !line.starts_with('#') {
                let segment_url = url.join(line).map_err(|error| TestkitError::Configuration(error.to_string()))?;
                return Ok(FirstSegment {
                    manifest_url: url,
                    segment_url,
                    segment_uri: line.to_owned(),
                    media_sequence,
                    key_state,
                    map_uri,
                });
            }
        }
        return Err(TestkitError::Protocol("HLS probe found no segment URI".to_owned()));
    }
    Err(TestkitError::Protocol("HLS probe master nesting limit".to_owned()))
}

async fn collect(response: reqwest::Response) -> Result<Bytes, TestkitError> {
    let mut body = response.bytes_stream();
    let mut data = BytesMut::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if chunk.len() > MAX_BODY.saturating_sub(data.len()) {
            return Err(TestkitError::Protocol("HLS probe body exceeds 1 MiB limit".to_owned()));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data.freeze())
}

async fn verify_revision(client: &reqwest::Client, url: &url::Url, bytes: &[u8]) -> Result<(), TestkitError> {
    let retry = collect(client.get(url.clone()).send().await?.error_for_status()?).await?;
    if retry != bytes {
        return Err(TestkitError::Protocol("same HLS URI returned different retry bytes".to_owned()));
    }
    let end = bytes.len().saturating_sub(1).min(63);
    let response = client
        .get(url.clone())
        .header(reqwest::header::RANGE, format!("bytes=0-{end}"))
        .send()
        .await?
        .error_for_status()?;
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(TestkitError::Protocol(
            "bound HLS revision did not return HTTP 206 for a completed range".to_owned(),
        ));
    }
    let expected = format!("bytes 0-{end}/{}", bytes.len());
    if response.headers().get(reqwest::header::CONTENT_RANGE).and_then(|value| value.to_str().ok())
        != Some(expected.as_str())
    {
        return Err(TestkitError::Protocol("bound HLS revision returned a different Content-Range".to_owned()));
    }
    if collect(response).await?.as_ref() != &bytes[..=end] {
        return Err(TestkitError::Protocol("HLS range offsets do not match the original revision".to_owned()));
    }
    Ok(())
}

async fn probe_inner(url: &str, run: &RunId, marker: u32, options: &ProbeOptions) -> Result<ProbeResult, TestkitError> {
    let started = tokio::time::Instant::now();
    let client = reqwest::Client::builder().http1_only().build()?;
    let first = first_segment(&client, url).await?;
    let segment_url = first.segment_url.clone();
    let response = client.get(segment_url.clone()).send().await?.error_for_status()?;
    let expected_length = response.content_length();
    let mut stream = response.bytes_stream();
    let mut first_byte = None;
    let mut body_error = false;
    let mut bytes = BytesMut::new();
    while let Some(chunk) = stream.next().await {
        if let Ok(chunk) = chunk {
            if !chunk.is_empty() {
                first_byte.get_or_insert_with(tokio::time::Instant::now);
            }
            if chunk.len() > MAX_BODY.saturating_sub(bytes.len()) {
                return Err(TestkitError::Protocol("HLS probe body exceeds 1 MiB limit".to_owned()));
            }
            bytes.extend_from_slice(&chunk);
        } else {
            body_error = true;
            break;
        }
    }
    let ended = tokio::time::Instant::now();
    let first_byte = first_byte.ok_or_else(|| TestkitError::Protocol("HLS probe received no prefix".to_owned()))?;
    if body_error != options.expect_body_error {
        return Err(TestkitError::Protocol(format!(
            "HLS body error: expected {}, observed {body_error}",
            options.expect_body_error
        )));
    }
    if !body_error && expected_length.is_some_and(|length| length != bytes.len() as u64) {
        return Err(TestkitError::Protocol("HLS response ended before Content-Length".to_owned()));
    }
    let mut validator = FrameValidator::new(run, marker);
    let mut frames = 0;
    // A truncated body keeps the old prefix behavior: decrypting a partial ciphertext cannot
    // validate, so only complete bodies go through key and init handling.
    let plaintext = if body_error {
        bytes.clone().freeze()
    } else {
        let mut context = HlsDownloadContext::new(BTreeMap::new())?;
        context
            .prepare_segment(
                &first.manifest_url,
                &first.segment_uri,
                first.media_sequence,
                &first.key_state,
                first.map_uri.as_deref(),
                &bytes,
            )
            .await?
    };
    for frame in FrameDecoder::default().push(&plaintext)? {
        validator.validate(&frame)?;
        frames += 1;
    }
    if frames == 0 {
        return Err(TestkitError::Protocol("HLS probe found no valid synthetic frame".to_owned()));
    }
    let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    let mut result = ProbeResult {
        entry_to_first_byte_millis: millis(first_byte - started),
        entry_to_body_end_millis: millis(ended - started),
        prefix_to_body_end_millis: millis(ended - first_byte),
        received_bytes: bytes.len(),
        valid_frames: frames,
        body_error,
        retry_identical: false,
        range_identical: false,
    };
    if options.max_first_byte_millis.is_some_and(|max| result.entry_to_first_byte_millis > max)
        || options.min_prefix_to_eof_millis.is_some_and(|min| result.prefix_to_body_end_millis < min)
    {
        return Err(TestkitError::Protocol("HLS probe timing assertion failed".to_owned()));
    }
    if options.verify_revision {
        verify_revision(&client, &segment_url, &bytes).await?;
        result.retry_identical = true;
        result.range_identical = true;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::get,
        Router,
    };

    async fn server(abort: bool, change_retry: bool) -> Result<(String, tokio::task::JoinHandle<()>), TestkitError> {
        let run = RunId::new("hls-probe-test");
        let parts = segment_parts(&run, 17, 0)?;
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = Router::new().route("/index.m3u8", get(|| async { "#EXTM3U\n#EXTINF:4,\n0.ts\n" })).route(
            "/0.ts",
            get(move |headers: HeaderMap| {
                let parts = parts.clone();
                let attempts = std::sync::Arc::clone(&attempts);
                async move {
                    if headers.contains_key("range") {
                        let mut response = (StatusCode::PARTIAL_CONTENT, parts.0.slice(..64)).into_response();
                        response.headers_mut().insert(
                            "content-range",
                            format!("bytes 0-63/{}", parts.0.len() + parts.1.len())
                                .parse()
                                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                        );
                        return Ok::<_, StatusCode>(response);
                    }
                    let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if change_retry && attempt > 0 {
                        return Ok("changed revision".into_response());
                    }
                    let profile = HlsOriginProfile {
                        prefix_delay_millis: 100,
                        abort_segments: if abort { vec![0] } else { Vec::new() },
                        ..HlsOriginProfile::default()
                    };
                    Ok(Body::from_stream(segment_stream(parts, &profile, 0)).into_response())
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/index.m3u8", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok((url, server))
    }

    #[tokio::test]
    async fn measures_prefix_before_eof_and_checks_retry_and_range() -> Result<(), TestkitError> {
        let (url, server) = server(false, false).await?;
        let result = probe(
            &url,
            &RunId::new("hls-probe-test"),
            17,
            &ProbeOptions { verify_revision: true, min_prefix_to_eof_millis: Some(50), ..ProbeOptions::default() },
        )
        .await;
        server.abort();
        let result = result?;
        assert_eq!(result.valid_frames, 2);
        assert!(result.retry_identical && result.range_identical);
        Ok(())
    }

    #[tokio::test]
    async fn truncated_chunked_body_is_an_error_after_valid_prefix() -> Result<(), TestkitError> {
        let (url, server) = server(true, false).await?;
        let result = probe(
            &url,
            &RunId::new("hls-probe-test"),
            17,
            &ProbeOptions { expect_body_error: true, ..ProbeOptions::default() },
        )
        .await;
        server.abort();
        assert!(result?.body_error);
        Ok(())
    }

    #[tokio::test]
    async fn detects_new_revision_on_same_uri() -> Result<(), TestkitError> {
        let (url, server) = server(false, true).await?;
        let result = probe(
            &url,
            &RunId::new("hls-probe-test"),
            17,
            &ProbeOptions { verify_revision: true, ..ProbeOptions::default() },
        )
        .await;
        server.abort();
        assert!(matches!(result, Err(TestkitError::Protocol(message)) if message.contains("different retry bytes")));
        Ok(())
    }

    #[test]
    fn rejects_unbounded_or_empty_profiles() {
        assert!(HlsOriginProfile { window_segments: 2, ..HlsOriginProfile::default() }.validate().is_err());
        assert!(HlsOriginProfile { missing_head_segments: 6, ..HlsOriginProfile::default() }.validate().is_err());
        assert!(HlsOriginProfile { segment_duration_secs: Some(0), ..HlsOriginProfile::default() }.validate().is_err());
        assert!(HlsOriginProfile { segment_duration_secs: Some(61), ..HlsOriginProfile::default() }
            .validate()
            .is_err());
        assert!(HlsOriginProfile { segment_duration_secs: Some(2), ..HlsOriginProfile::default() }.validate().is_ok());
        assert!(HlsOriginProfile::default().validate().is_ok());
    }

    #[test]
    fn realtime_profile_requires_a_segment_duration() {
        assert!(HlsOriginProfile { realtime: true, ..HlsOriginProfile::default() }.validate().is_err());
        assert!(HlsOriginProfile { realtime: true, segment_duration_secs: Some(2), ..HlsOriginProfile::default() }
            .validate()
            .is_ok());
        assert!(!HlsOriginProfile::default().realtime);
    }

    #[test]
    fn realtime_flag_round_trips_through_json() {
        let parsed: HlsOriginProfile =
            serde_json::from_str(r#"{"segment_duration_secs":2,"realtime":true}"#).expect("profile parses");
        assert!(parsed.realtime);
        let serialized = serde_json::to_string(&HlsOriginProfile::default()).expect("profile serializes");
        assert!(!serialized.contains("realtime"), "the default must not reach the origin command line: {serialized}");
        assert!(!serialized.contains("accounts"), "the default must not reach the origin command line: {serialized}");
    }

    #[test]
    fn account_keys_and_ivs_are_stable_per_account() {
        assert_eq!(account_key("input-a"), account_key("input-a"));
        assert_ne!(account_key("input-a"), account_key("input-b"));
        assert_ne!(account_iv("input-a"), account_iv("input-b"));
        assert_eq!(account_label(Some("input-a")), "input-a");
        assert_eq!(account_label(None), "default");
        assert_eq!(account_label(Some("")), "default");
    }

    #[test]
    fn aes128_cbc_pkcs7_round_trips_block_edges() -> Result<(), TestkitError> {
        let key = account_key("input-a");
        let iv = account_iv("input-a");
        for plaintext in [&b""[..], b"a", b"0123456789abcdef", b"0123456789abcdefg", b"a longer segment body!!"] {
            let ciphertext = encrypt_aes128_cbc_pkcs7(plaintext, &key, &iv)?;
            assert_eq!(ciphertext.len(), plaintext.len() + 16 - plaintext.len() % 16);
            assert_eq!(decrypt_aes128_cbc_pkcs7(&ciphertext, &key, &iv)?, plaintext);
        }
        Ok(())
    }

    #[test]
    fn wrong_key_fails_decryption() -> Result<(), TestkitError> {
        let plaintext = b"synthetic segment payload for the wrong key check";
        let ciphertext = encrypt_aes128_cbc_pkcs7(plaintext, &account_key("input-a"), &account_iv("input-a"))?;
        let decrypted = decrypt_aes128_cbc_pkcs7(&ciphertext, &account_key("input-b"), &account_iv("input-a"));
        assert!(decrypted.is_err(), "a segment must not decrypt under another account key: {decrypted:?}");
        Ok(())
    }

    #[test]
    fn wrong_iv_keeps_padding_but_garbles_the_first_block() -> Result<(), TestkitError> {
        let plaintext = b"0123456789abcdef second block stays intact here";
        let ciphertext = encrypt_aes128_cbc_pkcs7(plaintext, &account_key("input-a"), &account_iv("input-a"))?;
        let decrypted = decrypt_aes128_cbc_pkcs7(&ciphertext, &account_key("input-a"), &account_iv("input-b"))?;
        assert_ne!(decrypted, plaintext);
        assert_eq!(&decrypted[16..], &plaintext[16..]);
        Ok(())
    }

    #[test]
    fn truncated_ciphertext_fails_decryption() {
        let key = account_key("input-a");
        assert!(decrypt_aes128_cbc_pkcs7(&[0_u8; 17], &key, &account_iv("input-a")).is_err());
        assert!(decrypt_aes128_cbc_pkcs7(&[], &key, &account_iv("input-a")).is_err());
    }

    #[test]
    fn iv_hex_formats_and_parses() -> Result<(), TestkitError> {
        let iv = account_iv("input-a");
        assert_eq!(parse_iv_hex(&format_iv(&iv))?, iv);
        assert_eq!(parse_iv_hex("0x1")?, sequence_iv(1));
        assert_eq!(parse_iv_hex("0x0102")?, sequence_iv(0x0102));
        assert!(parse_iv_hex("0xzz").is_err());
        assert!(parse_iv_hex("0x").is_err());
        Ok(())
    }

    #[test]
    fn key_and_map_tags_parse() -> Result<(), TestkitError> {
        let iv = account_iv("input-a");
        let line = format!("#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin?run=r&token=input-a\",IV={}", format_iv(&iv));
        assert_eq!(
            parse_key_tag(&line)?,
            HlsKeyState::Aes { uri: "key.bin?run=r&token=input-a".to_owned(), iv: Some(iv) }
        );
        assert_eq!(parse_key_tag("#EXT-X-KEY:METHOD=NONE")?, HlsKeyState::Clear);
        assert_eq!(
            parse_key_tag("#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\"")?,
            HlsKeyState::Aes { uri: "k.bin".to_owned(), iv: None }
        );
        assert!(matches!(parse_key_tag("#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\""), Err(TestkitError::Protocol(_))));
        assert!(matches!(parse_key_tag("#EXT-X-KEY:METHOD=AES-128"), Err(TestkitError::Protocol(_))));
        assert_eq!(parse_map_tag("#EXT-X-MAP:URI=\"init.mp4?run=r\"")?, "init.mp4?run=r");
        assert!(matches!(parse_map_tag("#EXT-X-MAP:BYTERANGE=\"1@0\""), Err(TestkitError::Protocol(_))));
        Ok(())
    }

    #[test]
    fn fmp4_segments_name_their_account_and_carry_frames() -> Result<(), TestkitError> {
        let run = RunId::new("hls-probe-test");
        let mut frame_bytes = BytesMut::new();
        Frame::synthetic(&run, &OriginStreamId::new("hls-presentation-17"), 17, 0).encode(&mut frame_bytes)?;
        let init = init_segment("input-a");
        assert_eq!(extract_account_token(&init), Some("input-a".to_owned()));
        assert!(init.windows(4).any(|window| window == b"ftyp"));
        assert!(init.windows(4).any(|window| window == b"moov"));
        let media = media_segment("input-a", 0, &frame_bytes);
        assert_eq!(extract_account_token(&media), Some("input-a".to_owned()));
        let moof = media.windows(4).position(|window| window == b"moof").expect("moof box");
        let mdat = media.windows(4).position(|window| window == b"mdat").expect("mdat box");
        assert!(moof < mdat);
        let frames = FrameDecoder::default().push(&media)?;
        assert_eq!(frames.len(), 1);
        assert_eq!(extract_account_token(&media_segment("input-b", 0, &frame_bytes)), Some("input-b".to_owned()));
        assert_eq!(extract_account_token(&frame_bytes), None);
        Ok(())
    }

    #[test]
    fn account_profiles_parse_and_default_to_clear_ts() -> Result<(), TestkitError> {
        let parsed: HlsOriginProfile = serde_json::from_str(
            r#"{"accounts":{"input-a":{"encryption":"aes_128"},"input-b":{"encryption":"none","container":"fmp4"}}}"#,
        )
        .map_err(|error| TestkitError::Configuration(error.to_string()))?;
        assert_eq!(
            parsed.account_profile(Some("input-a")),
            AccountHlsProfile { encryption: HlsEncryption::Aes128, container: HlsContainer::MpegTs }
        );
        assert_eq!(
            parsed.account_profile(Some("input-b")),
            AccountHlsProfile { encryption: HlsEncryption::None, container: HlsContainer::Fmp4 }
        );
        assert_eq!(parsed.account_profile(Some("other")), AccountHlsProfile::default());
        assert_eq!(parsed.account_profile(None), AccountHlsProfile::default());
        parsed.validate()?;
        let mut empty_name = HlsOriginProfile::default();
        empty_name.accounts.insert(String::new(), AccountHlsProfile::default());
        assert!(empty_name.validate().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn probe_decrypts_an_encrypted_first_segment() -> Result<(), TestkitError> {
        let run = RunId::new("hls-probe-test");
        let parts = segment_parts(&run, 17, 0)?;
        let mut plaintext = BytesMut::new();
        plaintext.extend_from_slice(&parts.0);
        plaintext.extend_from_slice(&parts.1);
        let key = account_key("input-a");
        let iv = account_iv("input-a");
        let ciphertext = Bytes::from(encrypt_aes128_cbc_pkcs7(&plaintext, &key, &iv)?);
        let playlist =
            format!("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV={}\n#EXTINF:4,\n0.ts\n", format_iv(&iv));
        let app = Router::new()
            .route(
                "/index.m3u8",
                get(move || {
                    let playlist = playlist.clone();
                    async move { playlist }
                }),
            )
            .route("/key.bin", get(move || async move { key.to_vec() }))
            .route("/0.ts", get(move || async move { ciphertext.clone() }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/index.m3u8", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let result = probe(&url, &run, 17, &ProbeOptions::default()).await;
        server.abort();
        assert_eq!(result?.valid_frames, 2);
        Ok(())
    }

    #[tokio::test]
    async fn probe_checks_the_init_segment_of_an_fmp4_first_segment() -> Result<(), TestkitError> {
        let run = RunId::new("hls-probe-test");
        let parts = segment_parts(&run, 17, 0)?;
        let mut plaintext = BytesMut::new();
        plaintext.extend_from_slice(&parts.0);
        plaintext.extend_from_slice(&parts.1);
        let media = media_segment("input-a", 0, &plaintext);
        let init = init_segment("input-b");
        let app = Router::new()
            .route("/index.m3u8", get(|| async { "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n0.m4s\n" }))
            .route("/init.mp4", get(move || async move { init.clone() }))
            .route("/0.m4s", get(move || async move { media.clone() }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/index.m3u8", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let result = probe(&url, &run, 17, &ProbeOptions::default()).await;
        server.abort();
        assert!(
            matches!(&result, Err(TestkitError::Protocol(message)) if message.contains("init segment mismatch")),
            "{result:?}"
        );
        Ok(())
    }
}
