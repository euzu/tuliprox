//! Fetching of Spotify embed pages. The fetch goes through the
//! shared no-redirect client, so it honours the configured proxy
//! and never follows a redirect. One attempt, a 15 second timeout
//! and a 2 MiB cap bound the read; anything past the cap stops the
//! read at once. Tests inject a fetcher that answers fixture pages.

use std::{fmt, future::Future, pin::Pin, sync::Arc, time::Duration};
use tuliprox_core::model::HttpClients;

/// Why an embed page fetch failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedFetchError {
    /// The request failed, timed out, or answered a non-200 status.
    Upstream,
    /// The page body runs past the size cap.
    TooLarge,
}

impl fmt::Display for EmbedFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Upstream => "Spotify embed fetch failed",
            Self::TooLarge => "Spotify embed page too large",
        };
        f.write_str(text)
    }
}

impl std::error::Error for EmbedFetchError {}

/// Sources of embed page HTML, one fetch per call.
pub trait SpotifyEmbedFetcher: Send + Sync {
    /// Fetches one embed page URL.
    fn fetch_embed(&self, url: &str) -> Pin<Box<dyn Future<Output = Result<String, EmbedFetchError>> + Send + '_>>;
}

/// Total time one embed fetch may take.
const EMBED_TIMEOUT: Duration = Duration::from_secs(15);
/// Largest accepted embed page body.
const MAX_EMBED_BYTES: usize = 2 * 1024 * 1024;
/// Browser-like agent sent with the single embed request.
const EMBED_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// The shared-client fetcher used in production.
pub struct HttpEmbedFetcher {
    clients: Arc<HttpClients>,
}

impl HttpEmbedFetcher {
    /// A fetcher over the shared HTTP clients.
    #[must_use]
    pub fn new(clients: Arc<HttpClients>) -> Self { Self { clients } }
}

impl SpotifyEmbedFetcher for HttpEmbedFetcher {
    fn fetch_embed(&self, url: &str) -> Pin<Box<dyn Future<Output = Result<String, EmbedFetchError>> + Send + '_>> {
        let clients = Arc::clone(&self.clients);
        let url = url.to_string();
        Box::pin(async move { fetch_embed_page(&clients, &url).await })
    }
}

async fn fetch_embed_page(clients: &HttpClients, url: &str) -> Result<String, EmbedFetchError> {
    let client = clients.no_redirect.load_full();
    let mut response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, EMBED_USER_AGENT)
        .timeout(EMBED_TIMEOUT)
        .send()
        .await
        .map_err(|_| EmbedFetchError::Upstream)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(EmbedFetchError::Upstream);
    }
    if response.content_length().is_some_and(|length| length > u64::try_from(MAX_EMBED_BYTES).unwrap_or(u64::MAX)) {
        return Err(EmbedFetchError::TooLarge);
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| EmbedFetchError::Upstream)? {
        if bytes.len() + chunk.len() > MAX_EMBED_BYTES {
            return Err(EmbedFetchError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| EmbedFetchError::Upstream)
}
